"""Host render authority: the Runtime Host builds the served render from raw.

control-plane `docs/specs/host-normalized-transcripts.md`, Phase 4.

The engine names the generation a host render belongs to (the same identity
the Machine Agent's shipper mints at that parser revision), so a host render
and a laptop render at one revision share a generation and nothing moves. When
they differ (a host revision bump, a laptop render that disagrees, a witnessed
envelope the laptop never rendered), `host_rebuild_session` fills the host
generation from raw: witnessed envelopes are rendered by the host, other native
envelopes carry their laptop render forward re-sealed into the generation, and
the catalog makes it current only once it covers what is served now.
"""

from __future__ import annotations

import asyncio
import logging
from collections import defaultdict
from dataclasses import asdict
from dataclasses import replace
from datetime import UTC
from datetime import datetime
from typing import Any
from uuid import UUID

from zerg.catalogd.client import CatalogClient
from zerg.services.derived_witness import ProbeFailed
from zerg.services.derived_witness import ProbeKeys
from zerg.services.derived_witness import capture_with
from zerg.services.derived_witness import epoch_witnesses
from zerg.services.derived_witness import probe_keys
from zerg.services.derived_witness import probe_request
from zerg.services.derived_witness import probe_verdict
from zerg.services.derived_witness import single_native_source
from zerg.services.raw_object_workers import RawObjectWorkerPool
from zerg.services.render_object_workers import RenderObjectWorkerPool
from zerg.services.render_shadow import CAPTURE_WITNESS
from zerg.services.render_shadow import READ_QUEUE_SECONDS
from zerg.services.render_shadow import NormalizerUnavailable
from zerg.services.render_shadow import NormalizerWorker
from zerg.services.render_shadow import epoch_request
from zerg.services.render_shadow import epoch_spool
from zerg.services.render_shadow import host_render_spec
from zerg.services.render_shadow import lossy_difference
from zerg.services.render_shadow import lost_content
from zerg.services.render_shadow import read_raw
from zerg.services.session_input_links import user_input_candidates
from zerg.storage_v2.render_objects import SEMANTIC_PROJECTION_VERSION

logger = logging.getLogger(__name__)

COMMIT_CHUNK = 500
# The catalog takes at most this many link candidates per call.
LINK_CHUNK = 1_000
# Providers whose render the host builds from one envelope and its witness
# alone; the engine's HOST_RENDERS_ALONE stops shipping their render. Codex,
# Pi and OMP read their file header from earlier in the epoch and Antigravity
# links tool results to earlier planner steps, so ingest seals their laptop
# render and the sweep rebuilds them from the whole epoch.
HOST_RENDERS_ALONE = frozenset({"claude"})
INGEST_TIMEOUT_SECONDS = 10.0


class HostRenderSkipped(Exception):
    """The session cannot be rebuilt into a complete host generation now."""


class HostRenderUnavailable(Exception):
    """Host authority is on but the normalizer did not answer: the envelope is retried."""


def render_manifest(spec: Any, sealed: Any) -> dict[str, Any]:
    """The catalog manifest of one sealed render object."""
    return {
        "generation_id": str(spec.render_generation),
        "parser_revision": spec.parser_revision,
        "ordering_revision": spec.ordering_revision,
        "object_id": sealed.object_id,
        "object_hash": sealed.object_hash,
        "payload_hash": sealed.payload_hash,
        "object_path": sealed.object_path,
        "uncompressed_size": sealed.uncompressed_size,
        "compressed_size": sealed.compressed_size,
        "event_count": sealed.event_count,
        "first_order_key": sealed.first_order_key,
        "last_order_key": sealed.last_order_key,
        "user_messages": sealed.user_messages,
        "assistant_messages": sealed.assistant_messages,
        "tool_calls": sealed.tool_calls,
        "abandoned_events": sealed.abandoned_events,
        "first_user_message_preview": sealed.first_user_message_preview,
        "first_user_message_title_source": sealed.first_user_message_title_source,
        "last_visible_text_preview": sealed.last_visible_text_preview,
        "user_turns": list(sealed.user_turns),
        "turn_tail": sealed.turn_tail,
        # Claude local-command evidence can arrive in a later raw envelope, so
        # Claude projections stay pending until the semantic projector replays.
        "semantic_projection_version": 0 if spec.provider.strip().lower() == "claude" else SEMANTIC_PROJECTION_VERSION,
    }


async def host_rebuild_session(
    *,
    catalog: CatalogClient,
    raw_workers: RawObjectWorkerPool,
    render_workers: RenderObjectWorkerPool,
    worker: NormalizerWorker,
    session_id: str,
    only_missing: bool = False,
    commit: bool = True,
) -> dict[str, Any]:
    """Rebuild one session into its host generation and commit it.

    Witnessed envelopes are rendered by the host, and so is an envelope
    shipped before witnesses when every witness field its render reads is
    derived from stored evidence (`derived_witness`) and the host render keeps
    all the content its served render shows. An envelope the parser holds back
    becomes an empty host object. When the host generation is not the
    current one, every other native envelope the current generation serves is
    carried forward, and so is any epoch the host could not rebuild (too large,
    media deleted, a normalizer error), so the generation always covers what
    is served and nothing new waits on a rebuild that cannot finish.

    With `only_missing`, an epoch whose witnessed envelopes are all already
    host-rendered into the host's generation is skipped; the rest are rebuilt
    (raw ingest could not render alone, a laptop render, an older generation).

    With `commit=False` nothing is sealed or committed: each host render is
    compared row by row with the render served for that envelope.
    """
    from zerg.services.render_shadow import _first_difference
    from zerg.services.render_shadow import _render_row
    from zerg.services.render_shadow import _sort_key
    from zerg.services.render_shadow import read_rebuild_inputs
    from zerg.services.render_shadow import wait_for_writer_headroom

    # Derived work never competes with source work: a committing rebuild waits,
    # bounded, for the catalog writer to have room for heartbeats and ingest.
    if commit and not await wait_for_writer_headroom(catalog):
        raise HostRenderSkipped("catalog writer is busy with source and control writes")

    inputs = await read_rebuild_inputs(catalog, session_id)
    if inputs.get("found") is not True:
        raise HostRenderSkipped("session not found")
    current = inputs.get("current_render_generation")
    capture = {(fact["source_epoch"], fact["source_position"]): fact for fact in inputs["facts"] if fact["kind"] == CAPTURE_WITNESS}
    media_by_envelope: dict[str, list[dict[str, Any]]] = defaultdict(list)
    for row in inputs["media"]:
        media_by_envelope[row["envelope_id"]].append(row)
    served_objects = {row["source_envelope_id"]: row for row in inputs["render_objects"]}
    epochs: dict[tuple[str, str, str, str], list[dict[str, Any]]] = defaultdict(list)
    for row in inputs["raw_objects"]:
        epochs[(row["machine_id"], row["provider"], row["opaque_source_id"], row["source_epoch"])].append(row)
    owner_id = str(inputs["owner_id"]) if inputs.get("owner_id") is not None else None
    manifest_cache: dict[str, dict[str, dict[str, object]]] = {}

    async def served_rows(envelope_id: str) -> list[dict[str, Any]]:
        served = served_objects.get(envelope_id)
        if served is None:
            return []
        decoded = await render_workers.read(
            served["object_path"],
            served["object_hash"],
            lane="background",
            queue_timeout_seconds=READ_QUEUE_SECONDS,
            operation_timeout_seconds=30.0,
        )
        return sorted((_render_row(asdict(record)) for record in decoded.spec.records), key=_sort_key)

    generation: dict[str, Any] | None = None
    # The first generation any epoch named, for the report when nothing rebuilt.
    named: dict[str, Any] | None = None
    # The generation this rebuild fills. An epoch already host-rendered into
    # it is skipped under `only_missing`; one served from an older generation
    # or by a laptop render sealed into this one is rebuilt.
    target = (await _name_generation(worker, inputs, session_id) or {}).get("generation_id") if only_missing else None
    host_rendered = {(envelope_id, generation_id) for envelope_id, generation_id in inputs.get("host_rendered") or []}
    objects: list[dict[str, Any]] = []
    compared: dict[str, Any] = {
        "compared": 0,
        "equal": 0,
        "lossy": 0,
        "differences": [],
        "unrebuilt_epochs": 0,
        # Envelopes rebuilt from a derived witness, those whose witness could
        # not be derived (by reason), and derived renders that would drop
        # served content (kept on their served render).
        "derived": 0,
        "derived_refused": {},
        "content_lost": 0,
        "kept_served": [],
    }
    host_envelopes: list[str] = []
    link_candidates: list[dict[str, Any]] = []
    rebuilt_facts_by_epoch: dict[str, list[dict[str, Any]]] = {}
    single_source = single_native_source(inputs)
    for (_machine, provider, _source, epoch), rows in epochs.items():
        if provider == "cursor":
            continue
        rows.sort(key=lambda row: row["range_start"])
        witnessed_starts = {row["range_start"] for row in rows if (epoch, row["range_start"]) in capture}
        derived = await epoch_witnesses(
            raw_workers=raw_workers,
            render_workers=render_workers,
            inputs=inputs,
            served_objects=served_objects,
            session_id=session_id,
            provider=provider,
            epoch=epoch,
            rows=rows,
            witnessed=witnessed_starts,
            single_source=single_source,
            read_queue_seconds=READ_QUEUE_SECONDS,
        )
        _count_refusals(compared, derived.refused.values())
        rebuildable = [row for row in rows if row["range_start"] in witnessed_starts or row["range_start"] in derived.payloads]
        if not rebuildable:
            continue
        if only_missing and target is not None and all((row["envelope_id"], target) in host_rendered for row in rebuildable):
            continue
        # What this epoch adds, kept apart until its last envelope answers: an
        # epoch with a witnessed envelope the host could not rebuild keeps its
        # served render whole.
        epoch_compared: dict[str, Any] = {
            "compared": 0,
            "equal": 0,
            "lossy": 0,
            "derived": 0,
            "content_lost": 0,
            "differences": [],
            "kept_served": [],
            "derived_refused": {},
        }
        epoch_objects: list[dict[str, Any]] = []
        epoch_hosted: list[str] = []
        epoch_links: list[dict[str, Any]] = []
        epoch_facts: list[dict[str, Any]] = []
        rows_by_start = {row["range_start"]: row for row in rows}
        try:
            async with epoch_request(
                raw_workers=raw_workers,
                inputs=inputs,
                session_id=session_id,
                provider=provider,
                epoch=epoch,
                rows=rows,
                capture=capture_with(capture, derived, epoch=epoch, at=inputs["epoch_opened_at"].get(epoch, "")),
                media_by_envelope=media_by_envelope,
            ) as request:
                # The same epoch with every value the host cannot derive changed,
                # first: a derived envelope whose render moves read one, and is
                # not rebuilt. A probe the normalizer failed decides nothing; its
                # envelopes keep their served render this time.
                probes = ProbeKeys()
                probe_failure: str | None = None
                if derived.payloads:
                    try:
                        probes = await probe_keys(worker, probe_request(request, derived), derived)
                    except NormalizerUnavailable:
                        raise
                    except Exception as exc:  # noqa: BLE001 - retried by the next rebuild
                        probe_failure = f"{type(exc).__name__}: {exc}"
                answered: set[int] = set()
                witnessed_failed = False
                async with worker.stream(request) as answers:
                    epoch_generation = answers.generation
                    if epoch_generation is not None:
                        if generation is not None and generation["generation_id"] != epoch_generation["generation_id"]:
                            raise HostRenderSkipped("session spans two host generations")
                        named = named or epoch_generation
                    async for answer in answers:
                        start = int(answer.get("range_start", -1))
                        row = rows_by_start.get(start)
                        if row is None or witnessed_failed or epoch_generation is None:
                            continue
                        answered.add(start)
                        from_derived = start not in witnessed_starts
                        if from_derived:
                            if start not in derived.payloads:
                                continue
                            if probe_failure is not None:
                                logger.info(
                                    "host render session=%s envelope=%s keeps its served render: probe failed: %s",
                                    session_id,
                                    row["envelope_id"],
                                    probe_failure,
                                )
                                continue
                            try:
                                verdict = probe_verdict(answer, probes, start, derived.reset_rows.get(start))
                            except ProbeFailed as exc:
                                logger.info(
                                    "host render session=%s envelope=%s keeps its served render: %s", session_id, row["envelope_id"], exc
                                )
                                continue
                            if verdict is not None:
                                _count_refusals(epoch_compared, [verdict])
                                continue
                        elif answer.get("error") or answer.get("render") is None:
                            witnessed_failed = True
                            continue
                        rebuilt = answer["render"]
                        # A range the parser holds back (an unfinished turn) is an empty
                        # host object, so coverage holds and the laptop's is replaced.
                        records = [] if rebuilt.get("withheld") else rebuilt["records"]
                        envelope_facts = [
                            fact
                            for fact in (rebuilt.get("facts") or [])
                            if isinstance(fact, dict) and not str(fact.get("kind") or "").startswith("capture.")
                        ]
                        spec = await host_render_spec(
                            catalog=catalog,
                            raw_workers=raw_workers,
                            session_id=session_id,
                            owner_id=owner_id,
                            raw_spec=await read_raw(raw_workers, row),
                            envelope_id=row["envelope_id"],
                            records=records,
                            generation=epoch_generation,
                            manifest_cache=manifest_cache,
                        )
                        del rebuilt, records, answer
                        if from_derived:
                            epoch_compared["derived"] += 1
                        if not commit or from_derived:
                            host = sorted((_render_row(asdict(record)) for record in spec.records), key=_sort_key)
                            served = await served_rows(row["envelope_id"])
                            # A derived witness replaces an old render only when nothing
                            # the old render shows goes missing; the rest a parser fix may
                            # change (ids, roles, order, item facts).
                            lost = lost_content(served, host) if from_derived else []
                            epoch_compared["content_lost"] += int(bool(lost))
                            if commit:
                                if lost:
                                    logger.info(
                                        "host render session=%s envelope=%s keeps its served render: %d pieces of its content would go",
                                        session_id,
                                        row["envelope_id"],
                                        len(lost),
                                    )
                                    epoch_compared["kept_served"].append(row["envelope_id"])
                                    continue
                            else:
                                difference = _first_difference(served, host)
                                epoch_compared["compared"] += 1
                                if difference is None:
                                    epoch_compared["equal"] += 1
                                    continue
                                # A witnessed render is held to rows; a derived one replaces
                                # an older engine's render and is held to content.
                                lossy = bool(lost) if from_derived else lossy_difference(served, host)
                                epoch_compared["lossy"] += int(lossy)
                                # Losses are listed first; an addition only fills spare room.
                                if lossy or len(compared["differences"]) + len(epoch_compared["differences"]) < 5:
                                    epoch_compared["differences"].append(
                                        {
                                            "envelope_id": row["envelope_id"],
                                            "lossy": lossy,
                                            "derived": from_derived,
                                            "difference": difference,
                                            **({"lost": [list(unit)[:3] for unit in lost[:3]]} if lost else {}),
                                        }
                                    )
                                continue
                        epoch_hosted.append(row["envelope_id"])
                        # Only what linking sends reads, not the epoch's rows.
                        epoch_links.extend(user_input_candidates(spec.records))
                        if envelope_facts:
                            epoch_facts.extend(envelope_facts)
                        sealed = await render_workers.seal(spec, lane="repair")
                        epoch_objects.append(
                            {
                                **render_manifest(spec, sealed),
                                "source_envelope_id": row["envelope_id"],
                                "render_source": "host",
                                "object_parser_revision": epoch_generation["parser_revision"],
                            }
                        )
                if answers.error is not None or epoch_generation is None:
                    raise RuntimeError(answers.error or "the normalizer named no generation")
                missing = witnessed_starts - answered
                if witnessed_failed or missing:
                    raise RuntimeError(
                        "a witnessed envelope was not rebuilt" + (f" (no answer for {sorted(missing)[:3]})" if missing else "")
                    )
        except (NormalizerUnavailable, HostRenderSkipped):
            raise
        except Exception as exc:  # noqa: BLE001 - this epoch keeps its served render
            logger.info("host render session=%s epoch=%s not rebuilt: %s: %s", session_id, epoch, type(exc).__name__, exc)
            compared["unrebuilt_epochs"] += 1
            continue
        if generation is None:
            generation = epoch_generation
        for key in ("compared", "equal", "lossy", "derived", "content_lost"):
            compared[key] += epoch_compared[key]
        compared["differences"].extend(epoch_compared["differences"])
        compared["kept_served"].extend(epoch_compared["kept_served"])
        for reason, count in epoch_compared["derived_refused"].items():
            compared["derived_refused"][reason] = compared["derived_refused"].get(reason, 0) + count
        objects.extend(epoch_objects)
        host_envelopes.extend(epoch_hosted)
        link_candidates.extend(epoch_links)
        if epoch_facts:
            rebuilt_facts_by_epoch.setdefault(epoch, []).extend(epoch_facts)
    if generation is None:
        generation = named or await _name_generation(worker, inputs, session_id)
    if generation is None:
        raise HostRenderSkipped("nothing to rebuild" if only_missing else "no generation to rebuild into")

    if not commit:
        return {**compared, "generation_id": generation["generation_id"], "current": str(current) == generation["generation_id"]}

    if not host_envelopes and not only_missing:
        # Every envelope kept its served render (refused, lossy, unrebuilt):
        # a new generation would be a copy of what is served, and promoting
        # it would bump the transcript revision and wake every client for
        # nothing. `only_missing` is different: ingest already sealed into
        # the host generation, which the carried renders complete.
        logger.info("host render session=%s: the host rendered no envelope; the served render stays", session_id)
        return {
            "current": str(current) == generation["generation_id"],
            "written": 0,
            "generation_id": generation["generation_id"],
            "host_envelopes": [],
            "unrebuilt_epochs": compared["unrebuilt_epochs"],
            "derived": compared["derived"],
            "derived_refused": compared["derived_refused"],
            "content_lost": compared["content_lost"],
            "kept_served": compared["kept_served"],
        }

    if current is not None and str(current) != generation["generation_id"]:
        # Carry every other native envelope the current generation serves.
        rendered = set(host_envelopes)
        for row in inputs["raw_objects"]:
            served = served_objects.get(row["envelope_id"])
            if (
                row["envelope_id"] in rendered
                or row.get("provenance_kind") != "native"
                or served is None
                or str(served.get("generation_id")) != str(current)
            ):
                continue
            decoded = await render_workers.read(
                served["object_path"],
                served["object_hash"],
                lane="background",
                queue_timeout_seconds=READ_QUEUE_SECONDS,
                operation_timeout_seconds=30.0,
            )
            spec = replace(
                decoded.spec,
                render_generation=UUID(generation["generation_id"]),
                parser_revision=generation["parser_revision"],
                ordering_revision=generation["ordering_revision"],
            )
            sealed = await render_workers.seal(spec, lane="repair")
            objects.append(
                {
                    **render_manifest(spec, sealed),
                    "source_envelope_id": row["envelope_id"],
                    # Keep who made it and with which parser: a carried object
                    # is not a host render.
                    "render_source": served.get("render_source") or "laptop",
                    "object_parser_revision": served.get("parser_revision"),
                }
            )

    result: dict[str, Any] = {"current": False, "written": 0}
    for start in range(0, max(len(objects), 1), COMMIT_CHUNK):
        chunk = objects[start : start + COMMIT_CHUNK]
        answer = await catalog.call(
            "storage.render.host_commit.v2",
            {
                "session_id": session_id,
                "generation_id": generation["generation_id"],
                "parser_revision": generation["parser_revision"],
                "ordering_revision": generation["ordering_revision"],
                "objects": [
                    {key: value for key, value in item.items() if key not in {"generation_id", "parser_revision", "ordering_revision"}}
                    for item in chunk
                ],
                "promote": start + COMMIT_CHUNK >= len(objects),
            },
        )
        result = {"current": answer.get("current"), "written": result["written"] + int(answer.get("written") or 0)}
    if result["current"]:
        await _link_sends(catalog, session_id, link_candidates)
        await _persist_rebuilt_facts(catalog, session_id, rebuilt_facts_by_epoch)
    if result["written"] and result["current"]:
        _wake_clients(session_id, provider=str(inputs.get("provider") or ""))
    logger.info(
        "host render session=%s generation=%s objects=%d written=%d current=%s unrebuilt_epochs=%d",
        session_id,
        generation["generation_id"],
        len(objects),
        result["written"],
        result["current"],
        compared["unrebuilt_epochs"],
    )
    return {
        **result,
        "generation_id": generation["generation_id"],
        "host_envelopes": host_envelopes,
        "unrebuilt_epochs": compared["unrebuilt_epochs"],
        "derived": compared["derived"],
        "derived_refused": compared["derived_refused"],
        "content_lost": compared["content_lost"],
        "kept_served": compared["kept_served"],
    }


def _count_refusals(compared: dict[str, Any], reasons: Any) -> None:
    for reason in reasons:
        compared["derived_refused"][reason] = compared["derived_refused"].get(reason, 0) + 1


async def _link_sends(catalog: CatalogClient, session_id: str, candidates: list[dict[str, Any]]) -> None:
    """Link delivered sends to the user rows a rebuild rendered.

    Ingest links each batch it commits; a row that only a rebuild renders (a
    parser fix that surfaces a steer, say) would otherwise leave its send
    unlinked forever. Linking is enrichment: a failure leaves the render served.
    """
    observed_at = datetime.now(UTC).isoformat()
    try:
        for start in range(0, len(candidates), LINK_CHUNK):
            await catalog.call(
                "session.input.link_events.v2",
                {"session_id": session_id, "candidates": candidates[start : start + LINK_CHUNK], "observed_at": observed_at},
            )
    except Exception:
        logger.warning("host render session=%s could not link its sends", session_id, exc_info=True)


async def _persist_rebuilt_facts(
    catalog: CatalogClient,
    session_id: str,
    facts_by_epoch: dict[str, list[dict[str, Any]]],
) -> None:
    """Store provider facts that a parser revision bump newly emitted.

    Ingest inserts each batch's facts; a fact a newer parser revision adds
    (for example `session.goal` on Antigravity) would otherwise stay missing on
    already-ingested sessions. Insert is idempotent (`ON CONFLICT DO NOTHING`)
    and enrichment: a failure leaves the rebuilt render served.
    """
    if not facts_by_epoch:
        return
    try:
        for source_epoch, facts in facts_by_epoch.items():
            for start in range(0, len(facts), 1000):
                await catalog.call(
                    "session.provider_facts.insert.v2",
                    {
                        "session_id": session_id,
                        "source_epoch": source_epoch,
                        "provider_facts": facts[start : start + 1000],
                    },
                )
    except Exception:
        logger.warning("host render session=%s could not store rebuilt provider facts", session_id, exc_info=True)


def _wake_clients(session_id: str, *, provider: str) -> None:
    """Tell open timelines and detail pages that what this session serves changed."""
    from datetime import UTC
    from datetime import datetime

    from zerg.services.session_pubsub import TOPIC_TIMELINE
    from zerg.services.session_pubsub import get_pubsub
    from zerg.services.session_pubsub import topic_session

    payload = {
        "session_id": session_id,
        "kind": "ingest",
        "events_inserted": 0,
        "provider": provider,
        "source": "host_render",
        "server_fanout_at_ms": int(datetime.now(UTC).timestamp() * 1000),
    }
    bus = get_pubsub()
    bus.publish(topic_session(session_id), payload)
    bus.publish(TOPIC_TIMELINE, payload)
    # A host render can give a session the first user message its title
    # obligation was waiting for; ingest's own title check never sees it.
    from zerg.services.storage_session_titles import request_storage_title_reconcile

    request_storage_title_reconcile()


async def _name_generation(worker: NormalizerWorker, inputs: dict[str, Any], session_id: str) -> dict[str, Any] | None:
    """The host generation of a session with nothing witnessed to rebuild, named by the normalizer."""
    for row in inputs["raw_objects"]:
        if row["provider"] == "cursor":
            continue
        answer = await worker.rebuild(
            {
                "id": "name",
                "provider": row["provider"],
                "session_id": session_id,
                "source_epoch": row["source_epoch"],
                "epoch_opened_at": inputs["epoch_opened_at"].get(row["source_epoch"], ""),
                "range_kind": row["range_kind"],
                "envelopes": [],
                "media": {},
            }
        )
        generation = answer.get("generation")
        return generation if isinstance(generation, dict) else None
    return None


_ingest_worker: NormalizerWorker | None = None
_scheduled: dict[str, asyncio.Task[None]] = {}
_rerun: set[str] = set()


def _ingest_normalizer() -> NormalizerWorker | None:
    """A normalizer for ingest, separate from the sweep's so a long epoch rebuild never queues a live envelope."""
    global _ingest_worker
    from zerg.services.render_shadow import host_authority_enabled
    from zerg.services.render_shadow import normalizer_binary

    if not host_authority_enabled() or normalizer_binary() is None:
        return None
    if _ingest_worker is None:
        # A live envelope never waits long on the host: past this, the laptop
        # render is sealed and the sweep rebuilds it.
        _ingest_worker = NormalizerWorker(timeout_seconds=INGEST_TIMEOUT_SECONDS)
    return _ingest_worker


async def close_ingest_normalizer() -> None:
    global _ingest_worker
    worker, _ingest_worker = _ingest_worker, None
    for task in list(_scheduled.values()):
        task.cancel()
    _scheduled.clear()
    if worker is not None:
        await worker.close()


async def render_at_ingest(
    *,
    catalog: CatalogClient,
    raw_workers: RawObjectWorkerPool,
    raw_spec: Any,
    parsed: dict[str, Any],
    owner_id: str | None,
    lane: str,
) -> dict[str, Any] | None:
    """The render ingest seals for one envelope, owned by the host.

    Returns None when host authority is off (the laptop render is sealed as
    before). Otherwise names the host generation and the render to seal in
    it: the host's own for a witnessed byte-offset envelope without media,
    else the laptop's re-targeted into the host generation (the sweep
    rebuilds it from raw when it differs). `spec` is None when there is no
    render to seal.
    """
    from zerg.services.render_shadow import rebuild_context
    from zerg.services.render_shadow import render_shadow_enabled

    worker = _ingest_normalizer()
    if worker is None or raw_spec.provider == "cursor":
        # Cursor keeps the laptop's render authority for now: its store.db
        # render must replace a lossy agent-transcripts render whenever it
        # arrives, which a host generation's coverage rule would block.
        return None
    # Host authority needs the rebuild sweep running: a host generation that
    # waits for coverage is filled by it. During a deploy reopen or shutdown
    # window before `start_render_shadow()` initializes `_context`, reject with
    # HostRenderUnavailable (503) so the Machine Agent retries instead of
    # committing an unrendered raw-only envelope with a 200 receipt.
    if rebuild_context() is None:
        if render_shadow_enabled():
            raise HostRenderUnavailable("host render sweep is not ready yet")
        return None
    witness = [
        {key: fact[key] for key in ("kind", "at", "source_position", "payload")}
        for fact in parsed.get("provider_facts") or []
        if fact.get("kind") == CAPTURE_WITNESS and fact.get("source_position") == raw_spec.range_start
    ]
    host_renders = bool(witness) and raw_spec.range_kind == "byte_offset" and raw_spec.provider in HOST_RENDERS_ALONE
    refs: list[dict[str, Any]] = []
    media: dict[str, bytes] = {}
    if host_renders:
        try:
            refs, media = await _ingest_media(parsed.get("media_refs") or [], owner_id=owner_id)
        except Exception:  # noqa: BLE001 - the laptop render is sealed and the sweep rebuilds
            logger.info("host render at ingest: media unreadable for session %s", raw_spec.session_id, exc_info=True)
            host_renders = False
    try:
        # The whole call, lock wait included, so one slow render cannot hold
        # every queued live envelope.
        answer = await asyncio.wait_for(
            _ingest_answer(worker, raw_spec=raw_spec, parsed=parsed, witness=witness, refs=refs, media=media, host_renders=host_renders),
            INGEST_TIMEOUT_SECONDS,
        )
    except Exception as exc:  # noqa: BLE001 - the Machine Agent retries the envelope
        logger.warning("host render at ingest unavailable for session %s", raw_spec.session_id, exc_info=True)
        raise HostRenderUnavailable(str(exc)) from exc
    generation = answer.get("generation")
    if not isinstance(generation, dict):
        raise HostRenderUnavailable(f"normalizer named no generation: {answer.get('error')}")
    # What made the rows, whichever generation they join.
    object_revision = generation["parser_revision"]
    rendered = (answer.get("envelopes") or [None])[0] if host_renders and "error" not in answer else None
    if rendered is not None and rendered.get("render") is not None and not rendered.get("error"):
        if rendered["render"].get("withheld"):
            return {
                "generation": generation,
                "spec": None,
                "render_source": "host",
                "object_parser_revision": object_revision,
            }
        spec = await host_render_spec(
            catalog=catalog,
            raw_workers=raw_workers,
            session_id=str(raw_spec.session_id),
            owner_id=owner_id,
            raw_spec=raw_spec,
            envelope_id=parsed["expected_envelope_id"],
            records=rendered["render"]["records"],
            generation=generation,
            manifest_cache={},
            lane=lane,
            projector_read=False,
        )
        return {
            "generation": generation,
            "spec": spec,
            "render_source": "host",
            "object_parser_revision": object_revision,
            "witnessed": True,
        }
    laptop = parsed.get("render_spec")
    if laptop is None:
        return {
            "generation": generation,
            "spec": None,
            "render_source": "laptop",
            "object_parser_revision": None,
            "witnessed": bool(witness),
        }
    retargeted = replace(
        laptop,
        render_generation=UUID(generation["generation_id"]),
        parser_revision=generation["parser_revision"],
        ordering_revision=generation["ordering_revision"],
    )
    return {
        "generation": generation,
        "spec": retargeted,
        "render_source": "laptop",
        "object_parser_revision": laptop.parser_revision,
        "witnessed": bool(witness),
    }


async def _ingest_answer(
    worker: NormalizerWorker,
    *,
    raw_spec: Any,
    parsed: dict[str, Any],
    witness: list[dict[str, Any]],
    refs: list[dict[str, Any]],
    media: dict[str, bytes],
    host_renders: bool,
) -> dict[str, Any]:
    """The normalizer's answer for one live envelope; with no envelope it still names the generation."""
    request: dict[str, Any] = {
        "id": "ingest",
        "provider": raw_spec.provider,
        "session_id": str(raw_spec.session_id),
        "source_epoch": str(raw_spec.source_epoch),
        "epoch_opened_at": parsed["opened_at"].isoformat(),
        "range_kind": raw_spec.range_kind,
        "envelopes": [],
        "media": {},
    }
    if not host_renders:
        return await worker.rebuild(request)
    async with epoch_spool() as spool:
        records = await asyncio.to_thread(spool.add_records, raw_spec.records)
        for media_hash, data in media.items():
            spool.add_media(media_hash, data)
        spool.seal()
        envelope = {
            "range_start": raw_spec.range_start,
            "range_end": raw_spec.range_end,
            "records": records,
            "facts": witness,
            "media": refs,
        }
        return await worker.rebuild({**request, "spool": str(spool.path), "envelopes": [envelope], "media": spool.media})


async def _ingest_media(refs: list[dict[str, Any]], *, owner_id: str | None) -> tuple[list[dict[str, Any]], dict[str, bytes]]:
    """The envelope's media references and bytes, as the normalizer reads them.

    The Machine Agent uploads media before the envelope that names it, so the
    bytes are in the store by now.
    """
    if not refs:
        return [], {}
    if owner_id is None:
        raise LookupError("media needs an owner")
    from zerg.routers.agents_storage_v2 import read_storage_v2_media_bytes

    wire = []
    media: dict[str, bytes] = {}
    for ref in refs:
        wire.append(
            {
                "sha256": ref["media_hash"],
                "source_position": ref["source_position"],
                "ref_key": ref["ref_key"],
                "availability": ref["availability"],
            }
        )
        if ref["availability"] == "available" and ref["media_hash"] not in media:
            _hash, _manifest, data = await read_storage_v2_media_bytes(str(ref["media_hash"]), owner_id=int(owner_id))
            media[str(ref["media_hash"])] = data
    return wire, media


def schedule_host_rebuild(session_id: str) -> None:
    """Fill a host generation that is not served yet, once per session at a time."""
    if session_id in _scheduled:
        # Envelopes keep arriving while a rebuild runs; one more pass covers them.
        _rerun.add(session_id)
        return
    from zerg.services.render_shadow import _worker as sweep_worker
    from zerg.services.render_shadow import rebuild_context

    context = rebuild_context()
    if context is None or sweep_worker is None:
        # Ingest renders at the host only while the sweep runs, so this is a
        # worker that just died; the restarted sweep finds the session.
        logger.warning("host render session=%s not scheduled: normalizer sweep is not running", session_id)
        return

    async def run() -> None:
        try:
            while True:
                _rerun.discard(session_id)
                try:
                    await host_rebuild_session(worker=sweep_worker, session_id=session_id, only_missing=True, **context)
                except HostRenderSkipped as exc:
                    logger.info("host render session=%s skipped: %s", session_id, exc)
                if session_id not in _rerun:
                    break
        except Exception:  # noqa: BLE001 - the sweep retries it
            logger.exception("host render rebuild failed session=%s", session_id)
        finally:
            _scheduled.pop(session_id, None)
            _rerun.discard(session_id)

    _scheduled[session_id] = asyncio.create_task(run())

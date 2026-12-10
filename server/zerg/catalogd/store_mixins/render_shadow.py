"""Host render shadow: the inputs a rebuild needs and the differential it records.

See control-plane `docs/specs/host-normalized-transcripts.md`, Phase 3.
"""

from __future__ import annotations

import json
import time
from collections.abc import Callable
from collections.abc import Iterable
from collections.abc import Iterator
from dataclasses import dataclass
from dataclasses import field
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from typing import Any

from sqlalchemy import and_
from sqlalchemy import func
from sqlalchemy import literal
from sqlalchemy import or_
from sqlalchemy import select
from sqlalchemy import update
from sqlalchemy.dialects.sqlite import insert as sqlite_insert

from zerg.catalogd.models import MediaObject
from zerg.catalogd.models import RawObject
from zerg.catalogd.models import RenderGeneration
from zerg.catalogd.models import RenderObject
from zerg.catalogd.models import RenderShadowEnvelope
from zerg.catalogd.models import SessionMediaRef
from zerg.catalogd.models import SessionProviderFact
from zerg.catalogd.models import SessionTombstone
from zerg.catalogd.models import SourceEpoch
from zerg.catalogd.models import StorageSession
from zerg.catalogd.state_writer import _advance_commit_seq
from zerg.catalogd.store_mixins._common import _read_snapshot
from zerg.catalogd.store_mixins._common import _write_transaction
from zerg.catalogd.store_mixins._common import storage_projectors_for_provider
from zerg.catalogd.store_mixins._storage_render import _promote_generation_if_covering
from zerg.catalogd.store_mixins._storage_render import _recompute_render_generation_projection
from zerg.catalogd.store_mixins._storage_render import _render_order_columns
from zerg.services.derived_witness import DERIVED_WITNESS_PROVIDERS

# One rebuild-inputs page stays under this many JSON bytes, well inside the
# 8 MiB catalogd frame. A session of any size is read as many pages.
MAX_REBUILD_PAGE_BYTES = 4 * 1024 * 1024
# Rows asked for per page; the byte budget may cut a page shorter.
MAX_REBUILD_PAGE_ROWS = 2_000
REBUILD_INPUT_SECTIONS = ("raw_objects", "facts", "render_objects", "media", "checked")
SHADOW_SESSION_COOLDOWN = timedelta(minutes=30)
# Full-scan resync cadence for the incremental candidate cache; tiny DBs
# (unit tests) always run the exact full scan.
SHADOW_CANDIDATE_FULL_RESYNC_SECONDS = 3600.0
SHADOW_CANDIDATE_INCREMENTAL_MIN_SESSIONS = 250
SHADOW_CANDIDATE_WATERMARK_OVERLAP = timedelta(seconds=5)


@dataclass
class _ShadowCandidateCache:
    revision: str | None
    pending: dict[str, tuple[str, int]] = field(default_factory=dict)
    watermark_updated_at: datetime | None = None
    last_full_scan_monotonic: float = 0.0
    session_count_at_scan: int = 0


def _rfc3339(value: object) -> str:
    """A stored time as the RFC 3339 text the engine parses.

    SQLite hands DateTime columns back as naive text ("2026-11-14 17:56:42.158704");
    the catalog writes UTC, so a missing offset means UTC.
    """
    moment = value if isinstance(value, datetime) else datetime.fromisoformat(str(value))
    return (moment.replace(tzinfo=UTC) if moment.tzinfo is None else moment.astimezone(UTC)).isoformat()


SHADOW_OUTCOMES = (
    "match",
    "mismatch",
    "revision_skew",
    "host_rendered",
    "no_witness",
    "raw_only",
    "too_large",
    "media_missing",
    "error",
)
# Outcomes a newer normalizer revision must answer again. An error is retried
# after the cooldown whatever the revision. `revision_skew` means the laptop
# render was made by another parser revision than the host's, so the two are
# not comparable until one of them moves.
# `host_rendered`: the host replaced the laptop render with its own (Phase 4).
# `too_large` too: an epoch over the normalizer's request size is retried when
# the normalizer changes, and sessions recorded too large before rebuild inputs
# were paged are answered again.
REVISION_BOUND_OUTCOMES = ("match", "mismatch", "revision_skew", "host_rendered", "too_large")
# An envelope recorded without a witness before the host derived witnesses
# has no detail; one of a provider the host derives for is answered again.
# Every later no-witness answer for such a provider names its reason, and is
# answered again only by a new normalizer revision.
UNWITNESSED_OUTCOMES = ("no_witness", "raw_only")


def _page(rows: Iterable[dict[str, Any]], key: Callable[[dict[str, Any]], Any], limit: int) -> dict[str, Any]:
    """At most `limit` rows and MAX_REBUILD_PAGE_BYTES, with the key to read the next page from."""
    page: list[dict[str, Any]] = []
    size = 0
    more = False
    for row in rows:
        row_size = len(json.dumps(row, default=str).encode("utf-8")) + 1
        if page and (len(page) >= limit or size + row_size > MAX_REBUILD_PAGE_BYTES):
            more = True
            break
        page.append(row)
        size += row_size
    return {"rows": page, "next": key(page[-1]) if more else None}


class RenderShadowMixin:
    def read_render_rebuild_inputs(self, *, session_id: str) -> dict[str, Any]:
        """The scalar part of a host rebuild's inputs; the lists come from read_render_rebuild_page."""
        raw = RawObject.__table__
        epochs = SourceEpoch.__table__
        sessions = StorageSession.__table__
        with _read_snapshot(self.engine) as connection:
            session = connection.execute(select(sessions).where(sessions.c.session_id == session_id)).mappings().first()
            if session is None:
                return {"found": False}
            epoch_ids = (
                select(raw.c.source_epoch).where(raw.c.session_id == session_id, raw.c.retired_at.is_(None)).distinct().scalar_subquery()
            )
            opened = {
                str(row["source_epoch"]): row["opened_at"]
                for row in connection.execute(
                    select(epochs.c.source_epoch, epochs.c.opened_at).where(epochs.c.source_epoch.in_(epoch_ids))
                ).mappings()
            }
        return {
            "found": True,
            "provider": session["provider"],
            "owner_id": session["owner_id"],
            "current_render_generation": session["current_render_generation"],
            "epoch_opened_at": {key: _rfc3339(value) for key, value in opened.items()},
            "sections": list(REBUILD_INPUT_SECTIONS),
        }

    def read_render_rebuild_page(self, *, session_id: str, section: str, after: Any, limit: int) -> dict[str, Any]:
        """One page of one list of a host rebuild's inputs, in a stable key order.

        Pages are separate snapshots: a row written between two pages is read
        if its key sorts after the cursor, and missed otherwise, as by a
        rebuild that started a moment earlier. The rebuild's coverage check
        decides whether its generation can be served.
        """
        if section not in REBUILD_INPUT_SECTIONS:
            raise ValueError(f"unknown rebuild input section {section!r}")
        limit = max(1, min(int(limit), MAX_REBUILD_PAGE_ROWS))
        with _read_snapshot(self.engine) as connection:
            if section == "raw_objects":
                raw = RawObject.__table__
                query = (
                    select(
                        raw.c.envelope_id,
                        raw.c.tenant_id,
                        raw.c.provider,
                        raw.c.machine_id,
                        raw.c.opaque_source_id,
                        raw.c.source_epoch,
                        raw.c.range_kind,
                        raw.c.provenance_kind,
                        raw.c.range_start,
                        raw.c.range_end,
                        raw.c.object_path,
                        raw.c.object_hash,
                    )
                    .where(raw.c.session_id == session_id, raw.c.retired_at.is_(None))
                    .order_by(raw.c.envelope_id)
                    .limit(limit + 1)
                )
                if after is not None:
                    query = query.where(raw.c.envelope_id > str(after))
                rows = (
                    {key: (int(value) if key in {"range_start", "range_end"} else value) for key, value in row.items()}
                    for row in connection.execute(query).mappings()
                )
                return _page(rows, lambda row: row["envelope_id"], limit)
            if section == "facts":
                facts = SessionProviderFact.__table__
                query = (
                    select(facts.c.id, facts.c.kind, facts.c.at, facts.c.source_epoch, facts.c.source_position, facts.c.payload_json)
                    .where(facts.c.session_id == session_id)
                    .order_by(facts.c.id)
                    .limit(limit + 1)
                )
                if after is not None:
                    query = query.where(facts.c.id > int(after))
                rows = (
                    {
                        "id": int(row["id"]),
                        "kind": row["kind"],
                        "at": _rfc3339(row["at"]),
                        "source_epoch": row["source_epoch"],
                        "source_position": int(row["source_position"]),
                        "payload": json.loads(row["payload_json"]),
                    }
                    for row in connection.execute(query).mappings()
                )
                return _page(rows, lambda row: row["id"], limit)
            if section == "render_objects":
                return _page(self._rebuild_render_rows(connection, session_id, after, limit), lambda row: row["source_envelope_id"], limit)
            if section == "media":
                refs = SessionMediaRef.__table__
                media = MediaObject.__table__
                query = (
                    select(refs.c.id, refs.c.envelope_id, refs.c.media_hash, refs.c.ref_key, media.c.object_path, media.c.state)
                    .select_from(refs.join(media, media.c.media_hash == refs.c.media_hash))
                    .where(refs.c.session_id == session_id, refs.c.retired_at.is_(None))
                    .order_by(refs.c.id)
                    .limit(limit + 1)
                )
                if after is not None:
                    query = query.where(refs.c.id > int(after))
                return _page((dict(row) for row in connection.execute(query).mappings()), lambda row: row["id"], limit)
            shadow = RenderShadowEnvelope.__table__
            query = (
                select(
                    shadow.c.envelope_id, shadow.c.outcome, shadow.c.normalizer_revision, shadow.c.detail.is_not(None).label("explained")
                )
                .where(shadow.c.session_id == session_id)
                .order_by(shadow.c.envelope_id)
                .limit(limit + 1)
            )
            if after is not None:
                query = query.where(shadow.c.envelope_id > str(after))
            rows = (
                {
                    "envelope_id": str(row["envelope_id"]),
                    "outcome": row["outcome"],
                    "revision": row["normalizer_revision"],
                    "explained": bool(row["explained"]),
                }
                for row in connection.execute(query).mappings()
            )
            return _page(rows, lambda row: row["envelope_id"], limit)

    def _rebuild_render_rows(self, connection: Any, session_id: str, after: Any, limit: int) -> Iterator[dict[str, Any]]:
        """Each envelope's laptop render from the current generation, or from
        the newest generation holding one: a generation started by a laptop
        parser bump need not re-render every older envelope."""
        render = RenderObject.__table__
        generations = RenderGeneration.__table__
        sessions = StorageSession.__table__
        current = connection.execute(select(sessions.c.current_render_generation).where(sessions.c.session_id == session_id)).scalar()
        envelope_page = (
            select(render.c.source_envelope_id)
            .where(render.c.session_id == session_id, render.c.retired_at.is_(None))
            .distinct()
            .order_by(render.c.source_envelope_id)
            .limit(limit + 1)
        )
        if after is not None:
            envelope_page = envelope_page.where(render.c.source_envelope_id > str(after))
        chosen: dict[str, dict[str, Any]] = {}
        for row in connection.execute(
            select(
                render.c.source_envelope_id,
                render.c.object_path,
                render.c.object_hash,
                render.c.event_count,
                render.c.render_source,
                func.coalesce(render.c.object_parser_revision, generations.c.parser_revision).label("parser_revision"),
                generations.c.generation_id,
                generations.c.commit_seq,
            )
            .select_from(render.join(generations, generations.c.generation_id == render.c.generation_id))
            .where(
                render.c.session_id == session_id,
                render.c.retired_at.is_(None),
                render.c.source_envelope_id.in_(envelope_page.scalar_subquery()),
            )
        ).mappings():
            key = str(row["source_envelope_id"])
            rank = (row["generation_id"] == current, int(row["commit_seq"]))
            hosts = chosen.setdefault(key, {"_rank": None, "_host_generations": []})["_host_generations"]
            if row["render_source"] == "host":
                hosts.append(str(row["generation_id"]))
            held = chosen[key]
            if held["_rank"] is None or rank > held["_rank"]:
                chosen[key] = {**dict(row), "_rank": rank, "_host_generations": hosts}
        for key in sorted(chosen):
            row = chosen[key]
            yield {
                **{name: value for name, value in row.items() if name not in {"_rank", "_host_generations", "commit_seq"}},
                "host_generations": row["_host_generations"],
            }

    def commit_host_render_objects(
        self,
        *,
        session_id: str,
        generation_id: str,
        parser_revision: str,
        ordering_revision: str,
        objects: tuple[dict[str, Any], ...],
        promote: bool,
    ) -> dict[str, Any]:
        """Seal host-built render objects into a host generation, one per envelope.

        An envelope that already has an object in the generation keeps it when
        it is the same object and has it replaced (the old one retired) when the
        host rebuilt it differently. With `promote`, the generation becomes
        current once it covers the current one's native envelopes. Rebuilding a
        generation that is already current recomputes the session's heads and
        reopens its projectors.
        """
        sessions = StorageSession.__table__
        generations = RenderGeneration.__table__
        render = RenderObject.__table__
        raw = RawObject.__table__
        tombstones = SessionTombstone.__table__
        with _write_transaction(self.engine) as connection:
            if connection.execute(select(tombstones.c.session_id).where(tombstones.c.session_id == session_id)).first() is not None:
                return {"session_deleted": True}
            session = connection.execute(select(sessions).where(sessions.c.session_id == session_id)).mappings().first()
            if session is None:
                return {"not_found": True}
            generation = connection.execute(select(generations).where(generations.c.generation_id == generation_id)).mappings().first()
            if generation is not None and (
                generation["session_id"] != session_id
                or generation["parser_revision"] != parser_revision
                or generation["ordering_revision"] != ordering_revision
                or generation["state"] == "failed"
            ):
                return {"conflict": True, "reason": "generation belongs to another session or revision"}
            if generation is None:
                other = connection.execute(
                    select(generations.c.generation_id).where(
                        generations.c.session_id == session_id,
                        generations.c.parser_revision == parser_revision,
                        generations.c.ordering_revision == ordering_revision,
                    )
                ).first()
                if other is not None:
                    return {"conflict": True, "reason": "another generation holds this session and revision"}
            envelope_ids = {str(item["source_envelope_id"]) for item in objects}
            live = {
                str(value)
                for value in connection.execute(
                    select(raw.c.envelope_id).where(
                        raw.c.session_id == session_id, raw.c.retired_at.is_(None), raw.c.envelope_id.in_(envelope_ids)
                    )
                ).scalars()
            }
            held = {
                str(row["source_envelope_id"]): row
                for row in connection.execute(
                    select(render.c.object_id, render.c.source_envelope_id).where(
                        render.c.generation_id == generation_id,
                        render.c.retired_at.is_(None),
                        render.c.source_envelope_id.in_(envelope_ids),
                    )
                ).mappings()
            }
            # Check every object before writing any, so a conflict commits nothing.
            plan: list[tuple[dict[str, Any], dict[str, Any] | None]] = []
            for item in objects:
                envelope_id = str(item["source_envelope_id"])
                if envelope_id not in live:
                    continue
                previous = held.get(envelope_id)
                if previous is not None and str(previous["object_id"]) == item["object_id"]:
                    continue
                if connection.execute(select(render.c.object_id).where(render.c.object_id == item["object_id"])).first() is not None:
                    # Objects are content-addressed and carry their generation,
                    # so the same id elsewhere means a different envelope.
                    return {"conflict": True, "reason": "render object already belongs to another envelope"}
                plan.append((item, previous))
            commit_time = datetime.now(UTC)
            commit_seq = _advance_commit_seq(connection, commit_time)
            if generation is None:
                connection.execute(
                    generations.insert().values(
                        generation_id=generation_id,
                        session_id=session_id,
                        parser_revision=parser_revision,
                        ordering_revision=ordering_revision,
                        state="pending",
                        source_chain_hash="0" * 64,
                        object_count=0,
                        event_count=0,
                        commit_seq=commit_seq,
                        created_at=commit_time,
                        updated_at=commit_time,
                    )
                )
            for item, previous in plan:
                values = {
                    "object_id": item["object_id"],
                    "object_hash": item["object_hash"],
                    "payload_hash": item["payload_hash"],
                    "object_path": item["object_path"],
                    "uncompressed_size": item["uncompressed_size"],
                    "compressed_size": item["compressed_size"],
                    "event_count": item["event_count"],
                    "user_messages": item["user_messages"],
                    "assistant_messages": item["assistant_messages"],
                    "tool_calls": item["tool_calls"],
                    "abandoned_events": item.get("abandoned_events"),
                    "first_user_message_preview": item["first_user_message_preview"],
                    "first_user_message_title_source": item.get("first_user_message_title_source"),
                    "last_visible_text_preview": item["last_visible_text_preview"],
                    "user_turns": item.get("user_turns"),
                    "turn_tail": item.get("turn_tail"),
                    "semantic_projection_version": item.get("semantic_projection_version", 0),
                    "render_source": item["render_source"],
                    "object_parser_revision": item.get("object_parser_revision") or parser_revision,
                    "first_order_key": item["first_order_key"],
                    "last_order_key": item["last_order_key"],
                    **_render_order_columns(item["first_order_key"], item["last_order_key"]),
                    "commit_seq": commit_seq,
                }
                if previous is not None:
                    # One object per (generation, envelope): the host's
                    # replaces the laptop's in the same row, which also moves
                    # its commit_seq so projectors read the new one.
                    connection.execute(update(render).where(render.c.object_id == previous["object_id"]).values(**values))
                else:
                    connection.execute(
                        render.insert().values(
                            **values,
                            generation_id=generation_id,
                            session_id=session_id,
                            source_envelope_id=str(item["source_envelope_id"]),
                            created_at=commit_time,
                        )
                    )
            written = len(plan)
            was_current = session["current_render_generation"] is not None and str(session["current_render_generation"]) == generation_id
            current = was_current
            if was_current and written:
                _recompute_render_generation_projection(
                    connection, session_id=session_id, generation_id=generation_id, commit_seq=commit_seq, commit_time=commit_time
                )
            elif promote and not was_current:
                current = _promote_generation_if_covering(
                    connection, session_id=session_id, candidate=generation_id, commit_seq=commit_seq, commit_time=commit_time
                )
            if written:
                # An envelope committed raw-only now has its render.
                connection.execute(
                    update(raw)
                    .where(raw.c.envelope_id.in_([str(item["source_envelope_id"]) for item, _previous in plan]))
                    .values(render_state="ready")
                )
            if current and (written or not was_current):
                # The projectors a render feeds, registered as ingest does, so
                # a render that arrived after its raw is indexed too.
                from zerg.catalogd.store_mixins.ingest import _ADVANCE_PROJECTOR_DESIRED_REVISION

                connection.execute(
                    _ADVANCE_PROJECTOR_DESIRED_REVISION,
                    [
                        {"p_projector": projector, "p_session_id": session_id, "p_revision": commit_seq, "p_at": commit_time}
                        for projector in storage_projectors_for_provider(session["provider"])
                    ],
                )
        return {"written": written, "current": current, "promoted": current and not was_current, "commit_seq": str(commit_seq)}

    def list_render_shadow_candidates(self, *, limit: int, revision: str | None = None) -> dict[str, Any]:
        """Sessions with envelopes the shadow has not answered yet, newest first.

        Unanswered means never compared, last compared with an error, or (when
        the caller names its normalizer `revision`) last matched or mismatched
        by another revision.

        A session compared in the last `SHADOW_SESSION_COOLDOWN` waits: each
        comparison rebuilds whole epochs, so rechecking a live session on every
        new envelope would cost the square of its length.

        On large catalogs (1M+ raw objects), scanning the entire raw_objects
        table every 2 s just to return `LIMIT 4` burns hours of CPU per day.
        After one initial full scan per normalizer revision, keep an in-memory
        pending set and incrementally recheck only sessions whose
        `sessions.updated_at` moved since the last watermark plus the top
        non-cooled pending sessions.
        """
        raw = RawObject.__table__
        shadow = RenderShadowEnvelope.__table__
        sessions = StorageSession.__table__
        now_utc = datetime.now(UTC)
        now_mono = time.monotonic()
        cooldown_cutoff = now_utc - SHADOW_SESSION_COOLDOWN

        unanswered_clause = or_(
            shadow.c.envelope_id.is_(None),
            shadow.c.outcome == "error",
            and_(
                literal(revision is not None),
                shadow.c.outcome.in_(REVISION_BOUND_OUTCOMES),
                shadow.c.normalizer_revision != (revision or ""),
            ),
            and_(
                shadow.c.outcome.in_(UNWITNESSED_OUTCOMES),
                shadow.c.provider.in_(DERIVED_WITNESS_PROVIDERS),
                or_(
                    shadow.c.detail.is_(None),
                    and_(literal(revision is not None), shadow.c.normalizer_revision != (revision or "")),
                ),
            ),
        )

        cache: _ShadowCandidateCache | None = getattr(self, "_shadow_candidate_cache", None)
        needs_full_scan = (
            cache is None
            or cache.revision != revision
            or cache.session_count_at_scan < SHADOW_CANDIDATE_INCREMENTAL_MIN_SESSIONS
            or (now_mono - cache.last_full_scan_monotonic) >= SHADOW_CANDIDATE_FULL_RESYNC_SECONDS
            or cache.watermark_updated_at is None
        )

        with _read_snapshot(self.engine) as connection:
            # Omit DISTINCT in SQL: SQLite's planner otherwise scans the entire
            # ix_render_shadow_envelopes_session_id index (219 ms) instead of
            # seeking ix_render_shadow_envelopes_checked_at (3 ms). Python's
            # set comprehension deduplicates the handful of recent rows cheaply.
            recent_ids = {
                str(row[0]) for row in connection.execute(select(shadow.c.session_id).where(shadow.c.checked_at > cooldown_cutoff)).all()
            }

            if needs_full_scan:
                session_count = int(connection.execute(select(func.count()).select_from(sessions)).scalar_one() or 0)
                if session_count < SHADOW_CANDIDATE_INCREMENTAL_MIN_SESSIONS:
                    rows = connection.execute(
                        select(raw.c.session_id, raw.c.provider, func.max(raw.c.commit_seq).label("newest"))
                        .select_from(raw.outerjoin(shadow, shadow.c.envelope_id == raw.c.envelope_id))
                        .where(
                            raw.c.retired_at.is_(None),
                            raw.c.session_id.not_in(recent_ids) if recent_ids else literal(True),
                            unanswered_clause,
                        )
                        .group_by(raw.c.session_id, raw.c.provider)
                        .order_by(func.max(raw.c.commit_seq).desc())
                        .limit(limit)
                    ).all()
                    self._shadow_candidate_cache = None
                    return {"sessions": [{"session_id": row[0], "provider": row[1]} for row in rows]}

                max_updated = connection.execute(select(func.max(sessions.c.updated_at))).scalar_one_or_none()
                all_rows = connection.execute(
                    select(raw.c.session_id, raw.c.provider, func.max(raw.c.commit_seq).label("newest"))
                    .select_from(raw.outerjoin(shadow, shadow.c.envelope_id == raw.c.envelope_id))
                    .where(raw.c.retired_at.is_(None), unanswered_clause)
                    .group_by(raw.c.session_id, raw.c.provider)
                ).all()
                cache = _ShadowCandidateCache(
                    revision=revision,
                    pending={str(row[0]): (str(row[1]), int(row[2] or 0)) for row in all_rows},
                    watermark_updated_at=max_updated,
                    last_full_scan_monotonic=now_mono,
                    session_count_at_scan=session_count,
                )
                self._shadow_candidate_cache = cache
            else:
                assert cache is not None and cache.watermark_updated_at is not None
                since = cache.watermark_updated_at - SHADOW_CANDIDATE_WATERMARK_OVERLAP
                updated_rows = connection.execute(
                    select(sessions.c.session_id, sessions.c.updated_at).where(sessions.c.updated_at >= since)
                ).all()
                recheck_ids = {str(row[0]) for row in updated_rows}
                for _sid, updated_at in updated_rows:
                    if updated_at is not None and updated_at > cache.watermark_updated_at:
                        cache.watermark_updated_at = updated_at

                # Verify the highest-priority non-cooled pending sessions so
                # already-answered sessions drop out immediately without a full scan.
                eligible_pending = sorted(
                    ((sid, seq) for sid, (_prov, seq) in cache.pending.items() if sid not in recent_ids),
                    key=lambda item: item[1],
                    reverse=True,
                )
                for sid, _seq in eligible_pending[: max(limit * 4, 16)]:
                    recheck_ids.add(sid)

                if recheck_ids:
                    verified = connection.execute(
                        select(raw.c.session_id, raw.c.provider, func.max(raw.c.commit_seq).label("newest"))
                        .select_from(raw.outerjoin(shadow, shadow.c.envelope_id == raw.c.envelope_id))
                        .where(
                            raw.c.session_id.in_(recheck_ids),
                            raw.c.retired_at.is_(None),
                            unanswered_clause,
                        )
                        .group_by(raw.c.session_id, raw.c.provider)
                    ).all()
                    still_pending = {str(row[0]): (str(row[1]), int(row[2] or 0)) for row in verified}
                    for sid in recheck_ids:
                        if sid in still_pending:
                            cache.pending[sid] = still_pending[sid]
                        else:
                            cache.pending.pop(sid, None)

        eligible = [(sid, prov, seq) for sid, (prov, seq) in cache.pending.items() if sid not in recent_ids]
        eligible.sort(key=lambda item: item[2], reverse=True)
        return {"sessions": [{"session_id": sid, "provider": prov} for sid, prov, _seq in eligible[:limit]]}

    def record_render_shadow(self, *, results: tuple[dict[str, Any], ...]) -> dict[str, Any]:
        if not results:
            return {"recorded": 0}
        table = RenderShadowEnvelope.__table__
        now = datetime.now(UTC)
        rows = [
            {
                "envelope_id": str(item["envelope_id"]),
                "session_id": str(item["session_id"]),
                "provider": str(item["provider"]),
                "source_epoch": str(item["source_epoch"]),
                "range_start": int(item["range_start"]),
                "outcome": str(item["outcome"]),
                "detail": (str(item["detail"])[:4_000] if item.get("detail") is not None else None),
                "normalizer_revision": str(item["normalizer_revision"]),
                "elapsed_us": int(item["elapsed_us"]) if item.get("elapsed_us") is not None else None,
                "checked_at": now,
            }
            for item in results
        ]
        statement = sqlite_insert(table)
        statement = statement.on_conflict_do_update(
            index_elements=["envelope_id"],
            set_={name: statement.excluded[name] for name in ("outcome", "detail", "normalizer_revision", "elapsed_us", "checked_at")},
        )
        tombstones = SessionTombstone.__table__
        with _write_transaction(self.engine) as connection:
            # A session deleted while the sweep compared it keeps no shadow rows:
            # their details quote transcript text.
            deleted = {
                str(value)
                for value in connection.execute(
                    select(tombstones.c.session_id).where(tombstones.c.session_id.in_({row["session_id"] for row in rows}))
                ).scalars()
            }
            rows = [row for row in rows if row["session_id"] not in deleted]
            if rows:
                connection.execute(statement, rows)
        return {"recorded": len(rows)}

    def render_shadow_summary(self, *, sample: int = 20) -> dict[str, Any]:
        shadow = RenderShadowEnvelope.__table__
        raw = RawObject.__table__
        # Only envelopes still stored: a replaced source epoch retires its raw
        # objects, and its old comparisons say nothing about what is served.
        table = (
            select(shadow)
            .where(shadow.c.envelope_id.in_(select(raw.c.envelope_id).where(raw.c.retired_at.is_(None))))
            .subquery("live_shadow")
        )
        with _read_snapshot(self.engine) as connection:
            counts = connection.execute(
                select(table.c.provider, table.c.outcome, func.count(), func.count(func.distinct(table.c.session_id)))
                .group_by(table.c.provider, table.c.outcome)
                .order_by(table.c.provider, table.c.outcome)
            ).all()
            elapsed = connection.execute(
                select(table.c.provider, func.max(table.c.elapsed_us), func.avg(table.c.elapsed_us)).group_by(table.c.provider)
            ).all()
            samples = (
                connection.execute(
                    select(table)
                    .where(table.c.outcome.in_(("mismatch", "revision_skew", "media_missing", "error")))
                    .order_by(table.c.checked_at.desc())
                    .limit(sample)
                )
                .mappings()
                .all()
            )
        return {
            "counts": [{"provider": row[0], "outcome": row[1], "envelopes": int(row[2]), "sessions": int(row[3])} for row in counts],
            "elapsed_us": [{"provider": row[0], "max": int(row[1] or 0), "mean": int(row[2] or 0)} for row in elapsed],
            "samples": [
                {
                    **{key: value for key, value in row.items() if key != "checked_at"},
                    "checked_at": _rfc3339(row["checked_at"]) if row["checked_at"] else None,
                }
                for row in samples
            ],
        }

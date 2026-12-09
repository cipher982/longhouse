"""CatalogStore: machine heartbeats, session runtime reports, and machine directory reads."""

from __future__ import annotations

import json
import logging
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from types import SimpleNamespace
from typing import Any
from uuid import UUID

from sqlalchemy import and_
from sqlalchemy import func
from sqlalchemy import insert
from sqlalchemy import or_
from sqlalchemy import select
from sqlalchemy import union
from sqlalchemy import update
from sqlalchemy.orm import Session

from zerg.catalogd.fact_reducer import MAX_REDUCER_FACTS
from zerg.catalogd.fact_reducer import ReducerResult
from zerg.catalogd.fact_reducer import _advance_commit_seq
from zerg.catalogd.fact_reducer import _current_commit_seq
from zerg.catalogd.fact_reducer import reduce_fact_batch_setwise
from zerg.catalogd.models import SessionProviderFact
from zerg.catalogd.models import StorageSession
from zerg.catalogd.state_writer import apply_state_from_facts

# store.py imports this module after defining these, at its end.
from zerg.catalogd.store import _MACHINE_HEALTH_QUERY_FIELDS
from zerg.catalogd.store import MACHINE_ENROLLMENT_LIMIT
from zerg.catalogd.store import MACHINE_HEALTH_LIMIT
from zerg.catalogd.store import PreparedHeartbeatEvidence
from zerg.catalogd.store import _apply_shadow_parity
from zerg.catalogd.store import _apply_shadow_reducer
from zerg.catalogd.store import _as_aware_utc
from zerg.catalogd.store import _decode_json_object
from zerg.catalogd.store import _encode_datetime
from zerg.catalogd.store import _heartbeat_request_sha256
from zerg.catalogd.store import _machine_health_heartbeat_dto
from zerg.catalogd.store import _read_snapshot
from zerg.catalogd.store import _runtime_activity_facts
from zerg.catalogd.store import _runtime_delegation_facts
from zerg.catalogd.store import _runtime_meta_facts
from zerg.catalogd.store import _settle_console_turns_from_runtime
from zerg.catalogd.store import _StageTimer
from zerg.catalogd.store import _write_transaction
from zerg.catalogd.store import prepare_heartbeat_evidence
from zerg.models.live_store import LiveConsoleTurn
from zerg.models.live_store import LiveDeviceToken
from zerg.models.live_store import LiveHeartbeatStamp
from zerg.models.live_store import LiveSession
from zerg.models.live_store import LiveSessionCatalog
from zerg.models.live_store import LiveSessionThread
from zerg.models.live_store import LiveSessionThreadAlias
from zerg.models.live_store import LiveTimelineCard
from zerg.services.workspace_suggestion_projection import WORKSPACE_CANDIDATE_MAX_PAGES
from zerg.services.workspace_suggestion_projection import WORKSPACE_CANDIDATE_PAGE_SIZE
from zerg.services.workspace_suggestion_projection import WorkspaceSessionFacts
from zerg.services.workspace_suggestion_projection import rank_human_workspace_candidates

# Rows per retention transaction. Each cleared or deleted stamp frees its
# overflow pages, about 100 ms a row on a fresh process on cube (first pass
# after the 2026-12-09 19:04 deploy: 13 raw clears took 1.4 s), so 500 could
# hold the single writer for most of a minute. Maintenance loops up to
# _HEARTBEAT_PRUNE_MAX_BATCHES of these per 30 s tick, with live writes between
# them: 500 rows a tick against about 460 new stamps an hour.
HEARTBEAT_PRUNE_BATCH = 25
# How far behind each cutoff a clear pass looks. Maintenance runs every 30 s, so
# a row crosses a cutoff and is cleared within a tick or two; the window only
# has to cover a catalogd that was down or too busy to run maintenance. It was a
# whole day: about 7,300 stamps read per clear per tick to find the one or two
# that crossed, which a warm page cache answers in 20 ms but a fresh process on
# cube's shared btrfs answered in 25 s to 5 min, holding the single writer the
# whole time (david010, 2026-12-06 to 12-09: 46 holds over 5 s, the longest
# 317 s, almost all within minutes of a deploy, while every send timed out).
HEARTBEAT_CLEAR_WINDOW = timedelta(minutes=20)


# Recent sessions searched for usage facts; a model last used further back
# than this many sessions is not "recent" for a picker.
_MODEL_HISTORY_SESSION_CAP = 100
# Usage facts read per session, newest first. A Claude session writes one per
# step, so reading all of them parsed 76k JSON payloads on david010 (3.2 s) and
# the picker timed out. The newest few still catch a mid-session model switch.
_MODEL_HISTORY_FACTS_PER_SESSION = 20


def _ranked_model_history(used: list[tuple[str, datetime, str]], *, device_id: str, limit: int) -> list[dict[str, Any]]:
    """Newest use per model id (case-insensitive), this machine's first."""

    newest: dict[str, tuple[str, datetime, str]] = {}
    local_newest: dict[str, datetime] = {}
    for model, last_at, used_on in used:
        # Claude stamps its own synthetic messages "<synthetic>"; no CLI takes that as a model.
        if not isinstance(model, str) or not model.strip() or model.strip().startswith("<") or last_at is None:
            continue
        key = model.strip().casefold()
        if key not in newest or last_at > newest[key][1]:
            newest[key] = (model.strip(), last_at, used_on)
        if used_on == device_id and (key not in local_newest or last_at > local_newest[key]):
            local_newest[key] = last_at
    ranked = sorted(
        newest.items(),
        key=lambda item: (item[0] not in local_newest, -(local_newest.get(item[0]) or item[1][1]).timestamp()),
    )
    return [
        {
            "model": model,
            "last_used_at": _encode_datetime(local_newest.get(key) or last_at),
            "device_id": device_id if key in local_newest else used_on,
        }
        for key, (model, last_at, used_on) in ranked[:limit]
    ]


def _owned_machine_devices(owner_id: int, *, include_tokenless: bool, device_id: str | None = None):
    """Device ids that belong to the owner: a live device token, or, with
    ``include_tokenless`` (auth disabled, so one owner and no tokens), any
    device that has sent a heartbeat."""
    token = LiveDeviceToken.__table__
    devices = select(token.c.device_id).where(token.c.owner_id == owner_id, token.c.revoked_at.is_(None))
    if device_id is not None:
        devices = devices.where(token.c.device_id == device_id)
    if not include_tokenless:
        return devices.distinct()
    stamp = LiveHeartbeatStamp.__table__
    reporting = select(stamp.c.device_id)
    if device_id is not None:
        reporting = reporting.where(stamp.c.device_id == device_id)
    return union(devices, reporting)


class MachinesMixin:
    def apply_machine_heartbeat(
        self,
        *,
        heartbeat: dict[str, Any],
        managed_leases: list[dict[str, Any]],
        managed_leases_present: bool,
        owner_id: int | None,
        machine_evidence: dict[str, Any] | None = None,
        prepared_evidence: PreparedHeartbeatEvidence | None = None,
    ) -> dict[str, Any]:
        """Atomically persist and reconcile one hosted Machine Agent heartbeat.

        ``prepared_evidence`` is ``machine_evidence`` already run through
        ``prepare_heartbeat_evidence``; catalogd does that off the writer
        thread. Without it the evidence is prepared here, still outside the
        write transaction.

        Stage-timed because knowing this call is slow was not enough to act on.
        catalogd's writer instrumentation showed it holding the single writer for
        ~900ms with zero queue wait -- the cost is inside here, not in waiting to
        get here -- but "inside here" spans a replay lookup, a retention delete,
        two shadow projections and a commit. The breakdown is what says which.
        """

        from zerg.services.live_session_state import mark_missing_live_sessions
        from zerg.services.live_session_state import upsert_live_sessions_from_managed_leases
        from zerg.services.managed_control_state import live_attachment_state_map
        from zerg.services.managed_control_state import live_run_owner_map
        from zerg.services.managed_control_state import mark_missing_live_control_leases
        from zerg.services.managed_control_state import upsert_live_control_leases

        device_id = str(heartbeat["device_id"])
        received_at = heartbeat["received_at"]
        assert isinstance(received_at, datetime)
        request_sha256 = _heartbeat_request_sha256(
            heartbeat=heartbeat,
            managed_leases=managed_leases,
            managed_leases_present=managed_leases_present,
            owner_id=owner_id,
        )
        evidence = prepared_evidence if prepared_evidence is not None else prepare_heartbeat_evidence(machine_evidence)
        stamp = LiveHeartbeatStamp.__table__
        timer = _StageTimer("apply_machine_heartbeat")
        with _write_transaction(self.engine) as connection:
            replay = (
                connection.execute(
                    select(stamp)
                    .where(stamp.c.device_id == device_id, stamp.c.received_at == received_at)
                    .order_by(stamp.c.id.desc())
                    .limit(1)
                )
                .mappings()
                .first()
            )
            timer.mark("replay_lookup")
            if replay is not None:
                if replay["request_sha256"] != request_sha256:
                    return {
                        "idempotency_conflict": True,
                        "commit_seq": str(_current_commit_seq(connection)),
                    }
                stored_result = _decode_json_object(replay["catalog_result_json"])
                if not isinstance(stored_result, dict):
                    raise RuntimeError("heartbeat replay receipt is incomplete")
                return {**stored_result, "exact_replay": True}

            incoming_digest = str(heartbeat.get("sessions_digest") or "").strip() or None
            previous_sessions_digest: str | None = None
            if managed_leases_present and incoming_digest is not None:
                previous = connection.execute(
                    select(stamp.c.sessions_digest)
                    .where(stamp.c.device_id == device_id)
                    .order_by(stamp.c.received_at.desc(), stamp.c.id.desc())
                    .limit(1)
                ).scalar_one_or_none()
                previous_sessions_digest = str(previous or "").strip() or None

            timer.mark("previous_digest")
            stamp_id = connection.execute(
                insert(stamp).values(**heartbeat, request_sha256=request_sha256).returning(stamp.c.id)
            ).scalar_one()
            timer.mark("stamp_insert")

            lease_objects = [SimpleNamespace(**lease) for lease in managed_leases]
            touched: set[UUID] = set()
            orm = Session(bind=connection, join_transaction_mode="rollback_only", expire_on_commit=False)
            try:
                if lease_objects:
                    # One freshness read decides which unchanged leases still
                    # need their attachment restamped, so the pass costs what
                    # changed instead of what the machine holds. Lease counts
                    # and the changed subset are annotated because "lease
                    # reconcile was slow" is unactionable without them: 1,621
                    # leases on one Mac and 6,862 on the factory machine turned
                    # that stage into a multi-second writer hold.
                    lease_stats: dict[str, int] = {}
                    lease_session_ids = [str(lease.session_id) for lease in lease_objects if lease.session_id is not None]
                    attachment_state = live_attachment_state_map(orm, lease_session_ids)
                    session_owners = live_run_owner_map(orm, lease_session_ids)
                    timer.mark("lease_freshness")
                    accepted_session_ids = upsert_live_control_leases(
                        orm,
                        lease_objects,
                        device_id=device_id,
                        received_at=received_at,
                        attachment_state=attachment_state,
                        session_owners=session_owners,
                        stats=lease_stats,
                    )
                    timer.mark("lease_upsert")
                    touched.update(accepted_session_ids)
                    touched.update(
                        upsert_live_sessions_from_managed_leases(
                            orm,
                            [lease for lease in lease_objects if lease.session_id in accepted_session_ids],
                            device_id=device_id,
                            owner_id=owner_id,
                            received_at=received_at,
                            stats=lease_stats,
                        )
                    )
                    timer.mark("lease_sessions")
                    timer.annotate(**lease_stats)
                if managed_leases_present:
                    missing_session_ids = mark_missing_live_control_leases(
                        orm,
                        lease_objects,
                        device_id=device_id,
                        received_at=received_at,
                    )
                    timer.mark("lease_missing")
                    timer.annotate(leases_missing=len(missing_session_ids))
                    touched.update(missing_session_ids)
                    touched.update(
                        mark_missing_live_sessions(
                            orm,
                            missing_session_ids,
                            device_id=device_id,
                            received_at=received_at,
                        )
                    )
                    timer.mark("lease_sessions_missing")
                # The catalog connection owns the heartbeat transaction. Flush
                # the ORM unit without releasing a nested savepoint so lease
                # reconciliation, state projection, and the final stamp update
                # commit together.
                orm.flush()
            except BaseException:
                orm.rollback()
                raise
            finally:
                orm.close()
            # The lease stages above carry their own marks now, so what is left
            # here is the flush that writes the reconciled rows.
            timer.mark("lease_flush")

            commit_seq = _advance_commit_seq(connection, received_at)
            timer.mark("advance_commit_seq")
            shadow_reducer = _apply_shadow_reducer(
                connection,
                heartbeat=heartbeat,
                evidence=evidence,
                received_at=received_at,
                commit_seq=commit_seq,
            )
            timer.mark("shadow_reducer")
            shadow_parity, next_shadow_parity_delta_count = _apply_shadow_parity(
                connection,
                heartbeat=heartbeat,
                evidence=evidence,
                managed_leases_present=managed_leases_present,
                received_at=received_at,
                commit_seq=commit_seq,
                known_delta_count=self._shadow_parity_delta_count,
            )
            timer.mark("shadow_parity")
            result = {
                "previous_sessions_digest": previous_sessions_digest,
                "commit_seq": str(commit_seq),
                "touched_session_ids": sorted(str(session_id) for session_id in touched),
                "exact_replay": False,
                "shadow_reducer": shadow_reducer,
                "shadow_parity": shadow_parity,
            }
            connection.execute(
                update(stamp)
                .where(stamp.c.id == stamp_id)
                .values(catalog_result_json=json.dumps(result, sort_keys=True, separators=(",", ":")))
            )
            timer.mark("result_update")
        # The gap between the marks and the total is the transaction commit.
        timer.log_if_slow()
        self._shadow_parity_delta_count = next_shadow_parity_delta_count
        return result

    def prune_heartbeat_stamps(self, *, now: datetime | None = None, batch_size: int = HEARTBEAT_PRUNE_BATCH) -> dict[str, int]:
        """Retention for heartbeat stamps, run from catalogd maintenance and never inside a heartbeat.

        Every step is bounded per call, and none depends on process state:

        - the 7-day delete takes at most ``batch_size`` rows;
        - the raw_json and catalog_result_json clears read only the
          ``HEARTBEAT_CLEAR_WINDOW`` before their cutoffs, by index. Both
          columns are set only at insert and ``received_at`` is the host's own
          clock, so a pass that ran in that window already cleared anything
          older.

        It used to keep the floor in memory, so the first pass after each
        restart read all ~264k stamps under the writer (11 s to 7 min on
        david010, 2026-11-16/17); then a one-day window, which still read
        ~7,300 stamps per clear and held the writer for minutes after a
        restart. Rows from a catalogd outage longer than the window keep their
        columns until the 7-day delete, which costs bytes, not correctness.
        """

        now = now or datetime.now(UTC)
        stamp = LiveHeartbeatStamp.__table__
        retention_cutoff = now - timedelta(days=7)
        raw_cutoff = now - timedelta(hours=1)
        raw_floor = raw_cutoff - HEARTBEAT_CLEAR_WINDOW
        result_cutoff = now - timedelta(hours=24)
        result_floor = result_cutoff - HEARTBEAT_CLEAR_WINDOW
        timer = _StageTimer("prune_heartbeat_stamps")
        with _write_transaction(self.engine) as connection:
            expired_ids = select(stamp.c.id).where(stamp.c.received_at < retention_cutoff).limit(batch_size)
            deleted = connection.execute(stamp.delete().where(stamp.c.id.in_(expired_ids))).rowcount or 0
            timer.mark("delete")
            raw_ids = (
                select(stamp.c.id)
                .where(stamp.c.received_at >= raw_floor, stamp.c.received_at < raw_cutoff, stamp.c.raw_json.is_not(None))
                .limit(batch_size)
            )
            cleared = connection.execute(update(stamp).where(stamp.c.id.in_(raw_ids)).values(raw_json=None)).rowcount or 0
            timer.mark("raw_clear")
            result_ids = (
                select(stamp.c.id)
                .where(
                    stamp.c.received_at >= result_floor,
                    stamp.c.received_at < result_cutoff,
                    stamp.c.catalog_result_json.is_not(None),
                )
                .limit(batch_size)
            )
            result_cleared = (
                connection.execute(update(stamp).where(stamp.c.id.in_(result_ids)).values(catalog_result_json=None)).rowcount or 0
            )
            timer.mark("result_clear")
        timer.annotate(deleted=int(deleted), raw_cleared=int(cleared), result_cleared=int(result_cleared))
        timer.log_if_slow()
        backlog = deleted >= batch_size or cleared >= batch_size or result_cleared >= batch_size
        return {"deleted": int(deleted), "raw_cleared": int(cleared), "backlog": int(backlog)}

    def apply_session_runtime(self, *, events: list[Any]) -> dict[str, Any]:
        """Atomically reduce one ordered runtime batch with bounded fact folds."""

        from zerg.services.session_runtime import ingest_live_runtime_events

        observed_at = datetime.now(UTC)
        with _write_transaction(self.engine) as connection:
            orm = Session(bind=connection, join_transaction_mode="create_savepoint", expire_on_commit=False)
            try:
                result = ingest_live_runtime_events(orm, events)
                for event in events:
                    # Binding aliases are an idempotent graph side effect, not a
                    # runtime-state mutation. A valid binding can leave the
                    # reducer snapshot unchanged and still must be persisted so
                    # the next Console turn can resume the provider thread.
                    if event.kind == "binding_signal":
                        provider_session_id = str((event.payload or {}).get("provider_session_id") or "").strip()
                        source_path = str((event.payload or {}).get("source_path") or "").strip()
                        if provider_session_id and event.session_id is not None:
                            catalog = orm.get(LiveSessionCatalog, str(event.session_id))
                            thread_id = str(event.thread_id or (catalog.primary_thread_id if catalog is not None else ""))
                            if not thread_id:
                                continue
                            # Query without thread_id: the routing index makes
                            # (provider, alias_value) unique per native id, so a
                            # row on another thread is a conflict, not an insert.
                            alias = (
                                orm.query(LiveSessionThreadAlias)
                                .filter(
                                    LiveSessionThreadAlias.provider == event.provider,
                                    LiveSessionThreadAlias.alias_kind == "provider_session_id",
                                    LiveSessionThreadAlias.alias_value == provider_session_id,
                                )
                                .order_by(LiveSessionThreadAlias.id.asc())
                                .first()
                            )
                            if alias is None:
                                orm.add(
                                    LiveSessionThreadAlias(
                                        thread_id=thread_id,
                                        provider=event.provider,
                                        alias_kind="provider_session_id",
                                        alias_value=provider_session_id,
                                        first_seen_at=event.occurred_at or observed_at,
                                        last_seen_at=event.occurred_at or observed_at,
                                    )
                                )
                            elif alias.thread_id == thread_id:
                                alias.last_seen_at = event.occurred_at or observed_at
                            else:
                                # Existing thread keeps the native id; crashing
                                # the runtime batch would retry forever.
                                logging.getLogger(__name__).warning(
                                    "Provider session binding conflict in live catalog: "
                                    "provider=%s provider_session_id=%s existing_thread_id=%s requested_thread_id=%s",
                                    event.provider,
                                    provider_session_id,
                                    alias.thread_id,
                                    thread_id,
                                )
                            if source_path:
                                source_alias = (
                                    orm.query(LiveSessionThreadAlias)
                                    .filter(
                                        LiveSessionThreadAlias.thread_id == thread_id,
                                        LiveSessionThreadAlias.provider == event.provider,
                                        LiveSessionThreadAlias.alias_kind == "source_path",
                                        LiveSessionThreadAlias.alias_value == source_path,
                                    )
                                    .first()
                                )
                                if source_alias is None:
                                    orm.add(
                                        LiveSessionThreadAlias(
                                            thread_id=thread_id,
                                            provider=event.provider,
                                            alias_kind="source_path",
                                            alias_value=source_path,
                                            first_seen_at=event.occurred_at or observed_at,
                                            last_seen_at=event.occurred_at or observed_at,
                                        )
                                    )
                                else:
                                    source_alias.last_seen_at = event.occurred_at or observed_at
                console_next_turns = _settle_console_turns_from_runtime(orm, events, observed_at=observed_at)
                for event in sorted(events, key=lambda item: _as_aware_utc(item.occurred_at) or observed_at):
                    if event.session_id is None:
                        continue
                    payload = event.payload or {}
                    if not isinstance(payload, dict):
                        continue
                    session_id_str = str(event.session_id)
                    new_cwd = str(payload.get("cwd") or "").strip()[:1024]
                    new_branch = str(payload.get("git_branch") or "").strip()[:255]
                    if new_cwd or new_branch:
                        catalog = orm.get(LiveSessionCatalog, session_id_str)
                        card = orm.get(LiveTimelineCard, session_id_str)
                        if new_cwd:
                            if catalog is not None and catalog.cwd != new_cwd:
                                catalog.cwd = new_cwd
                            if card is not None and card.cwd != new_cwd:
                                card.cwd = new_cwd
                        if new_branch and catalog is not None and catalog.git_branch != new_branch:
                            catalog.git_branch = new_branch
                        if payload.get("hook_event_name") == "CwdChanged" or new_branch:
                            storage_values: dict[str, Any] = {}
                            if new_cwd and payload.get("hook_event_name") == "CwdChanged":
                                storage_values["cwd"] = new_cwd
                            if new_branch:
                                storage_values["git_branch"] = new_branch
                            if storage_values:
                                orm.query(StorageSession).filter(StorageSession.session_id == session_id_str).update(
                                    storage_values,
                                    synchronize_session=False,
                                )
                orm.commit()
            except BaseException:
                orm.rollback()
                raise
            finally:
                orm.close()
            commit_seq = _advance_commit_seq(connection, observed_at)
            updated_runtime_keys = set(result.updated_runtime_keys)
            activity_facts = _runtime_activity_facts(
                connection,
                events=events,
                updated_runtime_keys=updated_runtime_keys,
            )
            delegation_facts = _runtime_delegation_facts(
                connection,
                events=events,
            )
            meta_facts = _runtime_meta_facts(
                connection,
                events=events,
            )
            all_facts = [*activity_facts, *delegation_facts, *meta_facts]
            reduced_parts = [
                reduce_fact_batch_setwise(
                    connection,
                    all_facts[start : start + MAX_REDUCER_FACTS],
                    received_at=observed_at,
                    commit_seq_override=commit_seq,
                )
                for start in range(0, len(all_facts), MAX_REDUCER_FACTS)
            ]
            reduced = ReducerResult(
                commit_seq=commit_seq,
                changed_heads=sum(part.changed_heads for part in reduced_parts),
                duplicates=sum(part.duplicates for part in reduced_parts),
                stale=sum(part.stale for part in reduced_parts),
                conflicts=sum(part.conflicts for part in reduced_parts),
            )
            event_session_ids = sorted({str(event.session_id) for event in events if event.session_id is not None})
            runtime_asserted: dict[str, datetime] = {}
            if event_session_ids:
                from zerg.models.live_store import LiveRuntimeState

                for row in connection.execute(
                    select(LiveRuntimeState.session_id, LiveRuntimeState.last_asserted_at).where(
                        LiveRuntimeState.session_id.in_(event_session_ids),
                        LiveRuntimeState.last_asserted_at.is_not(None),
                    )
                ).all():
                    asserted = _as_aware_utc(row.last_asserted_at)
                    if asserted is not None:
                        sid = str(row.session_id)
                        prev = runtime_asserted.get(sid)
                        if prev is None or asserted > prev:
                            runtime_asserted[sid] = asserted
            if all_facts or runtime_asserted:
                try:
                    with connection.begin_nested():
                        apply_state_from_facts(
                            connection,
                            all_facts,
                            received_at=observed_at,
                            commit_seq=commit_seq,
                            runtime_asserted_by_session=runtime_asserted,
                        )
                except Exception:
                    logging.getLogger(__name__).warning("state_writer shadow mirror failed during runtime apply", exc_info=True)
            return {
                **result.model_dump(mode="json"),
                "commit_seq": str(commit_seq),
                "console_next_turns": console_next_turns,
                "activity_facts": {
                    "changed_heads": reduced.changed_heads,
                    "duplicates": reduced.duplicates,
                    "stale": reduced.stale,
                    "conflicts": reduced.conflicts,
                },
                # Only the delegation-specific number: the reduction counters
                # above already describe this batch as a whole, and copying
                # them here would read as if they were delegation's own.
                "delegation_facts": {"promoted": len(delegation_facts)},
            }

    def set_device_automation(
        self,
        *,
        owner_id: int,
        device_id: str,
        automation: bool,
        observed_at: datetime,
    ) -> dict[str, Any]:
        """Mark one owner's machine credentials as automation, and backfill.

        docs/specs/automation-machine-credentials.md: the credential fills an
        absent ``launch_actor`` and never overwrites recorded provenance, at
        ingest and here alike. Turning the flag off clears only the flag; no
        history is guessed back to visible.
        """

        token_table = LiveDeviceToken.__table__
        storage = StorageSession.__table__
        catalog = LiveSessionCatalog.__table__
        card = LiveTimelineCard.__table__
        thread = LiveSessionThread.__table__
        with _write_transaction(self.engine) as connection:
            tokens = connection.execute(
                update(token_table)
                .where(
                    token_table.c.owner_id == owner_id,
                    token_table.c.device_id == device_id,
                    token_table.c.revoked_at.is_(None),
                )
                .values(automation=automation)
            ).rowcount
            if not tokens:
                return {
                    "found": False,
                    "tokens_updated": 0,
                    "reclassified": [],
                    "sessions": [],
                    "commit_seq": str(_current_commit_seq(connection)),
                }
            if not automation:
                return {
                    "found": True,
                    "tokens_updated": int(tokens),
                    "reclassified": [],
                    "sessions": [],
                    "commit_seq": str(_advance_commit_seq(connection, observed_at)),
                }
            # Candidates: this owner's sessions from this machine with no launch
            # provenance, not Console, in storage and (when present) the live
            # catalog alike. A live row that recorded provenance wins.
            live_declared = select(catalog.c.session_id).where(
                or_(
                    catalog.c.launch_actor.isnot(None),
                    func.coalesce(catalog.c.origin_kind, "") == "console",
                    catalog.c.last_console_result_at.isnot(None),
                )
            )
            session_ids = [
                str(value)
                for value in connection.execute(
                    select(storage.c.session_id).where(
                        storage.c.machine_id == device_id,
                        storage.c.owner_id == str(owner_id),
                        storage.c.launch_actor.is_(None),
                        func.coalesce(storage.c.origin_kind, "") != "console",
                        storage.c.session_id.notin_(live_declared),
                    )
                ).scalars()
            ]
            # Sessions known only to the live catalog (no archived row yet)
            # belong to the same machine history.
            live_only = LiveSession.__table__
            session_ids += [
                str(value)
                for value in connection.execute(
                    select(catalog.c.session_id).where(
                        catalog.c.device_id == device_id,
                        catalog.c.launch_actor.is_(None),
                        func.coalesce(catalog.c.origin_kind, "") != "console",
                        catalog.c.last_console_result_at.is_(None),
                        catalog.c.session_id.in_(select(live_only.c.session_id).where(live_only.c.owner_id == str(owner_id))),
                        catalog.c.session_id.notin_(select(storage.c.session_id)),
                    )
                ).scalars()
            ]
            commit_seq = _advance_commit_seq(connection, observed_at)
            for start in range(0, len(session_ids), 500):
                chunk = session_ids[start : start + 500]
                connection.execute(
                    update(storage)
                    .where(storage.c.session_id.in_(chunk))
                    .values(launch_actor="automation", hidden_from_default_timeline=1, commit_seq=commit_seq, updated_at=observed_at)
                )
                for table in (catalog, card):
                    connection.execute(
                        update(table)
                        .where(table.c.session_id.in_(chunk), table.c.launch_actor.is_(None))
                        .values(launch_actor="automation", hidden_from_default_timeline=1, updated_at=observed_at)
                    )
                connection.execute(
                    update(thread)
                    .where(thread.c.session_id.in_(chunk), thread.c.is_primary == 1)
                    .values(hidden_from_default_timeline=1, updated_at=observed_at)
                )
            # Every automation row from this machine, not only this call's
            # fills, so a rerun re-mirrors searchd after a partial failure.
            mirror = (
                connection.execute(
                    select(storage.c.session_id, storage.c.user_hidden_from_timeline).where(
                        storage.c.machine_id == device_id,
                        storage.c.owner_id == str(owner_id),
                        storage.c.launch_actor == "automation",
                    )
                )
                .mappings()
                .all()
            )
        return {
            "found": True,
            "tokens_updated": int(tokens),
            "reclassified": session_ids,
            "sessions": [
                {
                    "session_id": str(row["session_id"]),
                    "user_hidden_from_timeline": bool(row["user_hidden_from_timeline"]),
                }
                for row in mirror
            ],
            "commit_seq": str(commit_seq),
        }

    def list_machine_enrollments(self, *, owner_id: int, include_tokenless: bool = False) -> dict[str, Any]:
        """The owner's machines: devices with a live credential that have run a Machine Agent.

        A device token is also how services (Sauron, Pepper, the canary) call the
        API, and those never heartbeat, so a credential alone does not make a
        machine. ``last_seen_at`` is the newest retained heartbeat: the token's
        own ``last_used_at`` is not stamped on the agents path and says nothing
        about when the machine was last up. ``include_tokenless`` (auth disabled:
        one owner, no device tokens) also counts every device that heartbeats.
        """
        observed_at = datetime.now(UTC)
        stamp = LiveHeartbeatStamp.__table__
        devices = _owned_machine_devices(owner_id, include_tokenless=include_tokenless).subquery("enrolled_devices")
        # One index probe per device on (device_id, received_at).
        last_seen = (
            select(func.max(stamp.c.received_at)).where(stamp.c.device_id == devices.c.device_id).correlate(devices).scalar_subquery()
        )
        with _read_snapshot(self.engine) as connection:
            rows = connection.execute(
                select(devices.c.device_id, last_seen.label("last_seen_at"))
                .where(last_seen.is_not(None))
                .order_by(devices.c.device_id.asc())
                .limit(MACHINE_ENROLLMENT_LIMIT + 1)
            ).all()
            if len(rows) > MACHINE_ENROLLMENT_LIMIT:
                return {
                    "commit_seq": str(_current_commit_seq(connection)),
                    "observed_at": observed_at.isoformat(),
                    "enrollments": [],
                    "total": 0,
                    "limit_exceeded": True,
                }
            enrollments = [
                {"device_id": str(device_id), "last_seen_at": _encode_datetime(_as_aware_utc(seen))}
                for device_id, seen in rows
                if device_id
            ]
            return {
                "commit_seq": str(_current_commit_seq(connection)),
                "observed_at": observed_at.isoformat(),
                "enrollments": enrollments,
                "total": len(enrollments),
                "limit_exceeded": False,
            }

    def list_machine_heartbeats(
        self,
        *,
        owner_id: int,
        device_id: str | None,
        recent_after: datetime | None,
        limit: int,
        include_tokenless: bool = False,
    ) -> dict[str, Any]:
        observed_at = datetime.now(UTC)
        heartbeat = LiveHeartbeatStamp.__table__
        # Resolve latest ids per authorized device rather than grouping the
        # entire heartbeat history.  The device index can narrow each
        # correlated max(id) lookup before the final bounded projection.
        authorized_devices = _owned_machine_devices(owner_id, include_tokenless=include_tokenless, device_id=device_id).subquery(
            "authorized_machine_devices"
        )
        latest_heartbeat = heartbeat.alias("latest_machine_heartbeat")
        latest_heartbeat_id = (
            select(func.max(latest_heartbeat.c.id))
            .where(latest_heartbeat.c.device_id == authorized_devices.c.device_id)
            .correlate(authorized_devices)
        )
        if recent_after is not None:
            latest_heartbeat_id = latest_heartbeat_id.where(latest_heartbeat.c.received_at >= recent_after)
        latest_heartbeat_id = latest_heartbeat_id.scalar_subquery()
        with _read_snapshot(self.engine) as connection:
            rows = connection.execute(
                select(*(heartbeat.c[field] for field in _MACHINE_HEALTH_QUERY_FIELDS))
                .select_from(heartbeat.join(authorized_devices, heartbeat.c.device_id == authorized_devices.c.device_id))
                .where(heartbeat.c.id == latest_heartbeat_id)
                .order_by(heartbeat.c.received_at.desc(), heartbeat.c.device_id.asc())
                .limit(min(limit, MACHINE_HEALTH_LIMIT))
            ).mappings()
            heartbeats = [_machine_health_heartbeat_dto(row) for row in rows]
            return {
                "commit_seq": str(_current_commit_seq(connection)),
                "observed_at": observed_at.isoformat(),
                "heartbeats": heartbeats,
            }

    def list_machine_models(
        self,
        *,
        owner_id: int,
        device_id: str,
        limit: int,
    ) -> dict[str, Any]:
        """Models the owner ran, per provider, newest first.

        Two records say a model ran: a completed turn's usage fact (any session,
        however it started; providers whose transcripts carry no usage never
        write one) and a Console turn Longhouse launched with an explicit model
        (every provider). The target machine's models come first, then the
        owner's other machines', each with the machine that last ran it. Every
        provider comes back in one read so a picker can switch agents without
        another request.
        """

        observed_at = datetime.now(UTC)
        token = LiveDeviceToken.__table__
        catalog = LiveSessionCatalog.__table__
        facts = SessionProviderFact.__table__
        turns = LiveConsoleTurn.__table__
        with _read_snapshot(self.engine) as connection:
            owner_device_ids = sorted(
                {
                    str(row.device_id)
                    for row in connection.execute(
                        select(token.c.device_id).where(token.c.owner_id == owner_id, token.c.revoked_at.is_(None))
                    ).all()
                    if str(row.device_id or "").strip()
                }
            )
            # provider -> [(model, last_used_at, device_id)] from both records.
            used: dict[str, list[tuple[str, datetime, str]]] = {}
            if device_id in owner_device_ids:
                # A covering scan of the provider index; each provider's own
                # query below applies the owner's devices.
                providers = sorted(
                    str(row.provider) for row in connection.execute(select(catalog.c.provider).distinct()).all() if row.provider
                )
                model_expr = func.json_extract(facts.c.payload_json, "$.model")
                for provider in providers:
                    session_rows = connection.execute(
                        select(catalog.c.session_id, catalog.c.device_id)
                        .where(
                            catalog.c.device_id.in_(owner_device_ids),
                            catalog.c.provider == provider,
                            or_(
                                catalog.c.environment.is_(None),
                                func.lower(catalog.c.environment).notin_(("test", "e2e")),
                            ),
                        )
                        .order_by(func.coalesce(catalog.c.last_activity_at, catalog.c.started_at).desc())
                        .limit(_MODEL_HISTORY_SESSION_CAP)
                    ).all()
                    for row in session_rows:
                        # One index seek per session on (session_id, kind, at).
                        for fact in connection.execute(
                            select(model_expr.label("model"), facts.c.at)
                            .where(facts.c.session_id == row.session_id, facts.c.kind == "step.usage")
                            .order_by(facts.c.at.desc())
                            .limit(_MODEL_HISTORY_FACTS_PER_SESSION)
                        ).all():
                            if isinstance(fact.model, str):
                                used.setdefault(provider, []).append((fact.model, _as_aware_utc(fact.at), str(row.device_id)))
                for row in connection.execute(
                    select(turns.c.provider, turns.c.model, func.max(turns.c.created_at).label("last_at"), turns.c.device_id)
                    .where(turns.c.device_id.in_(owner_device_ids), turns.c.model.is_not(None))
                    .group_by(turns.c.provider, turns.c.model, turns.c.device_id)
                ).all():
                    used.setdefault(str(row.provider), []).append((row.model, _as_aware_utc(row.last_at), str(row.device_id)))
            return {
                "commit_seq": str(_current_commit_seq(connection)),
                "observed_at": observed_at.isoformat(),
                "device_id": device_id,
                "providers": {
                    provider: _ranked_model_history(rows, device_id=device_id, limit=limit) for provider, rows in sorted(used.items())
                },
            }

    def list_provider_recency(self, *, owner_id: int, days_back: int) -> dict[str, Any]:
        """The owner's providers, most recently used first, from sessions active inside the window.

        Every session counts, however it started (a CLI, a launch, an import);
        test and e2e environments do not. The launch sheet's default agent is
        the first of these a machine can launch.
        """

        table = StorageSession.__table__
        observed_at = datetime.now(UTC)
        last_used = func.max(table.c.last_activity_at)
        statement = (
            select(table.c.provider, last_used.label("last_used_at"))
            .where(
                table.c.owner_id == str(owner_id),
                table.c.last_activity_at >= observed_at - timedelta(days=days_back),
                table.c.environment.notin_(("test", "e2e")),
            )
            .group_by(table.c.provider)
            .order_by(last_used.desc(), table.c.provider.asc())
        )
        with _read_snapshot(self.engine) as connection:
            rows = connection.execute(statement).fetchall()
            commit_seq = _current_commit_seq(connection)
        return {
            "commit_seq": str(commit_seq),
            "observed_at": observed_at.isoformat(),
            "days_back": days_back,
            "providers": [
                {"provider": str(row.provider), "last_used_at": _as_aware_utc(row.last_used_at).isoformat()}
                for row in rows
                if str(row.provider or "").strip()
            ],
        }

    def list_machine_workspaces(
        self,
        *,
        owner_id: int,
        device_id: str,
        limit: int,
        days_back: int,
    ) -> dict[str, Any]:
        observed_at = datetime.now(UTC)
        since = observed_at - timedelta(days=days_back)
        token = LiveDeviceToken.__table__
        catalog = LiveSessionCatalog.__table__
        thread = LiveSessionThread.__table__
        with _read_snapshot(self.engine) as connection:
            owner_device_ids = [
                str(row.device_id)
                for row in connection.execute(
                    select(token.c.device_id)
                    .where(
                        token.c.owner_id == owner_id,
                        token.c.revoked_at.is_(None),
                    )
                    .distinct()
                ).all()
                if str(row.device_id or "").strip()
            ]
            candidates: list[WorkspaceSessionFacts] = []
            remote_candidates: list[WorkspaceSessionFacts] = []
            limit_exceeded = False

            def _facts_from_row(row: Any) -> WorkspaceSessionFacts:
                return WorkspaceSessionFacts(
                    device_id=row.device_id,
                    provider=row.provider,
                    environment=row.environment,
                    project=row.project,
                    cwd=row.cwd,
                    git_repo=row.git_repo,
                    git_branch=row.git_branch,
                    last_activity_at=_as_aware_utc(row.last_activity_at),
                    started_at=_as_aware_utc(row.started_at),
                    origin_kind=row.origin_kind,
                    hidden_from_default_timeline=bool(row.hidden_from_default_timeline),
                    user_hidden_from_timeline=bool(row.user_hidden_from_timeline),
                    launch_actor=row.launch_actor,
                    is_sidechain=row.branch_kind == "subagent",
                )

            workspaces = []
            if device_id in owner_device_ids:
                base_select = select(
                    catalog.c.device_id,
                    catalog.c.provider,
                    catalog.c.environment,
                    catalog.c.project,
                    catalog.c.cwd,
                    catalog.c.git_repo,
                    catalog.c.git_branch,
                    catalog.c.last_activity_at,
                    catalog.c.started_at,
                    catalog.c.origin_kind,
                    catalog.c.hidden_from_default_timeline,
                    catalog.c.user_hidden_from_timeline,
                    catalog.c.launch_actor,
                    thread.c.branch_kind,
                ).select_from(
                    catalog.outerjoin(
                        thread,
                        and_(thread.c.session_id == catalog.c.session_id, thread.c.is_primary == 1),
                    )
                )
                stmt = base_select.where(
                    catalog.c.device_id == device_id,
                    func.coalesce(catalog.c.last_activity_at, catalog.c.started_at) >= since,
                ).order_by(
                    func.coalesce(catalog.c.last_activity_at, catalog.c.started_at).desc(),
                    catalog.c.session_id.desc(),
                )
                for page in range(WORKSPACE_CANDIDATE_MAX_PAGES):
                    rows = connection.execute(
                        stmt.offset(page * WORKSPACE_CANDIDATE_PAGE_SIZE).limit(WORKSPACE_CANDIDATE_PAGE_SIZE + 1)
                    ).all()
                    has_more = len(rows) > WORKSPACE_CANDIDATE_PAGE_SIZE
                    candidates.extend(_facts_from_row(row) for row in rows[:WORKSPACE_CANDIDATE_PAGE_SIZE])
                    limit_exceeded = has_more
                    if not has_more:
                        break
                workspaces = rank_human_workspace_candidates(
                    candidates,
                    device_id=device_id,
                    now=observed_at,
                    days_back=days_back,
                    limit=limit,
                )
                other_device_ids = [other for other in owner_device_ids if other != device_id]
                if len(workspaces) < limit and other_device_ids:
                    remote_rows = connection.execute(
                        base_select.where(
                            catalog.c.device_id.in_(other_device_ids),
                            catalog.c.git_repo.is_not(None),
                            catalog.c.git_repo != "",
                            func.coalesce(catalog.c.last_activity_at, catalog.c.started_at) >= since,
                        )
                        .order_by(
                            func.coalesce(catalog.c.last_activity_at, catalog.c.started_at).desc(),
                            catalog.c.session_id.desc(),
                        )
                        .limit(WORKSPACE_CANDIDATE_PAGE_SIZE)
                    ).all()
                    remote_candidates = [_facts_from_row(row) for row in remote_rows]
                    if remote_candidates:
                        workspaces = rank_human_workspace_candidates(
                            candidates,
                            device_id=device_id,
                            now=observed_at,
                            days_back=days_back,
                            limit=limit,
                            remote_facts=remote_candidates,
                        )
            return {
                "commit_seq": str(_current_commit_seq(connection)),
                "observed_at": observed_at.isoformat(),
                "device_id": device_id,
                "workspaces": [entry.to_response() for entry in workspaces],
                "limit_exceeded": limit_exceeded,
            }

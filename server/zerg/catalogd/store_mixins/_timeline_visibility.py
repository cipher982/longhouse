"""Timeline admission, desk-open predicates, and machine activity summaries."""

from __future__ import annotations

from collections.abc import Sequence
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from typing import Any

from sqlalchemy import Float
from sqlalchemy import and_
from sqlalchemy import cast
from sqlalchemy import func
from sqlalchemy import or_
from sqlalchemy import select
from sqlalchemy import true
from sqlalchemy import union
from sqlalchemy.sql.elements import BindParameter

from zerg.catalogd.models import FactHead
from zerg.catalogd.store_mixins._common import _CONSOLE_TURN_FRESHNESS
from zerg.models.live_store import LiveConsoleTurn
from zerg.models.live_store import LiveInteractionRequest
from zerg.models.live_store import LiveSessionCatalog
from zerg.models.live_store import LiveSessionConnection
from zerg.models.live_store import LiveSessionRun
from zerg.models.live_store import LiveSessionThread
from zerg.provider_contract.session_title import sanitize_timeline_title


def _has_durable_timeline_content(row) -> Any:
    """SQL predicate for content that may enter default history: a message or a call.

    A stored transcript alone is not enough. On 2026-12-04, 1,392 sessions in
    the dogfood History had none: empty files, and Claude's summary-only stubs
    whose one record is a compaction summary of a conversation stored elsewhere.
    """

    return or_(
        row.c.user_messages > 0,
        row.c.assistant_messages > 0,
        row.c.tool_calls > 0,
    )


def _run_bound_activity_is_live(*, session_id, thread_id, observed_at: datetime, prefix: str) -> Any:
    """A run-bound activity head saying the provider loop is thinking or running."""

    run = LiveSessionRun.__table__.alias(f"{prefix}_run")
    thread = LiveSessionThread.__table__.alias(f"{prefix}_thread")
    head = FactHead.__table__.alias(f"{prefix}_activity_head")
    value = head.c.value_json

    active_activity = (
        select(1)
        .select_from(
            run.join(
                thread,
                and_(
                    thread.c.id == run.c.thread_id,
                    thread.c.session_id == session_id,
                    thread.c.branch_kind == "root",
                    thread.c.is_primary == 1,
                ),
            ).join(head, head.c.session_id == session_id)
        )
        .where(
            or_(thread_id.is_(None), run.c.thread_id == thread_id),
            run.c.ended_at.is_(None),
            head.c.family == "activity",
            head.c.valid_until > observed_at,
            func.json_extract(value, "$.authority_class") == "provider_runtime",
            func.json_extract(value, "$.session_id") == session_id,
            func.json_extract(value, "$.run_id") == run.c.id,
            func.json_extract(value, "$.kind").in_(("thinking", "running")),
        )
        .exists()
    )
    return active_activity


def _attached_terminal_is_live(*, session_id, thread_id, observed_at: datetime, prefix: str) -> Any:
    """An exact, fresh control head saying a human terminal is attached."""

    run = LiveSessionRun.__table__.alias(f"{prefix}_run")
    thread = LiveSessionThread.__table__.alias(f"{prefix}_thread")
    control = LiveSessionConnection.__table__.alias(f"{prefix}_control")
    head = FactHead.__table__.alias(f"{prefix}_control_head")
    value = head.c.value_json

    control_valid_until = func.julianday(head.c.observed_at) + (cast(func.json_extract(value, "$.lease_ttl_ms"), Float) / 86_400_000.0)
    attached_terminal = (
        select(1)
        .select_from(
            run.join(
                thread,
                and_(
                    thread.c.id == run.c.thread_id,
                    thread.c.session_id == session_id,
                    thread.c.branch_kind == "root",
                    thread.c.is_primary == 1,
                ),
            )
            .join(control, control.c.run_id == run.c.id)
            .join(head, head.c.session_id == session_id)
        )
        .where(
            or_(thread_id.is_(None), run.c.thread_id == thread_id),
            run.c.ended_at.is_(None),
            control.c.released_at.is_(None),
            control.c.state.notin_(("released", "ended")),
            control.c.adapter_connection_id.is_not(None),
            control.c.lease_generation.is_not(None),
            head.c.family == "control",
            head.c.observed_at.is_not(None),
            control_valid_until > func.julianday(observed_at),
            func.json_extract(value, "$.authority_class") == "provider_control",
            func.json_extract(value, "$.session_id") == session_id,
            func.json_extract(value, "$.run_id") == run.c.id,
            func.json_extract(value, "$.connection_id") == control.c.adapter_connection_id,
            func.json_extract(value, "$.lease_generation") == control.c.lease_generation,
            func.json_extract(value, "$.terminal_attached") == 1,
        )
        .exists()
    )
    return attached_terminal


def _pending_interaction_is_open(*, session_id, observed_at: datetime, prefix: str) -> Any:
    """An unexpired provider interaction nobody has answered.

    Mirrors the canonical pending read the served pending-interaction axis is
    built from (`status = 'pending'`, `expires_at` in the future), so a
    Needs-you row cannot be paged out of the window.
    """

    interaction = LiveInteractionRequest.__table__.alias(f"{prefix}_interaction")
    return (
        select(1)
        .select_from(interaction)
        .where(
            interaction.c.session_id == session_id,
            interaction.c.status == "pending",
            or_(interaction.c.expires_at.is_(None), interaction.c.expires_at > observed_at),
        )
        .exists()
    )


def _delegated_work_is_pending(*, session_id, observed_at: datetime, prefix: str) -> Any:
    """A fresh delegation head reporting background work still in flight."""

    head = FactHead.__table__.alias(f"{prefix}_delegation_head")
    return (
        select(1)
        .select_from(head)
        .where(
            head.c.session_id == session_id,
            head.c.family == "delegation",
            head.c.valid_until > observed_at,
            cast(func.json_extract(head.c.value_json, "$.count"), Float) > 0,
        )
        .exists()
    )


def _console_turn_is_in_flight(*, session_id, observed_at: datetime, prefix: str, fresh_after: Any = None) -> Any:
    """A Console turn dispatched and not yet terminal, and recently touched.

    Console dispatches are open before they carry any activity evidence, so the
    activity branch cannot see them. The gate is the turn's own `updated_at`:
    `live_console_turns` retains stale in-flight rows whose runs never ended
    (105 of them on the dogfood catalog), and admitting those would refill the
    page with the same dead rows this predicate exists to keep out.

    ``fresh_after`` is ``observed_at - _CONSOLE_TURN_FRESHNESS``; a statement
    built once with bound parameters passes it as its own parameter, since a
    bound ``observed_at`` cannot do date arithmetic in Python.
    """

    if fresh_after is None:
        fresh_after = observed_at - _CONSOLE_TURN_FRESHNESS
    turn = LiveConsoleTurn.__table__.alias(f"{prefix}_console_turn")
    return (
        select(1)
        .select_from(turn)
        .where(
            turn.c.session_id == session_id,
            turn.c.state.in_(("queued", "starting", "active", "draining")),
            turn.c.terminal_at.is_(None),
            turn.c.updated_at > fresh_after,
        )
        .exists()
    )


def _empty_human_helm_is_open(
    *,
    session_id,
    thread_id,
    observed_at: datetime,
    possibly_open_ids: Any = None,
) -> Any:
    """Admit an empty human Helm only on canonical current-work evidence.

    Empty shells are not history. A human terminal launch enters the timeline
    only while a run-bound activity head says it is executing or an exact,
    fresh control head says its terminal is attached. The served projector
    still owns the final working-set classification from these same heads.

    These are two of the open predicate's branches, so its superset of
    possibly-open ids, when the caller has read it, prefilters them exactly.
    """

    live = or_(
        _run_bound_activity_is_live(
            session_id=session_id,
            thread_id=thread_id,
            observed_at=observed_at,
            prefix="timeline_empty",
        ),
        _attached_terminal_is_live(
            session_id=session_id,
            thread_id=thread_id,
            observed_at=observed_at,
            prefix="timeline_empty",
        ),
    )
    if possibly_open_ids is None:
        return live
    return and_(session_id.in_(possibly_open_ids), live)


def _empty_human_helm_failed(*, thread_id, prefix: str) -> Any:
    """Whether a run of this empty human Helm ended because its provider failed.

    A provider that crashes or fails before writing its first transcript record
    leaves only the launch shell, and the failure is the one thing to show. The
    shell is the session (same id the transcript would have attached to), so
    admitting it creates nothing a later transcript could duplicate.
    """

    from zerg.services.session_runtime import CLEAN_EXIT_STATUSES
    from zerg.services.session_runtime import FAILED_RUN_END_REASONS

    run = LiveSessionRun.__table__.alias(f"{prefix}_failed_run")
    return (
        select(1)
        .select_from(run)
        .where(
            run.c.thread_id == thread_id,
            run.c.ended_at.is_not(None),
            or_(
                run.c.exit_status.in_(sorted(FAILED_RUN_END_REASONS)),
                and_(run.c.exit_status.like("exit_%"), run.c.exit_status.notin_(sorted(CLEAN_EXIT_STATUSES))),
            ),
        )
        .exists()
    )


def _empty_human_helm_is_shown(
    *,
    session_id,
    thread_id,
    observed_at: datetime,
    possibly_open_ids: Any = None,
    prefix: str,
) -> Any:
    """Admit an empty human Helm while it is open, or once its provider failed.

    Empty shells are not history, except the one whose provider died before
    its first reply: that failure is the session's whole record.
    """

    return or_(
        _empty_human_helm_is_open(
            session_id=session_id,
            thread_id=thread_id,
            observed_at=observed_at,
            possibly_open_ids=possibly_open_ids,
        ),
        _empty_human_helm_failed(thread_id=thread_id, prefix=prefix),
    )


def _sent_console_session_is_shown(*, session_id, prefix: str) -> Any:
    """Admit a Console session from its first message until Done.

    Longhouse created the session and holds the message, so the session exists
    before the provider writes a transcript. OMP writes nothing until its first
    turn ends, which can take minutes. A shell nobody has sent anything to is
    not shown.
    """

    turn = LiveConsoleTurn.__table__.alias(f"{prefix}_sent_console_turn")
    return and_(
        _console_session_is_desk_open(session_id=session_id, prefix=f"{prefix}_sent"),
        select(turn.c.id).where(turn.c.session_id == session_id).exists(),
    )


def _console_session_is_desk_open(*, session_id, prefix: str) -> Any:
    """Console sessions (born or continued via Console) stay in Open until Done covers the latest result."""

    catalog = LiveSessionCatalog.__table__.alias(f"{prefix}_console_desk")
    return (
        select(catalog.c.session_id)
        .where(
            catalog.c.session_id == session_id,
            catalog.c.closed_at.is_(None),
            or_(
                and_(
                    catalog.c.origin_kind == "console",
                    catalog.c.done_at.is_(None),
                ),
                and_(
                    catalog.c.last_console_result_at.is_not(None),
                    or_(
                        catalog.c.done_at.is_(None),
                        catalog.c.last_console_result_at > catalog.c.done_at,
                    ),
                ),
            ),
        )
        .exists()
    )


def _timeline_current_work_is_open(
    *,
    session_id,
    thread_id,
    observed_at: datetime,
    possibly_open_ids: Any = None,
    console_fresh_after: Any = None,
) -> Any:
    """SQL superset of the served `open` working set, for page admission and rank.

    The page window decides which sessions a client is ever told about, and the
    client then ranks what it receives. Both must agree on what a person has
    open right now, and the window may not rank on anything else. Ordering it by
    the newest reducer-head write put a rotating batch of *dead* sessions
    (re-stamped `detached` control heads, hundreds of them) at the top of a
    40-row page, so live sessions were pushed out every second, the client
    deleted every row that left the page, and re-added it on the way back in.

    This is deliberately a *superset* of `_working_set` in
    `zerg.services.session_state_contract`, branch for branch against that
    function: attached terminal, run-bound activity, pending interaction,
    pending delegation, and an in-flight Console turn. Over-inclusion costs a
    page slot and can never mislabel a row — the served projector classifies
    every returned row from the same snapshot and owns `working_set` — while
    under-inclusion would page a genuinely open session out of view.
    """

    # Every branch below is an EXISTS over a driving table (fact heads,
    # interaction requests, Console turns) joined back to this session. The
    # session ids those tables admit under each branch's own-column conditions
    # form an exact superset, so testing membership first changes no answer; it
    # only spares the other tens of thousands of catalog rows five correlated
    # subqueries each. SQLite materializes the non-correlated IN set once per
    # statement. On the dogfood catalog (40k storage sessions, 24k cards) the
    # correlated form cost ~260 ms of a 358 ms timeline read. A caller that
    # reads the set once in its own snapshot passes the ids, sparing the four
    # separate materializations one timeline statement would otherwise run.
    possibly_open = possibly_open_ids if possibly_open_ids is not None else _timeline_possibly_open_session_ids(observed_at=observed_at)
    return and_(
        session_id.in_(possibly_open),
        or_(
            _run_bound_activity_is_live(
                session_id=session_id,
                thread_id=thread_id,
                observed_at=observed_at,
                prefix="timeline_open_activity",
            ),
            _attached_terminal_is_live(
                session_id=session_id,
                thread_id=thread_id,
                observed_at=observed_at,
                prefix="timeline_open_terminal",
            ),
            _pending_interaction_is_open(
                session_id=session_id,
                observed_at=observed_at,
                prefix="timeline_open_interaction",
            ),
            _delegated_work_is_pending(
                session_id=session_id,
                observed_at=observed_at,
                prefix="timeline_open_delegation",
            ),
            _console_turn_is_in_flight(
                session_id=session_id,
                observed_at=observed_at,
                prefix="timeline_open_console",
                fresh_after=console_fresh_after,
            ),
            _console_session_is_desk_open(
                session_id=session_id,
                prefix="timeline_open_console_desk",
            ),
        ),
    )


def _timeline_possibly_open_session_ids(
    *,
    observed_at: datetime,
    session_ids: Sequence[str] | BindParameter | None = None,
    console_fresh_after: Any = None,
) -> Any:
    """Session ids that could satisfy `_timeline_current_work_is_open`.

    One SELECT per branch over that branch's driving table, keeping only the
    conditions on the driving table's own columns. A branch can be true for a
    session only if its driving table has a qualifying row for it, so the union
    is a superset of every branch; the exact predicate still decides within it.
    ``session_ids`` narrows every branch to those sessions, for a read that
    asks about only them (the live stream's per-wake refresh). Both may be
    bound parameters (an expanding one for ``session_ids``), with
    ``console_fresh_after`` then bound too (see ``_console_turn_is_in_flight``).
    """

    if console_fresh_after is None:
        console_fresh_after = observed_at - _CONSOLE_TURN_FRESHNESS

    activity = FactHead.__table__.alias("timeline_possibly_open_activity")
    control = FactHead.__table__.alias("timeline_possibly_open_control")
    delegation = FactHead.__table__.alias("timeline_possibly_open_delegation")
    interaction = LiveInteractionRequest.__table__.alias("timeline_possibly_open_interaction")
    turn = LiveConsoleTurn.__table__.alias("timeline_possibly_open_turn")
    console_desk = LiveSessionCatalog.__table__.alias("timeline_possibly_open_console_desk")
    console_result_desk = LiveSessionCatalog.__table__.alias("timeline_possibly_open_console_result")
    control_valid_until = func.julianday(control.c.observed_at) + (
        cast(func.json_extract(control.c.value_json, "$.lease_ttl_ms"), Float) / 86_400_000.0
    )

    def only(table: Any) -> Any:
        if session_ids is None:
            return true()
        return table.c.session_id.in_(session_ids if isinstance(session_ids, BindParameter) else list(session_ids))

    return union(
        select(activity.c.session_id).where(
            only(activity),
            activity.c.family == "activity",
            activity.c.valid_until > observed_at,
            func.json_extract(activity.c.value_json, "$.authority_class") == "provider_runtime",
            func.json_extract(activity.c.value_json, "$.kind").in_(("thinking", "running")),
        ),
        select(control.c.session_id).where(
            only(control),
            control.c.family == "control",
            control.c.observed_at.is_not(None),
            control_valid_until > func.julianday(observed_at),
            func.json_extract(control.c.value_json, "$.authority_class") == "provider_control",
            func.json_extract(control.c.value_json, "$.terminal_attached") == 1,
        ),
        select(interaction.c.session_id).where(
            only(interaction),
            interaction.c.status == "pending",
            or_(interaction.c.expires_at.is_(None), interaction.c.expires_at > observed_at),
        ),
        select(delegation.c.session_id).where(
            only(delegation),
            delegation.c.family == "delegation",
            delegation.c.valid_until > observed_at,
            cast(func.json_extract(delegation.c.value_json, "$.count"), Float) > 0,
        ),
        select(turn.c.session_id).where(
            only(turn),
            turn.c.state.in_(("queued", "starting", "active", "draining")),
            turn.c.terminal_at.is_(None),
            turn.c.updated_at > console_fresh_after,
        ),
        select(console_desk.c.session_id).where(
            only(console_desk),
            console_desk.c.origin_kind == "console",
            console_desk.c.closed_at.is_(None),
            console_desk.c.done_at.is_(None),
        ),
        select(console_result_desk.c.session_id).where(
            only(console_result_desk),
            console_result_desk.c.last_console_result_at.is_not(None),
            console_result_desk.c.closed_at.is_(None),
            or_(
                console_result_desk.c.done_at.is_(None),
                console_result_desk.c.last_console_result_at > console_result_desk.c.done_at,
            ),
        ),
    )


_MACHINE_ACTIVITY_TOP_PROJECTS = 3


def _activity_utc(value: Any) -> datetime | None:
    if value is None:
        return None
    if isinstance(value, str):
        try:
            value = datetime.fromisoformat(value)
        except ValueError:
            return None
    if not isinstance(value, datetime):
        return None
    return value.replace(tzinfo=UTC) if value.tzinfo is None else value.astimezone(UTC)


def _summarize_machine_activity_rows(
    rows: Any,
    *,
    window_start: datetime,
    utc_offset_minutes: int,
) -> list[dict[str, Any]]:
    """Fold timeline candidates into per-machine activity aggregates.

    Days are the caller's local calendar days (``utc_offset_minutes`` east of
    UTC); only sessions started inside the window count toward ``daily`` and
    ``top_projects``. ``latest`` is the most recent activity among every
    candidate, which includes open and unread work older than the window.
    ``open_session_ids`` are the candidates whose open flag is set, newest
    activity first, read from this one snapshot.
    """

    offset = timedelta(minutes=utc_offset_minutes)
    machines: dict[str, dict[str, Any]] = {}
    for row in rows:
        device_id = str(row["device_id"])
        entry = machines.setdefault(
            device_id,
            {
                "device_id": device_id,
                "sessions_started": 0,
                "daily": {},
                "projects": {},
                "latest": None,
                "latest_at": None,
                "open_candidates": 0,
                "open": [],
            },
        )
        order_at = _activity_utc(row["order_at"])
        session_id = str(row["session_id"])
        if int(row["open_now"] or 0):
            entry["open_candidates"] += 1
            entry["open"].append((order_at or window_start, session_id))
        if order_at is not None and (
            entry["latest_at"] is None
            or order_at > entry["latest_at"]
            or (order_at == entry["latest_at"] and session_id > entry["latest"]["session_id"])
        ):
            entry["latest_at"] = order_at
            entry["latest"] = {
                "session_id": session_id,
                "title": sanitize_timeline_title(row["title"]),
                "project": row["project"],
                "provider": row["provider"],
                "last_activity_at": order_at.isoformat(),
            }
        started_at = _activity_utc(row["started_at"])
        if started_at is None or started_at < window_start:
            continue
        entry["sessions_started"] += 1
        day = (started_at + offset).date().isoformat()
        provider = str(row["provider"] or "unknown")
        by_provider = entry["daily"].setdefault(day, {})
        by_provider[provider] = by_provider.get(provider, 0) + 1
        if row["project"]:
            project = str(row["project"])
            entry["projects"][project] = entry["projects"].get(project, 0) + 1
    result = []
    for device_id in sorted(machines):
        entry = machines[device_id]
        projects = sorted(entry.pop("projects").items(), key=lambda item: (-item[1], item[0]))
        entry.pop("latest_at")
        # Every open candidate is returned, newest first: the flag is a superset
        # of the served working set, so callers project each id before counting
        # a session live. It already requires current evidence (an activity or
        # control lease, a pending interaction, an active Console turn, pending
        # delegated work), so its size is bounded by what is running now, not by
        # history; a cap here would turn an exact count into a silent undercount.
        opened = sorted(entry.pop("open"), key=lambda item: (item[0], item[1]), reverse=True)
        entry["open_session_ids"] = [session_id for _, session_id in opened]
        entry["top_projects"] = [{"project": name, "sessions": count} for name, count in projects[:_MACHINE_ACTIVITY_TOP_PROJECTS]]
        entry["daily"] = [{"date": day, "by_provider": counts} for day, counts in sorted(entry["daily"].items())]
        result.append(entry)
    return result

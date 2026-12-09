"""The timeline list statement built once with bound values answers exactly as before.

``list_session_timeline`` used to build its statement for every read with the
clock, ids, owner and filter values inlined; it now builds it once per shape
and binds them. ``_TIMELINE_STATEMENTS_BOUND = False`` still builds it the old
way. This seeds one catalog with a session for every branch of the admission
rules (lease open and closed, empty Helm, system-hidden, worker-only, legacy
and storage rows with coalesced identity and owner, unread, windows, user
state, tombstones) and compares the two builds across the filter combinations,
the page, targeted, title and machine-activity modes, and three clocks: while
every lease holds, after the activity heads expire, and after every lease and
Console turn has gone stale.
"""

from __future__ import annotations

import hashlib
import itertools
import json
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from uuid import uuid4

import pytest

from zerg.catalogd.models import FactHead
from zerg.catalogd.models import SessionTombstone
from zerg.catalogd.models import StorageSession
from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.catalogd.store import CatalogStore
from zerg.catalogd.store_mixins import sessions as sessions_module
from zerg.models.live_store import LiveConsoleTurn
from zerg.models.live_store import LiveInteractionRequest
from zerg.models.live_store import LiveSession
from zerg.models.live_store import LiveSessionCatalog
from zerg.models.live_store import LiveSessionConnection
from zerg.models.live_store import LiveSessionLaunchAttempt
from zerg.models.live_store import LiveSessionRun
from zerg.models.live_store import LiveSessionState
from zerg.models.live_store import LiveSessionThread
from zerg.models.live_store import LiveTimelineCard

OWNER = 7
OTHER_OWNER = 8
T0 = datetime(2026, 11, 30, 12, 0, tzinfo=UTC)
# Activity and delegation heads hold 5 minutes, control leases and Console
# turns 15: T0 everything is open, T0+10m only control and Console, T0+20m nothing.
CLOCKS = (T0, T0 + timedelta(minutes=10), T0 + timedelta(minutes=20))


def _legacy(connection, *, activity_at: datetime, owner: int | None = OWNER, **overrides) -> str:
    session_id = overrides.pop("session_id", str(uuid4()))
    identity = {
        "provider": overrides.pop("provider", "claude"),
        "environment": overrides.pop("environment", "development"),
        "project": overrides.pop("project", "zerg"),
        "device_id": overrides.pop("device_id", "cinder"),
    }
    card_only = {key: overrides.pop(key) for key in ("user_messages", "transcript_revision", "archive_state") if key in overrides}
    shared = {
        key: overrides.pop(key)
        for key in ("origin_kind", "hidden_from_default_timeline", "user_hidden_from_timeline", "launch_actor", "launch_surface")
        if key in overrides
    }
    connection.execute(
        LiveSessionCatalog.__table__.insert().values(
            session_id=session_id,
            cwd="/workspace/zerg",
            started_at=activity_at,
            last_activity_at=activity_at,
            **identity,
            **shared,
            **overrides,
        )
    )
    connection.execute(
        LiveTimelineCard.__table__.insert().values(
            session_id=session_id,
            cwd="/workspace/zerg",
            started_at=activity_at,
            last_activity_at=activity_at,
            parser_revision="parser-v2",
            first_user_message_preview=f"legacy {session_id[:8]} 100%_done",
            **{"user_messages": 1, **card_only},
            **identity,
            **shared,
        )
    )
    if owner is not None:
        connection.execute(
            LiveSession.__table__.insert().values(
                session_id=session_id,
                owner_id=str(owner),
                provider=identity["provider"],
                device_id=identity["device_id"],
                state="idle",
                started_at=activity_at,
                last_seen_at=activity_at,
                updated_at=activity_at,
            )
        )
    return session_id


def _storage(
    connection, *, activity_at: datetime, owner: str | None, live_owner: int | None = None, catalog: dict | None = None, **overrides
) -> str:
    session_id = str(uuid4())
    connection.execute(
        StorageSession.__table__.insert().values(
            session_id=session_id,
            tenant_id="default",
            owner_id=owner,
            provider=overrides.pop("provider", "cursor"),
            environment=overrides.pop("environment", "local"),
            machine_id=overrides.pop("machine_id", "cinder"),
            started_at=activity_at,
            last_activity_at=activity_at,
            user_messages=overrides.pop("user_messages", 1),
            first_user_message_preview=f"storage {session_id[:8]} 100%_done",
            render_state="ready",
            raw_state="durable",
            commit_seq=1,
            created_at=activity_at,
            updated_at=activity_at,
            **overrides,
        )
    )
    if catalog is not None:
        connection.execute(
            LiveSessionCatalog.__table__.insert().values(
                session_id=session_id,
                started_at=activity_at,
                last_activity_at=activity_at,
                **{"provider": "cursor", "environment": "development", **catalog},
            )
        )
    if live_owner is not None:
        connection.execute(
            LiveSession.__table__.insert().values(
                session_id=session_id,
                owner_id=str(live_owner),
                provider="cursor",
                state="idle",
                started_at=activity_at,
                last_seen_at=activity_at,
                updated_at=activity_at,
            )
        )
    return session_id


def _head(
    connection, *, family: str, session_id: str, value: dict, valid_until: datetime | None = None, observed_at: datetime = T0
) -> None:
    subject_key = f"{family}:{uuid4()}"
    connection.execute(
        FactHead.__table__.insert().values(
            family=family,
            subject_key=subject_key,
            source="provider_runtime",
            source_epoch=str(uuid4()),
            session_id=session_id,
            ordering_mode="latest",
            source_seq=1,
            evidence_hash=hashlib.sha256(subject_key.encode()).hexdigest(),
            observed_at=observed_at,
            valid_until=valid_until,
            value_json=json.dumps({"session_id": session_id, **value}),
            updated_commit_seq=1,
            received_at=observed_at,
        )
    )
    obs_naive = observed_at.astimezone(UTC).replace(tzinfo=None)
    val_naive = valid_until.astimezone(UTC).replace(tzinfo=None) if valid_until is not None else None
    if family == "activity":
        run_id = str(value.get("run_id") or "")
        clip = {
            "authority_class": "provider_runtime",
            "session_id": session_id,
            "run_id": run_id,
            "kind": value.get("kind"),
            "raw_kind": value.get("kind"),
            "source": "provider_runtime",
            "observed_at": observed_at.isoformat(),
            "valid_until": valid_until.isoformat() if valid_until else None,
            "received_at": observed_at.isoformat(),
        }
        connection.execute(
            LiveSessionState.__table__.insert().values(
                session_id=session_id,
                updated_commit_seq=1,
                updated_at=obs_naive,
                activity_run_id=run_id,
                activity_kind=value.get("kind"),
                activity_raw_kind=value.get("kind"),
                activity_source="provider_runtime",
                activity_observed_at=obs_naive,
                activity_received_at=obs_naive,
                activity_valid_until=val_naive,
                activity_sources_json=json.dumps({"provider_runtime": clip}),
            )
        )
    elif family == "delegation":
        count = int(value.get("count") or 0)
        clip = {
            "authority_class": "provider_runtime",
            "session_id": session_id,
            "count": count,
            "kinds": value.get("kinds") or {},
            "source": "provider_runtime",
            "observed_at": observed_at.isoformat(),
            "valid_until": valid_until.isoformat() if valid_until else None,
            "received_at": observed_at.isoformat(),
        }
        connection.execute(
            LiveSessionState.__table__.insert().values(
                session_id=session_id,
                updated_commit_seq=1,
                updated_at=obs_naive,
                delegation_count=count,
                delegation_valid_until=val_naive,
                delegation_sources_json=json.dumps({"provider_runtime": clip}),
            )
        )
    elif family == "control":
        ttl_ms = int(value.get("lease_ttl_ms") or 900_000)
        conn_id = value.get("connection_id")
        gen = value.get("lease_generation")
        ctrl_valid = (observed_at + timedelta(milliseconds=ttl_ms)).astimezone(UTC).replace(tzinfo=None)
        if conn_id and gen:
            connection.execute(
                LiveSessionConnection.__table__.update()
                .where(
                    LiveSessionConnection.__table__.c.adapter_connection_id == conn_id,
                    LiveSessionConnection.__table__.c.lease_generation == gen,
                )
                .values(
                    control_source="provider_runtime",
                    control_state=str(value.get("state") or "attached"),
                    control_observed_at=obs_naive,
                    control_lease_ttl_ms=ttl_ms,
                    control_terminal_attached=int(bool(value.get("terminal_attached"))),
                    control_granted_ops_json=json.dumps(value.get("granted_operations") or []),
                    control_evidence_hash=hashlib.sha256(subject_key.encode()).hexdigest(),
                    control_valid_until=ctrl_valid,
                )
            )


def _thread_and_run(connection, session_id: str, *, branch_kind: str = "root") -> tuple[str, str]:
    thread_id, run_id = str(uuid4()), str(uuid4())
    connection.execute(
        LiveSessionThread.__table__.insert().values(
            id=thread_id, session_id=session_id, provider="claude", branch_kind=branch_kind, is_primary=1, created_at=T0, updated_at=T0
        )
    )
    connection.execute(
        LiveSessionRun.__table__.insert().values(
            id=run_id, thread_id=thread_id, provider="claude", launch_origin="longhouse_spawned", started_at=T0
        )
    )
    connection.execute(
        LiveSessionCatalog.__table__.update()
        .where(LiveSessionCatalog.__table__.c.session_id == session_id)
        .values(primary_thread_id=thread_id)
    )
    return thread_id, run_id


def _attach_terminal(connection, session_id: str) -> None:
    _thread_id, run_id = _thread_and_run(connection, session_id)
    connection_id, generation = str(uuid4()), str(uuid4())
    connection.execute(
        LiveSessionConnection.__table__.insert().values(
            run_id=run_id,
            adapter_connection_id=connection_id,
            lease_generation=generation,
            control_plane="claude_channel_bridge",
            acquisition_kind="spawned_control",
            state="attached",
            device_id="cinder",
            acquired_at=T0,
            last_health_at=T0,
        )
    )
    _head(
        connection,
        family="control",
        session_id=session_id,
        value={
            "authority_class": "provider_control",
            "run_id": run_id,
            "connection_id": connection_id,
            "lease_generation": generation,
            "state": "attached",
            "terminal_attached": 1,
            "lease_ttl_ms": 900_000,
        },
    )


def _running(connection, session_id: str) -> None:
    _thread_id, run_id = _thread_and_run(connection, session_id)
    _head(
        connection,
        family="activity",
        session_id=session_id,
        valid_until=T0 + timedelta(minutes=5),
        value={"authority_class": "provider_runtime", "run_id": run_id, "kind": "running"},
    )


def _seed(engine) -> list[str]:
    old = T0 - timedelta(days=3)
    ancient = T0 - timedelta(days=30)
    ids: list[str] = []
    with engine.begin() as connection:
        add = ids.append
        # Ordinary history across identities, ages and owners.
        for index, (provider, project, device, environment) in enumerate(
            itertools.product(("claude", "codex"), ("zerg", "hatch"), ("cinder", "cube"), ("development", "test"))
        ):
            add(
                _legacy(
                    connection,
                    activity_at=T0 - timedelta(hours=index),
                    provider=provider,
                    project=project,
                    device_id=device,
                    environment=environment,
                )
            )
        add(_legacy(connection, activity_at=old, environment="e2e"))
        add(_legacy(connection, activity_at=ancient))
        add(_legacy(connection, activity_at=T0, owner=OTHER_OWNER))
        add(_legacy(connection, activity_at=T0, owner=None))  # nobody's
        # Viewer state.
        add(_legacy(connection, activity_at=T0, done_at=T0, origin_kind="console", last_console_result_at=T0))
        add(_legacy(connection, activity_at=T0, done_at=old, origin_kind="console", last_console_result_at=T0))
        add(_legacy(connection, activity_at=T0, user_hidden_from_timeline=1))
        # Unread Console result outside the window, and one already read.
        add(_legacy(connection, activity_at=ancient, last_console_result_at=ancient, origin_kind="console"))
        add(_legacy(connection, activity_at=ancient, last_console_result_at=ancient, last_read_at=old))
        # Autonomous: no user message, launched by a human UI, archive pending.
        add(_legacy(connection, activity_at=T0, user_messages=0, transcript_revision=1))
        add(_legacy(connection, activity_at=T0, user_messages=0, transcript_revision=1, launch_actor="human_ui"))
        add(_legacy(connection, activity_at=T0, user_messages=0, transcript_revision=1, launch_surface="ios"))
        add(_legacy(connection, activity_at=T0, user_messages=0, transcript_revision=1, archive_state="pending"))
        # System hidden: persisted bit, automation, a hidden origin, a test surface.
        add(_legacy(connection, activity_at=T0, hidden_from_default_timeline=1))
        add(_legacy(connection, activity_at=T0, hidden_from_default_timeline=1, environment="test"))
        add(_legacy(connection, activity_at=T0, launch_actor="automation"))
        add(_legacy(connection, activity_at=T0, origin_kind="hatch"))
        add(_legacy(connection, activity_at=T0, launch_surface="e2e"))
        # Worker-only primary thread.
        worker = _legacy(connection, activity_at=T0)
        _thread_and_run(connection, worker, branch_kind="subagent")
        add(worker)
        # Current work outside the window: attached terminal, running loop,
        # pending question, delegation, Console turn.
        attached = _legacy(connection, activity_at=old, launch_actor="human_shell", launch_surface="terminal")
        _attach_terminal(connection, attached)
        add(attached)
        running = _legacy(connection, activity_at=old)
        _running(connection, running)
        add(running)
        asking = _legacy(connection, activity_at=old)
        connection.execute(
            LiveInteractionRequest.__table__.insert().values(
                id=str(uuid4()),
                session_id=asking,
                runtime_key=f"claude:{asking}",
                provider="claude",
                request_key=str(uuid4()),
                kind="question",
                status="pending",
                can_respond=1,
                projection_json="{}",
                occurred_at=T0,
                last_seen_at=T0,
                expires_at=T0 + timedelta(minutes=5),
                created_at=T0,
                updated_at=T0,
            )
        )
        add(asking)
        delegating = _legacy(connection, activity_at=old)
        _head(
            connection,
            family="delegation",
            session_id=delegating,
            valid_until=T0 + timedelta(minutes=5),
            value={"authority_class": "provider_runtime", "count": 2, "kinds": {"subagent": 2}},
        )
        add(delegating)
        console = _legacy(connection, activity_at=old)
        connection.execute(
            LiveConsoleTurn.__table__.insert().values(
                id=str(uuid4()),
                session_id=console,
                thread_id=str(uuid4()),
                receipt_id=str(uuid4()),
                state="active",
                provider="claude",
                device_id="cinder",
                cwd="/workspace/zerg",
                created_at=T0,
                updated_at=T0,
            )
        )
        add(console)
        # Empty human Helm sessions: one attached, one running, one dead.
        for live in (_attach_terminal, _running, None):
            empty = _legacy(connection, activity_at=T0, user_messages=0, launch_actor="human_shell", launch_surface="terminal")
            if live is not None:
                live(connection, empty)
            add(empty)
        # Empty human Helm owned only through its launch attempt.
        attempt_only = _legacy(
            connection, activity_at=T0, owner=None, user_messages=0, launch_actor="human_shell", launch_surface="terminal"
        )
        _attach_terminal(connection, attempt_only)
        connection.execute(
            LiveSessionLaunchAttempt.__table__.insert().values(
                session_id=attempt_only, provider="claude", owner_id=OWNER, state="confirmed", created_at=T0, updated_at=T0
            )
        )
        add(attempt_only)
        # Storage rows: own owner, live owner over a NULL storage owner, the
        # live catalog's identity over NULL storage identity, a tombstone, an
        # autonomous one, a subagent, and one shadowing a legacy card.
        add(_storage(connection, activity_at=T0, owner=str(OWNER)))
        add(_storage(connection, activity_at=T0, owner=None, live_owner=OWNER, catalog={"project": "zerg", "device_id": "cube"}))
        add(_storage(connection, activity_at=T0, owner=str(OTHER_OWNER), live_owner=OWNER))
        add(
            _storage(
                connection,
                activity_at=T0,
                owner=str(OWNER),
                project=None,
                catalog={"project": "hatch", "provider": "codex", "environment": "test"},
            )
        )
        add(_storage(connection, activity_at=old, owner=str(OWNER), environment="e2e"))
        add(_storage(connection, activity_at=T0, owner=str(OWNER), user_messages=0, launch_surface="web"))
        add(_storage(connection, activity_at=T0, owner=str(OWNER), user_messages=0))
        add(_storage(connection, activity_at=T0, owner=str(OWNER), is_subagent=1))
        add(_storage(connection, activity_at=T0, owner=str(OWNER), user_hidden_from_timeline=1))
        tombstoned = _storage(connection, activity_at=T0, owner=str(OWNER))
        connection.execute(
            SessionTombstone.__table__.insert().values(session_id=tombstoned, deletion_revision=1, deleted_at=T0, commit_seq=1)
        )
        add(tombstoned)
        shadowed = _legacy(connection, activity_at=old)
        connection.execute(
            StorageSession.__table__.insert().values(
                session_id=shadowed,
                tenant_id="default",
                owner_id=str(OWNER),
                provider="claude",
                machine_id="cinder",
                started_at=T0,
                last_activity_at=T0,
                user_messages=2,
                render_state="ready",
                raw_state="durable",
                commit_seq=1,
                created_at=T0,
                updated_at=T0,
            )
        )
        add(shadowed)
    return ids


@pytest.fixture
def seeded(tmp_path):
    engine = create_catalog_engine(tmp_path / "live.db")
    initialize_catalog_schema(engine)
    ids = _seed(engine)
    yield CatalogStore(engine), ids
    engine.dispose()


def _freeze(monkeypatch, at: datetime) -> None:
    class Frozen(datetime):
        @classmethod
        def now(cls, tz=None):  # noqa: ARG003 - the reads only ask for UTC
            return at

    monkeypatch.setattr(sessions_module, "datetime", Frozen)


def _both(monkeypatch, store: CatalogStore, **params):
    monkeypatch.setattr(sessions_module, "_TIMELINE_STATEMENTS_BOUND", True)
    bound = store.list_session_timeline(**params)
    monkeypatch.setattr(sessions_module, "_TIMELINE_STATEMENTS_BOUND", False)
    inlined = store.list_session_timeline(**params)
    monkeypatch.setattr(sessions_module, "_TIMELINE_STATEMENTS_BOUND", True)
    return bound, inlined


_FLAGS = list(itertools.product((False, True), repeat=4))  # include_test, hide_autonomous, include_automation, include_hidden
_FILTERS = (
    {},
    {"project": "zerg"},
    {"provider": "codex", "device_id": "cube"},
    {"environment": "test"},
    {"environment": "development", "project": "hatch", "provider": "claude", "device_id": "cinder"},
    {"project": "nothing-matches"},
)


@pytest.mark.parametrize("clock", CLOCKS, ids=("leases_open", "activity_expired", "all_stale"))
def test_bound_statements_answer_like_inlined_ones_across_filters_and_modes(seeded, monkeypatch, clock):
    store, ids = seeded
    _freeze(monkeypatch, clock)
    compared = 0
    admitted_somewhere: set[str] = set()
    variants = ((7, True, None), (1, True, ids), (None, False, None), (7, True, ids[::3]), (14, False, ids[1::4]))
    # The whole matrix on the first clock; every 7th case on the others (7 is
    # coprime with the 6 filters and 5 read variants, so the sample still
    # reaches each of them). The clock moves admission, not statement shape.
    stride = 1 if clock == CLOCKS[0] else 7
    for index, ((include_test, hide_autonomous, include_automation, include_hidden), filters) in enumerate(
        itertools.product(_FLAGS, _FILTERS)
    ):
        if index % stride:
            continue
        # Every flag and filter combination, each with a rotating read: page
        # or targeted, windowed or not, owner-scoped or not.
        for days_back, owner_scoped, targeted in (variants[index % len(variants)],):
            params = {
                "project": None,
                "provider": None,
                "environment": None,
                "device_id": None,
                **filters,
                "include_test": include_test,
                "hide_autonomous": hide_autonomous,
                "include_automation": include_automation,
                "include_hidden": include_hidden,
                "days_back": days_back,
                "limit": 12,
                "offset": 3 if targeted is None and days_back == 7 else 0,
            }
            if owner_scoped:
                params.update(owner_id=OWNER, include_state_heads=True)
            if targeted is not None:
                params["session_ids"] = list(targeted)
            bound, inlined = _both(monkeypatch, store, **params)
            assert bound == inlined, params
            admitted_somewhere.update(row["facts"]["catalog"]["session_id"] for row in bound["rows"])
            compared += 1
    # The matrix exercised the rules, not an empty catalog.
    assert compared == len(range(0, len(_FLAGS) * len(_FILTERS), stride))
    assert len(admitted_somewhere) > (len(ids) // 2 if stride == 1 else 0)


@pytest.mark.parametrize("clock", CLOCKS, ids=("leases_open", "activity_expired", "all_stale"))
def test_time_dependent_admission_moves_with_the_clock_in_both_builds(seeded, monkeypatch, clock):
    """The open tier is real here: what is admitted changes between the clocks."""

    store, ids = seeded
    _freeze(monkeypatch, clock)
    params = {
        "project": None,
        "provider": None,
        "environment": None,
        "device_id": None,
        "include_test": False,
        "hide_autonomous": True,
        "include_automation": False,
        "include_hidden": False,
        "days_back": 1,
        "limit": 200,
        "offset": 0,
        "owner_id": OWNER,
        "include_state_heads": True,
    }
    bound, inlined = _both(monkeypatch, store, **params)
    assert bound == inlined
    open_now = [
        row["facts"]["catalog"]["session_id"]
        for row in bound["rows"]
        if row["facts"]["catalog"]["last_activity_at"] < (T0 - timedelta(days=2)).isoformat()
    ]
    # Both un-done Console results hold (the Console-origin one and the
    # Helm-origin one with a newer Console result). With every lease open the
    # attached, running, asking, delegating and Console sessions join them;
    # after 10 minutes only the control lease and the Console turn still hold;
    # after 20 none does.
    assert len(open_now) == {CLOCKS[0]: 7, CLOCKS[1]: 4, CLOCKS[2]: 2}[clock]


def test_title_and_machine_activity_modes_match(seeded, monkeypatch):
    store, _ids = seeded
    _freeze(monkeypatch, T0)
    base = {
        "project": None,
        "provider": None,
        "environment": None,
        "device_id": None,
        "include_test": False,
        "hide_autonomous": True,
        "include_automation": False,
        "include_hidden": False,
        "limit": 50,
        "offset": 0,
        "owner_id": OWNER,
    }
    for days_back, query in ((7, "legacy"), (30, "storage 100%_done"), (None, "100%"), (7, "nothing")):
        bound, inlined = _both(monkeypatch, store, **base, days_back=days_back, title_query=query)
        assert bound == inlined
    matched = store.list_session_timeline(**base, days_back=30, title_query="storage")
    assert matched["matches"]
    for days_back, offset_minutes in ((1, 0), (7, -300), (30, 120)):
        bound, inlined = _both(monkeypatch, store, **base, days_back=days_back, machine_activity=True, utc_offset_minutes=offset_minutes)
        assert bound == inlined
        assert bound["machines"]


def test_targeted_reads_reuse_one_statement_per_shape(seeded, monkeypatch):
    store, ids = seeded
    _freeze(monkeypatch, T0)
    sessions_module._bound_timeline_statements.cache_clear()
    params = {
        "project": None,
        "provider": None,
        "environment": None,
        "device_id": None,
        "include_test": False,
        "hide_autonomous": True,
        "include_automation": False,
        "include_hidden": False,
        "days_back": 14,
        "limit": 50,
        "offset": 0,
        "owner_id": OWNER,
        "include_state_heads": True,
    }
    for session_id in ids[:10]:
        store.list_session_timeline(**params, session_ids=[session_id])
    store.list_session_timeline(**params, session_ids=ids[:5])
    info = sessions_module._bound_timeline_statements.cache_info()
    assert (info.misses, info.hits) == (1, 10)
    # A different owner or clock is a value, not a new statement.
    _freeze(monkeypatch, T0 + timedelta(minutes=1))
    store.list_session_timeline(**{**params, "owner_id": OTHER_OWNER}, session_ids=ids[:5])
    assert sessions_module._bound_timeline_statements.cache_info().misses == 1

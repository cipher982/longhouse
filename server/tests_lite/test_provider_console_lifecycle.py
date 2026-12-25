from __future__ import annotations

from pathlib import Path

import pytest

from zerg.qa import provider_console_lifecycle as lifecycle


def test_served_run_inventory_accepts_canonical_ended_terminal_state(monkeypatch):
    monkeypatch.setattr(
        lifecycle,
        "_request",
        lambda *_args, **_kwargs: {
            "session_id": "session-1",
            "served_path": "canonical_session_detail",
            "shadow": {
                "run": {"id": "run-1", "lifecycle": "ended"},
                "activity": {"state": "quiescent"},
            },
        },
    )

    evidence = lifecycle._served_run_inventory_evidence(
        "https://runtime.example",
        "token",
        "session-1",
        [{"session_id": "session-1", "run_id": "run-1", "state": "terminal"}],
    )

    assert evidence["retired"] is True
    assert evidence["active_run_count"] == 0


def test_served_run_retirement_wait_returns_without_sleep_when_already_terminal(monkeypatch):
    monkeypatch.setattr(
        lifecycle,
        "_served_run_inventory_evidence",
        lambda *_args: {
            "retired": True,
            "active_run_count": 0,
            "session_id": "session-1",
        },
    )

    evidence = lifecycle._wait_served_run_retirement(
        "https://runtime.example",
        "token",
        "session-1",
        [{"session_id": "session-1", "run_id": "run-1", "state": "terminal"}],
    )

    assert evidence["retired"] is True
    assert evidence["retirement_wait_attempts"] == 0
    assert evidence["retirement_wait_status"] == "pass"


def test_served_run_inventory_uses_terminal_facts_when_activity_head_is_unknown(monkeypatch):
    monkeypatch.setattr(
        lifecycle,
        "_request",
        lambda *_args, **_kwargs: {
            "session_id": "session-1",
            "served_path": "canonical_session_detail",
            "shadow": {
                "run": {"id": "run-1", "lifecycle": "ended"},
                "activity": {"state": "unknown"},
            },
        },
    )

    evidence = lifecycle._served_run_inventory_evidence(
        "https://runtime.example",
        "token",
        "session-1",
        [{"session_id": "session-1", "run_id": "run-1", "state": "terminal"}],
    )

    assert evidence["retired"] is True
    assert evidence["active_run_count"] == 0
    assert evidence["activity_state"] == "unknown"
    assert evidence["activity_state_authority"] == "diagnostic_head"


def test_served_run_inventory_rejects_explicitly_active_activity_head(monkeypatch):
    monkeypatch.setattr(
        lifecycle,
        "_request",
        lambda *_args: {
            "session_id": "session-1",
            "served_path": "canonical_session_detail",
            "shadow": {
                "run": {"id": "run-1", "lifecycle": "ended"},
                "activity": {"state": "executing"},
            },
        },
    )

    evidence = lifecycle._served_run_inventory_evidence(
        "https://runtime.example",
        "token",
        "session-1",
        [{"session_id": "session-1", "run_id": "run-1", "state": "terminal"}],
    )

    assert evidence["retired"] is False
    assert evidence["active_run_count"] is None


@pytest.mark.parametrize(
    ("served_session_id", "served_run_id"),
    [("other-session", "run-1"), ("session-1", "old-run")],
)
def test_served_run_inventory_rejects_wrong_session_or_run_identity(monkeypatch, served_session_id, served_run_id):
    monkeypatch.setattr(
        lifecycle,
        "_request",
        lambda *_args: {
            "session_id": served_session_id,
            "served_path": "canonical_session_detail",
            "shadow": {
                "run": {"id": served_run_id, "lifecycle": "ended"},
                "activity": {"state": "quiescent"},
            },
        },
    )

    evidence = lifecycle._served_run_inventory_evidence(
        "https://runtime.example",
        "token",
        "session-1",
        [{"session_id": "session-1", "run_id": "run-1", "state": "terminal"}],
    )

    assert evidence["retired"] is False
    assert evidence["active_run_count"] is None


def test_source_retention_rejects_a_source_changed_during_copy(tmp_path, monkeypatch):
    source = tmp_path / "native.jsonl"
    source.write_bytes(b"original source\n")
    write_bytes = Path.write_bytes

    def append_during_retention(path, content):
        written = write_bytes(path, content)
        if path.parent.name == "provider-sources":
            write_bytes(source, b"original source\nlate source bytes\n")
        return written

    monkeypatch.setattr(Path, "write_bytes", append_during_retention)
    retained = lifecycle._retain_claim_sources(tmp_path, [{"run_id": "run-1", "source_path": str(source)}], {}, complete=True)

    assert retained[0]["retained"] is False
    assert source.read_bytes() == b"original source\nlate source bytes\n"


# --- A Console turn's failure is decided from the engine's claim and the provider's own stream ---


# --- Waits are timed on the producer's own clock ---


# --- The steer cell: whose doing a reply without the steered marker is ---

import os
from datetime import UTC
from datetime import datetime
from datetime import timedelta

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

import pytest

from zerg.machine_evidence import canonical_evidence_hash
from zerg.machine_evidence import validate_machine_evidence_identities
from zerg.routers.heartbeat import MachineEvidenceIn


# Every provider whose launch contract the engine's resume scan retains
# (engine/src/managed_resume_scan.rs); a provider missing here is a Resume the
# server silently refuses.
@pytest.mark.parametrize("provider", ["codex", "claude", "cursor", "opencode", "pi", "omp", "antigravity"])
def test_retained_contract_is_reducer_grade_continuation_evidence(provider: str) -> None:
    now = datetime(2026, 8, 2, 12, 0, tzinfo=UTC)
    value = {
        "authority_class": "retained_launch_contract",
        "provider": provider,
        "session_id": "11111111-1111-4111-8111-111111111111",
        "provider_session_id": "22222222-2222-4222-8222-222222222222",
        "cwd": "/repo",
        "contract_state": "valid",
        "observed_at": now.isoformat(),
        "valid_until": (now + timedelta(minutes=20)).isoformat(),
        "source": "managed_resume_contract_scan",
        "raw_locator": "/state/contracts/claude/session.json",
    }
    evidence_hash = canonical_evidence_hash(value)
    evidence = {
        "schema_version": 3,
        "observed_at": now.isoformat(),
        "identities": [
            {
                "fact_family": "continuation",
                "fact_index": 0,
                "subject_key": "resume:11111111-1111-4111-8111-111111111111",
                "source": "managed_resume_contract_scan",
                "source_epoch": "contract-v1",
                "source_seq": None,
                "sequenced": False,
                "dedupe_key": "a" * 64,
                "evidence_hash": evidence_hash,
            }
        ],
        "run": [],
        "process": [],
        "activity": [],
        "control": [],
        "transcript": [],
        "process_snapshot_scopes": [],
        "readiness": [],
        "continuation": [value],
    }

    parsed = MachineEvidenceIn.model_validate(evidence)
    [identity] = validate_machine_evidence_identities(parsed.model_dump(mode="json", exclude_none=True))
    assert identity.family == "continuation"
    assert identity.value["contract_state"] == "valid"
    assert identity.value["provider"] == provider


def test_ingest_refuses_a_fact_whose_hash_does_not_match_its_content() -> None:
    """The served-state projector trusts a stored head's hash; this is where
    that trust is earned. A fact changed after hashing never becomes a head."""

    now = datetime(2026, 8, 2, 12, 0, tzinfo=UTC)
    value = {
        "authority_class": "retained_launch_contract",
        "provider": "claude",
        "session_id": "11111111-1111-4111-8111-111111111111",
        "provider_session_id": "22222222-2222-4222-8222-222222222222",
        "cwd": "/repo",
        "contract_state": "valid",
        "observed_at": now.isoformat(),
        "valid_until": (now + timedelta(minutes=20)).isoformat(),
        "source": "managed_resume_contract_scan",
        "raw_locator": "/state/contracts/claude/session.json",
    }
    evidence_hash = canonical_evidence_hash(value)
    tampered = {**value, "cwd": "/changed-after-hashing"}
    evidence = {
        "schema_version": 3,
        "observed_at": now.isoformat(),
        "identities": [
            {
                "fact_family": "continuation",
                "fact_index": 0,
                "subject_key": "resume:11111111-1111-4111-8111-111111111111",
                "source": "managed_resume_contract_scan",
                "source_epoch": "contract-v1",
                "source_seq": None,
                "sequenced": False,
                "dedupe_key": "a" * 64,
                "evidence_hash": evidence_hash,
            }
        ],
        "run": [],
        "process": [],
        "activity": [],
        "control": [],
        "transcript": [],
        "process_snapshot_scopes": [],
        "readiness": [],
        "continuation": [tampered],
    }

    with pytest.raises(ValueError, match="does not match canonical fact content"):
        MachineEvidenceIn.model_validate(evidence)

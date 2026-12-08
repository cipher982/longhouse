from __future__ import annotations

import pytest

from zerg.provider_contract.provider_capability_schema import load_capability_assertions
from zerg.qa.provider_resume_factory import SCENARIOS
from zerg.qa.provider_resume_factory import run_provider_resume_scenario


@pytest.mark.parametrize("scenario", [value for value in SCENARIOS if value != "resume_unsupported"])
@pytest.mark.timeout(30)
def test_launch_provider_resume_factory_matrix(scenario: str) -> None:
    # The scenario driver is provider-neutral; Codex is the one provider that
    # declares fork_thread, so it is the one that runs every scenario. The
    # providers that do not fork are checked below.
    result = run_provider_resume_scenario("codex", scenario)
    assert result["status"] == "pass", result
    assert result["evidence_class"] == "hermetic"
    assert all(result["assertions"].values())
    if scenario == "console_thread_continue":
        assert result["observation"]["distinct_run"] is True


@pytest.mark.parametrize("provider", ["claude", "cursor", "opencode", "pi", "omp"])
def test_console_thread_fork_is_not_applicable_without_declared_fork_thread(provider: str) -> None:
    result = run_provider_resume_scenario(provider, "console_thread_fork")
    assert result["status"] == "not_applicable", result
    assert result["disposition"] == "fork_thread_not_declared"


def test_antigravity_helm_resume_runs_the_catalog_resume_transaction() -> None:
    # Antigravity Helm resumes its own conversation (`agy --conversation <full id>`),
    # so the provider-neutral cold resume holds for it and the unsupported path does not apply.
    result = run_provider_resume_scenario("antigravity", "helm_cold_resume")
    assert result["status"] == "pass", result
    assert all(result["assertions"].values())
    unsupported = run_provider_resume_scenario("antigravity", "resume_unsupported")
    assert unsupported["status"] == "not_applicable"


def test_source_only_resume_contracts_are_bound_to_ordinary_ci() -> None:
    source_only = {
        "branch_fork_produces_a_new_thread",
        "cold_resume_registers_continuous_thread",
        "live_reattach_does_not_spawn_owner",
        "console_continuation_is_distinct",
        "session_thread_and_machine_identity_continue",
        "resume_attempt_is_idempotent",
        "one_local_provider_owner_wins",
        "stale_input_is_not_replayed",
        "failed_resume_closes_attempt_and_restores_contract",
    }

    assertions = [assertion for assertion in load_capability_assertions() if assertion.assertion_id in source_only]

    assert len(assertions) == 33
    assert {assertion.assertion_id for assertion in assertions} == source_only
    assert {assertion.assurance_priority for assertion in assertions} == {"ordinary_ci"}

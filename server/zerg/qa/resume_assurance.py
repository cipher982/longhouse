"""Pure compiler contract for the trusted Helm Resume factory slice.

The private factory supplies already-read inputs.  This module performs no I/O,
does not inspect environment variables, and does not discover executable code.
That makes an accepted copy suitable for the read-only verifier bundle: a
candidate checkout is data to this compiler, never the authority deciding
whether its own Resume implementation is acceptable.
"""

from __future__ import annotations

from dataclasses import asdict
from dataclasses import dataclass
from dataclasses import field as dataclass_field
from typing import Any
from typing import Mapping

PROVIDER_RELEASE_SUBJECT = "provider_release"


def execution_variant_key(
    *,
    provider: str | None,
    assertion_id: str,
    scenario_id: str,
    variant: object,
    subject_kind: str = PROVIDER_RELEASE_SUBJECT,
) -> str:
    """Return the durable execution key for one authored assertion cell."""

    if isinstance(variant, str) and variant:
        return variant
    subject_axis = provider if subject_kind == PROVIDER_RELEASE_SUBJECT else subject_kind
    return f"cell:{subject_axis}:{assertion_id}:{scenario_id}"


@dataclass(frozen=True)
class ProducerRegistration:
    producer_id: str
    producer_revision: int
    scenario_id: str
    scenario_revision: int
    assertion_cells: tuple[tuple[str, str], ...]
    providers: tuple[str, ...]
    platforms: tuple[str, ...]
    architectures: tuple[str, ...]
    modes: tuple[str, ...]
    evidence_classes: tuple[str, ...]
    observed_activity: tuple[str, ...]
    acquisition_methods: tuple[str, ...]
    credential_binding_ids: tuple[str, ...]
    sandbox_policy: str
    network_policy: str
    required_artifacts: tuple[str, ...]
    required_cleanup: tuple[str, ...]
    implementation: str
    oracle_source: str
    oracle_entrypoint: str
    executable_module: str
    provider_artifact_required: bool = True
    executable: bool = True
    # Most producers own one native scenario.  A provider-neutral producer can
    # advertise a bounded set of scenario ids while retaining one immutable
    # registration and one executable entrypoint.
    scenario_ids: tuple[str, ...] = ()
    # Missing means a legacy provider registration. New registrations must be
    # explicit so product producers cannot smuggle a provider artifact (or a
    # provider producer silently omit one).
    subject_kind: str | None = None
    # A provider-neutral executable may cover several provider releases, but
    # the worker must still grant only the credential authority needed by the
    # selected provider.  The flat tuple remains the compatibility shape for
    # single-provider producers.
    credential_binding_ids_by_provider: Mapping[str, tuple[str, ...]] = dataclass_field(default_factory=dict)
    credential_binding_ids_by_evidence_class: Mapping[str, tuple[str, ...]] = dataclass_field(default_factory=dict)
    # A producer spanning several scenarios may require evidence that is only
    # meaningful in one of them. The compiler adds these roles to the common
    # required_artifacts for the selected scenario.
    required_artifacts_by_scenario: Mapping[str, tuple[str, ...]] = dataclass_field(default_factory=dict)
    # Non-Python tools invoked by the producer from the sandbox-visible PATH.
    # The immutable worker image validates these before an epoch can execute.
    required_executables: tuple[str, ...] = ()
    # Only assertion-neutral scenario envelopes may be shared by sibling
    # assertion cells. Cell-scoped producers remain one invocation per cell.
    observation_scope: str = "cell"
    # A Longhouse-product producer may need a stock provider as an auxiliary
    # instrument without changing the subject under test. The compiler pins
    # that provider's exact artifact into the command as vehicle evidence; it
    # never becomes the product proof's subject identity.
    vehicle_provider: str | None = None

    def to_dict(self) -> dict[str, Any]:
        payload = asdict(self)
        payload["assertion_cells"] = [{"assertion_id": assertion_id, "variant": variant} for assertion_id, variant in self.assertion_cells]
        for field in (
            "providers",
            "platforms",
            "architectures",
            "modes",
            "evidence_classes",
            "observed_activity",
            "acquisition_methods",
            "credential_binding_ids",
            "required_artifacts",
            "required_cleanup",
            "scenario_ids",
            "required_executables",
        ):
            payload[field] = list(payload[field])
        if not self.required_executables:
            payload.pop("required_executables", None)
        if self.credential_binding_ids_by_provider:
            payload["credential_binding_ids_by_provider"] = {
                provider: list(bindings) for provider, bindings in sorted(self.credential_binding_ids_by_provider.items())
            }
        else:
            payload.pop("credential_binding_ids_by_provider", None)
        if self.credential_binding_ids_by_evidence_class:
            payload["credential_binding_ids_by_evidence_class"] = {
                evidence_class: list(bindings) for evidence_class, bindings in sorted(self.credential_binding_ids_by_evidence_class.items())
            }
        else:
            payload.pop("credential_binding_ids_by_evidence_class", None)
        if self.required_artifacts_by_scenario:
            payload["required_artifacts_by_scenario"] = {
                scenario: list(artifacts) for scenario, artifacts in sorted(self.required_artifacts_by_scenario.items())
            }
        else:
            payload.pop("required_artifacts_by_scenario", None)
        if self.vehicle_provider is None:
            payload.pop("vehicle_provider", None)
        return payload


__all__ = ["ProducerRegistration", "execution_variant_key"]

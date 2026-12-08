"""The model picker's lists for one machine, every provider at once.

Two sources, merged here and nowhere else:

- **What the machine says.** The Machine Agent reads each provider CLI's own
  files (``engine/src/provider_models.rs``) and reports, over its control
  channel, the CLI's configured default and the models it offers. A machine
  that is offline or has not reported lends nothing; another of the owner's
  connected machines that reported the same provider lends its list instead.
- **What Longhouse saw run.** Usage facts and Console launches, newest
  first (catalogd ``machine.models.list.v2``).

Every provider comes back in one response: a client reads it once per machine,
keeps it, and switches agents without asking again. The machine's own lists are
in memory here; history is one catalog read. Clients render the result in order
and hold no provider knowledge.
"""

from __future__ import annotations

import logging
from typing import Any
from typing import Mapping

from zerg.schemas.machines import MachineModel
from zerg.schemas.machines import MachineModelDefault
from zerg.schemas.machines import MachineModelsResponse
from zerg.schemas.machines import MachineProviderModels
from zerg.services.catalog_read_gateway import CatalogReadError
from zerg.services.catalog_read_gateway import machine_models as machine_model_history
from zerg.services.machine_control_channel import MachineControlChannelRegistry
from zerg.services.session_provider_facts import short_model_name

logger = logging.getLogger(__name__)


def _borrowed_list(
    registry: MachineControlChannelRegistry, *, owner_id: int, device_id: str, provider: str
) -> tuple[str, list[Mapping[str, Any]]]:
    """Another connected machine's list for the provider, first by name; else none."""

    others = sorted(
        (info for info in registry.list_for_owner(owner_id=owner_id) if info.device_id != device_id),
        key=lambda info: (info.machine_name or info.device_id).casefold(),
    )
    for info in others:
        models = (info.provider_models.get(provider) or {}).get("models")
        if models:
            return info.device_id, list(models)
    return device_id, []


def _provider_models(
    registry: MachineControlChannelRegistry,
    *,
    owner_id: int,
    device_id: str,
    provider: str,
    history: list[Mapping[str, Any]],
) -> MachineProviderModels:
    last_used = {str(row["model"]).casefold(): row for row in history}

    own = registry.provider_models(owner_id=owner_id, device_id=device_id, provider=provider) or {}
    default = None
    if own.get("default"):
        model = own["default"].get("model")
        label = own["default"].get("label") or (short_model_name(model) if model else None)
        if label:
            default = MachineModelDefault(model=model, label=label)
    if own.get("models"):
        listed_on, listed = device_id, list(own["models"])
    else:
        listed_on, listed = _borrowed_list(registry, owner_id=owner_id, device_id=device_id, provider=provider)

    rows: list[MachineModel] = []
    seen: set[str] = set()
    for row in listed:
        key = row["model"].casefold()
        if key in seen:
            continue
        seen.add(key)
        used = last_used.get(key)
        rows.append(
            MachineModel(
                model=row["model"],
                label=row.get("label") or short_model_name(row["model"]) or row["model"],
                source="machine",
                device_id=listed_on,
                last_used_at=used["last_used_at"] if used else None,
            )
        )
    for row in history:
        key = str(row["model"]).casefold()
        if key in seen:
            continue
        seen.add(key)
        rows.append(
            MachineModel(
                model=row["model"],
                label=short_model_name(row["model"]) or row["model"],
                source="history",
                device_id=row.get("device_id") or device_id,
                last_used_at=row["last_used_at"],
            )
        )
    return MachineProviderModels(provider=provider, default=default, models=rows)


def machine_model_choices(
    registry: MachineControlChannelRegistry,
    *,
    owner_id: int,
    device_id: str,
    limit: int,
) -> MachineModelsResponse:
    """Every provider's picker rows for one machine, in one read."""

    # History only ranks and extends the machine's own lists, so a slow or
    # unavailable catalog must not hide the models the machine reported.
    try:
        history = machine_model_history(owner_id=owner_id, device_id=device_id, limit=limit).get("providers", {})
    except CatalogReadError as exc:
        logger.warning("Model history unavailable device=%s code=%s", device_id, exc.code)
        history = {}
    providers = set(history)
    for info in registry.list_for_owner(owner_id=owner_id):
        providers.update(info.provider_models)
    return MachineModelsResponse(
        device_id=device_id,
        providers=[
            _provider_models(
                registry,
                owner_id=owner_id,
                device_id=device_id,
                provider=provider,
                history=list(history.get(provider) or []),
            )
            for provider in sorted(providers)
        ],
    )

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
from zerg.services.model_identity import VARIANT_EFFORT_HARNESSES
from zerg.services.model_identity import default_efforts_for_harness
from zerg.services.model_identity import filter_efforts_for_harness
from zerg.services.model_identity import group_variant_model_rows
from zerg.services.model_identity import is_multi_upstream_harness
from zerg.services.model_identity import parse_model_ref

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
    harness_efforts, harness_default_effort = default_efforts_for_harness(provider)
    multi_provider = is_multi_upstream_harness(provider)

    own = registry.provider_models(owner_id=owner_id, device_id=device_id, provider=provider) or {}
    default = None
    if own.get("default"):
        raw_default = own["default"]
        raw_model = raw_default.get("model")
        raw_label = raw_default.get("label")
        raw_upstream = raw_default.get("upstream_provider")
        raw_effort = raw_default.get("effort")
        parsed = parse_model_ref(
            provider,
            raw_model or raw_label,
            raw_upstream=raw_upstream,
            raw_effort=raw_effort,
        )
        # Surface the raw model id directly (minus only the route prefix shown
        # in the route pill); fall back to raw_label only when no model id exists.
        label = parsed.display_name or raw_model or raw_label
        filtered_default = filter_efforts_for_harness(provider, [parsed.effort]) if parsed.effort else []
        default_effort = filtered_default[0] if filtered_default else None
        if label or default_effort:
            default = MachineModelDefault(
                model=raw_model,
                label=label or "Default",
                upstream_provider=parsed.display_route,
                effort=default_effort,
            )
    if own.get("models"):
        listed_on, listed = device_id, list(own["models"])
    else:
        listed_on, listed = _borrowed_list(registry, owner_id=owner_id, device_id=device_id, provider=provider)

    provider_lower = (provider or "").strip().lower()
    is_variant_harness = provider_lower in VARIANT_EFFORT_HARNESSES
    raw_rows: list[dict[str, Any]] = []
    seen_index: dict[tuple[str, str], int] = {}

    def _dedupe_key(wire_model: str, parsed_ref: Any) -> tuple[str, str]:
        if is_variant_harness:
            return ("", wire_model.casefold())
        return (parsed_ref.display_route or "", (parsed_ref.base_model or wire_model).casefold())

    def _merge_or_append(entry: dict[str, Any], key: tuple[str, str]) -> None:
        existing_idx = seen_index.get(key)
        if existing_idx is None:
            seen_index[key] = len(raw_rows)
            raw_rows.append(entry)
            return
        existing = raw_rows[existing_idx]
        # Prefer a route-prefixed wire id (e.g. amazon-bedrock/global.openai.gpt-6.2-sol)
        # over a bare id (global.openai.gpt-6.2-sol) when both represent the same model+route.
        if existing["source"] == "history" and entry["source"] == "history" and "/" not in existing["model"] and "/" in entry["model"]:
            existing["model"] = entry["model"]
        # Always keep the newest usage timestamp across duplicate spellings.
        cand_ts = entry.get("last_used_at")
        cur_ts = existing.get("last_used_at")
        if cand_ts is not None and (cur_ts is None or cand_ts > cur_ts):
            existing["last_used_at"] = cand_ts

    for row in listed:
        wire_model = str(row["model"]).strip()
        if not wire_model:
            continue
        parsed = parse_model_ref(
            provider,
            wire_model,
            raw_upstream=row.get("upstream_provider"),
            raw_effort=row.get("default_effort"),
        )
        key = _dedupe_key(wire_model, parsed)
        used = last_used.get(wire_model.casefold())
        label = parsed.display_name or wire_model
        row_efforts = filter_efforts_for_harness(provider, row.get("efforts") or []) or list(harness_efforts)
        raw_default_effort = (row.get("default_effort") or "").strip().lower() or None
        row_default_effort = raw_default_effort or (default.effort if default and default.effort else None) or harness_default_effort
        if row_efforts and row_default_effort and row_default_effort not in row_efforts:
            row_default_effort = harness_default_effort if harness_default_effort in row_efforts else None
        _merge_or_append(
            {
                "model": wire_model,
                "label": label,
                "source": "machine",
                "device_id": listed_on,
                "last_used_at": used["last_used_at"] if used else None,
                "upstream_provider": parsed.display_route,
                "efforts": row_efforts,
                "default_effort": row_default_effort if row_efforts else None,
                "effort_variants": None,
            },
            key,
        )
    for row in history:
        wire_model = str(row["model"]).strip()
        # Skip Pi's `~provider/model` disabled-model entries from picker history.
        if not wire_model or wire_model.startswith("~"):
            continue
        parsed = parse_model_ref(provider, wire_model)
        key = _dedupe_key(wire_model, parsed)
        row_efforts = list(harness_efforts)
        row_default_effort = parsed.effort or (default.effort if default and default.effort else None) or harness_default_effort
        if row_efforts and row_default_effort and row_default_effort not in row_efforts:
            row_default_effort = harness_default_effort if harness_default_effort in row_efforts else None
        _merge_or_append(
            {
                "model": wire_model,
                "label": parsed.display_name or wire_model,
                "source": "history",
                "device_id": row.get("device_id") or device_id,
                "last_used_at": row["last_used_at"],
                "upstream_provider": parsed.display_route,
                "efforts": row_efforts,
                "default_effort": row_default_effort if row_efforts else None,
                "effort_variants": None,
            },
            key,
        )
    grouped_rows = group_variant_model_rows(
        provider,
        raw_rows,
        preferred_default_effort=(default.effort if default and default.effort else None),
    )
    # Safety net: on variant harnesses, if a row stayed ungrouped (no effort_variants
    # and no efforts), never hide the raw wire model suffix behind a stripped label.
    if is_variant_harness:
        for entry in grouped_rows:
            if not entry.get("effort_variants") and not entry.get("efforts"):
                entry["label"] = entry["model"]
    rows = [MachineModel(**entry) for entry in grouped_rows]
    return MachineProviderModels(
        provider=provider,
        multi_provider=multi_provider,
        default=default,
        default_efforts=harness_efforts,
        default_effort=(default.effort if default and default.effort and default.effort in harness_efforts else harness_default_effort),
        models=rows,
    )


def _provider_supported_on_machine(
    own_info: Any | None,
    provider: str,
) -> bool:
    """Return True if a connected machine can use ``provider`` (so borrowing another
    machine's catalog for it makes sense).

    An offline machine (``own_info is None``) has no live capability report, so
    we only rely on its own history rather than guessing from other machines.
    """
    if own_info is None:
        return False
    if provider in own_info.provider_models:
        return True
    readiness = (own_info.provider_readiness.get(provider) or {}).get("state")
    if readiness in {"not_authenticated", "cli_missing"}:
        return False
    if own_info.supports:
        # Engine supports strings look like "<provider>.turn_start" or "<provider>.*".
        prefix = f"{provider}."
        if not any(cap.startswith(prefix) for cap in own_info.supports):
            return False
    return True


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
    own_info = registry.info(owner_id=owner_id, device_id=device_id)
    providers = set(history)
    if own_info is not None:
        providers.update(own_info.provider_models)
    for info in registry.list_for_owner(owner_id=owner_id):
        if info.device_id == device_id:
            continue
        for provider in info.provider_models:
            if _provider_supported_on_machine(own_info, provider):
                providers.add(provider)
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

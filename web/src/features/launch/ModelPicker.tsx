import {
  useEffect,
  useId,
  useMemo,
  useRef,
  useState,
  type RefObject,
} from "react";
import { createPortal } from "react-dom";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import {
  fetchMachineModels,
  probeMachineModel,
  refreshMachineModels,
  updateModelPreferences,
  type MachineModel,
  type MachineModelProbeResponse,
  type MachineModelsResponse,
  type MachineProviderModels,
} from "@/shared/api/index";
import {
  clearModelEffort,
  CONSOLE_EFFORT_LEVELS,
  effortSignalBars,
  formatCompactEffortLabel,
  formatEffortLabel,
  readModelEffort,
  rememberModelEffort,
} from "@/shared/lib/consoleEffort";
import { getProviderLabel } from "@/shared/lib/providers";
import {
  findMatchingModelRow,
  isUnlistedModel,
  normalizeModelText,
  pinIdForRow,
  rowMatchesPin,
  searchModels,
  variantEffortForModel,
} from "./modelSearch";
import "./model-chip.css";

export interface ModelPickerProps {
  deviceId: string | null;
  provider: string;
  value: string;
  onChange: (model: string) => void;
  testId: string;
  pickerRef?: RefObject<HTMLDetailsElement | null>;
  deviceLabels?: Record<string, string>;
  /**
   * Offer "Default" (send no model) even when the machine has not said what
   * its CLI's default is. A live session's composer does: no model there means
   * the session goes on with the one it has. The launch pane does not: a new
   * session with no model runs whatever the machine's config says, so it shows
   * "Default" only when the machine has named that model.
   */
  allowDefault?: boolean;
  /** Current reasoning effort for orthogonal harnesses; null when unset or variant-encoded. */
  effort?: string | null;
  /** When supplied, shows the reasoning control for the selected model inside the picker. */
  onEffortChange?: (effort: string | null) => void;
  /** Test id on the reasoning control inside the picker. */
  effortTestId?: string;
}

type OptionGroup = "suggest" | "pinned" | "recent" | "primary" | "more" | "results";

type Option =
  | { kind: "default"; key: string }
  | { kind: "row"; key: string; row: MachineModel; group: OptionGroup }
  | { kind: "custom"; key: string; model: string; current?: boolean };

const RECENT_MODEL_LIMIT = 5;

/**
 * Combined Model trigger capsule + spacious centered modal picker.
 *
 * The modal groups models by Pinned -> Recent -> Primary -> Older/All (with
 * collapsible overflow when a provider has many legacy/route models), exposes
 * live catalog Refresh, shows CLI version requirements, and treats custom
 * model IDs as first-class with an isolated "Test on <machine>" probe.
 */
export default function ModelPicker({
  deviceId,
  provider,
  value,
  onChange,
  testId,
  pickerRef,
  deviceLabels,
  allowDefault = true,
  effort = null,
  onEffortChange,
  effortTestId,
}: ModelPickerProps) {
  const internalRef = useRef<HTMLDetailsElement | null>(null);
  const detailsRef = pickerRef ?? internalRef;
  const modalRef = useRef<HTMLDivElement | null>(null);
  const searchRef = useRef<HTMLInputElement | null>(null);
  const listId = useId();
  const titleId = useId();
  const queryClient = useQueryClient();
  const modelsQuery = useMachineModels(deviceId, provider);
  const providerLabel = getProviderLabel(provider);
  const machineLabel = (id: string | null | undefined) => (id ? (deviceLabels?.[id] ?? id) : "this machine");
  const thisMachine = machineLabel(deviceId);
  const selectedModel = value.trim();
  const providerData = modelsQuery.data;
  const models = useMemo(() => providerData?.models ?? [], [providerData]);
  const configuredDefault = providerData?.default ?? null;
  const showDefault = allowDefault || configuredDefault !== null;

  const [query, setQuery] = useState("");
  const [activeKey, setActiveKey] = useState<string | null>(null);
  const [isModelOpen, setIsModelOpen] = useState(false);
  const [showOlder, setShowOlder] = useState(false);

  // Live catalog refresh state
  const [refreshing, setRefreshing] = useState(false);
  const [refreshNotice, setRefreshNotice] = useState<{ tone: "ok" | "new" | "error"; text: string } | null>(null);

  // Isolated custom-model probe state
  const [probingModel, setProbingModel] = useState<string | null>(null);
  const [probeResult, setProbeResult] = useState<{
    model: string;
    result?: MachineModelProbeResponse;
    error?: string;
  } | null>(null);

  // Local slider preview while dragging so pointer scrubs commit once on release.
  const [dragSliderIndex, setDragSliderIndex] = useState<number | null>(null);
  const isPointerDraggingRef = useRef(false);

  useDismissModal(isModelOpen, detailsRef, modalRef, () => {
    setQuery("");
    if (detailsRef.current) detailsRef.current.open = false;
    setIsModelOpen(false);
    detailsRef.current?.querySelector("summary")?.focus();
  });

  // Sync `<details>` open state (supports both user clicks on `<summary>` and `openModelPicker(ref)`).
  useEffect(() => {
    const details = detailsRef.current;
    if (!details) return;
    const onToggle = () => {
      setIsModelOpen(details.open);
      if (!details.open) return;
      setQuery("");
      setActiveKey(null);
      setRefreshNotice(null);
      setProbeResult(null);
      setProbingModel(null);
      requestAnimationFrame(() => {
        if (!details.open) return;
        searchRef.current?.focus();
        modalRef.current?.querySelector(".model-chip__option.is-active")?.scrollIntoView?.({ block: "nearest" });
      });
    };
    details.addEventListener("toggle", onToggle);
    return () => details.removeEventListener("toggle", onToggle);
  }, [detailsRef]);

  // Clear stale probe result when the user edits the custom model id.
  useEffect(() => {
    const trimmed = query.trim();
    if (probeResult && trimmed && probeResult.model !== trimmed && probeResult.model !== selectedModel) {
      setProbeResult(null);
    }
  }, [query, probeResult, selectedModel]);

  const typedSearch = useMemo(() => searchModels(models, query), [models, query]);
  const currentSuggestion = useMemo(
    () => (query.trim() ? null : searchModels(models, selectedModel).didYouMean),
    [models, query, selectedModel],
  );
  const search = currentSuggestion
    ? {
        ...typedSearch,
        didYouMean: currentSuggestion,
        matches: typedSearch.matches.filter((row) => row !== currentSuggestion),
      }
    : typedSearch;
  const searching = query.trim() !== "";
  const currentUnlisted = !searching && modelsQuery.isSuccess && isUnlistedModel(models, selectedModel);

  const groupedRows = useMemo(() => {
    if (searching) {
      return {
        pinned: [] as MachineModel[],
        primary: [] as MachineModel[],
        recent: [] as MachineModel[],
        more: search.matches,
        hasExplicitTiers: false,
      };
    }
    const pinned = search.matches.filter((row) => Boolean(row.pinned));
    const pinnedSet = new Set(pinned.map((row) => row.model));

    const unpinned = search.matches.filter((row) => !pinnedSet.has(row.model));
    const hasExplicitTiers = unpinned.some(
      (row) => row.tier === "primary" || row.tier === "legacy" || row.tier === "deprecated",
    );

    if (hasExplicitTiers) {
      // Provider supplied explicit curation tiers: show Primary models front
      // and center so older/deprecated history never pushes new flagship models
      // below the fold.
      const primary = unpinned.filter((row) => row.tier === "primary");
      const primarySet = new Set(primary.map((row) => row.model));
      const recent = unpinned
        .filter(
          (row) =>
            !primarySet.has(row.model) &&
            row.source === "machine" &&
            row.tier !== "deprecated",
        )
        .map((row) => ({ row, at: row.last_used_at ? Date.parse(row.last_used_at) : Number.NaN }))
        .filter((entry) => Number.isFinite(entry.at))
        .sort((a, b) => b.at - a.at)
        .slice(0, 3)
        .map((entry) => entry.row);
      const recentSet = new Set(recent.map((row) => row.model));
      const more = unpinned.filter((row) => !primarySet.has(row.model) && !recentSet.has(row.model));
      return { pinned, primary, recent, more, hasExplicitTiers: true };
    }

    const recent = unpinned
      .map((row) => ({ row, at: row.last_used_at ? Date.parse(row.last_used_at) : Number.NaN }))
      .filter((entry) => Number.isFinite(entry.at))
      .sort((a, b) => b.at - a.at)
      .slice(0, RECENT_MODEL_LIMIT)
      .map((entry) => entry.row);
    const recentSet = new Set(recent.map((row) => row.model));
    const more = unpinned.filter((row) => !recentSet.has(row.model));

    return { pinned, primary: [] as MachineModel[], recent, more, hasExplicitTiers: false };
  }, [search.matches, searching]);

  const hasAboveOlder =
    groupedRows.pinned.length > 0 ||
    groupedRows.primary.length > 0 ||
    groupedRows.recent.length > 0;
  const shouldCollapseOlder = !searching && hasAboveOlder && groupedRows.more.length > 4 && !showOlder;
  const visibleMoreRows = shouldCollapseOlder ? [] : groupedRows.more;

  const options: Option[] = [
    ...(currentUnlisted ? [{ kind: "custom", key: "current", model: selectedModel, current: true } as const] : []),
    ...(search.didYouMean
      ? [{ kind: "row", key: `s:${search.didYouMean.model}`, row: search.didYouMean, group: "suggest" } as const]
      : []),
    ...(searching
      ? [
          ...groupedRows.more.map((row) => ({ kind: "row", key: `q:${row.model}`, row, group: "results" }) as const),
        ]
      : [
          ...groupedRows.pinned.map((row) => ({ kind: "row", key: `p:${row.model}`, row, group: "pinned" }) as const),
          ...groupedRows.primary.map((row) => ({ kind: "row", key: `t:${row.model}`, row, group: "primary" }) as const),
          ...groupedRows.recent.map((row) => ({ kind: "row", key: `r:${row.model}`, row, group: "recent" }) as const),
          ...visibleMoreRows.map((row) => ({ kind: "row", key: `m:${row.model}`, row, group: "more" }) as const),
          ...(showDefault ? [{ kind: "default", key: "default" } as const] : []),
        ]),
    ...(search.custom ? [{ kind: "custom", key: "custom", model: search.custom } as const] : []),
  ];

  const selectedRow = useMemo(() => findMatchingModelRow(models, selectedModel), [models, selectedModel]);
  const defaultMatchingRow = useMemo(() => {
    if (!configuredDefault) return undefined;
    if (configuredDefault.model) {
      const byModel = findMatchingModelRow(models, configuredDefault.model);
      if (byModel) return byModel;
    }
    const target = normalizeModelText(configuredDefault.label);
    if (!target) return undefined;
    return models.find(
      (row) => normalizeModelText(row.label) === target || normalizeModelText(row.model) === target,
    );
  }, [models, configuredDefault]);

  const currentOption = searching
    ? null
    : (options.find((option) =>
        option.kind === "default"
          ? !selectedModel
          : option.kind === "custom"
            ? Boolean(option.current)
            : selectedRow
              ? option.row.model.toLowerCase() === selectedRow.model.toLowerCase()
              : option.row.model.toLowerCase() === selectedModel.toLowerCase(),
      ) ?? null);
  const active = options.find((option) => option.key === activeKey) ?? currentOption ?? options[0] ?? null;

  const harnessFallbackEfforts = useMemo(
    () =>
      providerData?.default_efforts?.length
        ? providerData.default_efforts
        : [...(CONSOLE_EFFORT_LEVELS[provider] ?? [])],
    [providerData, provider],
  );
  const activeEfforts = useMemo(() => {
    if (selectedRow) {
      if (selectedRow.efforts?.length) return selectedRow.efforts;
      if (selectedRow.effort_variants) return Object.keys(selectedRow.effort_variants);
      return harnessFallbackEfforts;
    }
    if (!selectedModel && defaultMatchingRow) {
      if (defaultMatchingRow.efforts?.length) return defaultMatchingRow.efforts;
      if (defaultMatchingRow.effort_variants) return Object.keys(defaultMatchingRow.effort_variants);
      return harnessFallbackEfforts;
    }
    return harnessFallbackEfforts;
  }, [selectedRow, selectedModel, defaultMatchingRow, harnessFallbackEfforts]);

  const variantEffort = variantEffortForModel(selectedRow, selectedModel);
  const effectiveDefaultEffort =
    selectedRow?.default_effort ??
    (!selectedModel ? configuredDefault?.effort ?? defaultMatchingRow?.default_effort : null) ??
    providerData?.default_effort ??
    null;
  const isVariantSelection = Boolean(
    selectedRow?.effort_variants || (!selectedModel && defaultMatchingRow?.effort_variants),
  );
  const rawActiveEffort = selectedRow?.effort_variants
    ? (variantEffort ?? selectedRow.default_effort ?? activeEfforts[0] ?? null)
    : ((effort?.trim().toLowerCase() || null) ?? effectiveDefaultEffort ?? null);
  const activeEffort =
    rawActiveEffort && (activeEfforts.length === 0 || activeEfforts.includes(rawActiveEffort))
      ? rawActiveEffort
      : effectiveDefaultEffort && activeEfforts.includes(effectiveDefaultEffort)
        ? effectiveDefaultEffort
        : isVariantSelection
          ? (activeEfforts[0] ?? rawActiveEffort)
          : null;
  const showReasoning = Boolean(onEffortChange) && activeEfforts.length > 0;
  const effortTriggerLabel = activeEffort ? formatEffortLabel(activeEffort) : "default";
  const explicitEffort = effort?.trim().toLowerCase() || null;
  const hasExplicitEffort = Boolean(explicitEffort && activeEfforts.includes(explicitEffort));
  const defaultEffortIndex =
    !isVariantSelection && effectiveDefaultEffort && activeEfforts.includes(effectiveDefaultEffort)
      ? activeEfforts.indexOf(effectiveDefaultEffort)
      : -1;
  const isEffortLevelActive = (level: string) =>
    isVariantSelection
      ? level === activeEffort
      : hasExplicitEffort
        ? level === activeEffort
        : level === effectiveDefaultEffort;
  const resolvedSliderIndex: number | null = (() => {
    const candidate = isVariantSelection
      ? activeEffort
      : hasExplicitEffort
        ? activeEffort
        : effectiveDefaultEffort;
    if (!candidate) return null;
    const idx = activeEfforts.indexOf(candidate);
    return idx >= 0 ? idx : null;
  })();
  const displayedSliderIndex = dragSliderIndex ?? resolvedSliderIndex;
  const sliderRangeValue = displayedSliderIndex ?? 0;
  const sliderPercent =
    displayedSliderIndex !== null && activeEfforts.length > 1
      ? (displayedSliderIndex / (activeEfforts.length - 1)) * 100
      : 0;
  const sliderValueText =
    displayedSliderIndex !== null
      ? formatEffortLabel(activeEfforts[displayedSliderIndex])
      : "default";
  const useCompactTicks = activeEfforts.length >= 7;
  const sliderStops =
    activeEfforts.length >= 3
      ? activeEfforts.map((level, index) => {
          const pct = (index / (activeEfforts.length - 1)) * 100;
          const fullLabel = formatEffortLabel(level);
          const isDefaultStop = !isVariantSelection && hasExplicitEffort && index === defaultEffortIndex;
          const isPassed = displayedSliderIndex !== null && index < displayedSliderIndex;
          const isActive =
            dragSliderIndex !== null ? index === dragSliderIndex : isEffortLevelActive(level);
          return {
            level,
            index,
            pct,
            left: `calc(8px + (100% - 16px) * ${index} / ${activeEfforts.length - 1})`,
            fullLabel,
            displayLabel: useCompactTicks ? formatCompactEffortLabel(level) : fullLabel,
            isDefaultStop,
            isPassed,
            isActive,
            isModelDefault: !isVariantSelection && index === defaultEffortIndex,
          };
        })
      : [];

  const closeModelModal = () => {
    setQuery("");
    if (detailsRef.current) detailsRef.current.open = false;
    setIsModelOpen(false);
    detailsRef.current?.querySelector("summary")?.focus();
  };

  const persistLastSelected = (nextModel: string, nextEffort: string | null) => {
    if (!deviceId || !provider) return;
    // Update the in-memory + localStorage query cache optimistically so
    // switching providers immediately remembers the chosen model.
    queryClient.setQueryData<MachineModelsResponse>(["machine-models", deviceId], (prev) => {
      if (!prev) return prev;
      const updated: MachineModelsResponse = {
        ...prev,
        providers: prev.providers.map((entry) =>
          entry.provider === provider
            ? {
                ...entry,
                recommended_model: nextModel || null,
                recommended_effort: nextEffort,
              }
            : entry,
        ),
      };
      writeCachedModels(deviceId, updated);
      return updated;
    });
    if (typeof updateModelPreferences === "function") {
      void updateModelPreferences({
        provider,
        last_selected: {
          device_id: deviceId,
          model: nextModel,
          effort: nextEffort,
        },
      }).catch(() => {
        // Persistence is best-effort; never interrupt model selection.
      });
    }
  };

  const handleTogglePin = (row: MachineModel) => {
    if (!provider) return;
    const pinId = pinIdForRow(row);
    const currentPins = providerData?.pinned_models ?? models.filter((m) => m.pinned).map(pinIdForRow);
    const isCurrentlyPinned = Boolean(row.pinned) || currentPins.some((p) => rowMatchesPin(row, p));
    const nextPins = isCurrentlyPinned
      ? currentPins.filter((p) => !rowMatchesPin(row, p))
      : [pinId, ...currentPins.filter((p) => p.toLowerCase() !== pinId.toLowerCase())];

    if (deviceId) {
      queryClient.setQueryData<MachineModelsResponse>(["machine-models", deviceId], (prev) => {
        if (!prev) return prev;
        const updated: MachineModelsResponse = {
          ...prev,
          providers: prev.providers.map((entry) => {
            if (entry.provider !== provider) return entry;
            return {
              ...entry,
              pinned_models: nextPins,
              models: entry.models.map((m) => ({
                ...m,
                pinned: nextPins.some((p) => rowMatchesPin(m, p)),
              })),
            };
          }),
        };
        writeCachedModels(deviceId, updated);
        return updated;
      });
    }

    if (typeof updateModelPreferences === "function") {
      void updateModelPreferences({ provider, pinned: nextPins }).catch(() => {
        // Revert via refetch if server rejected.
        if (deviceId) {
          void queryClient.invalidateQueries({ queryKey: ["machine-models", deviceId] });
        }
      });
    }
  };

  const handleRefreshCatalog = async () => {
    if (!deviceId || refreshing) return;
    setRefreshing(true);
    setRefreshNotice(null);
    try {
      const refreshed = await refreshMachineModels(deviceId, { provider, force: true });
      const data: MachineModelsResponse = {
        device_id: refreshed.device_id,
        providers: refreshed.providers,
      };
      queryClient.setQueryData(["machine-models", deviceId], data);
      writeCachedModels(deviceId, data);
      const added = refreshed.newly_discovered ?? [];
      const firstErr = refreshed.errors?.find((e) => e.provider === provider) ?? refreshed.errors?.[0];
      if (firstErr) {
        setRefreshNotice({ tone: "error", text: firstErr.message });
      } else if (added.length > 0) {
        setRefreshNotice({
          tone: "new",
          text: `${added.length} new model${added.length === 1 ? "" : "s"} found`,
        });
      } else {
        setRefreshNotice({ tone: "ok", text: "Up to date" });
      }
    } catch (err) {
      const msg = err instanceof Error ? err.message : "Refresh failed";
      setRefreshNotice({ tone: "error", text: msg });
    } finally {
      setRefreshing(false);
    }
  };

  const handleProbeModel = async (candidateModel: string) => {
    const target = candidateModel.trim();
    if (!deviceId || !target || probingModel) return;
    setProbingModel(target);
    setProbeResult(null);
    try {
      const result = await probeMachineModel(deviceId, {
        provider,
        model: target,
        effort: activeEffort,
      });
      setProbeResult({ model: target, result });
      // Antigravity/Cursor probes refresh the machine's live catalog too.
      if (deviceId) {
        void queryClient.invalidateQueries({ queryKey: ["machine-models", deviceId] });
      }
    } catch (err) {
      const msg = err instanceof Error ? err.message : "Test failed";
      setProbeResult({ model: target, error: msg });
    } finally {
      setProbingModel(null);
    }
  };

  const applyModelAndEffort = (
    nextModel: string,
    row?: MachineModel,
    chosenEffort?: string | null,
    keepOpen = false,
  ) => {
    if (row?.effort_variants) {
      const targetEffort =
        chosenEffort && row.effort_variants[chosenEffort]
          ? chosenEffort
          : activeEffort && row.effort_variants[activeEffort]
            ? activeEffort
            : row.default_effort && row.effort_variants[row.default_effort]
              ? row.default_effort
              : null;
      const wireModel = (targetEffort && row.effort_variants[targetEffort]) || row.model;
      onChange(wireModel);
      onEffortChange?.(null);
      persistLastSelected(wireModel, null);
      if (keepOpen) {
        setQuery("");
        setActiveKey(null);
      } else {
        closeModelModal();
      }
      return;
    }
    if (!nextModel) {
      onChange("");
      onEffortChange?.(null);
      persistLastSelected("", null);
      closeModelModal();
      return;
    }
    onChange(nextModel);
    let resolvedEffort: string | null = null;
    if (onEffortChange) {
      const levels = row
        ? (row.efforts?.length ? row.efforts : harnessFallbackEfforts)
        : harnessFallbackEfforts;
      if (levels.length === 0) {
        resolvedEffort = null;
        onEffortChange(null);
      } else if (chosenEffort && levels.includes(chosenEffort)) {
        resolvedEffort = chosenEffort;
        onEffortChange(chosenEffort);
        rememberModelEffort(provider, nextModel, chosenEffort);
      } else {
        const remembered = readModelEffort(provider, nextModel);
        const currentClean = effort?.trim().toLowerCase() ?? null;
        resolvedEffort =
          (remembered && levels.includes(remembered) ? remembered : null) ??
          (currentClean && levels.includes(currentClean) ? currentClean : null) ??
          (row?.default_effort && levels.includes(row.default_effort) ? row.default_effort : null) ??
          (providerData?.default_effort && levels.includes(providerData.default_effort)
            ? providerData.default_effort
            : null) ??
          null;
        onEffortChange(resolvedEffort);
      }
    }
    persistLastSelected(nextModel, resolvedEffort);
    if (keepOpen) {
      setQuery("");
      setActiveKey(null);
    } else {
      closeModelModal();
    }
  };

  // Reset any in-progress slider preview when the active model or catalog changes.
  useEffect(() => {
    setDragSliderIndex(null);
    isPointerDraggingRef.current = false;
  }, [selectedModel, provider]);

  const rowHasReasoning = (row: MachineModel) => {
    if (!onEffortChange) return false;
    if (row.efforts?.length) return true;
    if (row.effort_variants && Object.keys(row.effort_variants).length > 0) return true;
    return harnessFallbackEfforts.length > 0;
  };

  const pickOption = (option: Option) => {
    if (option.kind === "default") {
      applyModelAndEffort("");
    } else if (option.kind === "custom") {
      applyModelAndEffort(option.model);
    } else {
      // Keep the modal open only when the picked row actually renders a
      // reasoning footer with Done, so rows without efforts never strand the user.
      applyModelAndEffort(option.row.model, option.row, undefined, rowHasReasoning(option.row));
    }
  };

  const handleEffortSelect = (level: string | null) => {
    const targetRow = selectedRow ?? (!selectedModel ? defaultMatchingRow : undefined);
    if (level === null) {
      onEffortChange?.(null);
      const keyModel = targetRow?.model || selectedModel;
      if (keyModel) clearModelEffort(provider, keyModel);
      if (selectedModel) persistLastSelected(selectedModel, null);
    } else if (targetRow?.effort_variants?.[level]) {
      const wire = targetRow.effort_variants[level];
      onChange(wire);
      onEffortChange?.(null);
      persistLastSelected(wire, null);
    } else {
      onEffortChange?.(level);
      const keyModel = targetRow?.model || selectedModel;
      if (keyModel) rememberModelEffort(provider, keyModel, level);
      if (selectedModel) persistLastSelected(selectedModel, level);
    }
  };

  const optionModelId = (option: Option): string | null =>
    option.kind === "default"
      ? (configuredDefault?.model ?? null)
      : option.kind === "custom"
        ? option.model
        : option.row.model;

  const prefillQuery = (modelId: string) => {
    setQuery(modelId);
    setActiveKey(null);
    requestAnimationFrame(() => {
      const input = searchRef.current;
      if (!input) return;
      input.focus();
      const end = modelId.length;
      input.setSelectionRange(end, end);
    });
  };

  const unlisted = modelsQuery.isSuccess && isUnlistedModel(models, selectedModel);
  const selectedNeedsUpdate = Boolean(selectedRow?.update_required);
  const baseChipLabel = selectedModel
    ? selectedRow?.label || selectedModel
    : configuredDefault
      ? configuredDefault.label
      : allowDefault
        ? "Default model"
        : "Choose a model";
  const chipLabel =
    !showReasoning && variantEffort && !baseChipLabel.toLowerCase().includes(variantEffort)
      ? `${baseChipLabel} · ${formatEffortLabel(variantEffort)}`
      : baseChipLabel;
  const chipRoute = selectedModel
    ? (selectedRow?.upstream_provider ?? null)
    : (configuredDefault?.upstream_provider ?? defaultMatchingRow?.upstream_provider ?? null);
  const chipTitle = selectedNeedsUpdate
    ? `${baseChipLabel} requires ${providerLabel} ${selectedRow?.min_cli_version}+ on ${thisMachine}`
    : unlisted
      ? `${selectedModel} is not on ${thisMachine}'s list for ${providerLabel}`
      : `${selectedModel || `${providerLabel}'s default on ${thisMachine}`}${showReasoning ? ` · reasoning ${effortTriggerLabel}` : ""}`;

  const renderProbeVerdict = (candidateModel: string) => {
    if (!probeResult || probeResult.model !== candidateModel) return null;
    if (probeResult.error) {
      return (
        <div className="model-probe-verdict model-probe-verdict--error" data-testid={`${testId}-probe-result`}>
          <span className="model-probe-verdict__badge">Test failed</span>
          <span className="model-probe-verdict__copy">{probeResult.error}</span>
        </div>
      );
    }
    const res = probeResult.result;
    if (!res) return null;
    const tone =
      res.status === "verified"
        ? "ok"
        : res.status === "update_required"
          ? "warn"
          : "error";
    const badgeText =
      res.status === "verified"
        ? "Verified"
        : res.status === "update_required"
          ? "Update CLI"
          : res.status === "auth_required"
            ? "Sign-in needed"
            : res.status === "quota_exceeded"
              ? "Quota limit"
              : "Rejected";
    const resolved = res.resolved_model?.trim();
    const resolvedDiffers = Boolean(resolved && resolved.toLowerCase() !== candidateModel.toLowerCase());
    return (
      <div className={`model-probe-verdict model-probe-verdict--${tone}`} data-testid={`${testId}-probe-result`}>
        <div className="model-probe-verdict__head">
          <span className="model-probe-verdict__badge">{badgeText}</span>
          <span className="model-probe-verdict__copy">{res.message}</span>
          {res.ok && resolved ? (
            <button
              type="button"
              className="model-probe-verdict__apply"
              onClick={() => applyModelAndEffort(resolved, findMatchingModelRow(models, resolved))}
            >
              {resolvedDiffers ? `Use ${resolved}` : "Use model"}
            </button>
          ) : null}
        </div>
        {res.detail ? <div className="model-probe-verdict__detail">{res.detail}</div> : null}
        {res.suggested_models.length > 0 ? (
          <div className="model-probe-verdict__suggestions">
            <span>Did you mean:</span>
            {res.suggested_models.map((suggestion) => (
              <button
                key={suggestion}
                type="button"
                className="model-probe-verdict__suggestion"
                onClick={() => applyModelAndEffort(suggestion, findMatchingModelRow(models, suggestion))}
              >
                <code>{suggestion}</code>
              </button>
            ))}
          </div>
        ) : null}
      </div>
    );
  };

  const renderOption = (option: Option) => {
    const isActive = active?.key === option.key;
    const common = {
      id: `${listId}-${option.key}`,
      isActive,
      onHover: () => setActiveKey(option.key),
      onPick: () => pickOption(option),
    };
    if (option.kind === "default") {
      return (
        <OptionRow
          key={option.key}
          {...common}
          selected={!selectedModel}
          name="Default"
          detail={
            configuredDefault ? (
              <span className="model-chip__default-detail">
                <span>{configuredDefault.label}</span>
                {configuredDefault.upstream_provider ? (
                  <RoutePill route={configuredDefault.upstream_provider} compact />
                ) : null}
                {configuredDefault.effort ? (
                  <span className="model-chip__default-effort">· {formatEffortLabel(configuredDefault.effort)}</span>
                ) : null}
                <span>· from {providerLabel}'s config</span>
              </span>
            ) : (
              `${providerLabel}'s config on ${thisMachine} decides`
            )
          }
        />
      );
    }
    if (option.kind === "custom") {
      const canTest = Boolean(deviceId) && providerData?.supports_probe !== false;
      const isTestingThis = probingModel === option.model;
      return (
        <div key={option.key} className="model-custom-card">
          <OptionRow
            {...common}
            selected={Boolean(option.current)}
            caution
            name={
              option.current ? (
                <code>{option.model}</code>
              ) : (
                <>
                  Use <code>{option.model}</code>
                </>
              )
            }
            detail={`Not on ${thisMachine}'s list. ${providerLabel} may reject it.`}
            onEdit={option.current ? () => prefillQuery(option.model) : undefined}
            editLabel={option.current ? option.model : undefined}
            actionSlot={
              canTest ? (
                <button
                  type="button"
                  className="model-chip__test-btn"
                  disabled={Boolean(probingModel)}
                  onMouseDown={(event) => event.preventDefault()}
                  onClick={(event) => {
                    event.stopPropagation();
                    void handleProbeModel(option.model);
                  }}
                  data-testid={`${testId}-probe`}
                >
                  {isTestingThis ? "Testing…" : `Test on ${thisMachine}`}
                </button>
              ) : null
            }
            testId={option.current ? `${testId}-current` : `${testId}-custom`}
          />
          {renderProbeVerdict(option.model)}
        </div>
      );
    }

    const { row } = option;
    const isRowSelected = selectedRow
      ? row.model.toLowerCase() === selectedRow.model.toLowerCase()
      : row.model.toLowerCase() === selectedModel.toLowerCase();
    const ranOn = row.source === "history" && row.device_id !== deviceId ? machineLabel(row.device_id) : null;
    const titleText = row.label || row.model;
    const showWireSubtitle = row.model.toLowerCase() !== titleText.toLowerCase();
    const rowDetail =
      showWireSubtitle || ranOn || row.description ? (
        <span className="model-chip__row-meta">
          {showWireSubtitle ? <code>{row.model}</code> : null}
          {showWireSubtitle && ranOn ? " · " : ""}
          {ranOn ? <span>on {ranOn}</span> : null}
          {(showWireSubtitle || ranOn) && row.description ? " · " : ""}
          {row.description ? <span className="model-chip__row-desc">{row.description}</span> : null}
        </span>
      ) : null;

    return (
      <OptionRow
        key={option.key}
        {...common}
        selected={isRowSelected}
        caution={Boolean(row.update_required)}
        name={
          <span className="model-chip__option-title-line">
            {row.source === "history" ? (
              <span
                className="model-chip__caution-dot"
                title="Used before, not listed on this machine. Availability is unverified."
                aria-hidden="true"
              />
            ) : null}
            <span className="model-chip__option-title-text">{titleText}</span>
            {row.upstream_provider ? <RoutePill route={row.upstream_provider} /> : null}
            {row.is_new ? <span className="model-badge model-badge--new">New</span> : null}
            {row.update_required ? (
              <span
                className="model-badge model-badge--update"
                title={`Requires ${providerLabel} ${row.min_cli_version}+ (${thisMachine} has ${providerData?.cli_version ?? "an older version"})`}
              >
                Update CLI {row.min_cli_version ? `(${row.min_cli_version}+)` : ""}
              </span>
            ) : null}
            {row.tier === "deprecated" ? (
              <span className="model-badge model-badge--legacy">Legacy</span>
            ) : null}
          </span>
        }
        detail={rowDetail}
        trailing={row.last_used_at ? compactAgo(row.last_used_at) : null}
        pinned={Boolean(row.pinned)}
        onTogglePin={() => handleTogglePin(row)}
        onEdit={() => prefillQuery(row.model)}
        editLabel={row.model}
      />
    );
  };

  const suggestOptions = options.filter((option) => option.kind === "row" && option.group === "suggest");
  const defaultOptions = options.filter((option) => option.kind === "default");
  const pinnedOptions = options.filter((option) => option.kind === "row" && option.group === "pinned");
  const recentOptions = options.filter((option) => option.kind === "row" && option.group === "recent");
  const primaryOptions = options.filter((option) => option.kind === "row" && option.group === "primary");
  const moreOptions = options.filter((option) => option.kind === "row" && option.group === "more");
  const resultOptions = options.filter((option) => option.kind === "row" && option.group === "results");
  const currentOptions = options.filter((option) => option.kind === "custom" && option.current);
  const customOptions = options.filter((option) => option.kind === "custom" && !option.current);
  const loading = modelsQuery.isLoading && models.length === 0;
  const failed = modelsQuery.isError && models.length === 0;
  const fetchedAgo = providerData?.catalog_fetched_at ? compactAgo(providerData.catalog_fetched_at) : null;
  const canRefresh = Boolean(deviceId) && providerData?.supports_refresh !== false;

  const modalContent = isModelOpen ? (
    <div
      className="model-modal-backdrop"
      onMouseDown={(event) => {
        if (event.target === event.currentTarget) {
          closeModelModal();
        }
      }}
    >
      <div
        ref={modalRef}
        className="model-modal"
        role="dialog"
        aria-modal="true"
        aria-labelledby={titleId}
        data-popover-panel
        data-testid={`${testId}-dialog`}
      >
        <div className="model-chip__header">
          <div className="model-chip__header-left">
            <span className="model-chip__title" id={titleId}>
              Model
            </span>
            <span className="model-chip__meta-line">
              <span className="model-chip__context">
                {providerLabel} on {thisMachine}
              </span>
              {providerData?.cli_version ? (
                <span className="model-chip__version" title={`${providerLabel} CLI version on ${thisMachine}`}>
                  v{providerData.cli_version}
                </span>
              ) : null}
            </span>
          </div>
          <div className="model-chip__header-actions">
            {refreshNotice ? (
              <span
                className={`model-chip__refresh-note model-chip__refresh-note--${refreshNotice.tone}`}
                data-testid={`${testId}-refresh-status`}
              >
                {refreshNotice.text}
              </span>
            ) : fetchedAgo ? (
              <span className="model-chip__fetched-age" title="Last catalog refresh">
                Updated {fetchedAgo}
              </span>
            ) : null}
            {canRefresh ? (
              <button
                type="button"
                className={`model-chip__refresh-btn${refreshing ? " is-spinning" : ""}`}
                onClick={() => void handleRefreshCatalog()}
                disabled={refreshing}
                title={`Pull latest ${providerLabel} models from ${thisMachine}`}
                data-testid={`${testId}-refresh`}
              >
                <RefreshIcon />
                <span>{refreshing ? "Refreshing…" : "Refresh"}</span>
              </button>
            ) : null}
            <button
              type="button"
              className="model-chip__close-btn"
              onClick={closeModelModal}
              aria-label="Close model picker"
            >
              <CloseIcon />
            </button>
          </div>
        </div>

        <label className="model-chip__search">
          <svg width="15" height="15" viewBox="0 0 16 16" aria-hidden="true">
            <circle cx="7" cy="7" r="4.75" fill="none" stroke="currentColor" strokeWidth="1.5" />
            <path d="m10.5 10.5 3 3" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" />
          </svg>
          <input
            ref={searchRef}
            type="text"
            value={query}
            onChange={(event) => {
              setQuery(event.target.value);
              setActiveKey(null);
            }}
            onKeyDown={(event) => {
              if (event.key === "ArrowDown" || event.key === "ArrowUp") {
                event.preventDefault();
                if (!options.length) return;
                const index = active ? options.indexOf(active) : -1;
                const step = event.key === "ArrowDown" ? 1 : -1;
                const next = options[(index + step + options.length) % options.length];
                setActiveKey(next.key);
                document.getElementById(`${listId}-${next.key}`)?.scrollIntoView({ block: "nearest" });
              } else if (event.key === "Tab" && active) {
                const modelId = optionModelId(active);
                if (modelId && query.trim() !== modelId) {
                  event.preventDefault();
                  prefillQuery(modelId);
                }
              } else if (event.key === "Enter") {
                event.preventDefault();
                event.stopPropagation();
                if (active) pickOption(active);
              }
            }}
            placeholder="Search or enter a model id"
            role="combobox"
            aria-expanded={isModelOpen}
            aria-autocomplete="list"
            aria-label="Search models or enter a model id"
            aria-controls={listId}
            aria-activedescendant={active ? `${listId}-${active.key}` : undefined}
            autoComplete="off"
            spellCheck={false}
            data-testid={`${testId}-input`}
          />
          {query ? (
            <button
              type="button"
              className="model-chip__search-clear"
              aria-label="Clear search"
              onClick={() => {
                setQuery("");
                searchRef.current?.focus();
              }}
            >
              <CloseIcon />
            </button>
          ) : null}
        </label>

        <div className="model-chip__list" id={listId} role="listbox" aria-label="Models">
          {currentOptions.length ? <Group label="Current" /> : null}
          {currentOptions.map(renderOption)}
          {suggestOptions.length ? <Group label="Did you mean" /> : null}
          {suggestOptions.map(renderOption)}
          {searching ? (
            <>
              {resultOptions.length ? <Group label="Results" /> : null}
              {resultOptions.map(renderOption)}
            </>
          ) : (
            <>
              {pinnedOptions.length ? <Group label="Pinned" /> : null}
              {pinnedOptions.map(renderOption)}
              {primaryOptions.length ? <Group label="Primary" /> : null}
              {primaryOptions.map(renderOption)}
              {recentOptions.length ? <Group label="Recent" /> : null}
              {recentOptions.map(renderOption)}
              {shouldCollapseOlder ? (
                <button
                  type="button"
                  className="model-chip__expand-older"
                  onClick={() => setShowOlder(true)}
                  data-testid={`${testId}-show-older`}
                >
                  Show {groupedRows.more.length} older / other models
                </button>
              ) : moreOptions.length ? (
                <>
                  <Group label={hasAboveOlder ? "More models" : "Models"} />
                  {moreOptions.map(renderOption)}
                </>
              ) : null}
              {defaultOptions.length ? (
                <>
                  <Group label="CLI config" />
                  {defaultOptions.map(renderOption)}
                </>
              ) : null}
            </>
          )}
          {customOptions.length && options.length > 1 ? <div className="model-chip__divider" /> : null}
          {customOptions.map(renderOption)}
          {loading ? <div className="model-chip__note">Loading models…</div> : null}
          {failed ? (
            <div className="model-chip__note">Couldn't load models. You can still enter an id.</div>
          ) : null}
          {!loading && !failed && !searching && models.length === 0 ? (
            <div className="model-chip__note">
              {thisMachine} hasn't listed {providerLabel} models yet. Click Refresh or enter an id.
            </div>
          ) : null}
        </div>

        {showReasoning ? (
          <div className="model-chip__reasoning" data-testid={effortTestId}>
            <div className="model-chip__reasoning-head">
              <span className="model-chip__reasoning-title">Reasoning</span>
              <span className="model-chip__reasoning-model">
                {baseChipLabel}
                {effectiveDefaultEffort ? (
                  <span className="model-chip__reasoning-hint">
                    {" "}· default {formatEffortLabel(effectiveDefaultEffort)}
                  </span>
                ) : null}
              </span>
              {!isVariantSelection ? (
                <button
                  type="button"
                  className={`model-chip__reasoning-default${hasExplicitEffort ? "" : " is-active"}`}
                  aria-pressed={!hasExplicitEffort}
                  title={
                    effectiveDefaultEffort
                      ? `Use default (${formatEffortLabel(effectiveDefaultEffort)})`
                      : "Use provider default"
                  }
                  onClick={() => handleEffortSelect(null)}
                >
                  Default
                </button>
              ) : null}
              <button
                type="button"
                className="model-chip__done-btn"
                onClick={closeModelModal}
              >
                Done
              </button>
            </div>
            {activeEfforts.length <= 2 ? (
              <div className="model-chip__effort-segments" role="group" aria-label="Reasoning effort">
                {activeEfforts.map((level) => {
                  const activeLevel = isEffortLevelActive(level);
                  return (
                    <button
                      key={level}
                      type="button"
                      aria-pressed={activeLevel}
                      className={`model-chip__effort-segment${activeLevel ? " is-active" : ""}`}
                      onClick={() => handleEffortSelect(level)}
                    >
                      {formatEffortLabel(level)}
                    </button>
                  );
                })}
              </div>
            ) : (
              <div className="model-chip__slider-wrap">
                <div className="model-chip__detent-track-box">
                  <div className="model-chip__detent-rail" aria-hidden="true">
                    <div
                      className="model-chip__detent-fill"
                      style={{ width: `${sliderPercent}%` }}
                    />
                    {sliderStops.map((stop) => (
                      <span
                        key={stop.level}
                        className={`model-chip__detent-dot${stop.isPassed ? " is-passed" : ""}${stop.isDefaultStop ? " is-default" : ""}`}
                        style={{ left: `${stop.pct}%` }}
                      />
                    ))}
                  </div>
                  <input
                    type="range"
                    min={0}
                    max={activeEfforts.length - 1}
                    step={1}
                    value={sliderRangeValue}
                    onPointerDown={() => {
                      isPointerDraggingRef.current = true;
                    }}
                    onPointerUp={(event) => {
                      if (!isPointerDraggingRef.current) return;
                      isPointerDraggingRef.current = false;
                      const nextIdx = dragSliderIndex ?? Number((event.target as HTMLInputElement).value);
                      setDragSliderIndex(null);
                      const level = activeEfforts[nextIdx];
                      if (level) handleEffortSelect(level);
                    }}
                    onPointerCancel={() => {
                      isPointerDraggingRef.current = false;
                      setDragSliderIndex(null);
                    }}
                    onBlur={() => {
                      if (!isPointerDraggingRef.current) return;
                      isPointerDraggingRef.current = false;
                      const pending = dragSliderIndex;
                      setDragSliderIndex(null);
                      if (pending !== null && activeEfforts[pending]) {
                        handleEffortSelect(activeEfforts[pending]);
                      }
                    }}
                    onChange={(event) => {
                      const nextIdx = Number(event.target.value);
                      if (isPointerDraggingRef.current) {
                        setDragSliderIndex(nextIdx);
                        return;
                      }
                      const level = activeEfforts[nextIdx];
                      if (level) handleEffortSelect(level);
                    }}
                    className={`model-chip__slider${displayedSliderIndex === null ? " is-unset" : ""}`}
                    aria-label={`Reasoning effort for ${baseChipLabel}`}
                    aria-valuetext={sliderValueText}
                    data-testid={`${testId}-slider`}
                  />
                </div>
                <div className="model-chip__ticks" role="presentation">
                  {sliderStops.map((stop) => (
                    <button
                      key={stop.level}
                      type="button"
                      tabIndex={-1}
                      aria-label={stop.fullLabel}
                      aria-pressed={stop.isActive}
                      title={stop.isModelDefault ? `${stop.fullLabel} (model default)` : stop.fullLabel}
                      className={`model-chip__tick-btn${stop.isActive ? " is-active" : ""}${stop.isDefaultStop ? " is-default" : ""}`}
                      style={{ left: stop.left }}
                      onClick={() => {
                        setDragSliderIndex(null);
                        handleEffortSelect(stop.level);
                      }}
                    >
                      {stop.displayLabel}
                    </button>
                  ))}
                </div>
              </div>
            )}
          </div>
        ) : null}
      </div>
    </div>
  ) : null;

  return (
    <div className="model-capsule">
      <details ref={detailsRef} className="model-chip" data-testid={testId}>
        <summary
          aria-haspopup="dialog"
          aria-label={`Model: ${chipLabel}${showReasoning ? `, reasoning ${effortTriggerLabel}` : ""}`}
          title={chipTitle}
        >
          {unlisted || selectedNeedsUpdate ? (
            <span className="model-chip__caution-dot" aria-hidden="true" />
          ) : null}
          {chipRoute ? <RoutePill route={chipRoute} compact /> : null}
          <span className="model-chip__label">{chipLabel}</span>
          {showReasoning ? (
            <span className="model-chip__summary-effort">
              <EffortBars level={activeEffort ?? effectiveDefaultEffort ?? "medium"} />
              <span>{effortTriggerLabel}</span>
            </span>
          ) : null}
          <svg className="model-chip__caret" width="10" height="10" viewBox="0 0 10 10" aria-hidden="true">
            <path
              d="M2 6.5 5 3.5l3 3"
              fill="none"
              stroke="currentColor"
              strokeWidth="1.5"
              strokeLinecap="round"
              strokeLinejoin="round"
            />
          </svg>
        </summary>
      </details>
      {modalContent && typeof document !== "undefined" ? createPortal(modalContent, document.body) : null}
    </div>
  );
}

/** Open a picker from another control (the "Model unavailable" banner's "Pick another model" button). */
export function openModelPicker(ref: RefObject<HTMLDetailsElement | null>) {
  const details = ref.current;
  if (!details) return;
  details.open = true;
  details.scrollIntoView({ block: "nearest" });
}

const CACHE_PREFIX = "longhouse.machineModels.v3:";
const MODELS_STALE_MS = 60_000;

type CachedModels = { savedAt: number; data: MachineModelsResponse };

function readCachedModels(deviceId: string): CachedModels | undefined {
  try {
    const raw = window.localStorage.getItem(CACHE_PREFIX + deviceId);
    if (!raw) return undefined;
    const parsed = JSON.parse(raw) as CachedModels;
    return Array.isArray(parsed?.data?.providers) ? parsed : undefined;
  } catch {
    return undefined;
  }
}

function writeCachedModels(deviceId: string, data: MachineModelsResponse) {
  try {
    window.localStorage.setItem(CACHE_PREFIX + deviceId, JSON.stringify({ savedAt: Date.now(), data }));
  } catch {
    // Storage full or blocked: the in-memory query still serves this tab.
  }
}

/**
 * One machine's models for every provider, fetched once and kept: the last
 * answer paints at once (from this tab or localStorage), and a background
 * refresh runs only when it is over a minute old. Switching agents never asks
 * the server again. The launch form reads the same query to pick a starting model.
 */
export function useMachineModels(deviceId: string | null, provider: string) {
  const query = useQuery({
    queryKey: ["machine-models", deviceId],
    queryFn: async () => {
      const data = await fetchMachineModels(deviceId!);
      writeCachedModels(deviceId!, data);
      return data;
    },
    enabled: Boolean(deviceId),
    staleTime: MODELS_STALE_MS,
    gcTime: 30 * 60_000,
    initialData: () => (deviceId ? readCachedModels(deviceId)?.data : undefined),
    initialDataUpdatedAt: () => (deviceId ? readCachedModels(deviceId)?.savedAt : undefined),
  });
  const data: MachineProviderModels | null = useMemo(
    () =>
      (Array.isArray(query.data?.providers) ? query.data.providers : []).find((entry) => entry.provider === provider) ??
      (query.data ? { provider, default: null, models: [] } : null),
    [query.data, provider],
  );
  return {
    data,
    isSuccess: query.isSuccess,
    isError: query.isError,
    isLoading: query.isLoading,
  };
}

export function RoutePill({ route, compact = false }: { route: string; compact?: boolean }) {
  const normalized = route.trim().toLowerCase();
  const variant = ["bedrock", "cursor", "google", "openrouter", "vertex"].includes(normalized)
    ? ` model-route-pill--${normalized}`
    : "";
  return (
    <span className={`model-route-pill${variant}${compact ? " model-route-pill--compact" : ""}`}>
      {normalized}
    </span>
  );
}

function EffortBars({ level }: { level: string }) {
  const count = effortSignalBars(level);
  return (
    <span className="effort-bars" aria-hidden="true">
      {[1, 2, 3, 4].map((index) => (
        <i key={index} className={index <= count ? "is-on" : undefined} />
      ))}
    </span>
  );
}

function Group({ label }: { label: string }) {
  return (
    <div className="model-chip__group" role="presentation">
      {label}
    </div>
  );
}

function OptionRow({
  id,
  selected,
  isActive,
  name,
  detail,
  trailing = null,
  caution = false,
  pinned = false,
  onPick,
  onHover,
  onEdit,
  editLabel,
  onTogglePin,
  actionSlot = null,
  testId,
}: {
  id: string;
  selected: boolean;
  isActive: boolean;
  name: React.ReactNode;
  detail: React.ReactNode;
  trailing?: string | null;
  caution?: boolean;
  pinned?: boolean;
  onPick: () => void;
  onHover: () => void;
  onEdit?: () => void;
  editLabel?: string;
  onTogglePin?: () => void;
  actionSlot?: React.ReactNode;
  testId?: string;
}) {
  return (
    <div
      className={`model-chip__option${selected ? " is-selected" : ""}${isActive ? " is-active" : ""}${caution ? " is-caution" : ""}`}
      onMouseMove={onHover}
    >
      <div className="model-chip__option-body">
        <div
          id={id}
          role="option"
          tabIndex={-1}
          aria-selected={selected}
          className="model-chip__option-main"
          onMouseDown={(event) => event.preventDefault()}
          onClick={onPick}
          data-testid={testId}
        >
          <span className="model-chip__option-copy">
            <span className="model-chip__option-name">{name}</span>
            {detail ? <small>{detail}</small> : null}
          </span>
          {trailing ? <span className="model-chip__option-when">{trailing}</span> : null}
          <span className="model-chip__option-mark" aria-hidden="true">
            {selected ? <CheckIcon /> : null}
          </span>
        </div>
      </div>
      {actionSlot ? <div className="model-chip__option-slot">{actionSlot}</div> : null}
      {onTogglePin ? (
        <button
          type="button"
          className={`model-chip__option-pin${pinned ? " is-pinned" : ""}`}
          aria-label={pinned ? `Unpin ${editLabel ?? "model"}` : `Pin ${editLabel ?? "model"}`}
          aria-pressed={pinned}
          title={pinned ? "Remove from pinned models" : "Pin to favorites"}
          onMouseDown={(event) => event.preventDefault()}
          onClick={(event) => {
            event.stopPropagation();
            onTogglePin();
          }}
        >
          <StarIcon filled={pinned} />
        </button>
      ) : null}
      {onEdit ? (
        <button
          type="button"
          className="model-chip__option-edit"
          aria-label={`Edit ${editLabel ?? "model id"}`}
          title="Copy ID into search to edit"
          onMouseDown={(event) => event.preventDefault()}
          onClick={(event) => {
            event.stopPropagation();
            onEdit();
          }}
        >
          <EditIcon />
        </button>
      ) : null}
    </div>
  );
}

function useDismissModal(
  isOpen: boolean,
  detailsRef: RefObject<HTMLDetailsElement | null>,
  modalRef: RefObject<HTMLDivElement | null>,
  onClose: () => void,
) {
  useEffect(() => {
    if (!isOpen) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
        event.stopPropagation();
        onClose();
      }
    };
    const onPointerDown = (event: PointerEvent) => {
      const target = event.target as Node | null;
      if (!target) return;
      if (detailsRef.current?.contains(target) || modalRef.current?.contains(target)) {
        return;
      }
      onClose();
    };
    document.addEventListener("keydown", onKeyDown, true);
    document.addEventListener("pointerdown", onPointerDown);
    return () => {
      document.removeEventListener("keydown", onKeyDown, true);
      document.removeEventListener("pointerdown", onPointerDown);
    };
  }, [isOpen, detailsRef, modalRef, onClose]);
}

/** "now", "12m", "3h", "5d", then a date: a recency column, read at a glance. */
function compactAgo(at: string): string | null {
  const ms = Date.parse(at);
  if (Number.isNaN(ms)) return null;
  const minutes = Math.max(0, Math.round((Date.now() - ms) / 60_000));
  if (minutes < 1) return "now";
  if (minutes < 60) return `${minutes}m ago`;
  const hours = Math.round(minutes / 60);
  if (hours < 24) return `${hours}h ago`;
  const days = Math.round(hours / 24);
  if (days < 30) return `${days}d ago`;
  return new Date(ms).toLocaleDateString(undefined, { month: "short", day: "numeric" });
}

function CheckIcon() {
  return (
    <svg className="model-chip__check" width="14" height="14" viewBox="0 0 14 14" aria-hidden="true">
      <path
        d="M3 7.5 5.8 10 11 4"
        fill="none"
        stroke="currentColor"
        strokeWidth="1.8"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

function StarIcon({ filled }: { filled: boolean }) {
  return (
    <svg width="14" height="14" viewBox="0 0 16 16" aria-hidden="true">
      <path
        d="M8 2.1l1.78 3.6 3.97.58-2.88 2.8.68 3.96L8 11.17l-3.55 1.87.68-3.96-2.88-2.8 3.97-.58L8 2.1Z"
        fill={filled ? "currentColor" : "none"}
        stroke="currentColor"
        strokeWidth="1.35"
        strokeLinejoin="round"
      />
    </svg>
  );
}

function EditIcon() {
  return (
    <svg width="13" height="13" viewBox="0 0 16 16" aria-hidden="true">
      <path
        d="M11.6 2.4a1.4 1.4 0 0 1 2 2L6.2 11.8l-3 .8.8-3 7.6-7.2Z"
        fill="none"
        stroke="currentColor"
        strokeWidth="1.4"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

function RefreshIcon() {
  return (
    <svg width="13" height="13" viewBox="0 0 16 16" aria-hidden="true">
      <path
        d="M13.5 8a5.5 5.5 0 1 1-1.35-3.6M13.5 2.5v2.9h-2.9"
        fill="none"
        stroke="currentColor"
        strokeWidth="1.5"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

function CloseIcon() {
  return (
    <svg width="14" height="14" viewBox="0 0 16 16" aria-hidden="true">
      <path
        d="M4.2 4.2 11.8 11.8M11.8 4.2 4.2 11.8"
        fill="none"
        stroke="currentColor"
        strokeWidth="1.6"
        strokeLinecap="round"
      />
    </svg>
  );
}

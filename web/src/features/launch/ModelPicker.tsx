import { useEffect, useId, useMemo, useRef, useState, type RefObject } from "react";
import { useQuery } from "@tanstack/react-query";
import {
  fetchMachineModels,
  type MachineModel,
  type MachineModelsResponse,
  type MachineProviderModels,
} from "@/shared/api/index";
import {
  clearModelEffort,
  CONSOLE_EFFORT_LEVELS,
  effortSignalBars,
  formatEffortLabel,
  readModelEffort,
  rememberModelEffort,
} from "@/shared/lib/consoleEffort";
import { getProviderLabel } from "@/shared/lib/providers";
import {
  findMatchingModelRow,
  isUnlistedModel,
  normalizeModelText,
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
  onChangeAgent?: () => void;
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
  /** When supplied, renders the Direction B split capsule with Reasoning segment + inline row pills. */
  onEffortChange?: (effort: string | null) => void;
  /** Test id on the Reasoning half of the split capsule. */
  effortTestId?: string;
}

type Option =
  | { kind: "default"; key: string }
  | { kind: "row"; key: string; row: MachineModel; group: "suggest" | "listed" | "history" }
  | { kind: "custom"; key: string; model: string; current?: boolean };

/**
 * Unified Direction B Model + Reasoning split capsule.
 *
 * Left half opens the Model popover (with route filter tabs on multi-provider
 * harnesses and inline reasoning pills per row for one-click picks). Right half
 * opens a compact Reasoning popover when the selected model supports effort tiers.
 *
 * Both panels anchor to the composer toolbar (`position: static` on the capsule)
 * so at phone width neither popover can overflow past the composer's edges.
 */
export default function ModelPicker({
  deviceId,
  provider,
  value,
  onChange,
  testId,
  pickerRef,
  onChangeAgent,
  deviceLabels,
  allowDefault = true,
  effort = null,
  onEffortChange,
  effortTestId,
}: ModelPickerProps) {
  const internalRef = useRef<HTMLDetailsElement | null>(null);
  const detailsRef = pickerRef ?? internalRef;
  const effortDetailsRef = useRef<HTMLDetailsElement | null>(null);
  const searchRef = useRef<HTMLInputElement | null>(null);
  const listId = useId();
  const modelsQuery = useMachineModels(deviceId, provider);
  const providerLabel = getProviderLabel(provider);
  const machineLabel = (id: string | null | undefined) => (id ? (deviceLabels?.[id] ?? id) : "this machine");
  const thisMachine = machineLabel(deviceId);
  const selectedModel = value.trim();
  const models = useMemo(() => modelsQuery.data?.models ?? [], [modelsQuery.data]);
  const configuredDefault = modelsQuery.data?.default ?? null;
  const showDefault = allowDefault || configuredDefault !== null;
  const [query, setQuery] = useState("");
  const [routeFilter, setRouteFilter] = useState<string>("all");
  const [activeKey, setActiveKey] = useState<string | null>(null);
  const [isModelOpen, setIsModelOpen] = useState(false);

  useDismissOnOutsideOrEscape(detailsRef);
  useDismissOnOutsideOrEscape(effortDetailsRef);

  const distinctRoutes = useMemo(() => {
    const routes: string[] = [];
    const seen = new Set<string>();
    for (const row of models) {
      const route = row.upstream_provider?.trim().toLowerCase();
      if (route && !seen.has(route)) {
        seen.add(route);
        routes.push(route);
      }
    }
    return routes;
  }, [models]);

  // Opening Model starts a fresh search with the search box focused and closes Effort.
  useEffect(() => {
    const details = detailsRef.current;
    if (!details) return;
    const onToggle = () => {
      setIsModelOpen(details.open);
      if (!details.open) return;
      if (effortDetailsRef.current) effortDetailsRef.current.open = false;
      setQuery("");
      setRouteFilter("all");
      setActiveKey(null);
      requestAnimationFrame(() => {
        if (!details.open) return;
        searchRef.current?.focus();
        details.querySelector(".model-chip__option.is-active")?.scrollIntoView?.({ block: "nearest" });
      });
    };
    details.addEventListener("toggle", onToggle);
    return () => details.removeEventListener("toggle", onToggle);
  }, [detailsRef]);

  // Opening Effort closes Model (wired below after showEffortSegment is computed).

  const routeFilteredModels = useMemo(() => {
    if (routeFilter === "all") return models;
    return models.filter((row) => (row.upstream_provider?.trim().toLowerCase() ?? "") === routeFilter);
  }, [models, routeFilter]);

  const typedSearch = useMemo(() => searchModels(routeFilteredModels, query), [routeFilteredModels, query]);
  const currentSuggestion = useMemo(
    () => (query.trim() ? null : searchModels(models, selectedModel).didYouMean),
    [models, query, selectedModel],
  );
  const search = currentSuggestion
    ? { ...typedSearch, didYouMean: currentSuggestion, matches: typedSearch.matches.filter((row) => row !== currentSuggestion) }
    : typedSearch;
  const listed = search.matches.filter((row) => row.source === "machine");
  const history = search.matches.filter((row) => row.source === "history");
  const searching = query.trim() !== "";
  const currentUnlisted = !searching && routeFilter === "all" && modelsQuery.isSuccess && isUnlistedModel(models, selectedModel);
  const options: Option[] = [
    ...(currentUnlisted ? [{ kind: "custom", key: "current", model: selectedModel, current: true } as const] : []),
    ...(search.didYouMean ? [{ kind: "row", key: `s:${search.didYouMean.model}`, row: search.didYouMean, group: "suggest" } as const] : []),
    ...(showDefault && !searching && routeFilter === "all" ? [{ kind: "default", key: "default" } as const] : []),
    ...listed.map((row) => ({ kind: "row", key: `m:${row.model}`, row, group: "listed" }) as const),
    ...history.map((row) => ({ kind: "row", key: `h:${row.model}`, row, group: "history" }) as const),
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
      modelsQuery.data?.default_efforts?.length
        ? modelsQuery.data.default_efforts
        : [...(CONSOLE_EFFORT_LEVELS[provider] ?? [])],
    [modelsQuery.data, provider],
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
    modelsQuery.data?.default_effort ??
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
  const showEffortSegment = Boolean(onEffortChange) && activeEfforts.length > 0;
  const effortTriggerLabel = activeEffort ? formatEffortLabel(activeEffort) : "default";

  // Opening Effort closes Model. Re-run whenever the effort chip mounts/unmounts
  // so an asynchronously populated catalog still wires mutual exclusion.
  useEffect(() => {
    const details = effortDetailsRef.current;
    if (!details) return;
    const onToggle = () => {
      if (details.open && detailsRef.current) {
        detailsRef.current.open = false;
      }
    };
    details.addEventListener("toggle", onToggle);
    return () => details.removeEventListener("toggle", onToggle);
  }, [detailsRef, showEffortSegment]);

  const closeModelPopover = () => {
    setQuery("");
    setRouteFilter("all");
    if (detailsRef.current) detailsRef.current.open = false;
    detailsRef.current?.querySelector("summary")?.focus();
  };

  const applyModelAndEffort = (nextModel: string, row?: MachineModel, explicitEffort?: string | null) => {
    if (row?.effort_variants) {
      const targetEffort =
        explicitEffort && row.effort_variants[explicitEffort]
          ? explicitEffort
          : activeEffort && row.effort_variants[activeEffort]
            ? activeEffort
            : row.default_effort && row.effort_variants[row.default_effort]
              ? row.default_effort
              : null;
      const wireModel = (targetEffort && row.effort_variants[targetEffort]) || row.model;
      onChange(wireModel);
      onEffortChange?.(null);
      closeModelPopover();
      return;
    }
    if (!nextModel) {
      onChange("");
      // Returning to Default clears any explicit effort override so the CLI's
      // own default wins rather than silently forcing levels[0] ("off"/"none").
      onEffortChange?.(null);
      closeModelPopover();
      return;
    }
    onChange(nextModel);
    if (onEffortChange) {
      const levels = row
        ? (row.efforts?.length ? row.efforts : harnessFallbackEfforts)
        : harnessFallbackEfforts;
      if (levels.length === 0) {
        onEffortChange(null);
      } else if (explicitEffort && levels.includes(explicitEffort)) {
        onEffortChange(explicitEffort);
        rememberModelEffort(provider, nextModel, explicitEffort);
      } else {
        const remembered = readModelEffort(provider, nextModel);
        const currentClean = effort?.trim().toLowerCase() ?? null;
        const fallback =
          (remembered && levels.includes(remembered) ? remembered : null) ??
          (currentClean && levels.includes(currentClean) ? currentClean : null) ??
          (row?.default_effort && levels.includes(row.default_effort) ? row.default_effort : null) ??
          (modelsQuery.data?.default_effort && levels.includes(modelsQuery.data.default_effort)
            ? modelsQuery.data.default_effort
            : null) ??
          null;
        onEffortChange(fallback);
      }
    }
    closeModelPopover();
  };

  const pickOption = (option: Option) => {
    if (option.kind === "default") {
      applyModelAndEffort("");
    } else if (option.kind === "custom") {
      applyModelAndEffort(option.model);
    } else {
      applyModelAndEffort(option.row.model, option.row);
    }
  };

  const handleEffortSelect = (level: string | null) => {
    const targetRow = selectedRow ?? (!selectedModel ? defaultMatchingRow : undefined);
    if (level === null) {
      onEffortChange?.(null);
      const keyModel = targetRow?.model || selectedModel;
      if (keyModel) clearModelEffort(provider, keyModel);
    } else if (targetRow?.effort_variants?.[level]) {
      onChange(targetRow.effort_variants[level]);
      onEffortChange?.(null);
    } else {
      onEffortChange?.(level);
      const keyModel = targetRow?.model || selectedModel;
      if (keyModel) rememberModelEffort(provider, keyModel, level);
    }
    if (effortDetailsRef.current) effortDetailsRef.current.open = false;
    effortDetailsRef.current?.querySelector("summary")?.focus();
  };

  const optionModelId = (option: Option): string | null =>
    option.kind === "default" ? (configuredDefault?.model ?? null) : option.kind === "custom" ? option.model : option.row.model;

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
  const baseChipLabel = selectedModel
    ? selectedRow?.label || selectedModel
    : configuredDefault
      ? configuredDefault.label
      : allowDefault
        ? "Default model"
        : "Choose a model";
  const chipLabel =
    !showEffortSegment && variantEffort && !baseChipLabel.toLowerCase().includes(variantEffort)
      ? `${baseChipLabel} · ${formatEffortLabel(variantEffort)}`
      : baseChipLabel;
  const chipRoute = selectedModel
    ? (selectedRow?.upstream_provider ?? null)
    : (configuredDefault?.upstream_provider ?? defaultMatchingRow?.upstream_provider ?? null);
  const listedOn = listed[0]?.device_id ?? models.find((row) => row.source === "machine")?.device_id;
  const listedHeading = listedOn && listedOn !== deviceId ? `Listed on ${machineLabel(listedOn)}` : `On ${thisMachine}`;
  const chipTitle = unlisted
    ? `${selectedModel} is not on ${thisMachine}'s list for ${providerLabel}`
    : selectedModel || `${providerLabel}'s default on ${thisMachine}`;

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
      return (
        <OptionRow
          key={option.key}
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
          testId={option.current ? `${testId}-current` : `${testId}-custom`}
        />
      );
    }
    const { row } = option;
    const isRowSelected = selectedRow
      ? row.model.toLowerCase() === selectedRow.model.toLowerCase()
      : row.model.toLowerCase() === selectedModel.toLowerCase();
    const ranOn = option.group === "history" && row.device_id !== deviceId ? machineLabel(row.device_id) : null;
    const rowEfforts = onEffortChange ? (row.efforts ?? []) : [];
    const titleText = row.label || row.model;
    const showWireSubtitle = row.model !== titleText;
    const rowDetail =
      showWireSubtitle || ranOn ? (
        <>
          {showWireSubtitle ? <code>{row.model}</code> : null}
          {showWireSubtitle && ranOn ? " · " : ""}
          {ranOn ? `on ${ranOn}` : null}
        </>
      ) : null;
    return (
      <OptionRow
        key={option.key}
        {...common}
        selected={isRowSelected}
        name={
          <span className="model-chip__option-title-line">
            <span className="model-chip__option-title-text">{titleText}</span>
            {row.upstream_provider ? <RoutePill route={row.upstream_provider} /> : null}
          </span>
        }
        detail={rowDetail}
        inlineEfforts={
          rowEfforts.length > 0 ? (
            <div className="model-chip__inline-efforts" role="group" aria-label={`Reasoning levels for ${row.label || row.model}`}>
              {rowEfforts.map((level) => {
                const isLevelActive = isRowSelected && activeEffort === level;
                return (
                  <button
                    key={level}
                    type="button"
                    className={`model-chip__inline-effort${isLevelActive ? " is-active" : ""}`}
                    onMouseDown={(event) => event.preventDefault()}
                    onClick={(event) => {
                      event.stopPropagation();
                      applyModelAndEffort(row.model, row, level);
                    }}
                  >
                    {formatEffortLabel(level)}
                  </button>
                );
              })}
            </div>
          ) : null
        }
        trailing={row.last_used_at ? compactAgo(row.last_used_at) : null}
        onEdit={() => prefillQuery(row.model)}
        editLabel={row.model}
      />
    );
  };

  const suggestOptions = options.filter((option) => option.kind === "row" && option.group === "suggest");
  const defaultOptions = options.filter((option) => option.kind === "default");
  const listedOptions = options.filter((option) => option.kind === "row" && option.group === "listed");
  const historyOptions = options.filter((option) => option.kind === "row" && option.group === "history");
  const currentOptions = options.filter((option) => option.kind === "custom" && option.current);
  const customOptions = options.filter((option) => option.kind === "custom" && !option.current);
  const loading = modelsQuery.isLoading && models.length === 0;
  const failed = modelsQuery.isError && models.length === 0;

  return (
    <div className={`model-capsule${showEffortSegment ? " model-capsule--split" : ""}`}>
      <details ref={detailsRef} className="model-chip" data-testid={testId}>
        <summary aria-haspopup="listbox" aria-label={`Model: ${chipLabel}`} title={chipTitle}>
          {unlisted ? <span className="model-chip__caution-dot" aria-hidden="true" /> : null}
          {chipRoute ? <RoutePill route={chipRoute} compact /> : null}
          <span className="model-chip__label">{chipLabel}</span>
          {!showEffortSegment ? (
            <svg className="model-chip__caret" width="10" height="10" viewBox="0 0 10 10" aria-hidden="true">
              <path d="M2 6.5 5 3.5l3 3" fill="none" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round" />
            </svg>
          ) : null}
        </summary>
        <div className="model-chip__panel" data-popover-panel>
          <div className="model-chip__header">
            <span className="model-chip__title">Model</span>
            <span className="model-chip__context">
              {providerLabel} on {thisMachine}
            </span>
          </div>
          <label className="model-chip__search">
            <svg width="14" height="14" viewBox="0 0 16 16" aria-hidden="true">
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
              placeholder={distinctRoutes.length > 1 ? "Search model, provider, or id" : "Search or enter a model id"}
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
          </label>
          {distinctRoutes.length > 1 ? (
            <div className="model-chip__route-filters" role="group" aria-label="Filter by provider">
              <button
                type="button"
                className={`model-chip__route-filter${routeFilter === "all" ? " is-active" : ""}`}
                onMouseDown={(event) => event.preventDefault()}
                onClick={() => {
                  setRouteFilter("all");
                  setActiveKey(null);
                }}
              >
                All
              </button>
              {distinctRoutes.map((route) => (
                <button
                  key={route}
                  type="button"
                  className={`model-chip__route-filter${routeFilter === route ? " is-active" : ""}`}
                  onMouseDown={(event) => event.preventDefault()}
                  onClick={() => {
                    setRouteFilter(route);
                    setActiveKey(null);
                  }}
                >
                  {route}
                </button>
              ))}
            </div>
          ) : null}
          <div className="model-chip__list" id={listId} role="listbox" aria-label="Models">
            {currentOptions.length ? <Group label="Current" /> : null}
            {currentOptions.map(renderOption)}
            {suggestOptions.length ? <Group label="Did you mean" /> : null}
            {suggestOptions.map(renderOption)}
            {defaultOptions.map(renderOption)}
            {listedOptions.length ? <Group label={listedHeading} /> : null}
            {listedOptions.map(renderOption)}
            {historyOptions.length ? <Group label="Used before · availability unverified" /> : null}
            {historyOptions.map(renderOption)}
            {customOptions.length && options.length > 1 ? <div className="model-chip__divider" /> : null}
            {customOptions.map(renderOption)}
            {loading ? <div className="model-chip__note">Loading models…</div> : null}
            {failed ? <div className="model-chip__note">Couldn't load models. You can still enter an id.</div> : null}
            {!loading && !failed && !searching && models.length === 0 ? (
              <div className="model-chip__note">
                {thisMachine} hasn't listed {providerLabel} models yet. Type an id to use one.
              </div>
            ) : null}
          </div>
          {onChangeAgent && (
            <button type="button" className="model-chip__agent" onClick={() => {
              if (detailsRef.current) detailsRef.current.open = false;
              onChangeAgent();
            }}>
              Continue with another agent…
            </button>
          )}
        </div>
      </details>

      {showEffortSegment ? (
        <details ref={effortDetailsRef} className="effort-chip" data-testid={effortTestId}>
          <summary
            aria-haspopup="menu"
            aria-label={`Reasoning effort: ${effortTriggerLabel}`}
            title={`Reasoning effort: ${effortTriggerLabel}`}
          >
            <EffortBars level={activeEffort ?? "medium"} />
            <span className="effort-chip__label">{effortTriggerLabel}</span>
            <svg className="model-chip__caret" width="10" height="10" viewBox="0 0 10 10" aria-hidden="true">
              <path d="M2 6.5 5 3.5l3 3" fill="none" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round" />
            </svg>
          </summary>
          <div className="model-chip__panel effort-chip__panel" data-popover-panel>
            <div className="model-chip__header">
              <span className="model-chip__title">Reasoning</span>
              <span className="model-chip__context">{chipLabel}</span>
            </div>
            <div className="model-chip__list" role="group" aria-label="Reasoning effort">
              {!(selectedRow?.effort_variants || (!selectedModel && defaultMatchingRow?.effort_variants)) ? (
                <button
                  type="button"
                  aria-pressed={!effort || !activeEffort}
                  className={`model-chip__option effort-chip__option${!effort || !activeEffort ? " is-selected" : ""}`}
                  onClick={() => handleEffortSelect(null)}
                >
                  <EffortBars level={effectiveDefaultEffort ?? "medium"} />
                  <span className="effort-chip__option-name">Default</span>
                  <span className="model-chip__option-when">
                    {effectiveDefaultEffort ? formatEffortLabel(effectiveDefaultEffort) : "CLI default"}
                  </span>
                  <span className="model-chip__option-mark" aria-hidden="true">
                    {!effort || !activeEffort ? <CheckIcon /> : null}
                  </span>
                </button>
              ) : null}
              {activeEfforts.map((level) => {
                const isVariantRow = Boolean(
                  selectedRow?.effort_variants || (!selectedModel && defaultMatchingRow?.effort_variants),
                );
                const isSelected = isVariantRow
                  ? level === activeEffort
                  : Boolean(effort) && level === activeEffort;
                const isDefaultLevel = level === effectiveDefaultEffort;
                return (
                  <button
                    key={level}
                    type="button"
                    aria-pressed={isSelected}
                    className={`model-chip__option effort-chip__option${isSelected ? " is-selected" : ""}`}
                    onClick={() => handleEffortSelect(level)}
                  >
                    <EffortBars level={level} />
                    <span className="effort-chip__option-name">{formatEffortLabel(level)}</span>
                    {isDefaultLevel ? <span className="model-chip__option-when">default</span> : null}
                    <span className="model-chip__option-mark" aria-hidden="true">
                      {isSelected ? <CheckIcon /> : null}
                    </span>
                  </button>
                );
              })}
            </div>
          </div>
        </details>
      ) : null}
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

const CACHE_PREFIX = "longhouse.machineModels.v2:";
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
  inlineEfforts = null,
  trailing = null,
  caution = false,
  onPick,
  onHover,
  onEdit,
  editLabel,
  testId,
}: {
  id: string;
  selected: boolean;
  isActive: boolean;
  name: React.ReactNode;
  detail: React.ReactNode;
  inlineEfforts?: React.ReactNode;
  trailing?: string | null;
  caution?: boolean;
  onPick: () => void;
  onHover: () => void;
  onEdit?: () => void;
  editLabel?: string;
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
        {inlineEfforts}
      </div>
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

function useDismissOnOutsideOrEscape(detailsRef: RefObject<HTMLDetailsElement | null>) {
  useEffect(() => {
    const close = (event: Event) => {
      const details = detailsRef.current;
      if (!details?.open) return;
      if (event instanceof KeyboardEvent) {
        if (event.key !== "Escape") return;
        details.open = false;
        details.querySelector("summary")?.focus();
        return;
      }
      if (event.target instanceof Node && !details.contains(event.target)) {
        const hadFocusInside =
          document.activeElement instanceof Node && details.contains(document.activeElement);
        details.open = false;
        const targetEl = event.target instanceof Element ? event.target : null;
        const targetFocusable = Boolean(
          targetEl?.closest("button, a[href], input, textarea, select, summary, [tabindex]"),
        );
        if (hadFocusInside && !targetFocusable) {
          details.querySelector("summary")?.focus();
        }
      }
    };
    const onFocusOut = (event: FocusEvent) => {
      const details = detailsRef.current;
      if (!details?.open) return;
      if (event.relatedTarget instanceof Node && !details.contains(event.relatedTarget)) {
        details.open = false;
      }
    };
    const detailsEl = detailsRef.current;
    document.addEventListener("pointerdown", close);
    document.addEventListener("keydown", close);
    detailsEl?.addEventListener("focusout", onFocusOut);
    return () => {
      document.removeEventListener("pointerdown", close);
      document.removeEventListener("keydown", close);
      detailsEl?.removeEventListener("focusout", onFocusOut);
    };
  }, [detailsRef]);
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
      <path d="M3 7.5 5.8 10 11 4" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" strokeLinejoin="round" />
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

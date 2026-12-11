import { useEffect, useId, useMemo, useRef, useState, type RefObject } from "react";
import { useQuery } from "@tanstack/react-query";
import {
  fetchMachineModels,
  type MachineModel,
  type MachineModelsResponse,
  type MachineProviderModels,
} from "@/shared/api/index";
import { getProviderLabel } from "@/shared/lib/providers";
import { isUnlistedModel, searchModels } from "./modelSearch";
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
}

type Option =
  | { kind: "default"; key: string }
  | { kind: "row"; key: string; row: MachineModel; group: "suggest" | "listed" | "history" }
  | { kind: "custom"; key: string; model: string; current?: boolean };

/**
 * The model chip. Every row comes from the server, which merges what the
 * provider CLI on the machine lists with what Longhouse saw run
 * (`server/zerg/services/machine_models.py`); this component holds no
 * provider knowledge.
 *
 * Typing searches; it never sets the model by itself. Enter or a click picks
 * the highlighted row, so a mistyped id lands on its listed spelling ("Did
 * you mean") instead of reaching the CLI. An id no row has is still one
 * click away, with a caution that the CLI may reject it.
 *
 * It sits at the bottom of the window, so its menu opens upward; a menu that
 * opened downward from here landed below the viewport (2026-10-06).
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
}: ModelPickerProps) {
  const internalRef = useRef<HTMLDetailsElement | null>(null);
  const detailsRef = pickerRef ?? internalRef;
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
  const [activeKey, setActiveKey] = useState<string | null>(null);

  useDismissOnOutsideOrEscape(detailsRef);

  // Opening starts a fresh search with the search box focused, whether the
  // chip was clicked or another control opened it.
  useEffect(() => {
    const details = detailsRef.current;
    if (!details) return;
    const onToggle = () => {
      if (!details.open) return;
      setQuery("");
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

  const typedSearch = useMemo(() => searchModels(models, query), [models, query]);
  // With no search typed, a current id that misspells a listed one gets the
  // same "Did you mean" row a typed query would.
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
  // The current choice is an id no row has (often the one that just failed):
  // it leads the list, flagged, so the reader sees what is selected and why
  // it is suspect.
  const currentUnlisted = !searching && modelsQuery.isSuccess && isUnlistedModel(models, selectedModel);
  const options: Option[] = [
    ...(currentUnlisted ? [{ kind: "custom", key: "current", model: selectedModel, current: true } as const] : []),
    ...(search.didYouMean ? [{ kind: "row", key: `s:${search.didYouMean.model}`, row: search.didYouMean, group: "suggest" } as const] : []),
    ...(showDefault && !searching ? [{ kind: "default", key: "default" } as const] : []),
    ...listed.map((row) => ({ kind: "row", key: `m:${row.model}`, row, group: "listed" }) as const),
    ...history.map((row) => ({ kind: "row", key: `h:${row.model}`, row, group: "history" }) as const),
    ...(search.custom ? [{ kind: "custom", key: "custom", model: search.custom } as const] : []),
  ];
  // With no search, the highlight starts on the current choice, so Enter keeps it.
  const currentOption = searching
    ? null
    : (options.find((option) =>
        option.kind === "default"
          ? !selectedModel
          : option.kind === "custom"
            ? Boolean(option.current)
            : option.row.model.toLowerCase() === selectedModel.toLowerCase(),
      ) ?? null);
  const active = options.find((option) => option.key === activeKey) ?? currentOption ?? options[0] ?? null;

  const pick = (model: string) => {
    onChange(model);
    setQuery("");
    if (detailsRef.current) detailsRef.current.open = false;
    detailsRef.current?.querySelector("summary")?.focus();
  };
  const pickOption = (option: Option) =>
    pick(option.kind === "default" ? "" : option.kind === "custom" ? option.model : option.row.model);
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

  const selectedRow = models.find((row) => row.model.toLowerCase() === selectedModel.toLowerCase());
  const unlisted = modelsQuery.isSuccess && isUnlistedModel(models, selectedModel);
  const chipLabel = selectedModel
    ? selectedRow?.label || selectedModel
    : configuredDefault
      ? configuredDefault.label
      : allowDefault
        ? "Default model"
        : "Choose a model";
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
            configuredDefault
              ? `${configuredDefault.label} · from ${providerLabel}'s config`
              : `${providerLabel}'s config on ${thisMachine} decides`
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
    const ranOn = option.group === "history" && row.device_id !== deviceId ? machineLabel(row.device_id) : null;
    return (
      <OptionRow
        key={option.key}
        {...common}
        selected={row.model.toLowerCase() === selectedModel.toLowerCase()}
        name={row.label || row.model}
        detail={
          <>
            <code>{row.model}</code>
            {ranOn ? ` · on ${ranOn}` : ""}
          </>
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
    <details ref={detailsRef} className="model-chip" data-testid={testId}>
      <summary aria-haspopup="listbox" aria-label={`Model: ${chipLabel}`} title={chipTitle}>
        {unlisted ? <span className="model-chip__caution-dot" aria-hidden="true" /> : null}
        <span className="model-chip__label">{chipLabel}</span>
        <svg className="model-chip__caret" width="10" height="10" viewBox="0 0 10 10" aria-hidden="true">
          <path d="M2 6.5 5 3.5l3 3" fill="none" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round" />
        </svg>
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
            placeholder="Search or enter a model id"
            aria-label="Search models or enter a model id"
            aria-controls={listId}
            aria-activedescendant={active ? `${listId}-${active.key}` : undefined}
            autoComplete="off"
            spellCheck={false}
            data-testid={`${testId}-input`}
          />
        </label>
        <div className="model-chip__list" id={listId} role="listbox" aria-label="Models">
          {currentOptions.length ? <Group label="Current" /> : null}
          {currentOptions.map(renderOption)}
          {suggestOptions.length ? <Group label="Did you mean" /> : null}
          {suggestOptions.map(renderOption)}
          {defaultOptions.map(renderOption)}
          {listedOptions.length ? <Group label={listedHeading} /> : null}
          {listedOptions.map(renderOption)}
          {historyOptions.length ? <Group label="Used before" /> : null}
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
      </div>
    </details>
  );
}

/** Open a picker from another control (the "Model unavailable" banner's "Pick another model" button). */
export function openModelPicker(ref: RefObject<HTMLDetailsElement | null>) {
  const details = ref.current;
  if (!details) return;
  details.open = true;
  details.scrollIntoView({ block: "nearest" });
}

const CACHE_PREFIX = "longhouse.machineModels.v1:";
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
      id={id}
      role="option"
      tabIndex={-1}
      aria-selected={selected}
      className={`model-chip__option${selected ? " is-selected" : ""}${isActive ? " is-active" : ""}${caution ? " is-caution" : ""}`}
      onMouseMove={onHover}
      onMouseDown={(event) => event.preventDefault()}
      onClick={onPick}
      data-testid={testId}
    >
      <span className="model-chip__option-copy">
        <span className="model-chip__option-name">{name}</span>
        <small>{detail}</small>
      </span>
      {trailing ? <span className="model-chip__option-when">{trailing}</span> : null}
      {onEdit ? (
        <button
          type="button"
          className="model-chip__option-edit"
          tabIndex={-1}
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
      <span className="model-chip__option-mark" aria-hidden="true">
        {selected ? <CheckIcon /> : null}
      </span>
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
        details.open = false;
      }
    };
    document.addEventListener("pointerdown", close);
    document.addEventListener("keydown", close);
    return () => {
      document.removeEventListener("pointerdown", close);
      document.removeEventListener("keydown", close);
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

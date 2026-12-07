import { useEffect, useRef, useState, type ReactNode, type RefObject } from "react";
import { useQuery } from "@tanstack/react-query";
import { fetchMachineModels, type MachineModel } from "@/shared/api/index";
import { getProviderLabel } from "@/shared/lib/providers";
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

/**
 * The model chip. Every row comes from the server, which merges what the
 * provider CLI on the machine lists with what Longhouse saw run
 * (`server/zerg/services/machine_models.py`); this component holds no
 * provider knowledge.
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
  const modelsQuery = useMachineModels(deviceId, provider);
  const providerLabel = getProviderLabel(provider);
  const machineLabel = (id: string | null | undefined) => (id ? (deviceLabels?.[id] ?? id) : "this machine");
  const selectedModel = value.trim();
  const models = modelsQuery.data?.models ?? [];
  const configuredDefault = modelsQuery.data?.default ?? null;
  const listed = models.filter((row) => row.source === "machine");
  const history = models.filter((row) => row.source === "history");
  const showDefault = allowDefault || configuredDefault !== null;

  useDismissOnOutsideOrEscape(detailsRef);

  // The free-text box is its own draft: it starts with an id the list does
  // not show and is cleared by picking a row, but typing never clears it,
  // even when a prefix of what is typed matches a listed id.
  const [manualDraft, setManualDraft] = useState<string | null>(null);
  // A model chosen elsewhere (a row, or an edited outbox entry restoring its
  // model) replaces the draft; the draft's own keystrokes never do.
  useEffect(() => {
    setManualDraft((draft) => (draft !== null && draft.trim() === selectedModel ? draft : null));
  }, [selectedModel]);
  const selectedRow = models.find((row) => row.model === selectedModel);
  const manualValue = manualDraft ?? (selectedRow ? "" : selectedModel);
  const pick = (model: string) => {
    setManualDraft(null);
    onChange(model);
    if (detailsRef.current) detailsRef.current.open = false;
  };

  const chipLabel = selectedModel
    ? selectedRow?.label || selectedModel
    : configuredDefault
      ? configuredDefault.label
      : allowDefault
        ? "Default model"
        : "Choose a model";
  const listedOn = listed[0]?.device_id;
  const listedHeading = listedOn && listedOn !== deviceId ? `Listed on ${machineLabel(listedOn)}` : `On ${machineLabel(deviceId)}`;

  return (
    <details ref={detailsRef} className="model-chip" data-testid={testId}>
      <summary
        aria-haspopup="listbox"
        aria-label={`Model: ${chipLabel}`}
        title={selectedModel || `${providerLabel}'s default on ${machineLabel(deviceId)}`}
      >
        <span className="model-chip__label">{chipLabel}</span>
        <svg className="model-chip__caret" width="10" height="10" viewBox="0 0 10 10" aria-hidden="true">
          <path d="M2 6.5 5 3.5l3 3" fill="none" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round" />
        </svg>
      </summary>
      <div className="model-chip__panel" data-popover-panel>
        <div className="model-chip__heading">Model</div>
        {showDefault ? (
          <Option
            selected={!selectedModel}
            name={configuredDefault ? `Default · ${configuredDefault.label}` : "Default"}
            detail={`${providerLabel}'s config on ${machineLabel(deviceId)} decides`}
            onPick={() => pick("")}
          />
        ) : null}
        {listed.length > 0 ? <div className="model-chip__group">{listedHeading}</div> : null}
        {listed.map((row) => (
          <ModelOption key={row.model} row={row} selectedModel={selectedModel} onPick={pick} />
        ))}
        {history.length > 0 ? <div className="model-chip__group">Used before</div> : null}
        {history.map((row) => (
          <ModelOption
            key={row.model}
            row={row}
            selectedModel={selectedModel}
            onPick={pick}
            ranOn={row.device_id !== deviceId ? machineLabel(row.device_id) : null}
          />
        ))}
        <div className="model-chip__divider" />
        <label className="model-chip__manual">
          <span>Other model id</span>
          <input
            type="text"
            value={manualValue}
            onChange={(event) => {
              setManualDraft(event.target.value);
              onChange(event.target.value);
            }}
            placeholder={configuredDefault?.model ?? models[0]?.model ?? "Model id"}
            autoComplete="off"
            spellCheck={false}
            data-testid={`${testId}-input`}
          />
        </label>
      </div>
    </details>
  );
}

/** The picker's model list; the launch form reads the same query to pick a starting model. */
export function useMachineModels(deviceId: string | null, provider: string) {
  return useQuery({
    queryKey: ["machine-models", deviceId, provider],
    queryFn: () => fetchMachineModels(deviceId!, provider),
    enabled: Boolean(deviceId && provider),
    staleTime: 15_000,
    refetchOnMount: "always",
  });
}

function ModelOption({
  row,
  selectedModel,
  onPick,
  ranOn = null,
}: {
  row: MachineModel;
  selectedModel: string;
  onPick: (model: string) => void;
  ranOn?: string | null;
}) {
  const used = row.last_used_at ? lastUsedLabel(row.last_used_at) : null;
  return (
    <Option
      selected={row.model === selectedModel}
      name={row.label || row.model}
      detail={
        <>
          <code>{row.model}</code>
          {ranOn ? ` · on ${ranOn}` : ""}
          {used ? ` · ${used}` : ""}
        </>
      }
      onPick={() => onPick(row.model)}
    />
  );
}

function Option({
  selected,
  name,
  detail,
  onPick,
}: {
  selected: boolean;
  name: string;
  detail: ReactNode;
  onPick: () => void;
}) {
  return (
    <button
      type="button"
      className={`model-chip__option${selected ? " is-selected" : ""}`}
      aria-pressed={selected}
      onClick={onPick}
    >
      <span className="model-chip__option-copy">
        <span className="model-chip__option-name">{name}</span>
        <small>{detail}</small>
      </span>
      {selected ? <CheckIcon /> : null}
    </button>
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

const MODEL_TIME = new Intl.RelativeTimeFormat(undefined, { numeric: "auto" });

// The rest of the launch sheet prices a machine in relative time ("online 4h",
// "Last seen 5 months ago"); a recency list is the same kind of statement.
function lastUsedLabel(lastUsedAt: string): string {
  const date = new Date(lastUsedAt);
  if (Number.isNaN(date.getTime())) return `used ${lastUsedAt}`;
  const minutes = Math.round((date.getTime() - Date.now()) / 60_000);
  if (Math.abs(minutes) < 60) return `used ${MODEL_TIME.format(minutes, "minute")}`;
  const hours = Math.round(minutes / 60);
  if (Math.abs(hours) < 24) return `used ${MODEL_TIME.format(hours, "hour")}`;
  const days = Math.round(hours / 24);
  if (Math.abs(days) < 30) return `used ${MODEL_TIME.format(days, "day")}`;
  return `used ${date.toLocaleDateString(undefined, { dateStyle: "medium" })}`;
}

function CheckIcon() {
  return (
    <svg className="model-chip__check" width="14" height="14" viewBox="0 0 14 14" aria-hidden="true">
      <path d="M3 7.5 5.8 10 11 4" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" strokeLinejoin="round" />
    </svg>
  );
}

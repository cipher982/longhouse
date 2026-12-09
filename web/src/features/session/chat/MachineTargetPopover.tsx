import type { Dispatch, RefObject, SetStateAction } from "react";
import type { SessionContinuationTarget } from "@/shared/api/agents";

interface MachineTargetPopoverProps {
  machineChipWrapRef: RefObject<HTMLDivElement | null>;
  composerTextareaRef: RefObject<HTMLTextAreaElement | null>;
  activeMachineName: string;
  activeMachineOnline: boolean | null | undefined;
  targetMachineName: string | null;
  targetMachineOnline: boolean | null | undefined;
  providerDisplayName: string;
  sessionCwd?: string | null;
  isRelocatedTarget: boolean;
  isMobileComposer: boolean;
  hasMultipleMachineTargets: boolean;
  machinePopoverOpen: boolean;
  onTogglePopover: () => void;
  setMachinePopoverOpen: Dispatch<SetStateAction<boolean>>;
  continuationTargets: SessionContinuationTarget[];
  selectedContinuationTarget: SessionContinuationTarget | null;
  selectedTargetCwd: string;
  setSelectedTargetCwd: Dispatch<SetStateAction<string>>;
  onSelectTarget: (target: SessionContinuationTarget) => void;
  onOpenResume?: () => void;
  onOpenBranch?: () => void;
}

export function MachineTargetPopover({
  machineChipWrapRef,
  composerTextareaRef,
  activeMachineName,
  activeMachineOnline,
  targetMachineName,
  targetMachineOnline,
  providerDisplayName,
  sessionCwd,
  isRelocatedTarget,
  isMobileComposer,
  hasMultipleMachineTargets,
  machinePopoverOpen,
  onTogglePopover,
  setMachinePopoverOpen,
  continuationTargets,
  selectedContinuationTarget,
  selectedTargetCwd,
  setSelectedTargetCwd,
  onSelectTarget,
  onOpenResume,
  onOpenBranch,
}: MachineTargetPopoverProps) {
  return (
    <div ref={machineChipWrapRef}>
      <button
        type="button"
        className={`session-machine-chip${
          isRelocatedTarget ? " session-machine-chip--relocated" : ""
        }`}
        data-testid="session-machine-chip"
        aria-haspopup="dialog"
        aria-expanded={machinePopoverOpen}
        onClick={onTogglePopover}
        title={
          isRelocatedTarget
            ? `Continues on ${activeMachineName}`
            : `Runs on ${activeMachineName}`
        }
      >
        <span
          className={`session-machine-chip__dot${
            activeMachineOnline === true
              ? " session-machine-chip__dot--online"
              : activeMachineOnline === false
                ? " session-machine-chip__dot--offline"
                : ""
          }`}
          aria-hidden="true"
        />
        <span>{activeMachineName}</span>
        {!isMobileComposer && activeMachineOnline === false ? (
          <span className="session-machine-chip__state">asleep</span>
        ) : null}
        {hasMultipleMachineTargets ? (
          <svg
            className="session-machine-chip__caret"
            width="10"
            height="10"
            viewBox="0 0 10 10"
            fill="none"
            stroke="currentColor"
            strokeWidth="1.4"
            aria-hidden="true"
          >
            <path d="M2.5 3.75 5 6.25l2.5-2.5" />
          </svg>
        ) : null}
      </button>
      {machinePopoverOpen ? (
        <div
          className="session-machine-popover"
          role="dialog"
          aria-label="Where this session runs"
          data-testid="session-machine-popover"
        >
          {continuationTargets.length > 0 ? (
            <>
              <div className="session-machine-popover__head">
                Run on
              </div>
              <div
                className="session-machine-popover__list"
                data-testid="session-machine-options"
              >
                {continuationTargets.map((target) => {
                  const selected = target.is_origin
                    ? !selectedContinuationTarget
                    : selectedContinuationTarget?.device_id === target.device_id;
                  const disabled =
                    !target.is_origin && !target.provider_available;
                  const subtitle = target.is_origin
                    ? sessionCwd || "Current thread in place"
                    : !target.provider_available
                      ? target.unavailable_reason || "Unavailable"
                      : target.mechanism === "native_fork"
                        ? `Linked session · full history · ${target.default_cwd}`
                        : `Linked session · handoff brief · ${target.default_cwd}`;
                  return (
                    <button
                      key={target.device_id}
                      type="button"
                      className={`session-machine-option${
                        selected ? " session-machine-option--selected" : ""
                      }${disabled ? " session-machine-option--disabled" : ""}`}
                      data-testid={`session-machine-option-${target.device_id}`}
                      disabled={disabled}
                      onClick={() => onSelectTarget(target)}
                    >
                      <span className="session-machine-option__row">
                        <span
                          className={`session-machine-chip__dot${
                            target.online
                              ? " session-machine-chip__dot--online"
                              : " session-machine-chip__dot--offline"
                          }`}
                          aria-hidden="true"
                        />
                        <span className="session-machine-option__name">
                          {target.machine_name}
                        </span>
                        <span className="session-machine-option__meta">
                          {target.is_origin
                            ? target.online
                              ? "current"
                              : "current · asleep"
                            : target.online
                              ? "awake"
                              : "asleep"}
                        </span>
                      </span>
                      <span className="session-machine-option__detail">
                        {subtitle}
                      </span>
                    </button>
                  );
                })}
              </div>
              {selectedContinuationTarget ? (
                <div className="session-machine-folder">
                  <label
                    className="session-machine-folder__label"
                    htmlFor="session-continuation-cwd-input"
                  >
                    Folder on {selectedContinuationTarget.machine_name}
                  </label>
                  <input
                    id="session-continuation-cwd-input"
                    type="text"
                    className="session-machine-folder__input"
                    data-testid="session-continuation-cwd-input"
                    value={selectedTargetCwd}
                    onChange={(event) => setSelectedTargetCwd(event.target.value)}
                    onKeyDown={(event) => {
                      if (event.key === "Enter") {
                        event.preventDefault();
                        event.stopPropagation();
                        setMachinePopoverOpen(false);
                        requestAnimationFrame(() => composerTextareaRef.current?.focus());
                      }
                    }}
                    placeholder={selectedContinuationTarget.default_cwd}
                  />
                  {selectedContinuationTarget.workspaces.length > 0 ? (
                    <div className="session-machine-folder__chips">
                      {selectedContinuationTarget.workspaces
                        .slice(0, 5)
                        .map((folder) => (
                          <button
                            key={folder}
                            type="button"
                            className={`session-machine-folder__chip${
                              selectedTargetCwd === folder
                                ? " session-machine-folder__chip--active"
                                : ""
                            }`}
                            onClick={() => setSelectedTargetCwd(folder)}
                          >
                            {folder.split("/").filter(Boolean).slice(-2).join("/") || folder}
                          </button>
                        ))}
                    </div>
                  ) : null}
                </div>
              ) : null}
            </>
          ) : (
            <>
              <div className="session-machine-popover__head">
                Where this runs
              </div>
              <p className="session-machine-popover__copy">
                <strong>{targetMachineName}</strong>
                {targetMachineOnline === true
                  ? " (awake)"
                  : targetMachineOnline === false
                    ? " (asleep)"
                    : ""}{" "}
                holds this {providerDisplayName} conversation
                {sessionCwd ? (
                  <>
                    {" "}
                    and working tree at <code>{sessionCwd}</code>
                  </>
                ) : null}
                , so replies continue the same thread in place.
              </p>
            </>
          )}
          {onOpenResume || onOpenBranch ? (
            <div className="session-machine-popover__actions">
              {onOpenResume ? (
                <button
                  type="button"
                  className="session-machine-popover__action"
                  data-testid="session-machine-popover-resume"
                  onClick={() => {
                    setMachinePopoverOpen(false);
                    onOpenResume();
                  }}
                >
                  <span>Show terminal resume command</span>
                  <small>
                    Reopen interactively in your terminal on {targetMachineName}
                  </small>
                </button>
              ) : null}
              {onOpenBranch ? (
                <button
                  type="button"
                  className="session-machine-popover__action"
                  data-testid="session-machine-popover-branch"
                  onClick={() => {
                    setMachinePopoverOpen(false);
                    onOpenBranch();
                  }}
                >
                  <span>Branch conversation</span>
                  <small>
                    Fork from here into a separate session on {targetMachineName}
                  </small>
                </button>
              ) : null}
            </div>
          ) : null}
        </div>
      ) : null}
    </div>
  );
}

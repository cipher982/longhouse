import { useEffect, useRef, useState, type Dispatch, type RefObject, type SetStateAction } from "react";
import type { SessionContinuationTarget } from "@/shared/api/agents";
import { getProviderLabel } from "@/shared/lib/providers";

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
  isSessionExecuting?: boolean;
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
  otherProviders?: string[];
  onSelectOtherProvider?: (provider: string) => void;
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
  isSessionExecuting = false,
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
  otherProviders = [],
  onSelectOtherProvider,
  onOpenResume,
  onOpenBranch,
}: MachineTargetPopoverProps) {
  const [pendingTargetDeviceId, setPendingTargetDeviceId] = useState<string | null>(null);
  const confirmCancelRef = useRef<HTMLButtonElement | null>(null);
  const chipButtonRef = useRef<HTMLButtonElement | null>(null);
  const effectivePendingTarget =
    machinePopoverOpen && pendingTargetDeviceId
      ? (continuationTargets.find(
          (target) =>
            target.device_id === pendingTargetDeviceId &&
            !target.is_origin &&
            target.provider_available,
        ) ?? null)
      : null;
  const showAgentChoices =
    !isRelocatedTarget && otherProviders.length > 0 && Boolean(onSelectOtherProvider);
  useEffect(() => {
    if (effectivePendingTarget) {
      confirmCancelRef.current?.focus();
    }
  }, [effectivePendingTarget]);
  const handleToggle = () => {
    setPendingTargetDeviceId(null);
    onTogglePopover();
  };
  const handleCancelConfirm = () => {
    setPendingTargetDeviceId(null);
    requestAnimationFrame(() => chipButtonRef.current?.focus());
  };
  const handleMachineClick = (target: SessionContinuationTarget) => {
    if (target.is_origin) {
      setPendingTargetDeviceId(null);
      onSelectTarget(target);
      return;
    }
    if (!target.provider_available) return;
    if (selectedContinuationTarget?.device_id === target.device_id) {
      setPendingTargetDeviceId(null);
      setMachinePopoverOpen(false);
      return;
    }
    setPendingTargetDeviceId(target.device_id);
  };

  return (
    <div ref={machineChipWrapRef}>
      <button
        ref={chipButtonRef}
        type="button"
        className={`session-machine-chip${
          isRelocatedTarget ? " session-machine-chip--relocated" : ""
        }`}
        data-testid="session-machine-chip"
        aria-haspopup="dialog"
        aria-expanded={machinePopoverOpen}
        onClick={handleToggle}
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
          {effectivePendingTarget ? (
            <div
              className="session-machine-confirm"
              role="alertdialog"
              aria-labelledby="session-machine-confirm-title"
              aria-describedby="session-machine-confirm-copy"
              data-testid="session-machine-confirm"
              onKeyDown={(event) => {
                if (event.key === "Escape") {
                  event.preventDefault();
                  event.stopPropagation();
                  event.nativeEvent.stopPropagation();
                  handleCancelConfirm();
                }
              }}
            >
              <div
                id="session-machine-confirm-title"
                className="session-machine-confirm__title"
              >
                Fork to {effectivePendingTarget.machine_name}?
              </div>
              <p
                id="session-machine-confirm-copy"
                className="session-machine-confirm__copy"
              >
                Your next message will start a new linked {providerDisplayName} session on{" "}
                <strong>{effectivePendingTarget.machine_name}</strong> (
                {effectivePendingTarget.mechanism === "native_fork"
                  ? "full history"
                  : "handoff brief"}
                ) in <code>{effectivePendingTarget.default_cwd}</code> (you can change the folder after switching). The original session on{" "}
                <strong>{targetMachineName || activeMachineName}</strong> stays intact.
              </p>
              {isSessionExecuting ? (
                <p className="session-machine-confirm__warn">
                  The original session is still running. This forks its current state.
                </p>
              ) : null}
              <div className="session-machine-confirm__actions">
                <button
                  ref={confirmCancelRef}
                  type="button"
                  className="session-machine-confirm__cancel"
                  data-testid="session-machine-confirm-cancel"
                  onClick={handleCancelConfirm}
                >
                  Cancel
                </button>
                <button
                  type="button"
                  className="session-machine-confirm__submit"
                  data-testid="session-machine-confirm-submit"
                  onClick={() => {
                    const chosen = effectivePendingTarget;
                    setPendingTargetDeviceId(null);
                    onSelectTarget(chosen);
                  }}
                >
                  Switch to {effectivePendingTarget.machine_name}
                </button>
              </div>
            </div>
          ) : (
            <>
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
                          onClick={() => handleMachineClick(target)}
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
              {showAgentChoices ? (
                <div className="session-machine-popover__section">
                  <div className="session-machine-popover__head">
                    Agent
                  </div>
                  <div
                    className="session-machine-popover__list"
                    data-testid="session-agent-options"
                  >
                    <button
                      type="button"
                      className="session-machine-option session-machine-option--selected"
                      aria-current="true"
                      onClick={() => setMachinePopoverOpen(false)}
                    >
                      <span className="session-machine-option__row">
                        <span className="session-machine-option__name">
                          {providerDisplayName}
                        </span>
                        <span className="session-machine-option__meta">
                          current
                        </span>
                      </span>
                      <span className="session-machine-option__detail">
                        Current agent on {activeMachineName}
                      </span>
                    </button>
                    {otherProviders.map((providerId) => (
                      <button
                        key={providerId}
                        type="button"
                        className="session-machine-option"
                        data-testid={`session-agent-option-${providerId}`}
                        onClick={() => {
                          setPendingTargetDeviceId(null);
                          setMachinePopoverOpen(false);
                          onSelectOtherProvider?.(providerId);
                        }}
                      >
                        <span className="session-machine-option__row">
                          <span className="session-machine-option__name">
                            {getProviderLabel(providerId)}
                          </span>
                          <span className="session-machine-option__meta">
                            fork
                          </span>
                        </span>
                        <span className="session-machine-option__detail">
                          New session on {activeMachineName} · handoff brief
                        </span>
                      </button>
                    ))}
                  </div>
                </div>
              ) : null}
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
            </>
          )}
        </div>
      ) : null}
    </div>
  );
}

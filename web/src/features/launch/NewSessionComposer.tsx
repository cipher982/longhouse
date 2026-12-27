/**
 * The new-session pane: what to work on first, then where. It is the main
 * pane of the app shell (`/timeline/new`), beside the session rail, the way a
 * new chat is in a chat app. Machine, workspace, agent, model and reasoning
 * effort are chips under the prompt; the server picks what they start on (see
 * `useLaunchForm`). Images pasted or
 * dropped on the prompt go with the first message. Only the Start button
 * starts a session; Enter in the prompt is a newline.
 */
import { useConfirm } from "@/shared/ui/confirm";
import { createPortal } from "react-dom";
import { useCallback, useEffect, useId, useRef, useState, type KeyboardEvent as ReactKeyboardEvent, type RefObject } from "react";
import { Link, useLocation, useNavigate, useSearchParams } from "react-router";

import type { MachineDirectoryEntry, WorkspaceSuggestion } from "@/shared/api/index";
import { useFitMenus } from "@/shared/hooks/useFitMenus";
import { Spinner } from "@/shared/ui";
import { useReadinessFlag } from "@/shared/lib/readiness-contract";
import { getProviderLabel } from "@/shared/lib/providers";
import ConnectMachine from "@/features/machines/ConnectMachine";
import { AttachmentTray } from "@/features/session/chat/AttachmentTray";
import { onlineForLabel } from "@/features/machines/machineStatus";
import ProviderSignInList, { ProviderSignIn, canSignInFromHere, unavailableReason } from "./ProviderSignInList";
import ModelPicker from "./ModelPicker";
import {
  launchBlockedLabel,
  launchProvidersForMachine,
  machineStatusClass,
  useLaunchForm,
  HOME_FOLDER,
  workspaceGitLabel,
  workspaceRowTitle,
  workspaceTitle,
} from "./useLaunchForm";
import "./new-session.css";

/** An open chip closes on Escape (focus back on it) or a press outside it. */
function useDismissChips(refs: readonly RefObject<HTMLDetailsElement | null>[]) {
  useEffect(() => {
    const close = (event: Event) => {
      for (const ref of refs) {
        const details = ref.current;
        if (!details?.open) continue;
        if (event instanceof KeyboardEvent) {
          if (event.key !== "Escape") continue;
          details.open = false;
          details.querySelector<HTMLElement>("summary")?.focus();
          continue;
        }
        if (event.target instanceof Node && !details.contains(event.target)) details.open = false;
      }
    };
    document.addEventListener("pointerdown", close);
    document.addEventListener("keydown", close);
    return () => {
      document.removeEventListener("pointerdown", close);
      document.removeEventListener("keydown", close);
    };
  }, [refs]);
}

function Caret() {
  return (
    <svg className="launch-chip__caret" width="10" height="10" viewBox="0 0 10 10" aria-hidden="true">
      <path d="M2 3.5 5 6.5l3-3" fill="none" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round" />
    </svg>
  );
}

function SearchIcon() {
  return (
    <svg width="14" height="14" viewBox="0 0 16 16" aria-hidden="true">
      <circle cx="7" cy="7" r="4.75" fill="none" stroke="currentColor" strokeWidth="1.5" />
      <path d="m10.5 10.5 3 3" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" />
    </svg>
  );
}

function CheckIcon() {
  return (
    <svg className="launch-chip__check" width="14" height="14" viewBox="0 0 14 14" aria-hidden="true">
      <path d="M3 7.5 5.8 10 11 4" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" strokeLinejoin="round" />
    </svg>
  );
}

export default function NewSessionComposer(props: Parameters<typeof useLaunchForm>[0]) {
  const form = useLaunchForm(props);
  return <ComposerView form={form} />;
}

export function RoutedDraft({ target, reset, reportDraft }: {
  target: HTMLDivElement | null;
  reset: () => void;
  reportDraft: (dirty: boolean) => void;
}) {
  const confirm = useConfirm();
  const navigate = useNavigate();
  const location = useLocation();
  const [params] = useSearchParams();

  const machine = params.get("machine") ?? undefined;
  // Back goes where the user came from (a filtered Timeline keeps its filters).
  const from = (location.state as { from?: unknown } | null)?.from;
  const returnTo = typeof from === "string" && from ? from : "/timeline";
  const onLaunched = useCallback(
    (sessionId: string) => {
      reset();
      if (target?.isConnected) navigate(`/timeline/${sessionId}`, { state: { from: returnTo } });
    },
    [navigate, returnTo, reset, target],
  );
  const form = useLaunchForm({ initialDeviceId: machine, onLaunched });
  const dirty = Boolean(form.prompt || form.displayName || form.attachments.attachments.length || form.attachments.isCompressing);
  useEffect(() => reportDraft(dirty), [dirty, reportDraft]);
  if (!target) return null;
  const discard = async () => {
    if (await confirm({
      title: "Discard this draft?",
      message: "This removes your prompt, images and launch choices.",
      confirmLabel: "Discard",
      cancelLabel: "Keep editing",
      variant: "danger",
    })) reset();
  };
  return createPortal(<ComposerView form={form} discard={discard} />, target);
}

function ComposerView({form, discard}: {form: ReturnType<typeof useLaunchForm>; discard?: () => void}) {
  const permissionNoteId = useId();
  const machinePickerRef = useRef<HTMLDetailsElement | null>(null);
  const providerPickerRef = useRef<HTMLDetailsElement | null>(null);
  const modelPickerRef = useRef<HTMLDetailsElement | null>(null);
  const workspacePickerRef = useRef<HTMLDetailsElement | null>(null);
  const workspaceSearchRef = useRef<HTMLInputElement | null>(null);
  // What is being typed in "Other path". At rest the field is empty for home,
  // so a path typed there never lands after a "~".
  const [typedPath, setTypedPath] = useState<string | null>(null);
  const advancedPickerRef = useRef<HTMLDetailsElement | null>(null);
  const displayNameInputRef = useRef<HTMLInputElement | null>(null);
  const chipRefs = useRef([machinePickerRef, providerPickerRef, workspacePickerRef, advancedPickerRef]).current;
  useDismissChips(chipRefs);
  const promptRef = useRef<HTMLTextAreaElement | null>(null);
  const chipsRef = useRef<HTMLDivElement | null>(null);

  const ready = form.launchable.length > 0;
  // Once the composer has shown, it stays: a deploy or a reconnect drops every
  // machine for a few seconds, and swapping the draft out for the empty state
  // looked like the text and images were gone. Start waits instead.
  const [composerShown, setComposerShown] = useState(false);
  useFitMenus(chipsRef, composerShown);
  useEffect(() => {
    if (ready) setComposerShown(true);
  }, [ready]);
  useReadinessFlag({ ready: !form.machinesQuery.isPending });
  useEffect(() => {
    if (ready) promptRef.current?.focus();
  }, [ready]);

  const setWorkspaceSearch = form.setWorkspaceSearch;
  useEffect(() => {
    const details = workspacePickerRef.current;
    if (!details) return;
    const onToggle = () => {
      if (!details.open) return;
      setWorkspaceSearch("");
      requestAnimationFrame(() => {
        if (!details.open) return;
        const active = document.activeElement;
        if (active && details.contains(active) && active !== details.querySelector("summary")) return;
        workspaceSearchRef.current?.focus();
      });
    };
    details.addEventListener("toggle", onToggle);
    return () => details.removeEventListener("toggle", onToggle);
  }, [setWorkspaceSearch]);

  useEffect(() => {
    const details = advancedPickerRef.current;
    if (!details) return;
    const onToggle = () => {
      if (!details.open) return;
      requestAnimationFrame(() => {
        if (!details.open) return;
        const active = document.activeElement;
        if (active && details.contains(active) && active !== details.querySelector("summary")) return;
        displayNameInputRef.current?.focus();
      });
    };
    details.addEventListener("toggle", onToggle);
    return () => details.removeEventListener("toggle", onToggle);
  }, []);

  const handleMachineListKeyDown = useCallback((event: ReactKeyboardEvent<HTMLDivElement>) => {
    const options = Array.from(event.currentTarget.querySelectorAll<HTMLElement>("[role='option']"));
    if (!options.length) return;
    const currentIndex = options.indexOf(document.activeElement as HTMLElement);
    let nextIndex: number | null = null;
    if (event.key === "ArrowDown") nextIndex = currentIndex < 0 ? 0 : Math.min(currentIndex + 1, options.length - 1);
    if (event.key === "ArrowUp") nextIndex = currentIndex < 0 ? options.length - 1 : Math.max(currentIndex - 1, 0);
    if (event.key === "Home") nextIndex = 0;
    if (event.key === "End") nextIndex = options.length - 1;
    if (nextIndex === null) return;
    event.preventDefault();
    options[nextIndex]?.focus();
  }, []);

  const close = (ref: RefObject<HTMLDetailsElement | null>) => {
    if (ref.current) ref.current.open = false;
  };

  const { selectedMachine, attachments } = form;
  // The chosen machine by name even while it cannot launch, so the chip does
  // not fall back to "Choose a machine" during a reconnect.
  const chosenMachine = selectedMachine ?? form.machines.find((m) => m.device_id === form.deviceId);
  const imageFiles = (items: Iterable<File>) => Array.from(items).filter((file) => file.type.startsWith("image/"));
  const providers = selectedMachine ? launchProvidersForMachine(selectedMachine) : [];
  // An agent that is signed out here is still in the menu: left out, it looked
  // like the machine did not have it.
  const unavailable = selectedMachine?.launch.unavailable_providers ?? [];
  // Picking one makes it the session's agent and starts its sign-in under the
  // form; Start waits for it. The sign-in keeps the machine it started on, which
  // reports nothing while it reconnects: only this page holds the attempt.
  const [signingIn, setSigningIn] = useState<{ machine: MachineDirectoryEntry; provider: string } | null>(null);
  const picked = signingIn?.machine.device_id === form.deviceId && signingIn.provider === form.provider ? signingIn : null;
  const signedOutHere = unavailable.some((item) => item.provider === form.provider) ? selectedMachine : undefined;
  const signInMachine = providers.includes(form.provider) ? undefined : (picked?.machine ?? signedOutHere);
  const deviceLabels = Object.fromEntries(form.machines.map((m) => [m.device_id, m.machine_name]));

  return (
    <div className="new-session" data-testid="new-session-pane">
      <div className="new-session__inner">
        <h1 className="new-session__title">What should an agent work on?</h1>
        {form.machinesQuery.isPending ? (
          <div className="new-session__loading">
            <Spinner size="md" />
            <p>Loading machines…</p>
          </div>
        ) : !ready && !composerShown && form.machinesQuery.isError ? (
          <p className="text-danger">Failed to load machines.</p>
        ) : !ready && !composerShown ? (
          <LaunchEmptyState machines={form.machines} />
        ) : (
          <form
            className="new-session__box"
            inert={form.submitting}
            onSubmit={(event) => {
              event.preventDefault();
              void form.submit();
            }}
            onKeyDown={(event) => {
              // Starting an agent run is a big step, so only the Start button
              // does it: Enter in the prompt is a newline. Enter in a chip's
              // text field (path, filter, model id, name) keeps what was typed
              // and closes the chip; left alone, the browser would submit the
              // form and start the session with a half-written prompt.
              if (event.key !== "Enter" || event.nativeEvent.isComposing) return;
              if (!(event.target instanceof HTMLInputElement)) return;
              event.preventDefault();
              const chip = event.target.closest("details");
              if (chip) chip.open = false;
              promptRef.current?.focus();
            }}
          >
            <textarea
              ref={promptRef}
              className="new-session__prompt"
              value={form.prompt}
              onChange={(event) => form.setPrompt(event.target.value)}
              onPaste={(event) => {
                const images = imageFiles(
                  Array.from(event.clipboardData.items)
                    .filter((item) => item.kind === "file")
                    .map((item) => item.getAsFile())
                    .filter((file): file is File => file !== null),
                );
                if (!images.length) return;
                event.preventDefault();
                void attachments.addFiles(images);
              }}
              onDragOver={(event) => {
                if (event.dataTransfer.types.includes("Files")) event.preventDefault();
              }}
              onDrop={(event) => {
                if (!event.dataTransfer.files.length) return;
                // Any file drop: a browser left to itself opens the file and loses the draft.
                event.preventDefault();
                const images = imageFiles(event.dataTransfer.files);
                if (images.length) void attachments.addFiles(images);
              }}
              rows={3}
              placeholder="Describe a task, or paste a screenshot…"
              aria-label="First message"
              data-testid="launch-prompt"
            />
            {attachments.attachments.length > 0 || attachments.error || attachments.isCompressing ? (
              <AttachmentTray
                attachments={attachments.attachments}
                onAddFiles={attachments.addFiles}
                onRemove={attachments.removeAttachment}
                isCompressing={attachments.isCompressing}
                error={attachments.error}
                onClearError={attachments.clearError}
                disabled={form.submitting}
              />
            ) : null}
            <div className="new-session__chips" ref={chipsRef}>
              {/* A listbox, not a native <select>: a select cannot show grouped
                  availability with secondary copy. Rows keep separate fields (never
                  name plus blocked_by in one string), control_down reads Offline,
                  unavailable rows stay visible but not selectable, and picking
                  another machine resets workspace, provider and errors to that
                  machine's backend defaults. Never filter machines by name prefix. */}
              <details ref={machinePickerRef} className="launch-chip" data-testid="launch-machine-select">
                <summary aria-haspopup="listbox" aria-label={`Machine: ${chosenMachine?.machine_name ?? "choose"}`}>
                  <span className={`launch-machine-status ${selectedMachine ? "is-ready" : "is-offline"}`} aria-hidden="true" />
                  <span className="launch-chip__key">on</span>
                  <span className="launch-chip__value">{chosenMachine?.machine_name ?? "Choose a machine"}</span>
                  <Caret />
                </summary>
                <div className="launch-chip__panel" data-popover-panel>
                  <div className="launch-chip__header">
                    <span className="launch-chip__title">Machine</span>
                    <span className="launch-chip__context">{form.launchable.length} ready</span>
                  </div>
                  <div className="launch-chip__list">
                    <span id="launch-available-machines" className="launch-machine-group-label">Available</span>
                    <div className="launch-machine-options" role="listbox" aria-labelledby="launch-available-machines" onKeyDown={handleMachineListKeyDown}>
                      {form.launchable.map((machine) => {
                        const selected = machine.device_id === form.deviceId;
                        return (
                          <button
                            key={machine.device_id}
                            type="button"
                            role="option"
                            aria-selected={selected}
                            className={`launch-machine-row${selected ? " is-selected" : ""}`}
                            title={machine.machine_name}
                            onClick={() => {
                              form.chooseMachine(machine);
                              close(machinePickerRef);
                            }}
                          >
                            <span className="launch-machine-status is-ready" aria-hidden="true" />
                            <span className="launch-machine-copy">
                              <strong>{machine.machine_name}</strong>
                              <small>{onlineForLabel(machine)}</small>
                            </span>
                            <span className="launch-chip__option-mark" aria-hidden="true">
                              {selected ? <CheckIcon /> : null}
                            </span>
                          </button>
                        );
                      })}
                    </div>
                    {form.unavailable.length > 0 && (
                      <>
                        <span id="launch-unavailable-machines" className="launch-machine-group-label">Unavailable</span>
                        <div className="launch-machine-options" role="group" aria-labelledby="launch-unavailable-machines">
                          {form.unavailable.map((machine) => (
                            <UnavailableMachineRow key={machine.device_id} machine={machine} />
                          ))}
                        </div>
                      </>
                    )}
                  </div>
                </div>
              </details>

              <details ref={workspacePickerRef} className="launch-chip" data-testid="launch-workspace-select">
                <summary aria-label={`Workspace: ${form.cwd || "choose"}`} title={form.cwd || (form.pendingPath ? `Previous folder: ${form.pendingPath}` : undefined)}>
                  {form.cwd && <span className="launch-chip__key">in</span>}
                  <span className="launch-chip__value">{form.cwd ? workspaceTitle(form.cwd) : "Choose folder"}</span>
                  <Caret />
                </summary>
                <div className="launch-chip__panel launch-workspace-panel" data-popover-panel>
                  <div className="launch-chip__header">
                    <span className="launch-chip__title">Workspace</span>
                    {chosenMachine ? <span className="launch-chip__context">on {chosenMachine.machine_name}</span> : null}
                  </div>
                  {form.workspaces.length > 0 && (
                    <label className="launch-chip__search">
                      <SearchIcon />
                      <input
                        ref={workspaceSearchRef}
                        type="search"
                        value={form.workspaceSearch}
                        onChange={(event) => form.setWorkspaceSearch(event.target.value)}
                        placeholder="Filter workspaces…"
                        aria-label="Filter workspaces"
                        autoComplete="off"
                        spellCheck={false}
                        data-testid="launch-workspace-search"
                      />
                    </label>
                  )}
                  {form.workspaces.length > 0 && (
                    <div className="launch-chip__list">
                      {form.filteredWorkspaces.map((w) => (
                        <WorkspaceRow
                          key={w.path}
                          workspace={w}
                          detail={workspaceGitLabel(w)}
                          selected={w.path === form.cwd}
                          onPick={() => {
                            form.chooseWorkspace(w.path);
                            close(workspacePickerRef);
                          }}
                        />
                      ))}
                      {form.filteredWorkspaces.length === 0 ? (
                        <div className="launch-chip__empty">No matching workspaces. Enter a path below.</div>
                      ) : null}
                    </div>
                  )}
                  {form.workspacesError && form.workspaces.length === 0 ? (
                    <div className="launch-chip__empty">
                      Couldn&apos;t load recent workspaces. You can still enter a path below.
                    </div>
                  ) : null}
                  <label className="launch-manual-path">
                    <span>Other path</span>
                    <input
                      type="text"
                      value={typedPath ?? (form.cwd === HOME_FOLDER ? "" : form.cwd)}
                      onChange={(event) => {
                        setTypedPath(event.target.value);
                        form.setCwd(event.target.value);
                      }}
                      onBlur={() => setTypedPath(null)}
                      placeholder="~/git/longhouse"
                      autoComplete="off"
                      spellCheck={false}
                      data-testid="launch-cwd-input"
                    />
                  </label>
                </div>
              </details>

              {providers.length + unavailable.length > 1 ? (
                <details ref={providerPickerRef} className="launch-chip" data-testid="launch-provider-select">
                  <summary aria-label={`Agent: ${getProviderLabel(form.provider)}`}>
                    <span className="launch-chip__value">{getProviderLabel(form.provider)}</span>
                    <Caret />
                  </summary>
                  <div className="launch-chip__panel launch-chip__panel--compact" data-popover-panel>
                    <div className="launch-chip__header">
                      <span className="launch-chip__title">Agent</span>
                      {chosenMachine ? <span className="launch-chip__context">on {chosenMachine.machine_name}</span> : null}
                    </div>
                    <div className="launch-chip__list">
                      {providers.map((p) => {
                        const selected = p === form.provider;
                        return (
                          <button
                            key={p}
                            type="button"
                            className={`launch-option-row${selected ? " is-selected" : ""}`}
                            onClick={() => {
                              form.chooseProvider(p);
                              close(providerPickerRef);
                            }}
                          >
                            <span className="launch-option-copy">
                              <strong>{getProviderLabel(p)}</strong>
                            </span>
                            <span className="launch-chip__option-mark" aria-hidden="true">
                              {selected ? <CheckIcon /> : null}
                            </span>
                          </button>
                        );
                      })}
                      {selectedMachine && unavailable.map((item) => {
                        const canSignIn = canSignInFromHere(selectedMachine, item);
                        const selected = item.provider === form.provider;
                        return (
                          <button
                            key={item.provider}
                            type="button"
                            className={`launch-option-row${selected ? " is-selected" : ""}`}
                            disabled={!canSignIn}
                            data-testid={`launch-provider-signin-${item.provider}`}
                            onClick={() => {
                              setSigningIn({ machine: selectedMachine, provider: item.provider });
                              form.chooseProvider(item.provider);
                              close(providerPickerRef);
                            }}
                          >
                            <span className="launch-option-copy">
                              <strong>{getProviderLabel(item.provider)}</strong>
                              {canSignIn ? null : <small>{unavailableReason(item)}</small>}
                            </span>
                            {canSignIn ? <span className="launch-option-row__action">Sign in</span> : null}
                          </button>
                        );
                      })}
                    </div>
                  </div>
                </details>
              ) : (
                <span className="launch-chip launch-chip--static">
                  <span className="launch-chip__value">{getProviderLabel(form.provider)}</span>
                </span>
              )}

              <ModelPicker
                deviceId={form.deviceId || null}
                provider={form.provider}
                value={form.model}
                onChange={form.setModel}
                effort={form.effort}
                onEffortChange={form.setEffort}
                pickerRef={modelPickerRef}
                deviceLabels={deviceLabels}
                testId="launch-model-select"
                effortTestId="launch-effort-select"
                allowDefault={false}
              />

              <details ref={advancedPickerRef} className="launch-chip launch-chip--quiet" data-testid="launch-advanced-runtime">
                <summary aria-label="Session name">
                  <span className="launch-chip__value">{form.displayName.trim() || "Name"}</span>
                  <Caret />
                </summary>
                <div className="launch-chip__panel launch-chip__panel--compact" data-popover-panel>
                  <div className="launch-chip__header">
                    <span className="launch-chip__title">Session name</span>
                    <span className="launch-chip__context">Optional</span>
                  </div>
                  <div className="launch-manual-path launch-manual-path--standalone">
                    <input
                      ref={displayNameInputRef}
                      type="text"
                      value={form.displayName}
                      onChange={(event) => form.setDisplayName(event.target.value)}
                      placeholder="e.g. zerg: refactor launch"
                      aria-label="Session name (optional)"
                      data-testid="launch-display-name"
                    />
                  </div>
                </div>
              </details>

              {discard && (
                <button type="button" className="new-session__discard" disabled={form.submitting} onClick={discard}>
                  Discard draft
                </button>
              )}
              <button
                type="submit"
                className="new-session__start"
                disabled={!form.canSubmit}
                aria-describedby={ready ? permissionNoteId : undefined}
                data-testid="launch-submit"
              >
                {form.submitLabel ?? "Start"}
              </button>
            </div>
          </form>
        )}

        {composerShown && form.standInNote ? (
          <p className="new-session__note" data-testid="launch-stand-in" role="status">
            {form.standInNote}
          </p>
        ) : null}

        {composerShown && ready && (
          <p id={permissionNoteId} className="new-session__note">
            The agent can run commands and change files on the selected computer without asking for approval.
          </p>
        )}

        {composerShown && !ready ? (
          <p className="new-session__note" data-testid="launch-waiting" role="status">
            No machine can start a session right now; it usually means Longhouse is updating or a machine is
            reconnecting. Your draft stays here, and Start comes back when a machine does.
          </p>
        ) : null}

        {signInMachine ? (
          <ProviderSignIn
            key={`${signInMachine.device_id}:${form.provider}`}
            machine={signInMachine}
            provider={form.provider}
            startNow={picked !== null}
            onCancel={() => {
              setSigningIn(null);
              if (signInMachine.launch.default_provider) form.chooseProvider(signInMachine.launch.default_provider);
            }}
          />
        ) : null}

        {form.error && (
          <p className="text-danger new-session__error" data-testid="launch-error">
            {form.error}
          </p>
        )}
        {form.firstInputFailure && (
          <p className="text-danger new-session__error" data-testid="launch-first-input-error">
            The session started. {form.firstInputFailure.error}{" "}
            <button type="button" className="btn btn-secondary" disabled={form.submitting} onClick={() => void form.submit()}>
              Retry
            </button>{" "}
            <Link to={`/timeline/${form.firstInputFailure.sessionId}`}>Open the session</Link>
          </p>
        )}
      </div>
    </div>
  );
}

function WorkspaceRow({ workspace, detail, selected, onPick }: {
  workspace: WorkspaceSuggestion;
  detail: string | null;
  selected: boolean;
  onPick: () => void;
}) {
  return (
    <button
      type="button"
      className={`launch-option-row launch-workspace-row${selected ? " is-selected" : ""}`}
      title={detail ? `${workspace.path}\n${detail}` : workspace.path}
      onClick={onPick}
    >
      <span className="launch-option-copy">
        <strong>{workspaceRowTitle(workspace.label)}</strong>
        {detail ? <small>{detail}</small> : null}
      </span>
      <span className="launch-chip__option-mark" aria-hidden="true">
        {selected ? <CheckIcon /> : null}
      </span>
    </button>
  );
}

function UnavailableMachineRow({ machine }: { machine: MachineDirectoryEntry }) {
  return (
    <div
      className="launch-machine-row is-unavailable"
      aria-label={`${machine.machine_name}, ${launchBlockedLabel(machine)}, Not available`}
    >
      <span className={`launch-machine-status ${machineStatusClass(machine)}`} aria-hidden="true" />
      <span className="launch-machine-copy"><strong>{machine.machine_name}</strong><small>{launchBlockedLabel(machine)}</small></span>
      <span />
      {machine.launch.blocked_by === "providers_not_ready" && <ProviderSignInList machine={machine} />}
    </div>
  );
}

function LaunchEmptyState({ machines }: { machines: MachineDirectoryEntry[] }) {
  if (machines.length === 0) {
    return (
      <div className="new-session__empty" data-testid="launch-no-machines">
        <p>No machines connected yet. Connect one to start a session on it.</p>
        <ConnectMachine />
      </div>
    );
  }
  return (
    <div className="new-session__empty" data-testid="launch-no-launchable">
      <p><strong>No machines ready to launch</strong></p>
      <p>Your machines remain listed and will become available when their Console connection returns.</p>
      <div className="launch-choice-panel is-static">
        <span className="launch-machine-group-label">Unavailable</span>
        {machines.map((machine) => (
          <UnavailableMachineRow key={machine.device_id} machine={machine} />
        ))}
      </div>
    </div>
  );
}

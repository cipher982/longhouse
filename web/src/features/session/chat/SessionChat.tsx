/**
 * SessionChat - Live-send dock for timeline sessions.
 *
 * Features:
 * - Lock status indicators
 * - Error handling with retry
 */

import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type FormEvent,
  type ReactNode,
} from "react";
import { useQueryClient } from "@tanstack/react-query";
import {
  fetchMachineModels,
  updateSessionConfig,
  type AgentSession,
  type SessionConfigUpdate,
  type SessionContinuationTarget,
} from "@/shared/api/index";
import type {
  ManagedLaunchSuggestion,
  TimelineItem,
} from "@/shared/session/model";
import { AgentHandoffDialog } from "./AgentHandoffDialog";
import { evaluateComposerSlash } from "@/shared/session/slashCommands";
import { isSessionClosed, sessionModelUnavailable } from "@/shared/session/sessionRuntime";
import { getProviderLabel } from "@/shared/lib/providers";
import { useMediaQuery } from "@/shared/hooks/useMediaQuery";
import { useWallClock } from "@/shared/hooks/useWallClock";
import { useWindowActivity } from "@/shared/hooks/useWindowActivity";
import {
  isActivityExecuting,
  isActivityStalled,
} from "@/shared/session/activityEvidence";
import ModelPicker, { openModelPicker } from "@/features/launch/ModelPicker";
import type { OutboxEntry } from "../OutboxRow";
import type { SessionActivityFeed } from "../sessionActivityFeed";
import { useComposerDraft, useComposerSendRequests } from "./composerDraft";
import { useComposerAttachments } from "./useComposerAttachments";
import { AttachmentTray } from "./AttachmentTray";
import type { LiveActivity } from "./LiveLine";
import { lastUserMessageText } from "./inputOutboxStorage";
import { useManagedLocalOutbox } from "./useManagedLocalOutbox";
import type { InputRow } from "@/shared/session/model/inputRows";
import { useContinuationTarget } from "./useContinuationTarget";
import {
  ComposerStatusLine,
  useComposerLeafPulse,
  useComposerStatusState,
} from "./ComposerStatusLine";
import { AgentTargetPopover } from "./AgentTargetPopover";
import { MachineTargetPopover } from "./MachineTargetPopover";
import {
  ComposerTopAlerts,
  ComposerUnavailableState,
  ContinuationTargetBanner,
  HeadlessApprovalConfirm,
} from "./ComposerBanners";
import { ComposerActions, StopInterruptButton } from "./ComposerActionButtons";
import "./session-chat.css";

const NO_INPUT_ROWS: readonly InputRow[] = [];

export { isTransientSendFailure } from "./inputOutboxStorage";

interface SessionChatProps {
  session: SessionChatTarget;
  composerPlaceholder?: string;
  submitLabel?: string;
  requireClickForFirstSend?: boolean;
  keyboardHintText?: string;
  /** Managed-local sessions use explicit live-send with fast JSON ack. */
  chatMode?: "managed_local";
  composerDisabledReason?: string | null;
  /// Heading over the disabled-composer copy. Derived from the typed blocker;
  /// falls back only when a caller has nothing better.
  composerDisabledTitle?: string | null;
  composerDisabledAction?: ReactNode;
  managedLaunchSuggestion?: ManagedLaunchSuggestion | null;
  /**
   * When true, the user can follow up: a message sent while a turn runs
   * waits at the server and starts the next turn when this one ends. Gated
   * by the `can_follow_up` capability on managed-local sessions.
   */
  canFollowUp?: boolean;
  /**
   * When true, the managed transport supports mid-turn steer. Shows a
   * primary "Send" action while the session is working (Enter); following
   * up becomes a secondary action (Tab). Turn-ended races surface as an
   * inline error with a "Follow up instead" affordance.
   */
  canSteerActiveTurn?: boolean;
  /**
   * Durable timeline rows visible in the parent workspace. When present,
   * managed-local optimistic inputs stay visible until the backend-authored
   * user row with matching input identity arrives.
   */
  timelineItems?: TimelineItem[];
  /** The server's input rows from the loaded projection, in its order. */
  inputRows?: readonly InputRow[];
  /** The call and thought in progress, from the live stream. */
  liveActivity?: LiveActivity | null;
  /** Live per-frame stream feed; drives the composer top-edge pulse on real packets. */
  activityFeed?: SessionActivityFeed | null;
  /**
   * The runtime strip's evidence-disclosure icon. It
   * rides along the input's bottom edge, and in the head row while the
   * composer is unavailable.
   */
  composerHeaderAccessory?: ReactNode;
  /**
   * In-flight, queued and failed sends are reported here; the transcript
   * renders them (TimelinePane). The composer shows none of them itself.
   */
  onOutboxChange: (entries: OutboxEntry[]) => void;
  /** The session's live workspace stream is connected and fresh. */
  streamConnected?: boolean;
  onOpenResume?: () => void;
  onOpenBranch?: () => void;
  continuationTargets?: SessionContinuationTarget[];
  onContinued?: (sessionId: string) => void;
  /** Hand the header goal popover the session's send pipeline for "End goal". */
  onGoalEndActionChange?: (action: ((text: string) => Promise<void>) | null) => void;
}

export type SessionChatTarget = Pick<
  AgentSession,
  | "id"
  | "project"
  | "provider"
  | "device_id"
  | "worktree"
  | "selected_model"
  | "selected_effort"
  | "usage_latest"
  | "capabilities"
  | "session_state"
  | "origin_kind"
  | "pending_background_agent_count"
  | "checklist"
  | "goal"
  | "provider_sign_in_notice"
> & {
  cwd?: string | null;
};

function readSkipHeadlessApprovalConfirm(): boolean {
  try {
    return window.localStorage.getItem("longhouse.skipHeadlessApprovalConfirm") === "1";
  } catch {
    return false;
  }
}

export function SessionChat({
  session,
  composerPlaceholder,
  submitLabel = "Send",
  requireClickForFirstSend = false,
  keyboardHintText,
  chatMode,
  composerDisabledReason = null,
  composerDisabledTitle = null,
  composerDisabledAction,
  managedLaunchSuggestion = null,
  canFollowUp = false,
  canSteerActiveTurn = false,
  timelineItems,
  inputRows = NO_INPUT_ROWS,
  liveActivity,
  activityFeed = null,
  composerHeaderAccessory,
  onOutboxChange,
  streamConnected = false,
  onOpenResume,
  onOpenBranch,
  continuationTargets = [],
  onContinued,
  onGoalEndActionChange,
}: SessionChatProps) {
  const queryClient = useQueryClient();
  const windowActivity = useWindowActivity();
  const activity = session.session_state.activity;
  const renderNowMs = Date.now();
  const activityNowMs = Math.max(
    renderNowMs,
    useWallClock(
      renderNowMs <= Date.parse(activity.valid_until ?? ""),
      windowActivity === "ambient" ? 15_000 : 1_000,
    ),
  );
  const isSessionExecuting = isActivityExecuting(activity, activityNowMs);
  const isStalled = isActivityStalled(activity, activityNowMs);
  const isManagedLocal = chatMode === "managed_local";
  const isMobileComposer = useMediaQuery("(max-width: 767px)");

  const [editingPendingId, setEditingPendingId] = useState<string | null>(null);
  const [draft, setDraft] = useComposerDraft(session.id, editingPendingId === null);
  const composerAttachments = useComposerAttachments(session.id, editingPendingId === null);
  const [selectedModel, setSelectedModel] = useState(
    () => session.selected_model?.trim() ?? "",
  );
  const [selectedModelExplicit, setSelectedModelExplicit] = useState(false);
  const selectedModelChoiceRef = useRef({
    sessionId: session.id,
    explicit: false,
  });
  // On Console sessions, selected_effort is authoritative (null means CLI default).
  // Falling back to usage_latest.effort there would undo an explicit "Default" reset.
  const sessionConfiguredEffort =
    session.session_state.mode === "console"
      ? (session.selected_effort?.trim() || null)
      : (session.selected_effort?.trim() || session.usage_latest?.effort?.trim() || null);
  const [selectedEffort, setSelectedEffort] = useState<string | null>(
    () => sessionConfiguredEffort,
  );
  const [selectedEffortExplicit, setSelectedEffortExplicit] = useState(false);
  const selectedEffortChoiceRef = useRef({
    sessionId: session.id,
    explicit: false,
  });
  const [continuationModelResetToMachine, setContinuationModelResetToMachine] =
    useState<string | null>(null);
  const pendingConfigPatchRef = useRef<SessionConfigUpdate | null>(null);
  const configPersistSeqRef = useRef(0);
  const canPersistConfigRef = useRef(false);
  const sessionIdRef = useRef(session.id);
  sessionIdRef.current = session.id;
  const sessionSelectedEffortRef = useRef(session.selected_effort ?? null);
  sessionSelectedEffortRef.current = session.selected_effort ?? null;

  const scheduleConfigPersist = useCallback(
    (patch: SessionConfigUpdate) => {
      if (!canPersistConfigRef.current) return;
      const merged: SessionConfigUpdate = {
        ...(pendingConfigPatchRef.current ?? {}),
        ...patch,
      };
      const isFirstInTick = pendingConfigPatchRef.current === null;
      pendingConfigPatchRef.current = merged;
      if (!isFirstInTick) return;
      const targetSessionId = session.id;
      queueMicrotask(() => {
        const toSend = pendingConfigPatchRef.current;
        pendingConfigPatchRef.current = null;
        if (!toSend || sessionIdRef.current !== targetSessionId) return;
        // Avoid sending redundant effort=null on variant harnesses when nothing was pinned.
        const payload: SessionConfigUpdate = { ...toSend };
        if (
          "effort" in payload &&
          payload.effort === null &&
          sessionSelectedEffortRef.current == null &&
          "model" in payload
        ) {
          delete payload.effort;
        }
        if (!("model" in payload) && !("effort" in payload)) return;
        const seq = ++configPersistSeqRef.current;
        void updateSessionConfig(targetSessionId, payload)
          .then((saved) => {
            if (
              seq !== configPersistSeqRef.current ||
              sessionIdRef.current !== targetSessionId
            ) {
              return;
            }
            if ("model" in payload) {
              selectedModelChoiceRef.current = {
                sessionId: targetSessionId,
                explicit: false,
              };
              setSelectedModelExplicit(false);
            }
            if ("effort" in payload) {
              selectedEffortChoiceRef.current = {
                sessionId: targetSessionId,
                explicit: false,
              };
              setSelectedEffortExplicit(false);
            }
            queryClient.setQueriesData(
              { queryKey: ["agent-session-workspace", targetSessionId] },
              (old: unknown) => {
                if (!old || typeof old !== "object") return old;
                const record = old as { session?: Record<string, unknown> };
                if (!record.session || typeof record.session !== "object") return old;
                return {
                  ...record,
                  session: {
                    ...record.session,
                    selected_model: saved.selected_model,
                    selected_effort: saved.selected_effort,
                  },
                };
              },
            );
          })
          .catch(() => {
            // Keep explicit=true so the next send still carries the chosen model/effort.
          });
      });
    },
    [queryClient, session.id],
  );

  const handleSelectedModelChange = useCallback(
    (model: string) => {
      selectedModelChoiceRef.current = { sessionId: session.id, explicit: true };
      setSelectedModelExplicit(true);
      setSelectedModel(model);
      setContinuationModelResetToMachine(null);
      scheduleConfigPersist({ model: model.trim() || null });
    },
    [scheduleConfigPersist, session.id],
  );
  const handleSelectedEffortChange = useCallback(
    (effort: string | null) => {
      selectedEffortChoiceRef.current = { sessionId: session.id, explicit: true };
      setSelectedEffortExplicit(true);
      setSelectedEffort(effort);
      scheduleConfigPersist({ effort: effort?.trim().toLowerCase() || null });
    },
    [scheduleConfigPersist, session.id],
  );
  const resetModelToSession = useCallback(() => {
    selectedModelChoiceRef.current = { sessionId: session.id, explicit: false };
    setSelectedModelExplicit(false);
    setSelectedModel(session.selected_model?.trim() ?? "");
    selectedEffortChoiceRef.current = { sessionId: session.id, explicit: false };
    setSelectedEffortExplicit(false);
    setSelectedEffort(sessionConfiguredEffort);
    setContinuationModelResetToMachine(null);
  }, [session.id, session.selected_model, sessionConfiguredEffort]);
  const clearModelForContinuation = useCallback(
    (targetMachineName: string) => {
      const hadModel = selectedModel.trim() !== "";
      selectedModelChoiceRef.current = { sessionId: session.id, explicit: true };
      setSelectedModelExplicit(true);
      setSelectedModel("");
      setContinuationModelResetToMachine(hadModel ? targetMachineName : null);
    },
    [selectedModel, session.id],
  );

  const modelPickerRef = useRef<HTMLDetailsElement | null>(null);
  const composerTextareaRef = useRef<HTMLTextAreaElement>(null);
  const [isSubmitting, setIsSubmitting] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [blockedKeyboardSubmit, setBlockedKeyboardSubmit] = useState(false);
  const [pendingApprovalConfirm, setPendingApprovalConfirm] = useState(false);
  const [rememberSkipApproval, setRememberSkipApproval] = useState(false);
  const [approvalConfirmedForSession, setApprovalConfirmedForSession] = useState(false);

  useEffect(() => {
    setPendingApprovalConfirm(false);
    setApprovalConfirmedForSession(false);
    setContinuationModelResetToMachine(null);
    pendingConfigPatchRef.current = null;
  }, [session.id]);

  useEffect(() => {
    if (selectedModelChoiceRef.current.sessionId !== session.id) {
      selectedModelChoiceRef.current = { sessionId: session.id, explicit: false };
      setSelectedModelExplicit(false);
    }
    if (!selectedModelChoiceRef.current.explicit) {
      setSelectedModel(session.selected_model?.trim() ?? "");
    }
  }, [session.id, session.selected_model]);

  useEffect(() => {
    if (selectedEffortChoiceRef.current.sessionId !== session.id) {
      selectedEffortChoiceRef.current = { sessionId: session.id, explicit: false };
      setSelectedEffortExplicit(false);
    }
    if (!selectedEffortChoiceRef.current.explicit) {
      setSelectedEffort(sessionConfiguredEffort);
    }
  }, [session.id, sessionConfiguredEffort]);

  const {
    selectedTargetDeviceId,
    selectedTargetLabel,
    selectedTargetCwd,
    setSelectedTargetCwd,
    machinePopoverOpen,
    setMachinePopoverOpen,
    machineChipWrapRef,
    otherAvailableTargets,
    matchingSelectedTarget,
    selectedContinuationTarget,
    isRelocatedTarget,
    relocatedTargetUnavailableReason,
    resetContinuationTarget,
    selectContinuationTarget,
    executeContinuationSend,
  } = useContinuationTarget({
    sessionId: session.id,
    provider: session.provider,
    continuationTargets,
    composerTextareaRef,
    draft,
    setDraft,
    selectedModel,
    selectedEffort,
    selectedEffortExplicit,
    isSubmitting,
    setIsSubmitting,
    setError,
    setPendingApprovalConfirm,
    onResetModelToSession: resetModelToSession,
    onClearModelForContinuation: clearModelForContinuation,
    onContinued,
  });

  useEffect(() => {
    if (!machinePopoverOpen || otherAvailableTargets.length === 0) return;
    for (const target of otherAvailableTargets) {
      void queryClient.prefetchQuery({
        queryKey: ["machine-models", target.device_id],
        queryFn: () => fetchMachineModels(target.device_id),
        staleTime: 60_000,
      });
    }
  }, [machinePopoverOpen, otherAvailableTargets, queryClient]);
  const isOriginComposerDisabled = Boolean(composerDisabledReason);
  const isComposerDisabled = isRelocatedTarget ? false : isOriginComposerDisabled;
  const attachImagesEnabled =
    !isRelocatedTarget && isManagedLocal && Boolean(session.capabilities?.attach_images);
  const hasHadComposer = useRef(false);
  if (!isOriginComposerDisabled) hasHadComposer.current = true;
  const retainDockComposer =
    hasHadComposer.current && !composerDisabledAction;
  const showComposerUnavailableState =
    isComposerDisabled && !retainDockComposer;

  // The machine this session runs on, named the same everywhere it appears:
  // the composer, "Waiting for cinder" and "Starting OMP on cinder".
  const targetMachineName =
    session.capabilities?.target_machine_name?.trim() ||
    session.device_id?.trim() ||
    null;
  const {
    isSendLocked,
    followUpsFull,
    isInterrupting,
    hostUpdateQueued,
    handleManagedLocalSend,
    handleInterrupt,
    providerStarting,
  } = useManagedLocalOutbox({
    session,
    machineName: targetMachineName,
    isManagedLocal,
    isComposerDisabled,
    isSessionExecuting,
    windowActivity,
    timelineItems,
    inputRows,
    streamConnected,
    selectedModel,
    selectedModelExplicit,
    selectedEffort,
    selectedEffortExplicit,
    isSubmitting,
    setIsSubmitting,
    onSelectedModelChange: handleSelectedModelChange,
    onSelectedEffortChange: handleSelectedEffortChange,
    setDraft,
    restoreAttachments: composerAttachments.restore,
    setEditingPendingId,
    setError,
    onOutboxChange,
  });

  // The composer's height follows the draft, whoever changed it: typing,
  // a send clearing it, a failed send or queued item restoring it, or a
  // session switch. Sizing it from onChange alone left the box at its tall
  // typed height after a send. The CSS max-height caps it and scrolls.
  useLayoutEffect(() => {
    const el = composerTextareaRef.current;
    if (!el) return;
    el.style.height = "auto";
    if (el.scrollHeight > 0) el.style.height = `${el.scrollHeight}px`;
  }, [draft]);

  const handleDraftChange = useCallback((nextDraft: string) => {
    setDraft(nextDraft);
    if (!nextDraft.trim()) setBlockedKeyboardSubmit(false);
  }, [setDraft]);

  const canSteerNow = !isRelocatedTarget && isSendLocked && canSteerActiveTurn;
  const canFollowUpNow = !isRelocatedTarget && isSendLocked && canFollowUp && !followUpsFull;
  const canInterruptTurn =
    isManagedLocal &&
    session.session_state.control.actions.interrupt.state === "available";
  const parkedBackgroundWork =
    session.session_state.mode === "console" &&
    session.session_state.run?.lifecycle === "ended" &&
    session.session_state.delegation?.state === "pending" &&
    (session.session_state.delegation.count ?? 0) > 0;
  const interruptActionLabel = parkedBackgroundWork ? "Stop background work" : "Stop";
  // Images ride whichever intent the action uses (send, steer or follow up).
  const attachmentInputEnabled = attachImagesEnabled;
  // A parked Console invocation has no active turn, but its provider-owned
  // work is still live and the served interrupt action closes that invocation.
  const showInlineInterrupt =
    canInterruptTurn && !isStalled && (isSendLocked || parkedBackgroundWork);
  // The primary action is always `auto`: the server decides when the message
  // arrives whether a running turn takes it as a steer or it starts one. This
  // tab's view of the turn can be stale, so it never picks the semantic;
  // following up after the turn is only the explicit secondary action.
  const primaryIntent = "auto" as const;
  // Primary send is blocked when there's no available action or the chosen
  // relocation target dropped offline.
  const isSendBlocked = isRelocatedTarget
    ? Boolean(relocatedTargetUnavailableReason)
    : isSendLocked && !canSteerNow && !canFollowUpNow;
  // Attachment-only sends and follow-ups are valid in place; cross-device
  // continuation requires text because staged images do not transfer.
  const hasComposerContent = isRelocatedTarget
    ? Boolean(draft.trim())
    : Boolean(draft.trim()) || composerAttachments.attachments.length > 0;

  const needsHeadlessApprovalConfirm = Boolean(
    session.capabilities?.continuation_escalates_approval &&
      !approvalConfirmedForSession &&
      !readSkipHeadlessApprovalConfirm(),
  );

  const submitComposerNow = useCallback(async () => {
    const message = draft.trim();
    const pendingAttachments = composerAttachments.attachments;
    const hasAttachments = pendingAttachments.length > 0;
    if (!message && !hasAttachments) return;
    if (isSubmitting || isComposerDisabled || isSendBlocked) return;
    if (composerAttachments.isCompressing) return;

    setDraft("");
    setError(null);
    setBlockedKeyboardSubmit(false);
    setPendingApprovalConfirm(false);
    setMachinePopoverOpen(false);
    const attachmentArgs = pendingAttachments.map((attachment) => ({
      blob: attachment.blob,
      filename: attachment.filename,
    }));
    const replacementClientRequestId = editingPendingId;
    const result = await handleManagedLocalSend(
      message,
      primaryIntent,
      attachmentArgs,
      {
        replacementClientRequestId: replacementClientRequestId ?? undefined,
        onPersisted: () => {
          composerAttachments.clear();
          setEditingPendingId(null);
        },
      },
    );
    if (result.kind === "local-persistence-failed") {
      setDraft(message);
    } else if (result.kind === "accepted") {
      selectedModelChoiceRef.current = { sessionId: session.id, explicit: false };
      setSelectedModelExplicit(false);
      selectedEffortChoiceRef.current = { sessionId: session.id, explicit: false };
      setSelectedEffortExplicit(false);
    }
  }, [
    composerAttachments,
    draft,
    editingPendingId,
    handleManagedLocalSend,
    isComposerDisabled,
    isSendBlocked,
    isSubmitting,
    primaryIntent,
    session.id,
    setDraft,
    setMachinePopoverOpen,
  ]);

  const handleSend = useCallback(
    async (e: FormEvent) => {
      e.preventDefault();

      const message = draft.trim();
      const pendingAttachments = composerAttachments.attachments;
      const hasAttachments = pendingAttachments.length > 0;
      if (!message && !hasAttachments) return;
      if (isSubmitting || isComposerDisabled || isSendBlocked) return;
      if (composerAttachments.isCompressing) return;

      if (isRelocatedTarget) {
        if (!selectedContinuationTarget || !message) return;
        if (needsHeadlessApprovalConfirm) {
          setMachinePopoverOpen(false);
          setPendingApprovalConfirm(true);
          return;
        }
        await executeContinuationSend();
        return;
      }

      if (needsHeadlessApprovalConfirm) {
        setMachinePopoverOpen(false);
        setPendingApprovalConfirm(true);
        return;
      }

      await submitComposerNow();
    },
    [
      composerAttachments.attachments,
      composerAttachments.isCompressing,
      draft,
      executeContinuationSend,
      isComposerDisabled,
      isRelocatedTarget,
      isSendBlocked,
      isSubmitting,
      needsHeadlessApprovalConfirm,
      selectedContinuationTarget,
      setMachinePopoverOpen,
      submitComposerNow,
    ],
  );

  // A Continue button on the timeline sends through this same path. It never
  // replaces a message the person is still writing.
  const [requestedSend, setRequestedSend] = useState<string | null>(null);
  const handleSendRequest = useCallback(
    (text: string) => {
      if ((draft.trim() && draft.trim() !== text.trim()) || composerAttachments.attachments.length > 0) {
        setError("Your unsent message is still in the box. Send it or clear it first.");
        return;
      }
      setDraft(text);
      setRequestedSend(text);
    },
    [composerAttachments.attachments.length, draft, setDraft],
  );
  useComposerSendRequests(session.id, handleSendRequest);
  useEffect(() => {
    if (requestedSend === null || draft !== requestedSend) return;
    setRequestedSend(null);
    void handleSend({ preventDefault() {} } as unknown as FormEvent);
  }, [draft, handleSend, requestedSend]);

  const handleConfirmHeadlessSend = useCallback(() => {
    if (rememberSkipApproval) {
      try {
        window.localStorage.setItem("longhouse.skipHeadlessApprovalConfirm", "1");
      } catch {
        // Ignore storage restrictions; confirmation still applies for this session.
      }
    }
    setApprovalConfirmedForSession(true);
    setPendingApprovalConfirm(false);
    if (isRelocatedTarget) {
      void executeContinuationSend();
    } else {
      void submitComposerNow();
    }
  }, [executeContinuationSend, isRelocatedTarget, rememberSkipApproval, submitComposerNow]);

  const handleComposerPaste = useCallback(
    (e: React.ClipboardEvent) => {
      if (!attachmentInputEnabled) return;
      const files: File[] = [];
      for (const item of Array.from(e.clipboardData.items)) {
        if (item.kind === "file" && item.type.startsWith("image/")) {
          const f = item.getAsFile();
          if (f) files.push(f);
        }
      }
      if (files.length) {
        e.preventDefault();
        void composerAttachments.addFiles(files);
      }
    },
    [attachmentInputEnabled, composerAttachments],
  );

  const handleComposerDrop = useCallback(
    (e: React.DragEvent) => {
      if (!attachmentInputEnabled) return;
      const dropped = Array.from(e.dataTransfer.files);
      if (!dropped.length) return;
      // Always preventDefault on file drops — even non-image drops, otherwise
      // the browser navigates away and the user loses their draft.
      e.preventDefault();
      const images = dropped.filter((f) => f.type.startsWith("image/"));
      if (images.length) void composerAttachments.addFiles(images);
    },
    [attachmentInputEnabled, composerAttachments],
  );

  const handleComposerDragOver = useCallback(
    (e: React.DragEvent) => {
      if (!attachmentInputEnabled) return;
      if (Array.from(e.dataTransfer.items).some((it) => it.kind === "file")) {
        e.preventDefault();
      }
    },
    [attachmentInputEnabled],
  );

  const handleSecondaryFollowUp = useCallback(async () => {
    if (isSubmitting || isComposerDisabled || isRelocatedTarget || !canFollowUpNow) return;
    if (composerAttachments.isCompressing) return;
    const message = draft.trim();
    const pendingAttachments = composerAttachments.attachments;
    if (!message && pendingAttachments.length === 0) return;
    setDraft("");
    setError(null);
    const attachmentArgs = pendingAttachments.map((attachment) => ({
      blob: attachment.blob,
      filename: attachment.filename,
    }));
    const result = await handleManagedLocalSend(message, "follow_up", attachmentArgs, {
      replacementClientRequestId: editingPendingId ?? undefined,
      onPersisted: () => {
        composerAttachments.clear();
        setEditingPendingId(null);
      },
    });
    if (result.kind === "local-persistence-failed") {
      setDraft(message);
    } else if (result.kind === "accepted") {
      selectedModelChoiceRef.current = { sessionId: session.id, explicit: false };
      setSelectedModelExplicit(false);
      selectedEffortChoiceRef.current = { sessionId: session.id, explicit: false };
      setSelectedEffortExplicit(false);
    }
  }, [
    composerAttachments,
    draft,
    editingPendingId,
    isSubmitting,
    isComposerDisabled,
    isRelocatedTarget,
    canFollowUpNow,
    handleManagedLocalSend,
    session.id,
    setDraft,
  ]);

  const handleKeyDown = (e: React.KeyboardEvent) => {
    if (e.key === "Enter" && !e.shiftKey && !e.nativeEvent.isComposing) {
      e.preventDefault();
      if (requireClickForFirstSend && draft.trim() && !blockedKeyboardSubmit) {
        setBlockedKeyboardSubmit(true);
        return;
      }
      handleSend(e as unknown as FormEvent);
      return;
    }
    if (
      e.key === "Tab" &&
      !e.shiftKey &&
      !e.altKey &&
      !e.ctrlKey &&
      !e.metaKey &&
      !e.nativeEvent.isComposing &&
      canFollowUpNow &&
      (draft.trim() || composerAttachments.attachments.length > 0)
    ) {
      e.preventDefault();
      void handleSecondaryFollowUp();
    }
  };

  const submitButtonLabel = isRelocatedTarget
    ? "Continue"
    : !isSendLocked
      ? submitLabel
      : canSteerNow
        ? "Send"
        : canFollowUpNow
          ? "Follow up"
          : followUpsFull
            ? "Too many follow-ups"
            : "Waiting";
  const turnNoticeText = isRelocatedTarget
    ? undefined
    : canSteerNow
      ? canFollowUpNow
        ? "Enter steers this into the running turn. Tab follows up after it ends."
        : "Enter steers this into the running turn."
      : canFollowUpNow
        ? "Enter follows up after the running turn."
        : followUpsFull
          ? "Too many follow-ups are waiting for this turn to end."
          : "Wait for the running turn to end.";

  const statusState = useComposerStatusState({
    session,
    activityNowMs,
    timelineItems,
    liveActivity,
    composerPlaceholder,
  });
  const leafRef = useComposerLeafPulse(activityFeed, statusState.leafLive);

  // Only show Model + Reasoning controls when the active send target honors
  // overrides (Console turns, ended-Helm Console continuations, or relocated
  // continuations). Live Helm targeting the current machine owns its own model
  // and silently ignores composer overrides, so never render a fake picker there.
  const targetHonorsModelOverride =
    session.session_state.mode === "console" ||
    isRelocatedTarget ||
    (session.session_state.control.actions.send_input.state !== "available" &&
      session.session_state.control.actions.start_turn?.state === "available");
  canPersistConfigRef.current =
    isManagedLocal && !isRelocatedTarget && targetHonorsModelOverride;
  const [handoffState, setHandoffState] = useState<{ sessionId: string; initialAgent?: string } | null>(null);
  const [agentPopoverOpen, setAgentPopoverOpen] = useState(false);
  useEffect(() => {
    setAgentPopoverOpen(false);
  }, [session.id, isRelocatedTarget]);
  const handoffOrigin = continuationTargets.find((target) =>
    target.is_origin && target.online && target.other_providers?.length,
  );
  const handoffOtherProviders =
    handoffOrigin && onContinued && !isRelocatedTarget
      ? (handoffOrigin.other_providers ?? [])
      : [];
  const openHandoff = handoffOrigin && onContinued && !isRelocatedTarget
    ? (initialAgent?: string) => setHandoffState({ sessionId: session.id, initialAgent })
    : undefined;
  const hasComposerToolbar =
    targetHonorsModelOverride || otherAvailableTargets.length > 0 || Boolean(openHandoff);
  const providerFailed = session.session_state.presentation.primary?.key === "provider_error" ||
    ["provider_quota_exceeded", "provider_rate_limited"].includes(session.session_state.run?.end_reason ?? "");
  const cliUpdateRequired =
    !isSessionClosed(session) &&
    session.session_state.run?.end_reason === "provider_update_required";
  const offerModelRecovery =
    session.session_state.mode === "console" &&
    hasComposerToolbar &&
    !isSendLocked &&
    (sessionModelUnavailable(session) || cliUpdateRequired);
  const recoverWithAnotherModel = () => {
    const lastText = lastUserMessageText(timelineItems);
    if (!draft.trim() && lastText) setDraft(lastText);
    openModelPicker(modelPickerRef);
  };

  const targetMachineOnline = session.capabilities?.target_machine_online;
  const activeMachineName =
    selectedContinuationTarget?.machine_name ||
    (isRelocatedTarget
      ? matchingSelectedTarget?.machine_name || selectedTargetLabel || selectedTargetDeviceId
      : targetMachineName);
  const activeMachineOnline = selectedContinuationTarget
    ? selectedContinuationTarget.online
    : isRelocatedTarget
      ? Boolean(matchingSelectedTarget?.online)
      : targetMachineOnline;
  const showMachineChip = hasComposerToolbar && Boolean(activeMachineName);
  const hasMultipleMachineTargets = continuationTargets.length > 1;
  const providerDisplayName = session.provider ? getProviderLabel(session.provider) : "agent";

  // The runtime evidence icon belongs with the composer's controls when there
  // is a toolbar; without one it rides at the end of the status strip.
  const accessoryInToolbar = hasComposerToolbar && !showComposerUnavailableState;
  const composerAttachButton = attachImagesEnabled ? (
    <AttachmentTray
      showThumbs={false}
      attachments={composerAttachments.attachments}
      onAddFiles={composerAttachments.addFiles}
      onRemove={composerAttachments.removeAttachment}
      isCompressing={composerAttachments.isCompressing}
      disabled={isSubmitting}
      addDisabled={!attachmentInputEnabled}
    />
  ) : null;
  const stopInterruptButton = showInlineInterrupt ? (
    <StopInterruptButton
      isInterrupting={isInterrupting}
      interruptActionLabel={interruptActionLabel}
      parkedBackgroundWork={parkedBackgroundWork}
      onInterrupt={() => void handleInterrupt()}
    />
  ) : null;
  const composerActions = (
    <ComposerActions
      isMobileComposer={isMobileComposer}
      parkedBackgroundWork={parkedBackgroundWork}
      stopInterruptButton={stopInterruptButton}
      canSteerNow={canSteerNow}
      canFollowUpNow={canFollowUpNow}
      isComposerDisabled={isComposerDisabled}
      hasDraftOrAttachments={Boolean(draft.trim()) || composerAttachments.attachments.length > 0}
      hasComposerContent={hasComposerContent}
      isSubmitting={isSubmitting}
      isSendBlocked={isSendBlocked}
      isCompressing={composerAttachments.isCompressing}
      submitButtonLabel={submitButtonLabel}
      composerDisabledReason={composerDisabledReason}
      isSendLocked={isSendLocked}
      turnNoticeText={turnNoticeText}
      onSecondaryFollowUp={() => void handleSecondaryFollowUp()}
    />
  );

  const backgroundStopAll =
    canInterruptTurn && !isStalled && parkedBackgroundWork ? () => void handleInterrupt() : undefined;

  const handleEndGoal = useCallback(
    async (text: string) => {
      if (isComposerDisabled || isSendBlocked || isSubmitting) return;
      await handleManagedLocalSend(text, primaryIntent);
    },
    [handleManagedLocalSend, isComposerDisabled, isSendBlocked, isSubmitting, primaryIntent],
  );

  const canEndGoal = !showComposerUnavailableState && !isComposerDisabled && !isSendBlocked;
  useEffect(() => {
    if (!onGoalEndActionChange) return;
    onGoalEndActionChange(canEndGoal ? handleEndGoal : null);
    return () => onGoalEndActionChange(null);
  }, [onGoalEndActionChange, canEndGoal, handleEndGoal]);

  const slashHint = useMemo(
    () =>
      evaluateComposerSlash({
        provider: session.provider,
        mode: session.session_state.mode,
        text: draft,
        attachmentCount: composerAttachments.attachments.length,
      }),
    [session.provider, session.session_state.mode, draft, composerAttachments.attachments.length],
  );

  const composerStatusLine = (
    <ComposerStatusLine
      session={session}
      activityNowMs={activityNowMs}
      liveActivity={liveActivity}
      accessoryInToolbar={accessoryInToolbar}
      showComposerUnavailableState={showComposerUnavailableState}
      showMachineChip={showMachineChip}
      isMobileComposer={isMobileComposer}
      parkedBackgroundWork={parkedBackgroundWork}
      isInterrupting={isInterrupting}
      backgroundStopAll={backgroundStopAll}
      stopInterruptButton={stopInterruptButton}
      composerHeaderAccessory={composerHeaderAccessory}
      composerState={statusState.composerState}
      isDelegatedWork={statusState.isDelegatedWork}
      executing={statusState.executing}
      runningRow={statusState.runningRow}
      runningCallCount={statusState.runningCallCount}
      streamAhead={statusState.streamAhead}
      composerElapsedSeconds={statusState.composerElapsedSeconds}
      composerLeadLabel={statusState.composerLeadLabel}
      composerObservedClock={statusState.composerObservedClock}
      startingLabel={
        providerStarting
          ? `Starting ${providerDisplayName}${targetMachineName ? ` on ${targetMachineName}` : ""}`
          : null
      }
    />
  );

  return (
    <div
      className="session-chat session-chat--dock"
      data-testid="session-continuation-panel"
    >
      <ComposerTopAlerts
        error={error}
        onDismissError={() => setError(null)}
        isManagedLocal={isManagedLocal}
        isStalled={isStalled}
        isInterrupting={isInterrupting}
        onInterrupt={() => void handleInterrupt()}
        isComposerDisabled={isComposerDisabled}
        retainDockComposer={retainDockComposer}
        composerDisabledReason={composerDisabledReason}
        hostUpdateQueued={hostUpdateQueued}
        providerSignInNotice={session.provider_sign_in_notice ?? null}
      />

      {openHandoff && (providerFailed || showComposerUnavailableState) && (
        <div className="session-chat-agent-action">
          <button type="button" className="session-chat-model-recovery__action" data-testid="session-agent-recovery" disabled={isSubmitting} onClick={() => openHandoff()}>
            Fork to another agent…
          </button>
        </div>
      )}
      {handoffState?.sessionId === session.id && handoffOrigin && onContinued && (
        <AgentHandoffDialog
          key={`${session.id}:${handoffState.initialAgent ?? ""}`}
          sessionId={session.id}
          origin={handoffOrigin}
          currentProvider={session.provider}
          initialAgent={handoffState.initialAgent}
          cwd={session.worktree?.path || session.cwd || ""}
          draft={draft}
          active={isSessionExecuting || isSendLocked}
          onClose={() => setHandoffState(null)}
          onContinued={(id) => {
            setHandoffState(null);
            onContinued(id);
          }}
        />
      )}
      {composerStatusLine}

      <form
        className={`session-chat-composer session-chat-composer--dock${statusState.composerState.tone === "live" ? " session-chat-composer--running" : ""}`}
        onSubmit={handleSend}
        title={composerDisabledReason ?? undefined}
        onPaste={attachmentInputEnabled ? handleComposerPaste : undefined}
        onDrop={attachmentInputEnabled ? handleComposerDrop : undefined}
        onDragOver={attachmentInputEnabled ? handleComposerDragOver : undefined}
      >
        <span ref={leafRef} className="session-chat-composer__leaf" aria-hidden="true" />
        {showComposerUnavailableState ? (
          <ComposerUnavailableState
            managedLaunchSuggestion={managedLaunchSuggestion}
            composerDisabledTitle={composerDisabledTitle}
            composerDisabledReason={composerDisabledReason}
            composerDisabledAction={composerDisabledAction}
            otherAvailableTargets={otherAvailableTargets}
            onSelectTarget={selectContinuationTarget}
          />
        ) : (
          <>
            {isRelocatedTarget ? (
              <ContinuationTargetBanner
                selectedContinuationTarget={selectedContinuationTarget}
                selectedTargetCwd={selectedTargetCwd}
                isSessionExecuting={isSessionExecuting}
                activeMachineName={activeMachineName}
                relocatedTargetUnavailableReason={relocatedTargetUnavailableReason}
                modelResetToMachine={continuationModelResetToMachine}
                hasAttachments={composerAttachments.attachments.length > 0}
                onOpenPopover={() => {
                  void queryClient.invalidateQueries({
                    queryKey: ["session-continuation-targets", session.id],
                  });
                  setMachinePopoverOpen(true);
                }}
                onReset={resetContinuationTarget}
                onClearAttachments={() => composerAttachments.clear()}
              />
            ) : null}
            {pendingApprovalConfirm ? (
              <HeadlessApprovalConfirm
                activeMachineName={activeMachineName}
                rememberSkipApproval={rememberSkipApproval}
                onRememberChange={setRememberSkipApproval}
                onConfirm={handleConfirmHeadlessSend}
                onCancel={() => setPendingApprovalConfirm(false)}
                onOpenResume={
                  onOpenResume
                    ? () => {
                        setPendingApprovalConfirm(false);
                        onOpenResume();
                      }
                    : undefined
                }
              />
            ) : null}
            {blockedKeyboardSubmit ? (
              <div
                className="session-chat-confirmation"
                data-testid="session-chat-explicit-submit-hint"
              >
                {keyboardHintText || `Click "${submitLabel}" to confirm.`}
              </div>
            ) : null}
            {attachImagesEnabled &&
            (composerAttachments.attachments.length > 0 ||
              composerAttachments.error) ? (
              <AttachmentTray
                showAdd={false}
                attachments={composerAttachments.attachments}
                onAddFiles={composerAttachments.addFiles}
                onRemove={composerAttachments.removeAttachment}
                isCompressing={composerAttachments.isCompressing}
                error={composerAttachments.error}
                onClearError={composerAttachments.clearError}
                disabled={isSubmitting}
                addDisabled={!attachmentInputEnabled}
              />
            ) : null}
            {offerModelRecovery ? (
              <div className="session-chat-model-recovery" data-testid="session-model-recovery">
                <span className="session-chat-model-recovery__dot" aria-hidden="true" />
                <span className="session-chat-model-recovery__copy">
                  {cliUpdateRequired ? (
                    <>
                      <strong>CLI update needed.</strong> Update {providerDisplayName}
                      {activeMachineName ? ` on ${activeMachineName}` : ""}, or pick another model and send again.
                    </>
                  ) : (
                    <>
                      <strong>Model unavailable.</strong> The agent could not use this model. Pick another and send again.
                    </>
                  )}
                </span>
                <button
                  type="button"
                  className="session-chat-model-recovery__action"
                  onClick={recoverWithAnotherModel}
                  data-testid="session-model-recovery-action"
                >
                  Pick another model
                </button>
              </div>
            ) : null}
            <div
              className={`session-chat-composer-row${
                hasComposerToolbar ? " session-chat-composer-row--stacked" : ""
              }`}
            >
              {hasComposerToolbar ? null : composerAttachButton}
              <div className="session-chat-composer-input">
                <div
                  className={`session-chat-composer-line${slashHint ? " has-slash-highlight" : ""}`}
                >
                  {slashHint ? (
                    <div className="session-chat-composer-highlight" aria-hidden="true">
                      <span>{slashHint.leading}</span>
                      <span
                        className={`session-chat-composer-token${slashHint.refused ? " is-refused" : ""}`}
                      >
                        {slashHint.token}
                      </span>
                      <span>
                        {draft.slice(slashHint.leading.length + slashHint.token.length)}
                      </span>
                      {draft.endsWith("\n") ? "\n" : null}
                    </div>
                  ) : null}
                  <textarea
                    ref={composerTextareaRef}
                    value={draft}
                    onChange={(e) => handleDraftChange(e.target.value)}
                    onKeyDown={handleKeyDown}
                    placeholder={statusState.dockPlaceholder}
                    aria-label="Next instruction"
                    disabled={isSubmitting}
                    rows={1}
                  />
                </div>
                {slashHint ? (
                  <div
                    className={`session-chat-slash-hint${slashHint.refused ? " session-chat-slash-hint--refused" : ""}`}
                    data-testid="session-composer-slash-hint"
                    data-slash-refused={slashHint.refused ? "true" : undefined}
                    role={slashHint.refused ? "alert" : "status"}
                  >
                    <span className="session-chat-slash-hint__glyph" aria-hidden="true">
                      {slashHint.refused ? "✕" : "↳"}
                    </span>
                    <span className="session-chat-slash-hint__text">
                      {slashHint.message}
                      {slashHint.escapeTip ? ` ${slashHint.escapeTip}` : ""}
                    </span>
                  </div>
                ) : null}
              </div>
              {hasComposerToolbar ? (
                <div
                  className="session-chat-composer-toolbar"
                  data-testid="session-chat-composer-toolbar"
                >
                  {composerAttachButton}
                  {showMachineChip && activeMachineName ? (
                    <MachineTargetPopover
                      machineChipWrapRef={machineChipWrapRef}
                      composerTextareaRef={composerTextareaRef}
                      activeMachineName={activeMachineName}
                      activeMachineOnline={activeMachineOnline}
                      targetMachineName={targetMachineName}
                      targetMachineOnline={targetMachineOnline}
                      providerDisplayName={providerDisplayName}
                      sessionCwd={session.cwd}
                      isRelocatedTarget={isRelocatedTarget}
                      isSessionExecuting={isSessionExecuting}
                      isMobileComposer={isMobileComposer}
                      hasMultipleMachineTargets={hasMultipleMachineTargets}
                      machinePopoverOpen={machinePopoverOpen}
                      onTogglePopover={() => {
                        if (!machinePopoverOpen) {
                          setAgentPopoverOpen(false);
                          void queryClient.invalidateQueries({
                            queryKey: ["session-continuation-targets", session.id],
                          });
                        }
                        setMachinePopoverOpen((open) => !open);
                      }}
                      setMachinePopoverOpen={setMachinePopoverOpen}
                      continuationTargets={continuationTargets}
                      selectedContinuationTarget={selectedContinuationTarget}
                      selectedTargetCwd={selectedTargetCwd}
                      setSelectedTargetCwd={setSelectedTargetCwd}
                      onSelectTarget={selectContinuationTarget}
                      onOpenResume={onOpenResume}
                      onOpenBranch={onOpenBranch}
                    />
                  ) : null}
                  {openHandoff && handoffOtherProviders.length > 0 && activeMachineName ? (
                    <AgentTargetPopover
                      currentProvider={session.provider}
                      providerDisplayName={providerDisplayName}
                      machineName={activeMachineName}
                      otherProviders={handoffOtherProviders}
                      open={agentPopoverOpen}
                      onToggle={() => {
                        if (!agentPopoverOpen) setMachinePopoverOpen(false);
                        setAgentPopoverOpen((open) => !open);
                      }}
                      onClose={() => setAgentPopoverOpen(false)}
                      onSelectOtherProvider={openHandoff}
                    />
                  ) : null}
                  {targetHonorsModelOverride ? (
                    <ModelPicker
                      pickerRef={modelPickerRef}
                      deviceId={selectedContinuationTarget?.device_id ?? session.device_id}
                      provider={session.provider}
                      value={selectedModel}
                      onChange={handleSelectedModelChange}
                      effort={selectedEffort}
                      onEffortChange={handleSelectedEffortChange}
                      testId="session-model-select"
                      effortTestId="session-effort"
                    />
                  ) : null}
                  <span className="session-chat-composer-toolbar__spacer" />
                  {accessoryInToolbar && composerHeaderAccessory ? (
                    <span className="session-chat-composer-row__accessory">
                      {composerHeaderAccessory}
                    </span>
                  ) : null}
                  {composerActions}
                </div>
              ) : (
                composerActions
              )}
            </div>
          </>
        )}
      </form>
    </div>
  );
}

import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type Dispatch,
  type RefObject,
  type SetStateAction,
} from "react";
import { useQueryClient } from "@tanstack/react-query";
import {
  createSessionContinuation,
  type SessionContinuationTarget,
} from "@/shared/api/agents";
import type { MachineModelsResponse } from "@/shared/api/index";
import { ApiError } from "@/shared/api/base";
import { findMatchingModelRow } from "@/features/launch/modelSearch";

interface StoredContinuationAttempt {
  text: string;
  deviceId: string;
  cwd: string;
  id: string;
}

interface UseContinuationTargetOptions {
  sessionId: string;
  provider?: string | null;
  continuationTargets: SessionContinuationTarget[];
  composerTextareaRef: RefObject<HTMLTextAreaElement | null>;
  draft: string;
  setDraft: (value: string) => void;
  selectedModel: string;
  selectedEffort?: string | null;
  selectedEffortExplicit?: boolean;
  isSubmitting: boolean;
  setIsSubmitting: Dispatch<SetStateAction<boolean>>;
  setError: Dispatch<SetStateAction<string | null>>;
  setPendingApprovalConfirm: Dispatch<SetStateAction<boolean>>;
  onResetModelToSession: () => void;
  onClearModelForContinuation: (targetMachineName: string) => void;
  onContinued?: (sessionId: string) => void;
}

export function useContinuationTarget({
  sessionId,
  provider,
  continuationTargets,
  composerTextareaRef,
  draft,
  setDraft,
  selectedModel,
  selectedEffort = null,
  selectedEffortExplicit = false,
  isSubmitting,
  setIsSubmitting,
  setError,
  setPendingApprovalConfirm,
  onResetModelToSession,
  onClearModelForContinuation,
  onContinued,
}: UseContinuationTargetOptions) {
  const queryClient = useQueryClient();
  const [selectedTargetDeviceId, setSelectedTargetDeviceId] = useState<string | null>(null);
  const [allowBrief, setAllowBrief] = useState(false);
  const [selectedTargetLabel, setSelectedTargetLabel] = useState<string>("");
  const [selectedTargetCwd, setSelectedTargetCwd] = useState<string>("");
  const [machinePopoverOpen, setMachinePopoverOpen] = useState(false);
  const machineChipWrapRef = useRef<HTMLDivElement | null>(null);
  const continuationAttemptRef = useRef<StoredContinuationAttempt | null>(null);

  const isMountedRef = useRef(true);
  useEffect(() => {
    isMountedRef.current = true;
    return () => {
      isMountedRef.current = false;
    };
  }, []);

  const continuationAttemptKey = `longhouse:continuation-attempt:${sessionId}`;
  const readStoredContinuationAttempt = useCallback((): StoredContinuationAttempt | null => {
    try {
      const raw = window.sessionStorage.getItem(continuationAttemptKey);
      if (!raw) return null;
      const parsed = JSON.parse(raw) as {
        text?: unknown;
        deviceId?: unknown;
        cwd?: unknown;
        id?: unknown;
      };
      if (
        typeof parsed.text === "string" &&
        typeof parsed.deviceId === "string" &&
        typeof parsed.cwd === "string" &&
        typeof parsed.id === "string"
      ) {
        return {
          text: parsed.text,
          deviceId: parsed.deviceId,
          cwd: parsed.cwd,
          id: parsed.id,
        };
      }
    } catch {
      // Ignore storage errors
    }
    return null;
  }, [continuationAttemptKey]);

  const writeStoredContinuationAttempt = useCallback(
    (attempt: StoredContinuationAttempt | null) => {
      try {
        if (attempt) {
          window.sessionStorage.setItem(continuationAttemptKey, JSON.stringify(attempt));
        } else {
          window.sessionStorage.removeItem(continuationAttemptKey);
        }
      } catch {
        // Ignore storage errors
      }
    },
    [continuationAttemptKey],
  );

  useEffect(() => {
    setMachinePopoverOpen(false);
    setSelectedTargetDeviceId(null);
    setSelectedTargetLabel("");
    setSelectedTargetCwd("");
    continuationAttemptRef.current = null;
  }, [sessionId]);

  useEffect(() => {
    if (!machinePopoverOpen) return;
    const onPointerDown = (event: MouseEvent) => {
      const target = event.target as Node | null;
      if (target && machineChipWrapRef.current?.contains(target)) return;
      setMachinePopoverOpen(false);
    };
    const onKeyDown = (event: globalThis.KeyboardEvent) => {
      if (event.key === "Escape") {
        setMachinePopoverOpen(false);
        requestAnimationFrame(() => composerTextareaRef.current?.focus());
      }
    };
    document.addEventListener("mousedown", onPointerDown);
    document.addEventListener("keydown", onKeyDown);
    return () => {
      document.removeEventListener("mousedown", onPointerDown);
      document.removeEventListener("keydown", onKeyDown);
    };
  }, [composerTextareaRef, machinePopoverOpen]);

  const otherAvailableTargets = useMemo(
    () => continuationTargets.filter((target) => !target.is_origin && target.provider_available),
    [continuationTargets],
  );
  const matchingSelectedTarget = useMemo(() => {
    if (!selectedTargetDeviceId) return null;
    return (
      continuationTargets.find(
        (target) => target.device_id === selectedTargetDeviceId && !target.is_origin,
      ) ?? null
    );
  }, [continuationTargets, selectedTargetDeviceId]);
  const selectedContinuationTarget =
    matchingSelectedTarget && matchingSelectedTarget.provider_available
      ? matchingSelectedTarget
      : null;
  // Relocation is an explicit user choice: if the chosen machine goes offline
  // or becomes unavailable, stay relocated with send disabled rather than
  // silently reverting to the origin session.
  const isRelocatedTarget = Boolean(selectedTargetDeviceId);
  const relocatedTargetUnavailableReason =
    isRelocatedTarget && !selectedContinuationTarget
      ? matchingSelectedTarget?.unavailable_reason ||
        `${matchingSelectedTarget?.machine_name || selectedTargetLabel || selectedTargetDeviceId} is offline or unavailable`
      : null;

  const resetContinuationTarget = useCallback(() => {
    setSelectedTargetDeviceId(null);
    setSelectedTargetLabel("");
    setSelectedTargetCwd("");
    continuationAttemptRef.current = null;
    writeStoredContinuationAttempt(null);
    setPendingApprovalConfirm(false);
    onResetModelToSession();
  }, [onResetModelToSession, setPendingApprovalConfirm, writeStoredContinuationAttempt]);

  const selectContinuationTarget = useCallback(
    (target: SessionContinuationTarget) => {
      if (target.is_origin) {
        resetContinuationTarget();
        setMachinePopoverOpen(false);
        return;
      }
      if (!target.provider_available) return;
      setAllowBrief(target.mechanism === "handoff_brief");
      setSelectedTargetDeviceId(target.device_id);
      setSelectedTargetLabel(target.machine_name);
      setSelectedTargetCwd(target.default_cwd || "~");
      const targetCatalog = queryClient.getQueryData<MachineModelsResponse>([
        "machine-models",
        target.device_id,
      ]);
      const targetProviderRows =
        targetCatalog?.providers?.find((entry) => entry.provider === provider)?.models ?? [];
      const currentModelClean = selectedModel.trim();
      const targetSupportsCurrentModel =
        Boolean(currentModelClean) &&
        Boolean(findMatchingModelRow(targetProviderRows, currentModelClean));
      if (!targetSupportsCurrentModel) {
        onClearModelForContinuation(target.machine_name);
      }
      setPendingApprovalConfirm(false);
      setError(null);
      setMachinePopoverOpen(false);
      requestAnimationFrame(() => composerTextareaRef.current?.focus());
    },
    [
      composerTextareaRef,
      onClearModelForContinuation,
      provider,
      queryClient,
      resetContinuationTarget,
      selectedModel,
      setError,
      setPendingApprovalConfirm,
    ],
  );

  const executeContinuationSend = useCallback(async () => {
    if (!selectedContinuationTarget) return;
    const message = draft.trim();
    if (!message || isSubmitting) return;
    const targetDeviceId = selectedContinuationTarget.device_id;
    const targetCwd =
      selectedTargetCwd.trim() || selectedContinuationTarget.default_cwd || "~";
    const existingAttempt =
      continuationAttemptRef.current ?? readStoredContinuationAttempt();
    if (
      existingAttempt?.text === message &&
      existingAttempt?.deviceId === targetDeviceId &&
      existingAttempt?.cwd === targetCwd
    ) {
      continuationAttemptRef.current = existingAttempt;
    } else {
      continuationAttemptRef.current = {
        text: message,
        deviceId: targetDeviceId,
        cwd: targetCwd,
        id: crypto.randomUUID(),
      };
      writeStoredContinuationAttempt(continuationAttemptRef.current);
    }
    const attempt = continuationAttemptRef.current;
    setIsSubmitting(true);
    setError(null);
    setPendingApprovalConfirm(false);
    setMachinePopoverOpen(false);
    try {
      const created = await createSessionContinuation(sessionId, {
        target_device_id: targetDeviceId,
        ...(allowBrief && selectedContinuationTarget.mechanism === "handoff_brief" ? { allow_handoff_brief: true } : {}),
        target_cwd: targetCwd,
        message,
        client_request_id: attempt.id,
        model: selectedModel.trim() || undefined,
        ...(selectedEffortExplicit ? { effort: selectedEffort?.trim().toLowerCase() || null } : {}),
      });
      continuationAttemptRef.current = null;
      writeStoredContinuationAttempt(null);
      try {
        window.sessionStorage.removeItem(`longhouse:composer-draft:${sessionId}`);
      } catch {
        // Ignore storage errors
      }
      if (!isMountedRef.current) return;
      setDraft("");
      setSelectedTargetDeviceId(null);
      setSelectedTargetLabel("");
      setSelectedTargetCwd("");
      onContinued?.(created.session_id);
    } catch (caught: unknown) {
      void queryClient.invalidateQueries({
        queryKey: ["session-continuation-targets", sessionId],
      });
      if (!isMountedRef.current) return;
      setError(
        caught instanceof ApiError
          ? caught.message
          : `Couldn't continue on ${selectedContinuationTarget.machine_name}`,
      );
    } finally {
      if (isMountedRef.current) {
        setIsSubmitting(false);
      }
    }
  }, [
    draft,
    isSubmitting,
    onContinued,
    queryClient,
    readStoredContinuationAttempt,
    allowBrief,
    selectedContinuationTarget,
    selectedEffort,
    selectedEffortExplicit,
    selectedModel,
    selectedTargetCwd,
    sessionId,
    setDraft,
    setError,
    setIsSubmitting,
    setPendingApprovalConfirm,
    writeStoredContinuationAttempt,
  ]);

  return {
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
  };
}

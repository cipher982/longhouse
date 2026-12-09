#if DEBUG
import SwiftUI

// MARK: - Preview helpers

/// Served session-state facts, camelCase because the preview decodes with a
/// plain JSONDecoder. Every key the contract carries is present so a preview
/// never renders the "unknown" fallback by accident.
private func factsJSON(
    mode: String = "helm",
    disposition: String = "open",
    runLifecycle: String? = "running",
    activity: String,
    tool: String? = nil,
    observedAt: String? = nil,
    validUntil: String? = nil,
    controlConnection: String = "connected",
    sendInput: String = "available",
    sendInputReason: String? = nil,
    reattachReason: String? = "not_needed",
    primaryKey: String,
    primaryLabel: String,
    primaryTone: String,
    access: (key: String, label: String, tone: String)? = nil,
    pendingInteractionKind: String? = nil,
    startTurnState: String = "unavailable",
    startTurnReason: String? = "not_console"
) -> String {
    func q(_ value: String?) -> String { value.map { "\"\($0)\"" } ?? "null" }
    let accessJSON = access.map {
        "{ \"key\": \"\($0.key)\", \"label\": \"\($0.label)\", \"tone\": \"\($0.tone)\", \"observedAt\": null }"
    } ?? "null"
    return """
    {
      "contractVersion": 2,
      "presentationPolicyVersion": 2,
      "mode": "\(mode)",
      "dispositionState": "\(disposition)",
      "dispositionCloseReason": null,
      "launchState": null,
      "runLifecycle": \(q(runLifecycle)),
      "activityState": "\(activity)",
      "activityRawKind": null,
      "activityTool": \(q(tool)),
      "activitySource": null,
      "activityObservedAt": \(q(observedAt)),
      "activityValidUntil": \(q(validUntil)),
      "controlOwnership": "owned",
      "controlConnection": "\(controlConnection)",
      "workingSet": "open",
      "unread": false,
      "lastResultAt": null,
      "lastResultOutcome": null,
      "startTurn": { "state": "\(startTurnState)", "reason": \(q(startTurnReason)) },
      "sendInput": { "state": "\(sendInput)", "reason": \(q(sendInputReason)) },
      "interrupt": { "state": "available", "reason": null },
      "terminate": { "state": "unavailable", "reason": "unsupported" },
      "reattach": { "state": "unavailable", "reason": \(q(reattachReason)) },
      "resume": { "state": "unavailable", "reason": "run_active" },
      "branch": { "state": "unavailable", "reason": "run_active" },
      "pendingInteractionKind": \(q(pendingInteractionKind)),
      "transcriptConvergence": "current",
      "primary": { "key": "\(primaryKey)", "label": "\(primaryLabel)", "tone": "\(primaryTone)", "observedAt": \(q(observedAt)) },
      "access": \(accessJSON),
      "transcript": null,
      "commitSeq": null
    }
    """
}

private func isoDate(secondsAgo: TimeInterval) -> String {
    let formatter = ISO8601DateFormatter()
    formatter.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
    return formatter.string(from: Date().addingTimeInterval(-secondsAgo))
}

private extension SessionDetail {
    static func mock(
        provider: String = "claude",
        project: String = "zerg",
        homeLabel: String = "clifford",
        canSteer: Bool = false,
        canFollowUp: Bool = false,
        executing: Bool = false,
        placeholder: String = "Message",
        stateFactsJSON: String,
        transcriptPreviewJSON: String? = nil,
        pauseRequestJSON: String? = nil
    ) -> SessionDetail {
        // The server projects the same tool into both places
        // (session_views: compact_tool_label = activity.tool).
        let tool = (try? JSONDecoder().decode(SessionStateFacts.self, from: Data(stateFactsJSON.utf8)))?.activityTool
        let json = """
        {
          "id": "preview-1",
          "provider": "\(provider)",
          "project": "\(project)",
          "cwd": "/Users/example/code",
          "gitBranch": "main",
          "summary": "Backup architecture restore",
          "title": "Backup Architecture Restore",
          "summaryTitle": "Backup Architecture Restore",
          "presenceState": "\(executing ? "running" : "idle")",
          "homeLabel": "\(homeLabel)",
          "capabilities": {
            "canFollowUp": \(canFollowUp),
            "canSteerActiveTurn": \(canSteer),
            "composerPlaceholder": "\(placeholder)"
          },
          "runtimeDisplay": {
            "truthTier": "managed-local",
            "signalTier": "phase_signal",
            "state": "\(executing ? "running" : "idle")",
            "tone": "\(executing ? "running" : "idle")",
            "headline": "",
            "detail": null,
            "phaseLabel": "",
            "compactToolLabel": \(tool.map { "\"\($0)\"" } ?? "null"),
            "isLive": true,
            "isExecuting": \(executing),
            "needsAttention": false,
            "isIdle": \(!executing),
            "isStalled": false,
            "isManagedLocalTruth": true,
            "hasSignal": true,
            "controlPath": "managed",
            "activityRecency": "live",
            "lifecycle": "open",
            "hostState": "online",
            "terminalReason": null,
            "pauseRequest": \(pauseRequestJSON ?? "null")
          },
          "stateFacts": \(stateFactsJSON)\(transcriptPreviewJSON.map { ",\n          \"transcriptPreview\": \($0)" } ?? "")
        }
        """
        do {
            return try JSONDecoder().decode(SessionDetail.self, from: Data(json.utf8))
        } catch {
            print("--- [SessionDetail.mock decoding failure] ---")
            print(error)
            print(json)
            fatalError("Failed to decode SessionDetail mock: \(error)")
        }
    }
}

private func approvalPreviewJSON() -> String {
    """
    {
      "id": "pause-preview",
      "sessionId": "preview-1",
      "runtimeKey": "claude:preview-1",
      "kind": "permission_prompt",
      "status": "pending",
      "provider": "claude",
      "canRespond": false,
      "title": "Allow the Bash command?",
      "summary": "The provider is waiting before it runs the cleanup command.",
      "toolName": "Bash",
      "questions": [],
      "occurredAt": "\(isoDate(secondsAgo: 8))",
      "lastSeenAt": "\(isoDate(secondsAgo: 2))",
      "resolvedAt": null,
      "expiresAt": null
    }
    """
}

private func toolPreviewJSON(tool: String, command: String, running: Bool = true) -> String {
    """
    {
      "eventId": 4870,
      "text": "\(command)",
      "role": "assistant",
      "toolName": "\(tool)",
      "toolInputJSON": { "command": "\(command)" },
      "toolOutputText": null,
      "toolCallId": "call-1",
      "toolCallState": "\(running ? "running" : "completed")",
      "eventOrigin": "durable",
      "timestamp": "\(isoDate(secondsAgo: 31))",
      "isProvisional": false,
      "isComplete": false,
      "contentCursor": null,
      "isStale": false,
      "staleReason": null
    }
    """
}

private func provisionalTextPreviewJSON(_ text: String) -> String {
    """
    {
      "eventId": 4871,
      "text": "\(text)",
      "role": "assistant",
      "toolName": null,
      "toolInputJSON": null,
      "toolOutputText": null,
      "toolCallId": null,
      "toolCallState": null,
      "eventOrigin": "live_provisional",
      "timestamp": "\(isoDate(secondsAgo: 1))",
      "isProvisional": true,
      "isComplete": false,
      "contentCursor": "codex:preview:1",
      "isStale": false,
      "staleReason": null
    }
    """
}

/// A strip seeded with a realistic last twelve seconds. Offsets are seconds
/// ago; the store keeps whatever falls inside its window.
@MainActor
private func seededActivity(_ pattern: [(TimeInterval, ActivityPulse.Kind)]) -> ActivityPulseStore {
    let store = ActivityPulseStore()
    let now = Date()
    for (secondsAgo, kind) in pattern.sorted(by: { $0.0 > $1.0 }) {
        store.record(kind, at: now.addingTimeInterval(-secondsAgo))
    }
    return store
}

@MainActor
private func codexBurst() -> ActivityPulseStore {
    let pattern: [(TimeInterval, ActivityPulse.Kind)] = [
        (11.4, .toolStart), (11.1, .textDelta), (10.7, .textDelta),
        (10.3, .textDelta), (9.9, .textDelta), (9.5, .textDelta),
        (8.9, .textDelta), (8.5, .textDelta), (8.0, .textDelta),
        (7.3, .textDelta), (6.8, .textDelta), (6.1, .toolResult),
        (5.2, .message), (5.0, .textDelta), (4.7, .textDelta),
        (4.4, .textDelta), (4.0, .textDelta), (3.6, .textDelta),
        (0.4, .toolStart)
    ]
    return seededActivity(pattern)
}

@MainActor
private func claudeSparse() -> ActivityPulseStore {
    seededActivity([(10.8, .toolResult), (10.2, .message), (7.9, .toolStart), (2.4, .state)])
}

// MARK: - Preview chrome — the real bottom card over a fake transcript

private struct SessionScreenPreview: View {
    let detail: SessionDetail
    let activity: ActivityPulseStore
    var transcript: [String] = [
        "The restore has reached 9.2 GB and remains healthy.",
        "Checksums so far match the manifest; continuing with the exact restore.",
    ]
    var connection: SessionRealtimeConnection = .connected
    var hostUpdateState: HostUpdateState = HostUpdateState()
    var hostUpdateNow: Date = Date()
    var isSending: Bool = false
    var queuedInputCount: Int = 0
    var queuedElsewhereCount: Int = 0
    var modelChip: ModelChipDisplay? = nil
    var failedRunLabel: String? = nil
    @State private var text: String
    @FocusState private var composerFocused: Bool

    init(
        detail: SessionDetail,
        activity: ActivityPulseStore,
        transcript: [String] = [
            "The restore has reached 9.2 GB and remains healthy.",
            "Checksums so far match the manifest; continuing with the exact restore.",
        ],
        connection: SessionRealtimeConnection = .connected,
        draft: String = "",
        isSending: Bool = false,
        queuedInputCount: Int = 0,
        queuedElsewhereCount: Int = 0,
        modelChip: ModelChipDisplay? = nil,
        failedRunLabel: String? = nil,
        hostUpdateState: HostUpdateState = HostUpdateState(),
        hostUpdateNow: Date = Date()
    ) {
        self.modelChip = modelChip
        self.failedRunLabel = failedRunLabel
        self.detail = detail
        self.activity = activity
        self.transcript = transcript
        self.connection = connection
        self.isSending = isSending
        self.queuedInputCount = queuedInputCount
        self.queuedElsewhereCount = queuedElsewhereCount
        self.hostUpdateState = hostUpdateState
        self.hostUpdateNow = hostUpdateNow
        _text = State(initialValue: draft)
    }

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: 14) {
                    ForEach(transcript, id: \.self) { line in
                        Text(line).font(.body)
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(20)
            }
            .safeAreaInset(edge: .top, spacing: 0) {
                if let recap = detail.recap {
                    VStack(spacing: 0) {
                        SessionRecapBanner(recap: recap, usage: detail.usageLatest, detail: detail)
                        Divider()
                    }
                } else if detail.usageLatest != nil || detail.worktree != nil || detail.permissionMode != nil || !(detail.sessionCrons ?? []).isEmpty {
                    VStack(spacing: 0) {
                        SessionUsageChip(usage: detail.usageLatest, detail: detail)
                            .padding(.horizontal, 16)
                            .padding(.vertical, 5)
                            .background(.bar)
                        Divider()
                    }
                }
            }
            .safeAreaInset(edge: .bottom, spacing: 0) {
                SessionSignalField(
                    detail: detail,
                    activity: activity
                ) {
                    VStack(alignment: .leading, spacing: 8) {
                        SessionRuntimeDock(
                            detail: detail,
                            activity: activity,
                            realtimeConnection: connection,
                            hostUpdateState: hostUpdateState,
                            hostUpdateNow: hostUpdateNow
                        )
                        if SessionComposerControlState.isVisible(for: detail) {
                            SessionComposer(
                                detail: detail,
                                text: $text,
                                focused: $composerFocused,
                                modelChip: modelChip,
                                failedRunLabel: failedRunLabel,
                                queuedInputCount: queuedInputCount,
                                queuedElsewhereCount: queuedElsewhereCount,
                                isSending: isSending,
                                onFollowUpInstead: {},
                                onDismissTurnEnded: {},
                                onPauseRespond: { _, _, _, _ in false },
                                onSend: { _ in },
                                actionMenu: { menu in
                                    SessionComposerActionMenu(
                                        detail: detail,
                                        attachmentSlotsLeft: ComposerAttachmentLimits.maxAttachments,
                                        isProcessing: false,
                                        isSending: isSending,
                                        onAttach: {},
                                        stopLabel: menu.stopLabel,
                                        onArmStop: menu.armStop
                                    )
                                },
                                attachmentTray: { EmptyView() }
                            )
                        }
                    }
                }
                .padding(.horizontal, 12)
                .padding(.bottom, 10)
            }
            .navigationTitle("Session")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .principal) {
                    SessionNavigationHeader(
                        title: detail.displayTitle,
                        subtitle: detail.identitySubtitle
                    )
                }
                ToolbarItem(placement: .topBarTrailing) {
                    Menu {
                        Button {} label: { Label("Lock Screen Updates", systemImage: "bell") }
                        Divider()
                        Button {} label: { Label("Copy Link", systemImage: "link") }
                        Button {} label: { Label("Open on Web", systemImage: "safari") }
                    } label: {
                        Label("Session actions", systemImage: "ellipsis").labelStyle(.iconOnly)
                    }
                }
            }
        }
    }
}

private struct PreviewSubtitle: ViewModifier {
    let subtitle: String?

    func body(content: Content) -> some View {
        content
    }
}

/// A deterministic preview of a transport loss after the dock has observed a
/// healthy stream. This exercises the same local transition as a real viewer,
/// so it does not need a preview-only production flag.
private struct PreviewConnectionDrop: View {
    let detail: SessionDetail
    let activity: ActivityPulseStore
    var transcript: [String] = []
    @State private var connection: SessionRealtimeConnection = .connected

    var body: some View {
        SessionScreenPreview(
            detail: detail,
            activity: activity,
            transcript: transcript,
            connection: connection
        )
        .onAppear {
            connection = .disconnected
        }
    }
}

// MARK: - Previews

#Preview("Working · Codex · strip busy · Dark") {
    SessionScreenPreview(
        detail: .mock(
            provider: "codex",
            canSteer: true,
            canFollowUp: true,
            executing: true,
            placeholder: "Steer this turn",
            stateFactsJSON: factsJSON(
                activity: "executing",
                tool: "shell",
                observedAt: isoDate(secondsAgo: 31),
                validUntil: isoDate(secondsAgo: -90),
                primaryKey: "executing",
                primaryLabel: "Using shell",
                primaryTone: "running",
                access: ("live_control", "Live control", "success")
            ),
            transcriptPreviewJSON: toolPreviewJSON(
                tool: "shell",
                command: "rsync -a --info=progress2 /vol/backups/exact /mnt/restore"
            )
        ),
        activity: codexBurst(),
        draft: "Check the newest restore checkpoint"
    )
    .preferredColorScheme(.dark)
    .emberChrome()
}

#Preview("Working · quiet tool · Dark") {
    SessionScreenPreview(
        detail: .mock(
            provider: "claude",
            executing: true,
            placeholder: "Steer this turn",
            stateFactsJSON: factsJSON(
                activity: "executing",
                tool: "Bash",
                observedAt: isoDate(secondsAgo: 120),
                validUntil: isoDate(secondsAgo: -480),
                primaryKey: "executing",
                primaryLabel: "Using Bash",
                primaryTone: "running",
                access: ("live_control", "Live control", "success")
            )
        ),
        activity: ActivityPulseStore(),
        transcript: ["The command is still running. No new output has arrived."]
    )
    .preferredColorScheme(.dark)
    .emberChrome()
}

#Preview("Console · Stop shares input row · Dark") {
    SessionScreenPreview(
        detail: .mock(
            provider: "omp",
            canFollowUp: true,
            executing: true,
            placeholder: "Follow up after this turn",
            stateFactsJSON: factsJSON(
                mode: "console",
                activity: "executing",
                tool: "Bash",
                observedAt: isoDate(secondsAgo: 4),
                validUntil: isoDate(secondsAgo: -45),
                sendInput: "unavailable",
                sendInputReason: "use_start_turn",
                reattachReason: "not_helm",
                primaryKey: "executing",
                primaryLabel: "Using Bash",
                primaryTone: "running",
                access: ("live_control", "Live control", "success"),
                startTurnState: "available",
                startTurnReason: nil
            )
        ),
        activity: ActivityPulseStore(),
        transcript: ["The session is running."]
    )
    .preferredColorScheme(.dark)
    .emberChrome()
}

private func consoleIdleFacts(failed: Bool) -> String {
    factsJSON(
        mode: "console",
        runLifecycle: "ended",
        activity: "quiescent",
        observedAt: isoDate(secondsAgo: 40),
        validUntil: isoDate(secondsAgo: -600),
        sendInput: "unavailable",
        sendInputReason: "use_start_turn",
        reattachReason: "not_helm",
        primaryKey: failed ? "ended" : "idle",
        primaryLabel: failed ? "Run failed" : "Idle",
        primaryTone: failed ? "blocked" : "idle",
        access: ("live_control", "Live control", "success"),
        startTurnState: "available",
        startTurnReason: nil
    )
}

#Preview("Console · model chip · Dark") {
    SessionScreenPreview(
        detail: .mock(provider: "claude", canFollowUp: true, stateFactsJSON: consoleIdleFacts(failed: false)),
        activity: ActivityPulseStore(),
        transcript: ["Opus finished the refactor and the tests pass."],
        modelChip: ModelChipDisplay(title: "Opus 5.5", isUnlisted: false)
    )
    .preferredColorScheme(.dark)
    .emberChrome()
}

#Preview("Console · model chip · Light") {
    SessionScreenPreview(
        detail: .mock(provider: "claude", canFollowUp: true, stateFactsJSON: consoleIdleFacts(failed: false)),
        activity: ActivityPulseStore(),
        transcript: ["Opus finished the refactor and the tests pass."],
        modelChip: ModelChipDisplay(title: "claude-opus-5.5", isUnlisted: true)
    )
    .preferredColorScheme(.light)
    .emberChrome()
}

#Preview("Console · run failed · Dark") {
    SessionScreenPreview(
        detail: .mock(provider: "claude", canFollowUp: true, stateFactsJSON: consoleIdleFacts(failed: true)),
        activity: ActivityPulseStore(),
        transcript: ["There's an issue with the selected model (claude-opus-5.5). It may not exist or you may not have access to it."],
        modelChip: ModelChipDisplay(title: "claude-opus-5.5", isUnlisted: true),
        failedRunLabel: "Model unavailable"
    )
    .preferredColorScheme(.dark)
    .emberChrome()
}

#Preview("Console · run failed · Light") {
    SessionScreenPreview(
        detail: .mock(provider: "claude", canFollowUp: true, stateFactsJSON: consoleIdleFacts(failed: true)),
        activity: ActivityPulseStore(),
        transcript: ["There's an issue with the selected model (claude-opus-5.5). It may not exist or you may not have access to it."],
        modelChip: ModelChipDisplay(title: "claude-opus-5.5", isUnlisted: true),
        failedRunLabel: "Model unavailable"
    )
    .preferredColorScheme(.light)
    .emberChrome()
}

#Preview("Composer · sending · Dark") {
    SessionScreenPreview(
        detail: .mock(
            provider: "claude",
            canSteer: false,
            canFollowUp: true,
            executing: true,
            placeholder: "Follow up after this turn",
            stateFactsJSON: factsJSON(
                activity: "executing",
                tool: "Bash",
                observedAt: isoDate(secondsAgo: 4),
                validUntil: isoDate(secondsAgo: -45),
                primaryKey: "executing",
                primaryLabel: "Using Bash",
                primaryTone: "running",
                access: ("live_control", "Live control", "success")
            )
        ),
        activity: claudeSparse(),
        draft: "Send the latest restore checkpoint",
        isSending: true
    )
    .preferredColorScheme(.dark)
    .emberChrome()
}

#Preview("Working · Claude · long tool · Dark") {
    SessionScreenPreview(
        detail: .mock(
            provider: "claude",
            canSteer: false,
            canFollowUp: true,
            executing: true,
            placeholder: "Follow up after this turn",
            stateFactsJSON: factsJSON(
                activity: "executing",
                tool: "Bash",
                observedAt: isoDate(secondsAgo: 72),
                validUntil: isoDate(secondsAgo: -120),
                primaryKey: "executing",
                primaryLabel: "Using Bash",
                primaryTone: "running",
                access: ("live_control", "Live control", "success")
            ),
            transcriptPreviewJSON: toolPreviewJSON(
                tool: "Bash",
                command: "pg_restore --verbose --jobs=4 -d longhouse backups/2026-09-01.dump"
            )
        ),
        activity: claudeSparse(),
        transcript: ["Running the full restore now. This will take a while."],
        draft: "Compare the checksums after this turn",
        queuedInputCount: 2,
        queuedElsewhereCount: 1
    )
    .preferredColorScheme(.dark)
    .emberChrome()
}

#Preview("Thinking · Codex streaming · Light") {
    SessionScreenPreview(
        detail: .mock(
            provider: "codex",
            canSteer: true,
            canFollowUp: true,
            executing: true,
            placeholder: "Steer this turn",
            stateFactsJSON: factsJSON(
                activity: "thinking",
                observedAt: isoDate(secondsAgo: 8),
                validUntil: isoDate(secondsAgo: -60),
                primaryKey: "thinking",
                primaryLabel: "Thinking",
                primaryTone: "thinking",
                access: ("live_control", "Live control", "success")
            ),
            transcriptPreviewJSON: provisionalTextPreviewJSON(
                "The manifest lists 4,930 objects.\\nComparing checksums for the last 60 now."
            )
        ),
        activity: codexBurst()
    )
    .preferredColorScheme(.light)
    .emberChrome()
}

#Preview("Needs approval · Dark") {
    SessionScreenPreview(
        detail: .mock(
            provider: "claude",
            executing: false,
            stateFactsJSON: factsJSON(
                activity: "blocked",
                tool: "Bash",
                observedAt: isoDate(secondsAgo: 140),
                primaryKey: "needs_approval",
                primaryLabel: "Needs approval",
                primaryTone: "blocked",
                access: ("live_control", "Live control", "success"),
                pendingInteractionKind: "approval"
            ),
            pauseRequestJSON: approvalPreviewJSON()
        ),
        activity: seededActivity([(9.5, .toolStart)]),
        draft: "Keep this draft while I review the request."
    )
    .preferredColorScheme(.dark)
    .emberChrome()
}

#Preview("Activity expired · connected viewer · Light") {
    SessionScreenPreview(
        detail: .mock(
            provider: "codex",
            canSteer: true,
            canFollowUp: true,
            executing: true,
            placeholder: "Steer this turn",
            stateFactsJSON: factsJSON(
                activity: "executing",
                tool: "shell",
                observedAt: isoDate(secondsAgo: 100),
                validUntil: isoDate(secondsAgo: 10),
                primaryKey: "executing",
                primaryLabel: "Using shell",
                primaryTone: "running",
                access: ("live_control", "Live control", "success")
            ),
            transcriptPreviewJSON: toolPreviewJSON(
                tool: "shell",
                command: "tail -f /var/log/restore.log"
            )
        ),
        activity: seededActivity([(1.5, .toolStart)]),
        transcript: ["The restore has not reported a new checkpoint."],
        connection: .connected
    )
    .preferredColorScheme(.light)
    .emberChrome()
}

#Preview("Ledger · Accessibility text") {
    SessionScreenPreview(
        detail: .mock(
            provider: "codex", canSteer: true, canFollowUp: true, executing: true,
            placeholder: "Steer this turn",
            stateFactsJSON: factsJSON(
                activity: "executing", tool: "shell",
                observedAt: isoDate(secondsAgo: 100), validUntil: isoDate(secondsAgo: 10),
                primaryKey: "executing", primaryLabel: "Using shell", primaryTone: "running",
                access: ("live_control", "Live control", "success")
            )
        ),
        activity: seededActivity([]),
        transcript: ["The restore has not reported a new checkpoint."],
        connection: .connected
    )
    .preferredColorScheme(.dark)
    .emberChrome()
    .environment(\.dynamicTypeSize, .accessibility2)
}

#Preview("Balanced · Receipts · Narrow large type") {
    SessionScreenPreview(
        detail: .mock(
            provider: "codex",
            canSteer: true,
            canFollowUp: true,
            executing: true,
            placeholder: "Steer this turn",
            stateFactsJSON: factsJSON(
                activity: "executing",
                tool: "shell",
                observedAt: isoDate(secondsAgo: 2),
                validUntil: isoDate(secondsAgo: -30),
                primaryKey: "executing",
                primaryLabel: "Running command",
                primaryTone: "running",
                access: ("live_control", "Live control", "success")
            )
        ),
        activity: codexBurst(),
        transcript: ["The latest checkpoint is still being verified."],
        draft: "Keep the draft anchored while checking the next result."
    )
    .preferredColorScheme(.light)
    .emberChrome()
    .environment(\.dynamicTypeSize, .accessibility3)
    .frame(width: 320, height: 740)
}

#Preview("Activity uncertain · stream disconnected · Dark") {

    PreviewConnectionDrop(
        detail: .mock(
            provider: "claude",
            executing: true,
            placeholder: "Follow up after this turn",
            stateFactsJSON: factsJSON(
                activity: "executing",
                tool: "Bash",
                observedAt: isoDate(secondsAgo: 45),
                // `isoDate(secondsAgo:)` counts *back* from now, so a positive
                // value is the past. This window expired 45s ago, which is what
                // makes the card uncertain rather than a live claim.
                validUntil: isoDate(secondsAgo: 45),
                primaryKey: "executing",
                primaryLabel: "Using Bash",
                primaryTone: "running",
                access: ("live_control", "Live control", "success")
            ),
            transcriptPreviewJSON: toolPreviewJSON(
                tool: "Bash",
                command: "pg_restore --verbose backups/latest.dump"
            )
        ),
        activity: seededActivity([(2.0, .toolResult)]),
        transcript: ["The session was working when this viewer lost updates."]
    )
    .preferredColorScheme(.dark)
    .emberChrome()
}

#Preview("Work claim survives a dropped viewer · Dark") {

    PreviewConnectionDrop(
        detail: .mock(
            provider: "claude",
            executing: true,
            placeholder: "Follow up after this turn",
            stateFactsJSON: factsJSON(
                activity: "executing",
                tool: "Bash",
                observedAt: isoDate(secondsAgo: 5),
                // Still valid (-120 = 120s in the future). The viewer's socket
                // says only that updates are not arriving, so the claim stands
                // and the drop shows up on the connection line instead.
                validUntil: isoDate(secondsAgo: -120),
                primaryKey: "executing",
                primaryLabel: "Using Bash",
                primaryTone: "running",
                access: ("live_control", "Live control", "success")
            )
        ),
        activity: seededActivity([(2.0, .toolResult)]),
        transcript: ["The viewer dropped while the restore was still running."]
    )
    .preferredColorScheme(.dark)
    .emberChrome()
}

#Preview("Idle · disconnected after connection · Dark") {
    PreviewConnectionDrop(
        detail: .mock(
            provider: "codex",
            executing: false,
            stateFactsJSON: factsJSON(
                activity: "quiescent",
                observedAt: isoDate(secondsAgo: 24),
                primaryKey: "idle",
                primaryLabel: "Idle",
                primaryTone: "idle",
                access: ("live_control", "Live control", "success")
            )
        ),
        activity: ActivityPulseStore(),
        transcript: ["Restore complete: 9.4 GB, 0 errors. Checksums match the manifest."]
    )
    .preferredColorScheme(.dark)
    .emberChrome()
}

#Preview("Connecting startup · checking · Dark") {
    SessionScreenPreview(
        detail: .mock(
            provider: "claude",
            executing: true,
            placeholder: "Follow up after this turn",
            stateFactsJSON: factsJSON(
                activity: "executing",
                tool: "Bash",
                observedAt: isoDate(secondsAgo: 1),
                validUntil: isoDate(secondsAgo: -60),
                primaryKey: "executing",
                primaryLabel: "Using Bash",
                primaryTone: "running"
            )
        ),
        activity: seededActivity([(1.2, .toolStart)]),
        transcript: ["The provider is starting; waiting for the first live update."],
        connection: .connecting
    )
    .preferredColorScheme(.dark)
    .emberChrome()
}

#Preview("Approval · disconnected after connection · Dark") {
    PreviewConnectionDrop(
        detail: .mock(
            provider: "claude",
            executing: false,
            stateFactsJSON: factsJSON(
                activity: "blocked",
                tool: "Bash",
                observedAt: isoDate(secondsAgo: 8),
                primaryKey: "needs_approval",
                primaryLabel: "Needs approval",
                primaryTone: "blocked",
                access: ("live_control", "Live control", "success"),
                pendingInteractionKind: "approval"
            ),
            pauseRequestJSON: approvalPreviewJSON()
        ),
        activity: seededActivity([(1.5, .toolStart)]),
        transcript: ["The provider is waiting for approval before continuing."]
    )
    .preferredColorScheme(.dark)
    .emberChrome()
}

#Preview("Idle · Dark") {
    SessionScreenPreview(
        detail: .mock(
            provider: "codex",
            executing: false,
            stateFactsJSON: factsJSON(
                activity: "quiescent",
                observedAt: isoDate(secondsAgo: 240),
                primaryKey: "idle",
                primaryLabel: "Idle",
                primaryTone: "idle",
                access: ("live_control", "Live control", "success")
            )
        ),
        activity: ActivityPulseStore(),
        transcript: ["Restore complete: 9.4 GB, 0 errors. Checksums match the manifest."]
    )
    .preferredColorScheme(.dark)
    .emberChrome()
}

#Preview("Control offline · chip · Dark") {
    SessionScreenPreview(
        detail: .mock(
            provider: "codex",
            executing: false,
            stateFactsJSON: factsJSON(
                runLifecycle: "running",
                activity: "unknown",
                observedAt: isoDate(secondsAgo: 600),
                controlConnection: "disconnected",
                sendInput: "unavailable",
                primaryKey: "activity_unknown",
                primaryLabel: "Activity unknown",
                primaryTone: "quiet",
                access: ("control_offline", "Control offline", "warning")
            )
        ),
        activity: ActivityPulseStore(),
        transcript: ["Restore complete: 9.4 GB, 0 errors. Checksums match the manifest."]
    )
    .preferredColorScheme(.dark)
    .emberChrome()
}

#Preview("Ended Helm · Resume command") {
    ResumeCommandSheet(
        intent: SessionResumeIntent(
            sessionId: "019fc50b-1111-4111-8111-111111111111",
            provider: "codex",
            machineId: "cinder",
            machineLabel: "cinder",
            cwd: "/Users/example/code",
            available: true,
            reason: nil,
            argv: ["longhouse", "codex", "--cwd", "/Users/example/code", "--resume-session", "019fc50b-1111-4111-8111-111111111111"],
            command: "longhouse codex --cwd /Users/example/code --resume-session 019fc50b-1111-4111-8111-111111111111",
            handoff: "terminal_command"
        ),
        unexpectedStop: false
    )
}

#Preview("Crashed Helm · Resume command") {
    ResumeCommandSheet(
        intent: SessionResumeIntent(
            sessionId: "019fc50b-1111-4111-8111-111111111111",
            provider: "codex",
            machineId: "cinder",
            machineLabel: "cinder",
            cwd: "/Users/example/code",
            available: true,
            reason: nil,
            argv: ["longhouse", "codex", "--cwd", "/Users/example/code", "--resume-session", "019fc50b-1111-4111-8111-111111111111"],
            command: "longhouse codex --cwd /Users/example/code --resume-session 019fc50b-1111-4111-8111-111111111111",
            handoff: "terminal_command"
        ),
        unexpectedStop: true
    )
}

// MARK: - Transcript load-state previews (one shared overlay component)

#Preview("Transcript · hard error · Dark") {
    ZStack {
        Ember.page.ignoresSafeArea()
        TranscriptStateOverlay(
            state: .hardError("Couldn't load session: The Internet connection appears to be offline."),
            onRetry: {}
        )
    }
    .preferredColorScheme(.dark)
    .emberChrome()
}

#Preview("Transcript · refresh banner · Dark") {
    ZStack {
        Ember.page.ignoresSafeArea()
        TranscriptStateOverlay(
            state: .contentWithRefreshError("Live update temporarily unavailable. Showing saved messages."),
            onRetry: {}
        )
    }
    .preferredColorScheme(.dark)
    .emberChrome()
}

#Preview("Transcript · empty refresh error · Dark") {
    ZStack {
        Ember.page.ignoresSafeArea()
        TranscriptStateOverlay(
            state: .emptyWithRefreshError("Live update temporarily unavailable. Retry to check again."),
            onRetry: {}
        )
    }
    .preferredColorScheme(.dark)
    .emberChrome()
}

#Preview("Transcript · syncing refresh error · Dark") {
    ZStack {
        Ember.page.ignoresSafeArea()
        TranscriptStateOverlay(
            state: .syncingWithRefreshError("Archive sync is delayed. Retry to check again."),
            onRetry: {}
        )
    }
    .preferredColorScheme(.dark)
    .emberChrome()
}

#Preview("Transcript · loading · Dark") {
    ZStack {
        Ember.page.ignoresSafeArea()
        TranscriptStateOverlay(state: .loading, onRetry: {})
    }
    .preferredColorScheme(.dark)
    .emberChrome()
}

#Preview("Session · first paint loading shell · Dark") {
    NavigationStack {
        ZStack {
            Ember.page.ignoresSafeArea()
            TranscriptStateOverlay(state: .loading, onRetry: {})
        }
        .safeAreaInset(edge: .bottom, spacing: 0) {
            SessionLoadingDock()
                .padding(.horizontal, 12)
                .padding(.bottom, 10)
        }
        .navigationTitle("")
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            ToolbarItem(placement: .principal) {
                SessionNavigationHeader(
                    title: "Meeting prep research",
                    subtitle: "Cursor · zeta · cinder"
                )
            }
            ToolbarItem(placement: .topBarTrailing) {
                Image(systemName: "ellipsis")
                    .foregroundStyle(.secondary)
            }
        }
    }
    .preferredColorScheme(.dark)
    .emberChrome()
}

#Preview("Transcript · restoring · Dark") {
    ZStack {
        Ember.page.ignoresSafeArea()
        TranscriptStateOverlay(state: .restoring, onRetry: {})
    }
    .preferredColorScheme(.dark)
    .emberChrome()
}

// MARK: - Provider facts chrome

/// The session screen's top inset, in the same shell the real screen uses:
/// a navigation bar above, a scrolling transcript below. A bare view over a
/// transparent canvas renders the bar material and secondary text as nothing.
private struct ProviderChromePreview: View {
    let recap: SessionRecap?
    let usage: SessionUsageLatest?

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: 14) {
                    Text("Rebuilt the DRIVE page as a console instrument and pushed v35.").font(.body)
                    Text("Next: check it in the truck, then pick up a1ac834 for v40.").font(.body)
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(20)
            }
            .safeAreaInset(edge: .top, spacing: 0) {
                if let recap {
                    VStack(spacing: 0) {
                        SessionRecapBanner(recap: recap, usage: usage)
                        Divider()
                    }
                } else if let usage {
                    VStack(spacing: 0) {
                        SessionUsageChip(usage: usage)
                            .frame(maxWidth: .infinity, alignment: .trailing)
                            .padding(.horizontal, 16)
                            .padding(.vertical, 4)
                            .background(.bar)
                        Divider()
                    }
                }
            }
            .navigationTitle("G55 DRIVE page")
            .navigationBarTitleDisplayMode(.inline)
            .modifier(PreviewSubtitle(subtitle: "Claude · g55 · cinder"))
        }
    }
}

#Preview("Recap banner + usage chip · Dark") {
    ProviderChromePreview(
        recap: SessionRecap(
            text: "Rebuilt the G55 tablet DRIVE page as a center-console instrument showing what the factory cluster can't. v35 is installed and pushed. Next: check it in the truck.",
            at: "2026-09-02T23:10:05.294000+00:00"
        ),
        usage: SessionUsageLatest(label: "opus 5 · high · 501k ctx")
    )
    .preferredColorScheme(.dark)
    .emberChrome()
}

#Preview("Usage chip alone · Light") {
    ProviderChromePreview(
        recap: nil,
        usage: SessionUsageLatest(label: "gpt 5.6 sol · xhigh · 25k/258k ctx")
    )
    .preferredColorScheme(.light)
    .emberChrome()
}

private func previewDetail(
    with delegation: SessionDelegationFacts,
    activity: String = "executing",
    tool: String? = "Read"
) -> SessionDetail {
    let detail = SessionDetail.mock(
        provider: "claude",
        executing: activity == "executing",
        stateFactsJSON: factsJSON(
            activity: activity,
            tool: tool,
            observedAt: isoDate(secondsAgo: 4),
            primaryKey: activity == "executing" ? "executing" : "idle",
            primaryLabel: activity == "executing" ? "Working" : "Idle",
            primaryTone: activity == "executing" ? "working" : "idle",
            access: ("live_control", "Live control", "success")
        )
    )
    var copy = detail
    copy.stateFacts.delegation = delegation
    return copy
}

private func previewTask(
    id: String,
    kind: String,
    status: String,
    description: String?,
    sessionId: String? = nil,
    startedSecondsAgo: TimeInterval? = nil,
    firstObservedSecondsAgo: TimeInterval? = nil,
    lastActivitySecondsAgo: TimeInterval? = nil
) -> SessionDelegationTask {
    SessionDelegationTask(
        id: id,
        kind: kind,
        status: status,
        description: description,
        firstObservedAt: firstObservedSecondsAgo.map(isoDate),
        startedAt: startedSecondsAgo.map(isoDate),
        lastActivityAt: lastActivitySecondsAgo.map(isoDate),
        sessionId: sessionId
    )
}

#Preview("Background work · zero · Light") {
    SessionScreenPreview(
        detail: previewDetail(
            with: SessionDelegationFacts(
                state: "none",
                count: 0,
                kinds: [:],
                source: "claude_hook",
                observedAt: isoDate(secondsAgo: 3),
                validUntil: isoDate(secondsAgo: -30),
                items: []
            ),
            activity: "quiescent",
            tool: nil
        ),
        activity: ActivityPulseStore(),
        transcript: ["The parent turn is still the primary session activity."]
    )
    .preferredColorScheme(.light)
    .emberChrome()
}

#Preview("Background work · mixed named tasks · Dark") {
    let tasks = [
        previewTask(
            id: "agent-1",
            kind: "subagent",
            status: "running",
            description: "Research the migration notes and compare the provider's latest API behavior.",
            sessionId: "019fc50b-1111-4111-8111-111111111111",
            startedSecondsAgo: 142,
            lastActivitySecondsAgo: 6
        ),
        previewTask(
            id: "shell-1",
            kind: "shell",
            status: "queued",
            description: "Collect fixture metadata",
            firstObservedSecondsAgo: 90,
            lastActivitySecondsAgo: 42
        ),
        previewTask(
            id: "monitor-1",
            kind: "monitor",
            status: "watching",
            description: "Watch the integration environment for a fresh deployment",
            firstObservedSecondsAgo: 66,
            lastActivitySecondsAgo: 2
        ),
    ]
    let facts = SessionDelegationFacts(
        state: "pending",
        count: tasks.count,
        kinds: ["subagent": 1, "shell": 1, "monitor": 1],
        source: "claude_hook",
        observedAt: isoDate(secondsAgo: 2),
        validUntil: isoDate(secondsAgo: -90),
        items: tasks
    )
    SessionScreenPreview(
        detail: previewDetail(with: facts),
        activity: claudeSparse(),
        transcript: ["The parent remains in control while named background work runs."]
    )
    .preferredColorScheme(.dark)
    .dynamicTypeSize(.accessibility2)
    .emberChrome()
}

#Preview("Background work · unknown after expiry") {
    let facts = SessionDelegationFacts(
        state: "pending",
        count: 2,
        kinds: ["subagent": 2],
        source: "claude_hook",
        observedAt: isoDate(secondsAgo: 300),
        validUntil: isoDate(secondsAgo: 30),
        items: [
            previewTask(id: "expired-agent", kind: "subagent", status: "running", description: "Expired evidence")
        ]
    )
    SessionDelegationTaskSheet(facts: facts, asOf: Date(), onOpenSubagent: { _ in })
        .preferredColorScheme(.light)
        .emberChrome()
}

#Preview("Updates paused · Dark") {
    updatesPausedSessionPreview()
        .preferredColorScheme(.dark)
        .emberChrome()
}

#Preview("Updates paused · Light") {
    updatesPausedSessionPreview()
        .preferredColorScheme(.light)
        .emberChrome()
}

@MainActor
private func updatesPausedSessionPreview() -> SessionScreenPreview {
    let now = Date()
    var hostUpdateState = HostUpdateState()
    hostUpdateState.apply(
        HostLifecycle(
            state: .updating,
            runtimeEpoch: "preview-runtime",
            attemptId: "preview-attempt",
            phase: "drain",
            expectedBackBy: nil,
            deadline: nil,
            cutoff: nil
        ),
        now: now.addingTimeInterval(-3)
    )
    return SessionScreenPreview(
        detail: .mock(
            provider: "codex",
            canSteer: true,
            canFollowUp: true,
            executing: true,
            stateFactsJSON: factsJSON(
                activity: "executing",
                tool: "shell",
                observedAt: isoDate(secondsAgo: 3),
                validUntil: isoDate(secondsAgo: -90),
                primaryKey: "executing",
                primaryLabel: "Using shell",
                primaryTone: "running"
            )
        ),
        activity: codexBurst(),
        draft: "The message stays queued",
        hostUpdateState: hostUpdateState,
        hostUpdateNow: now
    )
}

@MainActor
private func claudeFidelityPreviewDetail() -> SessionDetail {
    var detail = SessionDetail.mock(
        provider: "claude",
        project: "control-plane",
        homeLabel: "cinder",
        canSteer: true,
        canFollowUp: true,
        executing: true,
        placeholder: "Steer this turn",
        stateFactsJSON: factsJSON(
            activity: "thinking",
            tool: "Bash",
            observedAt: isoDate(secondsAgo: 6),
            validUntil: isoDate(secondsAgo: -90),
            primaryKey: "thinking",
            primaryLabel: "Thinking",
            primaryTone: "thinking",
            access: ("live_control", "Live control", "success")
        )
    )
    detail.recap = SessionRecap(
        text: "Subagents are auditing parity matrices while two background shells and four monitors watch CI.",
        at: isoDate(secondsAgo: 12)
    )
    detail.usageLatest = SessionUsageLatest(
        label: "Opus 5.5 · 126k ctx",
        model: "claude-opus-5-5",
        effort: "high",
        contextTokens: 126_000,
        contextWindow: 1_000_000,
        contextWindowSource: "derived",
        outputTokens: 27,
        thinkingTokens: 320,
        usedPercent: 12.6,
        costUsd: 53.89,
        cumulativeDurationMs: 28_860_000,
        rateLimits: [SessionRateLimit(kind: "5h", percentUsed: 84, resetsAt: isoDate(secondsAgo: -3600))],
        at: isoDate(secondsAgo: 4)
    )
    detail.permissionMode = "bypassPermissions"
    detail.worktree = SessionWorktree(
        name: "claude-fidelity",
        branch: "feat/claude-fidelity",
        path: "/Users/davidrose/git/_wt/longhouse-claude-fidelity",
        originalCwd: "/Users/davidrose/git/zerg/longhouse",
        originalBranch: "main"
    )
    detail.sessionCrons = [
        SessionCron(id: "cron-qa", schedule: "*/5 * * * *", recurring: true, prompt: "Poll QA")
    ]
    detail.pendingBackgroundAgentCount = 2
    detail.stateFacts.delegation = SessionDelegationFacts(
        state: "pending",
        count: 4,
        kinds: ["subagent": 2, "shell": 1, "monitor": 1],
        source: "claude_hook",
        observedAt: isoDate(secondsAgo: 3),
        validUntil: isoDate(secondsAgo: -90),
        items: [
            SessionDelegationTask(
                id: "sub-1",
                kind: "subagent",
                status: "running",
                description: "Waiting on Claude terminal-truth output",
                firstObservedAt: isoDate(secondsAgo: 120),
                startedAt: isoDate(secondsAgo: 120),
                lastActivityAt: isoDate(secondsAgo: 4),
                sessionId: "019fc50b-2222-4222-8222-222222222221",
                userMessages: 1,
                assistantMessages: 3,
                toolCalls: 9,
                registeredAt: isoDate(secondsAgo: 120),
                nativeProgress: SessionDelegationProgress(
                    observedAt: isoDate(secondsAgo: 4),
                    status: "running",
                    currentTool: "Bash",
                    lastIntent: "Verify live hook output",
                    toolCount: 11,
                    requests: 5,
                    tokens: 194_200,
                    contextTokens: 84_000,
                    contextWindow: 1_000_000,
                    durationMs: 3_203_000
                ),
                agentType: "general-purpose",
                model: "claude-opus-5-5",
                isFork: true,
                parentAgentId: nil,
                spawnDepth: 1
            ),
            SessionDelegationTask(
                id: "sub-2",
                kind: "subagent",
                status: "waiting",
                description: "Checking release v0.1.80 tag",
                firstObservedAt: isoDate(secondsAgo: 90),
                startedAt: isoDate(secondsAgo: 90),
                lastActivityAt: isoDate(secondsAgo: 12),
                sessionId: "019fc50b-2222-4222-8222-222222222222",
                userMessages: 1,
                assistantMessages: 2,
                toolCalls: 4,
                registeredAt: isoDate(secondsAgo: 90),
                nativeProgress: SessionDelegationProgress(
                    observedAt: isoDate(secondsAgo: 12),
                    status: "waiting",
                    currentTool: "Read",
                    lastIntent: "Waiting on sub-step",
                    toolCount: 4,
                    requests: 2,
                    tokens: 116_500,
                    contextTokens: 42_000,
                    contextWindow: 1_000_000,
                    durationMs: 1_688_000
                ),
                agentType: "Explore",
                model: "claude-sonnet-4-6",
                isFork: false,
                parentAgentId: "sub-1",
                spawnDepth: 2
            ),
            SessionDelegationTask(
                id: "shell-1",
                kind: "shell",
                status: "running",
                description: "Cargo test workspace",
                firstObservedAt: isoDate(secondsAgo: 70),
                startedAt: isoDate(secondsAgo: 70),
                lastActivityAt: isoDate(secondsAgo: 8),
                sessionId: nil
            ),
            SessionDelegationTask(
                id: "monitor-1",
                kind: "monitor",
                status: "watching",
                description: "Watch hosted-live-qa.yml run",
                firstObservedAt: isoDate(secondsAgo: 60),
                startedAt: isoDate(secondsAgo: 60),
                lastActivityAt: isoDate(secondsAgo: 5),
                sessionId: nil
            ),
        ]
    )
    return detail
}

#Preview("Claude Fidelity · Dark") {
    SessionScreenPreview(
        detail: claudeFidelityPreviewDetail(),
        activity: claudeSparse(),
        transcript: [
            "Spawning background subagent workers while keeping the main loop responsive.",
            "Main loop stays ready; subagents stream progress in the runtime dock."
        ]
    )
    .preferredColorScheme(.dark)
    .emberChrome()
}

#Preview("Claude Fidelity · Light") {
    SessionScreenPreview(
        detail: claudeFidelityPreviewDetail(),
        activity: claudeSparse(),
        transcript: [
            "Spawning background subagent workers while keeping the main loop responsive.",
            "Main loop stays ready; subagents stream progress in the runtime dock."
        ]
    )
    .preferredColorScheme(.light)
    .emberChrome()
}

#Preview("Claude Fidelity Sheet · Dark") {
    let detail = claudeFidelityPreviewDetail()
    SessionDelegationTaskSheet(
        facts: detail.stateFacts.delegation,
        pendingBackgroundAgentCount: detail.pendingBackgroundAgentCount,
        asOf: Date(),
        onOpenSubagent: { _ in }
    )
    .preferredColorScheme(.dark)
    .emberChrome()
}
#endif

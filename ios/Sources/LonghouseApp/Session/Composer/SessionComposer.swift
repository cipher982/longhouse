import SwiftUI

/// The capability-derived decisions used by both the live composer and its
/// preview. Keeping these decisions next to the controls prevents previews
/// from quietly growing a second send/follow-up policy.
enum SessionComposerControlState {
    /// How long a first Stop tap stays armed before it quietly disarms.
    static let stopConfirmWindow: TimeInterval = 3

    static func isVisible(for detail: SessionDetail) -> Bool {
        detail.activePauseRequest != nil || detail.canSendLive || detail.canDraftBeforeSendReady
    }

    /// What the send button sends: always `auto`. The server decides when the
    /// message arrives whether a running turn takes it as a steer or it starts
    /// one. This device's view of the turn can be stale (a weak signal is
    /// enough), so it never picks the semantic; following up after the turn is
    /// only the explicit secondary action (long-press, Tab).
    static let primaryIntent = SessionInputIntent.auto.rawValue

    /// The secondary action: wait for the running turn to end, then start the
    /// next one.
    static let followUpIntent = SessionInputIntent.followUp.rawValue

    /// What the send button is expected to do, for its icon and label only.
    /// It reads as a follow-up only while a turn runs on a provider that cannot
    /// steer: there the server holds an `auto` send until the turn ends, so the
    /// primary action has no other honest meaning.
    static func primaryActionHint(for detail: SessionDetail, asOf now: Date = Date()) -> String {
        guard detail.isSessionExecuting, detail.stateFacts.activityEvidenceIsLive(asOf: now) else { return "auto" }
        if detail.canSteerActiveTurn { return "steer" }
        if detail.canFollowUp { return followUpIntent }
        return "auto"
    }

    static func showsSecondaryFollowUpAction(for detail: SessionDetail, asOf now: Date = Date()) -> Bool {
        detail.isSessionExecuting && detail.stateFacts.activityEvidenceIsLive(asOf: now)
            && detail.canSteerActiveTurn && detail.canFollowUp
    }

    static func sendIcon(for detail: SessionDetail, asOf now: Date = Date()) -> String {
        primaryActionHint(for: detail, asOf: now) == followUpIntent ? "clock.arrow.circlepath" : "arrow.up"
    }

    static func sendAccessibilityLabel(for detail: SessionDetail, asOf now: Date = Date()) -> String {
        guard detail.canSendLive else { return detail.controlHealthMessage ?? "Send unavailable" }
        switch primaryActionHint(for: detail, asOf: now) {
        case "steer": return "Send to this turn"
        case followUpIntent: return "Follow up"
        default: return "Send"
        }
    }

    static func stopActionLabel(for detail: SessionDetail) -> String? {
        guard detail.stateFacts.mode == "console",
              detail.stateFacts.interrupt.isAvailable else { return nil }
        if detail.stateFacts.runLifecycle == "ended",
           detail.stateFacts.delegation?.state == "pending",
           (detail.stateFacts.delegation?.count ?? 0) > 0 {
            return "Stop background work"
        }
        return "Stop"
    }

    /// The send slot becomes Stop while a stop is available and there is
    /// nothing to send. An armed Stop keeps the slot even with a draft, so a
    /// Stop armed from the + menu has a visible second tap.
    static func sendSlotShowsStop(stopAvailable: Bool, hasContent: Bool, armed: Bool) -> Bool {
        stopAvailable && (!hasContent || armed)
    }

    /// One status line above the input, most urgent first. A pending
    /// turn-ended decision is its own row and is not part of this choice.
    enum StatusNotice: Equatable {
        case stopError
        case failed(count: Int)
        case queued(total: Int, elsewhere: Int)
    }

    static func statusNotice(
        stopError: String?,
        failedCount: Int,
        queuedCount: Int,
        queuedElsewhereCount: Int
    ) -> StatusNotice? {
        if stopError != nil { return .stopError }
        if failedCount > 0 { return .failed(count: failedCount) }
        if queuedCount > 0 { return .queued(total: queuedCount, elsewhere: queuedElsewhereCount) }
        return nil
    }

    /// The queue is shared by every sender into a session. The phone shows a
    /// bubble only for what it sent, so a message another sender parked is named
    /// rather than counted silently ("two queued" beside one bubble read as a bug).
    static func queuedIndicatorText(total: Int, elsewhere: Int) -> String {
        let base = total == 1 ? "1 message" : "\(total) messages"
        let origin: String
        if elsewhere <= 0 {
            origin = ""
        } else if elsewhere >= total {
            origin = " (from another sender)"
        } else {
            origin = " (\(elsewhere) from another sender)"
        }
        return "\(base)\(origin) \(total == 1 ? "waits" : "wait") for this turn to end."
    }

    static func placeholder(for detail: SessionDetail, asOf now: Date) -> String {
        // The next message opens Console even if the last terminal activity expired.
        if detail.canSendLive && detail.sendsViaConsole && detail.stateFacts.mode != "console" {
            return detail.composerPlaceholder
        }
        return detail.stateFacts.activityEvidenceIsLive(asOf: now) ? detail.composerPlaceholder : "Message"
    }
}

/// What the composer hands its action menu. The menu owns the attachment
/// and Stop entry points, but the composer owns the gates behind them.
struct SessionComposerMenuContext {
    let stopLabel: String?
    /// Arms the two-step Stop in the send slot; it never stops on its own.
    let armStop: () -> Void
}

/// The attachment/secondary-action control at the leading edge of the
/// composer. The live view supplies the photo-picker action; previews supply
/// an inert closure, but use this same control and capability gate.
struct SessionComposerActionMenu: View {
    let detail: SessionDetail
    let attachmentSlotsLeft: Int
    let isProcessing: Bool
    let isSending: Bool
    let onAttach: () -> Void
    var stopLabel: String? = nil
    var onArmStop: (() -> Void)? = nil

    var body: some View {
        // Picking an image only prepares it on this device; whether it can be
        // sent right now is the send button's concern, not the picker's.
        let canAttachImages = detail.attachImagesEnabled
            && attachmentSlotsLeft > 0
            && !isProcessing
            && !isSending

        // A menu with no items opens nothing, which reads as a dead button.
        // When images cannot be attached, keep the item and say why.
        let unavailableReason: String? = {
            if !detail.attachImagesEnabled {
                return detail.canSendLive ? "Not available for this session" : "Waiting for live control"
            }
            if attachmentSlotsLeft <= 0 { return "Attachment limit reached" }
            return nil
        }()

        return Menu {
            Button(action: onAttach) {
                Text("Attach images")
                if let unavailableReason { Text(unavailableReason) }
                Image(systemName: "paperclip")
            }
            .disabled(!canAttachImages)
            .accessibilityIdentifier(canAttachImages ? "session-chat-attach" : "session-chat-attach-unavailable")

            if let stopLabel, let onArmStop {
                Button(role: .destructive, action: onArmStop) {
                    Label(stopLabel, systemImage: "stop.fill")
                }
                .accessibilityIdentifier("session-chat-stop-menu")
            }
        } label: {
            Group {
                if isProcessing {
                    ProgressView().controlSize(.small)
                } else {
                    Image(systemName: "plus")
                        .font(.subheadline.weight(.semibold))
                        .foregroundStyle(.secondary)
                }
            }
            .toolbarTarget()
        }
        .tint(Ember.textSecondary)
        // Not disabled while sending: Stop lives here too, and attach already
        // has its own !isSending gate.
        .accessibilityLabel("Message actions")
        .accessibilityIdentifier("session-chat-compose-actions")
    }
}

/// The text on top and one toolbar under it: +, the session's status, what the
/// message runs on, and Send or Stop. Rows above the text appear only while they
/// have something to say.
///
/// Production composer controls with injectable actions for previews. The
/// pause card, draft/follow-up affordance, attachment tray, and send row all share
/// the same visibility and capability decisions in every surface.
struct SessionComposer<ActionMenu: View, AttachmentTray: View>: View {
    let detail: SessionDetail
    /// The session's status, from the dock around this composer.
    let status: AnyView
    /// The model's name for the toolbar; nil hides it. Shown only where a send can
    /// carry a model (Console sessions and a relocated continuation).
    let modelChip: ModelChipDisplay?
    let onModelTap: () -> Void
    /// "Model unavailable" when the provider said the session's model was the
    /// problem; the composer then offers another model.
    let failedRunLabel: String?
    let onTryAnotherModel: () -> Void
    @Binding var text: String
    @Binding var focused: Bool
    /// Images pasted into the text box; nil when this session takes none.
    let onPasteImages: (([Data]) -> Void)?
    @Environment(\.dynamicTypeSize) private var typeSize
    @Environment(\.scenePhase) private var scenePhase
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var evidenceNow = Date()
    /// Set by the first Stop tap; nil whenever Stop is not armed.
    @State private var stopArmedAt: Date?
    /// The provider run the arm was made against. A confirm for a different
    /// run must not interrupt it, even inside the window.
    @State private var stopArmedRunId: String?
    @State private var stopRingProgress: Double = 1
    @State private var stopArmTick = 0
    @State private var stopConfirmTick = 0
    @AppStorage("longhouse.skipHeadlessApprovalConfirm") private var skipHeadlessApprovalConfirm = false
    @State private var pendingApprovalConfirm = false
    @State private var pendingApprovalIntent: String? = nil
    @State private var rememberSkipApproval = false
    @State private var approvalConfirmedSessionId: String? = nil
    @State private var pendingMachineSwitchTargetId: String? = nil
    let failedInputCount: Int
    let queuedInputCount: Int
    let queuedElsewhereCount: Int
    let isSending: Bool
    let isStopping: Bool
    let stopErrorMessage: String?
    let attachmentIsEmpty: Bool
    let attachmentIsProcessing: Bool
    let isLoadingPickerItems: Bool
    let turnEndedDraft: String?
    let onFollowUpInstead: () async -> Void
    let onDismissTurnEnded: () -> Void
    let pauseIsResponding: Bool
    let pauseErrorMessage: String?
    let onPauseRespond: (
        _ decision: String,
        _ answers: [String: [String]]?,
        _ content: String?,
        _ message: String?
    ) async -> Bool
    let onSend: (_ intent: String?) async -> Void
    let onStop: () async -> Void
    let continuationTargets: [SessionContinuationTarget]
    let selectedContinuationTarget: SessionContinuationTarget?
    let selectedContinuationTargetId: String?
    let selectedContinuationMachineName: String
    let relocatedTargetUnavailableReason: String?
    let selectedContinuationCwd: String
    let continuationErrorMessage: String?
    let onSelectContinuationTarget: ((SessionContinuationTarget) -> Void)?
    let onSelectContinuationCwd: ((String) -> Void)?
    let onResetContinuationTarget: (() -> Void)?
    let handoffOtherProviders: [String]
    let onSelectOtherProvider: ((String) -> Void)?
    let actionMenu: (_ context: SessionComposerMenuContext) -> ActionMenu
    let attachmentTray: AttachmentTray

    init(
        detail: SessionDetail,
        status: AnyView,
        text: Binding<String>,
        focused: Binding<Bool>,
        onPasteImages: (([Data]) -> Void)? = nil,
        modelChip: ModelChipDisplay? = nil,
        onModelTap: @escaping () -> Void = {},
        failedRunLabel: String? = nil,
        onTryAnotherModel: @escaping () -> Void = {},
        failedInputCount: Int = 0,
        queuedInputCount: Int = 0,
        queuedElsewhereCount: Int = 0,
        isSending: Bool = false,
        isStopping: Bool = false,
        stopErrorMessage: String? = nil,
        attachmentIsEmpty: Bool = true,
        attachmentIsProcessing: Bool = false,
        isLoadingPickerItems: Bool = false,
        turnEndedDraft: String? = nil,
        onFollowUpInstead: @escaping () async -> Void,
        onDismissTurnEnded: @escaping () -> Void,
        pauseIsResponding: Bool = false,
        pauseErrorMessage: String? = nil,
        onPauseRespond: @escaping (
            _ decision: String,
            _ answers: [String: [String]]?,
            _ content: String?,
            _ message: String?
        ) async -> Bool,
        onSend: @escaping (_ intent: String?) async -> Void,
        onStop: @escaping () async -> Void = {},
        continuationTargets: [SessionContinuationTarget] = [],
        selectedContinuationTarget: SessionContinuationTarget? = nil,
        selectedContinuationTargetId: String? = nil,
        selectedContinuationMachineName: String = "",
        relocatedTargetUnavailableReason: String? = nil,
        selectedContinuationCwd: String = "",
        continuationErrorMessage: String? = nil,
        onSelectContinuationTarget: ((SessionContinuationTarget) -> Void)? = nil,
        onSelectContinuationCwd: ((String) -> Void)? = nil,
        onResetContinuationTarget: (() -> Void)? = nil,
        handoffOtherProviders: [String] = [],
        onSelectOtherProvider: ((String) -> Void)? = nil,
        @ViewBuilder actionMenu: @escaping (_ context: SessionComposerMenuContext) -> ActionMenu,
        @ViewBuilder attachmentTray: () -> AttachmentTray
    ) {
        self.detail = detail
        self.status = status
        self.modelChip = modelChip
        self.onModelTap = onModelTap
        self.failedRunLabel = failedRunLabel
        self.onTryAnotherModel = onTryAnotherModel
        _text = text
        _focused = focused
        self.onPasteImages = onPasteImages
        self.failedInputCount = failedInputCount
        self.queuedInputCount = queuedInputCount
        self.queuedElsewhereCount = queuedElsewhereCount
        self.isStopping = isStopping
        self.stopErrorMessage = stopErrorMessage
        self.isSending = isSending
        self.attachmentIsEmpty = attachmentIsEmpty
        self.attachmentIsProcessing = attachmentIsProcessing
        self.isLoadingPickerItems = isLoadingPickerItems
        self.turnEndedDraft = turnEndedDraft
        self.onFollowUpInstead = onFollowUpInstead
        self.onDismissTurnEnded = onDismissTurnEnded
        self.pauseIsResponding = pauseIsResponding
        self.pauseErrorMessage = pauseErrorMessage
        self.onPauseRespond = onPauseRespond
        self.onSend = onSend
        self.onStop = onStop
        self.continuationTargets = continuationTargets
        self.selectedContinuationTarget = selectedContinuationTarget
        self.selectedContinuationTargetId = selectedContinuationTargetId
        self.selectedContinuationMachineName = selectedContinuationMachineName
        self.relocatedTargetUnavailableReason = relocatedTargetUnavailableReason
        self.selectedContinuationCwd = selectedContinuationCwd
        self.continuationErrorMessage = continuationErrorMessage
        self.onSelectContinuationTarget = onSelectContinuationTarget
        self.onSelectContinuationCwd = onSelectContinuationCwd
        self.onResetContinuationTarget = onResetContinuationTarget
        self.handoffOtherProviders = handoffOtherProviders
        self.onSelectOtherProvider = onSelectOtherProvider
        self.actionMenu = actionMenu
        self.attachmentTray = attachmentTray()
    }

    var body: some View {
        let stopLabel = SessionComposerControlState.stopActionLabel(for: detail)
        let hasText = !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        let hasContent = isRelocated ? hasText : (hasText || !attachmentIsEmpty)
        let inputRowVisible = isRelocated || detail.activePauseRequest == nil || focused || !text.isEmpty || !attachmentIsEmpty
        let notice = SessionComposerControlState.statusNotice(
            stopError: stopErrorMessage,
            failedCount: failedInputCount,
            queuedCount: queuedInputCount,
            queuedElsewhereCount: queuedElsewhereCount
        )
        VStack(alignment: .leading, spacing: 6) {
            if let notice { noticeText(notice) }

            if let turnEndedDraft {
                turnEndedRow(turnEndedDraft)
            }

            if let pauseRequest = detail.activePauseRequest {
                SessionPauseRequestCard(
                    pauseRequest: pauseRequest,
                    isResponding: pauseIsResponding,
                    errorMessage: pauseErrorMessage,
                    onRespond: onPauseRespond
                )
            } else if detail.shouldShowAttentionFallback {
                SessionAttentionFallbackCard(detail: detail)
            }

            if detail.attachImagesEnabled && (detail.activePauseRequest == nil || !attachmentIsEmpty) {
                attachmentTray
            }

            let visibleModelChip = (detail.sendsViaConsole || isRelocated) ? modelChip : nil
            if inputRowVisible, visibleModelChip != nil, let failedRunLabel {
                failedRunRow(failedRunLabel)
            }

            if isRelocated { relocationRow }

            if inputRowVisible {
                if let unavailable = relocatedTargetUnavailableReason {
                    Text("\(unavailable). Pick another machine or Reset.")
                        .font(.caption)
                        .foregroundStyle(Ember.ember)
                }
                if isRelocated && !attachmentIsEmpty {
                    Text("Images don't carry over when switching machines.")
                        .font(.caption)
                        .foregroundStyle(Ember.gold)
                }
                if let continuationErrorMessage {
                    Text(continuationErrorMessage)
                        .font(.caption)
                        .foregroundStyle(Ember.ember)
                }
                if pendingApprovalConfirm {
                    headlessApprovalConfirmCard
                }
                draftEditor
                if let slashHint = SlashCommandSupport.evaluateComposerHint(
                    provider: detail.provider,
                    mode: detail.stateFacts.mode,
                    text: text,
                    hasAttachments: !attachmentIsEmpty
                ) {
                    HStack(alignment: .firstTextBaseline, spacing: 5) {
                        Text(slashHint.refused ? "✕" : "↳")
                            .font(.caption2.monospaced())
                        Text(slashHint.message)
                            .font(.caption2)
                            .fixedSize(horizontal: false, vertical: true)
                        Spacer(minLength: 0)
                    }
                    .foregroundStyle(slashHint.refused ? Ember.ember : Ember.textMuted)
                    .padding(.horizontal, 6)
                    .accessibilityIdentifier("session-composer-slash-hint")
                }
            }
            toolbar(
                stopLabel: stopLabel,
                hasContent: hasContent,
                inputVisible: inputRowVisible,
                modelChip: inputRowVisible ? visibleModelChip : nil
            )
        }
        .task(id: detail.stateFacts.activityValidUntil) {
            evidenceNow = Date()
            guard let deadline = detail.stateFacts.activityValidUntil.flatMap(SessionClock.deadline) else { return }
            let remaining = deadline.timeIntervalSinceNow
            if remaining > 0 {
                try? await Task.sleep(nanoseconds: UInt64(remaining * 1_000_000_000))
            }
            if !Task.isCancelled { evidenceNow = Date() }
        }
        .task(id: stopArmedAt) {
            // The ring drains over the whole window, then the arm lapses by itself.
            guard let armedAt = stopArmedAt else { return }
            let remaining = armedAt.addingTimeInterval(SessionComposerControlState.stopConfirmWindow)
                .timeIntervalSinceNow
            guard remaining > 0 else {
                disarmStop()
                return
            }
            stopRingProgress = 1
            try? await Task.sleep(nanoseconds: 50_000_000)
            guard !Task.isCancelled else { return }
            withAnimation(reduceMotion ? nil : .linear(duration: remaining)) { stopRingProgress = 0 }
            try? await Task.sleep(nanoseconds: UInt64(remaining * 1_000_000_000))
            if !Task.isCancelled { disarmStop() }
        }
        .onChange(of: scenePhase) { _, phase in
            if phase == .active { evidenceNow = Date() } else { disarmStop() }
        }
        // An armed Stop belongs to one session, one provider run and one draft.
        // Any of these ends it. Turn observation is deliberately not a trigger:
        // a streaming turn refreshes its observed_at with every delta.
        .onChange(of: text) { _, _ in disarmStop() }
        .onChange(of: attachmentIsEmpty) { _, _ in disarmStop() }
        .onChange(of: detail.id) { _, _ in
            disarmStop()
            pendingApprovalConfirm = false
            pendingApprovalIntent = nil
            pendingMachineSwitchTargetId = nil
        }
        .onChange(of: selectedContinuationTargetId) { _, _ in
            pendingApprovalConfirm = false
            pendingApprovalIntent = nil
        }
        .onChange(of: detail.stateFacts.runId) { _, _ in disarmStop() }
        .onChange(of: stopLabel == nil) { _, unavailable in
            if unavailable { disarmStop() }
        }
        .onChange(of: isStopping) { _, stopping in
            if stopping { disarmStop() }
        }
        .alert(
            resolvedPendingMachineSwitchTarget.map { $0.mechanism == "native_fork" ? "Continue on \($0.machineName)?" : "Start a new chat with a summary?" } ?? "",
            isPresented: Binding(
                get: { resolvedPendingMachineSwitchTarget != nil },
                set: { if !$0 { pendingMachineSwitchTargetId = nil } }
            ),
            presenting: resolvedPendingMachineSwitchTarget
        ) { target in
            Button("Switch to \(target.machineName)") {
                pendingMachineSwitchTargetId = nil
                onSelectContinuationTarget?(target)
            }
            Button("Cancel", role: .cancel) {
                pendingMachineSwitchTargetId = nil
            }
        } message: { target in
            let providerLabel = ProviderBrands.displayName(detail.provider)
            let originName = detail.targetMachineName ?? detail.deviceId ?? "the current machine"
            let runningNote = ["thinking", "executing"].contains(detail.stateFacts.activityState)
                ? " Later replies on \(originName) will stay there."
                : ""
            if target.mechanism == "native_fork" {
                Text("Your next message continues this \(providerLabel) conversation on \(target.machineName) in \(target.defaultCwd) with its full history.\(runningNote)")
            } else {
                Text("Full history is unavailable. Your next message starts a new \(providerLabel) chat on \(target.machineName) with a summary. The original stays on \(originName).")
            }
        }
    }

    @ViewBuilder
    private func noticeText(_ notice: SessionComposerControlState.StatusNotice) -> some View {
        switch notice {
        case .stopError:
            Text(stopErrorMessage ?? "")
                .font(.caption)
                .foregroundStyle(Ember.ember)
                .accessibilityIdentifier("session-chat-stop-error")
        case .failed(let count):
            Text(count == 1
                 ? "1 waiting message failed to send."
                 : "\(count) waiting messages failed to send.")
                .font(.caption)
                .foregroundStyle(Ember.ember)
                .accessibilityIdentifier("session-chat-queued-failed")
        case .queued(let total, let elsewhere):
            Text(SessionComposerControlState.queuedIndicatorText(total: total, elsewhere: elsewhere))
                .font(.caption)
                .foregroundStyle(.secondary)
                .accessibilityIdentifier("session-chat-queued-indicator")
        }
    }

    private func turnEndedRow(_ draft: String) -> some View {
        HStack(spacing: 8) {
            Text("Active turn ended")
                .font(.caption.weight(.semibold))
                .foregroundStyle(Ember.flame)
            Text(draft)
                .font(.caption)
                .foregroundStyle(.secondary)
                .lineLimit(1)
            Spacer(minLength: 0)
            Button("Follow up instead") {
                Task { await onFollowUpInstead() }
            }
            .buttonStyle(.bordered)
            .controlSize(.small)
            Button("Dismiss", action: onDismissTurnEnded)
                .buttonStyle(.bordered)
                .controlSize(.small)
        }
        .padding(8)
        .background(Ember.flame.opacity(0.08), in: RoundedRectangle(cornerRadius: 8, style: .continuous))
        .accessibilityIdentifier("session-chat-turn-ended")
    }

    private var draftEditor: some View {
        ComposerTextView(
            text: $text,
            isFocused: $focused,
            placeholder: SessionComposerControlState.placeholder(for: detail, asOf: evidenceNow),
            maxLines: typeSize.isAccessibilitySize ? 3 : 6,
            onPasteImages: onPasteImages,
            // Hardware keyboard only: Return sends (Shift-Return keeps the
            // newline), Tab follows up after the running turn ends.
            onReturn: {
                if isRelocated {
                    guard selectedContinuationTarget != nil else { return false }
                } else {
                    guard detail.canSendLive, detail.activePauseRequest == nil else { return false }
                }
                triggerSend(intent: nil)
                return true
            },
            onTab: {
                guard selectedContinuationTarget == nil,
                      selectedContinuationTargetId == nil,
                      detail.activePauseRequest == nil,
                      SessionComposerControlState.showsSecondaryFollowUpAction(for: detail, asOf: evidenceNow) else { return false }
                Task { await onSend(SessionComposerControlState.followUpIntent) }
                return true
            }
        )
        .frame(maxWidth: .infinity)
    }

    // MARK: Toolbar

    private var isRelocated: Bool {
        selectedContinuationTarget != nil || selectedContinuationTargetId != nil
    }

    /// While a question hides the text, the row keeps the status and Stop.
    @ViewBuilder
    private func toolbar(
        stopLabel: String?,
        hasContent: Bool,
        inputVisible: Bool,
        modelChip: ModelChipDisplay?
    ) -> some View {
        let sendIsEnabled = (isRelocated
            ? (selectedContinuationTarget != nil)
            : (detail.canSendLive && detail.activePauseRequest == nil))
            && hasContent
            && !isSending
            && !attachmentIsProcessing
            && !isLoadingPickerItems
        let menu = SessionComposerMenuContext(stopLabel: stopLabel, armStop: armStop)
        // An armed Stop is a wide capsule; it takes the model's place.
        let target = stopArmedAt == nil && !isStopping
        if typeSize.isAccessibilitySize {
            VStack(alignment: .leading, spacing: 10) {
                status
                if target { targetControl(modelChip: modelChip) }
                HStack {
                    if inputVisible { actionMenu(menu) }
                    Spacer()
                    trailingAction(stopLabel: stopLabel, hasContent: hasContent, inputVisible: inputVisible, sendIsEnabled: sendIsEnabled)
                }
            }
        } else {
            HStack(spacing: 4) {
                if inputVisible {
                    actionMenu(menu)
                        // The + sits under the first letter of the text.
                        .padding(.leading, -10)
                }
                status
                // Room for the longer states: background work, a lost connection, "Idle 5m ago".
                Spacer(minLength: 4)
                if target {
                    targetControl(modelChip: modelChip)
                        // A thumb going for Stop must not open the model picker.
                        .padding(.trailing, 8)
                }
                trailingAction(stopLabel: stopLabel, hasContent: hasContent, inputVisible: inputVisible, sendIsEnabled: sendIsEnabled)
            }
            .frame(minHeight: 34)
            .padding(.trailing, -6)
        }
    }

    @ViewBuilder
    private func trailingAction(
        stopLabel: String?,
        hasContent: Bool,
        inputVisible: Bool,
        sendIsEnabled: Bool
    ) -> some View {
        if inputVisible {
            actionSlot(stopLabel: stopLabel, hasContent: hasContent, sendIsEnabled: sendIsEnabled)
        } else if let stopLabel {
            stopControl(label: stopLabel)
        }
    }

    private func targetControl(modelChip: ModelChipDisplay?) -> some View {
        SessionTargetControl(
            provider: detail.provider,
            model: modelChip,
            machineName: activeMachineName,
            machines: continuationTargets.count > 1 || isRelocated ? continuationTargets : [],
            selectedMachineId: selectedContinuationTargetId ?? selectedContinuationTarget?.deviceId,
            otherAgents: isRelocated || onSelectOtherProvider == nil ? [] : handoffOtherProviders,
            onModel: onModelTap,
            onMachine: { target in
                if target.isOrigin || (selectedContinuationTargetId == target.deviceId && target.mechanism == "native_fork") {
                    onSelectContinuationTarget?(target)
                } else if target.providerAvailable {
                    pendingMachineSwitchTargetId = target.deviceId
                }
            },
            onAgent: { onSelectOtherProvider?($0) }
        )
        .equatable()
    }

    private var activeMachineName: String {
        if let selectedContinuationTarget { return selectedContinuationTarget.machineName }
        if isRelocated {
            return selectedContinuationMachineName.isEmpty
                ? (selectedContinuationTargetId ?? "Machine")
                : selectedContinuationMachineName
        }
        return detail.targetMachineName ?? detail.deviceId ?? "Machine"
    }

    @ViewBuilder
    private func actionSlot(stopLabel: String?, hasContent: Bool, sendIsEnabled: Bool) -> some View {
        if !isRelocated, let stopLabel, SessionComposerControlState.sendSlotShowsStop(
            stopAvailable: true,
            hasContent: hasContent,
            armed: stopArmedAt != nil
        ) {
            stopControl(label: stopLabel)
        } else {
            sendButton(enabled: sendIsEnabled)
        }
    }

    // MARK: Two-step Stop

    private func armStop() {
        guard !isStopping, SessionComposerControlState.stopActionLabel(for: detail) != nil else { return }
        stopArmTick += 1
        stopArmedRunId = detail.stateFacts.runId
        withAnimation(reduceMotion ? nil : .smooth(duration: 0.28)) { stopArmedAt = Date() }
    }

    private func confirmStop() {
        // Recheck the window, the run and the capability on the confirming tap:
        // a stale arm must not interrupt a turn the user is no longer looking at.
        guard let armedAt = stopArmedAt,
              !isStopping,
              stopArmedRunId == detail.stateFacts.runId,
              SessionComposerControlState.stopActionLabel(for: detail) != nil,
              Date().timeIntervalSince(armedAt) < SessionComposerControlState.stopConfirmWindow else {
            disarmStop()
            return
        }
        stopConfirmTick += 1
        withAnimation(reduceMotion ? nil : .smooth(duration: 0.2)) { stopArmedAt = nil }
        Task { await onStop() }
    }

    private func disarmStop() {
        stopArmedRunId = nil
        guard stopArmedAt != nil else { return }
        withAnimation(reduceMotion ? nil : .smooth(duration: 0.2)) { stopArmedAt = nil }
    }

    private func stopControl(label: String) -> some View {
        Button {
            if stopArmedAt == nil { armStop() } else { confirmStop() }
        } label: {
            stopControlLabel(label: label)
        }
        .buttonStyle(.plain)
        .toolbarTarget()
        .disabled(isStopping)
        .sensoryFeedback(.warning, trigger: stopArmTick)
        .sensoryFeedback(.impact(weight: .heavy), trigger: stopConfirmTick)
        .accessibilityLabel(stopArmedAt == nil ? label : "Confirm \(label.lowercased())")
        .accessibilityHint(stopArmedAt == nil ? "" : "Tap again to stop. Cancels in a few seconds.")
        .accessibilityIdentifier("session-chat-stop")
    }

    @ViewBuilder
    private func stopControlLabel(label: String) -> some View {
        if isStopping {
            HStack(spacing: 6) {
                ProgressView().controlSize(.small)
                Text("Stopping")
            }
            .font(.caption.weight(.semibold))
            .foregroundStyle(Ember.textSecondary)
            .padding(.horizontal, 12)
            .frame(height: 34)
            .background(Ember.well, in: Capsule())
            .overlay { Capsule().strokeBorder(Ember.hairline, lineWidth: 0.75) }
        } else if stopArmedAt != nil {
            HStack(spacing: 8) {
                ZStack {
                    Circle()
                        .stroke(Ember.flame.opacity(0.22), lineWidth: 2)
                    Circle()
                        .trim(from: 0, to: stopRingProgress)
                        .stroke(Ember.flame, style: StrokeStyle(lineWidth: 2, lineCap: .round))
                        .rotationEffect(.degrees(-90))
                }
                .frame(width: 18, height: 18)
                Text("Tap to stop")
                    .font(.subheadline.weight(.semibold))
                    .foregroundStyle(Ember.flame)
            }
            .padding(.horizontal, 14)
            .frame(height: 34)
            .background(Ember.flame.opacity(0.14), in: Capsule())
            .overlay { Capsule().strokeBorder(Ember.flame.opacity(0.55), lineWidth: 1) }
            .transition(.scale(scale: 0.9).combined(with: .opacity))
        } else {
            Image(systemName: "stop.fill")
                .font(.system(size: 13, weight: .bold))
                .foregroundStyle(Ember.flame)
                .frame(width: 34, height: 34)
                .background(Circle().fill(Ember.flame.opacity(0.14)))
                .overlay { Circle().strokeBorder(Ember.flame.opacity(0.5), lineWidth: 1) }
                .transition(.scale(scale: 0.9).combined(with: .opacity))
        }
    }

    // MARK: Send

    private var needsHeadlessApprovalConfirm: Bool {
        detail.continuationEscalatesApproval
            && !skipHeadlessApprovalConfirm
            && approvalConfirmedSessionId != detail.id
    }

    private func failedRunRow(_ label: String) -> some View {
        let headline = "\(label)."
        return VStack(alignment: .leading, spacing: 3) {
            HStack(alignment: .center, spacing: 8) {
                Circle()
                    .fill(Ember.flame)
                    .frame(width: 7, height: 7)
                    .accessibilityHidden(true)
                Text(headline)
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(Ember.signalAttentionText)
                    .lineLimit(1)
                Spacer(minLength: 6)
                Button(action: onTryAnotherModel) {
                    Text("Pick another model")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(Ember.signalAttentionText)
                        .padding(.horizontal, 11)
                        .padding(.vertical, 5)
                        .background(Ember.signalAttention.opacity(0.14), in: Capsule())
                        .overlay { Capsule().strokeBorder(Ember.signalAttention.opacity(0.45), lineWidth: 1) }
                        .fixedSize()
                }
                .buttonStyle(.plain)
                .accessibilityIdentifier("session-chat-try-another-model")
            }
            Text("The agent could not use this model. Pick another and send again.")
                .font(.caption)
                .foregroundStyle(Ember.textSecondary)
                .fixedSize(horizontal: false, vertical: true)
                .padding(.leading, 15)
        }
        .padding(.horizontal, 11)
        .padding(.vertical, 8)
        .background(Ember.signalAttention.opacity(0.08), in: RoundedRectangle(cornerRadius: 12, style: .continuous))
        .overlay {
            RoundedRectangle(cornerRadius: 12, style: .continuous)
                .strokeBorder(Ember.signalAttention.opacity(0.28), lineWidth: 0.75)
        }
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("session-chat-run-failed")
    }

    private var resolvedPendingMachineSwitchTarget: SessionContinuationTarget? {
        guard let id = pendingMachineSwitchTargetId else { return nil }
        return continuationTargets.first {
            $0.deviceId == id && !$0.isOrigin && $0.providerAvailable
        }
    }

    /// The next message leaves this machine: where it goes, in which folder and with
    /// how much history, and the way back.
    private var relocationRow: some View {
        HStack(spacing: 8) {
            Circle()
                .fill(selectedContinuationTarget?.online == true ? Color.green : Color.secondary.opacity(0.45))
                .frame(width: 7, height: 7)
                .accessibilityHidden(true)
            Text("On \(activeMachineName)")
                .font(.caption.weight(.semibold))
                .foregroundStyle(selectedContinuationTarget != nil ? Ember.gold : Ember.textSecondary)
                .lineLimit(1)
            if let target = selectedContinuationTarget {
                relocationDetail(target)
            } else {
                Text("Offline")
                    .font(.caption)
                    .foregroundStyle(Ember.ember)
                    .lineLimit(1)
            }
            Spacer(minLength: 0)
            if let onResetContinuationTarget {
                Button("Reset", action: onResetContinuationTarget)
                    .font(.caption.weight(.medium))
                    .foregroundStyle(Ember.gold)
            }
        }
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("session-relocation-row")
    }

    @ViewBuilder
    private func relocationDetail(_ target: SessionContinuationTarget) -> some View {
        let effectiveCwd = selectedContinuationCwd.isEmpty ? target.defaultCwd : selectedContinuationCwd
        let folderOptions: [String] = {
            var seen = Set<String>()
            return ([target.defaultCwd] + target.workspaces).filter { !$0.isEmpty && seen.insert($0).inserted }
        }()
        let shortCwd = effectiveCwd.split(separator: "/").suffix(2).joined(separator: "/")
        if folderOptions.count > 1, let onSelectContinuationCwd {
            Menu {
                ForEach(folderOptions, id: \.self) { folder in
                    Button {
                        onSelectContinuationCwd(folder)
                    } label: {
                        Label(folder, systemImage: folder == effectiveCwd ? "checkmark" : "folder")
                    }
                }
            } label: {
                Label(shortCwd.isEmpty ? effectiveCwd : shortCwd, systemImage: "folder")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
            }
            .accessibilityIdentifier("session-continuation-folder-menu")
        } else {
            Text(target.mechanism == "native_fork" ? "Full history" : "Summary only")
                .font(.caption)
                .foregroundStyle(.secondary)
                .lineLimit(1)
        }
    }

    private func triggerSend(intent: String?) {
        if needsHeadlessApprovalConfirm {
            pendingApprovalIntent = intent
            withAnimation(reduceMotion ? nil : .smooth(duration: 0.2)) {
                pendingApprovalConfirm = true
            }
            return
        }
        Task { await onSend(intent) }
    }

    private var headlessApprovalConfirmCard: some View {
        let machine = selectedContinuationTarget?.machineName
            ?? detail.targetMachineName
            ?? "this machine"
        return VStack(alignment: .leading, spacing: 8) {
            Text("Run on \(machine) without approval prompts?")
                .font(.subheadline.weight(.semibold))
                .foregroundStyle(Ember.text)
            Text("Exit the agent in the original terminal first. In Console, the agent can edit files and run commands without asking you.")
                .font(.caption)
                .foregroundStyle(Ember.textSecondary)
            Toggle("Don't ask again", isOn: $rememberSkipApproval)
                .font(.caption)
                .tint(Ember.gold)
                .accessibilityIdentifier("session-approval-confirm-remember")
            HStack(spacing: 8) {
                Button {
                    if rememberSkipApproval {
                        skipHeadlessApprovalConfirm = true
                    }
                    approvalConfirmedSessionId = detail.id
                    let intent = pendingApprovalIntent
                    pendingApprovalConfirm = false
                    pendingApprovalIntent = nil
                    Task { await onSend(intent) }
                } label: {
                    Text("Send on \(machine)")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(Ember.textInverse)
                        .padding(.horizontal, 12)
                        .padding(.vertical, 7)
                        .background(Ember.goldFill, in: Capsule())
                }
                .buttonStyle(.plain)
                .accessibilityIdentifier("session-approval-confirm-send")

                Button {
                    pendingApprovalConfirm = false
                    pendingApprovalIntent = nil
                } label: {
                    Text("Cancel")
                        .font(.caption.weight(.medium))
                        .foregroundStyle(Ember.textSecondary)
                        .padding(.horizontal, 10)
                        .padding(.vertical, 7)
                        .background(Ember.well, in: Capsule())
                }
                .buttonStyle(.plain)
                .accessibilityIdentifier("session-approval-confirm-cancel")
            }
        }
        .padding(12)
        .background(Ember.well, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
        .overlay {
            RoundedRectangle(cornerRadius: 12, style: .continuous)
                .strokeBorder(Ember.gold.opacity(0.45), lineWidth: 1)
        }
        .accessibilityIdentifier("session-approval-confirm")
    }

    private func sendButton(enabled: Bool) -> some View {
        Button {
            triggerSend(intent: nil)
        } label: {
            if isSending {
                ProgressView()
                    .frame(width: 30, height: 30)
            } else {
                Image(
                    systemName: selectedContinuationTarget != nil
                        ? "arrow.up"
                        : SessionComposerControlState.sendIcon(for: detail, asOf: evidenceNow)
                )
                    .font(.system(size: 16, weight: .bold))
                    .foregroundStyle(enabled ? Ember.gold : Ember.textMuted)
                    .frame(width: 34, height: 34)
                    .background(
                        Circle().fill(enabled ? Ember.goldFill.opacity(0.18) : Ember.well)
                    )
                    .overlay {
                        Circle().strokeBorder(enabled ? Ember.gold.opacity(0.6) : Ember.hairline, lineWidth: 1)
                    }
            }
        }
        .toolbarTarget()
        .disabled(!enabled)
        .accessibilityLabel(
            detail.activePauseRequest != nil
                ? "Answer the pending request before sending"
                : selectedContinuationTarget.map { "Continue on \($0.machineName)" }
                    ?? SessionComposerControlState.sendAccessibilityLabel(for: detail, asOf: evidenceNow)
        )
        .accessibilityIdentifier("session-chat-send")
        .contextMenu {
            // Tap already steers; long-press offers the other choice.
            if selectedContinuationTarget == nil
                && detail.activePauseRequest == nil
                && SessionComposerControlState.showsSecondaryFollowUpAction(for: detail, asOf: evidenceNow) {
                Button {
                    Task { await onSend(SessionComposerControlState.followUpIntent) }
                } label: {
                    Label("Follow up after this turn", systemImage: "clock.arrow.circlepath")
                }
            }
        }
    }
}

/// What the next message runs on: one button for the model and effort and, where
/// there is a choice, the machine and the agent.
///
/// Equatable because a live session redraws the composer several times a second, and
/// redrawing an open menu shuts the submenu the user is in. It redraws only when one
/// of its own words changes.
private struct SessionTargetControl: View, Equatable {
    let provider: String
    let model: ModelChipDisplay?
    let machineName: String
    let machines: [SessionContinuationTarget]
    let selectedMachineId: String?
    let otherAgents: [String]
    let onModel: () -> Void
    let onMachine: (SessionContinuationTarget) -> Void
    let onAgent: (String) -> Void

    nonisolated static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.provider == rhs.provider && lhs.model == rhs.model && lhs.machineName == rhs.machineName
            && lhs.machines == rhs.machines && lhs.selectedMachineId == rhs.selectedMachineId
            && lhs.otherAgents == rhs.otherAgents
    }

    var body: some View {
        let label = SessionTargetLabel(provider: provider, model: model)
        if !machines.isEmpty || !otherAgents.isEmpty {
            Menu {
                if let model {
                    Button(action: onModel) {
                        Text("Model")
                        Text(model.menuTitle)
                        Image(systemName: "cpu")
                    }
                    .accessibilityIdentifier("session-model-menu-item")
                }
                if !machines.isEmpty { machineMenu }
                if !otherAgents.isEmpty { agentMenu }
            } label: {
                label
            }
            .menuOrder(.fixed)
            .accessibilityLabel(label.accessibilityText)
            .accessibilityIdentifier("session-model-chip")
        } else if model != nil {
            Button(action: onModel) { label }
                .buttonStyle(.plain)
                .accessibilityLabel(label.accessibilityText)
                .accessibilityIdentifier("session-model-chip")
        }
    }

    private var machineMenu: some View {
        Menu {
            Section("Run on") {
                ForEach(machines) { target in
                    let isSelected = target.isOrigin ? selectedMachineId == nil : selectedMachineId == target.deviceId
                    let detailLabel: String = {
                        if target.isOrigin {
                            return target.online ? "current" : "current · asleep"
                        }
                        if !target.providerAvailable {
                            return target.unavailableReason ?? (target.online ? "unavailable" : "asleep")
                        }
                        return target.mechanism == "native_fork" ? "full history" : "summary only"
                    }()
                    Button {
                        onMachine(target)
                    } label: {
                        Label(
                            "\(target.machineName) · \(detailLabel)",
                            systemImage: isSelected ? "checkmark" : (target.online ? "circle.fill" : "circle")
                        )
                    }
                    .disabled(!target.isOrigin && !target.providerAvailable)
                }
            }
        } label: {
            Text("Machine")
            Text(machineName)
            Image(systemName: "desktopcomputer")
        }
        .accessibilityIdentifier("session-machine-menu-item")
    }

    private var agentMenu: some View {
        Menu {
            Section("Fork to another agent on \(machineName)") {
                Button {} label: {
                    Label(
                        "\(ProviderBrands.displayName(provider)) · current",
                        systemImage: "checkmark"
                    )
                }
                .disabled(true)
                ForEach(otherAgents, id: \.self) { other in
                    Button {
                        onAgent(other)
                    } label: {
                        Label(
                            ProviderBrands.displayName(other),
                            systemImage: "arrow.triangle.branch"
                        )
                    }
                }
            }
        } label: {
            Text("Agent")
            Text(ProviderBrands.displayName(provider))
            Image(systemName: "arrow.triangle.branch")
        }
        .accessibilityIdentifier("session-agent-menu-item")
    }
}

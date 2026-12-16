import Foundation
import SwiftUI

/// Observed transitions, not transport reconnection alone, earn a notice.
struct SessionLedgerNoticeState {
    enum Notice { case finished, restored }
    private var previousState: SessionLedgerEvidence?
    private var previousEvidence: SessionProviderEvidenceIdentity?
    private var interruptedEvidence: SessionProviderEvidenceIdentity?
    private var previousResultAt: String?
    private(set) var notice: Notice?
    private(set) var until: Date?

    mutating func observe(
        state: SessionLedgerEvidence,
        evidence: SessionProviderEvidenceIdentity?,
        resultAt: String?,
        now: Date
    ) {
        defer {
            previousState = state
            previousEvidence = evidence
            previousResultAt = resultAt
        }
        guard let previousState else { return }
        if state == .uncertain {
            if previousState == .working { interruptedEvidence = previousEvidence }
            clear()
        } else if state == .attention {
            interruptedEvidence = nil
            clear()
        } else if state == .quiet {
            interruptedEvidence = nil
            if let resultAt, resultAt != previousResultAt {
                notice = .finished
                until = now.addingTimeInterval(4)
            }
        } else if let interruptedEvidence, let evidence, evidence != interruptedEvidence {
            // Recovery needs an interruption and a *new* provider observation.
            // The viewer's socket deliberately does not participate: it is not
            // provider evidence, so reconnecting must not announce a recovery.
            notice = .restored
            until = now.addingTimeInterval(4)
            self.interruptedEvidence = nil
        } else if notice == .finished || resultAt != previousResultAt {
            clear()
        }
    }

    private mutating func clear() {
        notice = nil
        until = nil
    }
}

func sessionRuntimeDockShouldExpand(detail: SessionDetail, ledger: SessionLedgerEvidence) -> Bool {
    ledger == .uncertain
        || detail.stateFacts.hasAnswerablePendingInteraction
        || (detail.controlBlock.isFault && SessionComposerControlState.isVisible(for: detail))
        || detail.isTranscriptSyncing
}

/// The integrated Ledger status row of the control card: provider headline,
/// elapsed observation and scoped stream state. Receipt history belongs to the
/// enclosing Balanced signal field. Literal work context is visible at rest;
/// detailed evidence remains behind deliberate disclosure.
struct SessionRuntimeDock: View {
    let detail: SessionDetail
    @ObservedObject var activity: ActivityPulseStore
    /// "Starting OMP on cube" while a Console turn starts its provider for a
    /// send the provider does not hold yet; the send's own mark stays one tick.
    var providerStartingLabel: String? = nil
    var realtimeConnection: SessionRealtimeConnection = .disconnected
    var hostUpdateState: HostUpdateState = HostUpdateState()
    var hostUpdateNow: Date = Date()
    var onHostUpdateClock: ((Date) -> Void)? = nil
    /// The enclosing navigation stack owns routes; the dock only supplies the
    /// exact provider-linked child session id.
    var onOpenSubagent: ((String) -> Void)? = nil
    /// When the user's last message landed. While the session works, the
    /// dock's clock counts from here (the turn), matching web; without it the
    /// clock falls back to when the current state began.
    var turnStartedAt: Date? = nil
    /// Assistant turns counted since `detail.goal?.at` began.
    var goalTurnCount: Int? = nil
    /// Sends the per-provider end-goal message/command when the user taps "End goal".
    var onEndGoal: ((String) async -> Void)? = nil

    @Environment(\.dynamicTypeSize) private var typeSize
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.scenePhase) private var scenePhase
    // A streaming provider refreshes the primary label's observed_at with
    // every provisional delta. Anchor the counter on the earliest observation
    // for the current label + tool so it counts up instead of resetting.
    @State private var elapsedAnchor: ElapsedAnchor?
    @State private var evidenceNow = Date()
    @State private var evidenceDisclosure = false
    @State private var delegationSheetPresented = false
    @State private var pendingChildSessionId: String?
    @State private var startupGraceExpired = false
    @State private var hasObservedConnection = false

    private static let startupGrace: TimeInterval = 2

    private struct ElapsedAnchor: Equatable {
        let key: String
        let start: Date
    }
    @State private var transition = SessionLedgerNoticeState()
    @State private var noticeNow = Date()

    var body: some View {
        Group {
            if detail.canDraftBeforeSendReady {
                VStack(alignment: .leading, spacing: 3) {
                    launchSetupLine
                    if let hostUpdatePresentation {
                        hostUpdateLine(hostUpdatePresentation)
                    }
                }
            } else if let providerStartingLabel {
                providerStartingLine(providerStartingLabel)
            } else {
                statusLines(asOf: providerEvidenceNow)
                    .id(reduceMotion)
                    .transition(.identity)
            }
        }
        .padding(.horizontal, 4)
        .onAppear {
            evidenceNow = Date()
            noticeNow = Date()
            startupGraceExpired = false
            hasObservedConnection = realtimeConnection == .connected
            observeStatus()
            reanchorElapsed()
        }
        .onChange(of: detail.activityStartedAt) { _, _ in reanchorElapsed() }
        .onChange(of: detail.id) { _, _ in
            evidenceDisclosure = false
            startupGraceExpired = false
            hasObservedConnection = realtimeConnection == .connected
            transition = SessionLedgerNoticeState()
            observeStatus()
        }
        .onChange(of: realtimeConnection) { _, connection in
            evidenceNow = Date()
            if connection == .connected {
                hasObservedConnection = true
            }
            observeStatus()
        }
        .onChange(of: scenePhase) { _, phase in
            guard phase == .active else { return }
            evidenceNow = Date()
            noticeNow = Date()
            observeStatus()
        }
        .onChange(of: elapsedAnchorKey) { _, _ in reanchorElapsed() }
        .onChange(of: statusSignature) { _, _ in
            observeStatus()
        }
        // server's valid_until passes, labels and motion change immediately.
        .task(id: evidenceDeadlineKey) {
            evidenceNow = Date()
            guard let deadline = detail.stateFacts.workClaimValidUntil.flatMap(LonghouseDateParser.parse) else {
                return
            }
            let remaining = deadline.timeIntervalSinceNow
            if remaining > 0 {
                try? await Task.sleep(nanoseconds: UInt64(remaining * 1_000_000_000))
            }
            if !Task.isCancelled {
                evidenceNow = Date()
            }
        }
        // Reuse the existing observation clock for host-update announcement
        // and elapsed-copy boundaries; it still ticks slowly for quiet status.
        .task(id: observationClockKey) {
            let observesAge = detail.stateFacts.primary?.key == "no_recent_activity"
                && !UITestHooks.holdsAmbientMotion
            guard observesAge || hostUpdateState.claimStartedAt != nil else { return }
            while !Task.isCancelled {
                let now = Date()
                let updateIsActive = hostUpdateState.isActive(at: now)
                guard updateIsActive || observesAge else { break }
                let interval = updateIsActive
                    ? hostUpdateState.nextClockInterval(at: now, default: 30)
                    : 30
                try? await Task.sleep(nanoseconds: UInt64(interval * 1_000_000_000))
                if Task.isCancelled { break }
                evidenceNow = Date()
                if hostUpdateState.claimStartedAt != nil {
                    onHostUpdateClock?(evidenceNow)
                }
            }
        }
        .task(id: noticeTaskKey) {
            guard let deadline = transition.until else { return }
            let remaining = deadline.timeIntervalSinceNow
            if remaining > 0 {
                try? await Task.sleep(nanoseconds: UInt64(remaining * 1_000_000_000))
            }
            if !Task.isCancelled {
                noticeNow = Date()
            }
        }
        // A newly opened screen starts with an intentionally quiet transport
        // grace period. The timer only allows an exception to become visible;
        // it never turns uncertain provider evidence into a healthy claim.
        .task(id: startupGraceTaskKey) {
            startupGraceExpired = false
            try? await Task.sleep(nanoseconds: UInt64(Self.startupGrace * 1_000_000_000))
            if !Task.isCancelled {
                startupGraceExpired = true
            }
        }
        .task(id: delegationDeadlineKey) {
            evidenceNow = Date()
            guard let deadline = detail.stateFacts.delegation?.validUntil.flatMap(LonghouseDateParser.parse) else {
                return
            }
            let remaining = deadline.timeIntervalSinceNow
            if remaining > 0 {
                try? await Task.sleep(nanoseconds: UInt64(remaining * 1_000_000_000))
            }
            if !Task.isCancelled {
                evidenceNow = Date()
            }
        }
        .sheet(
            isPresented: $delegationSheetPresented,
            onDismiss: {
                guard let childSessionId = pendingChildSessionId else { return }
                pendingChildSessionId = nil
                onOpenSubagent?(childSessionId)
            }
        ) {
            SessionDelegationTaskSheet(
                facts: detail.stateFacts.delegation,
                provider: detail.provider,
                pendingBackgroundAgentCount: detail.pendingBackgroundAgentCount,
                asOf: evidenceNow,
                onOpenSubagent: { childSessionId in
                    pendingChildSessionId = childSessionId
                    delegationSheetPresented = false
                }
            )
        }
        .animation(
            reduceMotion ? nil : .timingCurve(0.2, 0.8, 0.2, 1, duration: 0.38),
            value: statusGeometrySignature
        )
        .accessibilityElement(children: .contain)
        .accessibilityLabel(accessibilityLabel)
    }
    private var hostUpdateIsActive: Bool {
        hostUpdateState.isActive(at: hostUpdateNow)
    }

    private var providerEvidenceNow: Date {
        hostUpdateIsActive ? (hostUpdateState.claimStartedAt ?? evidenceNow) : evidenceNow
    }

    private var hostUpdatePresentation: HostUpdatePresentation? {
        hostUpdateState.presentation(at: hostUpdateNow)
    }

    private var style: RuntimeChromeStyle { RuntimeChromeStyle(detail: detail) }

    private var elapsedAnchorKey: String {
        [detail.id, detail.stateFacts.primary?.key ?? "", detail.stateFacts.activityTool ?? "", detail.stateFacts.activityState]
            .joined(separator: ":")
    }
    private var delegationDeadlineKey: String {
        "\(detail.id):\(detail.stateFacts.delegation?.validUntil ?? "")"
    }

    /// What the background work shows; SessionDelegationSummary decides it.
    private var delegation: SessionDelegationSummary {
        SessionDelegationSummary(detail: detail, asOf: evidenceNow)
    }

    private var delegationPresentation: SessionDelegationSummary.Presentation { delegation.presentation }

    private var delegationSummaryLabel: String? { delegation.label }

    private var delegationRosterPreview: String? {
        guard case .known(let facts) = delegationPresentation,
              let items = facts.items,
              !items.isEmpty else {
            return nil
        }
        let sorted = items.sorted { lhs, rhs in
            let rank = { (task: SessionDelegationTask) -> Int in
                let isAgent = SessionDelegationCategory(kind: task.kind) == .agents
                let isRunning = task.status.lowercased() == "running"
                if isAgent && isRunning { return 0 }
                if isAgent { return 1 }
                if isRunning { return 2 }
                return 3
            }
            return rank(lhs) < rank(rhs)
        }
        guard let lead = sorted.first else { return nil }
        var parts: [String] = []
        if let agentType = lead.agentType?.trimmingCharacters(in: .whitespacesAndNewlines),
           !agentType.isEmpty {
            parts.append(agentType)
        } else {
            parts.append(lead.kind.capitalized)
        }
        if let desc = lead.description?.trimmingCharacters(in: .whitespacesAndNewlines),
           !desc.isEmpty {
            parts.append(desc)
        }
        // The server words the step (intent, tool phrase, or "Thinking"),
        // the same line web's strip and roster show.
        if let step = lead.nativeProgress?.stepLabel?.trimmingCharacters(in: .whitespacesAndNewlines),
           !step.isEmpty {
            parts.append(step)
        }
        if let tokens = lead.nativeProgress?.tokens, tokens > 0 {
            parts.append(RuntimeElapsed.compactTokens(tokens))
        }
        return parts.isEmpty ? nil : parts.joined(separator: " · ")
    }


    private var evidenceDeadlineKey: String {
        "\(detail.id):\(detail.stateFacts.primary?.key ?? ""):\(detail.stateFacts.workClaimValidUntil ?? "")"
    }
    private var statusSignature: String {
        var components = [detail.id]
        components.append(detail.stateFacts.primary?.key ?? "")
        components.append(detail.stateFacts.activityState)
        components.append(detail.stateFacts.activityTool ?? "")
        components.append(detail.stateFacts.activitySource ?? "")
        components.append(detail.stateFacts.activityObservedAt ?? "")
        components.append(detail.stateFacts.activityValidUntil ?? "")
        components.append(detail.stateFacts.lastResultAt ?? "")
        components.append(detail.stateFacts.delegation?.state ?? "")
        components.append(detail.stateFacts.delegation?.observedAt ?? "")
        components.append(detail.stateFacts.delegation?.validUntil ?? "")
        components.append(String(detail.pendingBackgroundAgentCount ?? 0))
        components.append(String(describing: hostUpdatePresentation))
        components.append(String(describing: ledger(asOf: providerEvidenceNow)))
        components.append(String(describing: realtimeConnection))
        components.append(detail.runtimeDisplay.hostState)
        components.append(detail.stateFacts.transcriptConvergence)
        return components.joined(separator: "|")
    }


    private var startupGraceTaskKey: String {
        "\(detail.id):transport-startup"
    }

    private var observationClockKey: String {
        let claim = hostUpdateState.claim
        // Typed: an untyped nine-element literal with seven `??` timed the type checker
        // out on a hosted macOS VM (2026-10-07, Build failed exit 65).
        let parts: [String] = [
            detail.id,
            detail.stateFacts.primary?.key ?? "",
            detail.stateFacts.primary?.observedAt ?? "",
            hostUpdateState.claimStartedAt.map { String($0.timeIntervalSince1970) } ?? "",
            claim?.attemptId ?? "",
            claim?.expectedBackBy ?? "",
            claim?.deadline ?? "",
            claim?.cutoff ?? "",
            hostUpdateState.waitingForAction ? "action" : "",
        ]
        return parts.joined(separator: ":")
    }

    private var noticeTaskKey: String {
        "\(transition.notice.map { String(describing: $0) } ?? "none"):\(transition.until?.timeIntervalSince1970 ?? 0)"
    }

    private var noticeIsVisible: Bool {
        guard transition.notice != nil, let until = transition.until else { return false }
        return noticeNow < until
    }

    private func observeStatus() {
        let now = Date()
        transition.observe(
            state: ledger(asOf: providerEvidenceNow),
            evidence: detail.stateFacts.providerEvidenceIdentity,
            resultAt: detail.stateFacts.lastResultAt,
            now: now
        )
        noticeNow = now
    }

    private var statusGeometrySignature: String {
        let state = ledger(asOf: providerEvidenceNow)
        // Explicitly typed for the same reason as `statusSignature`: a literal
        // of optional-returning calls is inference work the CI toolchain will
        // not spend.
        let parts: [String] = [
            "\(shouldExpand)", "\(evidenceDisclosure)", "\(noticeIsVisible)",
            headline(for: state), state == .working ? "working" : operationLine(for: state) ?? "",
            subline(for: state, asOf: providerEvidenceNow) ?? "",
            delegationSummaryLabel ?? "",
            delegationRosterPreview ?? "",
            "\(detail.pendingBackgroundAgentCount ?? 0)",
            detail.checklist.map { "\($0.state):\($0.counts.done)/\($0.counts.total):\($0.currentTitle ?? "")" } ?? "",
            exceptionReason(state) ?? ""
        ]
        return parts.joined(separator: "|")
    }

    private func reanchorElapsed() {
        guard let observed = detail.activityStartedAt else {
            if elapsedAnchor?.key != elapsedAnchorKey { elapsedAnchor = nil }
            return
        }
        if let current = elapsedAnchor, current.key == elapsedAnchorKey {
            if observed < current.start {
                elapsedAnchor = ElapsedAnchor(key: current.key, start: observed)
            }
        } else {
            elapsedAnchor = ElapsedAnchor(key: elapsedAnchorKey, start: observed)
        }
    }

    private var elapsedStart: Date? {
        guard isOpen && detail.isSessionExecuting && !detail.isWaitingOnBackgroundWork else { return nil }
        // A turn older than a day is not this turn (a resumed or quiet
        // session); fall back to the state's own start rather than a blank.
        if let turnStartedAt, turnStartedAt <= Date(), Date().timeIntervalSince(turnStartedAt) < 86_400 {
            return turnStartedAt
        }
        if let anchor = elapsedAnchor, anchor.key == elapsedAnchorKey {
            return anchor.start
        }
        return detail.activityStartedAt
    }

    private var isExecuting: Bool { isOpen && detail.isSessionExecuting }
    private func ledger(asOf now: Date) -> SessionLedgerEvidence {
        guard isOpen else { return .quiet }
        // Viewer transport is separate from provider evidence: the connection
        // line below records reconnecting without rewriting provider activity.
        return detail.ledgerEvidence(asOf: now)
    }


    private func usesPrimaryDelegationHeadline(for state: SessionLedgerEvidence) -> Bool {
        delegation.replacesHeadline
    }

    @ViewBuilder
    private func primaryHeadline(for state: SessionLedgerEvidence) -> some View {
        if usesPrimaryDelegationHeadline(for: state), let summary = delegationSummaryLabel {
            Button {
                delegationSheetPresented = true
            } label: {
                VStack(alignment: .leading, spacing: 2) {
                    Text(summary)
                        .font(.subheadline.weight(.semibold))
                        .foregroundStyle(headlineColor(for: state))
                        .lineLimit(2)
                        .fixedSize(horizontal: false, vertical: true)
                        .transaction { $0.animation = nil }
                    if let preview = delegationRosterPreview {
                        Text(preview)
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                            .lineLimit(typeSize.isAccessibilitySize ? 2 : 1)
                            .truncationMode(.tail)
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityLabel(summary)
            .accessibilityHint("Show named background work")
            .accessibilityIdentifier("session-runtime-background-summary")
        } else {
            Text(headline(for: state))
                .font(.subheadline.weight(.semibold))
                .foregroundStyle(headlineColor(for: state))
                .lineLimit(2)
                .fixedSize(horizontal: false, vertical: true)
                .transaction { $0.animation = nil }
        }
    }

    private func statusLines(asOf now: Date) -> some View {
        let state = ledger(asOf: now)
        return VStack(alignment: .leading, spacing: 3) {
            HStack(spacing: 8) {
                VStack(alignment: .leading, spacing: 2) {
                    primaryHeadline(for: state)
                    // While the session works this line is always there and one
                    // line tall: calls start and end without resizing the dock.
                    if state == .working || operationLine(for: state) != nil {
                        let operation = operationLine(for: state)
                        Text(operation ?? " ")
                            .font(.caption.monospaced())
                            .foregroundStyle(state == .uncertain ? Ember.textSecondary : Ember.text.opacity(0.82))
                            .lineLimit(state == .working ? 1 : (typeSize.isAccessibilitySize ? 3 : 2))
                            .truncationMode(.tail)
                            .fixedSize(horizontal: false, vertical: true)
                            .transaction { $0.animation = nil }
                            .accessibilityHidden(operation == nil)
                            .accessibilityIdentifier("session-runtime-operation")
                    }
                    if (state == .working || (state == .quiet && detail.stateFacts.lastResultAt != nil)) && typeSize.isAccessibilitySize {
                        elapsed(asOf: now, state: state)
                    }
                    if let subline = subline(for: state, asOf: now) {
                        Text(subline)
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                            .monospacedDigit()
                            .accessibilityIdentifier("session-runtime-subline")
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .layoutPriority(1)
                if (state == .working || (state == .quiet && detail.stateFacts.lastResultAt != nil)) && !typeSize.isAccessibilitySize {
                    elapsed(asOf: now, state: state)
                        .fixedSize(horizontal: true, vertical: false)
                }
                if isOpen || detail.runtimeTailLine != nil || detail.runtimeCapabilityLabel != nil {
                    Button {
                        evidenceDisclosure.toggle()
                    } label: {
                        Image(systemName: evidenceDisclosure ? "chevron.up" : "info.circle")
                            .font(.caption.weight(.semibold))
                            .frame(width: 44, height: 44)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .foregroundStyle(.secondary)
                    .accessibilityLabel(evidenceDisclosure ? "Hide status evidence" : "Show status evidence")
                    .accessibilityIdentifier("session-runtime-evidence-toggle")
                }
            }
            if let hostUpdatePresentation {
                hostUpdateLine(hostUpdatePresentation)
            }
            if !usesPrimaryDelegationHeadline(for: state), let summary = delegationSummaryLabel {
                Button {
                    delegationSheetPresented = true
                } label: {
                    HStack(spacing: 6) {
                        Image(systemName: delegationPresentation.isUnknown ? "questionmark.circle" : "arrow.triangle.branch")
                            .font(.caption2.weight(.semibold))
                        VStack(alignment: .leading, spacing: 1) {
                            Text(summary)
                                .font(.caption.weight(.medium))
                                .lineLimit(typeSize.isAccessibilitySize ? 3 : 1)
                                .multilineTextAlignment(.leading)
                            if let preview = delegationRosterPreview {
                                Text(preview)
                                    .font(.caption2)
                                    .foregroundStyle(.secondary)
                                    .lineLimit(typeSize.isAccessibilitySize ? 2 : 1)
                                    .truncationMode(.tail)
                                    .multilineTextAlignment(.leading)
                            }
                        }
                        Spacer(minLength: 0)
                        Image(systemName: "chevron.right")
                            .font(.caption2.weight(.semibold))
                    }
                    .foregroundStyle(delegationPresentation.isUnknown ? Ember.textSecondary : Ember.text)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel(summary)
                .accessibilityHint("Show named background work")
                .accessibilityIdentifier("session-runtime-background-summary")
            }
            if detail.goal?.trimmedObjective != nil {
                SessionGoalDockView(
                    goal: detail.goal,
                    sessionId: detail.id,
                    provider: detail.provider,
                    turns: goalTurnCount,
                    onEndGoal: onEndGoal
                )
            }
            if detail.checklist?.isVisibleInDock == true {
                SessionChecklistDockView(checklist: detail.checklist, sessionId: detail.id, isWorking: state == .working)
            }
            if shouldExpand || evidenceDisclosure || noticeIsVisible {
                evidenceContext(state: state)
                    .transition(.identity)
            }
        }
    }
    private func hostUpdateLine(_ presentation: HostUpdatePresentation) -> some View {
        let headline: String
        let detail: String?
        let symbol: String
        let color: Color
        switch presentation {
        case .updating:
            headline = HostLinkCopy.updatingDock
            detail = nil
            symbol = "arrow.triangle.2.circlepath"
            color = Ember.textSecondary
        case .slowUpdate(let elapsed):
            headline = HostLinkCopy.slowUpdateHeadline
            detail = "\(elapsed) elapsed"
            symbol = "hourglass"
            color = Ember.signalAttentionText
        }
        return HStack(spacing: 7) {
            Image(systemName: symbol)
                .font(.caption2.weight(.semibold))
            VStack(alignment: .leading, spacing: 1) {
                Text(headline)
                    .font(.caption.weight(.semibold))
                if let detail {
                    Text(detail)
                        .font(.caption2)
                        .monospacedDigit()
                }
            }
            Spacer(minLength: 0)
        }
        .foregroundStyle(color)
        .frame(maxWidth: .infinity, alignment: .leading)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(detail.map { "\(headline), \($0)" } ?? headline)
        .accessibilityIdentifier("session-runtime-host-update")
    }
    private var isOpen: Bool {
        !detail.isClosed && detail.stateFacts.workingSet == "open"
    }

    private var shouldExpand: Bool {
        sessionRuntimeDockShouldExpand(detail: detail, ledger: ledger(asOf: providerEvidenceNow))
    }


    private var transportFailureVisible: Bool {
        isOpen
            && !hostUpdateIsActive
            && (hasObservedConnection || startupGraceExpired)
            && realtimeConnection != .connected
    }

    /// A stale observation carries its own clock. The server names what was
    /// last seen ("Last observed idle"); the age belongs beside it, not behind
    /// the disclosure toggle, because "how long ago" is the whole question a
    /// quiet session raises.
    private func observationAge(asOf now: Date) -> String? {
        guard let primary = detail.stateFacts.primary, primary.key == "no_recent_activity" else { return nil }
        guard let observed = primary.observedAt.flatMap(LonghouseDateParser.parse) else { return nil }
        let targetNow: Date
        if UITestHooks.holdsAmbientMotion {
            targetNow = detail.stateFacts.activityObservedAt.flatMap(LonghouseDateParser.parse)
                ?? observed
        } else {
            targetNow = now
        }
        if targetNow.timeIntervalSince(observed) > 86_400 {
            return nil
        }
        return RuntimeElapsed.ageLabel(from: observed, to: targetNow)
    }

    /// Whole-word match, so "Bash" does not count as named by "Bashful".
    static func headlineNamesTool(_ headline: String, tool: String) -> Bool {
        headline.range(of: "\\b\(NSRegularExpression.escapedPattern(for: tool))\\b", options: [.regularExpression, .caseInsensitive]) != nil
    }

    private func operationLine(for state: SessionLedgerEvidence) -> String? {
        if let tail = detail.runtimeTailLine,
           !tail.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            return state == .uncertain ? "Last observed: \(tail)" : tail
        }
        // One running call: what it is for, in the transcript's own words, as
        // web's composer leads with. Several read as the served headline's
        // count ("3 calls running"), so no single call is named.
        if state == .working,
           detail.stateFacts.activityState == "executing",
           detail.stateFacts.turn?.activeCallCount == 1,
           let lead = detail.stateFacts.turn?.leadCallHeadline?.trimmingCharacters(in: .whitespacesAndNewlines),
           !lead.isEmpty {
            return lead
        }
        // The server's normalized display label for the tool, not the raw
        // activity fact: one vocabulary with web's runtime strip.
        guard let tool = detail.runtimeDisplay.compactToolLabel,
              !tool.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            return nil
        }
        // "Using Bash" over "Tool: Bash" says the same thing twice. Keep the
        // line when the headline does not name the tool (it is then the only
        // place the tool shows).
        if state != .uncertain, Self.headlineNamesTool(headline(for: state), tool: tool) { return nil }
        return state == .uncertain ? "Last observed tool: \(tool)" : "Tool: \(tool)"
    }

    /// The connection half is exception-first and often absent, which leaves the
    /// age standing alone. That is the right emphasis for a quiet session.
    private func subline(for state: SessionLedgerEvidence, asOf now: Date) -> String? {
        let parts = [observationAge(asOf: now), connectionLabel(for: state)].compactMap { $0 }
        return parts.isEmpty ? nil : parts.joined(separator: " \u{00B7} ")
    }

    private func connectionLabel(for state: SessionLedgerEvidence) -> String? {
        guard isOpen, !hostUpdateIsActive, startupGraceExpired || hasObservedConnection else { return nil }
        switch realtimeConnection {
        case .connected:
            return nil
        case .connecting:
            return "Updates connecting"
        case .disconnected:
            return "Updates disconnected"
        }
    }

    private func headline(for state: SessionLedgerEvidence) -> String {
        switch state {
        case .uncertain:
            // The socket never produces this state any more, so the headline
            // names the fact that does: the window for the last work claim has
            // passed and nothing has replaced it.
            return "Activity uncertain"
        case .attention:
            // The server words the wait ("Needs your answer" for a question,
            // "Needs approval" for a plan or permission), one label with web.
            return detail.runtimeHeadline
        default:
            if detail.stateFacts.primary?.key == "delegated_work",
               let summary = delegationSummaryLabel {
                return summary
            }
            return detail.runtimeHeadline
        }
    }

    private func headlineColor(for state: SessionLedgerEvidence) -> Color {
        // Uncertainty reads as quiet text, not as the attention ember. The dot
        // (`style.dot`) still carries the served tone; this only stops a
        // missing observation from looking like a fault.
        if state == .uncertain { return Ember.textSecondary }
        switch style.dot {
        case .attention: return TranscriptPalette.attention
        case .live: return Ember.text
        case .idle, .dormant: return Ember.textSecondary
        }
    }


    private func evidenceContext(state: SessionLedgerEvidence) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            if noticeIsVisible, let notice = transition.notice {
                Text(notice == .finished ? "Turn finished" : "Activity evidence restored")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                    .transaction { $0.animation = nil }
            }
            if let reason = exceptionReason(state) {
                Text(reason)
                    .font(.caption)
                    // The sentence wears the state's tone: ember only when the
                    // user owns the state, secondary for a missing observation.
                    .foregroundStyle(
                        state == .attention ? TranscriptPalette.attention : Ember.textSecondary
                    )
                    .lineLimit(typeSize.isAccessibilitySize ? 3 : 2)
                    .transaction { $0.animation = nil }
            }
            if let pauseRequest = detail.activePauseRequest {
                Text(pauseRequest.canRespond ? "Answer in the session card below." : "Answer in the provider terminal.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            if evidenceDisclosure {
                HStack(spacing: 6) {
                    Image(systemName: state == .uncertain ? "questionmark.circle" : "antenna.radiowaves.left.and.right")
                        .font(.caption)
                    Text(evidenceLabel(state))
                        .font(.caption.weight(.medium))
                }
                .foregroundStyle(.secondary)
                .transaction { $0.animation = nil }
            }
            if detail.controlBlock.isFault,
               SessionComposerControlState.isVisible(for: detail),
               let message = detail.controlHealthMessage {
                Text(message)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(typeSize.isAccessibilitySize ? 3 : 2)
            }
            if detail.isTranscriptSyncing {
                Text("Transcript is catching up with the session.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(typeSize.isAccessibilitySize ? 3 : 2)
            }
            if evidenceDisclosure, let tail = detail.runtimeTailLine, !typeSize.isAccessibilitySize {
                Text(tail)
                    .font(.caption.monospaced())
                    .foregroundStyle(.tertiary)
                    .lineLimit(2)
                    .truncationMode(tail.hasPrefix("$ ") ? .tail : .head)
                    .accessibilityIdentifier("session-runtime-tail")
            }
            if evidenceDisclosure {
                capabilityChip
            }
        }
    }


    private func exceptionReason(_ state: SessionLedgerEvidence) -> String? {
        switch state {
        case .uncertain:
            // The state now has exactly two causes -- a window the reader's
            // clock retired, and a host we observed go quiet -- and each one
            // names itself. The transport is not one of them; it is on the
            // connection line.
            let hostState = detail.runtimeDisplay.hostState
            if hostState == "offline" || hostState == "stale" {
                return "The host is \(hostState). The agent may still be working."
            }
            return "No fresh provider evidence. The agent may still be working."
        case .attention:
            return detail.activePauseRequest == nil
                ? nil
                : "A command is waiting for approval. Review it before work can continue."
        default:
            return nil
        }
    }
    private func evidenceLabel(_ state: SessionLedgerEvidence) -> String {
        if let hostUpdatePresentation {
            switch hostUpdatePresentation {
            case .updating:
                return HostLinkCopy.updatingDock
            case .slowUpdate(let elapsed):
                return "\(HostLinkCopy.slowUpdateHeadline), \(elapsed) elapsed"
            }
        }
        switch realtimeConnection {
        case .connected:
            if state == .uncertain {
                return "Viewer is connected; the provider has not reported since the last observation."
            }
            return "Provider evidence is valid."
        case .connecting:
            return startupGraceExpired || hasObservedConnection ? "Updates connecting" : "Checking for updates…"
        case .disconnected:
            if !startupGraceExpired && !hasObservedConnection {
                return "Checking for updates…"
            }
            if state == .uncertain {
                return "Updates are unavailable; the agent may still be working."
            }
            return "Updates disconnected"
        }
    }
    private func providerStartingLine(_ label: String) -> some View {
        Text(label)
            .font(.subheadline.weight(.semibold))
            .foregroundStyle(.primary)
            .lineLimit(typeSize.isAccessibilitySize ? 2 : 1)
            .frame(maxWidth: .infinity, alignment: .leading)
            .accessibilityIdentifier("session-provider-starting")
    }

    private var launchSetupLine: some View {
        VStack(alignment: .leading, spacing: 3) {
            HStack(spacing: 8) {
                Text(detail.launchSetupStatusLabel)
                    .font(.subheadline.weight(.semibold))
                    .foregroundStyle(.primary)
                    .lineLimit(typeSize.isAccessibilitySize ? 2 : 1)
                    .frame(maxWidth: .infinity, alignment: .leading)
                if isOpen {
                    Button {
                        evidenceDisclosure.toggle()
                    } label: {
                        Image(systemName: evidenceDisclosure ? "chevron.up" : "info.circle")
                            .font(.caption.weight(.semibold))
                            .frame(width: 44, height: 44)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .foregroundStyle(.secondary)
                    .accessibilityLabel(evidenceDisclosure ? "Hide status evidence" : "Show status evidence")
                    .accessibilityIdentifier("session-runtime-evidence-toggle")
                }
            }
            if evidenceDisclosure {
                evidenceContext(state: ledger(asOf: evidenceNow))
            }
        }
    }

    // Executing: a precise count while server evidence is valid. Once it
    // expires, the count freezes rather than following a wall-clock timer.
    private func boundedElapsedEnd(start: Date, validUntil: Date?, candidateNow: Date) -> Date? {
        let validBounded = RuntimeElapsed.observedEnd(validUntil: validUntil, now: candidateNow)
        let staleObserved = detail.stateFacts.activityObservedAt.flatMap(LonghouseDateParser.parse)
            ?? detail.lastActivityAt.flatMap(LonghouseDateParser.parse)
        let shouldClampToObserved = UITestHooks.holdsAmbientMotion
            || (realtimeConnection == .disconnected && validUntil.map { candidateNow > $0 } == true)
        let end = (shouldClampToObserved ? staleObserved.map { min(validBounded, $0) } : nil) ?? validBounded
        if end.timeIntervalSince(start) > 86_400 {
            if let fallback = staleObserved, fallback >= start, fallback.timeIntervalSince(start) <= 86_400 {
                return fallback
            }
            return nil
        }
        return end
    }

    @ViewBuilder
    private func elapsed(asOf now: Date, state: SessionLedgerEvidence) -> some View {
        if state == .quiet, detail.stateFacts.lastResultAt != nil, let lastTurn = detail.lastTurn {
            elapsedText(
                RuntimeElapsed.label(seconds: Double(lastTurn.durationMs) / 1000, precise: true),
                state: state
            )
        } else if state == .working, let start = elapsedStart {
            let validUntil = detail.stateFacts.activityValidUntil.flatMap(LonghouseDateParser.parse)
            if reduceMotion || UITestHooks.holdsAmbientMotion || hostUpdateIsActive {
                if let end = boundedElapsedEnd(start: start, validUntil: validUntil, candidateNow: now) {
                    elapsedText(RuntimeElapsed.label(from: start, to: end, precise: true), state: state)
                }
            } else {
                SwiftUI.TimelineView(.periodic(from: .now, by: 1)) { context in
                    if let end = boundedElapsedEnd(start: start, validUntil: validUntil, candidateNow: context.date) {
                        elapsedText(RuntimeElapsed.label(from: start, to: end, precise: true), state: state)
                    }
                }
            }
        }
    }

    private func elapsedText(_ label: String, state: SessionLedgerEvidence) -> some View {
        NixieReadout(text: label, live: isExecuting)
            .lineLimit(1)
            .accessibilityIdentifier("session-runtime-elapsed")
    }

    @ViewBuilder
    private var capabilityChip: some View {
        if style.capability != .live, let label = detail.runtimeCapabilityLabel {
            Text(label)
                .font(.caption2.weight(.medium))
                .lineLimit(1)
                .padding(.horizontal, 8)
                .padding(.vertical, 3)
                .foregroundStyle(style.capability == .warning ? TranscriptPalette.attention : Ember.textSecondary)
                .background(
                    Capsule(style: .continuous).strokeBorder(
                        style.capability == .warning
                            ? TranscriptPalette.attention.opacity(0.4)
                            : Ember.border,
                        lineWidth: 0.75
                    )
                )
                .accessibilityIdentifier("session-runtime-capability")
        }
    }

    private var accessibilityLabel: String {
        let state = ledger(asOf: providerEvidenceNow)
        if detail.canDraftBeforeSendReady { return detail.launchSetupStatusLabel }
        var parts = [headline(for: state)]
        if let update = hostUpdatePresentation {
            switch update {
            case .updating:
                parts.append(HostLinkCopy.updatingDock)
            case .slowUpdate(let elapsed):
                parts.append("\(HostLinkCopy.slowUpdateHeadline), \(elapsed) elapsed")
            }
        }
        if let age = observationAge(asOf: providerEvidenceNow) { parts.append(age) }
        if state == .working, let start = elapsedStart {
            let end = RuntimeElapsed.observedEnd(
                validUntil: detail.stateFacts.activityValidUntil.flatMap(LonghouseDateParser.parse),
                now: providerEvidenceNow
            )
            parts.append(RuntimeElapsed.label(from: start, to: end, precise: true))
        } else if state == .quiet, detail.stateFacts.lastResultAt != nil, let lastTurn = detail.lastTurn {
            parts.append(RuntimeElapsed.label(seconds: Double(lastTurn.durationMs) / 1000, precise: true))
        }
        if let detailLabel = operationLine(for: state) { parts.append(detailLabel) }
        if !usesPrimaryDelegationHeadline(for: state), let backgroundSummary = delegationSummaryLabel { parts.append(backgroundSummary) }
        if style.capability != .live, let label = detail.runtimeCapabilityLabel { parts.append(label) }
        if evidenceDisclosure || state == .uncertain || transportFailureVisible {
            parts.append(evidenceLabel(state))
        }
        if noticeIsVisible, let notice = transition.notice {
            parts.append(notice == .finished ? "Turn finished" : "Activity evidence restored")
        }
        return parts.joined(separator: ", ")
    }
}

/// Whether a session's background work shows a summary line, what it says, and whether
/// that line stands in for the session's own headline. Kept out of the view so it is
/// tested directly (SessionDelegationSummaryTests) against the fixtures the UI tests open.
struct SessionDelegationSummary {
    enum Presentation {
        case absent
        case unknown
        case known(SessionDelegationFacts)

        var isUnknown: Bool {
            if case .unknown = self { return true }
            return false
        }
    }

    let presentation: Presentation
    /// The summary line, or nil when nothing about background work is shown.
    let label: String?
    /// The summary is the session's headline instead of a line under it.
    let replacesHeadline: Bool

    init(detail: SessionDetail, asOf now: Date) {
        let presentation = Self.presentation(of: detail.stateFacts.delegation, asOf: now)
        let label: String?
        switch presentation {
        case .absent:
            if let pending = detail.pendingBackgroundAgentCount, pending > 0 {
                label = "Waiting for \(pending) background \(pending == 1 ? "agent" : "agents") to finish"
            } else {
                label = nil
            }
        case .unknown:
            // A report the server already calls past its window says what it
            // last saw ("Last observed: 2 commands running"); a report that
            // only lapsed on this clock still claims to run, so it says nothing.
            if detail.stateFacts.delegation?.state.lowercased() == "unknown",
               let served = detail.stateFacts.delegation?.summary?.trimmingCharacters(in: .whitespacesAndNewlines),
               !served.isEmpty {
                label = "Background · \(served)"
            } else {
                label = "Background work status unknown"
            }
        case .known(let facts):
            label = Self.summary(for: facts)
        }
        self.presentation = presentation
        self.label = label
        if detail.activePauseRequest != nil {
            replacesHeadline = false
        } else if detail.stateFacts.primary?.key == "delegated_work" {
            replacesHeadline = true
        } else if let label,
                  detail.runtimeHeadline.trimmingCharacters(in: .whitespacesAndNewlines)
                    .caseInsensitiveCompare(label) == .orderedSame {
            replacesHeadline = true
        } else {
            replacesHeadline = false
        }
    }

    private static func presentation(of facts: SessionDelegationFacts?, asOf now: Date) -> Presentation {
        guard let facts else { return .absent }
        let state = facts.state.lowercased()
        if facts.items?.isEmpty == true {
            return .absent
        }
        if state == "unknown" {
            let hasObservation = facts.observedAt?.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty == false
            guard hasObservation else { return .absent }
        }
        guard facts.isValid(asOf: now), state != "unknown" else {
            return .unknown
        }
        return .known(facts)
    }

    private static func summary(for facts: SessionDelegationFacts) -> String? {
        // The server counts each piece of work once (a finished agent's
        // leftover command is a command, not also an agent); the local count
        // is for a report without its line.
        if let served = facts.summary?.trimmingCharacters(in: .whitespacesAndNewlines), !served.isEmpty {
            return "Background · \(served)"
        }
        if let items = facts.items {
            guard !items.isEmpty else { return facts.recentItems?.isEmpty == false ? "Recently finished background work" : nil }
            let waitingAgents = items.filter {
                SessionDelegationCategory(kind: $0.kind) == .agents && $0.status.lowercased() == "waiting"
            }.count
            return categorySummary(
                counts: items.reduce(into: [SessionDelegationCategory: Int]()) { counts, task in
                    counts[SessionDelegationCategory(kind: task.kind), default: 0] += 1
                },
                total: items.count,
                waitingAgents: waitingAgents
            )
        }
        if facts.state.lowercased() == "none" {
            return nil
        }
        guard let count = facts.count, count > 0 else {
            return "Background work reported"
        }
        let counts = (facts.kinds ?? [:]).reduce(into: [SessionDelegationCategory: Int]()) { result, pair in
            guard pair.value > 0 else { return }
            result[SessionDelegationCategory(kind: pair.key), default: 0] += pair.value
        }
        return categorySummary(counts: counts, total: count)
    }

    private static func categorySummary(
        counts: [SessionDelegationCategory: Int],
        total: Int,
        waitingAgents: Int = 0
    ) -> String {
        let order: [SessionDelegationCategory] = [.agents, .commands, .monitors, .other]
        let parts = order.compactMap { category -> String? in
            guard let count = counts[category], count > 0 else { return nil }
            let base = category.countLabel(count)
            if category == .agents, waitingAgents > 0 {
                return "\(base) (\(waitingAgents) waiting)"
            }
            return base
        }
        if parts.isEmpty {
            return "Background · \(total) \(total == 1 ? "task" : "tasks")"
        }
        return "Background · " + parts.joined(separator: " · ")
    }
}

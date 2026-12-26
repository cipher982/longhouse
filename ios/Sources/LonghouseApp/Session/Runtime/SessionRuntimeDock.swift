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

/// The dock's word for a plain working turn, or nil when the dock names the state itself.
/// Thinking, writing and which command runs are the transcript's last line (liveLine.ts);
/// repeating them here says the same thing twice on one screen. The dock has the turn's
/// clock, as web's ComposerStatusLine does.
func sessionRuntimeDockTurnLabel(detail: SessionDetail, ledger: SessionLedgerEvidence, hasClock: Bool) -> String? {
    guard ledger == .working,
          let key = detail.stateFacts.primary?.key,
          ["thinking", "executing", "compacting"].contains(key) else { return nil }
    return hasClock ? "Turn" : "Working"
}

/// The session's status around its composer. The state itself is one quiet
/// control that `content` places in the composer's toolbar; a row appears above
/// the content only while something needs saying (a stale observation, a
/// host update, the goal, the plan). Everything else is in the
/// session details sheet.
struct SessionRuntimeDock<Content: View>: View {
    let detail: SessionDetail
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
    /// The transcript lists agents at work.
    var listsAgents = false
    /// Assistant turns counted since `detail.goal?.at` began.
    var goalTurnCount: Int? = nil
    /// Sends the per-provider end-goal message/command when the user taps "End goal".
    var onEndGoal: ((String) async -> Void)? = nil
    /// MachineOfflineNotice stands where the composer was and says the machine is
    /// unreachable, so the dock does not say it a second time.
    var offlineNoticeShown = false
    /// Tapping the status opens the session details.
    var onShowDetails: () -> Void = {}
    /// Lays out the composer around the status control.
    @ViewBuilder let content: (AnyView) -> Content

    @Environment(\.dynamicTypeSize) private var typeSize
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.scenePhase) private var scenePhase
    // A streaming provider refreshes the primary label's observed_at with
    // every provisional delta. Anchor the counter on the earliest observation
    // for the current label + tool so it counts up instead of resetting.
    @State private var elapsedAnchor: ElapsedAnchor?
    @State private var evidenceNow = Date()
    @State private var delegationSheetPresented = false
    @State private var pendingChildSessionId: String?
    @State private var startupGraceExpired = false
    @State private var hasObservedConnection = false

    private var startupGrace: TimeInterval { 2 }

    private struct ElapsedAnchor: Equatable {
        let key: String
        let start: Date
    }
    @State private var transition = SessionLedgerNoticeState()
    @State private var noticeNow = Date()

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            exceptionRows(asOf: providerEvidenceNow)
            content(AnyView(statusControl(asOf: providerEvidenceNow)))
        }
        .frame(maxWidth: .infinity, alignment: .leading)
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
            guard let deadline = detail.stateFacts.workClaimValidUntil.flatMap(SessionClock.deadline) else {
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
            try? await Task.sleep(nanoseconds: UInt64(startupGrace * 1_000_000_000))
            if !Task.isCancelled {
                startupGraceExpired = true
            }
        }
        .task(id: delegationDeadlineKey) {
            evidenceNow = Date()
            guard let deadline = detail.stateFacts.delegation?.validUntil.flatMap(SessionClock.deadline) else {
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
                facts: detail.stateFacts.delegation?.besideAgents(asOf: evidenceNow),
                provider: detail.provider,
                pendingBackgroundAgentCount: delegation.hasListedAgents ? nil : detail.pendingBackgroundAgentCount,
                hasListedAgents: delegation.hasListedAgents,
                asOf: evidenceNow,
                onOpenSubagent: { childSessionId in
                    pendingChildSessionId = childSessionId
                    delegationSheetPresented = false
                }
            )
        }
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
        SessionDelegationSummary(detail: detail, listsAgents: listsAgents, asOf: evidenceNow)
    }

    /// The served label is about the agents alone ("Waiting on 2 subagents"),
    /// which the transcript's last line says.
    private var waitsOnListedAgents: Bool {
        detail.stateFacts.primary?.key == "delegated_work" && delegation.hasListedAgents
    }

    private var delegationPresentation: SessionDelegationSummary.Presentation { delegation.presentation }

    private var delegationSummaryLabel: String? { delegation.label }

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

    private var finishedNoticeIsVisible: Bool { noticeIsVisible && transition.notice == .finished }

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
        guard isOpen && detail.isSessionExecuting else { return nil }
        // Waiting on subagents is still the turn: the transcript says on whom.
        guard !detail.isWaitingOnBackgroundWork || delegation.hasListedAgents else { return nil }
        // A turn older than a day is not this turn (a resumed or quiet
        // session); fall back to the state's own start rather than a blank.
        let now = SessionClock.serverTime(Date())
        if let turnStartedAt, turnStartedAt <= now, now.timeIntervalSince(turnStartedAt) < 86_400 {
            return turnStartedAt
        }
        if let anchor = elapsedAnchor, anchor.key == elapsedAnchorKey {
            return anchor.start
        }
        return detail.activityStartedAt
    }

    private func ledger(asOf now: Date) -> SessionLedgerEvidence {
        guard isOpen else { return .quiet }
        // Viewer transport is separate from provider evidence: the toolbar's
        // icon records reconnecting without rewriting provider activity.
        return detail.ledgerEvidence(asOf: now)
    }

    // MARK: The toolbar's status

    private func statusControl(asOf now: Date) -> some View {
        let state = ledger(asOf: now)
        let summary = delegationSummaryLabel
        let summaryIsHeadline = (delegation.replacesHeadline || offlineNoticeShown) && summary != nil
            && !detail.canDraftBeforeSendReady && providerStartingLabel == nil
        return HStack(spacing: 10) {
            if summaryIsHeadline {
                backgroundButton(summary ?? "", standsAlone: true)
            } else {
                Button(action: onShowDetails) {
                    HStack(spacing: 6) {
                        statusDot(headlineTone(for: state))
                        statusText(asOf: now, state: state)
                        // An icon, not a row: a weak signal comes and goes, and must
                        // not move the text the user is typing.
                        if connectionLabel != nil {
                            Image(systemName: "wifi.slash")
                                .font(.caption2.weight(.semibold))
                                .foregroundStyle(Ember.textMuted)
                        }
                    }
                    .toolbarTarget()
                }
                .buttonStyle(.plain)
                .accessibilityLabel(accessibilityLabel)
                .accessibilityHint("Shows session details")
                .accessibilityIdentifier("session-runtime-status")
                if let summary { backgroundButton(summary, standsAlone: false) }
            }
        }
        .font(.footnote.weight(.medium))
        .foregroundStyle(Ember.textSecondary)
    }

    /// Work that outlives the turn. It says "5 running" when it is the only thing
    /// going on, and is a count beside the session's own state otherwise.
    private func backgroundButton(_ summary: String, standsAlone: Bool) -> some View {
        Button {
            delegationSheetPresented = true
        } label: {
            HStack(spacing: 5) {
                if standsAlone {
                    statusDot(delegationPresentation.isUnknown ? Ember.ash : TranscriptPalette.live)
                    Text(delegation.shortLabel ?? summary).lineLimit(1)
                } else {
                    Image(systemName: delegationPresentation.isUnknown ? "questionmark.circle" : "arrow.triangle.branch")
                        .font(.caption2.weight(.semibold))
                    if let count = delegation.count { Text("\(count)").monospacedDigit() }
                }
                Image(systemName: "chevron.right")
                    .font(.system(size: 9, weight: .semibold))
                    .foregroundStyle(Ember.textMuted)
            }
            .toolbarTarget()
        }
        .buttonStyle(.plain)
        // The session's own label only when this work is the session's headline.
        .accessibilityLabel(standsAlone && delegation.replacesHeadline ? accessibilityLabel : summary)
        .accessibilityHint("Show named background work")
        .accessibilityIdentifier("session-runtime-background-summary")
    }

    private func statusDot(_ color: Color) -> some View {
        Circle()
            .fill(color)
            .frame(width: 7, height: 7)
            .accessibilityHidden(true)
    }

    @ViewBuilder
    private func statusText(asOf now: Date, state: SessionLedgerEvidence) -> some View {
        if detail.canDraftBeforeSendReady {
            Text(detail.launchSetupStatusLabel).lineLimit(1)
        } else if let providerStartingLabel {
            Text(providerStartingLabel).lineLimit(1)
        } else if state == .working, elapsedStart != nil {
            HStack(spacing: 5) {
                // "Thinking" and the running command are the transcript's last line; only a
                // state the transcript does not show is named beside the clock.
                if turnLabel(for: state) == nil, !waitsOnListedAgents { Text(headline(for: state)).lineLimit(1) }
                turnClock(asOf: now)
            }
        } else if finishedNoticeIsVisible {
            Text("Turn finished").lineLimit(1)
        } else if let observed = observedLabel(asOf: now) {
            Text(observed).lineLimit(1)
        } else {
            Text(headline(for: state))
                .lineLimit(1)
                .foregroundStyle(state == .attention ? TranscriptPalette.attention : Ember.textSecondary)
        }
    }

    /// The server says "Last observed idle"; beside an age that is "Idle 5m ago".
    private func observedLabel(asOf now: Date) -> String? {
        guard let age = observationAge(asOf: now) else { return nil }
        let label = detail.runtimeHeadline
        let prefix = "Last observed "
        guard label.hasPrefix(prefix) else { return "\(label) \(age)" }
        let word = label.dropFirst(prefix.count)
        return word.prefix(1).uppercased() + word.dropFirst() + " \(age)"
    }

    private func headlineTone(for state: SessionLedgerEvidence) -> Color {
        if detail.canDraftBeforeSendReady || providerStartingLabel != nil { return TranscriptPalette.live }
        return state == .uncertain ? Ember.ash : style.dot.color
    }

    // MARK: Rows above the composer

    @ViewBuilder
    private func exceptionRows(asOf now: Date) -> some View {
        let state = ledger(asOf: now)
        if let hostUpdatePresentation {
            hostUpdateLine(hostUpdatePresentation)
        }
        if !detail.canDraftBeforeSendReady {
            if shouldExpand, providerStartingLabel == nil {
                if let reason = exceptionReason(state) { exceptionText(reason) }
                if detail.controlBlock.isFault,
                   SessionComposerControlState.isVisible(for: detail),
                   let message = detail.controlHealthMessage {
                    exceptionText(message)
                }
                if detail.isTranscriptSyncing {
                    exceptionText("Transcript is catching up with the session.")
                }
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
        }
    }

    private func exceptionText(_ text: String) -> some View {
        Text(text)
            .font(.caption)
            .foregroundStyle(Ember.textSecondary)
            .lineLimit(typeSize.isAccessibilitySize ? 3 : 2)
            .fixedSize(horizontal: false, vertical: true)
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
            targetNow = SessionClock.serverTime(now)
        }
        if targetNow.timeIntervalSince(observed) > 86_400 {
            return nil
        }
        return RuntimeElapsed.ageLabel(from: observed, to: targetNow)
    }

    private var connectionLabel: String? {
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
            if waitsOnListedAgents { return detail.isSessionExecuting ? "Working" : "Idle" }
            if detail.stateFacts.primary?.key == "delegated_work",
               let summary = delegationSummaryLabel {
                return summary
            }
            return turnLabel(for: state) ?? detail.runtimeHeadline
        }
    }

    private func turnLabel(for state: SessionLedgerEvidence) -> String? {
        sessionRuntimeDockTurnLabel(detail: detail, ledger: state, hasClock: elapsedStart != nil)
    }

    private func exceptionReason(_ state: SessionLedgerEvidence) -> String? {
        switch state {
        case .uncertain where offlineNoticeShown:
            return nil
        case .uncertain:
            // The state now has exactly two causes -- a window the reader's
            // clock retired, and a host we observed go quiet -- and each one
            // names itself. The transport is not one of them; it is an icon in the
            // toolbar.
            let hostState = detail.runtimeDisplay.hostState
            if hostState == "offline" || hostState == "stale" {
                return "The host is \(hostState). The agent may still be working."
            }
            return "No fresh provider evidence. The agent may still be working."
        default:
            // A question or an approval explains itself in the card below.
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
    private func turnClock(asOf now: Date) -> some View {
        if let start = elapsedStart {
            let validUntil = detail.stateFacts.workClaimValidUntil.flatMap(LonghouseDateParser.parseInternetDateTime)
            if reduceMotion || UITestHooks.holdsAmbientMotion || hostUpdateIsActive {
                clockText(start: start, validUntil: validUntil, now: now)
            } else {
                SwiftUI.TimelineView(.periodic(from: .now, by: 1)) { context in
                    clockText(start: start, validUntil: validUntil, now: context.date)
                }
            }
        }
    }

    @ViewBuilder
    private func clockText(start: Date, validUntil: Date?, now: Date) -> some View {
        if let end = boundedElapsedEnd(start: start, validUntil: validUntil, candidateNow: SessionClock.serverTime(now)) {
            Text(RuntimeElapsed.clock(from: start, to: end))
                .font(.footnote.weight(.semibold))
                .monospacedDigit()
                .foregroundStyle(Ember.nixie)
                .fixedSize()
                .accessibilityIdentifier("session-runtime-elapsed")
        }
    }

    private var accessibilityLabel: String {
        let state = ledger(asOf: providerEvidenceNow)
        if detail.canDraftBeforeSendReady { return detail.launchSetupStatusLabel }
        if let providerStartingLabel { return providerStartingLabel }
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
                validUntil: detail.stateFacts.workClaimValidUntil.flatMap(LonghouseDateParser.parseInternetDateTime),
                now: SessionClock.serverTime(providerEvidenceNow)
            )
            parts.append(RuntimeElapsed.label(from: start, to: end, precise: true))
        } else if state == .quiet, detail.stateFacts.lastResultAt != nil, let lastTurn = detail.lastTurn, lastTurn.durationMs >= 1_000 {
            parts.append(RuntimeElapsed.label(seconds: Double(lastTurn.durationMs) / 1000, precise: true))
        }
        if state == .uncertain || transportFailureVisible {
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
    /// The summary is the session's headline instead of a count beside it.
    let replacesHeadline: Bool
    /// Pieces of work going on now; nil when that is not known.
    let count: Int?
    /// Subagents run too. The transcript lists them under its last line, so
    /// nothing here counts them.
    let hasListedAgents: Bool
    /// The summary in the width of a toolbar: "5 running".
    var shortLabel: String? {
        guard label != nil else { return nil }
        if presentation.isUnknown { return "Background unknown" }
        guard let count, count > 0 else { return "Background work" }
        return "\(count) running"
    }

    /// `listsAgents`: the roster names agents at work, which a bare count
    /// (`pendingBackgroundAgentCount`) would only repeat.
    init(detail: SessionDetail, listsAgents: Bool = false, asOf now: Date) {
        let reported = detail.stateFacts.delegation
        let facts = reported?.besideAgents(asOf: now)
        hasListedAgents = listsAgents || facts != reported
        let pendingAgents = hasListedAgents ? nil : detail.pendingBackgroundAgentCount
        let presentation = Self.presentation(of: facts, asOf: now)
        let label: String?
        switch presentation {
        case .absent:
            if let pending = pendingAgents, pending > 0 {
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
        switch presentation {
        case .absent: count = pendingAgents.flatMap { $0 > 0 ? $0 : nil }
        case .unknown: count = nil
        case .known(let facts): count = facts.items?.count ?? facts.count
        }
        if detail.activePauseRequest != nil {
            replacesHeadline = false
        } else if detail.stateFacts.primary?.key == "delegated_work", !hasListedAgents {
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

extension View {
    /// A 44-point touch target in a 34-point toolbar row.
    func toolbarTarget() -> some View {
        frame(minWidth: 34, minHeight: 44)
            .contentShape(Rectangle())
            .padding(.vertical, -5)
    }
}

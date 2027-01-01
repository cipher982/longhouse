import Foundation
import SwiftUI

/// The subset of the server capability projection the app actually consults.
/// The response carries more fields; add one here when a screen reads it.
struct SessionCapabilities: Codable, Sendable {
    let canFollowUp: Bool?
    let canSteerActiveTurn: Bool?
    let defaultInputIntent: String?
    let composerPlaceholder: String?
    let targetMachineName: String?
    let targetMachineOnline: Bool?
    let continuationEscalatesApproval: Bool?
    /// The server's sentence for why sending is unavailable
    /// (`_control_unavailable_sentence`). Rendered verbatim.
    let composerDisabledReason: String?
    let attachImages: Bool?

    init(
        canFollowUp: Bool? = nil,
        canSteerActiveTurn: Bool? = nil,
        defaultInputIntent: String? = nil,
        composerPlaceholder: String? = nil,
        targetMachineName: String? = nil,
        targetMachineOnline: Bool? = nil,
        continuationEscalatesApproval: Bool? = nil,
        composerDisabledReason: String? = nil,
        attachImages: Bool? = nil
    ) {
        self.canFollowUp = canFollowUp
        self.canSteerActiveTurn = canSteerActiveTurn
        self.defaultInputIntent = defaultInputIntent
        self.composerPlaceholder = composerPlaceholder
        self.targetMachineName = targetMachineName
        self.targetMachineOnline = targetMachineOnline
        self.continuationEscalatesApproval = continuationEscalatesApproval
        self.composerDisabledReason = composerDisabledReason
        self.attachImages = attachImages
    }
}


struct SessionDetail: Codable, Identifiable, Sendable {
    let id: String
    let title: String?
    let provider: String
    let project: String?
    let cwd: String?
    let gitBranch: String?
    let summary: String?
    let summaryTitle: String?
    let presenceState: String?
    let presenceTool: String?
    let status: String?
    let lastActivityAt: String?
    let displayPhase: String?
    let activeTool: String?
    let homeLabel: String?
    let originLabel: String?
    let capabilities: SessionCapabilities
    let runtimeDisplay: SessionRuntimeDisplay
    @DefaultUnknownSessionStateFacts var stateFacts: SessionStateFacts
    var transcriptPreview: SessionTranscriptPreview? = nil
    /// Registered machine id the session runs on; the header's host name.
    var deviceId: String? = nil
    /// Canonical origin. `console` sessions run as Console turns, which is
    /// what lets images queue behind a running turn.
    var originKind: String? = nil
    /// Longhouse sends for this session, newest first, each carrying the durable
    /// event it became once ingest linked it. Clients resolve optimistic rows by
    /// this identity, whether or not that event is on the page they loaded.
    var inputReceipts: [SessionInputReceipt]? = nil
    /// The most recent turn the provider reported as finished.
    var lastTurn: SessionLastTurn? = nil
    /// The provider's latest away recap, when it wrote one.
    var recap: SessionRecap? = nil
    /// Host machine transcript-sync fault when output may lag live activity.
    var syncWarning: SessionSyncWarning? = nil
    /// Current agent-maintained task checklist projected from transcript facts.
    var checklist: SessionChecklist? = nil
    /// Active goal the provider is working toward (`/goal` mode); nil when none is active.
    var goal: SessionGoal? = nil
    /// The model/context line from the provider's last model response (step).
    var usageLatest: SessionUsageLatest? = nil
    /// Selected model for new per-turn inputs. This is distinct from
    /// ``usageLatest``, which describes the provider's last completed turn.
    var selectedModel: String? = nil
    /// Selected reasoning effort for new per-turn inputs.
    var selectedEffort: String? = nil
    var permissionMode: String? = nil
    var providerTitle: String? = nil
    var worktree: SessionWorktree? = nil
    var sessionCrons: [SessionCron]? = nil
    var pendingBackgroundAgentCount: Int? = nil
    var continuedFromSessionId: String? = nil
    var continuationKind: String? = nil
    var threadHeadSessionId: String? = nil
    /// Server-written warning: the session's machine reports its provider
    /// signed out. Advice from the machine's last report; sending stays allowed.
    var providerSignInNotice: String? = nil

    /// The server's `timeline_title`, carried in `title` by the API adapter.
    var displayTitle: String {
        let trimmed = title?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        if !trimmed.isEmpty, trimmed != "Untitled session" {
            return trimmed
        }
        let fallbackProviderTitle = providerTitle?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        if !fallbackProviderTitle.isEmpty {
            return fallbackProviderTitle
        }
        return trimmed.isEmpty ? "Untitled session" : trimmed
    }

    var isClosed: Bool { stateFacts.dispositionState == "closed" }
    var activePauseRequest: SessionPauseRequest? {
        guard !isClosed,
              stateFacts.hasAnswerablePendingInteraction,
              let request = runtimeDisplay.pauseRequest,
              request.isPending,
              request.canRespond else {
            return nil
        }
        return request
    }

    /// A served question or approval whose pause request has not loaded.
    /// A raw provider block is not one: the server mints no headline for it.
    var shouldShowAttentionFallback: Bool {
        guard !isClosed, activePauseRequest == nil else { return false }
        return stateFacts.hasAnswerablePendingInteraction
    }

    var canSendLive: Bool {
        if isClosed { return false }
        if stateFacts.sendInput.isAvailable { return true }
        if stateFacts.startTurn?.isAvailable == true { return true }
        return false
    }

    var sendsViaConsole: Bool {
        stateFacts.mode == "console"
            || (!stateFacts.sendInput.isAvailable && stateFacts.startTurn?.isAvailable == true)
    }

    var targetMachineName: String? {
        for candidate in [capabilities.targetMachineName, homeLabel, deviceId] {
            let trimmed = candidate?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            if !trimmed.isEmpty { return trimmed }
        }
        return nil
    }

    var targetMachineOnline: Bool? {
        capabilities.targetMachineOnline
    }

    var continuationEscalatesApproval: Bool {
        canSendLive && capabilities.continuationEscalatesApproval == true
    }

    /// The archive is still converging with a live/catalog session. This is a
    /// distinct transcript state: an empty projection here is not evidence that
    /// the session has never produced messages.
    var isTranscriptSyncing: Bool {
        stateFacts.transcriptConvergence == "lagging"
    }

    var canDraftBeforeSendReady: Bool {
        guard !isClosed, !canSendLive else { return false }
        guard stateFacts.controlOwnership == "owned" else { return false }
        return stateFacts.launchState == "pending" || stateFacts.launchState == "dispatched"
    }

    /// Image support is derived from the provider/mode capability table on
    /// the server and is only enabled when the current send action is ready.
    var attachImagesEnabled: Bool {
        canSendLive && (capabilities.attachImages ?? false)
    }

    var canFollowUp: Bool {
        capabilities.canFollowUp ?? false
    }

    var canSteerActiveTurn: Bool {
        capabilities.canSteerActiveTurn ?? false
    }

    /// Why Longhouse cannot send into this session right now, as an observation
    /// rather than one collapsed "offline" guess. Helm and Console block for
    /// different reasons, and only some of them are faults the user can act on:
    /// a finished Console run on a machine that advertises no turn adapter is
    /// ordinary, while an unreachable machine is an outage. Collapsing the two
    /// produced an orange "Control degraded / until the host reconnects" on a
    /// session whose host was connected the whole time.
    enum ControlBlock: Equatable {
        case none
        case closed
        case launching
        /// The machine running this session is unreachable.
        case machineOffline
        /// Its connection dropped less than two minutes ago and is expected
        /// back. Nothing to do, and nothing may move to another machine yet.
        case machineReconnecting
        /// Helm holds a control lease and it is not answering.
        case controlUnhealthy
        /// Control evidence expired; Longhouse does not know.
        case controlUnknown
        /// Console: the machine is reachable but advertises no turn adapter.
        case noTurnPath
        /// Console: no machine + working directory recorded to run in.
        case noExecutionTarget
        /// Console: blocked for a reason this build does not have copy for.
        case consoleUnavailable
        /// Helm: not attached, but the control plane can be reattached.
        case reattachable
        /// Helm: the control path is closed and there is nothing to reattach.
        case controlClosed
        /// Owned, reachable, but this control path never accepts typed input.
        case readOnly
        /// Not owned by Longhouse at all.
        case imported
        /// Helm: the provider run finished. Not a fault — Resume is the step.
        case runEnded

        /// Only an outage earns the loud treatment. Everything else is a
        /// capability statement, not an alarm.
        var isFault: Bool {
            switch self {
            case .machineOffline, .controlUnhealthy, .controlUnknown:
                return true
            default:
                return false
            }
        }
    }

    var controlBlock: ControlBlock {
        if canSendLive { return .none }
        if isClosed { return .closed }
        if stateFacts.launchState == "pending" || stateFacts.launchState == "dispatched" { return .launching }
        if stateFacts.controlOwnership != "owned" { return .imported }
        if stateFacts.mode == "console" {
            switch stateFacts.startTurn?.reason {
            case "machine_offline": return .machineOffline
            case "machine_reconnecting": return .machineReconnecting
            case "adapter_unavailable": return .noTurnPath
            case "execution_target_missing", "native_thread_missing": return .noExecutionTarget
            // Never .readOnly: Console has no typed-input path to be read-only
            // about, and the server declines to label an unrecognized blocker
            // rather than guessing. Match that instead of inventing a claim.
            default: return .consoleUnavailable
            }
        }
        // An ended Helm run is not a control fault. Ending the run clears the
        // durable run id, which by design rejects every run-bound control head,
        // so control reads owned/unknown and this fell through to
        // `.controlUnknown` — a fault, with the orange triangle — for the
        // ordinary act of exiting a terminal.
        //
        // Machine reachability wins: it decides whether Resume can run at all.
        // An ended run then outranks reattach, because reattach eligibility is
        // projected from a durable connection row that does not consult the run
        // — a stale row would otherwise offer "Reattach" for a run that is over.
        // This is the same order the server uses in
        // `_control_unavailable_sentence`.
        if runtimeDisplay.hostState == "offline" { return .machineOffline }
        if runtimeDisplay.hostState == "reconnecting" { return .machineReconnecting }
        if stateFacts.mode == "helm" && stateFacts.runLifecycle == "ended" { return .runEnded }
        if stateFacts.reattach.isAvailable { return .reattachable }
        switch stateFacts.controlConnection {
        case "degraded": return .controlUnhealthy
        case "disconnected": return .controlClosed
        case "unknown": return .controlUnknown
        default: return .readOnly
        }
    }

    var isControlOffline: Bool { controlBlock.isFault }

    var isReadOnly: Bool {
        !canSendLive && !isControlOffline
    }

    var runtimePhaseState: String { stateFacts.activityState }

    var runtimePhaseLabel: String { stateFacts.primary?.label ?? "" }

    /// The server owns this sentence and its precedence (closed, unreachable
    /// machine, ended run, Console blockers, reattach, connection). Only a
    /// launch still in flight keeps local copy: the composer can draft then.
    var controlHealthMessage: String? {
        switch controlBlock {
        case .none:
            return nil
        case .launching:
            return "Session is still starting."
        default:
            if let reason = capabilities.composerDisabledReason?.trimmingCharacters(in: .whitespacesAndNewlines),
               !reason.isEmpty {
                return reason
            }
            return "Longhouse can't send to this session right now."
        }
    }

    var controlBlockIcon: String {
        switch controlBlock {
        case .machineOffline: return "wifi.slash"
        case .machineReconnecting: return "arrow.triangle.2.circlepath"
        case .controlUnhealthy, .controlUnknown: return "exclamationmark.triangle"
        case .closed: return "archivebox"
        case .launching: return "hourglass"
        case .noTurnPath, .noExecutionTarget, .consoleUnavailable: return "nosign"
        case .reattachable: return "arrow.triangle.2.circlepath"
        case .runEnded: return "flag.checkered"
        case .controlClosed: return "bolt.slash"
        default: return "eye"
        }
    }

    /// Nil when the contract declined to emit an access label. The server drops
    /// it when the primary label already carries the whole story — a closed
    /// Console session, say — and falling back to "Read only" there put a chip
    /// beside "Closed" that claimed something the server deliberately refused
    /// to claim.
    var runtimeCapabilityLabel: String? {
        if let label = stateFacts.access?.label.trimmingCharacters(in: .whitespacesAndNewlines), !label.isEmpty {
            return label
        }
        if stateFacts.launchState == "pending" || stateFacts.launchState == "dispatched" {
            return "Launching"
        }
        if isControlOffline { return "Control offline" }
        return nil
    }

    var runtimeCapabilityTone: String {
        if canSendLive { return "success" }
        if isControlOffline { return "warning" }
        return "neutral"
    }

    var composerPlaceholder: String {
        guard let placeholder = capabilities.composerPlaceholder?.trimmingCharacters(in: .whitespacesAndNewlines),
              !placeholder.isEmpty else {
            return "Message"
        }
        return placeholder
    }

    /// The served state in a word or two, or the neutral unknown label when the server
    /// deliberately makes no runtime claim (a session with no run and no
    /// applicable launch/ready/interaction state). An empty headline rendered a
    /// blank status row, which is the one thing "unknown is information" cannot
    /// mean. Which call is running is the transcript's to say.
    var runtimeHeadline: String {
        let label = (stateFacts.primary?.mainLabel ?? stateFacts.primary?.label)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        return label.isEmpty ? "Activity unknown" : label
    }

    var runtimeDetail: String? {
        guard let detail = stateFacts.transcript?.label.trimmingCharacters(in: .whitespacesAndNewlines), !detail.isEmpty else {
            return nil
        }
        return detail
    }

    var launchSetupStatusLabel: String {
        let fallback = "Setting up \(ProviderBrands.displayName(provider, fallback: "session"))"
        guard canDraftBeforeSendReady else { return fallback }
        if stateFacts.launchState == "pending" || stateFacts.launchState == "dispatched" {
            return fallback
        }
        guard var message = controlHealthMessage?.trimmingCharacters(in: .whitespacesAndNewlines),
              !message.isEmpty else {
            return fallback
        }
        while message.last == "." {
            message.removeLast()
        }
        return message.isEmpty ? fallback : message
    }

    var runtimeTone: String { stateFacts.primary?.tone ?? "inactive" }

    var isSessionExecuting: Bool {
        ["thinking", "executing"].contains(stateFacts.activityState)
    }

    /// The provider holds its turn open while the loop waits on background
    /// work it started. It still reports thinking, but no turn is running:
    /// the served label ("Waiting on 2 commands") says what it waits on.
    var isWaitingOnBackgroundWork: Bool {
        isSessionExecuting && stateFacts.primary?.key == "delegated_work"
    }

    /// The provider said it started compacting its context. It still reports
    /// thinking; the served label ("Compacting context") says what the
    /// silence is, and the last tool call is not what is happening now.
    var isCompactingContext: Bool {
        isSessionExecuting && stateFacts.primary?.key == "compacting"
    }

    func replacingTranscriptPreview(_ transcriptPreview: SessionTranscriptPreview?) -> SessionDetail {
        var copy = self
        copy.transcriptPreview = transcriptPreview
        return copy
    }

    /// Detail and tail endpoints share the session identity but may carry
    /// different optional enrichments. A newer response can update state
    /// without proving that an absent optional field means "delete" — retain
    /// same-run enrichment only; unknown run identity never resurrects it.
    func preservingOptionalEnrichment(from previous: SessionDetail) -> SessionDetail {
        var copy = self
        copy.transcriptPreview = transcriptPreview ?? previous.transcriptPreview
        copy.deviceId = deviceId ?? previous.deviceId
        copy.inputReceipts = inputReceipts ?? previous.inputReceipts
        copy.lastTurn = lastTurn ?? previous.lastTurn
        copy.recap = recap ?? previous.recap
        copy.checklist = checklist ?? previous.checklist
        copy.usageLatest = usageLatest ?? previous.usageLatest
        // selectedModel and selectedEffort are authoritative per response
        // (explicit JSON null means cleared to CLI default), so never coalesce
        // stale values from a prior snapshot.
        copy.permissionMode = permissionMode ?? previous.permissionMode
        copy.providerTitle = providerTitle ?? previous.providerTitle
        copy.worktree = worktree ?? previous.worktree
        copy.sessionCrons = sessionCrons ?? previous.sessionCrons
        copy.pendingBackgroundAgentCount = pendingBackgroundAgentCount ?? previous.pendingBackgroundAgentCount
        if stateFacts.delegation == nil,
           let runId = stateFacts.runId,
           previous.stateFacts.runId == runId {
            copy.stateFacts.delegation = previous.stateFacts.delegation
        }
        return copy
    }

    /// A pushed `state_delta` sends null for the fields only a workspace read
    /// fills, so null there means "not sent". Without this the goal chip and the
    /// sync banner leave on every frame and return on the next read.
    func fillingStreamPlaceholders(from previous: SessionDetail) -> SessionDetail {
        var copy = preservingOptionalEnrichment(from: previous)
        copy.goal = goal ?? previous.goal
        copy.syncWarning = syncWarning ?? previous.syncWarning
        return copy
    }

    /// The permission mode worth showing. Bypass is how every session runs, so
    /// saying it tells the user nothing; the launch record and Claude spell it
    /// differently.
    var permissionModeNotice: String? {
        guard let raw = permissionMode?.trimmingCharacters(in: .whitespacesAndNewlines) else { return nil }
        switch raw {
        case "", "default", "bypass", "bypassPermissions": return nil
        case "acceptEdits": return "accept edits"
        case "dontAsk": return "don't ask"
        case "plan": return "plan mode"
        default: return raw
        }
    }

    var withoutTranscriptPreview: SessionDetail {
        replacingTranscriptPreview(nil)
    }
}

extension SessionDetail {
    /// The session-level presentation verdict, plus a host observation
    /// that may retract a work claim whose owning window has not expired.
    ///
    /// A host we positively observed offline outranks a work claim, but
    /// it may never *add* an alarm: an idle session stays idle rather than
    /// reading "Activity uncertain" because the laptop is asleep. The warm
    /// escalation for an unreachable machine belongs to the control/access
    /// surface, which is the one that owns the action.
    func ledgerEvidence(asOf now: Date = Date()) -> SessionLedgerEvidence {
        guard !isClosed else { return .quiet }
        let base = stateFacts.ledgerEvidence(
            hasPendingInteraction: activePauseRequest?.canRespond == true,
            asOf: now
        )
        if base == .working, runtimeDisplay.hostState == "offline" {
            return .uncertain
        }
        return base
    }
}


/// The provider's own catch-up note, written while the user was away.
struct SessionRecap: Codable, Hashable, Sendable {
    let text: String
    let at: String
}

/// Host machine transcript-sync warning surfaced when live activity outpaces shipping.
struct SessionSyncWarning: Codable, Hashable, Sendable {
    let status: String
    let deviceId: String
    let headline: String
    let detail: String?
}

struct SessionChecklistCounts: Codable, Hashable, Sendable {
    let total: Int
    let done: Int
    let inProgress: Int
}

struct SessionChecklistItem: Codable, Hashable, Sendable {
    enum NormalizedStatus: Sendable {
        case pending
        case inProgress
        case completed
        case skipped
        case failed
        case unknown
    }

    let id: String?
    let title: String
    let status: String
    let activeTitle: String?
    let group: String?

    var displayTitle: String {
        if normalizedStatus == .inProgress,
           let active = activeTitle?.trimmingCharacters(in: .whitespacesAndNewlines), !active.isEmpty {
            return active
        }
        return title
    }

    var normalizedStatus: NormalizedStatus {
        switch status.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() {
        case "completed", "done", "complete": return .completed
        case "in_progress", "in-progress", "running", "active": return .inProgress
        case "pending", "todo", "not_started", "queued": return .pending
        case "skipped", "cancelled", "canceled", "abandoned": return .skipped
        case "failed", "error": return .failed
        default: return .unknown
        }
    }
}

struct SessionChecklist: Codable, Hashable, Sendable {
    let items: [SessionChecklistItem]
    let counts: SessionChecklistCounts
    let currentTitle: String?
    let updatedAt: String
    let providerTool: String?
    let explanation: String?
    let truncated: Bool
    let state: String

    var isComplete: Bool { state == "complete" }
    var isStale: Bool { state == "stale" }
    var isVisibleInDock: Bool { !isStale && !items.isEmpty }

    /// "2 of 5 done", or "All 5 done" once the plan is complete. In-progress
    /// steps never count as done.
    var progressLabel: String {
        let total = counts.total > 0 ? counts.total : items.count
        return isComplete ? "All \(total) done" : "\(counts.done) of \(total) done"
    }

    var runningItems: [SessionChecklistItem] {
        items.filter { $0.normalizedStatus == .inProgress }
    }

    /// The step being worked on: the first in-progress one, else the provider's current title.
    var currentLabel: String? {
        if isComplete { return nil }
        if let first = runningItems.first { return first.displayTitle }
        let trimmed = currentTitle?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        return trimmed.isEmpty ? nil : trimmed
    }

    /// In-progress steps beyond the one `currentLabel` names.
    var additionalRunningCount: Int {
        isComplete ? 0 : max(0, runningItems.count - 1)
    }
}

/// The provider's last model response (step) as the server words it:
/// "opus 5 · high · 501k ctx". Rendered verbatim so iOS and web cannot drift.
struct SessionWorktree: Codable, Hashable, Sendable {
    let name: String?
    let branch: String?
    let path: String?
    let originalCwd: String?
    let originalBranch: String?
}

struct SessionCron: Codable, Hashable, Sendable, Identifiable {
    let id: String
    let schedule: String
    let recurring: Bool?
    let prompt: String?
}

struct SessionRateLimit: Codable, Hashable, Sendable {
    let kind: String
    let percentUsed: Double?
    let resetsAt: String?
}

struct SessionUsageLatest: Codable, Hashable, Sendable {
    let label: String
    var model: String? = nil
    var effort: String? = nil
    var contextTokens: Int? = nil
    var contextWindow: Int? = nil
    var contextWindowSource: String? = nil
    var outputTokens: Int? = nil
    var thinkingTokens: Int? = nil
    var usedPercent: Double? = nil
    var costUsd: Double? = nil
    var cumulativeDurationMs: Int? = nil
    var rateLimits: [SessionRateLimit]? = nil
    var at: String? = nil

    init(
        label: String,
        model: String? = nil,
        effort: String? = nil,
        contextTokens: Int? = nil,
        contextWindow: Int? = nil,
        contextWindowSource: String? = nil,
        outputTokens: Int? = nil,
        thinkingTokens: Int? = nil,
        usedPercent: Double? = nil,
        costUsd: Double? = nil,
        cumulativeDurationMs: Int? = nil,
        rateLimits: [SessionRateLimit]? = nil,
        at: String? = nil
    ) {
        self.label = label
        self.model = model
        self.effort = effort
        self.contextTokens = contextTokens
        self.contextWindow = contextWindow
        self.contextWindowSource = contextWindowSource
        self.outputTokens = outputTokens
        self.thinkingTokens = thinkingTokens
        self.usedPercent = usedPercent
        self.costUsd = costUsd
        self.cumulativeDurationMs = cumulativeDurationMs
        self.rateLimits = rateLimits
        self.at = at
    }
}

extension SessionUsageLatest {
    var formattedCost: String? {
        guard let costUsd, costUsd.isFinite, costUsd > 0 else { return nil }
        if costUsd >= 1.0 {
            return String(format: "$%.2f", costUsd)
        }
        return String(format: "$%.3f", costUsd)
    }

    var formattedCumulativeDuration: String? {
        guard let cumulativeDurationMs, cumulativeDurationMs > 0 else { return nil }
        let totalSeconds = max(0, cumulativeDurationMs / 1000)
        let hours = totalSeconds / 3600
        let minutes = (totalSeconds % 3600) / 60
        let seconds = totalSeconds % 60
        if hours > 0 { return minutes > 0 ? "\(hours)h \(minutes)m" : "\(hours)h" }
        if minutes > 0 { return seconds > 0 ? "\(minutes)m \(seconds)s" : "\(minutes)m" }
        return "\(seconds)s"
    }

    /// Whole percent of the context window in use.
    var contextPercent: Int? {
        guard let usedPercent, usedPercent.isFinite, (contextWindow ?? 0) > 0 else { return nil }
        return Int(usedPercent.rounded())
    }

    /// "5h 84%": the fullest rate limit, once it is close enough to matter.
    var highestPressingLimit: String? {
        let pressing = (rateLimits ?? []).filter { ($0.percentUsed ?? 0) >= 75 }
        guard let limit = pressing.max(by: { ($0.percentUsed ?? 0) < ($1.percentUsed ?? 0) }),
              let used = limit.percentUsed else { return nil }
        return "\(limit.kind) \(Int(used.rounded()))%"
    }

    var formattedContextPercentOfWindow: String? {
        guard let usedPercent, usedPercent.isFinite else { return nil }
        let rounded = Int(usedPercent.rounded())
        if let contextWindow, contextWindow > 0 {
            let windowLabel: String
            if contextWindow >= 1_000_000 {
                let m = Double(contextWindow) / 1_000_000.0
                windowLabel = String(format: "%.1fM", m)
            } else {
                windowLabel = "\(max(1, contextWindow / 1000))k"
            }
            return "\(rounded)% of \(windowLabel)"
        }
        return "\(rounded)%"
    }
}

/// The most recent turn the provider reported as finished, for the session chrome.
struct SessionLastTurn: Codable, Hashable, Sendable {
    let durationMs: Int
    let endedAt: String
    let eventId: String?
    var outcome: String? = nil
}

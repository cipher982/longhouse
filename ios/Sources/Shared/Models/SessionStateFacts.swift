import Foundation
import SwiftUI

struct SessionStateLabel: Hashable, Codable, Sendable {
    let key: String
    let label: String
    let tone: String
    let observedAt: String?
    /// The state in a word or two ("Working"), without which tool or how many;
    /// nil on older servers and caches.
    var mainLabel: String? = nil
}

struct SessionStateAction: Hashable, Codable, Sendable {
    let state: String
    let reason: String?

    var isAvailable: Bool { state == "available" }
}

/// The attention axis the Runtime Host serves (`presentation.signal`): one of
/// attention, working, quiet, unknown, closed, plus the instant its evidence
/// lapses. Decided once on the server; the app only applies its own clock.
struct SessionStateSignal: Hashable, Codable, Sendable {
    let state: String
    let validUntil: String?
}

extension SessionStateFacts {
    var hasAnswerablePendingInteraction: Bool {
        pendingInteractionKind != nil
            && pendingInteractionCanRespond == true
            && (primary?.key == "needs_answer" || primary?.key == "needs_approval")
    }

    var terminalFailureLabel: String? {
        guard dispositionState != "closed", let primary else { return nil }
        guard primary.key == "launch_failed" || primary.key == "provider_error"
            || primary.key == "provider_auth_required"
            || primary.key == "provider_model_unavailable"
            || (primary.key == "ended" && primary.tone == "blocked")
        else {
            return nil
        }
        return primary.label
    }

    /// The provider said the model this session asked for does not exist or
    /// is not available to its account: the one failure where picking another
    /// model is the fix, so the only one the composer offers it for.
    var modelUnavailable: Bool {
        dispositionState != "closed" && primary?.key == "provider_model_unavailable"
    }

    var canMarkConsoleDone: Bool {
        guard workingSet == "open", mode == "console" else { return false }
        guard pendingInteractionKind == nil else { return false }
        if activityState == "thinking" || activityState == "executing" { return false }
        let evidenceExpired = activityState == "unknown" && activityRawKind != nil
        if (runLifecycle == "starting" || runLifecycle == "running") && !evidenceExpired {
            return false
        }
        return true
    }

    var canReopenConsole: Bool {
        mode == "console" && workingSet == "history" && dispositionState != "closed" && doneAt != nil
    }
    /// Is the served activity evidence still inside its window?
    ///
    /// Live work always requires a usable, exclusive deadline.
    func activityEvidenceIsLive(asOf now: Date = Date()) -> Bool {
        guard let deadline = activityValidUntil.flatMap(SessionClock.deadline) else { return false }
        return now < deadline
    }

    /// The first clock boundary that can retire the served claim: the
    /// signal's own `valid_until`, when present.
    var workClaimValidUntil: String? {
        guard let signal, let validUntil = signal.validUntil, !validUntil.isEmpty else { return nil }
        return validUntil
    }

    /// Has the served claim outlived its window on this device's clock?
    /// Exclusive, as the server and catalogd treat `valid_until`. A payload
    /// without the signal (an older host or cache) carries no valid claim, so
    /// it reads as expired: uncertain, never quiet, matching `servedSignal`.
    func workClaimExpired(asOf now: Date = Date()) -> Bool {
        guard let signal else { return true }
        guard let raw = signal.validUntil else {
            if signal.state == "quiet", workingSet == "history" { return false }
            return signal.state == "working" || primary?.key == "delegated_work" || primary?.key == "stalled"
        }
        guard let deadline = SessionClock.deadline(raw) else { return true }
        return now >= deadline
    }

    /// The served attention axis, demoted to unknown once its window has
    /// passed. A payload without the field (an older host or cache) is unknown,
    /// never quiet.
    func servedSignal(asOf now: Date = Date()) -> TimelineSignal {
        guard let signal else { return .unknown }
        if workClaimExpired(asOf: now) { return .unknown }
        switch signal.state {
        case "attention": return .attention
        case "working": return .working
        case "quiet": return .quiet
        case "closed": return .closed
        default: return .unknown
        }
    }
}
/// Connection state belongs to the viewer's workspace stream, not the provider.
/// A connected stream only means updates can arrive; it is never provider
/// liveness or host reachability evidence.
enum SessionRealtimeConnection: Equatable, Sendable {
    case connecting
    case connected
    case disconnected
}

/// Semantic state used by the native Ledger renderer. Provider activity and
/// expiry remain server-owned; the stream state only qualifies what the viewer
/// can currently know.
enum SessionLedgerEvidence: Equatable, Sendable {
    case working
    case attention
    case quiet
    case uncertain
}

/// Identity of one canonical provider activity observation. Transport frames,
/// heartbeats and control leases deliberately do not participate in this
/// identity: recovery needs a newer provider fact, not merely a live socket.
struct SessionProviderEvidenceIdentity: Equatable, Sendable {
    let observedAt: String
    let state: String
    let tool: String?
    let source: String?
}
struct SessionDelegationProgress: Hashable, Codable, Sendable {
    let observedAt: String?
    let status: String?
    let currentTool: String?
    let lastIntent: String?
    let toolCount: Int?
    let requests: Int?
    let tokens: Int?
    let contextTokens: Int?
    let contextWindow: Int?
    let durationMs: Int?
    /// The task's current step as the server words it (intent, tool phrase,
    /// or "Thinking"), so the dock and web show the same line.
    var stepLabel: String? = nil
}

/// The turn in progress, served from the stored transcript so the dock does
/// not derive it from whatever transcript page has loaded.
struct SessionTurnState: Hashable, Codable, Sendable {
    /// The newest real user input of the current turn.
    let startedAt: String?
    /// Running tool calls in this turn; nil is unknown, never zero.
    let activeCallCount: Int?
}

/// One named unit of provider-reported background work. The provider owns the
/// vocabulary and lifecycle; the client deliberately keeps status raw instead
/// of translating it into a guessed "running" or "done" state.
struct SessionDelegationTask: Identifiable, Hashable, Codable, Sendable {
    let id: String
    let kind: String
    let status: String
    var isInternal = false
    let description: String?
    let firstObservedAt: String?
    let startedAt: String?
    let lastActivityAt: String?
    /// The exact child session, when the provider and catalog established one.
    /// A missing link is not inferred from the task id.
    let sessionId: String?
    /// Nullable archive enrichment; absence never implies zero work.
    var userMessages: Int? = nil
    var assistantMessages: Int? = nil
    var toolCalls: Int? = nil
    var registeredAt: String? = nil
    var nativeProgress: SessionDelegationProgress? = nil
    var endedAt: String? = nil
    var agentType: String? = nil
    var model: String? = nil
    var isFork: Bool = false
    var parentAgentId: String? = nil
    var spawnDepth: Int? = nil

    private enum CodingKeys: String, CodingKey {
        case id
        case kind
        case status
        case isInternal = "internal"
        case description
        case firstObservedAt
        case startedAt
        case lastActivityAt
        case sessionId
        case userMessages
        case assistantMessages
        case toolCalls
        case registeredAt
        case nativeProgress
        case endedAt
        case agentType
        case model
        case isFork
        case parentAgentId
        case spawnDepth
    }

    init(
        id: String,
        kind: String,
        status: String,
        description: String?,
        firstObservedAt: String?,
        startedAt: String?,
        lastActivityAt: String?,
        sessionId: String?,
        userMessages: Int? = nil,
        assistantMessages: Int? = nil,
        toolCalls: Int? = nil,
        registeredAt: String? = nil,
        nativeProgress: SessionDelegationProgress? = nil,
        endedAt: String? = nil,
        agentType: String? = nil,
        model: String? = nil,
        isFork: Bool = false,
        parentAgentId: String? = nil,
        spawnDepth: Int? = nil
    ) {
        self.id = id
        self.kind = kind
        self.status = status
        self.description = description
        self.firstObservedAt = firstObservedAt
        self.startedAt = startedAt
        self.lastActivityAt = lastActivityAt
        self.sessionId = sessionId
        self.userMessages = userMessages
        self.assistantMessages = assistantMessages
        self.toolCalls = toolCalls
        self.registeredAt = registeredAt
        self.nativeProgress = nativeProgress
        self.endedAt = endedAt
        self.agentType = agentType
        self.model = model
        self.isFork = isFork
        self.parentAgentId = parentAgentId
        self.spawnDepth = spawnDepth
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        id = try container.decode(String.self, forKey: .id)
        kind = try container.decode(String.self, forKey: .kind)
        status = try container.decode(String.self, forKey: .status)
        isInternal = try container.decodeIfPresent(Bool.self, forKey: .isInternal) ?? false
        description = try container.decodeIfPresent(String.self, forKey: .description)
        firstObservedAt = try container.decodeIfPresent(String.self, forKey: .firstObservedAt)
        startedAt = try container.decodeIfPresent(String.self, forKey: .startedAt)
        lastActivityAt = try container.decodeIfPresent(String.self, forKey: .lastActivityAt)
        sessionId = try container.decodeIfPresent(String.self, forKey: .sessionId)
        userMessages = try container.decodeIfPresent(Int.self, forKey: .userMessages)
        assistantMessages = try container.decodeIfPresent(Int.self, forKey: .assistantMessages)
        toolCalls = try container.decodeIfPresent(Int.self, forKey: .toolCalls)
        registeredAt = try container.decodeIfPresent(String.self, forKey: .registeredAt)
        nativeProgress = try container.decodeIfPresent(SessionDelegationProgress.self, forKey: .nativeProgress)
        endedAt = try container.decodeIfPresent(String.self, forKey: .endedAt)
        agentType = try container.decodeIfPresent(String.self, forKey: .agentType)
        model = try container.decodeIfPresent(String.self, forKey: .model)
        isFork = try container.decodeIfPresent(Bool.self, forKey: .isFork) ?? false
        parentAgentId = try container.decodeIfPresent(String.self, forKey: .parentAgentId)
        spawnDepth = try container.decodeIfPresent(Int.self, forKey: .spawnDepth)
    }
}

/// Provider-owned evidence for delegated/background work. `items == nil`
/// means the observation is aggregate-only; an empty array is authoritative
/// named emptiness and must not be treated as missing evidence.
struct SessionDelegationFacts: Hashable, Codable, Sendable {
    let state: String
    let count: Int?
    let kinds: [String: Int]?
    let source: String?
    let observedAt: String?
    let validUntil: String?
    let items: [SessionDelegationTask]?
    var recentItems: [SessionDelegationTask]? = nil
    /// The agent stopped its turn to wait on this work.
    var blocksParent: Bool? = nil
    /// The server's count of the work, each piece once ("2 commands running
    /// (1 left by a finished agent)"), the same count as the session's label.
    var summary: String? = nil
}

/// Stable presentation buckets for the provider's canonical task kinds.
/// Unknown provider kinds stay visible under Other rather than being inferred
/// from a substring.
enum SessionDelegationCategory: String, CaseIterable, Hashable, Sendable {
    case agents
    case commands
    case monitors
    case other

    init(kind: String) {
        let normalized = kind.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        if normalized == "subagent" || normalized == "agent" || normalized == "teammate" || normalized == "workflow" {
            self = .agents
        } else if normalized == "shell" || normalized == "bash" || normalized == "command" {
            self = .commands
        } else if normalized.contains("monitor") {
            self = .monitors
        } else {
            self = .other
        }
    }

    var title: String {
        switch self {
        case .agents: return "Agents"
        case .commands: return "Commands"
        case .monitors: return "Monitors"
        case .other: return "Other background work"
        }
    }

    func countLabel(_ count: Int) -> String {
        let noun: String
        switch self {
        case .agents: noun = count == 1 ? "agent" : "agents"
        case .commands: noun = count == 1 ? "command" : "commands"
        case .monitors: noun = count == 1 ? "monitor" : "monitors"
        case .other: noun = count == 1 ? "task" : "tasks"
        }
        return "\(count) \(noun)"
    }
}


extension SessionDelegationFacts {
    /// The server's TTL is a local clock boundary. No network event is needed
    /// before an otherwise live snapshot becomes unknown on this device.
    func isValid(asOf now: Date = Date()) -> Bool {
        guard let deadline = validUntil.flatMap(SessionClock.deadline) else { return state != "pending" }
        return now < deadline
    }
}


extension SessionStateFacts {
    var providerEvidenceIdentity: SessionProviderEvidenceIdentity? {
        guard let observedAt = activityObservedAt,
              !observedAt.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            return nil
        }
        return SessionProviderEvidenceIdentity(
            observedAt: observedAt,
            state: activityState,
            tool: activityTool,
            source: activitySource
        )
    }
}

extension SessionStateFacts {
    /// The ledger verdict for the presentation's independently clocked work claim.
    ///
    /// The viewer's socket is deliberately not an input. A connected stream only
    /// means updates can arrive, so a `connecting` or `disconnected` socket is
    /// not evidence that the provider stopped: it belongs on the connection
    /// line. `valid_until` is what bounds a work claim, and the reader's clock
    /// is what retires it -- an expired window becomes `uncertain` (neutral,
    /// never idle and never ended), a live one keeps its claim.
    func ledgerEvidence(
        hasPendingInteraction: Bool = false,
        asOf now: Date = Date()
    ) -> SessionLedgerEvidence {
        if hasPendingInteraction { return .attention }
        if workClaimExpired(asOf: now) { return .uncertain }
        switch servedSignal(asOf: now) {
        case .attention: return .attention
        case .working: return .working
        default: return .quiet
        }
    }
}




struct SessionStateFacts: Hashable, Codable, Sendable {
    let contractVersion: Int
    let presentationPolicyVersion: Int
    let mode: String
    let dispositionState: String
    let dispositionCloseReason: String?
    let launchState: String?
    let runLifecycle: String?
    /// Provider-owned run identity. It fences optional delegation retention
    /// so a new run cannot inherit tasks from an earlier observation.
    var runId: String? = nil
    /// Factual reason the latest run ended (e.g. `user_closed`, `remote_terminate`,
    /// `provider_exit`, `provider_signal`, `process_gone`).
    var runEndReason: String? = nil
    let activityState: String
    let activityRawKind: String?
    let activityTool: String?
    let activitySource: String?
    let activityObservedAt: String?
    let activityValidUntil: String?
    /// When the model reads a message sent now: `step` or `reply_end`.
    var activitySteerPoint: String? = nil
    /// The provider holds messages and can take them now by cutting its reply.
    var activityCanDeliverNow = false
    let controlOwnership: String
    let controlConnection: String
    /// Which timeline tier this session belongs to, decided server-side.
    /// "open" is what the user would say they have going right now.
    var workingSet: String
    /// Console unread acknowledgement, derived server-side: a Console turn
    /// settled while the session is Open and no human has opened it since.
    var unread: Bool
    let lastResultAt: String?
    let lastResultOutcome: String?
    /// When the owner explicitly marked this Console session Done (moved to History).
    var doneAt: String? = nil
    let startTurn: SessionStateAction?
    let sendInput: SessionStateAction
    let interrupt: SessionStateAction
    let terminate: SessionStateAction
    let reattach: SessionStateAction
    let resume: SessionStateAction
    /// Whether this session can be branched into a new one that continues its
    /// conversation. Strictly narrower than `resume`, and computed by the
    /// server so the phone and the endpoint cannot disagree about what is
    /// offerable.
    let branch: SessionStateAction
    let pendingInteractionKind: String?
    var pendingInteractionCanRespond: Bool? = nil
    let transcriptConvergence: String
    let primary: SessionStateLabel?
    let access: SessionStateLabel?
    let transcript: SessionStateLabel?
    /// Monotonic catalog commit coordinate for state-render settlement.
    let commitSeq: Int?
    /// Named background work, when the provider exposed this family on the
    /// same observation. Missing means this server/cached payload predates the
    /// family; it is not an empty registry.
    var delegation: SessionDelegationFacts? = nil
    /// When the owner last sent input from a composer. Recent sorts by it.
    /// Nil is unknown, never inferred.
    var lastUserInputAt: String? = nil
    /// When the session last entered Open. Nil outside Open and on older hosts.
    var openedAt: String? = nil
    /// The served attention axis. Nil on an older host or cached payload.
    var signal: SessionStateSignal? = nil
    /// The served turn axis. Nil on an older host or cached payload.
    var turn: SessionTurnState? = nil

    static let unknown = SessionStateFacts(
        contractVersion: 1,
        presentationPolicyVersion: 1,
        mode: "unknown",
        dispositionState: "unknown",
        dispositionCloseReason: nil,
        launchState: nil,
        runLifecycle: nil,
        activityState: "unknown",
        activityRawKind: nil,
        activityTool: nil,
        activitySource: nil,
        activityObservedAt: nil,
        activityValidUntil: nil,
        controlOwnership: "unowned",
        controlConnection: "unknown",
        workingSet: "history",
        unread: false,
        lastResultAt: nil,
        lastResultOutcome: nil,
        startTurn: SessionStateAction(state: "unknown", reason: "missing_state_facts"),
        sendInput: SessionStateAction(state: "unknown", reason: "missing_state_facts"),
        interrupt: SessionStateAction(state: "unknown", reason: "missing_state_facts"),
        terminate: SessionStateAction(state: "unknown", reason: "missing_state_facts"),
        reattach: SessionStateAction(state: "unknown", reason: "missing_state_facts"),
        resume: SessionStateAction(state: "unknown", reason: "missing_state_facts"),
        branch: SessionStateAction(state: "unknown", reason: "missing_state_facts"),
        pendingInteractionKind: nil,
        transcriptConvergence: "unknown",
        primary: nil,
        access: nil,
        transcript: nil,
        commitSeq: nil
    )
}

/// Keeps pre-contract on-device caches readable while every in-memory model
/// still has a non-optional facts object. Network DTOs require `session_state`;
/// this compatibility seam is only for Codable domain snapshots and old test
/// payloads, and never reconstructs facts from legacy display aliases.
@propertyWrapper
struct DefaultUnknownSessionStateFacts: Hashable, Codable, Sendable {
    var wrappedValue: SessionStateFacts

    init(wrappedValue: SessionStateFacts = .unknown) {
        self.wrappedValue = wrappedValue
    }

    init(from decoder: Decoder) throws {
        wrappedValue = try SessionStateFacts(from: decoder)
    }

    func encode(to encoder: Encoder) throws {
        try wrappedValue.encode(to: encoder)
    }
}

extension KeyedDecodingContainer {
    func decode(
        _ type: DefaultUnknownSessionStateFacts.Type,
        forKey key: Key
    ) throws -> DefaultUnknownSessionStateFacts {
        try decodeIfPresent(type, forKey: key) ?? DefaultUnknownSessionStateFacts()
    }
}

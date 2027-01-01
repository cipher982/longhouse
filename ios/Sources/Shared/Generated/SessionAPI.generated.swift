// @generated from openapi.json by scripts/generate/ios_api_models.py
// Do not edit by hand.
//
// The generated event DTOs intentionally reuse the hand-written JSONValue type.
// Decode with JSONDecoder.snakeCase so tool_input_json payload keys are preserved.

import Foundation

struct APIMachineSearchCoverage: Codable, Hashable, Sendable {
    let complete: Bool
    let expectedSessions: Int
    let indexedSessions: Int
    let laggingSessions: Int
    let newestSessionAt: String?
    let oldestSessionAt: String?
    let paused: Bool?
    let providers: [String]?
}

struct APIMachineSearchLaneFailure: Codable, Hashable, Sendable {
    let code: String
    let lane: String
    let message: String
    let reason: String?
    let statusCode: Int
}

struct APITurnEndPendingBackgroundResponse: Codable, Hashable, Sendable {
    let count: Int
    let details: [String]?
    let kinds: [String: Int]?
    let summary: String
}

struct APILastTurnResponse: Codable, Hashable, Sendable {
    let durationMs: Int
    let endedAt: String
    let eventId: String?
    let outcome: String?
    let pendingBackground: APITurnEndPendingBackgroundResponse?
    let pendingBackgroundAgents: Int?
}

struct APIConsoleTurnReceiptResponse: Codable, Hashable, Sendable {
    let isFresh: Bool?
    let origin: String?
    let receiptId: String?
    let runId: String?
    let startedAt: String?
    let state: String
    let transcriptStartedAt: String?
    let turnId: String
}

struct APIInputCommandResponse: Codable, Hashable, Sendable {
    let name: String
    let ran: Bool
    let turnStarted: Bool?
}

struct APISessionInputAttachmentSummary: Codable, Hashable, Sendable {
    let byteSize: Int
    let filename: String
    let mimeType: String
    let url: String?
}

struct APIQueuedInputSummary: Codable, Hashable, Sendable {
    let attachments: [APISessionInputAttachmentSummary]?
    let clientRequestId: String?
    let command: APIInputCommandResponse?
    let createdAt: String?
    let delivery: String?
    let deliveryStatus: String?
    let disposition: String?
    let durableEventId: String?
    let eventAt: String?
    let id: Int?
    let intent: String
    let lastError: String?
    let lastErrorCode: String?
    let lastErrorMessage: String?
    let lastErrorRetryable: Bool?
    let liveInputId: String?
    let origin: String?
    let status: String
    let text: String
    let turn: APIConsoleTurnReceiptResponse?
    let steerClosedAt: String?
    let waitingForMachine: Bool?
}

struct APISessionCapabilitiesResponse: Codable, Hashable, Sendable {
    let attachImages: Bool?
    let canFollowUp: Bool?
    let canInterrupt: Bool?
    let canInterruptActiveTurn: Bool?
    let canResume: Bool?
    let canSendInput: Bool?
    let canStartTurn: Bool?
    let canSteerActiveTurn: Bool?
    let canTailOutput: Bool?
    let canTerminate: Bool?
    let composerDisabledReason: String?
    let composerEnabled: Bool?
    let composerPlaceholder: String?
    let continuationEscalatesApproval: Bool?
    let controlLabel: String?
    let defaultInputIntent: String?
    let displayDetail: String?
    let displayLabel: String?
    let displayTone: String?
    let hostReattachAvailable: Bool?
    let inputMode: String?
    let liveControlAvailable: Bool?
    let observeOnly: Bool?
    let replyToLiveSessionAvailable: Bool?
    let searchOnly: Bool?
    let sendDisabledReason: String?
    let stalenessReason: String?
    let startTurnBlockedBy: String?
    let targetMachineName: String?
    let targetMachineOnline: Bool?
    let turnState: String?
}

struct APISessionChecklistCountsResponse: Codable, Hashable, Sendable {
    let done: Int
    let inProgress: Int?
    let total: Int
}

struct APISessionChecklistItemResponse: Codable, Hashable, Sendable {
    let activeTitle: String?
    let group: String?
    let id: String?
    let status: String
    let title: String
}

struct APISessionChecklistResponse: Codable, Hashable, Sendable {
    let counts: APISessionChecklistCountsResponse
    let currentTitle: String?
    let explanation: String?
    let items: [APISessionChecklistItemResponse]?
    let providerTool: String?
    let state: String?
    let truncated: Bool?
    let updatedAt: String
}

struct APISessionControlResponse: Codable, Hashable, Sendable {
    let attachCommand: String?
    let deviceId: String?
}

struct APISessionCronResponse: Codable, Hashable, Sendable {
    let id: String
    let prompt: String?
    let recurring: Bool?
    let schedule: String
}

struct APISessionGoalResponse: Codable, Hashable, Sendable {
    let at: String
    let objective: String
    let status: String
    let timeUsedSeconds: Int?
    let tokenBudget: Int?
    let tokensUsed: Int?
}

struct APISessionRecapResponse: Codable, Hashable, Sendable {
    let at: String
    let text: String
}

enum APIActivityRecency: String, Codable, Hashable, Sendable, CaseIterable {
    case live = "live"
    case recent = "recent"
    case stale = "stale"
    case none = "none"
}

enum APIControlPath: String, Codable, Hashable, Sendable, CaseIterable {
    case managed = "managed"
    case unmanaged = "unmanaged"
}

enum APIHostState: String, Codable, Hashable, Sendable, CaseIterable {
    case online = "online"
    case reconnecting = "reconnecting"
    case offline = "offline"
    case unknown = "unknown"
}

enum APILifecycle: String, Codable, Hashable, Sendable, CaseIterable {
    case `open` = "open"
    case closed = "closed"
    case unknown = "unknown"
}

enum APIPresenceState: String, Codable, Hashable, Sendable, CaseIterable {
    case thinking = "thinking"
    case running = "running"
    case idle = "idle"
    case needsUser = "needs_user"
    case blocked = "blocked"
    case stalled = "stalled"
}

struct APISessionPauseQuestionOptionResponse: Codable, Hashable, Sendable {
    let description: String?
    let label: String
    let value: String?
}

struct APISessionPauseQuestionResponse: Codable, Hashable, Sendable {
    let header: String?
    let id: String
    let multiSelect: Bool?
    let options: [APISessionPauseQuestionOptionResponse]?
    let question: String
}

struct APISessionPauseRequestProjectionResponse: Codable, Hashable, Sendable {
    let canRespond: Bool
    let expiresAt: String?
    let id: String
    let kind: String
    let lastSeenAt: String?
    let occurredAt: String?
    let provider: String
    let questions: [APISessionPauseQuestionResponse]?
    let resolvedAt: String?
    let runtimeKey: String
    let sessionId: String
    let status: String
    let summary: String?
    let title: String?
    let toolName: String?
}

enum APISignalTier: String, Codable, Hashable, Sendable, CaseIterable {
    case none = "none"
    case phaseSignal = "phase_signal"
    case processBinding = "process_binding"
    case transcriptProgress = "transcript_progress"
}

enum APITerminalReason: String, Codable, Hashable, Sendable, CaseIterable {
    case sessionEnded = "session_ended"
    case userClosed = "user_closed"
    case bridgeStop = "bridge_stop"
    case providerExit = "provider_exit"
    case processGone = "process_gone"
    case ownerGone = "owner_gone"
    case hostExpired = "host_expired"
    case providerSignal = "provider_signal"
    case unknown = "unknown"
}

enum APITone: String, Codable, Hashable, Sendable, CaseIterable {
    case stalled = "stalled"
    case blocked = "blocked"
    case running = "running"
    case thinking = "thinking"
    case idle = "idle"
    case active = "active"
    case inactive = "inactive"
    case closed = "closed"
}

enum APITruthTier: String, Codable, Hashable, Sendable, CaseIterable {
    case none = "none"
    case stale = "stale"
    case fresh = "fresh"
    case managedLocal = "managed-local"
}

struct APISessionRuntimeDisplayResponse: Codable, Hashable, Sendable {
    let activityRecency: APIActivityRecency
    let compactToolLabel: String?
    let controlPath: APIControlPath
    let detail: String?
    let hasSignal: Bool
    let headline: String
    let hostState: APIHostState
    let isExecuting: Bool
    let isIdle: Bool
    let isLive: Bool
    let isManagedLocalTruth: Bool
    let isStalled: Bool
    let lifecycle: APILifecycle
    let needsAttention: Bool
    let pauseRequest: APISessionPauseRequestProjectionResponse?
    let phaseLabel: String
    let signalTier: APISignalTier
    let state: APIPresenceState?
    let terminalReason: APITerminalReason?
    let tone: APITone
    let truthTier: APITruthTier
}

struct APISessionLiveRetry: Codable, Hashable, Sendable {
    let attempt: Int?
    let maxAttempts: Int?
}

struct APISessionLiveWork: Codable, Hashable, Sendable {
    let canDeliverNow: Bool?
    let openCalls: [String]?
    let retry: APISessionLiveRetry?
    let steerPoint: String?
    let unreadInputs: Int?
}

struct APISessionActivityFacts: Codable, Hashable, Sendable {
    let liveWork: APISessionLiveWork?
    let observedAt: String?
    let rawKind: String?
    let source: String?
    let state: String
    let tool: String?
    let validUntil: String?
}

struct APISessionActionAvailability: Codable, Hashable, Sendable {
    let reason: String?
    let state: String
}

struct APISessionControlActions: Codable, Hashable, Sendable {
    let branch: APISessionActionAvailability?
    let interrupt: APISessionActionAvailability
    let reattach: APISessionActionAvailability
    let resume: APISessionActionAvailability
    let sendInput: APISessionActionAvailability
    let startTurn: APISessionActionAvailability?
    let terminate: APISessionActionAvailability
}

struct APISessionControlFacts: Codable, Hashable, Sendable {
    let actions: APISessionControlActions
    let connection: String
    let connectionId: JSONValue?
    let controlPlane: String?
    let leaseGeneration: String?
    let observedAt: String?
    let ownership: String
    let terminalAttached: Bool?
    let validUntil: String?
}

struct APISessionDelegationProgress: Codable, Hashable, Sendable {
    let contextTokens: Int?
    let contextWindow: Int?
    let currentTool: String?
    let durationMs: Int?
    let lastIntent: String?
    let observedAt: String?
    let requests: Int?
    let status: String?
    let stepLabel: String?
    let tokens: Int?
    let toolCount: Int?
}

struct APISessionDelegationTaskResponse: Codable, Hashable, Sendable {
    let agentType: String?
    let assistantMessages: Int?
    let description: String?
    let endedAt: String?
    let firstObservedAt: String?
    let id: String
    let `internal`: Bool?
    let isFork: Bool?
    let kind: String
    let lastActivityAt: String?
    let lastLiveObservedAt: String?
    let model: String?
    let nativeProgress: APISessionDelegationProgress?
    let parentAgentId: String?
    let registeredAt: String?
    let sessionId: String?
    let spawnDepth: Int?
    let startedAt: String?
    let status: String
    let toolCalls: Int?
    let userMessages: Int?
}

struct APISessionDelegationFacts: Codable, Hashable, Sendable {
    let blocksParent: Bool?
    let count: Int?
    let items: [APISessionDelegationTaskResponse]?
    let kinds: [String: Int]?
    let observedAt: String?
    let recentItems: [APISessionDelegationTaskResponse]?
    let source: String?
    let state: String?
    let summary: String?
    let validUntil: String?
}

struct APISessionDispositionFacts: Codable, Hashable, Sendable {
    let closeReason: String?
    let closedAt: String?
    let state: String
}

struct APISessionHostFacts: Codable, Hashable, Sendable {
    let observedAt: String?
    let state: String
}

struct APISessionLaunchFacts: Codable, Hashable, Sendable {
    let errorCode: String?
    let errorMessage: String?
    let state: String
}

struct APISessionPendingInteractionFacts: Codable, Hashable, Sendable {
    let canRespond: Bool?
    let id: String
    let kind: String
    let openedAt: String?
    let providerRequestId: String?
    let resolvedAt: String?
}

struct APISessionPresentationLabel: Codable, Hashable, Sendable {
    let key: String
    let label: String
    let mainLabel: String?
    let observedAt: String?
    let tone: String
}

struct APISessionPresentationSignal: Codable, Hashable, Sendable {
    let state: String
    let validUntil: String?
}

struct APISessionPresentation: Codable, Hashable, Sendable {
    let access: APISessionPresentationLabel?
    let primary: APISessionPresentationLabel?
    let signal: APISessionPresentationSignal?
    let transcript: APISessionPresentationLabel?
}

struct APISessionRunFacts: Codable, Hashable, Sendable {
    let endReason: String?
    let endedAt: String?
    let id: String?
    let lifecycle: String
    let startedAt: String?
}

struct APISessionTranscriptFacts: Codable, Hashable, Sendable {
    let convergence: String
    let durableRevision: Int?
    let lastAppendAt: String?
    let liveObservation: Bool?
    let renderRevision: Int?
    let searchable: Bool?
    let sourceRevision: Int?
    let transcriptRevision: Int?
}

struct APISessionToolCall: Codable, Hashable, Sendable {
    let headline: String?
    let startedAt: String?
    let status: String
    let tool: String
    let toolCallId: String
}

struct APISessionTurnFacts: Codable, Hashable, Sendable {
    let activeCallCount: Int?
    let leadCall: APISessionToolCall?
    let startedAt: String?
}

struct APISessionStateFacts: Codable, Hashable, Sendable {
    let activity: APISessionActivityFacts
    let commitSeq: Int?
    let control: APISessionControlFacts
    let delegation: APISessionDelegationFacts?
    let disposition: APISessionDispositionFacts
    let doneAt: String?
    let host: APISessionHostFacts
    let lastResultAt: String?
    let lastResultOutcome: String?
    let lastUserInputAt: String?
    let launch: APISessionLaunchFacts?
    let mode: String
    let openedAt: String?
    let pendingInteraction: APISessionPendingInteractionFacts?
    let presentation: APISessionPresentation
    let presentationPolicyVersion: Int?
    let run: APISessionRunFacts?
    let stateContractVersion: Int?
    let transcript: APISessionTranscriptFacts
    let turn: APISessionTurnFacts?
    let unread: Bool?
    let workingSet: String?
}

struct APISessionSyncWarningResponse: Codable, Hashable, Sendable {
    let detail: String?
    let deviceId: String
    let headline: String
    let status: String
}

struct APISessionTranscriptPreviewResponse: Codable, Hashable, Sendable {
    let contentCursor: String?
    let eventId: Int
    let eventOrigin: String
    let isComplete: Bool?
    let isProvisional: Bool
    let isStale: Bool?
    let kind: String?
    let role: String?
    let staleReason: String?
    let text: String
    let timestamp: String?
    let toolCallId: String?
    let toolCallState: String?
    let toolInputJson: JSONValue?
    let toolIntent: String?
    let toolIntentSource: String?
    let toolName: String?
    let toolOutputText: String?
    let toolTarget: String?
}

struct APISessionWorktreeResponse: Codable, Hashable, Sendable {
    let branch: String?
    let name: String?
    let originalBranch: String?
    let originalCwd: String?
    let path: String?
}

struct APITimelineBadgePresentationResponse: Codable, Hashable, Sendable {
    let label: String
    let tone: String
}

struct APITimelineStatusPresentationResponse: Codable, Hashable, Sendable {
    let label: String
    let seenAt: String?
    let seenAtPrefix: String
    let tone: String
}

struct APITimelineCardPresentationResponse: Codable, Hashable, Sendable {
    let borderTone: String?
    let ownership: APITimelineBadgePresentationResponse
    let status: APITimelineStatusPresentationResponse
}

struct APISessionRateLimitResponse: Codable, Hashable, Sendable {
    let kind: String
    let percentUsed: Double?
    let resetsAt: String?
}

struct APIUsageLatestResponse: Codable, Hashable, Sendable {
    let at: String
    let compactionThreshold: Int?
    let contextTokens: Int
    let contextWindow: Int?
    let contextWindowSource: String?
    let costUsd: Double?
    let cumulativeDurationMs: Int?
    let effort: String?
    let label: String
    let model: String?
    let modelLabel: String?
    let outputTokens: Int
    let rateLimits: [APISessionRateLimitResponse]?
    let thinkingTokens: Int?
    let upstreamProvider: String?
    let usedPercent: Double?
}

struct APISessionResponse: Codable, Hashable, Sendable {
    let preferenceVersion: String?
    let activeTool: String?
    let anchorTitle: String?
    let assistantMessages: Int
    let branchedFromEventId: Int?
    let capabilities: APISessionCapabilitiesResponse
    let checklist: APISessionChecklistResponse?
    let confidence: String?
    let continuationKind: String?
    let continuedFromSessionId: String?
    let control: APISessionControlResponse?
    let cwd: String?
    let deviceId: String?
    let displayPhase: String?
    let endedAt: String?
    let environment: String?
    let executionLifetime: String?
    let firstUserMessage: String?
    let gitBranch: String?
    let gitRepo: String?
    let goal: APISessionGoalResponse?
    let hiddenFromDefaultTimeline: Bool?
    let homeLabel: String?
    let id: String
    let inputReceipts: [APIQueuedInputSummary]?
    let isSidechain: Bool?
    let isWritableHead: Bool?
    let lastActivityAt: String?
    let lastLiveAt: String?
    let lastProgressAt: String?
    let lastTurn: APILastTurnResponse?
    let launchActor: String?
    let launchSurface: String?
    let matchEventId: JSONValue?
    let matchRole: String?
    let matchScore: Double?
    let matchSnippet: String?
    let originKind: String?
    let originLabel: String?
    let pendingBackgroundAgentCount: Int?
    let permissionMode: String?
    let phaseStartedAt: String?
    let presenceState: String?
    let presenceTool: String?
    let presenceUpdatedAt: String?
    let project: String?
    let provider: String
    let providerSessionId: String?
    let providerSignInNotice: String?
    let providerTitle: String?
    let recap: APISessionRecapResponse?
    let runtimeDisplay: APISessionRuntimeDisplayResponse
    let runtimePhase: String?
    let runtimeSource: String?
    let runtimeVersion: Int?
    let selectedEffort: String?
    let selectedModel: String?
    let sessionCrons: [APISessionCronResponse]?
    let sessionState: APISessionStateFacts
    let startedAt: String
    let status: String?
    let summary: String?
    let summaryStatus: String?
    let summaryTitle: String?
    let syncWarning: APISessionSyncWarningResponse?
    let terminalState: String?
    let threadContinuationCount: Int
    let threadHeadSessionId: String
    let threadRootSessionId: String
    let timelineAnchorAt: String?
    let timelineCard: APITimelineCardPresentationResponse
    let timelineTitle: String?
    let titleSource: String?
    let titleState: String?
    let toolCalls: Int
    let transcriptPreview: APISessionTranscriptPreviewResponse?
    let usageLatest: APIUsageLatestResponse?
    let userHiddenFromTimeline: Bool?
    let userMessages: Int
    let worktree: APISessionWorktreeResponse?
}

struct APITimelineSessionCardResponse: Codable, Hashable, Sendable {
    let continuationCount: Int
    let head: APISessionResponse
    let headOriginLabel: String?
    let startedOriginLabel: String?
    let threadId: String
    let timelineAnchorAt: String?
}

struct APITimelineSessionsListResponse: Codable, Hashable, Sendable {
    let coverage: APIMachineSearchCoverage?
    let degraded: [APIMachineSearchLaneFailure]?
    let hasRealSessions: Bool?
    let lanes: [String]?
    let sessions: [APITimelineSessionCardResponse]
    let total: Int
}

struct APISessionThreadResponse: Codable, Hashable, Sendable {
    let headSessionId: String
    let rootSessionId: String
    let sessions: [APISessionResponse]
}

struct APICompactionResponse: Codable, Hashable, Sendable {
    let covers: [String]?
    let derived: [String]?
    let durationMs: Int?
    let key: String
    let kind: String?
    let legacy: Bool?
    let part: String
    let postTokens: Int?
    let preTokens: Int?
    let summary: String?
    let summaryTokens: Int?
    let tokensSaved: Int?
    let trigger: String?
}

struct APIEventMediaRefResponse: Codable, Hashable, Sendable {
    let blobUrl: String
    let byteSize: Int?
    let height: Int?
    let jsonPointer: String?
    let mediaState: String
    let mimeType: String?
    let originalKind: String
    let sha256: String
    let sourceOffset: Int?
    let sourcePath: String?
    let thumbUrl: String?
    let width: Int?
}

struct APIInputAttachmentResponse: Codable, Hashable, Sendable {
    let byteSize: Int
    let filename: String
    let mimeType: String
    let url: String?
}

struct APIInputOriginResponse: Codable, Hashable, Sendable {
    let attachmentCount: Int?
    let attachmentUrls: [String]?
    let attachments: [APIInputAttachmentResponse]?
    let authoredVia: String
    let clientRequestId: String?
    let command: APIInputCommandResponse?
    let origin: String?
    let sessionInputId: Int?
}

struct APIItemFactsResponse: Codable, Hashable, Sendable {
    let endReason: String?
    let intent: String?
    let kind: String?
    let outcome: String?
    let phase: String?
    let phaseSource: String?
    let providerTime: String?
    let visibility: String?
}

enum APIToolCallState: String, Codable, Hashable, Sendable, CaseIterable {
    case running = "running"
    case completed = "completed"
    case dropped = "dropped"
    case failed = "failed"

    init(from decoder: Decoder) throws {
        let raw = try decoder.singleValueContainer().decode(String.self)
        self = APIToolCallState(rawValue: raw) ?? .completed
    }
}

struct APIShellSummaryOperationResponse: Codable, Hashable, Sendable {
    let count: Int?
    let executable: String
    let key: String
    let label: String
    let subcommands: [String]?
}

struct APIShellCommandSummaryResponse: Codable, Hashable, Sendable {
    let candidateCount: Int?
    let confidence: String
    let dynamic: Bool?
    let operations: [APIShellSummaryOperationResponse]?
    let parseError: String?
    let parserId: String
    let shapeRegistryVersion: Int
    let truncated: Bool?
    let version: Int
}

struct APIToolPresentationChildResponse: Codable, Hashable, Sendable {
    let aggregate: String?
    let childId: String
    let color: String
    let disposition: String
    let icon: String
    let inputComplete: Bool?
    let label: String
    let mcpNamespace: String?
    let resultForwarded: Bool?
    let ruleId: String
    let sourceSpan: [Int]?
    let tier: String
    let toolInputJson: JSONValue?
    let toolName: String
    let version: Int
}

struct APIToolPresentationResponse: Codable, Hashable, Sendable {
    let aggregate: String?
    let children: [APIToolPresentationChildResponse]?
    let color: String
    let disposition: String
    let executionMethod: String?
    let icon: String
    let label: String
    let mcpNamespace: String?
    let ruleId: String
    let shellSummary: APIShellCommandSummaryResponse?
    let sourceToolName: String
    let tier: String
    let toolInputJson: JSONValue?
    let toolName: String
    let version: Int
    let wrapperRecedes: Bool?
}

struct APITurnEndResponse: Codable, Hashable, Sendable {
    let durationMs: Int
    let endedAt: String
    let messageCount: Int?
    let outcome: String?
    let pendingBackground: APITurnEndPendingBackgroundResponse?
    let pendingBackgroundAgents: Int?
    let source: String?
    let stopHookContinued: Bool?
    let stopHookSummary: String?
}

struct APIEventResponse: Codable, Hashable, Sendable {
    let apiError: [String: JSONValue]?
    let branchId: Int?
    let compaction: APICompactionResponse?
    let contentText: String?
    let cursor: String?
    let eventOrigin: String?
    let id: JSONValue
    let inActiveContext: Bool?
    let inputOrigin: APIInputOriginResponse?
    let interactionKind: String?
    let isHeadBranch: Bool?
    let item: APIItemFactsResponse?
    let machineSleep: [String: JSONValue]?
    let mediaRefs: [APIEventMediaRefResponse]?
    let messagePhase: String?
    let provisionalComplete: Bool?
    let provisionalCursor: String?
    let provisionalState: String?
    let rawContentText: String?
    let reasoningWithheld: Bool?
    let reconciledEventId: Int?
    let role: String
    let taskNotification: [String: JSONValue]?
    let timestamp: String
    let toolCallId: String?
    let toolCallState: APIToolCallState?
    let toolInputJson: JSONValue?
    let toolInputTruncated: Bool?
    let toolIntent: String?
    let toolIntentSource: String?
    let toolName: String?
    let toolOutputFailed: Bool?
    let toolOutputOriginalChars: Int?
    let toolOutputText: String?
    let toolOutputTruncated: Bool?
    let toolPresentation: APIToolPresentationResponse?
    let toolTarget: String?
    let backgroundTaskId: String?
    let turnEnd: APITurnEndResponse?
    let waitingBackgroundAgents: Int?
}

struct APITranscriptActionResponse: Codable, Hashable, Sendable {
    let eventId: Int?
    let id: String
    let kind: String
    let provider: String?
    let providerReason: String?
    let source: String?
}

struct APISessionProjectionItemResponse: Codable, Hashable, Sendable {
    let action: APITranscriptActionResponse?
    let branchedFromEventId: Int?
    let continuationKind: String?
    let continuedFromSessionId: String?
    let event: APIEventResponse?
    let input: APIQueuedInputSummary?
    let kind: String
    let originLabel: String?
    let parentContinuationKind: String?
    let parentOriginLabel: String?
    let placement: String?
    let sessionId: String
    let timestamp: String?
}

struct APISessionProjectionResponse: Codable, Hashable, Sendable {
    let abandonedEvents: Int?
    let branchMode: String?
    let focusSessionId: String
    let generationId: String?
    let hasMore: Bool?
    let headSessionId: String
    let items: [APISessionProjectionItemResponse]
    let nextCursor: String?
    let pageOffset: Int?
    let pathSessionIds: [String]
    let rootSessionId: String
    let total: Int
}

struct APISessionWorkspaceRevisionResponse: Codable, Hashable, Sendable {
    let fingerprint: String
    let latestEventId: JSONValue?
    let latestRuntimeSignalAt: String?
    let latestSessionUpdatedAt: String?
    let livePreviewUpdatedAt: String?
    let managedControlCount: Int?
    let managedControlFingerprint: String?
    let pauseRequestCount: Int?
    let pauseRequestFingerprint: String?
    let runtimeVersionSum: Int?
    let threadSessionCount: Int?
}

struct APISessionWorkspaceResponse: Codable, Hashable, Sendable {
    let controlOnly: Bool?
    let projection: APISessionProjectionResponse
    let session: APISessionResponse
    let thread: APISessionThreadResponse
    let workspaceRevision: APISessionWorkspaceRevisionResponse
}

struct APISessionTranscriptRow: Codable, Hashable, Sendable {
    let hash: String?
    let item: APISessionProjectionItemResponse?
    let keep: [Int]?
}

struct APISessionTranscriptResponse: Codable, Hashable, Sendable {
    let abandonedEvents: Int?
    let branchMode: String
    let controlOnly: Bool?
    let generationId: String?
    let hasOlder: Bool
    let rootSessionId: String
    let rows: [APISessionTranscriptRow]
    let session: APISessionResponse?
    let sessionId: String
    let start: String?
    let toolPresentations: [String: JSONValue]
    let total: Int
    let transcriptRevision: Int
    let workspaceRevision: APISessionWorkspaceRevisionResponse?
}

struct APISessionInputResponse: Codable, Hashable, Sendable {
    let clientRequestId: String?
    let command: APIInputCommandResponse?
    let disposition: String?
    let inputId: Int?
    let intent: String
    let liveInputId: String?
    let outcome: String
    let queued: [APIQueuedInputSummary]?
    let receipt: APIQueuedInputSummary?
    let turn: APIConsoleTurnReceiptResponse?
}

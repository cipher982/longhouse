// @generated from openapi.json by scripts/generate/ios_api_models.py
// Do not edit by hand.
//
// The generated event DTOs intentionally reuse the hand-written JSONValue type.
// Decode with JSONDecoder.snakeCase so tool_input_json payload keys are preserved.

import Foundation

struct APIMachineSearchCoverage: Codable, Hashable, Sendable {
    let indexedSessions: Int
    let expectedSessions: Int
    let complete: Bool
    let laggingSessions: Int
    let providers: [String]?
    let oldestSessionAt: String?
    let newestSessionAt: String?
}

struct APIMachineSearchLaneFailure: Codable, Hashable, Sendable {
    let lane: String
    let statusCode: Int
    let code: String
    let message: String
    let reason: String?
}

struct APIProviderHistoryProgress: Codable, Hashable, Sendable {
    let provider: String
    let unit: String
    let inventorySourceCount: Int
    let inventorySourceBytes: Int
    let trackedSourceCount: Int
    let completeSourceCount: Int
    let observedUnits: Int
    let acknowledgedUnits: Int
    let remainingUnits: Int
    let exactTotal: Bool
    let inventoryCoverageComplete: Bool
}

struct APIHistoryImportProgress: Codable, Hashable, Sendable {
    let acknowledgedSourceBytes: Int
    let remainingSourceBytes: Int
    let acknowledgedRecords: Int
    let remainingRecords: Int
    let pendingOutboxCount: Int
    let pendingOutboxBytes: Int
    let blockedSourceCount: Int
    let blockedBytes: Int
    let latestBlockKind: String?
    let providers: [APIProviderHistoryProgress]?
}

struct APIProviderSourceInventory: Codable, Hashable, Sendable {
    let provider: String
    let sourceCount: Int
    let sourceBytes: Int
    let walBytes: Int
    let footprintBytes: Int
    let oldestModifiedAtMs: Int?
    let newestModifiedAtMs: Int?
}

struct APISourceInventory: Codable, Hashable, Sendable {
    let schemaVersion: Int
    let generation: Int
    let contentSha256: String
    let observedAt: String
    let scanDurationMs: Int
    let scanErrorCount: Int
    let sourceCount: Int
    let sourceBytes: Int
    let walBytes: Int
    let footprintBytes: Int
    let providers: [APIProviderSourceInventory]?
}

struct APIHistoryImportSnapshot: Codable, Hashable, Sendable {
    let state: String
    let inventory: APISourceInventory?
    let progress: APIHistoryImportProgress?
}

struct APITimelineHistoryImportResponse: Codable, Hashable, Sendable {
    let deviceId: String
    let historyImport: APIHistoryImportSnapshot
}

struct APILastTurnResponse: Codable, Hashable, Sendable {
    let durationMs: Int
    let endedAt: String
    let eventId: String?
    let outcome: String?
    let pendingBackgroundAgents: Int?
}

struct APISessionCapabilitiesResponse: Codable, Hashable, Sendable {
    let liveControlAvailable: Bool?
    let hostReattachAvailable: Bool?
    let replyToLiveSessionAvailable: Bool?
    let canFollowUp: Bool?
    let canSteerActiveTurn: Bool?
    let displayLabel: String?
    let displayDetail: String?
    let displayTone: String?
    let inputMode: String?
    let defaultInputIntent: String?
    let composerEnabled: Bool?
    let composerPlaceholder: String?
    let targetMachineName: String?
    let targetMachineOnline: Bool?
    let continuationEscalatesApproval: Bool?
    let composerDisabledReason: String?
    let sendDisabledReason: String?
    let controlLabel: String?
    let observeOnly: Bool?
    let searchOnly: Bool?
    let stalenessReason: String?
    let canSendInput: Bool?
    let canInterrupt: Bool?
    let canTerminate: Bool?
    let canTailOutput: Bool?
    let canResume: Bool?
    let turnState: String?
    let canStartTurn: Bool?
    let startTurnBlockedBy: String?
    let canInterruptActiveTurn: Bool?
    let attachImages: Bool?
}

struct APISessionChecklistCountsResponse: Codable, Hashable, Sendable {
    let total: Int
    let done: Int
    let inProgress: Int?
}

struct APISessionChecklistItemResponse: Codable, Hashable, Sendable {
    let id: String?
    let title: String
    let status: String
    let activeTitle: String?
    let group: String?
}

struct APISessionChecklistResponse: Codable, Hashable, Sendable {
    let items: [APISessionChecklistItemResponse]?
    let counts: APISessionChecklistCountsResponse
    let currentTitle: String?
    let updatedAt: String
    let providerTool: String?
    let explanation: String?
    let truncated: Bool?
    let state: String?
}

struct APISessionControlResponse: Codable, Hashable, Sendable {
    let deviceId: String?
    let attachCommand: String?
}

struct APISessionCronResponse: Codable, Hashable, Sendable {
    let id: String
    let schedule: String
    let recurring: Bool?
    let prompt: String?
}

struct APISessionGoalResponse: Codable, Hashable, Sendable {
    let objective: String
    let status: String
    let at: String
    let tokensUsed: Int?
    let tokenBudget: Int?
    let timeUsedSeconds: Int?
}

struct APISessionInputReceiptResponse: Codable, Hashable, Sendable {
    let clientRequestId: String?
    let intent: String
    let status: String
    let text: String?
    let origin: String?
    let createdAt: String?
    let eventId: String?
    let turnState: String?
}

struct APISessionRecapResponse: Codable, Hashable, Sendable {
    let text: String
    let at: String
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
    case stale = "stale"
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
    let label: String
    let description: String?
    let value: String?
}

struct APISessionPauseQuestionResponse: Codable, Hashable, Sendable {
    let id: String
    let header: String?
    let question: String
    let multiSelect: Bool?
    let options: [APISessionPauseQuestionOptionResponse]?
}

struct APISessionPauseRequestProjectionResponse: Codable, Hashable, Sendable {
    let id: String
    let sessionId: String
    let runtimeKey: String
    let kind: String
    let status: String
    let provider: String
    let canRespond: Bool
    let title: String?
    let summary: String?
    let toolName: String?
    let questions: [APISessionPauseQuestionResponse]?
    let occurredAt: String?
    let lastSeenAt: String?
    let resolvedAt: String?
    let expiresAt: String?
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
    let truthTier: APITruthTier
    let signalTier: APISignalTier
    let state: APIPresenceState?
    let tone: APITone
    let headline: String
    let detail: String?
    let phaseLabel: String
    let compactToolLabel: String?
    let isLive: Bool
    let isExecuting: Bool
    let needsAttention: Bool
    let isIdle: Bool
    let isStalled: Bool
    let isManagedLocalTruth: Bool
    let hasSignal: Bool
    let controlPath: APIControlPath
    let activityRecency: APIActivityRecency
    let lifecycle: APILifecycle
    let hostState: APIHostState
    let terminalReason: APITerminalReason?
    let pauseRequest: APISessionPauseRequestProjectionResponse?
}

struct APISessionActivityFacts: Codable, Hashable, Sendable {
    let state: String
    let rawKind: String?
    let tool: String?
    let source: String?
    let observedAt: String?
    let validUntil: String?
}

struct APISessionActionAvailability: Codable, Hashable, Sendable {
    let state: String
    let reason: String?
}

struct APISessionControlActions: Codable, Hashable, Sendable {
    let startTurn: APISessionActionAvailability?
    let sendInput: APISessionActionAvailability
    let interrupt: APISessionActionAvailability
    let terminate: APISessionActionAvailability
    let reattach: APISessionActionAvailability
    let resume: APISessionActionAvailability
    let branch: APISessionActionAvailability?
}

struct APISessionControlFacts: Codable, Hashable, Sendable {
    let ownership: String
    let connection: String
    let connectionId: JSONValue?
    let leaseGeneration: String?
    let controlPlane: String?
    let terminalAttached: Bool?
    let observedAt: String?
    let validUntil: String?
    let actions: APISessionControlActions
}

struct APISessionDelegationProgress: Codable, Hashable, Sendable {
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
    let stepLabel: String?
}

struct APISessionDelegationTaskResponse: Codable, Hashable, Sendable {
    let id: String
    let kind: String
    let status: String
    let description: String?
    let agentType: String?
    let model: String?
    let isFork: Bool?
    let parentAgentId: String?
    let spawnDepth: Int?
    let firstObservedAt: String?
    let startedAt: String?
    let lastActivityAt: String?
    let sessionId: String?
    let userMessages: Int?
    let assistantMessages: Int?
    let toolCalls: Int?
    let registeredAt: String?
    let lastLiveObservedAt: String?
    let `internal`: Bool?
    let nativeProgress: APISessionDelegationProgress?
    let endedAt: String?
}

struct APISessionDelegationFacts: Codable, Hashable, Sendable {
    let state: String?
    let count: Int?
    let kinds: [String: Int]?
    let items: [APISessionDelegationTaskResponse]?
    let recentItems: [APISessionDelegationTaskResponse]?
    let blocksParent: Bool?
    let source: String?
    let observedAt: String?
    let validUntil: String?
}

struct APISessionDispositionFacts: Codable, Hashable, Sendable {
    let state: String
    let closedAt: String?
    let closeReason: String?
}

struct APISessionHostFacts: Codable, Hashable, Sendable {
    let state: String
    let observedAt: String?
}

struct APISessionLaunchFacts: Codable, Hashable, Sendable {
    let state: String
    let errorCode: String?
    let errorMessage: String?
}

struct APISessionPendingInteractionFacts: Codable, Hashable, Sendable {
    let id: String
    let kind: String
    let openedAt: String?
    let resolvedAt: String?
    let providerRequestId: String?
    let canRespond: Bool?
}

struct APISessionPresentationLabel: Codable, Hashable, Sendable {
    let key: String
    let label: String
    let tone: String
    let observedAt: String?
}

struct APISessionPresentationSignal: Codable, Hashable, Sendable {
    let state: String
    let validUntil: String?
}

struct APISessionPresentation: Codable, Hashable, Sendable {
    let primary: APISessionPresentationLabel?
    let signal: APISessionPresentationSignal?
    let access: APISessionPresentationLabel?
    let transcript: APISessionPresentationLabel?
}

struct APISessionRunFacts: Codable, Hashable, Sendable {
    let id: String?
    let lifecycle: String
    let startedAt: String?
    let endedAt: String?
    let endReason: String?
}

struct APISessionTranscriptFacts: Codable, Hashable, Sendable {
    let convergence: String
    let sourceRevision: Int?
    let durableRevision: Int?
    let renderRevision: Int?
    let transcriptRevision: Int?
    let lastAppendAt: String?
    let searchable: Bool?
    let liveObservation: Bool?
}

struct APISessionToolCall: Codable, Hashable, Sendable {
    let toolCallId: String
    let tool: String
    let status: String
    let headline: String?
    let startedAt: String?
}

struct APISessionTurnFacts: Codable, Hashable, Sendable {
    let startedAt: String?
    let activeCallCount: Int?
    let leadCall: APISessionToolCall?
}

struct APISessionStateFacts: Codable, Hashable, Sendable {
    let stateContractVersion: Int?
    let presentationPolicyVersion: Int?
    let mode: String
    let disposition: APISessionDispositionFacts
    let launch: APISessionLaunchFacts?
    let run: APISessionRunFacts?
    let activity: APISessionActivityFacts
    let delegation: APISessionDelegationFacts?
    let turn: APISessionTurnFacts?
    let control: APISessionControlFacts
    let pendingInteraction: APISessionPendingInteractionFacts?
    let transcript: APISessionTranscriptFacts
    let host: APISessionHostFacts
    let workingSet: String?
    let unread: Bool?
    let lastResultAt: String?
    let lastResultOutcome: String?
    let doneAt: String?
    let lastUserInputAt: String?
    let presentation: APISessionPresentation
    let commitSeq: Int?
}

struct APISessionSyncWarningResponse: Codable, Hashable, Sendable {
    let status: String
    let deviceId: String
    let headline: String
    let detail: String?
}

struct APISessionTranscriptPreviewResponse: Codable, Hashable, Sendable {
    let eventId: Int
    let text: String
    let role: String?
    let toolName: String?
    let toolInputJson: JSONValue?
    let toolOutputText: String?
    let toolCallId: String?
    let toolCallState: String?
    let toolIntent: String?
    let toolIntentSource: String?
    let toolTarget: String?
    let kind: String?
    let eventOrigin: String
    let timestamp: String?
    let isProvisional: Bool
    let isComplete: Bool?
    let contentCursor: String?
    let isStale: Bool?
    let staleReason: String?
}

struct APISessionWorktreeResponse: Codable, Hashable, Sendable {
    let name: String?
    let branch: String?
    let path: String?
    let originalCwd: String?
    let originalBranch: String?
}

struct APITimelineBadgePresentationResponse: Codable, Hashable, Sendable {
    let label: String
    let tone: String
}

struct APITimelineStatusPresentationResponse: Codable, Hashable, Sendable {
    let label: String
    let tone: String
    let seenAt: String?
    let seenAtPrefix: String
}

struct APITimelineCardPresentationResponse: Codable, Hashable, Sendable {
    let ownership: APITimelineBadgePresentationResponse
    let status: APITimelineStatusPresentationResponse
    let borderTone: String?
}

struct APISessionRateLimitResponse: Codable, Hashable, Sendable {
    let kind: String
    let percentUsed: Double?
    let resetsAt: String?
}

struct APIUsageLatestResponse: Codable, Hashable, Sendable {
    let model: String?
    let effort: String?
    let contextTokens: Int
    let contextWindow: Int?
    let contextWindowSource: String?
    let compactionThreshold: Int?
    let outputTokens: Int
    let thinkingTokens: Int?
    let usedPercent: Double?
    let costUsd: Double?
    let cumulativeDurationMs: Int?
    let rateLimits: [APISessionRateLimitResponse]?
    let at: String
    let label: String
}

struct APISessionResponse: Codable, Hashable, Sendable {
    let id: String
    let originKind: String?
    let provider: String
    let providerSessionId: String?
    let project: String?
    let deviceId: String?
    let environment: String?
    let cwd: String?
    let gitRepo: String?
    let gitBranch: String?
    let startedAt: String
    let endedAt: String?
    let userMessages: Int
    let assistantMessages: Int
    let toolCalls: Int
    let lastActivityAt: String?
    let timelineAnchorAt: String?
    let runtimePhase: String?
    let phaseStartedAt: String?
    let lastProgressAt: String?
    let runtimeSource: String?
    let terminalState: String?
    let runtimeVersion: Int?
    let status: String?
    let presenceState: String?
    let presenceTool: String?
    let presenceUpdatedAt: String?
    let lastLiveAt: String?
    let displayPhase: String?
    let activeTool: String?
    let confidence: String?
    let summary: String?
    let summaryTitle: String?
    let anchorTitle: String?
    let timelineTitle: String?
    let titleState: String?
    let titleSource: String?
    let hiddenFromDefaultTimeline: Bool?
    let launchActor: String?
    let launchSurface: String?
    let summaryStatus: String?
    let firstUserMessage: String?
    let matchEventId: JSONValue?
    let matchSnippet: String?
    let matchRole: String?
    let matchScore: Double?
    let threadRootSessionId: String
    let threadHeadSessionId: String
    let threadContinuationCount: Int
    let continuedFromSessionId: String?
    let continuationKind: String?
    let originLabel: String?
    let homeLabel: String?
    let branchedFromEventId: Int?
    let isWritableHead: Bool?
    let isSidechain: Bool?
    let control: APISessionControlResponse?
    let capabilities: APISessionCapabilitiesResponse
    let sessionState: APISessionStateFacts
    let runtimeDisplay: APISessionRuntimeDisplayResponse
    let transcriptPreview: APISessionTranscriptPreviewResponse?
    let inputReceipts: [APISessionInputReceiptResponse]?
    let lastTurn: APILastTurnResponse?
    let recap: APISessionRecapResponse?
    let goal: APISessionGoalResponse?
    let syncWarning: APISessionSyncWarningResponse?
    let checklist: APISessionChecklistResponse?
    let selectedModel: String?
    let selectedEffort: String?
    let usageLatest: APIUsageLatestResponse?
    let permissionMode: String?
    let providerTitle: String?
    let worktree: APISessionWorktreeResponse?
    let sessionCrons: [APISessionCronResponse]?
    let pendingBackgroundAgentCount: Int?
    let timelineCard: APITimelineCardPresentationResponse
    let userHiddenFromTimeline: Bool?
    let executionLifetime: String?
}

struct APITimelineSessionCardResponse: Codable, Hashable, Sendable {
    let threadId: String
    let timelineAnchorAt: String?
    let head: APISessionResponse
    let continuationCount: Int
    let startedOriginLabel: String?
    let headOriginLabel: String?
}

struct APITimelineSessionsListResponse: Codable, Hashable, Sendable {
    let sessions: [APITimelineSessionCardResponse]
    let total: Int
    let hasRealSessions: Bool?
    let lanes: [String]?
    let degraded: [APIMachineSearchLaneFailure]?
    let coverage: APIMachineSearchCoverage?
    let historyImports: [APITimelineHistoryImportResponse]?
}

struct APISessionThreadResponse: Codable, Hashable, Sendable {
    let rootSessionId: String
    let headSessionId: String
    let sessions: [APISessionResponse]
}

struct APIEventMediaRefResponse: Codable, Hashable, Sendable {
    let sha256: String
    let mediaState: String
    let mimeType: String?
    let byteSize: Int?
    let blobUrl: String
    let thumbUrl: String?
    let width: Int?
    let height: Int?
    let sourcePath: String?
    let sourceOffset: Int?
    let jsonPointer: String?
    let originalKind: String
}

struct APIInputOriginResponse: Codable, Hashable, Sendable {
    let authoredVia: String
    let origin: String?
    let sessionInputId: Int?
    let clientRequestId: String?
    let attachmentUrls: [String]?
}

struct APIItemFactsResponse: Codable, Hashable, Sendable {
    let kind: String?
    let phase: String?
    let phaseSource: String?
    let visibility: String?
    let intent: String?
    let endReason: String?
    let outcome: String?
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
    let key: String
    let label: String
    let executable: String
    let subcommands: [String]?
    let count: Int?
}

struct APIShellCommandSummaryResponse: Codable, Hashable, Sendable {
    let version: Int
    let confidence: String
    let operations: [APIShellSummaryOperationResponse]?
    let candidateCount: Int?
    let truncated: Bool?
    let dynamic: Bool?
    let parseError: String?
    let parserId: String
    let shapeRegistryVersion: Int
}

struct APIToolPresentationChildResponse: Codable, Hashable, Sendable {
    let version: Int
    let childId: String
    let disposition: String
    let toolName: String
    let label: String
    let icon: String
    let color: String
    let tier: String
    let aggregate: String?
    let mcpNamespace: String?
    let toolInputJson: JSONValue?
    let ruleId: String
    let sourceSpan: [Int]?
    let inputComplete: Bool?
    let resultForwarded: Bool?
}

struct APIToolPresentationResponse: Codable, Hashable, Sendable {
    let version: Int
    let disposition: String
    let toolName: String
    let sourceToolName: String
    let executionMethod: String?
    let label: String
    let icon: String
    let color: String
    let tier: String
    let aggregate: String?
    let mcpNamespace: String?
    let toolInputJson: JSONValue?
    let ruleId: String
    let wrapperRecedes: Bool?
    let children: [APIToolPresentationChildResponse]?
    let shellSummary: APIShellCommandSummaryResponse?
}

struct APITurnEndResponse: Codable, Hashable, Sendable {
    let durationMs: Int
    let endedAt: String
    let messageCount: Int?
    let outcome: String?
    let stopHookContinued: Bool?
    let stopHookSummary: String?
    let source: String?
    let pendingBackgroundAgents: Int?
}

struct APIEventResponse: Codable, Hashable, Sendable {
    let id: JSONValue
    let cursor: String?
    let role: String
    let contentText: String?
    let interactionKind: String?
    let item: APIItemFactsResponse?
    let rawContentText: String?
    let inputOrigin: APIInputOriginResponse?
    let turnEnd: APITurnEndResponse?
    let toolName: String?
    let toolInputJson: JSONValue?
    let toolOutputText: String?
    let toolOutputTruncated: Bool?
    let toolOutputOriginalChars: Int?
    let toolInputTruncated: Bool?
    let toolOutputFailed: Bool?
    let toolCallId: String?
    let toolPresentation: APIToolPresentationResponse?
    let toolIntent: String?
    let toolIntentSource: String?
    let toolTarget: String?
    let messagePhase: String?
    let reasoningWithheld: Bool?
    let taskNotification: [String: JSONValue]?
    let waitingBackgroundAgents: Int?
    let apiError: [String: JSONValue]?
    let timestamp: String
    let inActiveContext: Bool?
    let branchId: Int?
    let isHeadBranch: Bool?
    let eventOrigin: String?
    let provisionalState: String?
    let provisionalCursor: String?
    let provisionalComplete: Bool?
    let reconciledEventId: Int?
    let toolCallState: APIToolCallState?
    let mediaRefs: [APIEventMediaRefResponse]?
}

struct APITranscriptActionResponse: Codable, Hashable, Sendable {
    let id: String
    let kind: String
    let provider: String?
    let source: String?
    let providerReason: String?
    let eventId: Int?
}

struct APISessionProjectionItemResponse: Codable, Hashable, Sendable {
    let kind: String
    let sessionId: String
    let timestamp: String
    let event: APIEventResponse?
    let action: APITranscriptActionResponse?
    let continuedFromSessionId: String?
    let continuationKind: String?
    let originLabel: String?
    let parentOriginLabel: String?
    let parentContinuationKind: String?
    let branchedFromEventId: Int?
}

struct APISessionProjectionResponse: Codable, Hashable, Sendable {
    let rootSessionId: String
    let focusSessionId: String
    let headSessionId: String
    let pathSessionIds: [String]
    let items: [APISessionProjectionItemResponse]
    let total: Int
    let pageOffset: Int?
    let branchMode: String?
    let abandonedEvents: Int?
    let generationId: String?
    let nextCursor: String?
    let hasMore: Bool?
}

struct APISessionWorkspaceRevisionResponse: Codable, Hashable, Sendable {
    let latestEventId: JSONValue?
    let latestSessionUpdatedAt: String?
    let latestRuntimeSignalAt: String?
    let runtimeVersionSum: Int?
    let pauseRequestCount: Int?
    let pauseRequestFingerprint: String?
    let managedControlCount: Int?
    let managedControlFingerprint: String?
    let livePreviewUpdatedAt: String?
    let threadSessionCount: Int?
    let fingerprint: String
}

struct APISessionWorkspaceResponse: Codable, Hashable, Sendable {
    let session: APISessionResponse
    let thread: APISessionThreadResponse
    let projection: APISessionProjectionResponse
    let workspaceRevision: APISessionWorkspaceRevisionResponse
    let controlOnly: Bool?
}

struct APISessionMobileTailResponse: Codable, Hashable, Sendable {
    let session: APISessionResponse
    let projection: APISessionProjectionResponse
    let snapshotEventId: JSONValue?
    let workspaceRevision: APISessionWorkspaceRevisionResponse
    let pageAnchor: String?
}

struct APIConsoleTurnReceiptResponse: Codable, Hashable, Sendable {
    let turnId: String
    let receiptId: String?
    let runId: String?
    let state: String
    let origin: String?
    let isFresh: Bool?
}

struct APISessionInputAttachmentSummary: Codable, Hashable, Sendable {
    let filename: String
    let mimeType: String
    let byteSize: Int
}

struct APIQueuedInputSummary: Codable, Hashable, Sendable {
    let id: Int?
    let liveInputId: String?
    let clientRequestId: String?
    let durableEventId: String?
    let text: String
    let origin: String?
    let intent: String
    let status: String
    let disposition: String?
    let deliveryStatus: String?
    let lastError: String?
    let createdAt: String?
    let attachments: [APISessionInputAttachmentSummary]?
    let turn: APIConsoleTurnReceiptResponse?
}

struct APISessionInputResponse: Codable, Hashable, Sendable {
    let outcome: String
    let disposition: String?
    let inputId: Int?
    let liveInputId: String?
    let clientRequestId: String?
    let turn: APIConsoleTurnReceiptResponse?
    let intent: String
    let queued: [APIQueuedInputSummary]?
}

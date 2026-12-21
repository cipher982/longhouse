import Foundation
import SwiftUI

@MainActor
final class SessionViewModel: ObservableObject {
    struct PendingRealtimeTelemetry {
        let latestEventId: Int
        let serverFanoutAtMs: Int64?
        let clientReceivedAtMs: Int64
        let clockSkewMs: Int
        let catalogCommitSeq: Int64?
        let pubsubSeq: Int?
    }
    static let workingConsoleTurnStates: Set<String> = [
        "starting",
        "active",
        "draining",
    ]

    @Published var detail: SessionDetail? {
        didSet {
            refreshQueuedIndicator()
            refreshSubmittedInputReceipts()
            if oldValue?.stateFacts.delegation != detail?.stateFacts.delegation { rebuildRoster() }
        }
    }
    /// Viewer transport only. A connected stream is not provider liveness.
    @Published private(set) var realtimeConnection: SessionRealtimeConnection = .disconnected
    @Published private(set) var hostUpdateState = HostUpdateState()
    @Published private(set) var hostUpdateNow = Date()
    // Benchmark-only attribution. These deliberately are not @Published: the
    // subsequent transcript mutation owns the SwiftUI invalidation, preventing
    // an extra render of the previous snapshot under the next revision number.
    private(set) var benchmarkSourceRevision: Int?
    private(set) var benchmarkSourceOperation: String?
    /// Bumped by every mutation of a transcript payload input. Handing the
    /// transcript to WebKit means JSON-encoding and base64ing every row, and
    /// SwiftUI re-runs the session screen's body — and so `updateUIView` — on
    /// every invalidation, a composer keystroke included. This counter is how
    /// `WebTranscriptView` tells "the parent changed" from "the transcript
    /// changed". Keep it on every stored property the payload reads.
    private(set) var transcriptRevision: UInt64 = 0
    /// Only inputs consumed by the projection invalidate an in-flight tail
    /// build. Worker metadata and renderer errors affect WebKit payloads, but
    /// cannot make a detached timeline build stale.
    private(set) var timelineBuildRevision: UInt64 = 0
    /// Version of the durable projection inputs, independent of `items`.
    /// Detached builders must not publish rows from before a tail/history
    /// commit that happened while they were suspended.
    private(set) var transcriptInputRevision: UInt64 = 0

    /// The served projection (with the live preview folded in) the transcript
    /// document presents. Grouping into rows happens in the document, in the
    /// shared TypeScript model, not here.
    @Published var items: [SessionProjectionItem] = [] {
        didSet {
            transcriptRevision &+= 1
            timelineBuildRevision &+= 1
        }
    }
    /// Workers this session spawned, attached to the tool rows that spawned them.
    @Published var subagents: [SessionSubagent] = [] {
        didSet {
            transcriptRevision &+= 1
            guard oldValue != subagents else { return }
            rebuildRoster()
        }
    }
    // Rebuild on work updates only, never on a composer keystroke.
    @Published private(set) var roster = SubagentRoster()
    private var childReferences: [SubagentReference] = [] {
        didSet { rebuildRoster() }
    }

    private func rebuildRoster() {
        let next = SubagentRoster(
            parentSessionId: activeSessionId,
            children: subagents,
            references: childReferences,
            facts: detail?.stateFacts.delegation
        )
        if roster.transcriptChildren != next.transcriptChildren {
            transcriptRevision &+= 1
            pendingRealtimePreviewBuild?.subagents = next.transcriptChildren
        }
        roster = next
    }

    /// Refresh the embedded transcript as well as the roster at the first
    /// evidence deadline, even if the parent stream stays quiet.
    func expireSubagents(at deadline: Date?) async {
        guard let deadline else { return }
        do {
            while deadline > Date() {
                try await Task.sleep(for: .seconds(max(0, deadline.timeIntervalSinceNow)))
            }
        } catch { return }
        guard !Task.isCancelled, roster.nextDeadline == deadline else { return }
        let now = Date()
        let current = subagents.map { $0.expiringLiveStatus(at: now) }
        if current != subagents {
            subagents = current
        } else {
            rebuildRoster()
        }
    }

    /// Full tool bodies loaded for rows a lite page sent as previews.
    @Published private(set) var liteBodies = LiteBodyState() { didSet { transcriptRevision &+= 1 } }
    /// Blocking load error: only set when there is genuinely nothing to show
    /// (no cache, never loaded). Drives the full-screen error overlay.
    @Published var errorMessage: String? { didSet { transcriptRevision &+= 1 } }
    /// Non-blocking refresh failure: set when a reconnect/refresh fails but we
    /// already have cached content on screen. Drives a thin banner over the
    /// transcript instead of erasing it.
    @Published var refreshErrorMessage: String?
    @Published var isInitialLoading = true
    /// True after a cached or network transcript snapshot has been accepted.
    /// It stays true for a valid empty session, and gates the composer during
    /// cold-load errors so metadata cannot make sends appear prematurely.
    @Published private(set) var hasLoadedTranscript = false
    /// The watermark attached to the payload whose frame WebKit has actually
    /// presented. It is intentionally nil while a newer payload is in flight.
    @Published private(set) var renderedTranscriptReadThrough: String?
    /// Watermark for the accepted transcript payload currently being prepared.
    /// It travels with the render receipt; session metadata alone cannot prove
    /// that these rows have appeared on screen.
    @Published private(set) var transcriptReadThrough: String?
    /// True only after the mounted transcript document has presented a frame.
    /// Having cached rows is not the same thing as having pixels on screen.
    @Published private(set) var isTranscriptFrameReady = false
    /// A failed frame acknowledgement must reveal a retryable native error,
    /// not leave the restoring surface spinning forever.
    @Published private(set) var transcriptRendererErrorMessage: String?
    /// Monotonic retry nonce used to force WebKit to render an unchanged
    /// payload again after a frame acknowledgement failure.
    @Published private(set) var transcriptRenderRetryRevision: UInt64 = 0
    @Published var isSending = false
    @Published private(set) var isStoppingConsoleWork = false
    @Published var stopErrorMessage: String?
    @Published var isRespondingToPauseRequest = false
    /// Frames received on the workspace stream, for the dock's activity strip.
    let activity = ActivityPulseStore()
    @Published var pauseResponseErrorMessage: String?
    /// The request `pauseResponseErrorMessage` belongs to. A failed answer to
    /// one question must not show under the next one, as the web panel clears
    /// its error per request.
    @Published private(set) var pauseResponseErrorRequestId: String?
    @Published var resumeIntent: SessionResumeIntent?
    @Published var branchMessage: String = ""
    @Published var isBranching = false
    @Published var branchErrorMessage: String?
    /// Set when a branch or continuation starts, so the view can follow it.
    @Published var branchedSessionId: String?
    @Published var lastCreatedWasContinuation = false
    @Published var continuationTargets: [SessionContinuationTarget] = []
    @Published var selectedContinuationTargetId: String? = nil
    var confirmedSummaryDeviceId: String?
    @Published var selectedContinuationMachineName: String = ""
    @Published var selectedContinuationCwd: String = ""
    @Published var isContinuing = false
    @Published var continuationErrorMessage: String?
    @Published var isPreparingResume = false
    @Published var resumeErrorMessage: String?
    var transcriptDiagnostics: RenderBeaconReporter.WebKitDiagnostics?
    /// Most recent send outcome so the UI can distinguish an immediate
    /// dispatch from a queued input without pretending the latter was sent.
    @Published var lastSendOutcome: SessionInputOutcome?
    @Published var queuedInputCount: Int = 0
    /// How many of those were queued by another sender (an agent's `continue`,
    /// the web, directed input, another device): real, but not visible as a
    /// bubble here, so the count needs to say so.
    @Published var queuedElsewhereCount: Int = 0
    @Published var failedInputCount: Int = 0
    @Published var submittedInputs: [SubmittedInput] = [] { didSet { transcriptRevision &+= 1 } }
    /// Identity-bound prompt for the one rejected steer awaiting an explicit
    /// Follow up instead decision. Its transcript row is hidden while this prompt
    /// is visible, so one operation has one visible owner.
    @Published var turnEndedDraft: TurnEndedInput?
    /// Sends with a POST in flight or an automatic resend scheduled. A receipt
    /// fetch that finds no record of one of these proves nothing yet.
    private var sendsInFlight: Set<String> = []

    var pollTask: Task<Void, Never>?
    var prefetchTask: Task<Void, Never>?
    var realtimeRefreshRetryTask: Task<Void, Never>?
    private var primaryDetailTask: Task<Void, Never>?
    var stateDeltaFallbackTask: Task<Void, Never>?
    var pendingProjection: (sequence: Int, revision: Int, delta: SessionWorkspaceStream.ProjectionDelta?)?
    var projectionFallbackTask: Task<Void, Never>?
    /// A native-chrome wake that arrives while the primary request is in
    /// flight gets one coalesced follow-up instead of being lost.
    private var primaryDetailRefreshPending = false
    private var primaryDetailRequestToken = 0
    private var subagentsTask: Task<Void, Never>?
    private var subagentsRefreshPending = false
    private var subagentsRequestToken = 0
    var routeLoadGeneration = 0
    var realtimePaused = false
    var tailRefreshTask: Task<Void, Error>?
    var activeTailRefreshToken: Int?
    var nextTailRefreshToken = 0
    var realtimeRefreshFailureCount = 0
    var stream: SessionWorkspaceStreamSource?
    var streamTask: Task<Void, Never>?
    var streamConnected: Bool = false
    /// The server process epoch last accepted by this route. A pubsub cursor
    /// from another epoch cannot be used to infer transcript continuity.
    var streamEpoch: String?

    /// Guards against an auth-refresh→reconnect→401 loop: we attempt at most
    /// one refresh per stream session, reset once a connection succeeds.
    var hasRealtimeStreamTaskForTesting: Bool { streamTask != nil }
    /// True while a durable tail refresh is in flight. The realtime wake loop
    /// reads this as "a refresh is still running" and re-arms on it, so a
    /// refresh that has finished must never leave this true: the loop would
    /// join a completed task, never suspend, and pin the main actor forever.
    var hasTailRefreshInFlightForTesting: Bool { tailRefreshTask != nil }
    var pendingRealtimeTelemetry: PendingRealtimeTelemetry?
    var activeSessionId: String?
    var activeServerURL: String?
    /// Auth/login generation is part of the pending-intent scope. A cookie
    /// rotation or tenant switch must not reuse the previous route's
    /// submitted rows or receipt reconciliation.
    private var activeAuthGeneration: String?
    var lastWorkspaceEvents: [SessionEvent] = []
    /// Row ids of the last WebKit render, so a beacon times only rows a render added.
    var beaconRenderedEventIds: Set<String> = []
    var lastWorkspaceProjectionItems: [SessionProjectionItem] = []
    /// The head session of the last full tail read: a delta continues the held
    /// pages only from the same one. Render generations do not matter: rows
    /// keep their ids through a rebuild.
    var heldTailHeadSessionId: String?
    var lastFullTailReadAt: Date?
    var loadedProjectionItemCount = 0
    var totalProjectionItemCount = 0
    var tailHasMore: Bool?
    /// Older transcript rows exist that this view has not loaded.
    var hasOlderHistory: Bool {
        if let tailHasMore {
            return tailHasMore && tailNextCursor != nil
        }
        return loadedProjectionItemCount < totalProjectionItemCount
    }
    var tailSnapshotEventId: String?
    var tailNextCursor: String?
    var prefetchedOlderTail: SessionMobileTailResponse?
    /// The cursor the stored older page was fetched with. Prefetch identity is
    /// the cursor, not an offset: offsets are ignored by storage-v2 paging.
    var prefetchedOlderCursor: String?
    var prefetchedOlderSnapshotEventId: String?
    var prefetchInFlightCursor: String?
    var prefetchInFlightSnapshotEventId: String?
    var prefetchInFlightToken: Int?
    var nextPrefetchToken = 0
    var isLoadingOlder = false
    var realtimeRefreshTask: Task<Void, Never>?
    var realtimeRefreshRequestToken = 0
    var realtimeRefreshPending = false
    /// Wakes gathered for the next pass of the realtime loop. Only the
    /// stream's initial snapshot frame carries a watermark here; any other
    /// wake demands the conservative follow-up.
    var realtimeWakeSnapshotEventId: Int?
    var realtimeWakeNeedsFollowUp = false
    /// The newest durable event any tail response has shown, whether or not
    /// it was applied: what a joined refresh actually observed.
    var tailObservedEventId: Int?
    var historyFillStalledAtLoadedCount: Int?
    /// WebKit can measure a short document in the same callback that reports
    /// its first frame. Remember that request until MainActor records the frame.
    var historyFillPendingFirstFrame = false
    var readJourney: ClientJourney?
    var receivedTail = false
    var openWaterfall: SessionOpenWaterfall?
    /// Preview updates can arrive faster than the projection can be assembled
    /// native rows. Keep one detached build in flight and replace only its
    /// pending input; cancellation of a wrapper cannot interrupt a detached
    /// synchronous build.
    struct RealtimePreviewBuildRequest {
        let buildInput: [SessionProjectionItem]
        var subagents: [SessionSubagent]
        let preview: SessionTranscriptPreview?
        let transcriptReadThrough: String?
        var buildRevision: UInt64
        let sourceRevision: UInt64
        let routeGeneration: Int
        let sessionId: String
    }
    var realtimePreviewBuildTask: Task<Void, Never>?
    var pendingRealtimePreviewBuild: RealtimePreviewBuildRequest?
    var pendingTranscriptReadThrough: String?
    /// Receipts from a previous session must never make a replacement route
    /// look ready, even if its retry nonce happens to match.
    var transcriptRevisionFloor: UInt64 = 0
    /// Cache rows are an instant paint, not proof that the current network
    /// projection has been reconciled. The first accepted tail must publish
    /// even when the server fingerprint and preview happen to match the cache.
    var transcriptRowsReconciled = false
    var transcriptRowsPublishedPreview: SessionTranscriptPreview?
    var detailWasLoadedFromTail = false
    var detailWasLoadedFromPrimary = false
    /// True once session facts arrived with the fresh tail response (never from
    /// disk cache alone), so cold-unread placement ignores stale snapshots.
    var hasFreshSessionFacts: Bool { detail != nil && detailWasLoadedFromTail }
    let apiFactory: (String) -> SessionWorkspaceClient?
    let streamFactory: (URL, String, Int?, String?) -> SessionWorkspaceStreamSource
    let enableRealtime: Bool
    /// Warm reopen and cold relaunch both come from here; the store owns which
    /// tier answers.
    let snapshotStore: TranscriptSnapshotStore?
    /// Unresolved payloads and receipt-only summaries survive process death;
    /// the summary is removed only when its exact transcript echo is linked.
    let pendingInputStore: PendingInputStore
    let realtimeRefreshRetryDelaysNanoseconds: [UInt64]
    var lastPubsubSeq: Int?
    var lastWorkspaceRevisionFingerprint: String?
    /// The receipts fingerprint the held input rows were read at (`inputs_sig`).
    var heldInputsSig: String?
    let initialTailLimit = 50
    /// The server's largest page. Lite pages carry tool bodies as previews, and
    /// a tool-heavy session stacks hundreds of events into a few rows, so
    /// larger pages mean fewer walls on the way back through history.
    let olderPageLimit = 200
    /// The server deduplicates a branch on its request id, so the id has to
    /// survive a retry of the same text: after a dropped response the first
    /// attempt may have succeeded, and a fresh id would start a second branch.
    /// Different text is a different request.
    var branchAttempt: (text: String, id: String)?
    var continuationAttempt: (text: String, deviceId: String, cwd: String, id: String)?
    /// Bumped on every route change so a body response for the previous
    /// session can never land in this one.
    var liteBodyGeneration: UInt64 = 0

    init(
        apiFactory: @escaping (String) -> SessionWorkspaceClient? = { LonghouseAPI(host: $0) },
        streamFactory: @escaping (URL, String, Int?, String?) -> SessionWorkspaceStreamSource = { baseURL, sessionId, sinceSeq, fingerprint in
            SessionWorkspaceStreamSource.live(
                baseURL: baseURL,
                sessionId: sessionId,
                sinceSeq: sinceSeq,
                knownWorkspaceFingerprint: fingerprint
            )
        },
        enableRealtime: Bool = true,
        snapshotStore: TranscriptSnapshotStore? = nil,
        pendingInputStore: PendingInputStore = .shared,
        realtimeRefreshRetryDelaysNanoseconds: [UInt64] = [
            1_000_000_000,
            2_000_000_000,
            5_000_000_000,
            10_000_000_000,
        ]
    ) {
        self.apiFactory = apiFactory
        self.streamFactory = streamFactory
        self.enableRealtime = enableRealtime
        self.snapshotStore = snapshotStore ?? (enableRealtime ? .shared : nil)
        self.pendingInputStore = pendingInputStore
        self.realtimeRefreshRetryDelaysNanoseconds = realtimeRefreshRetryDelaysNanoseconds
    }

    func start(sessionId: String, appState: AppState) async {
        let normalizedServerURL = TranscriptSnapshot.normalizedServerURL(appState.serverURL)
        let authGeneration = SharedAuthStore.authGeneration(for: normalizedServerURL)
        let sessionChanged = activeSessionId != sessionId
            || activeServerURL != normalizedServerURL
            || activeAuthGeneration != authGeneration
        if sessionChanged {
            routeLoadGeneration &+= 1
        }
        realtimePaused = false
        let startGeneration = routeLoadGeneration
        if !sessionChanged,
           tailRefreshTask != nil || primaryDetailTask != nil {
            // Scene activation can race the route task. The first opener
            // already owns cache/tail work; joining it here would read disk
            // again and wait on a second reload before the UI can settle.
            if enableRealtime, hasLoadedTranscript {
                if streamTask == nil {
                    startStream(sessionId: sessionId, appState: appState)
                }
                if pollTask == nil {
                    startVisiblePolling(sessionId: sessionId, appState: appState)
                }
            }
            return
        }
        var restoredFromCache = false
        var shouldRefreshCachedTail = false
        var initialTailTask: Task<Void, Never>?
        if sessionChanged {
            readJourney?.finish(.cancel)
            readJourney = ClientJourney(.read, host: appState.serverURL)
            receivedTail = false
            openWaterfall = SessionOpenWaterfall(sessionId: sessionId)
            if let api = apiFactory(appState.serverURL) {
                ClientDiagnosticsReporter.shared.sink = { payload in await api.postClientDiagnostics(payload) }
                // The channel has a sink now, so this is the first point the
                // previous run's outcome can actually be shipped.
                RunBreadcrumb.shared.reportPreviousRunIfNeeded()
            }
            transcriptReadThrough = nil
            hasLoadedTranscript = false
            activeSessionId = sessionId
            pendingTranscriptReadThrough = nil
            activeServerURL = normalizedServerURL
            activeAuthGeneration = authGeneration
            renderedTranscriptReadThrough = nil
            isInitialLoading = true
            isTranscriptFrameReady = false
            transcriptRendererErrorMessage = nil
            transcriptRenderRetryRevision = 0
            isStoppingConsoleWork = false
            stopErrorMessage = nil
            detail = nil
            detailWasLoadedFromTail = false
            detailWasLoadedFromPrimary = false

            items = []
            activity.reset()
            transcriptRowsReconciled = false
            subagents = []
            childReferences = []
            liteBodies = LiteBodyState()
            liteBodyGeneration &+= 1
            transcriptRowsPublishedPreview = nil
            submittedInputs = []
            let pendingAuthGeneration = SharedAuthStore.authGeneration(for: normalizedServerURL)
            let restoredPendingInputs = pendingInputStore.load(
                serverURL: normalizedServerURL,
                sessionId: sessionId,
                authGeneration: pendingAuthGeneration
            )
            restorePendingInputs(restoredPendingInputs)
            if !restoredPendingInputs.isEmpty {
                Task { [weak self] in
                    await self?.reconcilePendingInputs(
                        restoredPendingInputs,
                        sessionId: sessionId,
                        appState: appState,
                        authGeneration: pendingAuthGeneration
                    )
                }
            }
            loadedProjectionItemCount = 0
            totalProjectionItemCount = 0
            historyFillStalledAtLoadedCount = nil
            transcriptInputRevision &+= 1
            historyFillPendingFirstFrame = false
            transcriptDiagnostics = nil
            pendingRealtimeTelemetry = nil
            lastWorkspaceEvents = []
            beaconRenderedEventIds = []
            lastWorkspaceProjectionItems = []
            heldTailHeadSessionId = nil
            lastFullTailReadAt = nil
            realtimeRefreshTask?.cancel()
            realtimeRefreshTask = nil
            realtimeRefreshPending = false
            realtimePreviewBuildTask?.cancel()
            pendingRealtimePreviewBuild = nil
            tailSnapshotEventId = nil
            tailNextCursor = nil
            tailHasMore = nil
            prefetchedOlderTail = nil
            prefetchedOlderCursor = nil
            prefetchedOlderSnapshotEventId = nil
            prefetchInFlightCursor = nil
            prefetchInFlightSnapshotEventId = nil
            prefetchInFlightToken = nil
            prefetchTask?.cancel()
            prefetchTask = nil
            realtimeRefreshRetryTask?.cancel()
            realtimeRefreshRetryTask = nil
            tailRefreshTask?.cancel()
            tailRefreshTask = nil
            activeTailRefreshToken = nil
            cancelPrimaryDetailLoad()
            subagentsTask?.cancel()
            subagentsTask = nil
            lastPubsubSeq = nil
            lastWorkspaceRevisionFingerprint = nil
            heldInputsSig = nil
            streamEpoch = nil
            realtimeWakeSnapshotEventId = nil
            realtimeWakeNeedsFollowUp = false
            tailObservedEventId = nil
            transcriptRevisionFloor = transcriptRevision
            refreshErrorMessage = nil
            pauseResponseErrorMessage = nil
            // Start compact metadata and transcript networking together before
            // touching durable cache I/O. Cache hydration may still win first,
            // but a cold disk read can never delay the tail request.
            if let api = apiFactory(appState.serverURL) {
                loadPrimaryDetail(api: api, sessionId: sessionId)
                initialTailTask = Task { [weak self] in
                    await self?.reload(
                        sessionId: sessionId,
                        appState: appState,
                        refreshSecondary: false
                    )
                }
            }
            // Realtime is a third, independent lane. It starts immediately
            // after the small cache read so a persisted resume cursor is
            // available when the stream is constructed. The primary detail
            // and tail requests are already running and never wait for this
            // local metadata hydration.
            // Warm path: the in-process tier survives backgrounding while the
            // process lives. Cold path: the durable on-disk tier survives app
            // eviction, so a relaunch into a session renders the last-seen
            // transcript instead of a blank screen with a lone warning icon.
            if let snapshotStore {
                let restored = await snapshotStore.loadAsync(
                    serverURL: appState.serverURL,
                    sessionId: sessionId
                )
                guard activeSessionId == sessionId,
                      routeLoadGeneration == startGeneration,
                      !Task.isCancelled,
                      !realtimePaused
                else { return }
                if let restored {
                    let ageMs = Int(Date().timeIntervalSince(restored.snapshot.savedAt) * 1000)
                    openWaterfall?.mark(
                        "cache_hit",
                        "tier=\(restored.tier.rawValue) events=\(restored.snapshot.events.count) age_ms=\(ageMs)"
                    )
                    if !hasLoadedTranscript {
                        if await applySnapshot(
                            restored,
                            sessionId: sessionId,
                            generation: startGeneration
                        ) {
                            // A snapshot is an instant paint, not the source
                            // of truth. The already-started tail will
                            // reconcile it.
                            restoredFromCache = true
                            shouldRefreshCachedTail = true
                        }
                    } else {
                        // The tail may win the transcript race before disk
                        // hydration finishes. It does not carry the persisted
                        // stream resume cursor, so retain only resume metadata
                        // that the fresh tail has not already replaced.
                        adoptResumeMetadata(from: restored.snapshot)
                        openWaterfall?.mark("cache_discarded", "reason=tail_won")
                    }
                } else {
                    openWaterfall?.mark("cache_miss")
                }
            } else {
                openWaterfall?.mark("cache_miss")
            }
            if enableRealtime {
                startStream(sessionId: sessionId, appState: appState)
                startVisiblePolling(sessionId: sessionId, appState: appState)
            }
        } else {
            if enableRealtime {
                // Re-entry into an unresolved route must attach before the
                // cache/tail join too; the transcript lane is not a gate for
                // live status or control affordances.
                if streamTask == nil {
                    startStream(sessionId: sessionId, appState: appState)
                }
                if pollTask == nil {
                    startVisiblePolling(sessionId: sessionId, appState: appState)
                }
            }
            activeServerURL = normalizedServerURL
            if let api = apiFactory(appState.serverURL),
               detail == nil,
               primaryDetailTask == nil {
                // Keep compact chrome independent from a cold cache read.
                loadPrimaryDetail(api: api, sessionId: sessionId)
            }
            if isTranscriptFrameReady,
               hasLoadedTranscript,
               let api = apiFactory(appState.serverURL) {
                // Re-entry is an explicit secondary-lane refresh. Stream
                // wakes and ordinary polls do not need to refetch workers.
                loadSubagents(api: api, sessionId: sessionId)
            }
            // A scene transition can interrupt the first disk hydration while
            // leaving the same route mounted. Retry that cache lookup on
            // re-entry; otherwise an offline resume falls through to a blank
            // network-only load despite a valid saved transcript.
            if !hasLoadedTranscript,
               items.isEmpty,
               let snapshotStore {
                let restored = await snapshotStore.loadAsync(
                    serverURL: appState.serverURL,
                    sessionId: sessionId
                )
                guard activeSessionId == sessionId,
                      routeLoadGeneration == startGeneration,
                      !Task.isCancelled,
                      !realtimePaused
                else { return }
                if let restored {
                    openWaterfall?.mark(
                        "cache_hit",
                        "tier=\(restored.tier.rawValue) events=\(restored.snapshot.events.count)"
                    )
                    if await applySnapshot(
                        restored,
                        sessionId: sessionId,
                        generation: startGeneration
                    ) {
                        restoredFromCache = true
                        shouldRefreshCachedTail = true
                    }
                } else {
                    openWaterfall?.mark("cache_miss")
                }
            }
        }
        if let api = apiFactory(appState.serverURL),
           detail == nil,
           primaryDetailTask == nil {
            // Resume/re-entry can arrive with transcript content but without
            // route metadata; keep the primary lane independently recoverable.
            loadPrimaryDetail(api: api, sessionId: sessionId)
        }
        let hasContentOnScreen = restoredFromCache || hasLoadedTranscript || !items.isEmpty

        if hasContentOnScreen {
            // We already have something to show (hydrated from cache/disk, or
            // preserved across a pause). Reconcile in the background so a
            // failed refresh degrades to a banner instead of erasing the
            // transcript. This is the path that fixes the lock/unlock blank.
            if let api = apiFactory(appState.serverURL) {
                if (shouldRefreshCachedTail || !sessionChanged),
                   initialTailTask == nil {
                    Task { [weak self] in
                        await self?.refreshInBackground(
                            api: api,
                            sessionId: sessionId,
                            generation: startGeneration
                        )
                    }
                }
            }
            isInitialLoading = false
        } else {
            // Cold loads await the already-started tail task. Cached opens
            // intentionally return after cache paint while that task runs.
            if let initialTailTask {
                await initialTailTask.value
            } else {
                await reload(sessionId: sessionId, appState: appState, refreshSecondary: false)
            }
        }
        guard activeSessionId == sessionId,
              routeLoadGeneration == startGeneration,
              !Task.isCancelled,
              !realtimePaused
        else { return }
        guard enableRealtime else { return }
        // Cache resume metadata has now been applied, if available. The
        // primary and tail requests already ran independently while it was
        // being read; this is only a malformed-URL/re-entry safety net.
        if streamTask == nil {
            startStream(sessionId: sessionId, appState: appState)
        }
        if pollTask == nil {
            startVisiblePolling(sessionId: sessionId, appState: appState)
        }
    }

    /// Tear down realtime work (SSE + polling + prefetch) WITHOUT discarding
    /// the session identity or the rendered transcript. Use this for scene
    /// background/inactive: SSE over URLSession is foreground-only, so we must
    /// drop the connection, but the next `.active` should resume the same
    /// session and keep its content rather than treating unlock as a brand-new
    /// session open (which is what erased the transcript before).
    func pauseRealtime() {
        openWaterfall?.mark("pause")
        routeLoadGeneration &+= 1
        realtimePaused = true
        cancelProjectionWait()
        // A wake received before the background is rendered only after it:
        // timing it would time the background.
        pendingRealtimeTelemetry = nil
        // A metadata request has no value after the route leaves the
        // foreground. Cancel it with the rest of the route work; the next
        // active start will issue it again if the title is still unresolved.
        subagentsTask?.cancel()
        subagentsTask = nil
        subagentsRequestToken &+= 1
        subagentsRefreshPending = false
        cancelPrimaryDetailLoad()
        tailRefreshTask?.cancel()
        tailRefreshTask = nil
        activeTailRefreshToken = nil
        pollTask?.cancel()
        pollTask = nil
        prefetchTask?.cancel()
        prefetchTask = nil
        realtimeRefreshTask?.cancel()
        realtimeRefreshRequestToken &+= 1
        realtimeRefreshTask = nil
        realtimeRefreshPending = false
        realtimePreviewBuildTask?.cancel()
        pendingRealtimePreviewBuild = nil
        realtimeRefreshRetryTask?.cancel()
        realtimeRefreshRetryTask = nil
        realtimeRefreshFailureCount = 0
        prefetchInFlightCursor = nil
        prefetchInFlightSnapshotEventId = nil
        prefetchInFlightToken = nil
        streamTask?.cancel()
        streamTask = nil
        realtimeConnection = .disconnected
        if let oldStream = stream {
            Task { await oldStream.stop() }
        }
        stream = nil
        streamConnected = false
    }

    func handleMemoryWarning() {
        let hasPrefetch = prefetchedOlderTail != nil
        openWaterfall?.mark(
            "memory_warning",
            "events=\(lastWorkspaceEvents.count) items=\(items.count) has_prefetch=\(hasPrefetch)"
        )
        WebTranscriptWebViewPool.discardWarmSpare()
        prefetchTask?.cancel()
        prefetchTask = nil
        prefetchedOlderTail = nil
        prefetchedOlderCursor = nil
        prefetchedOlderSnapshotEventId = nil
        prefetchInFlightCursor = nil
        prefetchInFlightSnapshotEventId = nil
        prefetchInFlightToken = nil
    }

    /// Full teardown for genuine nav-away or session switch: stops realtime AND
    func stop() {
        openWaterfall?.mark("stop")
        readJourney?.finish(.cancel)
        openWaterfall = nil
        primaryDetailTask?.cancel()
        primaryDetailTask = nil
        stateDeltaFallbackTask?.cancel()
        stateDeltaFallbackTask = nil
        detailWasLoadedFromTail = false
        ClientDiagnosticsReporter.shared.flush()
        pauseRealtime()
        activeSessionId = nil
        activeServerURL = nil
    }

    func reload(
        sessionId: String,
        appState: AppState,
        refreshSecondary: Bool = true
    ) async {
        let requestGeneration = routeLoadGeneration
        // If we already have content on screen, a failed reload must degrade to
        // the non-destructive banner. Only a truly empty view earns the
        // full-screen blocking error.
        let hasContent = hasLoadedTranscript || !items.isEmpty || !submittedInputs.isEmpty
        if !hasLoadedTranscript {
            isInitialLoading = true
        }
        guard let api = apiFactory(appState.serverURL) else {
            if hasContent {
                refreshErrorMessage = "Invalid server URL"
            } else {
                errorMessage = "Invalid server URL"
            }
            isInitialLoading = false
            return
        }
        if detail == nil, primaryDetailTask == nil {
            loadPrimaryDetail(api: api, sessionId: sessionId)
        }

        openWaterfall?.mark("reload_start")
        do {
            try await refreshTail(api: api, sessionId: sessionId)
            guard isCurrentRoute(sessionId: sessionId, generation: requestGeneration) else { return }
            if refreshSecondary, isTranscriptFrameReady || items.isEmpty {
                // Explicit pull-to-refresh/re-entry is an intentional worker
                // refresh. The initial tail is intentionally data-only; the
                // first-frame hook owns the opening worker request.
                loadSubagents(api: api, sessionId: sessionId)
            }
            if errorMessage != nil {
                errorMessage = nil
            }
            if refreshErrorMessage != nil {
                refreshErrorMessage = nil
            }
        } catch is CancellationError {
            return
        } catch LonghouseAPIError.notAuthenticated {
            guard isCurrentRoute(sessionId: sessionId, generation: requestGeneration) else { return }
            if hasContent || hasLoadedTranscript || !items.isEmpty || !submittedInputs.isEmpty {
                refreshErrorMessage = "Session expired. Pull to refresh."
            } else {
                errorMessage = "Session expired."
            }
        } catch {
            guard isCurrentRoute(sessionId: sessionId, generation: requestGeneration) else { return }
            if hasContent || hasLoadedTranscript || !items.isEmpty || !submittedInputs.isEmpty {
                refreshErrorMessage = "Live update temporarily unavailable. Showing saved messages."
            } else {
                errorMessage = "Couldn't load session. Pull to refresh."
            }
        }
        guard isCurrentRoute(sessionId: sessionId, generation: requestGeneration) else { return }
        isInitialLoading = false
    }

    /// Fetch the compact session detail independently from the transcript
    /// projection. The detail route is the primary tier for navigation chrome;
    /// a tail response that wins the race remains authoritative and prevents a
    /// late detail response from replacing newer state.
    func isCurrentRoute(sessionId: String, generation: Int) -> Bool {
        activeSessionId == sessionId
            && routeLoadGeneration == generation
            && !realtimePaused
            && !Task.isCancelled
    }

    private func cancelPrimaryDetailLoad() {
        primaryDetailRequestToken &+= 1
        primaryDetailRefreshPending = false
        primaryDetailTask?.cancel()
        primaryDetailTask = nil
        stateDeltaFallbackTask?.cancel()
        stateDeltaFallbackTask = nil
    }

    func applyPrimaryDetail(_ loaded: SessionDetail) {
        guard shouldAcceptPrimaryDetail(loaded) else {
            openWaterfall?.mark("detail_discarded", "reason=older_primary")
            return
        }
        if detailWasLoadedFromTail, let existing = detail {
            // The compact lane serves no input receipts (only the
            // workspace tail does); its empty list must not erase
            // the queue line the tail last read.
            var compact = loaded
            compact.inputReceipts = nil
            detail = compact.preservingOptionalEnrichment(from: existing)
        } else {
            detail = loaded
        }
        detailWasLoadedFromPrimary = true
    }

    func scheduleStateDeltaFallback(api: SessionWorkspaceClient, sessionId: String) {
        stateDeltaFallbackTask?.cancel()
        stateDeltaFallbackTask = Task { [weak self] in
            try? await Task.sleep(nanoseconds: 2_000_000_000)
            guard !Task.isCancelled else { return }
            await MainActor.run {
                guard let self,
                      self.activeSessionId == sessionId,
                      !self.realtimePaused
                else { return }
                self.stateDeltaFallbackTask = nil
                self.loadPrimaryDetail(api: api, sessionId: sessionId)
            }
        }
    }

    func loadPrimaryDetail(api: SessionWorkspaceClient, sessionId: String) {
        // Compact detail is single-flight. A runtime/title wake arriving
        // while the opening request is in flight should not cancel that
        // request and pay a second handshake; one follow-up keeps the newest
        // chrome state from being lost.
        guard primaryDetailTask == nil else {
            primaryDetailRefreshPending = true
            return
        }
        primaryDetailRequestToken &+= 1
        let requestToken = primaryDetailRequestToken
        openWaterfall?.mark("detail_request_start")
        primaryDetailTask = Task { [weak self] in
            do {
                let loaded = try await api.sessionDetail(id: sessionId)
                guard !Task.isCancelled else { return }
                await MainActor.run {
                    guard let self,
                          self.activeSessionId == sessionId,
                          self.primaryDetailRequestToken == requestToken
                    else { return }
                    guard self.shouldAcceptPrimaryDetail(loaded) else {
                        self.openWaterfall?.mark("detail_discarded", "reason=older_primary")
                        return
                    }
                    self.applyPrimaryDetail(loaded)
                    self.openWaterfall?.mark(
                        "detail_loaded",
                        "title_chars=\(loaded.displayTitle.count)"
                    )
                }
            } catch is CancellationError {
                return
            } catch {
                await MainActor.run { [weak self] in
                    guard let self,
                          self.activeSessionId == sessionId,
                          self.primaryDetailRequestToken == requestToken
                    else { return }
                    self.openWaterfall?.mark("detail_failed", "error=\(error)")
                }
            }
            await MainActor.run { [weak self] in
                guard let self,
                      self.activeSessionId == sessionId,
                      self.primaryDetailRequestToken == requestToken
                else { return }
                let shouldFollowUp = self.primaryDetailRefreshPending
                self.primaryDetailRefreshPending = false
                self.primaryDetailTask = nil
                if shouldFollowUp,
                   !self.realtimePaused {
                    self.loadPrimaryDetail(api: api, sessionId: sessionId)
                }
            }
        }
    }

    /// Fetch worker metadata only after the first transcript snapshot is
    /// accepted. This is a secondary lane: it must never delay first paint,
    /// and refreshes coalesce so newer worker metadata is not lost.
    func loadSubagents(api: SessionWorkspaceClient, sessionId: String) {
        guard activeSessionId == sessionId,
              !realtimePaused
        else { return }
        if subagentsTask != nil {
            subagentsRefreshPending = true
            return
        }
        subagentsRequestToken &+= 1
        let requestToken = subagentsRequestToken
        let generation = routeLoadGeneration
        openWaterfall?.mark("subagents_request_start")
        subagentsTask = Task { [weak self] in
            do {
                let response = try await api.sessionSubagents(id: sessionId)
                guard !Task.isCancelled else { return }
                await MainActor.run {
                    guard let self,
                          response.sessionId == sessionId,
                          self.activeSessionId == sessionId,
                          self.routeLoadGeneration == generation,
                          self.subagentsRequestToken == requestToken,
                          !self.realtimePaused
                    else { return }
                    let references = (response.childReferences ?? []).filter {
                        $0.kind == "delegation.spawn" && $0.sessionId == nil
                    }
                    if self.childReferences != references {
                        self.childReferences = references
                    }
                    let now = Date()
                    let current = response.children.map { $0.expiringLiveStatus(at: now) }
                    if self.subagents != current {
                        self.subagents = current
                        self.openWaterfall?.mark(
                            "subagents_loaded",
                            "count=\(response.children.count)"
                        )
                    } else {
                        self.openWaterfall?.mark("subagents_unchanged")
                    }
                }
            } catch is CancellationError {
                return
            } catch {
                await MainActor.run { [weak self] in
                    guard let self,
                          self.activeSessionId == sessionId,
                          self.subagentsRequestToken == requestToken
                    else { return }
                    self.openWaterfall?.mark("subagents_failed")
                }
            }
            await MainActor.run { [weak self] in
                guard let self,
                      self.subagentsRequestToken == requestToken
                else { return }
                self.subagentsTask = nil
                let shouldFollowUp = self.subagentsRefreshPending
                self.subagentsRefreshPending = false
                if shouldFollowUp,
                   self.activeSessionId == sessionId,
                   self.routeLoadGeneration == generation,
                   !self.realtimePaused {
                    self.loadSubagents(api: api, sessionId: sessionId)
                }
            }
        }
    }

    func applyHostLifecycle(_ lifecycle: HostLifecycle, sessionId: String) {
        guard activeSessionId == sessionId, !realtimePaused else { return }
        if lifecycle.state == .serving {
            observeHostServingEvidence(sessionId: sessionId)
            return
        }
        let now = Date()
        var next = hostUpdateState
        next.apply(lifecycle, now: now)
        setHostUpdateState(next, at: now)
    }

    func observeRuntimeRestarting(_ claim: HostLifecycle?) {
        let now = Date()
        var next = hostUpdateState
        next.observeRuntimeRestarting(claim: claim, now: now)
        setHostUpdateState(next, at: now)
    }

    func observeHostServingEvidence(sessionId: String) {
        guard activeSessionId == sessionId, !realtimePaused else { return }
        var next = hostUpdateState
        next.observeServingEvidence()
        setHostUpdateState(next, at: Date())
    }

    private func setHostUpdateState(_ next: HostUpdateState, at now: Date) {
        let wasActive = hostUpdateState.isActive(at: hostUpdateNow)
        let isActive = next.isActive(at: now)
        hostUpdateState = next
        hostUpdateNow = now
        if wasActive != isActive { transcriptRevision &+= 1 }
    }

    func tickHostUpdateClock(at now: Date) {
        guard hostUpdateState.claimStartedAt != nil else { return }
        let wasActive = hostUpdateState.isActive(at: hostUpdateNow)
        hostUpdateNow = now
        if wasActive != hostUpdateState.isActive(at: now) { transcriptRevision &+= 1 }
    }

    func submittedInputsForTranscript(at now: Date) -> [SubmittedInput] {
        guard hostUpdateState.isActive(at: now) else { return submittedInputs }
        return submittedInputs.map { input in
            guard input.phase == .submitting else { return input }
            var queuedInput = input
            queuedInput.lastError = HostLinkCopy.sendQueued
            return queuedInput
        }
    }

    var liveActivityFingerprint: String {
        guard let detail else { return "" }
        let facts = detail.stateFacts
        let pause = detail.activePauseRequest
        var components: [String] = []
        components.reserveCapacity(20)
        components.append(detail.id)
        components.append(detail.displayTitle)
        components.append(facts.dispositionState)
        components.append(facts.runLifecycle ?? "")
        components.append(facts.activityState)
        components.append(facts.activityTool ?? "")
        components.append(facts.activityObservedAt ?? "")
        components.append(facts.controlOwnership)
        components.append(facts.controlConnection)
        components.append(facts.primary?.key ?? "")
        components.append(facts.primary?.label ?? "")
        components.append(facts.pendingInteractionKind ?? "")
        components.append(pause?.id ?? "")
        components.append(pause?.status ?? "")
        components.append(pause?.title ?? "")
        components.append(detail.project ?? "")
        components.append(detail.provider)
        return components.joined(separator: "|")
    }

    var isSessionEnded: Bool {
        guard let detail else { return false }
        return detail.isClosed
    }

    // MARK: - Encapsulated State Mutators

    func setRealtimeConnection(_ connection: SessionRealtimeConnection) {
        realtimeConnection = connection
    }

    func setBenchmarkSource(revision: Int?, operation: String?) {
        benchmarkSourceRevision = revision
        benchmarkSourceOperation = operation
    }

    func advanceTranscriptInputRevision() {
        transcriptInputRevision &+= 1
    }

    func setLiteBodies(_ next: LiteBodyState) {
        liteBodies = next
    }

    func mutateLiteBodies(_ update: (inout LiteBodyState) -> Void) {
        var next = liteBodies
        update(&next)
        liteBodies = next
    }

    func setHasLoadedTranscript(_ loaded: Bool) {
        hasLoadedTranscript = loaded
    }

    func setRenderedTranscriptReadThrough(_ readThrough: String?) {
        renderedTranscriptReadThrough = readThrough
    }

    func setTranscriptReadThrough(_ readThrough: String?) {
        transcriptReadThrough = readThrough
    }

    func setTranscriptFrameReady(_ ready: Bool) {
        isTranscriptFrameReady = ready
    }

    func setTranscriptRendererErrorMessage(_ message: String?) {
        transcriptRendererErrorMessage = message
    }

    func advanceTranscriptRenderRetryRevision() {
        transcriptRenderRetryRevision &+= 1
    }

    func setStoppingConsoleWork(_ stopping: Bool) {
        isStoppingConsoleWork = stopping
    }

    func setPauseResponseErrorRequestId(_ requestId: String?) {
        pauseResponseErrorRequestId = requestId
    }

    func isSendInFlight(_ clientRequestId: String) -> Bool {
        sendsInFlight.contains(clientRequestId)
    }

    func markSendInFlight(_ clientRequestId: String) {
        sendsInFlight.insert(clientRequestId)
    }

    func clearSendInFlight(_ clientRequestId: String) {
        sendsInFlight.remove(clientRequestId)
    }
}

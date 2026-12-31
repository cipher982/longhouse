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
            if oldValue?.stateFacts.delegation != detail?.stateFacts.delegation {
                rebuildRoster()
            } else if !agentTails.isEmpty {
                // The turn may have ended, and its agents with it.
                followAgents()
            }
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
    /// Frame receipts are checked against it, so it is the only revision the
    /// view may send: a number added outside made every frame look foreign.
    private(set) var transcriptRevision: UInt64 = 0

    /// Midnight, a time zone or a locale change: the rows are the same and
    /// their dates read differently, so the transcript draws again.
    func dateLabelsDidChange() {
        objectWillChange.send()
        transcriptRevision &+= 1
    }

    /// What the transcript document presents: the window's rows, with the live
    /// preview after them. Grouping into rows happens in the document, in the
    /// shared TypeScript model, not here.
    @Published var items: [SessionProjectionItem] = [] {
        didSet { transcriptRevision &+= 1 }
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
        }
        roster = next
        followAgents()
    }

    /// The newest rows of the agents at work, by session id.
    @Published private(set) var agentTails: [String: [SessionProjectionItem]] = [:] {
        didSet { transcriptRevision &+= 1 }
    }
    private lazy var tailReader: AgentTailReader = {
        let reader = AgentTailReader()
        reader.onChange = { [weak self, weak reader] in self?.agentTails = reader?.tails ?? [:] }
        return reader
    }()
    private var rosterRefresh: Task<Void, Never>?
    private var rosterRefreshPending = false

    private func followAgents() {
        let now = Date()
        let branches = WebTranscriptView.TranscriptWork.branches(detail: detail, roster: roster, asOf: now)
        let working = branches.filter { $0.status(at: now).isActive }.prefix(AgentTailReader.mostAgents)
        // One that is back is read once more, for its answer.
        let back = branches.filter { !$0.status(at: now).isActive && $0.sessionId.map(tailReader.follows) == true }
        tailReader.follow((working + back).compactMap { entry in
            entry.sessionId.map { (sessionId: $0, lastActivityAt: entry.child?.lastActivityAt) }
        })
    }

    /// Agents wrote: their tails are read again, and the list with their calls
    /// and states, at most once a second however many of them write.
    func agentsWrote(_ sessionIds: [String], api: SessionWorkspaceClient, sessionId: String) {
        guard activeSessionId == sessionId, !realtimePaused else { return }
        tailReader.wrote(sessionIds)
        guard rosterRefresh == nil else {
            rosterRefreshPending = true
            return
        }
        loadSubagents(api: api, sessionId: sessionId)
        rosterRefresh = Task { [weak self] in
            try? await Task.sleep(for: .seconds(1))
            guard !Task.isCancelled, let self else { return }
            self.rosterRefresh = nil
            guard self.rosterRefreshPending else { return }
            self.rosterRefreshPending = false
            self.agentsWrote([], api: api, sessionId: sessionId)
        }
    }

    private func pauseAgents() {
        rosterRefresh?.cancel()
        rosterRefresh = nil
        rosterRefreshPending = false
        tailReader.pause()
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

    /// Full tool bodies loaded for rows the server sent as previews.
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
    private var primaryDetailTask: Task<Void, Never>?
    /// The route generation of a start() that has not returned. It owns that
    /// open's disk read and ask; its requests may outlast it and own neither.
    private var openingRouteGeneration: Int?
    /// A native-chrome wake that arrives while the primary request is in
    /// flight gets one coalesced follow-up instead of being lost.
    private var primaryDetailRefreshPending = false
    private var primaryDetailRequestToken = 0
    private var subagentsTask: Task<Void, Never>?
    private var subagentsRefreshPending = false
    private var subagentsRequestToken = 0
    var routeLoadGeneration = 0
    var realtimePaused = false
    var askLane = TranscriptAskLane()
    var stream: SessionWorkspaceStreamSource?
    var streamTask: Task<Void, Never>?
    var streamConnected: Bool = false
    var appliedCursor = SessionWorkspaceStream.Cursor()

    /// Guards against an auth-refresh→reconnect→401 loop: we attempt at most
    /// one refresh per stream session, reset once a connection succeeds.
    var hasRealtimeStreamTaskForTesting: Bool { streamTask != nil }
    /// True while an ask runs or waits to run.
    var hasPendingAsk: Bool { askLane.running != nil || askLane.waiting != nil }
    var pendingRealtimeTelemetry: PendingRealtimeTelemetry?
    var activeSessionId: String?
    var activeServerURL: String?
    /// Auth/login generation is part of the pending-intent scope. A cookie
    /// rotation or tenant switch must not reuse the previous route's
    /// submitted rows or receipt reconciliation.
    private var activeAuthGeneration: String?
    /// The transcript rows this screen holds, as the server last answered.
    var window = TranscriptWindow()
    /// Counts the times the window became another one without an answer (a
    /// route change, a disk copy). An answer to an ask from before is not for
    /// this window.
    var windowReplacements = 0
    /// Row ids of the last WebKit render, so a beacon times only rows a render added.
    var beaconRenderedEventIds: Set<String> = []
    /// Older rows are on their way.
    var isLoadingOlder: Bool { askLane.runningWants.extend + askLane.wants.extend > 0 }
    var historyFillStalledAtRowCount: Int?
    /// WebKit can measure a short document in the same callback that reports
    /// its first frame. Remember that request until MainActor records the frame.
    var historyFillPendingFirstFrame = false
    var readJourney: ClientJourney?
    /// The server has answered this route's first ask.
    var hasAnswer = false
    var openWaterfall: SessionOpenWaterfall?
    /// Publishes the newest live preview; one waits at most.
    var previewPublishTask: Task<Void, Never>?
    var pendingTranscriptReadThrough: String?
    /// Receipts from a previous session must never make a replacement route
    /// look ready, even if its retry nonce happens to match.
    var transcriptRevisionFloor: UInt64 = 0
    /// False while the rows on screen are a disk copy no answer has confirmed.
    var transcriptRowsReconciled = false
    /// The live preview `items` was last published with.
    var publishedPreview: SessionTranscriptPreview?
    var detailWasLoadedFromAnswer = false
    var detailWasLoadedFromPrimary = false
    /// True once an answer's rows are published, not just its facts, and
    /// never from disk cache alone: opening places the reader by those rows.
    var hasFreshSessionFacts: Bool { detail != nil && transcriptRowsReconciled }
    let apiFactory: (String) -> SessionWorkspaceClient?
    let streamFactory: (URL, String, SessionWorkspaceStream.Cursor) -> SessionWorkspaceStreamSource
    let enableRealtime: Bool
    /// Warm reopen and cold relaunch both come from here; the store owns which
    /// tier answers.
    let snapshotStore: TranscriptSnapshotStore?
    /// Unresolved payloads and receipt-only summaries survive process death;
    /// the summary is removed only when its exact transcript echo is linked.
    let pendingInputStore: PendingInputStore
    let askMinGap: Duration
    let askRetryBase: Duration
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
        streamFactory: @escaping (URL, String, SessionWorkspaceStream.Cursor) -> SessionWorkspaceStreamSource = SessionWorkspaceStreamSource.live,
        enableRealtime: Bool = true,
        snapshotStore: TranscriptSnapshotStore? = nil,
        pendingInputStore: PendingInputStore = .shared,
        askMinGap: Duration = TranscriptAskLane.minGap,
        askRetryBase: Duration = TranscriptAskLane.retryBase
    ) {
        self.apiFactory = apiFactory
        self.streamFactory = streamFactory
        self.enableRealtime = enableRealtime
        self.snapshotStore = snapshotStore ?? (enableRealtime ? .shared : nil)
        self.pendingInputStore = pendingInputStore
        self.askMinGap = askMinGap
        self.askRetryBase = askRetryBase
    }

    /// A fresh model over the same server, stream and stores, for a session
    /// opened from this one.
    func forAnotherSession() -> SessionViewModel {
        SessionViewModel(
            apiFactory: apiFactory,
            streamFactory: streamFactory,
            enableRealtime: enableRealtime,
            snapshotStore: snapshotStore,
            pendingInputStore: pendingInputStore
        )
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
           hasPendingAsk || openingRouteGeneration == startGeneration {
            // Scene activation can race the route task. The first opener
            // already owns the disk read and the ask; joining it here would
            // read disk again and ask twice before the UI can settle.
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
        openingRouteGeneration = startGeneration
        defer {
            if openingRouteGeneration == startGeneration {
                openingRouteGeneration = nil
            }
        }
        if sessionChanged {
            readJourney?.finish(.cancel)
            readJourney = ClientJourney(.read, host: appState.serverURL)
            hasAnswer = false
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
            detailWasLoadedFromAnswer = false
            detailWasLoadedFromPrimary = false

            items = []
            transcriptRowsReconciled = false
            subagents = []
            childReferences = []
            liteBodies = LiteBodyState()
            liteBodyGeneration &+= 1
            publishedPreview = nil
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
            historyFillStalledAtRowCount = nil
            historyFillPendingFirstFrame = false
            transcriptDiagnostics = nil
            pendingRealtimeTelemetry = nil
            beaconRenderedEventIds = []
            window = TranscriptWindow()
            windowReplacements += 1
            askLane.cancel()
            previewPublishTask?.cancel()
            previewPublishTask = nil
            cancelPrimaryDetailLoad()
            subagentsTask?.cancel()
            subagentsTask = nil
            pauseAgents()
            tailReader.reset()
            agentTails = [:]
            appliedCursor = .init()
            transcriptRevisionFloor = transcriptRevision
            refreshErrorMessage = nil
            pauseResponseErrorMessage = nil
            // The compact detail never waits for a disk read or the transcript.
            if let api = apiFactory(appState.serverURL) {
                loadPrimaryDetail(api: api, sessionId: sessionId)
            }
        } else {
            activeServerURL = normalizedServerURL
            if isTranscriptFrameReady,
               hasLoadedTranscript,
               let api = apiFactory(appState.serverURL) {
                // Re-entry is an explicit secondary-lane refresh. Stream
                // wakes and ordinary polls do not need to refetch workers.
                loadSubagents(api: api, sessionId: sessionId)
            }
        }
        // Saved rows paint before the first ask, which then names them, so an
        // unchanged session costs one small answer. The in-process tier serves
        // a reopen, the disk tier a relaunch. A scene transition can interrupt
        // the first read while the same route stays mounted, so re-entry with
        // nothing on screen tries again: otherwise an offline resume shows a
        // blank screen despite a valid saved transcript.
        if !hasLoadedTranscript, items.isEmpty {
            let restored = await snapshotStore?.loadAsync(serverURL: appState.serverURL, sessionId: sessionId)
            guard activeSessionId == sessionId,
                  routeLoadGeneration == startGeneration,
                  !Task.isCancelled,
                  !realtimePaused
            else { return }
            if let restored, !hasLoadedTranscript {
                let ageMs = Int(Date().timeIntervalSince(restored.snapshot.savedAt) * 1000)
                openWaterfall?.mark("cache_hit", "tier=\(restored.tier.rawValue) age_ms=\(ageMs)")
                applySnapshot(restored)
            } else {
                openWaterfall?.mark("cache_miss")
            }
        }
        // The stream starts after the disk read, for its saved resume cursor,
        // and never waits for the transcript.
        if enableRealtime {
            if streamTask == nil { startStream(sessionId: sessionId, appState: appState) }
            if pollTask == nil { startVisiblePolling(sessionId: sessionId, appState: appState) }
        }
        if let api = apiFactory(appState.serverURL),
           detail == nil,
           primaryDetailTask == nil {
            // Resume/re-entry can arrive with transcript content but without
            // route metadata; keep the primary lane independently recoverable.
            loadPrimaryDetail(api: api, sessionId: sessionId)
        }
        if hasLoadedTranscript || !items.isEmpty {
            // Something is on screen (from disk, or kept across a pause), so
            // the ask runs in the background: a failure degrades to a banner
            // instead of erasing the transcript.
            isInitialLoading = false
            guard let api = apiFactory(appState.serverURL) else { return }
            Task { [weak self] in
                await self?.refreshInBackground(api: api, sessionId: sessionId, generation: startGeneration)
            }
        } else {
            await reload(sessionId: sessionId, appState: appState, refreshSecondary: false)
        }
    }

    /// Tear down realtime work (SSE, polling, asks) WITHOUT discarding
    /// the session identity or the rendered transcript. Use this for scene
    /// background/inactive: SSE over URLSession is foreground-only, so we must
    /// drop the connection, but the next `.active` should resume the same
    /// session and keep its content rather than treating unlock as a brand-new
    /// session open (which is what erased the transcript before).
    func pauseRealtime() {
        openWaterfall?.mark("pause")
        routeLoadGeneration &+= 1
        realtimePaused = true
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
        pauseAgents()
        cancelPrimaryDetailLoad()
        askLane.cancel()
        previewPublishTask?.cancel()
        previewPublishTask = nil
        pollTask?.cancel()
        pollTask = nil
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
        openWaterfall?.mark("memory_warning", "rows=\(window.rows.count) items=\(items.count)")
        WebTranscriptWebViewPool.discardWarmSpare()
    }

    /// Full teardown for genuine nav-away or session switch: stops realtime AND
    func stop() {
        openWaterfall?.mark("stop")
        readJourney?.finish(.cancel)
        openWaterfall = nil
        primaryDetailTask?.cancel()
        primaryDetailTask = nil
        detailWasLoadedFromAnswer = false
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
            try await askTranscript(api: api, sessionId: sessionId)
            guard isCurrentRoute(sessionId: sessionId, generation: requestGeneration) else { return }
            if refreshSecondary, isTranscriptFrameReady || items.isEmpty {
                // Explicit pull-to-refresh/re-entry is an intentional worker
                // refresh. The opening ask is intentionally data-only; the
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
    /// a transcript answer that wins the race stays authoritative and prevents a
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
    }

    func applyPrimaryDetail(_ loaded: SessionDetail) {
        guard shouldAcceptPrimaryDetail(loaded) else {
            openWaterfall?.mark("detail_discarded", "reason=older_primary")
            return
        }
        if detailWasLoadedFromAnswer, let existing = detail {
            // The compact lane serves no input receipts (only a
            // transcript answer does); its empty list must not erase
            // the queue line the last answer drew.
            var compact = loaded
            compact.inputReceipts = nil
            detail = compact.fillingStreamPlaceholders(from: existing)
        } else {
            detail = loaded
        }
        detailWasLoadedFromPrimary = true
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
        tailReader.ask = { try await api.sessionTranscript(id: $0, ask: $1, speculative: false) }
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
                        // Back from a pause, their tails are from before it.
                        self.followAgents()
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
        components.append(facts.workClaimValidUntil ?? "")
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

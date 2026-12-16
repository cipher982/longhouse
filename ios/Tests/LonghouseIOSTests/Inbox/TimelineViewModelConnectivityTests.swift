import Foundation
import os
import Testing

@testable import Longhouse

@MainActor
struct TimelineViewModelConnectivityTests {
    private let serverURL = "https://example.longhouse.ai"

    @Test
    func streamDisconnectChurnDoesNotShowTimelineWarningWhenSnapshotsRecover() async {
        let session = makeSession()
        let api = FakeTimelineSessionsClient([
            .success([session]),
            .success([session]),
        ])
        let stream = TimelineStreamRecorder()
        let model = makeModel(api: api, stream: stream)
        let appState = makeAppState()

        await model.refresh(using: appState, force: true)
        #expect(model.connectionBanner == .none)

        model.startStream(using: appState)
        await waitUntil { stream.startCount() >= 1 }
        stream.emit(.connected)
        await drain()

        stream.emit(.disconnected(nil))
        await drain()
        #expect(model.connectionBanner == .none)

        stream.emit(.disconnected(URLError(.cancelled)))
        await drain()
        #expect(model.connectionBanner == .none)

        await model.refresh(using: appState, force: true)
        #expect(model.connectionBanner == .none)
        #expect(await api.requestCount() == 2)

        model.stopStream()
    }

    @Test
    func timelineStreamLifecycleClaimUsesTwoSecondAndServingRules() async throws {
        let api = FakeTimelineSessionsClient([.success([makeSession()])])
        let stream = TimelineStreamRecorder()
        let model = makeModel(api: api, stream: stream)
        let appState = makeAppState()

        await model.refresh(using: appState, force: true)
        model.startStream(using: appState)
        await waitUntil { stream.startCount() >= 1 }
        stream.emit(.connected)
        await drain()
        stream.emit(.hostLifecycle(HostLifecycle(
            state: .updating,
            runtimeEpoch: "runtime-a",
            attemptId: "attempt-1",
            phase: "drain",
            expectedBackBy: nil,
            deadline: nil,
            cutoff: nil
        )))
        await drain()

        let startedAt = try #require(model.connectivity.hostUpdate.claimStartedAt)
        #expect(model.connectionBanner(at: startedAt.addingTimeInterval(1.999)) == .none)
        #expect(model.connectionBanner(at: startedAt.addingTimeInterval(2)) == .updating)

        stream.emit(.admissionSnapshot(runtimeEpoch: "candidate", admission: .pending))
        await drain()
        #expect(model.connectionBanner(at: startedAt.addingTimeInterval(3)) == .updating)

        stream.emit(.admissionSnapshot(runtimeEpoch: "candidate", admission: .open))
        await drain()
        #expect(model.connectionBanner(at: startedAt.addingTimeInterval(4)) == .none)
        model.stopStream()
    }

    @Test
    func snapshotFailuresDriveBannerOnlyAfterDataIsStale() async {
        let session = makeSession()
        let api = FakeTimelineSessionsClient([
            .success([session]),
            .failure,
            .failure,
        ])
        let stream = TimelineStreamRecorder()
        let model = makeModel(api: api, stream: stream)
        let appState = makeAppState()

        await model.refresh(using: appState, force: true)
        let loadedAt = model.connectivity.lastUpdatedAt ?? Date()

        await model.refresh(using: appState, force: true)
        #expect(model.connectionBanner(at: loadedAt.addingTimeInterval(1)) == .none)

        await model.refresh(using: appState, force: true)
        #expect(model.connectivity.reachability == .retrying)
        #expect(model.connectionBanner(at: loadedAt.addingTimeInterval(181)) == .retrying)
    }

    @Test
    func failedBootstrapRecoversWithoutAStreamReconnect() async {
        let fresh = makeSession()
        let api = FakeTimelineSessionsClient([.failure, .failure, .success([fresh])])
        let stream = TimelineStreamRecorder()
        let model = makeModel(api: api, stream: stream)
        let appState = makeAppState()
        defer { model.stopStream() }

        await model.refresh(using: appState)
        model.startStream(using: appState)
        await waitUntil { stream.startCount() == 1 }
        stream.emit(.connected)
        await waitUntil { model.state == .loaded([fresh]) }
        #expect(await api.requestCount() == 3)
        #expect(model.connectivity.consecutiveSnapshotFailures == 0)
        #expect(model.connectionBanner == .none)
    }

    @Test
    func stoppingStreamCancelsPendingRetry() async throws {
        let api = FakeTimelineSessionsClient([.failure, .success([])])
        let model = makeModel(api: api, stream: TimelineStreamRecorder())
        let appState = makeAppState()
        model.startStream(using: appState)
        await model.refresh(using: appState)
        model.stopStream()
        try await Task.sleep(for: .milliseconds(1250))
        #expect(await api.requestCount() == 1)
    }

    @Test
    func resumeStartsStreamWhileRefreshingSavedRows() async {
        let gate = RefreshGate()
        let api = FakeTimelineSessionsClient([.success([makeSession()]), .success([])]) { request in
            if request == 2 { await gate.signalStartedAndWait() }
        }
        let stream = TimelineStreamRecorder()
        let model = makeModel(api: api, stream: stream)
        let appState = makeAppState()
        defer { model.stopStream() }

        await model.refresh(using: appState)
        let resume = Task { await model.resumeFromForeground(using: appState) }
        await gate.waitUntilStarted()
        await waitUntil { stream.startCount() == 1 }
        #expect(model.connectionBanner(at: Date().addingTimeInterval(181)) == .refreshing)
        await gate.resume()
        await resume.value
        #expect(model.connectionBanner == .none)
    }

    @Test
    func cancellationDoesNotCountAsARefreshFailure() async {
        let api = FakeTimelineSessionsClient([.cancelled])
        let model = makeModel(api: api, stream: TimelineStreamRecorder())
        await model.refresh(using: makeAppState())
        #expect(model.connectivity.consecutiveSnapshotFailures == 0)
        #expect(model.connectionBanner == .none)
    }

    @Test
    func emptySnapshotSuccessStillCountsAsFreshConnectivity() async {
        let api = FakeTimelineSessionsClient([.success([])])
        let stream = TimelineStreamRecorder()
        let model = makeModel(api: api, stream: stream)
        let appState = makeAppState()

        await model.refresh(using: appState, force: true)
        let loadedAt = model.connectivity.lastUpdatedAt ?? Date()

        #expect(model.connectivity.reachability == .reachable)
        #expect(!model.connectivity.hasLoadedData)
        #expect(model.connectivity.hasFreshnessEvidence)
        #expect(model.connectionBanner(at: loadedAt.addingTimeInterval(1)) == .none)
    }

    @Test
    func machineScopedTimelineKeepsColdRealtimeAndSearchRowsOnSelectedMachine() async {
        let cinder = makeSession(id: "cinder-session", deviceId: "cinder")
        let other = makeSession(id: "other-session", deviceId: "other")
        let legacy = makeSession(id: "legacy-storage-session")
        let api = FakeTimelineSessionsClient(
            [.success([other, cinder, legacy]), .success([other, cinder, legacy])],
            searchResponse: .success([other, cinder, legacy])
        )
        let stream = TimelineStreamRecorder()
        let model = TimelineViewModel(
            apiFactory: { _ in api },
            streamFactory: { _, _, _ in stream.make() },
            enableRealtime: true,
            enableConnectivityClock: false,
            deviceId: "cinder"
        )
        let appState = makeAppState()

        await model.refresh(using: appState, force: true)
        #expect(model.state == .loaded([cinder, legacy]))

        model.startStream(using: appState)
        await waitUntil { stream.startCount() >= 1 }
        stream.emit(.connected)
        await drain()
        stream.emit(.connected)
        await waitUntil { await api.requestCount() == 2 }
        #expect(model.state == .loaded([cinder, legacy]))

        model.searchRemote(query: "migration", using: appState)
        await model.awaitRemoteSearch()
        #expect(model.searchState == .loaded([cinder, legacy]))
        model.stopStream()
    }

    @Test
    func streamAuthFailureRefreshesSessionAndRestartsStream() async {
        let session = makeSession()
        let api = FakeTimelineSessionsClient([
            .success([session]),
            .success([session]),
        ])
        let stream = TimelineStreamRecorder()
        let model = makeModel(api: api, stream: stream)
        let appState = makeAppState()

        await model.refresh(using: appState, force: true)
        appState.isAuthenticated = true
        model.startStream(using: appState)
        await waitUntil { stream.startCount() >= 1 }
        let startCountBefore401 = stream.startCount()

        stream.emit(.disconnected(LonghouseAPIError.notAuthenticated))
        await waitUntil {
            await api.requestCount() == 2 && stream.startCount() == startCountBefore401 + 1
        }

        #expect(await api.requestCount() == 2)
        #expect(stream.startCount() == startCountBefore401 + 1)
        #expect(appState.isAuthenticated)
        #expect(model.connectionBanner == .none)
        #expect(model.connectivity.reachability == .reachable)

        model.stopStream()
    }

    @Test
    func streamAuthFailureShowsAuthRequiredOnlyAfterRefreshFails() async {
        let session = makeSession()
        let api = FakeTimelineSessionsClient([
            .success([session]),
            .notAuthenticated,
        ])
        let stream = TimelineStreamRecorder()
        let model = makeModel(api: api, stream: stream)
        let appState = makeAppState()

        await model.refresh(using: appState, force: true)
        appState.isAuthenticated = true
        model.startStream(using: appState)
        await waitUntil { stream.startCount() >= 1 }

        stream.emit(.disconnected(LonghouseAPIError.notAuthenticated))
        await waitUntil { !appState.isAuthenticated }

        #expect(model.connectionBanner == .authRequired)
        #expect(model.connectivity.reachability == .authRequired)
        #expect(!appState.isAuthenticated)
    }

    @Test
    func stoppingStreamForLifecycleDoesNotShowWarning() async {
        let session = makeSession()
        let api = FakeTimelineSessionsClient([.success([session])])
        let stream = TimelineStreamRecorder()
        let model = makeModel(api: api, stream: stream)
        let appState = makeAppState()

        await model.refresh(using: appState, force: true)
        model.startStream(using: appState)
        await waitUntil { stream.startCount() >= 1 }
        stream.emit(.connected)
        await drain()

        model.stopStream()
        await drain()

        #expect(model.connectionBanner == .none)
    }

    @Test
    func archiveSearchFillsTheServerLaneWithoutTouchingResidentRows() async {
        let resident = makeSession(id: "resident")
        let hit = makeSession(id: "search-result")
        let api = FakeTimelineSessionsClient([.success([resident])], searchResponse: .success([hit]))
        let model = makeModel(api: api, stream: TimelineStreamRecorder())
        let appState = makeAppState()

        await model.refresh(using: appState, force: true)
        #expect(model.state == .loaded([resident]))

        model.searchRemote(query: "provider channel", using: appState)
        await model.awaitRemoteSearch()

        #expect(model.searchState == .loaded([hit]))
        // The resident rows are the filter's corpus. They are what the user is
        // looking at, so a server round trip must not disturb them.
        #expect(model.state == .loaded([resident]))
        #expect(await api.searchRequestCount() == 1)

        model.clearSearch()
        #expect(model.searchState == .idle)
        #expect(model.state == .loaded([resident]))
    }

    @Test
    func aNewQueryAbandonsThePreviousServerAnswerWithoutClearingRows() async {
        let resident = makeSession(id: "resident")
        let hit = makeSession(id: "old-result")
        let api = FakeTimelineSessionsClient([.success([resident])], searchResponse: .success([hit]))
        let model = makeModel(api: api, stream: TimelineStreamRecorder())
        let appState = makeAppState()

        await model.refresh(using: appState, force: true)
        model.searchRemote(query: "old query", using: appState)
        await model.awaitRemoteSearch()
        #expect(model.searchState == .loaded([hit]))

        // What `.task(id: normalizedSearch)` does on the next keystroke.
        model.cancelRemoteSearch()

        #expect(model.searchState == .idle)
        // Neither a full-screen loading state nor an emptied list: the timeline
        // the user is filtering has to survive every keystroke.
        #expect(model.state == .loaded([resident]))
    }

    @Test
    func loadingAgainRefreshesStateMissedWhileDetailWasVisible() async {
        let session = makeSession()
        let api = FakeTimelineSessionsClient([
            .success([session]),
            .success([]),
        ])
        let model = makeModel(api: api, stream: TimelineStreamRecorder())
        let appState = makeAppState()
        appState.serverURL = "https://refresh-\(UUID().uuidString).example"

        await model.load(using: appState)
        #expect(model.state == .loaded([session]))

        await model.load(using: appState)
        #expect(model.state == .empty)
        #expect(await api.requestCount() == 2)
    }

    @Test
    func refreshRetriesInsteadOfSilentlyDroppingWhenStreamGenerationChangesMidFlight() async {
        let stale = makeSession(id: "stale-row")
        let fresh = makeSession(id: "fresh-row")
        let stream = TimelineStreamRecorder()
        let appState = makeAppState()
        let gate = RefreshGate()

        let api = FakeTimelineSessionsClient(
            [.success([stale]), .success([stale]), .success([fresh])],
            onRequest: { requestNumber in
                if requestNumber == 2 {
                    await gate.signalStartedAndWait()
                }
            }
        )
        let model = makeModel(api: api, stream: stream)

        await model.refresh(using: appState, force: true)
        #expect(model.state == .loaded([stale]))

        model.startStream(using: appState)
        await waitUntil { stream.startCount() >= 1 }
        stream.emit(.connected)
        await drain()

        let refreshTask = Task {
            await model.refresh(using: appState, force: true)
        }
        await gate.waitUntilStarted()
        // Restart the stream while request #2 is in flight, bumping streamGeneration.
        model.stopStream()
        model.startStream(using: appState)
        await waitUntil { stream.startCount() >= 2 }
        await gate.resume()

        await refreshTask.value

        #expect(await api.requestCount() == 3)
        #expect(model.state == .loaded([fresh]))
    }

    private func makeModel(
        api: FakeTimelineSessionsClient,
        stream: TimelineStreamRecorder
    ) -> TimelineViewModel {
        TimelineViewModel(
            apiFactory: { _ in api },
            streamFactory: { _, _, _ in stream.make() },
            enableRealtime: true,
            enableConnectivityClock: false
        )
    }

    private func makeAppState() -> AppState {
        let appState = AppState()
        appState.serverURL = serverURL
        return appState
    }

    /// Wait until `condition` holds, or give up after `budget`.
    ///
    /// Returns as soon as the condition is true, so a healthy test costs
    /// milliseconds; the budget only bounds how much scheduling delay is
    /// tolerated. This replaces a blind sleep for every assertion that waits
    /// for something to *happen* — those are the ones a loaded CI runner can
    /// starve, and the ones that fail rather than pass when starved.
    private func waitUntil(
        _ condition: () async -> Bool,
        budget: Duration = .seconds(10)
    ) async {
        let clock = ContinuousClock()
        let deadline = clock.now.advanced(by: budget)
        while clock.now < deadline {
            if await condition() {
                return
            }
            try? await Task.sleep(nanoseconds: 20_000_000)
        }
    }

    /// Give the model a chance to process an event that should change nothing.
    ///
    /// Deliberately still time-based: you cannot wait for the absence of an
    /// effect. This is safe where a condition wait is not, because a too-short
    /// drain makes a "nothing changed" assertion pass rather than fail — it
    /// cannot manufacture the CI flakes a starved positive wait does.
    private func drain() async {
        try? await Task.sleep(nanoseconds: 50_000_000)
    }

    private func makeSession(id: String = "session-1", deviceId: String? = nil) -> SessionSummary {
        let display = SessionRuntimeDisplay(
            truthTier: "live",
            signalTier: "live",
            state: "running",
            tone: "thinking",
            headline: "Thinking",
            detail: nil,
            phaseLabel: "Thinking",
            compactToolLabel: nil,
            isLive: true,
            isExecuting: true,
            needsAttention: false,
            isIdle: false,
            isStalled: false,
            isManagedLocalTruth: true,
            hasSignal: true,
            controlPath: "managed",
            activityRecency: "live",
            lifecycle: "open",
            hostState: "online",
            terminalReason: nil
        )
        return SessionSummary(
            id: id,
            threadId: "thread-\(id)",
            title: "Timeline Session",
            presenceState: "running",
            provider: "codex",
            project: "zerg",
            lastActivityAt: "2026-06-02T14:00:00Z",
            summary: "Timeline connectivity test session.",
            deviceId: deviceId,
            status: nil,
            timelineAnchorAt: "2026-06-02T14:00:00Z",
            userMessages: 1,
            toolCalls: 1,
            runtimeDisplay: display
        )
    }
}

private enum FakeTimelineResponse: Sendable {
    case success([SessionSummary])
    case failure
    case cancelled
    case notAuthenticated
}

private actor RefreshGate {
    private var started = false
    private var startedWaiter: CheckedContinuation<Void, Never>?
    private var resumeWaiter: CheckedContinuation<Void, Never>?
    private var resumed = false

    func signalStartedAndWait() async {
        started = true
        startedWaiter?.resume()
        startedWaiter = nil
        if resumed { return }
        await withCheckedContinuation { continuation in
            resumeWaiter = continuation
        }
    }

    func waitUntilStarted() async {
        if started { return }
        await withCheckedContinuation { continuation in
            startedWaiter = continuation
        }
    }

    func resume() {
        resumed = true
        resumeWaiter?.resume()
        resumeWaiter = nil
    }
}

private actor FakeTimelineSessionsClient: TimelineSessionsClient {
    private var responses: [FakeTimelineResponse]
    private var searchResponse: FakeTimelineResponse
    private let onRequest: (@Sendable (Int) async -> Void)?
    private var requests = 0
    private var searchRequests = 0

    init(
        _ responses: [FakeTimelineResponse],
        searchResponse: FakeTimelineResponse = .success([]),
        onRequest: (@Sendable (Int) async -> Void)? = nil
    ) {
        self.responses = responses
        self.searchResponse = searchResponse
        self.onRequest = onRequest
    }

    func requestCount() -> Int {
        requests
    }

    func searchRequestCount() -> Int {
        searchRequests
    }

    func recentSessions(limit: Int, deviceId: String?) async throws -> [SessionSummary] {
        requests += 1
        let currentRequest = requests
        if let onRequest {
            await onRequest(currentRequest)
        }
        guard !responses.isEmpty else { return [] }
        switch responses.removeFirst() {
        case .success(let sessions):
            return sessions
        case .cancelled:
            throw URLError(.cancelled)
        case .failure:
            throw URLError(.timedOut)
        case .notAuthenticated:
            throw LonghouseAPIError.notAuthenticated
        }
    }

    func searchSessions(
        query: String,
        daysBack: Int?,
        limit: Int,
        deviceId: String?
    ) async throws -> [SessionSummary] {
        searchRequests += 1
        switch searchResponse {
        case .success(let sessions):
            return sessions
        case .cancelled:
            throw URLError(.cancelled)
        case .failure:
            throw URLError(.timedOut)
        case .notAuthenticated:
            throw LonghouseAPIError.notAuthenticated
        }
    }
}

private final class TimelineStreamRecorder: Sendable {
    private struct State {
        var continuation: AsyncStream<TimelineSessionsStream.Event>.Continuation?
        var startCount = 0
    }

    private let state = OSAllocatedUnfairLock(initialState: State())

    func make() -> TimelineSessionsStreamSource {
        TimelineSessionsStreamSource(
            start: { [state] in
                AsyncStream { continuation in
                    state.withLock {
                        $0.continuation = continuation
                        $0.startCount += 1
                    }
                }
            },
            stop: { [state] in
                state.withLock {
                    $0.continuation?.finish()
                    $0.continuation = nil
                }
            }
        )
    }

    func emit(_ event: TimelineSessionsStream.Event) {
        let continuation = state.withLock { $0.continuation }
        continuation?.yield(event)
    }

    func startCount() -> Int {
        state.withLock { $0.startCount }
    }
}

@MainActor
struct TimelineRowRevisionTests {
    private func row(_ id: String, commitSeq: Int?, label: String) -> SessionSummary {
        let facts0 = SessionStateFacts.unknown
        let facts = SessionStateFacts(
            contractVersion: facts0.contractVersion,
            presentationPolicyVersion: facts0.presentationPolicyVersion,
            mode: "console",
            dispositionState: "open",
            dispositionCloseReason: nil,
            launchState: nil,
            runLifecycle: "running",
            activityState: "executing",
            activityRawKind: "running",
            activityTool: "Bash",
            activitySource: "claude_print",
            activityObservedAt: nil,
            activityValidUntil: nil,
            controlOwnership: "owned",
            controlConnection: "not_applicable",
            workingSet: "open",
            unread: false,
            lastResultAt: nil,
            lastResultOutcome: nil,
            startTurn: facts0.startTurn,
            sendInput: facts0.sendInput,
            interrupt: facts0.interrupt,
            terminate: facts0.terminate,
            reattach: facts0.reattach,
            resume: facts0.resume,
            branch: facts0.branch,
            pendingInteractionKind: nil,
            transcriptConvergence: "current",
            primary: SessionStateLabel(key: "executing", label: label, tone: "running", observedAt: nil),
            access: nil,
            transcript: nil,
            commitSeq: commitSeq
        )
        let display = SessionRuntimeDisplay(
            truthTier: "live",
            signalTier: "live",
            state: "running",
            tone: "running",
            headline: label,
            detail: nil,
            phaseLabel: label,
            compactToolLabel: nil,
            isLive: true,
            isExecuting: true,
            needsAttention: false,
            isIdle: false,
            isStalled: false,
            isManagedLocalTruth: false,
            hasSignal: true,
            controlPath: "managed",
            activityRecency: "live",
            lifecycle: "open",
            hostState: "online",
            terminalReason: nil
        )
        return SessionSummary(
            id: id,
            title: id,
            presenceState: "running",
            provider: "claude",
            project: "driving",
            lastActivityAt: nil,
            runtimeDisplay: display,
            stateFacts: facts
        )
    }

    @Test
    func anOlderUpsertNeverReplacesANewerRow() {
        let held = row("s1", commitSeq: 20, label: "Running a command")
        #expect(TimelineRowRevision.isOlder(row("s1", commitSeq: 19, label: "Idle"), than: held))
        #expect(!TimelineRowRevision.isOlder(row("s1", commitSeq: 20, label: "Idle"), than: held))
        #expect(!TimelineRowRevision.isOlder(row("s1", commitSeq: nil, label: "Idle"), than: held))
        #expect(!TimelineRowRevision.isOlder(row("s1", commitSeq: 3, label: "Idle"), than: nil))
    }

    @Test
    func aSlowSnapshotKeepsRowsTheStreamMovedPast() {
        let held = [row("s1", commitSeq: 30, label: "Running a command"), row("s2", commitSeq: 10, label: "Idle")]
        let snapshot = [row("s1", commitSeq: 25, label: "Idle"), row("s2", commitSeq: 25, label: "Thinking"), row("s3", commitSeq: 25, label: "Idle")]
        let merged = TimelineRowRevision.merge(snapshot: snapshot, keeping: held)
        #expect(merged.map(\.id) == ["s1", "s2", "s3"])
        #expect(merged[0].stateFacts.commitSeq == 30)
        #expect(merged[1].stateFacts.commitSeq == 25)
        #expect(merged[2].stateFacts.commitSeq == 25)
    }

    @Test
    func aSnapshotOlderThanEveryRowHeldIsASequenceRestartAndWins() {
        let held = [row("s1", commitSeq: 9_000, label: "Running a command"), row("s2", commitSeq: 8_000, label: "Idle")]
        let snapshot = [row("s1", commitSeq: 12, label: "Idle"), row("s2", commitSeq: 12, label: "Thinking")]
        let merged = TimelineRowRevision.merge(snapshot: snapshot, keeping: held)
        #expect(merged.map { $0.stateFacts.commitSeq } == [12, 12])
    }
}

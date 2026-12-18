import Foundation
import Testing

@testable import Longhouse

@MainActor
@Suite(.serialized)
struct SessionViewModelTests {
    init() {
        PendingInputStore.shared.removeAllForTesting()
    }
    /// Throwaway root for a snapshot store's disk tier, so a cache test never
    /// writes into the app container.
    /// An empty cache rooted in a throwaway directory. Passing `nil` here falls
    /// back to the process-wide `.shared` store, which lets one test hydrate the
    /// next one's session and makes this file order-dependent.
    static func isolatedSnapshotStore() -> TranscriptSnapshotStore {
        TranscriptSnapshotStore(directory: tempCacheDirectory())
    }

    static func tempCacheDirectory() -> URL {
        FileManager.default.temporaryDirectory
            .appendingPathComponent("lh-viewmodel-cache-\(UUID().uuidString)", isDirectory: true)
    }
    /// Production uses the shared store for restart-safe sends; each view-model
    /// fixture gets a unique root so one test cannot restore another's intent.
    static func isolatedPendingInputStore() -> PendingInputStore {
        PendingInputStore(directory: tempPendingInputDirectory())
    }

    static func tempPendingInputDirectory() -> URL {
        FileManager.default.temporaryDirectory
            .appendingPathComponent("lh-viewmodel-pending-\(UUID().uuidString)", isDirectory: true)
    }
    private func recordCurrentTranscriptFrame(_ model: SessionViewModel) {
        model.recordTranscriptFrameRendered(
            WebTranscriptRenderReceipt(
                contentRevision: model.transcriptRevision,
                transcriptReadThrough: model.transcriptReadThrough,
                payloadFingerprint: "test-frame",
                latestItemId: model.items.last?.id
            )
        )
    }
    private func recordCurrentTranscriptFrameFailure(_ model: SessionViewModel) {
        model.recordTranscriptFrameFailed(
            WebTranscriptRenderReceipt(
                contentRevision: model.transcriptRevision,
                transcriptReadThrough: model.transcriptReadThrough,
                payloadFingerprint: "test-frame",
                latestItemId: model.items.last?.id
            )
        )
    }

    @Test
    func startLoadsSessionWorkspace() async throws {
        let workspace = try makeWorkspace(eventId: 10, content: "Load the workspace")
        let api = FakeSessionWorkspaceClient(workspaces: [workspace])
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())

        await model.start(sessionId: "session-1", appState: appState)

        #expect(model.errorMessage == nil)
        #expect(model.isInitialLoading == false)
        #expect(model.detail?.id == "session-1")
        #expect(model.items.map(\.id) == ["event:10"])
        let firstRequest = await api.workspaceRequest(at: 0)
        #expect(firstRequest?.id == "session-1")
        #expect(firstRequest?.limit == 50)
        #expect(firstRequest?.branchMode == "head")
        let firstTailRequest = await api.tailRequest(at: 0)
        #expect(firstTailRequest?.offset == 0)
        #expect(firstTailRequest?.snapshotEventId == nil)
    }

    private func conversationItems(_ range: ClosedRange<Int>) -> [SessionProjectionItem] {
        range.map { index in
            let timestamp = "2026-05-02T20:\(String(format: "%02d", index / 60)):\(String(format: "%02d", index % 60))Z"
            let event = SessionEvent(
                id: "evt-\(index)",
                role: index.isMultiple(of: 2) ? "user" : "assistant",
                contentText: "message \(index)",
                toolName: nil,
                toolInputJSON: nil,
                toolOutputText: nil,
                toolCallId: nil,
                toolCallState: nil,
                timestamp: timestamp,
                inActiveContext: true,
                isHeadBranch: true,
                inputOrigin: nil,
                eventOrigin: "durable",
                cursor: "cursor-\(index)"
            )
            return SessionProjectionItem(
                kind: "event", sessionId: "session-1", timestamp: timestamp, event: event,
                continuedFromSessionId: nil, continuationKind: nil, originLabel: nil,
                parentOriginLabel: nil, parentContinuationKind: nil, branchedFromEventId: nil
            )
        }
    }

    private func tail(
        from base: SessionWorkspaceResponse,
        items: [SessionProjectionItem],
        total: Int,
        generationId: String = "gen-1",
        pageAnchor: String? = nil
    ) -> SessionMobileTailResponse {
        SessionMobileTailResponse(
            session: base.session,
            projection: SessionProjectionResponse(
                rootSessionId: "session-1",
                focusSessionId: "session-1",
                headSessionId: "session-1",
                pathSessionIds: ["session-1"],
                items: items,
                total: total,
                pageOffset: 0,
                branchMode: "head",
                abandonedEvents: 0,
                generationId: generationId,
                nextCursor: nil,
                hasMore: false
            ),
            snapshotEventId: items.last?.event?.id,
            pageAnchor: pageAnchor
        )
    }

    private func workspacePage(
        from base: SessionWorkspaceResponse,
        items: [SessionProjectionItem],
        total: Int,
        pageOffset: Int,
        nextCursor: String?
    ) -> SessionWorkspaceResponse {
        let projection = SessionProjectionResponse(
            rootSessionId: "session-1",
            focusSessionId: "session-1",
            headSessionId: "session-1",
            pathSessionIds: ["session-1"],
            items: items,
            total: total,
            pageOffset: pageOffset,
            branchMode: "head",
            abandonedEvents: 0,
            generationId: "gen-1",
            nextCursor: nextCursor,
            hasMore: nextCursor != nil
        )
        return SessionWorkspaceResponse(
            session: base.session,
            thread: base.thread,
            projection: projection,
            workspaceRevision: base.workspaceRevision
        )
    }


    @Test
    func aWakeReadsOnlyNewEventsAndKeepsTheHeldRows() async throws {
        let base = try makeWorkspace(eventId: 10, content: "seed")
        let held = tail(from: base, items: conversationItems(1...30), total: 30)
        let workspace = SessionWorkspaceResponse(
            session: base.session,
            thread: base.thread,
            projection: held.projection,
            workspaceRevision: base.workspaceRevision
        )
        let api = FakeSessionWorkspaceClient(workspaces: [workspace])
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())
        await model.start(sessionId: "session-1", appState: appState)
        #expect(model.items.count == 30)

        // Twenty rows back from the newest is evt-10; the delta re-reads 11...30 and adds 31.
        await api.enqueueDelta(tail(from: base, items: conversationItems(11...31), total: 31, pageAnchor: "start"))
        let fullReadsBefore = await api.tailRequestCount()
        await model.reload(sessionId: "session-1", appState: appState)

        #expect(await api.deltaCursors() == ["cursor-10"])
        #expect(await api.tailRequestCount() == fullReadsBefore)
        #expect(model.items.count == 31)
        #expect(model.items.first?.id == "event:evt-1")
        #expect(model.items.last?.id == "event:evt-31")
    }

    @Test
    func aFailedBodyReadIsNotRetriedByTheReRenderThatReportsIt() async throws {
        let base = try makeWorkspace(eventId: 10, content: "seed")
        let call = SessionEvent(
            id: "evt-cut", role: "tool", contentText: nil, toolName: "Bash", toolInputJSON: nil,
            toolOutputText: "preview", toolCallId: "call-cut", toolCallState: .completed,
            timestamp: "2026-05-02T20:00:00Z", inActiveContext: true, isHeadBranch: true, inputOrigin: nil,
            cursor: "cursor-cut", toolOutputTruncated: true
        )
        let items = conversationItems(1...2) + [SessionProjectionItem(
            kind: "event", sessionId: "session-1", timestamp: call.timestamp, event: call,
            continuedFromSessionId: nil, continuationKind: nil, originLabel: nil,
            parentOriginLabel: nil, parentContinuationKind: nil, branchedFromEventId: nil
        )]
        let workspace = SessionWorkspaceResponse(
            session: base.session,
            thread: base.thread,
            projection: tail(from: base, items: items, total: 3).projection,
            workspaceRevision: base.workspaceRevision
        )
        let api = FakeSessionWorkspaceClient(workspaces: [workspace])
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())
        await model.start(sessionId: "session-1", appState: appState)

        await model.loadToolBodies(cursors: ["cursor-cut", "not-held"], sessionId: "session-1", appState: appState)
        #expect(await api.bodyRequests() == [["cursor-cut"]])
        #expect(model.liteBodies.failed == ["cursor-cut"])
        #expect(model.liteBodies.loading.isEmpty)

        // The re-render that shows the failure reopens the row; that must not loop.
        await model.loadToolBodies(cursors: ["cursor-cut"], sessionId: "session-1", appState: appState)
        #expect(await api.bodyRequests().count == 1)
    }

    /// A rebuild keeps every row's id, and the host reads on from the held
    /// anchor only where its row kept its place: the delta continues the rows.
    @Test
    func aDeltaFromARebuiltGenerationContinuesTheHeldRows() async throws {
        let base = try makeWorkspace(eventId: 10, content: "seed")
        let held = tail(from: base, items: conversationItems(1...30), total: 30)
        let workspace = SessionWorkspaceResponse(
            session: base.session,
            thread: base.thread,
            projection: held.projection,
            workspaceRevision: base.workspaceRevision
        )
        let api = FakeSessionWorkspaceClient(workspaces: [workspace])
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())
        await model.start(sessionId: "session-1", appState: appState)

        await api.enqueueDelta(
            tail(from: base, items: conversationItems(11...31), total: 31, generationId: "gen-2", pageAnchor: "start")
        )
        let fullReadsBefore = await api.tailRequestCount()
        await model.reload(sessionId: "session-1", appState: appState)

        #expect(await api.deltaCursors() == ["cursor-10"])
        #expect(await api.tailRequestCount() == fullReadsBefore)
        #expect(model.items.count == 31)
    }

    @Test
    func laggingArchiveDoesNotAdvanceTranscriptReadThrough() async throws {
        let workspace = try makeWorkspace(
            eventId: 10,
            content: "Latest provider result",
            lastResultAt: "2026-05-02T20:00:00Z",
            transcriptConvergence: "lagging"
        )
        let api = FakeSessionWorkspaceClient(workspaces: [workspace])
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())

        await model.start(sessionId: "session-1", appState: appState)

        #expect(model.transcriptReadThrough == nil)
    }
    @Test
    func openingFetchesSubagentsOnlyAfterTranscriptFrame() async throws {
        let workspace = try makeWorkspace(eventId: 10, content: "Load the workspace")
        let api = FakeSessionWorkspaceClient(workspaces: [workspace])
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())

        await model.start(sessionId: "session-1", appState: appState)
        #expect(await api.subagentRequestCount() == 0)

        recordCurrentTranscriptFrame(model)
        model.transcriptFrameDidBecomeReady(sessionId: "session-1", appState: appState)
        await waitForCount("subagent request count", atLeast: 1) {
            await api.subagentRequestCount()
        }

        #expect(await api.subagentRequestCount() == 1)
    }


    @Test
    func coldStartPublishesPrimaryDetailBeforeTailCompletes() async throws {
        let workspace = try makeWorkspace(eventId: 10, content: "Load the workspace")
        let api = FakeSessionWorkspaceClient(
            workspaces: [workspace],
        )
        await api.pauseNextTailResponse(offset: 0)

        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())
        let startTask = Task { await model.start(sessionId: "session-1", appState: appState) }

        await waitForDetailRequestCount(api, atLeast: 1)
        await waitForTailRequestCount(api, atLeast: 1)
        await waitForCondition("primary detail", sourceLocation: #_sourceLocation) {
            model.detail != nil
        }

        #expect(model.detail?.id == "session-1")
        #expect(model.items.isEmpty)
        #expect(await api.detailRequestCount() == 1)

        await api.resumePausedTailResponses()
        await startTask.value

        #expect(model.items.map(\.id) == ["event:10"])
        #expect(model.isInitialLoading == false)
    }
    @Test
    func coldStartAttachesRealtimeOnlyOnceBeforeTailJoinCompletes() async throws {
        let workspace = try makeWorkspace(eventId: 10, content: "Load the workspace")
        let api = FakeSessionWorkspaceClient(workspaces: [workspace])
        await api.pauseNextTailResponse(offset: 0)
        let streamStarts = StreamStartCounter()

        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(
            apiFactory: { _ in api },
            streamFactory: { _, _, _, _ in
                SessionWorkspaceStreamSource(
                    start: {
                        await streamStarts.record()
                        return AsyncStream { _ in }
                    },
                    stop: {},
                    clockSkewMs: { 0 }
                )
            },
            enableRealtime: true,
            snapshotStore: Self.isolatedSnapshotStore(),
            pendingInputStore: Self.isolatedPendingInputStore()
        )
        let startTask = Task { await model.start(sessionId: "session-1", appState: appState) }

        await waitForDetailRequestCount(api, atLeast: 1)
        await waitForTailRequestCount(api, atLeast: 1)
        await waitForCount("early realtime attach", atLeast: 1) {
            await streamStarts.value()
        }

        await api.resumePausedTailResponses()
        await startTask.value
        try? await Task.sleep(nanoseconds: 50_000_000)

        #expect(await streamStarts.value() == 1)
        model.stop()
    }


    @Test
    func tailDetailRemainsAuthoritativeWhenPrimaryDetailFinishesLate() async throws {
        let tailWorkspace = try makeWorkspace(eventId: 10, content: "Tail transcript")
        let primaryWorkspace = try makeWorkspace(
            eventId: 99,
            content: "Primary metadata",
            summaryTitle: "Primary metadata"
        )
        let api = FakeSessionWorkspaceClient(
            workspaces: [tailWorkspace],
            primaryDetail: primaryWorkspace.session
        )
        await api.pauseNextDetailResponse()
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())
        let startTask = Task { await model.start(sessionId: "session-1", appState: appState) }

        await waitForTailResponseCount(api, atLeast: 1)
        await waitForCondition("tail detail", sourceLocation: #_sourceLocation) {
            model.hasLoadedTranscript
                && model.detail?.displayTitle == tailWorkspace.session.displayTitle
        }

        await api.resumePausedDetailResponses()
        await waitForDetailResponseCount(api, atLeast: 1)
        await startTask.value

        #expect(model.detail?.displayTitle == tailWorkspace.session.displayTitle)
        #expect(model.items.map(\.id) == ["event:10"])
    }

    @Test
    func equalCommitPrimaryCannotEraseTailEnrichment() async throws {
        let tailWorkspace = try makeWorkspace(
            eventId: 10,
            content: "Tail transcript",
            summaryTitle: "Tail title",
            commitSeq: 7,
            recapJSON: #"{"text":"Tail recap","at":"2026-05-02T20:00:00Z"}"#
        )
        let primaryWorkspace = try makeWorkspace(
            eventId: 99,
            content: "Primary metadata",
            summaryTitle: "Primary title",
            commitSeq: 7
        )
        let api = FakeSessionWorkspaceClient(
            workspaces: [tailWorkspace],
            primaryDetail: primaryWorkspace.session
        )
        await api.pauseNextDetailResponse()
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())
        let startTask = Task { await model.start(sessionId: "session-1", appState: appState) }

        await waitForTailResponseCount(api, atLeast: 1)
        await waitForCondition("tail enrichment", sourceLocation: #_sourceLocation) {
            model.hasLoadedTranscript && model.detail?.recap?.text == "Tail recap"
        }

        await api.resumePausedDetailResponses()
        await waitForDetailResponseCount(api, atLeast: 1)
        await startTask.value

        #expect(model.detail?.displayTitle == "Tail title")
        #expect(model.detail?.recap?.text == "Tail recap")
        #expect(model.items.map(\.id) == ["event:10"])
    }

    @Test
    func cancelledDetailCannotClearReplacementRequestHandle() async throws {
        let tailWorkspace = try makeWorkspace(eventId: 10, content: "Tail transcript")
        let oldPrimary = try makeWorkspace(eventId: 99, content: "Old metadata")
        let newPrimary = try makeWorkspace(eventId: 100, content: "New metadata")
        let api = FakeSessionWorkspaceClient(
            workspaces: [tailWorkspace],
            primaryDetails: [oldPrimary.session, newPrimary.session]
        )
        await api.pauseNextDetailResponse()
        await api.pauseNextTailResponse(offset: 0)

        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())
        let firstStart = Task { await model.start(sessionId: "session-1", appState: appState) }

        await waitForDetailRequestCount(api, atLeast: 1)
        await waitForTailRequestCount(api, atLeast: 1)
        model.pauseRealtime()

        await api.pauseNextDetailResponse()
        await api.pauseNextTailResponse(offset: 0)
        let replacementStart = Task { await model.start(sessionId: "session-1", appState: appState) }
        await waitForDetailRequestCount(api, atLeast: 2)
        await waitForTailRequestCount(api, atLeast: 2)

        await api.resumeFirstPausedDetailResponse(with: URLError(.cancelled))
        await waitForCount("detail failure count", atLeast: 1) {
            await api.detailFailureCount()
        }

        // If the cancelled request cleared the replacement's task handle,
        // start() would issue a third metadata request while request B is
        // still in flight. The generation guard keeps B authoritative.
        let thirdStart = Task { await model.start(sessionId: "session-1", appState: appState) }
        try? await Task.sleep(nanoseconds: 50_000_000)
        #expect(await api.detailRequestCount() == 2)

        await api.resumePausedDetailResponses()
        await waitForDetailResponseCount(api, atLeast: 1)

        model.stop()
        await api.resumePausedTailResponses()
        await firstStart.value
        await replacementStart.value
        await thirdStart.value
    }
    @Test
    func cancelledColdTailDoesNotPublishLoadingFailureOrReattachRealtime() async throws {
        let workspace = try makeWorkspace(eventId: 10, content: "Load the workspace")
        let api = FakeSessionWorkspaceClient(workspaces: [workspace])
        await api.pauseNextTailResponse(offset: 0)

        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(
            apiFactory: { _ in api },
            streamFactory: { _, _, _, _ in Self.neverConnectingStreamSource() },
            enableRealtime: true,
            snapshotStore: Self.isolatedSnapshotStore(),
            pendingInputStore: Self.isolatedPendingInputStore()
        )
        let startTask = Task { await model.start(sessionId: "session-1", appState: appState) }

        await waitForDetailRequestCount(api, atLeast: 1)
        await waitForTailRequestCount(api, atLeast: 1)
        model.pauseRealtime()

        await api.resumePausedTailResponses()
        await startTask.value

        #expect(model.errorMessage == nil)
        #expect(model.refreshErrorMessage == nil)
        #expect(model.hasLoadedTranscript == false)
        #expect(model.isInitialLoading)
        #expect(!model.hasRealtimeStreamTaskForTesting)
        model.stop()
    }


    @Test
    func startRendersFreshTranscriptPreviewAfterDurableTail() async throws {
        let previewJSON = """
        {
          "event_id": 99,
          "text": "Fresh live bridge text",
          "event_origin": "live_provisional",
          "timestamp": "2026-05-02T20:00:05Z",
          "is_provisional": true,
          "is_complete": false,
          "content_cursor": "cursor-99",
          "is_stale": false
        }
        """
        let workspace = try makeWorkspace(
            eventId: 10,
            content: "Durable tail",
            timestamp: "2026-05-02T20:00:00Z",
            transcriptPreviewJSON: previewJSON
        )
        let api = FakeSessionWorkspaceClient(workspaces: [workspace])
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())

        await model.start(sessionId: "session-1", appState: appState)

        #expect(model.items.map(\.id) == ["event:10", "event:synthetic:preview:99"])
    }

    @Test
    func startRefreshesAlreadyOpenSession() async throws {
        let before = try makeWorkspace(eventId: 10, content: "Before reentry")
        let after = try makeWorkspace(eventId: 11, content: "After reentry")
        let api = FakeSessionWorkspaceClient(workspaces: [before, after])
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())

        await model.start(sessionId: "session-1", appState: appState)
        await model.start(sessionId: "session-1", appState: appState)

        // Re-entering an already-open session reconciles in the BACKGROUND so
        // the resume never blanks the transcript while a refresh is in flight.
        // The refresh still happens; it just isn't awaited by start().
        await waitForWorkspaceRequestCount(api, atLeast: 2)
        await waitForCondition("tail refresh applies the transcript") {
            model.items.map(\.id) == ["event:11"]
        }
        #expect(model.items.map(\.id) == ["event:11"])
        #expect(await api.workspaceRequestCount() == 2)
    }


    /// The phone slept through more events than one window holds: the read
    /// pages back to the rows on screen, so a reader keeps their history.
    @Test
    func loadOlderPrependsPreviousTailPage() async throws {
        let tail = try makeWorkspace(eventId: 51, content: "Recent tail", total: 100, pageOffset: 50)
        let older = try makeWorkspace(eventId: 1, content: "Older page", total: 100, pageOffset: 0)
        let api = FakeSessionWorkspaceClient(workspaces: [tail, older])
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())

        await model.start(sessionId: "session-1", appState: appState)
        await model.loadOlder(sessionId: "session-1", appState: appState)

        #expect(model.items.map(\.id) == ["event:1", "event:51"])
        let olderRequest = await api.tailRequest(at: 1)
        #expect(olderRequest?.offset == 50)
        #expect(olderRequest?.snapshotEventId == "51")
    }

    @Test
    func unchangedTailRefreshKeepsOlderPrefetch() async throws {
        let tail = try makeWorkspace(eventId: 51, content: "Recent tail", total: 100, pageOffset: 50)
        let older = try makeWorkspace(eventId: 1, content: "Older page", total: 100, pageOffset: 0)
        let sameTail = try makeWorkspace(eventId: 51, content: "Recent tail", total: 100, pageOffset: 50)
        let api = FakeSessionWorkspaceClient(workspaces: [tail, older, sameTail])
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(
            apiFactory: { _ in api },
            streamFactory: { _, _, _, _ in Self.neverConnectingStreamSource() },
            enableRealtime: true,
            snapshotStore: Self.isolatedSnapshotStore(),
            pendingInputStore: Self.isolatedPendingInputStore()
        )

        await model.start(sessionId: "session-1", appState: appState)
        recordCurrentTranscriptFrame(model)
        await waitForTailRequestCount(api, atLeast: 2)
        await model.reload(sessionId: "session-1", appState: appState)
        try? await Task.sleep(nanoseconds: 50_000_000)

        let offsets = await api.tailRequestOffsets()
        #expect(offsets == [0, 50, 0])
        model.stop()
    }

    @Test
    func memoryWarningDropsSpeculativePrefetchWithoutClearingTranscriptCache() async throws {
        let tail = try makeWorkspace(eventId: 51, content: "Recent tail", total: 100, pageOffset: 50)
        let prefetchedOlder = try makeWorkspace(eventId: 1, content: "Prefetched older page", total: 100, pageOffset: 0)
        let fetchedAfterWarning = try makeWorkspace(eventId: 2, content: "Fetched after warning", total: 100, pageOffset: 0)
        let otherSession = try makeWorkspace(eventId: 80, content: "Other cached session")
        let cacheDirectory = Self.tempCacheDirectory()
        defer { try? FileManager.default.removeItem(at: cacheDirectory) }
        let cache = TranscriptSnapshotStore(directory: cacheDirectory)
        cache.save(
            serverURL: "https://example.longhouse.ai",
            sessionId: "other-session",
            snapshot: TranscriptSnapshot(
                detail: otherSession.session,
                events: otherSession.events,
                loadedProjectionItemCount: otherSession.events.count,
                totalProjectionItemCount: otherSession.projection.total,
                tailSnapshotEventId: otherSession.events.compactMap(\.legacyNumericId).max().map(String.init)
            )
        )
        let api = FakeSessionWorkspaceClient(workspaces: [tail, prefetchedOlder, fetchedAfterWarning])
        await api.pauseNextTailResponse(offset: 50)
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(
            apiFactory: { _ in api },
            streamFactory: { _, _, _, _ in Self.neverConnectingStreamSource() },
            enableRealtime: true,
            snapshotStore: cache,
            pendingInputStore: Self.isolatedPendingInputStore()
        )

        await model.start(sessionId: "session-1", appState: appState)
        recordCurrentTranscriptFrame(model)
        await waitForTailRequestCount(api, atLeast: 2)
        model.handleMemoryWarning()
        await api.resumePausedTailResponses()
        await waitForTailResponseCount(api, atLeast: 2)

        #expect(cache.load(serverURL: "https://example.longhouse.ai", sessionId: "session-1") != nil)
        #expect(cache.load(serverURL: "https://example.longhouse.ai", sessionId: "other-session") != nil)

        await model.loadOlder(sessionId: "session-1", appState: appState)

        let offsets = await api.tailRequestOffsets()
        #expect(offsets.count == 3)
        #expect(offsets.contains(0))
        #expect(offsets.filter { $0 == 50 }.count == 2)
        #expect(await api.tailRequest(at: 2)?.offset == 50)
        #expect(await api.tailRequest(at: 2)?.snapshotEventId == "51")
        #expect(model.items.map { $0.id } == ["event:2", "event:51"])
        model.stop()
    }

    @Test
    func refreshTailPreservesLoadedOlderPage() async throws {
        let base = try makeWorkspace(eventId: 100, content: "Recent tail", total: 100, pageOffset: 50)
        let olderItems = conversationItems(1...50)
        let heldTailItems = conversationItems(51...100)
        let refreshedTailItems = conversationItems(52...101)
        let api = FakeSessionWorkspaceClient(workspaces: [
            workspacePage(from: base, items: heldTailItems, total: 100, pageOffset: 50, nextCursor: "older-50"),
            workspacePage(from: base, items: olderItems, total: 100, pageOffset: 0, nextCursor: nil),
            workspacePage(from: base, items: refreshedTailItems, total: 101, pageOffset: 51, nextCursor: "older-51")
        ])
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())

        await model.start(sessionId: "session-1", appState: appState)
        await model.loadOlder(sessionId: "session-1", appState: appState)
        await model.reload(sessionId: "session-1", appState: appState)

        let expectedIds = conversationItems(1...101).map(\.id)
        #expect(model.items.map(\.id) == expectedIds)
        let refreshRequest = await api.tailRequest(at: 2)
        #expect(refreshRequest?.offset == 0)
        #expect(refreshRequest?.snapshotEventId == nil)
    }

    /// A full tail refresh joins the rows already held, so older paging goes on
    /// from the top of them. Resetting the cursor to just before the tail made
    /// paging re-read everything loaded (the phone sat at 181 of 526 events).
    @Test
    func olderPagingContinuesFromHeldHistoryAfterFullTailRefresh() async throws {
        let base = try makeWorkspace(eventId: 150, content: "Recent tail", total: 150, pageOffset: 100)
        let api = FakeSessionWorkspaceClient(workspaces: [
            workspacePage(from: base, items: conversationItems(101...150), total: 150, pageOffset: 100, nextCursor: "c100"),
            workspacePage(from: base, items: conversationItems(51...100), total: 150, pageOffset: 50, nextCursor: "c50"),
            workspacePage(from: base, items: conversationItems(102...151), total: 151, pageOffset: 101, nextCursor: "c101"),
            workspacePage(from: base, items: conversationItems(1...50), total: 151, pageOffset: 0, nextCursor: nil)
        ])
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())

        await model.start(sessionId: "session-1", appState: appState)
        await model.loadOlder(sessionId: "session-1", appState: appState)
        await model.reload(sessionId: "session-1", appState: appState)
        await model.loadOlder(sessionId: "session-1", appState: appState)

        #expect(await api.tailRequest(at: 3)?.cursor == "c50")
        let expectedIds = conversationItems(1...151).map(\.id)
        #expect(model.items.map(\.id) == expectedIds)
    }

    @Test
    func startRestoresCachedTailThenRefreshesInBackground() async throws {
        let cached = try makeWorkspace(eventId: 20, content: "Cached tail")
        let fresh = try makeWorkspace(eventId: 21, content: "Network tail")
        let cacheDirectory = Self.tempCacheDirectory()
        defer { try? FileManager.default.removeItem(at: cacheDirectory) }
        let cache = TranscriptSnapshotStore(directory: cacheDirectory)
        cache.save(
            serverURL: "https://example.longhouse.ai",
            sessionId: "session-1",
            snapshot: TranscriptSnapshot(
                detail: cached.session,
                events: cached.events,
                loadedProjectionItemCount: cached.events.count,
                totalProjectionItemCount: cached.projection.total,
                tailSnapshotEventId: cached.events.compactMap(\.legacyNumericId).max().map(String.init)
            )
        )
        let api = FakeSessionWorkspaceClient(workspaces: [fresh])
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, snapshotStore: cache, pendingInputStore: Self.isolatedPendingInputStore())

        await model.start(sessionId: "session-1", appState: appState)

        #expect(model.isInitialLoading == false)
        #expect(model.detail?.id == "session-1")
        await waitForCondition("fresh cached-tail reconcile", sourceLocation: #_sourceLocation) {
            model.items.map(\.id) == ["event:21"]
        }
        #expect(await api.workspaceRequestCount() == 1)
    }

    @Test
    func startRestoresCachedProjectionActionBeforeRefresh() async throws {
        let cached = try makeWorkspace(eventId: 20, content: "Message after interrupt")
        let fresh = try makeWorkspace(eventId: 21, content: "Network tail")
        let projectionItems = [makeActionItem()] + cached.projection.items
        let cacheDirectory = Self.tempCacheDirectory()
        defer { try? FileManager.default.removeItem(at: cacheDirectory) }
        let cache = TranscriptSnapshotStore(directory: cacheDirectory)
        cache.save(
            serverURL: "https://example.longhouse.ai",
            sessionId: "session-1",
            snapshot: TranscriptSnapshot(
                detail: cached.session,
                events: cached.events,
                projectionItems: projectionItems,
                loadedProjectionItemCount: projectionItems.count,
                totalProjectionItemCount: projectionItems.count,
                tailSnapshotEventId: cached.events.compactMap(\.legacyNumericId).max().map(String.init)
            )
        )
        let api = FakeSessionWorkspaceClient(workspaces: [fresh])
        await api.pauseNextTailResponse(offset: 0)
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, snapshotStore: cache, pendingInputStore: Self.isolatedPendingInputStore())

        await model.start(sessionId: "session-1", appState: appState)
        await waitForTailRequestCount(api, atLeast: 1)

        #expect(model.items.map(\.id) == ["action:interrupt-1", "event:20"])

        await api.resumePausedTailResponses()
        await waitForTailResponseCount(api, atLeast: 1)
        model.stop()
    }

    @Test
    func primaryDetailWinsBeforePausedTailAndTailReconcilesTranscript() async throws {
        let cachedPauseRequestJSON = """
        {
          "id": "pause-hook-placeholder",
          "session_id": "session-1",
          "runtime_key": "claude:session-1",
          "kind": "structured_question",
          "status": "pending",
          "provider": "claude",
          "can_respond": false,
          "title": "Claude needs an answer",
          "summary": "Answer this in the original terminal.",
          "tool_name": "AskUserQuestion",
          "questions": [
            {
              "id": "terminal_answer",
              "header": null,
              "question": "Claude is waiting for an interactive answer in the terminal.",
              "multi_select": false,
              "options": []
            }
          ],
          "occurred_at": "2026-06-09T19:14:30Z",
          "last_seen_at": "2026-06-09T19:14:30Z",
          "resolved_at": null,
          "expires_at": null
        }
        """
        let structuredPauseRequestJSON = """
        {
          "id": "pause-scope",
          "session_id": "session-1",
          "runtime_key": "claude:session-1",
          "kind": "structured_question",
          "status": "pending",
          "provider": "claude",
          "can_respond": true,
          "title": "Scope",
          "summary": "Waiting for your answer.",
          "tool_name": "AskUserQuestion",
          "questions": [
            {
              "id": "scope",
              "header": "Scope",
              "question": "What's the scope of the system to build now?",
              "multi_select": false,
              "options": [
                {
                  "label": "Full auth-broker login orchestrator",
                  "description": "Build reusable iMessage-code retrieval and challenge orchestration.",
                  "value": "full_orchestrator"
                },
                {
                  "label": "iMessage code reader first",
                  "description": "Build the SMS-code retrieval primitive before wiring orchestration.",
                  "value": "code_reader"
                }
              ]
            }
          ],
          "occurred_at": "2026-06-09T19:14:31Z",
          "last_seen_at": "2026-06-09T19:14:31Z",
          "resolved_at": null,
          "expires_at": null
        }
        """
        let cached = try makeWorkspace(eventId: 20, content: "Cached placeholder", pauseRequestJSON: cachedPauseRequestJSON)
        let fresh = try makeWorkspace(eventId: 21, content: "Network structured question", pauseRequestJSON: structuredPauseRequestJSON)
        let cacheDirectory = Self.tempCacheDirectory()
        defer { try? FileManager.default.removeItem(at: cacheDirectory) }
        let cache = TranscriptSnapshotStore(directory: cacheDirectory)
        cache.save(
            serverURL: "https://example.longhouse.ai",
            sessionId: "session-1",
            snapshot: TranscriptSnapshot(
                detail: cached.session,
                events: cached.events,
                loadedProjectionItemCount: cached.events.count,
                totalProjectionItemCount: cached.projection.total,
                tailSnapshotEventId: cached.events.compactMap(\.legacyNumericId).max().map(String.init)
            )
        )
        let api = FakeSessionWorkspaceClient(workspaces: [fresh])
        await api.pauseNextTailResponse(offset: 0)
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, snapshotStore: cache, pendingInputStore: Self.isolatedPendingInputStore())

        await model.start(sessionId: "session-1", appState: appState)
        await waitForTailRequestCount(api, atLeast: 1)
        // The tail is held paused, so the structured question can only come
        // from the primary detail lane. Wait for that lane rather than assert
        // the instant the tail request is sent: on a slow VM the primary
        // response may still be in flight.
        await waitForCondition("primary detail pause request", sourceLocation: #_sourceLocation) {
            model.detail?.activePauseRequest?.id == "pause-scope"
        }
        #expect(model.detail?.activePauseRequest?.questions.first?.id == "scope")

        await api.resumePausedTailResponses()
        await waitForCondition("tail transcript", sourceLocation: #_sourceLocation) {
            model.items.map(\.id) == ["event:21"]
        }
        let request = try #require(model.detail?.activePauseRequest)
        #expect(request.id == "pause-scope")
        #expect(request.canRespond)
        #expect(request.questions.first?.id == "scope")
        #expect(request.questions.first?.options.map(\.label) == [
            "Full auth-broker login orchestrator",
            "iMessage code reader first"
        ])
    }

    @Test
    func cachePreservesLoadedOlderPagesAcrossViewModels() async throws {
        let base = try makeWorkspace(eventId: 100, content: "Recent tail", total: 100, pageOffset: 50)
        let olderItems = conversationItems(1...50)
        let heldTailItems = conversationItems(51...100)
        let freshTailItems = conversationItems(52...101)
        let cacheDirectory = Self.tempCacheDirectory()
        defer { try? FileManager.default.removeItem(at: cacheDirectory) }
        let cache = TranscriptSnapshotStore(directory: cacheDirectory)
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"

        let firstAPI = FakeSessionWorkspaceClient(workspaces: [
            workspacePage(from: base, items: heldTailItems, total: 100, pageOffset: 50, nextCursor: "older-50"),
            workspacePage(from: base, items: olderItems, total: 100, pageOffset: 0, nextCursor: nil)
        ])
        let firstModel = SessionViewModel(apiFactory: { _ in firstAPI }, enableRealtime: false, snapshotStore: cache, pendingInputStore: Self.isolatedPendingInputStore())
        await firstModel.start(sessionId: "session-1", appState: appState)
        await firstModel.loadOlder(sessionId: "session-1", appState: appState)

        let secondAPI = FakeSessionWorkspaceClient(workspaces: [
            workspacePage(from: base, items: freshTailItems, total: 101, pageOffset: 51, nextCursor: "older-51")
        ])
        await secondAPI.pauseNextTailResponse(offset: 0)
        let secondModel = SessionViewModel(apiFactory: { _ in secondAPI }, enableRealtime: false, snapshotStore: cache, pendingInputStore: Self.isolatedPendingInputStore())
        await secondModel.start(sessionId: "session-1", appState: appState)
        let cachedItemIds = conversationItems(1...100).map(\.id)
        await waitForCondition("cached history frame", sourceLocation: #_sourceLocation) {
            secondModel.items.map(\.id) == cachedItemIds
        }
        recordCurrentTranscriptFrame(secondModel)
        // The cached frame paints without waiting on the network, so the tail
        // request may not have reached its pause yet; resuming earlier would
        // release nothing and leave it paused.
        await waitForCount("tail paused behind the cached frame", atLeast: 1) {
            await secondAPI.pausedTailResponseCount()
        }
        await secondAPI.resumePausedTailResponses()
        let refreshedItemIds = conversationItems(1...101).map(\.id)
        await waitForCondition("preserved cached history reconcile", sourceLocation: #_sourceLocation) {
            secondModel.items.map(\.id) == refreshedItemIds
        }
        #expect(await secondAPI.workspaceRequestCount() == 1)
    }

    @Test
    func coldTailFailureKeepsComposerGateClosedUntilRetrySucceeds() async throws {
        let workspace = try makeWorkspace(eventId: 10, content: "Cold-load transcript")
        let api = FakeSessionWorkspaceClient(workspaces: [workspace])
        await api.failFutureWorkspaceLoads()
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())

        await model.start(sessionId: "session-1", appState: appState)
        await waitForCondition("primary detail after tail failure", sourceLocation: #_sourceLocation) {
            model.detail != nil
        }

        #expect(model.detail != nil)
        #expect(!model.isInitialLoading)
        #expect(!model.hasLoadedTranscript)
        #expect(model.errorMessage != nil)

        await api.allowFutureWorkspaceLoads()
        await api.pauseNextTailResponse(offset: 0)
        let failedTailCount = await api.tailRequestCount()
        let retry = Task {
            await model.reload(sessionId: "session-1", appState: appState)
        }
        await waitForTailRequestCount(api, atLeast: failedTailCount + 1)

        #expect(model.isInitialLoading)
        #expect(!model.hasLoadedTranscript)

        await api.resumePausedTailResponses()
        await retry.value

        #expect(!model.isInitialLoading)
        #expect(model.hasLoadedTranscript)
        #expect(model.errorMessage == nil)
        #expect(model.items.map(\.id) == ["event:10"])
    }

    @Test
    func sendReturnsBeforeWorkspaceRefreshCompletes() async throws {
        let before = try makeWorkspace(eventId: 10, content: "Before send")
        let after = try makeWorkspace(eventId: 11, content: "After send")
        let api = FakeSessionWorkspaceClient(workspaces: [before, after])
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())

        await model.start(sessionId: "session-1", appState: appState)
        await api.failFutureWorkspaceLoads()
        let sent = await model.sendResult(text: "continue", sessionId: "session-1", appState: appState)

        #expect(sent.isSuccessfulHandoff)
        #expect(model.lastSendOutcome == .sent)
        #expect(model.items.map(\.id) == ["event:10"])
        #expect(model.submittedInputs.count == 1)
        #expect(model.submittedInputs.first?.phase == .sent)
        #expect(await api.sendRequests() == ["continue:auto"])
    }

    @Test
    func sendSynchronouslyAddsSubmittedInputForTranscriptPayload() async throws {
        let before = try makeWorkspace(eventId: 10, content: "Before send")
        let api = FakeSessionWorkspaceClient(workspaces: [before])
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("lh-helm-success-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = PendingInputStore(directory: directory)
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: store)

        await model.start(sessionId: "session-1", appState: appState)
        let sent = await model.sendResult(text: "continue", sessionId: "session-1", appState: appState)

        #expect(sent.isSuccessfulHandoff)
        #expect(model.submittedInputs.first?.text == "continue")
        #expect(model.submittedInputs.first?.phase == .sent)
        let persisted = store.load(
            serverURL: appState.serverURL,
            sessionId: "session-1",
            authGeneration: SharedAuthStore.authGeneration(for: appState.serverURL)
        )
        #expect(persisted.count == 1)
        #expect(persisted.first?.isDeliveryConfirmed == true)
        #expect(persisted.first?.attachments.isEmpty == true)

    }
    @Test
    func sendDoesNotBlankTranscriptWhenBestEffortRefreshFails() async throws {
        let before = try makeWorkspace(eventId: 10, content: "Before send")
        let api = FakeSessionWorkspaceClient(workspaces: [before])
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())

        await model.start(sessionId: "session-1", appState: appState)
        await api.failFutureWorkspaceLoads()
        let sent = await model.sendResult(text: "continue", sessionId: "session-1", appState: appState)

        #expect(sent.isSuccessfulHandoff)
        #expect(model.errorMessage == nil)
        #expect(model.refreshErrorMessage == nil)
        #expect(model.items.map(\.id) == ["event:10"])
        #expect(model.submittedInputs.first?.phase == .sent)
        #expect(await api.workspaceRequestCount() >= 1)
    }

    @Test
    func ambiguousSendKeepsSubmittedTextWithoutTerminalFailure() async throws {
        let before = try makeWorkspace(eventId: 10, content: "Before send")
        let api = FakeSessionWorkspaceClient(workspaces: [before])
        await api.failFutureSends(URLError(.notConnectedToInternet))
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())

        await model.start(sessionId: "session-1", appState: appState)
        let sent = await model.sendResult(text: "do not lose this", sessionId: "session-1", appState: appState)

        #expect(!sent.isSuccessfulHandoff)
        #expect(model.submittedInputs.count == 1)
        #expect(model.submittedInputs.first?.text == "do not lose this")
        // Never reached the server: keep sending under the same request ID
        // instead of asking the user to retry.
        #expect(model.submittedInputs.first?.phase == .submitting)
        #expect(model.submittedInputs.first?.lastError == SessionViewModel.reconnectingDetail)
        #expect(model.errorMessage == nil)
        #expect(model.refreshErrorMessage?.contains("Send failed") != true)
    }

    @Test
    func runtimeRestartingUsesExistingSameIdRetryWithoutFailing() async throws {
        let before = try makeWorkspace(eventId: 10, content: "Before send")
        let api = FakeSessionWorkspaceClient(workspaces: [before])
        await api.setSendSteps([
            .runtimeRestarting(
                claim: HostLifecycle(
                    state: .updating,
                    runtimeEpoch: "runtime-a",
                    attemptId: "attempt-1",
                    phase: "drain",
                    expectedBackBy: nil,
                    deadline: nil,
                    cutoff: nil
                ),
                retryAfter: 1
            )
        ])
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(
            apiFactory: { _ in api },
            enableRealtime: false,
            snapshotStore: Self.isolatedSnapshotStore(),
            pendingInputStore: Self.isolatedPendingInputStore()
        )

        await model.start(sessionId: "session-1", appState: appState)
        let sent = await model.sendResult(text: "continue after update", sessionId: "session-1", appState: appState)
        let requestId = try #require(model.submittedInputs.first?.clientRequestId)

        #expect(!sent.isSuccessfulHandoff)
        #expect(model.submittedInputs.first?.phase == .submitting)
        #expect(model.hostUpdateState.presentation(at: Date()) == .updating)
        #expect(model.submittedInputsForTranscript(at: Date()).first?.lastError == HostLinkCopy.sendQueued)
        #expect(await api.sentRequestIds() == [requestId])

        await waitForCount("runtime restart same-id resend", atLeast: 2, sourceLocation: #_sourceLocation) {
            await api.sentRequestIds().count
        }
        await waitForCondition("runtime restart send accepted", sourceLocation: #_sourceLocation) {
            model.submittedInputs.first?.phase == .sent
        }

        #expect(await api.sentRequestIds() == [requestId, requestId])
        #expect(model.hostUpdateState.presentation(at: Date()) == nil)
        model.stop()
    }

    @Test
    func automaticResendKeepsWaitingAboutThreeMinutesWhenLonghouseSaysWaitAndThirtySecondsForANetworkDrop() {
        func ladder(serverSaidWait: Bool) -> [Duration] {
            var delays: [Duration] = []
            var attempt = 0
            while let delay = SessionViewModel.automaticResendDelay(attempt: attempt, serverSaidWait: serverSaidWait) {
                delays.append(delay)
                attempt += 1
            }
            return delays
        }
        let firstFive: [Duration] = [.seconds(1), .seconds(2), .seconds(4), .seconds(8), .seconds(15)]
        // A dropped network: the row stays Sending until a receipt read answers.
        #expect(ladder(serverSaidWait: false) == firstFive)
        // Longhouse answered "wait" (a deploy's drain, a busy catalog): about
        // three minutes, as the web app (inputOutboxStorage.ts autoRetryDelayMs).
        let waited = ladder(serverSaidWait: true)
        #expect(Array(waited.prefix(5)) == firstFive)
        #expect(waited.dropFirst(5).allSatisfy { $0 == .seconds(15) })
        let total = waited.reduce(Duration.zero, +)
        #expect(total >= .seconds(150))
        #expect(total <= .seconds(240))
    }

    @Test
    func sendWaitCodesIncludeTheReceiptLonghouseCouldNotConfirm() {
        for code in ["runtime_draining", "runtime_restarting", "catalog_unavailable", "storage_lane_busy", "input_receipt_unknown"] {
            #expect(SessionViewModel.isSendWaitCode(code), "\(code)")
        }
        for code in ["turn_ended", "provider_launch_failed", "delivery_unknown", nil] as [String?] {
            #expect(!SessionViewModel.isSendWaitCode(code), "\(code ?? "nil")")
        }
    }

    @Test
    func sendCaughtByADeployDrainIsResentUnderTheSameRequestId() async throws {
        // A send in flight when a deploy's drain began got 503
        // input_receipt_unknown ("Send it again; it will not be sent twice").
        // The app re-sends it under the same request ID instead of leaving it
        // for a receipt read that finds nothing and shows Not sent.
        let before = try makeWorkspace(eventId: 10, content: "Before send")
        let api = FakeSessionWorkspaceClient(workspaces: [before])
        await api.setSendSteps([.inputOperationError(status: 503, code: "input_receipt_unknown", disposition: .unknown)])
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(
            apiFactory: { _ in api },
            enableRealtime: false,
            snapshotStore: Self.isolatedSnapshotStore(),
            pendingInputStore: Self.isolatedPendingInputStore()
        )

        await model.start(sessionId: "session-1", appState: appState)
        let sent = await model.sendResult(text: "sent during the drain", sessionId: "session-1", appState: appState)
        let requestId = try #require(model.submittedInputs.first?.clientRequestId)

        #expect(!sent.isSuccessfulHandoff)
        #expect(model.submittedInputs.first?.phase == .submitting)
        #expect(model.submittedInputs.first?.lastError == SessionViewModel.reconnectingDetail)
        #expect(model.errorMessage == nil)

        await waitForCount("receipt-unknown same-id resend", atLeast: 2, sourceLocation: #_sourceLocation) {
            await api.sentRequestIds().count
        }
        await waitForCondition("receipt-unknown resend accepted", sourceLocation: #_sourceLocation) {
            model.submittedInputs.first?.phase == .sent
        }

        #expect(await api.sentRequestIds() == [requestId, requestId])
        model.stop()
    }

    @Test
    func rejectedAttachmentSendIsTerminalAndKeepsTheServerReason() async throws {
        let before = try makeWorkspace(eventId: 10, content: "Before send")
        let api = FakeSessionWorkspaceClient(workspaces: [before])
        let serverReason = "unsupported attachment type: None"
        await api.setSendSteps([.httpRejected(status: 400, message: serverReason)])
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("lh-http-rejection-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = PendingInputStore(directory: directory)
        let model = SessionViewModel(
            apiFactory: { _ in api },
            enableRealtime: false,
            pendingInputStore: store
        )
        let attachment = ComposerAttachment(
            id: UUID(),
            filename: "shot.jpg",
            data: Data([0xFF, 0xD8, 0xFF, 0xD9]),
            mimeType: "image/jpeg",
            thumbnail: nil
        )

        await model.start(sessionId: "session-1", appState: appState)
        let sent = await model.sendResult(
            text: "Inspect this screenshot",
            sessionId: "session-1",
            appState: appState,
            attachments: [attachment]
        )

        #expect(!sent.isSuccessfulHandoff)
        #expect(model.submittedInputs.first?.phase == .failed)
        #expect(model.submittedInputs.first?.lastError == serverReason)
        #expect(model.errorMessage == "Could not send: \(serverReason)")
        #expect(model.refreshErrorMessage == nil)
        let retained = store.load(
            serverURL: appState.serverURL,
            sessionId: "session-1",
            authGeneration: SharedAuthStore.authGeneration(for: appState.serverURL)
        )
        #expect(retained.count == 1)
        #expect(retained.first?.attachments.first?.data == attachment.data)
    }

    @Test
    func deliveryUnknownAnswerStaysPendingWhileReceiptDelivers() async throws {
        let before = try makeWorkspace(eventId: 10, content: "Before send")
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("lh-delivery-unknown-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = PendingInputStore(directory: directory)
        let authGeneration = SharedAuthStore.authGeneration(for: appState.serverURL)
        let clientRequestId = "delivering-after-502"
        #expect(store.save(PendingInputIntent(
            clientRequestId: clientRequestId,
            serverURL: appState.serverURL,
            authGeneration: authGeneration,
            sessionId: "session-1",
            text: "retain this",
            intent: "auto",
            attachments: [],
            createdAt: Date()
        )))
        let api = FakeSessionWorkspaceClient(workspaces: [before])
        await api.setSessionInputReceiptResponse(SessionInputReceiptState(
            clientRequestId: clientRequestId,
            intent: "auto",
            status: "delivering",
            disposition: .accepted,
            deliveryStatus: "delivering",
            liveInputId: "receipt-1"
        ))
        await api.failFutureSends(
            LonghouseAPIError.structured(
                status: 502,
                errorCode: "delivery_unknown",
                message: "Provider handoff status is unknown."
            )
        )
        let model = SessionViewModel(
            apiFactory: { _ in api },
            enableRealtime: false,
            pendingInputStore: store
        )

        await model.start(sessionId: "session-1", appState: appState)
        await api.waitForSessionInputReceiptQuery()
        let sent = await model.retryPendingInput(
            clientRequestId: clientRequestId,
            sessionId: "session-1",
            appState: appState
        )
        for _ in 0..<20 { await Task.yield() }

        // Longhouse may have it: the row keeps waiting, with no words, no
        // actions and no banner, until the receipt settles.
        #expect(!sent)
        #expect(await api.sentRequestIds() == [clientRequestId])
        let row = try #require(model.submittedInputs.first)
        #expect(row.phase == .submitting)
        #expect(WebTranscriptView.submittedStatus(row) == "")
        #expect(model.errorMessage == nil)
        #expect(model.refreshErrorMessage == nil)
        #expect(store.load(
            serverURL: appState.serverURL,
            sessionId: "session-1",
            authGeneration: authGeneration
        ).map(\.clientRequestId) == [clientRequestId])
    }

    @Test
    func signedOutFailureRetriesAsAFreshSendAndReplacesTheRow() async throws {
        let before = try makeWorkspace(eventId: 10, content: "Before send")
        let api = FakeSessionWorkspaceClient(workspaces: [before])
        await api.setSendSteps([
            .inputOperationError(status: 409, code: "provider_auth_required", disposition: .rejected, retryable: true),
        ])
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("lh-signed-out-retry-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = PendingInputStore(directory: directory)
        let model = SessionViewModel(
            apiFactory: { _ in api },
            enableRealtime: false,
            pendingInputStore: store
        )
        await model.start(sessionId: "session-1", appState: appState)

        let first = await model.sendResult(
            text: "dive into the app",
            sessionId: "session-1",
            appState: appState,
            model: "gpt-6.3-astra",
            effort: "high"
        )
        #expect(first == .rejected)
        let failed = try #require(model.submittedInputs.first)
        #expect(failed.phase == .failed)
        #expect(failed.retryable)
        #expect(failed.canRetryAsFreshSend)

        let retried = await model.retrySubmittedInput(
            clientRequestId: failed.clientRequestId,
            sessionId: "session-1",
            appState: appState
        )
        #expect(retried)
        let ids = await api.sentRequestIds()
        #expect(ids.count == 2)
        let freshId = try #require(ids.last)
        #expect(freshId != failed.clientRequestId)
        #expect(await api.sendRequests().last == "dive into the app:auto")
        let configs = await api.sentModelEfforts()
        #expect(configs.count == 2)
        #expect(configs.last?.model == "gpt-6.3-astra")
        #expect(configs.last?.effort == "high")
        #expect(model.submittedInputs.map(\.clientRequestId) == [freshId])
        #expect(model.submittedInputs.first?.phase != .failed)
        let authGeneration = SharedAuthStore.authGeneration(for: appState.serverURL)
        #expect(!store.load(
            serverURL: appState.serverURL,
            sessionId: "session-1",
            authGeneration: authGeneration
        ).contains { $0.clientRequestId == failed.clientRequestId })
    }

    @Test
    func dispatchPendingInputAppliesCanonicalReceiptDeliveryPhase() async throws {
        let before = try makeWorkspace(eventId: 10, content: "Before send")
        let api = FakeSessionWorkspaceClient(workspaces: [before])
        let startingReceipt = SessionInputReceiptState(
            clientRequestId: "will-match-by-nil-response-id",
            intent: "auto",
            status: "delivering",
            disposition: .accepted,
            deliveryStatus: "delivering",
            liveInputId: "turn-1",
            turn: ConsoleTurnReceipt(
                isFresh: true,
                origin: "user",
                receiptId: "turn-1",
                runId: "run-1",
                startedAt: nil,
                state: "starting",
                transcriptStartedAt: nil,
                turnId: "turn-1"
            ),
            delivery: "starting"
        )
        await api.setSendSteps([
            .response(
                SessionInputResponse(
                    outcome: .sent,
                    disposition: .accepted,
                    deliveryStatus: "delivering",
                    inputId: nil,
                    liveInputId: "turn-1",
                    clientRequestId: nil,
                    turn: startingReceipt.turn,
                    intent: .auto,
                    queued: [],
                    receipt: startingReceipt
                )
            ),
        ])
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("lh-canonical-receipt-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let model = SessionViewModel(
            apiFactory: { _ in api },
            enableRealtime: false,
            pendingInputStore: PendingInputStore(directory: directory)
        )
        await model.start(sessionId: "session-1", appState: appState)

        let outcome = await model.sendResult(
            text: "start a console turn",
            sessionId: "session-1",
            appState: appState
        )
        #expect(outcome == .accepted)
        let row = try #require(model.submittedInputs.first)
        #expect(row.phase == .working)
        #expect(row.delivery == "starting")
        #expect(row.startsProvider)
    }

    @Test
    func failureAfterDeliveryOffersNoRetry() async throws {
        let before = try makeWorkspace(eventId: 10, content: "Before send")
        let api = FakeSessionWorkspaceClient(workspaces: [before])
        await api.setSendSteps([
            .inputOperationError(status: 409, code: "provider_quota_exceeded", disposition: .rejected),
        ])
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("lh-no-retry-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let model = SessionViewModel(
            apiFactory: { _ in api },
            enableRealtime: false,
            pendingInputStore: PendingInputStore(directory: directory)
        )
        await model.start(sessionId: "session-1", appState: appState)

        _ = await model.sendResult(text: "summarise", sessionId: "session-1", appState: appState)
        let failed = try #require(model.submittedInputs.first)
        #expect(failed.phase == .failed)
        #expect(!failed.canRetryAsFreshSend)
        #expect(await model.retrySubmittedInput(
            clientRequestId: failed.clientRequestId,
            sessionId: "session-1",
            appState: appState
        ) == false)
        #expect(await api.sentRequestIds().count == 1)
    }

    @Test
    func missingReceiptCannotDowngradeRetriedActiveConsoleTurn() async throws {
        let before = try makeWorkspace(eventId: 10, content: "Before send")
        let api = FakeSessionWorkspaceClient(workspaces: [before])
        await api.failFutureSends(
            LonghouseAPIError.structured(
                status: 502,
                errorCode: "delivery_unknown",
                message: "Provider handoff status is unknown."
            )
        )
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("lh-retry-reconcile-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = PendingInputStore(directory: directory)
        let model = SessionViewModel(
            apiFactory: { _ in api },
            enableRealtime: false,
            pendingInputStore: store
        )

        await model.start(sessionId: "session-1", appState: appState)
        let detailRequestsBeforeRetry = await api.detailRequestCount()
        let detailResponsesBeforeRetry = await api.detailResponseCount()
        await api.pauseNextDetailResponse()
        defer { Task { await api.resumePausedDetailResponses() } }

        let first = await model.sendResult(
            text: "keep one Console operation",
            sessionId: "session-1",
            appState: appState
        )
        #expect(first == .unknown)
        await api.waitForSessionInputReceiptQuery()
        await waitForDetailRequestCount(api, atLeast: detailRequestsBeforeRetry + 1)
        let clientRequestId = try #require(model.submittedInputs.first?.clientRequestId)

        await api.setSendSteps([
            .response(
                SessionInputResponse(
                    outcome: .sent,
                    disposition: .accepted,
                    inputId: nil,
                    liveInputId: "live-turn-1",
                    clientRequestId: clientRequestId,
                    turn: ConsoleTurnReceipt(
                        isFresh: true,
                        origin: "user",
                        receiptId: "live-turn-1",
                        runId: "run-1",
                        startedAt: nil,
                        state: "active",
                        transcriptStartedAt: nil,
                        turnId: "turn-1"
                    ),
                    intent: .auto,
                    queued: []
                )
            ),
        ])
        let retried = await model.retryPendingInput(
            clientRequestId: clientRequestId,
            sessionId: "session-1",
            appState: appState
        )
        #expect(retried)
        #expect(model.submittedInputs.first?.phase == .working)

        await api.resumeFirstPausedDetailResponse()
        await waitForDetailResponseCount(api, atLeast: detailResponsesBeforeRetry + 1)
        for _ in 0..<20 {
            await Task.yield()
        }
        #expect(model.submittedInputs.first?.phase == .working)
        #expect(model.submittedInputs.first?.lastError == nil)
    }

    @Test
    func failedDeliveryUnknownReceiptReadsNoAnswerUntilEchoLinks() async throws {
        let before = try makeWorkspace(eventId: 10, content: "Before send")
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("lh-reopened-unknown-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = PendingInputStore(directory: directory)
        let authGeneration = SharedAuthStore.authGeneration(for: appState.serverURL)
        let clientRequestId = "reopened-delivery-unknown"
        let pending = PendingInputIntent(
            clientRequestId: clientRequestId,
            serverURL: appState.serverURL,
            authGeneration: authGeneration,
            sessionId: "session-1",
            text: "retain uncertain input",
            intent: "auto",
            attachments: [],
            createdAt: Date(timeIntervalSince1970: 1)
        )
        #expect(store.save(pending))

        let error = "delivery_unknown: provider response not confirmed"
        let receipt = SessionInputReceiptState(
            clientRequestId: clientRequestId,
            intent: "auto",
            status: "failed",
            disposition: .accepted,
            deliveryStatus: "failed",
            liveInputId: "receipt-1",
            error: error,
            delivery: "unconfirmed"
        )
        let api = FakeSessionWorkspaceClient(workspaces: [before])
        await api.setSessionInputReceiptResponse(receipt)
        let model = SessionViewModel(
            apiFactory: { _ in api },
            enableRealtime: false,
            pendingInputStore: store
        )

        await model.start(sessionId: "session-1", appState: appState)
        await api.waitForSessionInputReceiptQuery()
        for _ in 0..<20 {
            if model.submittedInputs.first?.lastError == error { break }
            await Task.yield()
        }

        #expect(model.submittedInputs.first?.phase == .noAnswer)
        #expect(model.submittedInputs.first?.deliveryStatus == "failed")
        #expect(model.submittedInputs.first?.lastError == error)
        #expect(model.submittedInputs.first.map(WebTranscriptView.submittedStatus)
            == "No answer from your machine: it may still reach the agent")
        #expect(model.errorMessage == nil)
        #expect(model.refreshErrorMessage == nil)
        #expect(SessionViewModel.pendingInputPollDelay(submittedInputs: model.submittedInputs, now: Date()) != nil)
        #expect(
            store.load(
                serverURL: appState.serverURL,
                sessionId: "session-1",
                authGeneration: authGeneration
            ).map(\.clientRequestId) == [clientRequestId]
        )

        // The agent answered after all: the server links the echo and the
        // same receipt settles as delivered.
        await api.setSessionInputReceiptResponse(SessionInputReceiptState(
            clientRequestId: clientRequestId,
            intent: "auto",
            status: "delivered",
            disposition: .accepted,
            deliveryStatus: "delivered",
            liveInputId: "receipt-1",
            eventId: "late-echo",
            createdAt: ISO8601DateFormatter().string(from: Date())
        ))
        let reopened = SessionViewModel(
            apiFactory: { _ in api },
            enableRealtime: false,
            pendingInputStore: store
        )
        await reopened.start(sessionId: "session-1", appState: appState)
        await waitForCondition("late echo settles the no-answer row") {
            reopened.submittedInputs.first.map { $0.phase == .sent } ?? true
        }
        #expect(reopened.submittedInputs.first?.linkedEventId == "late-echo")
    }

    @Test
    func hidingNoAnswerRowDismissesItLocally() async throws {
        let before = try makeWorkspace(eventId: 10, content: "Before send")
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("lh-hide-no-answer-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = PendingInputStore(directory: directory)
        let authGeneration = SharedAuthStore.authGeneration(for: appState.serverURL)
        let clientRequestId = "hide-no-answer"
        #expect(store.save(PendingInputIntent(
            clientRequestId: clientRequestId,
            serverURL: appState.serverURL,
            authGeneration: authGeneration,
            sessionId: "session-1",
            text: "hide me",
            intent: "auto",
            attachments: [],
            createdAt: Date()
        )))
        let api = FakeSessionWorkspaceClient(workspaces: [before])
        await api.setSessionInputReceiptResponse(SessionInputReceiptState(
            clientRequestId: clientRequestId,
            intent: "auto",
            status: "failed",
            disposition: .accepted,
            deliveryStatus: "failed",
            error: "provider_delivery_unknown: no echo after 60s",
            delivery: "unconfirmed"
        ))
        let model = SessionViewModel(
            apiFactory: { _ in api },
            enableRealtime: false,
            pendingInputStore: store
        )

        await model.start(sessionId: "session-1", appState: appState)
        await waitForCondition("no-answer verdict") {
            model.submittedInputs.first?.phase == .noAnswer
        }
        // Hide is the discard action: local only, never a resend.
        model.discardPendingInput(clientRequestId: clientRequestId, sessionId: "session-1", appState: appState)

        #expect(model.submittedInputs.isEmpty)
        #expect(store.load(serverURL: appState.serverURL, sessionId: "session-1", authGeneration: authGeneration).isEmpty)
        #expect(await api.sentRequestIds().isEmpty)
    }
    @Test
    func reopeningRestoresEachPendingOperationWithoutDispatching() async throws {
        let before = try makeWorkspace(eventId: 10, content: "Before send")
        let api = FakeSessionWorkspaceClient(workspaces: [before])
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("lh-reopen-pending-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = PendingInputStore(directory: directory)
        let intent = PendingInputIntent(
            clientRequestId: "ios-reopen-1",
            serverURL: appState.serverURL,
            authGeneration: SharedAuthStore.authGeneration(for: appState.serverURL),
            sessionId: "session-1",
            text: "survive relaunch",
            intent: "auto",
            attachments: [],
            createdAt: Date(timeIntervalSince1970: 1_000)
        )
        #expect(store.save(intent))

        let first = SessionViewModel(
            apiFactory: { _ in api },
            enableRealtime: false,
            pendingInputStore: store
        )
        await first.start(sessionId: "session-1", appState: appState)
        #expect(first.submittedInputs.map(\.clientRequestId) == ["ios-reopen-1"])

        let second = SessionViewModel(
            apiFactory: { _ in api },
            enableRealtime: false,
            pendingInputStore: store
        )
        await second.start(sessionId: "session-1", appState: appState)
        #expect(second.submittedInputs.map(\.clientRequestId) == ["ios-reopen-1"])
        #expect(await api.sendRequests() == [])
    }

    @Test
    func structuredSendRejectionIsTerminalFailure() async throws {
        let before = try makeWorkspace(eventId: 10, content: "Before send")
        let api = FakeSessionWorkspaceClient(workspaces: [before])
        await api.failFutureSends(LonghouseAPIError.structured(
            status: 409,
            errorCode: "input_conflict",
            message: "That client request id already belongs to a different message."
        ))
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())

        await model.start(sessionId: "session-1", appState: appState)
        let sent = await model.sendResult(text: "conflict", sessionId: "session-1", appState: appState)

        #expect(!sent.isSuccessfulHandoff)
        #expect(model.submittedInputs.count == 1)
        #expect(model.submittedInputs.first?.phase == .failed)
        #expect(model.errorMessage == "Could not send: That client request id already belongs to a different message.")
        #expect(model.refreshErrorMessage == nil)
    }

    @Test
    func queuedSendUpdatesSubmittedStateWithoutTranscriptRefresh() async throws {
        let before = try makeWorkspace(eventId: 10, content: "Before send")
        let api = FakeSessionWorkspaceClient(
            workspaces: [before],
            sendResponse: SessionInputResponse(
                outcome: .queued,
                inputId: 7,
                clientRequestId: nil,
                intent: .followUp,
                queued: [
                    QueuedInputSummary(
                        id: 7,
                        text: "next",
                        intent: .followUp,
                        status: .queued,
                        lastError: nil,
                        createdAt: "2026-05-02T20:00:00Z"
                    )
                ]
            )
        )
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())

        await model.start(sessionId: "session-1", appState: appState)
        let sent = await model.sendResult(text: "next", sessionId: "session-1", appState: appState, intent: "follow_up")

        #expect(sent.isSuccessfulHandoff)
        #expect(model.lastSendOutcome == .queued)
        #expect(model.queuedInputCount == 1)
        #expect(model.submittedInputs.first?.phase == .queued)
        #expect(model.submittedInputs.first?.serverInputId == 7)
    }

    /// A send the server held moves on with its served receipt: an `auto` the
    /// server delivered into the running turn reads as a steer, and a detail
    /// fetched before that cannot pull the row back to waiting.
    @Test
    func servedReceiptMovesAWaitingRowOnAndNeverBack() async throws {
        let before = try makeWorkspace(eventId: 10, content: "Before send")
        let api = FakeSessionWorkspaceClient(
            workspaces: [before],
            sendResponse: SessionInputResponse(
                outcome: .queued,
                inputId: 7,
                clientRequestId: nil,
                intent: .auto,
                queued: []
            )
        )
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())

        await model.start(sessionId: "session-1", appState: appState)
        _ = await model.sendResult(text: "next", sessionId: "session-1", appState: appState)
        let sent = try #require(model.submittedInputs.first)
        #expect(sent.phase == .queued)
        #expect(sent.appliedIntent == "auto")
        #expect(WebTranscriptView.submittedStatus(sent) == "Waiting to send")

        func receipt(intent: String, status: String) -> SessionInputReceipt {
            SessionInputReceipt(clientRequestId: sent.clientRequestId, intent: intent, status: status, createdAt: nil, eventId: nil)
        }
        var detail = try #require(model.detail)

        detail.inputReceipts = [receipt(intent: "steer", status: "delivering")]
        model.detail = detail
        #expect(model.submittedInputs.first?.deliveryStatus == "delivering")
        #expect(model.submittedInputs.first.map { WebTranscriptView.submittedStatus($0) } == "Steering at next step")

        detail.inputReceipts = [receipt(intent: "steer", status: "delivered")]
        model.detail = detail
        #expect(model.submittedInputs.first?.deliveryStatus == "delivered")
        #expect(model.submittedInputs.first?.appliedIntent == "steer")
        #expect(model.submittedInputs.first.map { WebTranscriptView.submittedStatus($0) } == "Steering at next step")
        // Only the label moved; the send machinery's phase is its own.
        #expect(model.submittedInputs.first?.phase == .queued)

        detail.inputReceipts = [receipt(intent: "auto", status: "queued")]
        model.detail = detail
        #expect(model.submittedInputs.first?.deliveryStatus == "delivered")
        #expect(model.submittedInputs.first.map { WebTranscriptView.submittedStatus($0) } == "Steering at next step")

        // Failure stays with the code that owns it.
        detail.inputReceipts = [receipt(intent: "steer", status: "failed")]
        model.detail = detail
        #expect(model.submittedInputs.first?.deliveryStatus == "delivered")
    }

    @Test
    func activeConsoleReceiptKeepsOptimisticBubbleWorking() async throws {
        let before = try makeWorkspace(eventId: 10, content: "Before send")
        let api = FakeSessionWorkspaceClient(
            workspaces: [before],
            sendResponse: SessionInputResponse(
                outcome: .sent,
                inputId: nil,
                clientRequestId: nil,
                turn: ConsoleTurnReceipt(
                    isFresh: true,
                    origin: "user",
                    receiptId: nil,
                    runId: "run-1",
                    startedAt: nil,
                    state: "active",
                    transcriptStartedAt: nil,
                    turnId: "turn-1"
                ),
                intent: .auto,
                queued: []
            )
        )
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("lh-active-console-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = PendingInputStore(directory: directory)
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: store)
        let attachment = ComposerAttachment(
            id: UUID(),
            filename: "active.jpg",
            data: Data([0x01, 0x02, 0x03]),
            mimeType: "image/jpeg",
            thumbnail: nil
        )

        await model.start(sessionId: "session-1", appState: appState)
        #expect((await model.sendResult(
            text: "work on this",
            sessionId: "session-1",
            appState: appState,
            attachments: [attachment]
        )).isSuccessfulHandoff)
        #expect(model.lastSendOutcome == nil)
        #expect(model.submittedInputs.first?.phase == .working)
        #expect(model.submittedInputs.first?.turnId == "turn-1")
        #expect(model.submittedInputs.first?.runId == "run-1")
        #expect(
            SessionViewModel.pendingInputPollDelay(
                submittedInputs: model.submittedInputs,
                now: Date()
            ) == 2_000_000_000
        )
        let retained = store.load(
            serverURL: appState.serverURL,
            sessionId: "session-1",
            authGeneration: SharedAuthStore.authGeneration(for: appState.serverURL)
        )
        #expect(retained.first?.attachments.first?.data == attachment.data)
    }

    @Test
    func startingConsoleTurnOutranksQueuedHandoffOutcome() async throws {
        let before = try makeWorkspace(eventId: 10, content: "Before send")
        let api = FakeSessionWorkspaceClient(
            workspaces: [before],
            sendResponse: SessionInputResponse(
                outcome: .queued,
                disposition: .accepted,
                deliveryStatus: "queued",
                inputId: nil,
                liveInputId: "live-turn-1",
                clientRequestId: nil,
                turn: ConsoleTurnReceipt(
                    isFresh: true,
                    origin: "user",
                    receiptId: "live-turn-1",
                    runId: "run-1",
                    startedAt: nil,
                    state: "starting",
                    transcriptStartedAt: nil,
                    turnId: "turn-1"
                ),
                intent: .auto,
                queued: []
            )
        )
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(
            apiFactory: { _ in api },
            enableRealtime: false,
            pendingInputStore: Self.isolatedPendingInputStore()
        )

        await model.start(sessionId: "session-1", appState: appState)
        let sent = await model.sendResult(
            text: "start the Console turn",
            sessionId: "session-1",
            appState: appState
        )

        #expect(sent == .accepted)
        #expect(model.submittedInputs.first?.phase == .working)
        #expect(model.submittedInputs.first?.deliveryStatus == "queued")
        #expect(model.lastSendOutcome == nil)
    }

    @Test
    func startingConsoleReceiptOutranksQueuedDeliveryStatus() async throws {
        let before = try makeWorkspace(eventId: 10, content: "Before send")
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("lh-starting-receipt-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = PendingInputStore(directory: directory)
        let authGeneration = SharedAuthStore.authGeneration(for: appState.serverURL)
        let clientRequestId = "console-starting-receipt"
        let pending = PendingInputIntent(
            clientRequestId: clientRequestId,
            serverURL: appState.serverURL,
            authGeneration: authGeneration,
            sessionId: "session-1",
            text: "start the Console turn",
            intent: "auto",
            attachments: [],
            createdAt: Date(timeIntervalSince1970: 1_000)
        )
        #expect(store.save(pending))
        let api = FakeSessionWorkspaceClient(workspaces: [before])
        await api.setSessionInputReceiptResponse(
            SessionInputReceiptState(
                clientRequestId: clientRequestId,
                intent: "auto",
                status: "queued",
                disposition: .accepted,
                deliveryStatus: "queued",
                liveInputId: "live-turn-2",
                turn: ConsoleTurnReceipt(
                    isFresh: true,
                    origin: "user",
                    receiptId: "live-turn-2",
                    runId: "run-2",
                    startedAt: nil,
                    state: "starting",
                    transcriptStartedAt: nil,
                    turnId: "turn-2"
                )
            )
        )
        let model = SessionViewModel(
            apiFactory: { _ in api },
            enableRealtime: false,
            pendingInputStore: store
        )

        await model.start(sessionId: "session-1", appState: appState)
        await api.waitForSessionInputReceiptQuery()
        for _ in 0..<20 {
            if model.submittedInputs.first?.phase == .working { break }
            await Task.yield()
        }

        #expect(model.submittedInputs.first?.phase == .working)
        #expect(model.submittedInputs.first?.deliveryStatus == "queued")
    }

    @Test
    func staleConsoleReceiptStaysPendingAndKeepsPolling() async throws {
        let before = try makeWorkspace(eventId: 10, content: "Before send")
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("lh-stale-console-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = PendingInputStore(directory: directory)
        let authGeneration = SharedAuthStore.authGeneration(for: appState.serverURL)
        let clientRequestId = "console-stale-receipt"
        let attachment = PendingInputIntent.Attachment(
            id: UUID(),
            filename: "reference.png",
            data: Data([0x01, 0x02, 0x03]),
            mimeType: "image/png"
        )
        let pending = PendingInputIntent(
            clientRequestId: clientRequestId,
            serverURL: appState.serverURL,
            authGeneration: authGeneration,
            sessionId: "session-1",
            text: "keep this input",
            intent: "auto",
            attachments: [attachment],
            createdAt: Date()
        )
        #expect(store.save(pending))
        let api = FakeSessionWorkspaceClient(workspaces: [before])
        await api.setSessionInputReceiptResponse(
            SessionInputReceiptState(
                clientRequestId: clientRequestId,
                intent: "auto",
                status: "delivered",
                disposition: .accepted,
                deliveryStatus: "delivered",
                liveInputId: "stale-live-input",
                turn: ConsoleTurnReceipt(
                    isFresh: false,
                    origin: "user",
                    receiptId: "stale-live-input",
                    runId: "stale-run",
                    startedAt: nil,
                    state: "active",
                    transcriptStartedAt: nil,
                    turnId: "stale-turn"
                ),
                delivery: "stale"
            )
        )
        let model = SessionViewModel(
            apiFactory: { _ in api },
            enableRealtime: false,
            pendingInputStore: store
        )

        await model.start(sessionId: "session-1", appState: appState)
        await api.waitForSessionInputReceiptQuery()
        for _ in 0..<20 {
            if model.submittedInputs.first?.turnId == "stale-turn" { break }
            await Task.yield()
        }

        // The server says the turn's machine has gone quiet: the row says so
        // (web shows the same) instead of reading "Sending" for good.
        #expect(model.submittedInputs.first?.phase == .stale)
        #expect(model.submittedInputs.first?.lastError == nil)
        // A stale turn is never abandoned: its receipt is read slowly, since
        // a late echo can still settle it.
        #expect(
            SessionViewModel.pendingInputPollDelay(
                submittedInputs: model.submittedInputs,
                now: Date()
            ) == 15_000_000_000
        )
        let retained = store.load(
            serverURL: appState.serverURL,
            sessionId: "session-1",
            authGeneration: authGeneration
        )
        #expect(retained.first?.attachments.first?.data == attachment.data)
        #expect(retained.first?.isDeliveryConfirmed == false)
        #expect(await api.sendRequests() == [])
    }

    @Test
    func staleLinkedConsoleReceiptResolvesOffPageOnReopen() async throws {
        // Reproduces reopening a long-running Console session hours later:
        // the receipt is linked to its durable user event, while the Console
        // turn still reads active with isFresh == false.
        let laterTail = try makeWorkspace(
            eventId: 2010,
            content: "Hours later",
            timestamp: "2026-11-26T04:04:00Z"
        )
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("lh-stale-linked-offpage-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = PendingInputStore(directory: directory)
        let authGeneration = SharedAuthStore.authGeneration(for: appState.serverURL)
        let clientRequestId = "ios-linked-offpage"
        let sentAt = try #require(LonghouseDateParser.parse("2026-11-25T22:40:53Z"))
        let pending = PendingInputIntent(
            clientRequestId: clientRequestId,
            serverURL: appState.serverURL,
            authGeneration: authGeneration,
            sessionId: "session-1",
            text: "table that for later",
            intent: "auto",
            attachments: [],
            createdAt: sentAt
        )
        #expect(store.save(pending))
        let api = FakeSessionWorkspaceClient(workspaces: [laterTail])
        await api.setSessionInputReceiptResponse(
            SessionInputReceiptState(
                clientRequestId: clientRequestId,
                intent: "auto",
                status: "delivered",
                disposition: .accepted,
                deliveryStatus: "delivered",
                liveInputId: "live-input-offpage",
                turn: ConsoleTurnReceipt(
                    isFresh: false,
                    origin: "user",
                    receiptId: "live-input-offpage",
                    runId: "stale-run",
                    startedAt: nil,
                    state: "active",
                    transcriptStartedAt: nil,
                    turnId: "stale-turn"
                ),
                eventId: "antigravity-step-1505-user",
                createdAt: "2026-11-25T22:40:53Z"
            )
        )
        let model = SessionViewModel(
            apiFactory: { _ in api },
            enableRealtime: false,
            pendingInputStore: store
        )

        await model.start(sessionId: "session-1", appState: appState)
        await api.waitForSessionInputReceiptQuery()
        for _ in 0..<20 {
            if model.submittedInputs.isEmpty { break }
            await Task.yield()
        }

        #expect(model.submittedInputs.isEmpty)
        #expect(
            store.load(
                serverURL: appState.serverURL,
                sessionId: "session-1",
                authGeneration: authGeneration
            ).isEmpty
        )
    }

    @Test
    func staleLinkedConsoleReceiptKeepsSentRowUntilEchoLoads() async throws {
        // When the server already linked the durable echo, delivery is
        // confirmed even if the turn reads stale, but the row stays visible as
        // `.sent` (never a pending phase) until the echo actually loads.
        let earlierTail = try makeWorkspace(
            eventId: 10,
            content: "Before send",
            timestamp: "2026-11-25T22:00:00Z"
        )
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("lh-stale-linked-unloaded-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = PendingInputStore(directory: directory)
        let authGeneration = SharedAuthStore.authGeneration(for: appState.serverURL)
        let clientRequestId = "ios-linked-unloaded"
        let sentAt = try #require(LonghouseDateParser.parse("2026-11-25T22:40:53Z"))
        let attachment = PendingInputIntent.Attachment(
            id: UUID(),
            filename: "note.png",
            data: Data([0x01, 0x02]),
            mimeType: "image/png"
        )
        let pending = PendingInputIntent(
            clientRequestId: clientRequestId,
            serverURL: appState.serverURL,
            authGeneration: authGeneration,
            sessionId: "session-1",
            text: "echo not loaded yet",
            intent: "auto",
            attachments: [attachment],
            createdAt: sentAt
        )
        #expect(store.save(pending))
        let api = FakeSessionWorkspaceClient(workspaces: [earlierTail])
        await api.setSessionInputReceiptResponse(
            SessionInputReceiptState(
                clientRequestId: clientRequestId,
                intent: "auto",
                status: "delivered",
                disposition: .accepted,
                deliveryStatus: "delivered",
                liveInputId: "live-input-unloaded",
                turn: ConsoleTurnReceipt(
                    isFresh: false,
                    origin: "user",
                    receiptId: "live-input-unloaded",
                    runId: "stale-run",
                    startedAt: nil,
                    state: "active",
                    transcriptStartedAt: nil,
                    turnId: "stale-turn"
                ),
                eventId: "antigravity-step-1505-user",
                createdAt: "2026-11-25T22:40:53Z"
            )
        )
        let model = SessionViewModel(
            apiFactory: { _ in api },
            enableRealtime: false,
            pendingInputStore: store
        )

        await model.start(sessionId: "session-1", appState: appState)
        await api.waitForSessionInputReceiptQuery()
        for _ in 0..<20 {
            if model.submittedInputs.first?.phase == .sent { break }
            await Task.yield()
        }

        #expect(model.submittedInputs.first?.phase == .sent)
        #expect(model.submittedInputs.first?.lastError == nil)
        #expect(model.submittedInputs.first?.linkedEventId == "antigravity-step-1505-user")
        let retained = store.load(
            serverURL: appState.serverURL,
            sessionId: "session-1",
            authGeneration: authGeneration
        )
        #expect(retained.count == 1)
        #expect(retained.first?.isDeliveryConfirmed == true)
        #expect(retained.first?.attachments.isEmpty == true)
    }

    @Test
    func acceptedUnknownSendRetainsPendingOperation() async throws {
        let before = try makeWorkspace(eventId: 10, content: "Before send")
        let api = FakeSessionWorkspaceClient(
            workspaces: [before],
            sendResponse: SessionInputResponse(
                outcome: .unknown,
                disposition: .accepted,
                inputId: nil,
                clientRequestId: nil,
                intent: .auto,
                queued: []
            )
        )
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("lh-accepted-unknown-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = PendingInputStore(directory: directory)
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: store)

        await model.start(sessionId: "session-1", appState: appState)
        let result = await model.sendResult(text: "retain this", sessionId: "session-1", appState: appState)

        #expect(result == .accepted)
        #expect(model.lastSendOutcome == .unknown)
        #expect(model.submittedInputs.first?.phase == .submitting)
        #expect(model.refreshErrorMessage == nil)
        #expect(store.load(
            serverURL: appState.serverURL,
            sessionId: "session-1",
            authGeneration: SharedAuthStore.authGeneration(for: appState.serverURL)
        ).count == 1)
    }

    @Test
    func helmDeliveringSendRetainsPendingOperation() async throws {
        let before = try makeWorkspace(eventId: 10, content: "Before send")
        let api = FakeSessionWorkspaceClient(
            workspaces: [before],
            sendResponse: SessionInputResponse(
                outcome: .unknown,
                disposition: .accepted,
                deliveryStatus: "delivering",
                inputId: nil,
                clientRequestId: nil,
                intent: .auto,
                queued: []
            )
        )
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("lh-helm-delivering-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = PendingInputStore(directory: directory)
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: store)

        await model.start(sessionId: "session-1", appState: appState)
        let result = await model.sendResult(text: "still delivering", sessionId: "session-1", appState: appState)

        #expect(result == .accepted)
        #expect(model.submittedInputs.first?.phase == .submitting)
        #expect(model.submittedInputs.first?.deliveryStatus == "delivering")
        #expect(store.load(
            serverURL: appState.serverURL,
            sessionId: "session-1",
            authGeneration: SharedAuthStore.authGeneration(for: appState.serverURL)
        ).count == 1)
    }

    @Test
    func followUpInsteadOfSteerRemovesOriginalDecisionBubble() async throws {
        let before = try makeWorkspace(eventId: 10, content: "Before send")
        let queuedResponse = SessionInputResponse(
            outcome: .queued,
            inputId: 9,
            clientRequestId: nil,
            intent: .followUp,
            queued: [
                QueuedInputSummary(
                    id: 9,
                    text: "keep going",
                    intent: .followUp,
                    status: .queued,
                    lastError: nil,
                    createdAt: "2026-05-02T20:00:00Z"
                )
            ]
        )
        let store = Self.isolatedPendingInputStore()
        let api = FakeSessionWorkspaceClient(workspaces: [before])
        await api.setSendSteps([
            .turnEnded("Active turn ended."),
            .response(queuedResponse),
        ])
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: store)

        await model.start(sessionId: "session-1", appState: appState)
        let steered = await model.sendResult(text: "keep going", sessionId: "session-1", appState: appState, intent: "steer")
        #expect(!steered.isSuccessfulHandoff)
        #expect(model.submittedInputs.count == 1)
        #expect(model.submittedInputs.first?.phase == .needsUserDecision)
        let originalRequestId = try #require(model.submittedInputs.first?.clientRequestId)
        #expect(model.turnEndedDraft?.clientRequestId == originalRequestId)

        let queued = await model.followUpInsteadOfSteer(
            clientRequestId: originalRequestId,
            sessionId: "session-1",
            appState: appState
        )

        #expect(queued)
        #expect(await api.sendRequests() == ["keep going:steer", "keep going:follow_up"])
        #expect(model.turnEndedDraft == nil)
        #expect(model.submittedInputs.count == 1)
        #expect(model.submittedInputs.first?.phase == .queued)
        #expect(model.submittedInputs.first?.serverInputId == 9)
        let queuedRequestId = try #require(model.submittedInputs.first?.clientRequestId)
        #expect(queuedRequestId != originalRequestId)
        let storedInputs = store.load(
            serverURL: appState.serverURL,
            sessionId: "session-1",
            authGeneration: SharedAuthStore.authGeneration(for: appState.serverURL)
        )
        #expect(storedInputs.map(\.clientRequestId) == [queuedRequestId])
    }

    @Test
    func respondToPauseRequestPostsStructuredAnswersAndRefreshesTail() async throws {
        let pauseRequestJSON = """
        {
          "id": "pause-1",
          "session_id": "session-1",
          "runtime_key": "codex:session-1",
          "kind": "structured_question",
          "status": "pending",
          "provider": "codex",
          "can_respond": true,
          "title": "Choose storage",
          "summary": "Codex needs a storage decision.",
          "tool_name": "requestUserInput",
          "questions": [
            {
              "id": "storage",
              "header": "Storage",
              "question": "Which storage backend?",
              "multi_select": false,
              "options": [
                {"label": "SQLite", "description": "Keep it local.", "value": "sqlite"},
                {"label": "Postgres", "description": "Use managed DB.", "value": "postgres"}
              ]
            }
          ],
          "occurred_at": "2026-05-02T20:00:00Z",
          "last_seen_at": "2026-05-02T20:00:00Z",
          "resolved_at": null,
          "expires_at": null
        }
        """
        let before = try makeWorkspace(eventId: 10, content: "Before answer", pauseRequestJSON: pauseRequestJSON)
        let after = try makeWorkspace(eventId: 11, content: "After answer")
        let api = FakeSessionWorkspaceClient(workspaces: [before, after])
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())

        await model.start(sessionId: "session-1", appState: appState)
        let request = try #require(model.detail?.activePauseRequest)
        let answered = await model.respondToPauseRequest(
            sessionId: "session-1",
            appState: appState,
            pauseRequest: request,
            decision: "answer",
            answers: ["storage": ["sqlite"]],
            content: nil,
            message: "Storage: sqlite"
        )

        #expect(answered)
        #expect(model.isRespondingToPauseRequest == false)
        #expect(model.pauseResponseErrorMessage == nil)
        #expect(model.items.map(\.id) == ["event:11"])
        let responses = await api.pauseResponses()
        #expect(responses.count == 1)
        #expect(responses.first?.sessionId == "session-1")
        #expect(responses.first?.pauseRequestId == "pause-1")
        #expect(responses.first?.decision == "answer")
        #expect(responses.first?.answers?["storage"] == ["sqlite"])
        #expect(responses.first?.content == nil)
        #expect(responses.first?.message == "Storage: sqlite")
        #expect(await api.workspaceRequestCount() == 2)
    }

    @Test
    func failedPauseResponseRefreshesStalePauseState() async throws {
        let pauseRequestJSON = """
        {
          "id": "pause-stale",
          "session_id": "session-1",
          "runtime_key": "codex:session-1",
          "kind": "structured_question",
          "status": "pending",
          "provider": "codex",
          "can_respond": true,
          "title": "Choose storage",
          "summary": "Codex needs a storage decision.",
          "tool_name": "requestUserInput",
          "questions": [
            {
              "id": "storage",
              "header": "Storage",
              "question": "Which storage backend?",
              "multi_select": false,
              "options": [
                {"label": "SQLite", "description": "Keep it local.", "value": "sqlite"}
              ]
            }
          ],
          "occurred_at": "2026-05-02T20:00:00Z",
          "last_seen_at": "2026-05-02T20:00:00Z",
          "resolved_at": null,
          "expires_at": null
        }
        """
        let before = try makeWorkspace(eventId: 10, content: "Before stale answer", pauseRequestJSON: pauseRequestJSON)
        let after = try makeWorkspace(eventId: 11, content: "Already resolved")
        let api = FakeSessionWorkspaceClient(workspaces: [before, after])
        await api.failFuturePauseResponses(
            LonghouseAPIError.structured(
                status: 409,
                errorCode: "pause_request_not_pending",
                message: "This provider question has already resolved."
            )
        )
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())

        await model.start(sessionId: "session-1", appState: appState)
        let request = try #require(model.detail?.activePauseRequest)
        let answered = await model.respondToPauseRequest(
            sessionId: "session-1",
            appState: appState,
            pauseRequest: request,
            decision: "answer",
            answers: ["storage": ["sqlite"]],
            content: nil,
            message: "Storage: sqlite"
        )

        #expect(!answered)
        #expect(model.pauseResponseErrorMessage == "This provider question has already resolved.")
        #expect(model.pauseResponseError(for: "pause-stale") == "This provider question has already resolved.")
        // The next question must not open under the last one's error.
        #expect(model.pauseResponseError(for: "pause-next") == nil)
        #expect(model.detail?.activePauseRequest == nil)
        #expect(model.items.map(\.id) == ["event:11"])
        #expect(await api.workspaceRequestCount() == 2)
    }

    @Test
    func unreachedSendReadsNotSentAndRetriesSameRequest() async throws {
        let before = try makeWorkspace(eventId: 10, content: "Before send")
        let api = FakeSessionWorkspaceClient(workspaces: [before])
        await api.setSendSteps([
            .requestFailed,
            .response(SessionInputResponse(outcome: .sent, inputId: 11, clientRequestId: nil, intent: .auto, queued: [])),
        ])
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let pendingDirectory = FileManager.default.temporaryDirectory
            .appendingPathComponent("lh-pending-input-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: pendingDirectory) }
        let model = SessionViewModel(
            apiFactory: { _ in api },
            enableRealtime: false,
            pendingInputStore: PendingInputStore(directory: pendingDirectory)
        )

        await model.start(sessionId: "session-1", appState: appState)
        let failed = await model.sendResult(text: "retry me", sessionId: "session-1", appState: appState)
        #expect(!failed.isSuccessfulHandoff)
        // Pending until the exact receipt fetch after the attempt finds none.
        await waitForCondition("receipt fetch finds no record") {
            model.submittedInputs.first?.phase == .notSent
        }
        let row = try #require(model.submittedInputs.first)
        #expect(WebTranscriptView.submittedStatus(row) == "Not sent: couldn't reach Longhouse")
        #expect(model.errorMessage == nil)
        #expect(model.refreshErrorMessage == nil)

        let requestId = row.clientRequestId
        let retried = await model.retryPendingInput(
            clientRequestId: requestId,
            sessionId: "session-1",
            appState: appState
        )
        #expect(retried)
        #expect(await api.sentRequestIds() == [requestId, requestId])
        #expect(model.submittedInputs.count == 1)
        #expect(model.submittedInputs.first?.phase == .sent)
        #expect(model.submittedInputs.first?.serverInputId == 11)
    }

    @Test
    func submittedInputReconcilesBySessionInputId() async throws {
        let before = try makeWorkspace(eventId: 10, content: "Before send")
        let after = try makeWorkspace(
            eventId: 11,
            content: "server projected text",
            timestamp: ISO8601DateFormatter().string(from: Date()),
            inputOriginJSON: """
            {
              "authored_via": "longhouse",
              "session_input_id": 7,
              "client_request_id": null
            }
            """
        )
        let api = FakeSessionWorkspaceClient(
            workspaces: [before, after],
            sendResponse: SessionInputResponse(outcome: .sent, inputId: 7, clientRequestId: nil, intent: .auto, queued: [])
        )
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())

        await model.start(sessionId: "session-1", appState: appState)
        let sent = await model.sendResult(text: "continue", sessionId: "session-1", appState: appState)
        await waitForSubmittedInputsToClear(model)

        #expect(sent.isSuccessfulHandoff)
        #expect(model.submittedInputs.isEmpty)
        #expect(model.items.map(\.id) == ["event:11"])
    }

    @Test
    func submittedInputReconcilesByClientRequestId() async throws {
        let before = try makeWorkspace(eventId: 10, content: "Before send")
        let api = FakeSessionWorkspaceClient(
            workspaces: [before],
            sendResponse: SessionInputResponse(outcome: .sent, inputId: 7, clientRequestId: nil, intent: .auto, queued: []),
            afterSendWorkspace: { clientRequestId in
                try makeWorkspace(
                    eventId: 11,
                    content: "server projected text",
                    timestamp: ISO8601DateFormatter().string(from: Date()),
                    inputOriginJSON: """
                    {
                      "authored_via": "longhouse",
                      "session_input_id": null,
                      "client_request_id": "\(clientRequestId ?? "")"
                    }
                    """
                )
            }
        )
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())

        await model.start(sessionId: "session-1", appState: appState)
        let sent = await model.sendResult(text: "continue", sessionId: "session-1", appState: appState)
        await waitForSubmittedInputsToClear(model)

        #expect(sent.isSuccessfulHandoff)
        #expect(model.submittedInputs.isEmpty)
        #expect(model.items.map(\.id) == ["event:11"])
    }

    @Test
    func submittedInputStaysWhenTheEchoCarriesNoIdentity() async throws {
        // Same text, no origin, no receipt: the phone never guesses that this
        // row is its send. The bubble stays until identity arrives.
        let before = try makeWorkspace(eventId: 10, content: "Before send")
        let api = FakeSessionWorkspaceClient(
            workspaces: [before],
            sendResponse: SessionInputResponse(
                outcome: .sent,
                inputId: nil,
                clientRequestId: nil,
                turn: ConsoleTurnReceipt(
                    isFresh: true,
                    origin: "user",
                    receiptId: nil,
                    runId: "run-1",
                    startedAt: nil,
                    state: "active",
                    transcriptStartedAt: nil,
                    turnId: "turn-1"
                ),
                intent: .auto,
                queued: []
            ),
            afterSendWorkspace: { _ in
                try makeWorkspace(
                    eventId: 11,
                    content: "continue",
                    timestamp: ISO8601DateFormatter().string(from: Date()),
                    inputOriginJSON: nil
                )
            }
        )
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())

        await model.start(sessionId: "session-1", appState: appState)
        let sent = await model.sendResult(text: "continue", sessionId: "session-1", appState: appState)
        await waitForWorkspaceRequestCount(api, atLeast: 2)
        await waitForCondition("post-send tail refresh applies the transcript") {
            model.items.map(\.id) == ["event:11"]
        }

        #expect(sent.isSuccessfulHandoff)
        #expect(model.submittedInputs.count == 1)
        #expect(model.items.map(\.id) == ["event:11"])
    }

    @Test
    func completedConsoleSendRemainsVisibleUntilEcho() async throws {
        let before = try makeWorkspace(eventId: 10, content: "Before send")
        let api = FakeSessionWorkspaceClient(
            workspaces: [before],
            sendResponse: SessionInputResponse(
                outcome: .sent,
                inputId: nil,
                clientRequestId: nil,
                turn: ConsoleTurnReceipt(
                    isFresh: true,
                    origin: "user",
                    receiptId: nil,
                    runId: "run-1",
                    startedAt: nil,
                    state: "completed",
                    transcriptStartedAt: nil,
                    turnId: "turn-1"
                ),
                intent: .auto,
                queued: []
            ),
            afterSendWorkspace: { _ in
                try makeWorkspace(
                    eventId: 11,
                    content: "continue",
                    timestamp: ISO8601DateFormatter().string(from: Date()),
                    inputOriginJSON: nil
                )
            }
        )
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("lh-sent-summary-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = PendingInputStore(directory: directory)
        let attachment = ComposerAttachment(
            id: UUID(),
            filename: "reference.png",
            data: Data([0x01, 0x02, 0x03]),
            mimeType: "image/png",
            thumbnail: nil
        )
        let model = SessionViewModel(
            apiFactory: { _ in api },
            enableRealtime: false,
            pendingInputStore: store
        )

        await model.start(sessionId: "session-1", appState: appState)
        let sent = await model.sendResult(
            text: "continue",
            sessionId: "session-1",
            appState: appState,
            attachments: [attachment]
        )
        await waitForWorkspaceRequestCount(api, atLeast: 2)
        try await Task.sleep(nanoseconds: 2_100_000_000)

        #expect(sent.isSuccessfulHandoff)
        #expect(model.submittedInputs.first?.phase == .sent)
        #expect(
            SessionViewModel.pendingInputPollDelay(
                submittedInputs: model.submittedInputs,
                now: Date()
            ) == nil
        )
        #expect(model.submittedInputs.first?.attachmentSummaries == [
            SubmittedInputAttachmentSummary(filename: "reference.png", mimeType: "image/png", byteSize: 3),
        ])
        let persisted = store.load(
            serverURL: appState.serverURL,
            sessionId: "session-1",
            authGeneration: SharedAuthStore.authGeneration(for: appState.serverURL)
        )
        #expect(persisted.first?.isDeliveryConfirmed == true)
        #expect(persisted.first?.attachments.isEmpty == true)
        #expect(persisted.first?.displayAttachmentSummaries == [
            PendingInputIntent.AttachmentSummary(filename: "reference.png", mimeType: "image/png", byteSize: 3),
        ])
        #expect(await model.retryPendingInput(
            clientRequestId: try #require(model.submittedInputs.first?.clientRequestId),
            sessionId: "session-1",
            appState: appState
        ) == false)

        let reopened = SessionViewModel(
            apiFactory: { _ in api },
            enableRealtime: false,
            pendingInputStore: store
        )
        await reopened.start(sessionId: "session-1", appState: appState)
        #expect(reopened.submittedInputs.first?.phase == .sent)
        #expect(reopened.submittedInputs.first?.attachmentSummaries == model.submittedInputs.first?.attachmentSummaries)
        #expect(await api.sendRequests() == ["continue:auto"])
    }

    @Test
    func shortViewportFillLoadsOnePageAndStopsWhenAPageAddsNothing() async throws {
        // WebKit reports the document shorter than its viewport; the owner
        // asks for history. One page per ask; a page that adds nothing stalls
        // the fill at that loaded count instead of re-asking every render.
        let tail = try makeWorkspace(eventId: 51, content: "Recent tail", total: 100, pageOffset: 50)
        let older = try makeWorkspace(eventId: 1, content: "Older page", total: 100, pageOffset: 0)
        let sameOlder = try makeWorkspace(eventId: 1, content: "Older page", total: 100, pageOffset: 0)
        let api = FakeSessionWorkspaceClient(workspaces: [tail, older, sameOlder, sameOlder])
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())

        await model.start(sessionId: "session-1", appState: appState)
        #expect(model.isTranscriptFrameReady == false)
        await model.fillHistoryForShortViewport(sessionId: "session-1", appState: appState)
        #expect(model.items.map(\.id) == ["event:51"])

        recordCurrentTranscriptFrame(model)
        #expect(model.isTranscriptFrameReady == true)
        await waitForTailRequestCount(api, atLeast: 2)
        #expect(model.items.map(\.id) == ["event:1", "event:51"])
        let afterFirstFill = await api.tailRequestCount()

        // The next page is a duplicate: nothing added, so the fill stalls.
        await model.fillHistoryForShortViewport(sessionId: "session-1", appState: appState)
        #expect(await api.tailRequestCount() == afterFirstFill + 1)
        await model.fillHistoryForShortViewport(sessionId: "session-1", appState: appState)
        #expect(await api.tailRequestCount() == afterFirstFill + 1)
        #expect(model.items.map(\.id) == ["event:1", "event:51"])
    }

    @Test
    func failedTranscriptFrameStopsRestoringAndSurfacesRetryableError() async throws {
        let workspace = try makeWorkspace(eventId: 1, content: "Visible content")
        let api = FakeSessionWorkspaceClient(workspaces: [workspace])
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())

        await model.start(sessionId: "session-1", appState: appState)
        recordCurrentTranscriptFrameFailure(model)

        #expect(model.isTranscriptFrameReady == false)
        #expect(model.transcriptRendererErrorMessage == "Transcript rendering was interrupted.")
    }

    @Test
    func olderCurrentRouteFrameReleasesRestoringWithoutAcknowledgingNewerPayload() async throws {
        let workspace = try makeWorkspace(eventId: 1, content: "Visible content")
        let api = FakeSessionWorkspaceClient(workspaces: [workspace])
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())

        await model.start(sessionId: "session-1", appState: appState)
        let staleRevision = model.transcriptRevision
        let staleWatermark = model.transcriptReadThrough
        model.items.append(projectionItem(makeEvent(id: 2, role: "user", content: "Newer row")))

        model.recordTranscriptFrameRendered(
            WebTranscriptRenderReceipt(
                contentRevision: staleRevision,
                transcriptReadThrough: staleWatermark,
                retryRevision: model.transcriptRenderRetryRevision,
                payloadFingerprint: "stale-frame",
                latestItemId: "event:1"
            )
        )

        #expect(model.isTranscriptFrameReady == true)
        #expect(model.renderedTranscriptReadThrough == nil)
    }

    @Test
    func rendererRetryClearsErrorAndBumpsRenderRevision() async throws {
        let workspace = try makeWorkspace(eventId: 1, content: "Visible content")
        let api = FakeSessionWorkspaceClient(workspaces: [workspace])
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())

        await model.start(sessionId: "session-1", appState: appState)
        recordCurrentTranscriptFrameFailure(model)
        let previousRevision = model.transcriptRenderRetryRevision

        model.prepareTranscriptRetry()

        #expect(model.isTranscriptFrameReady == false)
        #expect(model.transcriptRendererErrorMessage == nil)
        #expect(model.transcriptRenderRetryRevision == previousRevision + 1)
    }

    @Test
    func submittedInputClearsWhenTheServerReceiptLinksAnEchoBehindTheWindow() async throws {
        // A long turn projects more items than the phone's tail window holds,
        // so the durable echo of the send is behind the window by the time the
        // phone looks. The server linked the receipt to that event at ingest
        // and served the event's time, older than the window's first row, so
        // the receipt alone resolves the optimistic bubble.
        let before = try makeWorkspace(eventId: 10, content: "Before send")
        let sentAt = Date()
        let iso = ISO8601DateFormatter()
        let sentAtText = iso.string(from: sentAt)
        let eventAtText = iso.string(from: sentAt.addingTimeInterval(1))
        let api = FakeSessionWorkspaceClient(
            workspaces: [before],
            sendResponse: SessionInputResponse(outcome: .sent, inputId: nil, clientRequestId: nil, intent: .auto, queued: []),
            afterSendWorkspace: { clientRequestId in
                try makeAssistantWindow(
                    startingEventId: 100,
                    count: 50,
                    firstTimestamp: sentAt.addingTimeInterval(20),
                    total: 80,
                    inputReceiptsJSON: """
                    [{"client_request_id": "\(clientRequestId ?? "")", "text": "continue", "intent": "auto", "status": "delivered", "delivery_status": "delivered", "created_at": "\(sentAtText)", "durable_event_id": "user-11", "event_at": "\(eventAtText)", "attachments": [], "turn": null}]
                    """
                )
            }
        )
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())

        await model.start(sessionId: "session-1", appState: appState)
        let sent = await model.sendResult(text: "continue", sessionId: "session-1", appState: appState)
        await waitForSubmittedInputsToClear(model)

        #expect(sent.isSuccessfulHandoff)
        #expect(model.submittedInputs.isEmpty)
    }


    @Test
    func recapFromTheProviderReachesTheDetail() async throws {
        // The provider's away recap is served on the session; the phone shows
        // it above the transcript so a returning user catches up without reading.
        let workspace = try makeWorkspace(
            eventId: 10,
            content: "Rebuilt the DRIVE page.",
            recapJSON: """
            {"text": "Rebuilt the DRIVE page as a console instrument. Next: check it in the truck.", "at": "2026-09-02T23:10:05.294000+00:00"}
            """
        )
        let api = FakeSessionWorkspaceClient(workspaces: [workspace])
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())

        await model.start(sessionId: "session-1", appState: appState)

        #expect(model.detail?.recap?.text == "Rebuilt the DRIVE page as a console instrument. Next: check it in the truck.")
        #expect(model.detail?.recap?.at == "2026-09-02T23:10:05.294000+00:00")
        #expect(try makeWorkspace(eventId: 11, content: "no recap").session.recap == nil)
    }

    @Test
    func submittedInputStaysWhileTheReceiptIsUnlinked() async throws {
        // The server knows about the send but has not seen its echo yet: the
        // receipt carries no event id, so the bubble stays.
        let before = try makeWorkspace(eventId: 10, content: "Before send")
        let sentAt = Date()
        let api = FakeSessionWorkspaceClient(
            workspaces: [before],
            sendResponse: SessionInputResponse(outcome: .sent, inputId: nil, clientRequestId: nil, intent: .auto, queued: []),
            afterSendWorkspace: { clientRequestId in
                try makeAssistantWindow(
                    startingEventId: 100,
                    count: 20,
                    firstTimestamp: sentAt.addingTimeInterval(20),
                    total: 20,
                    inputReceiptsJSON: """
                    [{"client_request_id": "\(clientRequestId ?? "")", "text": "continue", "intent": "auto", "status": "delivered", "delivery_status": "delivered", "created_at": null, "durable_event_id": null, "attachments": [], "turn": null}]
                    """
                )
            }
        )
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())

        await model.start(sessionId: "session-1", appState: appState)
        let sent = await model.sendResult(text: "continue", sessionId: "session-1", appState: appState)
        await waitForWorkspaceRequestCount(api, atLeast: 2)

        #expect(sent.isSuccessfulHandoff)
        #expect(model.submittedInputs.count == 1)
    }

    /// A tail window holding only assistant events, one second apart from
    /// `firstTimestamp`, with no user echo anywhere inside it.
    nonisolated private func makeAssistantWindow(
        startingEventId: Int,
        count: Int,
        firstTimestamp: Date,
        total: Int,
        inputReceiptsJSON: String? = nil
    ) throws -> SessionWorkspaceResponse {
        let formatter = ISO8601DateFormatter()
        let inputReceiptsField = inputReceiptsJSON.map { "\n            \"input_receipts\": \($0)," } ?? ""
        let items = try (0..<count).map { offset -> String in
            let timestamp = try jsonString(formatter.string(from: firstTimestamp.addingTimeInterval(Double(offset))))
            return """
                  {
                    "kind": "event",
                    "session_id": "session-1",
                    "timestamp": \(timestamp),
                    "event": {
                      "id": \(startingEventId + offset),
                      "role": "assistant",
                      "content_text": "step \(offset)",
                      "timestamp": \(timestamp),
                      "in_active_context": true,
                      "is_head_branch": true
                    }
                  }
            """
        }
        let stateFactsJSON = try jsonValueString(makeSessionStateFacts(activity: "executing", pendingInteractionKind: nil))
        let json = """
        {
          "session": {
            "id": "session-1",
            "provider": "codex",
            "project": "zerg",
            "summary_title": "Workspace Session",
            "user_state": "active",\(inputReceiptsField)
            "capabilities": {
              "live_control_available": true,
              "host_reattach_available": true,
              "reply_to_live_session_available": true
            },
            "state_facts": \(stateFactsJSON),
            "runtime_display": {
              "truth_tier": "managed-local",
              "signal_tier": "phase_signal",
              "state": "executing",
              "tone": "running",
              "headline": "Working",
              "detail": null,
              "phase_label": "Working",
              "compact_tool_label": null,
              "is_live": true,
              "is_executing": true,
              "needs_attention": false,
              "is_idle": false,
              "is_stalled": false,
              "is_managed_local_truth": true,
              "has_signal": true,
              "control_path": "managed",
              "activity_recency": "live",
              "lifecycle": "open",
              "host_state": "online",
              "terminal_reason": null
            }
          },
          "thread": {
            "root_session_id": "session-1",
            "head_session_id": "session-1",
            "sessions": []
          },
          "projection": {
            "root_session_id": "session-1",
            "focus_session_id": "session-1",
            "head_session_id": "session-1",
            "path_session_ids": ["session-1"],
            "items": [
        \(items.joined(separator: ",\n"))
            ],
            "total": \(total),
            "page_offset": 0,
            "branch_mode": "head",
            "abandoned_events": 0
          }
        }
        """.data(using: .utf8)!
        return try JSONDecoder.snakeCase.decodeSessionFixture(SessionWorkspaceResponse.self, from: json)
    }

    @Test
    func repeatedPromptWithoutIdentityStaysPendingAcrossReload() async throws {
        // The same words were sent before and again now. Neither the row that
        // was visible before the send nor the newer one carries identity, so a
        // reload still does not claim either of them.
        let now = Date()
        let before = try makeWorkspace(
            eventId: 10,
            content: "continue",
            timestamp: ISO8601DateFormatter().string(from: now)
        )
        let after = try makeWorkspace(
            eventId: 11,
            content: "continue",
            timestamp: ISO8601DateFormatter().string(from: now.addingTimeInterval(2))
        )
        let api = FakeSessionWorkspaceClient(workspaces: [before, before, after])
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())

        await model.start(sessionId: "session-1", appState: appState)
        let sent = await model.sendResult(text: "continue", sessionId: "session-1", appState: appState)
        await waitForWorkspaceRequestCount(api, atLeast: 2)
        // Reload joins an in-flight refresh; wait for the send's refresh to finish.
        await waitForCondition("post-send tail refresh completion") {
            !model.hasTailRefreshInFlightForTesting
        }

        #expect(sent.isSuccessfulHandoff)
        #expect(model.submittedInputs.count == 1)

        await model.reload(sessionId: "session-1", appState: appState)
        #expect(model.submittedInputs.count == 1)
        #expect(model.items.map(\.id).contains("event:11"))
    }

    @Test
    func unconfirmedSubmittedInputReconcilesByClientRequestIdAfterTailRefresh() async throws {
        let before = try makeWorkspace(eventId: 10, content: "Before send")
        let api = FakeSessionWorkspaceClient(
            workspaces: [before],
            afterSendWorkspace: { clientRequestId in
                try makeWorkspace(
                    eventId: 11,
                    content: "server projected text",
                    timestamp: ISO8601DateFormatter().string(from: Date()),
                    inputOriginJSON: """
                    {
                      "authored_via": "longhouse",
                      "session_input_id": null,
                      "client_request_id": "\(clientRequestId ?? "")"
                    }
                    """
                )
            }
        )
        await api.setSendSteps([.requestFailed])
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())

        await model.start(sessionId: "session-1", appState: appState)
        let sent = await model.sendResult(text: "continue", sessionId: "session-1", appState: appState)
        await waitForSubmittedInputsToClear(model)

        #expect(!sent.isSuccessfulHandoff)
        #expect(model.submittedInputs.isEmpty)
        #expect(model.items.map(\.id) == ["event:11"])
        #expect(model.errorMessage == nil)
    }

    @Test
    func submittedInputDoesNotReconcileByMatchingStaleTextWithoutIdentity() async throws {
        let before = try makeWorkspace(eventId: 10, content: "Before send")
        let after = try makeWorkspace(
            eventId: 11,
            content: "continue",
            timestamp: ISO8601DateFormatter().string(from: Date().addingTimeInterval(-700))
        )
        let api = FakeSessionWorkspaceClient(workspaces: [before, after])
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())

        await model.start(sessionId: "session-1", appState: appState)
        let sent = await model.sendResult(text: "continue", sessionId: "session-1", appState: appState)
        await waitForWorkspaceRequestCount(api, atLeast: 2)
        await waitForCondition("post-send tail refresh applies the transcript") {
            model.items.map(\.id) == ["event:11"]
        }

        #expect(sent.isSuccessfulHandoff)
        #expect(model.submittedInputs.count == 1)
        #expect(model.items.map(\.id) == ["event:11"])
    }

    @Test
    func unconfirmedSubmittedInputDoesNotReconcileByMatchingTextWithoutIdentity() async throws {
        let before = try makeWorkspace(eventId: 10, content: "Before send")
        let api = FakeSessionWorkspaceClient(
            workspaces: [before],
            afterSendWorkspace: { _ in
                try makeWorkspace(
                    eventId: 11,
                    content: "continue",
                    timestamp: ISO8601DateFormatter().string(from: Date())
                )
            }
        )
        await api.setSendSteps([.requestFailed])
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let pendingDirectory = FileManager.default.temporaryDirectory
            .appendingPathComponent("lh-pending-input-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: pendingDirectory) }
        let model = SessionViewModel(
            apiFactory: { _ in api },
            enableRealtime: false,
            pendingInputStore: PendingInputStore(directory: pendingDirectory)
        )

        await model.start(sessionId: "session-1", appState: appState)
        let sent = await model.sendResult(text: "continue", sessionId: "session-1", appState: appState)
        await waitForWorkspaceRequestCount(api, atLeast: 2)
        await waitForCondition("post-send tail refresh applies transcript") {
            model.items.map(\.id) == ["event:11"]
        }

        #expect(!sent.isSuccessfulHandoff)
        #expect(model.submittedInputs.count == 1)
        #expect(model.submittedInputs.first?.phase == .notSent)
        #expect(model.items.map(\.id) == ["event:11"])
    }

    @Test
    func submittedInputDoesNotReconcileAgainstOffHeadIdentity() async throws {
        let before = try makeWorkspace(eventId: 10, content: "Before send")
        let after = try makeWorkspace(
            eventId: 11,
            content: "server projected text",
            timestamp: ISO8601DateFormatter().string(from: Date()),
            isHeadBranch: false,
            inputOriginJSON: """
            {
              "authored_via": "longhouse",
              "session_input_id": 7,
              "client_request_id": "ios-off-head-1"
            }
            """
        )
        let api = FakeSessionWorkspaceClient(
            workspaces: [before, after],
            sendResponse: SessionInputResponse(outcome: .sent, inputId: 7, clientRequestId: nil, intent: .auto, queued: [])
        )
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())

        await model.start(sessionId: "session-1", appState: appState)
        let sent = await model.sendResult(text: "continue", sessionId: "session-1", appState: appState)
        await waitForWorkspaceRequestCount(api, atLeast: 2)
        await waitForCondition("post-send tail refresh applies the transcript") {
            model.items.map(\.id) == ["event:11"]
        }

        #expect(sent.isSuccessfulHandoff)
        #expect(model.submittedInputs.count == 1)
        #expect(model.items.map(\.id) == ["event:11"])
    }

    @Test
    func overlappingTailRefreshesShareOneRequest() async throws {
        let workspace = try makeWorkspace(eventId: 10, content: "Current tail")
        let api = FakeSessionWorkspaceClient(workspaces: [workspace])
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())

        await model.start(sessionId: "session-1", appState: appState)
        let baseline = await api.tailRequestCount()
        await api.pauseNextTailResponse(offset: 0)

        let first = Task { await model.reload(sessionId: "session-1", appState: appState) }
        await waitForWorkspaceRequestCount(api, atLeast: baseline + 1)
        let second = Task { await model.reload(sessionId: "session-1", appState: appState) }
        try? await Task.sleep(nanoseconds: 50_000_000)

        #expect(await api.tailRequestCount() == baseline + 1)
        await api.resumePausedTailResponses()
        await first.value
        await second.value
        #expect(await api.tailRequestCount() == baseline + 1)
    }

    @Test
    func aRenderNoLiveWakeCausedIsNotTimedButAFailedRenderIsStillReported() async throws {
        // Opening a session renders rows written long before: timing that
        // render against the newest row's timestamp is how iOS end-to-end
        // latency read 15 s. A failed render still carries its diagnostics.
        let workspace = try makeWorkspace(eventId: 10, content: "Rendered in WebKit")
        let api = FakeSessionWorkspaceClient(workspaces: [workspace])
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())
        func diagnostics(_ stage: String, sequence: Int) -> RenderBeaconReporter.WebKitDiagnostics {
            RenderBeaconReporter.WebKitDiagnostics(
                stage: stage,
                payload_byte_size: 2048,
                row_count: 1,
                latest_item_id: "event:10",
                render_sequence: sequence,
                js_failure_count: stage == "failed" ? 1 : 0,
                should_stick_to_bottom: true,
                web_view_loaded: true,
                error_description: stage == "failed" ? "boom" : nil
            )
        }

        await model.start(sessionId: "session-1", appState: appState)
        await model.recordTranscriptDiagnostics(diagnostics("rendered", sequence: 1), sessionId: "session-1", appState: appState)
        #expect(await api.renderBeacons().isEmpty)

        let failed = diagnostics("failed", sequence: 2)
        await model.recordTranscriptDiagnostics(failed, sessionId: "session-1", appState: appState)
        let beacons = await api.renderBeacons()
        #expect(beacons.count == 1)
        #expect(beacons.first?.event_id == "10")
        #expect(beacons.first?.webkit == failed)
        // Untimed: it names no live frame, so the server records it as a failure only.
        #expect(beacons.first?.server_fanout_at_ms == nil)
    }

    @Test
    func stateRenderBeaconCarriesCatalogCommitCoordinates() async {
        let payload = await RenderBeaconReporter.shared.payload(
            sessionId: "state-proof-\(UUID().uuidString)",
            latestEventId: "state:42",
            emittedAt: Date(timeIntervalSince1970: 1_779_220_000.15),
            managed: false,
            serverFanoutAtMs: 1_779_220_000_150,
            clientReceivedAtMs: 1_779_220_000_180,
            pubsubSeq: 8,
            renderKind: "state",
            stateCommitSeq: 42,
            statePhase: "thinking",
            stateObservedAtMs: 1_779_220_000_120
        )

        #expect(payload?.render_kind == "state")
        #expect(payload?.event_id == "state:42")
        #expect(payload?.state_commit_seq == 42)
        #expect(payload?.state_phase == "thinking")
        #expect(payload?.state_observed_at_ms == 1_779_220_000_120)
        #expect(payload?.server_fanout_at_ms == 1_779_220_000_150)
        #expect(payload?.pubsub_seq == 8)
    }

    @Test
    func transcriptDiagnosticsIgnoresNonRenderStagesForBeacons() async throws {
        let workspace = try makeWorkspace(eventId: 10, content: "Rendered in WebKit")
        let api = FakeSessionWorkspaceClient(workspaces: [workspace])
        let appState = AppState()
        appState.serverURL = "https://example.longhouse.ai"
        let model = SessionViewModel(apiFactory: { _ in api }, enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())

        await model.start(sessionId: "session-1", appState: appState)
        await model.recordTranscriptDiagnostics(
            RenderBeaconReporter.WebKitDiagnostics(
                stage: "queued",
                payload_byte_size: 2048,
                row_count: 1,
                latest_item_id: "event:10",
                render_sequence: 1,
                js_failure_count: 0,
                should_stick_to_bottom: true,
                web_view_loaded: false,
                error_description: nil
            ),
            sessionId: "session-1",
            appState: appState
        )
        await model.recordTranscriptDiagnostics(
            RenderBeaconReporter.WebKitDiagnostics(
                stage: "duplicate",
                payload_byte_size: 2048,
                row_count: 1,
                latest_item_id: "event:10",
                render_sequence: 1,
                js_failure_count: 0,
                should_stick_to_bottom: true,
                web_view_loaded: true,
                error_description: nil
            ),
            sessionId: "session-1",
            appState: appState
        )

        let beacons = await api.renderBeacons()
        #expect(beacons.isEmpty)
    }

    nonisolated private func makeWorkspace(
        eventId: Int,
        content: String,
        summaryTitle: String = "Workspace Session",
        timestamp: String = "2026-05-02T20:00:00Z",
        isHeadBranch: Bool = true,
        inputOriginJSON: String? = nil,
        transcriptPreviewJSON: String? = nil,
        pauseRequestJSON: String? = nil,
        total: Int = 1,
        pageOffset: Int = 0,
        inputReceiptsJSON: String? = nil,
        lastResultAt: String? = nil,
        lastResultOutcome: String? = nil,
        transcriptConvergence: String = "current",
        commitSeq: Int? = nil,
        recapJSON: String? = nil
    ) throws -> SessionWorkspaceResponse {
        let encodedSummaryTitle = try jsonString(summaryTitle)
        let encodedContent = try jsonString(content)
        let inputReceiptsField = inputReceiptsJSON.map { "\n            \"input_receipts\": \($0)," } ?? ""
        let recapField = recapJSON.map { "\n            \"recap\": \($0)," } ?? ""
        let encodedTimestamp = try jsonString(timestamp)
        let inputOriginField = inputOriginJSON.map { ",\n                  \"input_origin\": \($0)" } ?? ""
        let transcriptPreviewField = transcriptPreviewJSON.map { ",\n            \"transcript_preview\": \($0)" } ?? ""
        let pauseRequestField = pauseRequestJSON.map { ",\n            \"pause_request\": \($0)" } ?? ""
        let stateFactsJSON = try jsonValueString(
            makeSessionStateFacts(
                activity: pauseRequestJSON == nil ? "quiescent" : "blocked",
                pendingInteractionKind: pauseRequestJSON == nil ? nil : "structured_question",
                lastResultAt: lastResultAt,
                lastResultOutcome: lastResultOutcome,
                transcriptConvergence: transcriptConvergence,
                commitSeq: commitSeq
            )
        )
        let json = """
        {
          "session": {
            "id": "session-1",
            "provider": "codex",
            "summary_title": \(encodedSummaryTitle),
            "title": \(encodedSummaryTitle),
            "user_state": "active",\(inputReceiptsField)\(recapField)
            "capabilities": {
              "live_control_available": true,
              "host_reattach_available": true,
              "reply_to_live_session_available": true
            },
            "state_facts": \(stateFactsJSON),
            "runtime_display": {
            "truth_tier": "fresh",
            "signal_tier": "none",
            "state": null,
            "tone": "inactive",
            "headline": "Inactive",
            "detail": null,
            "phase_label": "Inactive",
            "compact_tool_label": null,
            "is_live": false,
            "is_executing": false,
            "needs_attention": false,
            "is_idle": true,
            "is_stalled": false,
            "is_managed_local_truth": false,
            "has_signal": false,
            "control_path": "unmanaged",
            "activity_recency": "none",
            "lifecycle": "open",
            "host_state": "unknown",
            "terminal_reason": null\(pauseRequestField)
          }\(transcriptPreviewField)
          },
          "thread": {
            "root_session_id": "session-1",
            "head_session_id": "session-1",
            "sessions": []
          },
          "projection": {
            "root_session_id": "session-1",
            "focus_session_id": "session-1",
            "head_session_id": "session-1",
            "path_session_ids": ["session-1"],
            "items": [
              {
                "kind": "event",
                "session_id": "session-1",
                "timestamp": "2026-05-02T20:00:00Z",
                "event": {
                  "id": \(eventId),
                  "role": "user",
                  "content_text": \(encodedContent),
                  "timestamp": \(encodedTimestamp),
                  "in_active_context": true,
                  "is_head_branch": \(isHeadBranch)\(inputOriginField)
                }
              }
            ],
            "total": \(total),
            "page_offset": \(pageOffset),
            "branch_mode": "head",
            "abandoned_events": 0
          }
        }
        """.data(using: .utf8)!
        return try JSONDecoder.snakeCase.decodeSessionFixture(SessionWorkspaceResponse.self, from: json)
    }

    nonisolated private func jsonString(_ value: String) throws -> String {
        let data = try JSONEncoder().encode(value)
        return String(data: data, encoding: .utf8)!
    }

    nonisolated private func jsonValueString<T: Encodable>(_ value: T) throws -> String {
        let encoder = JSONEncoder()
        encoder.keyEncodingStrategy = .convertToSnakeCase
        let data = try encoder.encode(value)
        return String(data: data, encoding: .utf8)!
    }

    private func waitForSubmittedInputsToClear(_ model: SessionViewModel) async {
        for _ in 0..<50 {
            if model.submittedInputs.isEmpty { return }
            try? await Task.sleep(nanoseconds: 20_000_000)
        }
    }

    /// Poll until `probe` reaches `count`, and fail loudly if it never does.
    ///
    /// These helpers order the rest of the test around the fake client, so a
    /// silent timeout does not just lose coverage — it hands the following
    /// lines a different interleaving. `memoryWarningDropsSpeculativePrefetch…`
    /// failed exactly that way on a loaded CI machine: the paused prefetch had
    /// not consumed its queued workspace yet, so the *next* request took the
    /// prefetch's payload and the transcript asserted against the wrong page.
    /// Timing out must be a test failure, not a quiet change of plan.
    private func waitForCount(
        _ label: String,
        atLeast count: Int,
        sourceLocation: SourceLocation = #_sourceLocation,
        probe: () async -> Int
    ) async {
        // 5s, not 1s: these run on a shared CI machine alongside a simulator
        // boot and four other agents' work.
        for _ in 0..<250 {
            if await probe() >= count { return }
            try? await Task.sleep(nanoseconds: 20_000_000)
        }
        let observed = await probe()
        Issue.record(
            "Timed out waiting for \(label) to reach \(count); observed \(observed)",
            sourceLocation: sourceLocation
        )
    }

    private func waitForWorkspaceRequestCount(
        _ api: FakeSessionWorkspaceClient,
        atLeast count: Int,
        sourceLocation: SourceLocation = #_sourceLocation
    ) async {
        await waitForCount("workspace request count", atLeast: count, sourceLocation: sourceLocation) {
            await api.workspaceRequestCount()
        }
    }

    private func waitForDetailRequestCount(
        _ api: FakeSessionWorkspaceClient,
        atLeast count: Int,
        sourceLocation: SourceLocation = #_sourceLocation
    ) async {
        await waitForCount("detail request count", atLeast: count, sourceLocation: sourceLocation) {
            await api.detailRequestCount()
        }
    }

    private func waitForDetailResponseCount(
        _ api: FakeSessionWorkspaceClient,
        atLeast count: Int,
        sourceLocation: SourceLocation = #_sourceLocation
    ) async {
        await waitForCount("detail response count", atLeast: count, sourceLocation: sourceLocation) {
            await api.detailResponseCount()
        }
    }

    private func waitForCondition(
        _ label: String,
        sourceLocation: SourceLocation = #_sourceLocation,
        condition: () -> Bool
    ) async {
        for _ in 0..<250 {
            if condition() { return }
            try? await Task.sleep(nanoseconds: 20_000_000)
        }
        Issue.record("Timed out waiting for \(label)", sourceLocation: sourceLocation)
    }

    private func waitForTailRequestCount(
        _ api: FakeSessionWorkspaceClient,
        atLeast count: Int,
        sourceLocation: SourceLocation = #_sourceLocation
    ) async {
        await waitForCount("tail request count", atLeast: count, sourceLocation: sourceLocation) {
            await api.tailRequestCount()
        }
    }

    private func waitForTailResponseCount(
        _ api: FakeSessionWorkspaceClient,
        atLeast count: Int,
        sourceLocation: SourceLocation = #_sourceLocation
    ) async {
        await waitForCount("tail response count", atLeast: count, sourceLocation: sourceLocation) {
            await api.tailResponseCount()
        }
    }

    private static func neverConnectingStreamSource() -> SessionWorkspaceStreamSource {
        SessionWorkspaceStreamSource(
            start: { AsyncStream { _ in } },
            stop: {},
            clockSkewMs: { 0 }
        )
    }

    /// `WebTranscriptView` skips re-encoding the transcript whenever this
    /// counter is unchanged, so a mutation shape that fails to bump it freezes
    /// the transcript silently. Cover every shape the view model actually uses,
    /// in-place element writes included.
    @Test
    func transcriptRevisionAdvancesForEveryPayloadInputMutation() {
        let model = SessionViewModel(enableRealtime: false, pendingInputStore: Self.isolatedPendingInputStore())
        var revision = model.transcriptRevision

        func expectAdvance(_ label: Comment, _ mutate: () -> Void) {
            mutate()
            #expect(model.transcriptRevision > revision, label)
            revision = model.transcriptRevision
        }

        expectAdvance("assigning items") {
            model.items = [projectionItem(makeEvent(id: 1, role: "user", content: "hello"))]
        }
        expectAdvance("appending a submitted input") {
            model.submittedInputs.append(
                SubmittedInput(
                    id: "local-1",
                    clientRequestId: "ios-request-1",
                    text: "hello",
                    intent: "auto",
                    phase: .submitting,
                    serverInputId: nil,
                    lastError: nil,
                    createdAt: Date()
                )
            )
        }
        expectAdvance("writing through a submitted input element") {
            model.submittedInputs[0].phase = .sent
        }
        expectAdvance("removing submitted inputs") {
            model.submittedInputs.removeAll()
        }
        expectAdvance("setting the blocking error") {
            model.errorMessage = "Couldn't load session."
        }
        expectAdvance("assigning subagents") {
            model.subagents = []
        }
    }

    private func projectionItem(_ event: SessionEvent) -> SessionProjectionItem {
        SessionProjectionItem(
            kind: "event",
            sessionId: "session-1",
            timestamp: event.timestamp,
            event: event,
            continuedFromSessionId: nil,
            continuationKind: nil,
            originLabel: nil,
            parentOriginLabel: nil,
            parentContinuationKind: nil,
            branchedFromEventId: nil
        )
    }

    private func makeEvent(id: Int, role: String, content: String) -> SessionEvent {
        SessionEvent(
            id: id,
            role: role,
            contentText: content,
            toolName: nil,
            toolInputJSON: nil,
            toolOutputText: nil,
            toolCallId: nil,
            toolCallState: nil,
            timestamp: "2026-05-02T20:00:00Z",
            inActiveContext: true,
            isHeadBranch: true,
            inputOrigin: nil
        )
    }

    private func makeActionItem() -> SessionProjectionItem {
        SessionProjectionItem(
            kind: "action",
            sessionId: "session-1",
            timestamp: "2026-05-02T19:59:59Z",
            event: nil,
            action: SessionAction(
                id: "action:interrupt-1",
                kind: "turn_interrupted",
                provider: "codex",
                source: "user",
                providerReason: "interrupted",
                eventId: 19
            ),
            continuedFromSessionId: nil,
            continuationKind: nil,
            originLabel: nil,
            parentOriginLabel: nil,
            parentContinuationKind: nil,
            branchedFromEventId: nil
        )
    }
}

private actor StreamStartCounter {
    private var starts = 0

    func record() {
        starts += 1
    }

    func value() -> Int {
        starts
    }
}

private enum FakeSendStep: Sendable {
    case response(SessionInputResponse)
    case requestFailed
    case httpRejected(status: Int, message: String)
    case turnEnded(String)
    case runtimeRestarting(claim: HostLifecycle?, retryAfter: Int)
    case inputOperationError(status: Int, code: String, disposition: SessionInputDisposition, retryable: Bool = false)
}

private actor FakeSessionWorkspaceClient: SessionWorkspaceClient {
    struct PauseResponseRecord: Sendable {
        let sessionId: String
        let pauseRequestId: String
        let decision: String
        let answers: [String: [String]]?
        let content: String?
        let message: String?
    }
    private var subagentRequests = 0

    private var workspaces: [SessionWorkspaceResponse]
    private let sendResponse: SessionInputResponse
    private let afterSendWorkspace: (@Sendable (String?) throws -> SessionWorkspaceResponse)?
    private var shouldFailWorkspaceLoads = false
    private var sendError: Error?
    private var sendSteps: [FakeSendStep] = []
    private var pauseResponseError: Error?
    private var pauseResponse: PauseRequestResponse?
    private let primaryDetail: SessionDetail?
    private var primaryDetails: [SessionDetail]
    private var detailResponses = 0
    private var detailFailures = 0
    private var pausedDetailResponseCount = 0
    private var pausedDetailContinuations: [CheckedContinuation<Void, Never>] = []
    private var pausedDetailResponseErrors: [Error?] = []
    private var detailRequests: [String] = []
    private var workspaceRequests: [(id: String, limit: Int, branchMode: String)] = []
    private var tailRequests: [(id: String, limit: Int, offset: Int, branchMode: String, snapshotEventId: String?, cursor: String?)] = []
    private var tailResponses = 0
    private var deltaResponses: [SessionMobileTailResponse?] = []
    private var eventBodyRequests: [[String]] = []
    private var deltaRequestCursors: [String] = []
    private var pausedTailResponseCounts: [Int: Int] = [:]
    private var pausedTailContinuations: [CheckedContinuation<Void, Never>] = []
    private var sentInputs: [String] = []
    private var sentClientRequestIds: [String] = []
    private var pauseResponseRequests: [PauseResponseRecord] = []
    private var postedRenderBeacons: [RenderBeaconReporter.Payload] = []
    private var lastClientRequestId: String?
    private var sessionInputReceiptResponses: [String: SessionInputReceiptState] = [:]
    private var sessionInputReceiptQueryStarted = false
    private var sessionInputReceiptQueryWaiters: [CheckedContinuation<Void, Never>] = []

    init(
        workspaces: [SessionWorkspaceResponse],
        sendResponse: SessionInputResponse = SessionInputResponse(outcome: .sent, inputId: 1, clientRequestId: nil, intent: .auto, queued: []),
        afterSendWorkspace: (@Sendable (String?) throws -> SessionWorkspaceResponse)? = nil,
        pauseResponse: PauseRequestResponse? = nil,
        primaryDetail: SessionDetail? = nil,
        primaryDetails: [SessionDetail] = []
    ) {
        self.workspaces = workspaces
        self.sendResponse = sendResponse
        self.afterSendWorkspace = afterSendWorkspace
        self.pauseResponse = pauseResponse
        self.primaryDetail = primaryDetail
        self.primaryDetails = primaryDetails
    }
    func setSessionInputReceiptResponse(_ receipt: SessionInputReceiptState) {
        sessionInputReceiptResponses[receipt.clientRequestId] = receipt
    }

    func waitForSessionInputReceiptQuery() async {
        if sessionInputReceiptQueryStarted { return }
        await withCheckedContinuation { continuation in
            sessionInputReceiptQueryWaiters.append(continuation)
        }
    }

    func sessionInputReceipt(
        id: String,
        clientRequestId: String
    ) async throws -> SessionInputReceiptState? {
        sessionInputReceiptQueryStarted = true
        let waiters = sessionInputReceiptQueryWaiters
        sessionInputReceiptQueryWaiters.removeAll()
        waiters.forEach { $0.resume() }
        if let receipt = sessionInputReceiptResponses[clientRequestId] {
            return receipt
        }
        let detail = try await sessionDetail(id: id)
        guard let receipt = detail.inputReceipts?.first(where: {
            $0.clientRequestId == clientRequestId
        }) else { return nil }
        return SessionInputReceiptState(
            clientRequestId: clientRequestId,
            intent: receipt.intent,
            status: receipt.status,
            disposition: .accepted,
            deliveryStatus: receipt.status,
            eventId: receipt.eventId
        )
    }

    func sessionDetail(id: String) async throws -> SessionDetail {
        detailRequests.append(id)
        if pausedDetailResponseCount > 0 {
            pausedDetailResponseCount -= 1
            await withCheckedContinuation { continuation in
                pausedDetailContinuations.append(continuation)
            }
            let responseError = pausedDetailResponseErrors.isEmpty
                ? nil
                : pausedDetailResponseErrors.removeFirst()
            if let responseError {
                detailFailures += 1
                throw responseError
            }
        }
        guard let workspace = workspaces.first else {
            throw URLError(.badServerResponse)
        }
        detailResponses += 1
        if !primaryDetails.isEmpty {
            return primaryDetails.removeFirst()
        }
        return primaryDetail ?? workspace.session
    }
    func sessionSubagents(id: String) async throws -> SessionSubagentsResponse {
        subagentRequests += 1
        return SessionSubagentsResponse(sessionId: id, children: [])
    }

    func sessionWorkspace(id: String, limit: Int, branchMode: String) async throws -> SessionWorkspaceResponse {
        workspaceRequests.append((id: id, limit: limit, branchMode: branchMode))
        return try nextWorkspace()
    }

    func sessionMobileTail(
        id: String,
        limit: Int,
        offset: Int,
        branchMode: String,
        snapshotEventId: String?,
        cursor: String?
    ) async throws -> SessionMobileTailResponse {
        workspaceRequests.append((id: id, limit: limit, branchMode: branchMode))
        tailRequests.append((id: id, limit: limit, offset: offset, branchMode: branchMode, snapshotEventId: snapshotEventId, cursor: cursor))
        if let pausedCount = pausedTailResponseCounts[offset], pausedCount > 0 {
            if pausedCount == 1 {
                pausedTailResponseCounts[offset] = nil
            } else {
                pausedTailResponseCounts[offset] = pausedCount - 1
            }
            await withCheckedContinuation { continuation in
                pausedTailContinuations.append(continuation)
            }
        }
        let workspace = try nextWorkspace()
        tailResponses += 1
        return SessionMobileTailResponse(
            session: workspace.session,
            projection: workspace.projection,
            snapshotEventId: workspace.events.compactMap(\.legacyNumericId).max().map(String.init)
        )
    }

    func enqueueDelta(_ response: SessionMobileTailResponse?) {
        deltaResponses.append(response)
    }

    func deltaCursors() -> [String] { deltaRequestCursors }

    func bodyRequests() -> [[String]] { eventBodyRequests }

    func sessionEventBodies(id: String, cursors: [String]) async throws -> SessionEventBodiesResponse {
        eventBodyRequests.append(cursors)
        throw URLError(.cannotConnectToHost)
    }

    func sessionMobileTailDelta(id: String, afterCursor: String, limit: Int) async throws -> SessionMobileTailResponse? {
        deltaRequestCursors.append(afterCursor)
        return deltaResponses.isEmpty ? nil : deltaResponses.removeFirst()
    }

    private func nextWorkspace() throws -> SessionWorkspaceResponse {
        if shouldFailWorkspaceLoads {
            throw URLError(.cannotConnectToHost)
        }
        if let afterSendWorkspace, lastClientRequestId != nil {
            return try afterSendWorkspace(lastClientRequestId)
        }
        if workspaces.count > 1 {
            return workspaces.removeFirst()
        }
        return workspaces[0]
    }

    private var sentModelEffortHistory: [(model: String?, effort: String?)] = []

    func sentModelEfforts() -> [(model: String?, effort: String?)] {
        sentModelEffortHistory
    }

    func sendInput(
        id: String,
        text: String,
        intent: String,
        clientRequestId: String,
        model: String?,
        effort: String?
    ) async throws -> SessionInputResponse {
        sentModelEffortHistory.append((model: model, effort: effort))
        return try await sendInput(id: id, text: text, intent: intent, clientRequestId: clientRequestId)
    }

    func sendInput(id: String, text: String, intent: String, clientRequestId: String) async throws -> SessionInputResponse {
        sentInputs.append("\(text):\(intent)")
        sentClientRequestIds.append(clientRequestId)
        lastClientRequestId = clientRequestId
        if !sendSteps.isEmpty {
            let step = sendSteps.removeFirst()
            switch step {
            case .response(let response):
                return response
            case .requestFailed:
                throw LonghouseAPIError.requestFailed
            case .runtimeRestarting(let claim, let retryAfter):
                throw LonghouseAPIError.runtimeRestarting(claim: claim, retryAfter: retryAfter)
            case .inputOperationError(let status, let code, let disposition, let retryable):
                throw SessionInputOperationError(
                    statusCode: status,
                    message: "Longhouse could not confirm this message was saved. Send it again; it will not be sent twice.",
                    errorCode: code,
                    disposition: disposition,
                    deliveryStatus: nil,
                    clientRequestId: lastClientRequestId,
                    inputId: nil,
                    liveInputId: nil,
                    turn: nil,
                    retryable: retryable
                )
            case .httpRejected(let status, let message):
                throw LonghouseAPIError.httpRejected(status: status, message: message)
            case .turnEnded(let message):
                throw SessionInputOperationError(
                    statusCode: 409,
                    message: message,
                    errorCode: "turn_ended",
                    disposition: .accepted,
                    deliveryStatus: "failed",
                    clientRequestId: lastClientRequestId,
                    inputId: 8,
                    liveInputId: nil,
                    turn: nil
                )
            }
        }
        if let sendError {
            throw sendError
        }
        return sendResponse
    }

    func sendInputMultipart(
        id: String,
        text: String,
        intent: String,
        attachments: [ComposerAttachment],
        clientRequestId: String
    ) async throws -> SessionInputResponse {
        try await sendInput(id: id, text: text, intent: intent, clientRequestId: clientRequestId)
    }

    func respondToPauseRequest(
        sessionId: String,
        pauseRequestId: String,
        decision: String,
        answers: [String: [String]]?,
        content: String?,
        message: String?
    ) async throws -> PauseRequestResponse {
        pauseResponseRequests.append(PauseResponseRecord(
            sessionId: sessionId,
            pauseRequestId: pauseRequestId,
            decision: decision,
            answers: answers,
            content: content,
            message: message
        ))
        if let pauseResponseError {
            throw pauseResponseError
        }
        if let pauseResponse {
            return pauseResponse
        }
        return PauseRequestResponse(
            status: "resolved",
            pauseRequest: SessionPauseRequest(
                id: pauseRequestId,
                sessionId: sessionId,
                runtimeKey: "codex:\(sessionId)",
                kind: "structured_question",
                status: "resolved",
                provider: "codex",
                canRespond: false,
                title: nil,
                summary: nil,
                toolName: nil,
                questions: [],
                occurredAt: nil,
                lastSeenAt: nil,
                resolvedAt: "2026-05-02T20:00:01Z",
                expiresAt: nil
            )
        )
    }

    func postRenderBeacon(_ payload: RenderBeaconReporter.Payload) async {
        postedRenderBeacons.append(payload)
    }

    func failFutureWorkspaceLoads() {
        shouldFailWorkspaceLoads = true
    }

    func allowFutureWorkspaceLoads() {
        shouldFailWorkspaceLoads = false
    }

    func pauseNextDetailResponse() {
        pausedDetailResponseCount += 1
    }

    func resumeFirstPausedDetailResponse(with error: Error? = nil) {
        guard !pausedDetailContinuations.isEmpty else { return }
        let continuation = pausedDetailContinuations.removeFirst()
        pausedDetailResponseErrors.append(error)
        continuation.resume()
    }

    func resumePausedDetailResponses() {
        let continuations = pausedDetailContinuations
        pausedDetailContinuations.removeAll()
        for continuation in continuations {
            pausedDetailResponseErrors.append(nil)
            continuation.resume()
        }
    }

    func failFutureSends(_ error: Error) {
        sendError = error
    }

    func setSendSteps(_ steps: [FakeSendStep]) {
        sendSteps = steps
    }

    func failFuturePauseResponses(_ error: Error) {
        pauseResponseError = error
    }
    func detailResponseCount() -> Int {
        detailResponses
    }

    func detailFailureCount() -> Int {
        detailFailures
    }

    func pauseNextTailResponse(offset: Int) {
        pausedTailResponseCounts[offset, default: 0] += 1
    }

    func pausedTailResponseCount() -> Int {
        pausedTailContinuations.count
    }

    func resumePausedTailResponses() {
        let continuations = pausedTailContinuations
        pausedTailContinuations.removeAll()
        for continuation in continuations {
            continuation.resume()
        }
    }
    func detailRequestCount() -> Int {
        detailRequests.count
    }
    func subagentRequestCount() -> Int {
        subagentRequests
    }


    func workspaceRequestCount() -> Int {
        workspaceRequests.count
    }

    func workspaceRequest(at index: Int) -> (id: String, limit: Int, branchMode: String)? {
        guard workspaceRequests.indices.contains(index) else { return nil }
        return workspaceRequests[index]
    }

    func tailRequest(at index: Int) -> (id: String, limit: Int, offset: Int, branchMode: String, snapshotEventId: String?, cursor: String?)? {
        guard tailRequests.indices.contains(index) else { return nil }
        return tailRequests[index]
    }

    func tailRequestCount() -> Int {
        tailRequests.count
    }

    func tailRequestOffsets() -> [Int] {
        tailRequests.map(\.offset)
    }

    func tailResponseCount() -> Int {
        tailResponses
    }

    func sendRequests() -> [String] {
        sentInputs
    }
    func sentRequestIds() -> [String] {
        sentClientRequestIds
    }

    func pauseResponses() -> [PauseResponseRecord] {
        pauseResponseRequests
    }

    func renderBeacons() -> [RenderBeaconReporter.Payload] {
        postedRenderBeacons
    }
}

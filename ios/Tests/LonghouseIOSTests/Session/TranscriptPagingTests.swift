import Foundation
import Testing

@testable import Longhouse

/// How the phone keeps a paged transcript current: rows the reader loaded stay
/// through a flood, a failed read and a host rebuild; tool calls held above the
/// latest window finish; an older page brings newer copies of rows it shares.
/// These mirror the web fixes in 3b62bba0e against a server held in memory.
@MainActor
@Suite(.serialized)
struct TranscriptPagingTests {
    private let appState: AppState = {
        let state = AppState()
        state.serverURL = "https://example.longhouse.ai"
        return state
    }()

    private func makeModel(_ server: PagedTranscriptServer, cache: TranscriptSnapshotStore? = nil) -> SessionViewModel {
        SessionViewModel(
            apiFactory: { _ in server },
            enableRealtime: false,
            snapshotStore: cache ?? SessionViewModelTests.isolatedSnapshotStore(),
            pendingInputStore: SessionViewModelTests.isolatedPendingInputStore()
        )
    }

    private func ids(_ range: ClosedRange<Int>) -> [String] {
        range.map { "event:evt-\($0)" }
    }

    private func state(of row: Int, in model: SessionViewModel) -> ToolCallState? {
        model.items.first { $0.id == "event:evt-\(row)" }?.event?.toolCallState
    }

    /// Opens on the latest 50 rows of 400, then scrolls up one page: 151...400.
    private func openReaderHoldingOlderPages(_ server: PagedTranscriptServer, cache: TranscriptSnapshotStore? = nil) async -> SessionViewModel {
        let model = makeModel(server, cache: cache)
        await model.start(sessionId: "session-1", appState: appState)
        await model.loadOlder(sessionId: "session-1", appState: appState)
        #expect(model.items.map(\.id) == ids(151...400))
        return model
    }

    @Test
    func predictedOpenShowsRowsWhileTheNetworkIsHeld() async throws {
        let server = try PagedTranscriptServer(rows: 400)
        let cache = SessionViewModelTests.isolatedSnapshotStore()
        await cache.prefetch(serverURL: appState.serverURL, sessionId: "session-1", api: server)
        #expect(await server.latestReads == 1)
        await server.holdNextLatestRead()
        let model = makeModel(server, cache: cache)
        let opened = Task { await model.start(sessionId: "session-1", appState: appState) }
        await waitFor("the latest read is held") { await server.heldLatestReads > 0 }
        await waitFor("predicted rows are visible") { model.items.count == 50 }
        #expect(model.items.map(\.id) == ids(351...400))
        await server.releaseLatestReads()
        await opened.value
    }

    @Test
    func clearingTheCacheWhilePredictingDiscardsTheResult() async throws {
        let server = try PagedTranscriptServer(rows: 400)
        let cache = SessionViewModelTests.isolatedSnapshotStore()
        await server.holdNextLatestRead()
        let predicting = Task {
            await cache.prefetch(serverURL: appState.serverURL, sessionId: "session-1", api: server)
        }
        await waitFor("prediction started") { await server.heldLatestReads > 0 }
        cache.clearAll()
        await server.releaseLatestReads()
        await predicting.value
        #expect(cache.load(serverURL: appState.serverURL, sessionId: "session-1") == nil)
    }

    @Test
    func pushedRowsJoinHeldPagesOnlyAtAKnownCursor() async throws {
        let server = try PagedTranscriptServer(rows: 400)
        let model = await openReaderHoldingOlderPages(server)
        let anchor = try #require(model.items[230].event?.cursor)
        await server.append(1)
        let response = try await server.sessionMobileTailDelta(id: "session-1", afterCursor: anchor, limit: 20)
        let projection = try #require(response?.projection)
        func push(_ cursor: String) async -> Bool {
            let delta = SessionWorkspaceStream.ProjectionDelta(
                sessionId: "session-1", sequence: 3, revision: 7, anchor: cursor, projection: projection
            )
            return await model.applyPushedProjection(delta, api: server, sessionId: "session-1")
        }
        #expect(await push("absent") == false)
        #expect(model.items.map(\.id) == ids(151...400))
        #expect(await push(anchor))
        #expect(model.items.map(\.id) == ids(151...401))
        #expect(await server.latestReads == 1)
    }

    /// A push replaces only what follows its anchor. When its burst moved
    /// inputs, an input held above the anchor that may still move would keep
    /// its old state, so the phone reads instead of taking the push.
    @Test
    func aPushThatMovedInputsIsNotTakenPastAHeldInputThatMayMove() async throws {
        let server = try PagedTranscriptServer(rows: 400)
        let model = await openReaderHoldingOlderPages(server)
        let anchor = try #require(model.items[230].event?.cursor)
        await server.append(1)
        let response = try await server.sessionMobileTailDelta(id: "session-1", afterCursor: anchor, limit: 20)
        let projection = try #require(response?.projection)
        let running = SessionInputReceipt(
            clientRequestId: "web-1", intent: "auto", status: "delivering",
            createdAt: "2026-12-16T04:00:00Z", eventId: nil, text: "ship it", origin: "user", turnState: "active"
        )
        model.lastWorkspaceProjectionItems.insert(
            SessionProjectionItem(
                kind: "input", sessionId: "session-1", timestamp: "2026-12-16T04:00:00Z", event: nil,
                continuedFromSessionId: nil, continuationKind: nil, originLabel: nil,
                parentOriginLabel: nil, parentContinuationKind: nil, branchedFromEventId: nil,
                input: running, placement: "anchored"
            ),
            at: 200
        )
        func push(inputsMoved: Bool) async -> Bool {
            var delta = SessionWorkspaceStream.ProjectionDelta(
                sessionId: "session-1", sequence: 3, revision: 7, anchor: anchor, projection: projection
            )
            delta.inputsMoved = inputsMoved
            return await model.applyPushedProjection(delta, api: server, sessionId: "session-1")
        }
        #expect(await push(inputsMoved: true) == false)
        #expect(await push(inputsMoved: false))
        #expect(model.lastWorkspaceProjectionItems.contains { $0.id == "input:web-1" })
        #expect(await server.latestReads == 1)
    }

    @Test
    func shortViewportBeforeTheTailArrivesDoesNotStallCursorPaging() async throws {
        let server = try PagedTranscriptServer(rows: 400, reportTotal: false)
        await server.holdNextLatestRead()
        let model = makeModel(server)
        let opened = Task { await model.start(sessionId: "session-1", appState: appState) }
        await waitFor("the latest read is held") { await server.heldLatestReads > 0 }
        // WebKit can paint a receipt before the first network page.
        model.recordTranscriptFrameRendered(WebTranscriptRenderReceipt(
            contentRevision: model.transcriptRevision,
            transcriptReadThrough: model.transcriptReadThrough,
            payloadFingerprint: "receipt",
            latestItemId: nil
        ))
        await model.fillHistoryForShortViewport(sessionId: "session-1", appState: appState)
        await server.releaseLatestReads()
        await opened.value
        #expect(model.items.map(\.id) == ids(351...400))
        #expect(model.loadedProjectionItemCount == 50)
        await model.fillHistoryForShortViewport(sessionId: "session-1", appState: appState)
        #expect(model.items.map(\.id) == ids(151...400))
        #expect(model.loadedProjectionItemCount == 250)
        await server.append(1)
        await model.reload(sessionId: "session-1", appState: appState)
        #expect(model.items.map(\.id) == ids(151...401))
        await model.fillHistoryForShortViewport(sessionId: "session-1", appState: appState)
        #expect(model.items.map(\.id) == ids(1...401))
        #expect(!model.hasOlderHistory)
    }

    // MARK: A1, a flood bigger than one round of reads

    /// 1,500 rows arrive while the reader holds 151...400: more than the five
    /// reads one round makes. The old bridge read back from the newest window,
    /// never met the held rows, and kept only the newest 50.
    @Test
    func aFloodBiggerThanOneRoundKeepsEveryHeldRowAndFillsTheGap() async throws {
        let server = try PagedTranscriptServer(rows: 400)
        let model = await openReaderHoldingOlderPages(server)

        await server.append(1_500)
        await model.reload(sessionId: "session-1", appState: appState)

        #expect(model.items.map(\.id) == ids(151...1_900))
        #expect(model.refreshErrorMessage == nil)
        // Older paging goes on from the top of what is held.
        await model.loadOlder(sessionId: "session-1", appState: appState)
        #expect(model.items.map(\.id) == ids(1...1_900))
    }

    /// A read that fails while joining leaves the held rows alone; the next
    /// refresh joins them.
    @Test
    func aFailedJoinReadKeepsTheHeldRows() async throws {
        let server = try PagedTranscriptServer(rows: 400)
        let model = await openReaderHoldingOlderPages(server)

        await server.append(300)
        await server.setPagedReadsFail(true)
        await model.reload(sessionId: "session-1", appState: appState)
        #expect(model.items.map(\.id) == ids(151...400))

        await server.setPagedReadsFail(false)
        await model.reload(sessionId: "session-1", appState: appState)
        #expect(model.items.map(\.id) == ids(151...700))
    }

    /// A host rebuild re-renders every row as another generation, and every
    /// row keeps its id. The reader keeps every row where it was: the latest
    /// window comes back as the new render, the rows above are not read again,
    /// and paging up and new rows go on from the cursors held before it.
    @Test
    func aRebuildKeepsEveryHeldRowInPlace() async throws {
        let server = try PagedTranscriptServer(rows: 400)
        let model = await openReaderHoldingOlderPages(server)

        await server.rebuild()
        await server.append(30)
        await model.reload(sessionId: "session-1", appState: appState)

        #expect(model.items.map(\.id) == ids(151...430))
        #expect(model.items.last?.event?.contentText == "message 430")
        #expect(model.items.first { $0.id == "event:evt-400" }?.event?.contentText == "rebuilt 400")
        #expect(model.refreshErrorMessage == nil)
        // A cursor held from before the rebuild still pages up.
        await model.loadOlder(sessionId: "session-1", appState: appState)
        #expect(model.items.map(\.id) == ids(1...430))
    }

    /// A rebuild that moved every row (Cursor's store render renumbers its
    /// positions): the host refuses every held cursor, so the latest window
    /// is read back by id until the oldest held row, and every row comes back
    /// with a cursor that reads (200-row pages: 451, 251, then 51 onwards).
    @Test
    func aRebuildThatMovedEveryRowIsJoinedById() async throws {
        let server = try PagedTranscriptServer(rows: 400)
        let model = await openReaderHoldingOlderPages(server)

        await server.rebuild(moved: true)
        await server.append(300)
        await model.reload(sessionId: "session-1", appState: appState)

        #expect(model.items.map(\.id) == ids(51...700))
        #expect(model.refreshErrorMessage == nil)
        await model.loadOlder(sessionId: "session-1", appState: appState)
        #expect(model.items.map(\.id) == ids(1...700))
    }

    /// Review of de1f5b4ea, finding 7: a read back from the latest window
    /// that fails (here after a rebuild that moved every row) must leave the
    /// held rows alone. It was swallowed, and the reader was left with the
    /// latest window alone.
    @Test
    func aFailedReadBackKeepsTheHeldRows() async throws {
        let server = try PagedTranscriptServer(rows: 400)
        let model = await openReaderHoldingOlderPages(server)

        await server.rebuild(moved: true)
        await server.append(300)
        await server.setOlderReadsFail(true)
        await model.reload(sessionId: "session-1", appState: appState)
        #expect(model.items.map(\.id) == ids(151...400))

        await server.setOlderReadsFail(false)
        await model.reload(sessionId: "session-1", appState: appState)
        #expect(model.items.map(\.id) == ids(51...700))
    }

    /// Finding 8: a rebuild moved the rows, and the latest window still met
    /// the held rows, so nothing read back past them; the older-page cursor
    /// held from before the rebuild is refused (409 stale_generation). Paging
    /// up finds that row by id and goes on from where it stands now. It was
    /// dropped as an ordinary failure, and paging up stopped for good.
    @Test
    func pagingUpPastRowsARebuildMovedGoesOnFromWhereTheyStandNow() async throws {
        let server = try PagedTranscriptServer(rows: 400)
        let model = await openReaderHoldingOlderPages(server)

        await server.rebuild(moved: true)
        await server.append(10)
        await model.reload(sessionId: "session-1", appState: appState)
        #expect(model.items.map(\.id) == ids(151...410))

        await model.loadOlder(sessionId: "session-1", appState: appState)
        #expect(model.items.map(\.id) == ids(1...410))
    }

    // MARK: A3, a call that left the window while running

    /// The call at row 200 was running when the reader loaded it, 200 rows
    /// above the latest window. It finishes; a full read must show that.
    @Test
    func aRunningCallAboveTheWindowFinishesOnAFullRead() async throws {
        let server = try PagedTranscriptServer(rows: 400, runningCallAt: 200)
        let model = await openReaderHoldingOlderPages(server)
        #expect(state(of: 200, in: model) == .running)

        await server.finishCall(at: 200)
        await server.append(10)
        model.lastFullTailReadAt = nil
        await model.reload(sessionId: "session-1", appState: appState)

        #expect(state(of: 200, in: model) == .completed)
        #expect(model.items.map(\.id) == ids(151...410))
    }

    /// Between full reads only new rows are read. One that names the call's id
    /// (its result) reads the call again.
    @Test
    func aNewRowNamingARunningCallAboveTheWindowReadsItAgain() async throws {
        let server = try PagedTranscriptServer(rows: 400, runningCallAt: 200)
        let model = await openReaderHoldingOlderPages(server)
        let fullReads = await server.latestReads

        await server.finishCall(at: 200)
        await server.appendResult(forCallAt: 200)
        await model.reload(sessionId: "session-1", appState: appState)

        #expect(await server.latestReads == fullReads)
        #expect(state(of: 200, in: model) == .completed)
        #expect(model.items.map(\.id) == ids(151...401))
    }

    // MARK: Load older

    /// The phone reopens on rows it cached, so older paging restarts just above
    /// the newest window and the next page is rows already held. The server's
    /// copy is newer (the call finished since) and must win in place.
    @Test
    func anOlderPageReplacesAHeldRowWithItsNewerCopyInPlace() async throws {
        let server = try PagedTranscriptServer(rows: 400, runningCallAt: 200)
        let cache = SessionViewModelTests.isolatedSnapshotStore()
        let first = await openReaderHoldingOlderPages(server, cache: cache)
        first.stop()

        await server.holdNextLatestRead()
        let model = makeModel(server, cache: cache)
        let opened = Task { await model.start(sessionId: "session-1", appState: appState) }
        await waitFor("the cached rows paint") { model.items.map(\.id) == ids(151...400) }
        await waitFor("the latest read is held") { await server.heldLatestReads > 0 }
        await server.releaseLatestReads()
        await opened.value
        await waitFor("the latest read lands") {
            model.transcriptRowsReconciled && !model.hasTailRefreshInFlightForTesting
        }
        #expect(model.items.map(\.id) == ids(151...400))

        await server.finishCall(at: 200)
        await model.loadOlder(sessionId: "session-1", appState: appState)

        #expect(model.items.map(\.id) == ids(1...400))
        #expect(state(of: 200, in: model) == .completed)
    }

    private func waitFor(
        _ label: String,
        sourceLocation: SourceLocation = #_sourceLocation,
        _ condition: () async -> Bool
    ) async {
        for _ in 0..<250 {
            if await condition() { return }
            try? await Task.sleep(nanoseconds: 20_000_000)
        }
        Issue.record("Timed out waiting for \(label)", sourceLocation: sourceLocation)
    }
}

/// A session's rows on a server: the latest window, a page before a cursor
/// (anchor tail), rows after a cursor (anchor start). Cursors carry the render
/// generation. As on the host, a cursor from an older generation reads on
/// where its row kept its place, and a rebuild that moved the rows refuses
/// it (409).
private actor PagedTranscriptServer: SessionWorkspaceClient {
    private var rows: [SessionProjectionItem]
    private var generation = "gen-1"
    /// Generations older than this one name no place any more.
    private var movedBefore = 0
    private var revision = 1
    private var pagedReadsFail = false
    /// Only reads of rows before a cursor fail (a read back, or an older page).
    private var olderReadsFail = false
    private var holdLatest = false
    private var heldContinuations: [CheckedContinuation<Void, Never>] = []
    private let base: SessionWorkspaceResponse
    private let reportTotal: Bool
    private(set) var latestReads = 0

    var heldLatestReads: Int { heldContinuations.count }

    init(rows count: Int, runningCallAt runningCall: Int? = nil, reportTotal: Bool = true) throws {
        self.reportTotal = reportTotal
        base = try TestWorkspaceFactory.make(eventId: 1, content: "seed")
        rows = (1...count).map { index in
            index == runningCall
                ? Self.call(index, state: .running, generation: "gen-1")
                : Self.message(index, generation: "gen-1")
        }
    }

    func append(_ count: Int) {
        let start = rows.count + 1
        rows += (start..<(start + count)).map { Self.message($0, generation: generation) }
        revision += 1
    }

    func finishCall(at index: Int) {
        rows[index - 1] = Self.call(index, state: .completed, generation: generation)
        revision += 1
    }

    /// A new row that carries the call's id, as its result does.
    func appendResult(forCallAt index: Int) {
        let row = rows.count + 1
        rows.append(Self.item(Self.event(
            row, generation: generation, role: "tool", content: nil,
            toolCallId: "call-\(index)", state: .completed
        )))
        revision += 1
    }

    /// The host re-renders the session as a new generation.
    func rebuild(moved: Bool = false) {
        generation = "gen-2"
        if moved { movedBefore = 2 }
        rows = rows.map { row in
            let index = Int(row.event!.id.dropFirst("evt-".count))!
            return Self.item(Self.event(
                index, generation: generation, role: row.event!.role,
                content: "rebuilt \(index)", toolCallId: row.event!.toolCallId,
                state: row.event!.toolCallState
            ))
        }
        revision += 1
    }

    func setPagedReadsFail(_ fail: Bool) { pagedReadsFail = fail }

    func setOlderReadsFail(_ fail: Bool) { olderReadsFail = fail }

    func holdNextLatestRead() { holdLatest = true }

    func releaseLatestReads() {
        holdLatest = false
        let waiting = heldContinuations
        heldContinuations.removeAll()
        waiting.forEach { $0.resume() }
    }

    func sessionWorkspace(id: String, limit: Int, branchMode: String) async throws -> SessionWorkspaceResponse {
        base
    }

    func sessionMobileTail(
        id: String,
        limit: Int,
        offset: Int,
        branchMode: String,
        snapshotEventId: String?,
        cursor: String?
    ) async throws -> SessionMobileTailResponse {
        guard let cursor else {
            latestReads += 1
            if holdLatest {
                await withCheckedContinuation { heldContinuations.append($0) }
            }
            let start = max(0, rows.count - limit)
            return response(start..<rows.count, hasMore: start > 0, nextCursor: start > 0 ? rows[start].event?.cursor : nil)
        }
        if pagedReadsFail || olderReadsFail { throw URLError(.networkConnectionLost) }
        let end = try position(of: cursor)
        let start = max(0, end - limit)
        return response(start..<end, hasMore: start > 0, nextCursor: start > 0 ? rows[start].event?.cursor : nil)
    }

    func sessionMobileTailDelta(id: String, afterCursor: String, limit: Int) async throws -> SessionMobileTailResponse? {
        if pagedReadsFail { throw URLError(.networkConnectionLost) }
        let start = try position(of: afterCursor) + 1
        let end = min(rows.count, start + limit)
        let hasMore = end < rows.count
        var page = response(start..<end, hasMore: hasMore, nextCursor: hasMore ? rows[end - 1].event?.cursor : nil)
        page.pageAnchor = "start"
        return page
    }

    func sendInput(id: String, text: String, intent: String, clientRequestId: String) async throws -> SessionInputResponse {
        SessionInputResponse(outcome: .sent, inputId: 1, clientRequestId: clientRequestId, intent: .auto, queued: [])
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

    func postRenderBeacon(_ payload: RenderBeaconReporter.Payload) async {}

    /// Where a cursor's row stands now. One from an older generation reads on
    /// from the same row unless the rebuild moved the rows (409).
    private func position(of cursor: String) throws -> Int {
        if let at = rows.firstIndex(where: { $0.event?.cursor == cursor }) { return at }
        let parts = cursor.split(separator: ":")
        guard parts.count == 2, let index = Int(parts[1]), index >= 1, index <= rows.count else {
            throw LonghouseAPIError.requestFailed
        }
        let cursorGeneration = Int(parts[0].dropFirst("gen-".count)) ?? 0
        if cursorGeneration < movedBefore { throw LonghouseAPIError.conflict }
        return index - 1
    }

    private func response(_ range: Range<Int>, hasMore: Bool, nextCursor: String?) -> SessionMobileTailResponse {
        SessionMobileTailResponse(
            session: base.session,
            projection: SessionProjectionResponse(
                rootSessionId: "session-1",
                focusSessionId: "session-1",
                headSessionId: "session-1",
                pathSessionIds: ["session-1"],
                items: Array(rows[range]),
                total: reportTotal ? rows.count : 0,
                pageOffset: reportTotal ? range.lowerBound : 0,
                branchMode: "head",
                abandonedEvents: 0,
                generationId: generation,
                nextCursor: nextCursor,
                hasMore: hasMore
            ),
            snapshotEventId: nil,
            workspaceRevision: SessionWorkspaceRevision(
                latestEventId: nil,
                latestSessionUpdatedAt: nil,
                latestRuntimeSignalAt: nil,
                runtimeVersionSum: nil,
                pauseRequestCount: nil,
                pauseRequestFingerprint: nil,
                managedControlCount: nil,
                managedControlFingerprint: nil,
                livePreviewUpdatedAt: nil,
                threadSessionCount: nil,
                fingerprint: "rev-\(revision)"
            )
        )
    }

    private static func message(_ index: Int, generation: String) -> SessionProjectionItem {
        item(event(index, generation: generation, role: index.isMultiple(of: 2) ? "user" : "assistant", content: "message \(index)"))
    }

    private static func call(_ index: Int, state: ToolCallState, generation: String) -> SessionProjectionItem {
        item(event(index, generation: generation, role: "tool", content: nil, toolCallId: "call-\(index)", state: state))
    }

    private static func event(
        _ index: Int,
        generation: String,
        role: String,
        content: String?,
        toolCallId: String? = nil,
        state: ToolCallState? = nil
    ) -> SessionEvent {
        SessionEvent(
            id: "evt-\(index)",
            role: role,
            contentText: content,
            toolName: toolCallId == nil ? nil : "Bash",
            toolInputJSON: nil,
            toolOutputText: state == .completed ? "done" : nil,
            toolCallId: toolCallId,
            toolCallState: state,
            timestamp: String(format: "2026-05-02T%02d:%02d:%02dZ", 10 + index / 3600, (index / 60) % 60, index % 60),
            inActiveContext: true,
            isHeadBranch: true,
            inputOrigin: nil,
            eventOrigin: "durable",
            cursor: "\(generation):\(index)"
        )
    }

    private static func item(_ event: SessionEvent) -> SessionProjectionItem {
        SessionProjectionItem(
            kind: "event", sessionId: "session-1", timestamp: event.timestamp, event: event,
            continuedFromSessionId: nil, continuationKind: nil, originLabel: nil,
            parentOriginLabel: nil, parentContinuationKind: nil, branchedFromEventId: nil
        )
    }
}

import Foundation
import Testing

@testable import Longhouse

/// The transcript on the phone is the server's, whatever the network does: one
/// window of rows, replaced by each answer. These run the real view model
/// against a session held in memory.
@MainActor
@Suite(.serialized)
struct TranscriptPagingTests {
    private let appState: AppState = {
        let state = AppState()
        state.serverURL = "https://example.longhouse.ai"
        return state
    }()

    private func makeModel(_ server: TranscriptServer, cache: TranscriptSnapshotStore? = nil) -> SessionViewModel {
        SessionViewModel(
            apiFactory: { _ in server },
            enableRealtime: false,
            snapshotStore: cache ?? SessionViewModelTests.isolatedSnapshotStore(),
            pendingInputStore: SessionViewModelTests.isolatedPendingInputStore(),
            askMinGap: .zero,
            askRetryBase: .milliseconds(5)
        )
    }

    private func ids(_ range: ClosedRange<Int>) -> [String] {
        range.map { "event:evt-\($0)" }
    }

    private func state(of row: Int, in model: SessionViewModel) -> ToolCallState? {
        model.items.first { $0.id == "event:evt-\(row)" }?.event?.toolCallState
    }

    private func paint(_ model: SessionViewModel) {
        model.recordTranscriptFrameRendered(WebTranscriptRenderReceipt(
            contentRevision: model.transcriptRevision,
            transcriptReadThrough: model.transcriptReadThrough,
            payloadFingerprint: "frame",
            latestItemId: model.items.last?.id
        ))
    }

    /// Opens on the latest 50 rows of 400, then scrolls up: 151...400.
    private func openReaderHoldingOlderRows(_ server: TranscriptServer, cache: TranscriptSnapshotStore? = nil) async -> SessionViewModel {
        let model = makeModel(server, cache: cache)
        await model.start(sessionId: "session-1", appState: appState)
        #expect(model.items.map(\.id) == ids(351...400))
        await model.loadOlder(sessionId: "session-1", appState: appState)
        #expect(model.items.map(\.id) == ids(151...400))
        return model
    }

    // MARK: Opening

    @Test
    func predictedOpenShowsRowsWhileTheNetworkIsHeld() async throws {
        let server = try TranscriptServer(rows: 400)
        let cache = SessionViewModelTests.isolatedSnapshotStore()
        await cache.prefetch(serverURL: appState.serverURL, sessionId: "session-1", api: server)
        #expect(await server.asks.count == 1)
        await server.hold()
        let model = makeModel(server, cache: cache)
        await model.start(sessionId: "session-1", appState: appState)
        #expect(model.items.map(\.id) == ids(351...400))
        await waitFor("the ask is held") { await server.heldAnswers > 0 }
        // It names every predicted row.
        #expect(await server.asks.last?.have.count == 50 * TranscriptAsk.hashLength)
        await server.release()
        await waitFor("the answer lands") { model.transcriptRowsReconciled }
        #expect(model.items.map(\.id) == ids(351...400))
    }

    @Test
    func clearingTheCacheWhilePredictingDiscardsTheResult() async throws {
        let server = try TranscriptServer(rows: 400)
        let cache = SessionViewModelTests.isolatedSnapshotStore()
        await server.hold()
        let predicting = Task {
            await cache.prefetch(serverURL: appState.serverURL, sessionId: "session-1", api: server)
        }
        await waitFor("prediction started") { await server.heldAnswers > 0 }
        cache.clearAll()
        await server.release()
        await predicting.value
        #expect(cache.load(serverURL: appState.serverURL, sessionId: "session-1") == nil)
    }

    @Test
    func reopeningKeepsTheRowsTheReaderOpenedAndAsksForWhatChanged() async throws {
        let server = try TranscriptServer(rows: 400, runningCallAt: 200)
        let cache = SessionViewModelTests.isolatedSnapshotStore()
        let first = await openReaderHoldingOlderRows(server, cache: cache)
        first.stop()

        await server.finishCall(at: 200)
        await server.append(1)
        await server.hold()
        let model = makeModel(server, cache: cache)
        await model.start(sessionId: "session-1", appState: appState)
        #expect(model.items.map(\.id) == ids(151...400))
        #expect(state(of: 200, in: model) == .running)
        await waitFor("the ask is held") { await server.heldAnswers > 0 }
        await server.release()
        await waitFor("the answer lands") { model.transcriptRowsReconciled }
        #expect(model.items.map(\.id) == ids(151...401))
        #expect(state(of: 200, in: model) == .completed)
        #expect(await server.rowsSent.last == 2)
    }

    // MARK: Scrolling up

    @Test
    func shortViewportBeforeTheAnswerArrivesDoesNotStallTheFill() async throws {
        let server = try TranscriptServer(rows: 400)
        await server.hold()
        let model = makeModel(server)
        let opened = Task { await model.start(sessionId: "session-1", appState: appState) }
        await waitFor("the ask is held") { await server.heldAnswers > 0 }
        // WebKit can paint a receipt before the first answer.
        paint(model)
        await model.fillHistoryForShortViewport(sessionId: "session-1", appState: appState)
        await server.release()
        await opened.value
        #expect(model.items.map(\.id) == ids(351...400))
        await model.fillHistoryForShortViewport(sessionId: "session-1", appState: appState)
        #expect(model.items.map(\.id) == ids(151...400))
        await model.fillHistoryForShortViewport(sessionId: "session-1", appState: appState)
        #expect(model.items.map(\.id) == ids(1...400))
        #expect(!model.window.hasOlder)
    }

    /// The document can be shorter than its viewport before its first frame,
    /// and for good. One ask per measurement, none after one that added nothing.
    @Test
    func aShortViewportFillWaitsForTheFrameAndStopsWhenNothingIsAdded() async throws {
        let server = try TranscriptServer(rows: 400)
        let model = makeModel(server)
        await model.start(sessionId: "session-1", appState: appState)
        await model.fillHistoryForShortViewport(sessionId: "session-1", appState: appState)
        #expect(await server.asks.count == 1)
        paint(model)
        await waitFor("the deferred fill") { model.items.count == 250 }

        await server.refuseToOpenFartherBack()
        await model.fillHistoryForShortViewport(sessionId: "session-1", appState: appState)
        let asked = await server.asks.count
        await model.fillHistoryForShortViewport(sessionId: "session-1", appState: appState)
        #expect(await server.asks.count == asked)
        #expect(model.items.map(\.id) == ids(151...400))
    }

    /// Tool rows fold into a few short lines, so a page of them hardly moves
    /// a reader scrolling up.
    @Test
    func aWindowOfToolRowsOpensFartherBack() {
        let calls = TranscriptWindow.holding((1...50).map { TranscriptServer.call($0, state: .completed) })
        let messages = TranscriptWindow.holding((1...50).map { TranscriptServer.message($0) })
        #expect(messages.extendRows == 200)
        #expect(calls.extendRows > messages.extendRows)
    }

    @Test
    func rowsWantedWhileAnAskRunsAddUpInTheNextOne() async throws {
        let server = try TranscriptServer(rows: 400)
        let model = makeModel(server)
        await model.start(sessionId: "session-1", appState: appState)
        await server.hold()
        model.queueAsk(api: server, sessionId: "session-1", wants: TranscriptWants())
        await waitFor("an ask runs") { await server.heldAnswers == 1 }
        model.queueAsk(api: server, sessionId: "session-1", wants: TranscriptWants(extend: 100))
        let last = model.queueAsk(api: server, sessionId: "session-1", wants: TranscriptWants(extend: 50))
        #expect(await server.asks.count == 2)
        await server.release()
        try await last.value
        #expect(await server.asks.count == 3)
        #expect(await server.asks.last?.extend == 150)
        #expect(model.items.map(\.id) == ids(201...400))
    }

    // MARK: Staying current

    /// The phone slept while an agent wrote more rows than an opening holds.
    @Test
    func aFloodKeepsEveryHeldRowAndLeavesNoGap() async throws {
        let server = try TranscriptServer(rows: 400)
        let model = await openReaderHoldingOlderRows(server)

        await server.append(1_500)
        await model.reload(sessionId: "session-1", appState: appState)
        #expect(model.items.map(\.id) == ids(151...1_900))
        #expect(model.refreshErrorMessage == nil)
        await model.loadOlder(sessionId: "session-1", appState: appState)
        #expect(model.items.map(\.id) == ids(1...1_900))
    }

    /// A session left open for days follows the newest rows and stays
    /// bounded; one the reader scrolled up in keeps what they opened.
    @Test
    func aFollowedSessionStaysBounded() async throws {
        let server = try TranscriptServer(rows: 40)
        let model = makeModel(server)
        await model.start(sessionId: "session-1", appState: appState)
        await server.append(560)
        await model.reload(sessionId: "session-1", appState: appState)
        #expect(model.items.count == 600)
        #expect(await server.asks.last?.start == "event:evt-1")
        #expect(await server.asks.last?.limit == 600)
        await server.append(200)
        await model.reload(sessionId: "session-1", appState: appState)
        #expect(model.items.map(\.id) == ids(201...800))

        await model.loadOlder(sessionId: "session-1", appState: appState)
        #expect(await server.asks.last?.limit == nil)
        await server.append(400)
        await model.reload(sessionId: "session-1", appState: appState)
        #expect(await server.asks.last?.limit == nil)
        #expect(model.items.map(\.id) == ids(1...1_200))
    }

    @Test
    func aFailedAskKeepsTheRowsAndIsRetried() async throws {
        let server = try TranscriptServer(rows: 400)
        let model = await openReaderHoldingOlderRows(server)

        await server.append(300)
        await server.fail(next: 3)
        await model.reload(sessionId: "session-1", appState: appState)
        #expect(model.items.map(\.id) == ids(151...400))
        #expect(model.refreshErrorMessage != nil)
        await waitFor("the retry lands") { model.items.map(\.id) == ids(151...700) }
        #expect(model.refreshErrorMessage == nil)
    }

    /// Scrolling up into a failure is not forgotten: the retry opens the rows.
    @Test
    func aFailedScrollUpIsCarriedByTheRetry() async throws {
        let server = try TranscriptServer(rows: 400)
        let model = makeModel(server)
        await model.start(sessionId: "session-1", appState: appState)
        await server.fail(next: 2)
        await model.loadOlder(sessionId: "session-1", appState: appState)
        #expect(model.items.map(\.id) == ids(351...400))
        await waitFor("the retry lands") { model.items.map(\.id) == ids(151...400) }
    }

    /// A place the server can no longer read is refused every time. The window
    /// is asked for without it and keeps its length.
    @Test
    func aRefusedStartIsAskedWithoutIt() async throws {
        let server = try TranscriptServer(rows: 400)
        let model = await openReaderHoldingOlderRows(server)
        await server.refuseStarts()
        await server.append(1)
        await model.reload(sessionId: "session-1", appState: appState)
        #expect(model.items.map(\.id) == ids(152...401))
        #expect(await server.asks.last?.start == nil)
        #expect(await server.rowsSent.last == 1)
        #expect(model.refreshErrorMessage == nil)
    }

    /// The session continued under a new head: how far back the reader went in
    /// the old one says nothing about this one.
    @Test
    func aNewHeadIsFollowedNotExpanded() async throws {
        let server = try TranscriptServer(rows: 400)
        let model = await openReaderHoldingOlderRows(server)
        #expect(model.window.expanded)
        await server.answerFor("session-2")
        await model.reload(sessionId: "session-1", appState: appState)
        #expect(!model.window.expanded)
        await model.reload(sessionId: "session-1", appState: appState)
        #expect(await server.asks.last?.limit == TranscriptWindow.followedRows)
    }

    /// The same while the reader is scrolling up in the old one.
    @Test
    func aNewHeadFoundWhileScrollingUpIsFollowedNotExpanded() async throws {
        let server = try TranscriptServer(rows: 400)
        let model = await openReaderHoldingOlderRows(server)
        await server.answerFor("session-2")
        await model.loadOlder(sessionId: "session-1", appState: appState)
        #expect(!model.window.expanded)
    }

    @Test
    func aFinishedLiveCallShowsItsCallAndItsResult() async throws {
        let server = try TranscriptServer(rows: 20)
        let model = makeModel(server)
        await model.start(sessionId: "session-1", appState: appState)
        model.detail = model.detail?.replacingTranscriptPreview(SessionTranscriptPreview(
            eventId: 7, text: "pwd", role: "assistant", toolName: "exec",
            toolInputJSON: ["command": .string("pwd")], toolOutputText: "/tmp", toolCallId: "exec-1",
            toolCallState: .completed, eventOrigin: "live_provisional", timestamp: "2026-05-03T10:00:00Z",
            isProvisional: true, isComplete: true, contentCursor: "live", isStale: false, staleReason: nil
        ))
        model.publishItems()
        #expect(model.items.dropFirst(20).map(\.event?.toolCallId) == ["exec-1", "exec-1"])
        #expect(model.items.dropFirst(20).first?.event?.toolInputJSON?["command"] == .string("pwd"))
        #expect(model.items.last?.event?.toolOutputText == "/tmp")
    }

    @Test
    func retriesBackOffToFifteenSeconds() {
        let delays = (0..<6).map { TranscriptAskLane.retryDelay(afterFailures: $0) }
        #expect(delays == [.seconds(1), .seconds(2), .seconds(4), .seconds(8), .seconds(15), .seconds(15)])
    }

    /// A host rebuild re-renders every row and keeps its id.
    @Test
    func aRebuildKeepsEveryRowInPlace() async throws {
        let server = try TranscriptServer(rows: 400)
        let model = await openReaderHoldingOlderRows(server)

        await server.rebuild()
        await server.append(30)
        await model.reload(sessionId: "session-1", appState: appState)
        #expect(model.items.map(\.id) == ids(151...430))
        #expect(model.items.first?.event?.contentText == "rebuilt 151")
        #expect(model.items.last?.event?.contentText == "message 430")
        await model.loadOlder(sessionId: "session-1", appState: appState)
        #expect(model.items.map(\.id) == ids(1...430))
    }

    /// The call at row 200 was running when the reader loaded it, 200 rows
    /// above the newest. A spinner there ends when the call does.
    @Test
    func aRunningCallFarAboveTheNewestRowsFinishes() async throws {
        let server = try TranscriptServer(rows: 400, runningCallAt: 200)
        let model = await openReaderHoldingOlderRows(server)
        #expect(state(of: 200, in: model) == .running)

        await server.finishCall(at: 200)
        await model.reload(sessionId: "session-1", appState: appState)
        #expect(state(of: 200, in: model) == .completed)
        #expect(model.items.map(\.id) == ids(151...400))
        #expect(await server.rowsSent.last == 1)
    }

    /// A queued message waits after every row, stands where its turn starts,
    /// and gives way to its transcript row. The phone moves none of them.
    @Test
    func aSentMessageStandsWhereTheServerPutsIt() async throws {
        let server = try TranscriptServer(rows: 20)
        let model = makeModel(server)
        await server.placeInput("web-1", after: 20, placement: "tail", turnState: "queued")
        await model.start(sessionId: "session-1", appState: appState)
        #expect(model.items.map(\.id) == ids(1...20) + ["input:web-1"])

        await server.append(2)
        await server.placeInput("web-1", after: 21, placement: "anchored", turnState: "active")
        await model.reload(sessionId: "session-1", appState: appState)
        #expect(model.items.map(\.id) == ids(1...21) + ["input:web-1"] + ids(22...22))
        #expect(model.items.first(where: \.isInputRow)?.input?.turnState == "active")

        await server.removeInput("web-1")
        await model.reload(sessionId: "session-1", appState: appState)
        #expect(model.items.map(\.id) == ids(1...22))
    }

    /// An answer that changes nothing must not render the transcript again.
    @Test
    func anUnchangedAnswerDoesNotRenderAgain() async throws {
        let server = try TranscriptServer(rows: 400)
        let model = makeModel(server)
        await model.start(sessionId: "session-1", appState: appState)
        let revision = model.transcriptRevision
        await model.reload(sessionId: "session-1", appState: appState)
        #expect(model.transcriptRevision == revision)
        #expect(await server.rowsSent.last == 0)
    }

    /// The answer names rows by their place in the window it was asked from.
    @Test
    func anAnswerForAReplacedWindowIsDiscardedAndAskedAgain() async throws {
        let server = try TranscriptServer(rows: 400)
        let model = makeModel(server)
        await model.start(sessionId: "session-1", appState: appState)
        let detail = try #require(model.detail)
        await server.hold()
        let asked = Task { await model.reload(sessionId: "session-1", appState: appState) }
        await waitFor("the ask is held") { await server.heldAnswers > 0 }
        let other = TranscriptWindow.holding((1...10).map { TranscriptServer.message($0) })
        model.applySnapshot(.init(snapshot: TranscriptSnapshot(detail: detail, window: other), tier: .disk))
        await server.release()
        await asked.value
        #expect(model.items.map(\.id) == ids(1...400))
        #expect(await server.asks.last?.start == "event:evt-1")
    }

    // MARK: Convergence

    /// Whatever the session does and whatever the network does to the asks,
    /// what the reader holds is at every moment one state the server was in,
    /// never a mix of two, and ends as the server's rows.
    @Test(arguments: 0..<60)
    func theWindowAlwaysEndsAsTheServersRows(seed: Int) async throws {
        var random = SeededRandom(state: UInt64(seed) &* 0x9E37_79B9 &+ 1)
        let server = try TranscriptServer(rows: Int.random(in: 0...300, using: &random))
        let model = makeModel(server)
        await model.start(sessionId: "session-1", appState: appState)
        var saved: [TranscriptSnapshot] = []

        for _ in 0..<40 {
            switch Int.random(in: 0..<18, using: &random) {
            case 0, 1, 2: await server.append(Int.random(in: 1...90, using: &random))
            case 3, 4: await server.editARow(at: Double.random(in: 0..<1, using: &random))
            case 5: await server.rewind(Int.random(in: 1...30, using: &random))
            case 6: await server.rebuild()
            case 7:
                await server.placeInput(
                    "input-\(Int.random(in: 0..<4, using: &random))",
                    after: Int.random(in: 0...400, using: &random),
                    placement: Bool.random(using: &random) ? "tail" : "anchored",
                    turnState: Bool.random(using: &random) ? "queued" : "active"
                )
            case 8: await server.removeInput("input-\(Int.random(in: 0..<4, using: &random))")
            case 9: await server.fail(next: Int.random(in: 1...3, using: &random))
            case 10: await server.hold()
            case 11: await server.release()
            case 12, 13:
                model.queueAsk(api: server, sessionId: "session-1", wants: TranscriptWants(
                    extend: Bool.random(using: &random) ? Int.random(in: 1...200, using: &random) : 0
                ))
            case 14:
                if let detail = model.detail {
                    saved.append(TranscriptSnapshot(detail: detail, window: model.window))
                }
            case 15:
                model.pauseRealtime()
                await model.start(sessionId: "session-1", appState: appState)
            default:
                guard let copy = saved.randomElement(using: &random) else { continue }
                // Often while an answer for the window it replaces is on its way.
                let late = Bool.random(using: &random)
                if late {
                    await server.hold()
                    model.queueAsk(api: server, sessionId: "session-1", wants: TranscriptWants())
                    for _ in 0..<20 where await server.heldAnswers == 0 { await Task.yield() }
                }
                model.applySnapshot(.init(snapshot: copy, tier: .disk))
                if late {
                    await server.release()
                    for _ in 0..<50 where model.hasPendingAsk { await Task.yield() }
                }
            }
            for _ in 0..<Int.random(in: 0...6, using: &random) { await Task.yield() }
            let held = model.window.rows.map(\.hash)
            let reads = await server.reads
            #expect(held.isEmpty || reads.contains { $0.suffix(held.count).elementsEqual(held) }, "seed \(seed)")
        }

        await server.fail(next: 0)
        await server.release()
        try await model.askTranscript(api: server, sessionId: "session-1")

        let served = await server.transcript.items
        let held = model.window.rows
        #expect(held.map(\.hash) == served.suffix(held.count).map(FixtureTranscript.hash))
        #expect(model.items.map(FixtureTranscript.hash) == held.map(\.hash))
        #expect(model.window.hasOlder == served.dropLast(held.count).contains { !$0.isInputRow })
        #expect(served.isEmpty || !held.isEmpty)
        model.stop()
    }

    private func waitFor(
        _ label: String,
        sourceLocation: SourceLocation = #_sourceLocation,
        _ condition: () async -> Bool
    ) async {
        for _ in 0..<500 {
            if await condition() { return }
            try? await Task.sleep(nanoseconds: 10_000_000)
        }
        Issue.record("Timed out waiting for \(label)", sourceLocation: sourceLocation)
    }
}

private struct SeededRandom: RandomNumberGenerator {
    var state: UInt64

    mutating func next() -> UInt64 {
        state &+= 0x9E37_79B9_7F4A_7C15
        var z = state
        z = (z ^ (z >> 30)) &* 0xBF58_476D_1CE4_E5B9
        z = (z ^ (z >> 27)) &* 0x94D0_49BB_1331_11EB
        return z ^ (z >> 31)
    }
}

/// A session's transcript on a server whose answers can be held (they arrive
/// late, as read when asked) or lost.
private actor TranscriptServer: SessionWorkspaceClient {
    private(set) var transcript: FixtureTranscript
    private(set) var asks: [TranscriptAsk] = []
    /// How many rows each answer carried in full.
    private(set) var rowsSent: [Int] = []
    /// The whole transcript as each ask read it, by hash.
    private(set) var reads: [[String]] = []
    private var nextRow: Int
    private var failures = 0
    private var refusesExtend = false
    private var refusesStart = false
    private var holds = false
    private var held: [CheckedContinuation<Void, Never>] = []
    private let base: SessionWorkspaceResponse

    var heldAnswers: Int { held.count }

    init(rows count: Int, runningCallAt runningCall: Int? = nil) throws {
        base = try TestWorkspaceFactory.make(eventId: 1, content: "seed")
        nextRow = count + 1
        transcript = FixtureTranscript(items: (0..<count).map { offset in
            offset + 1 == runningCall ? Self.call(offset + 1, state: .running) : Self.message(offset + 1)
        })
    }

    // MARK: The session

    func append(_ count: Int) {
        let rows = (nextRow..<(nextRow + count)).map { Self.message($0) }
        nextRow += count
        // A message waiting at the tail stays after every row.
        let at = transcript.items.lastIndex { $0.placement != "tail" }.map { $0 + 1 } ?? 0
        transcript.items.insert(contentsOf: rows, at: at)
    }

    func finishCall(at row: Int) {
        guard let at = transcript.items.firstIndex(where: { $0.id == "event:evt-\(row)" }) else { return }
        transcript.items[at] = Self.call(row, state: .completed)
    }

    func editARow(at fraction: Double) {
        let at = Int(fraction * Double(transcript.items.count))
        guard transcript.items.indices.contains(at), let row = Self.row(transcript.items[at]) else { return }
        transcript.items[at] = Self.message(row, text: "edited \(asks.count) \(nextRow)")
    }

    func rewind(_ count: Int) {
        transcript.items.removeLast(min(count, transcript.items.count))
    }

    func rebuild() {
        transcript.items = transcript.items.map { item in
            Self.row(item).map { Self.message($0, text: "rebuilt \($0)") } ?? item
        }
    }

    func placeInput(_ id: String, after row: Int, placement: String, turnState: String) {
        removeInput(id)
        let input = SessionProjectionItem(
            kind: "input", sessionId: "session-1", timestamp: "2026-05-02T10:00:00Z", event: nil,
            continuedFromSessionId: nil, continuationKind: nil, originLabel: nil,
            parentOriginLabel: nil, parentContinuationKind: nil, branchedFromEventId: nil,
            input: SessionInputReceipt(
                clientRequestId: id, intent: "auto", status: "delivered", createdAt: "2026-05-02T10:00:00Z",
                eventId: nil, text: "ship it", origin: "user", turnState: turnState
            ),
            placement: placement
        )
        let anchor = transcript.items.firstIndex { $0.id == "event:evt-\(row)" }
        let at = placement == "tail" ? transcript.items.count : anchor.map { $0 + 1 } ?? 0
        transcript.items.insert(input, at: at)
    }

    func removeInput(_ id: String) {
        transcript.items.removeAll { $0.id == "input:\(id)" }
    }

    // MARK: The network

    func fail(next count: Int) { failures = count }

    func refuseToOpenFartherBack() { refusesExtend = true }

    func refuseStarts() { refusesStart = true }

    func answerFor(_ sessionId: String) { transcript.sessionId = sessionId }

    func hold() { holds = true }

    func release() {
        holds = false
        let waiting = held
        held.removeAll()
        waiting.forEach { $0.resume() }
    }

    func sessionTranscript(id: String, ask: TranscriptAsk, speculative: Bool) async throws -> TranscriptAnswer {
        asks.append(ask)
        if refusesStart, ask.start != nil {
            throw LonghouseAPIError.httpRejected(status: 422, message: "invalid cursor")
        }
        reads.append(transcript.items.map(FixtureTranscript.hash))
        var read = ask
        if refusesExtend { read.extend = nil }
        let answer = transcript.answer(read, session: base.session)
        let lost = failures > 0
        if lost { failures -= 1 }
        if holds { await withCheckedContinuation { held.append($0) } }
        if lost { throw URLError(.networkConnectionLost) }
        rowsSent.append(answer.rows.count { if case .row = $0 { true } else { false } })
        return answer
    }

    func sessionDetail(id: String) async throws -> SessionDetail { base.session }

    func sessionWorkspace(id: String, limit: Int, branchMode: String) async throws -> SessionWorkspaceResponse { base }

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

    // MARK: Rows

    private static func row(_ item: SessionProjectionItem) -> Int? {
        item.event.flatMap { Int($0.id.dropFirst("evt-".count)) }
    }

    static func message(_ index: Int, text: String? = nil) -> SessionProjectionItem {
        item(index, role: index.isMultiple(of: 2) ? "user" : "assistant", content: text ?? "message \(index)")
    }

    static func call(_ index: Int, state: ToolCallState) -> SessionProjectionItem {
        item(index, role: "tool", content: nil, toolCallId: "call-\(index)", state: state)
    }

    private static func item(
        _ index: Int,
        role: String,
        content: String?,
        toolCallId: String? = nil,
        state: ToolCallState? = nil
    ) -> SessionProjectionItem {
        let event = SessionEvent(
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
            cursor: "c\(index)"
        )
        return SessionProjectionItem(
            kind: "event", sessionId: "session-1", timestamp: event.timestamp, event: event,
            continuedFromSessionId: nil, continuationKind: nil, originLabel: nil,
            parentOriginLabel: nil, parentContinuationKind: nil, branchedFromEventId: nil
        )
    }
}

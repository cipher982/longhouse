import Foundation
import Testing

@testable import Longhouse

@MainActor
struct SessionInputReconciliationTests {
    private func input(
        _ requestId: String,
        phase: SubmittedInputPhase = .sent,
        serverInputId: Int? = nil,
        turnId: String? = nil,
        createdAt: Date = Date(timeIntervalSince1970: 1_000)
    ) -> SubmittedInput {
        SubmittedInput(
            id: requestId,
            clientRequestId: requestId,
            text: "ship it",
            intent: "auto",
            phase: phase,
            serverInputId: serverInputId,
            turnId: turnId,
            lastError: nil,
            createdAt: createdAt
        )
    }

    private func receipt(_ requestId: String, eventId: String?) -> SessionInputReceipt {
        SessionInputReceipt(clientRequestId: requestId, intent: "auto", status: "delivered", createdAt: nil, eventId: eventId)
    }

    private func userEvent(id: String, origin: SessionInputOrigin?, text: String = "ship it") -> SessionEvent {
        SessionEvent(
            id: id,
            role: "user",
            contentText: text,
            toolName: nil,
            toolInputJSON: nil,
            toolOutputText: nil,
            toolCallId: nil,
            toolCallState: nil,
            timestamp: "2026-09-01T12:00:00Z",
            inActiveContext: true,
            isHeadBranch: true,
            inputOrigin: origin,
            cursor: id
        )
    }

    @Test
    func linkedReceiptResolvesSendEvenWhenEchoIsOffThePage() {
        let older = userEvent("older", text: "earlier", at: "2026-10-08T04:00:00Z")
        let offPage = served("req-1", text: "from yesterday", at: "2026-10-07T23:00:00Z", eventId: "echo-1")
        let resolved = SessionViewModel.resolvedSubmittedInputIds(
            submittedInputs: [input("req-1"), input("req-2")],
            events: [older],
            receipts: [offPage, receipt("req-2", eventId: nil)]
        )
        #expect(resolved == ["req-1"])
    }

    @Test
    func linkedSteerInsideAToolCallTailWithNoUserRowKeepsItsRow() {
        // The window holds only tool events, so its start has to come from
        // them. The steer is newer than that start and its echo is not loaded.
        let tool = assistantEvent("tool-1", at: "2026-10-08T04:10:00Z")
        let steer = served("steer", text: "voice never worked", at: "2026-10-08T04:28:41Z", intent: "steer", eventId: "steer-echo")
        let resolved = SessionViewModel.resolvedSubmittedInputIds(
            submittedInputs: [input("steer")],
            events: [tool],
            receipts: [steer]
        )
        #expect(resolved.isEmpty)
    }

    @Test
    func linkedEchoOlderThanAToolOnlyWindowResolves() {
        let tool = assistantEvent("tool-1", at: "2026-10-08T04:10:00Z")
        let oldEcho = served("old", text: "earlier", at: "2026-10-08T04:00:00Z", eventId: "old-echo")
        let resolved = SessionViewModel.resolvedSubmittedInputIds(
            submittedInputs: [input("old")],
            events: [tool],
            receipts: [oldEcho]
        )
        #expect(resolved == ["old"])
    }

    @Test
    func linkedSteerKeepsItsRowWhenNoUserRowIsLoadedYet() {
        // A long tool-call tail can load with no user row at all. Nothing is
        // known about the window then, so the steer's echo may still be coming.
        let steer = served("steer", text: "voice never worked", at: "2026-10-08T04:28:41Z", intent: "steer", eventId: "steer-echo")
        let resolved = SessionViewModel.resolvedSubmittedInputIds(
            submittedInputs: [input("steer")],
            events: [],
            receipts: [steer]
        )
        #expect(resolved.isEmpty)
    }

    @Test
    func linkedReceiptWithUnreadableTimeKeepsItsRow() {
        // Placement needs a readable time, so a row whose receipt cannot be
        // placed must not be dropped either.
        let unreadable = served("unreadable", text: "no time", at: "not-a-date", eventId: "echo-unreadable")
        let resolved = SessionViewModel.resolvedSubmittedInputIds(
            submittedInputs: [input("unreadable")],
            events: [userEvent("older", text: "earlier", at: "2026-10-08T04:00:00Z")],
            receipts: [unreadable]
        )
        #expect(resolved.isEmpty)
    }

    @Test
    func linkedSteerWhoseEchoIsNotYetLoadedKeepsItsRow() {
        // Mid-turn steer: the server linked its echo, but the echo is newer
        // than the loaded window and not in it yet. Dropping the row here is
        // the bug that made a follow-up vanish during tool calls.
        let older = userEvent("older", text: "earlier", at: "2026-10-08T04:00:00Z")
        let steer = served("steer", text: "voice never worked", at: "2026-10-08T04:28:41Z", intent: "steer", eventId: "steer-echo", turnState: "active")
        let resolved = SessionViewModel.resolvedSubmittedInputIds(
            submittedInputs: [input("steer")],
            events: [older],
            receipts: [steer]
        )
        #expect(resolved.isEmpty)
        #expect(!UnrecordedInputs.transcriptShows(steer, loaded: LoadedTranscript(events: [older])))
    }

    @Test
    func linkedSteerResolvesExactlyOnceWhenItsEchoLoads() {
        // Settled delivery, so a missing shown-check would place a second row.
        let steerEcho = userEvent("steer-echo", text: "voice never worked", at: "2026-10-08T04:28:42Z")
        let steer = served("steer", text: "voice never worked", at: "2026-10-08T04:28:41Z", intent: "steer", eventId: "steer-echo")
        let resolved = SessionViewModel.resolvedSubmittedInputIds(
            submittedInputs: [input("steer")],
            events: [steerEcho],
            receipts: [steer]
        )
        #expect(resolved == ["steer"])
        let placed = UnrecordedInputs.placedInputs(receipts: [steer], loaded: LoadedTranscript(events: [steerEcho]), excluding: [])
        #expect(placed.isEmpty)
    }

    @Test
    func linkedEchoOlderThanTheLoadedWindowStaysSettled() {
        let older = userEvent("older", text: "earlier", at: "2026-10-08T04:00:00Z")
        let oldEcho = served("old", text: "from yesterday", at: "2026-10-07T23:00:00Z", eventId: "old-echo")
        let resolved = SessionViewModel.resolvedSubmittedInputIds(
            submittedInputs: [input("old")],
            events: [older],
            receipts: [oldEcho]
        )
        #expect(resolved == ["old"])
    }

    @Test
    func activeConsoleReceiptResolvesOnceItsEchoIsLinked() {
        let resolved = SessionViewModel.resolvedSubmittedInputIds(
            submittedInputs: [input("req-1", phase: .working, turnId: "turn-1")],
            events: [userEvent("echo-1", text: "ship it", at: "2026-10-08T04:00:00Z")],
            receipts: [receipt("req-1", eventId: "echo-1")]
        )
        #expect(resolved == ["req-1"])
    }

    @Test
    func queuedConsoleTurnKeepsItsRowUntilItStarts() {
        let resolved = SessionViewModel.resolvedSubmittedInputIds(
            submittedInputs: [input("req-1", phase: .queued, turnId: "turn-1")],
            events: [],
            receipts: [receipt("req-1", eventId: "echo-1")]
        )
        #expect(resolved.isEmpty)
    }

    @Test
    func noAnswerInputResolvesWhenLinkedEchoIsBehindLoadedWindow() {
        let laterEvent = assistantEvent("later-1", at: "2026-10-08T04:10:00Z")
        let linkedOffPage = served(
            "req-1",
            text: "from hours ago",
            at: "2026-10-07T23:00:00Z",
            eventId: "echo-1",
            turnState: "active"
        )
        let resolved = SessionViewModel.resolvedSubmittedInputIds(
            submittedInputs: [input("req-1", phase: .noAnswer, turnId: "turn-1")],
            events: [laterEvent],
            receipts: [linkedOffPage]
        )
        #expect(resolved == ["req-1"])
    }

    @Test
    func linkedEventIdOnSubmittedInputResolvesWithoutServedReceiptList() {
        let laterEvent = assistantEvent("later-1", at: "2026-10-08T04:10:00Z")
        var linked = input("req-1", phase: .sent, turnId: "turn-1")
        linked.linkedEventId = "echo-1"
        linked.linkedEventAt = LonghouseDateParser.parse("2026-10-07T23:00:00Z")
        let resolved = SessionViewModel.resolvedSubmittedInputIds(
            submittedInputs: [linked],
            events: [laterEvent],
            receipts: []
        )
        #expect(resolved == ["req-1"])
    }

    @Test
    func stampedEventResolvesSendWithoutReceipt() {
        let origin = SessionInputOrigin(authoredVia: .longhouse, sessionInputId: nil, clientRequestId: "req-1")
        let resolved = SessionViewModel.resolvedSubmittedInputIds(
            submittedInputs: [input("req-1")],
            events: [userEvent(id: "echo-1", origin: origin)],
            receipts: []
        )
        #expect(resolved == ["req-1"])
    }

    @Test
    func identicalTextWithoutIdentityNeverResolves() {
        let resolved = SessionViewModel.resolvedSubmittedInputIds(
            submittedInputs: [input("req-1")],
            events: [userEvent(id: "echo-1", origin: nil), userEvent(id: "echo-2", origin: nil)],
            receipts: [receipt("req-9", eventId: "echo-1")]
        )
        #expect(resolved.isEmpty)
    }

    /// The receipt exactly as the server serves it on session detail and on
    /// `/inputs` (the Rust test
    /// `every_reader_serves_one_receipt_shape_and_a_waiting_message_is_not_an_error`
    /// pins that shape). Before they shared one projection the phone decoded raw
    /// rows: `durable_event_id` never reached `eventId`, so it fell back to
    /// matching text, and the detail route dropped the stored error, so
    /// "Waiting for cube" depended on which read landed last.
    @Test
    func theServedReceiptLinksItsEventAndSaysWhenItWaitsForTheMachine() throws {
        let linkedJSON = Data(#"""
        {"id": null, "live_input_id": "r-1", "client_request_id": "crid-1", "durable_event_id": "user-11",
         "event_at": "2026-12-16T02:36:47Z", "text": "fix the login test", "origin": "user", "intent": "auto",
         "status": "delivered", "disposition": "accepted", "delivery_status": "delivered", "last_error": null,
         "last_error_code": null, "last_error_retryable": false, "last_error_message": null,
         "waiting_for_machine": false, "created_at": "2026-12-16T02:36:46Z", "attachments": [],
         "turn": {"turn_id": "t-1", "receipt_id": "r-1", "run_id": "run-1", "state": "completed", "origin": "user", "is_fresh": true}}
        """#.utf8)
        let waitingJSON = Data(#"""
        {"id": null, "live_input_id": "r-2", "client_request_id": "crid-2", "durable_event_id": null,
         "event_at": null, "text": "fix the login test", "origin": "user", "intent": "auto",
         "status": "delivering", "disposition": "accepted", "delivery_status": "delivering", "last_error": null,
         "last_error_code": null, "last_error_retryable": false, "last_error_message": null,
         "waiting_for_machine": true, "created_at": "2026-12-16T02:36:46Z", "attachments": [],
         "turn": {"turn_id": "t-2", "receipt_id": "r-2", "run_id": "run-2", "state": "starting", "origin": "user", "is_fresh": true}}
        """#.utf8)
        // Session detail decodes through the generated type; workspace and
        // mobile-tail decode the receipt directly. Both read the same receipt.
        let linked = try JSONDecoder.snakeCase.decode(APIQueuedInputSummary.self, from: linkedJSON).sessionInputReceipt
        #expect(try JSONDecoder.snakeCase.decode(SessionInputReceipt.self, from: linkedJSON) == linked)
        #expect(linked.eventId == "user-11")
        #expect(linked.eventAt == "2026-12-16T02:36:47Z")
        #expect(linked.turnState == "completed")
        #expect(!linked.waitingForMachine)

        let waiting = try JSONDecoder.snakeCase.decode(APIQueuedInputSummary.self, from: waitingJSON).sessionInputReceipt
        #expect(try JSONDecoder.snakeCase.decode(SessionInputReceipt.self, from: waitingJSON) == waiting)
        #expect(waiting.waitingForMachine)
        #expect(waiting.turnState == "starting")
        #expect(!waiting.startsProvider)

        // A cached copy round-trips.
        let cached = try JSONDecoder.snakeCase.decode(SessionInputReceipt.self, from: JSONEncoder().encode(waiting))
        #expect(cached == waiting)
    }

    /// Another device's message shows here as it does there: waiting for the
    /// session's machine by name, or starting the agent once that machine has it.
    @Test
    func anotherDevicesMessageSaysItWaitsOrStartsAsItWouldThere() {
        let loaded = LoadedTranscript(events: [assistantEvent("reply", at: "2026-12-16T02:30:00Z")])
        let waitingReceipt = SessionInputReceipt(
            clientRequestId: "web-1", intent: "auto", status: "delivering",
            createdAt: "2026-12-16T02:36:46Z", eventId: nil, text: "fix the login test",
            origin: "user", turnState: "starting", waitingForMachine: true
        )
        let waiting = UnrecordedInputs.placedInputs(
            receipts: [waitingReceipt], loaded: loaded, excluding: [], machineName: "cube"
        )
        #expect(waiting.map(\.waitingForMachine) == ["cube"])
        #expect(waiting.allSatisfy { !$0.startsProvider })
        #expect(!waitingReceipt.startsProvider)

        let startingReceipt = SessionInputReceipt(
            clientRequestId: "web-2", intent: "auto", status: "delivering",
            createdAt: "2026-12-16T02:36:46Z", eventId: nil, text: "fix the login test",
            origin: "user", turnState: "active"
        )
        let starting = UnrecordedInputs.placedInputs(
            receipts: [startingReceipt], loaded: loaded, excluding: [], machineName: "cube"
        )
        #expect(starting.map(\.waitingForMachine) == [nil])
        #expect(starting.allSatisfy { $0.startsProvider })
        #expect(startingReceipt.startsProvider)

        let steer = SessionInputReceipt(
            clientRequestId: "web-3", intent: "steer", status: "delivering",
            createdAt: "2026-12-16T02:36:46Z", eventId: nil, text: "and the iOS path",
            origin: "user", turnState: "active"
        )
        #expect(!steer.startsProvider)
    }

    private func served(
        _ requestId: String,
        text: String = "ship it",
        at createdAt: String,
        intent: String = "auto",
        eventId: String? = nil,
        origin: String = "user",
        turnState: String? = "completed",
        turnStartedAt: String? = nil,
        transcriptStartedAt: String? = nil
    ) -> SessionInputReceipt {
        SessionInputReceipt(
            clientRequestId: requestId,
            intent: intent,
            status: "delivered",
            createdAt: createdAt,
            eventId: eventId,
            text: text,
            origin: origin,
            turnState: turnState,
            turnStartedAt: turnStartedAt,
            turnTranscriptStartedAt: transcriptStartedAt
        )
    }

    private func assistantEvent(_ id: String, at timestamp: String) -> SessionEvent {
        SessionEvent(
            id: id,
            role: "assistant",
            contentText: nil,
            toolName: "bash",
            toolInputJSON: nil,
            toolOutputText: "ok",
            toolCallId: "call-\(id)",
            toolCallState: nil,
            timestamp: timestamp,
            inActiveContext: true,
            isHeadBranch: true,
            inputOrigin: nil,
            cursor: id
        )
    }

    private func userEvent(_ id: String, text: String, at timestamp: String) -> SessionEvent {
        SessionEvent(
            id: id,
            role: "user",
            contentText: text,
            toolName: nil,
            toolInputJSON: nil,
            toolOutputText: nil,
            toolCallId: nil,
            toolCallState: nil,
            timestamp: timestamp,
            inActiveContext: true,
            isHeadBranch: true,
            inputOrigin: nil,
            cursor: id
        )
    }

    /// Bug C: a send that settled without a transcript row hands this phone's
    /// "Sent" row over to the served receipt; a lost or running one keeps it.
    @Test
    func settledSendWithoutTranscriptRowHandsOverToItsReceipt() {
        let resolved = SessionViewModel.resolvedSubmittedInputIds(
            submittedInputs: [input("done"), input("lost", phase: .failed), input("running", phase: .working, turnId: "t")],
            events: [],
            receipts: [
                served("done", at: "2026-10-07T00:46:24Z"),
                served("lost", at: "2026-10-07T13:17:33Z", turnState: "failed"),
                served("running", at: "2026-10-07T15:01:28Z", turnState: "active"),
            ]
        )
        #expect(resolved == ["done"])
    }

    /// Bug C's lost 13:17 send and its 15:01 resend share text. A row the
    /// server did not link stands for neither: words never tie a row to a send.
    @Test
    func sameWordsNeverTieARowToASend() {
        let loaded = LoadedTranscript(events: [userEvent("e1", text: "keep pushing", at: "2026-10-07T15:01:30Z")])
        #expect(!UnrecordedInputs.transcriptShows(served("ios-lost", text: "keep pushing", at: "2026-10-07T13:17:33Z"), loaded: loaded))
        #expect(!UnrecordedInputs.transcriptShows(served("web-resend", text: "keep pushing", at: "2026-10-07T15:01:28Z"), loaded: loaded))
    }

    /// David's report 2026-12-08: a steer sent while the last reply was being
    /// written. Claude read it at its Stop hook, after the reply was saved, so
    /// its row is newer than the reply. Until the page reads that row the send
    /// waits at the tail, below the reply; then the row replaces it.
    @Test
    func stopHookSteerWaitsAtTheTailUntilItsEventIsRead() {
        let reply = assistantEvent("reply", at: "2026-12-08T14:43:20Z")
        let steer = SessionInputReceipt(
            clientRequestId: "steer", intent: "steer", status: "delivered",
            createdAt: "2026-12-08T14:43:18Z", eventId: "steer-echo", eventAt: "2026-12-08T14:43:21Z",
            text: "also check the iOS path", origin: "user", turnState: nil
        )
        let before = LoadedTranscript(events: [reply])
        let waiting = UnrecordedInputs.placedInputs(receipts: [steer], loaded: before, excluding: [])
        #expect(waiting.map(\.clientRequestId) == ["steer"])
        #expect(waiting.allSatisfy { !$0.placedAtSendTime })
        #expect(SessionViewModel.resolvedSubmittedInputIds(submittedInputs: [input("steer")], events: [reply], receipts: [steer]).isEmpty)

        let echo = userEvent("steer-echo", text: "also check the iOS path", at: "2026-12-08T14:43:21Z")
        #expect(UnrecordedInputs.placedInputs(receipts: [steer], loaded: LoadedTranscript(events: [reply, echo]), excluding: []).isEmpty)
        #expect(SessionViewModel.resolvedSubmittedInputIds(submittedInputs: [input("steer")], events: [reply, echo], receipts: [steer]) == ["steer"])
    }

    /// The same report, before Claude has written the steer's row: delivered
    /// (queued for the Stop hook), not linked, the reply already loaded. While
    /// the session runs it waits at the tail; once the session stops, or a
    /// newer user row starts another turn, it stands at its send time.
    @Test
    func unlinkedSteerWaitsAtTheTailWhileItsTurnRuns() {
        let start = userEvent("start", text: "build it", at: "2026-12-08T14:40:00Z")
        let reply = assistantEvent("reply", at: "2026-12-08T14:43:20Z")
        let steer = served("steer", text: "also check the iOS path", at: "2026-12-08T14:43:18Z", intent: "steer", turnState: nil)
        let loaded = LoadedTranscript(events: [start, reply])
        let running = UnrecordedInputs.placedInputs(receipts: [steer], loaded: loaded, excluding: [], sessionRunning: true)
        #expect(running.map(\.placedAtSendTime) == [false])
        let stopped = UnrecordedInputs.placedInputs(receipts: [steer], loaded: loaded, excluding: [], sessionRunning: false)
        #expect(stopped.map(\.placedAtSendTime) == [true])
        let next = LoadedTranscript(events: [start, reply, userEvent("next", text: "next", at: "2026-12-08T14:50:00Z")])
        let nextTurn = UnrecordedInputs.placedInputs(receipts: [steer], loaded: next, excluding: [], sessionRunning: true)
        #expect(nextTurn.map(\.placedAtSendTime) == [true])
        let send = served("send", text: "updates?", at: "2026-12-08T14:43:18Z", turnState: nil)
        #expect(UnrecordedInputs.placedInputs(receipts: [send], loaded: loaded, excluding: [], sessionRunning: true).map(\.placedAtSendTime) == [true])
    }

    /// A running Console turn's send whose reply is already saved stands at the
    /// turn's start, not beneath the rows its own turn wrote. A send queued
    /// behind an earlier turn stands where its turn actually began.
    @Test
    func runningConsoleTurnSendStandsAtItsTurnStartAboveSavedRows() {
        let reply = assistantEvent("reply", at: "2026-12-16T04:36:00Z")
        let loaded = LoadedTranscript(events: [reply])
        let startedAt = LonghouseDateParser.parse("2026-12-16T04:35:53Z")
        let goal = served(
            "web-goal", text: "/goal audit and test", at: "2026-12-16T04:35:53Z",
            turnState: "active", turnStartedAt: "2026-12-16T04:35:53Z"
        )
        let placed = UnrecordedInputs.placedInputs(
            receipts: [goal], loaded: loaded, excluding: []
        )
        #expect(placed.map(\.placedAtSendTime) == [true])
        #expect(placed.first?.placedAt == startedAt)

        let queued = served(
            "web-queued", text: "/goal after this turn", at: "2026-12-16T04:30:00Z",
            turnState: "active", turnStartedAt: "2026-12-16T04:37:00Z"
        )
        let laterTurnStart = LonghouseDateParser.parse("2026-12-16T04:37:00Z")
        let laterReply = LoadedTranscript(events: [assistantEvent("reply-2", at: "2026-12-16T04:38:00Z")])
        let placedQueued = UnrecordedInputs.placedInputs(
            receipts: [queued], loaded: laterReply, excluding: []
        )
        #expect(placedQueued.map(\.placedAtSendTime) == [true])
        #expect(placedQueued.first?.placedAt == laterTurnStart)

        let steer = served(
            "web-steer", text: "also check the fixtures", at: "2026-12-16T04:35:53Z",
            intent: "steer", turnState: "active", turnStartedAt: "2026-12-16T04:35:53Z"
        )
        let steered = UnrecordedInputs.placedInputs(
            receipts: [steer], loaded: loaded, excluding: []
        )
        #expect(steered.map(\.placedAtSendTime) == [false])

        let settled = served(
            "web-goal-done", text: "/goal finished", at: "2026-12-16T04:30:00Z",
            turnState: "completed", turnStartedAt: "2026-12-16T04:40:00Z"
        )
        let settledRunStart = LonghouseDateParser.parse("2026-12-16T04:40:00Z")
        let settledReply = LoadedTranscript(events: [assistantEvent("reply-3", at: "2026-12-16T04:45:00Z")])
        let placedSettled = UnrecordedInputs.placedInputs(
            receipts: [settled], loaded: settledReply, excluding: []
        )
        #expect(placedSettled.map(\.placedAtSendTime) == [true])
        #expect(placedSettled.first?.placedAt == settledRunStart)

        // The machine's clock is the one transcript rows carry: a server run
        // start 17s ahead must not put the send under its own reply.
        let skewed = served(
            "web-skewed", text: "/goal skewed", at: "2026-12-16T04:36:10Z",
            turnState: "active", turnStartedAt: "2026-12-16T04:36:10Z",
            transcriptStartedAt: "2026-12-16T04:35:53Z"
        )
        let skewedStart = LonghouseDateParser.parse("2026-12-16T04:35:53Z")
        let placedSkewed = UnrecordedInputs.placedInputs(
            receipts: [skewed], loaded: loaded, excluding: []
        )
        #expect(placedSkewed.map(\.placedAtSendTime) == [true])
        #expect(placedSkewed.first?.placedAt == skewedStart)
    }

    @Test
    func receiptDecodesItsTurnStart() throws {
        let data = try #require(
            """
            {"client_request_id":"web-1","intent":"auto","status":"delivered","created_at":"2026-12-16T04:30:00Z","turn":{"state":"active","started_at":"2026-12-16T04:40:00Z","transcript_started_at":"2026-12-16T04:39:59Z"}}
            """.data(using: .utf8)
        )
        let receipt = try JSONDecoder.snakeCase.decode(SessionInputReceipt.self, from: data)
        #expect(receipt.turnState == "active")
        #expect(receipt.turnStartedAt == "2026-12-16T04:40:00Z")
        #expect(receipt.turnTranscriptStartedAt == "2026-12-16T04:39:59Z")
        #expect(receipt.placementTurnStartedAt == "2026-12-16T04:39:59Z")
    }

    @Test
    func ownRunningConsoleSendStandsAtItsTurnStartAboveSavedRows() {
        let sentAt = LonghouseDateParser.parse("2026-12-16T04:35:53Z")!
        var own = input("own", phase: .working, turnId: "turn-1", createdAt: sentAt)
        own.turnStartedAt = sentAt
        let loaded = LoadedTranscript(events: [assistantEvent("reply", at: "2026-12-16T04:36:00Z")])
        let placed = UnrecordedInputs.placeOwnInput(own, loaded: loaded)
        #expect(placed.placedAtSendTime)
        #expect(placed.placedAt == sentAt)

        let beforeReply = LoadedTranscript(events: [])
        #expect(!UnrecordedInputs.placeOwnInput(own, loaded: beforeReply).placedAtSendTime)

        var settledOwn = own
        settledOwn.phase = .sent
        let placedSettledOwn = UnrecordedInputs.placeOwnInput(settledOwn, loaded: loaded)
        #expect(placedSettledOwn.placedAtSendTime)
        #expect(placedSettledOwn.placedAt == sentAt)

        // The phone clock runs ahead of the machine: the transcript clock's
        // turn start still places the row above its reply.
        let phoneAt = LonghouseDateParser.parse("2026-12-16T04:36:10Z")!
        let transcriptStart = LonghouseDateParser.parse("2026-12-16T04:35:53Z")!
        var skewedOwn = input("own-skew", phase: .working, turnId: "turn-2", createdAt: phoneAt)
        skewedOwn.turnStartedAt = phoneAt
        skewedOwn.turnTranscriptStartedAt = transcriptStart
        let placedSkewed = UnrecordedInputs.placeOwnInput(skewedOwn, loaded: loaded)
        #expect(placedSkewed.placedAtSendTime)
        #expect(placedSkewed.placedAt == transcriptStart)
    }

    /// A delivered send with no event stands at its send time only once the
    /// page has read past it; before that its event may still come.
    @Test
    func unrecordedSendIsPlacedByTimeOnlyOnceThePageReadsPastIt() {
        let send = served("late", text: "updates?", at: "2026-10-07T00:46:24Z", turnState: nil)
        let older = LoadedTranscript(events: [userEvent("e0", text: "earlier", at: "2026-10-07T00:40:00Z")])
        #expect(UnrecordedInputs.placedInputs(receipts: [send], loaded: older, excluding: []).map(\.placedAtSendTime) == [false])
        let newer = LoadedTranscript(events: [userEvent("e9", text: "later", at: "2026-10-07T00:50:00Z")])
        #expect(UnrecordedInputs.placedInputs(receipts: [send], loaded: newer, excluding: []).map(\.placedAtSendTime) == [true])
    }

    @Test
    func servedReceiptsTheTranscriptLacksArePlacedOnce() {
        let placed = UnrecordedInputs.placedInputs(
            receipts: [
                served("ios-steer", text: "TLDR please", at: "2026-10-07T04:35:20Z", intent: "steer", turnState: nil),
                served("ios-lost", text: "keep pushing", at: "2026-10-07T13:17:33Z", turnState: "failed"),
                served("web-linked", text: "linked", at: "2026-10-07T03:37:05Z", eventId: "evt-1"),
                served("ios-echoed", text: "echoed", at: "2026-10-07T05:18:54Z", eventId: "e1"),
                served("ios-mine", text: "mine", at: "2026-10-07T06:00:00Z"),
                served("ios-running", text: "running", at: "2026-10-07T07:00:00Z", turnState: "active"),
            ],
            loaded: LoadedTranscript(events: [userEvent("e1", text: "echoed", at: "2026-10-07T05:18:56Z")]),
            excluding: ["ios-mine"]
        )
        // A send whose Console turn still runs waits at the tail, not at its time.
        #expect(placed.map(\.clientRequestId) == ["ios-steer", "ios-lost", "ios-running"])
        #expect(placed.map(\.phase) == [.sent, .failed, .working])
        #expect(placed.map(\.placedAtSendTime) == [true, true, false])
    }

    /// The real-reply proof of 2026-12-09: another client started an OMP
    /// Console turn. OMP writes a new session's transcript only when its first
    /// turn ends, so while the reply streamed the prompt was only a served
    /// receipt (delivered, turn active, no event), and the phone showed the
    /// reply under no prompt at all. It stays at the tail, where the overlay
    /// puts a working send: above the live reply.
    @Test
    func anotherClientsPromptStaysVisibleWhileItsConsoleTurnStreams() {
        let prompt = served("web-send", text: "PROOFSTART please answer at length", at: "2026-12-09T23:25:46Z", turnState: "active")
        let empty = LoadedTranscript(events: [])
        let running = UnrecordedInputs.placedInputs(receipts: [prompt], loaded: empty, excluding: [], sessionRunning: true)
        #expect(running.map(\.clientRequestId) == ["web-send"])
        #expect(running.map(\.text) == ["PROOFSTART please answer at length"])
        #expect(running.map(\.phase) == [.working])
        #expect(running.allSatisfy { !$0.placedAtSendTime })
        let overlay = WebTranscriptView.overlayRows(projectionItems: [], submittedInputs: running)
        #expect(overlay.map(\.phase) == ["working"])
        // The phone that sent it draws its own row.
        #expect(UnrecordedInputs.placedInputs(receipts: [prompt], loaded: empty, excluding: ["web-send"]).isEmpty)
        // Another sender's queued turn is the queue line's, not a bubble.
        let queued = served("web-queued", text: "after that", at: "2026-12-09T23:25:50Z", turnState: "queued")
        #expect(UnrecordedInputs.placedInputs(receipts: [queued], loaded: empty, excluding: []).isEmpty)
        // When the turn ends OMP writes the prompt; its linked row replaces the receipt.
        let linked = served("web-send", text: "PROOFSTART please answer at length", at: "2026-12-09T23:25:46Z", eventId: "echo", turnState: "completed")
        let written = LoadedTranscript(events: [userEvent("echo", text: "PROOFSTART please answer at length", at: "2026-12-09T23:25:46Z")])
        #expect(UnrecordedInputs.placedInputs(receipts: [linked], loaded: written, excluding: []).isEmpty)
    }



    @Test
    func backgroundReceiptOutsideLoadedPageWaitsForOlderHistory() {
        let receipts = [
            served("wake:old", text: "Old task finished", at: "2026-10-08T03:00:00Z", origin: "wake"),
            served("wake:loaded", text: "Recent task finished", at: "2026-10-08T04:10:00Z", origin: "wake"),
        ]
        let placed = UnrecordedInputs.placedInputs(
            receipts: receipts, loaded: LoadedTranscript(events: []), excluding: [],
            loadedFrom: LonghouseDateParser.parse("2026-10-08T04:00:00Z")
        )
        #expect(placed.map(\.clientRequestId) == ["wake:loaded"])
        let all = UnrecordedInputs.placedInputs(receipts: receipts, loaded: LoadedTranscript(events: []), excluding: [])
        #expect(Set(all.map(\.clientRequestId)) == ["wake:old", "wake:loaded"])
    }


    private func notification(_ id: String, text: String, at timestamp: String) -> SessionEvent {
        SessionEvent(
            id: id, role: "system", contentText: text, interactionKind: "provider_notification",
            toolName: nil, toolInputJSON: nil, toolOutputText: nil,
            toolCallId: nil, toolCallState: nil, timestamp: timestamp,
            inActiveContext: true, isHeadBranch: true, inputOrigin: nil
        )
    }



    @Test
    func wrappedAndEngineCappedSummariesKeepOneNativeResult() {
        // The server folds whitespace in the native row; the receipt keeps the raw newline.
        let wrapped = "Background command \"Run checks\"\n  completed (exit code 0)"
        let wrappedEvent = notification("native-wrapped", text: "Background command \"Run checks\" completed (exit code 0)", at: "2026-10-08T04:10:00Z")
        let wrappedInputs = UnrecordedInputs.placedInputs(
            receipts: [served("wake:wrapped", text: "Background task finished: \(wrapped)", at: "2026-10-08T04:10:01Z", origin: "wake")],
            loaded: LoadedTranscript(events: []), notificationEvents: [wrappedEvent], excluding: []
        )
        #expect(wrappedInputs.isEmpty)
        // The engine keeps 180 scalars of a Claude task summary.
        let full = String(repeating: "y", count: 200) + " done"
        let capped = String(full.unicodeScalars.prefix(180))
        let cappedEvent = notification("native-capped", text: full, at: "2026-10-08T04:10:00Z")
        let cappedInputs = UnrecordedInputs.placedInputs(
            receipts: [served("wake:capped", text: "Background agent finished: " + capped, at: "2026-10-08T04:10:01Z", origin: "wake")],
            loaded: LoadedTranscript(events: []), notificationEvents: [cappedEvent], excluding: []
        )
        #expect(cappedInputs.isEmpty)
    }

    @Test
    func anUncappedSummaryNeverMatchesALongerNativeResultByPrefix() {
        let event = notification("native", text: "Run checks and deploy", at: "2026-10-08T04:10:00Z")
        let inputs = UnrecordedInputs.placedInputs(
            receipts: [served("wake:short", text: "Background task finished: Run checks", at: "2026-10-08T04:10:01Z", origin: "wake")],
            loaded: LoadedTranscript(events: []), notificationEvents: [event], excluding: []
        )
        #expect(inputs.map(\.clientRequestId) == ["wake:short"])
    }


    @Test
    func ambiguousOrOutOfWindowCompletionsNeverEraseWakeEvidence() {
        let body = "Repeated command completed"
        let receipts = [
            served("wake:one", text: "Background task finished: \(body)", at: "2026-10-08T04:10:01Z", origin: "wake"),
            served("wake:two", text: "Background task finished: \(body)", at: "2026-10-08T04:10:02Z", origin: "wake"),
        ]
        let oneNotice = [notification("native", text: body, at: "2026-10-08T04:10:00Z")]
        let ambiguousReceipts = UnrecordedInputs.placedInputs(
            receipts: receipts, loaded: LoadedTranscript(events: []), notificationEvents: oneNotice, excluding: []
        )
        #expect(ambiguousReceipts.map(\.clientRequestId) == ["wake:one", "wake:two"])
        let ambiguousEvents = UnrecordedInputs.placedInputs(
            receipts: [receipts[1]], loaded: LoadedTranscript(events: []),
            notificationEvents: oneNotice + [notification("native-again", text: body, at: "2026-10-08T04:10:01Z")],
            excluding: []
        )
        #expect(ambiguousEvents.map(\.clientRequestId) == ["wake:two"])
        let outsideWindow = UnrecordedInputs.placedInputs(
            receipts: [served("wake:late", text: "Background task finished: \(body)", at: "2026-10-08T04:10:05.001Z", origin: "wake")],
            loaded: LoadedTranscript(events: []), notificationEvents: oneNotice, excluding: []
        )
        #expect(outsideWindow.map(\.clientRequestId) == ["wake:late"])
    }

    @Test
    func decisionRowsStayUntilTheirOwnPathClearsThem() {
        let resolved = SessionViewModel.resolvedSubmittedInputIds(
            submittedInputs: [input("req-1", phase: .needsUserDecision)],
            events: [],
            receipts: [receipt("req-1", eventId: "echo-1")]
        )
        #expect(resolved.isEmpty)
    }

    @Test
    func pendingIntentRoundTripsModelAndAttachmentBytesAndIsAccountScoped() {
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("lh-pending-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = PendingInputStore(directory: directory)
        let intent = PendingInputIntent(
            clientRequestId: "ios-request-1",
            serverURL: "https://tenant.example",
            authGeneration: "login-1",
            sessionId: "session-1",
            text: "keep this",
            intent: "auto",
            model: "model-at-send",
            attachments: [
                PendingInputIntent.Attachment(
                    id: UUID(),
                    filename: "note.txt",
                    data: Data("attachment bytes".utf8),
                    mimeType: "text/plain"
                ),
            ],
            createdAt: Date(timeIntervalSince1970: 1_000)
        )

        #expect(store.save(intent))
        let loaded = store.load(
            serverURL: "https://tenant.example/",
            sessionId: "session-1",
            authGeneration: "login-1"
        )
        #expect(loaded == [intent])
        #expect(loaded.first?.model == "model-at-send")
        #expect(store.load(
            serverURL: "https://tenant.example",
            sessionId: "session-1",
            authGeneration: "login-2"
        ).isEmpty)
        #expect(store.load(
            serverURL: "https://other.example",
            sessionId: "session-1",
            authGeneration: "login-1"
        ).isEmpty)
    }

    @Test
    func pendingStoreKeepsMultipleOperationIdentitiesSeparate() {
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("lh-pending-many-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = PendingInputStore(directory: directory)
        let first = PendingInputIntent(
            clientRequestId: "ios-request-1",
            serverURL: "https://tenant.example",
            authGeneration: "login-1",
            sessionId: "session-1",
            text: "first",
            intent: "auto",
            attachments: [],
            createdAt: Date(timeIntervalSince1970: 1_000)
        )
        let second = PendingInputIntent(
            clientRequestId: "ios-request-2",
            serverURL: "https://tenant.example",
            authGeneration: "login-1",
            sessionId: "session-1",
            text: "second",
            intent: "auto",
            attachments: [],
            createdAt: Date(timeIntervalSince1970: 1_001)
        )

        #expect(store.save(first))
        #expect(store.save(second))
        #expect(store.load(
            serverURL: "https://tenant.example",
            sessionId: "session-1",
            authGeneration: "login-1"
        ).map(\.clientRequestId) == ["ios-request-1", "ios-request-2"])
        store.remove(first)
        #expect(store.load(
            serverURL: "https://tenant.example",
            sessionId: "session-1",
            authGeneration: "login-1"
        ) == [second])
    }

    @Test
    func legacyReceiptRowDefaultsToAcceptedAndPreservesDeliveryStatus() throws {
        let data = try #require("""
        {
          "client_request_id": "req-legacy",
          "intent": "auto",
          "status": "cancelled",
          "event_id": null
        }
        """.data(using: .utf8))
        let receipt = try JSONDecoder.snakeCase.decode(SessionInputReceiptState.self, from: data)
        #expect(receipt.disposition == .accepted)
        #expect(receipt.deliveryStatus == "cancelled")
    }
    @Test
    func runtimeDrainingAPIErrorIsKnownPreDispatchRefusal() {
        let error = LonghouseAPIError.structured(
            status: 503,
            errorCode: "runtime_draining",
            message: "Runtime is restarting."
        )
        #expect(error.isRuntimeDraining)
        #expect(!error.isProviderDeliveryUnknown)
    }
}

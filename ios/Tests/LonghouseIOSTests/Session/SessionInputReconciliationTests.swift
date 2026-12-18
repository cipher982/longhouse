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
    func anotherDevicesMessageSaysItWaitsOrStartsAsItWouldThere() throws {
        let waitingReceipt = SessionInputReceipt(
            clientRequestId: "web-1", intent: "auto", status: "delivering",
            createdAt: "2026-12-16T02:36:46Z", eventId: nil, text: "fix the login test",
            origin: "user", turnState: "starting", waitingForMachine: true
        )
        let waiting = UnrecordedInputs.servedInputs(
            rows: [inputRow(waitingReceipt)], excluding: [], machineName: "cube"
        )
        #expect(waiting.map(\.waitingForMachine) == ["cube"])
        #expect(waiting.allSatisfy { !$0.startsProvider })
        #expect(!waitingReceipt.startsProvider)

        let startingReceipt = SessionInputReceipt(
            clientRequestId: "web-2", intent: "auto", status: "delivering",
            createdAt: "2026-12-16T02:36:46Z", eventId: nil, text: "fix the login test",
            origin: "user", turnState: "active"
        )
        let starting = UnrecordedInputs.servedInputs(
            rows: [inputRow(startingReceipt)], excluding: [], machineName: "cube"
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

        let serverStarting = SessionInputReceipt(
            clientRequestId: "web-4", intent: "auto", status: "delivering",
            createdAt: "2026-12-16T02:36:46Z", eventId: nil, text: "boot up",
            origin: "user", turnState: "starting", delivery: "starting"
        )
        #expect(serverStarting.startsProvider)
        let serverStartingInputs = UnrecordedInputs.servedInputs(
            rows: [inputRow(serverStarting)], excluding: [], machineName: "cube"
        )
        #expect(serverStartingInputs.first?.delivery == "starting")
        #expect(serverStartingInputs.first?.startsProvider == true)

        let serverDelivered = SessionInputReceipt(
            clientRequestId: "web-5", intent: "auto", status: "delivering",
            createdAt: "2026-12-16T02:36:46Z", eventId: nil, text: "already handed over",
            origin: "user", turnState: "active", delivery: "delivered"
        )
        #expect(!serverDelivered.startsProvider)

        // Decoding through APIQueuedInputSummary -> sessionInputReceipt preserves `delivery`,
        // so an auto send into an active turn (`delivery: "sending"`) does not trip startsProvider.
        let sendingJSON = Data(#"""
        {"live_input_id": "i-6", "client_request_id": "web-6", "text": "status?", "intent": "auto",
         "status": "delivering", "disposition": "accepted", "delivery_status": "delivering",
         "delivery": "sending", "waiting_for_machine": false, "created_at": "2026-12-16T02:36:46Z",
         "attachments": [], "turn": {"turn_id": "t-6", "receipt_id": "r-6", "run_id": "run-6",
         "state": "active", "origin": "user", "is_fresh": false}}
        """#.utf8)
        let adaptedSending = try JSONDecoder.snakeCase
            .decode(APIQueuedInputSummary.self, from: sendingJSON)
            .sessionInputReceipt
        #expect(adaptedSending.delivery == "sending")
        #expect(!adaptedSending.startsProvider)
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

    /// An input row as a read with `inputs=rows` serves it.
    private func inputRow(_ receipt: SessionInputReceipt, placement: String = "anchored") -> SessionProjectionItem {
        SessionProjectionItem(
            kind: "input", sessionId: "s", timestamp: receipt.createdAt ?? "", event: nil,
            continuedFromSessionId: nil, continuationKind: nil, originLabel: nil,
            parentOriginLabel: nil, parentContinuationKind: nil, branchedFromEventId: nil,
            input: receipt, placement: placement
        )
    }

    private func eventItem(_ event: SessionEvent) -> SessionProjectionItem {
        SessionProjectionItem(
            kind: "event", sessionId: "s", timestamp: event.timestamp, event: event,
            continuedFromSessionId: nil, continuationKind: nil, originLabel: nil,
            parentOriginLabel: nil, parentContinuationKind: nil, branchedFromEventId: nil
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

    /// The server decides where each input stands (`inputs=rows`); the phone
    /// draws another sender's input at its row, and one the server keeps at
    /// the tail waits there. Nothing is placed by the clock: this send was
    /// made before every loaded row and still stands where the server put it.
    @Test
    func servedInputsStandAtTheRowsTheServerPlaced() {
        let steer = served("web-steer", text: "also check the iOS path", at: "2026-12-08T14:43:18Z", intent: "steer")
        let running = served("web-goal", text: "/goal audit", at: "2026-12-08T14:00:00Z", turnState: "active")
        let rows = [
            eventItem(userEvent("start", text: "build it", at: "2026-12-08T14:40:00Z")),
            inputRow(steer),
            eventItem(assistantEvent("reply", at: "2026-12-08T14:43:20Z")),
            inputRow(running, placement: "tail"),
        ]
        let shown = UnrecordedInputs.servedInputs(rows: rows, excluding: [])
        #expect(shown.map(\.clientRequestId) == ["web-steer", "web-goal"])
        #expect(shown.map(\.inputRowId) == ["web-steer", "web-goal"])
        #expect(shown.map(\.inputRowPlacement) == ["anchored", "tail"])
        #expect(shown.map(\.phase) == [.sent, .working])
        #expect(shown.allSatisfy { $0.isServedReceipt })
        // A steer the server placed has passed its steer point; one it keeps
        // at the tail has not.
        #expect(WebTranscriptView.submittedStatus(shown[0]) == "")
        let waiting = served("web-wait", text: "and the iOS path", at: "2026-12-08T14:43:30Z", intent: "steer", turnState: "active")
        let tail = UnrecordedInputs.servedInputs(rows: [inputRow(waiting, placement: "tail")], excluding: [])
        #expect(tail.map(\.inputRowPlacement) == ["tail"])
        #expect(tail.map { WebTranscriptView.submittedStatus($0) } == ["Steering at next step"])
    }

    /// A receipt the server has linked is its transcript row now (the web's
    /// `inTranscript`): a held row read before the link is not drawn again,
    /// even when the loaded copy of that transcript row predates the link.
    @Test
    func aServedRowWhoseReceiptIsLinkedIsNotDrawnAgain() {
        let row = inputRow(served("web-1", at: "2026-12-16T04:35:53Z", turnState: "active"))
        let linked = served("web-1", at: "2026-12-16T04:35:53Z", eventId: "e26", turnState: "failed")
        #expect(UnrecordedInputs.servedInputs(rows: [row], receipts: [linked], excluding: []).isEmpty)
        #expect(UnrecordedInputs.servedInputs(rows: [row], excluding: []).count == 1)
    }

    @Test
    func anInputMayMoveWhileItsDeliveryOrTurnRuns() {
        #expect(inputRow(served("a", at: "2026-12-16T04:00:00Z", turnState: "active")).inputMayMove)
        #expect(!inputRow(served("b", at: "2026-12-16T04:00:00Z", turnState: "completed")).inputMayMove)
        let delivering = SessionInputReceipt(
            clientRequestId: "c", intent: "auto", status: "delivering", createdAt: "2026-12-16T04:00:00Z", eventId: nil
        )
        #expect(inputRow(delivering, placement: "tail").inputMayMove)
        // A wake moves to where its turn starts, and no further once it has.
        #expect(inputRow(served("w", at: "2026-12-16T04:00:00Z", origin: "wake", turnState: "active")).inputMayMove)
        #expect(!inputRow(served(
            "w2", at: "2026-12-16T04:00:00Z", origin: "wake", turnState: "active", turnStartedAt: "2026-12-16T04:00:05Z"
        )).inputMayMove)
        #expect(!eventItem(userEvent("e", text: "x", at: "2026-12-16T04:00:00Z")).inputMayMove)
    }

    /// A delta replaces the held rows after its anchor. A held input that may
    /// still move and that the delta neither carries nor echoes moved out of
    /// its span, so the phone reads the whole tail instead.
    @Test
    func aDeltaThatDropsAMovingInputItDoesNotCarryIsRefused() {
        let e1 = eventItem(userEvent("e1", text: "a", at: "2026-12-16T04:00:00Z"))
        let e2 = eventItem(assistantEvent("e2", at: "2026-12-16T04:01:00Z"))
        let e3 = eventItem(assistantEvent("e3", at: "2026-12-16T04:02:00Z"))
        let queued = inputRow(served("q", at: "2026-12-16T04:00:30Z", turnState: "queued"), placement: "tail")
        let settled = inputRow(served("s", at: "2026-12-16T04:00:40Z"))
        let held = [e1, e2, settled, queued]
        #expect(InputRowItems.deltaDropsMovingInput(held: held, anchorAt: 1, delta: [e3]))
        #expect(!InputRowItems.deltaDropsMovingInput(held: held, anchorAt: 1, delta: [e3, queued]))
        let echo = eventItem(userEvent(
            id: "echo", origin: SessionInputOrigin(authoredVia: .longhouse, sessionInputId: nil, clientRequestId: "q")
        ))
        #expect(!InputRowItems.deltaDropsMovingInput(held: held, anchorAt: 1, delta: [e3, echo]))
        #expect(!InputRowItems.deltaDropsMovingInput(held: [e1, e2, settled], anchorAt: 1, delta: [e3]))
        #expect(InputRowItems.transcriptRowCount(held) == 2)
    }

    @Test
    func aDeltaAnchorsAboveAnInputThatMayStillMove() throws {
        let rows = (0..<30).map { eventItem(assistantEvent("e\($0)", at: String(format: "2026-12-16T04:00:%02dZ", $0))) }
        var settledAt5 = rows
        settledAt5.insert(inputRow(served("done", at: "2026-12-16T04:00:05Z")), at: 5)
        let plain = try #require(SessionViewModel.deltaAnchorIndex(in: settledAt5))
        #expect(plain > 5)
        var movingAt5 = rows
        movingAt5.insert(inputRow(served("run", at: "2026-12-16T04:00:05Z", turnState: "active")), at: 5)
        let anchored = try #require(SessionViewModel.deltaAnchorIndex(in: movingAt5))
        #expect(anchored < 5)
        #expect(movingAt5[anchored].event?.cursor == "e\(anchored)")
    }

    @Test
    func ownSendsStandAtTheirServedRowOrWaitAtTheTail() {
        let mine = [input("anchored", phase: .working, turnId: "t1"), input("tail", phase: .queued), input("unread")]
        let rows = [
            inputRow(served("anchored", at: "2026-12-16T04:35:53Z", turnState: "active")),
            inputRow(served("tail", at: "2026-12-16T04:36:00Z", turnState: "queued"), placement: "tail"),
        ]
        let placed = UnrecordedInputs.ownInputsAtRows(mine, rows: rows)
        #expect(placed.map(\.inputRowId) == ["anchored", "tail", nil])
        #expect(placed.map(\.inputRowPlacement) == ["anchored", "tail", nil])
        #expect(placed.allSatisfy { !$0.isServedReceipt })
        // The phone that sent it draws its own row; the served one is not drawn twice.
        #expect(UnrecordedInputs.servedInputs(rows: rows, excluding: ["anchored", "tail"]).isEmpty)
    }

    @Test
    func servedRowsShowOnlyWhatABubbleIsFor() {
        let rows = [
            served("ios-steer", text: "TLDR please", at: "2026-10-07T04:35:20Z", intent: "steer", turnState: nil),
            served("ios-lost", text: "keep pushing", at: "2026-10-07T13:17:33Z", turnState: "failed"),
            served("ios-mine", text: "mine", at: "2026-10-07T06:00:00Z"),
            served("ios-running", text: "running", at: "2026-10-07T07:00:00Z", turnState: "active"),
            // Another sender's queued turn is the queue line's, not a bubble.
            served("web-queued", text: "after that", at: "2026-10-07T07:01:00Z", turnState: "queued"),
        ].map { inputRow($0) }
        let shown = UnrecordedInputs.servedInputs(rows: rows, excluding: ["ios-mine"])
        #expect(shown.map(\.clientRequestId) == ["ios-steer", "ios-lost", "ios-running"])
        #expect(shown.map(\.phase) == [.sent, .failed, .working])
        #expect(shown.map(\.lastError) == [nil, UnrecordedInputs.lostDetail, nil])
    }

    /// A row's state is its own. The detail's receipt list can lag the rows
    /// (a compact update keeps the old one), so it only says which inputs
    /// are linked now: a stale queued copy there does not hide a running row.
    @Test
    func aServedRowKeepsItsOwnStateAndTheDetailListOnlyHidesLinkedOnes() {
        let row = inputRow(served("web-1", text: "ship it", at: "2026-12-16T04:35:53Z", turnState: "active"))
        let stale = served("web-1", text: "ship it", at: "2026-12-16T04:35:53Z", turnState: "queued")
        let shown = UnrecordedInputs.servedInputs(rows: [row], receipts: [stale], excluding: [])
        #expect(shown.map(\.phase) == [.working])
        #expect(shown.map(\.inputRowId) == ["web-1"])
        let linked = served("web-1", text: "ship it", at: "2026-12-16T04:35:53Z", eventId: "e9")
        #expect(UnrecordedInputs.servedInputs(rows: [row], receipts: [stale, linked], excluding: []).isEmpty)
    }

    /// Two copies of one input meet when pages join (an older or prefetched
    /// page, a delta): the one read later wins, wherever it stands.
    @Test
    func settlingKeepsTheCopyReadLater() {
        let a = eventItem(userEvent("a", text: "a", at: "2026-12-16T04:00:00Z"))
        let b = eventItem(assistantEvent("b", at: "2026-12-16T04:01:00Z"))
        var older = inputRow(served("m", at: "2026-12-16T04:00:30Z", turnState: "completed"))
        older.readSeq = 9
        var stale = inputRow(served("m", at: "2026-12-16T04:00:30Z", turnState: "queued"), placement: "tail")
        stale.readSeq = 7
        let settled = InputRowItems.settle([a, older, b, stale])
        #expect(settled.map(\.id) == ["event:a", "input:m", "event:b"])
        #expect(settled[1].input?.turnState == "completed")
        // A copy read earlier never displaces a later one, even further down.
        stale.readSeq = 11
        #expect(InputRowItems.settle([a, older, b, stale]).map(\.id) == ["event:a", "event:b", "input:m"])
    }

    /// The real-reply proof of 2026-12-09: another client started an OMP
    /// Console turn. OMP writes a new session's transcript only when its first
    /// turn ends, so while the reply streamed the prompt was only an input row
    /// (delivered, turn active, no event). It stays visible, at the tail, where
    /// the overlay puts a working send: above the live reply.
    @Test
    func anotherClientsPromptStaysVisibleWhileItsConsoleTurnStreams() {
        let prompt = served("web-send", text: "PROOFSTART please answer at length", at: "2026-12-09T23:25:46Z", turnState: "active")
        let running = UnrecordedInputs.servedInputs(rows: [inputRow(prompt, placement: "tail")], excluding: [])
        #expect(running.map(\.clientRequestId) == ["web-send"])
        #expect(running.map(\.text) == ["PROOFSTART please answer at length"])
        #expect(running.map(\.phase) == [.working])
        #expect(running.map(\.inputRowPlacement) == ["tail"])
        let overlay = WebTranscriptView.overlayRows(projectionItems: [], submittedInputs: running)
        #expect(overlay.map(\.phase) == ["working"])
        #expect(overlay.map(\.inputId) == ["web-send"])
    }

    /// Pages join by appending. Held input rows stay true to the server's
    /// placement: an input whose transcript row is now loaded is gone, one
    /// held twice stands where the later copy puts it, and one waiting at the
    /// tail stays after every row.
    @Test
    func settlingHeldPagesKeepsEachInputOnceWhereTheServerPutIt() {
        let echoOrigin = SessionInputOrigin(authoredVia: .longhouse, sessionInputId: nil, clientRequestId: "echoed")
        let echo = userEvent(id: "echo", origin: echoOrigin)
        let older = eventItem(userEvent("a", text: "a", at: "2026-12-16T04:00:00Z"))
        let newer = eventItem(assistantEvent("b", at: "2026-12-16T04:01:00Z"))
        let moved = served("moved", at: "2026-12-16T04:00:30Z", turnState: "active")
        let items = [
            older,
            inputRow(moved, placement: "tail"),
            inputRow(served("echoed", at: "2026-12-16T04:00:10Z")),
            inputRow(served("waiting", at: "2026-12-16T04:00:20Z", turnState: "queued"), placement: "tail"),
            newer,
            inputRow(moved),
            eventItem(echo),
        ]
        let settled = InputRowItems.settle(items)
        #expect(settled.map(\.id) == ["event:a", "event:b", "input:moved", "event:echo", "input:waiting"])
        #expect(InputRowItems.settle([older, newer]).map(\.id) == ["event:a", "event:b"])
    }

    @Test
    func anInputRowDecodesWithItsReceiptAndIdentity() throws {
        let data = try #require(
            """
            {"kind":"input","session_id":"s","timestamp":null,"placement":"anchored",
             "input":{"id":7,"live_input_id":"live-7","client_request_id":"","intent":"auto","status":"delivered",
                      "text":"wake","origin":"wake","created_at":null}}
            """.data(using: .utf8)
        )
        let item = try JSONDecoder.snakeCase.decode(APISessionProjectionItemResponse.self, from: data).sessionProjectionItem
        #expect(item.isInputRow)
        #expect(item.placement == "anchored")
        #expect(item.input?.identity == "live-7")
        #expect(item.id == "input:live-7")
        #expect(item.timestamp == "")
        // The document reads it back in the wire's shape.
        let wire = try #require(try JSONSerialization.jsonObject(with: JSONEncoder.wire.encode(item)) as? [String: Any])
        let input = try #require(wire["input"] as? [String: Any])
        #expect(input["live_input_id"] as? String == "live-7")
        #expect(input["id"] as? Int == 7)
        #expect(wire["placement"] as? String == "anchored")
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
        let wrappedInputs = UnrecordedInputs.servedInputs(
            rows: [inputRow(served("wake:wrapped", text: "Background task finished: \(wrapped)", at: "2026-10-08T04:10:01Z", origin: "wake"))],
            notificationEvents: [wrappedEvent], excluding: []
        )
        #expect(wrappedInputs.isEmpty)
        // The engine keeps 180 scalars of a Claude task summary.
        let full = String(repeating: "y", count: 200) + " done"
        let capped = String(full.unicodeScalars.prefix(180))
        let cappedEvent = notification("native-capped", text: full, at: "2026-10-08T04:10:00Z")
        let cappedInputs = UnrecordedInputs.servedInputs(
            rows: [inputRow(served("wake:capped", text: "Background agent finished: " + capped, at: "2026-10-08T04:10:01Z", origin: "wake"))],
            notificationEvents: [cappedEvent], excluding: []
        )
        #expect(cappedInputs.isEmpty)
    }

    @Test
    func anUncappedSummaryNeverMatchesALongerNativeResultByPrefix() {
        let event = notification("native", text: "Run checks and deploy", at: "2026-10-08T04:10:00Z")
        let inputs = UnrecordedInputs.servedInputs(
            rows: [inputRow(served("wake:short", text: "Background task finished: Run checks", at: "2026-10-08T04:10:01Z", origin: "wake"))],
            notificationEvents: [event], excluding: []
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
        let ambiguousReceipts = UnrecordedInputs.servedInputs(
            rows: receipts.map { inputRow($0) }, notificationEvents: oneNotice, excluding: []
        )
        #expect(ambiguousReceipts.map(\.clientRequestId) == ["wake:one", "wake:two"])
        let ambiguousEvents = UnrecordedInputs.servedInputs(
            rows: [inputRow(receipts[1])],
            notificationEvents: oneNotice + [notification("native-again", text: body, at: "2026-10-08T04:10:01Z")],
            excluding: []
        )
        #expect(ambiguousEvents.map(\.clientRequestId) == ["wake:two"])
        let outsideWindow = UnrecordedInputs.servedInputs(
            rows: [inputRow(served("wake:late", text: "Background task finished: \(body)", at: "2026-10-08T04:10:05.001Z", origin: "wake"))],
            notificationEvents: oneNotice, excluding: []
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

    // MARK: The server's delivery decides the pending row's phase

    private func state(
        _ delivery: String?,
        status: String = "delivering",
        turnState: String? = nil,
        eventId: String? = nil,
        error: String? = nil
    ) -> SessionInputReceiptState {
        SessionInputReceiptState(
            clientRequestId: "req-1",
            intent: "auto",
            status: status,
            disposition: .accepted,
            deliveryStatus: status,
            turn: turnState.map {
                ConsoleTurnReceipt(
                    isFresh: true, origin: "user", receiptId: nil, runId: "run-1",
                    startedAt: nil, state: $0, transcriptStartedAt: nil, turnId: "turn-1"
                )
            },
            eventId: eventId,
            error: error,
            delivery: delivery
        )
    }

    @Test
    func anOlderServerWithoutDeliveryReadsFromTheReceiptStatus() {
        #expect(SessionViewModel.submittedPhase(for: state(nil, status: "delivered")) == .sent)
        #expect(SessionViewModel.submittedPhase(for: state(nil, status: "queued")) == .queued)
        #expect(SessionViewModel.submittedPhase(for: state(nil, status: "failed")) == .failed)
        #expect(SessionViewModel.submittedPhase(for: state(nil, status: "delivering")) == .submitting)
        #expect(SessionViewModel.submittedPhase(for: state(nil, status: "queued", turnState: "starting")) == .working)
    }

    @Test
    func queuedWaitsForTheRunningTurn() {
        #expect(SessionViewModel.submittedPhase(for: state("queued", status: "queued")) == .queued)
        #expect(SessionViewModel.submittedPhase(for: state("queued", turnState: "queued")) == .queued)
    }

    @Test
    func waitingForMachineAndSendingStaySubmittingUntilATurnRuns() {
        #expect(SessionViewModel.submittedPhase(for: state("waiting_for_machine")) == .submitting)
        #expect(SessionViewModel.submittedPhase(for: state("sending")) == .submitting)
        #expect(SessionViewModel.submittedPhase(for: state("sending", turnState: "draining")) == .working)
    }

    @Test
    func startingIsWorkingSoTheProviderLabelShows() {
        #expect(SessionViewModel.submittedPhase(for: state("starting", turnState: "starting")) == .working)
    }

    @Test
    func deliveredIsSentOnceNoTurnRunsOnIt() {
        #expect(SessionViewModel.submittedPhase(for: state("delivered", status: "delivered")) == .sent)
        #expect(SessionViewModel.submittedPhase(for: state("delivered", status: "delivered", turnState: "completed")) == .sent)
        // Stopped after delivery: the provider has it, so it is sent, not failed.
        #expect(SessionViewModel.submittedPhase(for: state("delivered", status: "delivered", turnState: "cancelled")) == .sent)
        // The turn still runs on it: keep reading its receipt.
        #expect(SessionViewModel.submittedPhase(for: state("delivered", status: "delivered", turnState: "active")) == .working)
    }

    @Test
    func aStaleTurnSurfacesAsStaleAndIsStillPolled() {
        let stale = SessionViewModel.submittedPhase(for: state("stale", turnState: "active"))
        #expect(stale == .stale)
        let row = SubmittedInput(
            id: "req-1", clientRequestId: "req-1", text: "ship it", intent: "auto",
            phase: stale, serverInputId: nil, lastError: nil, createdAt: Date(timeIntervalSince1970: 1_000)
        )
        #expect(SessionViewModel.pendingInputPollDelay(submittedInputs: [row], now: Date()) != nil)
        #expect(WebTranscriptView.submittedStatus(row) == "No recent signal from its machine, so its status is unknown")
        #expect(WebTranscriptView.submittedReceipt(row) == "saved")
        var delivered = row
        delivered.deliveryStatus = "delivered"
        #expect(WebTranscriptView.submittedReceipt(delivered) == "delivered")
        // A late echo settles it like a no-answer row.
        let older = userEvent("older", text: "earlier", at: "2026-10-08T04:00:00Z")
        let echo = served("req-1", text: "from yesterday", at: "2026-10-07T23:00:00Z", eventId: "echo-1")
        #expect(SessionViewModel.resolvedSubmittedInputIds(
            submittedInputs: [row], events: [older], receipts: [echo]
        ) == ["req-1"])
    }

    @Test
    func unconfirmedIsNoAnswer() {
        #expect(SessionViewModel.submittedPhase(
            for: state("unconfirmed", status: "failed", error: "delivery_unknown: no echo")
        ) == .noAnswer)
    }

    @Test
    func failedAndCancelledAreFailed() {
        #expect(SessionViewModel.submittedPhase(for: state("failed", status: "failed")) == .failed)
        // Delivered, then its run failed before the transcript recorded it.
        #expect(SessionViewModel.submittedPhase(for: state("failed", status: "delivered", turnState: "failed")) == .failed)
        #expect(SessionViewModel.submittedPhase(for: state("cancelled", status: "cancelled")) == .failed)
    }

    @Test
    func deliveryDecodesFromTheServedReceipt() throws {
        let data = try #require("""
        {"client_request_id": "req-1", "intent": "auto", "status": "delivered", "delivery": "stale"}
        """.data(using: .utf8))
        let decoded = try JSONDecoder.snakeCase.decode(SessionInputReceiptState.self, from: data)
        #expect(decoded.delivery == "stale")
        let served = try JSONDecoder.snakeCase.decode(SessionInputReceipt.self, from: data)
        #expect(served.delivery == "stale")
        let old = try #require(#"{"client_request_id": "req-1", "intent": "auto", "status": "queued"}"#.data(using: .utf8))
        #expect(try JSONDecoder.snakeCase.decode(SessionInputReceiptState.self, from: old).delivery == nil)
    }
}

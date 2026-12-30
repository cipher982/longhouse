import CoreGraphics
import Foundation
import XCTest

@testable import Longhouse

final class WebTranscriptViewTests: XCTestCase {
    @MainActor
    func testPhotoURLSurvivesConfirmationWithoutEmbeddingBytes() throws {
        let server = "https://example.org"
        let session = UUID().uuidString
        let pending = PendingInputIntent(
            clientRequestId: "ios-test", serverURL: server, authGeneration: "test",
            sessionId: session, text: "photo", intent: "auto",
            attachments: [.init(id: UUID(), filename: "test.jpg", data: Data([0xff, 0xd8, 0xff, 0xd9]), mimeType: "image/jpeg")],
            createdAt: Date()
        )
        let url = try XCTUnwrap(TranscriptMedia.summaries(pending).first?.thumbDataUrl)
        XCTAssertEqual(url, "lh-media://server/api/sessions/\(session)/input-attachments/ios-test/0")
        XCTAssertEqual(TranscriptMedia.summaries(pending.confirmedReceiptSummary()).first?.thumbDataUrl, url)
        XCTAssertTrue(TranscriptMedia.validPath("/api/media/" + String(repeating: "a", count: 64) + "/blob"))
        XCTAssertFalse(TranscriptMedia.validPath("/api/media/../account"))
        XCTAssertFalse(TranscriptMedia.validPath("//example.org/api/sessions/s/input-attachments/r/0"))
    }

    func testDocumentBaseURLOnlyAcceptsWebOrigins() {
        XCTAssertEqual(
            WebTranscriptView.documentBaseURL("https://example.longhouse.ai"),
            URL(string: "https://example.longhouse.ai")
        )
        XCTAssertEqual(
            WebTranscriptView.documentBaseURL("http://127.0.0.1:8000"),
            URL(string: "http://127.0.0.1:8000")
        )
        // Anything else leaves the transcript on about:blank rather than
        // granting it an origin — the app container most of all.
        XCTAssertNil(WebTranscriptView.documentBaseURL("file:///var/mobile/Containers"))
        XCTAssertNil(WebTranscriptView.documentBaseURL("longhouse://session/1"))
        XCTAssertNil(WebTranscriptView.documentBaseURL("not a url at all"))
        XCTAssertNil(WebTranscriptView.documentBaseURL(nil))
    }

    func testRetryRevisionChangesIdentityForUnchangedPayload() {
        let initial = WebTranscriptView.ContentIdentity(
            serverURL: "https://example.longhouse.ai",
            revision: 7,
            transcriptReadThrough: nil,
            retryRevision: 0
        )
        let retry = WebTranscriptView.ContentIdentity(
            serverURL: "https://example.longhouse.ai",
            revision: 7,
            transcriptReadThrough: nil,
            retryRevision: 1
        )

        XCTAssertNotEqual(initial, retry)
    }

    func testPreparedPayloadReportsDiagnosticsFacts() {
        let payload = WebTranscriptView.preparedPayload(
            projectionItems: [projectionItem(makeUserEvent(id: 11, content: "server projected text", inputOrigin: nil))],
            submittedInputs: [makeSubmittedInput(text: "queued text", clientRequestId: "ios-request-1", serverInputId: nil)],
            errorMessage: nil
        )

        XCTAssertGreaterThan(payload.payloadByteSize, 0)
        XCTAssertFalse(payload.base64.isEmpty)
        XCTAssertFalse(payload.payloadFingerprint.isEmpty)
        // The document builds rows; native only knows how many events it sent.
        XCTAssertEqual(payload.rowCount, 1)
    }

    func testPayloadEnvelopeCarriesProjectionOverlayAndServerURL() throws {
        let data = WebTranscriptView.payloadData(
            serverURL: "https://example.longhouse.ai",
            projectionItems: [projectionItem(makeUserEvent(id: 11, content: "hello", inputOrigin: nil))],
            subagents: [],
            submittedInputs: [makeSubmittedInput(text: "queued text", clientRequestId: "ios-request-1", serverInputId: nil, phase: .queued)],
            errorMessage: nil,
            liteBodies: LiteBodyState()
        )
        let root = try XCTUnwrap(try JSONSerialization.jsonObject(with: data) as? [String: Any])
        let projection = try XCTUnwrap(root["projection"] as? [String: Any])
        XCTAssertEqual(projection["serverUrl"] as? String, "https://example.longhouse.ai")
        let items = try XCTUnwrap(projection["items"] as? [[String: Any]])
        let event = try XCTUnwrap(items.first?["event"] as? [String: Any])
        XCTAssertEqual(event["content_text"] as? String, "hello")
        XCTAssertEqual(event["is_head_branch"] as? Bool, true)
        let overlay = try XCTUnwrap(projection["overlay"] as? [[String: Any]])
        let row = try XCTUnwrap(overlay.first?["row"] as? [String: Any])
        XCTAssertEqual(row["kind"] as? String, "submitted")
        XCTAssertEqual(row["body"] as? String, "queued text")
        XCTAssertEqual(row["status"] as? String, "queued")
        // An `auto` send held at the server is waiting, not a follow-up.
        XCTAssertEqual(row["subtitle"] as? String, "Waiting to send")
        // Not placed by the server yet: no input row to stand at.
        XCTAssertNil(overlay.first?["inputId"] as? String)
        XCTAssertEqual(overlay.first?["phase"] as? String, "queued")
    }

    /// The document draws its live line from `work`; without a session it draws none.
    func testPayloadCarriesWorkOnlyForALoadedSession() throws {
        XCTAssertNil(WebTranscriptView.TranscriptWork(detail: nil))
        let data = WebTranscriptView.payloadData(
            serverURL: nil,
            projectionItems: [],
            subagents: [],
            submittedInputs: [],
            errorMessage: nil,
            liteBodies: LiteBodyState()
        )
        let root = try XCTUnwrap(try JSONSerialization.jsonObject(with: data) as? [String: Any])
        let projection = try XCTUnwrap(root["projection"] as? [String: Any])
        XCTAssertTrue(projection["work"] is NSNull)
    }

    /// The live line lists the roster's active agents, oldest first; finished ones are history.
    func testWorkCarriesOnlyActiveAgents() throws {
        func task(_ id: String, status: String, startedAt: String) -> SessionDelegationTask {
            SessionDelegationTask(
                id: id, kind: "subagent", status: status, description: "Agent \(id)", firstObservedAt: nil,
                startedAt: startedAt, lastActivityAt: nil, sessionId: "child-\(id)"
            )
        }
        let facts = SessionDelegationFacts(
            state: "pending", count: 3, kinds: nil, source: nil, observedAt: "2026-12-09T19:23:00Z",
            validUntil: "2099-01-01T00:00:00Z",
            items: [
                task("late", status: "waiting", startedAt: "2026-12-09T19:10:00Z"),
                task("early", status: "running", startedAt: "2026-12-09T19:00:00Z"),
                task("over", status: "completed", startedAt: "2026-12-09T18:00:00Z"),
            ]
        )
        let detail = ChatUITestWorkspaceClient.makeDetail(
            sessionID: "ui-test-chat-session", events: [], title: ChatUITestWorkspaceClient.titleForFixture("basic")
        )
        let work = try XCTUnwrap(WebTranscriptView.TranscriptWork(detail: detail, roster: SubagentRoster(facts: facts)))
        XCTAssertEqual(work.agents.map(\.title), ["Agent early", "Agent late"])
        XCTAssertEqual(work.agents.map(\.status), ["running", "waiting"])
        XCTAssertEqual(work.agents.first?.sessionId, "child-early")
        XCTAssertEqual(work.agents.first?.startedAt, "2026-12-09T19:00:00Z")
        XCTAssertEqual(work.agents.map(\.key), ["task:early", "task:late"])
    }

    /// An agent keeps its branch from the assignment to its answer, and one it
    /// started stands right under it whatever started in between.
    func testBranchesKeepThoseThatAreBackThisTurnUnderTheirParents() throws {
        func child(_ id: String, startedAt: String, status: String?, parent: String? = nil) -> SessionSubagent {
            SessionSubagent(
                sessionId: id, provider: "claude", parentToolCallId: nil, runId: nil, startedAt: startedAt,
                lastActivityAt: startedAt, endedAt: nil, userMessages: 1, assistantMessages: 1, toolCalls: 2,
                title: id, firstUserMessagePreview: nil, lastVisibleTextPreview: "Said by \(id)",
                providerSessionId: "agent-" + id, parentSessionId: parent ?? "root", finished: status == nil, liveStatus: status
            )
        }
        let children = [
            child("before", startedAt: "2026-12-09T18:00:00Z", status: nil),
            child("first", startedAt: "2026-12-09T19:00:00Z", status: "running"),
            child("second", startedAt: "2026-12-09T19:01:00Z", status: nil),
            child("nested", startedAt: "2026-12-09T19:02:00Z", status: "running", parent: "first"),
        ]
        let roster = SubagentRoster(parentSessionId: "root", children: children)
        let turnStart = try XCTUnwrap(LonghouseDateParser.parse("2026-12-09T18:59:00Z"))
        XCTAssertEqual(roster.branches(since: turnStart, at: Date()).compactMap(\.sessionId), ["first", "nested", "second"])
        XCTAssertEqual(roster.branches(since: nil, at: Date()).compactMap(\.sessionId), ["first", "nested"])
    }

    func testPayloadCarriesTheAgentsTailsBySession() throws {
        let item = projectionItem(makeUserEvent(id: 1, content: "Look at the importer", inputOrigin: nil))
        let data = WebTranscriptView.payloadData(
            serverURL: nil, projectionItems: [], subagents: [], submittedInputs: [], errorMessage: nil,
            liteBodies: LiteBodyState(), agentTails: ["child-1": [item]]
        )
        let root = try XCTUnwrap(try JSONSerialization.jsonObject(with: data) as? [String: Any])
        let projection = try XCTUnwrap(root["projection"] as? [String: Any])
        let tails = try XCTUnwrap(projection["agentTails"] as? [String: [[String: Any]]])
        let event = try XCTUnwrap(tails["child-1"]?.first?["event"] as? [String: Any])
        XCTAssertEqual(event["content_text"] as? String, "Look at the importer")
    }

    func testOverlayDropsSubmittedInputWhenDurableEventHasSameSessionInputId() {
        let rows = WebTranscriptView.overlayRows(
            projectionItems: [projectionItem(makeUserEvent(
                id: 11, content: "server projected text",
                inputOrigin: SessionInputOrigin(authoredVia: .longhouse, sessionInputId: 7, clientRequestId: nil)
            ))],
            submittedInputs: [makeSubmittedInput(text: "optimistic local text", clientRequestId: "ios-local", serverInputId: 7)]
        )
        XCTAssertTrue(rows.isEmpty)
    }

    func testOverlayDropsSubmittedInputWhenDurableEventHasSameClientRequestId() {
        let rows = WebTranscriptView.overlayRows(
            projectionItems: [projectionItem(makeUserEvent(
                id: 11, content: "server projected text",
                inputOrigin: SessionInputOrigin(authoredVia: .longhouse, sessionInputId: nil, clientRequestId: "ios-local")
            ))],
            submittedInputs: [makeSubmittedInput(text: "optimistic local text", clientRequestId: "ios-local", serverInputId: nil)]
        )
        XCTAssertTrue(rows.isEmpty)
    }

    func testOverlayKeepsSubmittedInputWhenDurableEventHasNoMatchingIdentity() {
        let rows = WebTranscriptView.overlayRows(
            projectionItems: [projectionItem(makeUserEvent(
                id: 11, content: "someone else",
                inputOrigin: SessionInputOrigin(authoredVia: .longhouse, sessionInputId: 9, clientRequestId: "other")
            ))],
            submittedInputs: [makeSubmittedInput(text: "mine", clientRequestId: "ios-local", serverInputId: 7)]
        )
        XCTAssertEqual(rows.map(\.row.body), ["mine"])
    }

    func testOverlayCommandLabelWaitsForTheProviderThenSaysWhatItAnswered() {
        func label(
            _ phase: SubmittedInputPhase,
            delivery: String? = nil,
            reply: InputCommandReply? = nil
        ) -> String? {
            var input = makeSubmittedInput(text: "/goal clear", clientRequestId: "r", serverInputId: nil, phase: phase)
            input.deliveryStatus = delivery
            input.commandReply = reply
            return WebTranscriptView.overlayRows(projectionItems: [], submittedInputs: [input], provider: "codex")
                .first?.row.command?.label
        }
        // A Console turn still starting its provider does not hold the command yet.
        XCTAssertEqual(label(.working, delivery: "delivering"), "Sending /goal")
        XCTAssertEqual(label(.working, delivery: "delivered"), "✓ Sent /goal to Codex")
        XCTAssertEqual(label(.sent), "✓ Sent /goal to Codex")
        // The answer the receipt keeps, however the command was delivered.
        let ran = InputCommandReply(name: "goal", ran: true, turnStarted: false)
        XCTAssertEqual(label(.sent, reply: ran), "✓ Codex ran /goal")
        XCTAssertEqual(label(.working, delivery: "delivering", reply: ran), "✓ Codex ran /goal")
    }

    func testOverlayLabelsEachSubmittedPhase() {
        func subtitle(_ phase: SubmittedInputPhase, _ error: String? = nil) -> String? {
            WebTranscriptView.overlayRows(
                projectionItems: [],
                submittedInputs: [makeSubmittedInput(text: "t", clientRequestId: "r", serverInputId: nil, phase: phase, lastError: error)]
            ).first?.row.subtitle
        }
        // The happy path is the mark alone; words are for exceptions.
        XCTAssertEqual(subtitle(.sent), "")
        XCTAssertEqual(subtitle(.working), "")
        XCTAssertEqual(subtitle(.queued), "Waiting to send")
        XCTAssertEqual(subtitle(.submitting), "")
        XCTAssertEqual(subtitle(.submitting, "reconnecting to Longhouse"), "Reconnecting to Longhouse")
        XCTAssertEqual(subtitle(.submitting, HostLinkCopy.sendQueued), HostLinkCopy.sendQueued)
        XCTAssertEqual(subtitle(.noAnswer, "delivery_unknown: no echo"), "No answer from your machine: it may still reach the agent")
        XCTAssertEqual(subtitle(.notSent), "Not sent: couldn't reach Longhouse")
        XCTAssertEqual(subtitle(.needsUserDecision, "The active turn already ended."), "Needs choice: The active turn already ended.")
        XCTAssertEqual(subtitle(.failed, "provider_auth_missing: run login"), "Not delivered: provider_auth_missing: run login")
    }

    /// A clock while only this phone has it, one tick once Longhouse holds
    /// it, two once the agent does (OUTBOX_RECEIPT_MARK on web).
    func testOverlayMarksEachSubmittedPhase() {
        func receipt(_ phase: SubmittedInputPhase, status: String? = nil) -> String? {
            var input = makeSubmittedInput(text: "t", clientRequestId: "r", serverInputId: nil, phase: phase, lastError: nil)
            input.deliveryStatus = status
            return WebTranscriptView.overlayRows(projectionItems: [], submittedInputs: [input]).first?.row.receipt
        }
        XCTAssertEqual(receipt(.submitting), "sending")
        XCTAssertEqual(receipt(.submitting, status: "delivering"), "saved")
        XCTAssertEqual(receipt(.queued), "saved")
        XCTAssertEqual(receipt(.working), "saved")
        XCTAssertEqual(receipt(.working, status: "delivering"), "saved")
        XCTAssertEqual(receipt(.working, status: "delivered"), "delivered")
        XCTAssertEqual(receipt(.sent), "delivered")
        XCTAssertEqual(receipt(.noAnswer), "saved")
        XCTAssertEqual(receipt(.failed), "failed")
        XCTAssertEqual(receipt(.notSent), "failed")
    }

    /// A steer keeps one tick and waits until its transcript row says the agent
    /// read it; one whose turn ended without that row says so.
    func testASteerIsNotReadUntilTheTranscriptSaysSo() throws {
        func row(_ delivery: String?) throws -> WebTranscriptOverlayItem {
            var input = makeSubmittedInput(text: "t", clientRequestId: "r", serverInputId: nil, phase: .sent, lastError: nil)
            input.appliedIntent = "steer"
            input.deliveryStatus = "delivered"
            input.delivery = delivery
            return try XCTUnwrap(WebTranscriptView.overlayRows(projectionItems: [], submittedInputs: [input]).first?.row)
        }
        for waiting in [nil, "waiting_for_agent"] {
            let steer = try row(waiting)
            XCTAssertEqual(steer.subtitle, "Waiting for agent")
            XCTAssertEqual(steer.receipt, "saved")
            XCTAssertEqual(steer.status, "sent waitingForAgent")
        }
        let unread = try row("unread")
        XCTAssertEqual(unread.subtitle, "Delivered, not confirmed read")
        XCTAssertEqual(unread.receipt, "saved")
        XCTAssertEqual(unread.status, "sent")
        XCTAssertEqual(try row("delivered").receipt, "delivered")
    }

    /// A provider that runs its tools inside one long reply reads a steer when
    /// that reply ends; the row says so, and offers to cut the reply once the
    /// provider holds the message.
    func testASteerHeldUntilTheReplyEndsSaysSoAndCanGoNow() throws {
        func row(_ delivery: String?, _ steer: WebTranscriptView.SteerDelivery) throws -> WebTranscriptOverlayItem {
            var input = makeSubmittedInput(text: "t", clientRequestId: "r", serverInputId: nil, phase: .sent, lastError: nil)
            input.appliedIntent = "steer"
            input.delivery = delivery
            return try XCTUnwrap(
                WebTranscriptView.overlayRows(projectionItems: [], submittedInputs: [input], steer: steer).first?.row
            )
        }
        let held = WebTranscriptView.SteerDelivery(readAfterReply: true, canDeliverNow: true)
        XCTAssertEqual(try row("waiting_for_agent", held).subtitle, "Will be read when this reply ends")
        XCTAssertEqual(try row("waiting_for_agent", held).canDeliverNow, true)
        XCTAssertNil(try row("sending", held).canDeliverNow)
        XCTAssertNil(try row("waiting_for_agent", .init()).canDeliverNow)
        XCTAssertEqual(try row("unread", held).subtitle, "Delivered, not confirmed read")
    }

    /// A send held for its machine says which machine, in the attention colour.
    func testOverlayNamesTheMachineASendWaitsFor() throws {
        var input = makeSubmittedInput(text: "t", clientRequestId: "r", serverInputId: nil, phase: .working, lastError: nil)
        input.deliveryStatus = "delivering"
        input.waitingForMachine = "cinder"
        let row = try XCTUnwrap(WebTranscriptView.overlayRows(projectionItems: [], submittedInputs: [input]).first?.row)
        XCTAssertEqual(row.subtitle, "Waiting for cinder")
        XCTAssertEqual(row.receipt, "saved")
        XCTAssertEqual(row.status, "working waitingForMachine")
        XCTAssertFalse(input.startsProvider)
    }

    /// The document draws actions from the row status
    /// (web/src/embeds/ios-transcript/rows.ts): Edit and Hide for `noAnswer`,
    /// Retry, Edit and Discard for `notSent`, Edit and Discard for `failed`
    /// (plus Retry when the row says `canRetry`).
    /// A send Longhouse has or may have shows none.
    func testOnlySettledFailuresCarryActionStatuses() {
        func status(_ phase: SubmittedInputPhase) -> String? {
            WebTranscriptView.overlayRows(
                projectionItems: [],
                submittedInputs: [makeSubmittedInput(text: "t", clientRequestId: "r", serverInputId: nil, phase: phase, lastError: nil)]
            ).first?.row.status
        }
        let actionStatuses: Set<String> = ["noAnswer", "notSent", "failed", "needsUserDecision"]
        for pending in [SubmittedInputPhase.submitting, .queued, .working, .sent] {
            XCTAssertFalse(actionStatuses.contains(status(pending) ?? ""), "\(pending) must not offer actions")
        }
        XCTAssertEqual(status(.noAnswer), "noAnswer")
        XCTAssertEqual(status(.notSent), "notSent")
        XCTAssertEqual(status(.failed), "failed")
    }

    /// A failed row offers Retry only when the server says the failure
    /// happened before the provider read the message.
    func testFailedRowOffersRetryOnlyWhenTheServerSaysSo() {
        func canRetry(_ phase: SubmittedInputPhase, retryable: Bool, served: Bool = false) -> Bool? {
            var input = makeSubmittedInput(text: "t", clientRequestId: "r", serverInputId: nil, phase: phase, lastError: "x")
            input.retryable = retryable
            input.isServedReceipt = served
            return WebTranscriptView.overlayRows(projectionItems: [], submittedInputs: [input]).first?.row.canRetry
        }
        XCTAssertEqual(canRetry(.failed, retryable: true), true)
        XCTAssertNil(canRetry(.failed, retryable: false))
        XCTAssertNil(canRetry(.failed, retryable: true, served: true))
        XCTAssertNil(canRetry(.noAnswer, retryable: true))
    }

    /// The label says where the message is. Web keeps the same strings
    /// (OUTBOX_STATE_LABEL in OutboxRow.tsx).
    func testSubmittedLabelFollowsIntentAndReceiptStatus() {
        func label(
            _ phase: SubmittedInputPhase,
            intent: String = "auto",
            applied: String? = nil,
            status: String? = nil,
            linkedEventId: String? = nil,
            placed: Bool = false
        ) -> String {
            var input = SubmittedInput(
                id: "r",
                clientRequestId: "r",
                text: "t",
                intent: intent,
                appliedIntent: applied,
                phase: phase,
                serverInputId: nil,
                deliveryStatus: status,
                linkedEventId: linkedEventId,
                lastError: nil,
                createdAt: Date(timeIntervalSince1970: 0)
            )
            input.inputRowId = placed ? "r" : nil
            input.inputRowPlacement = placed ? "anchored" : nil
            return WebTranscriptView.submittedStatus(input)
        }

        // Waiting at the server: only an explicit follow-up waits for the turn.
        XCTAssertEqual(label(.queued, intent: "follow_up"), "Follows up after this turn")
        XCTAssertEqual(label(.queued, intent: "follow_up", status: "queued"), "Follows up after this turn")
        XCTAssertEqual(label(.queued), "Waiting to send")
        XCTAssertEqual(label(.queued, intent: "steer"), "Waiting to send")

        // Handed to the provider for a running turn: the agent has not read it.
        XCTAssertEqual(label(.queued, applied: "steer", status: "delivering"), "Waiting for agent")
        XCTAssertEqual(label(.working, applied: "steer", status: "delivered"), "Waiting for agent")
        XCTAssertEqual(label(.sent, applied: "steer"), "Waiting for agent")
        XCTAssertEqual(label(.sent, intent: "steer"), "Waiting for agent")

        // Not a steer: delivering and delivered need no words; the mark says it.
        XCTAssertEqual(label(.queued, status: "delivering"), "")
        XCTAssertEqual(label(.queued, intent: "follow_up", status: "delivering"), "")
        XCTAssertEqual(label(.queued, status: "delivered"), "")
        XCTAssertEqual(label(.working, status: "delivering"), "")
        XCTAssertEqual(label(.sent, applied: "auto"), "")
        XCTAssertEqual(label(.sent, intent: "follow_up"), "")

        // The applied intent wins over the one sent.
        XCTAssertEqual(label(.sent, intent: "auto", applied: "steer"), "Waiting for agent")
        XCTAssertEqual(label(.queued, intent: "auto", applied: "follow_up", status: "queued"), "Follows up after this turn")

        // `sent` is terminal success: an older status cannot pull it back.
        XCTAssertEqual(label(.sent, status: "queued"), "")

        // A steer whose echo exists off the page, or one the server placed
        // among the rows (after the step it arrived during), is past its
        // steer point.
        XCTAssertEqual(label(.sent, applied: "steer", linkedEventId: "evt-1"), "")
        XCTAssertEqual(label(.sent, applied: "steer", status: "delivered", placed: true), "")
    }

    func testOverlayCarriesBoundedAttachmentSummaryAndPlacementFacts() {
        var input = SubmittedInput(
            id: "ios-request-attachments",
            clientRequestId: "ios-request-attachments",
            text: "describe this",
            intent: "auto",
            attachmentSummaries: [SubmittedInputAttachmentSummary(filename: "shot.jpg", mimeType: "image/jpeg", byteSize: 4)],
            phase: .failed,
            serverInputId: nil,
            lastError: "unsupported attachment",
            createdAt: Date(timeIntervalSince1970: 5)
        )
        input.isServedReceipt = true
        input.inputRowId = "ios-request-attachments"
        let rows = WebTranscriptView.overlayRows(projectionItems: [], submittedInputs: [input])
        XCTAssertEqual(rows.count, 1)
        XCTAssertEqual(rows.first?.row.attachments?.first?.filename, "shot.jpg")
        XCTAssertEqual(rows.first?.row.status, "failed served")
        XCTAssertEqual(rows.first?.createdAtMs, 5000)
        XCTAssertEqual(rows.first?.inputId, "ios-request-attachments")
    }

    func testOverlayTurnsWakeAndCloseReceiptsIntoProviderNotifications() {
        let rows = WebTranscriptView.overlayRows(
            projectionItems: [],
            submittedInputs: [
                makeSubmittedInput(text: "Task done", clientRequestId: "wake:1", serverInputId: nil, origin: "wake"),
                makeSubmittedInput(text: "Session closed", clientRequestId: "close:1", serverInputId: nil, origin: "longhouse"),
            ]
        )
        XCTAssertEqual(rows.map(\.row.kind), ["providerNotification", "providerNotification"])
        XCTAssertEqual(rows.map(\.row.origin), [nil, "longhouse"])
        XCTAssertEqual(rows.map(\.row.wake), [true, nil])
    }

    private func projectionItem(_ event: SessionEvent) -> SessionProjectionItem {
        SessionProjectionItem(
            kind: "event", sessionId: "session-1", timestamp: event.timestamp, event: event,
            continuedFromSessionId: nil, continuationKind: nil, originLabel: nil,
            parentOriginLabel: nil, parentContinuationKind: nil, branchedFromEventId: nil
        )
    }

    private func makeSubmittedInput(
        text: String,
        clientRequestId: String,
        serverInputId: Int?,
        origin: String = "user",
        phase: SubmittedInputPhase = .sent,
        lastError: String? = nil,
        createdAt: Date = Date(timeIntervalSince1970: 0)
    ) -> SubmittedInput {
        SubmittedInput(
            id: clientRequestId,
            clientRequestId: clientRequestId,
            text: text,
            origin: origin,
            intent: "auto",
            phase: phase,
            serverInputId: serverInputId,
            lastError: lastError,
            createdAt: createdAt
        )
    }

    private func makeUserEvent(
        id: Int,
        content: String,
        inputOrigin: SessionInputOrigin?,
        isHeadBranch: Bool = true
    ) -> SessionEvent {
        SessionEvent(
            id: id,
            role: "user",
            contentText: content,
            toolName: nil,
            toolInputJSON: nil,
            toolOutputText: nil,
            toolCallId: nil,
            toolCallState: nil,
            timestamp: "2026-05-02T20:00:00Z",
            inActiveContext: true,
            isHeadBranch: isHeadBranch,
            inputOrigin: inputOrigin
        )
    }
}

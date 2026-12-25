import Foundation
import Testing
@testable import Longhouse

/// The rows of a transcript answer, sent lite, decode to the same transcript
/// as the full rows they were cut from, except for the bodies sent as
/// previews. Both fixtures are server output.
struct LiteTranscriptTests {
    private func decodePair() throws -> (full: TranscriptWindow, lite: TranscriptWindow) {
        (
            try TranscriptWire.window(fixture: "lite-mobile-tail.full.json"),
            try TranscriptWire.window(fixture: "lite-mobile-tail.json")
        )
    }

    @Test
    func liteDecodesToTheFullTranscriptShape() throws {
        let (full, lite) = try decodePair()

        #expect(lite.items.map(\.id) == full.items.map(\.id))
        #expect(lite.items.map(\.sessionId) == full.items.map(\.sessionId))
        #expect(lite.events.map(\.cursor) == full.events.map(\.cursor))
        #expect(lite.events.map(\.timestamp) == full.events.map(\.timestamp))
        #expect(lite.events.map(\.contentText) == full.events.map(\.contentText))
        #expect(lite.events.map(\.toolName) == full.events.map(\.toolName))
        #expect(lite.events.map(\.toolCallId) == full.events.map(\.toolCallId))
    }

    @Test
    func uncutEventsKeepTheirWholeBodiesAndPresentation() throws {
        let (full, lite) = try decodePair()
        let fullById = Dictionary(uniqueKeysWithValues: full.events.map { ($0.id, $0) })

        for event in lite.events where event.liteBodyCursor == nil {
            let source = try #require(fullById[event.id])
            #expect(event.toolInputValue == source.toolInputValue, "input of \(event.id)")
            #expect(event.toolOutputText == source.toolOutputText, "output of \(event.id)")
            #expect(event.toolPresentation == source.toolPresentation, "presentation of \(event.id)")
        }
        // Edits and final answers are never cut: their whole input is what renders.
        let edit = try #require(lite.events.first { $0.toolName == "Edit" })
        #expect(!edit.toolInputTruncated)
        let answer = try #require(lite.events.first { $0.toolName == "StructuredOutput" })
        #expect(!answer.toolInputTruncated)
    }

    @Test
    func cutEventsSayWhatWasCutAndWhereTheBodyIs() throws {
        let (full, lite) = try decodePair()
        let fullById = Dictionary(uniqueKeysWithValues: full.events.map { ($0.id, $0) })

        let command = try #require(lite.events.first { $0.id == "evt-3" })
        #expect(command.toolInputTruncated)
        #expect(command.liteBodyCursor == "cursor-3")

        let output = try #require(lite.events.first { $0.id == "evt-4" })
        #expect(output.toolOutputTruncated)
        #expect(output.toolOutputOriginalChars == fullById["evt-4"]?.toolOutputText?.count)
        #expect((output.toolOutputText?.count ?? 0) < (fullById["evt-4"]?.toolOutputText?.count ?? 0))
        // The wrapper header survives the cut, so the exit code still parses.
        #expect(output.toolOutputText?.contains("Process exited with code 0") == true)

        let failure = try #require(lite.events.first { $0.id == "evt-8" })
        #expect(failure.toolOutputFailed)
    }

    @Test
    func eventBodiesAreAskedForByCursor() throws {
        let baseURL = try #require(URL(string: "https://demo.longhouse.ai"))
        let bodies = LonghouseAPI.sessionEventBodiesURL(baseURL: baseURL, id: "session-1", cursors: ["a", "b"])
        #expect(bodies.path == "/api/timeline/sessions/session-1/event-bodies")
        #expect(URLComponents(url: bodies, resolvingAgainstBaseURL: false)?.queryItems == [
            URLQueryItem(name: "cursor", value: "a"),
            URLQueryItem(name: "cursor", value: "b"),
        ])
    }

    @Test
    func eventBodiesDecodeToFullBodies() throws {
        let json = #"""
        {"events": [{"id": "evt-4", "cursor": "cursor-4", "content_text": null, "tool_name": "Bash",
          "tool_input_json": null, "tool_output_text": "the whole output", "tool_presentation": null}],
         "missing": ["cursor-gone"]}
        """#
        let response = try LonghouseAPI.decodeSessionEventBodies(Data(json.utf8))
        #expect(response.events.map(\.cursor) == ["cursor-4"])
        #expect(response.events.first?.toolOutputText == "the whole output")
        #expect(response.missing == ["cursor-gone"])
    }
}

/// What WebKit receives for cut rows: the served events with their cursors,
/// and the bodies loaded so far. The document (shared TypeScript model) decides
/// each row's body state; web/.../presentTranscript.test.ts pins that.
struct LiteTranscriptPayloadTests {
    private func payload(_ liteBodies: LiteBodyState) throws -> [String: Any] {
        let data = WebTranscriptView.payloadData(
            serverURL: "https://example.test",
            projectionItems: try TranscriptWire.window(fixture: "lite-mobile-tail.json").items,
            subagents: [],
            submittedInputs: [],
            errorMessage: nil,
            liteBodies: liteBodies
        )
        let root = try #require(try JSONSerialization.jsonObject(with: data) as? [String: Any])
        return try #require(root["projection"] as? [String: Any])
    }

    @Test
    func cutRowsKeepTheirCursorsAndLoadedBodiesTravelBesideThem() throws {
        var bodies = LiteBodyState()
        bodies.loading = ["cursor-3"]
        bodies.failed = ["cursor-9"]
        bodies.bodies = [
            "cursor-4": SessionEventBody(id: "evt-4", cursor: "cursor-4", toolInputJson: nil, toolOutputText: "whole", toolPresentation: nil)
        ]
        let projection = try payload(bodies)
        let items = try #require(projection["items"] as? [[String: Any]])
        let events = items.compactMap { $0["event"] as? [String: Any] }
        // Wire keys are snake_case, the shape the shared model reads.
        #expect(events.contains { $0["cursor"] as? String == "cursor-3" && ($0["tool_input_truncated"] != nil || $0["tool_output_truncated"] != nil) })
        #expect(events.allSatisfy { $0["contentText"] == nil && $0["toolName"] == nil })
        let lite = try #require(projection["liteBodies"] as? [String: Any])
        #expect(lite["loading"] as? [String] == ["cursor-3"])
        #expect(lite["failed"] as? [String] == ["cursor-9"])
        let loaded = try #require(lite["bodies"] as? [[String: Any]])
        #expect(loaded.first?["tool_output_text"] as? String == "whole")
        #expect(projection["serverUrl"] as? String == "https://example.test")
    }

    /// The seam the shared model depends on: a served event decoded by the API
    /// client, mapped to `SessionEvent`, and encoded for the document keeps its
    /// item facts and provider-owned payloads in wire shape.
    @Test
    func servedItemFactsAndPayloadsSurviveTheTripToTheDocument() throws {
        let wire = Data("""
        {"id": 7, "role": "assistant", "timestamp": "2026-11-16T10:00:00Z",
         "content_text": "Weighing the retry budget",
         "item": {"kind": "reasoning", "visibility": "summary"},
         "task_notification": {"task_id": "t-1", "status": "completed"},
         "api_error": {"status_code": 529, "retry_attempt": 2},
         "compaction": {"key": "m1", "part": "marker", "kind": "full", "pre_tokens": 167000,
                        "derived": ["pre_tokens"], "covers": ["a1"]},
         "turn_end": {"duration_ms": 1200, "ended_at": "2026-11-16T10:00:01Z"}}
        """.utf8)
        let event = try JSONDecoder.snakeCase.decode(APIEventResponse.self, from: wire).sessionEvent
        #expect(event.item?.kind == "reasoning")

        let data = WebTranscriptView.payloadData(
            serverURL: nil,
            projectionItems: [SessionProjectionItem(
                kind: "event",
                sessionId: "session-1",
                timestamp: "2026-11-16T10:00:00Z",
                event: event,
                continuedFromSessionId: nil,
                continuationKind: nil,
                originLabel: nil,
                parentOriginLabel: nil,
                parentContinuationKind: nil,
                branchedFromEventId: nil
            )],
            subagents: [],
            submittedInputs: [],
            errorMessage: nil,
            liteBodies: LiteBodyState()
        )
        let root = try #require(try JSONSerialization.jsonObject(with: data) as? [String: Any])
        let projection = try #require(root["projection"] as? [String: Any])
        let items = try #require(projection["items"] as? [[String: Any]])
        let sent = try #require(items.first?["event"] as? [String: Any])
        let item = try #require(sent["item"] as? [String: Any])
        #expect(item["kind"] as? String == "reasoning")
        #expect(item["visibility"] as? String == "summary")
        #expect((sent["task_notification"] as? [String: Any])?["task_id"] as? String == "t-1")
        #expect((sent["api_error"] as? [String: Any])?["status_code"] as? Int == 529)
        #expect((sent["turn_end"] as? [String: Any])?["duration_ms"] as? Int == 1200)
        let compaction = try #require(sent["compaction"] as? [String: Any])
        #expect(compaction["key"] as? String == "m1")
        #expect(compaction["pre_tokens"] as? Int == 167_000)
        #expect(compaction["derived"] as? [String] == ["pre_tokens"])
        #expect(compaction["covers"] as? [String] == ["a1"])
    }

    @Test
    func toolInputKeysAreProviderOwnedAndNeverRewritten() throws {
        let projection = try payload(LiteBodyState())
        let items = try #require(projection["items"] as? [[String: Any]])
        let edit = try #require(items.compactMap { $0["event"] as? [String: Any] }.first { $0["tool_name"] as? String == "Edit" })
        let input = try #require(edit["tool_input_json"] as? [String: Any])
        #expect(input.keys.contains("file_path"))
    }

}

import Foundation
import Testing
@testable import Longhouse

/// The mobile detail surface reads a real server payload, not a hand-built
/// domain model. The fixture is emitted from the server's own Pydantic models,
/// so it carries `session_state` in the nested contract shape. Decoding the
/// domain `SessionDetail` straight off the wire silently lost those facts and
/// made every managed Helm session render as a read-only import.
struct SessionWireContractTests {
    private func managedHelmSession() throws -> SessionDetail {
        try #require(TranscriptWire.answer(fixture: "managed-helm-mobile-tail.json").session)
    }

    @Test
    func managedHelmAnswerKeepsControlFacts() throws {
        let detail = try managedHelmSession()

        #expect(detail.stateFacts.mode == "helm")
        #expect(detail.stateFacts.controlOwnership == "owned")
        #expect(detail.stateFacts.controlConnection == "connected")
        #expect(detail.stateFacts.sendInput.isAvailable)
        #expect(detail.stateFacts.activityState == "quiescent")
        #expect(detail.stateFacts.access?.label == "Live control")
    }

    @Test
    func managedHelmAnswerIsSteerableNotReadOnly() throws {
        let detail = try managedHelmSession()

        #expect(detail.canSendLive)
        #expect(!detail.isReadOnly)
        #expect(!detail.isControlOffline)
        #expect(detail.controlHealthMessage == nil)
        #expect(detail.runtimeCapabilityLabel == "Live control")
    }

    @Test
    func aTranscriptAnswerKeepsWhatTheNextAskSends() throws {
        let window = try TranscriptWire.window(fixture: "managed-helm-mobile-tail.json")
        let ask = window.ask()
        #expect(ask.start == "start-cursor")
        #expect(ask.have.utf8.count == window.rows.count * TranscriptAsk.hashLength)
        #expect(window.hasOlder)
        #expect(window.transcriptRevision == 7)
    }

    /// The server refuses a body with fields it does not know.
    @Test
    func anAskSendsOnlyTheFieldsTheServerKnows() throws {
        var ask = TranscriptAsk(start: "c1", have: "aaaaaaaabbbbbbbb")
        ask.extend = 200
        let sent = try #require(JSONSerialization.jsonObject(with: LonghouseAPI.encodeTranscriptAsk(ask)) as? [String: Any])
        #expect(Set(sent.keys) == ["start", "extend", "have", "branch_mode", "session"])
        #expect(sent["branch_mode"] as? String == "head")
        let opening = try #require(
            JSONSerialization.jsonObject(with: LonghouseAPI.encodeTranscriptAsk(TranscriptWindow().ask())) as? [String: Any]
        )
        // Neither `start` nor `limit`: the server sizes the opening.
        #expect(Set(opening.keys) == ["have", "branch_mode", "session"])
    }

    @Test
    func wireEncoderSortsToolInputKeysDeterministically() throws {
        struct WireToolEnvelope: Encodable {
            let toolInputValue: [String: String]
        }

        let payload = WireToolEnvelope(toolInputValue: [
            "zebra": "last",
            "description": "Inspect console runner state",
            "command": "ls -la",
            "alpha": "first",
        ])

        let encoded = try (0..<10).map { _ -> String in
            let data = try JSONEncoder.wire.encode(payload)
            return try #require(String(data: data, encoding: .utf8))
        }

        let expected = #"{"tool_input_json":{"alpha":"first","command":"ls -la","description":"Inspect console runner state","zebra":"last"}}"#
        for sample in encoded {
            #expect(sample == expected)
        }
    }
}

import Foundation

@testable import Longhouse

extension TranscriptAnswer {
    /// What a server whose whole transcript is this workspace's rows answers.
    static func serving(_ workspace: SessionWorkspaceResponse, to ask: TranscriptAsk, revision: Int = 0) -> TranscriptAnswer {
        var whole = ask
        (whole.start, whole.limit, whole.extend) = (nil, nil, nil)
        var transcript = FixtureTranscript(items: workspace.projection.items, openingRows: .max)
        transcript.revision = revision
        return transcript.answer(whole, session: workspace.session)
    }
}

extension TranscriptWindow {
    static func holding(_ items: [SessionProjectionItem]) -> TranscriptWindow {
        let transcript = FixtureTranscript(items: items, openingRows: .max)
        return try! TranscriptWindow().applying(transcript.answer(TranscriptWindow().ask()))
    }
}

extension TranscriptSnapshot {
    init(_ workspace: SessionWorkspaceResponse, lastPubsubSeq: Int? = nil, streamEpoch: String? = nil) {
        self.init(
            detail: workspace.session,
            window: .holding(workspace.projection.items),
            lastPubsubSeq: lastPubsubSeq,
            streamEpoch: streamEpoch
        )
    }
}

enum TranscriptWire {
    /// A session-detail fixture (a `projection` page with its `session`) as
    /// the body of a transcript answer.
    static func answerBody(fixture name: String) throws -> Data {
        let data = try Data(contentsOf: RepoRoot.url()
            .appendingPathComponent("tests/fixtures/session-detail")
            .appendingPathComponent(name))
        let page = try JSONSerialization.jsonObject(with: data) as! [String: Any]
        let projection = page["projection"] as! [String: Any]
        let items = projection["items"] as! [[String: Any]]
        return try JSONSerialization.data(withJSONObject: [
            "session_id": projection["focus_session_id"]!,
            "root_session_id": projection["root_session_id"]!,
            "branch_mode": "head",
            "rows": items.enumerated().map { ["hash": String(format: "%08d", $0.offset), "item": $0.element] },
            "tool_presentations": projection["tool_presentations"] ?? [String: Any](),
            "start": "start-cursor",
            "has_older": true,
            "total": projection["total"]!,
            "transcript_revision": 7,
            "session": page["session"]!,
        ])
    }

    static func answer(fixture name: String) throws -> TranscriptAnswer {
        try LonghouseAPI.decodeSessionTranscript(answerBody(fixture: name))
    }

    static func window(fixture name: String) throws -> TranscriptWindow {
        try TranscriptWindow().applying(answer(fixture: name))
    }
}

import XCTest
@testable import Longhouse

/// End-to-end latency beacons time only a live change reaching the screen.
///
/// Every WebKit render used to be timed against the newest row's timestamp,
/// so a session opened 30 s after its last row read as 30 s of latency, and a
/// wake replayed after the background read as the time away.
final class LiveRenderBeaconTests: XCTestCase {
    private func event(_ id: String) -> SessionEvent {
        SessionEvent(
            id: id,
            role: "assistant",
            contentText: id,
            toolName: nil,
            toolInputJSON: nil,
            toolOutputText: nil,
            toolCallId: nil,
            toolCallState: nil,
            timestamp: "2026-11-29T16:00:00Z",
            inActiveContext: true,
            isHeadBranch: true,
            inputOrigin: nil
        )
    }

    func testOnlyAFanoutStampedFrameThatWasNotReplayedIsLive() {
        XCTAssertTrue(LiveRenderBeacon.isLive(serverFanoutAtMs: 1_796_000_000_000, replayed: nil))
        XCTAssertTrue(LiveRenderBeacon.isLive(serverFanoutAtMs: 1_796_000_000_000, replayed: false))
        XCTAssertFalse(LiveRenderBeacon.isLive(serverFanoutAtMs: 1_796_000_000_000, replayed: true))
        XCTAssertFalse(LiveRenderBeacon.isLive(serverFanoutAtMs: nil, replayed: nil))
        XCTAssertFalse(LiveRenderBeacon.isLive(serverFanoutAtMs: 0, replayed: nil))
    }

    func testTheFirstRenderOfASessionTimesNoRow() {
        XCTAssertNil(LiveRenderBeacon.addedRow(in: [event("a"), event("b")], previouslyRendered: []))
    }

    func testARenderTimesTheNewestRowItAdded() {
        let rendered: Set<String> = ["a", "b"]
        XCTAssertEqual(LiveRenderBeacon.addedRow(in: [event("a"), event("b"), event("c"), event("d")], previouslyRendered: rendered)?.id, "d")
        // A re-render that added nothing (a state change, a refresh) times nothing.
        XCTAssertNil(LiveRenderBeacon.addedRow(in: [event("a"), event("b")], previouslyRendered: rendered))
    }

    func testAReplayedFrameDecodesAsReplayedAndAnOlderServerFrameAsLive() throws {
        func frame(_ extra: String) -> Data {
            Data("""
            {"session_id":"s1","latest_event_id":0,"thread_session_count":1,"latest_event_emitted_at_ms":null,
             "server_fanout_at_ms":1796000000000,"server_now_ms":1796000300000,"pubsub_seq":9,\(extra)
             "transcript_preview":null}
            """.utf8)
        }
        let replayed = try JSONDecoder().decode(SessionWorkspaceStream.WorkspaceChanged.self, from: frame("\"replayed\":true,"))
        XCTAssertEqual(replayed.replayed, true)
        XCTAssertFalse(LiveRenderBeacon.isLive(serverFanoutAtMs: replayed.server_fanout_at_ms, replayed: replayed.replayed))
        let live = try JSONDecoder().decode(SessionWorkspaceStream.WorkspaceChanged.self, from: frame(""))
        XCTAssertNil(live.replayed)
        XCTAssertTrue(LiveRenderBeacon.isLive(serverFanoutAtMs: live.server_fanout_at_ms, replayed: live.replayed))
    }
}

import Foundation
import Testing

@testable import Longhouse

/// Which background work the session dock summarizes, and how. Each case is a detail one
/// of the background-task UI fixtures serves, so the UI tests only show that the dock
/// follows this decision (SessionChatBackgroundTaskUITests: a summary appears, opens its
/// sheet, and leaves after an empty snapshot).
struct SessionDelegationSummaryTests {
    private func summary(ofFixture fixture: String) -> SessionDelegationSummary {
        let detail = ChatUITestWorkspaceClient.makeDetail(
            sessionID: "ui-test-chat-session",
            events: [],
            title: ChatUITestWorkspaceClient.titleForFixture(fixture)
        )
        return SessionDelegationSummary(detail: detail, asOf: Date())
    }

    /// No summary line when there is no background work to speak of: the server reported
    /// none, its empty report has expired (on the server or here), or it reported an
    /// unknown state without ever having observed any work.
    @Test(arguments: [
        "background-tasks-empty",
        "background-tasks-local-expired-empty",
        "background-tasks-expired-empty",
        "background-tasks-unobserved-unknown",
    ])
    func noReportedWorkShowsNoSummary(fixture: String) {
        let summary = summary(ofFixture: fixture)
        #expect(summary.label == nil)
        #expect(!summary.replacesHeadline)
    }

    @Test
    func reportedWorkIsCountedUnderTheParentHeadline() {
        let summary = summary(ofFixture: "background-tasks")
        #expect(summary.label == "Background · 1 agent · 1 command")
        #expect(!summary.presentation.isUnknown)
        #expect(!summary.replacesHeadline, "the parent's own headline stays primary")
        #expect(summary.count == 2)
        #expect(summary.shortLabel == "2 running")
    }

    /// The server counts each piece of work once: a finished agent's leftover
    /// command is a command, not also an agent. Its line wins over the local count.
    @Test
    func theServersCountWinsOverTheLocalOne() throws {
        var detail = ChatUITestWorkspaceClient.makeDetail(
            sessionID: "ui-test-chat-session",
            events: [],
            title: ChatUITestWorkspaceClient.titleForFixture("background-tasks")
        )
        var facts = try #require(detail.stateFacts.delegation)
        facts.summary = "2 commands running (1 left by a finished agent)"
        detail.stateFacts.delegation = facts
        let summary = SessionDelegationSummary(detail: detail, asOf: Date())
        #expect(summary.label == "Background · 2 commands running (1 left by a finished agent)")

        // Past its window the server says what it last saw, and so does the dock.
        detail.stateFacts.delegation = SessionDelegationFacts(
            state: "unknown",
            count: 2,
            kinds: ["shell": 2],
            source: "claude_hook",
            observedAt: "2026-12-09T19:23:00Z",
            validUntil: "2026-12-09T19:53:00Z",
            items: facts.items,
            summary: "Last observed: 2 commands running (1 left by a finished agent)"
        )
        let stale = SessionDelegationSummary(detail: detail, asOf: Date())
        #expect(stale.presentation.isUnknown)
        #expect(stale.label == "Background · Last observed: 2 commands running (1 left by a finished agent)")
    }

    @Test
    func expiredPositiveEvidenceBecomesUnknownRatherThanDisappearing() {
        let summary = summary(ofFixture: "background-tasks-expired-positive")
        #expect(summary.label == "Background work status unknown")
        #expect(summary.count == nil)
        #expect(summary.shortLabel == "Background unknown")
        #expect(summary.presentation.isUnknown)
    }

}

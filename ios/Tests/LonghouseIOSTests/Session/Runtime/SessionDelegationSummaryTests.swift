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
        // The transcript lists the agent; the toolbar has the command.
        #expect(summary.label == "Background · 1 command")
        #expect(summary.hasListedAgents)
        #expect(!summary.presentation.isUnknown)
        #expect(!summary.replacesHeadline, "the parent's own headline stays primary")
        #expect(summary.count == 1)
        #expect(summary.shortLabel == "1 running")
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
        facts = SessionDelegationFacts(
            state: "pending", count: 2, kinds: ["shell": 2], source: "claude_hook",
            observedAt: facts.observedAt, validUntil: facts.validUntil,
            items: facts.items?.filter { $0.kind == "shell" },
            summary: "2 commands running (1 left by a finished agent)"
        )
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

    private func task(_ id: String, kind: String, status: String = "running", parent: String? = nil) -> SessionDelegationTask {
        SessionDelegationTask(
            id: id, kind: kind, status: status, description: id, firstObservedAt: nil,
            startedAt: nil, lastActivityAt: nil, sessionId: nil, parentAgentId: parent
        )
    }

    private func pending(_ items: [SessionDelegationTask], count: Int? = nil) -> SessionDelegationFacts {
        SessionDelegationFacts(
            state: "pending", count: count ?? items.count, kinds: nil, source: nil, observedAt: "2026-12-09T19:23:00Z",
            validUntil: "2099-01-01T00:00:00Z", items: items, summary: "served"
        )
    }

    /// The transcript lists agents at work, so the toolbar is left with nothing to say.
    @Test
    func onlySubagentsShowNoSummary() {
        var detail = ChatUITestWorkspaceClient.makeDetail(
            sessionID: "ui-test-chat-session", events: [], title: ChatUITestWorkspaceClient.titleForFixture("basic")
        )
        detail.stateFacts.delegation = pending([task("agent-a", kind: "subagent")])
        let summary = SessionDelegationSummary(detail: detail, asOf: Date())
        #expect(summary.label == nil)
        #expect(summary.count == nil)
        #expect(summary.hasListedAgents)
        #expect(!summary.replacesHeadline)
    }

    /// A bare count beside a list that names the same agents says them twice.
    @Test
    func aCountOfListedAgentsIsNotRepeated() {
        var detail = ChatUITestWorkspaceClient.makeDetail(
            sessionID: "ui-test-chat-session", events: [], title: ChatUITestWorkspaceClient.titleForFixture("basic")
        )
        detail.stateFacts.delegation = nil
        detail.pendingBackgroundAgentCount = 2
        #expect(SessionDelegationSummary(detail: detail, asOf: Date()).label == "Waiting for 2 background agents to finish")
        let listed = SessionDelegationSummary(detail: detail, listsAgents: true, asOf: Date())
        #expect(listed.label == nil)
        #expect(listed.hasListedAgents)
    }

    @Test
    func besideAgentsKeepsWhatTheTranscriptCannotList() throws {
        let commands = pending([task("sh", kind: "shell")])
        #expect(commands.besideAgents(asOf: Date()) == commands)
        // An expired report lists no one in the transcript, so it stays whole.
        let agents = pending([task("a", kind: "subagent")])
        #expect(agents.besideAgents(asOf: .distantFuture) == agents)
        // No agent at work, so nothing is listed and nothing is taken away.
        let over = pending([task("a", kind: "subagent", status: "completed"), task("sh", kind: "shell", parent: "a")])
        #expect(over.besideAgents(asOf: Date()) == over)
        // A command an agent runs, and an agent nobody can place, are not on its line.
        let mixed = pending([
            task("a", kind: "subagent"), task("sh", kind: "shell", parent: "a"), task("v", kind: "agent", status: "on it"),
        ])
        let left = try #require(mixed.besideAgents(asOf: Date()))
        #expect(left.items?.map(\.id) == ["sh", "v"])
        #expect(left.kinds == ["shell": 1, "agent": 1])
        // The registry can count more than it names.
        let more = try #require(pending([task("a", kind: "subagent")], count: 3).besideAgents(asOf: Date()))
        #expect(more.count == 2)
        #expect(more.items == nil)
        #expect(more.summary == nil)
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

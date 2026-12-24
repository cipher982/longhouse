import XCTest
@testable import Longhouse

/// Mirrors web/src/shared/session/model/__tests__/subagents.test.ts. The two
/// surfaces read the same session, so the binding must agree case for case.
final class SubagentsTests: XCTestCase {
    private static let workflowResult = """
    Workflow launched in background. Task ID: wkjlcxlhn
    Transcript dir: /Users/d/.claude/projects/-p/02b4c48f/subagents/workflows/wf_4f413c80-395
    Script file: /Users/d/.claude/projects/-p/workflows/scripts/cp-wf_4f413c80-395.js
    """

    private func child(
        sessionId: String = "child-1",
        parentToolCallId: String? = nil,
        runId: String? = nil,
        startedAt: String? = "2026-08-25T03:30:00Z",
        endedAt: String? = "2026-08-25T03:31:00Z",
        title: String? = nil,
        firstUserMessagePreview: String? = nil,
        toolCalls: Int = 12,
        finished: Bool? = nil
    ) -> SessionSubagent {
        SessionSubagent(
            sessionId: sessionId,
            provider: "claude",
            parentToolCallId: parentToolCallId,
            runId: runId,
            startedAt: startedAt,
            lastActivityAt: endedAt,
            endedAt: endedAt,
            userMessages: 1,
            assistantMessages: 3,
            toolCalls: toolCalls,
            title: title,
            firstUserMessagePreview: firstUserMessagePreview,
            lastVisibleTextPreview: nil,
            finished: finished
        )
    }

    func testReadsRunIdTheParentToolResultNames() {
        XCTAssertEqual(Subagents.runIds(inToolOutput: Self.workflowResult), ["wf_4f413c80-395"])
        XCTAssertEqual(Subagents.runIds(inToolOutput: "Workflow launched. Task ID: wkjlcxlhn"), [])
        XCTAssertEqual(Subagents.runIds(inToolOutput: nil), [])
    }

    func testBindsTaskChildByTheToolCallItsSidecarNamed() {
        let task = child(sessionId: "task", parentToolCallId: "toolu_a")
        let bound = Subagents.children(from: [task], toolCallId: "toolu_a", toolOutputText: nil)
        XCTAssertEqual(bound.map(\.sessionId), ["task"])
    }

    func testBindsWholeWorkflowRunThroughTheParentToolResult() {
        let workers = [
            child(sessionId: "w1", runId: "wf_4f413c80-395", startedAt: "2026-08-25T03:30:00Z"),
            child(sessionId: "w2", runId: "wf_4f413c80-395", startedAt: "2026-08-25T03:29:00Z"),
        ]
        let bound = Subagents.children(from: workers, toolCallId: "toolu_wf", toolOutputText: Self.workflowResult)
        XCTAssertEqual(bound.map(\.sessionId), ["w2", "w1"])
    }

    func testFailsClosedOnAnUnnamedRun() {
        let orphan = child(sessionId: "w1", runId: "wf_other")
        XCTAssertTrue(Subagents.children(from: [orphan], toolCallId: "toolu_wf", toolOutputText: Self.workflowResult).isEmpty)
        XCTAssertTrue(Subagents.children(from: [orphan], toolCallId: nil, toolOutputText: nil).isEmpty)
    }

    func testNeverBindsByProximity() {
        let worker = child(sessionId: "w1", runId: "wf_4f413c80-395")
        XCTAssertTrue(
            Subagents.children(from: [worker], toolCallId: "toolu_unrelated", toolOutputText: "ran a command").isEmpty
        )
    }

    func testSummaryStatesTheShapeOfTheWork() {
        let workers = [
            child(startedAt: "2026-08-25T03:30:00Z", endedAt: "2026-08-25T03:34:12Z", finished: true),
            child(sessionId: "w2", startedAt: "2026-08-25T03:30:05Z", endedAt: "2026-08-25T03:32:00Z", finished: true),
        ]
        XCTAssertEqual(Subagents.summary(workers), "2 agents · 4m12s")
        XCTAssertEqual(Subagents.summary([child(endedAt: nil)]), "1 agent")
        XCTAssertEqual(Subagents.summary([child()]), "1 agent")
    }

    func testLabelPrefersTitleThenPrompt() {
        XCTAssertEqual(Subagents.label(for: child(title: "Harden the container")), "Harden the container")
        XCTAssertEqual(
            Subagents.label(for: child(firstUserMessagePreview: "You are one of ~22 agents")),
            "You are one of ~22 agents"
        )
        XCTAssertEqual(Subagents.label(for: child(sessionId: "abcdef1234")), "abcdef12")
    }

    func testLabelPrefersDescriptionAndFallsBackToAgentType() {
        let described = SessionSubagent(
            sessionId: "sub-desc",
            provider: "claude",
            parentToolCallId: "toolu_1",
            runId: nil,
            startedAt: nil,
            lastActivityAt: nil,
            endedAt: nil,
            userMessages: 0,
            assistantMessages: 0,
            toolCalls: 0,
            title: "Fallback title",
            firstUserMessagePreview: "Fallback prompt",
            lastVisibleTextPreview: nil,
            agentType: "Explore",
            description: "Inspect transcript builder"
        )
        XCTAssertEqual(Subagents.label(for: described), "Inspect transcript builder")

        let typedOnly = SessionSubagent(
            sessionId: "sub-type",
            provider: "claude",
            parentToolCallId: "toolu_2",
            runId: nil,
            startedAt: nil,
            lastActivityAt: nil,
            endedAt: nil,
            userMessages: 0,
            assistantMessages: 0,
            toolCalls: 0,
            title: nil,
            firstUserMessagePreview: nil,
            lastVisibleTextPreview: nil,
            agentType: "Explore",
            description: nil
        )
        XCTAssertEqual(Subagents.label(for: typedOnly), "Explore")
    }

    func testNestedChildrenWalksParentAgentLineage() {
        let direct = SessionSubagent(
            sessionId: "sub-1",
            provider: "claude",
            parentToolCallId: "toolu_root",
            runId: nil,
            startedAt: "2026-08-25T03:30:00Z",
            lastActivityAt: nil,
            endedAt: nil,
            userMessages: 1,
            assistantMessages: 1,
            toolCalls: 2,
            title: "Root worker",
            firstUserMessagePreview: nil,
            lastVisibleTextPreview: nil,
            providerSessionId: "agent-abc123",
            agentType: "general-purpose",
            spawnDepth: 1
        )
        let grandchild = SessionSubagent(
            sessionId: "sub-2",
            provider: "claude",
            parentToolCallId: nil,
            runId: nil,
            startedAt: "2026-08-25T03:30:10Z",
            lastActivityAt: nil,
            endedAt: nil,
            userMessages: 1,
            assistantMessages: 1,
            toolCalls: 1,
            title: "Grandchild worker",
            firstUserMessagePreview: nil,
            lastVisibleTextPreview: nil,
            parentAgentId: "agent-abc123",
            agentType: "Explore",
            spawnDepth: 2
        )
        let unrelated = child(sessionId: "sub-other", parentToolCallId: "toolu_other")
        let nested = Subagents.nestedChildren(
            of: direct,
            in: [direct, grandchild, unrelated]
        )
        XCTAssertEqual(nested.map(\.sessionId), ["sub-2"])
    }

    func testRosterBindsOnlyExactWorkersAndKeepsOneUnresolvedSpawn() throws {
        let response = try JSONDecoder.snakeCase.decode(SessionSubagentsResponse.self, from: Data("""
        {"session_id":"parent","children":[
            {"session_id":"worker","provider":"codex","provider_session_id":"agent-w1","title":"Inspect files",
             "started_at":"2026-12-01T02:00:00Z","metadata":{"origin_kind":"hatch_automation"}}
        ],"child_references":[
            {"kind":"delegation.spawn","provider_session_id":"w1"},
            {"kind":"delegation.spawn","provider_session_id":"w2","at":"2026-12-01T03:01:00+01:00","metadata":{"role":{},"agent_nickname":"Review"}},
            {"kind":"delegation.spawn","provider_session_id":"agent-w2"},
            {"kind":"delegation.metadata","provider_session_id":"w3"}
        ]}
        """.utf8))
        let facts = try JSONDecoder.snakeCase.decode(SessionDelegationFacts.self, from: Data("""
        {"state":"pending","valid_until":"2099-01-01T00:00:00Z","items":[
            {"id":"w1","kind":"subagent","status":"waiting"},
            {"id":"w3","kind":"shell","status":"running"},
            {"id":"ignored","kind":"agent","status":"running","internal":true},
            {"id":"w4","kind":"teammate","status":"running","session_id":"other","started_at":"2026-12-01T02:02:00Z"}
        ]}
        """.utf8))
        let roster = SubagentRoster(children: response.children, references: response.childReferences ?? [], facts: facts)
        // A Hatch transcript sharing a native ID is a separate automation.
        XCTAssertEqual(roster.entries.map(\.sessionId), ["other", nil, "worker", nil])
        XCTAssertEqual(roster.entries[1].title, "Review")
        XCTAssertEqual(roster.entries[2].child?.metadata?.originKind, "hatch_automation")
        XCTAssertEqual(roster.entries.map { $0.status(at: Date()) }, [.running, .unknown, .unknown, .waiting])
    }

    func testActiveCountExcludesSessionHistory() {
        let history = (0..<46).map { child(sessionId: "past-\($0)", finished: $0 < 33 ? true : nil) }
        XCTAssertEqual(SubagentRoster(children: history).activeCount, 0)
        var live = child(sessionId: "current")
        live.liveStatus = "running"
        let roster = SubagentRoster(children: history + [live])
        XCTAssertEqual(roster.activeCount, 1)
        XCTAssertEqual(roster.entries.count, 47)
    }

    func testRosterExpiresProviderEvidenceWithoutAssumingCompletion() throws {
        let response = try JSONDecoder.snakeCase.decode(SessionSubagentsResponse.self, from: Data("""
        {"session_id":"parent","children":[
            {"session_id":"a","provider":"codex","live_status":"running","finished":false,
             "metadata":{"live_valid_until":"2026-12-01T02:00:00Z","live_current_tool":"Read"}},
            {"session_id":"b","provider":"claude","finished":true,"live_status":"failed"},
            {"session_id":"c","provider":"omp","ended_at":"2026-12-01T02:00:00Z"},
            {"session_id":"d","provider":"claude","finished":true,"live_status":"running"},
            {"session_id":"e","provider":"antigravity","finished":true,"live_status":"cancelled"}
        ]}
        """.utf8))
        let facts = try JSONDecoder.snakeCase.decode(SessionDelegationFacts.self, from: Data("""
        {"state":"pending","valid_until":"2099-01-01T00:00:00Z","items":[
            {"id":"stale","kind":"subagent","session_id":"e","status":"failed"},
            {"id":"stopped","kind":"subagent","session_id":"b","status":"cancelled"},
            {"id":"complete","kind":"subagent","session_id":"f","status":"completed","native_progress":{"status":"running"}},
            {"id":"cancel","kind":"subagent","session_id":"g","status":"stopped","native_progress":{"status":"running"}},
            {"id":"fail","kind":"subagent","session_id":"h","status":"failed","native_progress":{"status":"running"}}
        ]}
        """.utf8))
        let roster = SubagentRoster(children: response.children, facts: facts)
        let deadline = try XCTUnwrap(LonghouseDateParser.parse("2026-12-01T02:00:00Z"))
        let before = deadline.addingTimeInterval(-1)
        XCTAssertEqual(SubagentRoster(children: response.children, facts: facts, now: before).activeCount, 1)
        XCTAssertEqual(SubagentRoster(children: response.children, facts: facts, now: deadline).activeCount, 0)
        XCTAssertEqual(roster.entries.first?.status(at: before), .running)
        XCTAssertEqual(roster.entries.first?.detail(at: before), "Read")
        XCTAssertNil(roster.entries.first?.detail(at: deadline))
        XCTAssertEqual(roster.entries.map { $0.status(at: deadline) }, [
            .unknown, .failed, .unknown, .finished, .cancelled, .finished, .cancelled, .failed,
        ])
        XCTAssertEqual(roster.nextDeadline, deadline)
        let refreshed = response.children.map { $0.expiringLiveStatus(at: deadline) }
        XCTAssertNil(refreshed.first?.liveStatus)
        XCTAssertEqual(refreshed.last?.liveStatus, "cancelled")
        XCTAssertNil(SubagentRoster(children: refreshed).nextDeadline)
    }

    func testOnlyCurrentNamedAgentTasksAugmentTheRoster() throws {
        let facts = try JSONDecoder.snakeCase.decode(SessionDelegationFacts.self, from: Data("""
        {"state":"pending","valid_until":"2026-12-11T08:00:00Z","items":[
          {"id":"missing","kind":"subagent","status":"starting","description":"Warm the cache"},
          {"id":"build","kind":"shell","status":"running"},
          {"id":"private","kind":"subagent","status":"running","internal":true}
        ]}
        """.utf8))
        let deadline = try XCTUnwrap(facts.validUntil.flatMap(LonghouseDateParser.parse))
        let active = SubagentRoster(facts: facts, now: deadline.addingTimeInterval(-1))
        XCTAssertEqual(active.entries.map(\.title), ["Warm the cache"])
        XCTAssertNil(active.entries.first?.sessionId)
        XCTAssertEqual(active.activeCount, 1)
        XCTAssertEqual(active.nextDeadline, deadline)
        XCTAssertEqual(active.entries.first?.status(at: deadline), .unknown)
        XCTAssertTrue(SubagentRoster(facts: facts, now: deadline).entries.isEmpty)
    }

    func testRosterKeepsNestedSessionsScopedEvenWhenNativeIdentityIsReused() throws {
        let response = try JSONDecoder.snakeCase.decode(SessionSubagentsResponse.self, from: Data("""
        {"session_id":"parent","children":[
            {"session_id":"a","provider":"claude","provider_session_id":"agent-x"},
            {"session_id":"b","provider":"claude","provider_session_id":"other"},
            {"session_id":"c","provider":"claude","provider_session_id":"agent-x","parent_session_id":"b","parent_agent_id":"x"},
            {"session_id":"d","provider":"claude","provider_session_id":"agent-x","spawn_depth":2},
            {"session_id":"e","provider":"claude","provider_session_id":"agent-x","parent_agent_id":"unrelated"}
        ]}
        """.utf8))
        let facts = try JSONDecoder.snakeCase.decode(SessionDelegationFacts.self, from: Data("""
        {"state":"pending","valid_until":"2099-01-01T00:00:00Z","items":[{"id":"x","kind":"subagent","status":"running"}]}
        """.utf8))
        let children = response.children
        let roster = SubagentRoster(children: children, facts: facts)
        XCTAssertEqual(roster.entries.first { $0.sessionId == "c" }?.level, 2)
        XCTAssertEqual(roster.entries.filter { $0.status(at: Date()) == .running }.count, 1)
        XCTAssertEqual(roster.entries.first { $0.status(at: Date()) == .running }?.sessionId, "a")
        XCTAssertTrue(Subagents.nestedChildren(of: children[0], in: children).isEmpty)
        XCTAssertEqual(Subagents.nestedChildren(of: children[1], in: children), [children[2]])
    }

    func testRecentOmpOutcomesAreScopedAndReachTheTranscript() throws {
        let response = try JSONDecoder.snakeCase.decode(SessionSubagentsResponse.self, from: Data("""
        {"session_id":"root","children":[
            {"session_id":"a","provider":"omp","provider_session_id":"agent-a","parent_session_id":"root"},
            {"session_id":"b","provider":"omp","provider_session_id":"agent-b","parent_session_id":"root"},
            {"session_id":"c","provider":"omp","provider_session_id":"agent-c","parent_session_id":"b"},
            {"session_id":"d","provider":"omp","provider_session_id":"agent-d","metadata":{"origin_kind":"hatch_automation"}}
        ],"child_references":[{"kind":"delegation.spawn","provider_session_id":"e"}]}
        """.utf8))
        let facts = try JSONDecoder.snakeCase.decode(SessionDelegationFacts.self, from: Data("""
        {"state":"unknown","valid_until":"2026-01-01T00:00:00Z","recent_items":[
            {"id":"a","kind":"subagent","status":"failed","native_progress":{"status":"running"}},
            {"id":"job","session_id":"b","kind":"subagent","status":"completed"},
            {"id":"c","kind":"subagent","status":"failed"},
            {"id":"d","kind":"subagent","status":"failed"},
            {"id":"e","kind":"subagent","status":"aborted"},
            {"id":"missing","kind":"subagent","status":"completed"},
            {"id":"stale","kind":"subagent","session_id":"f","status":"running"}
        ]}
        """.utf8))
        let roster = SubagentRoster(parentSessionId: "root", children: response.children,
                                    references: response.childReferences ?? [], facts: facts)
        XCTAssertEqual(roster.entries.count, 5)
        XCTAssertEqual(roster.entries.first { $0.reference != nil }?.status(at: Date()), .cancelled)
        XCTAssertEqual(roster.transcriptChildren.map(\.finished), [true, true, nil, nil])
        XCTAssertEqual(roster.transcriptChildren.map(\.liveStatus), ["failed", nil, nil, nil])
    }

    func testAmbiguousNativeIdCannotBindOrInventHistory() throws {
        let response = try JSONDecoder.snakeCase.decode(SessionSubagentsResponse.self, from: Data("""
        {"session_id":"root","children":[
            {"session_id":"a","provider":"omp","provider_session_id":"agent-1"},
            {"session_id":"b","provider":"omp","provider_session_id":"1"}
        ]}
        """.utf8))
        let facts = try JSONDecoder.snakeCase.decode(SessionDelegationFacts.self, from: Data("""
        {"state":"pending","valid_until":"2099-01-01T00:00:00Z","recent_items":[{"id":"1","kind":"agent","status":"failed"}],
         "items":[{"id":"1","kind":"agent","status":"running"}]}
        """.utf8))
        let roster = SubagentRoster(children: response.children, facts: facts)
        XCTAssertEqual(roster.entries.map { $0.status(at: Date()) }, [.unknown, .unknown, .running])
        XCTAssertNil(roster.entries.last?.sessionId)
    }

    func testQueuedAndResumedWorkersOverrideOnlyOlderOutcomes() throws {
        let response = try JSONDecoder.snakeCase.decode(SessionSubagentsResponse.self, from: Data("""
        {"session_id":"root","children":[
            {"session_id":"a","provider":"claude","finished":true,"metadata":{"finished_at":"2026-12-10T00:00:00Z"}},
            {"session_id":"b","provider":"omp","finished":true,"last_activity_at":"2026-12-10T00:00:00Z"},
            {"session_id":"c","provider":"omp","live_status":"running","last_activity_at":"2026-12-10T00:00:12Z"},
            {"session_id":"d","provider":"omp","provider_session_id":"d"}
        ]}
        """.utf8))
        let facts = try JSONDecoder.snakeCase.decode(SessionDelegationFacts.self, from: Data("""
        {"state":"pending","valid_until":"2099-01-01T00:00:00Z","items":[
            {"id":"a","session_id":"a","kind":"subagent","status":"running","native_progress":{"observed_at":"2026-12-10T00:00:08Z"}},
            {"id":"b","session_id":"b","kind":"subagent","status":"running","started_at":"2026-12-10T00:00:03Z"},
            {"id":"d","kind":"subagent","status":"queued","native_progress":{"status":"running"}}
        ],"recent_items":[
            {"id":"a","session_id":"a","kind":"subagent","status":"completed","ended_at":"2026-12-10T00:00:00Z"},
            {"id":"c","session_id":"c","kind":"subagent","status":"failed","ended_at":"2026-12-10T00:00:00Z"}
        ]}
        """.utf8))
        let roster = SubagentRoster(children: response.children, facts: facts)
        XCTAssertEqual(roster.entries.map { $0.status(at: Date()) }, [.finished, .running, .running, .queued])
        XCTAssertEqual(roster.transcriptChildren.map(\.liveStatus), ["running", nil, "running", "queued"])
        XCTAssertEqual(roster.transcriptChildren.map(\.finished), [false, true, false, false])
    }
}

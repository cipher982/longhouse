#if DEBUG
import SwiftUI
import UIKit

struct ChatUITestFixture: Sendable {
    let name: String
    let eventCount: Int
    let replayPath: String?

    init(name: String) {
        self.name = name
        replayPath = name == "replay-file" ? UITestHooks.chatFixtureReplayPath : nil
        let defaultCount: Int
        switch name {
        case "stress": defaultCount = 500
        case "benchmark-core": defaultCount = TranscriptBenchmarkTrace.initialRowCount
        default: defaultCount = 80
        }
        eventCount = max(0, UITestHooks.chatFixtureEventCount ?? defaultCount)
    }

    var usesRealtimeStream: Bool {
        name.hasPrefix("assistant-stream") || name == "console-reconcile" || name.hasPrefix("claude-fidelity")
            || name.hasPrefix(ChatUITestWorkspaceClient.consoleToolbarName)
            || name == ChatUITestWorkspaceClient.pagingFloodName || name.hasPrefix("marketing-")
    }
}

actor ChatUITestWorkspaceClient: SessionWorkspaceClient {
    let sessionID: String
    private let fixtureName: String
    static let endedCodexHelmChildID = "ui-test-codex-helm-child"
    /// A Console session with a model, a second machine and another agent to choose. The
    /// suffix picks its state: working, `-idle`, `-question` or `-background`.
    static let consoleToolbarName = "console-toolbar"
    static let consoleToolbarModels = MachineModelCatalog(deviceId: "studio", providers: [
        MachineProviderModels(provider: "claude", configuredDefault: nil, models: [
            MachineModel(
                model: "claude-opus-5-6", label: "Opus 5.6", source: .machine, deviceId: "studio",
                efforts: ["low", "medium", "high"], defaultEffort: "medium"
            ),
        ]),
    ])
    private var nextEventID = 1
    private var events: [SessionEvent]
    private var realtimeContinuation: AsyncStream<SessionWorkspaceStream.Event>.Continuation?
    private var streamingAssistantEventID: Int?
    private var pagingFloodArmed = false

    init(fixture: ChatUITestFixture, sessionID: String = "ui-test-chat-session") {
        self.sessionID = sessionID
        self.fixtureName = fixture.name
        var seedEvents: [SessionEvent] = []
        if let replayPath = fixture.replayPath {
            // A replay run must exercise the actual exported transcript. If the
            // file is missing/unreadable/malformed, surface it loudly rather
            // than silently falling back to synthetic data (which would let a
            // replay QA run pass without the replay).
            if let replayEvents = Self.loadReplayEvents(path: replayPath) {
                seedEvents = replayEvents
            } else {
                seedEvents = [Self.makeEvent(
                    id: 1,
                    role: "assistant",
                    content: "⚠️ Replay fixture failed to load from \(replayPath). Check LONGHOUSE_UI_TEST_CHAT_REPLAY_PATH and the export schema.",
                    timestamp: Self.fixedTimestamp(offset: 0)
                )]
            }
        } else if fixture.name == "benchmark-core" {
            seedEvents = TranscriptBenchmarkTrace.initialEvents()
        } else if fixture.name == Self.pagingFloodName {
            seedEvents = Self.pagingFloodEvents()
        } else if fixture.name == "tools" {
            seedEvents = Self.toolFixtureEvents()
        } else if fixture.name == "provider-notification" {
            seedEvents = Self.providerNotificationFixtureEvents()
        } else if fixture.name == "marketing-inventory" || fixture.name == "marketing-checkout" {
            // The two campaigns share a turn structure. Capture each stage on a
            // fresh launch so there is no race against a streaming response.
            let messages = fixture.name == "marketing-checkout" ? [
                ("user", "Why does the checkout test fail about one run in ten?"),
                ("assistant", "Two tests share a cached cart. I’ll give each test a fresh cart."),
                ("assistant", "The checkout test passed 10 runs in a row."),
                ("user", "Try 100 runs in random order."),
                ("assistant", "100 runs passed. No shared carts and no failures."),
            ] : [
                ("user", "Fix the off-by-one bug in count_items in inventory.py, then run the tests."),
                ("assistant", "The loop starts at index 1, so it skips the first shelf. I’ll fix it and run the tests."),
                ("assistant", "Fixed count_items. The loop now covers every shelf and all three tests pass."),
                ("user", "Add a test for an empty shelf, then rerun the tests"),
                ("assistant", "Added test_count_items_empty. All four inventory tests pass."),
            ]
            seedEvents = messages.prefix(fixture.eventCount).enumerated().map { index, message in
                Self.makeEvent(
                    id: index + 1, role: message.0, content: message.1,
                    timestamp: Self.fixedTimestamp(offset: index * 30)
                )
            }
        } else if fixture.name == "marketing" {
            seedEvents = Self.marketingFixtureEvents()
        } else if fixture.name == "lite-bodies" {
            seedEvents = Self.liteBodiesFixtureEvents()
        } else if fixture.name == "narration" {
            seedEvents = Self.narrationFixtureEvents()
        } else if fixture.name == "background-completion-receipts" {
            seedEvents = Self.backgroundCompletionReceiptFixtureEvents()
        } else if fixture.name == "claude-fidelity" || fixture.name == "claude-fidelity-sheet" {
            seedEvents = Self.claudeFidelityFixtureEvents()
        } else {
            // Every assistant reply ends a turn, and the provider stamps each
            // one; the fixture carries that so the footer is part of what the
            // captures and UI tests see. Benchmarks keep the bare shape.
            let stampsTurns = !fixture.name.hasPrefix("benchmark") && fixture.name != "render-storm"
            for index in 0..<fixture.eventCount {
                let role = index.isMultiple(of: 2) ? "user" : "assistant"
                let timestamp = Self.fixedTimestamp(offset: index)
                seedEvents.append(Self.makeEvent(
                    id: index + 1,
                    role: role,
                    content: Self.messageText(index: index, role: role, fixtureName: fixture.name),
                    timestamp: timestamp,
                    turnEnd: role == "assistant" && stampsTurns
                        ? SessionTurnEnd(durationMs: 129_299, endedAt: timestamp, messageCount: nil)
                        : nil
                ))
            }
        }
        events = seedEvents.map { $0.withFixtureCallText() }
        nextEventID = (seedEvents.compactMap(\.legacyNumericId).max() ?? 0) + 1
    }

    func sessionContinuationTargets(id: String) async throws -> SessionContinuationTargetsResponse {
        guard fixtureName.hasPrefix(Self.consoleToolbarName) else {
            return SessionContinuationTargetsResponse(
                provider: "", originDeviceId: nil, originMachineName: nil, targets: []
            )
        }
        func target(_ id: String, origin: Bool) -> SessionContinuationTarget {
            SessionContinuationTarget(
                deviceId: id, machineName: id, online: true, isOrigin: origin,
                mechanism: "native_fork", defaultCwd: "/Users/example/git/zerg", workspaces: [],
                providerAvailable: true, otherProviders: origin ? ["codex"] : nil, unavailableReason: nil
            )
        }
        return SessionContinuationTargetsResponse(
            provider: "claude", originDeviceId: "studio", originMachineName: "studio",
            targets: [target("studio", origin: true), target("laptop", origin: false)]
        )
    }

    func sessionDetail(id: String) async throws -> SessionDetail {
        if let delayMs = UITestHooks.mobileDetailDelayMs, delayMs > 0 {
            try? await Task.sleep(nanoseconds: UInt64(delayMs) * 1_000_000)
        }
        return Self.makeDetail(
            sessionID: id,
            events: events,
            title: Self.titleForSession(fixtureName: fixtureName, sessionID: id)
        )
    }

    func sessionSubagents(id: String) async throws -> SessionSubagentsResponse {
        guard id == sessionID, fixtureName.hasPrefix("claude-fidelity") || fixtureName.hasPrefix("subagent-") else {
            return SessionSubagentsResponse(sessionId: id, children: [])
        }
        var children = Self.claudeFidelitySubagents(parentSessionId: id)
        if fixtureName == "subagent-history" {
            for index in children.indices {
                children[index].finished = true
                children[index].liveStatus = nil
            }
        }
        if fixtureName == "subagent-roster" {
            for (index, status) in ["failed", "completed"].enumerated() {
                children.append(SessionSubagent(
                    sessionId: "fixture-\(status)", provider: "claude", parentToolCallId: nil, runId: nil,
                    startedAt: Self.claudeFidelityTimestamp(secondsAgo: 3600 + Double(index) * 90),
                    lastActivityAt: Self.claudeFidelityTimestamp(secondsAgo: 30), endedAt: nil,
                    userMessages: 1, assistantMessages: 1, toolCalls: 1,
                    title: index == 0 ? "Run the smoke suite" : "Audit the fixture data",
                    firstUserMessagePreview: nil,
                    lastVisibleTextPreview: index == 0 ? "The test runner exited with code 1." : "All 12 examples passed.",
                    finished: true, liveStatus: status
                ))
            }
        }
        return SessionSubagentsResponse(sessionId: id, children: children)
    }

    func sessionResumeIntent(id: String) async throws -> SessionResumeIntent {
        guard fixtureName == "ended-codex-helm" else {
            throw LonghouseAPIError.requestFailed
        }
        return SessionResumeIntent(
            sessionId: id,
            provider: "codex",
            machineId: "cinder",
            machineLabel: "cinder",
            cwd: "/Users/example/code",
            available: true,
            reason: nil,
            argv: ["longhouse", "codex", "--cwd", "/Users/example/code", "--resume-session", id],
            command: "longhouse codex --cwd /Users/example/code --resume-session \(id)",
            handoff: "terminal_command"
        )
    }

    func createSessionBranch(
        id: String,
        message: String,
        clientRequestId: String
    ) async throws -> SessionBranch {
        guard fixtureName == "ended-codex-helm", !message.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            throw LonghouseAPIError.requestFailed
        }
        return SessionBranch(
            sessionId: Self.endedCodexHelmChildID,
            threadId: "ui-test-codex-helm-child-thread",
            turnId: "ui-test-codex-helm-child-turn",
            runId: "ui-test-codex-helm-child-run",
            state: "created",
            created: true
        )
    }

    private static func titleForSession(fixtureName: String, sessionID: String) -> String {
        if fixtureName == "subagent-roster", sessionID != "ui-test-chat-session" {
            return "Checking release tag"
        }
        guard fixtureName == "ended-codex-helm",
              sessionID == endedCodexHelmChildID else {
            return titleForFixture(fixtureName)
        }
        return "Codex Helm branch"
    }


    func sessionWorkspace(id: String, limit: Int, branchMode: String) async throws -> SessionWorkspaceResponse {
        Self.makeWorkspace(
            sessionID: id,
            events: events,
            title: Self.titleForSession(fixtureName: fixtureName, sessionID: id)
        )
    }

    func sessionOpeningTail(id: String, speculative: Bool) async throws -> SessionMobileTailResponse {
        try await sessionMobileTail(
            id: id, limit: fixtureName == Self.pagingFloodName ? 200 : 50, offset: 0,
            branchMode: "head", snapshotEventId: nil, cursor: nil
        )
    }

    func sessionMobileTail(
        id: String,
        limit: Int,
        offset: Int,
        branchMode: String,
        snapshotEventId: String?,
        cursor: String?
    ) async throws -> SessionMobileTailResponse {
        if let delayMs = UITestHooks.mobileTailDelayMs, delayMs > 0 {
            try? await Task.sleep(nanoseconds: UInt64(delayMs) * 1_000_000)
        }
        if fixtureName == Self.pagingFloodName {
            var end = events.count
            if let cursor {
                guard let at = events.firstIndex(where: { $0.cursor == cursor }) else {
                    throw LonghouseAPIError.requestFailed
                }
                end = at
            }
            return pagingResponse(id: id, range: max(0, end - limit)..<end, afterCursor: false)
        }
        if fixtureName == "subagent-roster", id != sessionID {
            let event = Self.makeEvent(
                id: 1, role: "assistant", content: "Worker session \(id)", timestamp: Self.fixedTimestamp(offset: 0)
            )
            return Self.makeMobileTail(
                sessionID: id, events: [event], total: 1, pageOffset: 0, snapshotEventId: "1",
                title: Self.titleForSession(fixtureName: fixtureName, sessionID: id)
            )
        }
        let page = fixtureName == "benchmark-core"
            ? (events: events, pageOffset: 0)
            : Self.tailPage(events: events, limit: limit, offset: offset)
        return Self.makeMobileTail(
            sessionID: id,
            events: page.events,
            total: events.count,
            pageOffset: page.pageOffset,
            snapshotEventId: events.compactMap(\.legacyNumericId).max().map(String.init),
            title: Self.titleForSession(fixtureName: fixtureName, sessionID: id)
        )
    }

    func sendInput(id: String, text: String, intent: String, clientRequestId: String) async throws -> SessionInputResponse {
        if fixtureName == "helm-channel-reconcile" {
            // The durable echo waits until the test has checked the optimistic row and writes the
            // trigger file, or 20 s without one: a fixed 20 s was most of that test's run.
            let deadline = Date().addingTimeInterval(20)
            while Date() < deadline {
                if let trigger = UITestHooks.chatFixtureTriggerPath, FileManager.default.fileExists(atPath: trigger) { break }
                try await Task.sleep(nanoseconds: 50_000_000)
            }
        } else {
            try await Task.sleep(nanoseconds: 650_000_000)
        }
        let inputID = nextEventID
        if fixtureName != "console-sent-unlinked" {
            events.append(Self.makeEvent(
                id: nextEventID,
                role: "user",
                content: text,
                timestamp: ISO8601DateFormatter().string(from: Date()),
                // The storage boundary strips Claude channel framing, then links
                // this event to the accepted receipt by client_request_id.
                inputOrigin: SessionInputOrigin(
                    authoredVia: .longhouse,
                    sessionInputId: ["console-reconcile", "helm-channel-reconcile"].contains(fixtureName)
                        ? nil
                        : inputID,
                    clientRequestId: clientRequestId
                )
            ))
            nextEventID += 1
        }
        if fixtureName == "console-reconcile" {
            Task {
                try? await Task.sleep(nanoseconds: 1_500_000_000)
                self.appendAssistantMessage("Console fixture durable reply.")
                self.emitWorkspaceChanged()
            }
            return SessionInputResponse(
                outcome: .sent,
                inputId: nil,
                liveInputId: nil,
                clientRequestId: clientRequestId,
                turn: ConsoleTurnReceipt(
                    isFresh: true,
                    origin: "user",
                    receiptId: nil,
                    runId: "fixture-run",
                    startedAt: nil,
                    state: "active",
                    transcriptStartedAt: nil,
                    turnId: "fixture-turn"
                ),
                intent: .auto,
                queued: []
            )
        }
        if fixtureName == "console-sent-unlinked" {
            return SessionInputResponse(
                outcome: .sent,
                disposition: .accepted,
                inputId: nil,
                liveInputId: nil,
                clientRequestId: clientRequestId,
                turn: ConsoleTurnReceipt(
                    isFresh: true,
                    origin: "user",
                    receiptId: nil,
                    runId: "fixture-completed-run",
                    startedAt: nil,
                    state: "completed",
                    transcriptStartedAt: nil,
                    turnId: "fixture-completed-turn"
                ),
                intent: .auto,
                queued: []
            )
        }
        return SessionInputResponse(
            outcome: .sent,
            inputId: inputID,
            liveInputId: nil,
            clientRequestId: clientRequestId,
            intent: SessionInputIntent(rawValue: intent) ?? .auto,
            queued: []
        )
    }

    func sendInputMultipart(
        id: String,
        text: String,
        intent: String,
        attachments: [ComposerAttachment],
        clientRequestId: String
    ) async throws -> SessionInputResponse {
        try await sendInput(id: id, text: text, intent: intent, clientRequestId: clientRequestId)
    }

    func postRenderBeacon(_ payload: RenderBeaconReporter.Payload) async {}

    nonisolated func streamSource() -> SessionWorkspaceStreamSource {
        SessionWorkspaceStreamSource(
            start: { self.startRealtimeStream() },
            stop: { await self.stopRealtimeStream() },
            clockSkewMs: { 0 }
        )
    }

    nonisolated func startRealtimeStream() -> AsyncStream<SessionWorkspaceStream.Event> {
        AsyncStream { continuation in
            Task {
                await self.attachRealtimeContinuation(continuation)
            }
        }
    }

    nonisolated func stopRealtimeStream() async {
        await finishRealtimeStream()
    }

    private func finishRealtimeStream() {
        realtimeContinuation?.finish()
        realtimeContinuation = nil
    }

    /// Returns the projection item id (`SessionViewModel.items`) the appended
    /// reply will have once a reload shows it.
    @discardableResult
    func appendAssistantMessage(_ text: String) -> String {
        let endedAt = ISO8601DateFormatter().string(from: Date())
        let rowID = "event:\(nextEventID)"
        events.append(Self.makeEvent(
            id: nextEventID,
            role: "assistant",
            content: text,
            timestamp: endedAt,
            // Every provider turn ends with its own accounting; the fixture
            // reply carries one so the footer is part of the served shape.
            turnEnd: SessionTurnEnd(durationMs: 129_299, endedAt: endedAt, messageCount: nil)
        ))
        nextEventID += 1
        return rowID
    }

    func streamAssistantMessage(chunks: [String], intervalNanoseconds: UInt64) async {
        for chunk in chunks {
            upsertStreamingAssistantMessage(chunk)
            emitWorkspaceChanged()
            try? await Task.sleep(nanoseconds: intervalNanoseconds)
        }
    }

    func runTranscriptBenchmarkTrace(
        onUpdate: @MainActor @Sendable (Int, String) async -> Void,
        onScrollCheckpoint: @MainActor @Sendable (Int) async -> Void
    ) async -> TranscriptBenchmarkTraceResult {
        precondition(fixtureName == "benchmark-core")
        var updateCount = 0

        for snapshot in TranscriptBenchmarkTrace.streamingSnapshots() {
            upsertStreamingAssistantMessage(snapshot)
            updateCount += 1
            await applyBenchmarkUpdate(onUpdate, revision: updateCount, operation: "stream")
            if updateCount == 20 {
                await onScrollCheckpoint(updateCount)
            }
        }

        for ordinal in 1...3 {
            let callID = "benchmark-tool-\(ordinal)"
            let callEventID = nextEventID
            events.append(TranscriptBenchmarkTrace.toolCallEvent(
                id: callEventID,
                callID: callID,
                ordinal: ordinal,
                state: .running
            ))
            nextEventID += 1
            updateCount += 1
            await applyBenchmarkUpdate(onUpdate, revision: updateCount, operation: "tool_running")

            if let index = events.firstIndex(where: { $0.id == String(callEventID) }) {
                events[index] = TranscriptBenchmarkTrace.toolCallEvent(
                    id: callEventID,
                    callID: callID,
                    ordinal: ordinal,
                    state: .completed
                )
            }
            events.append(TranscriptBenchmarkTrace.toolResultEvent(
                id: nextEventID,
                callID: callID,
                ordinal: ordinal
            ))
            nextEventID += 1
            updateCount += 1
            await applyBenchmarkUpdate(onUpdate, revision: updateCount, operation: "tool_completed")
        }

        events.insert(contentsOf: TranscriptBenchmarkTrace.olderEvents(), at: 0)
        updateCount += 1
        await applyBenchmarkUpdate(onUpdate, revision: updateCount, operation: "prepend")

        let finalID = nextEventID
        events.append(TranscriptBenchmarkTrace.messageEvent(
            id: finalID,
            role: "assistant",
            content: "Benchmark trace complete after \(updateCount) renderer updates.",
            timestampOffset: TranscriptBenchmarkTrace.initialRowCount + finalID
        ))
        nextEventID += 1
        updateCount += 1
        await applyBenchmarkUpdate(onUpdate, revision: updateCount, operation: "append_final")

        return TranscriptBenchmarkTraceResult(
            updateCount: updateCount,
            expectedLatestItemID: "prose:\(finalID)"
        )
    }

    private func applyBenchmarkUpdate(
        _ onUpdate: @MainActor @Sendable (Int, String) async -> Void,
        revision: Int,
        operation: String
    ) async {
        let startedAt = DispatchTime.now().uptimeNanoseconds
        await onUpdate(revision, operation)
        let elapsed = DispatchTime.now().uptimeNanoseconds - startedAt
        if TranscriptBenchmarkTrace.streamingIntervalNanoseconds > elapsed {
            try? await Task.sleep(
                nanoseconds: TranscriptBenchmarkTrace.streamingIntervalNanoseconds - elapsed
            )
        }
    }

    private func attachRealtimeContinuation(
        _ continuation: AsyncStream<SessionWorkspaceStream.Event>.Continuation
    ) {
        realtimeContinuation?.finish()
        realtimeContinuation = continuation
        if fixtureName == Self.pagingFloodName, !pagingFloodArmed,
           let trigger = UITestHooks.chatFixtureTriggerPath {
            pagingFloodArmed = true
            Task {
                while !FileManager.default.fileExists(atPath: trigger) {
                    try? await Task.sleep(nanoseconds: 100_000_000)
                }
                self.floodAndFinishTheRunningCall()
            }
        }
        continuation.yield(.connected(SessionWorkspaceStream.Connected(
            session_id: sessionID,
            server_now_ms: Int64(Date().timeIntervalSince1970 * 1000)
        )))
        continuation.onTermination = { [weak self] _ in
            Task { await self?.clearRealtimeContinuation() }
        }
    }

    private func clearRealtimeContinuation() {
        realtimeContinuation = nil
    }

    private func upsertStreamingAssistantMessage(_ text: String) {
        if let eventID = streamingAssistantEventID,
           let index = events.firstIndex(where: { $0.legacyNumericId == eventID }) {
            events[index] = Self.makeEvent(
                id: eventID,
                role: "assistant",
                content: text,
                timestamp: ISO8601DateFormatter().string(from: Date())
            )
            return
        }

        let eventID = nextEventID
        streamingAssistantEventID = eventID
        events.append(Self.makeEvent(
            id: eventID,
            role: "assistant",
            content: text,
            timestamp: ISO8601DateFormatter().string(from: Date())
        ))
        nextEventID += 1
    }

    // MARK: paging-flood

    /// `paging-flood`: a call left running near the top of a run of 360 calls,
    /// far above the latest window. On the trigger it finishes and 60 more
    /// calls run, more than one window, while the reader holds every row.
    nonisolated static let pagingFloodName = "paging-flood"

    private static func pagingFloodEvents() -> [SessionEvent] {
        var events = [
            pagingMessage(1, role: "user", "Run every check in the repo and fix what fails."),
            pagingMessage(2, role: "assistant", "Starting the integration suite in the background, then the rest."),
            pagingCall(3, command: "make test-integration", state: .running),
        ]
        for id in 4...363 {
            events.append(pagingCall(id, command: "make check-\(id)", state: .completed))
        }
        events.append(pagingMessage(364, role: "assistant", "First pass done; the integration suite is still running."))
        return events
    }

    private func floodAndFinishTheRunningCall() {
        if let at = events.firstIndex(where: { $0.id == "3" }) {
            events[at] = Self.pagingCall(3, command: "make test-integration", state: .completed)
        }
        for id in 365...424 {
            events.append(Self.pagingCall(id, command: "make check-\(id)", state: .completed))
        }
        events.append(Self.pagingMessage(425, role: "assistant", "Second pass done. The integration suite passed."))
        nextEventID = 426
        emitWorkspaceChanged()
    }

    private static func pagingMessage(_ id: Int, role: String, _ text: String) -> SessionEvent {
        SessionEvent(
            id: id, role: role, contentText: text, toolName: nil, toolInputJSON: nil,
            toolOutputText: nil, toolCallId: nil, toolCallState: nil,
            timestamp: fixedTimestamp(offset: id), inActiveContext: true, isHeadBranch: true,
            inputOrigin: nil, cursor: "c\(id)"
        )
    }

    private static func pagingCall(_ id: Int, command: String, state: ToolCallState) -> SessionEvent {
        SessionEvent(
            id: id, role: "assistant", contentText: nil, toolName: "Bash",
            toolInputJSON: ["command": .string(command)],
            toolOutputText: state == .running ? nil : "ok", toolCallId: "fixture-call-\(id)",
            toolCallState: state, timestamp: fixedTimestamp(offset: id), inActiveContext: true,
            isHeadBranch: true, inputOrigin: nil, cursor: "c\(id)"
        ).withFixtureCallText()
    }

    /// Cursor paging as the host serves it: the rows before a cursor (or the
    /// latest window), or the rows after one (a delta).
    private func pagingResponse(id: String, range: Range<Int>, afterCursor: Bool) -> SessionMobileTailResponse {
        let page = Array(events[range])
        let hasMore = afterCursor ? range.upperBound < events.count : range.lowerBound > 0
        let tail = Self.makeMobileTail(
            sessionID: id,
            events: page,
            total: events.count,
            pageOffset: range.lowerBound,
            snapshotEventId: events.compactMap(\.legacyNumericId).max().map(String.init),
            title: Self.titleForSession(fixtureName: fixtureName, sessionID: id)
        )
        var projection = tail.projection
        projection.generationId = "fixture-generation"
        projection.hasMore = hasMore
        projection.nextCursor = hasMore ? (afterCursor ? page.last?.cursor : page.first?.cursor) : nil
        return SessionMobileTailResponse(
            session: tail.session,
            projection: projection,
            snapshotEventId: tail.snapshotEventId,
            pageAnchor: afterCursor ? "start" : nil
        )
    }

    func sessionMobileTailDelta(id: String, afterCursor: String, limit: Int) async throws -> SessionMobileTailResponse? {
        guard fixtureName == Self.pagingFloodName else { return nil }
        guard let at = events.firstIndex(where: { $0.cursor == afterCursor }) else {
            throw LonghouseAPIError.requestFailed
        }
        return pagingResponse(id: id, range: (at + 1)..<min(events.count, at + 1 + limit), afterCursor: true)
    }

    private func emitWorkspaceChanged() {
        let latestID = events.last?.legacyNumericId ?? 0
        realtimeContinuation?.yield(.changed(SessionWorkspaceStream.WorkspaceChanged(
            session_id: sessionID,
            latest_event_id: latestID,
            thread_session_count: 1,
            latest_event_emitted_at_ms: Int64(Date().timeIntervalSince1970 * 1000),
            server_fanout_at_ms: Int64(Date().timeIntervalSince1970 * 1000),
            server_now_ms: Int64(Date().timeIntervalSince1970 * 1000),
            pubsub_seq: latestID,
            transcript_preview: nil
        )))
    }

    private static func makeWorkspace(
        sessionID: String,
        events: [SessionEvent],
        title: String = "Chat UI Fixture"
    ) -> SessionWorkspaceResponse {
        let detail = makeDetail(sessionID: sessionID, events: events, title: title)
        let projectionItems = events.map { event in
            SessionProjectionItem(
                kind: "event",
                sessionId: sessionID,
                timestamp: event.timestamp,
                event: event,
                continuedFromSessionId: nil,
                continuationKind: nil,
                originLabel: nil,
                parentOriginLabel: nil,
                parentContinuationKind: nil,
                branchedFromEventId: nil
            )
        }
        return SessionWorkspaceResponse(
            session: detail,
            thread: SessionThreadResponse(
                rootSessionId: sessionID,
                headSessionId: sessionID,
                sessions: [detail]
            ),
            projection: SessionProjectionResponse(
                rootSessionId: sessionID,
                focusSessionId: sessionID,
                headSessionId: sessionID,
                pathSessionIds: [sessionID],
                items: projectionItems,
                total: projectionItems.count,
                pageOffset: 0,
                branchMode: "head",
                abandonedEvents: 0
            )
        )
    }

    private static func makeMobileTail(
        sessionID: String,
        events: [SessionEvent],
        total: Int,
        pageOffset: Int,
        snapshotEventId: String?,
        title: String = "Chat UI Fixture"
    ) -> SessionMobileTailResponse {
        let detail = makeDetail(sessionID: sessionID, events: events, title: title)
        let projectionItems = withInputRows(events.map { event in
            SessionProjectionItem(
                kind: "event",
                sessionId: sessionID,
                timestamp: event.timestamp,
                event: event,
                continuedFromSessionId: nil,
                continuationKind: nil,
                originLabel: nil,
                parentOriginLabel: nil,
                parentContinuationKind: nil,
                branchedFromEventId: nil
            )
        }, receipts: detail.inputReceipts ?? [], sessionID: sessionID)
        return SessionMobileTailResponse(
            session: detail,
            projection: SessionProjectionResponse(
                rootSessionId: sessionID,
                focusSessionId: sessionID,
                headSessionId: sessionID,
                pathSessionIds: [sessionID],
                items: projectionItems,
                total: total,
                pageOffset: pageOffset,
                branchMode: "head",
                abandonedEvents: 0
            ),
            snapshotEventId: snapshotEventId
        )
    }

    /// Receipts served as input rows (`inputs=rows`), placed the way the
    /// server places a settled one: after the newest row saved by the time it
    /// was accepted, and after inputs accepted earlier at the same place.
    /// It models settled receipts only (the background-completion fixture);
    /// tail placement and linked receipts are the server's, tested there.
    private static func withInputRows(
        _ items: [SessionProjectionItem],
        receipts: [SessionInputReceipt],
        sessionID: String
    ) -> [SessionProjectionItem] {
        guard !receipts.isEmpty else { return items }
        let ordered = receipts.enumerated()
            .sorted { ($0.element.createdAt ?? "", $0.offset) < ($1.element.createdAt ?? "", $1.offset) }
            .map(\.element)
        var out = items
        for receipt in ordered {
            let at = receipt.createdAt ?? ""
            var index = out.lastIndex(where: { !$0.isInputRow && $0.timestamp <= at }).map { $0 + 1 } ?? 0
            while index < out.count, out[index].isInputRow { index += 1 }
            out.insert(
                SessionProjectionItem(
                    kind: "input", sessionId: sessionID, timestamp: at, event: nil,
                    continuedFromSessionId: nil, continuationKind: nil, originLabel: nil,
                    parentOriginLabel: nil, parentContinuationKind: nil, branchedFromEventId: nil,
                    input: receipt, placement: "anchored"
                ),
                at: index
            )
        }
        return out
    }

    private static func tailPage(events: [SessionEvent], limit: Int, offset: Int) -> (events: [SessionEvent], pageOffset: Int) {
        let total = events.count
        let pageOffset = max(0, total - limit - offset)
        let end = max(0, total - offset)
        guard pageOffset < end else {
            return ([], pageOffset)
        }
        return (Array(events[pageOffset..<end]), pageOffset)
    }

    /// Session header title for a given fixture. Marketing captures want a
    /// realistic session title, not the test-harness label.
    static func titleForFixture(_ fixtureName: String) -> String {
        switch fixtureName {
        case "background-completion-receipts":
            return "Background Completion Receipts"
        case "narration":
            return "Flaky OAuth refresh test"
        case "marketing-checkout":
            return "Fix the flaky checkout test"
        case "marketing-inventory":
            return "Fix the inventory count"
        case "marketing":
            return "Wire up OAuth refresh flow"
        case "ended-codex-helm":
            return "Ended Codex Helm"
        case "loading-long-title":
            return "A very long session title that must stay inside the navigation bar"
        case "helm-channel-reconcile":
            return "Helm Send Reconciliation"
        case "image-paste":
            return "Image Paste"
        case "console-toolbar":
            return "Fix iOS chat scroll position on load"
        case "console-toolbar-idle":
            return "Fix iOS chat scroll position (idle)"
        case "console-toolbar-background":
            return "Fix iOS chat scroll position (background)"
        case "console-toolbar-question":
            return "Fix iOS chat scroll position (question)"
        case "background-tasks":
            return "Background Tasks"
        case "background-tasks-sheet":
            return "Background Tasks (sheet)"
        case "background-tasks-recent-sheet":
            return "Background Tasks (empty) (recent)"
        case "background-tasks-recent-stale-sheet":
            return "Background Tasks (stale) (recent)"
        case "background-tasks-timeline":
            return "Background Tasks (timeline)"
        case "background-tasks-attention":
            return "Background Tasks (attention)"
        case "background-tasks-timeline-stale":
            return "Background Tasks (timeline) (stale)"
        case "background-tasks-transition":
            return "Background Tasks"
        case "background-tasks-empty":
            return "Background Tasks (empty)"
        case "background-tasks-local-expired-empty":
            return "Background Tasks (local expired empty)"
        case "background-tasks-stale":
            return "Background Tasks (stale)"
        case "background-tasks-expired-positive":
            return "Background Tasks (expired positive)"
        case "background-tasks-expired-empty":
            return "Background Tasks (expired empty)"
        case "background-tasks-unobserved-unknown":
            return "Background Tasks (unobserved unknown)"
        case "claude-fidelity", "claude-fidelity-sheet":
            return "Claude Code Fidelity"
        default:
            return "Chat UI Fixture"
        }
    }

    static func makeDetail(
        sessionID: String,
        events: [SessionEvent],
        title: String = "Chat UI Fixture"
    ) -> SessionDetail {
        // Marketing captures must not leak test-harness copy into the chrome.
        let isInventory = title == titleForFixture("marketing-inventory")
        let isCheckout = title == titleForFixture("marketing-checkout")
        let isMarketing = isInventory || isCheckout || title == titleForFixture("marketing")
        let isEndedCodexHelm = title == titleForFixture("ended-codex-helm")
        let isHelmChannelReconcile = title == titleForFixture("helm-channel-reconcile")
        let isClaudeFidelity = title == titleForFixture("claude-fidelity")
        let isConsoleToolbar = title.hasPrefix("Fix iOS chat scroll position")
        let isConsoleQuestion = title == titleForFixture("console-toolbar-question")
        let isConsoleWorking = title == titleForFixture("console-toolbar")
        let isTimelineDelegation = title.contains("Background Tasks (timeline)")
        let isAttentionDelegation = title == titleForFixture("background-tasks-attention")
        let isBackgroundCompletionReceipts = title == titleForFixture("background-completion-receipts")
        let isWorkingSession = isHelmChannelReconcile || isClaudeFidelity || isConsoleWorking || ((isInventory || isCheckout) && events.count == 4)
        let composerPlaceholder = isMarketing || (isConsoleToolbar && !isConsoleWorking)
            ? "Message"
            : "Steer this turn"
        let idleDetail = isWorkingSession
            ? "Working on the current turn"
            : (isMarketing ? "Waiting for input" : "Waiting for UI test input")
        let available = SessionStateAction(state: "available", reason: nil)
        let unavailable = SessionStateAction(state: "unavailable", reason: "fixture_not_granted")
        var detail = SessionDetail(
            id: sessionID,
            title: title,
            provider: (isInventory || isCheckout || isWorkingSession || isConsoleToolbar || title == titleForFixture("narration")) ? "claude" : "codex",
            project: isInventory ? "demo-repo" : (isCheckout ? "shop-api" : (isClaudeFidelity ? "control-plane" : (isConsoleToolbar ? "zerg" : "longhouse"))),
            cwd: isClaudeFidelity ? "/Users/davidrose/git/zerg/control-plane" : "/Users/example/git/zerg/longhouse",
            gitBranch: "main",
            summary: title,
            summaryTitle: title,
            presenceState: isEndedCodexHelm ? "ended" : (isWorkingSession ? "thinking" : "idle"),
            presenceTool: nil,
            status: isEndedCodexHelm ? "ended" : (isWorkingSession ? "thinking" : "idle"),
            lastActivityAt: events.last?.timestamp,
            displayPhase: isEndedCodexHelm ? "Ended" : (isWorkingSession ? "Thinking" : "Idle"),
            activeTool: nil,
            homeLabel: isEndedCodexHelm ? "misleading-home" : "MacBook",
            originLabel: isEndedCodexHelm ? "misleading-origin" : "UI test",
            capabilities: SessionCapabilities(
                canFollowUp: true,
                canSteerActiveTurn: isWorkingSession,
                defaultInputIntent: "auto",
                composerPlaceholder: composerPlaceholder,
                composerDisabledReason: nil,
                attachImages: title == titleForFixture("image-paste")
            ),
            runtimeDisplay: SessionRuntimeDisplay(
                truthTier: "live",
                signalTier: "none",
                state: isEndedCodexHelm ? "ended" : (isClaudeFidelity ? "running" : (isWorkingSession ? "thinking" : "idle")),
                tone: isEndedCodexHelm ? "ended" : (isClaudeFidelity ? "running" : (isWorkingSession ? "thinking" : "idle")),
                headline: isEndedCodexHelm ? "Ended" : (isClaudeFidelity ? "Using Bash" : (isWorkingSession ? "Thinking" : "Idle")),
                detail: isEndedCodexHelm ? "Run ended" : idleDetail,
                phaseLabel: isEndedCodexHelm ? "Ended" : (isClaudeFidelity ? "Using Bash" : (isWorkingSession ? "Thinking" : "Idle")),
                compactToolLabel: isClaudeFidelity ? "Bash" : nil,
                isLive: !isEndedCodexHelm,
                isExecuting: isWorkingSession,
                needsAttention: false,
                isIdle: !isWorkingSession && !isEndedCodexHelm,
                isStalled: false,
                isManagedLocalTruth: true,
                hasSignal: true,
                controlPath: "managed",
                activityRecency: isEndedCodexHelm ? "historical" : "live",
                lifecycle: isEndedCodexHelm ? "ended" : "open",
                hostState: "online",
                terminalReason: isEndedCodexHelm ? "provider_exit" : nil,
                pauseRequest: isConsoleQuestion ? Self.consoleQuestion(sessionID: sessionID) : nil
            ),
            stateFacts: DefaultUnknownSessionStateFacts(
                wrappedValue: SessionStateFacts(
                    contractVersion: 1,
                    presentationPolicyVersion: 1,
                    mode: isConsoleToolbar ? "console" : "helm",
                    dispositionState: "open",
                    dispositionCloseReason: nil,
                    launchState: nil,
                    runLifecycle: isEndedCodexHelm ? "ended" : "running",
                    activityState: isEndedCodexHelm ? "ended" : (isClaudeFidelity ? "running" : (isWorkingSession ? "thinking" : "quiescent")),
                    activityRawKind: nil,
                    activityTool: isClaudeFidelity ? "Bash" : nil,
                    activitySource: nil,
                    activityObservedAt: isConsoleWorking ? Self.claudeFidelityTimestamp(secondsAgo: 0) : isClaudeFidelity ? Self.claudeFidelityTimestamp(secondsAgo: 2) : nil,
                    // A host always serves a deadline with known activity; without one the app reads it as expired.
                    activityValidUntil: isTimelineDelegation ? "2000-01-01T00:00:00Z" : (isClaudeFidelity || isConsoleWorking ? Self.claudeFidelityTimestamp(secondsAgo: -3600) : "2099-01-01T00:00:00Z"),
                    controlOwnership: "owned",
                    controlConnection: "connected",
                    workingSet: "open",
                    unread: false,
                    lastResultAt: nil,
                    lastResultOutcome: nil,
                    startTurn: isEndedCodexHelm ? unavailable : available,
                    sendInput: isEndedCodexHelm
                        ? SessionStateAction(state: "unavailable", reason: "run_ended")
                        : available,
                    interrupt: isConsoleToolbar && !isConsoleWorking ? unavailable : available,
                    terminate: available,
                    reattach: unavailable,
                    resume: isEndedCodexHelm ? available : unavailable,
                    branch: isEndedCodexHelm ? available : unavailable,
                    pendingInteractionKind: isAttentionDelegation || isConsoleQuestion ? "question" : nil,
                    pendingInteractionCanRespond: isAttentionDelegation || isConsoleQuestion ? true : nil,
                    transcriptConvergence: "current",
                    primary: title == titleForFixture("console-toolbar-background") ? SessionStateLabel(
                        key: "delegated_work", label: "Waiting on 5 commands", tone: "active",
                        observedAt: Self.claudeFidelityTimestamp(secondsAgo: 2)
                    ) : SessionStateLabel(
                        key: isEndedCodexHelm ? "ended" : (isAttentionDelegation || isConsoleQuestion ? "needs_answer" : (isTimelineDelegation ? "delegated_work" : (isClaudeFidelity ? "running_tool" : (isWorkingSession ? "thinking" : "idle")))),
                        label: isEndedCodexHelm ? "Ended" : (isAttentionDelegation || isConsoleQuestion ? "Needs your answer" : (isTimelineDelegation ? "Background · 1 agent · 1 command" : (isClaudeFidelity ? "Using Bash" : (isWorkingSession ? "Thinking" : "Idle")))),
                        tone: isEndedCodexHelm ? "quiet" : (isAttentionDelegation || isConsoleQuestion ? "blocked" : (isTimelineDelegation ? "active" : (isClaudeFidelity ? "running" : (isWorkingSession ? "thinking" : "idle")))),
                        observedAt: isClaudeFidelity ? Self.claudeFidelityTimestamp(secondsAgo: 2) : nil
                    ),
                    access: SessionStateLabel(key: "live_control", label: "Live control", tone: "live", observedAt: nil),
                    transcript: nil,
                    commitSeq: nil
                ).withMirroredSignal()
            ),
            deviceId: isConsoleToolbar ? "studio" : (isEndedCodexHelm ? "cinder" : (isClaudeFidelity ? "cinder" : nil))
        )
        if isConsoleToolbar {
            detail.selectedModel = "claude-opus-5-6"
            detail.selectedEffort = "medium"
            detail.usageLatest = SessionUsageLatest(
                label: "Opus 5.6", model: "claude-opus-5-6", effort: "medium",
                contextTokens: 230_000, contextWindow: 1_000_000, usedPercent: 23, costUsd: 4.12
            )
            if title == titleForFixture("console-toolbar-background") {
                let until = Self.claudeFidelityTimestamp(secondsAgo: -3600)
                detail.stateFacts.delegation = SessionDelegationFacts(
                    state: "pending", count: 5, kinds: ["shell": 5], source: "ui_fixture",
                    observedAt: Self.claudeFidelityTimestamp(secondsAgo: 2), validUntil: until, items: nil,
                    summary: "5 commands running"
                )
            }
            if isConsoleWorking {
                detail.stateFacts.turn = SessionTurnState(
                    startedAt: Self.claudeFidelityTimestamp(secondsAgo: 30), activeCallCount: 1
                )
            }
        }
        if isClaudeFidelity {
            detail.recap = SessionRecap(
                text: "Auditing Claude Code fidelity: 2 subagents running, 1 monitor watching QA.",
                at: Self.claudeFidelityTimestamp(secondsAgo: 10)
            )
            detail.usageLatest = SessionUsageLatest(
                label: "Opus 5.5 · 126k ctx",
                model: "claude-opus-5-5",
                effort: "high",
                contextTokens: 126_000,
                contextWindow: 1_000_000,
                contextWindowSource: "derived",
                outputTokens: 27,
                thinkingTokens: 320,
                usedPercent: 12.6,
                costUsd: 53.89,
                cumulativeDurationMs: 28_860_000,
                rateLimits: [SessionRateLimit(kind: "5h", percentUsed: 84, resetsAt: Self.claudeFidelityTimestamp(secondsAgo: -7200))],
                at: Self.claudeFidelityTimestamp(secondsAgo: 2)
            )
            detail.permissionMode = "bypassPermissions"
            detail.worktree = SessionWorktree(
                name: "claude-fidelity",
                branch: "feat/claude-fidelity",
                path: "/Users/davidrose/git/_wt/longhouse-claude-fidelity",
                originalCwd: "/Users/davidrose/git/zerg/longhouse",
                originalBranch: "main"
            )
            detail.sessionCrons = [
                SessionCron(id: "cron-qa", schedule: "*/5 * * * *", recurring: true, prompt: "Watch CI QA")
            ]
            detail.pendingBackgroundAgentCount = 2
            detail.stateFacts.delegation = Self.claudeFidelityDelegation()
        }
        if isBackgroundCompletionReceipts {
            detail.inputReceipts = Self.backgroundCompletionReceipts()
        }
        if title.hasPrefix("Background Tasks") {
            let positiveExpired = title.contains("(stale)") || title.contains("(expired positive)")
            let serverEmptyExpired = title.contains("(expired empty)")
            let localEmptyExpired = title.contains("(local expired empty)")
            let unobservedUnknown = title.contains("(unobserved unknown)")
            let emptyExpired = serverEmptyExpired || localEmptyExpired
            let empty = title.contains("(empty)") || emptyExpired
            let observedAt = unobservedUnknown ? nil : Self.fixedTimestamp(offset: -20)
            let validUntil = positiveExpired || emptyExpired
                ? "2000-01-01T00:00:00Z"
                : "2099-01-01T00:00:00Z"
            let tasks: [SessionDelegationTask] = empty
                ? []
                : [
                    SessionDelegationTask(
                        id: "agent-1",
                        kind: "subagent",
                        status: "running",
                        description: "Review the exact child transcript",
                        firstObservedAt: Self.fixedTimestamp(offset: -18),
                        startedAt: Self.fixedTimestamp(offset: -16),
                        lastActivityAt: Self.fixedTimestamp(offset: -2),
                        sessionId: "019fc50b-1111-4111-8111-111111111111",
                        userMessages: 1, assistantMessages: 4, toolCalls: 12,
                        registeredAt: Self.fixedTimestamp(offset: -20),
                        nativeProgress: SessionDelegationProgress(
                            observedAt: Self.fixedTimestamp(offset: -3),
                            status: "running",
                            currentTool: "Read",
                            lastIntent: "Inspect reconnect evidence",
                            toolCount: 14, requests: 6, tokens: 4200,
                            contextTokens: nil, contextWindow: nil, durationMs: 8000
                        )
                    ),
                    SessionDelegationTask(
                        id: "shell-1",
                        kind: "shell",
                        status: "queued",
                        description: "Collect fixture metadata",
                        firstObservedAt: Self.fixedTimestamp(offset: -15),
                        startedAt: nil,
                        lastActivityAt: Self.fixedTimestamp(offset: -5),
                        sessionId: nil
                    ),
                ]
            let serverUnknown = unobservedUnknown || positiveExpired || serverEmptyExpired
            detail.stateFacts.delegation = SessionDelegationFacts(
                state: serverUnknown ? "unknown" : (empty ? "none" : "pending"),
                count: serverUnknown || localEmptyExpired ? nil : tasks.count,
                kinds: serverUnknown || localEmptyExpired ? nil : (empty ? [:] : ["subagent": 1, "shell": 1]),
                source: "ui_fixture",
                observedAt: observedAt,
                validUntil: validUntil,
                items: positiveExpired || unobservedUnknown ? nil : tasks,
                recentItems: !title.contains("(recent)") ? nil : [
                    SessionDelegationTask(
                        id: "finished-command", kind: "shell", status: "failed",
                        description: "Completed provider command", firstObservedAt: Self.fixedTimestamp(offset: -20),
                        startedAt: nil, lastActivityAt: nil, sessionId: nil,
                        registeredAt: Self.fixedTimestamp(offset: -20), endedAt: Self.fixedTimestamp(offset: -4)
                    )
                ]
            )
        }
        return detail
    }

    private static func consoleQuestion(sessionID: String) -> SessionPauseRequest {
        SessionPauseRequest(
            id: "pause-1", sessionId: sessionID, runtimeKey: "claude:ui-test", kind: "structured_question",
            status: "pending", provider: "claude", canRespond: true,
            title: "Which build should go to the phone?", summary: nil, toolName: "AskUserQuestion",
            questions: [SessionPauseQuestion(
                id: "q1", header: "Build", question: "Which build should go to the phone?", multiSelect: false,
                options: [
                    SessionPauseQuestionOption(description: nil, label: "The one on main", value: nil),
                    SessionPauseQuestionOption(description: nil, label: "This branch", value: nil),
                ]
            )],
            occurredAt: nil, lastSeenAt: nil, resolvedAt: nil, expiresAt: nil
        )
    }

    private static func claudeFidelityDelegation() -> SessionDelegationFacts {
        let tasks: [SessionDelegationTask] = [
            SessionDelegationTask(
                id: "sub-1",
                kind: "subagent",
                status: "waiting",
                description: "Waiting on Claude terminal-truth output",
                firstObservedAt: claudeFidelityTimestamp(secondsAgo: 3203),
                startedAt: claudeFidelityTimestamp(secondsAgo: 3203),
                lastActivityAt: claudeFidelityTimestamp(secondsAgo: 40),
                sessionId: "019fc50b-2222-4222-8222-222222222221",
                userMessages: 1,
                assistantMessages: 3,
                toolCalls: 9,
                registeredAt: claudeFidelityTimestamp(secondsAgo: 3203),
                nativeProgress: SessionDelegationProgress(
                    observedAt: claudeFidelityTimestamp(secondsAgo: 40),
                    status: "waiting",
                    currentTool: "Read",
                    lastIntent: "Waiting on sub-step",
                    toolCount: 11,
                    requests: 5,
                    tokens: 194_200,
                    contextTokens: 84_000,
                    contextWindow: 1_000_000,
                    durationMs: 3_203_000
                ),
                agentType: "general-purpose",
                model: "claude-opus-5-5",
                isFork: true,
                parentAgentId: nil,
                spawnDepth: 1
            ),
            SessionDelegationTask(
                id: "sub-2",
                kind: "subagent",
                status: "running",
                description: "Checking release v0.1.80 tag",
                firstObservedAt: claudeFidelityTimestamp(secondsAgo: 1688),
                startedAt: claudeFidelityTimestamp(secondsAgo: 1688),
                lastActivityAt: claudeFidelityTimestamp(secondsAgo: 3),
                sessionId: "019fc50b-2222-4222-8222-222222222222",
                userMessages: 1,
                assistantMessages: 2,
                toolCalls: 4,
                registeredAt: claudeFidelityTimestamp(secondsAgo: 1688),
                nativeProgress: SessionDelegationProgress(
                    observedAt: claudeFidelityTimestamp(secondsAgo: 3),
                    status: "running",
                    currentTool: "Bash",
                    lastIntent: "Verify live hook output",
                    toolCount: 4,
                    requests: 2,
                    tokens: 116_500,
                    contextTokens: 42_000,
                    contextWindow: 1_000_000,
                    durationMs: 1_688_000
                ),
                agentType: "Explore",
                model: "claude-sonnet-4-6",
                isFork: false,
                parentAgentId: "sub-1",
                spawnDepth: 2
            ),
            SessionDelegationTask(
                id: "shell-fidelity-1",
                kind: "shell",
                status: "running",
                description: "Cargo test workspace",
                firstObservedAt: claudeFidelityTimestamp(secondsAgo: 940),
                startedAt: claudeFidelityTimestamp(secondsAgo: 940),
                lastActivityAt: claudeFidelityTimestamp(secondsAgo: 5),
                sessionId: nil
            ),
            SessionDelegationTask(
                id: "monitor-fidelity-1",
                kind: "monitor",
                status: "watching",
                description: "Watch hosted-live-qa.yml run",
                firstObservedAt: claudeFidelityTimestamp(secondsAgo: 620),
                startedAt: claudeFidelityTimestamp(secondsAgo: 620),
                lastActivityAt: claudeFidelityTimestamp(secondsAgo: 1),
                sessionId: nil
            ),
        ]
        return SessionDelegationFacts(
            state: "pending",
            count: tasks.count,
            kinds: ["subagent": 2, "shell": 1, "monitor": 1],
            source: "claude_hook",
            observedAt: claudeFidelityTimestamp(secondsAgo: 1),
            validUntil: claudeFidelityTimestamp(secondsAgo: -3600),
            items: tasks
        )
    }

    private static func claudeFidelitySubagents(parentSessionId: String) -> [SessionSubagent] {
        [
            SessionSubagent(
                sessionId: "019fc50b-2222-4222-8222-222222222221",
                provider: "claude",
                parentToolCallId: "toolu_agent_1",
                runId: nil,
                startedAt: claudeFidelityTimestamp(secondsAgo: 3203),
                lastActivityAt: claudeFidelityTimestamp(secondsAgo: 40),
                endedAt: nil,
                userMessages: 1,
                assistantMessages: 3,
                toolCalls: 9,
                title: "Waiting on Claude terminal-truth output",
                firstUserMessagePreview: "Audit Claude Code fidelity",
                lastVisibleTextPreview: "Checking live hooks",
                providerSessionId: "agent-sub-1",
                parentSessionId: parentSessionId,
                parentAgentId: nil,
                agentType: "general-purpose",
                description: "Waiting on Claude terminal-truth output",
                model: "claude-opus-5-5",
                isFork: true,
                spawnDepth: 1,
                finished: false,
                liveStatus: "waiting",
                durationMs: 3_203_000,
                inputTokens: 160_000,
                outputTokens: 34_200,
                totalTokens: 194_200,
                contextTokens: 84_000,
                contextWindow: 1_000_000
            ),
            SessionSubagent(
                sessionId: "019fc50b-2222-4222-8222-222222222222",
                provider: "claude",
                parentToolCallId: nil,
                runId: nil,
                startedAt: claudeFidelityTimestamp(secondsAgo: 1688),
                lastActivityAt: claudeFidelityTimestamp(secondsAgo: 3),
                endedAt: nil,
                userMessages: 1,
                assistantMessages: 2,
                toolCalls: 4,
                title: "Checking release v0.1.80 tag",
                firstUserMessagePreview: "Check Swift payload mapping",
                lastVisibleTextPreview: nil,
                providerSessionId: "agent-sub-2",
                parentSessionId: parentSessionId,
                parentAgentId: "019fc50b-2222-4222-8222-222222222221",
                agentType: "Explore",
                description: "Checking release v0.1.80 tag",
                model: "claude-sonnet-4-6",
                isFork: false,
                spawnDepth: 2,
                finished: false,
                liveStatus: "running",
                durationMs: 1_688_000,
                inputTokens: 98_000,
                outputTokens: 18_500,
                totalTokens: 116_500,
                contextTokens: 42_000,
                contextWindow: 1_000_000
            ),
        ]
    }

    private static func claudeFidelityFixtureEvents() -> [SessionEvent] {
        [
            SessionEvent(
                id: 1,
                role: "user",
                contentText: "Audit Claude Code fidelity across backend and mobile.",
                toolName: nil, toolInputJSON: nil, toolOutputText: nil, toolCallId: nil, toolCallState: nil,
                timestamp: claudeFidelityTimestamp(secondsAgo: 120), inActiveContext: true, isHeadBranch: true, inputOrigin: nil
            ),
            SessionEvent(
                id: 2,
                role: "system",
                contentText: "Thinking:\nChecking live Claude subagents, monitors, and usage telemetry.",
                interactionKind: "provider_reasoning",
                toolName: nil, toolInputJSON: nil, toolOutputText: nil, toolCallId: nil, toolCallState: nil,
                timestamp: claudeFidelityTimestamp(secondsAgo: 112), inActiveContext: true, isHeadBranch: true, inputOrigin: nil
            ),
            SessionEvent(
                id: 3,
                role: "system",
                contentText: nil,
                interactionKind: "provider_reasoning",
                toolName: nil, toolInputJSON: nil, toolOutputText: nil, toolCallId: nil, toolCallState: nil,
                timestamp: claudeFidelityTimestamp(secondsAgo: 108), inActiveContext: true, isHeadBranch: true, inputOrigin: nil,
                reasoningWithheld: true
            ),
            SessionEvent(
                id: 4,
                role: "assistant",
                contentText: "Spawning background subagent workers while keeping main loop responsive.",
                toolName: nil, toolInputJSON: nil, toolOutputText: nil, toolCallId: nil, toolCallState: nil,
                timestamp: claudeFidelityTimestamp(secondsAgo: 100), inActiveContext: true, isHeadBranch: true, inputOrigin: nil,
                messagePhase: "commentary"
            ),
            SessionEvent(
                id: 5,
                role: "assistant",
                contentText: nil,
                toolName: "Agent",
                toolInputJSON: [
                    "description": .string("Waiting on Claude terminal-truth output"),
                    "subagent_type": .string("general-purpose"),
                ],
                toolOutputText: "Running make test-engine and checking hook state",
                toolCallId: "toolu_agent_1",
                toolCallState: .running,
                timestamp: claudeFidelityTimestamp(secondsAgo: 42), inActiveContext: true, isHeadBranch: true, inputOrigin: nil,
                toolIntent: "Audit Claude Code fidelity"
            ),
            SessionEvent(
                id: 6,
                role: "system",
                contentText: "Background agent \"Parity audit\" finished",
                interactionKind: "provider_notification",
                toolName: nil, toolInputJSON: nil, toolOutputText: nil, toolCallId: nil, toolCallState: nil,
                timestamp: claudeFidelityTimestamp(secondsAgo: 35), inActiveContext: true, isHeadBranch: true, inputOrigin: nil,
                taskNotification: [
                    "task_id": .string("task_parity_1"),
                    "status": .string("completed"),
                    "summary": .string("Agent \"Parity audit\" finished"),
                    "duration_ms": .int(2_088_000),
                    "subagent_tokens": .int(194_200),
                    "tool_uses": .int(18),
                    "result": .string("All 7 transcript signal surfaces verified across engine, API, Web, and iOS."),
                ]
            ),
            SessionEvent(
                id: 7,
                role: "system",
                contentText: "Waiting for 2 background agents to finish",
                interactionKind: "provider_notification",
                toolName: nil, toolInputJSON: nil, toolOutputText: nil, toolCallId: nil, toolCallState: nil,
                timestamp: claudeFidelityTimestamp(secondsAgo: 28), inActiveContext: true, isHeadBranch: true, inputOrigin: nil,
                waitingBackgroundAgents: 2
            ),
            SessionEvent(
                id: 8,
                role: "system",
                contentText: "Rate limit warning: retry in 5s",
                interactionKind: "provider_notification",
                toolName: nil, toolInputJSON: nil, toolOutputText: nil, toolCallId: nil, toolCallState: nil,
                timestamp: claudeFidelityTimestamp(secondsAgo: 20), inActiveContext: true, isHeadBranch: true, inputOrigin: nil,
                apiError: [
                    "message": .string("Rate limit warning: retry in 5s"),
                    "retry_attempt": .int(1),
                    "max_retries": .int(3),
                    "retry_in_ms": .int(5000),
                ]
            ),
            SessionEvent(
                id: 9,
                role: "system",
                contentText: "Context microcompacted",
                interactionKind: "compaction_boundary",
                toolName: nil, toolInputJSON: nil, toolOutputText: nil, toolCallId: nil, toolCallState: nil,
                timestamp: claudeFidelityTimestamp(secondsAgo: 12), inActiveContext: true, isHeadBranch: true, inputOrigin: nil,
                compaction: APICompactionResponse(
                    covers: [],
                    derived: [],
                    durationMs: nil,
                    key: "mc-9",
                    kind: "micro",
                    legacy: nil,
                    part: "marker",
                    postTokens: nil,
                    preTokens: 180_000,
                    summary: nil,
                    summaryTokens: nil,
                    tokensSaved: 42_000,
                    trigger: "auto"
                )
            ),
            SessionEvent(
                id: 10,
                role: "assistant",
                contentText: "Main loop is ready. Subagents continue streaming progress in the runtime dock.",
                toolName: nil, toolInputJSON: nil, toolOutputText: nil, toolCallId: nil, toolCallState: nil,
                timestamp: claudeFidelityTimestamp(secondsAgo: 2), inActiveContext: true, isHeadBranch: true, inputOrigin: nil,
                turnEnd: SessionTurnEnd(
                    durationMs: 41_200,
                    endedAt: claudeFidelityTimestamp(secondsAgo: 2),
                    messageCount: 2,
                    outcome: "completed",
                    stopHookContinued: false,
                    stopHookSummary: "Checked clean"
                ),
                messagePhase: "final_answer"
            ),
        ]
    }

    private static func makeEvent(
        id: Int,
        role: String,
        content: String,
        timestamp: String,
        inputOrigin: SessionInputOrigin? = nil,
        turnEnd: SessionTurnEnd? = nil
    ) -> SessionEvent {
        SessionEvent(
            id: id,
            role: role,
            contentText: content,
            toolName: nil,
            toolInputJSON: nil,
            toolOutputText: nil,
            toolCallId: nil,
            toolCallState: nil,
            timestamp: timestamp,
            inActiveContext: true,
            isHeadBranch: true,
            inputOrigin: inputOrigin,
            turnEnd: turnEnd
        )
    }

    /// Assistant prose brackets the served receipts, which the fixture serves
    /// as input rows among these rows (`withInputRows`), not provider rows.
    private static func backgroundCompletionReceiptFixtureEvents() -> [SessionEvent] {
        [
            makeEvent(
                id: 1,
                role: "assistant",
                content: "Assistant reply before background work.",
                timestamp: fixedTimestamp(offset: 0)
            ),
            makeEvent(
                id: 2,
                role: "assistant",
                content: "Assistant reply between completion notices.",
                timestamp: fixedTimestamp(offset: 2)
            ),
            makeEvent(
                id: 3,
                role: "assistant",
                content: "Assistant reply after completion notices.",
                timestamp: fixedTimestamp(offset: 4)
            ),
        ]
    }

    /// These are served receipts, not synthetic provider-notification timeline
    /// events. Their creation times interleave with the fixture's replies.
    private static func backgroundCompletionReceipts() -> [SessionInputReceipt] {
        [
            SessionInputReceipt(
                clientRequestId: "close:background-completion-fixture",
                intent: "auto",
                status: "delivered",
                createdAt: fixedTimestamp(offset: 3),
                eventId: nil,
                text: "Stopped 1 background task: package the report. Longhouse couldn't confirm all its processes exited, and left any that remain alone.",
                origin: "longhouse",
                turnState: "completed"
            ),
            SessionInputReceipt(
                clientRequestId: "wake:background-completion-fixture:1",
                intent: "auto",
                status: "delivered",
                createdAt: fixedTimestamp(offset: 1),
                eventId: nil,
                text: "Background task finished: Background command \"Run the checks\" completed (exit code 0)",
                origin: "wake",
                turnState: "completed"
            ),
            SessionInputReceipt(
                clientRequestId: "wake:background-completion-fixture:2",
                intent: "auto",
                status: "delivered",
                createdAt: fixedTimestamp(offset: 1),
                eventId: nil,
                text: "Background task finished: Background command \"Run the checks\" completed (exit code 0)",
                origin: "wake",
                turnState: "completed"
            ),
            SessionInputReceipt(
                clientRequestId: "wake:background-completion-fixture:3",
                intent: "auto",
                status: "delivered",
                createdAt: fixedTimestamp(offset: 1),
                eventId: nil,
                text: "Background task finished: Background command \"Run the checks\" completed (exit code 0)",
                origin: "wake",
                turnState: "completed"
            ),
        ]
    }

    /// A realistic mixed transcript that exercises the redesign's demoted
    /// tool-row CSS and shared-model pairing: assistant prose, a paired
    /// tool call+result, a passive group, and a dropped (orphaned) tool call.
    private static func toolFixtureEvents() -> [SessionEvent] {
        var events: [SessionEvent] = []
        var id = 0
        func next() -> Int { id += 1; return id }
        func ts() -> String { fixedTimestamp(offset: id) }

        events.append(SessionEvent(
            id: next(), role: "user",
            contentText: "Find who renamed the ticket after the meeting and retry the MR state.",
            toolName: nil, toolInputJSON: nil, toolOutputText: nil, toolCallId: nil,
            toolCallState: nil, timestamp: ts(), inActiveContext: true, isHeadBranch: true, inputOrigin: nil
        ))
        events.append(SessionEvent(
            id: next(), role: "assistant",
            contentText: "Now I can see exactly what Alex did. Two new blocker tickets appeared: **PROJ-101** and **PROJ-102**. Let me pull those.",
            toolName: nil, toolInputJSON: nil, toolOutputText: nil, toolCallId: nil,
            toolCallState: nil, timestamp: ts(), inActiveContext: true, isHeadBranch: true, inputOrigin: nil
        ))
        // Paired tool call + result.
        let callId = "call-jira-1"
        events.append(SessionEvent(
            id: next(), role: "assistant", contentText: nil,
            toolName: "getJiraIssue", toolInputJSON: nil, toolOutputText: nil, toolCallId: callId,
            toolCallState: .completed, timestamp: ts(), inActiveContext: true, isHeadBranch: true, inputOrigin: nil
        ))
        events.append(SessionEvent(
            id: next(), role: "tool", contentText: nil,
            toolName: "getJiraIssue", toolInputJSON: nil,
            toolOutputText: "PROJ-101: blocked on MR rename by Alex at 18:42.",
            toolCallId: callId, toolCallState: .completed, timestamp: ts(),
            inActiveContext: true, isHeadBranch: true, inputOrigin: nil
        ))
        // A Bash call with a large-ish output (the "work is not noise" case).
        let bashId = "call-bash-1"
        events.append(SessionEvent(
            id: next(), role: "assistant", contentText: nil,
            toolName: "Bash", toolInputJSON: nil, toolOutputText: nil, toolCallId: bashId,
            toolCallState: .completed, timestamp: ts(), inActiveContext: true, isHeadBranch: true, inputOrigin: nil
        ))
        events.append(SessionEvent(
            id: next(), role: "tool", contentText: nil,
            toolName: "Bash", toolInputJSON: nil,
            toolOutputText: String(repeating: "git log line for changelog parsing\n", count: 12),
            toolCallId: bashId, toolCallState: .completed, timestamp: ts(),
            inActiveContext: true, isHeadBranch: true, inputOrigin: nil
        ))
        // A dropped/orphaned tool call — no matching result (the trust case).
        events.append(SessionEvent(
            id: next(), role: "assistant", contentText: nil,
            toolName: "mcp__atlassian__getJiraIssue", toolInputJSON: nil, toolOutputText: nil,
            toolCallId: "call-dropped-1", toolCallState: .dropped, timestamp: ts(),
            inActiveContext: true, isHeadBranch: true, inputOrigin: nil
        ))
        events.append(SessionEvent(
            id: next(), role: "assistant",
            contentText: "The MR was renamed by Alex at 18:42, then moved back to In Review.",
            toolName: nil, toolInputJSON: nil, toolOutputText: nil, toolCallId: nil,
            toolCallState: nil, timestamp: ts(), inActiveContext: true, isHeadBranch: true, inputOrigin: nil
        ))
        return events
    }

    /// The served shape of OMP background-job results and a Claude task
    /// notice: `system` rows with `interaction_kind=provider_notification`,
    /// text bounded by the server (header, an elision line, the output's tail),
    /// between tool rows. Session 352dfbc4 filled the viewport with these.
    private static func providerNotificationFixtureEvents() -> [SessionEvent] {
        var id = 0
        func next() -> Int { id += 1; return id }
        func ts() -> String { fixedTimestamp(offset: id) }
        func notice(_ text: String) -> SessionEvent {
            SessionEvent(
                id: next(),
                role: "system",
                contentText: text,
                interactionKind: "provider_notification",
                toolName: nil,
                toolInputJSON: nil,
                toolOutputText: nil,
                toolCallId: nil,
                toolCallState: nil,
                timestamp: ts(),
                inActiveContext: true,
                isHeadBranch: true,
                inputOrigin: nil
            )
        }
        func tool(_ name: String, output: String, callId: String) -> [SessionEvent] {
            [
                SessionEvent(
                    id: next(), role: "assistant", contentText: nil,
                    toolName: name, toolInputJSON: nil, toolOutputText: nil, toolCallId: callId,
                    toolCallState: .completed, timestamp: ts(), inActiveContext: true, isHeadBranch: true, inputOrigin: nil
                ),
                SessionEvent(
                    id: next(), role: "tool", contentText: nil,
                    toolName: name, toolInputJSON: nil, toolOutputText: output, toolCallId: callId,
                    toolCallState: .completed, timestamp: ts(), inActiveContext: true, isHeadBranch: true, inputOrigin: nil
                ),
            ]
        }

        let ompLong = [
            "Background job bg_96 has completed.",
            "…",
            "ered job: zerg-tenant-data-reserve (cron=*/5 * * * *, enabled=True)",
            "2026-09-30 15:24:21,974 [INFO] sauron.jobs.registry: Registered job: llm-bench-opencode-dry-run (cron=0 9 * * *, enabled=False)",
            "2026-09-30 15:24:21,974 [INFO] sauron.jobs.registry: Registered job: llm-bench-discovery (cron=0 7 * * *, enabled=False)",
            "2026-09-30 15:24:21,974 [INFO] sauron.jobs.registry: Registered job: llm-bench-provider-discovery (cron=0 7 * * *, enabled=True)",
            "2026-09-30 15:24:21,975 [INFO] sauron.jobs.registry: Registered job: llm-bench-health (cron=0 8 * * *, enabled=False)",
            "2026-09-30 15:24:21,975 [INFO] sauron.jobs.registry: Registered job: llm-bench-invariant-watch (cron=0 */6 * * *, enabled=True)",
            "2026-09-30 15:24:21,976 [INFO] sauron.jobs.registry: Registered job: longhouse-hosted-storage-ops-alerts (cron=*/5 * * * *, enabled=True)",
            "2026-09-30 15:24:22,038 [INFO] sauron.jobs.registry: Registered job: gmail-watchdog (cron=0 */2 * * *, enabled=True)",
            "2026-09-30 15:24:22,038 [INFO] sauron.jo",
            "[Output truncated. Showing first 4,000 characters.]",
            "Full output: artifact://335",
        ].joined(separator: "\n")
        let ompCI = [
            "Background job bg_97 has completed.",
            "* main Deploy Factory · 36736390872",
            "Triggered via push about 1 minute ago",
            "",
            "JOBS",
            "✓ Deploy or roll back in 1m46s (ID 109959098753)",
            "  ✓ Set up job",
            "  ✓ Run actions/checkout@v4",
            "  ✓ Verify image exists on GHCR (deploy only)",
            "",
            "ANNOTATIONS",
            "! Node.js 20 is deprecated. The following actions target Node.js 20 but are being forced to run on Node.js 24: actions/checkout@v4.",
        ].joined(separator: "\n")

        var events: [SessionEvent] = []
        events.append(makeEvent(id: next(), role: "user", content: "Triage the Sauron alert emails and tell me which jobs are actually broken.", timestamp: ts()))
        events.append(makeEvent(id: next(), role: "assistant", content: "I started the registry listing in the background; the provider will report back when it finishes.", timestamp: ts()))
        events += tool("Bash", output: "Backgrounded early: the command keeps running as bg_96.", callId: "call-bg-1")
        events.append(notice(ompLong))
        events += tool("Read", output: "def register(job): ...", callId: "call-read-1")
        events.append(notice(ompCI))
        events += tool("Bash", output: "no failed steps", callId: "call-gh-1")
        events.append(notice("Background command \"Run the checks\" completed (exit code 0)"))
        events.append(makeEvent(id: next(), role: "assistant", content: "None of the alerting jobs is broken: the registry is healthy and the factory deploy finished green.", timestamp: ts()))
        // Longhouse's own close notice after "Stop background work", with the
        // server's line for a close that could not confirm its processes are gone.
        events.append(makeEvent(
            id: next(),
            role: "user",
            content: "Stopped 1 background task: tail the dev server log. Longhouse couldn't confirm all its "
                + "processes exited, and left any that remain alone.",
            timestamp: ts(),
            inputOrigin: SessionInputOrigin(
                authoredVia: .longhouse,
                origin: "longhouse",
                sessionInputId: nil,
                clientRequestId: "close:invocation-fixture"
            )
        ))
        return events
    }

    /// The full output behind the `lite-bodies` fixture's preview; its last
    /// line only appears once the expanded row has loaded the whole body.
    static let liteBodiesFullOutput = "Chunk ID: 1\nWall time: 41.2 seconds\nProcess exited with code 0\nOutput:\n"
        + (1...40).map { "tests/test_case_\($0).py::test_passes PASSED" }.joined(separator: "\n")
        + "\nFull body loaded: 40 passed in 41.2s"

    /// A lite page: the command and its output arrive as the collapsed row's
    /// preview, and `/event-bodies` (below) answers with the whole body.
    private static func liteBodiesFixtureEvents() -> [SessionEvent] {
        let preview = "Chunk ID: 1\nWall time: 41.2 seconds\nProcess exited with code 0\nOutput:\n"
            + "tests/test_case_1.py::test_passes PASSED\ntests/test_case_2.py::test_passes PASSED\n… 31 more lines …\n"
            + (34...40).map { "tests/test_case_\($0).py::test_passes PASSED" }.joined(separator: "\n")
        let callId = "call-lite-bash"
        return [
            makeEvent(id: 1, role: "user", content: "Run the whole test suite.", timestamp: fixedTimestamp(offset: 0)),
            SessionEvent(
                id: "2", role: "assistant", contentText: nil,
                toolName: "Bash", toolInputJSON: ["command": .string("uv run pytest -q tests/")],
                toolOutputText: nil, toolCallId: callId, toolCallState: .completed,
                timestamp: fixedTimestamp(offset: 1), inActiveContext: true, isHeadBranch: true, inputOrigin: nil,
                cursor: "lite-cursor-2"
            ),
            SessionEvent(
                id: "3", role: "tool", contentText: nil,
                toolName: "Bash", toolInputJSON: nil, toolOutputText: preview,
                toolCallId: callId, toolCallState: .completed,
                timestamp: fixedTimestamp(offset: 2), inActiveContext: true, isHeadBranch: true, inputOrigin: nil,
                cursor: "lite-cursor-3",
                toolOutputTruncated: true,
                toolOutputOriginalChars: liteBodiesFullOutput.count
            ),
            makeEvent(id: 4, role: "assistant", content: "All 40 tests pass.", timestamp: fixedTimestamp(offset: 3)),
        ]
    }

    /// A Claude turn that narrates: each commentary message is followed by the
    /// tool steps it announced, which render as dim one-line steps under it.
    private static func narrationFixtureEvents() -> [SessionEvent] {
        func tool(
            _ id: Int, _ name: String, input: [String: JSONValue], output: String,
            callId: String, intent: String? = nil, at offset: Int
        ) -> [SessionEvent] {
            [
                SessionEvent(
                    id: id, role: "assistant", contentText: nil,
                    toolName: name, toolInputJSON: input, toolOutputText: nil,
                    toolCallId: callId, toolCallState: .completed,
                    timestamp: fixedTimestamp(offset: offset), inActiveContext: true, isHeadBranch: true, inputOrigin: nil,
                    toolIntent: intent
                ),
                SessionEvent(
                    id: id + 1, role: "tool", contentText: nil,
                    toolName: name, toolInputJSON: nil, toolOutputText: output,
                    toolCallId: callId, toolCallState: .completed,
                    timestamp: fixedTimestamp(offset: offset + 1), inActiveContext: true, isHeadBranch: true, inputOrigin: nil
                ),
            ]
        }
        func say(_ id: Int, _ text: String, phase: String, at offset: Int) -> SessionEvent {
            SessionEvent(
                id: id, role: "assistant", contentText: text,
                toolName: nil, toolInputJSON: nil, toolOutputText: nil, toolCallId: nil, toolCallState: nil,
                timestamp: fixedTimestamp(offset: offset), inActiveContext: true, isHeadBranch: true, inputOrigin: nil,
                messagePhase: phase
            )
        }
        var events: [SessionEvent] = [makeEvent(id: 1, role: "user", content: "The OAuth refresh test is flaky. Find out why and fix it.", timestamp: fixedTimestamp(offset: 0))]
        events += [say(2, "I'll start by reading the refresh test and the token store it uses.", phase: "commentary", at: 3)]
        events += tool(3, "Read", input: ["file_path": .string("/repo/tests/test_oauth_refresh.py")], output: "def test_refresh_rotates_token(): ...", callId: "n-read-1", at: 5)
        events += tool(5, "Bash", input: ["command": .string("rg -n 'expires_at' src/auth"), "description": .string("Find where the token expiry is set")], output: "src/auth/store.py:41: expires_at = now() + ttl", callId: "n-bash-1", intent: "Find where the token expiry is set", at: 8)
        events += [say(7, "The expiry is computed from the wall clock, so the test races it. I'll inject a clock.", phase: "commentary", at: 12)]
        events += tool(8, "Edit", input: [
                "file_path": .string("/repo/src/auth/store.py"),
                "old_string": .string("expires_at = now() + ttl"),
                "new_string": .string("expires_at = self.clock() + ttl\nself.last_refresh = self.clock()"),
            ], output: "ok", callId: "n-edit-1", at: 14)
        events += tool(10, "Bash", input: ["command": .string("uv run pytest tests/test_oauth_refresh.py -q"), "description": .string("Run the refresh test")], output: "1 passed in 0.12s", callId: "n-bash-2", intent: "Run the refresh test", at: 18)
        events += [say(12, "Fixed. The token store takes a clock now, and the refresh test passes without sleeping.", phase: "final_answer", at: 22)]
        return events
    }

    func sessionEventBodies(id: String, cursors: [String]) async throws -> SessionEventBodiesResponse {
        guard fixtureName == "lite-bodies" else { throw LonghouseAPIError.requestFailed }
        // A real read takes time; the UI test waits for the loaded body.
        try await Task.sleep(nanoseconds: 600_000_000)
        return SessionEventBodiesResponse(
            events: cursors.filter { $0 == "lite-cursor-3" }.map {
                SessionEventBody(id: "3", cursor: $0, toolInputJson: nil, toolOutputText: Self.liteBodiesFullOutput, toolPresentation: nil)
            },
            missing: []
        )
    }

    /// A realistic CODING session for marketing captures: a real-feeling task
    /// (OAuth refresh), paired Read/Edit/Bash tool calls, and a clean result.
    /// On-message for the launch wedge (a coding agent you steer), unlike the
    /// Jira `tools` fixture which exists to exercise the dropped-tool case.
    private static func marketingFixtureEvents() -> [SessionEvent] {
        var events: [SessionEvent] = []
        var id = 0
        func next() -> Int { id += 1; return id }
        func ts() -> String { fixedTimestamp(offset: id) }

        events.append(SessionEvent(
            id: next(), role: "user",
            contentText: "The access token expires mid-session and users get logged out. Add silent refresh before it expires.",
            toolName: nil, toolInputJSON: nil, toolOutputText: nil, toolCallId: nil,
            toolCallState: nil, timestamp: ts(), inActiveContext: true, isHeadBranch: true, inputOrigin: nil
        ))
        events.append(SessionEvent(
            id: next(), role: "assistant",
            contentText: "Found it — the client only refreshes on a 401. I'll add a timer that refreshes ~60s before expiry so a request never races the token.",
            toolName: nil, toolInputJSON: nil, toolOutputText: nil, toolCallId: nil,
            toolCallState: nil, timestamp: ts(), inActiveContext: true, isHeadBranch: true, inputOrigin: nil
        ))
        let readId = "call-read-1"
        events.append(SessionEvent(
            id: next(), role: "assistant", contentText: nil,
            toolName: "Read", toolInputJSON: nil, toolOutputText: nil, toolCallId: readId,
            toolCallState: .completed, timestamp: ts(), inActiveContext: true, isHeadBranch: true, inputOrigin: nil
        ))
        events.append(SessionEvent(
            id: next(), role: "tool", contentText: nil,
            toolName: "Read", toolInputJSON: nil,
            toolOutputText: "src/lib/auth-refresh.ts — single-flight 401 retry, no proactive refresh.",
            toolCallId: readId, toolCallState: .completed, timestamp: ts(),
            inActiveContext: true, isHeadBranch: true, inputOrigin: nil
        ))
        let editId = "call-edit-1"
        events.append(SessionEvent(
            id: next(), role: "assistant", contentText: nil,
            toolName: "Edit", toolInputJSON: nil, toolOutputText: nil, toolCallId: editId,
            toolCallState: .completed, timestamp: ts(), inActiveContext: true, isHeadBranch: true, inputOrigin: nil
        ))
        events.append(SessionEvent(
            id: next(), role: "tool", contentText: nil,
            toolName: "Edit", toolInputJSON: nil,
            toolOutputText: "scheduleRefresh() armed on token issue; cleared on logout.",
            toolCallId: editId, toolCallState: .completed, timestamp: ts(),
            inActiveContext: true, isHeadBranch: true, inputOrigin: nil
        ))
        let bashId = "call-bash-1"
        events.append(SessionEvent(
            id: next(), role: "assistant", contentText: nil,
            toolName: "Bash", toolInputJSON: nil, toolOutputText: nil, toolCallId: bashId,
            toolCallState: .completed, timestamp: ts(), inActiveContext: true, isHeadBranch: true, inputOrigin: nil
        ))
        events.append(SessionEvent(
            id: next(), role: "tool", contentText: nil,
            toolName: "Bash", toolInputJSON: nil,
            toolOutputText: "✓ auth.test.ts (14 passed) — refreshes 60s pre-expiry, no logout",
            toolCallId: bashId, toolCallState: .completed, timestamp: ts(),
            inActiveContext: true, isHeadBranch: true, inputOrigin: nil
        ))
        events.append(SessionEvent(
            id: next(), role: "assistant",
            contentText: "Done. Tokens now refresh silently a minute before expiry and tests pass. Want me to rebase onto main and open the PR?",
            toolName: nil, toolInputJSON: nil, toolOutputText: nil, toolCallId: nil,
            toolCallState: nil, timestamp: ts(), inActiveContext: true, isHeadBranch: true, inputOrigin: nil
        ))
        return events
    }

    private static func loadReplayEvents(path: String) -> [SessionEvent]? {
        let url = URL(fileURLWithPath: path)
        guard let data = try? Data(contentsOf: url) else { return nil }
        do {
            let fixture = try JSONDecoder().decode(ChatUITestReplayFile.self, from: data)
            return fixture.events.enumerated().map { index, event in
                SessionEvent(
                    id: event.id ?? index + 1,
                    role: event.role,
                    contentText: event.contentText,
                    toolName: event.toolName,
                    toolInputJSON: event.toolInputJson,
                    toolOutputText: event.toolOutputText,
                    toolCallId: event.toolCallId,
                    // Real exports can't carry tool_call_state (server-derived at
                    // projection time); synthetic fixtures may set it explicitly.
                    toolCallState: event.toolCallState.flatMap(ToolCallState.init(rawValue:)),
                    timestamp: event.timestamp,
                    inActiveContext: true,
                    isHeadBranch: true,
                    inputOrigin: nil
                )
            }
        } catch {
            return nil
        }
    }

    private static func messageText(index: Int, role: String, fixtureName: String) -> String {
        if role == "assistant" {
            if fixtureName == "render-storm" {
                return """
                Assistant fixture message \(index): realistic long response with markdown, code, and enough text to stress WebKit rendering.

                - Session event id: \(index)
                - Tool summary: read, search, patch, validate
                - Runtime state: streaming

                ```swift
                struct FixtureRow\(index) {
                    let id = \(index)
                    let text = "This is a realistic transcript payload with code blocks and wrapping text."
                }
                ```

                The transcript renderer should handle this without repeatedly re-rendering identical payloads, without blocking touch scrolling, and without snapping back to the bottom when the user has intentionally scrolled upward.

                \(String(repeating: "Detailed fixture paragraph for mobile rendering, scroll anchoring, markdown layout, and text wrapping. ", count: 8))
                """
            }
            if fixtureName.hasPrefix(consoleToolbarName), index == 3 {
                return """
                The reviews are running:

                - **Scroll anchor** (`make ios-unit`, `transcript_anchor_20261223T233702_e6263cc4771ef`): the place you were reading ([task-5343.log](file:///tmp/task-5343.log))
                - **Keyboard** (`ios-ui`): the text stays above it

                I will put both results together when they return.
                """
            }
            return "Assistant fixture message \(index): streaming-style response with enough body to exercise row layout."
        }
        if fixtureName == "render-storm" {
            return "User fixture message \(index): realistic request text for mobile chat stress testing, scroll anchoring, and duplicate render detection."
        }
        return "User fixture message \(index): request text for chat scroll anchoring."
    }

    private static let claudeFidelityAnchor = Date()

    private static func claudeFidelityTimestamp(secondsAgo: TimeInterval) -> String {
        let date = claudeFidelityAnchor.addingTimeInterval(-secondsAgo)
        return ISO8601DateFormatter().string(from: date)
    }

    private static func fixedTimestamp(offset: Int) -> String {
        let date = Date(timeIntervalSince1970: 1_777_737_600 + TimeInterval(offset))
        return ISO8601DateFormatter().string(from: date)
    }
}

private struct ChatUITestReplayFile: Decodable {
    let events: [ChatUITestReplayEvent]
}

private struct ChatUITestReplayEvent: Decodable {
    let id: Int?
    let role: String
    let contentText: String?
    let toolName: String?
    let toolInputJson: [String: JSONValue]?
    let toolOutputText: String?
    let toolCallId: String?
    let toolCallState: String?
    let timestamp: String
}

extension SessionEvent {
    /// Fixture stand-in for the server's served call text (`resolve_call_text`
    /// in server/zerg/services/tool_presentation.py). A real API serves
    /// `tool_intent`, `tool_intent_source` and `tool_target` on every call and
    /// the transcript never derives them, so a hand-built fixture call carries
    /// them too. Covers the shapes these fixtures use; the server is the authority.
    func withFixtureCallText() -> SessionEvent {
        guard role == "assistant", let toolName, toolIntent == nil else { return self }
        let input = toolInputJSON ?? [:]
        func text(_ key: String) -> String? {
            guard case .string(let value)? = input[key] else { return nil }
            let trimmed = value.trimmingCharacters(in: .whitespacesAndNewlines)
            return trimmed.isEmpty ? nil : trimmed
        }
        func tail(_ path: String) -> String {
            let parts = path.split(separator: "/").map(String.init)
            return parts.count >= 2 ? parts.suffix(2).joined(separator: "/") : (parts.first ?? path)
        }
        let name = toolName.lowercased()
        let command = text("command") ?? text("cmd") ?? text("CommandLine")
        let path = ["file_path", "path", "filePath", "Path", "AbsolutePath", "DirectoryPath"].lazy.compactMap(text).first
        let pattern = text("pattern") ?? text("query")
        let url = text("url")
        let target = command ?? path ?? pattern ?? url
        let describes: Set<String> = ["bash", "shell", "exec_command", "task", "agent", "monitor"]
        var intent: String?
        var source: String?
        if let authored = text("i") ?? text("toolSummary") ?? (describes.contains(name) ? text("description") : nil) {
            intent = authored
            source = "authored"
        } else if let derived = command.flatMap({ $0.split(separator: "\n").first.map(String.init) })
            ?? path.map(tail) ?? pattern ?? url {
            intent = derived
            source = "derived"
        }
        guard intent != nil || target != nil,
              let data = try? JSONEncoder().encode(self),
              var object = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any] else { return self }
        object["toolIntent"] = intent
        object["toolIntentSource"] = source
        object["toolTarget"] = target
        guard let patched = try? JSONSerialization.data(withJSONObject: object) else { return self }
        return (try? JSONDecoder().decode(SessionEvent.self, from: patched)) ?? self
    }
}
#endif

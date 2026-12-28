import Foundation
import os
import Testing

@testable import Longhouse

/// M2 "Resume correctness": the workspace stream seeds its reconnect cursor
/// only when the persisted pubsub_seq is paired with its runtime epoch, and a
/// 401 triggers a single auth-refresh + stream restart rather than a silent
/// reconnect loop.
@MainActor
struct SessionStreamResumeTests {
    /// An empty cache rooted in a throwaway directory. Passing `nil` here falls
    /// back to the process-wide `.shared` store, which lets one test hydrate the
    /// next one's session and makes this file order-dependent.
    static func isolatedSnapshotStore() -> TranscriptSnapshotStore {
        TranscriptSnapshotStore(
            directory: FileManager.default.temporaryDirectory
                .appendingPathComponent("lh-isolated-cache-\(UUID().uuidString)", isDirectory: true)
        )
    }

    private let serverURL = "https://example.longhouse.ai"

    @Test
    func streamSeedsReconnectCursorFromPersistedPubsubSeq() async throws {
        let workspace = try TestWorkspaceFactory.make(eventId: 30, content: "Tail")
        let api = FakeStreamResumeClient(workspaces: [workspace])
        // Disk snapshot carries a prior pubsub_seq so a cold start can replay.
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("lh-stream-tests-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let store = TranscriptSnapshotStore(directory: dir, memoryMaxBytes: 0)
        store.save(
            serverURL: serverURL,
            sessionId: "session-1",
            snapshot: TranscriptSnapshot(workspace, lastPubsubSeq: 777, streamEpoch: "epoch-1")
        )
        store.waitForPendingWrites()

        let recorder = StreamFactoryRecorder()
        let appState = AppState()
        appState.serverURL = serverURL
        let model = SessionViewModel(
            apiFactory: { _ in api },
            streamFactory: recorder.make,
            enableRealtime: true,
            snapshotStore: store
        )

        await model.start(sessionId: "session-1", appState: appState)
        // Let the stream task spin up.
        try? await Task.sleep(nanoseconds: 50_000_000)

        #expect(recorder.cursor.sequence == 777)
        model.stop()
    }

    @Test
    func childArrivingAfterOpenBecomesNavigableOnParentWake() async throws {
        let workspace = try TestWorkspaceFactory.make(eventId: 30, content: "Retained parent tail")
        let api = FakeStreamResumeClient(workspaces: [workspace, workspace])
        let recorder = StreamFactoryRecorder()
        let appState = AppState()
        appState.serverURL = serverURL
        let model = SessionViewModel(
            apiFactory: { _ in api },
            streamFactory: recorder.make,
            enableRealtime: true,
            snapshotStore: Self.isolatedSnapshotStore()
        )
        defer { model.stop() }
        await model.start(sessionId: "session-1", appState: appState)
        model.recordTranscriptFrameRendered(
            WebTranscriptRenderReceipt(
                contentRevision: model.transcriptRevision,
                transcriptReadThrough: model.transcriptReadThrough,
                payloadFingerprint: "parent-before-child",
                latestItemId: model.items.last?.id
            )
        )
        model.transcriptFrameDidBecomeReady(sessionId: "session-1", appState: appState)
        await waitForStartCount(recorder, atLeast: 1)
        let clock = ContinuousClock()
        let deadline = clock.now.advanced(by: waitBudget)
        while await api.subagentReadCount() == 0, clock.now < deadline {
            await Task.yield()
        }
        #expect(await api.subagentReadCount() > 0)
        #expect(model.subagents.isEmpty)
        let child = SessionSubagent(
            sessionId: "native-child", provider: "antigravity", parentToolCallId: "antigravity-10-0",
            runId: nil, startedAt: "2026-09-30T12:00:00Z", lastActivityAt: "2026-09-30T12:00:02Z",
            endedAt: nil, userMessages: 1, assistantMessages: 1, toolCalls: 2,
            title: "Native child", firstUserMessagePreview: "Inspect", lastVisibleTextPreview: "Inspecting"
        )
        await api.setSubagents([child])
        recorder.emitChanged(latestEventId: 31, pubsubSeq: 778)
        #expect(await waitUntil { model.subagents == [child] })
        #expect(Subagents.children(from: model.subagents, toolCallId: "antigravity-10-0", toolOutputText: nil) == [child])
    }

    @Test
    func pausingReleasesTheProducerAndResumeOwnsOnlyOneStream() async throws {
        let workspace = try TestWorkspaceFactory.make(eventId: 30, content: "Retained tail")
        let api = FakeStreamResumeClient(workspaces: [workspace, workspace])
        let recorder = StreamFactoryRecorder()
        let appState = AppState()
        appState.serverURL = serverURL
        let model = SessionViewModel(
            apiFactory: { _ in api },
            streamFactory: recorder.make,
            enableRealtime: true,
            snapshotStore: Self.isolatedSnapshotStore()
        )
        defer { model.stop() }

        await model.start(sessionId: "session-1", appState: appState)
        await waitForStartCount(recorder, atLeast: 1)
        model.pauseRealtime()
        await waitForProducerCount(recorder, 0)
        #expect(recorder.activeProducerCount == 0)

        await model.start(sessionId: "session-1", appState: appState)
        await waitForStartCount(recorder, atLeast: 2)
        #expect(recorder.activeProducerCount == 1)
        model.stop()
        await waitForProducerCount(recorder, 0)
        #expect(recorder.activeProducerCount == 0)
    }

    @Test
    func unauthorizedStreamSignsOutWithoutRetry() async throws {
        let workspace = try TestWorkspaceFactory.make(eventId: 30, content: "Tail")
        let api = FakeStreamResumeClient(workspaces: [workspace])
        let recorder = StreamFactoryRecorder()
        let appState = AppState()
        appState.serverURL = serverURL
        appState.isAuthenticated = true
        let model = SessionViewModel(
            apiFactory: { _ in api },
            streamFactory: recorder.make,
            enableRealtime: true,
            snapshotStore: Self.isolatedSnapshotStore()
        )

        await model.start(sessionId: "session-1", appState: appState)
        await waitForStartCount(recorder, atLeast: 1)
        let startsBefore = recorder.startCount

        // The active stream reports a 401: the token is gone. No refresh, no
        // restart; the dead stream is dropped and the app signs out.
        recorder.emitUnauthorized()
        #expect(await waitForStreamDetached(model), "a 401 should clear the dead stream")
        for _ in 0..<100 where appState.isAuthenticated {
            try? await Task.sleep(nanoseconds: 20_000_000)
        }
        #expect(!appState.isAuthenticated)
        #expect(recorder.startCount == startsBefore)

        model.stop()
    }

    @Test
    func firstChangeCanSupplyEpochButOldSequenceCannotCrossOver() async throws {
        let transport = SessionWorkspaceStream(
            baseURL: try #require(URL(string: serverURL)), sessionId: "session-1", cursor: .init(sequence: 777)
        )
        let first = await transport.streamRequest()
        #expect(first.value(forHTTPHeaderField: "Last-Event-ID") == nil)
        _ = await transport.receive(eventName: "workspace_changed", eventId: "1", payload: #"""
            {"session_id":"session-1","stream_epoch":"epoch-2","latest_event_id":0,
             "server_now_ms":42,"pubsub_seq":1,"transcript_revision":30}
            """#)
        let resumed = await transport.streamRequest()
        #expect(resumed.value(forHTTPHeaderField: "Last-Event-ID") == "1")
    }

    enum Reconnect: CaseIterable {
        case missing, stale, current, lagged
    }

    @Test(arguments: Reconnect.allCases)
    func reconnectResumesOnlyFromStreamPositions(_ scenario: Reconnect) async throws {
        let requested = scenario == .missing ? nil : 777
        let workspace = try TestWorkspaceFactory.make(eventId: 30, content: "Tail")
        let api = FakeStreamResumeClient(workspaces: [workspace])
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("lh-stream-gap-tests-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let store = TranscriptSnapshotStore(directory: dir, memoryMaxBytes: 0)
        store.save(
            serverURL: serverURL,
            sessionId: "session-1",
            snapshot: TranscriptSnapshot(workspace, lastPubsubSeq: requested, streamEpoch: "epoch-1")
        )
        store.waitForPendingWrites()

        let recorder = StreamFactoryRecorder()
        let appState = AppState()
        appState.serverURL = serverURL
        let model = SessionViewModel(
            apiFactory: { _ in api },
            streamFactory: recorder.make,
            enableRealtime: true,
            snapshotStore: store
        )

        defer { model.stop() }
        await model.start(sessionId: "session-1", appState: appState)
        await waitForStartCount(recorder, atLeast: 1)
        #expect(recorder.cursor.sequence == requested)

        let transport = SessionWorkspaceStream(
            baseURL: try #require(URL(string: serverURL)), sessionId: "session-1", cursor: recorder.cursor
        )
        func feed(_ name: String, id: String? = nil, _ payload: String) async throws {
            let event = try #require(await transport.receive(eventName: name, eventId: id, payload: payload))
            if case .decodeFailed(let detail) = event { Issue.record("Host frame failed to decode \(detail)") }
            recorder.emit(event)
        }

        func expectRequest(_ sequence: Int?, epoch: String) async throws {
            let request = await transport.streamRequest()
            #expect(request.value(forHTTPHeaderField: "Last-Event-ID") == sequence.map(String.init))
            let url = try #require(request.url)
            let query = URLComponents(url: url, resolvingAgainstBaseURL: false)?.queryItems
            #expect(query?.first { $0.name == "stream_epoch" }?.value == epoch)
        }

        func expectGapRefresh(id: String, _ payload: String) async throws {
            // Exclude the opening read and the connected wake.
            #expect(await waitUntil { !model.hasPendingAsk })
            let before = await api.tailRequestCount()
            try await feed("replay_gap", id: id, payload)
            await waitForTailRequests(api, atLeast: before + 1)
            #expect(await api.tailRequestCount() > before)
        }

        // build_workspace_sse_stream sends the canonical session ID even
        // for an alias, and announces the new epoch before reporting a gap.
        let restarted = scenario == .missing || scenario == .stale
        let epoch = restarted ? "epoch-2" : "epoch-1"
        try await feed("connected", #"""
            {"session_id":"canonical-1","stream_epoch":"\#(epoch)","server_now_ms":42,
             "runtime_epoch":"\#(epoch)","admission":"open","transcript_revision":30}
            """#)
        #expect(await waitUntil { model.realtimeConnection == .connected })
        try await expectRequest(restarted ? nil : requested, epoch: epoch)
        try await feed("host_lifecycle", #"""
            {"type":"host.lifecycle","state":"serving","runtime_epoch":"\#(epoch)","admission":"open"}
            """#)
        if restarted {
            try await expectGapRefresh(id: "91234", #"""
                {"session_id":"canonical-1","requested_seq":\#(requested.map(String.init) ?? "null"),
                 "earliest_seq":null,"latest_seq":91234,"reason":"stream_epoch_mismatch","stream_epoch":"epoch-2"}
                """#)
        }
        try await feed("workspace_changed", #"""
            {"session_id":"canonical-1","stream_epoch":"\#(epoch)","latest_event_id":0,
             "server_now_ms":42,"pubsub_seq":0,"transcript_revision":30}
            """#)
        if scenario == .lagged {
            try await expectGapRefresh(id: "778", #"""
                {"session_id":"canonical-1","requested_seq":777,"earliest_seq":null,"latest_seq":91234,
                 "reason":"lagged","missed":2,"stream_epoch":"epoch-1"}
                """#)
        }
        let expected = scenario == .current ? requested : nil
        try await expectRequest(expected, epoch: epoch)

        // The transport can run ahead. A pause before the view consumes
        // this next change must still resume at the last applied position.
        let next = (requested ?? 0) + 1
        let change = #"""
            {"session_id":"canonical-1","stream_epoch":"\#(epoch)","change_kind":"session","latest_event_id":0,
             "server_now_ms":43,"catalog_commit_seq":91235,"server_fanout_at_ms":43,"pubsub_seq":\#(next),
             "transcript_preview":null,"state_delta":"follows","transcript_revision":31}
            """#
        _ = await transport.receive(eventName: "workspace_changed", eventId: String(next), payload: change)
        try await expectRequest(next, epoch: epoch)
        recorder.emit(.disconnected(nil))
        #expect(await waitUntil { model.realtimeConnection == .disconnected })
        #expect(model.appliedCursor.epoch == epoch)

        model.pauseRealtime()
        await model.start(sessionId: "session-1", appState: appState)
        #expect(recorder.cursor.sequence == expected)
        #expect(recorder.cursor.epoch == epoch)
    }

    @Test
    func streamChangedRetriesTailRefreshAfterTransientFailure() async throws {
        let before = try TestWorkspaceFactory.make(eventId: 10, content: "Before stream wake")
        let after = try TestWorkspaceFactory.make(eventId: 11, content: "Final durable message")
        let api = FakeStreamResumeClient(workspaces: [before, after])
        let recorder = StreamFactoryRecorder()
        let appState = AppState()
        appState.serverURL = serverURL
        let model = SessionViewModel(
            apiFactory: { _ in api },
            streamFactory: recorder.make,
            enableRealtime: true,
            snapshotStore: Self.isolatedSnapshotStore(),
            askRetryBase: .milliseconds(20)
        )

        await model.start(sessionId: "session-1", appState: appState)
        await waitForItemIds(model, ["event:10"])
        #expect(model.items.map(\.id) == ["event:10"])
        await api.failNextTailRequests(1)

        recorder.emitChanged(latestEventId: 11, pubsubSeq: 778)
        await waitForItemIds(model, ["event:11"])

        #expect(model.items.map(\.id) == ["event:11"])
        #expect(await api.tailRequestCount() >= 3)
        #expect(model.refreshErrorMessage == nil)

        model.stop()
    }

    /// A turn's last reply is reported, but reads land behind it for a while,
    /// and nothing else will change.
    @Test
    func anAnswerFromBeforeAReportedRevisionIsAskedForAgain() async throws {
        let before = try TestWorkspaceFactory.make(eventId: 10, content: "Before")
        let after = try TestWorkspaceFactory.make(eventId: 11, content: "The turn's last reply")
        let api = FakeStreamResumeClient(workspaces: [before])
        let recorder = StreamFactoryRecorder()
        let appState = AppState()
        appState.serverURL = serverURL
        let model = SessionViewModel(
            apiFactory: { _ in api },
            streamFactory: recorder.make,
            enableRealtime: true,
            snapshotStore: Self.isolatedSnapshotStore(),
            askMinGap: .zero,
            askRetryBase: .milliseconds(10)
        )

        await model.start(sessionId: "session-1", appState: appState)
        await waitForStartCount(recorder, atLeast: 1)
        recorder.emitConnected()
        await waitForTailRequests(api, atLeast: 2)
        await waitForTailHandleRelease(model)

        let asked = await api.tailRequestCount()
        await api.serve([before, before, after])
        recorder.emitChanged(latestEventId: 11, pubsubSeq: 778, changeKind: "ingest", revision: 11)
        await waitForItemIds(model, ["event:11"])
        #expect(model.items.map(\.id) == ["event:11"])
        #expect(await api.tailRequestCount() == asked + 3)

        // A revision no read ever reaches is let go of.
        recorder.emitChanged(latestEventId: 11, pubsubSeq: 779, changeKind: "ingest", revision: 99)
        await waitForTailRequests(api, atLeast: asked + 3 + 1 + TranscriptAskLane.behindTries)
        try? await Task.sleep(for: .seconds(1))
        #expect(await api.tailRequestCount() == asked + 3 + 1 + TranscriptAskLane.behindTries)
        #expect(model.refreshErrorMessage == nil)
        model.stop()
    }

    /// A send or a history callback can finish after the screen went to the
    /// background. It must not leave a dead ask that every later one joins.
    @Test
    func anAskMadeWhilePausedDoesNotStopLaterOnes() async throws {
        let before = try TestWorkspaceFactory.make(eventId: 10, content: "Before")
        let during = try TestWorkspaceFactory.make(eventId: 11, content: "While away")
        let after = try TestWorkspaceFactory.make(eventId: 12, content: "After")
        let api = FakeStreamResumeClient(workspaces: [before])
        let recorder = StreamFactoryRecorder()
        let appState = AppState()
        appState.serverURL = serverURL
        let model = SessionViewModel(
            apiFactory: { _ in api },
            streamFactory: recorder.make,
            enableRealtime: true,
            snapshotStore: Self.isolatedSnapshotStore()
        )

        await model.start(sessionId: "session-1", appState: appState)
        await waitForStartCount(recorder, atLeast: 1)
        model.pauseRealtime()
        let asked = await api.tailRequestCount()
        await #expect(throws: CancellationError.self) {
            try await model.askTranscript(api: api, sessionId: "session-1", extend: 200)
        }
        // Past the refusal too: one that got into the lane clears itself.
        await #expect(throws: CancellationError.self) {
            let stale = model.queueAsk(api: api, sessionId: "session-1", wants: TranscriptWants())
            model.routeLoadGeneration += 1
            try await stale.value
        }
        #expect(!model.hasPendingAsk)
        #expect(await api.tailRequestCount() == asked)

        await api.serve([during])
        await model.start(sessionId: "session-1", appState: appState)
        await waitForItemIds(model, ["event:11"])
        await waitForStartCount(recorder, atLeast: 2)
        await api.serve([after])
        recorder.emitChanged(latestEventId: 12, pubsubSeq: 780, changeKind: "ingest")
        await waitForItemIds(model, ["event:12"])
        #expect(model.items.map(\.id) == ["event:12"])
        model.stop()
    }

    /// Live text asks for nothing; its end may mean its saved row landed.
    @Test
    func aWithdrawnPreviewAsksForTheTranscript() async throws {
        let before = try TestWorkspaceFactory.make(eventId: 10, content: "Before")
        let after = try TestWorkspaceFactory.make(eventId: 11, content: "After")
        let api = FakeStreamResumeClient(workspaces: [before])
        let recorder = StreamFactoryRecorder()
        let appState = AppState()
        appState.serverURL = serverURL
        let model = SessionViewModel(
            apiFactory: { _ in api },
            streamFactory: recorder.make,
            enableRealtime: true,
            snapshotStore: Self.isolatedSnapshotStore()
        )

        await model.start(sessionId: "session-1", appState: appState)
        await waitForStartCount(recorder, atLeast: 1)
        // A connected stream stops the poll, which would hide a missing ask.
        recorder.emitConnected()
        await waitForTailRequests(api, atLeast: 2)
        await waitForTailHandleRelease(model)
        await api.serve([after])
        recorder.emitChanged(latestEventId: 0, pubsubSeq: 781, changeKind: "transcript_preview")
        await waitForItemIds(model, ["event:11"])
        #expect(model.items.map(\.id) == ["event:11"])
        model.stop()
    }

    /// No saved row replaces it here, so only the answer can take it down.
    @Test
    func aWithdrawnPreviewLeavesTheScreen() async throws {
        let saved = try TestWorkspaceFactory.make(eventId: 10, content: "Before")
        let api = FakeStreamResumeClient(workspaces: [saved])
        let recorder = StreamFactoryRecorder()
        let appState = AppState()
        appState.serverURL = serverURL
        let model = SessionViewModel(
            apiFactory: { _ in api },
            streamFactory: recorder.make,
            enableRealtime: true,
            snapshotStore: Self.isolatedSnapshotStore()
        )

        await model.start(sessionId: "session-1", appState: appState)
        await waitForStartCount(recorder, atLeast: 1)
        recorder.emitConnected()
        await waitForTailRequests(api, atLeast: 2)
        await waitForTailHandleRelease(model)
        recorder.emitPreview(text: "Half a reply", pubsubSeq: 780)
        for _ in 0..<200 where model.items.count < 2 { try await Task.sleep(for: .milliseconds(10)) }
        #expect(model.items.count == 2)
        recorder.emitChanged(latestEventId: 0, pubsubSeq: 781, changeKind: "transcript_preview")
        await waitForItemIds(model, ["event:10"])
        #expect(model.items.map(\.id) == ["event:10"])
        #expect(model.detail?.transcriptPreview == nil)
        model.stop()
    }

    /// An answer read before the withdrawal still carries the text. It must not
    /// use the withdrawal up: the next answer is the one that knows.
    @Test
    func aWithdrawalOutlivesAnAnswerReadBeforeIt() async throws {
        let saved = try TestWorkspaceFactory.make(eventId: 10, content: "Before")
        let api = FakeStreamResumeClient(workspaces: [saved])
        let recorder = StreamFactoryRecorder()
        let appState = AppState()
        appState.serverURL = serverURL
        let model = SessionViewModel(
            apiFactory: { _ in api },
            streamFactory: recorder.make,
            enableRealtime: true,
            snapshotStore: Self.isolatedSnapshotStore()
        )

        await model.start(sessionId: "session-1", appState: appState)
        await waitForStartCount(recorder, atLeast: 1)
        recorder.emitConnected()
        await waitForTailRequests(api, atLeast: 2)
        await waitForTailHandleRelease(model)
        recorder.emitPreview(text: "Half a reply", pubsubSeq: 780)
        for _ in 0..<200 where model.items.count < 2 { try await Task.sleep(for: .milliseconds(10)) }
        let withText = saved.replacingSession(saved.session.replacingTranscriptPreview(model.detail?.transcriptPreview))
        await api.serve([withText, saved])
        await api.holdTailResponses()
        let asked = await api.tailRequestCount()
        recorder.emitChanged(latestEventId: 10, pubsubSeq: 781, changeKind: "runtime")
        await waitForTailRequests(api, atLeast: asked + 1)
        recorder.emitChanged(latestEventId: 0, pubsubSeq: 782, changeKind: "transcript_preview")
        await waitForPubsubSeq(model, 782)
        await api.releaseTailResponses()
        await waitForItemIds(model, ["event:10"])
        #expect(model.items.map(\.id) == ["event:10"])
        model.stop()
    }

    /// The server folds live text into the frame of whatever it noticed late.
    @Test
    func livePreviewThatReportsANewerRevisionAsks() async throws {
        let before = try TestWorkspaceFactory.make(eventId: 10, content: "Before")
        let after = try TestWorkspaceFactory.make(eventId: 11, content: "Saved meanwhile")
        let api = FakeStreamResumeClient(workspaces: [before])
        let recorder = StreamFactoryRecorder()
        let appState = AppState()
        appState.serverURL = serverURL
        let model = SessionViewModel(
            apiFactory: { _ in api },
            streamFactory: recorder.make,
            enableRealtime: true,
            snapshotStore: Self.isolatedSnapshotStore()
        )

        await model.start(sessionId: "session-1", appState: appState)
        await waitForStartCount(recorder, atLeast: 1)
        recorder.emitConnected()
        await waitForTailRequests(api, atLeast: 2)
        await waitForTailHandleRelease(model)
        await api.serve([after])
        recorder.emitPreview(text: "Next reply", pubsubSeq: 780, revision: 11)
        for _ in 0..<200 where model.window.transcriptRevision < 11 { try await Task.sleep(for: .milliseconds(10)) }
        #expect(model.window.items.map(\.id) == ["event:11"])
        model.stop()
    }

    @Test
    func pausingDuringRealtimeTailDoesNotPublishRetryOrRestartWork() async throws {
        let before = try TestWorkspaceFactory.make(eventId: 10, content: "Before stream wake")
        let after = try TestWorkspaceFactory.make(eventId: 11, content: "Final durable message")
        let api = FakeStreamResumeClient(workspaces: [before, after])
        await api.delayTailResponses(nanoseconds: 200_000_000)
        let recorder = StreamFactoryRecorder()
        let appState = AppState()
        appState.serverURL = serverURL
        let model = SessionViewModel(
            apiFactory: { _ in api },
            streamFactory: recorder.make,
            enableRealtime: true,
            snapshotStore: Self.isolatedSnapshotStore(),
            askRetryBase: .milliseconds(20)
        )

        await model.start(sessionId: "session-1", appState: appState)
        await waitForItemIds(model, ["event:10"])
        let requestCountBeforeWake = await api.tailRequestCount()
        recorder.emitChanged(latestEventId: 11, pubsubSeq: 778)
        await waitForTailRequests(api, atLeast: requestCountBeforeWake + 1)

        model.pauseRealtime()
        try? await Task.sleep(nanoseconds: 350_000_000)

        #expect(await api.tailRequestCount() == requestCountBeforeWake + 1)
        #expect(model.refreshErrorMessage == nil)
        #expect(!model.hasRealtimeStreamTaskForTesting)
        model.stop()
    }


    @Test
    func undecodableFrameStillRefreshesDurableState() async throws {
        // The SSE cursor has already moved past a frame that failed to
        // decode; a reconnect will never replay it, so the only way its
        // change reaches the screen is a durable refresh right now.
        let before = try TestWorkspaceFactory.make(eventId: 10, content: "Before")
        let after = try TestWorkspaceFactory.make(eventId: 11, content: "After")
        let api = FakeStreamResumeClient(workspaces: [before, after])
        let recorder = StreamFactoryRecorder()
        let appState = AppState()
        appState.serverURL = serverURL
        let model = SessionViewModel(
            apiFactory: { _ in api },
            streamFactory: recorder.make,
            enableRealtime: true,
            snapshotStore: Self.isolatedSnapshotStore()
        )

        await model.start(sessionId: "session-1", appState: appState)
        await waitForItemIds(model, ["event:10"])
        recorder.emitConnected()

        recorder.emitDecodeFailed()
        await waitForItemIds(model, ["event:11"])

        #expect(model.items.map(\.id) == ["event:11"])
        model.stop()
    }

    @Test
    func burstOfWakesCoalescesIntoOneInFlightRefreshPlusOneFollowUp() async throws {
        let before = try TestWorkspaceFactory.make(eventId: 10, content: "Before")
        let api = FakeStreamResumeClient(workspaces: [before])
        let recorder = StreamFactoryRecorder()
        let appState = AppState()
        appState.serverURL = serverURL
        let model = SessionViewModel(
            apiFactory: { _ in api },
            streamFactory: recorder.make,
            enableRealtime: true,
            snapshotStore: Self.isolatedSnapshotStore()
        )

        await model.start(sessionId: "session-1", appState: appState)
        await waitForItemIds(model, ["event:10"])
        recorder.emitConnected()
        await api.holdTailResponses()
        let baseline = await api.tailRequestCount()

        // A catalog commit fans out as several frames within milliseconds. The
        // first starts a read, and the read is held until the model has taken
        // every other frame. A timed delay cannot promise that: on a loaded
        // runner the frames outlast it, land during the follow-up, and earn a
        // second follow-up, which is correct and is not the case under test.
        recorder.emitChanged(latestEventId: 11, pubsubSeq: 701)
        await waitForTailRequests(api, atLeast: baseline + 1)
        for seq in 2...6 {
            recorder.emitChanged(latestEventId: 10 + seq, pubsubSeq: 700 + seq)
        }
        await waitForPubsubSeq(model, 706)
        #expect(model.appliedCursor.sequence == 706, "the burst must land while the first read is held")
        await api.releaseTailResponses()

        // The burst marked the in-flight refresh dirty once, so exactly one
        // follow-up runs when it lands.
        await waitForTailRequests(api, atLeast: baseline + 2)
        try? await Task.sleep(nanoseconds: 300_000_000)
        let requests = await api.tailRequestCount() - baseline
        #expect(requests == 2, "expected 2 coalesced tail reads, got \(requests)")

        // The refresh the burst joined must release its handle when it lands.
        // If it does not, the wake loop joins a completed task, never suspends,
        // and pins the main actor — that is how a large live session hung the
        // app, blank past its skeleton, until the process was killed. The
        // request count above cannot see that failure: the spin issues no
        // further requests, it only re-arms.
        await waitForTailHandleRelease(model)
        #expect(
            !model.hasPendingAsk,
            "a finished tail refresh left its handle set"
        )

        // And a later wake must still get through, rather than joining the
        // handle the burst already retired.
        recorder.emitChanged(latestEventId: 99, pubsubSeq: 999)
        await waitForTailRequests(api, atLeast: baseline + 3)
        #expect(
            await api.tailRequestCount() >= baseline + 3,
            "a wake after the burst must still be able to refresh"
        )
        model.stop()
    }

    @Test
    func attachingAsksOnceAndTheFirstFrameRepeatsIt() async throws {
        // Something may have changed between the opening ask and the attach,
        // and no later frame says so. The stream's first frame (no pubsub wake
        // behind it) is about that same moment, so it asks nothing more.
        let before = try TestWorkspaceFactory.make(eventId: 10, content: "Before")
        let after = try TestWorkspaceFactory.make(eventId: 11, content: "After")
        let api = FakeStreamResumeClient(workspaces: [before, after])
        let recorder = StreamFactoryRecorder()
        let model = Self.realtimeModel(api: api, recorder: recorder)

        await model.start(sessionId: "session-1", appState: appState())
        #expect(model.items.map(\.id) == ["event:10"])
        await waitForStreamStart(recorder)
        recorder.emitConnected()
        recorder.emitChanged(latestEventId: 11, pubsubSeq: nil)
        await waitForItemIds(model, ["event:11"])
        await waitForTailHandleRelease(model)
        try? await Task.sleep(nanoseconds: 600_000_000)

        #expect(model.items.map(\.id) == ["event:11"])
        #expect(await api.tailRequestCount() == 2)
        model.stop()
    }

    @Test
    func changesOfTheSessionsFactsAskToo() async throws {
        // A receipt or turn change moves an input row without a new event.
        let before = try TestWorkspaceFactory.make(eventId: 10, content: "Before")
        let after = try TestWorkspaceFactory.make(eventId: 11, content: "After")
        let api = FakeStreamResumeClient(workspaces: [before, after])
        let recorder = StreamFactoryRecorder()
        let model = Self.realtimeModel(api: api, recorder: recorder)

        await model.start(sessionId: "session-1", appState: appState())
        await waitForStreamStart(recorder)
        recorder.emitChanged(latestEventId: 0, pubsubSeq: 5, changeKind: "runtime")
        await waitForItemIds(model, ["event:11"])

        #expect(model.items.map(\.id) == ["event:11"])
        model.stop()
    }

    private func appState() -> AppState {
        let appState = AppState()
        appState.serverURL = serverURL
        return appState
    }

    private static func realtimeModel(api: FakeStreamResumeClient, recorder: StreamFactoryRecorder) -> SessionViewModel {
        SessionViewModel(
            apiFactory: { _ in api },
            streamFactory: recorder.make,
            enableRealtime: true,
            snapshotStore: isolatedSnapshotStore()
        )
    }

    private func waitForStreamStart(_ recorder: StreamFactoryRecorder) async {
        let deadline = Date().addingTimeInterval(5)
        while recorder.startCount == 0, Date() < deadline {
            try? await Task.sleep(nanoseconds: 5_000_000)
        }
        // The stream task subscribes asynchronously after the factory call.
        try? await Task.sleep(nanoseconds: 30_000_000)
    }

    @Test
    func healthyPreviewBurstRendersWithoutTailRequestAmplification() async throws {
        let workspace = try TestWorkspaceFactory.make(eventId: 10, content: "Before live preview")
        let api = FakeStreamResumeClient(workspaces: [workspace])
        let recorder = StreamFactoryRecorder()
        let appState = AppState()
        appState.serverURL = serverURL
        let model = SessionViewModel(
            apiFactory: { _ in api },
            streamFactory: recorder.make,
            enableRealtime: true,
            snapshotStore: Self.isolatedSnapshotStore()
        )

        await model.start(sessionId: "session-1", appState: appState)
        await waitForStartCount(recorder, atLeast: 1)
        recorder.emitConnected()
        let baseline = await api.tailRequestCount()
        for seq in 1...100 {
            recorder.emitPreview(text: "token \(seq)", pubsubSeq: seq)
        }
        // Wait for the burst to drain instead of assuming a drain rate. A fixed
        // sleep made this assert wall-clock throughput on a loaded machine, and
        // it failed with whatever preview happened to be last (51, 81, ...).
        await waitForLastItemId(model, "event:synthetic:preview:100")

        #expect(await api.tailRequestCount() == baseline)
        #expect(model.items.last?.id == "event:synthetic:preview:100")
        model.stop()
    }

    @Test
    func anIngestThatCarriesAPreviewAsksOnce() async throws {
        let before = try TestWorkspaceFactory.make(eventId: 10, content: "Before durable preview")
        let after = try TestWorkspaceFactory.make(eventId: 11, content: "Durable answer")
        let api = FakeStreamResumeClient(workspaces: [before, after])
        let recorder = StreamFactoryRecorder()
        let appState = AppState()
        appState.serverURL = serverURL
        let model = SessionViewModel(
            apiFactory: { _ in api },
            streamFactory: recorder.make,
            enableRealtime: true,
            snapshotStore: Self.isolatedSnapshotStore()
        )

        await model.start(sessionId: "session-1", appState: appState)
        await waitForStartCount(recorder, atLeast: 1)
        recorder.emitConnected()
        let baseline = await api.tailRequestCount()
        recorder.emitPreview(text: "Durable answer", pubsubSeq: 101, changeKind: "ingest")
        let clock = ContinuousClock()
        let deadline = clock.now.advanced(by: .seconds(1))
        while await api.tailRequestCount() == baseline, clock.now < deadline {
            await Task.yield()
        }

        #expect(await api.tailRequestCount() == baseline + 1)
        model.stop()
    }

    @Test
    func visiblePollPolicyCoversDisconnectedRunningToolAndManagedBackstop() {
        #expect(SessionViewModel.visiblePollDelayNanoseconds(completedTicks: 0) == 750_000_000)
        #expect(SessionViewModel.visiblePollDelayNanoseconds(completedTicks: 3) == 5_000_000_000)
        #expect(!SessionViewModel.shouldPollVisibleSession(connected: true, hasRunningTool: false, managed: false, ticks: 1))
        #expect(!SessionViewModel.shouldPollVisibleSession(connected: true, hasRunningTool: false, managed: false, ticks: 3))
        #expect(SessionViewModel.shouldPollVisibleSession(connected: false, hasRunningTool: false, managed: false, ticks: 1))
        #expect(!SessionViewModel.shouldPollVisibleSession(connected: true, hasRunningTool: false, managed: false, setupPending: true, ticks: 30))
        #expect(SessionViewModel.shouldPollVisibleSession(connected: false, hasRunningTool: false, managed: false, setupPending: true, ticks: 30))
        #expect(SessionViewModel.shouldPollVisibleSession(connected: true, hasRunningTool: false, managed: false, pendingInput: true, ticks: 28))
        #expect(!SessionViewModel.shouldPollVisibleSession(connected: true, hasRunningTool: false, managed: false, pendingInput: true, ticks: 30))
        #expect(SessionViewModel.shouldPollVisibleSession(connected: false, hasRunningTool: false, managed: false, pendingInput: true, ticks: 30))
        #expect(SessionViewModel.shouldPollVisibleSession(connected: true, hasRunningTool: true, managed: false, ticks: 12))
        #expect(!SessionViewModel.shouldPollVisibleSession(connected: true, hasRunningTool: false, managed: true, ticks: 6))
        #expect(!SessionViewModel.shouldPollVisibleSession(connected: true, hasRunningTool: false, managed: false, ticks: 30))
        #expect(!SessionViewModel.shouldPollVisibleSession(connected: true, hasRunningTool: true, managed: false, ticks: 11))
        #expect(!SessionViewModel.shouldPollVisibleSession(connected: true, hasRunningTool: false, managed: true, ticks: 5))
        // A claim whose evidence window has passed has no other corrector when
        // the stream is healthy: nothing further ever arrives, and the compact
        // detail lane refuses a response carrying no newer catalog commit. The
        // poll is the one path that gets the server's own verdict back.
        #expect(!SessionViewModel.shouldPollVisibleSession(connected: true, hasRunningTool: false, managed: false, activityStale: true, ticks: 4))
        #expect(SessionViewModel.shouldPollVisibleSession(connected: true, hasRunningTool: false, managed: false, activityStale: true, ticks: 6))
        #expect(!SessionViewModel.shouldPollVisibleSession(connected: true, hasRunningTool: false, managed: false, activityStale: true, ticks: 11))
        #expect(SessionViewModel.shouldPollVisibleSession(connected: true, hasRunningTool: false, managed: false, activityStale: true, ticks: 12))
        #expect(!SessionViewModel.shouldPollVisibleSession(connected: true, hasRunningTool: false, managed: false, activityStale: false, ticks: 6))

        let createdAt = Date()
        let working = SubmittedInput(
            id: "pending",
            clientRequestId: "pending",
            text: "continue",
            intent: "auto",
            phase: .working,
            serverInputId: nil,
            lastError: nil,
            createdAt: createdAt
        )
        let queued = SubmittedInput(
            id: "queued",
            clientRequestId: "queued",
            text: "queued image",
            intent: "auto",
            phase: .queued,
            serverInputId: 7,
            lastError: nil,
            createdAt: createdAt
        )
        let failed = SubmittedInput(
            id: "failed",
            clientRequestId: "failed",
            text: "continue",
            intent: "auto",
            phase: .failed,
            serverInputId: nil,
            lastError: "failed",
            createdAt: createdAt
        )
        #expect(SessionViewModel.pendingInputPollDelay(submittedInputs: [queued], now: createdAt) == 750_000_000)
        #expect(SessionViewModel.pendingInputPollDelay(submittedInputs: [queued], now: createdAt.addingTimeInterval(121)) == 5_000_000_000)
        #expect(SessionViewModel.pendingInputPollDelay(submittedInputs: [working], now: createdAt) == 750_000_000)
        #expect(SessionViewModel.pendingInputPollDelay(submittedInputs: [working], now: createdAt.addingTimeInterval(20)) == 2_000_000_000)
        #expect(SessionViewModel.pendingInputPollDelay(submittedInputs: [working], now: createdAt.addingTimeInterval(60)) == 5_000_000_000)
        // A pending send never ages out of polling.
        #expect(SessionViewModel.pendingInputPollDelay(submittedInputs: [working], now: createdAt.addingTimeInterval(121)) == 5_000_000_000)
        #expect(SessionViewModel.pendingInputPollDelay(submittedInputs: [failed], now: createdAt) == nil)
        var noAnswer = failed
        noAnswer.phase = .noAnswer
        #expect(SessionViewModel.pendingInputPollDelay(submittedInputs: [noAnswer], now: createdAt) == 15_000_000_000)
    }

    /// Condition-poll budget for the async helpers below.
    ///
    /// These all poll for a condition and return as soon as it holds, so a
    /// generous ceiling costs nothing on a fast machine — a passing test still
    /// finishes in milliseconds. It only decides how much scheduling delay is
    /// tolerated before a genuinely-satisfied condition gets reported as a
    /// failure. At 2s these flaked on CI (suppressedSecondUnauthorizedLeaves-
    /// StreamReattachable, run 30648338024) while passing locally in 0.084s,
    /// on a runner whose log was full of simulator timeouts. Widening the
    /// ceiling does not weaken any assertion: the condition must still become
    /// true, and every #expect still runs against the real value.
    private let waitBudget: Duration = .seconds(10)

    /// Poll `condition` until it holds or the budget runs out. Prefer this to a
    /// fixed sleep: it returns the moment the state is reached and only fails
    /// when the state never arrives.
    private func waitUntil(_ condition: () -> Bool) async -> Bool {
        let clock = ContinuousClock()
        let deadline = clock.now.advanced(by: waitBudget)
        while clock.now < deadline {
            if condition() { return true }
            try? await Task.sleep(nanoseconds: 20_000_000)
        }
        return condition()
    }

    private func waitForLastItemId(_ model: SessionViewModel, _ expected: String) async {
        let clock = ContinuousClock()
        let deadline = clock.now.advanced(by: waitBudget)
        while clock.now < deadline {
            if model.items.last?.id == expected {
                return
            }
            try? await Task.sleep(nanoseconds: 20_000_000)
        }
    }

    private func waitForItemIds(_ model: SessionViewModel, _ expected: [String]) async {
        let clock = ContinuousClock()
        let deadline = clock.now.advanced(by: waitBudget)
        while clock.now < deadline {
            if model.items.map(\.id) == expected {
                return
            }
            try? await Task.sleep(nanoseconds: 20_000_000)
        }
    }

    private func waitForPubsubSeq(_ model: SessionViewModel, _ seq: Int) async {
        let clock = ContinuousClock()
        let deadline = clock.now.advanced(by: waitBudget)
        while clock.now < deadline, model.appliedCursor.sequence != seq {
            try? await Task.sleep(nanoseconds: 20_000_000)
        }
    }

    private func waitForTailRequests(_ api: FakeStreamResumeClient, atLeast count: Int) async {
        let clock = ContinuousClock()
        let deadline = clock.now.advanced(by: waitBudget)
        while clock.now < deadline {
            if await api.tailRequestCount() >= count {
                return
            }
            try? await Task.sleep(nanoseconds: 20_000_000)
        }
    }

    private func waitForTailHandleRelease(_ model: SessionViewModel) async {
        let clock = ContinuousClock()
        let deadline = clock.now.advanced(by: waitBudget)
        while clock.now < deadline, model.hasPendingAsk {
            try? await Task.sleep(nanoseconds: 20_000_000)
        }
    }

    private func waitForStartCount(_ recorder: StreamFactoryRecorder, atLeast count: Int) async {
        let clock = ContinuousClock()
        let deadline = clock.now.advanced(by: waitBudget)
        while clock.now < deadline {
            if recorder.startCount >= count {
                return
            }
            try? await Task.sleep(nanoseconds: 20_000_000)
        }
    }

    private func waitForProducerCount(_ recorder: StreamFactoryRecorder, _ expected: Int) async {
        let clock = ContinuousClock()
        let deadline = clock.now.advanced(by: waitBudget)
        while clock.now < deadline && recorder.activeProducerCount != expected {
            try? await Task.sleep(nanoseconds: 20_000_000)
        }
    }

    private func waitForStreamDetached(_ model: SessionViewModel) async -> Bool {
        let clock = ContinuousClock()
        let deadline = clock.now.advanced(by: waitBudget)
        while clock.now < deadline {
            if !model.hasRealtimeStreamTaskForTesting {
                return true
            }
            try? await Task.sleep(nanoseconds: 20_000_000)
        }
        return false
    }
}

/// Records stream factory invocations and lets a test drive the live stream.
/// `OSAllocatedUnfairLock.withLock` is safe to call from async contexts (unlike
/// `NSLock.lock()`/`unlock()` under Swift 6 strict concurrency).
private final class StreamFactoryRecorder: Sendable {
    private struct State {
        var cursor = SessionWorkspaceStream.Cursor()
        var startCount = 0
        var nextToken = 0
        var activeProducers = Set<Int>()
        /// Which source owns `continuation` right now. `startStream` stops the
        /// stream it is replacing on a detached task, so a stale `stop()` can
        /// land after its successor has already registered; without this it
        /// tears down the live continuation and every later `emit` goes nowhere.
        var activeToken = 0
        var continuation: AsyncStream<SessionWorkspaceStream.Event>.Continuation?
    }
    private let state = OSAllocatedUnfairLock(initialState: State())

    var cursor: SessionWorkspaceStream.Cursor { state.withLock { $0.cursor } }
    var startCount: Int { state.withLock { $0.startCount } }
    var activeProducerCount: Int { state.withLock { $0.activeProducers.count } }

    func make(_ baseURL: URL, _ sessionId: String, _ cursor: SessionWorkspaceStream.Cursor) -> SessionWorkspaceStreamSource {
        let token = state.withLock { state -> Int in
            state.cursor = cursor
            state.nextToken += 1
            return state.nextToken
        }
        return SessionWorkspaceStreamSource(
            start: { [state] in
                // Do NOT auto-emit .connected: a real 401 stream never reaches
                // the connected event (the 401 is the HTTP response). The test
                // drives events explicitly to model the auth-failure path.
                AsyncStream { continuation in
                    state.withLock {
                        $0.startCount += 1
                        $0.activeProducers.insert(token)
                        $0.activeToken = token
                        $0.continuation = continuation
                    }
                }
            },
            stop: { [state] in
                state.withLock {
                    $0.activeProducers.remove(token)
                    guard $0.activeToken == token else { return }
                    $0.continuation?.finish()
                    $0.continuation = nil
                    $0.activeToken = 0
                }
            },
            clockSkewMs: { 0 }
        )
    }

    func emitConnected() {
        emit(.connected(SessionWorkspaceStream.Connected(session_id: "session-1", server_now_ms: nil)))
    }

    func emitUnauthorized() {
        emit(.unauthorized)
    }

    func emitDecodeFailed() {
        emit(.decodeFailed(detail: "event=workspace_changed error=test"))
    }

    func emit(_ event: SessionWorkspaceStream.Event) {
        let c = state.withLock { $0.continuation }
        c?.yield(event)
    }

    func emitChanged(latestEventId: Int, pubsubSeq: Int?, changeKind: String? = nil, revision: Int? = nil) {
        emit(.changed(SessionWorkspaceStream.WorkspaceChanged(
            session_id: "session-1",
            latest_event_id: latestEventId,
            change_kind: changeKind,
            thread_session_count: 1,
            latest_event_emitted_at_ms: nil,
            server_fanout_at_ms: nil,
            server_now_ms: nil,
            pubsub_seq: pubsubSeq,
            stream_epoch: "epoch-1",
            transcript_revision: revision,
            transcript_preview: nil
        )))
    }

    func emitPreview(text: String, pubsubSeq: Int, changeKind: String = "transcript_preview", revision: Int? = nil) {
        let provisional = changeKind == "transcript_preview"
        emit(.changed(SessionWorkspaceStream.WorkspaceChanged(
            session_id: "session-1",
            latest_event_id: pubsubSeq,
            change_kind: changeKind,
            thread_session_count: 1,
            latest_event_emitted_at_ms: nil,
            server_fanout_at_ms: Int64(Date().timeIntervalSince1970 * 1000),
            server_now_ms: nil,
            pubsub_seq: pubsubSeq,
            stream_epoch: "epoch-1",
            transcript_revision: revision,
            transcript_preview: SessionWorkspaceStream.WorkspaceChanged.TranscriptPreview(
                event_id: pubsubSeq,
                text: text,
                role: "assistant",
                tool_name: nil,
                tool_input_json: nil,
                tool_output_text: nil,
                tool_call_id: nil,
                tool_call_state: nil,
                event_origin: "live_provisional",
                timestamp: "2026-07-16T22:57:28Z",
                is_provisional: provisional,
                is_complete: false,
                content_cursor: "preview-\(pubsubSeq)",
                is_stale: false,
                stale_reason: nil
            )
        )))
    }
}

private actor FakeStreamResumeClient: SessionWorkspaceClient {
    private var workspaces: [SessionWorkspaceResponse]
    private var tailRequests = 0
    private var tailFailuresRemaining = 0
    private var subagents: [SessionSubagent] = []
    private var subagentReads = 0

    init(workspaces: [SessionWorkspaceResponse]) {
        self.workspaces = workspaces
    }

    func tailRequestCount() -> Int { tailRequests }

    func serve(_ next: [SessionWorkspaceResponse]) { workspaces = next }

    func subagentReadCount() -> Int { subagentReads }

    func setSubagents(_ children: [SessionSubagent]) {
        subagents = children
    }

    func sessionSubagents(id: String) async throws -> SessionSubagentsResponse {
        subagentReads += 1
        return SessionSubagentsResponse(sessionId: id, children: subagents)
    }

    private var tailDelayNanoseconds: UInt64 = 0

    /// Hold every tail response for a while, so overlapping wakes are
    /// observable instead of racing an instant fake.
    func delayTailResponses(nanoseconds: UInt64) {
        tailDelayNanoseconds = nanoseconds
    }

    private var holdsTailResponses = false
    private var heldTailResponses: [CheckedContinuation<Void, Never>] = []

    /// Keep every tail read in flight until `releaseTailResponses()`.
    func holdTailResponses() {
        holdsTailResponses = true
    }

    func releaseTailResponses() {
        holdsTailResponses = false
        for held in heldTailResponses { held.resume() }
        heldTailResponses = []
    }

    func failNextTailRequests(_ count: Int) {
        tailFailuresRemaining += max(0, count)
    }

    func sessionWorkspace(id: String, limit: Int, branchMode: String) async throws -> SessionWorkspaceResponse {
        workspaces[0]
    }

    func sessionTranscript(id: String, ask: TranscriptAsk, speculative: Bool) async throws -> TranscriptAnswer {
        tailRequests += 1
        if tailFailuresRemaining > 0 {
            tailFailuresRemaining -= 1
            throw URLError(.cannotConnectToHost)
        }
        if tailDelayNanoseconds > 0 {
            try? await Task.sleep(nanoseconds: tailDelayNanoseconds)
        }
        if holdsTailResponses {
            await withCheckedContinuation { heldTailResponses.append($0) }
        }
        let workspace = nextWorkspace()
        // The transcript stands at its newest event.
        let revision = workspace.projection.items.last?.event.flatMap { Int($0.id) } ?? 0
        return .serving(workspace, to: ask, revision: revision)
    }

    private func nextWorkspace() -> SessionWorkspaceResponse {
        if workspaces.count > 1 {
            return workspaces.removeFirst()
        }
        return workspaces[0]
    }

    func sendInput(id: String, text: String, intent: String, clientRequestId: String) async throws -> SessionInputResponse {
        SessionInputResponse(outcome: .sent, inputId: 1, clientRequestId: clientRequestId, intent: .auto, queued: [])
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
}

private extension SessionWorkspaceResponse {
    func replacingSession(_ session: SessionDetail) -> SessionWorkspaceResponse {
        SessionWorkspaceResponse(session: session, thread: thread, projection: projection, workspaceRevision: workspaceRevision)
    }
}

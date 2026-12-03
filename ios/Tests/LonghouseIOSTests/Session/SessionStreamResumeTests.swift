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
            snapshot: TranscriptSnapshot(
                detail: workspace.session,
                events: workspace.events,
                loadedProjectionItemCount: workspace.events.count,
                totalProjectionItemCount: workspace.projection.total,
                tailSnapshotEventId: "30",
                lastPubsubSeq: 777,
                streamEpoch: "epoch-1",
                workspaceRevisionFingerprint: "sha256:cached"
            )
        )
        store.waitForPendingWrites()

        let recorder = StreamFactoryRecorder()
        let appState = AppState()
        appState.serverURL = serverURL
        let model = SessionViewModel(
            apiFactory: { _ in api },
            streamFactory: { _, _, sinceSeq, fingerprint in
                recorder.make(sinceSeq: sinceSeq, knownWorkspaceFingerprint: fingerprint)
            },
            enableRealtime: true,
            snapshotStore: store
        )

        await model.start(sessionId: "session-1", appState: appState)
        // Let the stream task spin up.
        try? await Task.sleep(nanoseconds: 50_000_000)

        #expect(recorder.lastSinceSeq == 777)
        #expect(recorder.lastKnownWorkspaceFingerprint == "sha256:cached")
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
            streamFactory: { _, _, cursor, fingerprint in
                recorder.make(sinceSeq: cursor, knownWorkspaceFingerprint: fingerprint)
            },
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
            streamFactory: { _, _, cursor, fingerprint in
                recorder.make(sinceSeq: cursor, knownWorkspaceFingerprint: fingerprint)
            },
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
    func unauthorizedTriggersSingleAuthRefreshAndRestart() async throws {
        let workspace = try TestWorkspaceFactory.make(eventId: 30, content: "Tail")
        let api = FakeStreamResumeClient(workspaces: [workspace])
        let recorder = StreamFactoryRecorder()
        let appState = AppState()
        appState.serverURL = serverURL
        let model = SessionViewModel(
            apiFactory: { _ in api },
            streamFactory: { _, _, sinceSeq, fingerprint in
                recorder.make(sinceSeq: sinceSeq, knownWorkspaceFingerprint: fingerprint)
            },
            enableRealtime: true,
            snapshotStore: Self.isolatedSnapshotStore()
        )

        await model.start(sessionId: "session-1", appState: appState)
        await waitForStartCount(recorder, atLeast: 1)
        let startsBefore = recorder.startCount

        // The active stream reports a 401.
        recorder.emitUnauthorized()
        await waitForStartCount(recorder, atLeast: startsBefore + 1)

        // Exactly one refresh REST call and one stream restart.
        #expect(await api.tailRequestCount() >= 1)
        #expect(recorder.startCount == startsBefore + 1)

        // After a successful connect, the guard resets so a later 401 (e.g. a
        // cookie that expires mid-session) can refresh again.
        let startsAfterFirst = recorder.startCount
        let tailRequestsAfterFirst = await api.tailRequestCount()
        recorder.emitConnected()
        try? await Task.sleep(nanoseconds: 30_000_000)
        recorder.emitUnauthorized()
        await waitForStartCount(recorder, atLeast: startsAfterFirst + 1)
        #expect(await api.tailRequestCount() >= tailRequestsAfterFirst + 1)
        #expect(recorder.startCount == startsAfterFirst + 1, "connect should re-arm refresh")

        model.stop()
    }

    @Test
    func suppressedSecondUnauthorizedLeavesStreamReattachable() async throws {
        let workspace = try TestWorkspaceFactory.make(eventId: 30, content: "Tail")
        let api = FakeStreamResumeClient(workspaces: [workspace])
        let recorder = StreamFactoryRecorder()
        let appState = AppState()
        appState.serverURL = serverURL
        let model = SessionViewModel(
            apiFactory: { _ in api },
            streamFactory: { _, _, sinceSeq, fingerprint in
                recorder.make(sinceSeq: sinceSeq, knownWorkspaceFingerprint: fingerprint)
            },
            enableRealtime: true,
            snapshotStore: Self.isolatedSnapshotStore()
        )

        await model.start(sessionId: "session-1", appState: appState)
        await waitForStartCount(recorder, atLeast: 1)

        // First 401 → one refresh + restart. Second 401 (no connect) is
        // suppressed and must drop the dead stream handle.
        let startsBeforeUnauthorized = recorder.startCount
        recorder.emitUnauthorized()
        await waitForStartCount(recorder, atLeast: startsBeforeUnauthorized + 1)
        recorder.emitUnauthorized()
        #expect(await waitForStreamDetached(model), "suppressed 401 should clear the dead stream")
        let startsAfterSuppressed = recorder.startCount

        // A foreground resume of the same session must reattach the stream,
        // proving the dead handle was cleared (start() gates on streamTask==nil).
        await model.start(sessionId: "session-1", appState: appState)
        await waitForStartCount(recorder, atLeast: startsAfterSuppressed + 1)
        #expect(recorder.startCount == startsAfterSuppressed + 1, "resume should reattach a dead stream")

        model.stop()
    }

    @Test
    func replayGapRefreshesTailAndClearsStaleCursor() async throws {
        let workspace = try TestWorkspaceFactory.make(eventId: 30, content: "Tail")
        let api = FakeStreamResumeClient(workspaces: [workspace])
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("lh-stream-gap-tests-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let store = TranscriptSnapshotStore(directory: dir, memoryMaxBytes: 0)
        store.save(
            serverURL: serverURL,
            sessionId: "session-1",
            snapshot: TranscriptSnapshot(
                detail: workspace.session,
                events: workspace.events,
                loadedProjectionItemCount: workspace.events.count,
                totalProjectionItemCount: workspace.projection.total,
                tailSnapshotEventId: "30",
                lastPubsubSeq: 777,
                streamEpoch: "epoch-1",
                workspaceRevisionFingerprint: "sha256:cached-gap"
            )
        )
        store.waitForPendingWrites()

        let recorder = StreamFactoryRecorder()
        let appState = AppState()
        appState.serverURL = serverURL
        let model = SessionViewModel(
            apiFactory: { _ in api },
            streamFactory: { _, _, sinceSeq, fingerprint in
                recorder.make(sinceSeq: sinceSeq, knownWorkspaceFingerprint: fingerprint)
            },
            enableRealtime: true,
            snapshotStore: store
        )

        await model.start(sessionId: "session-1", appState: appState)
        #expect(recorder.lastSinceSeq == 777)
        #expect(recorder.lastKnownWorkspaceFingerprint == "sha256:cached-gap")

        // The stream attaches on its own task; a gap yielded before its
        // continuation exists is dropped, and one still queued when the pause
        // cancels the consumer is never handled. Both left the persisted cursor
        // in place on a loaded runner (run 36625099718), so wait on the state
        // the gap handler sets instead of a fixed delay. It sets the connection
        // state and clears the cursor in one main-actor step.
        await waitForStartCount(recorder, atLeast: 1)
        recorder.emitReplayGap(latestSeq: 0)
        #expect(await waitUntil { model.realtimeConnection == .connected }, "the replay gap was never handled")
        await waitForTailRequests(api, atLeast: 1)
        #expect(await api.tailRequestCount() >= 1)

        model.pauseRealtime()
        await model.start(sessionId: "session-1", appState: appState)
        #expect(recorder.lastSinceSeq == nil, "replay gap should clear stale persisted cursor")
        #expect(recorder.lastKnownWorkspaceFingerprint == nil, "tail refresh should replace a stale cached fingerprint")

        model.stop()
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
            streamFactory: { _, _, sinceSeq, fingerprint in
                recorder.make(sinceSeq: sinceSeq, knownWorkspaceFingerprint: fingerprint)
            },
            enableRealtime: true,
            snapshotStore: Self.isolatedSnapshotStore(),
            realtimeRefreshRetryDelaysNanoseconds: [20_000_000]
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
            streamFactory: { _, _, sinceSeq, fingerprint in
                recorder.make(sinceSeq: sinceSeq, knownWorkspaceFingerprint: fingerprint)
            },
            enableRealtime: true,
            snapshotStore: Self.isolatedSnapshotStore(),
            realtimeRefreshRetryDelaysNanoseconds: [20_000_000]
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
            streamFactory: { _, _, sinceSeq, fingerprint in
                recorder.make(sinceSeq: sinceSeq, knownWorkspaceFingerprint: fingerprint)
            },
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
            streamFactory: { _, _, sinceSeq, fingerprint in
                recorder.make(sinceSeq: sinceSeq, knownWorkspaceFingerprint: fingerprint)
            },
            enableRealtime: true,
            snapshotStore: Self.isolatedSnapshotStore()
        )

        await model.start(sessionId: "session-1", appState: appState)
        await waitForItemIds(model, ["event:10"])
        recorder.emitConnected()
        await api.delayTailResponses(nanoseconds: 150_000_000)
        let baseline = await api.tailRequestCount()

        // A catalog commit fans out as several frames within milliseconds.
        for seq in 1...6 {
            recorder.emitChanged(latestEventId: 10 + seq, pubsubSeq: 700 + seq)
        }

        // One refresh was in flight when the burst arrived; the burst marked
        // it dirty once, and exactly one follow-up ran when it landed. Wait
        // for that follow-up rather than a fixed budget: a loaded CI runner
        // finishes the in-flight refresh later than a laptop does, and the
        // bound that matters is the ceiling, not the wall clock.
        await waitForTailRequests(api, atLeast: baseline + 1)
        try? await Task.sleep(nanoseconds: 300_000_000)
        let requests = await api.tailRequestCount() - baseline
        #expect(requests >= 1 && requests <= 2, "expected 1-2 coalesced tail reads, got \(requests)")

        // The refresh the burst joined must release its handle when it lands.
        // If it does not, the wake loop joins a completed task, never suspends,
        // and pins the main actor — that is how a large live session hung the
        // app, blank past its skeleton, until the process was killed. The
        // request count above cannot see that failure: the spin issues no
        // further requests, it only re-arms.
        await waitForTailHandleRelease(model)
        #expect(
            !model.hasTailRefreshInFlightForTesting,
            "a finished tail refresh left its handle set"
        )

        // And a later wake must still get through, rather than joining the
        // handle the burst already retired.
        recorder.emitChanged(latestEventId: 99, pubsubSeq: 999)
        await waitForTailRequests(api, atLeast: baseline + 2)
        #expect(
            await api.tailRequestCount() >= baseline + 2,
            "a wake after the burst must still be able to refresh"
        )
        model.stop()
    }

    @Test
    func initialSnapshotCoveredByTheJoinedTailDoesNotRefetch() async throws {
        // Opening a session starts the stream beside the first tail fetch, so
        // the stream's initial snapshot frame (no pubsub wake behind it) joins
        // that fetch. Once the fetch has shown the snapshot's latest event, a
        // follow-up would only re-read identical content: a second round trip
        // and render on every open.
        let workspace = try TestWorkspaceFactory.make(eventId: 10, content: "Open", revisionLatestEventId: 10)
        let api = FakeStreamResumeClient(workspaces: [workspace])
        await api.delayTailResponses(nanoseconds: 300_000_000)
        let recorder = StreamFactoryRecorder()
        let model = Self.realtimeModel(api: api, recorder: recorder)

        let opening = Task { await model.start(sessionId: "session-1", appState: self.appState()) }
        await waitForStreamStart(recorder)
        recorder.emitConnected()
        recorder.emitChanged(latestEventId: 10, pubsubSeq: nil)
        await opening.value
        await waitForItemIds(model, ["event:10"])
        await waitForTailHandleRelease(model)
        try? await Task.sleep(nanoseconds: 600_000_000)

        #expect(await api.tailRequestCount() == 1, "a covered snapshot must not force a second tail read")
        model.stop()
    }

    @Test
    func initialSnapshotNewerThanTheJoinedTailStillFollowsUp() async throws {
        // The guard stays for the race it exists for: the snapshot saw an event
        // the in-flight fetch did not, so one more read is required.
        let before = try TestWorkspaceFactory.make(eventId: 10, content: "Before", revisionLatestEventId: 10)
        let after = try TestWorkspaceFactory.make(eventId: 11, content: "After", revisionLatestEventId: 11)
        let api = FakeStreamResumeClient(workspaces: [before, after])
        await api.delayTailResponses(nanoseconds: 300_000_000)
        let recorder = StreamFactoryRecorder()
        let model = Self.realtimeModel(api: api, recorder: recorder)

        let opening = Task { await model.start(sessionId: "session-1", appState: self.appState()) }
        await waitForStreamStart(recorder)
        recorder.emitConnected()
        recorder.emitChanged(latestEventId: 11, pubsubSeq: nil)
        await opening.value
        await waitForItemIds(model, ["event:11"])

        #expect(model.items.map(\.id) == ["event:11"])
        #expect(await api.tailRequestCount() == 2)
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
            streamFactory: { _, _, sinceSeq, fingerprint in
                recorder.make(sinceSeq: sinceSeq, knownWorkspaceFingerprint: fingerprint)
            },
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
            streamFactory: { _, _, sinceSeq, fingerprint in
                recorder.make(sinceSeq: sinceSeq, knownWorkspaceFingerprint: fingerprint)
            },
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
    func durablePreviewTriggersOneTailReconciliation() async throws {
        let before = try TestWorkspaceFactory.make(eventId: 10, content: "Before durable preview")
        let after = try TestWorkspaceFactory.make(eventId: 11, content: "Durable answer")
        let api = FakeStreamResumeClient(workspaces: [before, after])
        let recorder = StreamFactoryRecorder()
        let appState = AppState()
        appState.serverURL = serverURL
        let model = SessionViewModel(
            apiFactory: { _ in api },
            streamFactory: { _, _, sinceSeq, fingerprint in
                recorder.make(sinceSeq: sinceSeq, knownWorkspaceFingerprint: fingerprint)
            },
            enableRealtime: true,
            snapshotStore: Self.isolatedSnapshotStore()
        )

        await model.start(sessionId: "session-1", appState: appState)
        await waitForStartCount(recorder, atLeast: 1)
        recorder.emitConnected()
        let baseline = await api.tailRequestCount()
        recorder.emitPreview(text: "Durable answer", pubsubSeq: 101, provisional: false)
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
        while clock.now < deadline, model.hasTailRefreshInFlightForTesting {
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
        var lastSinceSeq: Int?
        var lastKnownWorkspaceFingerprint: String?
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

    var lastSinceSeq: Int? { state.withLock { $0.lastSinceSeq } }
    var lastKnownWorkspaceFingerprint: String? { state.withLock { $0.lastKnownWorkspaceFingerprint } }
    var startCount: Int { state.withLock { $0.startCount } }
    var activeProducerCount: Int { state.withLock { $0.activeProducers.count } }

    func make(sinceSeq: Int?, knownWorkspaceFingerprint: String?) -> SessionWorkspaceStreamSource {
        let token = state.withLock { state -> Int in
            state.lastSinceSeq = sinceSeq
            state.lastKnownWorkspaceFingerprint = knownWorkspaceFingerprint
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
        let c = state.withLock { $0.continuation }
        c?.yield(.connected(SessionWorkspaceStream.Connected(session_id: "session-1", server_now_ms: nil)))
    }

    func emitUnauthorized() {
        let c = state.withLock { $0.continuation }
        c?.yield(.unauthorized)
    }

    func emitDecodeFailed() {
        let c = state.withLock { $0.continuation }
        c?.yield(.decodeFailed(detail: "event=workspace_changed error=test"))
    }

    func emitReplayGap(latestSeq: Int) {
        let c = state.withLock { $0.continuation }
        c?.yield(.replayGap(SessionWorkspaceStream.ReplayGap(
            session_id: "session-1",
            requested_seq: 777,
            earliest_seq: nil,
            latest_seq: latestSeq,
            reason: "buffer_unavailable"
        )))
    }

    func emitChanged(latestEventId: Int, pubsubSeq: Int?) {
        let c = state.withLock { $0.continuation }
        c?.yield(.changed(SessionWorkspaceStream.WorkspaceChanged(
            session_id: "session-1",
            latest_event_id: latestEventId,
            thread_session_count: 1,
            latest_event_emitted_at_ms: nil,
            server_fanout_at_ms: nil,
            server_now_ms: nil,
            pubsub_seq: pubsubSeq,
            transcript_preview: nil
        )))
    }

    func emitPreview(text: String, pubsubSeq: Int, provisional: Bool = true) {
        let c = state.withLock { $0.continuation }
        c?.yield(.changed(SessionWorkspaceStream.WorkspaceChanged(
            session_id: "session-1",
            latest_event_id: pubsubSeq,
            thread_session_count: 1,
            latest_event_emitted_at_ms: nil,
            server_fanout_at_ms: Int64(Date().timeIntervalSince1970 * 1000),
            server_now_ms: nil,
            pubsub_seq: pubsubSeq,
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

    func failNextTailRequests(_ count: Int) {
        tailFailuresRemaining += max(0, count)
    }

    func sessionWorkspace(id: String, limit: Int, branchMode: String) async throws -> SessionWorkspaceResponse {
        workspaces[0]
    }

    func sessionMobileTail(
        id: String,
        limit: Int,
        offset: Int,
        branchMode: String,
        snapshotEventId: String?,
        cursor: String?
    ) async throws -> SessionMobileTailResponse {
        tailRequests += 1
        if tailFailuresRemaining > 0 {
            tailFailuresRemaining -= 1
            throw URLError(.cannotConnectToHost)
        }
        if tailDelayNanoseconds > 0 {
            try? await Task.sleep(nanoseconds: tailDelayNanoseconds)
        }
        let workspace = nextWorkspace()
        return SessionMobileTailResponse(
            session: workspace.session,
            projection: workspace.projection,
            snapshotEventId: workspace.events.compactMap(\.legacyNumericId).max().map(String.init),
            workspaceRevision: workspace.workspaceRevision
        )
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

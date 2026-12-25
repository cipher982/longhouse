import Foundation
import SwiftUI

extension SessionViewModel {
    func startVisiblePolling(sessionId: String, appState: AppState) {
        pollTask?.cancel()
        pollTask = Task { [weak self] in
            var ticks = 0
            while !Task.isCancelled {
                guard let self = self else { break }
                let pendingPollDelay = await MainActor.run {
                    Self.pendingInputPollDelay(submittedInputs: self.submittedInputs, now: Date())
                }
                let delay = pendingPollDelay ?? Self.visiblePollDelayNanoseconds(completedTicks: ticks)
                try? await Task.sleep(nanoseconds: delay)
                if Task.isCancelled { break }
                ticks += 1
                let (connected, hasRunningTool, setupPending, stillHasPendingInput, activityStale) = await MainActor.run {
                    let now = Date()
                    return (
                        self.streamConnected,
                        self.window.events.contains { $0.toolCallState == .running },
                        self.detail?.canDraftBeforeSendReady == true,
                        Self.pendingInputPollDelay(submittedInputs: self.submittedInputs, now: now) != nil,
                        self.heldActivityEvidenceIsStale(asOf: now)
                    )
                }
                let managed = await MainActor.run {
                    if self.detail?.canDraftBeforeSendReady == true { return true }
                    guard let facts = self.detail?.stateFacts else { return false }
                    return facts.controlOwnership == "owned"
                        || facts.mode == "console"
                }
                // Polling is a correctness fallback, not a second live lane.
                // A healthy stream applies provisional transcript patches
                // directly and later emits a durable revision wake. Polling
                // while that stream is healthy amplifies every pending turn
                // into repeated reads.
                if Self.shouldPollVisibleSession(
                    connected: connected,
                    hasRunningTool: hasRunningTool,
                    managed: managed,
                    setupPending: setupPending,
                    pendingInput: stillHasPendingInput,
                    activityStale: activityStale,
                    ticks: ticks
                ) {
                    self.openWaterfall?.mark(
                        "poll_tail",
                        "connected=\(connected) setup_pending=\(setupPending) pending_input=\(stillHasPendingInput) running_tool=\(hasRunningTool) activity_stale=\(activityStale) tick=\(ticks)"
                    )
                    await self.pollTick(sessionId: sessionId, appState: appState)
                }
            }
        }
    }

    static func shouldPollVisibleSession(
        connected: Bool,
        hasRunningTool: Bool,
        managed: Bool,
        setupPending: Bool = false,
        pendingInput: Bool = false,
        activityStale: Bool = false,
        ticks: Int
    ) -> Bool {
        if ticks <= 3 { return !connected }
        if pendingInput {
            // A parsed SSE handshake proves the stream was live once, not that
            // every later frame reaches the phone. Keep one low-frequency
            // correctness fetch while an optimistic send is unresolved so a
            // buffered or silently stalled stream cannot leave "Working..."
            // on screen forever. Disconnected streams retain the faster path.
            return !connected || ticks.isMultiple(of: 4)
        }
        // Launch-state changes arrive on the workspace stream. Polling the
        // transcript while that stream is healthy turned every new
        // Console launch into a 750ms request/build/WebKit-render loop.
        if setupPending { return !connected }
        if !connected { return true }
        // An activity window is decided by the reader's clock, not by a
        // provider frame, so a healthy stream can hold a claim nothing will
        // ever correct: a wedged turn ships nothing further, and the compact
        // detail lane refuses a response that carries no newer catalog commit.
        // One slow fetch replaces the client's own guess with the server's
        // verdict ("Last observed thinking").
        if activityStale { return ticks.isMultiple(of: 6) }
        if hasRunningTool, ticks % 12 == 0 { return true }
        _ = managed
        return false
    }

    /// Is this viewer still rendering provider work from a window that has
    /// passed? Mirrors `activityClaimIsStale` in `web/src/shared/session/activityEvidence.ts`.
    ///
    /// It asks about states that make a *claim* -- work in flight, or an
    /// explicit stall -- so the server's re-mint (which serves `unknown` with
    /// the same past window) clears the predicate and the poll stops.
    private func heldActivityEvidenceIsStale(asOf now: Date) -> Bool {
        guard let facts = detail?.stateFacts else { return false }
        let claimsWork =
            facts.activityState == "thinking"
            || facts.activityState == "executing"
            || facts.activityState == "stalled"
        return claimsWork && !facts.activityEvidenceIsLive(asOf: now)
    }

    static func visiblePollDelayNanoseconds(completedTicks: Int) -> UInt64 {
        completedTicks < 3 ? 750_000_000 : 5_000_000_000
    }

    /// A pending send polls its exact receipt until it settles, slower as it
    /// ages; a stale Console turn never stops it.
    static func pendingInputPollDelay(submittedInputs: [SubmittedInput], now: Date) -> UInt64? {
        let activePhases: Set<SubmittedInputPhase> = [.submitting, .queued, .working]
        if submittedInputs.contains(where: {
            activePhases.contains($0.phase) && $0.turnId != nil
        }) {
            // Console turn state is authoritative by ID, including queued
            // turns that have outlived the recent-list window.
            return 2_000_000_000
        }
        let activeAges = submittedInputs.compactMap { input -> TimeInterval? in
            guard activePhases.contains(input.phase) else { return nil }
            return max(0, now.timeIntervalSince(input.createdAt))
        }
        guard let youngest = activeAges.min() else {
            // A late echo can still settle a no-answer or stale row as delivered.
            return submittedInputs.contains { $0.phase == .noAnswer || $0.phase == .stale } ? 15_000_000_000 : nil
        }
        if youngest <= 15 { return 750_000_000 }
        if youngest <= 45 { return 2_000_000_000 }
        return 5_000_000_000
    }

    func startStream(sessionId: String, appState: AppState) {
        // A prior stream actor may still own a URLSession + draining task.
        // Stop it before replacing the reference — otherwise it leaks until
        // timeoutIntervalForResource (1h) expires on its own.
        streamTask?.cancel()
        if let prior = stream {
            Task { await prior.stop() }
        }
        streamConnected = false
        #if DEBUG
        let rawBaseURL = (appState.serverURL.isEmpty && UITestHooks.chatFixtureName != nil)
            ? "https://fixture.longhouse.invalid"
            : appState.serverURL
        #else
        let rawBaseURL = appState.serverURL
        #endif
        guard !rawBaseURL.isEmpty, let base = URL(string: rawBaseURL) else {
            setRealtimeConnection(.disconnected)
            return
        }
        setRealtimeConnection(.connecting)
        // A sequence without its runtime epoch is not comparable to the
        // current process. Old snapshots may predate epoch persistence, so
        // deliberately start cold and let the durable tail provide truth.
        let resumeSeq = streamEpoch == nil ? nil : lastPubsubSeq
        openWaterfall?.mark(
            "stream_start",
            "since_seq=\(resumeSeq ?? 0) known_epoch=\(streamEpoch != nil)"
        )
        let s = streamFactory(base, sessionId, resumeSeq)
        stream = s
        streamTask = Task { [weak self] in
            await s.setStreamEpoch(self?.streamEpoch)
            let events = await s.start()
            for await event in events {
                if Task.isCancelled { break }
                await self?.handleStreamEvent(event, sessionId: sessionId, appState: appState)
            }
        }
    }

    private func handleStreamEvent(_ event: SessionWorkspaceStream.Event, sessionId: String, appState: AppState) async {
        switch event {
        case .connected(let connected):
            let epochChanged = connected.stream_epoch != nil
                && streamEpoch != nil
                && connected.stream_epoch != streamEpoch
            if let epoch = connected.stream_epoch {
                streamEpoch = epoch
            }
            streamConnected = true
            if connected.admission == .open {
                observeHostServingEvidence(sessionId: sessionId)
            }
            setRealtimeConnection(.connected)
            openWaterfall?.mark(
                "stream_connected",
                "epoch=\(connected.stream_epoch ?? "unknown")"
            )
            // A restarted process can reuse sequence values.
            if epochChanged { lastPubsubSeq = nil }
            // Whatever changed while nobody listened reaches no later frame.
            wakeTranscript(
                sessionId: sessionId,
                appState: appState,
                revision: connected.transcript_revision,
                refreshesSubagents: isTranscriptFrameReady
            )
            let normalizedServerURL = TranscriptSnapshot.normalizedServerURL(appState.serverURL)
            let authGeneration = SharedAuthStore.authGeneration(for: normalizedServerURL)
            let pending = pendingInputStore.load(
                serverURL: normalizedServerURL,
                sessionId: sessionId,
                authGeneration: authGeneration
            )
            if !pending.isEmpty {
                await reconcilePendingInputs(
                    pending,
                    sessionId: sessionId,
                    appState: appState,
                    authGeneration: authGeneration
                )
            }
        case .hostLifecycle(let lifecycle):
            applyHostLifecycle(lifecycle, sessionId: sessionId)
        case .disconnected(let error):
            streamConnected = false
            setRealtimeConnection(.disconnected)
            openWaterfall?.mark("stream_disconnected", "error=\(error?.localizedDescription ?? "none")")
        case .decodeFailed(let detail):
            // The cursor is already past the frame; only durable state can
            // recover whatever it carried.
            openWaterfall?.mark("stream_decode_failed", detail)
            wakeTranscript(sessionId: sessionId, appState: appState)
        case .diagnostic(let stage, let detail):
            openWaterfall?.mark(stage, detail)
        case .unauthorized:
            streamConnected = false
            setRealtimeConnection(.disconnected)
            openWaterfall?.mark("stream_unauthorized")
            await handleStreamUnauthorized(sessionId: sessionId, appState: appState)
        case .replayGap(let gap):
            streamConnected = true
            setRealtimeConnection(.connected)
            let epochChanged = gap.stream_epoch != nil
                && streamEpoch != nil
                && gap.stream_epoch != streamEpoch
            if let epoch = gap.stream_epoch {
                streamEpoch = epoch
            }
            openWaterfall?.mark(
                "stream_replay_gap",
                "requested=\(gap.requested_seq) latest=\(gap.latest_seq) reason=\(gap.reason)"
            )
            if gap.session_id == sessionId {
                // A runtime restart is an unconfirmed cursor boundary. Do not
                // carry its sequence into the next stream; refresh truth.
                lastPubsubSeq = epochChanged || gap.reason == "stream_epoch_changed"
                    ? nil
                    : (gap.latest_seq > 0 ? gap.latest_seq : nil)
            }
            wakeTranscript(sessionId: sessionId, appState: appState)
        case .heartbeat:
            break
        case .stateDelta(let frame):
            guard activeSessionId == sessionId,
                  !realtimePaused,
                  !Task.isCancelled,
                  frame.sessionId == sessionId
            else { return }
            if let seq = frame.pubsubSeq {
                lastPubsubSeq = max(lastPubsubSeq ?? 0, seq)
            }
            let loaded = frame.state.session.sessionDetail
            applyPrimaryDetail(loaded)
            openWaterfall?.mark(
                "stream_state_delta_applied",
                "seq=\(frame.pubsubSeq ?? 0) title_chars=\(loaded.displayTitle.count)"
            )
        case .changed(let change):
            let epochChanged = change.stream_epoch != nil
                && streamEpoch != nil
                && change.stream_epoch != streamEpoch
            if let epoch = change.stream_epoch {
                streamEpoch = epoch
            }
            if epochChanged {
                lastPubsubSeq = nil
                wakeTranscript(sessionId: sessionId, appState: appState, revision: change.transcript_revision)
                return
            }
            let nowMs = Int64(Date().timeIntervalSince1970 * 1000)
            let clockSkewMs = Int(clamping: await stream?.clockSkewMs() ?? 0)
            guard activeSessionId == sessionId,
                  !realtimePaused,
                  !Task.isCancelled
            else { return }
            // Only a live wake times the render it causes; a replayed one
            // (back from the background) would time the absence.
            pendingRealtimeTelemetry = LiveRenderBeacon.isLive(
                serverFanoutAtMs: change.server_fanout_at_ms,
                replayed: change.replayed
            )
                ? PendingRealtimeTelemetry(
                    latestEventId: change.latest_event_id,
                    serverFanoutAtMs: change.server_fanout_at_ms,
                    clientReceivedAtMs: nowMs,
                    clockSkewMs: clockSkewMs,
                    catalogCommitSeq: change.catalog_commit_seq,
                    pubsubSeq: change.pubsub_seq
                )
                : nil
            if let seq = change.pubsub_seq {
                lastPubsubSeq = seq
            }
            openWaterfall?.mark(
                "stream_changed",
                "latest=\(change.latest_event_id) seq=\(change.pubsub_seq ?? 0) catalog_commit=\(change.catalog_commit_seq ?? 0) preview=\(change.transcript_preview != nil)"
            )
            if let transcriptPreview = change.transcript_preview?.sessionTranscriptPreview {
                applyRealtimeTranscriptPreview(transcriptPreview, sessionId: sessionId)
                openWaterfall?.mark(
                    "stream_preview_applied",
                    "seq=\(change.pubsub_seq ?? 0) provisional=\(transcriptPreview.isProvisional)"
                )
            }
            // Live text moves no saved row, unless its frame also reports one.
            // Its end may mean one landed, and the text stays until that answer
            // so the reply does not blink.
            if change.change_kind == "transcript_preview" {
                if change.transcript_preview == nil {
                    askLane.previewWithdrawn = true
                } else if (change.transcript_revision ?? 0) <= window.transcriptRevision {
                    return
                }
            }
            // The first frame of a stream names no change, and attaching asked.
            if change.change_kind == nil, (change.pubsub_seq ?? 0) == 0 { return }
            wakeTranscript(
                sessionId: sessionId,
                appState: appState,
                revision: change.transcript_revision,
                // These change the session's chrome, not what its workers did.
                refreshesSubagents: !["runtime", "title_update", "read_update"].contains(change.change_kind)
            )
            let normalizedServerURL = TranscriptSnapshot.normalizedServerURL(appState.serverURL)
            let authGeneration = SharedAuthStore.authGeneration(for: normalizedServerURL)
            let pending = pendingInputStore.load(
                serverURL: normalizedServerURL,
                sessionId: sessionId,
                authGeneration: authGeneration
            )
            if !pending.isEmpty {
                await reconcilePendingInputs(
                    pending,
                    sessionId: sessionId,
                    appState: appState,
                    authGeneration: authGeneration
                )
            }
        }
    }

    /// Something about the session changed, or may have while nobody listened.
    private func wakeTranscript(
        sessionId: String,
        appState: AppState,
        revision: Int? = nil,
        refreshesSubagents: Bool = true
    ) {
        guard activeSessionId == sessionId, !realtimePaused, let api = apiFactory(appState.serverURL) else { return }
        if let revision { askLane.reportedRevision = max(askLane.reportedRevision, revision) }
        let wants = TranscriptWants(isWake: true, refreshesSubagents: refreshesSubagents)
        queueAsk(api: api, sessionId: sessionId, wants: wants)
    }

    /// The SSE stream got a 401 and stopped its own retry loop. The token is
    /// gone: drop the dead stream and sign out. No retry.
    private func handleStreamUnauthorized(sessionId: String, appState: AppState) async {
        guard activeSessionId == sessionId, !Task.isCancelled else { return }
        let deadStream = stream
        streamTask = nil
        stream = nil
        await deadStream?.stop()
        appState.handleExpiredSession()
    }

    private func pollTick(sessionId: String, appState: AppState) async {
        guard let api = apiFactory(appState.serverURL) else { return }
        let normalizedServerURL = TranscriptSnapshot.normalizedServerURL(appState.serverURL)
        let authGeneration = SharedAuthStore.authGeneration(for: normalizedServerURL)
        let pending = pendingInputStore.load(
            serverURL: normalizedServerURL,
            sessionId: sessionId,
            authGeneration: authGeneration
        )
        if !pending.isEmpty {
            await reconcilePendingInputs(
                pending,
                sessionId: sessionId,
                appState: appState,
                authGeneration: authGeneration
            )
        }
        try? await askTranscript(api: api, sessionId: sessionId)
    }

    /// Preview frames are frequent while a provider is speaking: a burst of
    /// them publishes once, with whatever is newest by then.
    private func applyRealtimeTranscriptPreview(_ preview: SessionTranscriptPreview, sessionId: String) {
        guard activeSessionId == sessionId, !realtimePaused else { return }
        askLane.previewWithdrawn = false
        detail = detail?.replacingTranscriptPreview(preview)
        guard previewPublishTask == nil else { return }
        previewPublishTask = Task { [weak self] in
            guard let self, !Task.isCancelled else { return }
            self.previewPublishTask = nil
            guard self.activeSessionId == sessionId, !self.realtimePaused else { return }
            withAnimation(nil) { self.publishItems() }
        }
    }
}

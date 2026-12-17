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
                        self.lastWorkspaceEvents.contains { $0.toolCallState == .running },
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
                // into repeated full-tail rebuilds.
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
        // entire mobile tail while that stream is healthy turned every new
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
            // A late echo can still settle a no-answer row as delivered.
            return submittedInputs.contains { $0.phase == .noAnswer } ? 15_000_000_000 : nil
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
            "since_seq=\(resumeSeq ?? 0) known_epoch=\(streamEpoch != nil) known_fingerprint=\(lastWorkspaceRevisionFingerprint != nil)"
        )
        let s = streamFactory(base, sessionId, resumeSeq, lastWorkspaceRevisionFingerprint)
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
            streamAuthRefreshAttempted = false
            openWaterfall?.mark(
                "stream_connected",
                "epoch=\(connected.stream_epoch ?? "unknown")"
            )
            if epochChanged {
                // A restarted process can reuse sequence values. Discard the
                // old cursor/fingerprint and converge from the durable tail.
                lastPubsubSeq = nil
                lastWorkspaceRevisionFingerprint = nil
                if let api = apiFactory(appState.serverURL) {
                    requestRealtimeRefresh(api: api, sessionId: sessionId)
                }
            }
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
            guard let api = apiFactory(appState.serverURL) else { return }
            requestRealtimeRefresh(api: api, sessionId: sessionId)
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
                lastWorkspaceRevisionFingerprint = nil
            }
            guard let api = apiFactory(appState.serverURL) else { return }
            requestRealtimeRefresh(api: api, sessionId: sessionId)
        case .heartbeat:
            break
        case .projectionDelta(let frame):
            guard activeSessionId == sessionId, frame.sessionId == sessionId,
                  pendingProjection?.sequence == frame.sequence,
                  pendingProjection?.revision == frame.revision else { return }
            pendingProjection?.delta = frame
        case .stateDelta(let frame):
            guard activeSessionId == sessionId,
                  !realtimePaused,
                  !Task.isCancelled,
                  frame.sessionId == sessionId
            else { return }
            stateDeltaFallbackTask?.cancel()
            stateDeltaFallbackTask = nil
            if let seq = frame.pubsubSeq {
                lastPubsubSeq = max(lastPubsubSeq ?? 0, seq)
            }
            let loaded = frame.state.session.sessionDetail
            let acceptsState = shouldAcceptPrimaryDetail(loaded)
            applyPrimaryDetail(loaded)
            // An ingest wake promises rows followed by state. Only apply a
            // complete pair from the same catalog revision and stream wake.
            if let pending = pendingProjection, let api = apiFactory(appState.serverURL) {
                cancelProjectionWait()
                guard acceptsState, pending.sequence == frame.pubsubSeq,
                      pending.revision == frame.state.transcriptRevision, let delta = pending.delta,
                      await applyPushedProjection(delta, api: api, sessionId: sessionId)
                else {
                    requestRealtimeRefresh(api: api, sessionId: sessionId)
                    return
                }
            }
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
                lastWorkspaceRevisionFingerprint = nil
                guard let api = apiFactory(appState.serverURL) else { return }
                requestRealtimeRefresh(api: api, sessionId: sessionId)
                return
            }
            // Push wakes refresh compact metadata or the transcript tail,
            // depending on whether the server says rows actually changed.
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
                if transcriptPreview.isProvisional {
                    return
                }
            }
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
            if pendingProjection != nil {
                requestRealtimeRefresh(api: api, sessionId: sessionId)
                return
            }
            if change.change_kind == "ingest", change.session_id == sessionId,
               change.projection_delta == "follows", change.state_delta == "follows",
               change.replayed != true, let seq = change.pubsub_seq, let revision = change.transcript_revision,
               transcriptRowsReconciled, tailRefreshTask == nil, realtimeRefreshTask == nil,
               pending.isEmpty, Self.pendingInputPollDelay(submittedInputs: submittedInputs, now: Date()) == nil {
                pendingProjection = (seq, revision, nil)
                projectionFallbackTask = Task { [weak self] in
                    try? await Task.sleep(nanoseconds: 500_000_000)
                    guard !Task.isCancelled, let self, self.activeSessionId == sessionId,
                          !self.realtimePaused, self.pendingProjection?.sequence == seq else { return }
                    self.requestRealtimeRefresh(api: api, sessionId: sessionId)
                }
                return
            }
            switch change.change_kind {
            case "runtime", "title_update", "read_update":
                // These wakes change native chrome, not transcript rows.
                // When the server promises an inline `state_delta`, wait briefly
                // for it before falling back to an HTTP detail roundtrip.
                if change.state_delta == "follows" {
                    scheduleStateDeltaFallback(api: api, sessionId: sessionId)
                } else {
                    loadPrimaryDetail(api: api, sessionId: sessionId)
                }
            default:
                // The initial snapshot on connect has no pubsub wake behind it.
                let isInitialSnapshot = change.change_kind == nil && (change.pubsub_seq ?? 0) == 0
                requestRealtimeRefresh(
                    api: api,
                    sessionId: sessionId,
                    initialSnapshotEventId: isInitialSnapshot ? change.latest_event_id : nil
                )
            }
        }
    }
    func cancelProjectionWait() {
        projectionFallbackTask?.cancel()
        projectionFallbackTask = nil
        pendingProjection = nil
    }

    /// The SSE stream got a 401 and stopped its own retry loop. Refresh auth
    /// once, then restart the stream with the rotated cookies. A REST call
    /// drives `LonghouseAPI.data()`, whose built-in 401→/api/auth/refresh→retry
    /// rotates and persists the session cookie as a side effect; the restarted
    /// stream then reads the fresh cookie from `SharedAuthStore`. We attempt
    /// this at most once per stream session to avoid a refresh→401 loop.
    private func handleStreamUnauthorized(sessionId: String, appState: AppState) async {
        // This runs inside the stream's own consuming task. If the scene
        // paused (pauseRealtime cancels that task) bail out — Task.isCancelled
        // is the precise signal that we must not resurrect the stream.
        guard activeSessionId == sessionId, !Task.isCancelled else { return }
        // Second 401 with no successful connect in between: don't refresh-loop.
        // The actor has already stopped its retry loop, so drop our handles to
        // the now-dead stream; a later foreground start() will reattach since
        // it gates on streamTask == nil.
        guard !streamAuthRefreshAttempted else {
            let deadStream = stream
            streamTask = nil
            stream = nil
            await deadStream?.stop()
            return
        }
        streamAuthRefreshAttempted = true
        guard let api = apiFactory(appState.serverURL) else { return }
        // Best-effort: success refreshes cookies; failure leaves content intact
        // and surfaces via refreshErrorMessage on the next reconcile.
        try? await refreshTail(api: api, sessionId: sessionId, allowFailure: true)
        // Re-check after the await: the scene may have paused mid-refresh.
        guard activeSessionId == sessionId, !Task.isCancelled else { return }
        startStream(sessionId: sessionId, appState: appState)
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
        try? await refreshTail(api: api, sessionId: sessionId, allowFailure: true)
    }

    /// One durable refresh per burst of wakes. A catalog commit fans out as
    /// several frames within milliseconds; refreshing once per frame turned a
    /// burst of N into N sequential tail reads and N WebKit renders. While a
    /// refresh is in flight the newest wake only marks it dirty, and at most
    /// one follow-up runs when it lands.
    private func requestRealtimeRefresh(
        api: SessionWorkspaceClient,
        sessionId: String,
        initialSnapshotEventId: Int? = nil
    ) {
        cancelProjectionWait()
        if let initialSnapshotEventId {
            realtimeWakeSnapshotEventId = max(realtimeWakeSnapshotEventId ?? initialSnapshotEventId, initialSnapshotEventId)
        } else {
            realtimeWakeNeedsFollowUp = true
        }
        if realtimeRefreshTask != nil {
            realtimeRefreshPending = true
            return
        }
        realtimeRefreshRequestToken &+= 1
        let requestToken = realtimeRefreshRequestToken
        realtimeRefreshTask = Task { [weak self] in
            guard let self else { return }
            // The forced follow-up is a one-shot per joined request: "the
            // request I joined may have captured its snapshot before this
            // wake", which one fetch settles. Re-arming it on every pass
            // instead made the loop depend on a handle it kept re-joining —
            // and a join that resolves without suspending never yields the
            // actor, so nothing could release it and the main thread was
            // pinned for as long as the app lived.
            var forcedFollowUp = false
            repeat {
                self.realtimeRefreshPending = false
                let passSnapshotEventId = self.realtimeWakeSnapshotEventId
                let passNeedsFollowUp = self.realtimeWakeNeedsFollowUp
                self.realtimeWakeSnapshotEventId = nil
                self.realtimeWakeNeedsFollowUp = false
                let joined = await self.refreshTailAfterRealtimeWake(api: api, sessionId: sessionId)
                // Opening a session starts the stream beside the first tail
                // fetch, so the stream's initial snapshot frame joins that
                // fetch. When the fetch already showed the snapshot's latest
                // event, a follow-up re-reads identical content: a second
                // round trip and render on every open.
                let snapshotCovered = !passNeedsFollowUp
                    && passSnapshotEventId.map { $0 <= (self.tailObservedEventId ?? Int.min) } == true
                if joined, !forcedFollowUp, !snapshotCovered {
                    forcedFollowUp = true
                    self.realtimeRefreshPending = true
                } else if !joined {
                    forcedFollowUp = false
                }
            } while self.realtimeRefreshPending
                && self.activeSessionId == sessionId
                && self.realtimeRefreshRequestToken == requestToken
                && !Task.isCancelled
            if self.realtimeRefreshRequestToken == requestToken {
                self.realtimeRefreshTask = nil
            }
        }
    }

    /// Returns whether this pass joined a refresh that then completed
    /// successfully. Only that case earns the caller's follow-up: the request
    /// it joined may have captured its snapshot before this wake. A pass that
    /// fetched for itself needs nothing, and a pass that failed has already
    /// scheduled its own retry — forcing a second attempt alongside that retry
    /// would double-count the failure and defeat the backoff. The loop owns its
    /// own exit condition; this does not re-arm anything by itself.
    @discardableResult
    private func refreshTailAfterRealtimeWake(
        api: SessionWorkspaceClient,
        sessionId: String
    ) async -> Bool {
        guard activeSessionId == sessionId, !realtimePaused else { return false }
        let generation = routeLoadGeneration
        let joinedExistingTail = tailRefreshTask != nil
        do {
            try await refreshTail(api: api, sessionId: sessionId)
            guard isCurrentRoute(sessionId: sessionId, generation: generation) else { return false }
            loadSubagents(api: api, sessionId: sessionId)
            realtimeRefreshFailureCount = 0
            realtimeRefreshRetryTask?.cancel()
            realtimeRefreshRetryTask = nil
            refreshErrorMessage = nil
        } catch is CancellationError {
            return false
        } catch {
            guard isCurrentRoute(sessionId: sessionId, generation: generation), !realtimePaused else {
                return false
            }
            scheduleRealtimeRefreshRetry(api: api, sessionId: sessionId)
            // The failure owns the next attempt. Reporting the join here would
            // force one alongside that retry, which is the double-count this
            // rule exists to avoid.
            return false
        }
        return joinedExistingTail
    }

    private func scheduleRealtimeRefreshRetry(api: SessionWorkspaceClient, sessionId: String) {
        guard activeSessionId == sessionId, !realtimePaused else { return }
        realtimeRefreshFailureCount += 1
        refreshErrorMessage = "Live update delayed. Retrying..."
        let delays = realtimeRefreshRetryDelaysNanoseconds.isEmpty
            ? [1_000_000_000]
            : realtimeRefreshRetryDelaysNanoseconds
        let index = min(
            max(0, realtimeRefreshFailureCount - 1),
            delays.count - 1
        )
        let delay = delays[index]
        realtimeRefreshRetryTask?.cancel()
        realtimeRefreshRetryTask = Task { [weak self] in
            try? await Task.sleep(nanoseconds: delay)
            if Task.isCancelled { return }
            guard let self, self.activeSessionId == sessionId, !self.realtimePaused else { return }
            // Route the retry through the coalescing entry point rather than
            // calling the fetch directly. A retry that lands while a refresh is
            // already in flight then gets the same bounded follow-up every
            // other wake gets, instead of joining and dropping it.
            self.requestRealtimeRefresh(api: api, sessionId: sessionId)
        }
    }

    private func applyRealtimeTranscriptPreview(_ preview: SessionTranscriptPreview, sessionId: String) {
        guard activeSessionId == sessionId, !realtimePaused else { return }
        detail = detail?.replacingTranscriptPreview(preview)
        queueCurrentPreviewBuild(sessionId: sessionId)
    }

    func queueCurrentPreviewBuild(sessionId: String) {
        guard activeSessionId == sessionId, !realtimePaused else { return }
        let currentPreview = detail?.transcriptPreview
        let request = RealtimePreviewBuildRequest(
            buildInput: projectionItemsWithTranscriptPreview(
                lastWorkspaceProjectionItems,
                durableEvents: lastWorkspaceEvents,
                preview: currentPreview
            ),
            subagents: subagents,
            preview: currentPreview,
            transcriptReadThrough: pendingTranscriptReadThrough ?? transcriptReadThrough,
            buildRevision: timelineBuildRevision,
            sourceRevision: transcriptInputRevision,
            routeGeneration: routeLoadGeneration,
            sessionId: sessionId
        )
        // Preview frames are frequent while a provider is speaking. Keep one
        // detached build in flight and retain only the newest pending input;
        // cancelling an awaiting wrapper cannot interrupt the build's
        // synchronous work once it has entered the detached task.
        if realtimePreviewBuildTask != nil {
            pendingRealtimePreviewBuild = request
        } else {
            startRealtimePreviewBuild(request)
        }
    }

    private func startRealtimePreviewBuild(_ request: RealtimePreviewBuildRequest) {
        realtimePreviewBuildTask = Task { [weak self] in
            guard let self else { return }
            self.finishRealtimePreviewBuild(
                request,
                builtItems: request.buildInput,
                shouldPublish: !Task.isCancelled
            )
        }
    }

    private func finishRealtimePreviewBuild(
        _ request: RealtimePreviewBuildRequest,
        builtItems: [SessionProjectionItem],
        shouldPublish: Bool
    ) {
        realtimePreviewBuildTask = nil
        let pending = pendingRealtimePreviewBuild
        pendingRealtimePreviewBuild = nil
        var didPublish = false

        let previewIsCurrent = detail?.transcriptPreview == request.preview
        if shouldPublish,
           activeSessionId == request.sessionId,
           routeLoadGeneration == request.routeGeneration,
           !realtimePaused,
           timelineBuildRevision == request.buildRevision,
           transcriptInputRevision == request.sourceRevision,
           (previewIsCurrent || pending != nil) {
            withAnimation(nil) {
                items = builtItems
                if transcriptRowsReconciled {
                    transcriptRowsPublishedPreview = request.preview
                }
                // Publish the watermark only with the rows whose repair build
                // carries it. Retain a newer boundary if another wake arrived
                // while this detached build was running.
                markTranscriptNeedsReadThrough(
                    retainedTranscriptReadThrough(request.transcriptReadThrough)
                )
            }
            didPublish = true
        }

        guard var pending,
              activeSessionId == pending.sessionId,
              !realtimePaused
        else { return }
        // Publishing the completed preview increments timelineBuildRevision
        // through items.didSet. The queued preview is newer than that local
        // publication, so carry the current revision forward instead of
        // discarding the whole burst as stale.
        if didPublish {
            pending.buildRevision = timelineBuildRevision
        }
        startRealtimePreviewBuild(pending)
    }
}

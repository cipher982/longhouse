import Foundation
import SwiftUI

/// What the next ask is for, gathered while another one runs or waits.
struct TranscriptWants {
    /// Rows to open farther back.
    var extend = 0
    /// Asked by a stream wake: nobody awaits the answer, so a failure has to
    /// show itself.
    var isWake = false
    /// Rows changed, so the workers they mention may have too.
    var refreshesSubagents = false

    mutating func add(_ other: TranscriptWants) {
        extend += other.extend
        isWake = isWake || other.isWake
        refreshesSubagents = refreshesSubagents || other.refreshesSubagents
    }
}

/// The window changes in one way: an ask is answered. One ask runs at a time.
/// What is wanted meanwhile waits for the next, which starts after it was
/// wanted and so covers whatever changed.
struct TranscriptAskLane {
    typealias Ask = (token: Int, task: Task<Void, Error>)

    /// Between the starts of two asks, so a busy turn's writes share one.
    /// Longer, and a saved row lands after the live reply below it was drawn
    /// and pushes it down.
    static let minGap: Duration = .milliseconds(100)
    static let retryBase: Duration = .seconds(1)
    static let retryLongest: Duration = .seconds(15)
    /// Asks repeated because their answer was from before a reported revision,
    /// before that answer is taken as it is.
    static let behindTries = 6

    var running: Ask?
    var waiting: Ask?
    var runningWants = TranscriptWants()
    /// For the waiting ask, or for the retry of one that failed.
    var wants = TranscriptWants()
    var lastStart: ContinuousClock.Instant?
    var failures = 0
    /// The newest transcript revision the stream said the server is at.
    var reportedRevision = 0
    var behind = 0
    var retry: Task<Void, Never>?
    /// The stream said the live text is gone: the answer to an ask that started
    /// after that clears it, unless it carries newer text.
    var previewWithdrawn = false
    var nextToken = 0

    static func retryDelay(afterFailures failures: Int, base: Duration = retryBase) -> Duration {
        min(base * (1 << min(failures, 10)), retryLongest)
    }

    mutating func cancel() {
        running?.task.cancel()
        waiting?.task.cancel()
        retry?.cancel()
        self = TranscriptAskLane(nextToken: nextToken)
    }
}

extension SessionViewModel {
    /// The server's per-request cap on `/event-bodies` cursors.
    nonisolated static let liteBodyBatchLimit = 20

    /// An expanded row asked for the full bodies of its cut events. Only
    /// cursors of events this screen holds and that the server actually cut
    /// are fetched; the rest of the message is ignored.
    func loadToolBodies(cursors requested: [String], sessionId: String, appState: AppState) async {
        guard activeSessionId == sessionId, let api = apiFactory(appState.serverURL) else { return }
        let held = Set(window.events.compactMap(\.liteBodyCursor))
        let wanted = requested.filter {
            held.contains($0) && liteBodies.bodies[$0] == nil
                && !liteBodies.loading.contains($0) && !liteBodies.unavailable.contains($0)
                && liteBodies.mayRetry($0)
        }
        guard !wanted.isEmpty else { return }
        let generation = liteBodyGeneration
        mutateLiteBodies { state in
            state.failed.subtract(wanted)
            state.loading.formUnion(wanted)
        }
        var start = 0
        while start < wanted.count {
            let batch = Array(wanted[start..<min(start + Self.liteBodyBatchLimit, wanted.count)])
            start += batch.count
            let response = try? await api.sessionEventBodies(id: sessionId, cursors: batch)
            guard generation == liteBodyGeneration, activeSessionId == sessionId else { return }
            var next = liteBodies
            next.loading.subtract(batch)
            if let response {
                for body in response.events { next.bodies[body.cursor] = body }
                next.unavailable.formUnion(response.missing)
                // A cursor the server neither answered nor reported missing
                // must not read as loading forever.
                let answered = Set(response.events.map(\.cursor)).union(response.missing)
                let unanswered = batch.filter { !answered.contains($0) }
                next.failed.formUnion(unanswered)
                for cursor in unanswered { next.failedAt[cursor] = Date() }
                openWaterfall?.mark("lite_bodies_loaded", "requested=\(batch.count) missing=\(response.missing.count)")
            } else {
                // The row keeps its preview and says the read failed; opening
                // it again retries.
                next.failed.formUnion(batch)
                for cursor in batch { next.failedAt[cursor] = Date() }
                openWaterfall?.mark("lite_bodies_failed", "requested=\(batch.count)")
            }
            setLiteBodies(next)
        }
    }

    // MARK: - Asking

    /// Asks for the window as the server reads it now. Returns once an ask
    /// that started after this call has been answered; throws when that ask
    /// failed, which keeps the rows and is retried.
    func askTranscript(api: SessionWorkspaceClient, sessionId: String, extend: Int = 0) async throws {
        guard activeSessionId == sessionId else { return }
        // Coming back to the front asks for itself.
        guard !realtimePaused else { throw CancellationError() }
        try await queueAsk(api: api, sessionId: sessionId, wants: TranscriptWants(extend: extend)).value
    }

    @discardableResult
    func queueAsk(api: SessionWorkspaceClient, sessionId: String, wants: TranscriptWants) -> Task<Void, Error> {
        askLane.wants.add(wants)
        if let waiting = askLane.waiting { return waiting.task }
        let previous = askLane.running?.task
        let generation = routeLoadGeneration
        askLane.nextToken += 1
        let token = askLane.nextToken
        let task = Task { [weak self] in
            _ = await previous?.result
            guard let self else { return }
            try await self.runAsk(token: token, api: api, sessionId: sessionId, generation: generation)
        }
        askLane.waiting = (token, task)
        return task
    }

    private func runAsk(token: Int, api: SessionWorkspaceClient, sessionId: String, generation: Int) async throws {
        // However this ends, later asks must not join it.
        defer {
            if askLane.waiting?.token == token { askLane.waiting = nil }
            if askLane.running?.token == token {
                askLane.running = nil
                askLane.runningWants = TranscriptWants()
            }
        }
        // A reader waiting for older rows is not held back.
        if askLane.wants.extend == 0, let last = askLane.lastStart {
            try await Task.sleep(until: last + askMinGap, clock: .continuous)
        }
        guard isCurrentRoute(sessionId: sessionId, generation: generation), askLane.waiting?.token == token else {
            throw CancellationError()
        }
        askLane.retry?.cancel()
        askLane.retry = nil
        askLane.running = askLane.waiting
        askLane.waiting = nil
        let wants = askLane.wants
        askLane.runningWants = wants
        askLane.wants = TranscriptWants()
        do {
            try await askUntilAnswered(api: api, sessionId: sessionId, generation: generation, extend: wants.extend)
        } catch {
            // The route left while the request ran; nobody is waiting for it.
            guard isCurrentRoute(sessionId: sessionId, generation: generation) else { throw CancellationError() }
            readJourney?.fail(error)
            openWaterfall?.mark("request_failed", "error=\(error)")
            askLane.wants.add(wants)
            if wants.isWake { refreshErrorMessage = "Live update delayed. Retrying..." }
            retryAsk(after: error, api: api, sessionId: sessionId)
            throw error
        }
        askLane.failures = 0
        if refreshErrorMessage != nil { refreshErrorMessage = nil }
        if wants.refreshesSubagents { loadSubagents(api: api, sessionId: sessionId) }
        askAgainIfBehind(api: api, sessionId: sessionId)
    }

    /// A read can land behind a change already reported. A turn's last reply
    /// can be the last change for a long while, so nothing else would ask.
    private func askAgainIfBehind(api: SessionWorkspaceClient, sessionId: String) {
        guard window.transcriptRevision < askLane.reportedRevision, askLane.behind < TranscriptAskLane.behindTries else {
            askLane.behind = 0
            askLane.reportedRevision = window.transcriptRevision
            return
        }
        // An ask already waiting is the next try.
        guard askLane.waiting == nil else { return }
        let delay = TranscriptAskLane.retryDelay(afterFailures: askLane.behind, base: askRetryBase)
        askLane.behind += 1
        askLater(delay, api: api, sessionId: sessionId)
    }

    private func askUntilAnswered(
        api: SessionWorkspaceClient,
        sessionId: String,
        generation: Int,
        extend: Int
    ) async throws {
        var startRefused = false
        while true {
            let submitted = window
            let replacements = windowReplacements
            let startedAt = ContinuousClock.now
            askLane.lastStart = startedAt
            let withdrawn = askLane.previewWithdrawn
            openWaterfall?.mark("request_start", "held=\(submitted.rows.count) extend=\(extend)")
            let ask = startRefused ? submitted.askWithoutStart(extend: extend) : submitted.ask(extend: extend)
            let answer: TranscriptAnswer
            do {
                answer = try await api.sessionTranscript(id: sessionId, ask: ask, speculative: false)
            } catch LonghouseAPIError.httpRejected(status: 422, _) where ask.start != nil {
                guard isCurrentRoute(sessionId: sessionId, generation: generation) else { throw CancellationError() }
                // The server no longer reads the place this window starts at,
                // and never will: every retry would be refused too.
                openWaterfall?.mark("start_refused")
                startRefused = true
                continue
            }
            guard isCurrentRoute(sessionId: sessionId, generation: generation) else { throw CancellationError() }
            // The answer names rows of the window it was asked from. If that
            // one was replaced meanwhile, ask from the new one.
            guard windowReplacements == replacements else {
                openWaterfall?.mark("answer_discarded", "reason=window_replaced")
                continue
            }
            let next = try submitted.applying(answer, extended: extend > 0)
            openWaterfall?.mark(
                "request_finished",
                "elapsed_ms=\(Int(startedAt.duration(to: .now) / .milliseconds(1))) rows=\(next.rows.count) total=\(next.total)"
            )
            show(next, session: answer.session, afterWithdrawal: withdrawn)
            return
        }
    }

    private func retryAsk(after error: Error, api: SessionWorkspaceClient, sessionId: String) {
        // Signed out: the stream's 401 ends the session. An ask already
        // waiting is the retry.
        if case LonghouseAPIError.notAuthenticated = error { return }
        guard askLane.waiting == nil else { return }
        let delay = TranscriptAskLane.retryDelay(afterFailures: askLane.failures, base: askRetryBase)
        askLane.failures += 1
        askLater(delay, api: api, sessionId: sessionId)
    }

    private func askLater(_ delay: Duration, api: SessionWorkspaceClient, sessionId: String) {
        askLane.retry?.cancel()
        askLane.retry = Task { [weak self] in
            try? await Task.sleep(for: delay)
            guard !Task.isCancelled, let self, self.activeSessionId == sessionId, !self.realtimePaused else { return }
            self.queueAsk(api: api, sessionId: sessionId, wants: TranscriptWants())
        }
    }

    /// Makes an answered window the one on screen.
    private func show(_ next: TranscriptWindow, session: SessionDetail?, afterWithdrawal: Bool) {
        if let session { acceptAnswerDetail(session) }
        if afterWithdrawal, askLane.previewWithdrawn {
            askLane.previewWithdrawn = false
            if session?.transcriptPreview == nil { detail = detail?.replacingTranscriptPreview(nil) }
        }
        let readThrough = session.map(acceptedTranscriptReadThrough(for:)) ?? transcriptReadThrough
        // An ask that found nothing new must not render the transcript again
        // or rewrite its disk copy.
        let changed = !transcriptRowsReconciled
            || !next.showsSameRows(as: window)
            || readThrough != transcriptReadThrough
            || publishedPreview != detail?.transcriptPreview
        let moved = next.start != window.start || next.hasOlder != window.hasOlder
        withAnimation(nil) {
            window = next
            reconcileSubmittedInputs(with: next.events)
            transcriptRowsReconciled = true
            hasAnswer = true
            if changed { publishItems() }
            // Rows and their unread boundary become visible as one publish.
            markTranscriptNeedsReadThrough(readThrough)
            if isTranscriptFrameReady || next.total == 0 { readJourney?.finish(.ok) }
            if !hasLoadedTranscript {
                setHasLoadedTranscript(true)
                // Rows replace a blocking cold-load error. Send errors from
                // populated screens stay.
                if errorMessage != nil { errorMessage = nil }
            }
        }
        openWaterfall?.mark(changed ? "timeline_built" : "timeline_unchanged", "rows=\(next.rows.count) items=\(items.count)")
        if changed || moved { saveCurrentCache() }
    }

    private func acceptAnswerDetail(_ session: SessionDetail) {
        guard shouldAcceptDetail(session) else {
            openWaterfall?.mark(
                "detail_discarded",
                "reason=older_commit incoming=\(session.stateFacts.commitSeq ?? -1) existing=\(detail?.stateFacts.commitSeq ?? -1)"
            )
            return
        }
        detailWasLoadedFromAnswer = true
        detail = detail.map(session.preservingOptionalEnrichment(from:)) ?? session
        openWaterfall?.mark("answer_detail_loaded", "title_chars=\(session.displayTitle.count)")
    }

    // MARK: - Older rows

    func loadOlder(sessionId: String, appState: AppState) async {
        guard let api = apiFactory(appState.serverURL) else { return }
        await loadOlder(api: api, sessionId: sessionId)
    }

    /// Opens the window farther back. Returns how many rows that added, or nil
    /// when nothing was asked or the ask failed (its retry carries the rest).
    @discardableResult
    private func loadOlder(api: SessionWorkspaceClient, sessionId: String) async -> Int? {
        guard activeSessionId == sessionId, window.hasOlder else { return nil }
        guard !isLoadingOlder else {
            openWaterfall?.mark("older_skipped", "reason=in_flight loaded=\(window.rows.count)")
            return nil
        }
        let before = window.rows.count
        do {
            try await askTranscript(api: api, sessionId: sessionId, extend: window.extendRows)
        } catch {
            openWaterfall?.mark("older_failed", "error=\(error)")
            return nil
        }
        let added = window.rows.count - before
        openWaterfall?.mark("older_applied", "added=\(added) loaded=\(before)->\(window.rows.count) total=\(window.total)")
        return added
    }

    /// WebKit measured the rendered transcript with too little scroll range for
    /// the near-top callback: a window of tool calls may group down to a few
    /// rows. Open it farther back once; the next render measures again, so this
    /// repeats until the gesture can reach near-top, history runs out, or an
    /// ask adds nothing.
    func fillHistoryForShortViewport(sessionId: String, appState: AppState) async {
        guard let api = apiFactory(appState.serverURL) else { return }
        await fillHistoryForShortViewport(api: api, sessionId: sessionId)
    }

    func fillHistoryForShortViewport(api: SessionWorkspaceClient, sessionId: String) async {
        guard activeSessionId == sessionId else { return }
        guard isTranscriptFrameReady else {
            historyFillPendingFirstFrame = true
            openWaterfall?.mark("history_fill_deferred", "reason=first_frame_pending")
            return
        }
        historyFillPendingFirstFrame = false
        let before = window.rows.count
        guard historyFillStalledAtRowCount != before else { return }
        if await loadOlder(api: api, sessionId: sessionId) == 0 {
            historyFillStalledAtRowCount = before
        }
    }

    // MARK: - Presenting

    /// The rows the document presents: the window, then the live preview until
    /// a saved row says the same.
    func publishItems() {
        let preview = detail?.transcriptPreview
        let events = window.events
        let visible = TranscriptPreviewProjection.visibleEvents(durableEvents: events, preview: preview)
        var next = window.items
        // A finished live call is two events: the call and its result.
        for live in visible.dropFirst(events.count) {
            next.append(SessionProjectionItem(
                kind: "event",
                sessionId: activeSessionId ?? detail?.id ?? "",
                timestamp: live.timestamp,
                event: live,
                continuedFromSessionId: nil,
                continuationKind: nil,
                originLabel: nil,
                parentOriginLabel: nil,
                parentContinuationKind: nil,
                branchedFromEventId: nil
            ))
        }
        items = next
        publishedPreview = preview
    }

    /// The non-destructive form of a blocking load failure. Same cause, and
    /// the same thing for the user to do, without the instruction to reload a
    /// screen that is already showing saved content.
    private static func bannerMessage(for blocking: String) -> String {
        switch blocking {
        case "Couldn't load session. Pull to refresh.":
            return "Live update temporarily unavailable. Showing saved messages."
        case "Session expired.":
            return "Session expired. Pull to refresh."
        default:
            return blocking
        }
    }

    private func shouldAcceptDetail(_ incoming: SessionDetail) -> Bool {
        guard let incomingCommit = incoming.stateFacts.commitSeq else {
            return detail?.stateFacts.commitSeq == nil
        }
        guard let existingCommit = detail?.stateFacts.commitSeq else {
            return true
        }
        return incomingCommit >= existingCommit
    }

    func shouldAcceptPrimaryDetail(_ incoming: SessionDetail) -> Bool {
        // The transcript answer's session carries transcript-owned enrichment
        // and wins equal or unknown freshness. A compact detail may replace it only with a
        // provably newer catalog commit.
        guard detailWasLoadedFromAnswer else {
            return shouldAcceptDetail(incoming)
        }
        guard let incomingCommit = incoming.stateFacts.commitSeq else {
            return false
        }
        guard let existingCommit = detail?.stateFacts.commitSeq else {
            return true
        }
        return incomingCommit > existingCommit
    }


    // MARK: - Disk copy

    /// Paints a saved window. It is confirmed by the ask that follows, which
    /// names its rows, so an unchanged session costs one small answer.
    func applySnapshot(_ restored: TranscriptSnapshotStore.Restored) {
        let snapshot = restored.snapshot
        // A failure that landed before the saved rows painted was reported as a
        // blocking error. Once they are on screen the same failure has to read
        // as the banner: the blocking copy tells the user to reload a screen
        // that already has content.
        let blockingLoadError = errorMessage.map(Self.bannerMessage(for:))
        withAnimation(nil) {
            if !detailWasLoadedFromPrimary, !detailWasLoadedFromAnswer {
                detail = snapshot.detail
            }
            window = snapshot.window
            windowReplacements += 1
            transcriptRowsReconciled = false
            items = snapshot.window.items
            publishedPreview = nil
            // Saved rows never move the unread boundary: only rows the server
            // just answered with prove what the reader has seen.
            markTranscriptNeedsReadThrough(nil)
            if appliedCursor.epoch == nil, let epoch = snapshot.streamEpoch {
                appliedCursor = .init(epoch: epoch, sequence: snapshot.lastPubsubSeq)
            }
            setHasLoadedTranscript(true)
            isInitialLoading = false
            errorMessage = nil
            refreshErrorMessage = refreshErrorMessage ?? blockingLoadError
        }
        openWaterfall?.mark("cache_applied", "tier=\(restored.tier.rawValue) rows=\(snapshot.window.rows.count)")
    }

    /// Background reconcile that never erases on-screen content. A failure
    /// surfaces as a thin banner (`refreshErrorMessage`); success clears it.
    func refreshInBackground(api: SessionWorkspaceClient, sessionId: String, generation: Int) async {
        do {
            try await askTranscript(api: api, sessionId: sessionId)
        } catch is CancellationError {
            return
        } catch LonghouseAPIError.notAuthenticated {
            guard isCurrentRoute(sessionId: sessionId, generation: generation) else { return }
            refreshErrorMessage = "Session expired. Pull to refresh."
        } catch {
            guard isCurrentRoute(sessionId: sessionId, generation: generation) else { return }
            refreshErrorMessage = "Live update temporarily unavailable. Showing saved messages."
        }
    }

    private func saveCurrentCache() {
        guard let activeServerURL, let activeSessionId, let detail else { return }
        snapshotStore?.save(
            serverURL: activeServerURL,
            sessionId: activeSessionId,
            snapshot: TranscriptSnapshot(
                detail: detail.withoutTranscriptPreview,
                window: window,
                lastPubsubSeq: appliedCursor.sequence,
                streamEpoch: appliedCursor.epoch
            )
        )
    }
}

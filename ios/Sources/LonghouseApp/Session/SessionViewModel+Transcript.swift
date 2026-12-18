import Foundation
import SwiftUI

extension SessionViewModel {
    /// The server's per-request cap on `/event-bodies` cursors.
    nonisolated static let liteBodyBatchLimit = 20

    /// An expanded row asked for the full bodies of its cut events. Only
    /// cursors of events this screen holds and that a lite page actually cut
    /// are fetched; the rest of the message is ignored.
    func loadToolBodies(cursors requested: [String], sessionId: String, appState: AppState) async {
        guard activeSessionId == sessionId, let api = apiFactory(appState.serverURL) else { return }
        let held = Set(
            lastWorkspaceEvents.compactMap(\.liteBodyCursor)
                + lastWorkspaceProjectionItems.compactMap { $0.event?.liteBodyCursor }
        )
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

    func loadOlder(sessionId: String, appState: AppState) async {
        guard let api = apiFactory(appState.serverURL) else { return }
        await loadOlder(api: api, sessionId: sessionId)
    }

    /// WebKit measured the rendered transcript with too little scroll range for
    /// the near-top callback: a 50-event window may group down to a few rows.
    /// Pull one older page; the next render measures again, so this repeats
    /// until the gesture can reach near-top, history runs out, or a page adds
    /// nothing.
    func fillHistoryForShortViewport(sessionId: String, appState: AppState) async {
        guard let api = apiFactory(appState.serverURL) else { return }
        await fillHistoryForShortViewport(api: api, sessionId: sessionId)
    }

    func fillHistoryForShortViewport(
        api: SessionWorkspaceClient,
        sessionId: String,
        allowObsoleteRetry: Bool = true
    ) async {
        guard activeSessionId == sessionId else { return }
        guard isTranscriptFrameReady else {
            historyFillPendingFirstFrame = true
            openWaterfall?.mark("history_fill_deferred", "reason=first_frame_pending")
            return
        }
        historyFillPendingFirstFrame = false
        // WebKit reconciles twice per render; the second ask must not read
        // the first page's in-flight state as "added nothing" and stall.
        // A receipt or cached frame can paint before the first page gives
        // us a cursor. Only a page we actually read can stall the next fill.
        guard !isLoadingOlder, hasOlderHistory else { return }
        guard historyFillStalledAtLoadedCount != loadedProjectionItemCount else { return }
        let before = loadedProjectionItemCount
        let generation = routeLoadGeneration
        openWaterfall?.mark("history_fill", "loaded=\(before) total=\(totalProjectionItemCount)")
        let added = await loadOlder(api: api, sessionId: sessionId)
        if let added, added == 0, loadedProjectionItemCount == before {
            historyFillStalledAtLoadedCount = before
        } else if added == nil, allowObsoleteRetry {
            // A detached older-page build can become obsolete without
            // changing the document height, so WebKit may never issue a
            // second geometry callback. Give the current route one retry
            // after the invalidating mutation has settled; the retry is
            // deliberately one-shot so a network failure cannot spin.
            Task { [weak self] in
                await Task.yield()
                guard let self,
                      self.activeSessionId == sessionId,
                      self.routeLoadGeneration == generation,
                      !self.realtimePaused
                else { return }
                await self.fillHistoryForShortViewport(
                    api: api,
                    sessionId: sessionId,
                    allowObsoleteRetry: false
                )
            }
        }
    }

    /// Returns how many projection items the older page added. `nil` means
    /// the request or detached build became obsolete; only a real zero means
    /// the server returned no new history and may stall short-viewport fills.
    @discardableResult
    private func loadOlder(api: SessionWorkspaceClient, sessionId: String, overlapDepth: Int = 0) async -> Int? {
        guard activeSessionId == sessionId else { return nil }
        guard hasOlderHistory else { return 0 }
        guard !isLoadingOlder else {
            openWaterfall?.mark("older_skipped", "reason=in_flight loaded=\(loadedProjectionItemCount)")
            return nil
        }
        let generation = routeLoadGeneration
        let requestOffset = loadedProjectionItemCount
        let requestCursor = tailNextCursor
        let requestSnapshotEventId = tailSnapshotEventId
        // The prefetch join suspends. Claim the lane before awaiting it so two
        // WebKit geometry callbacks cannot both consume the same prefetched
        // page and then issue duplicate older requests.
        isLoadingOlder = true
        defer { isLoadingOlder = false }
        if let prefetchTask,
           prefetchInFlightCursor == requestCursor,
           prefetchInFlightSnapshotEventId == requestSnapshotEventId {
            openWaterfall?.mark("older_joined", "loaded=\(loadedProjectionItemCount)")
            await prefetchTask.value
            guard isCurrentRoute(sessionId: sessionId, generation: generation),
                  tailNextCursor == requestCursor,
                  tailSnapshotEventId == requestSnapshotEventId
            else { return nil }
        }

        guard isCurrentRoute(sessionId: sessionId, generation: generation),
              tailNextCursor == requestCursor,
              tailSnapshotEventId == requestSnapshotEventId
        else { return nil }
        if let prefetchedOlderTail,
           prefetchedOlderCursor == tailNextCursor,
           prefetchedOlderSnapshotEventId == tailSnapshotEventId {
            let before = loadedProjectionItemCount
            let added = await applyOlderTail(prefetchedOlderTail, sessionId: sessionId)
            if added != nil {
                self.prefetchedOlderTail = nil
                self.prefetchedOlderCursor = nil
                self.prefetchedOlderSnapshotEventId = nil
                isLoadingOlder = false
                scheduleOlderPrefetch(api: api, sessionId: sessionId)
            }
            openWaterfall?.mark(
                "older_applied",
                "source=prefetch page_items=\(prefetchedOlderTail.projection.items.count) added=\(added.map { String($0) } ?? "discarded") loaded=\(before)->\(loadedProjectionItemCount) total=\(totalProjectionItemCount)"
            )
            if added == 0, tailNextCursor != requestCursor, overlapDepth < Self.maxOverlapPages {
                return await loadOlder(api: api, sessionId: sessionId, overlapDepth: overlapDepth + 1)
            }
            return added
        }

        do {
            let before = requestOffset
            let tail = try await fetchOlderTail(
                api: api,
                sessionId: sessionId,
                offset: requestOffset,
                snapshotEventId: requestSnapshotEventId,
                cursor: requestCursor
            )
            guard isCurrentRoute(sessionId: sessionId, generation: generation),
                  tailNextCursor == requestCursor,
                  tailSnapshotEventId == requestSnapshotEventId
            else { return nil }
            let added = await applyOlderTail(tail, sessionId: sessionId)
            openWaterfall?.mark(
                "older_applied",
                "page_items=\(tail.projection.items.count) added=\(added.map { String($0) } ?? "discarded") loaded=\(before)->\(loadedProjectionItemCount) total=\(totalProjectionItemCount) cursor=\(tail.projection.nextCursor != nil)"
            )
            if added != nil {
                isLoadingOlder = false
                scheduleOlderPrefetch(api: api, sessionId: sessionId)
            }
            if added == 0, tailNextCursor != requestCursor, overlapDepth < Self.maxOverlapPages {
                return await loadOlder(api: api, sessionId: sessionId, overlapDepth: overlapDepth + 1)
            }
            return added
        } catch where Self.isStaleCursor(error) {
            // A rebuild moved the row this cursor names (409 stale_generation):
            // page on from where that row stands now.
            guard overlapDepth < Self.maxOverlapPages,
                  let renewed = await renewedCursor(for: requestCursor, api: api, sessionId: sessionId),
                  isCurrentRoute(sessionId: sessionId, generation: generation),
                  tailNextCursor == requestCursor
            else {
                openWaterfall?.mark("older_failed", "error=\(error)")
                return nil
            }
            openWaterfall?.mark("older_cursor_renewed")
            tailNextCursor = renewed
            prefetchedOlderTail = nil
            prefetchedOlderCursor = nil
            prefetchedOlderSnapshotEventId = nil
            isLoadingOlder = false
            return await loadOlder(api: api, sessionId: sessionId, overlapDepth: overlapDepth + 1)
        } catch {
            // Older history is opportunistic; keep the visible tail stable.
            openWaterfall?.mark("older_failed", "error=\(error)")
        }
        return nil
    }

    func refreshTail(api: SessionWorkspaceClient, sessionId: String, allowFailure: Bool = false) async throws {
        guard activeSessionId == sessionId else { return }

        if let tailRefreshTask {
            openWaterfall?.mark("request_joined")
            do {
                try await tailRefreshTask.value
            } catch {
                if !allowFailure { throw error }
            }
            return
        }

        nextTailRefreshToken += 1
        let token = nextTailRefreshToken
        let generation = routeLoadGeneration
        activeTailRefreshToken = token
        let task = Task { [weak self] in
            guard let self else { return }
            // The refresh owns its own handle. Clearing it from this caller's
            // `defer` instead let a *finished* task stay in `tailRefreshTask`
            // whenever a joiner resumed from `await value` first — and a
            // non-nil handle is what tells the realtime wake loop a refresh is
            // still in flight. It then re-armed on every pass, joining a
            // completed task without ever suspending, and spun the main actor.
            defer {
                if self.activeTailRefreshToken == token {
                    self.tailRefreshTask = nil
                    self.activeTailRefreshToken = nil
                }
            }
            // A join too big for one round shows what it read and reads on.
            var rounds = 1
            while try await self.performRefreshTail(
                api: api,
                sessionId: sessionId,
                generation: generation
            ), rounds < Self.maxJoinRounds {
                rounds += 1
            }
        }
        tailRefreshTask = task

        do {
            try await task.value
        } catch {
            if !allowFailure { throw error }
        }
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
        // The tail carries transcript-owned enrichment and wins equal or
        // unknown freshness. A compact detail may replace it only with a
        // provably newer catalog commit.
        guard detailWasLoadedFromTail else {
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

    /// Returns true when the read joined only part of the rows between the
    /// held ones and the latest window, so another round should read on.
    private func performRefreshTail(
        api: SessionWorkspaceClient,
        sessionId: String,
        generation: Int,
        pushed: TailRead? = nil
    ) async throws -> Bool {
        guard isCurrentRoute(sessionId: sessionId, generation: generation) else {
            throw CancellationError()
        }

        do {
            let requestStartedAt = Date()
            let read: TailRead
            if let pushed {
                read = pushed
            } else {
                openWaterfall?.mark("request_start", "limit=\(transcriptRowsReconciled ? initialTailLimit : olderPageLimit)")
                read = try await readTail(api: api, sessionId: sessionId)
            }
            let tail = read.tail
            let requestMs = Int(Date().timeIntervalSince(requestStartedAt) * 1000)
            guard isCurrentRoute(sessionId: sessionId, generation: generation) else {
                throw CancellationError()
            }
            // A rebuild into another render generation keeps every row's id
            // (engine/tests/row_identity_contract.rs); only another head
            // session is another transcript.
            let sameHead = heldTailHeadSessionId == tail.projection.headSessionId
            if !read.isDelta {
                heldTailHeadSessionId = tail.projection.headSessionId
                // An unfinished join reads the latest window again next round,
                // not a delta after rows it has not reached.
                lastFullTailReadAt = read.joinIncomplete ? nil : Date()
            }
            openWaterfall?.mark(
                pushed == nil ? "request_finished" : "stream_rows_applied",
                "elapsed_ms=\(requestMs) events=\(tail.events.count) total=\(tail.projection.total) delta=\(read.isDelta)"
            )
            if let observed = tail.workspaceRevision?.latestEventId.flatMap(Int.init) {
                tailObservedEventId = max(tailObservedEventId ?? observed, observed)
            }
            // Native metadata is the primary lane. Publish it as soon as the
            // compact tail arrives; assembly must never delay the
            // title, runtime dock, or composer.
            if shouldAcceptDetail(tail.session) {
                detailWasLoadedFromTail = true
                if let existing = detail {
                    detail = tail.session.preservingOptionalEnrichment(from: existing)
                } else {
                    detail = tail.session
                }
                openWaterfall?.mark(
                    "tail_detail_loaded",
                    "title_chars=\(tail.session.displayTitle.count)"
                )
            } else {
                openWaterfall?.mark(
                    "detail_discarded",
                    "reason=older_commit incoming=\(tail.session.stateFacts.commitSeq ?? -1) existing=\(detail?.stateFacts.commitSeq ?? -1)"
                )
            }
            let buildStartedAt = Date()
            // Keep the tail result local while its renderable rows are built
            // off-main. A preview or another timeline mutation may win during
            // that suspension; the durable response still gets committed once,
            // and the existing latest-only preview lane repairs native rows.
            let previousTranscriptReadThrough = transcriptReadThrough
            let previousWorkspaceRevisionFingerprint = lastWorkspaceRevisionFingerprint
            let incomingWorkspaceRevisionFingerprint = tail.workspaceRevision?.fingerprint
            let clearingBlockingLoadError = !hasLoadedTranscript
            let acceptedTranscriptPreview = detail?.transcriptPreview
            let acceptedTranscriptReadThrough = self.acceptedTranscriptReadThrough(for: tail.session)
            var mergedEvents: [SessionEvent]
            var mergedProjectionItems: [SessionProjectionItem]
            if read.replacesHeld {
                mergedEvents = read.freshItems.compactMap(\.event)
                mergedProjectionItems = read.freshItems
            } else {
                mergedEvents = mergeRefreshedTail(
                    read.freshItems.compactMap(\.event),
                    fullTailRead: !read.isDelta
                )
                mergedProjectionItems = mergeRefreshedProjectionItems(
                    freshTailItems: read.freshItems,
                    mergedEvents: mergedEvents,
                    fullTailRead: !read.isDelta
                )
            }
            // Read after the tail, so these copies are the newest.
            let rereadChangedRows = Self.putNewerCopies(
                read.reread,
                into: &mergedProjectionItems,
                events: &mergedEvents
            )
            mergedProjectionItems = InputRowItems.settle(mergedProjectionItems)
            // The server counts transcript rows, never the input rows among them.
            let mergedRowCount = InputRowItems.transcriptRowCount(mergedProjectionItems)
            let refreshedLoadedCount: Int
            if tail.projection.total == 0 {
                // A cursor can still page through a transcript without a
                // usable total. Track progress by the rows we actually hold.
                refreshedLoadedCount = mergedRowCount
            } else if read.isDelta {
                // A delta replaces only rows after its anchor; every older
                // page already loaded stays loaded.
                refreshedLoadedCount = min(
                    tail.projection.total,
                    max(0, loadedProjectionItemCount + mergedRowCount
                        - InputRowItems.transcriptRowCount(lastWorkspaceProjectionItems))
                )
            } else {
                refreshedLoadedCount = min(
                    tail.projection.total,
                    max(0, max(tail.projection.total - tail.projection.pageOffset, mergedRowCount))
                )
            }
            // A delta leaves the older window alone: its cursor, snapshot
            // marker and any prefetched older page all still apply.
            // So does a full read whose rows join the held history: resetting
            // the cursor to just before the tail made every later older page
            // step back over everything already loaded.
            // By transcript row: an input row above the first one can be
            // settled away by a read, and is not the history's edge.
            let firstRowId = { (items: [SessionProjectionItem]) in items.first(where: { !$0.isInputRow })?.id }
            let keepsHeldHistory = read.isDelta
                || (sameHead && !read.replacesHeld
                    && firstRowId(mergedProjectionItems) == firstRowId(lastWorkspaceProjectionItems)
                    && firstRowId(mergedProjectionItems) != firstRowId(tail.projection.items))
            let refreshedNextCursor = read.replacesHeld
                ? read.olderCursor
                : (keepsHeldHistory ? tailNextCursor : tail.projection.nextCursor)
            let refreshedHasMore = read.replacesHeld
                ? read.olderHasMore
                : (keepsHeldHistory ? tailHasMore : tail.projection.hasMore)
            let refreshedSnapshotEventId = keepsHeldHistory ? tailSnapshotEventId : tail.snapshotEventId
            let keepPrefetchedOlderTail = prefetchedOlderCursor == refreshedNextCursor
                && prefetchedOlderSnapshotEventId == refreshedSnapshotEventId
            let shouldPublishTranscript =
                !transcriptRowsReconciled
                || rereadChangedRows
                || read.replacesHeld
                || incomingWorkspaceRevisionFingerprint == nil
                || previousWorkspaceRevisionFingerprint != incomingWorkspaceRevisionFingerprint
                || previousTranscriptReadThrough != acceptedTranscriptReadThrough
                || transcriptRowsPublishedPreview != acceptedTranscriptPreview
            let buildInput: [SessionProjectionItem]?
            if shouldPublishTranscript {
                buildInput = projectionItemsWithTranscriptPreview(
                    mergedProjectionItems,
                    durableEvents: mergedEvents,
                    preview: acceptedTranscriptPreview
                )
            } else {
                buildInput = nil
            }
            let buildRevision = timelineBuildRevision
            let sourceRevision = transcriptInputRevision
            let builtItems: [SessionProjectionItem]? = buildInput
            guard isCurrentRoute(sessionId: sessionId, generation: generation) else {
                throw CancellationError()
            }
            let timelineInputsChanged = builtItems != nil && timelineBuildRevision != buildRevision
            let durableInputsChanged = builtItems != nil && transcriptInputRevision != sourceRevision
            let previewChanged = detail?.transcriptPreview != acceptedTranscriptPreview
            let shouldApplyBuiltItems =
                builtItems != nil
                && !timelineInputsChanged
                && !durableInputsChanged
                && !previewChanged

            // The primary detail request may have published a newer commit
            // while the detached build was running. Never replace it with this
            // older tail; repair the native preview through the bounded queue.
            let buildMs = Int(Date().timeIntervalSince(buildStartedAt) * 1000)
            let needsPreviewRepair = shouldPublishTranscript && !shouldApplyBuiltItems

            // Batch native/transcript state so SwiftUI sees one settled
            // snapshot, while metadata already remains useful during the
            // detached build above.
            withAnimation(nil) {
                lastWorkspaceEvents = mergedEvents
                lastWorkspaceProjectionItems = mergedProjectionItems
                if let sig = tail.projection.inputsSig { heldInputsSig = sig }
                if shouldPublishTranscript {
                    advanceTranscriptInputRevision()
                }
                loadedProjectionItemCount = refreshedLoadedCount
                totalProjectionItemCount = tail.projection.total
                tailSnapshotEventId = refreshedSnapshotEventId
                tailNextCursor = refreshedNextCursor
                tailHasMore = refreshedHasMore
                if read.joinIncomplete || pushed != nil {
                    // The rows shown stop short of this revision: the next
                    // round, or any wake, has to publish what it joins.
                    lastWorkspaceRevisionFingerprint = nil
                } else if let incomingWorkspaceRevisionFingerprint {
                    lastWorkspaceRevisionFingerprint = incomingWorkspaceRevisionFingerprint
                }
                if !keepPrefetchedOlderTail {
                    prefetchedOlderTail = nil
                    prefetchedOlderCursor = nil
                    prefetchedOlderSnapshotEventId = nil
                }
                reconcileSubmittedInputs(with: mergedEvents)
                if shouldApplyBuiltItems, let builtItems {
                    self.items = builtItems
                    transcriptRowsPublishedPreview = acceptedTranscriptPreview
                    // Rows and their unread boundary become visible as one
                    // publish. A stale detached build must not expose its
                    // newer watermark against the previous rows.
                    markTranscriptNeedsReadThrough(acceptedTranscriptReadThrough)
                } else if !shouldPublishTranscript {
                    markTranscriptNeedsReadThrough(acceptedTranscriptReadThrough)
                } else {
                    pendingTranscriptReadThrough = retainedTranscriptReadThrough(
                        acceptedTranscriptReadThrough
                    )
                }
                transcriptRowsReconciled = true
                receivedTail = true
                if isTranscriptFrameReady || tail.projection.total == 0 { readJourney?.finish(.ok) }
                self.setHasLoadedTranscript(true)
                if clearingBlockingLoadError, errorMessage != nil {
                    // A successful tail replaces a blocking cold-load error.
                    // Do not clear send errors from populated data.
                    self.errorMessage = nil
                }
            }
            openWaterfall?.mark(
                shouldApplyBuiltItems
                    ? (shouldPublishTranscript ? "timeline_built" : "timeline_unchanged")
                    : "timeline_waiting_for_preview",
                "events=\(mergedEvents.count) items=\(items.count) elapsed_ms=\(shouldPublishTranscript ? buildMs : 0)"
            )
            // A same-fingerprint wake has no new durable rows to persist.
            // Avoid re-encoding and rewriting the full snapshot on every
            // stream/poll heartbeat; watermark changes still publish and
            // take this path because they make the payload new.
            if shouldPublishTranscript {
                saveCurrentCache()
            }
            if needsPreviewRepair {
                queueCurrentPreviewBuild(sessionId: sessionId)
            }
            scheduleOlderPrefetch(api: api, sessionId: sessionId)
            return read.joinIncomplete
        } catch {
            if isCurrentRoute(sessionId: sessionId, generation: generation) {
                readJourney?.fail(error)
                openWaterfall?.mark("request_failed", "error=\(error)")
            }
            throw error
        }
    }

    private struct TailRead {
        let tail: SessionMobileTailResponse
        /// The latest window, or for a delta the held rows from its anchor on
        /// with the new rows spliced in, shaped for the tail merge below.
        let freshItems: [SessionProjectionItem]
        let isDelta: Bool
        /// The latest window could not be placed among the held rows by id
        /// (another head session, and no held row within a round's reads):
        /// `freshItems` replaces them; older paging goes on from `olderCursor`.
        var replacesHeld = false
        var olderCursor: String? = nil
        var olderHasMore: Bool? = nil
        /// The join ran out of reads before the latest window: the rows it
        /// read are shown and the next round reads on from them.
        var joinIncomplete = false
        /// Newer copies of tool calls held above `freshItems` that were still
        /// running, read after the tail.
        var reread: [SessionProjectionItem] = []
    }

    /// Rows a delta re-reads behind the newest one: tool calls near the tail
    /// still change state (running -> completed) after newer rows land.
    nonisolated static let deltaAnchorDepth = 20
    /// How far back a running call may pull that anchor. Calls further up are
    /// read on their own (`rereadingRunningCallsAbove`).
    nonisolated static let deltaRunningWindow = 50
    /// A full tail read at least this often, as a correction for anything a
    /// run of deltas could miss.
    nonisolated static let fullTailReadInterval: TimeInterval = 60
    /// Reads one round spends joining held rows to the latest window.
    nonisolated static let maxJoinReads = 5
    /// Rounds one refresh runs; a wake or poll continues past them.
    nonisolated static let maxJoinRounds = 20
    /// Reads one round spends on tool calls held above the read rows that
    /// were still running.
    nonisolated static let maxRunningRereads = 3
    /// Rows each of those reads asks for: the call, and calls started beside it.
    nonisolated static let runningRereadRows = 20

    /// The held rows could not be joined to the latest window this round;
    /// they stay as they are and the next refresh tries again.
    struct TranscriptJoinInterrupted: Error {}

    private func readTail(api: SessionWorkspaceClient, sessionId: String) async throws -> TailRead {
        if let delta = await readTailDelta(api: api, sessionId: sessionId) {
            let named = Set(delta.tail.projection.items.compactMap(\.event?.toolCallId))
            return await rereadingRunningCallsAbove(delta, namedBy: named, api: api, sessionId: sessionId)
        }
        let tail = try await api.sessionOpeningTail(id: sessionId, speculative: false)
        let joined = try await joinHeldHistory(api: api, sessionId: sessionId, tail: tail)
        return await rereadingRunningCallsAbove(joined, namedBy: nil, api: api, sessionId: sessionId)
    }

    /// More rows can arrive between reads than one window holds (the phone
    /// slept while an agent worked). The rows the reader loaded stay: the
    /// latest window is joined to them by reading forward from the held rows
    /// until its first row, so nothing between is skipped. A gap bigger than
    /// one round joins what it read and asks for another round. A rebuild into
    /// another render generation joins the same way: rows keep their ids and
    /// the server reads on from a held cursor whose row kept its place. Where
    /// none did (another head session, or a rebuild that moved the rows), the
    /// join reads back from the latest window until it meets a held row. A
    /// failed read throws, and the held rows stay as they are.
    ///
    /// Why: a session lost its place through paging. A call left `running`
    /// long ago forced a full tail read per refresh, each full read reset the
    /// older cursor, and more than 50 new events dropped the loaded history.
    /// A full read must never drop held rows.
    private func joinHeldHistory(
        api: SessionWorkspaceClient,
        sessionId: String,
        tail: SessionMobileTailResponse
    ) async throws -> TailRead {
        let latest = TailRead(tail: tail, freshItems: tail.projection.items, isDelta: false)
        let held = lastWorkspaceProjectionItems
        guard hasLoadedTranscript, transcriptRowsReconciled,
              loadedProjectionItemCount > min(initialTailLimit, totalProjectionItemCount),
              let firstLatestId = tail.projection.items.first(where: { !$0.isInputRow })?.id
        else { return latest }
        if tail.projection.headSessionId != heldTailHeadSessionId {
            return try await joinBack(api: api, sessionId: sessionId, tail: tail, held: held)
        }
        // Transcript rows only: an input waiting at the tail keeps its id
        // from read to read, so it says nothing about the rows between.
        let heldIds = Set(held.filter { !$0.isInputRow }.map(\.id))
        if tail.projection.items.contains(where: { heldIds.contains($0.id) }) { return latest }
        // From the delta anchor: the last rows held are read again too.
        guard let start = Self.deltaAnchorIndex(in: held), var cursor = held[start].event?.cursor else {
            return latest
        }
        let generation = routeLoadGeneration
        var rows = [held[start]]
        for read in 0..<Self.maxJoinReads {
            let next: SessionMobileTailResponse?
            do {
                next = try await api.sessionMobileTailDelta(id: sessionId, afterCursor: cursor, limit: olderPageLimit)
            } catch where read == 0 && Self.isStaleCursor(error) {
                // The held cursor's row did not keep its place in a rebuild:
                // place the latest window by id instead.
                return try await joinBack(api: api, sessionId: sessionId, tail: tail, held: held)
            }
            guard let page = next else { throw TranscriptJoinInterrupted() }
            guard isCurrentRoute(sessionId: sessionId, generation: generation) else {
                throw CancellationError()
            }
            guard page.projection.headSessionId == tail.projection.headSessionId
            else { throw TranscriptJoinInterrupted() }
            if let met = page.projection.items.firstIndex(where: { $0.id == firstLatestId }) {
                rows += page.projection.items[..<met]
                openWaterfall?.mark("join_met", "rows=\(rows.count - 1)")
                return TailRead(tail: tail, freshItems: rows + tail.projection.items, isDelta: false)
            }
            rows += page.projection.items
            guard page.projection.hasMore == true, let next = page.projection.nextCursor else {
                // Read to the end without meeting the window's first row:
                // these rows are the newer read of the same span.
                return TailRead(tail: tail, freshItems: rows, isDelta: false)
            }
            cursor = next
        }
        openWaterfall?.mark("join_continues", "rows=\(rows.count - 1)")
        return TailRead(tail: tail, freshItems: rows, isDelta: false, joinIncomplete: true)
    }

    /// The current cursor of the held row a refused cursor names (a rebuild
    /// moved it): read back from the latest rows until that row, by id, which
    /// is permanent. Nil when it is not within a round's reads, or a read fails.
    private func renewedCursor(
        for cursor: String?,
        api: SessionWorkspaceClient,
        sessionId: String
    ) async -> String? {
        guard let cursor,
              let rowId = lastWorkspaceProjectionItems.first(where: { $0.event?.cursor == cursor })?.id
        else { return nil }
        var before: String? = nil
        for _ in 0..<Self.maxJoinReads {
            guard let page = try? await fetchOlderTail(
                api: api,
                sessionId: sessionId,
                offset: 0,
                snapshotEventId: nil,
                cursor: before
            ) else { return nil }
            if let renewed = page.projection.items.first(where: { $0.id == rowId })?.event?.cursor {
                return renewed
            }
            guard page.projection.hasMore == true, let next = page.projection.nextCursor else { return nil }
            before = next
        }
        return nil
    }

    /// The host's answer to a cursor whose row did not keep its place in a
    /// rebuild (409 `stale_generation`).
    nonisolated static func isStaleCursor(_ error: Error) -> Bool {
        switch error as? LonghouseAPIError {
        case .conflict: return true
        case .structured(let status, _, _), .httpRejected(let status, _): return status == 409
        default: return false
        }
    }

    /// The latest window shares no usable cursor with the held rows (another
    /// head session, or a rebuild that moved the rows so the host refuses
    /// every held cursor). Read back from it until the oldest held row, so
    /// every held row comes back with a cursor that reads. A round that runs
    /// out first keeps the held rows above the oldest one it met, with newer
    /// copies from there; one that meets none shows what it read. A failed
    /// read throws, and the held rows stay as they are.
    private func joinBack(
        api: SessionWorkspaceClient,
        sessionId: String,
        tail: SessionMobileTailResponse,
        held: [SessionProjectionItem]
    ) async throws -> TailRead {
        let generation = routeLoadGeneration
        let heldIds = Set(held.filter { !$0.isInputRow }.map(\.id))
        let oldestId = held.first { $0.event?.cursor?.isEmpty == false }?.id
        var rows = tail.projection.items
        var top = tail.projection
        var reached: Bool { oldestId.map { id in rows.contains { $0.id == id } } ?? false }
        for _ in 0..<Self.maxJoinReads {
            guard !reached, top.hasMore == true, let cursor = top.nextCursor else { break }
            let page = try await fetchOlderTail(
                api: api,
                sessionId: sessionId,
                offset: rows.count,
                snapshotEventId: tail.snapshotEventId,
                cursor: cursor
            )
            guard isCurrentRoute(sessionId: sessionId, generation: generation) else {
                throw CancellationError()
            }
            guard page.projection.headSessionId == tail.projection.headSessionId,
                  !page.projection.items.isEmpty
            else { break }
            rows = page.projection.items + rows
            top = page.projection
        }
        if !reached,
           tail.projection.headSessionId == heldTailHeadSessionId,
           let met = rows.firstIndex(where: { heldIds.contains($0.id) }) {
            openWaterfall?.mark("join_back_met", "rows=\(rows.count - met)")
            return TailRead(tail: tail, freshItems: Array(rows[met...]), isDelta: false)
        }
        openWaterfall?.mark("join_back", "rows=\(rows.count) reached=\(reached)")
        return TailRead(
            tail: tail,
            freshItems: rows,
            isDelta: false,
            replacesHeld: true,
            olderCursor: top.nextCursor,
            olderHasMore: top.hasMore
        )
    }

    /// Rows above the ones a read covers keep the copy they had when they
    /// left the window, so a tool call still running then would spin until a
    /// reload. Each such call (for a delta, each one a new row names by call
    /// id) is read again, a few per round; a failed read leaves the held copy
    /// for the next round.
    private func rereadingRunningCallsAbove(
        _ read: TailRead,
        namedBy named: Set<String>?,
        api: SessionWorkspaceClient,
        sessionId: String
    ) async -> TailRead {
        guard !read.replacesHeld,
              named?.isEmpty != true,
              loadedProjectionItemCount > min(initialTailLimit, totalProjectionItemCount)
        else { return read }
        let held = lastWorkspaceProjectionItems
        let covered = Set(read.freshItems.map(\.id))
        let generation = routeLoadGeneration
        var tried = Set<String>()
        var reread: [SessionProjectionItem] = []
        for _ in 0..<Self.maxRunningRereads {
            guard let at = held.firstIndex(where: { item in
                guard let event = item.event, event.toolCallState == .running,
                      !covered.contains(item.id), !tried.contains(item.id)
                else { return false }
                guard let named else { return true }
                return event.toolCallId.map(named.contains) == true
            }) else { break }
            tried.insert(held[at].id)
            let page: SessionMobileTailResponse?
            if let before = held[..<at].last(where: { $0.event?.cursor?.isEmpty == false })?.event?.cursor {
                page = try? await api.sessionMobileTailDelta(
                    id: sessionId,
                    afterCursor: before,
                    limit: Self.runningRereadRows
                )
            } else if let after = held[(at + 1)...].firstIndex(where: { $0.event?.cursor?.isEmpty == false }),
                      let cursor = held[after].event?.cursor {
                page = try? await api.sessionMobileTail(
                    id: sessionId,
                    limit: after - at,
                    offset: 0,
                    branchMode: "head",
                    snapshotEventId: nil,
                    cursor: cursor
                )
            } else {
                continue
            }
            guard let page,
                  isCurrentRoute(sessionId: sessionId, generation: generation),
                  page.projection.headSessionId == read.tail.projection.headSessionId
            else { break }
            // A call this read covered that is still running waits for the next round.
            tried.formUnion(page.projection.items.map(\.id))
            reread += page.projection.items
        }
        guard !reread.isEmpty else { return read }
        openWaterfall?.mark("running_reread", "rows=\(reread.count)")
        var withReread = read
        withReread.reread = reread
        return withReread
    }

    /// Puts newer copies of rows in place, where the rows already are.
    /// `keepFinishedCalls` refuses a copy that would show a finished call as
    /// running again, for copies whose read time is unknown (a prefetched
    /// page). Returns true when a row would render differently.
    nonisolated static func putNewerCopies(
        _ copies: [SessionProjectionItem],
        into items: inout [SessionProjectionItem],
        events: inout [SessionEvent],
        keepFinishedCalls: Bool = false
    ) -> Bool {
        guard !copies.isEmpty else { return false }
        var newer: [String: SessionProjectionItem] = [:]
        for copy in copies { newer[copy.id] = copy }
        var placed: [String: SessionEvent] = [:]
        var changed = false
        for index in items.indices {
            // An input row's place is its slot: a copy goes through
            // `InputRowItems.settle`, which keeps the one read later.
            guard let copy = newer[items[index].id], !copy.isInputRow else { continue }
            let held = items[index].event
            if keepFinishedCalls,
               let state = held?.toolCallState, state != .running,
               copy.event?.toolCallState == .running {
                continue
            }
            if held?.toolCallState != copy.event?.toolCallState
                || held?.toolOutputText != copy.event?.toolOutputText
                || held?.contentText != copy.event?.contentText {
                changed = true
            }
            items[index] = copy
            if let event = copy.event { placed[event.id] = event }
        }
        for index in events.indices {
            if let event = placed[events[index].id] { events[index] = event }
        }
        return changed
    }

    /// Events after a settled row this screen holds, with the header, in one
    /// request. Nil means read the latest window instead: nothing held yet, a
    /// correction is due, the server answered with something other than a
    /// delta (an older server, 409 for a rebuild that moved the anchor row,
    /// more than a page of new rows), or the held rows moved while the
    /// request was out. A delta from a rebuilt generation continues the held
    /// rows: the server read on from the anchor because its row kept its place.
    private func readTailDelta(api: SessionWorkspaceClient, sessionId: String) async -> TailRead? {
        guard hasLoadedTranscript, transcriptRowsReconciled,
              let headSessionId = heldTailHeadSessionId,
              let lastFull = lastFullTailReadAt,
              Date().timeIntervalSince(lastFull) < Self.fullTailReadInterval,
              let anchorIndex = Self.deltaAnchorIndex(in: lastWorkspaceProjectionItems),
              let anchorCursor = lastWorkspaceProjectionItems[anchorIndex].event?.cursor
        else { return nil }
        let delta: SessionMobileTailResponse
        do {
            guard let response = try await api.sessionMobileTailDelta(
                id: sessionId,
                afterCursor: anchorCursor,
                limit: initialTailLimit
            ) else { return nil }
            delta = response
        } catch {
            openWaterfall?.mark("delta_fallback", "error=\(error)")
            return nil
        }
        return spliceDelta(delta, headSessionId: headSessionId, anchorCursor: anchorCursor)
    }

    private func spliceDelta(
        _ delta: SessionMobileTailResponse, headSessionId: String, anchorCursor: String
    ) -> TailRead? {
        guard delta.projection.headSessionId == headSessionId,
              delta.projection.hasMore != true,
              // Splice against the rows as they are now; an older page or
              // another refresh may have landed while this was in flight.
              let liveAnchor = lastWorkspaceProjectionItems.firstIndex(where: { $0.event?.cursor == anchorCursor })
        else {
            openWaterfall?.mark("delta_fallback", "reason=does_not_continue")
            return nil
        }
        // An input that may still move and that the delta neither carries nor
        // echoes moved out of its span: only a whole read places it.
        if InputRowItems.deltaDropsMovingInput(
            held: lastWorkspaceProjectionItems, anchorAt: liveAnchor, delta: delta.projection.items
        ) {
            openWaterfall?.mark("delta_fallback", "reason=drops_moving_input")
            return nil
        }
        let combined = Array(lastWorkspaceProjectionItems[...liveAnchor]) + delta.projection.items
        let tailWindow = min(initialTailLimit, totalProjectionItemCount)
        let fresh = loadedProjectionItemCount > tailWindow ? Array(combined[liveAnchor...]) : combined
        return TailRead(tail: delta, freshItems: fresh, isDelta: true)
    }

    /// The anchor must overlap the current window. A result for a call
    /// outside the suffix needs the normal read and its targeted rereads.
    func applyPushedProjection(
        _ frame: SessionWorkspaceStream.ProjectionDelta,
        api: SessionWorkspaceClient, sessionId: String
    ) async -> Bool {
        guard frame.sessionId == sessionId, activeSessionId == sessionId,
              let detail, let head = heldTailHeadSessionId,
              transcriptRowsReconciled, tailRefreshTask == nil,
              let lastFullTailReadAt, Date().timeIntervalSince(lastFullTailReadAt) < Self.fullTailReadInterval,
              frame.projection.hasMore == false, !frame.projection.items.isEmpty,
              let anchor = lastWorkspaceProjectionItems.firstIndex(where: { $0.event?.cursor == frame.anchor }),
              !lastWorkspaceProjectionItems[...anchor].contains(where: { $0.event?.toolCallState == .running }),
              // The push replaces only what follows its anchor. When its burst
              // moved inputs, one held above it that may still move would keep
              // its old state: read from above it instead.
              !(frame.inputsMoved && lastWorkspaceProjectionItems[...anchor].contains(where: \.inputMayMove))
        else { return false }
        let delta = SessionMobileTailResponse(session: detail, projection: frame.projection,
                                              snapshotEventId: nil, pageAnchor: "start")
        guard let read = spliceDelta(delta, headSessionId: head, anchorCursor: frame.anchor) else { return false }
        do {
            _ = try await performRefreshTail(api: api, sessionId: sessionId,
                                             generation: routeLoadGeneration, pushed: read)
            return true
        } catch {
            return false
        }
    }

    /// The newest held row a delta can safely read after: `deltaAnchorDepth`
    /// rows back, or before the oldest tool call still running, and always a
    /// durable event with a cursor.
    nonisolated static func deltaAnchorIndex(in items: [SessionProjectionItem]) -> Int? {
        guard !items.isEmpty else { return nil }
        var index = max(0, items.count - 1 - deltaAnchorDepth)
        // Only within the tail window: a full read would not refresh a call
        // above it either, and a call left running long ago (Antigravity
        // background tasks) would make every refresh a full read.
        let windowStart = max(0, items.count - deltaRunningWindow)
        // So does an input that may still move (in delivery, or its turn
        // still running): a delta from below it would leave it stale.
        if let running = items[windowStart...].firstIndex(where: {
            $0.event?.toolCallState == .running || $0.inputMayMove
        }) {
            index = min(index, running - 1)
        }
        while index >= 0 {
            if let event = items[index].event,
               event.eventOrigin != "live_provisional",
               !event.isSynthetic,
               event.cursor?.isEmpty == false {
                return index
            }
            index -= 1
        }
        return nil
    }

    private func refreshedTailStartsAfterHeldHistory(
        oldestFreshEvent: SessionEvent,
        freshEventIds: Set<String>
    ) -> Bool {
        guard let newestHeldEvent = lastWorkspaceEvents.last,
              !lastWorkspaceEvents.contains(where: { freshEventIds.contains($0.id) })
        else {
            return false
        }
        return newestHeldEvent.isOrdered(before: oldestFreshEvent) == true
    }

    private func mergeRefreshedTail(
        _ freshTailEvents: [SessionEvent],
        fullTailRead: Bool
    ) -> [SessionEvent] {
        let currentTailWindowCount = min(initialTailLimit, totalProjectionItemCount)
        guard loadedProjectionItemCount > currentTailWindowCount else {
            return freshTailEvents
        }
        guard let firstFreshTailEvent = freshTailEvents.first else {
            return lastWorkspaceEvents
        }

        let freshTailEventIds = Set(freshTailEvents.map(\.id))
        if fullTailRead,
           refreshedTailStartsAfterHeldHistory(
               oldestFreshEvent: firstFreshTailEvent,
               freshEventIds: freshTailEventIds
           ) {
            return freshTailEvents
        }

        let olderEvents: [SessionEvent]
        if let firstFreshIndex = lastWorkspaceEvents.firstIndex(where: { $0.id == firstFreshTailEvent.id }) {
            olderEvents = lastWorkspaceEvents[..<firstFreshIndex].filter { !freshTailEventIds.contains($0.id) }
        } else {
            olderEvents = lastWorkspaceEvents.filter { event in
                event.isOrdered(before: firstFreshTailEvent) != false && !freshTailEventIds.contains(event.id)
            }
        }
        return olderEvents + freshTailEvents
    }

    private func mergeRefreshedProjectionItems(
        freshTailItems: [SessionProjectionItem],
        mergedEvents: [SessionEvent],
        fullTailRead: Bool
    ) -> [SessionProjectionItem] {
        let currentTailWindowCount = min(initialTailLimit, totalProjectionItemCount)
        guard loadedProjectionItemCount > currentTailWindowCount else {
            return freshTailItems
        }
        guard let firstFreshEvent = freshTailItems.compactMap(\.event).first else {
            return freshTailItems
        }
        let freshEventIds = Set(freshTailItems.compactMap(\.event?.id))
        if fullTailRead,
           refreshedTailStartsAfterHeldHistory(
               oldestFreshEvent: firstFreshEvent,
               freshEventIds: freshEventIds
           ) {
            return freshTailItems
        }

        let freshItemIds = Set(freshTailItems.map(\.id))
        if let firstFreshItemId = freshTailItems.first(where: { !$0.isInputRow })?.id,
           let firstFreshIndex = lastWorkspaceProjectionItems.firstIndex(where: { $0.id == firstFreshItemId }) {
            let olderItems = lastWorkspaceProjectionItems[..<firstFreshIndex].filter {
                !freshItemIds.contains($0.id)
            }
            return olderItems + freshTailItems
        }

        let freshActionIds = Set(freshTailItems.compactMap(\.action?.id))
        let olderMergedEventIds = Set(mergedEvents.filter {
            $0.isOrdered(before: firstFreshEvent) != false
        }.map(\.id))
        // An input row stays with the row it follows: the server placed it
        // after that row, and the fresh read holds only inputs after its own
        // first row. One waiting at the tail is the fresh read's.
        // A seam between them decides nothing.
        var keptRowBefore = true
        let olderItems = lastWorkspaceProjectionItems.filter { item in
            if item.isInputRow {
                return keptRowBefore && item.placement != "tail"
            }
            let kept: Bool
            if let event = item.event {
                kept = olderMergedEventIds.contains(event.id) && !freshEventIds.contains(event.id)
            } else if let action = item.action {
                kept = item.timestamp < firstFreshEvent.timestamp && !freshActionIds.contains(action.id)
            } else {
                return false
            }
            keptRowBefore = kept
            return kept
        }
        return olderItems + freshTailItems
    }

    func scheduleOlderPrefetch(api: SessionWorkspaceClient, sessionId: String) {
        guard enableRealtime else { return }
        guard activeSessionId == sessionId else { return }
        guard isTranscriptFrameReady else { return }
        guard hasOlderHistory else { return }
        guard !isLoadingOlder else { return }
        let cursor = tailNextCursor
        let offset = loadedProjectionItemCount
        let snapshotEventId = tailSnapshotEventId
        let generation = routeLoadGeneration
        let hasStoredPrefetch = prefetchedOlderCursor == cursor
            && prefetchedOlderSnapshotEventId == snapshotEventId
        let hasInFlightPrefetch = prefetchInFlightCursor == cursor
            && prefetchInFlightSnapshotEventId == snapshotEventId
        guard !hasStoredPrefetch && !hasInFlightPrefetch else { return }

        prefetchTask?.cancel()
        prefetchTask = nil
        nextPrefetchToken += 1
        let prefetchToken = nextPrefetchToken
        prefetchInFlightCursor = cursor
        prefetchInFlightSnapshotEventId = snapshotEventId
        prefetchInFlightToken = prefetchToken
        prefetchTask = Task { [weak self] in
            guard let self else { return }
            defer {
                if self.prefetchInFlightToken == prefetchToken {
                    self.prefetchInFlightCursor = nil
                    self.prefetchInFlightSnapshotEventId = nil
                    self.prefetchInFlightToken = nil
                    self.prefetchTask = nil
                }
            }
            do {
                let tail = try await self.fetchOlderTail(
                    api: api,
                    sessionId: sessionId,
                    offset: offset,
                    snapshotEventId: snapshotEventId,
                    cursor: cursor
                )
                guard !Task.isCancelled,
                      self.activeSessionId == sessionId,
                      self.routeLoadGeneration == generation,
                      self.tailNextCursor == cursor,
                      self.tailSnapshotEventId == snapshotEventId
                else { return }
                self.prefetchedOlderTail = tail
                self.prefetchedOlderCursor = cursor
                self.prefetchedOlderSnapshotEventId = snapshotEventId
            } catch {
                guard !Task.isCancelled,
                      self.activeSessionId == sessionId,
                      self.routeLoadGeneration == generation,
                      self.tailNextCursor == cursor,
                      self.tailSnapshotEventId == snapshotEventId
                else { return }
                self.prefetchedOlderTail = nil
                self.prefetchedOlderCursor = nil
                self.prefetchedOlderSnapshotEventId = nil
            }
        }
    }

    private func fetchOlderTail(
        api: SessionWorkspaceClient,
        sessionId: String,
        offset: Int,
        snapshotEventId: String?,
        cursor: String?
    ) async throws -> SessionMobileTailResponse {
        try await api.sessionMobileTail(
            id: sessionId,
            limit: olderPageLimit,
            offset: offset,
            branchMode: "head",
            snapshotEventId: snapshotEventId,
            cursor: cursor
        )
    }

    /// Pages of already-loaded rows one older request may step over.
    private static let maxOverlapPages = 8

    /// Returns how many projection items the page actually added. `nil` means
    /// that the page became obsolete while its rows were being built.
    @discardableResult
    private func applyOlderTail(
        _ tail: SessionMobileTailResponse,
        sessionId: String
    ) async -> Int? {
        guard activeSessionId == sessionId, !realtimePaused else { return nil }
        let generation = routeLoadGeneration
        let expectedCursor = tailNextCursor
        let expectedSnapshotEventId = tailSnapshotEventId
        let existingItemIds = Set(lastWorkspaceProjectionItems.map(\.id))
        // The page's rows the reader lacks, and its input rows that stand
        // above the first row it already holds: one further down stands among
        // held rows this page only repeats. A held copy of the same input
        // keeps its place unless this page read it later (`settle`).
        var olderProjectionItems: [SessionProjectionItem] = []
        var reachedHeldRow = false
        for item in tail.projection.items {
            if item.isInputRow {
                if !reachedHeldRow { olderProjectionItems.append(item) }
            } else if existingItemIds.contains(item.id) {
                reachedHeldRow = true
            } else {
                olderProjectionItems.append(item)
            }
        }
        // Rows the page shares with the held ones carry the server's copy,
        // which is newer than one held since it slid out of the window or
        // came from the cache (a call that finished since). It takes the
        // held row's place.
        var heldProjectionItems = lastWorkspaceProjectionItems
        var heldEvents = lastWorkspaceEvents
        let heldRowsChanged = Self.putNewerCopies(
            tail.projection.items.filter { existingItemIds.contains($0.id) },
            into: &heldProjectionItems,
            events: &heldEvents,
            keepFinishedCalls: true
        )
        heldProjectionItems = InputRowItems.settle(heldProjectionItems)
        guard InputRowItems.transcriptRowCount(olderProjectionItems) > 0 else {
            if heldRowsChanged {
                let preview = detail?.transcriptPreview
                advanceTranscriptInputRevision()
                lastWorkspaceEvents = heldEvents
                lastWorkspaceProjectionItems = heldProjectionItems
                items = projectionItemsWithTranscriptPreview(
                    heldProjectionItems,
                    durableEvents: heldEvents,
                    preview: preview
                )
                if transcriptRowsReconciled {
                    transcriptRowsPublishedPreview = preview
                }
                saveCurrentCache()
            }
            // An empty page is a stall signal, not permission for an older
            // response to replace the cursor a newer tail already owns.
            totalProjectionItemCount = max(totalProjectionItemCount, tail.projection.total)
            lastWorkspaceRevisionFingerprint = tail.workspaceRevision?.fingerprint ?? lastWorkspaceRevisionFingerprint
            // A full tail refresh moves the cursor back to just before the
            // tail while older pages stay merged, so the next page can be
            // entirely rows we already hold. Step over it (same snapshot, the
            // cursor is still the one this request used) or paging never
            // reaches history: the phone sat at 181 of 526 events, re-fetching
            // the same page every second.
            if let next = tail.projection.nextCursor,
               next != expectedCursor,
               tailNextCursor == expectedCursor,
               tailSnapshotEventId == expectedSnapshotEventId {
                tailNextCursor = next
                tailHasMore = tail.projection.hasMore
            } else if tail.projection.hasMore == false {
                tailHasMore = false
            }
            return 0
        }

        let existingEventIds = Set(lastWorkspaceEvents.map(\.id))
        let olderEvents = olderProjectionItems.compactMap(\.event).filter { !existingEventIds.contains($0.id) }
        let combinedEvents = olderEvents + heldEvents
        let combinedProjectionItems = InputRowItems.settle(olderProjectionItems + heldProjectionItems)
        let preview = detail?.transcriptPreview
        let buildInput = projectionItemsWithTranscriptPreview(
            combinedProjectionItems,
            durableEvents: combinedEvents,
            preview: preview
        )
        let buildRevision = timelineBuildRevision
        let sourceRevision = transcriptInputRevision
        let builtItems = buildInput
        guard isCurrentRoute(sessionId: sessionId, generation: generation),
              tailNextCursor == expectedCursor,
              tailSnapshotEventId == expectedSnapshotEventId,
              timelineBuildRevision == buildRevision,
              transcriptInputRevision == sourceRevision,
              detail?.transcriptPreview == preview
        else {
            openWaterfall?.mark("older_build_discarded", "reason=newer_timeline_input")
            return nil
        }

        totalProjectionItemCount = tail.projection.total
        tailNextCursor = tail.projection.nextCursor
        tailHasMore = tail.projection.hasMore
        lastWorkspaceRevisionFingerprint = tail.workspaceRevision?.fingerprint ?? lastWorkspaceRevisionFingerprint
        let olderRowCount = InputRowItems.transcriptRowCount(olderProjectionItems)
        loadedProjectionItemCount = totalProjectionItemCount == 0
            ? InputRowItems.transcriptRowCount(combinedProjectionItems)
            : min(totalProjectionItemCount, loadedProjectionItemCount + olderRowCount)
        advanceTranscriptInputRevision()
        lastWorkspaceEvents = combinedEvents
        lastWorkspaceProjectionItems = combinedProjectionItems
        items = builtItems
        if transcriptRowsReconciled {
            transcriptRowsPublishedPreview = preview
        }
        reconcileSubmittedInputs(with: lastWorkspaceEvents)
        saveCurrentCache()
        return olderRowCount
    }

    func projectionItemsWithTranscriptPreview(
        _ projectionItems: [SessionProjectionItem],
        durableEvents: [SessionEvent],
        preview: SessionTranscriptPreview?
    ) -> [SessionProjectionItem] {
        let baseItems = projectionItems.isEmpty && !durableEvents.isEmpty
            ? projectionItemsFromEvents(durableEvents)
            : projectionItems
        let visibleEvents = TranscriptPreviewProjection.visibleEvents(
            durableEvents: durableEvents,
            preview: preview
        )
        guard visibleEvents.count != durableEvents.count,
              let synthetic = visibleEvents.last,
              synthetic.isSynthetic
        else {
            return baseItems
        }
        return baseItems + projectionItemsFromEvents([synthetic])
    }

    private func projectionItemsFromEvents(_ events: [SessionEvent]) -> [SessionProjectionItem] {
        events.map { event in
            SessionProjectionItem(
                kind: "event",
                sessionId: activeSessionId ?? detail?.id ?? "",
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
    }

    func adoptResumeMetadata(from snapshot: TranscriptSnapshot) {
        if lastPubsubSeq == nil {
            lastPubsubSeq = snapshot.lastPubsubSeq
        }
        if streamEpoch == nil {
            streamEpoch = snapshot.streamEpoch
        }
        if lastWorkspaceRevisionFingerprint == nil {
            lastWorkspaceRevisionFingerprint = snapshot.workspaceRevisionFingerprint
        }
    }

    func applySnapshot(
        _ restored: TranscriptSnapshotStore.Restored,
        sessionId: String,
        generation: Int
    ) async -> Bool {
        guard isCurrentRoute(sessionId: sessionId, generation: generation) else {
            return false
        }
        guard !hasLoadedTranscript else {
            adoptResumeMetadata(from: restored.snapshot)
            openWaterfall?.mark("cache_discarded", "reason=tail_won")
            return false
        }

        let snapshot = restored.snapshot
        let projectionItems = snapshot.projectionItems ?? projectionItemsFromEvents(snapshot.events)
        let buildRevision = timelineBuildRevision
        let builtItems = projectionItems

        guard isCurrentRoute(sessionId: sessionId, generation: generation) else {
            return false
        }
        guard !hasLoadedTranscript else {
            // The tail can win while the cache rows are being built. Keep its
            // state and only borrow resume metadata that it did not provide.
            adoptResumeMetadata(from: snapshot)
            openWaterfall?.mark("cache_discarded", "reason=tail_won")
            return false
        }
        guard timelineBuildRevision == buildRevision else {
            openWaterfall?.mark("cache_discarded", "reason=newer_timeline_input")
            return false
        }

        // A failure that landed before the cache painted was reported as a
        // blocking error. Once saved rows are on screen the same failure has
        // to read as the banner — the blocking copy tells the user to reload a
        // screen that already has content — and which of the two they saw
        // otherwise depended on whether the disk read beat the network.
        let blockingLoadError = errorMessage.map(Self.bannerMessage(for:))
        let shouldApplySnapshotDetail = !detailWasLoadedFromPrimary
            && !detailWasLoadedFromTail
        // The cache becomes visible in one commit. Nothing mutates the
        // workspace/tail state before the detached build has passed the
        // route, transcript, and revision fences above.
        withAnimation(nil) {
            if shouldApplySnapshotDetail {
                detail = snapshot.detail
                // A restored snapshot provides immediate chrome, but it does
                // not outrank a fresh compact-detail response.
            }
            // The watermark is the exact transcript boundary represented by
            // the cached rows. Older cache files have no safe boundary; keep
            // that absence instead of deriving acknowledgment from metadata.
            markTranscriptNeedsReadThrough(snapshot.transcriptReadThrough)
            lastWorkspaceEvents = snapshot.events
            lastWorkspaceProjectionItems = projectionItems
            advanceTranscriptInputRevision()
            loadedProjectionItemCount = snapshot.loadedProjectionItemCount
            totalProjectionItemCount = snapshot.totalProjectionItemCount
            tailSnapshotEventId = snapshot.tailSnapshotEventId
            tailNextCursor = snapshot.tailNextCursor
            adoptResumeMetadata(from: snapshot)
            prefetchedOlderTail = nil
            prefetchedOlderCursor = nil
            prefetchedOlderSnapshotEventId = nil
            prefetchInFlightCursor = nil
            prefetchInFlightSnapshotEventId = nil
            prefetchInFlightToken = nil
            transcriptRowsReconciled = false
            transcriptRowsPublishedPreview = nil
            items = builtItems
            setHasLoadedTranscript(true)
            isInitialLoading = false
            errorMessage = nil
            if refreshErrorMessage == nil {
                // The tail can fail before disk hydration finishes. Keep that
                // failure visible as a non-blocking warning once saved
                // content is on screen instead of silently presenting stale
                // data as current.
                refreshErrorMessage = blockingLoadError
            }
        }
        openWaterfall?.mark(
            "cache_applied",
            "tier=\(restored.tier.rawValue) events=\(snapshot.events.count) items=\(items.count)"
        )
        return true
    }

    /// Background reconcile that never erases on-screen content. A failure
    /// surfaces as a thin banner (`refreshErrorMessage`); success clears it.
    func refreshInBackground(
        api: SessionWorkspaceClient,
        sessionId: String,
        generation: Int
    ) async {
        do {
            try await refreshTail(api: api, sessionId: sessionId)
            guard isCurrentRoute(sessionId: sessionId, generation: generation) else { return }
            refreshErrorMessage = nil
        } catch is CancellationError {
            return
        } catch LonghouseAPIError.notAuthenticated {
            guard isCurrentRoute(sessionId: sessionId, generation: generation) else { return }
            refreshErrorMessage = "Session expired. Pull to refresh."
        } catch {
            guard isCurrentRoute(sessionId: sessionId, generation: generation) else { return }
            refreshErrorMessage = "Live update temporarily unavailable. Showing saved messages."
        }
        guard isCurrentRoute(sessionId: sessionId, generation: generation) else { return }
        if let api = apiFactory(activeServerURL ?? "") {
            scheduleOlderPrefetch(api: api, sessionId: sessionId)
        }
    }
    private func saveCurrentCache() {
        guard let activeServerURL, let activeSessionId, let detail else { return }
        snapshotStore?.save(
            serverURL: activeServerURL,
            sessionId: activeSessionId,
            snapshot: TranscriptSnapshot(
                detail: detail.withoutTranscriptPreview,
                events: lastWorkspaceEvents,
                projectionItems: lastWorkspaceProjectionItems,
                loadedProjectionItemCount: loadedProjectionItemCount,
                totalProjectionItemCount: totalProjectionItemCount,
                tailSnapshotEventId: tailSnapshotEventId,
                transcriptReadThrough: transcriptReadThrough,
                tailNextCursor: tailNextCursor,
                lastPubsubSeq: lastPubsubSeq,
                streamEpoch: streamEpoch,
                workspaceRevisionFingerprint: lastWorkspaceRevisionFingerprint
            )
        )
    }
}

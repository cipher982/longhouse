import Foundation
import SwiftUI

extension SessionViewModel {
    func markBenchmarkSource(revision: Int, operation: String) {
        setBenchmarkSource(revision: revision, operation: operation)
    }

    func makeBugReportContext(sessionId: String, serverURL: String) -> Data {
        var stateFacts: [String: Any] = [
            "transcript_item_count": items.count,
            "recent_item_ids": Array(items.suffix(20).map(\.id)),
            "submitted_input_count": submittedInputs.count,
            "queued_input_count": queuedInputCount,
            "queued_elsewhere_count": queuedElsewhereCount,
            "failed_input_count": failedInputCount,
            "captured_at": ISO8601DateFormatter().string(from: Date()),
            "session_id": sessionId,
            "server_url": serverURL,
            "diagnostics": ClientDiagnosticsReporter.shared.snapshotEntries(sessionId: sessionId, limit: 100).map {
                var entry: [String: Any] = [
                    "at_ms": $0.at_ms,
                    "stage": $0.stage,
                ]
                if let detail = $0.detail { entry["detail"] = detail }
                if let entrySessionID = $0.session_id { entry["session_id"] = entrySessionID }
                return entry
            },
        ]
        if let activityState = detail?.stateFacts.activityState { stateFacts["activity_state"] = activityState }
        if let commitSeq = detail?.stateFacts.commitSeq { stateFacts["commit_seq"] = commitSeq }
        if let lastResultAt = detail?.stateFacts.lastResultAt { stateFacts["last_result_at"] = lastResultAt }
        if let displayTitle = detail?.displayTitle { stateFacts["display_title"] = displayTitle }
        if let transcriptReadThrough { stateFacts["transcript_read_through"] = transcriptReadThrough }
        if let appBuild = Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String {
            stateFacts["app_build"] = appBuild
        }
        return (try? JSONSerialization.data(withJSONObject: stateFacts, options: [.sortedKeys])) ?? Data("{}".utf8)
    }

    func recordTranscriptDiagnostics(
        _ diagnostics: RenderBeaconReporter.WebKitDiagnostics,
        sessionId: String,
        appState: AppState
    ) async {
        transcriptDiagnostics = diagnostics
        let renderMs = diagnostics.render_duration_ms.map { " render_ms=\($0)" } ?? ""
        openWaterfall?.mark(
            "webkit_\(diagnostics.stage)",
            "rows=\(diagnostics.row_count) bytes=\(diagnostics.payload_byte_size)\(renderMs)"
                + " latest=\(diagnostics.latest_item_id ?? "none") revision=\(diagnostics.source_revision ?? -1)"
                + " sequence=\(diagnostics.render_sequence) js_failures=\(diagnostics.js_failure_count)"
        )
        guard diagnostics.stage == "rendered" || diagnostics.stage == "failed" else { return }
        guard let api = apiFactory(appState.serverURL) else { return }
        await reportStateRenderBeacon(
            api: api,
            sessionId: sessionId,
            webkitDiagnostics: diagnostics
        )
        await reportRenderBeacon(
            api: api,
            sessionId: sessionId,
            events: lastWorkspaceEvents,
            webkitDiagnostics: diagnostics
        )
    }

    func recordStateRenderBeacon(sessionId: String, appState: AppState) async {
        guard let api = apiFactory(appState.serverURL) else { return }
        await reportStateRenderBeacon(
            api: api,
            sessionId: sessionId,
            webkitDiagnostics: nil
        )
    }
    /// Tail/detail requests can finish out of order. A transcript watermark
    /// must never move backward just because an older tail carried older
    /// metadata; keep the greatest observed result timestamp.
    func retainedTranscriptReadThrough(_ incoming: String?) -> String? {
        guard let incoming else { return transcriptReadThrough }
        guard let current = transcriptReadThrough else { return incoming }
        guard let incomingDate = LonghouseDateParser.parse(incoming),
              let currentDate = LonghouseDateParser.parse(current)
        else {
            return incoming >= current ? incoming : current
        }
        return incomingDate >= currentDate ? incoming : current
    }

    /// A provider result timestamp is acknowledgement evidence only when the
    /// same accepted workspace says its archive is current. During lagging or
    /// unknown convergence the state facts may be newer than the rows in this
    /// page; retaining the previous boundary is safer than falsely marking the
    /// unseen result read.
    func acceptedTranscriptReadThrough(for session: SessionDetail) -> String? {
        guard session.stateFacts.transcriptConvergence == "current" else {
            return transcriptReadThrough
        }
        return retainedTranscriptReadThrough(session.stateFacts.lastResultAt)
    }

    func markTranscriptNeedsReadThrough(_ readThrough: String?, force: Bool = false) {
        setTranscriptReadThrough(readThrough)
        pendingTranscriptReadThrough = readThrough
        guard force || renderedTranscriptReadThrough != readThrough else { return }
        setRenderedTranscriptReadThrough(nil)
    }

    func prepareTranscriptRetry() {
        guard hasLoadedTranscript || !items.isEmpty || !submittedInputs.isEmpty else { return }
        markTranscriptNeedsReadThrough(
            transcriptReadThrough ?? pendingTranscriptReadThrough ?? renderedTranscriptReadThrough,
            force: true
        )
        setTranscriptFrameReady(false)
        setTranscriptRendererErrorMessage(nil)
        advanceTranscriptRenderRetryRevision()
    }

    /// A frame receipt is scoped to this route/document, but a first valid
    /// frame does not need to be the newest payload. The encoder can finish
    /// payload A while payload B waits behind it; A is still usable UI.
    /// Strict identity remains required for the rendered watermark so unread
    /// acknowledgement never outruns the rows the user actually saw.
    func recordTranscriptFrameRendered(_ receipt: WebTranscriptRenderReceipt) {
        let isRouteReceipt =
            receipt.contentRevision >= transcriptRevisionFloor
                && receipt.contentRevision <= transcriptRevision
                && receipt.retryRevision == transcriptRenderRetryRevision
        guard isRouteReceipt else {
            openWaterfall?.mark(
                "transcript_frame_stale",
                "receipt_revision=\(receipt.contentRevision) wanted=\(transcriptRevision) floor=\(transcriptRevisionFloor)"
            )
            return
        }
        let isCurrentReceipt =
            receipt.contentRevision == transcriptRevision
                && receipt.transcriptReadThrough == transcriptReadThrough
        let wasReady = isTranscriptFrameReady
        if !isCurrentReceipt {
            // A stale payload can still be the first usable pixels for this
            // document, but it must not resurrect a retry surface raised by
            // the current payload.
            guard transcriptRendererErrorMessage == nil else {
                openWaterfall?.mark(
                    "transcript_frame_visible_discarded",
                    "receipt_revision=\(receipt.contentRevision) wanted=\(transcriptRevision)"
                )
                return
            }
            if !wasReady {
                setTranscriptFrameReady(true)
                finishFirstTranscriptFrame()
            }
            // Do not advance the unread watermark: these pixels may not
            // include the newest accepted transcript boundary.
            openWaterfall?.mark(
                "transcript_frame_visible",
                "receipt_revision=\(receipt.contentRevision) wanted=\(transcriptRevision)"
            )
            return
        }

        if !wasReady {
            setTranscriptFrameReady(true)
            setTranscriptRendererErrorMessage(nil)
        }
        setRenderedTranscriptReadThrough(receipt.transcriptReadThrough)
        pendingTranscriptReadThrough = nil
        guard !wasReady else { return }
        finishFirstTranscriptFrame()
    }

    private func finishFirstTranscriptFrame() {
        guard
            let sessionId = activeSessionId,
            let serverURL = activeServerURL,
            let api = apiFactory(serverURL)
        else { return }
        if historyFillPendingFirstFrame {
            historyFillPendingFirstFrame = false
            Task { [weak self] in
                await self?.fillHistoryForShortViewport(api: api, sessionId: sessionId)
            }
        } else {
            scheduleOlderPrefetch(api: api, sessionId: sessionId)
        }
    }

    func recordTranscriptFrameFailed(_ receipt: WebTranscriptRenderReceipt) {
        let isRouteReceipt =
            receipt.contentRevision >= transcriptRevisionFloor
                && receipt.contentRevision <= transcriptRevision
                && receipt.retryRevision == transcriptRenderRetryRevision
        guard
            activeSessionId != nil,
            isRouteReceipt,
            receipt.contentRevision == transcriptRevision,
            receipt.transcriptReadThrough == transcriptReadThrough
        else {
            openWaterfall?.mark(
                "transcript_frame_failure_stale",
                "receipt_revision=\(receipt.contentRevision) wanted=\(transcriptRevision) floor=\(transcriptRevisionFloor)"
            )
            return
        }
        setTranscriptFrameReady(false)
        markTranscriptNeedsReadThrough(transcriptReadThrough, force: true)
        setTranscriptRendererErrorMessage("Transcript rendering was interrupted.")
    }

    func recordTranscriptLifecycle(_ stage: String) {
        openWaterfall?.mark(stage)
        switch stage {
        case "transcript_frame_rendered":
            // Readiness and watermark publication are owned by the
            // revision-scoped receipt, not this unqualified lifecycle string.
            break
        case "transcript_frame_failed":
            // The typed receipt owns failure visibility and rejects stale
            // attempts. This lifecycle mark is timing-only.
            break
        case "webview_document_failed":
            setTranscriptFrameReady(false)
            markTranscriptNeedsReadThrough(
                transcriptReadThrough ?? pendingTranscriptReadThrough ?? renderedTranscriptReadThrough,
                force: true
            )
            setTranscriptRendererErrorMessage("Transcript document could not be loaded.")
        case "webview_content_process_terminated":
            setTranscriptFrameReady(false)
            markTranscriptNeedsReadThrough(
                transcriptReadThrough ?? pendingTranscriptReadThrough ?? renderedTranscriptReadThrough,
                force: true
            )
            setTranscriptRendererErrorMessage(nil)
        default:
            break
        }
    }
    /// transcript's first ready frame. Keeping this outside the lifecycle
    /// mutation lets the history prefetch arm without another main-actor task
    /// competing for the same opening turn.
    func transcriptFrameDidBecomeReady(sessionId: String, appState: AppState) {
        guard isTranscriptFrameReady,
              let api = apiFactory(appState.serverURL) else { return }
        if receivedTail { readJourney?.finish(.ok) }
        loadSubagents(api: api, sessionId: sessionId)
    }

    private func reportRenderBeacon(
        api: SessionWorkspaceClient,
        sessionId: String,
        events: [SessionEvent],
        webkitDiagnostics: RenderBeaconReporter.WebKitDiagnostics?
    ) async {
        let previouslyRendered = beaconRenderedEventIds
        beaconRenderedEventIds = Set(events.map(\.id))
        let pendingTelemetry = pendingRealtimeTelemetry
        if pendingTelemetry != nil {
            // This render consumes the wake, whether or not it added a row.
            pendingRealtimeTelemetry = nil
        }
        // Time only a row this render added after a live wake: storage-v2 rows
        // have opaque ids, so the frame's numeric id never named one and every
        // render was timed against the newest row's age. A failed render is
        // still reported, untimed, for its WebKit diagnostics.
        let liveRow = pendingTelemetry == nil
            ? nil
            : LiveRenderBeacon.addedRow(in: events, previouslyRendered: previouslyRendered)
        let failedRender = webkitDiagnostics?.stage == "failed"
        guard let eventForBeacon = liveRow ?? (failedRender ? events.last : nil),
              let emittedAt = LonghouseDateParser.parse(eventForBeacon.timestamp)
        else { return }
        let realtimeTelemetry = liveRow == nil ? nil : pendingTelemetry
        let managed = detail?.stateFacts.controlOwnership == "owned"
        if let payload = await RenderBeaconReporter.shared.payload(
            sessionId: sessionId,
            latestEventId: eventForBeacon.id,
            emittedAt: emittedAt,
            managed: managed,
            clockSkewMs: realtimeTelemetry?.clockSkewMs ?? 0,
            serverFanoutAtMs: realtimeTelemetry?.serverFanoutAtMs,
            clientReceivedAtMs: realtimeTelemetry?.clientReceivedAtMs,
            pubsubSeq: realtimeTelemetry?.pubsubSeq,
            stateCommitSeq: realtimeTelemetry?.catalogCommitSeq,
            statePhase: detail?.stateFacts.activityState,
            stateObservedAtMs: detail?.stateFacts.activityObservedAt.flatMap { LonghouseDateParser.parse($0) }
                .map { Int64($0.timeIntervalSince1970 * 1000) },
            webkit: webkitDiagnostics
        ) {
            await api.postRenderBeacon(payload)
        }
    }

    private func reportStateRenderBeacon(
        api: SessionWorkspaceClient,
        sessionId: String,
        webkitDiagnostics: RenderBeaconReporter.WebKitDiagnostics?
    ) async {
        if let stage = webkitDiagnostics?.stage, stage != "rendered" { return }
        guard let pendingTelemetry = pendingRealtimeTelemetry,
              let catalogCommitSeq = pendingTelemetry.catalogCommitSeq,
              catalogCommitSeq > 0,
              let serverFanoutAtMs = pendingTelemetry.serverFanoutAtMs else {
            return
        }
        let managed = detail?.stateFacts.controlOwnership == "owned"
        guard let payload = await RenderBeaconReporter.shared.payload(
            sessionId: sessionId,
            latestEventId: "state:\(catalogCommitSeq)",
            emittedAt: Date(timeIntervalSince1970: TimeInterval(serverFanoutAtMs) / 1000),
            managed: managed,
            clockSkewMs: pendingTelemetry.clockSkewMs,
            serverFanoutAtMs: serverFanoutAtMs,
            clientReceivedAtMs: pendingTelemetry.clientReceivedAtMs,
            pubsubSeq: pendingTelemetry.pubsubSeq,
            renderKind: "state",
            stateCommitSeq: catalogCommitSeq,
            statePhase: detail?.stateFacts.activityState,
            stateObservedAtMs: detail?.stateFacts.activityObservedAt.flatMap { LonghouseDateParser.parse($0) }
                .map { Int64($0.timeIntervalSince1970 * 1000) },
            webkit: webkitDiagnostics
        ) else { return }
        await api.postRenderBeacon(payload)
    }
}

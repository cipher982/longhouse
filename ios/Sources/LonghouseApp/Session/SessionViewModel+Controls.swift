import Foundation
import SwiftUI

extension SessionViewModel {
    func stopConsoleWork(sessionId: String, appState: AppState) async {
        guard !isStoppingConsoleWork else { return }
        guard let api = apiFactory(appState.serverURL) else {
            stopErrorMessage = "The Longhouse server URL is invalid."
            return
        }
        setStoppingConsoleWork(true)
        stopErrorMessage = nil
        defer { setStoppingConsoleWork(false) }
        do {
            try await api.interruptConsoleTurn(id: sessionId)
            try? await askTranscript(api: api, sessionId: sessionId)
        } catch let LonghouseAPIError.structured(_, _, message) {
            stopErrorMessage = message.isEmpty ? "Could not stop background work." : message
        } catch {
            stopErrorMessage = "Could not stop background work. Refresh and try again."
        }
    }

    /// "Stop and send now": the provider cuts its reply and goes on with the
    /// messages it already holds, so the phone sends nothing again.
    func deliverHeldInput(sessionId: String, appState: AppState) async {
        guard let api = apiFactory(appState.serverURL) else {
            stopErrorMessage = "The Longhouse server URL is invalid."
            return
        }
        stopErrorMessage = nil
        do {
            try await api.deliverQueuedConsoleInput(id: sessionId)
            try? await askTranscript(api: api, sessionId: sessionId)
        } catch let LonghouseAPIError.structured(_, _, message) {
            stopErrorMessage = message.isEmpty ? "Could not send the message now." : message
        } catch {
            stopErrorMessage = "Could not send the message now. Refresh and try again."
        }
    }

    func prepareResume(sessionId: String, appState: AppState) async {
        guard !isPreparingResume else { return }
        guard let api = apiFactory(appState.serverURL) else {
            resumeErrorMessage = "The Longhouse server URL is invalid."
            return
        }
        isPreparingResume = true
        resumeErrorMessage = nil
        defer { isPreparingResume = false }
        do {
            resumeIntent = try await api.sessionResumeIntent(id: sessionId)
        } catch {
            resumeErrorMessage = "Could not prepare Resume. Refresh and try again."
        }
    }

    var selectedContinuationTarget: SessionContinuationTarget? {
        guard let id = selectedContinuationTargetId else { return nil }
        return continuationTargets.first { $0.deviceId == id && !$0.isOrigin && $0.providerAvailable }
    }

    var isRelocationSelected: Bool {
        selectedContinuationTargetId != nil
    }

    var relocatedTargetUnavailableReason: String? {
        guard let id = selectedContinuationTargetId, selectedContinuationTarget == nil else { return nil }
        if let matching = continuationTargets.first(where: { $0.deviceId == id && !$0.isOrigin }) {
            return matching.unavailableReason ?? "\(matching.machineName) is offline or unavailable"
        }
        let label = selectedContinuationMachineName.isEmpty ? id : selectedContinuationMachineName
        return "\(label) is offline or unavailable"
    }

    /// None while the session's machine is reconnecting: its agent may still be
    /// working, and the server refuses to start a second one beside it.
    var otherAvailableContinuationTargets: [SessionContinuationTarget] {
        if detail?.controlBlock == .machineReconnecting { return [] }
        return continuationTargets.filter { !$0.isOrigin && $0.providerAvailable }
    }

    func loadContinuationTargets(sessionId: String, appState: AppState) async {
        guard let api = apiFactory(appState.serverURL) else { return }
        do {
            let response = try await api.sessionContinuationTargets(id: sessionId)
            continuationTargets = response.targets
            // Do NOT silently clear selectedContinuationTargetId when the chosen
            // machine goes offline; stay relocated with Continue disabled until
            // the user explicitly taps Reset or picks another machine.
            if let selectedId = selectedContinuationTargetId,
               let matching = response.targets.first(where: { $0.deviceId == selectedId && !$0.isOrigin }) {
                selectedContinuationMachineName = matching.machineName
            }
        } catch {
            // Best-effort: keep any previously loaded targets intact.
        }
    }

    func selectContinuationTarget(_ target: SessionContinuationTarget) {
        if target.isOrigin {
            resetContinuationTarget()
            return
        }
        guard target.providerAvailable else { return }
        confirmedSummaryDeviceId = target.mechanism == "handoff_brief" ? target.deviceId : nil
        selectedContinuationTargetId = target.deviceId
        selectedContinuationMachineName = target.machineName
        selectedContinuationCwd = target.defaultCwd.isEmpty ? "~" : target.defaultCwd
        continuationErrorMessage = nil
    }

    func selectContinuationCwd(_ cwd: String) {
        selectedContinuationCwd = cwd.trimmingCharacters(in: .whitespacesAndNewlines)
        continuationErrorMessage = nil
    }

    func resetContinuationTarget() {
        selectedContinuationTargetId = nil
        selectedContinuationMachineName = ""
        selectedContinuationCwd = ""
        continuationErrorMessage = nil
        continuationAttempt = nil
    }

    func startContinuation(
        sessionId: String,
        message: String,
        model: String?,
        effort: String? = nil,
        appState: AppState
    ) async -> Bool {
        let trimmed = message.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, !isContinuing, let target = selectedContinuationTarget else { return false }
        guard let api = apiFactory(appState.serverURL) else {
            continuationErrorMessage = "The Longhouse server URL is invalid."
            return false
        }
        let resolvedCwd = selectedContinuationCwd.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            ? target.defaultCwd
            : selectedContinuationCwd.trimmingCharacters(in: .whitespacesAndNewlines)
        if continuationAttempt?.text != trimmed
            || continuationAttempt?.deviceId != target.deviceId
            || continuationAttempt?.cwd != resolvedCwd {
            continuationAttempt = (text: trimmed, deviceId: target.deviceId, cwd: resolvedCwd, id: UUID().uuidString)
        }
        guard let attempt = continuationAttempt else { return false }
        isContinuing = true
        continuationErrorMessage = nil
        defer { isContinuing = false }
        do {
            let created = try await api.createSessionContinuation(
                id: sessionId,
                targetDeviceId: target.deviceId,
                targetCwd: resolvedCwd,
                message: trimmed,
                clientRequestId: attempt.id,
                model: model,
                effort: effort,
                allowHandoffBrief: confirmedSummaryDeviceId == target.deviceId && target.mechanism == "handoff_brief"
            )
            continuationAttempt = nil
            selectedContinuationTargetId = nil
            selectedContinuationMachineName = ""
            selectedContinuationCwd = ""
            lastCreatedWasContinuation = true
            branchedSessionId = created.sessionId
            return true
        } catch {
            if let apiError = error as? LonghouseAPIError,
               let detailMessage = apiError.errorDescription,
               !detailMessage.isEmpty {
                continuationErrorMessage = detailMessage
            } else {
                continuationErrorMessage = "Couldn't continue on \(target.machineName). Try again."
            }
            await loadContinuationTargets(sessionId: sessionId, appState: appState)
            return false
        }
    }

    func startBranch(sessionId: String, appState: AppState) async {
        let text = branchMessage.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty, !isBranching else { return }
        guard let api = apiFactory(appState.serverURL) else {
            branchErrorMessage = "The Longhouse server URL is invalid."
            return
        }
        if branchAttempt?.text != text {
            branchAttempt = (text: text, id: UUID().uuidString)
        }
        guard let attempt = branchAttempt else { return }
        isBranching = true
        branchErrorMessage = nil
        defer { isBranching = false }
        do {
            let branch = try await api.createSessionBranch(
                id: sessionId,
                message: text,
                clientRequestId: attempt.id
            )
            // Only clear the draft once the branch exists. Losing what someone
            // typed is the worst possible answer to a failure they can retry.
            branchAttempt = nil
            branchMessage = ""
            lastCreatedWasContinuation = false
            branchedSessionId = branch.sessionId
        } catch {
            branchErrorMessage = "Couldn't start the branch. Try again."
        }
    }

    /// Read-on-open acknowledgement for Console results: acknowledge exactly the result
    /// this client rendered. Fire-and-forget; the server is a max-write no-op
    /// when already read.
    static func unreadReadThrough(
        facts: SessionStateFacts?,
        sceneIsActive: Bool,
        transcriptFrameReady: Bool = true,
        renderedReadThrough: String? = nil
    ) -> String? {
        guard transcriptFrameReady,
              sceneIsActive,
              let facts,
              facts.unread,
              let renderedReadThrough
        else { return nil }
        return renderedReadThrough
    }

    func acknowledgeUnreadIfNeeded(
        sessionId: String,
        appState: AppState,
        sceneIsActive: Bool
    ) async {
        guard let readThrough = Self.unreadReadThrough(
            facts: detail?.stateFacts,
            sceneIsActive: sceneIsActive,
            transcriptFrameReady: isTranscriptFrameReady,
            renderedReadThrough: renderedTranscriptReadThrough
        ) else { return }
        guard let api = apiFactory(appState.serverURL) else { return }
        try? await api.markSessionRead(id: sessionId, readThrough: readThrough)
    }

    func setSessionDone(
        _ done: Bool,
        sessionId: String,
        appState: AppState
    ) async -> Bool {
        guard let api = apiFactory(appState.serverURL) else { return false }
        let doneThrough = done ? detail?.stateFacts.lastResultAt : nil
        do {
            try await api.setSessionDone(id: sessionId, done: done, doneThrough: doneThrough)
            if var updated = detail {
                updated.stateFacts.workingSet = done ? "history" : "open"
                updated.stateFacts.doneAt = done ? ISO8601DateFormatter().string(from: Date()) : nil
                if done {
                    updated.stateFacts.unread = false
                }
                detail = updated
            }
            return true
        } catch {
            return false
        }
    }

    /// Optimistically mirrors the model/effort carried by an accepted Console
    /// send onto the local session detail so the composer chip stays synced
    /// before the server's next SSE/workspace refresh arrives.
    func applyAcceptedInputConfig(
        sessionId: String,
        includeModel: Bool,
        model: String?,
        includeEffort: Bool,
        effort: String?
    ) {
        guard var updated = detail, updated.id == sessionId, updated.sendsViaConsole else { return }
        if includeModel {
            updated.selectedModel = model
        }
        if includeEffort {
            updated.selectedEffort = effort
        }
        detail = updated
    }

    /// The answer error for this request, or nil when the error belongs to an
    /// earlier one.
    func pauseResponseError(for requestId: String) -> String? {
        pauseResponseErrorRequestId == requestId ? pauseResponseErrorMessage : nil
    }

    func respondToPauseRequest(
        sessionId: String,
        appState: AppState,
        pauseRequest: SessionPauseRequest,
        decision: String,
        answers: [String: [String]]?,
        content: String?,
        message: String?
    ) async -> Bool {
        setPauseResponseErrorRequestId(pauseRequest.id)
        guard let api = apiFactory(appState.serverURL) else {
            pauseResponseErrorMessage = "Invalid server URL"
            return false
        }
        isRespondingToPauseRequest = true
        pauseResponseErrorMessage = nil
        defer { isRespondingToPauseRequest = false }
        do {
            _ = try await api.respondToPauseRequest(
                sessionId: sessionId,
                pauseRequestId: pauseRequest.id,
                decision: decision,
                answers: answers,
                content: content,
                message: message
            )
            try? await askTranscript(api: api, sessionId: sessionId)
            return true
        } catch let LonghouseAPIError.structured(_, _, message) {
            pauseResponseErrorMessage = message.isEmpty ? "Failed to send answer." : message
            try? await askTranscript(api: api, sessionId: sessionId)
            return false
        } catch {
            pauseResponseErrorMessage = "Answer failed: \(error.localizedDescription)"
            try? await askTranscript(api: api, sessionId: sessionId)
            return false
        }
    }
}

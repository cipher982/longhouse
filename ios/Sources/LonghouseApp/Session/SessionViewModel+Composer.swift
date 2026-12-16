import Foundation
import SwiftUI

extension SessionViewModel {
    func sendResult(
        text: String,
        sessionId: String,
        appState: AppState,
        intent: String = "auto",
        model: String? = nil,
        effort: String? = nil,
        attachments: [ComposerAttachment] = [],
        replacingClientRequestId: String? = nil
    ) async -> SessionInputSendResult {
        let clientRequestId = "ios-\(UUID().uuidString)"
        let serverURL = TranscriptSnapshot.normalizedServerURL(appState.serverURL)
        let authGeneration = SharedAuthStore.authGeneration(for: serverURL)
        let normalizedModel: String? = {
            guard let model else { return nil }
            let value = model.trimmingCharacters(in: .whitespacesAndNewlines)
            return value.isEmpty ? nil : value
        }()
        let normalizedEffort: String? = {
            guard let effort else { return nil }
            let value = effort.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
            return value.isEmpty ? nil : value
        }()
        let pending = PendingInputIntent(
            clientRequestId: clientRequestId,
            serverURL: serverURL,
            authGeneration: authGeneration,
            sessionId: sessionId,
            text: text,
            intent: intent,
            model: normalizedModel,
            effort: normalizedEffort,
            attachments: attachments.map {
                PendingInputIntent.Attachment(
                    id: $0.id,
                    filename: $0.filename,
                    data: $0.data,
                    mimeType: $0.mimeType
                )
            },
            createdAt: Date()
        )
        // This synchronous atomic write is deliberately before even URL
        // construction. A process kill or transport failure can therefore
        // never lose the bytes needed to reconcile or explicitly retry.
        guard pendingInputStore.save(pending) else {
            return .persistenceFailed
        }
        if let replacingClientRequestId {
            if turnEndedDraft?.clientRequestId == replacingClientRequestId {
                turnEndedDraft = nil
            }
            // The replacement is durable before the old operation is removed.
            // A crash between these writes leaves both records recoverable.
            pendingInputStore.remove(
                serverURL: serverURL,
                sessionId: sessionId,
                authGeneration: authGeneration,
                clientRequestId: replacingClientRequestId
            )
            submittedInputs.removeAll { $0.clientRequestId == replacingClientRequestId }
        }
        submittedInputs.append(
            SubmittedInput(
                id: clientRequestId,
                clientRequestId: clientRequestId,
                text: text,
                intent: intent,
                attachmentSummaries: attachments.map(SubmittedInputAttachmentSummary.init),
                phase: .submitting,
                serverInputId: nil,
                lastError: nil,
                createdAt: pending.createdAt
            )
        )
        return await dispatchPendingInput(pending, sessionId: sessionId, appState: appState)
    }

    /// Explicit retry of an unconfirmed operation. It reloads the original
    /// bytes and keeps the same identity; no fresh UUID is ever allocated.
    func retryPendingInput(
        clientRequestId: String,
        sessionId: String,
        appState: AppState
    ) async -> Bool {
        guard !isSending else { return false }
        let serverURL = TranscriptSnapshot.normalizedServerURL(appState.serverURL)
        let authGeneration = SharedAuthStore.authGeneration(for: serverURL)
        guard let pending = pendingInputStore.load(
            serverURL: serverURL,
            sessionId: sessionId,
            authGeneration: authGeneration
        ).first(where: { $0.clientRequestId == clientRequestId && !$0.isDeliveryConfirmed })
        else {
            return false
        }

        let current = submittedInputs.first { $0.clientRequestId == clientRequestId }
        updateSubmittedInput(
            clientRequestId,
            phase: .submitting,
            serverInputId: current?.serverInputId,
            liveInputId: current?.liveInputId,
            turnId: current?.turnId,
            runId: current?.runId,
            turnStartedAt: current?.turnStartedAt,
            turnTranscriptStartedAt: current?.turnTranscriptStartedAt,
            deliveryStatus: current?.deliveryStatus,
            lastError: nil
        )
        lastSendOutcome = nil
        errorMessage = nil
        refreshErrorMessage = nil
        let result = await dispatchPendingInput(pending, sessionId: sessionId, appState: appState)
        return result.isSuccessfulHandoff

    }
    /// Retry from a transcript row. A send that never reached Longhouse
    /// re-sends under its own id; a failed send the provider never read (a
    /// signed-out agent, a launch failure) goes out again as a new request,
    /// because the server answers its old id with the stored failure.
    func retrySubmittedInput(
        clientRequestId: String,
        sessionId: String,
        appState: AppState
    ) async -> Bool {
        guard let row = submittedInputs.first(where: { $0.clientRequestId == clientRequestId }) else { return false }
        guard row.phase == .failed else {
            return await retryPendingInput(clientRequestId: clientRequestId, sessionId: sessionId, appState: appState)
        }
        guard row.canRetryAsFreshSend,
              !isSending,
              let pending = pendingInput(clientRequestId: clientRequestId, sessionId: sessionId, appState: appState)
        else { return false }
        lastSendOutcome = nil
        errorMessage = nil
        refreshErrorMessage = nil
        let result = await sendResult(
            text: pending.text,
            sessionId: sessionId,
            appState: appState,
            intent: pending.intent == "steer" ? "auto" : pending.intent,
            model: pending.model,
            attachments: pending.composerAttachments(),
            replacingClientRequestId: clientRequestId
        )
        return result.isSuccessfulHandoff
    }

    func pendingInput(
        clientRequestId: String,
        sessionId: String,
        appState: AppState
    ) -> PendingInputIntent? {
        let serverURL = TranscriptSnapshot.normalizedServerURL(appState.serverURL)
        let authGeneration = SharedAuthStore.authGeneration(for: serverURL)
        return pendingInputStore.load(
            serverURL: serverURL,
            sessionId: sessionId,
            authGeneration: authGeneration
        ).first { $0.clientRequestId == clientRequestId && !$0.isDeliveryConfirmed }
    }

    /// Discard is explicit: only this action releases retained bytes for a
    /// rejected/failed/cancelled operation. Hide on a no-answer row is the
    /// same local dismissal; the transcript still shows a late echo.
    func discardPendingInput(
        clientRequestId: String,
        sessionId: String,
        appState: AppState
    ) {
        guard let pending = pendingInput(
            clientRequestId: clientRequestId,
            sessionId: sessionId,
            appState: appState
        ) else { return }
        pendingInputStore.remove(pending)
        submittedInputs.removeAll { $0.clientRequestId == clientRequestId }
    }

    func restorePendingInputs(_ intents: [PendingInputIntent]) {
        submittedInputs.append(contentsOf: intents.map { intent in
            SubmittedInput(
                id: intent.clientRequestId,
                clientRequestId: intent.clientRequestId,
                text: intent.text,
                intent: intent.intent,
                attachmentSummaries: intent.displayAttachmentSummaries.map(SubmittedInputAttachmentSummary.init),
                phase: intent.isDeliveryConfirmed ? .sent : .submitting,
                serverInputId: nil,
                lastError: nil,
                createdAt: intent.createdAt
            )
        })
    }

    func reconcilePendingInputs(
        _ intents: [PendingInputIntent],
        sessionId: String,
        appState: AppState,
        authGeneration: String
    ) async {
        guard activeSessionId == sessionId,
              activeServerURL == TranscriptSnapshot.normalizedServerURL(appState.serverURL),
              SharedAuthStore.authGeneration(for: activeServerURL ?? "") == authGeneration,
              let api = apiFactory(appState.serverURL)
        else { return }
        for intent in intents {
            guard !Task.isCancelled else { return }
            do {
                guard let receipt = try await api.sessionInputReceipt(
                    id: sessionId,
                    clientRequestId: intent.clientRequestId
                ) else {
                    // No record and no POST left to make: it never reached
                    // Longhouse, so Retry with the same id is safe.
                    if !isSendInFlight(intent.clientRequestId),
                       submittedInputs.first(where: { $0.clientRequestId == intent.clientRequestId })?.phase == .submitting {
                        updateSubmittedInput(intent.clientRequestId, phase: .notSent, serverInputId: nil, lastError: nil)
                    }
                    continue
                }
                // A receipt linked to its durable transcript event is in the
                // transcript, so it was delivered whatever its Console turn
                // says (active, stale, failed, or cancelled). Parity with
                // web's `inTranscript(receipt)`.
                if let eventId = receipt.eventId,
                   intent.isDeliveryConfirmed || receipt.disposition == .accepted {
                    reconcileLinkedPendingInput(intent: intent, receipt: receipt, eventId: eventId)
                    continue
                }
                if intent.isDeliveryConfirmed {
                    updateSubmittedInput(
                        intent.clientRequestId,
                        phase: .sent,
                        serverInputId: receipt.inputId,
                        liveInputId: receipt.liveInputId,
                        turnId: receipt.turn?.turnId,
                        runId: receipt.turn?.runId,
                        turnStartedAt: receipt.turn?.placementStartedAt.flatMap(LonghouseDateParser.parse),
                        turnTranscriptStartedAt: receipt.turn?.transcriptStartedAt.flatMap(LonghouseDateParser.parse),
                        deliveryStatus: receipt.deliveryStatus,
                        lastError: nil
                    )
                    continue
                }
                switch receipt.disposition {
                case .accepted:
                    let terminalStatus = receipt.deliveryStatus?.lowercased()
                    let turnState = receipt.turn?.state.lowercased()
                    // A delivered input whose Console turn was then stopped
                    // reached the provider: it is sent, not failed.
                    let stoppedAfterDelivery = terminalStatus == "delivered"
                        && (turnState == "cancelled" || turnState == "canceled")
                    let terminalSuccess: Bool = {
                        if stoppedAfterDelivery { return true }
                        if receipt.turn != nil {
                            return turnState == "completed"
                        }
                        return terminalStatus == "delivered" || terminalStatus == "sent"
                    }()
                    // The server's verdict after waiting for an echo; a later
                    // echo still settles it as delivered.
                    let noAnswer = terminalStatus == "failed" && Self.isNoAnswerError(receipt.errorCode ?? receipt.error)
                    let cancelled = !stoppedAfterDelivery
                        && (terminalStatus == "cancelled" || turnState == "cancelled")
                    let terminalFailure = cancelled || (
                        !noAnswer && (terminalStatus == "failed" || turnState == "failed")
                    )
                    let currentTurnIsFresh = receipt.turn?.isFresh == true
                    let queued = (turnState == "queued" && currentTurnIsFresh)
                        || (turnState == nil && terminalStatus == "queued")
                    let workingConsole =
                        currentTurnIsFresh && Self.workingConsoleTurnStates.contains(turnState ?? "")
                    // Delivering, a stale Console turn, or anything else
                    // unsettled stays pending and keeps polling.
                    let phase: SubmittedInputPhase = {
                        if terminalSuccess { return .sent }
                        if workingConsole { return .working }
                        if queued { return .queued }
                        if noAnswer { return .noAnswer }
                        if terminalFailure { return .failed }
                        return .submitting
                    }()
                    if terminalSuccess, !intent.isDeliveryConfirmed {
                        _ = pendingInputStore.save(intent.confirmedReceiptSummary())
                    }
                    let lastError: String?
                    if cancelled {
                        lastError = "This input was cancelled before completion."
                    } else if noAnswer {
                        lastError = receipt.displayError
                    } else if terminalFailure {
                        lastError = receipt.displayError ?? "The turn did not complete."
                    } else {
                        lastError = nil
                    }
                    updateSubmittedInput(
                        intent.clientRequestId,
                        phase: phase,
                        serverInputId: receipt.inputId,
                        liveInputId: receipt.liveInputId,
                        turnId: receipt.turn?.turnId,
                        runId: receipt.turn?.runId,
                        turnStartedAt: receipt.turn?.placementStartedAt.flatMap(LonghouseDateParser.parse),
                        turnTranscriptStartedAt: receipt.turn?.transcriptStartedAt.flatMap(LonghouseDateParser.parse),
                        deliveryStatus: receipt.deliveryStatus,
                        appliedIntent: receipt.intent,
                        lastError: lastError,
                        retryable: !cancelled && receipt.retryable
                    )
                case .rejected:
                    // Failed/cancelled payloads remain editable until the user
                    // replaces them with a newly persisted operation or discards.
                    updateSubmittedInput(
                        intent.clientRequestId,
                        phase: .failed,
                        serverInputId: receipt.inputId,
                        liveInputId: receipt.liveInputId,
                        turnId: receipt.turn?.turnId,
                        runId: receipt.turn?.runId,
                        turnStartedAt: receipt.turn?.placementStartedAt.flatMap(LonghouseDateParser.parse),
                        turnTranscriptStartedAt: receipt.turn?.transcriptStartedAt.flatMap(LonghouseDateParser.parse),
                        deliveryStatus: receipt.deliveryStatus,
                        lastError: receipt.displayError ?? "The server rejected this input.",
                        retryable: receipt.retryable
                    )
                case .unknown:
                    // Still pending; the next poll asks again.
                    break
                }
            } catch {
                // A failed receipt fetch adds no evidence and cannot erase a
                // newer accepted turn.
            }
        }
    }

    /// Automatic retries for transport failures, draining responses and K1
    /// refusals reuse the original request ID so server idempotency bounds
    /// duplicate delivery across restarts. They only get the POST to
    /// Longhouse; receipt polling owns everything after. Web uses the same
    /// schedule (AUTO_RETRY_DELAYS_MS and autoRetryDelayMs in
    /// web/src/features/session/chat/inputOutboxStorage.ts).
    nonisolated private static let automaticResendDelays: [Duration] = [
        .seconds(1), .seconds(2), .seconds(4), .seconds(8), .seconds(15),
    ]
    /// Past that ladder (about 30 s) a send Longhouse itself keeps answering
    /// "wait" (a draining or restarting runtime, a busy catalog, a 503 it
    /// marked retryable, a receipt it could not confirm) keeps re-sending every
    /// 15 s, about three minutes in all. A catalog that was busy after a deploy
    /// took one to five minutes to catch up (david010, 2026-12-08 and 12-09);
    /// stopping at 30 s left the row for a receipt read that found nothing and
    /// a Retry button. A dropped network keeps the 30 s ladder: that row stays
    /// "Sending" until a receipt read can answer.
    nonisolated private static let automaticResendWaitDelay: Duration = .seconds(15)
    nonisolated private static let automaticResendWaitAttempts = 10

    /// Delay before automatic re-send number `attempt` (0 first), or nil when
    /// the app stops re-sending. `serverSaidWait` is true when Longhouse
    /// answered (as opposed to a dropped network).
    nonisolated static func automaticResendDelay(attempt: Int, serverSaidWait: Bool) -> Duration? {
        guard attempt >= 0 else { return nil }
        if attempt < automaticResendDelays.count { return automaticResendDelays[attempt] }
        guard serverSaidWait, attempt < automaticResendDelays.count + automaticResendWaitAttempts else { return nil }
        return automaticResendWaitDelay
    }

    /// Send-path codes that mean "not now, send it again under the same
    /// request ID": a deploy's drain or restart, a catalog that is busy or
    /// still opening (backpressure.py RETRYABLE_CATALOG_CODES), and
    /// input_receipt_unknown, which tells the sender to re-send and promises it
    /// will not be sent twice. A send in flight when a deploy's drain began got
    /// input_receipt_unknown; parking it for a receipt read that found nothing
    /// turned it into "Not sent" with Retry. Web: isTransientSendFailure.
    nonisolated static func isSendWaitCode(_ code: String?) -> Bool {
        switch code?.lowercased() {
        case "runtime_draining",
             "runtime_restarting",
             "catalog_unavailable",
             "storage_lane_busy",
             "resource_exhausted",
             "deadline_exceeded",
             "admission_closed",
             "input_receipt_unknown":
            return true
        default:
            return false
        }
    }

    static let reconnectingDetail = "reconnecting to Longhouse"

    private func canRetrySameRequest(_ error: Error) -> Bool {
        switch error {
        case let apiError as LonghouseAPIError:
            switch apiError {
            case .structured(_, _, _):
                return Self.isSendWaitCode(apiError.structuredCode)
            case .runtimeRestarting:
                return true
            case .upstreamFailed, .serviceUnavailable:
                return true
            default:
                return false
            }
        case let urlError as URLError:
            return [.notConnectedToInternet, .networkConnectionLost, .timedOut,
                    .cannotConnectToHost, .cannotFindHost, .dnsLookupFailed].contains(urlError.code)
        default:
            return false
        }
    }

    private func scheduleAutomaticResend(
        _ pending: PendingInputIntent,
        sessionId: String,
        appState: AppState,
        attempt: Int,
        serverSaidWait: Bool,
        retryAfter: Int? = nil
    ) -> Bool {
        guard let scheduled = Self.automaticResendDelay(attempt: attempt, serverSaidWait: serverSaidWait) else {
            return false
        }
        let delay = max(scheduled, .seconds(Int64(retryAfter ?? 0)))
        updateSubmittedInput(
            pending.clientRequestId,
            phase: .submitting,
            serverInputId: nil,
            lastError: Self.reconnectingDetail
        )
        Task { [weak self] in
            try? await Task.sleep(for: delay)
            guard let self else { return }
            self.clearSendInFlight(pending.clientRequestId)
            guard self.submittedInputs.first(where: {
                      $0.clientRequestId == pending.clientRequestId
                  })?.phase == .submitting,
                  let current = self.pendingInput(
                      clientRequestId: pending.clientRequestId,
                      sessionId: sessionId,
                      appState: appState
                  )
            else { return }
            _ = await self.dispatchPendingInput(
                current,
                sessionId: sessionId,
                appState: appState,
                automaticResendAttempt: attempt + 1
            )
        }
        return true
    }

    private func dispatchPendingInput(
        _ pending: PendingInputIntent,
        sessionId: String,
        appState: AppState,
        automaticResendAttempt: Int = 0
    ) async -> SessionInputSendResult {
        guard let api = apiFactory(appState.serverURL) else {
            updateSubmittedInput(
                pending.clientRequestId,
                phase: .notSent,
                serverInputId: nil,
                lastError: "The Longhouse server URL is invalid."
            )
            return .unknown
        }
        isSending = true
        markSendInFlight(pending.clientRequestId)
        let journey = ClientJourney(.send, host: appState.serverURL)
        // A scheduled resend keeps the send in flight until it wakes.
        var resendScheduled = false
        defer {
            isSending = false
            if !resendScheduled { clearSendInFlight(pending.clientRequestId) }
        }
        do {
            let response: SessionInputResponse
            if pending.attachments.isEmpty {
                response = try await api.sendInput(
                    id: sessionId,
                    text: pending.text,
                    intent: pending.intent,
                    clientRequestId: pending.clientRequestId,
                    model: pending.model,
                    effort: pending.effort
                )
            } else {
                response = try await api.sendInputMultipart(
                    id: sessionId,
                    text: pending.text,
                    intent: pending.intent,
                    attachments: pending.composerAttachments(),
                    clientRequestId: pending.clientRequestId,
                    model: pending.model,
                    effort: pending.effort
                )
            }
            guard response.clientRequestId == nil
                || response.clientRequestId == pending.clientRequestId
            else {
                throw LonghouseAPIError.unexpectedResponse(
                    "Longhouse returned a different operation identity."
                )
            }
            if let command = response.command,
               let index = submittedInputs.firstIndex(where: { $0.clientRequestId == pending.clientRequestId }) {
                submittedInputs[index].commandReply = command
            }
            let turnState = response.turn?.state.lowercased()
            lastSendOutcome = {
                guard response.disposition == .accepted else { return nil }
                guard let turnState else { return response.outcome }
                switch turnState {
                case "queued":
                    return response.turn?.isFresh == true ? .queued : nil
                case "completed":
                    return .sent
                case "starting", "active", "draining", "failed", "cancelled", "canceled":
                    return nil
                default:
                    return response.outcome
                }
            }()
            let ownClientRequestIds = Set(submittedInputs.map(\.clientRequestId))
            queuedElsewhereCount = response.queuedElsewhereCount(excluding: ownClientRequestIds)
            queuedInputCount = Self.queuedLineTotal(
                (response.pendingInputCount, queuedElsewhereCount),
                isConsole: detail?.sendsViaConsole == true
            )
            failedInputCount = response.visibleFailedInputCount(ownClientRequestIds: ownClientRequestIds)
            switch response.disposition {
            case .unknown:
                updateSubmittedInput(
                    pending.clientRequestId,
                    phase: .submitting,
                    serverInputId: response.inputId,
                    liveInputId: response.liveInputId,
                    turnId: response.turn?.turnId,
                    runId: response.turn?.runId,
                    turnStartedAt: response.turn?.placementStartedAt.flatMap(LonghouseDateParser.parse),
                    turnTranscriptStartedAt: response.turn?.transcriptStartedAt.flatMap(LonghouseDateParser.parse),
                    deliveryStatus: response.deliveryStatus,
                    lastError: nil
                )
                return .unknown
            case .rejected:
                updateSubmittedInput(
                    pending.clientRequestId,
                    phase: .failed,
                    serverInputId: response.inputId,
                    liveInputId: response.liveInputId,
                    turnId: response.turn?.turnId,
                    runId: response.turn?.runId,
                    turnStartedAt: response.turn?.placementStartedAt.flatMap(LonghouseDateParser.parse),
                    turnTranscriptStartedAt: response.turn?.transcriptStartedAt.flatMap(LonghouseDateParser.parse),
                    deliveryStatus: response.deliveryStatus,
                    lastError: "The server rejected this input."
                )
                return .rejected
            case .accepted:
                let acceptedTurnState = response.turn?.state.lowercased()
                let terminalFailure = acceptedTurnState.map {
                    ["failed", "cancelled", "canceled"].contains($0)
                } == true || (response.turn == nil && response.deliveryStatus.map {
                    ["failed", "cancelled", "canceled"].contains($0)
                } == true)
                let helmDelivered = response.turn == nil
                    && (
                        response.outcome == .sent
                        || response.deliveryStatus?.lowercased() == "delivered"
                        || response.deliveryStatus?.lowercased() == "sent"
                    )
                let terminalSuccess = helmDelivered || acceptedTurnState == "completed"
                let currentTurnIsFresh = response.turn?.isFresh == true
                let workingConsole =
                    currentTurnIsFresh && Self.workingConsoleTurnStates.contains(acceptedTurnState ?? "")
                let queued = (acceptedTurnState == "queued" && currentTurnIsFresh)
                    || (
                        acceptedTurnState == nil
                            && (
                                response.outcome == .queued
                                || response.deliveryStatus?.lowercased() == "queued"
                            )
                    )
                let phase: SubmittedInputPhase = {
                    if terminalFailure { return .failed }
                    if terminalSuccess { return .sent }
                    if workingConsole { return .working }
                    if queued { return .queued }
                    return .submitting
                }()
                if terminalSuccess {
                    _ = pendingInputStore.save(pending.confirmedReceiptSummary())
                }
                updateSubmittedInput(
                    pending.clientRequestId,
                    phase: phase,
                    serverInputId: response.inputId,
                    liveInputId: response.liveInputId,
                    turnId: response.turn?.turnId,
                    runId: response.turn?.runId,
                    turnStartedAt: response.turn?.placementStartedAt.flatMap(LonghouseDateParser.parse),
                    turnTranscriptStartedAt: response.turn?.transcriptStartedAt.flatMap(LonghouseDateParser.parse),
                    deliveryStatus: response.deliveryStatus,
                    appliedIntent: response.intent.rawValue,
                    lastError: terminalFailure ? "The turn did not complete." : nil
                )
            }
            Task { [weak self] in
                guard let self else { return }
                try? await self.refreshTail(api: api, sessionId: sessionId, allowFailure: true)
            }
            observeHostServingEvidence(sessionId: sessionId)
            journey?.finish(response.disposition == .accepted ? .ok : .failed)
            switch response.disposition {
            case .accepted:
                if let turnState {
                    return turnState == "queued" && response.turn?.isFresh == true ? .queued : .accepted
                }
                return response.outcome == .queued ? .queued : .accepted
            case .rejected:
                return .rejected
            case .unknown:
                return .unknown
            }
        } catch let inputError as SessionInputOperationError {
            journey?.fail(inputError)
            if pending.intent == "steer", inputError.errorCode == "turn_ended" {
                let reason = inputError.message.isEmpty
                    ? "Active turn ended before your update arrived."
                    : inputError.message
                updateSubmittedInput(
                    pending.clientRequestId,
                    phase: .needsUserDecision,
                    serverInputId: inputError.inputId,
                    liveInputId: inputError.liveInputId,
                    turnId: inputError.turn?.turnId,
                    runId: inputError.turn?.runId,
                    turnStartedAt: inputError.turn?.placementStartedAt.flatMap(LonghouseDateParser.parse),
                    turnTranscriptStartedAt: inputError.turn?.transcriptStartedAt.flatMap(LonghouseDateParser.parse),
                    deliveryStatus: inputError.deliveryStatus,
                    lastError: reason
                )
                turnEndedDraft = TurnEndedInput(
                    clientRequestId: pending.clientRequestId,
                    text: pending.text
                )
                errorMessage = nil
                return .rejected
            }
            if Self.isSendWaitCode(inputError.errorCode),
               inputError.inputId == nil, inputError.liveInputId == nil,
               scheduleAutomaticResend(
                   pending,
                   sessionId: sessionId,
                   appState: appState,
                   attempt: automaticResendAttempt,
                   serverSaidWait: true
               ) {
                resendScheduled = true
                errorMessage = nil
                return .unknown
            }
            let ambiguousDelivery = isUncertainDeliveryError(inputError.errorCode)
            let cancelled = ["cancelled", "canceled"].contains(
                inputError.deliveryStatus?.lowercased() ?? ""
            )
            let terminalFailure = cancelled || (
                !ambiguousDelivery
                    && inputError.deliveryStatus?.lowercased() == "failed"
            )
            let failed = cancelled
                || (!ambiguousDelivery && (inputError.disposition == .rejected || terminalFailure))
            updateSubmittedInput(
                pending.clientRequestId,
                phase: failed ? .failed : .submitting,
                serverInputId: inputError.inputId,
                liveInputId: inputError.liveInputId,
                turnId: inputError.turn?.turnId,
                runId: inputError.turn?.runId,
                turnStartedAt: inputError.turn?.placementStartedAt.flatMap(LonghouseDateParser.parse),
                turnTranscriptStartedAt: inputError.turn?.transcriptStartedAt.flatMap(LonghouseDateParser.parse),
                deliveryStatus: inputError.deliveryStatus,
                lastError: failed ? inputError.message : nil,
                retryable: !cancelled && inputError.retryable
            )
            if inputError.disposition == .unknown || ambiguousDelivery {
                return .unknown
            }
            if inputError.disposition == .accepted {
                return .accepted
            }
            errorMessage = "Could not send: \(inputError.message)"
            return .rejected
        } catch {
            journey?.fail(error)
            let runtimeRetryAfter: Int?
            if let runtimeError = error as? LonghouseAPIError,
               case .runtimeRestarting(let claim, let retryAfter) = runtimeError {
                observeRuntimeRestarting(claim)
                runtimeRetryAfter = retryAfter
            } else {
                runtimeRetryAfter = nil
            }
            if canRetrySameRequest(error),
               scheduleAutomaticResend(
                   pending,
                   sessionId: sessionId,
                   appState: appState,
                   attempt: automaticResendAttempt,
                   serverSaidWait: !(error is URLError),
                   retryAfter: runtimeRetryAfter
               ) {
                resendScheduled = true
                errorMessage = nil
                return .unknown
            }
            if canRetrySameRequest(error) || sendConfirmationMayHaveLanded(error) {
                // Resends are spent or the answer was ambiguous. The row stays
                // pending until an exact receipt fetch, made after this last
                // attempt, follows the server's record or finds none (Not sent).
                updateSubmittedInput(
                    pending.clientRequestId,
                    phase: .submitting,
                    serverInputId: nil,
                    lastError: nil
                )
                errorMessage = nil
                Task { [weak self] in
                    guard let self else { return }
                    let normalizedServerURL = TranscriptSnapshot.normalizedServerURL(appState.serverURL)
                    let authGeneration = SharedAuthStore.authGeneration(for: normalizedServerURL)
                    await self.reconcilePendingInputs(
                        [pending],
                        sessionId: sessionId,
                        appState: appState,
                        authGeneration: authGeneration
                    )
                    try? await self.refreshTail(api: api, sessionId: sessionId, allowFailure: true)
                }
                return .unknown
            }
            // A definitive rejection still retains its complete payload until
            // the user edits it into a newly persisted operation or discards it.
            let failureMessage = sendFailureMessage(for: error)
            updateSubmittedInput(
                pending.clientRequestId,
                phase: .failed,
                serverInputId: nil,
                lastError: failureMessage
            )
            errorMessage = "Could not send: \(failureMessage)"
            Task { [weak self] in
                guard let self else { return }
                try? await self.refreshTail(api: api, sessionId: sessionId, allowFailure: true)
            }
            return .rejected
        }
    }

    /// Replaces the exact rejected steer only after the follow-up operation
    /// has been durably persisted with a new request ID.
    func followUpInsteadOfSteer(
        clientRequestId: String,
        sessionId: String,
        appState: AppState
    ) async -> Bool {
        guard let decision = turnEndedDraft,
              decision.clientRequestId == clientRequestId,
              submittedInputs.contains(where: {
                  $0.clientRequestId == clientRequestId && $0.phase == .needsUserDecision
              }),
              let pending = pendingInput(
                  clientRequestId: clientRequestId,
                  sessionId: sessionId,
                  appState: appState
              ),
              pending.intent == "steer"
        else { return false }

        let result = await sendResult(
            text: pending.text,
            sessionId: sessionId,
            appState: appState,
            intent: SessionInputIntent.followUp.rawValue,
            model: pending.model,
            effort: pending.effort,
            attachments: pending.composerAttachments(),
            replacingClientRequestId: clientRequestId
        )
        return result.isSuccessfulHandoff
    }

    /// Re-read the queue line from the served receipts, so it follows the queue
    /// draining or expiring instead of keeping the count from the last send.
    func refreshQueuedIndicator() {
        guard let detail, let receipts = detail.inputReceipts else { return }
        let counts = QueuedInputIndicator.counts(
            receipts: receipts,
            ownClientRequestIds: Set(submittedInputs.map(\.clientRequestId)),
            ownQueuedClientRequestIds: Set(
                submittedInputs.filter { $0.phase == .queued && $0.turnId == nil }.map(\.clientRequestId)
            )
        )
        let total = Self.queuedLineTotal(counts, isConsole: detail.sendsViaConsole)
        if queuedInputCount != total { queuedInputCount = total }
        if queuedElsewhereCount != counts.elsewhere { queuedElsewhereCount = counts.elsewhere }
    }

    /// Served receipts move this phone's own waiting and running rows along:
    /// a send parked at the server goes on to delivering and delivered, and the
    /// receipt's intent is the one the server applied (`steer` when an `auto`
    /// entered a running turn). Only the row's label reads these two fields;
    /// the phase and every send decision stay where they are. A status only
    /// moves forward, so a detail fetched before a newer response cannot pull
    /// a delivered row back to waiting.
    func refreshSubmittedInputReceipts() {
        guard !submittedInputs.isEmpty,
              let receipts = detail?.inputReceipts, !receipts.isEmpty else { return }
        var served: [String: SessionInputReceipt] = [:]
        for receipt in receipts {
            guard let id = receipt.clientRequestId, served[id] == nil else { continue }
            served[id] = receipt
        }
        var next = submittedInputs
        var changed = false
        for index in next.indices {
            let input = next[index]
            guard input.phase == .queued || input.phase == .working || input.phase == .submitting,
                  let receipt = served[input.clientRequestId]
            else { continue }
            // Held for its machine to connect: the row names the machine.
            let waitingFor = receipt.waitingForMachine ? (detail?.targetMachineName ?? "your machine") : nil
            if input.waitingForMachine != waitingFor {
                next[index].waitingForMachine = waitingFor
                changed = true
            }
            if let turnStart = receipt.placementTurnStartedAt.flatMap(LonghouseDateParser.parse),
               input.turnStartedAt != turnStart {
                next[index].turnStartedAt = turnStart
                changed = true
            }
            if let transcriptStart = receipt.turnTranscriptStartedAt.flatMap(LonghouseDateParser.parse),
               input.turnTranscriptStartedAt != transcriptStart {
                next[index].turnTranscriptStartedAt = transcriptStart
                changed = true
            }
            guard input.phase == .queued || input.phase == .working,
                  let rank = Self.receiptProgressRank[receipt.status.lowercased()]
            else { continue }
            let currentRank = input.deliveryStatus.flatMap { Self.receiptProgressRank[$0.lowercased()] } ?? -1
            guard rank >= currentRank else { continue }
            if input.deliveryStatus != receipt.status {
                next[index].deliveryStatus = receipt.status
                changed = true
            }
            if input.appliedIntent != receipt.intent {
                next[index].appliedIntent = receipt.intent
                changed = true
            }
        }
        if changed { submittedInputs = next }
    }

    /// "Starting OMP on cube": a Console turn is starting its provider for one
    /// of this phone's sends, which the provider does not hold yet.
    /// "Starting OMP on cube" while a Console turn has a message its agent does
    /// not hold yet: this phone's own sends, and any other device's the server
    /// lists.
    var providerStartingLabel: String? {
        guard let detail,
              submittedInputs.contains(where: \.startsProvider)
                || (detail.inputReceipts ?? []).contains(where: \.startsProvider)
        else { return nil }
        let provider = SlashCommandSupport.providerDisplayName(detail.provider)
        guard let machine = detail.targetMachineName else { return "Starting \(provider)" }
        return "Starting \(provider) on \(machine)"
    }

    /// Receipt statuses a waiting or running row can move through, in order.
    /// Failure and cancellation stay with the send machinery that owns them.
    private static let receiptProgressRank: [String: Int] = [
        "queued": 0,
        "delivering": 1,
        "delivered": 2,
    ]

    /// Console shows each of this phone's queued turns as its own bubble, so its
    /// line counts only what another sender parked: that turn has no bubble here
    /// and was otherwise invisible until it started.
    static func queuedLineTotal(_ counts: (total: Int, elsewhere: Int), isConsole: Bool) -> Int {
        isConsole ? counts.elsewhere : counts.total
    }

    private func updateSubmittedInput(
        _ id: String,
        phase: SubmittedInputPhase,
        serverInputId: Int?,
        liveInputId: String? = nil,
        turnId: String? = nil,
        runId: String? = nil,
        turnStartedAt: Date? = nil,
        turnTranscriptStartedAt: Date? = nil,
        deliveryStatus: String? = nil,
        appliedIntent: String? = nil,
        linkedEventId: String? = nil,
        linkedEventAt: Date? = nil,
        lastError: String?,
        retryable: Bool = false
    ) {
        guard let index = submittedInputs.firstIndex(where: { $0.id == id }) else { return }
        submittedInputs[index].retryable = phase == .failed && retryable
        submittedInputs[index].phase = phase
        submittedInputs[index].serverInputId = serverInputId
        if let liveInputId { submittedInputs[index].liveInputId = liveInputId }
        if let turnId { submittedInputs[index].turnId = turnId }
        if let runId { submittedInputs[index].runId = runId }
        if let turnStartedAt { submittedInputs[index].turnStartedAt = turnStartedAt }
        if let turnTranscriptStartedAt { submittedInputs[index].turnTranscriptStartedAt = turnTranscriptStartedAt }
        if let deliveryStatus { submittedInputs[index].deliveryStatus = deliveryStatus }
        if let appliedIntent { submittedInputs[index].appliedIntent = appliedIntent }
        if let linkedEventId { submittedInputs[index].linkedEventId = linkedEventId }
        if let linkedEventAt { submittedInputs[index].linkedEventAt = linkedEventAt }
        submittedInputs[index].lastError = lastError
    }

    private func reconcileLinkedPendingInput(
        intent: PendingInputIntent,
        receipt: SessionInputReceiptState,
        eventId: String
    ) {
        let linkedAt = (receipt.eventAt ?? receipt.createdAt).flatMap(LonghouseDateParser.parse) ?? intent.createdAt
        if UnrecordedInputs.linkedEventShown(
            eventId: eventId,
            at: linkedAt,
            loaded: LoadedTranscript(events: lastWorkspaceEvents)
        ) {
            pendingInputStore.remove(intent)
            submittedInputs.removeAll { $0.clientRequestId == intent.clientRequestId }
            return
        }
        if !intent.isDeliveryConfirmed {
            _ = pendingInputStore.save(intent.confirmedReceiptSummary())
        }
        updateSubmittedInput(
            intent.clientRequestId,
            phase: .sent,
            serverInputId: receipt.inputId,
            liveInputId: receipt.liveInputId,
            turnId: receipt.turn?.turnId,
            runId: receipt.turn?.runId,
            turnStartedAt: receipt.turn?.placementStartedAt.flatMap(LonghouseDateParser.parse),
            turnTranscriptStartedAt: receipt.turn?.transcriptStartedAt.flatMap(LonghouseDateParser.parse),
            deliveryStatus: receipt.deliveryStatus,
            linkedEventId: eventId,
            linkedEventAt: linkedAt,
            lastError: nil
        )
    }

    func reconcileSubmittedInputs(with events: [SessionEvent]) {
        guard !submittedInputs.isEmpty else { return }
        let pendingBefore = submittedInputs.count
        let resolved = Self.resolvedSubmittedInputIds(
            submittedInputs: submittedInputs,
            events: events,
            receipts: detail?.inputReceipts ?? []
        )
        if !resolved.isEmpty {
            if let activeServerURL, let activeSessionId {
                let authGeneration = SharedAuthStore.authGeneration(for: activeServerURL)
                for id in resolved {
                    pendingInputStore.remove(
                        serverURL: activeServerURL,
                        sessionId: activeSessionId,
                        authGeneration: authGeneration,
                        clientRequestId: id
                    )
                }
            }
            submittedInputs.removeAll { resolved.contains($0.id) }
        }
        let userEvents = events.filter { $0.role == "user" && $0.isHeadBranch }
        let newestUserEvent = userEvents.last.map { "\($0.timestamp) origin=\($0.inputOrigin != nil) text_chars=\($0.contentText?.count ?? -1)" } ?? "none"
        let pendingSummary = submittedInputs
            .map { "\($0.phase):\(Int(Date().timeIntervalSince($0.createdAt)))s:\($0.text.count)ch" }
            .joined(separator: ",")
        let linkedReceipts = (detail?.inputReceipts ?? []).filter { $0.eventId != nil }.count
        openWaterfall?.mark(
            "reconcile_inputs",
            "before=\(pendingBefore) after=\(submittedInputs.count) events=\(events.count) user_events=\(userEvents.count) linked_receipts=\(linkedReceipts) newest_user=\(newestUserEvent) pending=[\(pendingSummary)]"
        )
    }

    /// An optimistic send row is resolved by its served receipt. The server
    /// links each delivered receipt to the durable user event it became at
    /// ingest and stamps that row with the send's request id, so the receipt
    /// says the echo exists even when a long turn has already pushed that
    /// event out of the loaded tail (`UnrecordedInputs.transcriptShows`). A
    /// loaded event stamped with the same origin is the same fact seen from the
    /// page. Text never decides: the server's linker owns that. A settled
    /// receipt with no row hands the row over to the served receipt.
    static func resolvedSubmittedInputIds(
        submittedInputs: [SubmittedInput],
        events: [SessionEvent],
        receipts: [SessionInputReceipt]
    ) -> Set<String> {
        let loaded = LoadedTranscript(events: events)
        let linkedRequestIds = Set(receipts.compactMap { receipt -> String? in
            guard let id = receipt.clientRequestId,
                  UnrecordedInputs.transcriptShows(receipt, loaded: loaded)
            else { return nil }
            return id
        })
        // Delivered and settled, with no transcript row: the served receipt now
        // owns the row for every client (UnrecordedInputs.placedInputs), so
        // this phone's own row hands over to it.
        let settledRequestIds = Set(receipts.compactMap { receipt -> String? in
            guard receipt.eventId == nil,
                  receipt.createdAt.flatMap(LonghouseDateParser.parse) != nil,
                  UnrecordedInputs.isSettledDelivery(receipt),
                  !UnrecordedInputs.failedBeforeRecorded(receipt)
            else { return nil }
            return receipt.clientRequestId
        })
        var resolved = Set<String>()
        for input in submittedInputs {
            guard input.phase == .sent
                || input.phase == .queued
                || input.phase == .submitting
                || input.phase == .working
                || input.phase == .noAnswer
                || input.phase == .notSent
            else { continue }
            // A queued Console turn has not started, so it keeps its row until
            // it runs. Once a turn is running, sent, pending, or without an
            // answer or receipt, a linked echo in or behind the loaded
            // transcript supersedes the row: the echo is proof it arrived.
            if input.turnId != nil && input.phase == .queued { continue }
            if linkedRequestIds.contains(input.clientRequestId) {
                resolved.insert(input.id)
                continue
            }
            if let linkedEventId = input.linkedEventId,
               UnrecordedInputs.linkedEventShown(
                   eventId: linkedEventId,
                   at: input.linkedEventAt ?? input.createdAt,
                   loaded: loaded
               ) {
                resolved.insert(input.id)
                continue
            }
            if input.phase == .sent, settledRequestIds.contains(input.clientRequestId) {
                resolved.insert(input.id)
                continue
            }
            let echoed = events.contains { event in
                guard event.role == "user", event.isHeadBranch, let origin = event.inputOrigin else { return false }
                if let serverInputId = input.serverInputId, origin.sessionInputId == serverInputId { return true }
                return origin.clientRequestId == input.clientRequestId
            }
            if echoed { resolved.insert(input.id) }
        }
        return resolved
    }

    /// The reason under a definite failure. Errors that may have landed
    /// never get here: their row stays pending until the receipt answers.
    private func sendFailureMessage(for error: Error) -> String {
        switch error {
        case LonghouseAPIError.httpRejected(_, let message):
            return message
        case LonghouseAPIError.structured(_, _, let message):
            return message.isEmpty ? "Longhouse couldn't send this message." : message
        default:
            return error.localizedDescription
        }
    }

    private func isUncertainDeliveryError(_ value: String?) -> Bool {
        guard let value else { return false }
        let code = value
            .split(separator: ":", maxSplits: 1)
            .first
            .map(String.init)?
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .lowercased() ?? ""
        switch code {
        case "delivery_unknown",
             "provider_unknown",
             "provider_delivery_unknown",
             "input_receipt_unknown",
             "input_dispatch_in_flight",
             "runtime_draining":
            return true
        default:
            return false
        }
    }

    /// A failed receipt with one of these codes is the server's "no answer"
    /// verdict (session_chat.py `_UNKNOWN_DELIVERY_CODES`), not a failure.
    nonisolated static func isNoAnswerError(_ value: String?) -> Bool {
        guard let value else { return false }
        let code = value.split(separator: ":", maxSplits: 1).first
            .map { $0.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() }
        return ["delivery_unknown", "provider_unknown", "provider_delivery_unknown"].contains(code ?? "")
    }

    private func sendConfirmationMayHaveLanded(_ error: Error) -> Bool {
        switch error {
        case let apiError as LonghouseAPIError:
            switch apiError {
            case .structured(_, _, _):
                return apiError.isRuntimeDraining || apiError.isProviderDeliveryUnknown
            case .upstreamFailed,
                 .requestFailed,
                 .unexpectedResponse,
                 .serviceUnavailable:
                return true
            case .notAuthenticated, .conflict, .httpRejected(_, _), .runtimeRestarting:
                return false
            }
        case is DecodingError:
            return true
        case let urlError as URLError:
            switch urlError.code {
            case .notConnectedToInternet,
                 .networkConnectionLost,
                 .timedOut,
                 .cannotConnectToHost,
                 .cannotFindHost,
                 .dnsLookupFailed:
                return true
            default:
                return false
            }
        default:
            return false
        }
    }
}

import Foundation

private func compactSessionText(_ value: String?) -> String? {
    guard let value else { return nil }
    let compact = value
        .trimmingCharacters(in: .whitespacesAndNewlines)
        .split(whereSeparator: \.isWhitespace)
        .joined(separator: " ")
    return compact.isEmpty ? nil : compact
}

private func timelineCardTitle(for session: APISessionResponse) -> String {
    // The server resolves one sanitized, frozen headline (timeline_title,
    // always non-empty) so iOS, web and the widget render identical text and
    // the row stays stable as the live summary drifts. No client ladder.
    compactSessionText(session.timelineTitle) ?? "Untitled session"
}

extension APISessionCapabilitiesResponse {
    var sessionCapabilities: SessionCapabilities {
        SessionCapabilities(
            canFollowUp: canFollowUp,
            canSteerActiveTurn: canSteerActiveTurn,
            defaultInputIntent: defaultInputIntent,
            composerPlaceholder: composerPlaceholder,
            targetMachineName: targetMachineName,
            targetMachineOnline: targetMachineOnline,
            continuationEscalatesApproval: continuationEscalatesApproval,
            composerDisabledReason: composerDisabledReason,
            attachImages: attachImages
        )
    }
}

private extension APISessionDelegationTaskResponse {
    var sessionDelegationTask: SessionDelegationTask {
        SessionDelegationTask(
            id: id,
            kind: kind,
            status: status,
            description: description,
            firstObservedAt: firstObservedAt,
            startedAt: startedAt,
            lastActivityAt: lastActivityAt,
            sessionId: sessionId,
            userMessages: userMessages,
            assistantMessages: assistantMessages,
            toolCalls: toolCalls,
            registeredAt: registeredAt,
            nativeProgress: nativeProgress.map {
                SessionDelegationProgress(
                    observedAt: $0.observedAt,
                    status: $0.status,
                    currentTool: $0.currentTool,
                    lastIntent: $0.lastIntent,
                    toolCount: $0.toolCount,
                    requests: $0.requests,
                    tokens: $0.tokens,
                    contextTokens: $0.contextTokens,
                    contextWindow: $0.contextWindow,
                    durationMs: $0.durationMs,
                    stepLabel: $0.stepLabel
                )
            },
            endedAt: endedAt,
            agentType: agentType,
            model: model,
            isFork: isFork ?? false,
            parentAgentId: parentAgentId,
            spawnDepth: spawnDepth
        )
    }
}

private extension APISessionDelegationFacts {
    var sessionDelegationFacts: SessionDelegationFacts {
        SessionDelegationFacts(
            state: state ?? "unknown",
            count: count,
            kinds: kinds,
            source: source,
            observedAt: observedAt,
            validUntil: validUntil,
            items: items?.map(\.sessionDelegationTask),
            recentItems: recentItems?.map(\.sessionDelegationTask),
            summary: summary
        )
    }
}

private extension APISessionActionAvailability {
    var sessionStateAction: SessionStateAction {
        SessionStateAction(state: state, reason: reason)
    }
}

private extension APISessionPresentationLabel {
    var sessionStateLabel: SessionStateLabel {
        SessionStateLabel(key: key, label: label, tone: tone, observedAt: observedAt)
    }
}

private extension APISessionStateFacts {
    var sessionStateFacts: SessionStateFacts {
        SessionStateFacts(
            contractVersion: stateContractVersion ?? 1,
            presentationPolicyVersion: presentationPolicyVersion ?? 1,
            mode: mode,
            dispositionState: disposition.state,
            dispositionCloseReason: disposition.closeReason,
            launchState: launch?.state,
            runLifecycle: run?.lifecycle,
            runId: run?.id,
            runEndReason: run?.endReason,
            activityState: activity.state,
            activityRawKind: activity.rawKind,
            activityTool: activity.tool,
            activitySource: activity.source,
            activityObservedAt: activity.observedAt,
            activityValidUntil: activity.validUntil,
            controlOwnership: control.ownership,
            controlConnection: control.connection,
            // Absent on pre-tier servers; history is the safe default because
            // it never manufactures a top-tier row from missing evidence.
            workingSet: workingSet ?? "history",
            // Absent on pre-contract-v2 servers; never unread from missing evidence.
            unread: unread ?? false,
            lastResultAt: lastResultAt,
            lastResultOutcome: lastResultOutcome,
            doneAt: doneAt,
            startTurn: control.actions.startTurn?.sessionStateAction,
            sendInput: control.actions.sendInput.sessionStateAction,
            interrupt: control.actions.interrupt.sessionStateAction,
            terminate: control.actions.terminate.sessionStateAction,
            reattach: control.actions.reattach.sessionStateAction,
            resume: control.actions.resume.sessionStateAction,
            branch: control.actions.branch?.sessionStateAction
                ?? SessionStateAction(state: "unavailable", reason: "not_supported"),
            pendingInteractionKind: pendingInteraction?.kind,
            pendingInteractionCanRespond: pendingInteraction?.canRespond,
            transcriptConvergence: transcript.convergence,
            primary: presentation.primary?.sessionStateLabel,
            access: presentation.access?.sessionStateLabel,
            transcript: presentation.transcript?.sessionStateLabel,
            commitSeq: commitSeq,
            delegation: delegation?.sessionDelegationFacts,
            lastUserInputAt: lastUserInputAt,
            signal: presentation.signal.map { SessionStateSignal(state: $0.state, validUntil: $0.validUntil) },
            turn: turn.map {
                SessionTurnState(
                    startedAt: $0.startedAt,
                    activeCallCount: $0.activeCallCount,
                    leadCallHeadline: $0.leadCall?.headline
                )
            }
        )
    }
}

extension APISessionRuntimeDisplayResponse {
    var sessionRuntimeDisplay: SessionRuntimeDisplay {
        SessionRuntimeDisplay(
            truthTier: truthTier.rawValue,
            signalTier: signalTier.rawValue,
            state: state?.rawValue,
            tone: tone.rawValue,
            headline: headline,
            detail: detail,
            phaseLabel: phaseLabel,
            compactToolLabel: compactToolLabel,
            isLive: isLive,
            isExecuting: isExecuting,
            needsAttention: needsAttention,
            isIdle: isIdle,
            isStalled: isStalled,
            isManagedLocalTruth: isManagedLocalTruth,
            hasSignal: hasSignal,
            controlPath: controlPath.rawValue,
            activityRecency: activityRecency.rawValue,
            lifecycle: lifecycle.rawValue,
            hostState: hostState.rawValue,
            terminalReason: terminalReason?.rawValue,
            pauseRequest: pauseRequest?.sessionPauseRequest
        )
    }
}

extension APISessionPauseQuestionResponse {
    var sessionPauseQuestion: SessionPauseQuestion {
        SessionPauseQuestion(
            id: id,
            header: header,
            question: question,
            multiSelect: multiSelect ?? false,
            options: options ?? []
        )
    }
}

extension APISessionPauseRequestProjectionResponse {
    var sessionPauseRequest: SessionPauseRequest {
        SessionPauseRequest(
            id: id,
            sessionId: sessionId,
            runtimeKey: runtimeKey,
            kind: kind,
            status: status,
            provider: provider,
            canRespond: canRespond,
            title: title,
            summary: summary,
            toolName: toolName,
            questions: (questions ?? []).map(\.sessionPauseQuestion),
            occurredAt: occurredAt,
            lastSeenAt: lastSeenAt,
            resolvedAt: resolvedAt,
            expiresAt: expiresAt
        )
    }
}

extension APISessionTranscriptPreviewResponse {
    var sessionTranscriptPreview: SessionTranscriptPreview {
        SessionTranscriptPreview(
            eventId: eventId,
            text: text,
            role: role,
            toolName: toolName,
            toolInputJSON: toolInputJson?.objectValue,
            toolOutputText: toolOutputText,
            toolCallId: toolCallId,
            toolCallState: toolCallState.flatMap(ToolCallState.init(rawValue:)),
            toolIntent: toolIntent,
            toolIntentSource: toolIntentSource,
            toolTarget: toolTarget,
            eventOrigin: eventOrigin,
            timestamp: timestamp,
            isProvisional: isProvisional,
            isComplete: isComplete,
            contentCursor: contentCursor,
            isStale: isStale,
            staleReason: staleReason
        )
    }
}

extension APITimelineCardPresentationResponse {
    var timelineCardPresentation: TimelineCardPresentation {
        TimelineCardPresentation(
            ownership: ownership,
            status: status,
            borderTone: borderTone ?? "inactive"
        )
    }
}

extension APISessionResponse {
    var sessionDetail: SessionDetail {
        SessionDetail(
            id: id,
            title: timelineCardTitle(for: self),
            provider: provider,
            project: project,
            cwd: cwd,
            gitBranch: gitBranch,
            summary: summary,
            summaryTitle: summaryTitle,
            presenceState: presenceState,
            presenceTool: presenceTool,
            status: status,
            lastActivityAt: lastActivityAt,
            displayPhase: displayPhase,
            activeTool: activeTool,
            homeLabel: homeLabel,
            originLabel: originLabel,
            capabilities: capabilities.sessionCapabilities,
            runtimeDisplay: runtimeDisplay.sessionRuntimeDisplay,
            stateFacts: DefaultUnknownSessionStateFacts(
                wrappedValue: sessionState.sessionStateFacts
            ),
            transcriptPreview: transcriptPreview?.sessionTranscriptPreview,
            deviceId: deviceId,
            inputReceipts: inputReceipts?.map(\.sessionInputReceipt),
            lastTurn: lastTurn?.sessionLastTurn,
            recap: recap.map { SessionRecap(text: $0.text, at: $0.at) },
            syncWarning: syncWarning.map {
                SessionSyncWarning(
                    status: $0.status,
                    deviceId: $0.deviceId,
                    headline: $0.headline,
                    detail: $0.detail
                )
            },
            checklist: checklist?.sessionChecklist,
            goal: goal?.sessionGoal,
            usageLatest: usageLatest.map { $0.sessionUsageLatest },
            selectedModel: selectedModel,
            selectedEffort: selectedEffort,
            permissionMode: permissionMode,
            providerTitle: providerTitle,
            worktree: worktree?.sessionWorktree,
            sessionCrons: sessionCrons?.map(\.sessionCron),
            pendingBackgroundAgentCount: pendingBackgroundAgentCount,
            continuedFromSessionId: continuedFromSessionId,
            continuationKind: continuationKind,
            threadHeadSessionId: threadHeadSessionId,
            providerSignInNotice: providerSignInNotice
        )
    }
}

private extension APISessionGoalResponse {
    var sessionGoal: SessionGoal {
        SessionGoal(
            objective: objective,
            status: status,
            at: at,
            tokensUsed: tokensUsed,
            tokenBudget: tokenBudget,
            timeUsedSeconds: timeUsedSeconds
        )
    }
}

private extension APISessionChecklistResponse {
    var sessionChecklist: SessionChecklist {
        SessionChecklist(
            items: (items ?? []).map {
                SessionChecklistItem(
                    id: $0.id,
                    title: $0.title,
                    status: $0.status,
                    activeTitle: $0.activeTitle,
                    group: $0.group
                )
            },
            counts: SessionChecklistCounts(
                total: counts.total,
                done: counts.done,
                inProgress: counts.inProgress ?? 0
            ),
            currentTitle: currentTitle,
            updatedAt: updatedAt,
            providerTool: providerTool,
            explanation: explanation,
            truncated: truncated ?? false,
            state: state ?? "active"
        )
    }
}

private extension APISessionWorktreeResponse {
    var sessionWorktree: SessionWorktree {
        SessionWorktree(
            name: name,
            branch: branch,
            path: path,
            originalCwd: originalCwd,
            originalBranch: originalBranch
        )
    }
}

private extension APISessionCronResponse {
    var sessionCron: SessionCron {
        SessionCron(id: id, schedule: schedule, recurring: recurring, prompt: prompt)
    }
}

private extension APIUsageLatestResponse {
    var sessionUsageLatest: SessionUsageLatest {
        SessionUsageLatest(
            label: label,
            model: model,
            effort: effort,
            contextTokens: contextTokens,
            contextWindow: contextWindow,
            contextWindowSource: contextWindowSource,
            outputTokens: outputTokens,
            thinkingTokens: thinkingTokens,
            usedPercent: usedPercent,
            costUsd: costUsd,
            cumulativeDurationMs: cumulativeDurationMs,
            rateLimits: rateLimits?.map {
                SessionRateLimit(kind: $0.kind, percentUsed: $0.percentUsed, resetsAt: $0.resetsAt)
            },
            at: at
        )
    }
}

extension APIEventResponse {
    var sessionEvent: SessionEvent {
        let resolvedMessagePhase: String? = messagePhase ?? {
            switch item?.phase {
            case "commentary": return "commentary"
            case "final": return "final_answer"
            default: return nil
            }
        }()

        return SessionEvent(
            id: id.sessionEventIdentifier,
            role: role,
            contentText: contentText,
            interactionKind: interactionKind,
            toolName: toolName,
            toolInputJSON: toolInputJson?.objectValue,
            toolInputValue: toolInputJson,
            toolOutputText: toolOutputText,
            toolCallId: toolCallId,
            toolCallState: toolCallState.flatMap { ToolCallState(rawValue: $0.rawValue) },
            toolPresentation: toolPresentation?.sessionToolPresentation,
            timestamp: timestamp,
            inActiveContext: inActiveContext ?? true,
            isHeadBranch: isHeadBranch ?? true,
            inputOrigin: inputOrigin?.sessionInputOrigin,
            eventOrigin: eventOrigin,
            mediaRefs: mediaRefs ?? [],
            turnEnd: turnEnd?.sessionTurnEnd,
            cursor: cursor,
            toolInputTruncated: toolInputTruncated ?? false,
            toolOutputTruncated: toolOutputTruncated ?? false,
            toolOutputOriginalChars: toolOutputOriginalChars,
            toolOutputFailed: toolOutputFailed ?? false,
            toolIntent: toolIntent ?? item?.intent,
            toolIntentSource: toolIntent != nil ? toolIntentSource : (item?.intent != nil ? "authored" : nil),
            toolTarget: toolTarget,
            messagePhase: resolvedMessagePhase,
            reasoningWithheld: (reasoningWithheld ?? false) || item?.visibility == "withheld",
            taskNotification: taskNotification,
            waitingBackgroundAgents: waitingBackgroundAgents,
            apiError: apiError,
            compaction: compaction,
            item: item
        )
    }
}

/// `/event-bodies` wire shape. Hand-written: the route is not one of the
/// generated iOS root schemas, and only these fields are read.
struct APISessionEventBodiesResponse: Decodable, Sendable {
    struct Body: Decodable, Sendable {
        let id: JSONValue
        let cursor: String
        let toolInputJson: JSONValue?
        let toolOutputText: String?
        let toolPresentation: APIToolPresentationResponse?
    }

    let events: [Body]
    let missing: [String]?

    var sessionEventBodiesResponse: SessionEventBodiesResponse {
        SessionEventBodiesResponse(
            events: events.map {
                SessionEventBody(
                    id: $0.id.sessionEventIdentifier,
                    cursor: $0.cursor,
                    toolInputJson: $0.toolInputJson,
                    toolOutputText: $0.toolOutputText,
                    toolPresentation: $0.toolPresentation?.sessionToolPresentation
                )
            },
            missing: missing ?? []
        )
    }
}

private extension APIToolPresentationChildResponse {
    var sessionToolPresentationChild: ToolPresentationChild {
        ToolPresentationChild(
            version: version,
            childId: childId,
            disposition: disposition,
            toolName: toolName,
            label: label,
            icon: icon,
            color: color,
            tier: tier,
            aggregate: aggregate,
            mcpNamespace: mcpNamespace,
            toolInputValue: toolInputJson,
            ruleId: ruleId,
            sourceSpan: sourceSpan ?? [],
            inputComplete: inputComplete ?? false,
            resultForwarded: resultForwarded ?? false
        )
    }
}

private extension APIShellSummaryOperationResponse {
    var sessionShellSummaryOperation: ShellSummaryOperation {
        ShellSummaryOperation(
            key: key,
            label: label,
            executable: executable,
            subcommands: subcommands ?? [],
            count: count ?? 1
        )
    }
}

private extension APIShellCommandSummaryResponse {
    var sessionShellCommandSummary: ShellCommandSummary {
        ShellCommandSummary(
            version: version,
            confidence: confidence,
            operations: operations?.map(\.sessionShellSummaryOperation) ?? [],
            candidateCount: candidateCount ?? 0,
            truncated: truncated ?? false,
            dynamic: dynamic ?? false,
            parseError: parseError,
            parserId: parserId,
            shapeRegistryVersion: shapeRegistryVersion
        )
    }
}

private extension APIToolPresentationResponse {
    var sessionToolPresentation: ToolPresentation {
        ToolPresentation(
            version: version,
            disposition: disposition,
            toolName: toolName,
            sourceToolName: sourceToolName,
            executionMethod: executionMethod,
            label: label,
            icon: icon,
            color: color,
            tier: tier,
            aggregate: aggregate,
            mcpNamespace: mcpNamespace,
            toolInputValue: toolInputJson,
            ruleId: ruleId,
            wrapperRecedes: wrapperRecedes ?? false,
            children: children?.map(\.sessionToolPresentationChild) ?? [],
            shellSummary: shellSummary?.sessionShellCommandSummary
        )
    }
}

private extension JSONValue {
    var sessionEventIdentifier: String {
        switch self {
        case .string(let value): value
        case .int(let value): String(value)
        case .double(let value): String(value)
        case .bool(let value): String(value)
        case .array, .object, .null: "invalid-event-id"
        }
    }

    /// Event ids that are legitimately absent. Legacy sends an integer,
    /// storage-v2 sends a string, and an empty page sends null.
    var optionalEventIdentifier: String? {
        switch self {
        case .array, .object, .null: nil
        default: sessionEventIdentifier
        }
    }
}

extension APITurnEndResponse {
    var sessionTurnEnd: SessionTurnEnd {
        SessionTurnEnd(
            durationMs: durationMs,
            endedAt: endedAt,
            messageCount: messageCount,
            outcome: outcome,
            stopHookContinued: stopHookContinued,
            stopHookSummary: stopHookSummary,
            source: source,
            pendingBackgroundAgents: pendingBackgroundAgents,
            pendingBackground: pendingBackground
        )
    }
}

extension APILastTurnResponse {
    var sessionLastTurn: SessionLastTurn {
        SessionLastTurn(durationMs: durationMs, endedAt: endedAt, eventId: eventId, outcome: outcome)
    }
}

/// Session detail serves the same receipt as `GET /api/sessions/{id}/inputs`.
extension APIQueuedInputSummary {
    var sessionInputReceipt: SessionInputReceipt {
        var receipt = SessionInputReceipt(
            clientRequestId: clientRequestId,
            intent: intent,
            status: status,
            createdAt: createdAt,
            eventId: durableEventId,
            eventAt: eventAt,
            text: text,
            origin: origin ?? "user",
            turnState: turn?.state,
            turnStartedAt: turn?.startedAt,
            turnTranscriptStartedAt: turn?.transcriptStartedAt,
            waitingForMachine: waitingForMachine ?? false,
            delivery: delivery
        )
        receipt.liveInputId = liveInputId
        receipt.inputId = id
        return receipt
    }
}

extension APIInputOriginResponse {
    var sessionInputOrigin: SessionInputOrigin {
        return SessionInputOrigin(
            authoredVia: SessionInputAuthoredVia(serverValue: authoredVia),
            origin: origin,
            sessionInputId: sessionInputId,
            clientRequestId: clientRequestId,
            attachments: attachments?.map {
                SessionInputAttachment(filename: $0.filename, mimeType: $0.mimeType, byteSize: $0.byteSize, url: $0.url)
            },
            attachmentCount: attachmentCount,
            attachmentUrls: attachmentUrls
        )
    }
}

extension APITranscriptActionResponse {
    var sessionAction: SessionAction {
        SessionAction(
            id: id,
            kind: kind,
            provider: provider,
            source: source ?? "unknown",
            providerReason: providerReason,
            eventId: eventId
        )
    }
}

extension APISessionProjectionItemResponse {
    var sessionProjectionItem: SessionProjectionItem {
        SessionProjectionItem(
            kind: kind,
            sessionId: sessionId,
            timestamp: timestamp ?? "",
            event: event?.sessionEvent,
            action: action?.sessionAction,
            continuedFromSessionId: continuedFromSessionId,
            continuationKind: continuationKind,
            originLabel: originLabel,
            parentOriginLabel: parentOriginLabel,
            parentContinuationKind: parentContinuationKind,
            branchedFromEventId: branchedFromEventId,
            input: input?.sessionInputReceipt,
            placement: placement
        )
    }
}

extension APISessionProjectionResponse {
    var sessionProjectionResponse: SessionProjectionResponse {
        SessionProjectionResponse(
            rootSessionId: rootSessionId,
            focusSessionId: focusSessionId,
            headSessionId: headSessionId,
            pathSessionIds: pathSessionIds,
            items: items.map { wire in
                // Each input row remembers the read that served it.
                var item = wire.sessionProjectionItem
                if item.isInputRow { item.readSeq = inputsSeq }
                return item
            },
            total: total,
            pageOffset: pageOffset ?? 0,
            branchMode: branchMode ?? "head",
            abandonedEvents: abandonedEvents ?? 0,
            // Storage-v2 pages by cursor, not offset. Dropping these here left
            // every "older page" request cursor-less, so the phone fetched the
            // latest window again and history never loaded.
            generationId: generationId,
            nextCursor: nextCursor,
            hasMore: hasMore,
            inputsSeq: inputsSeq,
            inputsSig: inputsSig
        )
    }
}

extension APISessionThreadResponse {
    var sessionThreadResponse: SessionThreadResponse {
        SessionThreadResponse(
            rootSessionId: rootSessionId,
            headSessionId: headSessionId,
            sessions: sessions.map(\.sessionDetail)
        )
    }
}

extension APISessionWorkspaceRevisionResponse {
    var sessionWorkspaceRevision: SessionWorkspaceRevision {
        SessionWorkspaceRevision(
            latestEventId: latestEventId?.optionalEventIdentifier,
            latestSessionUpdatedAt: latestSessionUpdatedAt,
            latestRuntimeSignalAt: latestRuntimeSignalAt,
            runtimeVersionSum: runtimeVersionSum,
            pauseRequestCount: pauseRequestCount,
            pauseRequestFingerprint: pauseRequestFingerprint,
            managedControlCount: managedControlCount,
            managedControlFingerprint: managedControlFingerprint,
            livePreviewUpdatedAt: livePreviewUpdatedAt,
            threadSessionCount: threadSessionCount,
            fingerprint: fingerprint
        )
    }
}

extension APISessionWorkspaceResponse {
    var sessionWorkspaceResponse: SessionWorkspaceResponse {
        SessionWorkspaceResponse(
            session: session.sessionDetail,
            thread: thread.sessionThreadResponse,
            projection: projection.sessionProjectionResponse,
            workspaceRevision: workspaceRevision.sessionWorkspaceRevision
        )
    }
}

extension APISessionMobileTailResponse {
    var sessionMobileTailResponse: SessionMobileTailResponse {
        SessionMobileTailResponse(
            session: session.sessionDetail,
            projection: projection.sessionProjectionResponse,
            snapshotEventId: snapshotEventId?.optionalEventIdentifier,
            workspaceRevision: workspaceRevision.sessionWorkspaceRevision,
            pageAnchor: pageAnchor
        )
    }
}

extension APIQueuedInputSummary {
    var queuedInputSummary: QueuedInputSummary {
        QueuedInputSummary(
            id: id,
            liveInputId: liveInputId,
            clientRequestId: clientRequestId,
            text: text,
            intent: SessionInputIntent(rawValue: intent) ?? .auto,
            status: SessionInputStatus(rawValue: status) ?? .queued,
            lastError: lastError,
            lastErrorCode: lastErrorCode,
            lastErrorMessage: lastErrorMessage,
            createdAt: createdAt
        )
    }
}

extension APIInputCommandResponse {
    var inputCommandReply: InputCommandReply {
        InputCommandReply(name: name, ran: ran, turnStarted: turnStarted)
    }
}

extension APIQueuedInputSummary {
    func receiptState(fallbackClientRequestId: String? = nil) -> SessionInputReceiptState? {
        guard let requestId = clientRequestId ?? fallbackClientRequestId, !requestId.isEmpty else {
            return nil
        }
        let resolvedDisposition: SessionInputReceiptDisposition = {
            switch disposition?.lowercased() {
            case "rejected": return .rejected
            case "unknown": return .unknown
            default: return .accepted
            }
        }()
        return SessionInputReceiptState(
            clientRequestId: requestId,
            intent: intent,
            status: status,
            disposition: resolvedDisposition,
            deliveryStatus: deliveryStatus ?? status,
            inputId: id,
            liveInputId: liveInputId,
            turn: turn,
            eventId: durableEventId,
            eventAt: eventAt,
            createdAt: createdAt,
            error: lastError,
            errorCode: lastErrorCode,
            retryable: lastErrorRetryable ?? false,
            errorMessage: lastErrorMessage,
            command: command?.inputCommandReply,
            delivery: delivery
        )
    }
}

extension APISessionInputResponse {
    var sessionInputResponse: SessionInputResponse {
        let resolvedOutcome = SessionInputOutcome(rawValue: outcome) ?? .unknown
        let resolvedDisposition = disposition
            .flatMap { SessionInputDisposition(rawValue: $0.lowercased()) }
            ?? (resolvedOutcome == .unknown ? .unknown : .accepted)
        let resolvedReceipt = receipt?.receiptState(fallbackClientRequestId: clientRequestId)
        return SessionInputResponse(
            outcome: resolvedOutcome,
            disposition: resolvedDisposition,
            deliveryStatus: resolvedReceipt?.deliveryStatus,
            inputId: inputId,
            liveInputId: liveInputId,
            clientRequestId: clientRequestId,
            turn: turn,
            intent: SessionInputIntent(rawValue: intent) ?? .auto,
            queued: (queued ?? []).map(\.queuedInputSummary),
            command: command?.inputCommandReply ?? resolvedReceipt?.command,
            receipt: resolvedReceipt
        )
    }
}

private extension APISessionResponse {
    func sessionSummary(
        threadId: String? = nil,
        headOriginLabel: String? = nil,
        timelineAnchorAt projectedTimelineAnchorAt: String? = nil
    ) -> SessionSummary {
        SessionSummary(
            id: id,
            threadId: threadId,
            title: timelineCardTitle(for: self),
            presenceState: presenceState ?? "unknown",
            provider: provider,
            project: project,
            lastActivityAt: lastActivityAt,
            startedAt: startedAt,
            summary: summary,
            summaryStatus: summaryStatus,
            firstUserMessage: firstUserMessage,
            deviceId: deviceId,
            matchSnippet: matchSnippet,
            summaryTitle: summaryTitle,
            status: status,
            displayPhase: displayPhase,
            presenceTool: presenceTool,
            activeTool: activeTool,
            gitBranch: gitBranch,
            homeLabel: homeLabel,
            headOriginLabel: headOriginLabel,
            timelineAnchorAt: projectedTimelineAnchorAt ?? timelineAnchorAt,
            userMessages: userMessages,
            toolCalls: toolCalls,
            assistantMessages: assistantMessages,
            runtimeDisplay: runtimeDisplay.sessionRuntimeDisplay,
            timelineCard: timelineCard.timelineCardPresentation,
            goal: goal?.sessionGoal,
            stateFacts: sessionState.sessionStateFacts
        )
    }
}

/// A timeline card as the app reads it: `head` only. The server sends each
/// card's session three times (`head`, `detail`, `root`, identical in the
/// catalog projection) and nothing here reads the other two; decoding the
/// generated card built all three, and that session decode was the largest
/// app cost in a phone launch trace after the date-parsing fix. JSONDecoder
/// skips keys a type does not declare.
struct TimelineCard: Decodable, Sendable {
    let threadId: String
    let timelineAnchorAt: String?
    let head: APISessionResponse
    let headOriginLabel: String?

    var sessionSummary: SessionSummary {
        head.sessionSummary(
            threadId: threadId,
            headOriginLabel: headOriginLabel,
            timelineAnchorAt: timelineAnchorAt
        )
    }
}

struct TimelineCardList: Decodable, Sendable {
    let sessions: [TimelineCard]
    /// Search lanes that could not give a complete answer (`/api/timeline/sessions?query=`).
    var degraded: [SearchLaneNote]? = nil
}

/// One entry of a search response's `degraded` list. Only `code` is read.
struct SearchLaneNote: Decodable, Sendable, Equatable {
    let lane: String
    let code: String
    let message: String
}

extension Optional where Wrapped == [SearchLaneNote] {
    /// The keyword walk stopped at its time budget, so an empty page is not "no match".
    var searchWasCutShort: Bool {
        (self ?? []).contains { $0.code == "search_cut_short" }
    }
}

extension APITimelineSessionCardResponse {
    var sessionSummary: SessionSummary {
        head.sessionSummary(
            threadId: threadId,
            headOriginLabel: headOriginLabel,
            timelineAnchorAt: timelineAnchorAt
        )
    }
}

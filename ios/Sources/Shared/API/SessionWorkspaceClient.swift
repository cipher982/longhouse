import Foundation
import OSLog

struct SessionConfigUpdateResponse: Decodable, Sendable, Equatable {
    let sessionId: String
    let selectedModel: String?
    let selectedEffort: String?

    enum CodingKeys: String, CodingKey {
        case sessionId = "session_id"
        case selectedModel = "selected_model"
        case selectedEffort = "selected_effort"
    }
}

protocol SessionWorkspaceClient: Sendable {
    /// Lightweight session chrome/state. This is intentionally separate from
    /// the transcript projection so the route can paint its title and controls
    /// while the larger tail is still arriving.
    func sessionDetail(id: String) async throws -> SessionDetail
    func sessionWorkspace(id: String, limit: Int, branchMode: String) async throws -> SessionWorkspaceResponse
    /// Workers this session spawned. Hidden from the timeline by design — a
    /// subagent is a turn artifact, not a session — so this is the route that
    /// keeps them reachable from the work they belong to.
    func sessionSubagents(id: String) async throws -> SessionSubagentsResponse
    func sessionOpeningTail(id: String, speculative: Bool) async throws -> SessionMobileTailResponse

    func sessionMobileTail(
        id: String,
        limit: Int,
        offset: Int,
        branchMode: String,
        snapshotEventId: String?,
        cursor: String?
    ) async throws -> SessionMobileTailResponse
    func sendInput(id: String, text: String, intent: String, clientRequestId: String) async throws -> SessionInputResponse
    func sendInput(
        id: String,
        text: String,
        intent: String,
        clientRequestId: String,
        model: String?
    ) async throws -> SessionInputResponse
    func sendInput(
        id: String,
        text: String,
        intent: String,
        clientRequestId: String,
        model: String?,
        effort: String?
    ) async throws -> SessionInputResponse
    func sendInput(
        id: String,
        text: String,
        intent: String,
        clientRequestId: String,
        includeModel: Bool,
        model: String?,
        includeEffort: Bool,
        effort: String?
    ) async throws -> SessionInputResponse
    func sendInputMultipart(
        id: String,
        text: String,
        intent: String,
        attachments: [ComposerAttachment],
        clientRequestId: String
    ) async throws -> SessionInputResponse
    func sendInputMultipart(
        id: String,
        text: String,
        intent: String,
        attachments: [ComposerAttachment],
        clientRequestId: String,
        model: String?
    ) async throws -> SessionInputResponse
    func sendInputMultipart(
        id: String,
        text: String,
        intent: String,
        attachments: [ComposerAttachment],
        clientRequestId: String,
        model: String?,
        effort: String?
    ) async throws -> SessionInputResponse
    func sendInputMultipart(
        id: String,
        text: String,
        intent: String,
        attachments: [ComposerAttachment],
        clientRequestId: String,
        includeModel: Bool,
        model: String?,
        includeEffort: Bool,
        effort: String?
    ) async throws -> SessionInputResponse
    /// Reads the server-owned receipt for one client request identity. A nil
    /// result means the authority could not confirm a receipt; it is never
    /// interpreted as permission to allocate a new request ID.
    func sessionInputReceipt(id: String, clientRequestId: String) async throws -> SessionInputReceiptState?
    func respondToPauseRequest(
        sessionId: String,
        pauseRequestId: String,
        decision: String,
        answers: [String: [String]]?,
        content: String?,
        message: String?
    ) async throws -> PauseRequestResponse
    func markSessionRead(id: String, readThrough: String) async throws
    func setSessionDone(id: String, done: Bool, doneThrough: String?) async throws
    func updateSessionConfig(
        id: String,
        includeModel: Bool,
        model: String?,
        includeEffort: Bool,
        effort: String?
    ) async throws -> SessionConfigUpdateResponse
    func interruptConsoleTurn(id: String) async throws
    func sessionResumeIntent(id: String) async throws -> SessionResumeIntent
    func createSessionBranch(id: String, message: String, clientRequestId: String) async throws -> SessionBranch
    func sessionContinuationTargets(id: String) async throws -> SessionContinuationTargetsResponse
    func previewAgentHandoff(id: String) async throws -> AgentHandoffPreview
    func continueWithAgent(id: String, handoff: AgentHandoffRequest, clientRequestId: String) async throws -> SessionContinuation
    func createSessionContinuation(
        id: String,
        targetDeviceId: String,
        targetCwd: String?,
        message: String,
        clientRequestId: String,
        model: String?
    ) async throws -> SessionContinuation
    func createSessionContinuation(
        id: String,
        targetDeviceId: String,
        targetCwd: String?,
        message: String,
        clientRequestId: String,
        model: String?,
        effort: String?,
        allowHandoffBrief: Bool
    ) async throws -> SessionContinuation
    func postRenderBeacon(_ payload: RenderBeaconReporter.Payload) async
    func postClientDiagnostics(_ payload: ClientDiagnosticsPayload) async
    /// Events after a cursor the client holds, with the session header. Nil
    /// when the server answered with something other than a delta.
    func sessionMobileTailDelta(id: String, afterCursor: String, limit: Int) async throws -> SessionMobileTailResponse?
    /// Full tool bodies for rows a lite page sent as previews (at most 20).
    func sessionEventBodies(id: String, cursors: [String]) async throws -> SessionEventBodiesResponse
}

extension SessionWorkspaceClient {
    func sendInput(
        id: String,
        text: String,
        intent: String,
        clientRequestId: String,
        model: String?
    ) async throws -> SessionInputResponse {
        try await sendInput(id: id, text: text, intent: intent, clientRequestId: clientRequestId)
    }

    func sendInput(
        id: String,
        text: String,
        intent: String,
        clientRequestId: String,
        model: String?,
        effort: String?
    ) async throws -> SessionInputResponse {
        try await sendInput(id: id, text: text, intent: intent, clientRequestId: clientRequestId, model: model)
    }

    func sendInput(
        id: String,
        text: String,
        intent: String,
        clientRequestId: String,
        includeModel: Bool,
        model: String?,
        includeEffort: Bool,
        effort: String?
    ) async throws -> SessionInputResponse {
        try await sendInput(
            id: id,
            text: text,
            intent: intent,
            clientRequestId: clientRequestId,
            model: includeModel ? model : nil,
            effort: includeEffort ? effort : nil
        )
    }

    func sendInputMultipart(
        id: String,
        text: String,
        intent: String,
        attachments: [ComposerAttachment],
        clientRequestId: String,
        model: String?
    ) async throws -> SessionInputResponse {
        try await sendInputMultipart(
            id: id,
            text: text,
            intent: intent,
            attachments: attachments,
            clientRequestId: clientRequestId
        )
    }

    func sendInputMultipart(
        id: String,
        text: String,
        intent: String,
        attachments: [ComposerAttachment],
        clientRequestId: String,
        model: String?,
        effort: String?
    ) async throws -> SessionInputResponse {
        try await sendInputMultipart(
            id: id,
            text: text,
            intent: intent,
            attachments: attachments,
            clientRequestId: clientRequestId,
            model: model
        )
    }

    func sendInputMultipart(
        id: String,
        text: String,
        intent: String,
        attachments: [ComposerAttachment],
        clientRequestId: String,
        includeModel: Bool,
        model: String?,
        includeEffort: Bool,
        effort: String?
    ) async throws -> SessionInputResponse {
        try await sendInputMultipart(
            id: id,
            text: text,
            intent: intent,
            attachments: attachments,
            clientRequestId: clientRequestId,
            model: includeModel ? model : nil,
            effort: includeEffort ? effort : nil
        )
    }


}

extension SessionWorkspaceClient {
    /// Existing fixtures and narrow test doubles can derive the chrome from
    /// their workspace response. The live API overrides this with the
    /// lightweight timeline detail route.
    func sessionDetail(id: String) async throws -> SessionDetail {
        try await sessionWorkspace(id: id, limit: 1, branchMode: "head").session
    }

    /// Older protocol doubles and cached-only fixtures have no dedicated
    /// receipt route. Their session detail still carries the authoritative
    /// recent receipt projection, so use it as the compatibility read.
    func sessionInputReceipt(id: String, clientRequestId: String) async throws -> SessionInputReceiptState? {
        let detail = try await sessionDetail(id: id)
        guard let receipt = detail.inputReceipts?.first(where: {
            $0.clientRequestId == clientRequestId
        }) else {
            return nil
        }
        return SessionInputReceiptState(
            clientRequestId: clientRequestId,
            intent: receipt.intent,
            status: receipt.status,
            // Finding a durable legacy row proves ownership. Its status is
            // carried separately as deliveryStatus.
            disposition: .accepted,
            deliveryStatus: receipt.status,
            eventId: receipt.eventId,
            eventAt: receipt.eventAt,
            createdAt: receipt.createdAt,
            delivery: receipt.delivery
        )
    }

    // Mocks/fixtures that never exercise acknowledgement inherit a no-op.
    func markSessionRead(id: String, readThrough: String) async throws {}
    func setSessionDone(id: String, done: Bool, doneThrough: String?) async throws {}
    func updateSessionConfig(
        id: String,
        includeModel: Bool,
        model: String?,
        includeEffort: Bool,
        effort: String?
    ) async throws -> SessionConfigUpdateResponse {
        throw LonghouseAPIError.requestFailed
    }

    func postClientDiagnostics(_ payload: ClientDiagnosticsPayload) async {}

    func sessionResumeIntent(id: String) async throws -> SessionResumeIntent {
        throw LonghouseAPIError.requestFailed
    }

    func interruptConsoleTurn(id: String) async throws {
        throw LonghouseAPIError.requestFailed
    }

    func createSessionBranch(id: String, message: String, clientRequestId: String) async throws -> SessionBranch {
        throw LonghouseAPIError.requestFailed
    }

    func previewAgentHandoff(id: String) async throws -> AgentHandoffPreview {
        throw LonghouseAPIError.requestFailed
    }

    func continueWithAgent(id: String, handoff: AgentHandoffRequest, clientRequestId: String) async throws -> SessionContinuation {
        throw LonghouseAPIError.requestFailed
    }

    func sessionContinuationTargets(id: String) async throws -> SessionContinuationTargetsResponse {
        SessionContinuationTargetsResponse(
            provider: "",
            originDeviceId: nil,
            originMachineName: nil,
            targets: []
        )
    }

    func createSessionContinuation(
        id: String,
        targetDeviceId: String,
        targetCwd: String?,
        message: String,
        clientRequestId: String,
        model: String?
    ) async throws -> SessionContinuation {
        throw LonghouseAPIError.requestFailed
    }

    func createSessionContinuation(
        id: String,
        targetDeviceId: String,
        targetCwd: String?,
        message: String,
        clientRequestId: String,
        model: String?,
        effort: String?,
        allowHandoffBrief: Bool
    ) async throws -> SessionContinuation {
        try await createSessionContinuation(
            id: id,
            targetDeviceId: targetDeviceId,
            targetCwd: targetCwd,
            message: message,
            clientRequestId: clientRequestId,
            model: model
        )
    }

    func respondToPauseRequest(
        sessionId: String,
        pauseRequestId: String,
        decision: String,
        answers: [String: [String]]?,
        content: String?,
        message: String?
    ) async throws -> PauseRequestResponse {
        throw LonghouseAPIError.requestFailed
    }
}

extension SessionWorkspaceClient {
    func sessionOpeningTail(id: String, speculative: Bool) async throws -> SessionMobileTailResponse {
        try await sessionMobileTail(
            id: id, limit: 50, offset: 0, branchMode: "head", snapshotEventId: nil, cursor: nil
        )
    }

    /// Doubles that model no delta reads answer with none, so the caller reads
    /// the latest window as it always has.
    func sessionMobileTailDelta(id: String, afterCursor: String, limit: Int) async throws -> SessionMobileTailResponse? {
        nil
    }

    func sessionEventBodies(id: String, cursors: [String]) async throws -> SessionEventBodiesResponse {
        throw LonghouseAPIError.requestFailed
    }
}

extension SessionWorkspaceClient {
    /// Doubles that do not model worker transcripts report none rather than
    /// forcing every fake to grow a method it has no opinion about.
    func sessionSubagents(id: String) async throws -> SessionSubagentsResponse {
        SessionSubagentsResponse(sessionId: id, children: [])
    }
}

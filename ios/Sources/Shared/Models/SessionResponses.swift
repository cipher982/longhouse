import Foundation
import SwiftUI

struct SessionResumeIntent: Codable, Identifiable, Sendable {
    let sessionId: String
    let provider: String
    let machineId: String?
    let machineLabel: String?
    let cwd: String?
    let available: Bool
    let reason: String?
    let argv: [String]
    let command: String?
    let handoff: String

    var id: String { sessionId }
}

struct SessionThreadResponse: Codable, Sendable {
    let rootSessionId: String
    let headSessionId: String
    let sessions: [SessionDetail]
}

struct SessionAction: Codable, Hashable, Sendable {
    let id: String
    let kind: String
    let provider: String?
    let source: String
    let providerReason: String?
    let eventId: Int?
}

struct SessionProjectionItem: Codable, Identifiable, Sendable {
    let kind: String
    let sessionId: String
    let timestamp: String
    let event: SessionEvent?
    var action: SessionAction? = nil
    let continuedFromSessionId: String?
    let continuationKind: String?
    let originLabel: String?
    let parentOriginLabel: String?
    let parentContinuationKind: String?
    let branchedFromEventId: Int?
    /// `kind == "input"` (`inputs=rows`): a Longhouse input the transcript
    /// does not show, standing where the server placed it among the rows.
    var input: SessionInputReceipt? = nil
    /// `anchored` (among the rows) or `tail` (after every row), for an input.
    var placement: String? = nil

    var id: String {
        if kind == "event", let event {
            return "event:\(event.id)"
        }
        if kind == "action", let action {
            return action.id
        }
        if kind == "input", let identity = input?.identity {
            return "input:\(identity)"
        }
        return "seam:\(sessionId):\(timestamp)"
    }

    var isInputRow: Bool { kind == "input" }
}

/// Longhouse input rows in held pages (`inputs=rows`). The server places
/// each input among the transcript rows; pages are joined by appending, so
/// the held list is kept true to that placement the way the web keeps it
/// (`settleInputItems`, web/src/shared/api/projectionInputs.ts).
enum InputRowItems {
    /// An input whose transcript row the list now holds (the row carries its
    /// request id) is gone; an input held twice stands once, where the later
    /// copy puts it (held rows come before rows a newer read added); an input
    /// waiting at the tail stays after every row, new ones included.
    static func settle(_ items: [SessionProjectionItem]) -> [SessionProjectionItem] {
        guard items.contains(where: \.isInputRow) else { return items }
        var echoed = Set<String>()
        var lastAt: [String: Int] = [:]
        for (index, item) in items.enumerated() {
            if let id = item.event?.inputOrigin?.clientRequestId, !id.isEmpty { echoed.insert(id) }
            if item.isInputRow { lastAt[item.id] = index }
        }
        var rows: [SessionProjectionItem] = []
        var tail: [SessionProjectionItem] = []
        for (index, item) in items.enumerated() {
            guard item.isInputRow else {
                rows.append(item)
                continue
            }
            guard let input = item.input, lastAt[item.id] == index else { continue }
            if let id = input.clientRequestId, echoed.contains(id) { continue }
            if item.placement == "tail" { tail.append(item) } else { rows.append(item) }
        }
        return rows + tail
    }
}

struct SessionProjectionResponse: Codable, Sendable {
    let rootSessionId: String
    let focusSessionId: String
    let headSessionId: String
    let pathSessionIds: [String]
    let items: [SessionProjectionItem]
    let total: Int
    let pageOffset: Int
    let branchMode: String
    let abandonedEvents: Int
    var generationId: String? = nil
    var nextCursor: String? = nil
    var hasMore: Bool? = nil
}

@propertyWrapper
struct FlexibleStringID: Codable, Hashable, Sendable {
    var wrappedValue: String?

    init(wrappedValue: String?) {
        self.wrappedValue = wrappedValue
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.singleValueContainer()
        if container.decodeNil() {
            wrappedValue = nil
        } else if let value = try? container.decode(String.self) {
            wrappedValue = value
        } else if let value = try? container.decode(Int.self) {
            wrappedValue = String(value)
        } else {
            throw DecodingError.typeMismatch(
                String.self,
                .init(codingPath: decoder.codingPath, debugDescription: "Expected string or integer identity")
            )
        }
    }

    func encode(to encoder: Encoder) throws {
        var container = encoder.singleValueContainer()
        try container.encode(wrappedValue)
    }
}

struct SessionWorkspaceRevision: Codable, Hashable, Sendable {
    @FlexibleStringID var latestEventId: String?
    let latestSessionUpdatedAt: String?
    let latestRuntimeSignalAt: String?
    let runtimeVersionSum: Int?
    let pauseRequestCount: Int?
    let pauseRequestFingerprint: String?
    let managedControlCount: Int?
    let managedControlFingerprint: String?
    let livePreviewUpdatedAt: String?
    let threadSessionCount: Int?
    let fingerprint: String
}

struct SessionWorkspaceResponse: Codable, Sendable {
    let session: SessionDetail
    let thread: SessionThreadResponse
    let projection: SessionProjectionResponse
    var workspaceRevision: SessionWorkspaceRevision? = nil

    var events: [SessionEvent] {
        projection.items.compactMap(\.event)
    }
}

struct SessionMobileTailResponse: Codable, Sendable {
    let session: SessionDetail
    let projection: SessionProjectionResponse
    @FlexibleStringID var snapshotEventId: String?
    var workspaceRevision: SessionWorkspaceRevision? = nil
    /// `start` when the server read a delta after the request cursor. An older
    /// server ignores the request's anchor and leaves this nil.
    var pageAnchor: String? = nil

    var events: [SessionEvent] {
        projection.items.compactMap(\.event)
    }
}

/// One immutable-render transcript page. `nextCursor` is opaque and already
/// generation-qualified by the Runtime Host; clients must never parse or
/// compare it.
struct SessionEventsPage: Codable, Sendable {
    let v: Int
    let sessionId: String
    let generationId: String
    let events: [SessionEvent]
    let nextCursor: String?
    let hasMore: Bool
    let total: Int
}

/// One event's full tool body, for a row a lite transcript page sent as a
/// preview (`/event-bodies`).
struct SessionEventBody: Sendable, Equatable {
    let id: String
    let cursor: String
    let toolInputJson: JSONValue?
    let toolOutputText: String?
    let toolPresentation: ToolPresentation?
}

struct SessionEventBodiesResponse: Sendable {
    let events: [SessionEventBody]
    /// Requested cursors that no longer name an event (the session was
    /// re-rendered since the page loaded); those rows keep their preview.
    let missing: [String]
}

struct SessionContinuationTarget: Codable, Hashable, Identifiable, Sendable {
    let deviceId: String
    let machineName: String
    let online: Bool
    let isOrigin: Bool
    let mechanism: String
    let defaultCwd: String
    let workspaces: [String]
    let providerAvailable: Bool
    var otherProviders: [String]? = nil
    let unavailableReason: String?

    var id: String { deviceId }
}

struct SessionContinuationTargetsResponse: Codable, Sendable {
    let provider: String
    let originDeviceId: String?
    let originMachineName: String?
    let targets: [SessionContinuationTarget]
}

struct SessionContinuation: Codable, Sendable {
    let sessionId: String
    let threadId: String
    let turnId: String
    let runId: String?
    let state: String
    let created: Bool
    let mechanism: String
    let targetDeviceId: String
    let targetMachineName: String
    let targetCwd: String
}

struct AgentHandoffPreview: Decodable, Sendable {
    let text: String
    let digest: String
    let estimatedTokens: Int
}

struct AgentHandoffRequest: Equatable, Sendable {
    let deviceId: String
    let provider: String
    let model: String?
    let cwd: String
    let message: String
    let digest: String
}

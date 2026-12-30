import Foundation
import SwiftUI
import UIKit
import WebKit
import OSLog

/// What native hands the transcript document. Rows are not built here: the
/// document runs the shared TypeScript presentation model
/// (`web/src/shared/session/model/presentTranscript.ts`) over the served
/// events, so this file carries only state the document cannot know: the
/// optimistic submitted inputs, which lite bodies were loaded, the server URL.
extension WebTranscriptView {
    struct WebTranscriptPayloadInput: Sendable {
        let serverURL: String?
        var provider: String? = nil
        let projectionItems: [SessionProjectionItem]
        let subagents: [SessionSubagent]
        let submittedInputs: [SubmittedInput]
        let errorMessage: String?
        let contentRevision: UInt64
        let transcriptReadThrough: String?
        let retryRevision: UInt64
        let sourceRevision: Int?
        let sourceOperation: String?
        var liteBodies = LiteBodyState()
        var atRest = false
        var work: TranscriptWork?
        /// The newest rows of its agents' own transcripts, by session id.
        var agentTails: [String: [SessionProjectionItem]] = [:]
    }

    /// When a steer the provider holds is read (`activity.live_work`).
    struct SteerDelivery: Hashable, Encodable, Sendable {
        var readAfterReply = false
        var canDeliverNow = false
    }

    /// The session's state as the document's live line reads it
    /// (`TranscriptWork` in types.ts). Nil where no line closes the transcript:
    /// the facts are not loaded, or the session is closed.
    struct TranscriptWork: Hashable, Encodable, Sendable {
        struct Task: Hashable, Encodable, Sendable {
            let id: String
            let status: String
            let description: String?
            let startedAt: String?
        }

        /// A subagent at work, or one of this turn that is back, for its branch
        /// under the live line (`Worker` in agentWave.ts).
        struct Agent: Hashable, Encodable, Sendable {
            /// The same before and after its transcript arrives.
            let key: String
            let sessionId: String?
            let nativeId: String?
            let title: String
            let depth: Int
            let status: String
            let step: String?
            let startedAt: String?
            let durationMs: Int?
            let calls: Int?
            let waitingOn: [String: Int]?
            let lastWords: String?
        }

        let working: Bool
        let waiting: Bool
        let turnStartedAt: String?
        let thinkingLabel: String?
        let registryObservedAt: String?
        let tasks: [Task]
        let agents: [Agent]
        /// How a steer the provider holds reads and what it offers.
        var steer = SteerDelivery()

        init?(detail: SessionDetail?, roster: SubagentRoster = SubagentRoster(), asOf now: Date = Date()) {
            guard let detail, !detail.isClosed else { return nil }
            let facts = detail.stateFacts
            let isWorking = detail.ledgerEvidence(asOf: now) == .working
            let isDelegated = facts.primary?.key == "delegated_work"
            working = isWorking && !isDelegated
            waiting = isWorking && isDelegated && facts.delegation?.blocksParent == true
            turnStartedAt = Self.turnStart(detail)
            thinkingLabel = facts.primary?.key == "compacting" ? facts.primary?.mainLabel : nil
            steer = SteerDelivery(
                readAfterReply: facts.activitySteerPoint == "reply_end",
                canDeliverNow: facts.activityCanDeliverNow
            )
            registryObservedAt = facts.delegation?.state == "unknown" ? nil : facts.delegation?.observedAt
            tasks = (facts.delegation?.items ?? []).map {
                Task(id: $0.id, status: $0.status, description: $0.description, startedAt: $0.startedAt ?? $0.firstObservedAt)
            }
            let branches = Self.branches(detail: detail, roster: roster, asOf: now)
            // Two agents may share the provider's id; then it names neither.
            let sharing = Dictionary(branches.compactMap(\.nativeId).map { ($0, 1) }, uniquingKeysWith: +)
            agents = branches.map { entry in
                let status = entry.status(at: now)
                let progress = entry.task?.nativeProgress
                return Agent(
                    key: entry.nativeId.flatMap { sharing[$0] == 1 ? "task:" + $0 : nil } ?? entry.id,
                    sessionId: entry.sessionId,
                    nativeId: entry.nativeId,
                    title: entry.title,
                    depth: entry.level - 1,
                    status: status.rawValue.lowercased(),
                    step: entry.step(at: now),
                    startedAt: entry.workingSince,
                    durationMs: progress?.durationMs ?? entry.child?.durationMs,
                    calls: entry.child.flatMap { $0.toolCalls > 0 ? $0.toolCalls : nil } ?? progress?.toolCount,
                    waitingOn: status == .running || status == .waiting ? entry.child?.metadata?.waitingOn : nil,
                    lastWords: entry.child?.lastVisibleTextPreview
                )
            }
        }

        private static func turnStart(_ detail: SessionDetail) -> String? {
            [detail.stateFacts.turn?.startedAt, detail.stateFacts.lastUserInputAt].compactMap { $0 }.max()
        }

        /// The agents this turn has at work or back. Once the session rests and
        /// none is at work they are history, and the transcript has it.
        static func branches(detail: SessionDetail?, roster: SubagentRoster, asOf now: Date = Date()) -> [SubagentRoster.Entry] {
            guard let detail, !detail.isClosed else { return [] }
            guard roster.listsAgents(at: now) || detail.ledgerEvidence(asOf: now) == .working else { return [] }
            return roster.branches(since: turnStart(detail).flatMap(LonghouseDateParser.parse), at: now)
        }
    }

    nonisolated static func preparedPayload(
        serverURL: String? = nil,
        provider: String? = nil,
        projectionItems: [SessionProjectionItem],
        subagents: [SessionSubagent] = [],
        submittedInputs: [SubmittedInput],
        errorMessage: String?,
        contentRevision: UInt64 = 0,
        transcriptReadThrough: String? = nil,
        retryRevision: UInt64 = 0,
        sourceRevision: Int? = nil,
        sourceOperation: String? = nil,
        liteBodies: LiteBodyState = LiteBodyState(),
        atRest: Bool = false,
        work: TranscriptWork? = nil,
        agentTails: [String: [SessionProjectionItem]] = [:]
    ) -> WebTranscriptPreparedPayload {
        let startedAt = Date()
        let data = payloadData(
            serverURL: serverURL,
            provider: provider,
            projectionItems: projectionItems,
            subagents: subagents,
            submittedInputs: submittedInputs,
            errorMessage: errorMessage,
            liteBodies: liteBodies,
            atRest: atRest,
            work: work,
            agentTails: agentTails
        )
        return WebTranscriptPreparedPayload(
            base64: data.base64EncodedString(),
            payloadByteSize: data.count,
            rowCount: projectionItems.count,
            latestItemId: nil,
            payloadFingerprint: Self.payloadFingerprint(data),
            prepareDurationMs: Int(Date().timeIntervalSince(startedAt) * 1000),
            contentRevision: contentRevision,
            transcriptReadThrough: transcriptReadThrough,
            retryRevision: retryRevision,
            sourceRevision: sourceRevision,
            sourceOperation: sourceOperation
        )
    }

    nonisolated static func preparedPayload(
        input: WebTranscriptPayloadInput
    ) -> WebTranscriptPreparedPayload {
        preparedPayload(
            serverURL: input.serverURL,
            provider: input.provider,
            projectionItems: input.projectionItems,
            subagents: input.subagents,
            submittedInputs: input.submittedInputs,
            errorMessage: input.errorMessage,
            contentRevision: input.contentRevision,
            transcriptReadThrough: input.transcriptReadThrough,
            retryRevision: input.retryRevision,
            sourceRevision: input.sourceRevision,
            sourceOperation: input.sourceOperation,
            liteBodies: input.liteBodies,
            atRest: input.atRest,
            work: input.work,
            agentTails: input.agentTails
        )
    }

    private nonisolated static func payloadFingerprint(_ data: Data) -> String {
        var hash: UInt64 = 0xcbf29ce484222325
        for byte in data {
            hash ^= UInt64(byte)
            hash &*= 0x100000001b3
        }
        return String(format: "%016llx", hash)
    }

    /// `{"errorMessage": ..., "projection": {items, subagents, serverUrl, provider, atRest, work, liteBodies, overlay}}`.
    /// The served models are encoded to the wire's snake_case; the envelope and
    /// the overlay rows are the document's own camelCase contract, so the
    /// parts are encoded separately and joined.
    nonisolated static func payloadData(
        serverURL: String?,
        provider: String? = nil,
        projectionItems: [SessionProjectionItem],
        subagents: [SessionSubagent],
        submittedInputs: [SubmittedInput],
        errorMessage: String?,
        liteBodies: LiteBodyState,
        atRest: Bool = false,
        work: TranscriptWork? = nil,
        agentTails: [String: [SessionProjectionItem]] = [:]
    ) -> Data {
        let wire = JSONEncoder.wire
        let plain = JSONEncoder()
        func part<T: Encodable>(_ value: T, _ encoder: JSONEncoder) -> Data {
            (try? encoder.encode(value)) ?? Data("null".utf8)
        }
        var out = Data()
        out.append(Data("{\"errorMessage\":".utf8))
        out.append(part(errorMessage, plain))
        out.append(Data(",\"projection\":{\"items\":".utf8))
        out.append(part(projectionItems, wire))
        out.append(Data(",\"subagents\":".utf8))
        out.append(part(subagents, wire))
        out.append(Data(",\"serverUrl\":".utf8))
        out.append(part(serverURL, plain))
        // WebKit's locale defaults can differ from the user's 24-Hour Time setting.
        let pattern = DateFormatter.dateFormat(fromTemplate: "j", options: 0, locale: .autoupdatingCurrent)
        out.append(Data(",\"hourCycle\":".utf8))
        out.append(part(pattern?.contains("a") == true ? "h12" : "h23", plain))
        out.append(Data(",\"timeZone\":".utf8))
        out.append(part(TimeZone.autoupdatingCurrent.identifier, plain))
        out.append(Data(",\"provider\":".utf8))
        out.append(part(provider, plain))
        out.append(Data(",\"atRest\":".utf8))
        out.append(part(atRest, plain))
        out.append(Data(",\"work\":".utf8))
        out.append(part(work, plain))
        out.append(Data(",\"agentTails\":".utf8))
        out.append(part(agentTails, wire))
        out.append(Data(",\"liteBodies\":".utf8))
        out.append(part(WebTranscriptLiteBodies(liteBodies), wire))
        out.append(Data(",\"overlay\":".utf8))
        out.append(part(overlayRows(projectionItems: projectionItems, submittedInputs: submittedInputs, provider: provider, steer: work?.steer ?? SteerDelivery()), plain))
        out.append(Data("}}".utf8))
        return out
    }

    /// Submitted inputs the served transcript does not yet hold. A durable
    /// user input (matched by session input id or client request id) is the
    /// transcript's own row now, so its optimistic twin is dropped.
    nonisolated static func overlayRows(
        projectionItems: [SessionProjectionItem],
        submittedInputs: [SubmittedInput],
        provider: String? = nil,
        steer: SteerDelivery = SteerDelivery()
    ) -> [WebTranscriptOverlayRow] {
        guard !submittedInputs.isEmpty else { return [] }
        let durable = durableUserInputIdentities(projectionItems)
        return submittedInputs
            .filter { !durable.contains($0) }
            .map { overlayRow($0, provider: provider, steer: steer) }
    }

    private nonisolated static func durableUserInputIdentities(
        _ projectionItems: [SessionProjectionItem]
    ) -> DurableUserInputIdentities {
        var sessionInputIds = Set<Int>()
        var clientRequestIds = Set<String>()
        for item in projectionItems {
            guard let event = item.event,
                  event.role == "user",
                  event.isHeadBranch,
                  let origin = event.inputOrigin else { continue }
            if let sessionInputId = origin.sessionInputId {
                sessionInputIds.insert(sessionInputId)
            }
            if let clientRequestId = origin.clientRequestId, !clientRequestId.isEmpty {
                clientRequestIds.insert(clientRequestId)
            }
        }
        return DurableUserInputIdentities(
            sessionInputIds: sessionInputIds,
            clientRequestIds: clientRequestIds
        )
    }

    private nonisolated static func overlayRow(
        _ input: SubmittedInput,
        provider: String?,
        steer: SteerDelivery
    ) -> WebTranscriptOverlayRow {
        let row: WebTranscriptOverlayItem
        if input.origin == "wake" || input.origin == "longhouse" {
            row = WebTranscriptOverlayItem(
                id: input.id,
                kind: "providerNotification",
                body: input.text,
                origin: input.origin == "longhouse" ? "longhouse" : nil,
                wake: input.origin == "wake" ? true : nil
            )
        } else {
            // Another sender's input is not this phone's to edit or discard:
            // the extra class keeps its styling and drops the row's actions.
            // One held for its machine reads in the attention colour.
            var status = input.phase.rawValue
            if input.waitingForMachine != nil { status += " waitingForMachine" }
            if input.awaitsAgent { status += " waitingForAgent" }
            if input.isServedReceipt { status += " served" }
            row = WebTranscriptOverlayItem(
                id: input.id,
                kind: "submitted",
                role: "user",
                subtitle: input.awaitsAgent && steer.readAfterReply
                    ? "Will be read when this reply ends"
                    : submittedStatus(input),
                receipt: submittedReceipt(input),
                body: input.text,
                status: status,
                attachments: input.attachmentSummaries,
                canRetry: input.canRetryAsFreshSend ? true : nil,
                canDeliverNow: input.delivery == "waiting_for_agent" && input.awaitsAgent && steer.canDeliverNow ? true : nil,
                command: overlayCommandPresentation(input, provider: provider)
            )
        }
        return WebTranscriptOverlayRow(
            row: row,
            inputId: input.inputRowId,
            createdAtMs: input.createdAt.timeIntervalSince1970 * 1000,
            phase: input.phase.rawValue
        )
    }

    private nonisolated static func overlayCommandPresentation(
        _ input: SubmittedInput,
        provider: String?
    ) -> WebTranscriptOverlayCommand? {
        guard let parsed = SlashCommandSupport.parseCommand(input.text) else { return nil }
        let token = "/\(parsed.name)"
        let providerLabel = SlashCommandSupport.providerDisplayName(provider)
        let tone: String
        let label: String
        var spinner = false
        var dot = false
        switch input.phase {
        case .submitting:
            tone = "wait"
            label = "Sending \(token)"
            spinner = true
        case .queued:
            tone = "wait"
            label = "Queued \(token)"
            dot = true
        case .failed, .notSent:
            tone = "bad"
            label = input.lastError.map { "✕ \($0)" } ?? "✕ \(token) was not sent"
        case .noAnswer, .stale, .needsUserDecision:
            tone = "wait"
            label = submittedStatus(input)
            dot = true
        case .working, .sent:
            if input.commandReply?.ran == true {
                tone = "ok"
                label = "✓ \(providerLabel) ran \(token)"
            } else if input.delivery == "starting"
                || (input.delivery == nil && input.phase == .working && input.deliveryStatus?.lowercased() != "delivered") {
                // A Console turn is starting its provider, which does not
                // hold the command yet (web's `startingProvider`).
                tone = "wait"
                label = "Sending \(token)"
                spinner = true
            } else if (provider ?? "").lowercased() == "cursor" {
                tone = "wait"
                label = "Typed into Cursor · Cursor doesn't confirm commands"
            } else if (provider ?? "").lowercased() == "antigravity" {
                tone = "wait"
                label = "Typed into Antigravity · waiting for it to confirm"
                dot = true
            } else {
                // Delivered with no reply here: the provider answered whoever
                // delivered it (the queue, a Console turn), so none is coming.
                tone = "ok"
                label = "✓ Sent \(token) to \(providerLabel)"
            }
        }
        return WebTranscriptOverlayCommand(
            name: parsed.name,
            token: token,
            bodyAfterToken: parsed.args,
            tone: tone,
            spinner: spinner ? true : nil,
            dot: dot ? true : nil,
            label: label
        )
    }

    /// The static mark under a sent message (`ReceiptMarkKind` in the
    /// document's `types.ts`): `sending` while only this phone has it, `saved`
    /// once Longhouse holds it, `delivered` once the agent does (for a steer,
    /// once the agent read it), `failed` when it did not arrive. One contract
    /// with web (OUTBOX_RECEIPT_MARK).
    nonisolated static func submittedReceipt(_ input: SubmittedInput) -> String {
        if input.awaitsAgent || input.isUnread { return "saved" }
        switch input.phase {
        case .submitting:
            // A receipt status means Longhouse answered for it.
            switch input.deliveryStatus?.lowercased() {
            case "queued", "delivering": return "saved"
            case "delivered": return "delivered"
            default: return "sending"
            }
        case .queued, .working:
            return input.deliveryStatus?.lowercased() == "delivered" ? "delivered" : "saved"
        case .sent: return "delivered"
        case .noAnswer: return "saved"
        case .stale: return input.deliveryStatus?.lowercased() == "delivered" ? "delivered" : "saved"
        case .notSent, .failed, .needsUserDecision: return "failed"
        }
    }

    /// The words beside the mark: none on the happy path (sending, saved,
    /// delivered), else what the exception is. One vocabulary with web
    /// (OUTBOX_STATE_LABEL in OutboxRow.tsx, which joins a label and its
    /// reason with ": "). Once the transcript echoes the message the
    /// optimistic row retires. Ambiguity is never a failure.
    nonisolated static func submittedStatus(_ input: SubmittedInput) -> String {
        let lastError = input.lastError
        if let machine = input.waitingForMachine,
           input.phase == .submitting || input.phase == .queued || input.phase == .working {
            return "Waiting for \(machine)"
        }
        switch input.phase {
        case .submitting:
            if lastError == HostLinkCopy.sendQueued { return HostLinkCopy.sendQueued }
            // A reason alone reads as a sentence ("Reconnecting to Longhouse").
            return lastError.map { $0.prefix(1).uppercased() + $0.dropFirst() } ?? ""
        case .queued, .working, .sent:
            // `sent` is terminal success, so delivered whatever an older
            // status said. A queued or running row follows its served receipt
            // (SessionViewModel syncs it); a running one with none yet is
            // Longhouse's until the provider takes it.
            if input.isUnread { return "Delivered, not confirmed read" }
            if input.awaitsAgent { return "Waiting for agent" }
            guard input.phase == .queued, (input.deliveryStatus ?? "queued").lowercased() == "queued" else { return "" }
            return (input.appliedIntent ?? input.intent).lowercased() == SessionInputIntent.followUp.rawValue
                ? "Follows up after this turn"
                : "Waiting to send"
        case .noAnswer: return "No answer from your machine: it may still reach the agent"
        case .stale: return "No recent signal from its machine, so its status is unknown"
        case .notSent: return "Not sent: couldn't reach Longhouse"
        case .failed: return lastError.map { "Not delivered: \($0)" } ?? "Not delivered"
        case .needsUserDecision:
            return lastError.map { "Needs choice: \($0)" } ?? "Needs choice"
        }
    }
}

struct DurableUserInputIdentities {
    let sessionInputIds: Set<Int>
    let clientRequestIds: Set<String>

    func contains(_ input: SubmittedInput) -> Bool {
        if let serverInputId = input.serverInputId,
           sessionInputIds.contains(serverInputId) {
            return true
        }
        return clientRequestIds.contains(input.clientRequestId)
    }
}

/// A row native owns and where it stands among the transcript's rows
/// (`OverlayRow` in the document's `types.ts`): where the input row `inputId`
/// names stands, or at the tail when the server has no row for it.
struct WebTranscriptOverlayRow: Encodable {
    let row: WebTranscriptOverlayItem
    let inputId: String?
    let createdAtMs: Double
    let phase: String
}

/// Slash-command presentation for an optimistic submitted overlay row.
struct WebTranscriptOverlayCommand: Encodable {
    let name: String
    let token: String
    let bodyAfterToken: String
    let tone: String
    var spinner: Bool? = nil
    var dot: Bool? = nil
    var label: String? = nil
}

/// The subset of the document's `TranscriptItem` native fills in.
struct WebTranscriptOverlayItem: Encodable {
    let id: String
    let kind: String
    var role: String? = nil
    var subtitle: String? = nil
    /// The submitted row's receipt mark: sending, saved, delivered or failed.
    var receipt: String? = nil
    var body: String? = nil
    var status: String? = nil
    var origin: String? = nil
    var wake: Bool? = nil
    /// Bounded attachment metadata; full bytes never cross the WebView boundary.
    var attachments: [SubmittedInputAttachmentSummary]? = nil
    /// A failed send the provider never read, so the row offers Retry.
    var canRetry: Bool? = nil
    var canDeliverNow: Bool? = nil
    var command: WebTranscriptOverlayCommand? = nil
    let collapsed = false
    let calls: [String] = []
}

/// Lite bodies loaded so far (`LiteBodiesPayload`), in wire form so the
/// document merges them over the previews its events carry.
struct WebTranscriptLiteBodies: Encodable {
    let bodies: [WebTranscriptEventBody]
    let loading: [String]
    let failed: [String]
    let unavailable: [String]

    init(_ state: LiteBodyState) {
        bodies = state.bodies.values.map(WebTranscriptEventBody.init)
        loading = Array(state.loading)
        failed = Array(state.failed)
        unavailable = Array(state.unavailable)
    }
}

struct WebTranscriptEventBody: Encodable {
    let id: String
    let cursor: String
    let toolInputJson: JSONValue?
    let toolOutputText: String?
    let toolPresentation: ToolPresentation?

    init(_ body: SessionEventBody) {
        id = body.id
        cursor = body.cursor
        toolInputJson = body.toolInputJson
        toolOutputText = body.toolOutputText
        toolPresentation = body.toolPresentation
    }
}

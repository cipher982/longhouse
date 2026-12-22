import Foundation

/// The raw value is the row status the transcript document draws
/// (web/src/embeds/ios-transcript/rows.ts). A send Longhouse has or may have
/// stays `submitting`, `queued` or `working` until its receipt settles.
enum SubmittedInputPhase: String, Sendable, Hashable {
    case submitting
    case working
    case sent
    case queued
    /// The receipt failed with a delivery-unknown code: the server gave up
    /// waiting for an echo, but the message may still reach the agent.
    case noAnswer
    /// A Console turn holds the message but its machine has sent no recent
    /// signal, so its status is unknown. Nothing failed and nothing is
    /// pressable; the row keeps reading its receipt.
    case stale
    /// Every POST failed in transport and the server has no receipt.
    case notSent
    case failed
    case needsUserDecision
}

/// Bounded metadata for an optimistic input row. Payload bytes remain in
/// PendingInputStore until terminal delivery confirmation; after that, only a
/// lightweight sent summary remains until the exact transcript echo arrives.
struct SubmittedInputAttachmentSummary: Encodable, Equatable, Sendable {
    let filename: String
    let mimeType: String
    let byteSize: Int
    /// Local URL of the upload, also resolvable after receipt confirmation.
    let thumbDataUrl: String?

    init(filename: String, mimeType: String, byteSize: Int, thumbDataUrl: String? = nil) {
        self.filename = String(filename.prefix(128))
        self.mimeType = String(mimeType.prefix(80))
        self.byteSize = max(0, byteSize)
        self.thumbDataUrl = thumbDataUrl
    }

}

enum SessionInputSendResult: Sendable, Equatable {
    case persistenceFailed
    case accepted
    case queued
    case unknown
    case rejected

    var shouldRestoreComposer: Bool { self == .persistenceFailed }

    var isSuccessfulHandoff: Bool {
        switch self {
        case .accepted, .queued: return true
        case .persistenceFailed, .unknown, .rejected: return false
        }
    }
}

struct SubmittedInput: Identifiable, Sendable {
    let id: String
    let clientRequestId: String
    let text: String
    let origin: String
    /// The intent this client sent.
    let intent: String
    /// The intent the server applied, from its receipt: `steer` when an
    /// `auto` send entered a running turn. Nil until a response or receipt says.
    var appliedIntent: String?
    let attachmentSummaries: [SubmittedInputAttachmentSummary]
    var phase: SubmittedInputPhase
    var serverInputId: Int?
    var liveInputId: String?
    var turnId: String?
    var runId: String?
    var delivery: String?
    var deliveryStatus: String?
    var linkedEventId: String?
    /// When the linked event happened (its receipt's `event_at`, else the send time).
    var linkedEventAt: Date?
    var lastError: String?
    let createdAt: Date
    /// The server's input row for this input (`inputs=rows`), by identity;
    /// nil while the server has no row for it.
    var inputRowId: String? = nil
    /// Where that row stands: `anchored` among the transcript rows, `tail`
    /// below every row, live ones included. A row with neither waits at the
    /// tail, above a live reply that may be answering it.
    var inputRowPlacement: String? = nil
    /// The server placed it among the rows: past a steer's steer point.
    var isAnchoredRow: Bool { inputRowPlacement == "anchored" }
    /// Its turn ended with no sign the agent read it (a steer).
    var isUnread: Bool { delivery == "unread" }
    /// A steer on its way to the agent, which has not read it: it stays below
    /// all work and pulses. Only its transcript row says it was read.
    var awaitsAgent: Bool {
        guard origin == "user",
              (appliedIntent ?? intent).lowercased() == SessionInputIntent.steer.rawValue,
              waitingForMachine == nil, linkedEventId == nil, !isAnchoredRow,
              !isUnread, delivery != "delivered"
        else { return false }
        switch phase {
        case .sent: return true
        case .queued: return (deliveryStatus ?? "queued").lowercased() != "queued"
        case .working: return deliveryStatus?.lowercased() != "queued"
        default: return false
        }
    }
    /// Another sender's input, served as a row: not this phone's to edit,
    /// retry or discard.
    var isServedReceipt = false
    /// The server's verdict on a `.failed` row: the failure happened before the
    /// provider read the message (`retryable` / `last_error_retryable`).
    var retryable = false
    /// Immediate provider reply when this send was a slash command.
    var commandReply: InputCommandReply? = nil
    /// The machine's name while Longhouse holds this send for that machine to
    /// connect ("Waiting for cinder"); nil otherwise.
    var waitingForMachine: String? = nil

    /// A Console turn is starting its provider for this send, which the
    /// provider does not hold yet: the agent's side says "Starting OMP on cube".
    var startsProvider: Bool {
        if let delivery {
            return origin == "user" && delivery == "starting"
        }
        return phase == .working
            && waitingForMachine == nil
            && (appliedIntent ?? intent).lowercased() != SessionInputIntent.steer.rawValue
            && (deliveryStatus ?? "delivering").lowercased() == "delivering"
    }

    /// A failed send the provider never read: Retry sends it again under a
    /// new request id (the old id already names a terminal failure).
    var canRetryAsFreshSend: Bool {
        phase == .failed && !isServedReceipt && retryable
    }

    init(
        id: String,
        clientRequestId: String,
        text: String,
        origin: String = "user",
        intent: String,
        appliedIntent: String? = nil,
        attachmentSummaries: [SubmittedInputAttachmentSummary] = [],
        phase: SubmittedInputPhase,
        serverInputId: Int?,
        liveInputId: String? = nil,
        turnId: String? = nil,
        runId: String? = nil,
        delivery: String? = nil,
        deliveryStatus: String? = nil,
        linkedEventId: String? = nil,
        linkedEventAt: Date? = nil,
        lastError: String?,
        createdAt: Date
    ) {
        self.id = id
        self.clientRequestId = clientRequestId
        self.text = text
        self.origin = origin
        self.intent = intent
        self.appliedIntent = appliedIntent
        self.attachmentSummaries = attachmentSummaries
        self.phase = phase
        self.serverInputId = serverInputId
        self.liveInputId = liveInputId
        self.turnId = turnId
        self.runId = runId
        self.delivery = delivery
        self.deliveryStatus = deliveryStatus
        self.linkedEventId = linkedEventId
        self.linkedEventAt = linkedEventAt
        self.lastError = lastError
        self.createdAt = createdAt
    }
}

struct TurnEndedInput: Equatable, Sendable {
    let clientRequestId: String
    let text: String
}

/// What the loaded transcript says about sends: which rows it holds, and up to when.
struct LoadedTranscript: Sendable {
    /// Ids of the loaded user rows on the head branch.
    var eventIds: Set<String> = []
    /// Request ids the server stamped on loaded user rows (`input_origin`).
    var requestIds: Set<String> = []
    /// The newest saved row's time (live previews excluded), nil when nothing is loaded.
    var newest: Date?

    init(events: [SessionEvent]) {
        for event in events where event.eventOrigin != "live_provisional" {
            if let at = LonghouseDateParser.parse(event.timestamp), newest.map({ at > $0 }) ?? true {
                newest = at
            }
            guard event.role == "user", event.isHeadBranch else { continue }
            eventIds.insert(event.id)
            if let id = event.inputOrigin?.clientRequestId { requestIds.insert(id) }
        }
    }

    init(items: [SessionProjectionItem]) {
        self.init(events: items.compactMap(\.event))
        // A row with no event (a folded group) still says how far the page reaches.
        for item in items where item.event == nil && !item.isInputRow {
            if let at = LonghouseDateParser.parse(item.timestamp), newest.map({ at > $0 }) ?? true {
                newest = at
            }
        }
    }
}

/// A delivered user send or steer is shown exactly once: by its transcript row
/// when the provider recorded it, otherwise by its input row, on every client
/// and not only the one that sent it. The server decides which inputs are rows
/// and where each one stands (`inputs=rows`, runtime-host
/// `transcript/input_rows.rs`); the app draws them there, as the web does.
/// Text is never compared: the server's linker owns that for providers that
/// carry no id.
enum UnrecordedInputs {
    nonisolated static let lostDetail = "the run ended before the agent read it"
    nonisolated private static let terminalTurnStates: Set<String> = ["completed", "failed", "cancelled"]
    /// A Console turn that started and has not ended. Another sender's queued
    /// turn is the queue line's (`QueuedInputIndicator`), not a bubble.
    nonisolated private static let runningTurnStates: Set<String> = ["starting", "active", "draining"]

    /// Delivery is over: delivered, and no Console turn still runs on it.
    nonisolated static func isSettledDelivery(_ receipt: SessionInputReceipt) -> Bool {
        guard receipt.status == "delivered" else { return false }
        guard let turnState = receipt.turnState else { return true }
        return terminalTurnStates.contains(turnState)
    }

    /// Handed to the provider, then its run failed before it became a row.
    nonisolated static func failedBeforeRecorded(_ receipt: SessionInputReceipt) -> Bool {
        receipt.status == "delivered" && receipt.turnState == "failed"
    }

    /// Whether the loaded transcript shows a send linked to `eventId`: the
    /// event is loaded, or it is no newer than the newest saved row this page
    /// has read (on an older page, or drawn as something other than a user
    /// message). A linked event newer than everything read has not reached
    /// this page yet, so the send keeps its row until it does: the Stop-hook
    /// steer read after a reply that was saved after it was sent (2026-12-08).
    /// `at` is the event's time, or the send's for a receipt linked before the
    /// server recorded event times.
    nonisolated static func linkedEventShown(eventId: String, at: Date?, loaded: LoadedTranscript) -> Bool {
        if loaded.eventIds.contains(eventId) { return true }
        guard let at, let newest = loaded.newest else { return false }
        return at <= newest
    }

    /// Whether the loaded transcript shows this send, so its own row must not.
    nonisolated static func transcriptShows(_ receipt: SessionInputReceipt, loaded: LoadedTranscript) -> Bool {
        if let id = receipt.clientRequestId, loaded.requestIds.contains(id) { return true }
        guard let eventId = receipt.eventId else { return false }
        let at = (receipt.eventAt ?? receipt.createdAt).flatMap(LonghouseDateParser.parse)
        return linkedEventShown(eventId: eventId, at: at, loaded: loaded)
    }

    private nonisolated static let completionPrefixes = ["Background task finished: ", "Background agent finished: "]
    /// A wake summary of exactly these lengths was cut by a producer: the engine
    /// keeps 180 scalars of a Claude task summary (claude_print.rs), catalogd 512
    /// (`_wake_trigger_summary`). Only then may it match a longer native result.
    private nonisolated static let cappedSummaryScalars: Set<Int> = [180, 512]

    /// The server folds notification whitespace (`" ".join(value.split())`);
    /// the wake receipt is only stripped. Fold both so wrapped summaries compare.
    private nonisolated static func foldedWhitespace(_ value: String) -> String {
        value.split(whereSeparator: \.isWhitespace).joined(separator: " ")
    }

    /// Claude records a completion in its transcript and Longhouse separately
    /// records the wake that delivered it. Their DTOs have no shared task id.
    /// Only an unambiguous exact body within the delivery window is redundant.
    private nonisolated static func shownByNotifications(
        receipts: [SessionInputReceipt],
        events: [SessionEvent]
    ) -> Set<String> {
        let wakes = receipts.compactMap { receipt -> (id: String, text: String, capped: Bool, at: Date)? in
            guard receipt.origin == "wake",
                  let id = receipt.clientRequestId,
                  let text = receipt.text,
                  let prefix = completionPrefixes.first(where: { text.hasPrefix($0) }),
                  let at = receipt.createdAt.flatMap(LonghouseDateParser.parse)
            else { return nil }
            let summary = String(text.dropFirst(prefix.count))
            return (id, foldedWhitespace(summary), cappedSummaryScalars.contains(summary.unicodeScalars.count), at)
        }
        let notices = events.compactMap { event -> (text: String, at: Date)? in
            guard event.isHeadBranch, event.interactionKind == "provider_notification",
                  let text = event.contentText,
                  let at = LonghouseDateParser.parse(event.timestamp)
            else { return nil }
            // Producers cut the receipt summary in Unicode scalars, not Swift
            // graphemes, so a capped summary is compared as a scalar prefix while
            // the native row keeps its complete result for expansion.
            return (foldedWhitespace(text), at)
        }
        // Observed receipt lag: 0.189–4.107 s; 5 s adds 0.893 s of margin.
        // Do not infer identity for repeated or differently worded completions.
        func matches(_ wake: (id: String, text: String, capped: Bool, at: Date), _ notice: (text: String, at: Date)) -> Bool {
            let lag = wake.at.timeIntervalSince(notice.at)
            guard lag >= 0, lag <= 5, !wake.text.isEmpty else { return false }
            return wake.text == notice.text
                || (wake.capped && notice.text.unicodeScalars.starts(with: wake.text.unicodeScalars))
        }
        var shown = Set<String>()
        for wake in wakes {
            var match: Int?
            var ambiguous = false
            for index in notices.indices where matches(wake, notices[index]) {
                if match != nil { ambiguous = true; break }
                match = index
            }
            guard !ambiguous, let match,
                  !wakes.contains(where: { $0.id != wake.id && matches($0, notices[match]) })
            else { continue }
            shown.insert(wake.id)
        }
        return shown
    }

    /// The server's input rows this phone draws, where the server placed
    /// them: another sender's sends and steers, background completions and
    /// Longhouse notices. `rows` are the settled input rows of the loaded
    /// pages, in order; an input on a page not loaded yet is not here, so it
    /// waits for that page. Each row's state is its own: reads keep the rows
    /// that may still change fresh. `receipts` (the detail's list, which a
    /// compact update can leave behind the rows) only says which inputs are
    /// linked to their transcript row now, and those are not drawn again.
    /// `excluding` is this client's own sends, which draw themselves at their
    /// row (`ownInputsAtRows`). A queued or failed send of another device is
    /// the queue line's (`QueuedInputIndicator`), not a bubble.
    /// `machineName` names the machine a waiting message waits for, whichever
    /// device sent it.
    nonisolated static func servedInputs(
        rows: [SessionProjectionItem],
        receipts: [SessionInputReceipt] = [],
        notificationEvents: [SessionEvent] = [],
        excluding ownClientRequestIds: Set<String>,
        machineName: String? = nil
    ) -> [SubmittedInput] {
        // A link never reverts, so a detail list older than the rows is still
        // right about one.
        let linked = Set(receipts.compactMap { $0.eventId == nil ? nil : $0.identity })
        let served = rows.compactMap { row -> (receipt: SessionInputReceipt, placement: String)? in
            guard row.isInputRow, let input = row.input, let identity = input.identity,
                  // Linked: the transcript row is this input now (the web's
                  // `inTranscript`), whether or not this page has read that row.
                  input.eventId == nil, !linked.contains(identity)
            else { return nil }
            return (input, row.placement == "tail" ? "tail" : "anchored")
        }
        let shownByNotice = shownByNotifications(receipts: served.map(\.receipt), events: notificationEvents)
        return served.compactMap { receipt, placement in
            let origin = receipt.origin ?? "user"
            let isNotice = origin == "wake" || origin == "longhouse"
            let turnRunning = !isNotice && receipt.turnState.map(runningTurnStates.contains) == true
            guard origin == "user" || isNotice,
                  isNotice || turnRunning || isSettledDelivery(receipt),
                  let identity = receipt.identity,
                  receipt.clientRequestId.map({ !ownClientRequestIds.contains($0) && !shownByNotice.contains($0) }) ?? true,
                  let text = receipt.text, !text.isEmpty
            else { return nil }
            let lost = !isNotice && failedBeforeRecorded(receipt)
            var input = SubmittedInput(
                id: "receipt:\(identity)",
                clientRequestId: receipt.clientRequestId ?? identity,
                text: text,
                origin: origin,
                intent: receipt.intent,
                phase: lost ? .failed : turnRunning ? .working : .sent,
                serverInputId: receipt.inputId,
                liveInputId: receipt.liveInputId,
                delivery: receipt.delivery,
                deliveryStatus: receipt.status,
                lastError: lost ? lostDetail : nil,
                createdAt: receipt.createdAt.flatMap(LonghouseDateParser.parse) ?? .distantPast
            )
            input.isServedReceipt = true
            input.inputRowId = identity
            input.inputRowPlacement = placement
            if receipt.waitingForMachine, !isNotice {
                input.waitingForMachine = machineName ?? "your machine"
            }
            return input
        }
    }

    /// This phone's own sends stand where the server placed their input rows;
    /// one the server keeps at the tail, or has no row for yet, waits there.
    nonisolated static func ownInputsAtRows(
        _ inputs: [SubmittedInput],
        rows: [SessionProjectionItem]
    ) -> [SubmittedInput] {
        var placements: [String: String] = [:]
        for row in rows where row.isInputRow {
            guard let id = row.input?.clientRequestId, !id.isEmpty else { continue }
            placements[id] = row.placement == "tail" ? "tail" : "anchored"
        }
        return inputs.map { input in
            var placed = input
            placed.inputRowPlacement = placements[input.clientRequestId]
            placed.inputRowId = placed.inputRowPlacement == nil ? nil : input.clientRequestId
            return placed
        }
    }
}

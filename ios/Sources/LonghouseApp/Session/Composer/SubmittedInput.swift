import Foundation
import UIKit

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
    /// A small JPEG data URL of the image, so the pending row shows the
    /// picture before the transcript echoes it. Nil when the bytes are gone
    /// (a restored summary) or do not decode.
    let thumbDataUrl: String?

    init(filename: String, mimeType: String, byteSize: Int, thumbDataUrl: String? = nil) {
        self.filename = String(filename.prefix(128))
        self.mimeType = String(mimeType.prefix(80))
        self.byteSize = max(0, byteSize)
        self.thumbDataUrl = thumbDataUrl
    }

    init(_ attachment: ComposerAttachment) {
        self.init(
            filename: attachment.filename,
            mimeType: attachment.mimeType,
            byteSize: attachment.byteSize,
            thumbDataUrl: Self.thumbDataURL(attachment.thumbnail ?? UIImage(data: attachment.data))
        )
    }

    init(_ attachment: PendingInputIntent.Attachment) {
        self.init(
            filename: attachment.filename,
            mimeType: attachment.mimeType,
            byteSize: attachment.data.count,
            thumbDataUrl: Self.thumbDataURL(UIImage(data: attachment.data))
        )
    }

    /// Longest side 360 px: sharp at the row's 140 pt thumb on a 3x screen
    /// is not needed, and this keeps the data URL near 20 KB per image.
    static let thumbMaxPixels: CGFloat = 360

    static func thumbDataURL(_ image: UIImage?) -> String? {
        guard let image, image.size.width > 0, image.size.height > 0 else { return nil }
        let scale = min(1, thumbMaxPixels / max(image.size.width * image.scale, image.size.height * image.scale))
        let size = CGSize(
            width: max(1, (image.size.width * image.scale * scale).rounded()),
            height: max(1, (image.size.height * image.scale * scale).rounded())
        )
        let format = UIGraphicsImageRendererFormat()
        format.scale = 1
        format.opaque = true
        let small = UIGraphicsImageRenderer(size: size, format: format).image { _ in
            image.draw(in: CGRect(origin: .zero, size: size))
        }
        guard let jpeg = small.jpegData(compressionQuality: 0.7) else { return nil }
        return "data:image/jpeg;base64," + jpeg.base64EncodedString()
    }

    init(_ summary: PendingInputIntent.AttachmentSummary) {
        self.init(filename: summary.filename, mimeType: summary.mimeType, byteSize: summary.byteSize)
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
    /// When this send's Console turn actually began (server clock), immutable
    /// once assigned. A queued send's `createdAt` can predate it.
    var turnStartedAt: Date? = nil
    /// The turn start on the executing machine's clock, the clock transcript
    /// rows carry. When present it replaces `turnStartedAt` for placement.
    var turnTranscriptStartedAt: Date? = nil
    var deliveryStatus: String?
    var linkedEventId: String?
    /// When the linked event happened (its receipt's `event_at`, else the send time).
    var linkedEventAt: Date?
    var lastError: String?
    let createdAt: Date
    /// A served receipt the transcript does not show, standing among the
    /// transcript rows instead of at the tail.
    var placedAtSendTime = false
    /// Where a placed row stands; nil uses `createdAt`, a queued Console send
    /// uses the turn it actually started.
    var placedAt: Date? = nil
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
        phase == .working
            && waitingForMachine == nil
            && (appliedIntent ?? intent).lowercased() != SessionInputIntent.steer.rawValue
            && (deliveryStatus ?? "delivering").lowercased() == "delivering"
    }

    /// A failed send the provider never read: Retry sends it again under a
    /// new request id (the old id already names a terminal failure).
    var canRetryAsFreshSend: Bool {
        phase == .failed && !placedAtSendTime && retryable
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
    /// The newest loaded user row's time on the head branch, nil when none is loaded.
    var newestUser: Date?

    init(events: [SessionEvent]) {
        for event in events where event.eventOrigin != "live_provisional" {
            if let at = LonghouseDateParser.parse(event.timestamp), newest.map({ at > $0 }) ?? true {
                newest = at
            }
            guard event.role == "user", event.isHeadBranch else { continue }
            if let at = LonghouseDateParser.parse(event.timestamp), newestUser.map({ at > $0 }) ?? true {
                newestUser = at
            }
            eventIds.insert(event.id)
            if let id = event.inputOrigin?.clientRequestId { requestIds.insert(id) }
        }
    }

    init(items: [SessionProjectionItem]) {
        self.init(events: items.compactMap(\.event))
        // A row with no event (a folded group) still says how far the page reaches.
        for item in items where item.event == nil {
            if let at = LonghouseDateParser.parse(item.timestamp), newest.map({ at > $0 }) ?? true {
                newest = at
            }
        }
    }
}

/// A delivered user send or steer is shown exactly once: by its transcript row
/// when the provider recorded it, otherwise by its served receipt, on every
/// client and not only the one that sent it. Which one is decided from server
/// facts alone (the receipt's link and the ids the server stamps on a row), as
/// on the web (web/src/features/session/chat/unrecordedInputs.ts). Text is never
/// compared: the server's linker owns that for providers that carry no id.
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

    /// The page has read a saved row newer than this send. Until it has, a
    /// delivered send with no event may still get one, so it is not yet placed
    /// at its send time among the transcript rows.
    nonisolated static func sentBeforeNewestRow(_ createdAt: Date, loaded: LoadedTranscript) -> Bool {
        guard let newest = loaded.newest else { return false }
        return createdAt <= newest
    }

    /// A delivered steer whose row has not been written yet. Claude reads a
    /// steer at its next tool boundary or at its Stop hook, so the row lands
    /// later in the turn it was sent into, after rows saved since it was sent:
    /// it waits at the tail while that turn runs. The turn is over once the
    /// session stops or a newer user row starts another; then the steer stands
    /// at its send time. Same rule as the web's `steerAwaitingRow`.
    nonisolated static func steerAwaitingRow(
        _ receipt: SessionInputReceipt,
        createdAt: Date,
        loaded: LoadedTranscript,
        sessionRunning: Bool
    ) -> Bool {
        guard sessionRunning, receipt.intent == "steer", receipt.eventId == nil else { return false }
        guard let newestUser = loaded.newestUser else { return true }
        return createdAt >= newestUser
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

    /// Served receipts the transcript does not show, including background
    /// completions and Longhouse notices. A notice, or a delivered send the
    /// transcript has moved past without recording, stands at its send time
    /// among the transcript rows; a send whose event this page has not read
    /// yet waits at the tail, where that event will land. So does a send whose
    /// Console turn is still running with no event yet: OMP writes a new
    /// session's transcript only when its first turn ends, so another client's
    /// prompt had no row while the reply streamed (2026-12-09), as on the web
    /// (`buildOutboxEntries`, NONTERMINAL_CONSOLE_TURN_STATES). `excluding` is this
    /// client's own optimistic rows, which still render themselves.
    /// `loadedFrom` is the first loaded row's time while older rows remain
    /// unloaded: a receipt older than it waits for that page instead of
    /// claiming the top. `machineName` names the machine a waiting message
    /// waits for, whichever device sent it.
    nonisolated static func placedInputs(
        receipts: [SessionInputReceipt],
        loaded: LoadedTranscript,
        notificationEvents: [SessionEvent] = [],
        excluding ownClientRequestIds: Set<String>,
        loadedFrom: Date? = nil,
        sessionRunning: Bool = false,
        machineName: String? = nil
    ) -> [SubmittedInput] {
        let shownByNotice = shownByNotifications(receipts: receipts, events: notificationEvents)
        return receipts.compactMap { receipt in
            let origin = receipt.origin ?? "user"
            let isNotice = origin == "wake" || origin == "longhouse"
            let linked = !isNotice && receipt.eventId != nil
            let turnRunning = !isNotice && !linked && receipt.turnState.map(runningTurnStates.contains) == true
            guard origin == "user" || isNotice,
                  isNotice || linked || turnRunning || isSettledDelivery(receipt),
                  let id = receipt.clientRequestId,
                  !transcriptShows(receipt, loaded: loaded),
                  !shownByNotice.contains(id),
                  !ownClientRequestIds.contains(id),
                  let text = receipt.text, !text.isEmpty
            else { return nil }
            let createdAt = receipt.createdAt.flatMap(LonghouseDateParser.parse)
            // An undated notice remains visible without inventing its order.
            // User receipts still require a readable time for placement.
            guard isNotice || createdAt != nil
            else { return nil }
            let isSteer = receipt.intent.lowercased() == "steer"
            let turnStart = receipt.placementTurnStartedAt.flatMap(LonghouseDateParser.parse)
            let transcriptTurnStart = receipt.turnTranscriptStartedAt
                .flatMap(LonghouseDateParser.parse)
            let placementAnchor = createdAt.map { created in
                if !isSteer, let transcriptTurnStart { return transcriptTurnStart }
                return !isSteer ? max(created, turnStart ?? created) : created
            }
            if let placementAnchor, let loadedFrom, placementAnchor < loadedFrom { return nil }
            let lost = !isNotice && !linked && failedBeforeRecorded(receipt)
            var input = SubmittedInput(
                id: "receipt:\(id)",
                clientRequestId: id,
                text: text,
                origin: origin,
                intent: receipt.intent,
                phase: lost ? .failed : turnRunning ? .working : .sent,
                serverInputId: nil,
                deliveryStatus: receipt.status,
                linkedEventId: receipt.eventId,
                lastError: lost ? lostDetail : nil,
                createdAt: createdAt ?? .distantPast
            )
            if receipt.waitingForMachine, !isNotice, !linked {
                input.waitingForMachine = machineName ?? "your machine"
            }
            if isNotice || lost {
                input.placedAtSendTime = true
            } else if let createdAt {
                if turnRunning && receipt.intent.lowercased() != "steer" {
                    // The provider has this send in a running Console turn. Its
                    // reply rows may be saved before its own row exists, so
                    // stand it at the turn's start instead of under its reply.
                    let anchor = placementAnchor ?? createdAt
                    if sentBeforeNewestRow(anchor, loaded: loaded) {
                        input.placedAtSendTime = true
                        input.placedAt = anchor
                    }
                } else if !linked && !turnRunning,
                          let placementAnchor,
                          sentBeforeNewestRow(placementAnchor, loaded: loaded),
                          !steerAwaitingRow(receipt, createdAt: createdAt, loaded: loaded, sessionRunning: sessionRunning) {
                    input.placedAtSendTime = true
                    input.placedAt = placementAnchor
                }
            }
            return input
        }
    }

    /// This phone's own accepted send in a running Console turn follows the
    /// same rule as a served receipt: once the transcript has rows after it,
    /// it stands at the turn's start rather than under those rows.
    nonisolated static func placeOwnInput(
        _ input: SubmittedInput,
        loaded: LoadedTranscript
    ) -> SubmittedInput {
        guard let turnStartedAt = input.turnTranscriptStartedAt ?? input.turnStartedAt,
              input.turnId != nil,
              input.phase == .working || input.phase == .sent,
              (input.appliedIntent ?? input.intent).lowercased() != "steer"
        else { return input }
        let anchor = input.turnTranscriptStartedAt ?? max(input.createdAt, turnStartedAt)
        guard sentBeforeNewestRow(anchor, loaded: loaded) else { return input }
        var placed = input
        placed.placedAtSendTime = true
        placed.placedAt = anchor
        return placed
    }
}

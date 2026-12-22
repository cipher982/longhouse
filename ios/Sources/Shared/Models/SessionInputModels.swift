import Foundation
import SwiftUI

/// Immediate HTTP handoff and durable record ownership are separate facts.
/// `outcome` remains the former; this disposition is the latter.
enum SessionInputDisposition: String, Codable, Sendable {
    case accepted
    case rejected
    case unknown
}

/// Outcome returned from POST /api/sessions/{id}/input.
///
/// - `sent`: Longhouse dispatched the message to the live session immediately.
/// - `queued`: Longhouse holds the message durably and delivers it later: a
///   follow-up after the running turn ends, or a send waiting its turn.
/// - `unknown`: provider handoff may have happened, but Longhouse cannot
///   confirm delivery; the client must retain the same operation identity.
enum SessionInputOutcome: String, Codable, Sendable {
    case sent
    case queued
    case unknown
}

/// What the sender asked for. Send is `auto`: the server steers a running
/// turn at its next steer point or starts a turn when the agent is idle.
/// `followUp` is the rare explicit choice to wait until the running turn ends
/// and then start the next one.
enum SessionInputIntent: String, Codable, Sendable {
    case auto
    case followUp = "follow_up"
    case steer
}

enum SessionInputStatus: String, Codable, Sendable {
    case queued
    case delivering
    case delivered
    case cancelled
    case failed
}

struct QueuedInputSummary: Codable, Sendable, Identifiable {
    var id: String {
        liveInputId ?? archiveInputId.map(String.init) ?? text
    }

    let archiveInputId: Int?
    let liveInputId: String?
    /// The identity of the operation that created this row. A message another
    /// sender queued (an agent's `continue`, the web, a second phone) carries one
    /// this client never minted, which is how a queue count is split into what
    /// this phone sent and what it did not.
    let clientRequestId: String?
    let text: String
    let intent: SessionInputIntent
    let status: SessionInputStatus
    /// The stored failure, `<code>: <detail>`: for logic, never shown.
    let lastError: String?
    let lastErrorCode: String?
    /// The server's plain sentence for a person; show this.
    let lastErrorMessage: String?
    let createdAt: String?

    /// A steer refused because its turn had ended is never a failure of its
    /// own: the server started a turn with the words, or the user chose.
    var isEndedTurnSteer: Bool {
        intent == .steer && (lastErrorCode ?? Self.code(of: lastError)) == "turn_ended"
    }

    static func code(of stored: String?) -> String? {
        guard let stored else { return nil }
        return stored.split(separator: ":", maxSplits: 1).first
            .map { $0.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() }
    }

    enum CodingKeys: String, CodingKey {
        case archiveInputId = "id"
        case liveInputId
        case clientRequestId
        case text
        case intent
        case status
        case lastError
        case lastErrorCode
        case lastErrorMessage
        case createdAt
    }

    init(
        id: Int?,
        liveInputId: String? = nil,
        clientRequestId: String? = nil,
        text: String,
        intent: SessionInputIntent,
        status: SessionInputStatus,
        lastError: String?,
        lastErrorCode: String? = nil,
        lastErrorMessage: String? = nil,
        createdAt: String?
    ) {
        self.archiveInputId = id
        self.liveInputId = liveInputId
        self.clientRequestId = clientRequestId
        self.text = text
        self.intent = intent
        self.status = status
        self.lastError = lastError
        self.lastErrorCode = lastErrorCode
        self.lastErrorMessage = lastErrorMessage
        self.createdAt = createdAt
    }
}

struct SessionInputResponse: Codable, Sendable {
    let outcome: SessionInputOutcome
    let disposition: SessionInputDisposition
    let deliveryStatus: String?
    let inputId: Int?
    let liveInputId: String?
    let clientRequestId: String?
    let turn: ConsoleTurnReceipt?
    let intent: SessionInputIntent
    let queued: [QueuedInputSummary]
    let command: InputCommandReply?
    let receipt: SessionInputReceiptState?

    init(
        outcome: SessionInputOutcome,
        disposition: SessionInputDisposition? = nil,
        deliveryStatus: String? = nil,
        inputId: Int?,
        liveInputId: String? = nil,
        clientRequestId: String?,
        turn: ConsoleTurnReceipt? = nil,
        intent: SessionInputIntent,
        queued: [QueuedInputSummary],
        command: InputCommandReply? = nil,
        receipt: SessionInputReceiptState? = nil
    ) {
        self.outcome = outcome
        self.disposition = disposition ?? (outcome == .unknown ? .unknown : .accepted)
        self.deliveryStatus = deliveryStatus
        self.inputId = inputId
        self.liveInputId = liveInputId
        self.clientRequestId = clientRequestId
        self.turn = turn
        self.intent = intent
        self.queued = queued
        self.command = command
        self.receipt = receipt
    }
    private enum CodingKeys: String, CodingKey {
        case outcome
        case disposition
        case deliveryStatus
        case inputId
        case liveInputId
        case clientRequestId
        case turn
        case intent
        case queued
        case command
        case receipt
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        let outcome = try container.decode(SessionInputOutcome.self, forKey: .outcome)
        self.init(
            outcome: outcome,
            disposition: try container.decodeIfPresent(SessionInputDisposition.self, forKey: .disposition),
            deliveryStatus: try container.decodeIfPresent(String.self, forKey: .deliveryStatus),
            inputId: try container.decodeIfPresent(Int.self, forKey: .inputId),
            liveInputId: try container.decodeIfPresent(String.self, forKey: .liveInputId),
            clientRequestId: try container.decodeIfPresent(String.self, forKey: .clientRequestId),
            turn: try container.decodeIfPresent(ConsoleTurnReceipt.self, forKey: .turn),
            intent: try container.decode(SessionInputIntent.self, forKey: .intent),
            queued: try container.decodeIfPresent([QueuedInputSummary].self, forKey: .queued) ?? [],
            command: try container.decodeIfPresent(InputCommandReply.self, forKey: .command),
            receipt: try container.decodeIfPresent(SessionInputReceiptState.self, forKey: .receipt)
        )
    }

    var pendingInputCount: Int {
        queued.filter { $0.status == .queued }.count
    }

    /// Queued messages this client did not submit. The queue is shared by every
    /// sender into a session, so a count that includes an agent's parked message
    /// reads as a phantom: one message sent, "two queued", and only one visible.
    func queuedElsewhereCount(excluding ownClientRequestIds: Set<String>) -> Int {
        queued.filter { row in
            row.status == .queued
                && QueuedInputIndicator.isFromAnotherSender(row.clientRequestId, ownClientRequestIds: ownClientRequestIds)
        }.count
    }

    var visibleFailedInputCount: Int {
        queued.filter { row in
            row.status == .failed && !row.isEndedTurnSteer
        }.count
    }

    /// The failures this client's user should be told about: the ones this
    /// client sent. The recent window holds every sender's rows, and another
    /// sender's message that expired unread (an agent's `continue` to a turn that
    /// never ended) is that sender's failure, not "a queued message failed to send"
    /// in this person's composer.
    func visibleFailedInputCount(ownClientRequestIds: Set<String>) -> Int {
        queued.filter { row in
            row.status == .failed
                && !row.isEndedTurnSteer
                && !QueuedInputIndicator.isFromAnotherSender(row.clientRequestId, ownClientRequestIds: ownClientRequestIds)
        }.count
    }
}

typealias ConsoleTurnReceipt = APIConsoleTurnReceiptResponse

enum SessionInputAuthoredVia: Codable, Hashable, Sendable {
    case longhouse
    case terminal
    case unknown(String)

    init(serverValue: String) {
        switch serverValue {
        case "longhouse":
            self = .longhouse
        case "terminal":
            self = .terminal
        default:
            self = .unknown(serverValue)
        }
    }

    init(from decoder: Decoder) throws {
        let value = try decoder.singleValueContainer().decode(String.self)
        self.init(serverValue: value)
    }

    func encode(to encoder: Encoder) throws {
        var container = encoder.singleValueContainer()
        switch self {
        case .longhouse:
            try container.encode("longhouse")
        case .terminal:
            try container.encode("terminal")
        case .unknown(let value):
            try container.encode(value)
        }
    }
}


struct SessionInputReceipt: Codable, Hashable, Sendable {
    let clientRequestId: String?
    let intent: String
    let status: String
    let createdAt: String?
    /// The accepted text and input's user/wake provenance.
    let text: String?
    let origin: String?
    /// The durable user event this send became, once ingest linked it.
    let eventId: String?
    /// When that event happened (provider clock), once ingest has seen it. A
    /// client that has not loaded the event tells "on an older page" from
    /// "not read yet" by it.
    let eventAt: String?
    /// The Console turn this send started, if it started one. `failed` on a
    /// send with no transcript row means the agent never read it.
    let turnState: String?
    /// When that Console turn's run began; a queued send's `createdAt` can
    /// precede it.
    let turnStartedAt: String?
    /// When that turn began on the executing machine's clock, the clock
    /// transcript rows carry.
    let turnTranscriptStartedAt: String?
    /// Saved, and waiting for the session's machine to connect: Longhouse
    /// delivers it then, so it reads as waiting, not stale or failed.
    let waitingForMachine: Bool
    /// Where the server says this send stands (`delivery`); nil from an older server.
    let delivery: String?
    /// The server's ids for the input, which name a row with no request id.
    var liveInputId: String? = nil
    var inputId: Int? = nil

    /// One input, one row: its request id, else the server's ids for it (the
    /// web's `inputItemIdentity`).
    var identity: String? {
        if let clientRequestId, !clientRequestId.isEmpty { return clientRequestId }
        if let liveInputId, !liveInputId.isEmpty { return liveInputId }
        return inputId.map(String.init)
    }

    init(
        clientRequestId: String?,
        intent: String,
        status: String,
        createdAt: String?,
        eventId: String?,
        eventAt: String? = nil,
        text: String? = nil,
        origin: String? = nil,
        turnState: String? = nil,
        turnStartedAt: String? = nil,
        turnTranscriptStartedAt: String? = nil,
        waitingForMachine: Bool = false,
        delivery: String? = nil
    ) {
        self.delivery = delivery
        self.clientRequestId = clientRequestId
        self.intent = intent
        self.status = status
        self.createdAt = createdAt
        self.text = text
        self.origin = origin
        self.eventId = eventId
        self.eventAt = eventAt
        self.turnState = turnState
        self.turnStartedAt = turnStartedAt
        self.turnTranscriptStartedAt = turnTranscriptStartedAt
        self.waitingForMachine = waitingForMachine
    }

    // The served receipt (`QueuedInputSummary`), the same on session detail,
    // workspace, mobile-tail and `/inputs`. Keys are camelCase because session
    // JSON is decoded with `convertFromSnakeCase`.
    private enum CodingKeys: String, CodingKey {
        case clientRequestId, intent, status, createdAt, text, origin
        case eventId = "durableEventId"
        case eventAt, turn, waitingForMachine, liveInputId, delivery
        case inputId = "id"
    }

    private struct Turn: Codable {
        let state: String?
        let startedAt: String?
        let transcriptStartedAt: String?
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        clientRequestId = try container.decodeIfPresent(String.self, forKey: .clientRequestId)
        intent = try container.decode(String.self, forKey: .intent)
        status = try container.decode(String.self, forKey: .status)
        createdAt = try container.decodeIfPresent(String.self, forKey: .createdAt)
        text = try container.decodeIfPresent(String.self, forKey: .text)
        origin = try container.decodeIfPresent(String.self, forKey: .origin)
        eventId = try container.decodeIfPresent(String.self, forKey: .eventId)
        eventAt = try container.decodeIfPresent(String.self, forKey: .eventAt)
        let turn = try container.decodeIfPresent(Turn.self, forKey: .turn)
        turnState = turn?.state
        turnStartedAt = turn?.startedAt
        turnTranscriptStartedAt = turn?.transcriptStartedAt
        waitingForMachine = try container.decodeIfPresent(Bool.self, forKey: .waitingForMachine) ?? false
        liveInputId = try container.decodeIfPresent(String.self, forKey: .liveInputId)
        inputId = try container.decodeIfPresent(Int.self, forKey: .inputId)
        delivery = try container.decodeIfPresent(String.self, forKey: .delivery)
    }

    func encode(to encoder: Encoder) throws {
        var container = encoder.container(keyedBy: CodingKeys.self)
        try container.encodeIfPresent(clientRequestId, forKey: .clientRequestId)
        try container.encode(intent, forKey: .intent)
        try container.encode(status, forKey: .status)
        try container.encodeIfPresent(createdAt, forKey: .createdAt)
        try container.encodeIfPresent(text, forKey: .text)
        try container.encodeIfPresent(origin, forKey: .origin)
        try container.encodeIfPresent(eventId, forKey: .eventId)
        try container.encodeIfPresent(eventAt, forKey: .eventAt)
        try container.encodeIfPresent(
            turnState.map {
                Turn(
                    state: $0,
                    startedAt: turnStartedAt,
                    transcriptStartedAt: turnTranscriptStartedAt
                )
            },
            forKey: .turn
        )
        try container.encode(waitingForMachine, forKey: .waitingForMachine)
        try container.encodeIfPresent(liveInputId, forKey: .liveInputId)
        try container.encodeIfPresent(inputId, forKey: .inputId)
        try container.encodeIfPresent(delivery, forKey: .delivery)
    }

    /// A Console turn has this message and is starting its agent, which does
    /// not hold it yet. Whoever sent it, every device says so the same way.
    var startsProvider: Bool {
        if let delivery {
            return (origin ?? "user") == "user" && delivery == "starting"
        }
        return (origin ?? "user") == "user"
            && intent != "steer"
            && status.lowercased() == "delivering"
            && !waitingForMachine
            && eventId == nil
            && (turnState == "starting" || turnState == "active")
    }
}

/// The composer's "N messages wait for this turn to end" line, read from the served receipts.
///
/// The queue is shared by every sender into a session. Counting it once at send
/// time left the line stale after the queue drained, and counting an agent's
/// parked message beside one bubble read as a phantom ("two queued, I sent one").
enum QueuedInputIndicator {
    /// `ownQueuedClientRequestIds` are this client's sends the server has accepted
    /// as queued. A detail fetched before one of them can lack it, and the line
    /// must not drop to zero for an instant after a send, so any the receipts do
    /// not yet hold are added back.
    static func counts(
        receipts: [SessionInputReceipt],
        ownClientRequestIds: Set<String>,
        ownQueuedClientRequestIds: Set<String> = []
    ) -> (total: Int, elsewhere: Int) {
        let queued = receipts.filter { $0.status == SessionInputStatus.queued.rawValue }
        let elsewhere = queued.filter {
            isFromAnotherSender($0.clientRequestId, ownClientRequestIds: ownClientRequestIds)
        }
        let served = Set(receipts.compactMap(\.clientRequestId))
        let notYetServed = ownQueuedClientRequestIds.subtracting(served).count
        return (queued.count + notYetServed, elsewhere.count)
    }

    /// A row is this client's when this client sent it: every send is held in
    /// `submittedInputs` (and the pending store across a relaunch) until its event
    /// is linked, so a queued row it does not hold was sent by someone else: an
    /// agent's `continue`, the web, directed input, or another device. Another
    /// phone's message is no more visible here than an agent's.
    static func isFromAnotherSender(_ clientRequestId: String?, ownClientRequestIds: Set<String>) -> Bool {
        // This app always sends an id, so a row without one was not sent by it.
        guard let id = clientRequestId else { return true }
        return !ownClientRequestIds.contains(id)
    }
}

enum SessionInputReceiptDisposition: String, Codable, Sendable {
    case accepted
    case rejected
    case unknown
}

/// Structured input errors carry the same operation authority as success
/// responses so the client can distinguish rejection from unknown delivery.
struct SessionInputReceiptState: Codable, Sendable, Equatable {
    let clientRequestId: String
    let intent: String?
    let status: String?
    let disposition: SessionInputReceiptDisposition
    let deliveryStatus: String?
    let inputId: Int?
    let liveInputId: String?
    let turn: ConsoleTurnReceipt?
    let eventId: String?
    /// When the linked event happened (provider clock), once ingest has seen it.
    let eventAt: String?
    let createdAt: String?
    /// The stored failure, `<code>: <detail>`: for logic, never shown.
    let error: String?
    let errorCode: String?
    /// The server's verdict that the failure happened before the provider read
    /// the message (`last_error_retryable`), so a fresh send is safe.
    let retryable: Bool
    /// The server's plain sentence for a person; show this.
    let errorMessage: String?
    /// The provider's answer to a delivered slash command, kept on the receipt
    /// so a send the queue or a Console turn delivered settles like a direct one.
    let command: InputCommandReply?
    /// Where the server says this send stands: `queued`, `waiting_for_machine`,
    /// `sending`, `starting`, `delivered`, `stale`, `waiting_for_agent`,
    /// `unread`, `unconfirmed`, `failed` or `cancelled`. Nil from an older server, which reads as `sending`.
    let delivery: String?

    /// What the composer shows for this receipt's failure.
    var displayError: String? { errorMessage ?? error }

    init(
        clientRequestId: String,
        intent: String? = nil,
        status: String? = nil,
        disposition: SessionInputReceiptDisposition,
        deliveryStatus: String? = nil,
        inputId: Int? = nil,
        liveInputId: String? = nil,
        turn: ConsoleTurnReceipt? = nil,
        eventId: String? = nil,
        eventAt: String? = nil,
        createdAt: String? = nil,
        error: String? = nil,
        errorCode: String? = nil,
        retryable: Bool = false,
        errorMessage: String? = nil,
        command: InputCommandReply? = nil,
        delivery: String? = nil
    ) {
        self.delivery = delivery
        self.clientRequestId = clientRequestId
        self.intent = intent
        self.status = status
        self.disposition = disposition
        self.deliveryStatus = deliveryStatus
        self.inputId = inputId
        self.liveInputId = liveInputId
        self.turn = turn
        self.eventId = eventId
        self.eventAt = eventAt
        self.createdAt = createdAt
        self.error = error
        self.errorCode = errorCode
        self.retryable = retryable
        self.errorMessage = errorMessage
        self.command = command
    }
    private enum CodingKeys: String, CodingKey {
        case clientRequestId
        case intent
        case status
        case disposition
        case deliveryStatus
        case inputId
        case liveInputId
        case turn
        case eventId
        case eventAt
        case createdAt
        case error
        case errorCode
        case retryable
        case errorMessage
        case command
        case delivery
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        let status = try container.decodeIfPresent(String.self, forKey: .status)
        let error = try container.decodeIfPresent(String.self, forKey: .error)
        self.init(
            clientRequestId: try container.decode(String.self, forKey: .clientRequestId),
            intent: try container.decodeIfPresent(String.self, forKey: .intent),
            status: status,
            // Legacy receipt rows predate explicit disposition. Their
            // existence proves server-record ownership; status is only the
            // terminal/working delivery state.
            disposition: try container.decodeIfPresent(SessionInputReceiptDisposition.self, forKey: .disposition)
                ?? .accepted,
            deliveryStatus: try container.decodeIfPresent(String.self, forKey: .deliveryStatus)
                ?? status,
            inputId: try container.decodeIfPresent(Int.self, forKey: .inputId),
            liveInputId: try container.decodeIfPresent(String.self, forKey: .liveInputId),
            turn: try container.decodeIfPresent(ConsoleTurnReceipt.self, forKey: .turn),
            eventId: try container.decodeIfPresent(String.self, forKey: .eventId),
            eventAt: try container.decodeIfPresent(String.self, forKey: .eventAt),
            createdAt: try container.decodeIfPresent(String.self, forKey: .createdAt),
            error: error,
            errorCode: try container.decodeIfPresent(String.self, forKey: .errorCode),
            retryable: try container.decodeIfPresent(Bool.self, forKey: .retryable) ?? false,
            errorMessage: try container.decodeIfPresent(String.self, forKey: .errorMessage),
            command: try container.decodeIfPresent(InputCommandReply.self, forKey: .command),
            delivery: try container.decodeIfPresent(String.self, forKey: .delivery)
        )
    }
}

struct SessionInputOrigin: Codable, Hashable, Sendable {
    let authoredVia: SessionInputAuthoredVia
    let origin: String?
    let sessionInputId: Int?
    let clientRequestId: String?
    /// The images still kept for this send, in upload order. Each `url` is
    /// owner-authenticated and expires 24 h after the send; a failed load just
    /// means it is gone. The transcript document reads these.
    let attachments: [SessionInputAttachment]?
    /// How many images the send carried; can exceed `attachments` once the
    /// bytes expired. The server serves the user's words without the engine's
    /// attachment note, so this is the only record of the count.
    let attachmentCount: Int?
    /// Deprecated server field: the URLs of `attachments`.
    let attachmentUrls: [String]?

    init(
        authoredVia: SessionInputAuthoredVia,
        origin: String? = nil,
        sessionInputId: Int?,
        clientRequestId: String?,
        attachments: [SessionInputAttachment]? = nil,
        attachmentCount: Int? = nil,
        attachmentUrls: [String]? = nil
    ) {
        self.authoredVia = authoredVia
        self.origin = origin
        self.sessionInputId = sessionInputId
        self.clientRequestId = clientRequestId
        self.attachments = attachments
        self.attachmentCount = attachmentCount
        self.attachmentUrls = attachmentUrls
    }
}

/// One image attached to a Longhouse send, as the server lists it.
struct SessionInputAttachment: Codable, Hashable, Sendable {
    let filename: String
    let mimeType: String
    let byteSize: Int
    let url: String?
}

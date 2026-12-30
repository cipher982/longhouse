import Foundation

/// One row as the server sent it. Equal hashes are the same row showing the
/// same thing.
struct TranscriptRow: Codable, Sendable {
    var hash: String
    let item: SessionProjectionItem
}

/// A session's transcript as this phone holds it: one window of rows, from
/// some row to the newest, exactly as the server last answered. Nothing here
/// or above it sorts, merges, places or corrects rows. To move the window, ask
/// the server with what is held and replace the window with the answer. The
/// web holds the same thing (`web/src/shared/transcript/window.ts`).
struct TranscriptWindow: Codable, Sendable {
    /// The session the rows are from: a continuation answers for its new head.
    private(set) var sessionId: String?
    private(set) var rows: [TranscriptRow] = []
    /// Where the window starts, for the next ask. Nil while no row is saved.
    private(set) var start: String?
    private(set) var hasOlder = false
    /// Rows in the whole session.
    private(set) var total = 0
    private(set) var transcriptRevision = 0
    private(set) var branchMode = "head"
    /// The reader went back past the opening, so it is not cut back.
    private(set) var expanded = false

    /// The most rows kept while the reader only follows the newest ones. A
    /// session left open for days, or a disk copy from last week, stays this size.
    static let followedRows = 600

    var items: [SessionProjectionItem] { rows.map(\.item) }
    var events: [SessionEvent] { rows.compactMap(\.item.event) }

    func ask(extend: Int = 0) -> TranscriptAsk {
        var ask = TranscriptAsk(have: have, branchMode: branchMode)
        // No row is saved here yet: the server sizes the opening.
        guard let start else { return ask }
        ask.start = start
        if extend > 0 {
            ask.extend = extend
        } else if !expanded {
            ask.limit = Self.followedRows
        }
        return ask
    }

    /// For a window that only shows the newest `count` rows, and no session around them.
    func askNewest(_ count: Int) -> TranscriptAsk {
        TranscriptAsk(start: start, limit: count, have: have, branchMode: branchMode, session: false)
    }

    /// For a server that refuses `start`: as many of the newest rows as held.
    func askWithoutStart(extend: Int = 0) -> TranscriptAsk {
        TranscriptAsk(limit: max(1, rows.count + extend), have: have, branchMode: branchMode)
    }

    /// The window the server answered with. `self` must be the window the ask
    /// was made from: the answer names its rows by position.
    func applying(_ answer: TranscriptAnswer, extended: Bool = false) throws -> TranscriptWindow {
        var next: [TranscriptRow] = []
        for part in answer.rows {
            switch part {
            case .keep(let from, let count):
                guard from >= 0, count >= 0, from <= rows.count - count else { throw TranscriptAnswerMismatch() }
                next.append(contentsOf: rows[from..<(from + count)])
            case .row(let row):
                next.append(row)
            }
        }
        return TranscriptWindow(
            sessionId: answer.sessionId,
            rows: next,
            start: answer.start,
            hasOlder: answer.hasOlder,
            total: answer.total,
            transcriptRevision: answer.transcriptRevision,
            branchMode: answer.branchMode,
            // Rows opened farther back belonged to the session asked about.
            expanded: sessionId == answer.sessionId && (expanded || extended)
        )
    }

    func showsSameRows(as other: TranscriptWindow) -> Bool {
        rows.count == other.rows.count && zip(rows, other.rows).allSatisfy { $0.hash == $1.hash }
    }

    /// The same rows, none of which the server may name instead of sending.
    func withoutHashes() -> TranscriptWindow {
        var copy = self
        for index in copy.rows.indices { copy.rows[index].hash = "" }
        return copy
    }

    private var have: String {
        // Positions in `have` are positions in `rows`: all of them or none.
        rows.contains { $0.hash.utf8.count != TranscriptAsk.hashLength } ? "" : rows.map(\.hash).joined()
    }

    private static let pageRows = 200
    private static let foldedPageRows = 1000

    /// How many rows farther back to open. Tool calls and their results fold
    /// into a few short work rows, so a window that starts with mostly tool
    /// rows adds little height, and a reader scrolling up would outrun page
    /// after page of it.
    var extendRows: Int {
        let top = rows.prefix(Self.pageRows)
        let tools = top.filter { $0.item.event.map { $0.toolName != nil || $0.role == "tool" } ?? false }
        return !top.isEmpty && tools.count * 10 >= top.count * 6 ? Self.foldedPageRows : Self.pageRows
    }
}

/// `POST /api/timeline/sessions/{id}/transcript`.
struct TranscriptAsk: Encodable, Equatable, Sendable {
    /// Characters of one row's hash in `have`.
    static let hashLength = 8

    var start: String?
    /// The most rows to answer with, newest kept: a window whose start is
    /// older opens later.
    var limit: Int?
    /// Rows to open farther back.
    var extend: Int?
    var have = ""
    var branchMode = "head"
    /// Send the session's facts too: they carry the receipts and the unread
    /// boundary that belong to these rows.
    var session = true
}

struct TranscriptAnswer: Sendable {
    enum Part: Sendable {
        /// A run of rows the asker already holds.
        case keep(from: Int, count: Int)
        case row(TranscriptRow)
    }

    let sessionId: String
    let rows: [Part]
    let start: String?
    let hasOlder: Bool
    let total: Int
    let transcriptRevision: Int
    let branchMode: String
    let session: SessionDetail?
}

/// The answer names rows the window it is for does not hold.
struct TranscriptAnswerMismatch: Error {}

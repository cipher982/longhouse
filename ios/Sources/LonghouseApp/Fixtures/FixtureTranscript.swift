#if DEBUG
import Foundation

/// Answers transcript asks over rows held in memory, the way
/// `POST /sessions/{id}/transcript` does. UI fixtures and unit tests serve
/// from it, so they exercise the app's real window.
struct FixtureTranscript: Sendable {
    /// The whole session in order.
    var items: [SessionProjectionItem]
    var sessionId = "session-1"
    /// Rows of a window opened with no size.
    var openingRows = 50
    var revision = 0

    func answer(_ ask: TranscriptAsk, session: SessionDetail? = nil) -> TranscriptAnswer {
        // Windows are measured in saved rows; an input row comes with the row
        // it follows.
        let saved = items.indices.filter { !items[$0].isInputRow }
        // A start that is no place here opens the window anew.
        let start = ask.start.flatMap { start in saved.firstIndex { items[$0].id == start } }
        let newest = max(0, saved.count - (ask.limit ?? (start == nil ? openingRows : saved.count)))
        let first = max(0, max(start ?? 0, newest) - (ask.extend ?? 0))
        let window = first == 0 ? items[...] : items[saved[first]...]

        var held: [Substring: Int] = [:]
        var have = Substring(ask.have)
        while !have.isEmpty {
            held[have.prefix(TranscriptAsk.hashLength)] = held.count
            have = have.dropFirst(TranscriptAsk.hashLength)
        }
        var parts: [TranscriptAnswer.Part] = []
        for item in window {
            let hash = Self.hash(item)
            guard let at = held[Substring(hash)] else {
                parts.append(.row(TranscriptRow(hash: hash, item: item)))
                continue
            }
            if case .keep(let from, let count) = parts.last, from + count == at {
                parts[parts.count - 1] = .keep(from: from, count: count + 1)
            } else {
                parts.append(.keep(from: at, count: 1))
            }
        }
        return TranscriptAnswer(
            sessionId: sessionId,
            rows: parts,
            start: saved.indices.contains(first) ? items[saved[first]].id : nil,
            hasOlder: first > 0,
            total: saved.count,
            transcriptRevision: revision,
            branchMode: ask.branchMode,
            session: session
        )
    }

    /// FNV-1a over the row's encoding: rows that read the same hash the same.
    static func hash(_ item: SessionProjectionItem) -> String {
        let encoder = JSONEncoder()
        encoder.outputFormatting = .sortedKeys
        var hash: UInt32 = 2_166_136_261
        for byte in (try? encoder.encode(item)) ?? Data() {
            hash = (hash ^ UInt32(byte)) &* 16_777_619
        }
        return String(format: "%08x", hash)
    }
}
#endif

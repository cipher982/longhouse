import Foundation
import Combine

struct LocalTurn: Decodable, Sendable {
    let role: String
    let text: String
}

struct LocalConversation: Decodable, Identifiable, Sendable {
    let provider: String
    let project: String
    let modified: Int64
    let turns: [LocalTurn]
    /// The project this ran in, as the setup list names it.
    var folder: String?
    // Never persist source paths or expose them as row identifiers.
    var id = UUID()
    enum CodingKeys: CodingKey { case provider, project, modified, turns, folder }

    var title: String {
        let first = turns.first { $0.role == "user" } ?? turns.first
        return String((first?.text ?? project).prefix(160))
    }
}

struct LocalMatch: Identifiable, Sendable {
    let conversation: LocalConversation
    // A project match opens the conversation without marking a message as a hit.
    let turn: Int?
    let excerpt: String?
    var id: UUID { conversation.id }

    static func search(_ sessions: [LocalConversation], query: String) -> [LocalMatch] {
        let phrase = query.trimmingCharacters(in: .whitespacesAndNewlines)
        var hits = [LocalMatch]()
        sessionLoop: for session in sessions {
            if Task.isCancelled { return [] }
            if phrase.isEmpty {
                hits.append(LocalMatch(conversation: session, turn: nil, excerpt: nil))
                continue
            }
            for (index, turn) in session.turns.enumerated() {
                let text = turn.text
                guard let range = text.localizedStandardRange(of: phrase) else { continue }
                let start = text.index(range.lowerBound, offsetBy: -36, limitedBy: text.startIndex) ?? text.startIndex
                let end = text.index(range.upperBound, offsetBy: 70, limitedBy: text.endIndex) ?? text.endIndex
                let context = text[start..<end].split(whereSeparator: { $0.isWhitespace }).joined(separator: " ")
                let excerpt = (start == text.startIndex ? "" : "…") + context + (end == text.endIndex ? "" : "…")
                hits.append(LocalMatch(conversation: session, turn: index, excerpt: excerpt))
                continue sessionLoop
            }
            if session.project.localizedStandardContains(phrase) {
                hits.append(LocalMatch(conversation: session, turn: nil, excerpt: nil))
            }
        }
        return hits
    }
}

enum LocalHistoryRecord: Decodable, Sendable {
    case inventory([String: Int], Int)
    case session(LocalConversation)
    case done(Int, Bool)

    private enum Key: CodingKey { case kind, counts, errors, skipped, limited }

    init(from decoder: Decoder) throws {
        let data = try decoder.container(keyedBy: Key.self)
        switch try data.decode(String.self, forKey: .kind) {
        case "inventory":
            self = .inventory(try data.decode([String: Int].self, forKey: .counts),
                              try data.decode(Int.self, forKey: .errors))
        case "session":
            let session = try LocalConversation(from: decoder)
            guard !session.turns.isEmpty else { throw CocoaError(.fileReadCorruptFile) }
            self = .session(session)
        case "done":
            self = .done(try data.decode(Int.self, forKey: .skipped),
                         try data.decode(Bool.self, forKey: .limited))
        default:
            throw CocoaError(.fileReadCorruptFile)
        }
    }
}

// Decode away from the main actor. A pipe and one pending batch bound the
// backlog even when the UI is rendering a long conversation.
private enum LocalReader {
    static func read(_ output: FileHandle, receive: @Sendable ([LocalHistoryRecord]) async -> Void) async throws {
        defer { try? output.close() }
        var remainder = Data()
        var batch = [LocalHistoryRecord]()
        let decoder = JSONDecoder()
        var hasInventory = false
        var finished = false
        var last = ContinuousClock.now
        while !Task.isCancelled {
            let chunk = output.availableData
            if chunk.isEmpty { break }
            remainder.append(chunk)
            var start = remainder.startIndex
            while let end = remainder[start...].firstIndex(of: 10) {
                let record = try decoder.decode(LocalHistoryRecord.self, from: remainder[start..<end])
                start = end + 1
                guard !finished else { throw CocoaError(.fileReadCorruptFile) }
                switch record {
                case .inventory where !hasInventory: hasInventory = true
                case .session where hasInventory: break
                case .done where hasInventory: finished = true
                default: throw CocoaError(.fileReadCorruptFile)
                }
                batch.append(record)
                if case .inventory = record {
                    await receive(batch)
                    batch.removeAll()
                } else if batch.count >= 32 || last.duration(to: .now) > .milliseconds(150) {
                    await receive(batch)
                    batch.removeAll()
                    last = .now
                }
            }
            remainder.removeSubrange(..<start)
            guard remainder.count <= 2 * 1024 * 1024 else { throw CocoaError(.fileReadTooLarge) }
        }
        try Task.checkCancellation()
        guard finished, remainder.isEmpty else { throw CocoaError(.fileReadCorruptFile) }
        await receive(batch)
    }
}

@MainActor
final class LocalHistory: ObservableObject {
    @Published var counts: [String: Int]?
    @Published var sessions = [LocalConversation]()
    @Published var messages = 0
    @Published var reading = false
    @Published var failure: String?
    @Published var skipped = 0
    @Published var errors = 0
    @Published var limited = false

    private var reader: Process?
    private var task: Task<Void, Never>?
    private var generation = UUID()

    var total: Int { counts?.values.reduce(0, +) ?? 0 }
    /// The agents whose conversations `device local-history` can read.
    nonisolated static let searchable: Set<String> = ["claude", "codex"]
    var available: Int { (counts ?? [:]).filter { Self.searchable.contains($0.key) }.values.reduce(0, +) }

    func clear() {
        generation = UUID()
        task?.cancel()
        if let reader, reader.isRunning { reader.terminate() }
        reader = nil
        task = nil
        messages = 0
        sessions = []
        reading = false
        counts = nil
        failure = nil
        skipped = 0
        errors = 0
        limited = false
    }

    func scan(bundle: Bundle = .main, process: Process = Process()) {
        clear()
        guard let url = bundle.url(forAuxiliaryExecutable: "longhouse-engine"),
              FileManager.default.isExecutableFile(atPath: url.path) else {
            failure = "The local reader is missing. Reinstall Longhouse from the Mac download."
            return
        }
        process.executableURL = url
        process.arguments = ["device", "local-history"]
        let pipe = Pipe()
        process.standardOutput = pipe
        process.standardError = FileHandle.nullDevice
        process.standardInput = FileHandle.nullDevice
        do { try process.run() } catch {
            failure = "The local reader could not start. Reinstall Longhouse from the Mac download."
            return
        }
        reader = process
        reading = true
        let scanID = generation
        task = Task.detached(priority: .utility) { [weak self] in
            guard let self else { return }
            do {
                try await LocalReader.read(pipe.fileHandleForReading) { records in
                    await self.accept(records, scanID: scanID)
                }
                process.waitUntilExit()
                await self.finish(scanID, failed: process.terminationStatus != 0)
            } catch {
                await self.finish(scanID, failed: true)
            }
        }
    }

    private func finish(_ id: UUID, failed: Bool) {
        guard id == generation else { return }
        if let reader, reader.isRunning { reader.terminate() }
        if failed { failure = "The scan stopped early. Try again or reinstall the latest Mac app." }
        reader = nil
        reading = false
        task = nil
    }

    func accept(_ records: [LocalHistoryRecord], scanID: UUID? = nil) {
        if let scanID, scanID != generation { return }
        var added = [LocalConversation]()
        for record in records {
            switch record {
            case let .inventory(found, failures):
                counts = found
                errors = failures
            case let .session(session): added.append(session)
            case let .done(unread, capped):
                skipped = unread
                limited = capped
            }
        }
        if !added.isEmpty {
            messages += added.reduce(0) { $0 + $1.turns.count }
            sessions.append(contentsOf: added)
        }
    }
}

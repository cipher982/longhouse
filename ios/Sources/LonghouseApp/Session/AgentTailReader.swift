import Foundation

/// The newest rows of each agent at work, read from its own transcript, for the
/// branches under the live line. One read per agent at a time and `gap` apart:
/// what an agent writes meanwhile is in the next.
@MainActor
final class AgentTailReader {
    /// Enough for a thought and the calls under it.
    static let rows = 16
    /// As many as the page lists before "more working" (`ROWS_SHOWN` in agentWave.ts, and one).
    static let mostAgents = 7

    typealias Ask = @Sendable (String, TranscriptAsk) async throws -> TranscriptAnswer
    var ask: Ask?
    /// Called when any tail shows something else.
    var onChange: (() -> Void)?

    private var windows: [String: TranscriptWindow] = [:]
    private var reads: [String: Task<Void, Never>] = [:]
    private var again: Set<String> = []
    private var followed: Set<String> = []
    /// When each had last written, as its newest read knew. One not in it is to be read.
    private var readFor: [String: String] = [:]
    private let gap: Duration

    init(gap: Duration = .seconds(1)) {
        self.gap = gap
    }

    var tails: [String: [SessionProjectionItem]] { windows.mapValues(\.items) }

    func holds(_ sessionId: String) -> Bool { windows[sessionId] != nil }

    /// Follows no one and holds nothing.
    var isIdle: Bool { followed.isEmpty && windows.isEmpty }

    /// Held, or being read for the first time.
    func follows(_ sessionId: String) -> Bool { followed.contains(sessionId) || holds(sessionId) }

    /// Follows these and no others. The list of agents is read on its own, and
    /// covers a wake that never came: one that wrote since is read again.
    func follow(_ agents: [(sessionId: String, lastActivityAt: String?)]) {
        let next = Set(agents.map(\.sessionId))
        for id in followed.union(windows.keys).subtracting(next) { forget(id) }
        followed = next
        // The first list can come before there is anyone to ask.
        guard ask != nil else { return }
        for (id, lastActivityAt) in agents where readFor[id] != (lastActivityAt ?? "") {
            readFor[id] = lastActivityAt ?? ""
            read(id)
        }
    }

    /// The stream says these wrote. Those nobody looks at are not read.
    func wrote(_ sessionIds: [String]) {
        for id in sessionIds where followed.contains(id) { read(id) }
    }

    /// The screen left the front. What is held stays, and is asked about again.
    func pause() {
        reads.values.forEach { $0.cancel() }
        reads = [:]
        again = []
        followed = []
        readFor = [:]
    }

    func reset() {
        pause()
        windows = [:]
    }

    private func forget(_ id: String) {
        reads.removeValue(forKey: id)?.cancel()
        again.remove(id)
        readFor[id] = nil
        if windows.removeValue(forKey: id) != nil { onChange?() }
    }

    private func read(_ id: String) {
        guard reads[id] == nil else {
            again.insert(id)
            return
        }
        guard let ask else { return }
        reads[id] = Task { [weak self, gap] in
            repeat {
                self?.again.remove(id)
                await self?.readOnce(id, ask: ask)
                try? await Task.sleep(for: gap)
            } while !Task.isCancelled && self?.again.contains(id) == true
            if !Task.isCancelled { self?.reads[id] = nil }
        }
    }

    private func readOnce(_ id: String, ask: Ask) async {
        let held = windows[id] ?? TranscriptWindow()
        do {
            let answer = try await ask(id, held.askNewest(Self.rows))
            guard !Task.isCancelled else { return }
            let next = try held.applying(answer)
            windows[id] = next
            if !next.showsSameRows(as: held) { onChange?() }
        } catch {
            guard !Task.isCancelled else { return }
            // The next change, or the next read of the list, starts afresh.
            windows[id] = nil
            readFor[id] = nil
        }
    }
}

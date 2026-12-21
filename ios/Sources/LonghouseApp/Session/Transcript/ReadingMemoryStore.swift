import Foundation

/// Persists opaque JSON reading-memory blobs produced by the shared TypeScript
/// module (`web/src/shared/session/model/readingMemory.ts`) keyed by session ID.
/// Swift never interprets `seenThrough`, row offsets, or landing rules so iOS
/// and web stay on one implementation.
@MainActor
final class ReadingMemoryStore {
    static let shared = ReadingMemoryStore()
    private static let defaultsKey = "longhouse.readingMemory.v1"
    private static let maxSessions = 50

    private struct Snapshot: Codable {
        var order: [String]
        var entries: [String: String]
    }

    private let defaults: UserDefaults
    private var order: [String] = []
    private var entries: [String: String] = [:]

    init(defaults: UserDefaults = .standard) {
        self.defaults = defaults
        if let data = defaults.data(forKey: Self.defaultsKey),
           let decoded = try? JSONDecoder().decode(Snapshot.self, from: data) {
            self.order = decoded.order
            self.entries = decoded.entries
        }
    }

    func recall(sessionId: String) -> String? {
        guard !sessionId.isEmpty else { return nil }
        return entries[sessionId]
    }

    func remember(sessionId: String, json: String) {
        guard !sessionId.isEmpty,
              let data = json.data(using: .utf8),
              let parsed = try? JSONSerialization.jsonObject(with: data),
              parsed is [String: Any]
        else { return }
        if entries[sessionId] == json, order.last == sessionId { return }
        order.removeAll { $0 == sessionId }
        order.append(sessionId)
        entries[sessionId] = json
        while order.count > Self.maxSessions {
            let evicted = order.removeFirst()
            entries.removeValue(forKey: evicted)
        }
        persist()
    }

    func forget(sessionId: String) {
        guard entries.removeValue(forKey: sessionId) != nil else { return }
        order.removeAll { $0 == sessionId }
        persist()
    }

    func forgetAll() {
        order.removeAll()
        entries.removeAll()
        defaults.removeObject(forKey: Self.defaultsKey)
    }

    private func persist() {
        guard let data = try? JSONEncoder().encode(Snapshot(order: order, entries: entries)) else { return }
        defaults.set(data, forKey: Self.defaultsKey)
    }
}

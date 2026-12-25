import Foundation

/// The transcript state a session screen restores from, independent of where it
/// was kept. `TranscriptSnapshotStore` holds this in memory for a reopen inside
/// the same launch and on disk for a relaunch, and the session view model has
/// exactly one path for applying it.
struct TranscriptSnapshot: Codable, Sendable {
    var detail: SessionDetail
    /// The window itself, hashes included, so the next ask names what is held.
    var window: TranscriptWindow
    /// Last realtime pubsub seq rendered, so a reopen can seed the SSE
    /// reconnect cursor instead of replaying cold.
    var lastPubsubSeq: Int?
    /// Epoch paired with `lastPubsubSeq`; sequence values cannot cross a
    /// Runtime Host process restart.
    var streamEpoch: String?
    var savedAt = Date()
}

extension TranscriptSnapshot {
    /// Both tiers key on the same `(server, session)` pair. They used to
    /// normalize it separately and disagreed about leading slashes.
    static func cacheKey(serverURL: String, sessionId: String) -> String {
        "\(normalizedServerURL(serverURL))|\(sessionId)"
    }

    static func normalizedServerURL(_ serverURL: String) -> String {
        var value = serverURL
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .lowercased()
        while value.hasSuffix("/") { value.removeLast() }
        return value
    }

    /// Rough retained size, used only to bound the in-memory tier. Cheap
    /// because it never encodes: Swift's native strings are UTF-8 backed, so
    /// `utf8.count` reads a stored length rather than walking the text.
    var estimatedBytes: Int {
        window.rows.reduce(1024) { partial, row in
            partial + 128 + (row.item.event.map(Self.estimatedBytes(of:)) ?? 0)
        }
    }

    private static func estimatedBytes(of event: SessionEvent) -> Int {
        let contentBytes = event.contentText?.utf8.count ?? 0
        let toolNameBytes = event.toolName?.utf8.count ?? 0
        let toolOutputBytes = event.toolOutputText?.utf8.count ?? 0
        let timestampBytes = event.timestamp.utf8.count
        return 256 + contentBytes + toolNameBytes + toolOutputBytes + timestampBytes
    }
}

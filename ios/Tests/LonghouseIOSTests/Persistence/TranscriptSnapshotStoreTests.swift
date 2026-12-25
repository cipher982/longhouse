import Foundation
import Testing

@testable import Longhouse

struct TranscriptSnapshotStoreTests {
    private func tempDirectory() -> URL {
        FileManager.default.temporaryDirectory
            .appendingPathComponent("lh-snapshot-tests-\(UUID().uuidString)", isDirectory: true)
    }

    /// Disk-focused by default: with the in-process tier off, every `load`
    /// below has to come off the filesystem.
    private func makeStore(
        directory: URL,
        ttl: TimeInterval = 14 * 24 * 60 * 60,
        maxFiles: Int = 40,
        memoryMaxBytes: Int = 0
    ) -> TranscriptSnapshotStore {
        TranscriptSnapshotStore(
            directory: directory,
            ttl: ttl,
            maxFiles: maxFiles,
            memoryMaxBytes: memoryMaxBytes
        )
    }

    private func makeDetail(id: String = "session-1") -> SessionDetail {
        let json = """
        {
          "id": "\(id)",
          "provider": "codex",
          "project": "zerg",
          "summary_title": "Snapshot Session",
          "user_state": "active",
          "capabilities": {
            "live_control_available": true,
            "host_reattach_available": true,
            "reply_to_live_session_available": true
          },
          "runtime_display": {
            "truth_tier": "fresh",
            "signal_tier": "none",
            "state": null,
            "tone": "inactive",
            "headline": "Inactive",
            "detail": null,
            "phase_label": "Inactive",
            "compact_tool_label": null,
            "is_live": false,
            "is_executing": false,
            "needs_attention": false,
            "is_idle": true,
            "is_stalled": false,
            "is_managed_local_truth": false,
            "has_signal": false,
            "control_path": "unmanaged",
            "activity_recency": "none",
            "lifecycle": "open",
            "host_state": "unknown",
            "terminal_reason": null
          }
        }
        """.data(using: .utf8)!
        return try! JSONDecoder.snakeCase.decode(SessionDetail.self, from: json)
    }

    private func makeEvent(id: Int, content: String) -> SessionEvent {
        SessionEvent(
            id: id,
            role: "user",
            contentText: content,
            toolName: nil,
            toolInputJSON: nil,
            toolOutputText: nil,
            toolCallId: nil,
            toolCallState: nil,
            timestamp: "2026-05-02T20:00:00Z",
            inActiveContext: true,
            isHeadBranch: true,
            inputOrigin: nil
        )
    }

    private func makeItem(_ event: SessionEvent) -> SessionProjectionItem {
        SessionProjectionItem(
            kind: "event", sessionId: "session-1", timestamp: event.timestamp, event: event,
            continuedFromSessionId: nil, continuationKind: nil, originLabel: nil,
            parentOriginLabel: nil, parentContinuationKind: nil, branchedFromEventId: nil
        )
    }

    private func makeActionItem(timestamp: String = "2026-05-02T19:59:59Z") -> SessionProjectionItem {
        SessionProjectionItem(
            kind: "action",
            sessionId: "session-1",
            timestamp: timestamp,
            event: nil,
            action: SessionAction(
                id: "action:interrupt-1",
                kind: "turn_interrupted",
                provider: "codex",
                source: "user",
                providerReason: "interrupted",
                eventId: 9
            ),
            continuedFromSessionId: nil,
            continuationKind: nil,
            originLabel: nil,
            parentOriginLabel: nil,
            parentContinuationKind: nil,
            branchedFromEventId: nil
        )
    }

    @Test
    func roundTripsSnapshotThroughDisk() throws {
        let dir = tempDirectory()
        defer { try? FileManager.default.removeItem(at: dir) }
        let store = makeStore(directory: dir)
        let events = [makeEvent(id: 10, content: "Hello"), makeEvent(id: 11, content: "World")]
        let window = TranscriptWindow.holding([makeActionItem()] + events.map(makeItem))

        store.save(
            serverURL: "https://example.longhouse.ai",
            sessionId: "session-1",
            snapshot: TranscriptSnapshot(
                detail: makeDetail(),
                window: window,
                lastPubsubSeq: 42,
                streamEpoch: "epoch-1"
            )
        )
        store.waitForPendingWrites()

        let loaded = store.load(serverURL: "https://example.longhouse.ai", sessionId: "session-1")
        #expect(loaded?.tier == .disk)
        #expect(loaded?.snapshot.window.events.map(\.id) == ["10", "11"])
        #expect(loaded?.snapshot.window.items.map(\.id) == ["action:interrupt-1", "event:10", "event:11"])
        #expect(loaded?.snapshot.detail.id == "session-1")
        // The next ask is the one the saved window would have made.
        #expect(loaded?.snapshot.window.ask() == window.ask())
        #expect(loaded?.snapshot.lastPubsubSeq == 42)
        #expect(loaded?.snapshot.streamEpoch == "epoch-1")
    }

    /// Equal hashes say the server would send the same row, not that this
    /// build reads the same thing from it. After an update the saved rows
    /// still paint, and the first answer sends every row again.
    @Test
    func anotherBuildsRowsPaintButAreAllReadAgain() throws {
        let dir = tempDirectory()
        defer { try? FileManager.default.removeItem(at: dir) }
        let window = TranscriptWindow.holding([makeItem(makeEvent(id: 1, content: "hi"))])
        let before = TranscriptSnapshotStore(directory: dir, memoryMaxBytes: 0, appBuild: "one")
        before.save(
            serverURL: "https://example.longhouse.ai",
            sessionId: "session-1",
            snapshot: TranscriptSnapshot(detail: makeDetail(), window: window)
        )
        before.waitForPendingWrites()

        let same = before.load(serverURL: "https://example.longhouse.ai", sessionId: "session-1")
        #expect(same?.snapshot.window.ask().have == window.ask().have)
        let after = TranscriptSnapshotStore(directory: dir, memoryMaxBytes: 0, appBuild: "two")
            .load(serverURL: "https://example.longhouse.ai", sessionId: "session-1")
        #expect(after?.snapshot.window.items.map(\.id) == ["event:1"])
        #expect(after?.snapshot.window.ask().have == "")
        #expect(after?.snapshot.window.ask().start == window.start)
    }

    @Test
    func normalizesServerURLAcrossTrailingSlashAndCase() throws {
        let dir = tempDirectory()
        defer { try? FileManager.default.removeItem(at: dir) }
        let store = makeStore(directory: dir)

        store.save(
            serverURL: "https://Example.Longhouse.ai/",
            sessionId: "session-1",
            snapshot: TranscriptSnapshot(
                detail: makeDetail(),
                window: .holding([makeEvent(id: 1, content: "hi")].map(makeItem))
            )
        )
        store.waitForPendingWrites()

        let loaded = store.load(serverURL: "https://example.longhouse.ai", sessionId: "session-1")
        #expect(loaded != nil)
    }

    @Test
    func expiredSnapshotReturnsNilAndIsPruned() throws {
        let dir = tempDirectory()
        defer { try? FileManager.default.removeItem(at: dir) }
        let store = makeStore(directory: dir, ttl: 60)

        store.save(
            serverURL: "https://example.longhouse.ai",
            sessionId: "session-1",
            snapshot: TranscriptSnapshot(
                detail: makeDetail(),
                window: .holding([makeEvent(id: 1, content: "hi")].map(makeItem)),
                savedAt: Date(timeIntervalSince1970: 1_000_000)
            )
        )
        store.waitForPendingWrites()

        // Query "now" far past the TTL.
        let loaded = store.load(
            serverURL: "https://example.longhouse.ai",
            sessionId: "session-1",
            now: Date(timeIntervalSince1970: 1_000_000 + 3600)
        )
        #expect(loaded == nil)
    }

    @Test
    func clearByServerRemovesOnlyThatServer() throws {
        let dir = tempDirectory()
        defer { try? FileManager.default.removeItem(at: dir) }
        let store = makeStore(directory: dir)

        store.save(
            serverURL: "https://a.longhouse.ai",
            sessionId: "session-1",
            snapshot: TranscriptSnapshot(
                detail: makeDetail(),
                window: .holding([makeEvent(id: 1, content: "a")].map(makeItem))
            )
        )
        store.save(
            serverURL: "https://b.longhouse.ai",
            sessionId: "session-1",
            snapshot: TranscriptSnapshot(
                detail: makeDetail(),
                window: .holding([makeEvent(id: 2, content: "b")].map(makeItem))
            )
        )
        store.waitForPendingWrites()

        store.clear(serverURL: "https://a.longhouse.ai")
        store.waitForPendingWrites()

        #expect(store.load(serverURL: "https://a.longhouse.ai", sessionId: "session-1") == nil)
        #expect(store.load(serverURL: "https://b.longhouse.ai", sessionId: "session-1") != nil)
    }

    @Test
    func schemaMismatchIsIgnored() throws {
        let dir = tempDirectory()
        defer { try? FileManager.default.removeItem(at: dir) }
        let store = makeStore(directory: dir)

        store.save(
            serverURL: "https://example.longhouse.ai",
            sessionId: "session-1",
            snapshot: TranscriptSnapshot(
                detail: makeDetail(),
                window: .holding([makeEvent(id: 1, content: "hi")].map(makeItem))
            )
        )
        store.waitForPendingWrites()

        // Hand-write a file with a bumped schema version under the same key.
        let files = try FileManager.default.contentsOfDirectory(at: dir, includingPropertiesForKeys: nil)
        let file = files.first { $0.pathExtension == "json" }!
        var json = try JSONSerialization.jsonObject(with: Data(contentsOf: file)) as! [String: Any]
        json["schemaVersion"] = TranscriptSnapshotStore.schemaVersion + 1
        try JSONSerialization.data(withJSONObject: json).write(to: file)

        #expect(store.load(serverURL: "https://example.longhouse.ai", sessionId: "session-1") == nil)
    }

    @Test
    func warmReopenIsServedFromMemoryEvenAfterTheFileIsGone() throws {
        let dir = tempDirectory()
        defer { try? FileManager.default.removeItem(at: dir) }
        let store = makeStore(directory: dir, memoryMaxBytes: 4 * 1024 * 1024)

        store.save(
            serverURL: "https://example.longhouse.ai",
            sessionId: "session-1",
            snapshot: TranscriptSnapshot(
                detail: makeDetail(),
                window: .holding([makeEvent(id: 1, content: "warm")].map(makeItem))
            )
        )
        store.waitForPendingWrites()

        // Delete the file behind the store's back: anything still returned came
        // out of the in-process tier.
        for file in try FileManager.default.contentsOfDirectory(at: dir, includingPropertiesForKeys: nil) {
            try FileManager.default.removeItem(at: file)
        }

        let loaded = store.load(serverURL: "https://example.longhouse.ai", sessionId: "session-1")
        #expect(loaded?.tier == .memory)
        #expect(loaded?.snapshot.window.events.map(\.id) == ["1"])
    }
    @Test
    func diskHitPromotesToMemoryForOfflineReopen() throws {
        let dir = tempDirectory()
        defer { try? FileManager.default.removeItem(at: dir) }
        let writer = makeStore(directory: dir, memoryMaxBytes: 0)
        writer.save(
            serverURL: "https://example.longhouse.ai",
            sessionId: "session-1",
            snapshot: TranscriptSnapshot(
                detail: makeDetail(),
                window: .holding([makeEvent(id: 1, content: "disk")].map(makeItem))
            )
        )
        writer.waitForPendingWrites()

        let reader = makeStore(directory: dir, memoryMaxBytes: 4 * 1024 * 1024)
        #expect(
            reader.load(serverURL: "https://example.longhouse.ai", sessionId: "session-1")?.tier == .disk
        )
        for file in try FileManager.default.contentsOfDirectory(at: dir, includingPropertiesForKeys: nil) {
            try FileManager.default.removeItem(at: file)
        }

        let warm = reader.load(serverURL: "https://example.longhouse.ai", sessionId: "session-1")
        #expect(warm?.tier == .memory)
        #expect(warm?.snapshot.window.events.map(\.id) == ["1"])
    }


    @Test
    func evictsOldestBeyondFileCap() throws {
        let dir = tempDirectory()
        defer { try? FileManager.default.removeItem(at: dir) }
        let store = makeStore(directory: dir, maxFiles: 2)

        for index in 0..<4 {
            store.save(
                serverURL: "https://example.longhouse.ai",
                sessionId: "session-\(index)",
                snapshot: TranscriptSnapshot(
                    detail: makeDetail(id: "session-\(index)"),
                    window: .holding([makeEvent(id: index, content: "msg-\(index)")].map(makeItem))
                )
            )
            store.waitForPendingWrites()
        }

        let remaining = try FileManager.default.contentsOfDirectory(at: dir, includingPropertiesForKeys: nil)
            .filter { $0.pathExtension == "json" }
        #expect(remaining.count <= 2)
    }
}

import AppKit
import SwiftUI
import Testing
@testable import LonghouseMenuBarCore

struct LocalHistoryTests {
    private let codex = LocalConversation(
        provider: "codex", project: "gateway", modified: 1,
        turns: [LocalTurn(role: "user", text: "Why did login hang?"),
                LocalTurn(role: "assistant", text: "Set the timeout to five seconds.")]
    )
    private let claude = LocalConversation(
        provider: "claude", project: "desktop", modified: 2,
        turns: [LocalTurn(role: "user", text: "How do we fix the app menu?")]
    )

    @Test func findsTheAnswerAndKeepsItsContext() throws {
        let sessions = [claude, codex]
        let hit = try #require(LocalMatch.search(sessions, query: " TIMEOUT ").first)
        #expect(hit.turn == 1)
        #expect(hit.conversation.title == "Why did login hang?")
        let project = try #require(LocalMatch.search(sessions, query: "gateway").first)
        #expect(project.turn == nil && project.conversation.id == codex.id)
        #expect(hit.excerpt == "Set the timeout to five seconds.")
        #expect(LocalMatch.search(sessions, query: "missing").isEmpty)
        #expect(LocalMatch.search(sessions, query: "").count == 2)
    }

    @Test func longRepliesShowTheMatchingPhraseInContext() throws {
        let reply = String(repeating: "first line\n", count: 100) + "Change the café timeout.\nThen restart."
        let chat = LocalConversation(provider: "codex", project: "app", modified: 1,
                                     turns: [LocalTurn(role: "assistant", text: reply)])
        let excerpt = try #require(LocalMatch.search([chat], query: "CAFE").first?.excerpt)
        #expect(excerpt.contains("Change the café timeout. Then restart."))
        #expect(excerpt.hasPrefix("…"))
        #expect(!excerpt.contains("\n"))
    }

    @MainActor @Test func firstRunLayout() async throws {
        _ = NSApplication.shared
        let history = LocalHistory()
        let view = LocalHistoryView(history: history)
            .environment(\.colorScheme, .dark).background(Color(nsColor: .windowBackgroundColor))
        let host = NSHostingView(rootView: view)
        host.appearance = NSAppearance(named: .darkAqua)
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 720, height: 540),
                              styleMask: .borderless, backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = host
        window.orderBack(nil)
        defer { window.close() }
        for state in ["start", "results"] {
            if state == "results" {
                history.accept([.inventory(["codex": 1, "claude": 1, "cursor": 7], 0),
                                .session(codex), .session(claude), .done(0, false)])
            }
            host.layoutSubtreeIfNeeded()
            try await Task.sleep(for: .milliseconds(250))
            host.layoutSubtreeIfNeeded()
            let bitmap = try #require(host.bitmapImageRepForCachingDisplay(in: host.bounds))
            host.cacheDisplay(in: host.bounds, to: bitmap)
            let image = try #require(bitmap.representation(using: .png, properties: [:]))
            #expect(host.fittingSize.width <= 720 && host.fittingSize.height <= 540)
            if let directory = ProcessInfo.processInfo.environment["LONGHOUSE_MENUBAR_ARTIFACT_DIR"] {
                try image.write(to: URL(fileURLWithPath: directory).appending(path: "history-\(state).png"))
                print("history-\(state)=\(image.base64EncodedString())")
            }
        }
    }

    @MainActor @Test func closingDropsThePreview() {
        let history = LocalHistory()
        history.accept([.inventory(["codex": 4, "cursor": 3], 1), .session(codex), .done(2, true)])
        #expect(history.total == 7)
        #expect(history.available == 4)
        #expect(history.errors == 1 && history.skipped == 2 && history.limited)
        history.clear()
        #expect(history.sessions.isEmpty && history.counts == nil && !history.limited)
    }

    @MainActor @Test(.enabled(if: ProcessInfo.processInfo.environment["LONGHOUSE_TEST_APP"] != nil))
    func mountedAppFindsBothAnswers() async throws {
        let path = try #require(ProcessInfo.processInfo.environment["LONGHOUSE_TEST_APP"])
        let bundle = try #require(Bundle(path: path))
        let home = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: home) }
        let fixture = [
            ".codex/sessions/rollout-history.jsonl": #"""
            {"type":"session_meta","timestamp":"2026-01-01T10:00:00Z","payload":{"id":"019c638d-ea04-7983-a845-d0b68a77fa62","cwd":"/tmp/gateway"}}
            {"type":"response_item","timestamp":"2026-01-01T10:00:01Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"What failed?"}]}}
            {"type":"response_item","timestamp":"2026-01-01T10:00:02Z","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Gateway timeout"}]}}
            """#,
            ".claude/projects/store/checkout.jsonl": #"""
            {"type":"user","uuid":"a","timestamp":"2026-01-01T10:00:00Z","message":{"content":"Why did checkout hang?"}}
            {"type":"assistant","uuid":"b","timestamp":"2026-01-01T10:00:01Z","message":{"role":"assistant","content":[{"type":"text","text":"Set the checkout timeout."}]}}
            """#
        ]
        for (name, text) in fixture {
            let file = home.appending(path: name)
            try FileManager.default.createDirectory(at: file.deletingLastPathComponent(), withIntermediateDirectories: true)
            try (text + "\n").write(to: file, atomically: true, encoding: .utf8)
        }
        let history = LocalHistory()
        defer { history.clear() }
        let reader = Process()
        reader.environment = ["HOME": home.path]
        reader.currentDirectoryURL = home
        history.scan(bundle: bundle, process: reader)
        let deadline = ContinuousClock.now.advanced(by: .seconds(15))
        while history.reading && ContinuousClock.now < deadline { try await Task.sleep(for: .milliseconds(20)) }
        #expect(!history.reading)
        #expect(history.failure == nil)
        #expect(history.total == 2)
        #expect(history.messages == 4)
        let hits = LocalMatch.search(history.sessions, query: "timeout")
        #expect(Set(hits.map(\.conversation.provider)) == ["codex", "claude"])
        #expect(hits.allSatisfy { $0.turn == 1 })
        #expect(!FileManager.default.fileExists(atPath: home.appending(path: ".longhouse").path))
    }
}

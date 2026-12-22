import AppKit
import SwiftUI

/// Every setup screen with invented data, for offscreen renders.
@MainActor
enum SetupSamples {
    static let screens = [
        "welcome", "found", "read", "address", "approve", "projects", "projects-ticked", "projects-empty",
        "syncing", "synced", "waiting", "failed",
    ]
    static let home = "/Users/dana"

    static func project(
        _ path: String, _ agents: [String: Int], megabytes: Int64, daysAgo: Double, exists: Bool = true, selected: Bool = false
    ) -> LocalProject {
        LocalProject(
            path: path, agents: agents, sessions: agents.values.reduce(0, +), bytes: megabytes * 1_000_000,
            lastUsedMs: Int64((now.timeIntervalSince1970 - daysAgo * 86_400) * 1000), exists: exists, selected: selected, past: selected
        )
    }

    static let now = Date(timeIntervalSince1970: 1_798_000_000)
    static let projects = LocalProjects(projects: [
        project("\(home)/git/checkout-api", ["claude": 300, "codex": 112], megabytes: 210, daysAgo: 0),
        project("\(home)/dotfiles", ["claude": 38], megabytes: 12, daysAgo: 6),
        project("\(home)/work/acme-payroll", ["cursor": 290], megabytes: 340, daysAgo: 64),
        project("\(home)/work/client-portal", ["codex": 90, "cursor": 87], megabytes: 96, daysAgo: 120),
        project(home, ["claude": 9, "opencode": 4], megabytes: 3, daysAgo: 130),
        project("/tmp/try-1", ["codex": 1], megabytes: 1, daysAgo: 2, exists: false),
    ], unplaced: 17, errors: 0, chosen: false)

    struct Backend: SetupBackend {
        var list: LocalProjects
        var hasSyncedBefore = false
        func install() async throws {}
        func connect(to _: ServerAddress, allowUnencrypted _: Bool, approving: @escaping @Sendable () async -> Void) async throws { await approving() }
        func projects() async throws -> LocalProjects { list }
        func save(_: [(path: String, past: Bool)]) async throws {}
        func startSyncing() async throws {}
    }

    static func view(_ screen: String) -> AnyView? {
        let history = LocalHistory()
        let chat = LocalConversation(
            provider: "claude", project: "checkout-api", modified: 1_797_900_000_000,
            turns: [LocalTurn(role: "user", text: "Why does the Stripe webhook retry fire twice?"),
                    LocalTurn(role: "assistant", text: "The handler returns 500 after it has already saved the order, so Stripe sends it again. Store the event id first and ignore repeats.")],
            folder: "\(home)/git/checkout-api"
        )
        let setup = SetupModel(backend: Backend(list: projects), machineName: "danas-macbook", home: home)
        setup.show(sample: screen)
        var health = HealthSnapshot()
        let payload = { (left: Int, at: String?) in
            HealthSnapshot.EngineStatus(payload: .init(lastShipAt: at, archiveBacklog: .init(pendingSessions: left)))
        }
        switch screen {
        case "welcome":
            return AnyView(LocalHistoryView(history: history, sync: { _ in }))
        case "found", "read":
            history.accept([.inventory(["claude": 640, "codex": 412, "cursor": 188], 0), .session(chat), .done(0, false)])
            return AnyView(LocalHistoryView(
                history: history, sync: { _ in }, opened: screen == "read" ? LocalMatch(conversation: chat, turn: 1, excerpt: nil) : nil
            ))
        case "syncing": health.engineStatus = payload(292, "2026-12-22T17:00:00Z")
        case "synced": health.engineStatus = payload(0, "2026-12-22T17:00:00Z")
        default: if !screens.contains(screen) { return nil }
        }
        return AnyView(SetupView(setup: setup, health: health, back: {}))
    }

    static func render(_ screen: String, to url: URL, appearance: PanelAppearance) throws {
        guard let view = view(screen) else {
            throw HealthSourceError.invalidArguments("Unknown setup screen \(screen). One of: \(screens.joined(separator: ", "))")
        }
        let name: NSAppearance.Name = appearance == .dark ? .darkAqua : .aqua
        let size = NSSize(width: 760, height: 560)
        let host = NSHostingView(rootView: view.frame(width: size.width, height: size.height)
            .environment(\.colorScheme, appearance.colorScheme)
            .background(Color(nsColor: .windowBackgroundColor)))
        host.appearance = NSAppearance(named: name)
        // Lists and async search only fill in once a window owns the view.
        let window = NSWindow(contentRect: NSRect(origin: .zero, size: size), styleMask: [.borderless], backing: .buffered, defer: false)
        window.appearance = host.appearance
        window.contentView = host
        host.layoutSubtreeIfNeeded()
        RunLoop.main.run(until: Date().addingTimeInterval(0.5))
        host.layoutSubtreeIfNeeded()
        guard let rep = host.bitmapImageRepForCachingDisplay(in: host.bounds) else {
            throw HealthSourceError.commandFailed("Failed to render \(screen)")
        }
        host.cacheDisplay(in: host.bounds, to: rep)
        guard let png = rep.representation(using: .png, properties: [:]) else {
            throw HealthSourceError.commandFailed("Failed to encode \(screen)")
        }
        try png.write(to: url)
    }
}

extension SetupModel {
    /// Put the model where a screen needs it, without running any step.
    func show(sample screen: String) {
        typedAddress = "https://dana.longhouse.ai"
        adopt(SetupSamples.projects, server: ServerAddress(typedAddress), synced: 2)
        switch screen {
        case "approve": phase = .approving
        case "projects": phase = .choosing
        case "projects-ticked":
            phase = .choosing
            tickRecent(now: SetupSamples.now)
        case "projects-empty":
            adopt(LocalProjects(projects: [], unplaced: 0, errors: 0, chosen: false), server: server, synced: 0)
            phase = .choosing
        case "syncing", "synced": phase = .syncing
        case "waiting":
            includePast = false
            phase = .syncing
        case "failed":
            phase = .failed(SetupFailure(
                title: "dana.longhouse.ai didn’t answer",
                message: "Check the address and your internet connection. Nothing was uploaded.",
                details: "curl: (6) Could not resolve host", retry: .connect
            ))
        default: phase = .address
        }
    }
}

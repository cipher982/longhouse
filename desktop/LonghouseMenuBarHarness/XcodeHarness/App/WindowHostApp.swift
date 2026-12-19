import AppKit
import LonghouseMenuBarCore
import SwiftUI

@MainActor
private final class WindowHostDelegate: NSObject, NSApplicationDelegate {
    func applicationDidFinishLaunching(_ notification: Notification) {
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.1) {
            NSRunningApplication.current.activate(options: [.activateAllWindows])
            for window in NSApp.windows {
                window.makeKeyAndOrderFront(nil)
            }
        }
    }
}

/// The panel in a window for XCUITest: same flags as the menu bar app.
@main
struct WindowHostApp: App {
    @NSApplicationDelegateAdaptor(WindowHostDelegate.self) private var appDelegate
    @StateObject private var store: StatusStore
    private let runner: ActionRunner

    init() {
        let config: AppConfig
        do {
            config = try AppConfig.parse(arguments: Array(CommandLine.arguments.dropFirst()))
        } catch {
            fputs("Longhouse window host: \(error.localizedDescription)\n", stderr)
            exit(2)
        }
        let store = StatusStore(source: config.source, idleIntervalSeconds: config.idleRefreshSeconds)
        _store = StateObject(wrappedValue: store)
        runner = ActionRunner(effectMode: config.effectMode, logURL: config.actionLogURL, uiURL: config.uiURL)
        store.start()
    }

    var body: some Scene {
        WindowGroup("Longhouse") {
            ControlCenterRootView(store: store, runner: runner)
                .onAppear { store.panelDidAppear() }
                .onDisappear { store.panelDidDisappear() }
        }
        .windowResizability(.contentSize)
    }
}

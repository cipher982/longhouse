import AppKit
import LonghouseMenuBarCore
import SwiftUI

/// The panel in a normal window, for fixture captures and UI tests.
@MainActor
private final class WindowHostAppDelegate: NSObject, NSApplicationDelegate {
    func applicationDidFinishLaunching(_ notification: Notification) {
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.1) {
            NSRunningApplication.current.activate(options: [.activateAllWindows])
            for window in NSApp.windows {
                window.makeKeyAndOrderFront(nil)
            }
        }
    }
}

@main
struct LonghouseMenuBarHarnessApp: App {
    @NSApplicationDelegateAdaptor(WindowHostAppDelegate.self) private var appDelegate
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
        let runner = ActionRunner(effectMode: config.effectMode, logURL: config.actionLogURL, uiURL: config.uiURL)
        _store = StateObject(wrappedValue: store)
        self.runner = runner
        store.start()
        Automation.schedule(
            store: store,
            runner: runner,
            actions: config.exerciseActions,
            quitAfterSeconds: config.quitAfterSeconds,
            quit: { NSApplication.shared.terminate(nil) }
        )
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

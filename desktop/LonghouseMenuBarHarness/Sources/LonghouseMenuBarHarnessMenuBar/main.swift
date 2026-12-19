import AppKit
import LonghouseMenuBarCore

/// Longhouse.app: the control center for this Mac's Longhouse install.
@MainActor
private final class AppDelegate: NSObject, NSApplicationDelegate {
    private let config: AppConfig
    private let store: StatusStore
    private let runner: ActionRunner
    private let history = LocalHistoryWindow()
    private var menuBar: MenuBarStatusController?
    private var statusWindow: StatusWindowController?

    init(config: AppConfig) {
        self.config = config
        store = StatusStore(source: config.source, idleIntervalSeconds: config.idleRefreshSeconds)
        runner = ActionRunner(effectMode: config.effectMode, logURL: config.actionLogURL, uiURL: config.uiURL)
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        NSApplication.shared.setActivationPolicy(.accessory)
        NotificationCenter.default.addObserver(
            self, selector: #selector(openHistory), name: ActionRunner.openHistoryNotification, object: nil
        )
        menuBar = MenuBarStatusController(store: store, runner: runner)
        statusWindow = StatusWindowController(store: store, runner: runner)
        store.start()

        if config.showWindowOnLaunch {
            // A Mac that has never had Longhouse opens on local search: it
            // shows what Longhouse would sync before asking for an account.
            if LocalHistoryWindow.useForFirstLaunch {
                history.show()
            } else {
                statusWindow?.showWindow()
            }
        }
        Automation.schedule(
            store: store,
            runner: runner,
            actions: config.exerciseActions,
            quitAfterSeconds: config.quitAfterSeconds,
            quit: { NSApplication.shared.terminate(nil) }
        )
    }

    @objc private func openHistory() {
        history.show()
    }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        statusWindow?.showWindow()
        return true
    }

    func applicationWillTerminate(_ notification: Notification) {
        history.close()
        store.stop()
    }
}

let config: AppConfig
do {
    config = try AppConfig.parse(arguments: Array(CommandLine.arguments.dropFirst()))
} catch {
    fputs("Longhouse: \(error.localizedDescription)\n", stderr)
    exit(2)
}

if config.outputURL != nil {
    do {
        print(try SnapshotRenderer.renderOnce(config: config).path)
        exit(0)
    } catch {
        fputs("Longhouse: \(error.localizedDescription)\n", stderr)
        exit(1)
    }
}

private let delegate = AppDelegate(config: config)
let app = NSApplication.shared
app.delegate = delegate
app.run()

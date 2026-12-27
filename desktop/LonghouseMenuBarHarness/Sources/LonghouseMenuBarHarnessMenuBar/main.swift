import AppKit
import Combine
import LonghouseMenuBarCore

/// Longhouse.app: the control center for this Mac's Longhouse install.
@MainActor
private final class AppDelegate: NSObject, NSApplicationDelegate {
    private let config: AppConfig
    private let store: StatusStore
    private let runner: ActionRunner
    private let setup: SetupWindow
    /// A link can arrive before launch finishes, and decides what opens.
    private var launchLink: URL?
    private var launched = false
    private var menuBar: MenuBarStatusController?
    private var statusWindow: StatusWindowController?
    private var updates: AnyCancellable?

    init(config: AppConfig) {
        self.config = config
        store = StatusStore(source: config.source, idleIntervalSeconds: config.idleRefreshSeconds)
        setup = SetupWindow(store: store)
        runner = ActionRunner(effectMode: config.effectMode, logURL: config.actionLogURL, uiURL: config.uiURL)
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        NSApplication.shared.setActivationPolicy(.accessory)
        for (name, selector) in [
            (ActionRunner.openHistoryNotification, #selector(openHistory)),
            (ActionRunner.connectNotification, #selector(connect)),
            (ActionRunner.chooseProjectsNotification, #selector(chooseProjects)),
        ] {
            NotificationCenter.default.addObserver(self, selector: selector, name: name, object: nil)
        }
        menuBar = MenuBarStatusController(store: store, runner: runner)
        statusWindow = StatusWindowController(store: store, runner: runner)
        if config.source.isLive, config.effectMode == .live {
            let update = AppUpdate { NSApp.windows.contains { $0.isVisible && $0.canBecomeKey } }
            updates = store.$load.sink { [weak store] _ in update.follow(store?.snapshot) }
        }
        store.start()

        if config.showWindowOnLaunch {
            // A Mac that is not signed in opens on local search: it shows what
            // Longhouse finds before asking for an account.
            if let link = launchLink, setup.open(link: link) {
                // Already showing the address the link carried.
            } else if SetupWindow.needsSetup {
                setup.showFirstLaunch()
            } else {
                statusWindow?.showWindow()
            }
        }
        launched = true
        Automation.schedule(
            store: store,
            runner: runner,
            actions: config.exerciseActions,
            quitAfterSeconds: config.quitAfterSeconds,
            quit: { NSApplication.shared.terminate(nil) }
        )
    }

    @objc private func openHistory() { setup.showSearch() }
    @objc private func connect() { setup.showConnect() }
    @objc private func chooseProjects() { setup.showProjects() }

    func application(_ application: NSApplication, open urls: [URL]) {
        guard let link = urls.first else { return }
        guard launched else {
            launchLink = link
            return
        }
        if !setup.open(link: link) { statusWindow?.showWindow() }
    }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        if setup.returnToWindow() { return true }
        if SetupWindow.needsSetup { setup.showFirstLaunch() } else { statusWindow?.showWindow() }
        return true
    }

    func applicationWillTerminate(_ notification: Notification) {
        setup.close()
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

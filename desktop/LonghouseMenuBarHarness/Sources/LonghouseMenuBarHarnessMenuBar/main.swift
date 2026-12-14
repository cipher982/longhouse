import AppKit
import LonghouseMenuBarCore

@MainActor
private enum HarnessMenuBarLaunchState {
    static var appDelegate: HarnessMenuBarAppDelegate?
}

@MainActor
private final class HarnessMenuBarAppDelegate: NSObject, NSApplicationDelegate {
    private let config: HarnessRuntimeConfig
    private let actionSink: SpyHealthActionSink
    private lazy var store = SnapshotStore(source: config.source)
    private let history = LocalHistoryWindow()
    private var localItem: NSStatusItem?

    private var menuBarController: MenuBarStatusController?
    private var statusWindowController: StatusWindowController?

    init(
        config: HarnessRuntimeConfig,
        actionSink: SpyHealthActionSink
    ) {
        self.config = config
        self.actionSink = actionSink
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        NSApplication.shared.setActivationPolicy(.accessory)

        NotificationCenter.default.addObserver(
            self, selector: #selector(openHistory), name: LocalHistoryWindow.openRequest, object: nil
        )
        // Keep health commands, the status cache and the realtime client out
        // of a clean local launch. Existing machines keep the live panel.
        if config.showStatusWindowOnLaunch && LocalHistoryWindow.useForFirstLaunch {
            let item = NSStatusBar.system.statusItem(withLength: NSStatusItem.squareLength)
            localItem = item
            item.button?.image = MenuBarBrandIcon.image()
            item.button?.toolTip = "Longhouse"
            let menu = NSMenu()
            menu.addItem(withTitle: "Search this Mac…", action: #selector(openHistory), keyEquivalent: "").target = self
            menu.addItem(withTitle: "Connection settings…", action: #selector(openStatus), keyEquivalent: "").target = self
            menu.addItem(.separator())
            menu.addItem(withTitle: "Quit Longhouse", action: #selector(NSApplication.terminate(_:)), keyEquivalent: "q")
            item.menu = menu
            openHistory()
        } else {
            startStatus()
        }
    }

    @objc private func openHistory() {
        history.show { [weak self] in self?.openStatus() }
    }

    @objc private func openStatus() {
        if let localItem {
            NSStatusBar.system.removeStatusItem(localItem)
            self.localItem = nil
            startStatus()
        } else {
            statusWindowController?.showWindow()
        }
    }

    func applicationWillTerminate(_ notification: Notification) {
        history.close()
    }

    private func startStatus() {
        statusWindowController = StatusWindowController(
            store: store,
            actionSink: actionSink,
            refreshIntervalSeconds: config.refreshIntervalSeconds
        )
        menuBarController = MenuBarStatusController(
            store: store,
            actionSink: actionSink,
            refreshIntervalSeconds: config.refreshIntervalSeconds
        )

        if config.showStatusWindowOnLaunch {
            statusWindowController?.showWindow()
        }

        let toggleProfile = config.toggleProfileLogURL.map {
            HarnessAutomationCoordinator.ToggleProfileConfiguration(
                logURL: $0,
                count: config.toggleProfileCount,
                intervalMilliseconds: config.toggleProfileIntervalMilliseconds
            )
        }

        HarnessAutomationCoordinator.schedule(
            store: store,
            actionSink: actionSink,
            exerciseActions: config.exerciseActions,
            toggleProfile: toggleProfile,
            triggerToggle: { [weak self] in
                self?.menuBarController?.performAutomationToggle()
            },
            panelPresented: { [weak self] in
                self?.menuBarController?.isPanelPresented ?? false
            },
            quitAfterSeconds: config.quitAfterSeconds,
            quit: { NSApplication.shared.terminate(nil) }
        )
    }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        if localItem != nil { openHistory() } else { statusWindowController?.showWindow() }
        return true
    }
}

let parsed: HarnessRuntimeConfig
do {
    parsed = try HarnessRuntimeConfig.parse(arguments: Array(CommandLine.arguments.dropFirst()))
} catch {
    fputs("LonghouseDesktopMenuBar: \(error.localizedDescription)\n", stderr)
    exit(2)
}

let actionSink = SpyHealthActionSink(
    logURL: parsed.actionLogURL,
    uiURL: parsed.uiURL,
    effectMode: parsed.effectMode
)
private let delegate = HarnessMenuBarAppDelegate(config: parsed, actionSink: actionSink)

HarnessMenuBarLaunchState.appDelegate = delegate

let app = NSApplication.shared
app.delegate = delegate
app.run()

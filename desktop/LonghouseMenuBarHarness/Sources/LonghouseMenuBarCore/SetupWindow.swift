import AppKit
import SwiftUI

/// The app's one big window: search this Mac's conversations, then connect and
/// choose what to sync.
@MainActor
public final class SetupWindow: NSObject, NSWindowDelegate {
    private var window: NSWindow?
    private let history = LocalHistory()
    private let setup = SetupModel()
    private let store: StatusStore
    private let route = SetupRoute()

    public init(store: StatusStore) {
        self.store = store
        super.init()
        setup.browserFinished = { [weak self] in _ = self?.returnToWindow() }
    }

    /// This Mac has no Longhouse sign-in, so opening the app starts setup.
    public static var needsSetup: Bool {
        AppBundleLocation.unsupportedBundlePath(currentBundlePath: Bundle.main.bundleURL.path) == nil
            && !LiveSetup.isConnected
    }

    /// Search first, or straight to Connect when the installer or a sign-in
    /// already left an address: that owner came to connect.
    public func showFirstLaunch() {
        if let address = LiveSetup.storedAddress {
            setup.fill(address)
            route.showsSetup = true
        }
        present()
    }

    public func showSearch() {
        route.showsSetup = false
        present()
    }

    public func showConnect() {
        if let address = LiveSetup.storedAddress { setup.fill(address) }
        route.showsSetup = true
        present()
    }

    public func showProjects() {
        route.showsSetup = true
        setup.choose(server: LiveSetup.storedAddress)
        present()
    }

    /// `longhouse://connect?url=…` from the web app or an email. A connected Mac
    /// is never pointed elsewhere by a link. `longhouse://projects`, from the page
    /// that approved this Mac, returns to the project list. Returns whether it was used.
    public func open(link: URL) -> Bool {
        if link.host?.lowercased() == "projects", !Self.needsSetup {
            if !returnToWindow() { showProjects() }
            return true
        }
        guard Self.needsSetup, let address = ServerAddress(link: link) else { return false }
        setup.fill(address)
        route.showsSetup = true
        present()
        return true
    }

    /// Bring setup back where it was, if it is open.
    public func returnToWindow() -> Bool {
        guard window != nil else { return false }
        present()
        return true
    }

    private func present() {
        if window == nil {
            let root = SetupRoot(history: history, setup: setup, store: store, route: route) { [weak self] in self?.close() }
            let window = NSWindow(contentViewController: NSHostingController(rootView: root))
            window.styleMask = [.titled, .closable, .resizable, .miniaturizable]
            window.isReleasedWhenClosed = false
            window.isRestorable = false
            window.title = "Longhouse"
            window.setContentSize(NSSize(width: 760, height: 560))
            window.center()
            window.delegate = self
            self.window = window
            store.panelDidAppear()
        }
        NSApp.activate(ignoringOtherApps: true)
        window?.makeKeyAndOrderFront(nil)
        // macOS may refuse to activate an app that is not in front. The window
        // still has to be seen: this app has no Dock icon to find it by.
        window?.orderFrontRegardless()
    }

    public func windowWillClose(_ notification: Notification) {
        // Leaving halfway is safe: an unfinished step stops, and nothing syncs
        // that was not chosen. The menu bar offers the rest.
        history.clear()
        if [.choosing, .syncing].contains(setup.phase) {
            setup.markReviewed()
            store.projectsReviewed()
        }
        // The choice is already on disk; let the service finish starting.
        if setup.phase != .saving { setup.cancel() }
        window = nil
        store.panelDidDisappear()
        store.refresh()
    }

    public func close() {
        window?.close()
    }
}

@MainActor
final class SetupRoute: ObservableObject {
    @Published var showsSetup = false
}

private struct SetupRoot: View {
    let history: LocalHistory
    let setup: SetupModel
    @ObservedObject var store: StatusStore
    @ObservedObject var route: SetupRoute
    let close: () -> Void

    var body: some View {
        if route.showsSetup {
            SetupView(setup: setup, health: store.snapshot, back: { route.showsSetup = false }, done: close)
        } else {
            LocalHistoryView(history: history, sync: store.snapshot?.needsSetup == false ? nil : { folder in
                setup.suggest(folder)
                route.showsSetup = true
            })
        }
    }
}

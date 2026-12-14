import AppKit
import SwiftUI

@MainActor
public final class LocalHistoryWindow: NSObject, NSWindowDelegate {
    public static let openRequest = Notification.Name("Longhouse.OpenLocalHistory")
    private var window: NSWindow?
    private let history = LocalHistory()

    public static var useForFirstLaunch: Bool {
        AppBundleLocation.unsupportedBundlePath(currentBundlePath: Bundle.main.bundleURL.path) == nil
            && LonghouseCLI.resolveExecutable() == nil
            && LonghouseCLI.resolveEngineExecutable() == nil
    }

    public func show(status: @escaping () -> Void) {
        if window == nil {
            let view = LocalHistoryView(history: history, showStatus: status)
            let window = NSWindow(contentViewController: NSHostingController(rootView: view))
            window.styleMask = [.titled, .closable, .resizable, .miniaturizable]
            window.isReleasedWhenClosed = false
            window.isRestorable = false
            window.title = "Longhouse"
            window.setContentSize(NSSize(width: 890, height: 600))
            window.center()
            window.delegate = self
            self.window = window
        }
        NSApp.activate(ignoringOtherApps: true)
        window?.makeKeyAndOrderFront(nil)
    }

    public func windowWillClose(_ notification: Notification) {
        history.clear()
        window = nil
    }

    public func close() {
        window?.close()
    }
}

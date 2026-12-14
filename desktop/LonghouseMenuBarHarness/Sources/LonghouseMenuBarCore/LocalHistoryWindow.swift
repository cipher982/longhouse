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

    public func show() {
        if window == nil {
            let view = LocalHistoryView(history: history)
            let window = NSWindow(contentViewController: NSHostingController(rootView: view))
            window.styleMask = [.titled, .closable, .resizable, .miniaturizable]
            window.isReleasedWhenClosed = false
            window.isRestorable = false
            window.title = "Longhouse"
            window.setContentSize(NSSize(width: 720, height: 540))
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

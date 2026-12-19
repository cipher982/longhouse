import AppKit
import Combine
import SwiftUI

/// The same panel in an ordinary window, shown when Longhouse.app is opened by
/// hand (from Finder, the Dock or the installer).
@MainActor
public final class StatusWindowController: NSWindowController, NSWindowDelegate {
    private let hostingController: NSHostingController<ControlCenterRootView>
    private let store: StatusStore
    private var isOnScreen = false
    private var cancellables: Set<AnyCancellable> = []

    public init(store: StatusStore, runner: ActionRunner) {
        self.store = store
        hostingController = NSHostingController(rootView: ControlCenterRootView(store: store, runner: runner))
        hostingController.sizingOptions = [.preferredContentSize, .intrinsicContentSize]
        let window = NSWindow(
            contentRect: NSRect(origin: .zero, size: MenuBarPanelSizing.defaultSize()),
            styleMask: [.titled, .closable],
            backing: .buffered,
            defer: false
        )
        window.title = "Longhouse"
        window.isReleasedWhenClosed = false
        window.contentViewController = hostingController
        window.center()
        super.init(window: window)
        window.delegate = self
        store.objectWillChange
            .sink { [weak self] _ in DispatchQueue.main.async { self?.fitContent() } }
            .store(in: &cancellables)
    }

    @available(*, unavailable)
    public required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    public func showWindow() {
        guard let window else { return }
        if !isOnScreen {
            isOnScreen = true
            store.panelDidAppear()
        }
        NSApp.activate(ignoringOtherApps: true)
        window.makeKeyAndOrderFront(nil)
        fitContent()
    }

    public func windowWillClose(_ notification: Notification) {
        guard isOnScreen else { return }
        isOnScreen = false
        store.panelDidDisappear()
    }

    private func fitContent() {
        guard isOnScreen, let window, window.isVisible else { return }
        let size = MenuBarPanelSizing.measuredSize(for: hostingController.view)
        if window.contentRect(forFrameRect: window.frame).size != size {
            window.setContentSize(size)
        }
    }
}

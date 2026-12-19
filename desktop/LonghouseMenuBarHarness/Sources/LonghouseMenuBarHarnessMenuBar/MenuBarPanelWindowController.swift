import AppKit
import LonghouseMenuBarCore
import SwiftUI

@MainActor
private final class MenuBarPanelWindow: NSPanel {
    override var canBecomeKey: Bool { true }
    override var canBecomeMain: Bool { false }
}

/// A borderless panel hung under the status item.
@MainActor
final class MenuBarPanelWindowController: NSWindowController {
    private let hostingController: NSHostingController<ControlCenterRootView>

    init(rootView: ControlCenterRootView) {
        hostingController = NSHostingController(rootView: rootView)
        hostingController.sizingOptions = [.preferredContentSize, .intrinsicContentSize]
        let size = MenuBarPanelSizing.defaultSize()
        let window = MenuBarPanelWindow(
            contentRect: NSRect(origin: .zero, size: size),
            styleMask: [.borderless, .nonactivatingPanel],
            backing: .buffered,
            defer: false
        )
        window.title = "Longhouse"
        window.isReleasedWhenClosed = false
        window.backgroundColor = .clear
        window.isOpaque = false
        window.hasShadow = true
        window.level = .statusBar
        window.collectionBehavior = [.transient, .moveToActiveSpace]
        window.hidesOnDeactivate = false
        window.animationBehavior = .none
        window.contentViewController = hostingController
        window.setContentSize(size)
        super.init(window: window)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    var isPresented: Bool { window?.isVisible == true }

    func show(relativeTo button: NSStatusBarButton) {
        window?.orderFrontRegardless()
        fitAndPosition(relativeTo: button)
    }

    func hide() {
        window?.orderOut(nil)
    }

    /// Size to the content and hang centred under the icon, inside the screen.
    func fitAndPosition(relativeTo button: NSStatusBarButton?) {
        guard isPresented, let window, let button, let buttonWindow = button.window else { return }
        let screenFrame = buttonWindow.screen?.visibleFrame ?? NSScreen.main?.visibleFrame ?? .zero
        let maximumHeight = min(MenuBarPanelLayout.maximumWindowHeight, screenFrame.height - 24)
        let size = MenuBarPanelSizing.measuredSize(for: hostingController.view, maximumHeight: maximumHeight)
        let icon = buttonWindow.convertToScreen(button.convert(button.bounds, to: nil))
        var originX = round(icon.midX - size.width / 2)
        originX = max(screenFrame.minX + 8, min(originX, screenFrame.maxX - size.width - 8))
        let frame = NSRect(x: originX, y: round(icon.minY - size.height - 6), width: size.width, height: size.height)
        if window.frame != frame {
            window.setFrame(frame, display: true)
        }
    }

    func containsScreenPoint(_ point: NSPoint) -> Bool {
        window?.frame.contains(point) == true
    }
}

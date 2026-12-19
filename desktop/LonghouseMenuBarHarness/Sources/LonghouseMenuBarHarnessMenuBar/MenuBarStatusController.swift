import AppKit
import Combine
import LonghouseMenuBarCore
import SwiftUI

/// The status item: the Longhouse icon, a dot when the user has something to
/// do, and the panel on click.
@MainActor
final class MenuBarStatusController: NSObject {
    private let store: StatusStore
    private let statusItem: NSStatusItem
    private let panelController: MenuBarPanelWindowController
    private var cancellables: Set<AnyCancellable> = []
    private var localMonitor: Any?
    private var globalMonitor: Any?
    private var renderedBadge: PanelTone??
    private var renderedTooltip: String?

    init(store: StatusStore, runner: ActionRunner) {
        self.store = store
        statusItem = NSStatusBar.system.statusItem(withLength: NSStatusItem.squareLength)
        panelController = MenuBarPanelWindowController(rootView: ControlCenterRootView(store: store, runner: runner))
        super.init()

        if let button = statusItem.button {
            button.imagePosition = .imageOnly
            button.imageScaling = .scaleNone
            button.target = self
            button.action = #selector(togglePanel(_:))
            button.sendAction(on: [.leftMouseUp])
        }
        store.objectWillChange
            .sink { [weak self] _ in
                DispatchQueue.main.async {
                    self?.renderStatusItem()
                    self?.panelController.fitAndPosition(relativeTo: self?.statusItem.button)
                }
            }
            .store(in: &cancellables)
        renderStatusItem()
    }

    var isPanelPresented: Bool { panelController.isPresented }

    @objc private func togglePanel(_ sender: Any?) {
        if panelController.isPresented {
            closePanel()
        } else if let button = statusItem.button {
            store.panelDidAppear()
            panelController.show(relativeTo: button)
            installEventMonitors()
        }
    }

    private func closePanel() {
        guard panelController.isPresented else { return }
        panelController.hide()
        store.panelDidDisappear()
        removeEventMonitors()
    }

    private func renderStatusItem() {
        guard let button = statusItem.button else { return }
        let model = store.model
        let badge = model.iconBadge
        if renderedBadge != .some(badge) {
            button.image = MenuBarBrandIcon.image(attentionColor: badge.map(Self.badgeColor))
            renderedBadge = .some(badge)
        }
        if renderedTooltip != model.tooltip {
            button.toolTip = model.tooltip
            button.setAccessibilityLabel(model.tooltip)
            renderedTooltip = model.tooltip
        }
    }

    private static func badgeColor(_ tone: PanelTone) -> NSColor {
        tone == .problem ? .systemRed : .systemOrange
    }

    // MARK: Closing on outside click and Escape

    private func installEventMonitors() {
        guard localMonitor == nil, globalMonitor == nil else { return }
        localMonitor = NSEvent.addLocalMonitorForEvents(
            matching: [.leftMouseDown, .rightMouseDown, .otherMouseDown, .keyDown]
        ) { [weak self] event in
            guard let self else { return event }
            if event.type == .keyDown {
                if event.keyCode == 53 { self.closePanel(); return nil }
                return event
            }
            if !self.isInsidePanelOrIcon(NSEvent.mouseLocation) { self.closePanel() }
            return event
        }
        globalMonitor = NSEvent.addGlobalMonitorForEvents(
            matching: [.leftMouseDown, .rightMouseDown, .otherMouseDown]
        ) { [weak self] _ in
            Task { @MainActor in
                guard let self, !self.isInsidePanelOrIcon(NSEvent.mouseLocation) else { return }
                self.closePanel()
            }
        }
    }

    private func removeEventMonitors() {
        if let localMonitor { NSEvent.removeMonitor(localMonitor) }
        if let globalMonitor { NSEvent.removeMonitor(globalMonitor) }
        localMonitor = nil
        globalMonitor = nil
    }

    private func isInsidePanelOrIcon(_ point: NSPoint) -> Bool {
        if panelController.containsScreenPoint(point) { return true }
        guard let button = statusItem.button, let window = button.window else { return false }
        let frame = window.convertToScreen(button.convert(button.bounds, to: nil))
        return frame.insetBy(dx: -6, dy: -6).contains(point)
    }
}

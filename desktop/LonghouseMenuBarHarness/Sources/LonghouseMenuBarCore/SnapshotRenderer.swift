import AppKit
import SwiftUI

/// Renders the panel for one fixture to a PNG, offscreen and deterministic:
/// ages are measured from the fixture's own `collected_at`.
@MainActor
public enum SnapshotRenderer {
    /// `--output <png>`: take one reading (the fixture, or one run of the
    /// status command) and render what the panel shows for it. Needs no window
    /// or GUI session, so it works on the bench and over ssh.
    public static func renderOnce(config: AppConfig) throws -> URL {
        guard let outputURL = config.outputURL else {
            throw HealthSourceError.invalidArguments("Pass --output <png-path> to render the panel")
        }
        if let screen = config.setupScreen {
            try SetupSamples.render(screen, to: outputURL, appearance: config.appearance)
            return outputURL
        }
        let store = StatusStore(source: config.source)
        if config.source.isLive {
            store.readNow()
        }
        try renderPNG(store: store, outputURL: outputURL, appearance: config.appearance)
        return outputURL
    }

    public static func renderPNG(
        store: StatusStore,
        outputURL: URL,
        appearance: PanelAppearance = .dark
    ) throws {
        let rootView = ControlCenterView(model: store.model, feedback: nil, isRefreshing: false) { _ in }
            .environment(\.colorScheme, appearance.colorScheme)
            .background(appearance == .dark ? Color.black : Color(white: 0.92))

        let hostingView = NSHostingView(rootView: rootView)
        // AppKit-backed controls read the view's appearance, not SwiftUI's
        // colorScheme; without this they draw for the wrong scheme offscreen.
        hostingView.appearance = NSAppearance(named: appearance == .dark ? .darkAqua : .aqua)
        let size = MenuBarPanelSizing.measuredSize(for: hostingView)
        hostingView.frame = NSRect(origin: .zero, size: size)
        hostingView.layoutSubtreeIfNeeded()

        guard let rep = hostingView.bitmapImageRepForCachingDisplay(in: hostingView.bounds) else {
            throw HealthSourceError.commandFailed("Failed to render the panel")
        }
        rep.size = size
        hostingView.cacheDisplay(in: hostingView.bounds, to: rep)
        guard let png = rep.representation(using: .png, properties: [:]) else {
            throw HealthSourceError.commandFailed("Failed to encode the PNG")
        }
        try png.write(to: outputURL)
    }
}

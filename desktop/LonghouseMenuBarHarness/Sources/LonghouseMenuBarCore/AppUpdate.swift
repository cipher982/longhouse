import AppKit
import Foundation
import OSLog

/// Keeps this app on the release the Machine Agent runs.
///
/// The Machine Agent updates itself, and the `longhouse` commands with it. The
/// app follows: when it sees a newer release running, it installs that release
/// of itself with the signed installer it carries, then starts again. The app
/// does this rather than the Machine Agent because macOS lets an app replace
/// itself, and asks the owner before anything else may.
@MainActor
public final class AppUpdate {
    /// A failed attempt is tried again after this long.
    static let retryInterval: TimeInterval = 3600
    static let launchAgentLabel = "ai.longhouse.app"
    private static let logger = Logger(subsystem: "ai.longhouse.desktop", category: "app-update")

    private let bundle: Bundle
    private let isOnScreen: () -> Bool
    private var lastAttempt: Date?
    private var running = false
    /// The new release is on disk and this process is still the old one.
    private var installed = false

    /// `isOnScreen`: whether the owner is looking at a Longhouse window. It is
    /// never closed under them; the update waits.
    public init(bundle: Bundle = .main, isOnScreen: @escaping () -> Bool) {
        self.bundle = bundle
        self.isOnScreen = isOnScreen
    }

    /// The release to install, or nil when there is nothing to follow. Only a
    /// released app follows, and only a released Machine Agent leads: a build
    /// made on this Mac is somebody's work.
    nonisolated static func releaseToInstall(app: String?, engine: HealthSnapshot.BuildIdentity?) -> String? {
        guard engine?.channel == "release",
              let running = engine?.version, let theirs = release(running),
              let app, let ours = release(app),
              ours != [0, 0, 0], ours.lexicographicallyPrecedes(theirs)
        else { return nil }
        return running
    }

    private nonisolated static func release(_ version: String) -> [Int]? {
        guard version.wholeMatch(of: /\d+\.\d+\.\d+/) != nil else { return nil }
        return version.split(separator: ".").compactMap { Int($0) }
    }

    public func follow(_ snapshot: HealthSnapshot?, now: Date = Date()) {
        guard !running, !isOnScreen() else { return }
        if installed { return restart() }
        guard lastAttempt.map({ now.timeIntervalSince($0) >= Self.retryInterval }) ?? true,
              AppBundleLocation.unsupportedBundlePath(currentBundlePath: bundle.bundlePath) == nil,
              let version = Self.releaseToInstall(
                  app: bundle.infoDictionary?["CFBundleShortVersionString"] as? String,
                  engine: snapshot?.build?.runningEngine
              ),
              let script = bundle.url(forResource: "install", withExtension: "sh")
        else { return }
        running = true
        lastAttempt = now
        Task {
            defer { running = false }
            do {
                let result = try await Command(
                    "/bin/bash", [script.path],
                    environment: ["LONGHOUSE_COMPONENTS": "app", "LONGHOUSE_INSTALL_VERSION": version]
                ).run()
                guard result.status == 0 else {
                    Self.logger.error("Longhouse.app \(version, privacy: .public) did not install: \(result.text, privacy: .public)")
                    return
                }
                Self.logger.info("Longhouse.app \(version, privacy: .public) installed")
                installed = true
                if !isOnScreen() { restart() }
            } catch {
                Self.logger.error("Longhouse.app update could not run: \(error.localizedDescription, privacy: .public)")
            }
        }
    }

    /// A helper opens the new app once this process is gone. Under a
    /// LaunchAgent (`scripts/dev/dogfood-runtime.sh` installs one) launchd would
    /// kill that helper, and restarts the app itself after a failed exit.
    private func restart() {
        if ProcessInfo.processInfo.environment["XPC_SERVICE_NAME"] == Self.launchAgentLabel { exit(75) }
        let helper = Process()
        helper.executableURL = URL(fileURLWithPath: "/bin/sh")
        helper.arguments = [
            "-c", #"while kill -0 "$1" 2>/dev/null; do sleep 0.2; done; exec /usr/bin/open -g "$2" --args --live"#,
            "sh", String(ProcessInfo.processInfo.processIdentifier), bundle.bundlePath,
        ]
        do {
            try helper.run()
            NSApplication.shared.terminate(nil)
        } catch {
            Self.logger.error("Could not start the new Longhouse.app: \(error.localizedDescription, privacy: .public)")
        }
    }
}

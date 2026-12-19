import AppKit
import Foundation

public enum EffectMode: String, Sendable {
    /// Do the thing.
    case live
    /// Record the action and change nothing (smoke tests, UI tests, perf soak).
    case logOnly = "log-only"
}

/// Runs panel actions against this Mac and reports what happened.
///
/// Every action is appended to `--action-log` as one JSON line
/// (`{"action":…,"title":…}`) before it runs, which is what the harness smoke
/// test and the UI tests check.
@MainActor
public final class ActionRunner {
    public static let openHistoryNotification = Notification.Name("Longhouse.OpenLocalHistory")

    private let effectMode: EffectMode
    private let logURL: URL?
    private let fallbackURL: URL?

    public init(effectMode: EffectMode = .live, logURL: URL? = nil, uiURL: URL? = nil) {
        self.effectMode = effectMode
        self.logURL = logURL
        self.fallbackURL = uiURL
    }

    public func run(_ action: PanelAction, store: StatusStore) {
        record(action, title: store.model.title)
        guard effectMode == .live else {
            if action == .refresh { store.refresh() }
            store.setFeedback(ActionFeedback(style: .info, title: "Recorded \(action.rawValue)"))
            return
        }
        let snapshot = store.snapshot
        switch action {
        case .refresh:
            store.refresh()
        case .connect:
            // Sign-in is interactive (an address prompt, then approval in the
            // browser), so it runs where the user can see it.
            if let command = LonghouseCLI.setupTerminalCommand(), Self.openTerminal(command: command) {
                store.setFeedback(ActionFeedback(
                    style: .info,
                    title: "Sign-in opened in Terminal",
                    detail: "Enter your Longhouse address there and approve this Mac in the browser."
                ))
            } else {
                store.setFeedback(ActionFeedback(
                    style: .failure,
                    title: "Terminal didn't open",
                    detail: "Run: longhouse auth --url <your-longhouse-url> && longhouse machine repair --repair-service"
                ))
            }
        case .repair:
            startRepair(snapshot: snapshot, store: store)
        case .openStorageSettings:
            let opened = URL(string: "x-apple.systempreferences:com.apple.settings.Storage")
                .map { NSWorkspace.shared.open($0) } ?? false
            if !opened {
                store.setFeedback(ActionFeedback(
                    style: .failure, title: "Storage Settings didn't open",
                    detail: "Open System Settings › General › Storage."
                ))
            }
        case .showDetails:
            let command = LonghouseCLI.resolveExecutable().map { "'\($0.path)' local-health" } ?? "longhouse local-health"
            if !Self.openTerminal(command: command) {
                store.setFeedback(ActionFeedback(style: .failure, title: "Terminal didn't open", detail: "Run: longhouse local-health"))
            }
        case .openLonghouse:
            if let url = snapshot?.serverURL ?? fallbackURL, NSWorkspace.shared.open(url) {
                return
            }
            store.setFeedback(ActionFeedback(
                style: .failure, title: "No Longhouse address yet", detail: "Connect this Mac first."
            ))
        case .searchHistory:
            NotificationCenter.default.post(name: Self.openHistoryNotification, object: nil)
        case .openLogs:
            let directory = snapshot?.logDirectory
                ?? FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent(".longhouse/agent/logs")
            if !FileManager.default.fileExists(atPath: directory.path) || !NSWorkspace.shared.open(directory) {
                store.setFeedback(ActionFeedback(style: .failure, title: "No logs yet", detail: directory.path))
            }
        case .copyDiagnostics:
            guard let raw = store.rawJSON, let text = String(data: raw, encoding: .utf8) else {
                store.setFeedback(ActionFeedback(style: .failure, title: "Nothing to copy yet"))
                return
            }
            NSPasteboard.general.clearContents()
            NSPasteboard.general.setString(text, forType: .string)
            store.setFeedback(ActionFeedback(style: .success, title: "Copied this Mac's status as JSON"))
        case .revealApp:
            NSWorkspace.shared.activateFileViewerSelecting([Bundle.main.bundleURL])
        case .quit:
            NSApplication.shared.terminate(nil)
        }
    }

    private func startRepair(snapshot: HealthSnapshot?, store: StatusStore) {
        guard let invocation = LonghouseCLI.repairInvocation(reasons: snapshot?.reasonSet ?? []) else {
            store.setFeedback(ActionFeedback(
                style: .failure, title: "Repair couldn't start",
                detail: "The longhouse command is not installed. Connect this Mac first."
            ))
            return
        }
        store.setFeedback(ActionFeedback(style: .info, title: "Repairing…", detail: "This takes up to two minutes."))
        let home = FileManager.default.homeDirectoryForCurrentUser
        Task {
            let feedback = await Task.detached(priority: .userInitiated) {
                RepairResult.run(invocation: invocation, home: home)
            }.value
            store.setFeedback(feedback)
            store.refresh()
        }
    }

    private func record(_ action: PanelAction, title: String) {
        guard let logURL else { return }
        let line: [String: String] = [
            "action": action.rawValue,
            "title": title,
            "at": ISO8601DateFormatters.actionLogTimestamp(for: Date()),
        ]
        guard var data = try? JSONSerialization.data(withJSONObject: line, options: [.sortedKeys]) else { return }
        data.append(0x0A)
        let manager = FileManager.default
        try? manager.createDirectory(at: logURL.deletingLastPathComponent(), withIntermediateDirectories: true)
        if !manager.fileExists(atPath: logURL.path) {
            manager.createFile(atPath: logURL.path, contents: nil)
        }
        guard let handle = try? FileHandle(forWritingTo: logURL) else { return }
        defer { try? handle.close() }
        _ = try? handle.seekToEnd()
        try? handle.write(contentsOf: data)
    }

    /// `do script` alone opens the window behind the app in front, so a user
    /// who clicked a button saw the Dock icon bounce and no Terminal;
    /// `activate` brings it forward.
    nonisolated static func terminalScriptSource(command: String) -> String {
        let escaped = command.replacingOccurrences(of: "\\", with: "\\\\")
            .replacingOccurrences(of: "\"", with: "\\\"")
        return """
        tell application "Terminal"
            activate
            do script "\(escaped)"
        end tell
        """
    }

    static func openTerminal(command: String) -> Bool {
        guard let script = NSAppleScript(source: terminalScriptSource(command: command)) else { return false }
        var error: NSDictionary?
        script.executeAndReturnError(&error)
        return error == nil
    }
}

/// `longhouse machine repair --json` and what its answer means for the user.
enum RepairResult {
    struct Output: Decodable {
        let state: String
        let headline: String
        let notes: [String]?
    }

    static func run(invocation: (launchPath: String, arguments: [String]), home: URL) -> ActionFeedback {
        do {
            let result = try runNativeCommand(
                launchPath: invocation.launchPath, arguments: invocation.arguments,
                timeoutSeconds: 120, currentDirectory: home
            )
            guard result.status == 0 else {
                let stderr = String(decoding: result.errorOutput, as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines)
                return ActionFeedback(style: .failure, title: "Repair failed", detail: stderr.isEmpty ? "Exit status \(result.status)." : stderr)
            }
            return feedback(for: result.output)
        } catch HealthSourceError.timedOut {
            return ActionFeedback(
                style: .failure, title: "Repair took too long",
                detail: "It was stopped after two minutes. Show details to see where this Mac stands."
            )
        } catch {
            return ActionFeedback(style: .failure, title: "Repair failed", detail: error.localizedDescription)
        }
    }

    static func feedback(for output: Data) -> ActionFeedback {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        guard let decoded = try? decoder.decode(Output.self, from: output) else {
            return ActionFeedback(style: .failure, title: "Repair returned something unexpected")
        }
        let detail = ([decoded.headline] + (decoded.notes ?? [])).joined(separator: " ")
        switch decoded.state.lowercased() {
        case "service_recovered":
            return ActionFeedback(style: .success, title: "Repaired", detail: detail)
        case "recovery_pending":
            return ActionFeedback(style: .info, title: "Repair is still finishing", detail: detail)
        case let state where state.hasPrefix("rejected_"):
            return ActionFeedback(style: .failure, title: "Repair refused", detail: detail)
        default:
            return ActionFeedback(style: .failure, title: "Repair failed", detail: detail)
        }
    }
}

import Foundation

/// Launch flags shared by the menu bar app, the window host and the snapshot
/// renderer. `scripts/qa/menubar-harness.sh`, `scripts/ci/perf-soak.py`, the
/// release smoke and the LaunchAgent the installer writes all pass these.
public struct AppConfig {
    public let source: any HealthSource
    public let outputURL: URL?
    public let actionLogURL: URL?
    public let uiURL: URL?
    public let effectMode: EffectMode
    public let exerciseActions: [PanelAction]
    public let quitAfterSeconds: TimeInterval?
    public let idleRefreshSeconds: TimeInterval?
    public let appearance: PanelAppearance
    /// Opened by hand (no `--live`, no fixture): show the window, not only
    /// the menu bar icon.
    public let showWindowOnLaunch: Bool
    /// Render one setup screen with sample data instead of the panel.
    public let setupScreen: String?

    public static func parse(arguments: [String]) throws -> AppConfig {
        var inputURL: URL?
        var outputURL: URL?
        var actionLogURL: URL?
        var uiURL: URL?
        var effectMode = EffectMode.live
        var exerciseActions: [PanelAction] = []
        var quitAfterSeconds: TimeInterval?
        var idleRefreshSeconds: TimeInterval?
        var appearance = PanelAppearance.dark
        var healthExecutable: String?
        var healthArguments: [String] = []
        var explicitLive = false
        var setupScreen: String?

        var iterator = arguments.makeIterator()
        func value(after flag: String) throws -> String {
            guard let next = iterator.next() else {
                throw HealthSourceError.invalidArguments("Expected a value after \(flag)")
            }
            return next
        }

        while let argument = iterator.next() {
            switch argument {
            case "--input":
                inputURL = URL(fileURLWithPath: try value(after: argument))
            case "--output":
                outputURL = URL(fileURLWithPath: try value(after: argument))
            case "--action-log":
                actionLogURL = URL(fileURLWithPath: try value(after: argument))
            case "--ui-url":
                guard let url = URL(string: try value(after: argument)) else {
                    throw HealthSourceError.invalidArguments("Expected a URL after --ui-url")
                }
                uiURL = url
            case "--effect-mode":
                guard let mode = EffectMode(rawValue: try value(after: argument)) else {
                    throw HealthSourceError.invalidArguments("Expected --effect-mode live|log-only")
                }
                effectMode = mode
            case "--exercise-actions":
                exerciseActions = try value(after: argument)
                    .split(separator: ",")
                    .map { $0.trimmingCharacters(in: .whitespaces) }
                    .filter { !$0.isEmpty }
                    .map { token in
                        guard let action = PanelAction(rawValue: token) else {
                            throw HealthSourceError.invalidArguments("Unknown action: \(token)")
                        }
                        return action
                    }
            case "--quit-after":
                guard let seconds = TimeInterval(try value(after: argument)) else {
                    throw HealthSourceError.invalidArguments("Expected seconds after --quit-after")
                }
                quitAfterSeconds = seconds
            case "--refresh-seconds":
                guard let seconds = TimeInterval(try value(after: argument)), seconds > 0 else {
                    throw HealthSourceError.invalidArguments("Expected seconds after --refresh-seconds")
                }
                idleRefreshSeconds = seconds
            case "--appearance":
                guard let parsed = PanelAppearance(rawValue: try value(after: argument)) else {
                    throw HealthSourceError.invalidArguments("Expected --appearance dark|light")
                }
                appearance = parsed
            case "--health-exec":
                healthExecutable = try value(after: argument)
            case "--health-arg":
                healthArguments.append(try value(after: argument))
            case "--setup-screen":
                setupScreen = try value(after: argument)
            case "--live":
                explicitLive = true
            case "-ApplePersistenceIgnoreState":
                _ = try value(after: argument)
            default:
                throw HealthSourceError.invalidArguments("Unknown argument: \(argument)")
            }
        }

        let source: any HealthSource
        if let inputURL {
            source = FixtureHealthSource(fileURL: inputURL)
        } else if let healthExecutable {
            source = CommandHealthSource(launchPath: healthExecutable, arguments: healthArguments)
        } else {
            source = CommandHealthSource()
        }

        return AppConfig(
            source: source,
            outputURL: outputURL,
            actionLogURL: actionLogURL,
            uiURL: uiURL,
            effectMode: effectMode,
            exerciseActions: exerciseActions,
            quitAfterSeconds: quitAfterSeconds,
            idleRefreshSeconds: idleRefreshSeconds,
            appearance: appearance,
            showWindowOnLaunch: inputURL == nil && !explicitLive,
            setupScreen: setupScreen
        )
    }
}

/// `--exercise-actions` and `--quit-after`: run each action once against the
/// first reading, then quit. Smoke tests and the perf soak drive the app this
/// way.
@MainActor
public enum Automation {
    public static func schedule(
        store: StatusStore,
        runner: ActionRunner,
        actions: [PanelAction],
        quitAfterSeconds: TimeInterval?,
        quit: @escaping @MainActor () -> Void
    ) {
        guard !actions.isEmpty || quitAfterSeconds != nil else { return }
        Task { @MainActor in
            if !actions.isEmpty {
                let deadline = Date().addingTimeInterval(5)
                while store.snapshot == nil, Date() < deadline {
                    try? await Task.sleep(for: .milliseconds(50))
                }
                for action in actions where action != .quit {
                    runner.run(action, store: store)
                }
            }
            guard let quitAfterSeconds else { return }
            try? await Task.sleep(for: .seconds(quitAfterSeconds))
            quit()
        }
    }
}

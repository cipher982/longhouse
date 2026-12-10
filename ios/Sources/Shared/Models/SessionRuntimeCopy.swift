import Foundation

private let sessionGenericHomeLabels: Set<String> = ["On this Mac", "Hosted", "Moved to cloud", "This machine"]
private func sessionIdentitySubtitle(
    provider: String?,
    project: String?,
    host: String?
) -> String? {
    var parts: [String] = []
    let providerName = ProviderBrands.displayName(provider, fallback: "").trimmingCharacters(in: .whitespacesAndNewlines)
    if !providerName.isEmpty { parts.append(providerName) }
    if let project = project?.trimmingCharacters(in: .whitespacesAndNewlines), !project.isEmpty {
        parts.append(project)
    }
    if let host, !host.isEmpty {
        parts.append(host)
    }
    return parts.isEmpty ? nil : parts.joined(separator: " · ")
}

private func sessionIdentityHost(deviceId: String?, homeLabel: String?) -> String? {
    for candidate in [deviceId, homeLabel] {
        guard let value = candidate?.trimmingCharacters(in: .whitespacesAndNewlines), !value.isEmpty else { continue }
        if !sessionGenericHomeLabels.contains(value) { return value }
    }
    return nil
}

/// Copy the session chrome derives from served facts. Pure and testable: the
/// header subtitle, the dock's elapsed anchor, and the mono tail line all come
/// from fields the client already holds, so none of this invents state.
extension SessionDetail {
    /// "Codex · zerg · clifford" — provider, project, machine. Identity lives
    /// in the navigation bar; activity lives in the dock.
    var identitySubtitle: String? {
        sessionIdentitySubtitle(
            provider: provider,
            project: project,
            host: identityHost
        )
    }

    /// The registered machine id first. `home_label` is sometimes a machine
    /// name and sometimes a phrase such as "On this Mac"; identity names a
    /// machine or nothing. (`originLabel` is the launch environment, not a host.)
    var identityHost: String? {
        sessionIdentityHost(deviceId: deviceId, homeLabel: homeLabel)
    }

    /// When the current activity observation began. Executing sessions count
    /// up from here; idle ones read it as "last activity".
    var activityStartedAt: Date? {
        let candidates = [stateFacts.activityObservedAt, stateFacts.primary?.observedAt]
        for candidate in candidates {
            if let candidate, let parsed = LonghouseDateParser.parse(candidate) {
                return parsed
            }
        }
        return nil
    }

    /// The newest thing the agent is doing: the running tool's command, its
    /// summary, or its latest output line. Only while executing — an idle
    /// session has nothing live to say. The agent's own reply is not activity:
    /// it is already in the transcript, and repeating it under "Thinking" read
    /// as a second copy.
    ///
    /// The live preview names its input by what it is: `command` only for a
    /// shell tool (tool-tiers `shell_classifier.shell_tools`), `summary` for
    /// every other tool.
    /// So only a `command` reads as a shell line with `$ `; a summary such as
    /// "Stop task-22740" is shown plainly.
    var runtimeTailLine: String? {
        guard isSessionExecuting, !isWaitingOnBackgroundWork, !isCompactingContext,
              let preview = transcriptPreview, preview.isStale != true else {
            return nil
        }
        if let toolName = preview.toolName, !toolName.isEmpty {
            if case .string(let value)? = preview.toolInputJSON?["command"] {
                let line = Self.firstMeaningfulLine(value)
                if !line.isEmpty { return "$ " + line }
            }
            if case .string(let value)? = preview.toolInputJSON?["summary"] {
                let line = Self.firstMeaningfulLine(value)
                if !line.isEmpty { return line }
            }
            if let output = preview.toolOutputText, let line = Self.lastMeaningfulLine(output) {
                return line
            }
            return nil
        }
        return nil
    }

    private static func firstMeaningfulLine(_ text: String) -> String {
        text.split(whereSeparator: \.isNewline)
            .map { $0.trimmingCharacters(in: .whitespaces) }
            .first { !$0.isEmpty } ?? ""
    }

    private static func lastMeaningfulLine(_ text: String) -> String? {
        text.split(whereSeparator: \.isNewline)
            .map { $0.trimmingCharacters(in: .whitespaces) }
            .last { !$0.isEmpty }
    }
}

extension SessionSummary {
    /// The timeline already carries enough identity to paint the session
    /// header before the detail request returns.
    var identitySubtitle: String? {
        sessionIdentitySubtitle(
            provider: provider,
            project: project,
            host: sessionIdentityHost(deviceId: deviceId, homeLabel: homeLabel)
        )
    }
}

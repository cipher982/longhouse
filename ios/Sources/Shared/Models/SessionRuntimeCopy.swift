import Foundation

private let sessionGenericHomeLabels: Set<String> = ["On this Mac", "Hosted", "Moved to cloud", "This machine"]
private func sessionIdentitySubtitle(project: String?, host: String?, note: String? = nil) -> String? {
    let parts = [project, host, note]
        .compactMap { $0?.trimmingCharacters(in: .whitespacesAndNewlines) }
        .filter { !$0.isEmpty }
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
    /// "zerg · clifford": where the session runs, under its title. The agent's mark is on
    /// the composer's model button and activity is in its toolbar. The context in use
    /// follows it; without a reading, the crons do.
    var identitySubtitle: String? {
        let crons = usageLatest?.contextPercent == nil ? (sessionCrons ?? []).count : 0
        return sessionIdentitySubtitle(
            project: project,
            host: identityHost,
            note: crons == 0 ? nil : (crons == 1 ? "1 cron" : "\(crons) crons")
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
}

extension SessionSummary {
    /// The timeline already carries enough identity to paint the session
    /// header before the detail request returns.
    var identitySubtitle: String? {
        sessionIdentitySubtitle(
            project: project,
            host: sessionIdentityHost(deviceId: deviceId, homeLabel: homeLabel)
        )
    }
}

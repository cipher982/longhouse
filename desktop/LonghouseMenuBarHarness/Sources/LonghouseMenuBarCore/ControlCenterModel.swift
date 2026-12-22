import Foundation

/// The menu bar app is the control center for this Mac's Longhouse install:
/// connect it, see that it is syncing, fix it when it is not, and search its
/// local history. Sessions and other machines live in the web app; this panel
/// never lists them.
///
/// `ControlCenterModel.make` is the whole presentation policy: one pure
/// function from the engine's health reading to what the panel and the icon
/// say. Copy states what is true now ("Uploads up to date"), never intent.

public enum PanelTone: String, Equatable, Sendable {
    /// Working normally.
    case ok
    /// Worth knowing, nothing to do (offline, server updating, importing).
    case info
    /// Something to look at; Longhouse keeps working.
    case attention
    /// Broken until the user acts.
    case problem
    /// No reading yet.
    case neutral

    /// The icon carries a dot only when the user has something to do.
    var badgesIcon: Bool { self == .attention || self == .problem }
}

public enum PanelAction: String, CaseIterable, Codable, Sendable {
    case refresh
    case connect
    case chooseProjects
    case repair
    case openStorageSettings
    case showDetails
    case openLonghouse
    case searchHistory
    case openLogs
    case copyDiagnostics
    case revealApp
    case quit

    public var title: String {
        switch self {
        case .refresh: "Try again"
        case .connect: "Connect this Mac"
        case .chooseProjects: "Choose projects"
        case .repair: "Repair"
        case .openStorageSettings: "Open Storage Settings"
        case .showDetails: "Show details"
        case .openLonghouse: "Open Longhouse"
        case .searchHistory: "Search this Mac's history"
        case .openLogs: "Open logs"
        case .copyDiagnostics: "Copy diagnostics"
        case .revealApp: "Show in Finder"
        case .quit: "Quit Longhouse"
        }
    }
}

/// One line about this Mac, led by a coloured dot.
public struct PanelFact: Equatable, Identifiable, Sendable {
    public let id: String
    public let text: String
    public let tone: PanelTone
}

/// What is wrong and the one button that fixes it.
public struct PanelCard: Equatable, Sendable {
    public let detail: String
    public let action: PanelAction?
    /// Shown as a plain link next to the button.
    public let secondaryAction: PanelAction?
}

/// How the last attempts to read health went.
public enum LoadState: Equatable, Sendable {
    case checking
    case loaded(at: Date)
    case failed(message: String, command: String?, lastSuccessAt: Date?)
}

public struct ControlCenterModel: Equatable, Sendable {
    public let tone: PanelTone
    public let title: String
    public let subtitle: String?
    public let card: PanelCard?
    public let facts: [PanelFact]
    public let footer: String?

    /// One failed reading right after a good one is shown as the good one; a
    /// reading this old is not trusted at all.
    public static let staleAfterSeconds: TimeInterval = 90

    public var tooltip: String { "Longhouse: \(title)" }
    public var iconBadge: PanelTone? { tone.badgesIcon ? tone : nil }

    /// `newProjects`: names of projects agents started in since the owner last
    /// chose. They are held, and the panel is where the owner finds out.
    public static func make(
        snapshot: HealthSnapshot?, load: LoadState, now: Date, newProjects: [String] = []
    ) -> ControlCenterModel {
        switch load {
        case .checking where snapshot == nil:
            return ControlCenterModel(
                tone: .neutral, title: "Checking this Mac…", subtitle: nil, card: nil, facts: [], footer: nil
            )
        case let .failed(message, command, lastSuccessAt):
            let recent = lastSuccessAt.map { now.timeIntervalSince($0) < staleAfterSeconds } ?? false
            if !recent || snapshot == nil {
                return unavailable(message: message, command: command)
            }
        case let .loaded(at):
            if now.timeIntervalSince(at) > staleAfterSeconds {
                return unavailable(
                    message: "The last status check finished \(AgeLabel.ago(now.timeIntervalSince(at))).",
                    command: nil
                )
            }
        case .checking:
            break
        }
        guard let snapshot else {
            return unavailable(message: "No status reading yet.", command: nil)
        }
        return make(snapshot: snapshot, now: now, newProjects: newProjects)
    }

    static func make(snapshot: HealthSnapshot, now: Date, newProjects: [String] = []) -> ControlCenterModel {
        let footer = footer(for: snapshot)

        if let path = snapshot.installLocationBlockedPath {
            return ControlCenterModel(
                tone: .problem,
                title: "Move Longhouse to Applications",
                subtitle: nil,
                card: PanelCard(
                    detail: "Longhouse only runs from the Applications folder. It is open from \(path). Quit it, move it to Applications, and open it again.",
                    action: .revealApp,
                    secondaryAction: nil
                ),
                facts: [],
                footer: footer
            )
        }

        if snapshot.needsSetup {
            return ControlCenterModel(
                tone: .info,
                title: "Not connected yet",
                subtitle: nil,
                card: PanelCard(
                    detail: "Search this Mac's Claude Code and Codex conversations here, or sync the projects you choose to your phone.",
                    action: .connect,
                    secondaryAction: .searchHistory
                ),
                facts: [],
                footer: footer
            )
        }

        let facts = [uploadsFact(snapshot, now: now), historyFact(snapshot)].compactMap { $0 }
        let server = snapshot.serverLabel ?? "your Longhouse"
        if snapshot.machineSetup?.chosenProjects == 0 {
            // Setup stopped before the choice: the service is not running
            // because there is nothing to run it for, which is not a fault.
            return ControlCenterModel(
                tone: .info,
                title: "Choose what to sync",
                subtitle: nil,
                card: PanelCard(
                    detail: "This Mac is connected to \(server). Nothing syncs until you choose projects.",
                    action: .chooseProjects,
                    secondaryAction: .searchHistory
                ),
                facts: [],
                footer: footer
            )
        }
        let reasons = snapshot.reasonSet
        let offline = snapshot.engineStatus?.payload?.isOffline == true
            || !reasons.isDisjoint(with: ["reported_offline", "engine_offline"])
        let updating = !reasons.isDisjoint(with: ["host_updating", "host_update_slow"])
            || ["updating", "slow_update"].contains(snapshot.hostLink?.state ?? "")

        var problem = Problem.matching(snapshot)
        // Not reaching the server is expected while offline or while it updates.
        if problem?.id == "unreachable", offline || updating {
            problem = nil
        }
        if let problem {
            return ControlCenterModel(
                tone: problem.tone(severity: snapshot.severity),
                title: problem.title(server: server),
                subtitle: nil,
                card: PanelCard(detail: problem.detail, action: problem.action, secondaryAction: nil),
                facts: facts,
                footer: footer
            )
        }
        if offline {
            return ControlCenterModel(
                tone: .info, title: "Offline",
                subtitle: "History uploads when this Mac is back online",
                card: nil, facts: facts, footer: footer
            )
        }
        if updating {
            return ControlCenterModel(
                tone: .info, title: "Server updating",
                subtitle: "\(server) is restarting",
                card: nil, facts: facts, footer: footer
            )
        }
        let unexplained = reasons.subtracting(Problem.passingReasons)
        if !unexplained.isEmpty, snapshot.healthState == "broken" || snapshot.healthState == "degraded" {
            // A reason this app has no words for: say so plainly and hand over
            // the engine's own summary.
            let engineSummary = snapshot.headline.flatMap { $0.hasPrefix("Longhouse native health") ? nil : $0 }
            return ControlCenterModel(
                tone: snapshot.severity == "red" ? .problem : .attention,
                title: "Longhouse needs attention",
                subtitle: nil,
                card: PanelCard(
                    detail: engineSummary.map { "\($0). Details shows what Longhouse found." }
                        ?? "Details shows what Longhouse found on this Mac.",
                    action: .showDetails,
                    secondaryAction: nil
                ),
                facts: facts,
                footer: footer
            )
        }
        return ControlCenterModel(
            tone: .ok, title: "Syncing", subtitle: server, card: newProjectsCard(newProjects), facts: facts, footer: footer
        )
    }

    private static func newProjectsCard(_ names: [String]) -> PanelCard? {
        guard let first = names.first else { return nil }
        let detail = switch names.count {
        case 1: "\(first) is new here and isn’t syncing."
        case 2: "\(first) and \(names[1]) are new here and aren’t syncing."
        default: "\(first) and \(names.count - 1) other projects are new here and aren’t syncing."
        }
        return PanelCard(detail: detail, action: .chooseProjects, secondaryAction: nil)
    }

    private static func unavailable(message: String, command: String?) -> ControlCenterModel {
        var detail = message
        if let command, !command.isEmpty {
            detail += "\n\(command)"
        }
        return ControlCenterModel(
            tone: .attention,
            title: "Can't read this Mac's status",
            subtitle: nil,
            card: PanelCard(detail: detail, action: .refresh, secondaryAction: .openLogs),
            facts: [],
            footer: nil
        )
    }

    private static func footer(for snapshot: HealthSnapshot) -> String? {
        let parts = [
            snapshot.realtime?.machineName,
            snapshot.engineVersion.map { "Longhouse \($0)" },
        ].compactMap { $0 }.filter { !$0.isEmpty }
        return parts.isEmpty ? nil : parts.joined(separator: " · ")
    }

    private static func uploadsFact(_ snapshot: HealthSnapshot, now: Date) -> PanelFact? {
        guard snapshot.engineStatus != nil else { return nil }
        let payload = snapshot.engineStatus?.payload
        let last = snapshot.lastUploadDate.map { "last upload \(AgeLabel.ago(now.timeIntervalSince($0)))" }
        // A status file the engine stopped writing says nothing about now.
        if snapshot.engineStatus?.fresh == false {
            return PanelFact(id: "uploads", text: ["Uploads stopped", last].compactMap { $0 }.joined(separator: " · "), tone: .problem)
        }
        if payload?.isOffline == true {
            return PanelFact(id: "uploads", text: ["Uploads paused", last].compactMap { $0 }.joined(separator: " · "), tone: .info)
        }
        if payload?.shippingProgress?.stalled == true {
            return PanelFact(id: "uploads", text: ["Uploads stalled", last].compactMap { $0 }.joined(separator: " · "), tone: .attention)
        }
        if payload?.shippingProgress?.pendingWork == true {
            return PanelFact(id: "uploads", text: ["Uploading", last].compactMap { $0 }.joined(separator: " · "), tone: .ok)
        }
        if let last {
            return PanelFact(id: "uploads", text: "Uploads up to date · \(last)", tone: .ok)
        }
        // The engine forgets its last upload when it restarts, so this is also
        // what a long-connected Mac says for its first seconds after one.
        return PanelFact(id: "uploads", text: "No uploads since Longhouse started", tone: .neutral)
    }

    private static func historyFact(_ snapshot: HealthSnapshot) -> PanelFact? {
        guard let backlog = snapshot.engineStatus?.payload?.archiveBacklog else { return nil }
        if backlog.state == "paused" || backlog.mode == "paused" {
            return PanelFact(id: "history", text: "History import paused", tone: .info)
        }
        if let pending = backlog.pendingSessions, pending > 0 {
            let count = pending.formatted(.number)
            return PanelFact(
                id: "history",
                text: "Importing history · \(count) conversation\(pending == 1 ? "" : "s") left",
                tone: .info
            )
        }
        return PanelFact(id: "history", text: "All history imported", tone: .ok)
    }
}

/// Engine reasons this app has words and a button for. The engine's reason
/// list (`native_desktop_suggested_action_ids` in `engine/src/device.rs`) is
/// the source; the first rule whose reasons appear wins.
struct Problem: Equatable {
    let id: String
    let reasons: Set<String>
    let titleTemplate: String
    let detail: String
    let action: PanelAction
    /// Problems that stop syncing are red whatever the engine's severity.
    let blocksSync: Bool

    func title(server: String) -> String {
        titleTemplate.replacingOccurrences(of: "{server}", with: server)
    }

    func tone(severity: String?) -> PanelTone {
        if blocksSync || severity == "red" { return .problem }
        return .attention
    }

    /// Reasons that pass on their own and never earn a card: the Mac is
    /// offline, the server is updating, or the engine is catching up.
    static let passingReasons: Set<String> = [
        "reported_offline", "engine_offline", "host_updating", "host_update_slow",
        "engine_reconciling", "engine_status_aging", "engine_status_age_unknown",
    ]

    static func matching(_ snapshot: HealthSnapshot) -> Problem? {
        let reasons = snapshot.reasonSet
        return rules.first { !$0.reasons.isDisjoint(with: reasons) }
    }

    static let rules: [Problem] = [
        Problem(
            id: "identity",
            reasons: ["machine_identity_mismatch"],
            titleTemplate: "Signed in as a different device",
            detail: "This Mac's sign-in belongs to another device on your account. Details shows the command that fixes it.",
            action: .showDetails, blocksSync: true
        ),
        Problem(
            id: "workspace-deleted",
            reasons: ["workspace_deleted"],
            titleTemplate: "{server} no longer exists",
            detail: "The Longhouse this Mac synced to was deleted. Connect this Mac to another one, or uninstall Longhouse.",
            action: .connect, blocksSync: true
        ),
        Problem(
            id: "not-running",
            reasons: ["service_stopped", "service_not_installed", "sync_not_running", "engine_status_missing"],
            titleTemplate: "Longhouse isn't running",
            detail: "History on this Mac is not syncing. Repair starts it again.",
            action: .repair, blocksSync: true
        ),
        Problem(
            id: "needs-repair",
            reasons: [
                "service_generation_mismatch", "service_artifact_mismatch", "service_machine_name_mismatch",
                "service_state_hash_mismatch", "engine_status_unreadable", "engine_status_stale",
                "engine_projection_stale", "state_database_corrupt",
            ],
            titleTemplate: "Longhouse needs a repair",
            detail: "Its background service on this Mac is out of date or not answering. Repair fixes it in place.",
            action: .repair, blocksSync: true
        ),
        Problem(
            id: "engine-refused",
            reasons: ["engine_startup_refused"],
            titleTemplate: "Longhouse couldn't start",
            detail: "Its background service on this Mac refused to start. Repair tries again; Details shows why.",
            action: .repair, blocksSync: true
        ),
        Problem(
            id: "server-older",
            reasons: ["server_older_than_engine"],
            titleTemplate: "{server} is older than this Mac's Longhouse",
            detail: "Uploads that need the newer server wait until it updates. Nothing is lost.",
            action: .showDetails, blocksSync: false
        ),
        Problem(
            id: "disk",
            reasons: ["disk_full", "disk_critically_low", "disk_low"],
            titleTemplate: "This Mac is almost out of disk space",
            detail: "Longhouse needs free space to keep recording this Mac's history.",
            action: .openStorageSettings, blocksSync: false
        ),
        Problem(
            id: "database",
            reasons: ["state_database_locked", "state_database_readonly", "state_database_unavailable"],
            titleTemplate: "Longhouse can't open its database",
            detail: "Its local database on this Mac is locked or read-only. Details shows which file.",
            action: .showDetails, blocksSync: true
        ),
        Problem(
            id: "upload-blocked",
            reasons: [
                "storage_v2_sources_blocked", "storage_v2_sources_unresolved", "storage_v2_sources_proof_unknown",
                "storage_v2_outbox_unreadable", "payload_rejected", "payload_too_large", "parse_errors",
                "spool_dead", "spool_dead_letters", "outbox_stuck",
            ],
            titleTemplate: "Some history couldn't upload",
            detail: "It is kept on this Mac. Details shows which files and why.",
            action: .showDetails, blocksSync: false
        ),
        Problem(
            id: "unreachable",
            reasons: [
                "heartbeat_post_failed", "heartbeat_evidence_rejected", "heartbeat_evidence_partial", "heartbeat_stale",
                "transport_unavailable", "runtime_unavailable", "runtime_protocol_unsupported", "server_errors",
                "connect_errors", "ship_stalled", "rate_limited", "retryable_client_errors",
            ],
            titleTemplate: "Can't reach {server}",
            detail: "Longhouse keeps retrying on its own. History stays on this Mac until it uploads.",
            action: .showDetails, blocksSync: false
        ),
        Problem(
            id: "import-stopped",
            reasons: ["archive_dead_lettered", "archive_repair_paused"],
            titleTemplate: "Importing older history stopped",
            detail: "New conversations still sync. Details shows what stopped the import.",
            action: .showDetails, blocksSync: false
        ),
        Problem(
            id: "record-skipped",
            reasons: ["transcript_records_skipped"],
            titleTemplate: "A message was too large to sync",
            detail: "The rest of its conversation synced, and the timeline marks where the message was.",
            action: .showDetails, blocksSync: false
        ),
        Problem(
            id: "events-behind",
            reasons: ["runtime_events_backlogged"],
            titleTemplate: "Live updates from this Mac are behind",
            detail: "Longhouse is working through them on its own. History is not affected.",
            action: .showDetails, blocksSync: false
        ),
        Problem(
            id: "session",
            reasons: [
                "managed_session_control_degraded", "managed_session_detached", "managed_unknown_phase",
                "managed_launch_recovery_exhausted", "managed_launch_recovery_active", "managed_launch_recovery_unreadable",
            ],
            titleTemplate: "An agent session on this Mac needs a look",
            detail: "Longhouse lost track of a session it started here. Open Longhouse to see which one.",
            action: .openLonghouse, blocksSync: false
        ),
        Problem(
            id: "leftover-process",
            reasons: ["orphaned_managed_bridge"],
            titleTemplate: "A leftover agent process is running",
            detail: "It is not attached to any session. Details lists it with the command that stops it.",
            action: .showDetails, blocksSync: false
        ),
        Problem(
            id: "provider",
            reasons: [
                "provider_cli_version_unknown", "provider_live_route_e2e_warning", "provider_release_blocked",
                "provider_support_needs_attention",
            ],
            titleTemplate: "A coding agent on this Mac needs a check",
            detail: "Its installed version may not work fully with Longhouse. Details shows which one.",
            action: .showDetails, blocksSync: false
        ),
    ]
}

/// "12s", "4m", "3h", "2d".
public enum AgeLabel {
    /// "just now" under five seconds, otherwise "12s ago", "2m ago".
    public static func ago(_ seconds: TimeInterval) -> String {
        seconds < 5 ? "just now" : "\(compact(seconds)) ago"
    }

    public static func compact(_ seconds: TimeInterval) -> String {
        let value = Int(seconds.rounded(.down))
        switch value {
        case ..<60: return "\(max(0, value))s"
        case ..<3600: return "\(value / 60)m"
        case ..<86400: return "\(value / 3600)h"
        default: return "\(value / 86400)d"
        }
    }
}

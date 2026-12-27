import Foundation

/// The part of `longhouse local-health --json` the control center reads.
///
/// The engine owns health: it classifies the machine (`health_state`,
/// `severity`), names what is wrong (`reasons`) and what to do about it
/// (`suggested_action_ids`, `suggested_actions`). This app only words that for
/// a person and offers the matching button, so every field here is optional
/// and unknown fields are ignored. `engine/src/device.rs`
/// (`desktop_envelope_matches_the_swift_consumer_fixture`) keeps the envelope
/// and `Tests/.../Fixtures/native-desktop-health.json` in step.
public struct HealthSnapshot: Codable, Equatable, Sendable {
    public var collectedAt: String?
    /// `healthy`, `degraded`, `broken` or `setup_required`.
    public var healthState: String?
    /// `green`, `yellow`, `red` or `info`.
    public var severity: String?
    /// The engine's one-line summary, used only for reasons this app has no
    /// words of its own for.
    public var headline: String?
    public var reasons: [String]?
    public var suggestedActions: [String]?
    public var suggestedActionIds: [String]?
    public var engineStatus: EngineStatus?
    public var transport: Transport?
    public var hostLink: HostLink?
    public var machineSetup: MachineSetup?
    public var realtime: Realtime?
    public var build: Build?
    /// Set by this app, never by the engine: Longhouse.app is running from
    /// somewhere other than /Applications.
    public var installLocationBlockedPath: String?

    public struct EngineStatus: Codable, Equatable, Sendable {
        public var path: String?
        public var fresh: Bool?
        public var payload: EnginePayload?
    }

    public struct EnginePayload: Codable, Equatable, Sendable {
        public var lastShipAt: String?
        public var isOffline: Bool?
        public var version: String?
        public var archiveBacklog: ArchiveBacklog?
        public var shippingProgress: ShippingProgress?
    }

    public struct ArchiveBacklog: Codable, Equatable, Sendable {
        /// `complete` or `paused`; anything else means work remains.
        public var state: String?
        public var mode: String?
        public var pendingSessions: Int?
    }

    public struct ShippingProgress: Codable, Equatable, Sendable {
        public var pendingWork: Bool?
        public var stalled: Bool?
    }

    public struct Transport: Codable, Equatable, Sendable {
        /// `healthy`, `degraded`, `broken` or `unknown`.
        public var status: String?
        public var statusSummary: String?
    }

    public struct HostLink: Codable, Equatable, Sendable {
        /// `serving`, `updating`, `slow_update`, ...
        public var state: String?
    }

    public struct MachineSetup: Codable, Equatable, Sendable {
        public var configured: Bool?
        /// Projects ticked in setup; nil when this Mac chose by date.
        public var chosenProjects: Int?
    }

    public struct Realtime: Codable, Equatable, Sendable {
        public var runtimeUrl: String?
        public var machineName: String?
    }

    public struct Build: Codable, Equatable, Sendable {
        public var runningEngine: BuildIdentity?
    }

    public struct BuildIdentity: Codable, Equatable, Sendable {
        public var version: String?
        /// `release` for a published build.
        public var channel: String?
    }

    public init(
        collectedAt: String? = nil,
        healthState: String? = nil,
        severity: String? = nil,
        headline: String? = nil,
        reasons: [String]? = nil,
        suggestedActions: [String]? = nil,
        suggestedActionIds: [String]? = nil,
        engineStatus: EngineStatus? = nil,
        transport: Transport? = nil,
        hostLink: HostLink? = nil,
        machineSetup: MachineSetup? = nil,
        realtime: Realtime? = nil,
        build: Build? = nil,
        installLocationBlockedPath: String? = nil
    ) {
        self.collectedAt = collectedAt
        self.healthState = healthState
        self.severity = severity
        self.headline = headline
        self.reasons = reasons
        self.suggestedActions = suggestedActions
        self.suggestedActionIds = suggestedActionIds
        self.engineStatus = engineStatus
        self.transport = transport
        self.hostLink = hostLink
        self.machineSetup = machineSetup
        self.realtime = realtime
        self.build = build
        self.installLocationBlockedPath = installLocationBlockedPath
    }

    public static func decode(_ data: Data) throws -> HealthSnapshot {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try decoder.decode(HealthSnapshot.self, from: data)
    }

    /// No `longhouse` command on this Mac yet: it has never been set up.
    public static let notInstalled = HealthSnapshot(
        healthState: "setup_required",
        severity: "info",
        reasons: ["machine_setup_required"],
        suggestedActionIds: ["sign_in"]
    )

    public static func installLocationBlocked(path: String) -> HealthSnapshot {
        HealthSnapshot(healthState: "broken", severity: "red", installLocationBlockedPath: path)
    }

    // MARK: Derived facts

    public var reasonSet: Set<String> { Set(reasons ?? []) }

    public var needsSetup: Bool {
        healthState == "setup_required"
            || machineSetup?.configured == false
            || reasonSet.contains("machine_setup_required")
    }

    /// The server's address without the scheme, e.g. `you.longhouse.ai`.
    public var serverLabel: String? {
        guard let raw = realtime?.runtimeUrl, let url = URL(string: raw), let host = url.host else {
            return nil
        }
        if let port = url.port { return "\(host):\(port)" }
        return host
    }

    public var serverURL: URL? {
        realtime?.runtimeUrl.flatMap(URL.init(string:))
    }

    public var lastUploadDate: Date? {
        engineStatus?.payload?.lastShipAt.flatMap(ISO8601DateFormatters.parse)
    }

    public var collectedAtDate: Date? {
        collectedAt.flatMap(ISO8601DateFormatters.parse)
    }

    /// `~/.longhouse/agent/logs`, next to the engine's status file.
    public var logDirectory: URL? {
        guard let path = engineStatus?.path, !path.isEmpty else { return nil }
        return URL(fileURLWithPath: path).deletingLastPathComponent().appendingPathComponent("logs", isDirectory: true)
    }

    public var engineVersion: String? {
        build?.runningEngine?.version ?? engineStatus?.payload?.version
    }
}

import Foundation
import OSLog

// MARK: - Console session launch

public struct MachineLaunchProviderOption: Decodable, Sendable, Hashable {
    public let provider: String
}

/// A provider the machine's engine can drive but cannot run right now
/// (signed out, CLI missing). Never launchable; shown so the user can fix it.
public struct MachineLaunchUnavailableProvider: Decodable, Sendable, Hashable {
    public let provider: String
    public let reason: String
    public let remediation: String?

    public init(provider: String, reason: String, remediation: String?) {
        self.provider = provider
        self.reason = reason
        self.remediation = remediation
    }
}

/// A provider login the Machine Agent started on a machine: open the URL,
/// enter `userCode` (device_code) or paste back the page's code (paste_code).
public struct ProviderSignInStart: Decodable, Sendable, Hashable {
    public let attemptId: String
    public let provider: String
    public let flow: String
    public let verificationUrl: String
    public let userCode: String?
    public let prerequisite: String?
    public let expiresInSecs: Int

    private enum CodingKeys: String, CodingKey {
        case attemptId = "attempt_id"
        case provider, flow, prerequisite
        case verificationUrl = "verification_url"
        case userCode = "user_code"
        case expiresInSecs = "expires_in_secs"
    }
}

public struct MachineLaunchProjection: Decodable, Sendable, Hashable {
    public let blockedBy: String?
    public let providers: [MachineLaunchProviderOption]
    public let defaultProvider: String?
    public let unavailableProviders: [MachineLaunchUnavailableProvider]

    public init(
        blockedBy: String?,
        providers: [MachineLaunchProviderOption],
        defaultProvider: String?,
        unavailableProviders: [MachineLaunchUnavailableProvider] = []
    ) {
        self.blockedBy = blockedBy
        self.providers = providers
        self.defaultProvider = defaultProvider
        self.unavailableProviders = unavailableProviders
    }

    private enum CodingKeys: String, CodingKey {
        case blockedBy, providers, defaultProvider, unavailableProviders
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        blockedBy = try c.decodeIfPresent(String.self, forKey: .blockedBy)
        providers = try c.decode([MachineLaunchProviderOption].self, forKey: .providers)
        defaultProvider = try c.decodeIfPresent(String.self, forKey: .defaultProvider)
        // Absent on Runtime Hosts that predate provider readiness gating.
        unavailableProviders = try c.decodeIfPresent([MachineLaunchUnavailableProvider].self, forKey: .unavailableProviders) ?? []
    }
}

public struct MachineDirectoryEntry: Decodable, Sendable, Hashable {
    public let deviceId: String
    public let machineName: String
    public let online: Bool
    public let controlChannelStatus: String?
    public let supports: [String]
    public let controlOperationsByProvider: [String: [String]]
    public let lastSeenAt: String?
    public let connectedSince: String?
    public let engineBuild: String?
    public let launch: MachineLaunchProjection
    /// The directory's own served status (no activity or sync); nil only from
    /// a host that predates served machine status.
    public let status: MachineServedStatus?

    public init(
        deviceId: String,
        machineName: String,
        online: Bool,
        controlChannelStatus: String?,
        supports: [String],
        controlOperationsByProvider: [String: [String]] = [:],
        lastSeenAt: String?,
        connectedSince: String? = nil,
        engineBuild: String?,
        launch: MachineLaunchProjection,
        status: MachineServedStatus? = nil
    ) {
        self.deviceId = deviceId
        self.machineName = machineName
        self.online = online
        self.controlChannelStatus = controlChannelStatus
        self.supports = supports
        self.controlOperationsByProvider = controlOperationsByProvider
        self.lastSeenAt = lastSeenAt
        self.connectedSince = connectedSince
        self.engineBuild = engineBuild
        self.launch = launch
        self.status = status
    }

    private enum CodingKeys: String, CodingKey {
        case deviceId, machineName, online, controlChannelStatus, supports
        case controlOperationsByProvider, lastSeenAt, connectedSince, engineBuild, launch, status
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        deviceId = try c.decode(String.self, forKey: .deviceId)
        machineName = try c.decode(String.self, forKey: .machineName)
        online = try c.decode(Bool.self, forKey: .online)
        controlChannelStatus = try c.decodeIfPresent(String.self, forKey: .controlChannelStatus)
        supports = try c.decodeIfPresent([String].self, forKey: .supports) ?? []
        controlOperationsByProvider = try c.decodeIfPresent([String: [String]].self, forKey: .controlOperationsByProvider) ?? [:]
        lastSeenAt = try c.decodeIfPresent(String.self, forKey: .lastSeenAt)
        connectedSince = try c.decodeIfPresent(String.self, forKey: .connectedSince)
        engineBuild = try c.decodeIfPresent(String.self, forKey: .engineBuild)
        launch = try c.decode(MachineLaunchProjection.self, forKey: .launch)
        status = try c.decodeIfPresent(MachineServedStatus.self, forKey: .status)
    }

    public var consoleLaunchProviders: [String] {
        launch.providers.map(\.provider)
    }

    public var isLaunchable: Bool {
        !launch.providers.isEmpty
    }

    /// Provider to default to (codex for continuity, else the first advertised).
    public var defaultProvider: String? {
        launch.defaultProvider
    }

}

public struct MachineDirectoryResponse: Decodable, Sendable {
    public let machines: [MachineDirectoryEntry]
}

public struct WorkspaceSuggestion: Codable, Sendable, Hashable, Identifiable {
    public let path: String
    public let label: String
    public let gitRepo: String?
    public let gitBranch: String?
    public let score: Double
    public let lastUsedAt: String?
    public let sessionCount: Int

    public var id: String { path }

    /// "g55 · main" from the most recent session's git facts, or nil outside git.
    public var gitLabel: String? {
        var url = (gitRepo ?? "").trimmingCharacters(in: .whitespaces)
        while url.hasSuffix("/") { url.removeLast() }
        if url.hasSuffix(".git") { url.removeLast(4) }
        guard let repo = url.split(whereSeparator: { $0 == "/" || $0 == ":" }).last.map(String.init),
              !repo.isEmpty
        else { return nil }
        guard let gitBranch, !gitBranch.isEmpty else { return repo }
        return "\(repo) · \(gitBranch)"
    }

    public init(
        path: String,
        label: String,
        gitRepo: String? = nil,
        gitBranch: String? = nil,
        score: Double = 0,
        lastUsedAt: String? = nil,
        sessionCount: Int = 0
    ) {
        self.path = path
        self.label = label
        self.gitRepo = gitRepo
        self.gitBranch = gitBranch
        self.score = score
        self.lastUsedAt = lastUsedAt
        self.sessionCount = sessionCount
    }
}

public struct WorkspaceSuggestionsResponse: Decodable, Sendable {
    public let deviceId: String
    public let workspaces: [WorkspaceSuggestion]
}
/// One pickable model. `machine` rows are what the provider CLI on that
/// machine lists from its own files; `history` rows are models Longhouse saw run.
public struct MachineModel: Codable, Sendable, Hashable, Identifiable {
    public enum Source: String, Codable, Sendable {
        case machine
        case history
    }

    public let model: String
    public let label: String
    public let source: Source
    /// Machine that listed or last ran it; differs from the requested machine when borrowed.
    public let deviceId: String
    public let lastUsedAt: String?

    public var id: String { model }

    public init(model: String, label: String? = nil, source: Source, deviceId: String, lastUsedAt: String? = nil) {
        self.model = model
        self.label = label ?? model
        self.source = source
        self.deviceId = deviceId
        self.lastUsedAt = lastUsedAt
    }
}

/// What the CLI runs when Longhouse sends no model. `model` is nil when the
/// CLI names it in a form it does not take back as an id.
public struct MachineModelDefault: Codable, Sendable, Hashable {
    public let model: String?
    public let label: String

    public init(model: String?, label: String) {
        self.model = model
        self.label = label
    }
}

/// One provider's picker rows inside a machine's model catalog.
public struct MachineProviderModels: Codable, Sendable, Hashable {
    public let provider: String
    public let configuredDefault: MachineModelDefault?
    public let models: [MachineModel]

    enum CodingKeys: String, CodingKey {
        case provider
        case configuredDefault = "default"
        case models
    }

    public init(provider: String, configuredDefault: MachineModelDefault?, models: [MachineModel]) {
        self.provider = provider
        self.configuredDefault = configuredDefault
        self.models = models
    }
}

/// Every provider's models for one machine, from one request
/// (`GET /api/timeline/machines/{device_id}/models`). The app keeps it per
/// machine and switches agents without asking the server again.
public struct MachineModelCatalog: Codable, Sendable, Hashable {
    public let deviceId: String
    public let providers: [MachineProviderModels]

    public init(deviceId: String, providers: [MachineProviderModels]) {
        self.deviceId = deviceId
        self.providers = providers
    }

    public func choices(for provider: String) -> MachineModelsResponse {
        guard let entry = providers.first(where: { $0.provider == provider }) else { return .empty }
        return MachineModelsResponse(configuredDefault: entry.configuredDefault, models: entry.models)
    }
}

/// The server's merged model list for one machine and provider, rendered in order.
public struct MachineModelsResponse: Codable, Sendable, Hashable {
    public var configuredDefault: MachineModelDefault?
    public var models: [MachineModel]

    enum CodingKeys: String, CodingKey {
        case configuredDefault = "default"
        case models
    }

    public static let empty = MachineModelsResponse(configuredDefault: nil, models: [])

    public init(configuredDefault: MachineModelDefault?, models: [MachineModel]) {
        self.configuredDefault = configuredDefault
        self.models = models
    }

    public var listed: [MachineModel] { models.filter { $0.source == .machine } }
    public var history: [MachineModel] { models.filter { $0.source == .history } }

    /// The model a new session starts on: none when the machine named its
    /// CLI's default (the CLI decides, and the picker says which), else the
    /// model last run, else the first one the machine lists.
    public var launchStartModel: String? {
        guard configuredDefault == nil else { return nil }
        return (history.first ?? models.first)?.model
    }
}


public struct SessionBranch: Decodable, Sendable {
    public let sessionId: String
    public let threadId: String
    public let turnId: String
    public let runId: String?
    public let state: String
    public let created: Bool
}

public struct ConsoleSessionCreateResponse: Decodable, Sendable {
    public let sessionId: String
    public let threadId: String
    public let created: Bool
}

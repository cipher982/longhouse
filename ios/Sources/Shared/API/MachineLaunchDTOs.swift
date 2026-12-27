import Foundation
import OSLog

// MARK: - Console session launch

public struct MachineLaunchProviderOption: Decodable, Sendable, Hashable {
    public let provider: String
}

/// What an agent needs from the user first: a sign-in, an install, or a new
/// sign-in after its last session was refused (that one can start all the same).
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
    /// The agent a new session on this machine starts on.
    public let defaultProvider: String?
    /// True on the one machine a new session starts on.
    public let isDefault: Bool
    /// On that machine only: the one used more, when it cannot start a session now.
    public let insteadOf: String?
    public let unavailableProviders: [MachineLaunchUnavailableProvider]

    public init(
        blockedBy: String?,
        providers: [MachineLaunchProviderOption],
        defaultProvider: String?,
        isDefault: Bool = false,
        insteadOf: String? = nil,
        unavailableProviders: [MachineLaunchUnavailableProvider] = []
    ) {
        self.blockedBy = blockedBy
        self.providers = providers
        self.defaultProvider = defaultProvider
        self.isDefault = isDefault
        self.insteadOf = insteadOf
        self.unavailableProviders = unavailableProviders
    }

    private enum CodingKeys: String, CodingKey {
        case blockedBy, providers, defaultProvider, isDefault, insteadOf, unavailableProviders
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        blockedBy = try c.decodeIfPresent(String.self, forKey: .blockedBy)
        providers = try c.decode([MachineLaunchProviderOption].self, forKey: .providers)
        defaultProvider = try c.decodeIfPresent(String.self, forKey: .defaultProvider)
        isDefault = try c.decodeIfPresent(Bool.self, forKey: .isDefault) ?? false
        insteadOf = try c.decodeIfPresent(String.self, forKey: .insteadOf)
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

    /// Every agent to offer: the ones that start now, then the ones to fix first.
    public var agents: [String] {
        consoleLaunchProviders + launch.unavailableProviders.map(\.provider).filter { !consoleLaunchProviders.contains($0) }
    }

    public func fix(for agent: String) -> MachineLaunchUnavailableProvider? {
        launch.unavailableProviders.first { $0.provider == agent }
    }

    public func canSignIn(_ agent: String) -> Bool {
        supports.contains("\(agent).sign_in")
    }

    /// The agent a new session here starts on.
    public var defaultProvider: String? {
        launch.defaultProvider ?? agents.first
    }
}

public extension [MachineDirectoryEntry] {
    /// The machine a new session starts on: the server's choice, which it
    /// makes from the sessions started on any client. With nothing launchable,
    /// one that only needs a sign-in, else whatever is listed first.
    var launchDefault: MachineDirectoryEntry? {
        first { $0.launch.isDefault }
            ?? first(where: \.isLaunchable)
            ?? first { !$0.agents.isEmpty }
            ?? first
    }

    /// Why a new session does not start on the usual machine, while the one
    /// standing in for it is selected.
    func standInNote(for deviceId: String) -> String? {
        guard let machine = first(where: { $0.deviceId == deviceId }),
              let usual = first(where: { $0.deviceId == machine.launch.insteadOf }) else { return nil }
        let reason = usual.online ? "can't start sessions right now" : "is offline"
        return "\(usual.machineName) \(reason), using \(machine.machineName)."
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
    /// The machine the folder is on.
    public let deviceId: String?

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
        sessionCount: Int = 0,
        deviceId: String? = nil
    ) {
        self.path = path
        self.label = label
        self.gitRepo = gitRepo
        self.gitBranch = gitBranch
        self.score = score
        self.lastUsedAt = lastUsedAt
        self.sessionCount = sessionCount
        self.deviceId = deviceId
    }
}

public struct WorkspaceSuggestionsResponse: Decodable, Sendable {
    public let deviceId: String
    /// Folders a session can start in on this machine, its home first.
    public let workspaces: [WorkspaceSuggestion]
    /// Folders this machine lacks; each names a connected machine that has it.
    public let elsewhere: [WorkspaceSuggestion]?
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
    /// Machine that listed or last ran it; a `history` row may name another machine.
    public let deviceId: String
    public let lastUsedAt: String?
    /// Upstream LLM/billing route when disambiguating (e.g. "bedrock", "cursor", "openrouter").
    public let upstreamProvider: String?
    /// Ordered reasoning effort levels supported by this model.
    public let efforts: [String]
    /// Default reasoning effort level for this model when known.
    public let defaultEffort: String?
    /// For harnesses with effort baked into model ids (Cursor, Antigravity), maps effort level to wire model id.
    public let effortVariants: [String: String]?
    /// The CLI on this machine is too old to run it.
    public let updateRequired: Bool
    /// Appeared on the machine's list lately and has not been used yet.
    public let isNew: Bool

    public var id: String { model }

    public init(
        model: String,
        label: String? = nil,
        source: Source,
        deviceId: String,
        lastUsedAt: String? = nil,
        upstreamProvider: String? = nil,
        efforts: [String] = [],
        defaultEffort: String? = nil,
        effortVariants: [String: String]? = nil,
        updateRequired: Bool = false,
        isNew: Bool = false
    ) {
        self.model = model
        self.label = label ?? model
        self.source = source
        self.deviceId = deviceId
        self.lastUsedAt = lastUsedAt
        self.upstreamProvider = upstreamProvider
        self.efforts = efforts
        self.defaultEffort = defaultEffort
        self.effortVariants = effortVariants
        self.updateRequired = updateRequired
        self.isNew = isNew
    }

    private enum CodingKeys: String, CodingKey {
        case model, label, source, deviceId, lastUsedAt
        case upstreamProvider, efforts, defaultEffort, effortVariants, updateRequired, isNew
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        model = try c.decode(String.self, forKey: .model)
        label = try c.decodeIfPresent(String.self, forKey: .label) ?? model
        source = try c.decode(Source.self, forKey: .source)
        deviceId = try c.decode(String.self, forKey: .deviceId)
        lastUsedAt = try c.decodeIfPresent(String.self, forKey: .lastUsedAt)
        upstreamProvider = try c.decodeIfPresent(String.self, forKey: .upstreamProvider)
        efforts = try c.decodeIfPresent([String].self, forKey: .efforts) ?? []
        defaultEffort = try c.decodeIfPresent(String.self, forKey: .defaultEffort)
        effortVariants = try c.decodeIfPresent([String: String].self, forKey: .effortVariants)
        updateRequired = try c.decodeIfPresent(Bool.self, forKey: .updateRequired) ?? false
        isNew = try c.decodeIfPresent(Bool.self, forKey: .isNew) ?? false
    }

    /// True when `modelId` equals this row's wire id, any of its `effortVariants`,
    /// or the route-stripped model id of a multi-provider wire id.
    public func matches(modelId: String) -> Bool {
        let trimmed = modelId.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return false }
        if model.caseInsensitiveCompare(trimmed) == .orderedSame { return true }
        if let variants = effortVariants,
           variants.values.contains(where: { $0.caseInsensitiveCompare(trimmed) == .orderedSame }) {
            return true
        }
        if !trimmed.contains("/"), model.lowercased().hasSuffix("/\(trimmed.lowercased())") {
            return true
        }
        return false
    }

    /// Effort tier encoded by `modelId` inside `effortVariants`, when present.
    public func variantEffort(for modelId: String?) -> String? {
        guard let raw = modelId?.trimmingCharacters(in: .whitespacesAndNewlines),
              !raw.isEmpty,
              let variants = effortVariants
        else { return nil }
        for effort in efforts {
            if let wire = variants[effort], wire.caseInsensitiveCompare(raw) == .orderedSame {
                return effort
            }
        }
        for (effort, wire) in variants where wire.caseInsensitiveCompare(raw) == .orderedSame {
            return effort
        }
        return nil
    }
}

/// What the CLI runs when Longhouse sends no model. `model` is nil when the
/// CLI names it in a form it does not take back as an id.
public struct MachineModelDefault: Codable, Sendable, Hashable {
    public let model: String?
    public let label: String
    public let upstreamProvider: String?
    public let effort: String?

    public init(model: String?, label: String, upstreamProvider: String? = nil, effort: String? = nil) {
        self.model = model
        self.label = label
        self.upstreamProvider = upstreamProvider
        self.effort = effort
    }

    private enum CodingKeys: String, CodingKey {
        case model, label, upstreamProvider, effort
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        model = try c.decodeIfPresent(String.self, forKey: .model)
        label = try c.decode(String.self, forKey: .label)
        upstreamProvider = try c.decodeIfPresent(String.self, forKey: .upstreamProvider)
        effort = try c.decodeIfPresent(String.self, forKey: .effort)
    }
}

/// One provider's picker rows inside a machine's model catalog.
public struct MachineProviderModels: Codable, Sendable, Hashable {
    public let provider: String
    public let multiProvider: Bool
    public let configuredDefault: MachineModelDefault?
    public let defaultEfforts: [String]
    public let defaultEffort: String?
    public let recommendedModel: String?
    public let recommendedEffort: String?
    public let models: [MachineModel]

    enum CodingKeys: String, CodingKey {
        case provider
        case multiProvider
        case configuredDefault = "default"
        case defaultEfforts
        case defaultEffort
        case recommendedModel
        case recommendedEffort
        case models
    }

    public init(
        provider: String,
        multiProvider: Bool = false,
        configuredDefault: MachineModelDefault?,
        defaultEfforts: [String] = [],
        defaultEffort: String? = nil,
        recommendedModel: String? = nil,
        recommendedEffort: String? = nil,
        models: [MachineModel]
    ) {
        self.provider = provider
        self.multiProvider = multiProvider
        self.configuredDefault = configuredDefault
        self.defaultEfforts = defaultEfforts
        self.defaultEffort = defaultEffort
        self.recommendedModel = recommendedModel
        self.recommendedEffort = recommendedEffort
        self.models = models
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        provider = try c.decode(String.self, forKey: .provider)
        multiProvider = try c.decodeIfPresent(Bool.self, forKey: .multiProvider) ?? false
        configuredDefault = try c.decodeIfPresent(MachineModelDefault.self, forKey: .configuredDefault)
        defaultEfforts = try c.decodeIfPresent([String].self, forKey: .defaultEfforts) ?? []
        defaultEffort = try c.decodeIfPresent(String.self, forKey: .defaultEffort)
        recommendedModel = try c.decodeIfPresent(String.self, forKey: .recommendedModel)
        recommendedEffort = try c.decodeIfPresent(String.self, forKey: .recommendedEffort)
        models = try c.decodeIfPresent([MachineModel].self, forKey: .models) ?? []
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
        return MachineModelsResponse(
            multiProvider: entry.multiProvider,
            configuredDefault: entry.configuredDefault,
            defaultEfforts: entry.defaultEfforts,
            defaultEffort: entry.defaultEffort,
            recommendedModel: entry.recommendedModel,
            recommendedEffort: entry.recommendedEffort,
            models: entry.models
        )
    }
}

/// The server's merged model list for one machine and provider, rendered in order.
public struct MachineModelsResponse: Codable, Sendable, Hashable {
    public var multiProvider: Bool
    public var configuredDefault: MachineModelDefault?
    public var defaultEfforts: [String]
    public var defaultEffort: String?
    /// The model a new session starts on: the server's choice, from the
    /// sessions started on any client. Nil leaves it to the CLI, whose own
    /// default is `configuredDefault`.
    public var recommendedModel: String?
    public var recommendedEffort: String?
    public var models: [MachineModel]

    enum CodingKeys: String, CodingKey {
        case multiProvider
        case configuredDefault = "default"
        case defaultEfforts
        case defaultEffort
        case recommendedModel
        case recommendedEffort
        case models
    }

    public static let empty = MachineModelsResponse(configuredDefault: nil, models: [])

    public init(
        multiProvider: Bool = false,
        configuredDefault: MachineModelDefault?,
        defaultEfforts: [String] = [],
        defaultEffort: String? = nil,
        recommendedModel: String? = nil,
        recommendedEffort: String? = nil,
        models: [MachineModel]
    ) {
        self.multiProvider = multiProvider
        self.configuredDefault = configuredDefault
        self.defaultEfforts = defaultEfforts
        self.defaultEffort = defaultEffort
        self.recommendedModel = recommendedModel
        self.recommendedEffort = recommendedEffort
        self.models = models
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        multiProvider = try c.decodeIfPresent(Bool.self, forKey: .multiProvider) ?? false
        configuredDefault = try c.decodeIfPresent(MachineModelDefault.self, forKey: .configuredDefault)
        defaultEfforts = try c.decodeIfPresent([String].self, forKey: .defaultEfforts) ?? []
        defaultEffort = try c.decodeIfPresent(String.self, forKey: .defaultEffort)
        recommendedModel = try c.decodeIfPresent(String.self, forKey: .recommendedModel)
        recommendedEffort = try c.decodeIfPresent(String.self, forKey: .recommendedEffort)
        models = try c.decodeIfPresent([MachineModel].self, forKey: .models) ?? []
    }

    public var listed: [MachineModel] { models.filter { $0.source == .machine } }
    public var history: [MachineModel] { models.filter { $0.source == .history } }

    /// Distinct non-empty upstream routes across the provider's models, in server order.
    public var distinctRoutes: [String] {
        var routes: [String] = []
        var seen = Set<String>()
        for row in models {
            let route = row.upstreamProvider?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() ?? ""
            if !route.isEmpty, seen.insert(route).inserted {
                routes.append(route)
            }
        }
        return routes
    }

    /// Find the catalog row matching `modelId`, including grouped `effortVariants`.
    public func matchingRow(for modelId: String?) -> MachineModel? {
        guard let raw = modelId?.trimmingCharacters(in: .whitespacesAndNewlines), !raw.isEmpty else {
            return nil
        }
        return models.first { $0.matches(modelId: raw) }
    }

    /// Effort levels available for the selected model (or configured default when nil).
    public func availableEfforts(for selectedModel: String?) -> [String] {
        if let row = matchingRow(for: selectedModel) {
            return row.efforts
        }
        let trimmed = selectedModel?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        if trimmed.isEmpty, let defaultModel = configuredDefault?.model, let defaultRow = matchingRow(for: defaultModel) {
            return defaultRow.efforts.isEmpty ? defaultEfforts : defaultRow.efforts
        }
        return defaultEfforts
    }

    /// The effective reasoning effort to display for `selectedModel` + `explicitEffort`.
    public func resolvedEffort(for selectedModel: String?, explicitEffort: String?) -> String? {
        if let row = matchingRow(for: selectedModel) {
            if let variants = row.effortVariants, !variants.isEmpty {
                return row.variantEffort(for: selectedModel) ?? row.defaultEffort ?? row.efforts.first
            }
            let normalized = explicitEffort?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
            if let normalized, !normalized.isEmpty, row.efforts.isEmpty || row.efforts.contains(normalized) {
                return normalized
            }
            if let rowDefault = row.defaultEffort, row.efforts.isEmpty || row.efforts.contains(rowDefault) {
                return rowDefault
            }
            if let harnessDefault = defaultEffort, row.efforts.isEmpty || row.efforts.contains(harnessDefault) {
                return harnessDefault
            }
            return nil
        }
        let trimmed = selectedModel?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        let normalized = explicitEffort?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        if let normalized, !normalized.isEmpty {
            return normalized
        }
        if trimmed.isEmpty {
            if let cfgEffort = configuredDefault?.effort?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased(),
               !cfgEffort.isEmpty {
                return cfgEffort
            }
            if let defaultModel = configuredDefault?.model, let defaultRow = matchingRow(for: defaultModel) {
                return defaultRow.defaultEffort ?? defaultEffort
            }
        }
        return defaultEffort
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

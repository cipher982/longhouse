import Foundation

/// One project on this Mac, as `longhouse-engine device projects` lists it.
struct LocalProject: Decodable, Identifiable, Equatable, Sendable {
    let path: String
    let agents: [String: Int]
    let sessions: Int
    let bytes: Int64
    let lastUsedMs: Int64
    let exists: Bool
    let selected: Bool
    let past: Bool

    var id: String { path }
    var lastUsed: Date { Date(timeIntervalSince1970: Double(lastUsedMs) / 1000) }

    func name(home: String) -> String {
        path == home ? "Home folder" : (path as NSString).lastPathComponent
    }

    /// The folder it is in, shortened: two projects can share a name.
    func place(home: String) -> String {
        if path == home { return "only sessions run in ~ itself" }
        let parent = (path as NSString).deletingLastPathComponent
        if parent == home { return "~" }
        return parent.hasPrefix(home + "/") ? "~" + parent.dropFirst(home.count) : parent
    }
}

struct LocalProjects: Decodable, Equatable, Sendable {
    var projects: [LocalProject]
    /// Sessions with no recorded folder. They cannot be chosen, so never sync.
    var unplaced: Int
    var errors: Int
    /// This Mac already syncs chosen projects.
    var chosen: Bool

    static func decode(_ data: Data) throws -> LocalProjects {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try decoder.decode(LocalProjects.self, from: data)
    }

    /// Agent work in projects nobody has been asked about since setup.
    func unseen(reviewed: Set<String>) -> [LocalProject] {
        guard chosen else { return [] }
        return projects.filter { $0.exists && !$0.selected && !reviewed.contains($0.path) }
    }
}

/// A Longhouse server address, as typed or carried by a link.
struct ServerAddress: Equatable, Sendable {
    let url: String
    let host: String

    var isEncrypted: Bool { url.hasPrefix("https://") }

    /// Only the origin is kept: a path or a name in front of an `@` could make
    /// one server read as another.
    init?(_ typed: String) {
        var text = typed.trimmingCharacters(in: .whitespacesAndNewlines)
        if !text.contains("://") { text = "https://" + text }
        guard let parts = URLComponents(string: text), let scheme = parts.scheme?.lowercased(),
              ["https", "http"].contains(scheme), parts.user == nil, parts.password == nil,
              let host = parts.host?.lowercased(), !host.isEmpty,
              host == "localhost" || host.contains(".") || host.contains(":")
        else { return nil }
        self.host = parts.port.map { "\(host):\($0)" } ?? host
        url = "\(scheme)://\(self.host)"
    }

    /// `longhouse://connect?url=https://you.longhouse.ai`. It only fills in the
    /// address; any web page can open one, so nothing connects from it.
    init?(link: URL) {
        guard link.scheme?.lowercased() == "longhouse", link.host?.lowercased() == "connect",
              let value = URLComponents(url: link, resolvingAgainstBaseURL: false)?
              .queryItems?.first(where: { $0.name == "url" })?.value
        else { return nil }
        self.init(value)
    }
}

/// What went wrong, in words, with the command's own output for Details.
struct SetupFailure: Error, Equatable, Sendable {
    enum Retry: Equatable, Sendable { case connect, connectUnencrypted, loadProjects, save }

    let title: String
    let message: String
    let details: String
    let retry: Retry
}

/// Everything setup does to this Mac. The app uses `LiveSetup`; tests and
/// renders use a scripted one.
protocol SetupBackend: Sendable {
    /// Install the background service's files if this Mac has none.
    func install() async throws
    /// Check the address, then have the browser approve this Mac.
    func connect(to address: ServerAddress, allowUnencrypted: Bool, approving: @escaping @Sendable () async -> Void) async throws
    func projects() async throws -> LocalProjects
    func save(_ projects: [(path: String, past: Bool)]) async throws
    func startSyncing() async throws
    /// Whether this Mac already uploaded history under an earlier choice.
    var hasSyncedBefore: Bool { get }
}

/// The path from "found my conversations" to "they are syncing".
///
/// Nothing uploads until `sync()`. `connect()` first records an empty choice, so
/// a Mac whose owner closes the window halfway is connected and syncs nothing.
@MainActor
final class SetupModel: ObservableObject {
    enum Phase: Equatable {
        case address
        case installing, checking, approving
        case loadingProjects, choosing
        case saving, syncing
        case failed(SetupFailure)
    }

    @Published var phase = Phase.address {
        didSet {
            // Approval happens in a browser that now covers this window.
            if oldValue == .approving, phase != .approving, phase != .address { browserFinished?() }
        }
    }
    var browserFinished: (() -> Void)?
    @Published var typedAddress = ""
    @Published private(set) var list = LocalProjects(projects: [], unplaced: 0, errors: 0, chosen: false)
    @Published var ticked: Set<String> = []
    @Published var includePast = true
    @Published var showsGone = false
    /// How many projects the last save chose.
    @Published private(set) var syncedCount = 0
    /// The server this Mac is connected to, or is connecting to.
    @Published private(set) var server: ServerAddress?

    let machineName: String
    let home: String
    private let backend: any SetupBackend
    private var task: Task<Void, Never>?
    private var suggested: String?
    private let defaults: UserDefaults

    static let reviewedKey = "reviewedProjects"

    init(
        backend: any SetupBackend = LiveSetup(),
        machineName: String = LiveSetup.machineName(),
        home: String = FileManager.default.homeDirectoryForCurrentUser.path,
        defaults: UserDefaults = .standard
    ) {
        self.backend = backend
        self.machineName = machineName
        self.home = home
        self.defaults = defaults
    }

    var address: ServerAddress? { ServerAddress(typedAddress) }

    /// Projects whose folder is still here; deleted worktrees and test runs are
    /// listed only on request.
    var shown: [LocalProject] { list.projects.filter { $0.exists || showsGone || ticked.contains($0.path) } }
    var goneCount: Int { list.projects.count { !$0.exists } }
    var tickedProjects: [LocalProject] { list.projects.filter { ticked.contains($0.path) } }

    func fill(_ address: ServerAddress) {
        guard canEditAddress else { return }
        typedAddress = address.url
        phase = .address
    }

    /// Tick the project of a conversation the owner just read, once listed.
    func suggest(_ path: String?) { suggested = path }

    private var canEditAddress: Bool {
        switch phase {
        case .address, .failed: true
        default: false
        }
    }

    func connect(allowUnencrypted: Bool = false) {
        guard let address else { return }
        server = address
        run { [self] in
            phase = .installing
            try await backend.install()
            if !backend.hasSyncedBefore { try await backend.save([]) }
            phase = .checking
            try await backend.connect(to: address, allowUnencrypted: allowUnencrypted) { [weak self] in
                await self?.show(.approving)
            }
            if backend.hasSyncedBefore {
                // Reconnecting keeps the choice this Mac already made.
                phase = .saving
                try await backend.startSyncing()
                phase = .syncing
            } else {
                try await load()
            }
        }
    }

    /// Open on the project list: first choice, or a change to it.
    func choose(server: ServerAddress?) {
        if let server { self.server = server }
        guard task == nil else { return }
        run { [self] in try await load() }
    }

    func tickRecent(now: Date = Date()) {
        let cutoff = now.addingTimeInterval(-30 * 86_400)
        ticked.formUnion(list.projects.filter { $0.exists && $0.lastUsed >= cutoff }.map(\.path))
    }

    func sync() {
        let chosen = tickedProjects
        guard !chosen.isEmpty else { return }
        let past = includePast
        run { [self] in
            phase = .saving
            // A project already syncing its past keeps doing so.
            try await backend.save(chosen.map { ($0.path, past || ($0.selected && $0.past)) })
            markReviewed()
            try await backend.startSyncing()
            syncedCount = chosen.count
            phase = .syncing
        }
    }

    func retry(_ retry: SetupFailure.Retry) {
        switch retry {
        case .connect: connect()
        case .connectUnencrypted: connect(allowUnencrypted: true)
        case .loadProjects: choose(server: nil)
        // A reconnect saves no new choice; it only starts the service.
        case .save: tickedProjects.isEmpty ? connect() : sync()
        }
    }

    func cancel() {
        task?.cancel()
        task = nil
        phase = .address
    }

    /// Everything on the list has now been put in front of the owner.
    func markReviewed() {
        let known = Set(defaults.stringArray(forKey: Self.reviewedKey) ?? [])
        defaults.set(known.union(list.projects.map(\.path)).sorted(), forKey: Self.reviewedKey)
    }

    func adopt(_ list: LocalProjects, server: ServerAddress?, synced: Int) {
        self.list = list
        self.server = server
        syncedCount = synced
    }

    private func show(_ phase: Phase) {
        guard task?.isCancelled == false else { return }
        self.phase = phase
    }

    private func load() async throws {
        phase = .loadingProjects
        list = try await backend.projects()
        ticked = Set(list.projects.filter(\.selected).map(\.path))
        if let suggested, list.projects.contains(where: { $0.path == suggested }) {
            ticked.insert(suggested)
        }
        phase = .choosing
    }

    private func run(_ work: @escaping @MainActor () async throws -> Void) {
        task?.cancel()
        task = Task { [weak self] in
            do {
                try await work()
            } catch {
                guard !Task.isCancelled else { return }
                self?.phase = .failed(error as? SetupFailure ?? SetupFailure(
                    title: "Setup stopped", message: "Nothing was uploaded. Try again.",
                    details: error.localizedDescription, retry: .connect
                ))
            }
            guard !Task.isCancelled else { return }
            self?.task = nil
        }
    }
}

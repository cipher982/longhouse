import Foundation
import OSLog

/// Every provider's models for each machine, read once and kept.
///
/// The server answers one request per machine with every provider's rows
/// (`GET /api/timeline/machines/{device_id}/models`). This store renders the
/// last answer at once (memory, then disk) and asks again only when that
/// answer is older than `freshFor` or was never fetched in this app run, so
/// opening the picker or switching agents never waits on the network.
@MainActor
final class MachineModelCatalogStore: ObservableObject {
    static let shared = MachineModelCatalogStore()

    /// How long a fetched catalog counts as current.
    static let freshFor: TimeInterval = 60
    /// How long a disk copy is still worth showing while revalidating.
    static let diskMaxAge: TimeInterval = 7 * 24 * 60 * 60

    struct Entry: Equatable {
        var catalog: MachineModelCatalog?
        /// Set only by a network fetch in this app run; a disk copy has none.
        var fetchedAt: Date?
        var loading = false
        var failed = false

        /// The server has answered in this app run, or cannot. Until then the
        /// recommendation may be a disk copy naming yesterday's model.
        var settled: Bool { failed || (fetchedAt != nil && !loading) }
    }

    @Published private(set) var entries: [String: Entry] = [:]

    private let defaults: UserDefaults
    private var inFlight: [String: Task<Void, Never>] = [:]
    /// Disk reads, once per machine. Not published: views read it while
    /// rendering, and a published write there would loop.
    private var diskMemo: [String: MachineModelCatalog?] = [:]
    private let logger = Logger(subsystem: "ai.longhouse.ios", category: "ModelCatalog")

    init(defaults: UserDefaults = .standard) {
        self.defaults = defaults
    }

    func entry(serverURL: String, deviceId: String) -> Entry {
        let key = Self.key(serverURL: serverURL, deviceId: deviceId)
        if let entry = entries[key] { return entry }
        if let memo = diskMemo[key] { return Entry(catalog: memo) }
        let disk = loadFromDisk(key: key)
        diskMemo[key] = .some(disk)
        return Entry(catalog: disk)
    }

    func choices(serverURL: String, deviceId: String, provider: String) -> MachineModelsResponse {
        entry(serverURL: serverURL, deviceId: deviceId).catalog?.choices(for: provider) ?? .empty
    }

    /// Fetch unless a catalog fetched in this run is still fresh. Concurrent
    /// callers for one machine share one request.
    func refresh(serverURL: String, deviceId: String, force: Bool = false, now: Date = Date()) async {
        guard !deviceId.isEmpty, let api = LonghouseAPI(host: serverURL) else { return }
        let key = Self.key(serverURL: serverURL, deviceId: deviceId)
        var current = entry(serverURL: serverURL, deviceId: deviceId)
        if !force, let fetchedAt = current.fetchedAt, now.timeIntervalSince(fetchedAt) < Self.freshFor {
            return
        }
        if let running = inFlight[key] {
            await running.value
            return
        }
        current.loading = true
        current.failed = false
        entries[key] = current
        let task = Task { @MainActor [weak self] in
            guard let self else { return }
            let startedAt = Date()
            do {
                let catalog = try await api.machineModels(deviceId: deviceId)
                self.entries[key] = Entry(catalog: catalog, fetchedAt: Date())
                self.saveToDisk(catalog, key: key)
                self.logger.info("model catalog fetched device=\(deviceId, privacy: .public) providers=\(catalog.providers.count, privacy: .public) elapsed_ms=\(Int(Date().timeIntervalSince(startedAt) * 1000), privacy: .public)")
            } catch {
                var failed = self.entries[key] ?? Entry()
                failed.loading = false
                failed.failed = true
                self.entries[key] = failed
                self.logger.error("model catalog fetch failed device=\(deviceId, privacy: .public) error=\(error.localizedDescription, privacy: .public)")
            }
        }
        inFlight[key] = task
        await task.value
        inFlight[key] = nil
    }

    #if DEBUG
    /// A fixture's catalog, fresh so that nothing asks the network for it.
    func seed(_ catalog: MachineModelCatalog, serverURL: String) {
        entries[Self.key(serverURL: serverURL, deviceId: catalog.deviceId)] = Entry(catalog: catalog, fetchedAt: .distantFuture)
    }
    #endif

    // MARK: Disk

    private struct Payload: Codable {
        let savedAt: Date
        let catalog: MachineModelCatalog
    }

    private func loadFromDisk(key: String, now: Date = Date()) -> MachineModelCatalog? {
        guard let data = defaults.data(forKey: Self.defaultsKey(key)),
              let payload = try? JSONDecoder().decode(Payload.self, from: data),
              now.timeIntervalSince(payload.savedAt) <= Self.diskMaxAge
        else { return nil }
        return payload.catalog
    }

    private func saveToDisk(_ catalog: MachineModelCatalog, key: String) {
        guard let data = try? JSONEncoder().encode(Payload(savedAt: Date(), catalog: catalog)) else { return }
        defaults.set(data, forKey: Self.defaultsKey(key))
    }

    private static func defaultsKey(_ key: String) -> String { "longhouse.models.catalog.v2.\(key)" }

    static func key(serverURL: String, deviceId: String) -> String {
        var server = serverURL.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        while server.hasSuffix("/") { server.removeLast() }
        return "\(server)|\(deviceId)"
    }
}

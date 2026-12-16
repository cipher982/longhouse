import Foundation

/// Separate from the tenant transport so expired credentials and broken responses are observable.
@MainActor
final class ClientJourney {
    enum Action: String { case timeline, read, launch, send }
    enum Outcome: String { case start, ok, cancel, auth, decode, server, network, timeout, failed }

    private static var active: [UUID: ClientJourney] = [:]
    private static let transport: URLSession = {
        let config = URLSessionConfiguration.ephemeral
        config.httpShouldSetCookies = false
        config.urlCredentialStorage = nil
        config.timeoutIntervalForResource = 5
        return URLSession(configuration: config)
    }()
    private let id = UUID()
    private let action: Action
    private var timer: Task<Void, Never>?

    init?(_ action: Action, host: String) {
        guard let url = URL(string: host), url.scheme == "https",
              url.host?.lowercased().hasSuffix(".longhouse.ai") == true,
              ProcessInfo.processInfo.environment["XCTestConfigurationFilePath"] == nil
        else { return nil }
        self.action = action
        Self.active[id] = self
        report(.start)
        timer = Task { [weak self] in
            do { try await Task.sleep(for: .seconds(15)) } catch { return }
            guard let self else { return }
            self.report(.timeout)
            Self.active[self.id] = nil
        }
    }

    static func background() {
        for attempt in Array(active.values) { attempt.finish(.cancel) }
    }

    func fail(_ error: Error) {
        switch error {
        case is CancellationError, URLError.cancelled: finish(.cancel)
        case is DecodingError: finish(.decode)
        case LonghouseAPIError.notAuthenticated: finish(.auth)
        case LonghouseAPIError.upstreamFailed, LonghouseAPIError.serviceUnavailable: finish(.server)
        case URLError.timedOut: finish(.timeout)
        case is URLError: finish(.network)
        default: finish(.failed)
        }
    }

    func finish(_ outcome: Outcome) {
        guard let timer else { return }
        timer.cancel()
        self.timer = nil
        Self.active[id] = nil
        report(outcome)
    }

    private func report(_ outcome: Outcome) {
        let query = "surface=ios&op=\(action.rawValue)&attempt=\(id.uuidString)&outcome=\(outcome.rawValue)"
        guard let url = URL(string: LonghouseAuthConfig.hostedControlPlaneURL + "/api/journeys?" + query) else { return }
        var request = URLRequest(url: url)
        request.httpMethod = "POST"
        Self.transport.dataTask(with: request).resume()
    }
}

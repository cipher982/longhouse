import Foundation
import OSLog

/// Deliver whole network buffers. Awaiting each byte of a full timeline
/// snapshot is expensive even when all the bytes are already on the device.
private final class TimelineTransport: NSObject, URLSessionDataDelegate {
    let chunks = AsyncThrowingStream.makeStream(of: Data.self)

    func urlSession(_ session: URLSession, dataTask: URLSessionDataTask,
                    didReceive response: URLResponse) async -> URLSession.ResponseDisposition {
        let status = (response as? HTTPURLResponse)?.statusCode
        guard status == 200 else {
            if status == 401 {
                chunks.continuation.finish(throwing: LonghouseAPIError.notAuthenticated)
            } else {
                chunks.continuation.finish(throwing: URLError(.badServerResponse))
            }
            return .cancel
        }
        return .allow
    }

    func urlSession(_ session: URLSession, dataTask: URLSessionDataTask, didReceive data: Data) {
        chunks.continuation.yield(data)
    }

    func urlSession(_ session: URLSession, task: URLSessionTask, didCompleteWithError error: Error?) {
        chunks.continuation.finish(throwing: error)
    }
}

/// Realtime push for the timeline list. Mirrors web's
/// `useTimelineSessionStream` and the backend
/// `/api/timeline/sessions/stream` contract.
///
/// Differences from `SessionWorkspaceStream`:
/// - Each connection begins with a complete snapshot, including empty lists.
///   A failed decode must reconnect because later deltas cannot repair a missed row.
/// - 401 is terminal: the actor stops reconnecting and emits
///   `disconnected(.notAuthenticated)` once. Caller should surface a
///   re-auth UI rather than silently looping.
/// - A stale-stream watchdog forces reconnect if no event of any kind
///   (heartbeat or otherwise) arrives within `staleTimeoutSeconds`.
///   Server heartbeats every 30s, so 45s is a safe floor.
actor TimelineSessionsStream {
    enum Event: Sendable {
        case snapshot([SessionSummary])
        case connected
        case admissionSnapshot(runtimeEpoch: String?, admission: HostAdmission?)
        case hostLifecycle(HostLifecycle)
        case upsert(card: TimelineCard, total: Int?, hasRealSessions: Bool?)
        case remove(threadId: String, total: Int?, hasRealSessions: Bool?)
        case heartbeat
        case disconnected(Error?)
    }

    struct Connected: Decodable, Sendable {
        let runtimeEpoch: String?
        let admission: HostAdmission?
    }

    struct UpsertPayload: Decodable, Sendable {
        let session: TimelineCard
        let total: Int?
        let hasRealSessions: Bool?
    }

    struct RemovePayload: Decodable, Sendable {
        let threadId: String
        let total: Int?
        let hasRealSessions: Bool?
    }

    private let baseURL: URL
    private let daysBack: Int?
    private let limit: Int
    private let deviceId: String?
    private var receivedSnapshot = false
    private let staleTimeoutSeconds: TimeInterval
    private var task: Task<Void, Never>?
    private var continuation: AsyncStream<Event>.Continuation?
    private var lastEventAt: Date = Date()
    private let logger = Logger(subsystem: "ai.longhouse.ios", category: "TimelineStream")

    init(
        baseURL: URL,
        daysBack: Int? = nil,
        limit: Int = 40,
        staleTimeoutSeconds: TimeInterval = 45,
        deviceId: String? = nil
    ) {
        self.baseURL = baseURL
        self.daysBack = daysBack
        self.limit = limit
        self.staleTimeoutSeconds = staleTimeoutSeconds
        self.deviceId = deviceId
    }

    static func streamURL(
        baseURL: URL,
        daysBack: Int?,
        limit: Int,
        deviceId: String? = nil
    ) -> URL {
        var components = URLComponents(
            url: baseURL.appendingPathComponent("/api/timeline/sessions/stream"),
            resolvingAgainstBaseURL: false
        )!
        // nil: the server's default window, as the snapshot request uses.
        var queryItems = [
            URLQueryItem(name: "limit", value: String(limit)),
            URLQueryItem(name: "snapshot", value: "true"),
        ]
        if let daysBack {
            queryItems.insert(URLQueryItem(name: "days_back", value: String(daysBack)), at: 0)
        }
        if let deviceId, !deviceId.isEmpty {
            queryItems.append(URLQueryItem(name: "device_id", value: deviceId))
        }
        components.queryItems = queryItems
        return components.url!
    }

    func start() -> AsyncStream<Event> {
        if task != nil {
            return AsyncStream { $0.finish() }
        }
        return AsyncStream { continuation in
            self.continuation = continuation
            self.task = Task { [weak self] in
                guard let self else { return }
                var backoffMs: UInt64 = 500
                while !Task.isCancelled {
                    do {
                        try await self.openAndDrain()
                        backoffMs = 500
                    } catch is CancellationError {
                        break
                    } catch LonghouseAPIError.notAuthenticated {
                        await self.emit(.disconnected(LonghouseAPIError.notAuthenticated))
                        break
                    } catch {
                        await self.emit(.disconnected(error))
                    }
                    try? await Task.sleep(nanoseconds: backoffMs * 1_000_000)
                    backoffMs = min(backoffMs * 2, 15_000)
                }
                await self.finishContinuation()
            }
        }
    }

    func stop() {
        task?.cancel()
        task = nil
        continuation?.finish()
        continuation = nil
    }

    private func emit(_ event: Event) {
        lastEventAt = Date()
        continuation?.yield(event)
    }

    private func finishContinuation() {
        continuation?.finish()
        continuation = nil
    }

    private func openAndDrain() async throws {
        let started = Date()
        let url = Self.streamURL(
            baseURL: baseURL,
            daysBack: daysBack,
            limit: limit,
            deviceId: deviceId
        )
        var req = URLRequest(url: url)
        req.addValue("text/event-stream", forHTTPHeaderField: "Accept")
        req.addValue("no-cache", forHTTPHeaderField: "Cache-Control")
        if let authorizationHeader = SharedAuthStore.authorizationHeader(for: baseURL.absoluteString) {
            req.setValue(authorizationHeader, forHTTPHeaderField: "Authorization")
        } else if let cookieHeader = SharedAuthStore.cookieHeader(for: baseURL.absoluteString) {
            req.setValue(cookieHeader, forHTTPHeaderField: "Cookie")
        }
        let config = URLSessionConfiguration.default
        config.waitsForConnectivity = true
        config.timeoutIntervalForRequest = 600
        config.timeoutIntervalForResource = 3600
        let transport = TimelineTransport()
        let session = URLSession(configuration: config, delegate: transport, delegateQueue: nil)
        defer { session.invalidateAndCancel() }

        receivedSnapshot = false
        // Cover DNS, TLS, response headers and the first full frame. The view
        // starts a REST fallback independently if the stream is slow.
        let opening = Task {
            try? await Task.sleep(for: .seconds(10))
            if !Task.isCancelled { session.invalidateAndCancel() }
        }
        defer { opening.cancel() }
        session.dataTask(with: req).resume()
        lastEventAt = Date()
        let watchdog = Task { [weak self, staleTimeoutSeconds] in
            // Force-close the URLSession if no event arrives for the
            // stale timeout. Catches dead-but-open TCP connections.
            while !Task.isCancelled {
                try? await Task.sleep(nanoseconds: UInt64(staleTimeoutSeconds * 1_000_000_000))
                guard let self else { break }
                if await self.staleSinceLastEvent() {
                    session.invalidateAndCancel()
                    break
                }
            }
        }
        defer { watchdog.cancel() }

        var eventName = ""
        var dataBuffer = ""
        // An empty `data:` line is a real line; see SessionWorkspaceStream.
        var hasData = false

        var buffer = SSELineReader.Buffer()
        for try await chunk in transport.chunks.stream {
            try Task.checkCancellation()
            for byte in chunk {
                guard let line = buffer.consume(byte) else { continue }
                if line.isEmpty {
                    try dispatch(eventName: eventName, payload: dataBuffer)
                    if eventName == "timeline_snapshot" {
                        opening.cancel()
                        logger.info("timeline stream snapshot elapsed_ms=\(Int(Date().timeIntervalSince(started) * 1000), privacy: .public)")
                    }
                    eventName = ""
                    dataBuffer = ""
                    hasData = false
                    continue
                }
                if line.hasPrefix(":") { continue }
                if let sep = line.firstIndex(of: ":") {
                    let field = String(line[..<sep])
                    var value = String(line[line.index(after: sep)...])
                    if value.hasPrefix(" ") { value.removeFirst() }
                    switch field {
                    case "event": eventName = value
                    case "data":
                        if hasData { dataBuffer.append("\n") }
                        dataBuffer.append(value)
                        hasData = true
                    default: break
                    }
                }
            }
        }
        if !Task.isCancelled {
            emit(.disconnected(nil))
        }
    }

    private func staleSinceLastEvent() -> Bool {
        Date().timeIntervalSince(lastEventAt) >= staleTimeoutSeconds
    }

    private func dispatch(eventName: String, payload: String) throws {
        guard let data = payload.data(using: .utf8) else { return }
        switch eventName {
        case "connected":
            emit(.connected)
            if let connected = try? JSONDecoder.snakeCase.decode(Connected.self, from: data) {
                emit(.admissionSnapshot(runtimeEpoch: connected.runtimeEpoch, admission: connected.admission))
            }
        case "host_lifecycle":
            do {
                let lifecycle = try JSONDecoder.snakeCase.decode(HostLifecycle.self, from: data)
                emit(.hostLifecycle(lifecycle))
            } catch {
                logger.error("decode host_lifecycle failed: \(error.localizedDescription, privacy: .public)")
            }
        case "timeline_snapshot":
            let parsed = try JSONDecoder.snakeCase.decode(TimelineCardList.self, from: data)
            receivedSnapshot = true
            emit(.snapshot(parsed.sessions.map(\.sessionSummary)))
        case "session_upsert":
            guard receivedSnapshot else { throw URLError(.cannotParseResponse) }
            let parsed = try JSONDecoder.snakeCase.decode(UpsertPayload.self, from: data)
            emit(.upsert(card: parsed.session, total: parsed.total, hasRealSessions: parsed.hasRealSessions))
        case "session_remove":
            guard receivedSnapshot else { throw URLError(.cannotParseResponse) }
            let parsed = try JSONDecoder.snakeCase.decode(RemovePayload.self, from: data)
            emit(.remove(threadId: parsed.threadId, total: parsed.total, hasRealSessions: parsed.hasRealSessions))
        case "heartbeat":
            emit(.heartbeat)
        default:
            break
        }
    }
}

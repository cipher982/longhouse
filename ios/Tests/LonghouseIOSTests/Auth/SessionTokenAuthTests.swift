import Foundation
import Testing
@testable import Longhouse

@Suite(.serialized)
struct SessionTokenAuthTests {
    @Test
    func everyRequestCarriesTheBearerToken() async throws {
        guard SharedAuthStore.isAppGroupAvailable else { return }
        let serverURL = "https://bearer-api-test.longhouse.ai"
        SharedAuthStore.saveSessionToken("lhs_live", for: serverURL)
        defer { SharedAuthStore.clearSessionToken(for: serverURL) }
        let recorder = RequestRecorder()
        let api = makeAPI(serverURL: serverURL) { request in
            recorder.record(request)
            return jsonResponse(for: request, statusCode: 200, body: ["sessions": [], "total": 0])
        }

        _ = try await api.recentSessions(limit: 1)

        #expect(recorder.requests().count == 1)
        #expect(recorder.requests().first?.value(forHTTPHeaderField: "Authorization") == "Bearer lhs_live")
    }

    @Test
    func a401ClearsTheTokenWithoutRetryOrRefresh() async throws {
        guard SharedAuthStore.isAppGroupAvailable else { return }
        let serverURL = "https://expired-api-test.longhouse.ai"
        SharedAuthStore.saveSessionToken("lhs_dead", for: serverURL)
        defer { SharedAuthStore.clearSessionToken(for: serverURL) }
        let recorder = RequestRecorder()
        let api = makeAPI(serverURL: serverURL) { request in
            recorder.record(request)
            return jsonResponse(for: request, statusCode: 401, body: ["detail": "expired"])
        }

        do {
            _ = try await api.recentSessions(limit: 1)
            Issue.record("expected notAuthenticated")
        } catch LonghouseAPIError.notAuthenticated {
            #expect(recorder.requests().map { $0.url?.path ?? "" } == ["/api/timeline/sessions"])
            #expect(SharedAuthStore.sessionToken(for: serverURL) == nil)
        } catch {
            Issue.record("expected notAuthenticated, got \(error)")
        }
    }

    @Test
    func a401ForAnOlderGenerationLeavesTheNewTokenAlone() async throws {
        guard SharedAuthStore.isAppGroupAvailable else { return }
        let serverURL = "https://stale-401-api-test.longhouse.ai"
        SharedAuthStore.saveSessionToken("lhs_old", for: serverURL)
        defer { SharedAuthStore.clearSessionToken(for: serverURL) }
        let api = makeAPI(serverURL: serverURL) { request in
            // A sign-in lands while this request is in flight.
            SharedAuthStore.advanceAuthGeneration(for: serverURL)
            SharedAuthStore.saveSessionToken("lhs_new", for: serverURL)
            return jsonResponse(for: request, statusCode: 401, body: ["detail": "expired"])
        }

        _ = try? await api.recentSessions(limit: 1)

        #expect(SharedAuthStore.sessionToken(for: serverURL) == "lhs_new")
    }

    @Test
    func readOnlyClientKeepsTheTokenOnA401() async throws {
        guard SharedAuthStore.isAppGroupAvailable else { return }
        let serverURL = "https://widget-readonly-auth-test.longhouse.ai"
        SharedAuthStore.saveSessionToken("lhs_widget", for: serverURL)
        defer { SharedAuthStore.clearSessionToken(for: serverURL) }
        let recorder = RequestRecorder()
        let api = makeAPI(serverURL: serverURL, readOnly: true) { request in
            recorder.record(request)
            return jsonResponse(for: request, statusCode: 401, body: ["detail": "expired"])
        }

        do {
            _ = try await api.recentSessions(limit: 1)
            Issue.record("expected notAuthenticated")
        } catch LonghouseAPIError.notAuthenticated {
            #expect(recorder.requests().count == 1)
            #expect(SharedAuthStore.sessionToken(for: serverURL) == "lhs_widget")
        } catch {
            Issue.record("expected notAuthenticated, got \(error)")
        }
    }

    @Test
    func a5xxKeepsTheToken() async throws {
        guard SharedAuthStore.isAppGroupAvailable else { return }
        let serverURL = "https://outage-api-test.longhouse.ai"
        SharedAuthStore.saveSessionToken("lhs_keep", for: serverURL)
        defer { SharedAuthStore.clearSessionToken(for: serverURL) }
        let api = makeAPI(serverURL: serverURL) { request in
            jsonResponse(for: request, statusCode: 503, body: ["detail": "down"])
        }

        _ = try? await api.recentSessions(limit: 1)

        #expect(SharedAuthStore.sessionToken(for: serverURL) == "lhs_keep")
    }

    private func makeAPI(
        serverURL: String,
        readOnly: Bool = false,
        handler: @escaping @Sendable (URLRequest) throws -> (HTTPURLResponse, Data)
    ) -> LonghouseAPI {
        NativeAuthMockURLProtocol.handler = handler
        let configuration = URLSessionConfiguration.ephemeral
        configuration.protocolClasses = [NativeAuthMockURLProtocol.self]
        return LonghouseAPI(
            baseURL: URL(string: serverURL)!,
            readOnly: readOnly,
            urlSession: URLSession(configuration: configuration)
        )
    }
}

private final class RequestRecorder: @unchecked Sendable {
    private let lock = NSLock()
    private var storedRequests: [URLRequest] = []

    func record(_ request: URLRequest) {
        lock.lock()
        storedRequests.append(request)
        lock.unlock()
    }

    func requests() -> [URLRequest] {
        lock.lock()
        defer { lock.unlock() }
        return storedRequests
    }
}

private final class NativeAuthMockURLProtocol: URLProtocol {
    nonisolated(unsafe) static var handler: (@Sendable (URLRequest) throws -> (HTTPURLResponse, Data))?

    override class func canInit(with request: URLRequest) -> Bool {
        true
    }

    override class func canonicalRequest(for request: URLRequest) -> URLRequest {
        request
    }

    override func startLoading() {
        guard let handler = Self.handler else {
            client?.urlProtocol(self, didFailWithError: URLError(.badServerResponse))
            return
        }
        do {
            let (response, data) = try handler(request)
            client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
            client?.urlProtocol(self, didLoad: data)
            client?.urlProtocolDidFinishLoading(self)
        } catch {
            client?.urlProtocol(self, didFailWithError: error)
        }
    }

    override func stopLoading() {}
}

private func jsonResponse(
    for request: URLRequest,
    statusCode: Int,
    body: [String: Any]
) -> (HTTPURLResponse, Data) {
    let data = try! JSONSerialization.data(withJSONObject: body)
    let response = HTTPURLResponse(
        url: request.url!,
        statusCode: statusCode,
        httpVersion: nil,
        headerFields: ["Content-Type": "application/json"]
    )!
    return (response, data)
}

import Foundation
import Testing
@testable import Longhouse

struct AppStateTests {
    @Test @MainActor
    func aLinkAsksForItsSessionAndABlankOneAsksForNothing() {
        let appState = AppState()
        appState.requestSession("  session-123 \n")
        #expect(appState.requestedSessionID == "session-123")

        appState.requestSession("   ")
        appState.requestSession(nil)
        #expect(appState.requestedSessionID == "session-123")
    }

    @Test @MainActor
    func theBuildReportRepeatsUntilTheServerHasIt() async {
        URLProtocol.registerClass(InstallReportServer.self)
        defer { URLProtocol.unregisterClass(InstallReportServer.self) }
        let appState = AppState()
        appState.serverURL = "https://\(InstallReportServer.host)"
        await appState.reportInstall()?.value
        #expect(InstallReportServer.requests == 0, "nothing to report before sign-in")

        appState.isAuthenticated = true
        InstallReportServer.answers = [nil, 404, 204]
        for expected in [1, 2, 3, 3] {
            await appState.reportInstall()?.value
            #expect(InstallReportServer.requests == expected)
        }
    }

    @Test
    func widgetOrderingPutsAttentionBeforeRecent() throws {
        let sessions = [
            makeSession(id: "idle", presenceState: "idle"),
            makeSession(id: "needs", presenceState: "needs_user"),
            makeSession(id: "blocked", presenceState: "blocked"),
            makeSession(id: "running", presenceState: "running"),
        ]

        let ordered = SessionSummary.attentionWidgetOrder(sessions, limit: 3)

        #expect(ordered.map(\.id) == ["blocked", "idle", "needs"])
    }

    @Test
    func widgetSnapshotPersistsSessions() throws {
        let suiteName = "LonghouseWidgetSnapshotTests.\(UUID().uuidString)"
        let defaults = try #require(UserDefaults(suiteName: suiteName))
        defer { defaults.removePersistentDomain(forName: suiteName) }
        let sessions = [
            makeSession(id: "needs", presenceState: "needs_user"),
            makeSession(id: "running", presenceState: "running"),
        ]

        WidgetSessionSnapshotStore.save(sessions: sessions, defaults: defaults)
        let snapshot = try #require(WidgetSessionSnapshotStore.load(defaults: defaults))

        #expect(snapshot.totalActive == 2)
        #expect(snapshot.sessions.map(\.id) == ["needs", "running"])
    }

    @Test
    func widgetSnapshotIgnoresPreTimelinePrefixCacheKey() throws {
        let suiteName = "LonghouseWidgetSnapshotKeyTests.\(UUID().uuidString)"
        let defaults = try #require(UserDefaults(suiteName: suiteName))
        defer { defaults.removePersistentDomain(forName: suiteName) }

        defaults.set(Data(#"{"sessions":[],"totalActive":0,"savedAt":"2026-05-04T00:00:00Z"}"#.utf8), forKey: "longhouse.widget.sessions.snapshot")

        #expect(WidgetSessionSnapshotStore.load(defaults: defaults) == nil)
    }

    private func makeSession(
        id: String,
        presenceState: String
    ) -> SessionSummary {
        let needsAttention = presenceState == "blocked"
        let display = SessionRuntimeDisplay(
            truthTier: "managed-local",
            signalTier: "phase_signal",
            state: presenceState,
            tone: presenceState,
            headline: presenceState.capitalized,
            detail: nil,
            phaseLabel: presenceState.capitalized,
            compactToolLabel: nil,
            isLive: presenceState == "running",
            isExecuting: presenceState == "running",
            needsAttention: needsAttention,
            isIdle: presenceState == "idle",
            isStalled: false,
            isManagedLocalTruth: true,
            hasSignal: true,
            controlPath: "managed",
            activityRecency: "live",
            lifecycle: "open",
            hostState: "online",
            terminalReason: nil
        )
        return SessionSummary(
            id: id,
            title: id,
            presenceState: presenceState,
            provider: "codex",
            project: "zerg",
            lastActivityAt: nil,
            status: nil,
            runtimeDisplay: display,
            stateFacts: makeSessionStateFacts(
                activity: presenceState == "running"
                    ? "executing"
                    : presenceState == "idle" || presenceState == "needs_user"
                        ? "quiescent"
                        : presenceState,
                pendingInteractionKind: presenceState == "blocked" ? "question" : nil
            )
        )
    }
}

/// Answers the build report with each status in turn; nil is no connection.
private final class InstallReportServer: URLProtocol {
    static let host = "install-report-test.longhouse.ai"
    nonisolated(unsafe) static var answers: [Int?] = []
    nonisolated(unsafe) static var requests = 0

    override class func canInit(with request: URLRequest) -> Bool { request.url?.host == host }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func stopLoading() {}

    override func startLoading() {
        Self.requests += 1
        guard let status = Self.answers.isEmpty ? nil : Self.answers.removeFirst() else {
            client?.urlProtocol(self, didFailWithError: URLError(.notConnectedToInternet))
            return
        }
        let response = HTTPURLResponse(url: request.url!, statusCode: status, httpVersion: nil, headerFields: nil)!
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocolDidFinishLoading(self)
    }
}

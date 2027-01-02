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

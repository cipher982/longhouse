@preconcurrency import ActivityKit
import Foundation

@MainActor
final class SessionLiveActivityManager: ObservableObject {
    @Published private(set) var watchedSessionId: String?
    @Published private(set) var isBusy = false
    @Published var errorMessage: String?

    var isWatching: Bool { watchedSessionId != nil }

    init() {
        refreshWatchedSession()
    }

    func refreshWatchedSession() {
        watchedSessionId = Activity<SessionWatchAttributes>.activities.first?.attributes.sessionId
    }

    func isWatching(sessionId: String) -> Bool {
        watchedSessionId == sessionId
    }

    func toggle(detail: SessionDetail) async {
        if isWatching(sessionId: detail.id) {
            await stopWatching(sessionId: detail.id)
        } else {
            await startWatching(detail: detail)
        }
    }

    func update(detail: SessionDetail) async {
        let content = ActivityContent(
            state: detail.liveActivityContentState(),
            staleDate: detail.stateFacts.workClaimValidUntil.flatMap(SessionClock.deadline) ?? (detail.isClosed ? nil : Date().addingTimeInterval(300))
        )
        for activity in Activity<SessionWatchAttributes>.activities where activity.attributes.sessionId == detail.id {
            await activity.update(content)
        }
        refreshWatchedSession()
    }

    private func startWatching(detail: SessionDetail) async {
        guard ActivityAuthorizationInfo().areActivitiesEnabled else {
            errorMessage = "Live Activities are disabled for Longhouse."
            return
        }
        isBusy = true
        defer { isBusy = false }

        do {
            for activity in Activity<SessionWatchAttributes>.activities where activity.attributes.sessionId != detail.id {
                await activity.end(nil, dismissalPolicy: .immediate)
            }
            let content = ActivityContent(
                state: detail.liveActivityContentState(),
                staleDate: detail.stateFacts.workClaimValidUntil.flatMap(SessionClock.deadline) ?? (detail.isClosed ? nil : Date().addingTimeInterval(300))
            )
            _ = try Activity<SessionWatchAttributes>.request(
                attributes: detail.liveActivityAttributes,
                content: content
            )
            watchedSessionId = detail.id
            errorMessage = nil
        } catch {
            errorMessage = "Couldn't start Live Activity: \(error.localizedDescription)"
            refreshWatchedSession()
        }
    }

    private func stopWatching(sessionId: String) async {
        isBusy = true
        defer { isBusy = false }

        let activities = Activity<SessionWatchAttributes>.activities.filter { $0.attributes.sessionId == sessionId }
        for activity in activities {
            await activity.end(nil, dismissalPolicy: .immediate)
        }
        errorMessage = nil
        refreshWatchedSession()
    }
}

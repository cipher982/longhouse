import OSLog
import SwiftUI
import WidgetKit

/// Filter the rows already on screen.
///
/// This is the keystroke path: no network, no debounce, no state transition, so
/// it runs inside the view body and costs one frame. It is metadata-only by
/// design — the phone holds no transcript, which is exactly why the server lane
/// exists, and the escalation row is what asks for it.
///
/// Every whitespace-separated token must match somewhere, so a two-word query
/// narrows rather than widens, and token order does not matter.
///
/// Search contract for the timeline field. Typing never blanks the list: rows
/// that do not match leave in place, with no full-screen spinner (a first
/// keystroke once blanked the timeline for 30-45 s behind a spinner while the
/// only server path was a dense search over a year). Filtering keeps the list's
/// own order, never relevance. Server results are a separate labelled overlay
/// under the filtered rows, reached by an explicit escalation row at the end;
/// the local result and its count stay on screen. Never claim absence while the
/// server search is in flight, and the client owns the deadline for that stage
/// (the server's own allowance is not a UI budget). Meaning search stays an
/// explicit action: it earns its cost by finding paraphrases lexical matched
/// weakly, not only when lexical matched nothing.
func filterTimelineSessions(_ sessions: [SessionSummary], query: String) -> [SessionSummary] {
    let tokens = query.split(whereSeparator: \.isWhitespace).map(String.init)
    guard !tokens.isEmpty else { return sessions }
    return sessions.filter { session in
        let haystack = session.searchHaystack
        return tokens.allSatisfy { token in
            haystack.range(of: token, options: [.caseInsensitive, .diacriticInsensitive]) != nil
        }
    }
}

extension SessionSummary {
    /// Everything the timeline filter matches against.
    ///
    /// This is the whole local corpus: the fields a timeline card can show plus
    /// the server's match snippet when a search produced the row. It
    /// deliberately excludes anything the user cannot see, so a row is never
    /// matched by text the card does not explain.
    var searchHaystack: String {
        [
            title,
            summaryTitle,
            summary,
            firstUserMessage,
            project,
            provider,
            gitBranch,
            matchSnippet,
            timelineMachineLabel,
        ]
        .compactMap { $0 }
        .joined(separator: "\n")
    }
}

enum TimelineRowRole: Equatable {
    case open
    case history
}

struct TimelineInboxLayout: Equatable {
    let open: [SessionSummary]
    let history: [SessionSummary]
}

/// Order one timeline section by a key that does not move while you watch it.
///
/// Progress changes the displayed age without moving a row. Mirrors the web's
/// `openedAtMs`/`historySortKey`: open work lays out by when it last entered
/// Open, so a reopened session comes first; history lays out by the
/// latest of its close time, Console Done time, and the owner's last composer
/// input, so only the owner's own actions move a history row. Equal keys keep
/// input order.
func timelineDisplayOrder(_ sessions: [SessionSummary]) -> [SessionSummary] {
    sessions
        .enumerated()
        .map { (time: timelineDisplayTime(for: $0.element), index: $0.offset, session: $0.element) }
        .sorted { $0.time != $1.time ? $0.time > $1.time : $0.index < $1.index }
        .map(\.session)
}

private func timelineDisplayTime(for session: SessionSummary) -> Date {
    let raw = session.isReceded ? (session.lastActivityAt ?? session.startedAt) : session.startedAt
    let base = raw.flatMap(LonghouseDateParser.parse) ?? .distantPast
    // Not the last input: live sessions take input constantly.
    guard !session.isOpen else {
        return session.stateFacts.openedAt.flatMap(LonghouseDateParser.parse) ?? base
    }
    var latest = base
    if let input = session.stateFacts.lastUserInputAt.flatMap(LonghouseDateParser.parse) {
        latest = max(latest, input)
    }
    if let done = session.stateFacts.doneAt.flatMap(LonghouseDateParser.parse) {
        latest = max(latest, done)
    }
    return latest
}

/// Two-section presentation over canonical server facts: Open and History.
/// Sessions stay in place until exited (Helm) or marked Done (Console);
/// unread and needs-attention render inline on the Open row.
func buildTimelineInboxLayout(_ sessions: [SessionSummary]) -> TimelineInboxLayout {
    var open: [SessionSummary] = []
    var history: [SessionSummary] = []

    for session in sessions {
        if session.isOpen {
            open.append(session)
        } else {
            history.append(session)
        }
    }

    return TimelineInboxLayout(
        open: timelineDisplayOrder(open),
        history: timelineDisplayOrder(history)
    )
}

@MainActor
struct TimelineView: View {
    @EnvironmentObject var appState: AppState
    @Environment(\.scenePhase) private var scenePhase
    private let initialDeviceId: String?
    @StateObject private var viewModel: TimelineViewModel
    @State private var launchSheetPresented = false
    @State private var settingsPresented = false
    @State private var path: [SessionRoute] = []
    @State private var isShowingBugReport = false
    @State private var bugReportAutoStartFix = false
    @State private var isShowingBugReportSavedAlert = false
    @State private var bugReportSavedPending = false
    @State private var bugReportSessionToOpen: String?
    @State private var bugReportScreenshot: Data?
    @State private var bugReportContextJSON = Data("{}".utf8)
    init(initialDeviceId: String? = nil) {
        self.initialDeviceId = initialDeviceId
        _viewModel = StateObject(wrappedValue: TimelineViewModel(deviceId: initialDeviceId))
    }
    private var showsFixtureRoute = false
#if DEBUG
    init(gallery: TimelineSessionsClient) {
        initialDeviceId = nil
        showsFixtureRoute = true
        _viewModel = StateObject(wrappedValue: TimelineViewModel(
            apiFactory: { _ in gallery },
            enableRealtime: false,
            enableConnectivityClock: false
        ))
    }
#endif
    @State private var searchText = ""

    private var warmSessions: [String] {
        guard !showsFixtureRoute, scenePhase == .active, path.isEmpty, normalizedSearch.isEmpty,
              case .loaded(let sessions) = viewModel.state else { return [] }
        let candidates = sessions.filter { $0.isOpen || $0.stateFacts.unread }
        let priority = candidates.filter { $0.needsAttention || $0.stateFacts.unread }
        let running = candidates.filter(\.isExecuting)
        var ids: [String] = []
        for session in priority + running + candidates where !ids.contains(session.id) {
            ids.append(session.id)
            if ids.count == 2 { break }
        }
        return ids
    }

    private var effectiveConnectionBanner: TimelineConnectivityBanner {
        viewModel.connectionBanner
    }

    private var normalizedSearch: String {
        searchText.trimmingCharacters(in: .whitespacesAndNewlines)
    }


    @ViewBuilder
    private var content: some View {
        if normalizedSearch.isEmpty {
            switch viewModel.state {
            case .initial:
                nonScrollingShell {
                    ProgressView().controlSize(.large)
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                }
            case .empty:
                nonScrollingShell {
                    emptyView
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                }
            case .error(let message):
                nonScrollingShell {
                    errorView(message)
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                }
            case .loaded(let sessions):
                timelineBody(sessions: sessions)
            }
        } else {
            searchBody
        }
    }

    /// The timeline, filtered in place. Typing never replaces these rows with a
    /// spinner: the resident sessions are the local corpus, so the filter is
    /// synchronous and the server lane can only ever add a section below them.
    private var searchBody: some View {
        TimelineSessionList(
            sessions: filteredSessions,
            connectivityBanner: effectiveConnectionBanner,
            revalidating: viewModel.isRevalidatingAfterBackground,
            search: searchPresentation
        )
    }

    /// The rows the phone already holds. This is the whole local search corpus.
    private var residentSessions: [SessionSummary] {
        if case .loaded(let sessions) = viewModel.state { return sessions }
        return []
    }

    private var filteredSessions: [SessionSummary] {
        filterTimelineSessions(residentSessions, query: normalizedSearch)
    }

    private var searchPresentation: TimelineSearchPresentation {
        TimelineSearchPresentation(
            query: normalizedSearch,
            visibleCount: filteredSessions.count,
            residentCount: residentSessions.count,
            remote: viewModel.searchState,
            onSearchAll: {
                viewModel.searchRemote(query: normalizedSearch, using: appState)
            },
            onRetry: { viewModel.retrySearch(using: appState) }
        )
    }

    /// Wrap non-scroll states so the connection strip still appears at the
    /// top of the screen even when there's no list to scroll. The loaded
    /// state renders the strip *inside* the list instead so it
    /// scrolls up with the large title.
    @ViewBuilder
    private func nonScrollingShell<Inner: View>(@ViewBuilder _ inner: () -> Inner) -> some View {
        VStack(spacing: 0) {
            ConnectionStatusStrip(banner: effectiveConnectionBanner)
                .padding(.horizontal, 16)
                .padding(.top, 8)
            inner()
        }
    }

    var body: some View {
        NavigationStack(path: $path) {
            content
            .background { EmberHearthBackground() }
            .task(id: [appState.serverURL] + warmSessions, priority: .utility) {
                let targets = warmSessions
                let serverURL = appState.serverURL
                guard !targets.isEmpty, let api = LonghouseAPI(host: serverURL) else { return }
                // Let a direct tap, push, or a burst of timeline changes win.
                try? await Task.sleep(nanoseconds: 350_000_000)
                for id in targets {
                    guard !Task.isCancelled else { return }
                    await TranscriptSnapshotStore.shared.prefetch(serverURL: serverURL, sessionId: id, api: api)
                }
            }
            .navigationTitle("Timeline")
            .searchable(text: $searchText, placement: .navigationBarDrawer(displayMode: .always), prompt: "Filter sessions")
            .navigationDestination(for: SessionRoute.self) { route in
                if showsFixtureRoute {
                    Text(route.sessionId)
                } else {
                    SessionView(
                        sessionId: route.sessionId,
                        fallbackTitle: route.fallbackTitle,
                        fallbackSubtitle: route.fallbackSubtitle,
                        onTranscriptDiagnostics: nil,
                        onOpenSubagent: { childSessionId in
                            // A worker pushes onto the same stack: it is part of this
                            // session's work, so Back returns to the row that spawned it.
                            path.append(SessionRoute(sessionId: childSessionId, fallbackTitle: "Subagent"))
                        },
                        onOpenSession: { newSessionId in
                            path.append(SessionRoute(sessionId: newSessionId, fallbackTitle: "Session"))
                        }
                    )
                }
            }
            .toolbar {
                ToolbarItem(placement: .topBarLeading) {
                    Button {
                        presentBugReport()
                    } label: {
                        Label("Report a problem", systemImage: "exclamationmark.bubble")
                            .labelStyle(.iconOnly)
                    }
                    .accessibilityHint("Capture diagnostics without opening a session")
                    // See SessionView's overflow menu: standalone glass buttons
                    // need a concrete style so the gold tint resolves correctly.
                    .foregroundStyle(Color.primary)
                    .accessibilityIdentifier("timeline-report-problem")
                    .transaction { transaction in
                        transaction.animation = nil
                    }
                    .opacity(path.isEmpty ? 1 : 0)
                    .disabled(!path.isEmpty)
                    .accessibilityHidden(!path.isEmpty)
                }
                ToolbarItem(placement: .topBarTrailing) {
                    Button {
                        launchSheetPresented = true
                    } label: {
                        Image(systemName: "plus")
                            .fontWeight(.semibold)
                            .foregroundStyle(Ember.gold)
                            .accessibilityLabel("Start session")
                    }
                    .emberProminentToolbarButton()
                    // Keep the parent toolbar slot stable during a push, but
                    // remove its controls immediately once the session route
                    // owns the navigation bar. Otherwise UIKit cross-fades
                    // the timeline actions over the destination controls.
                    .transaction { transaction in
                        transaction.animation = nil
                    }
                    .opacity(path.isEmpty ? 1 : 0)
                    .disabled(!path.isEmpty)
                    .accessibilityHidden(!path.isEmpty)
                }
                ToolbarItem(placement: .topBarTrailing) {
                    Button {
                        settingsPresented = true
                    } label: {
                        Image(systemName: "gearshape")
                            .accessibilityLabel("Settings")
                    }
                    .foregroundStyle(Color.primary)
                    .transaction { transaction in
                        transaction.animation = nil
                    }
                    .opacity(path.isEmpty ? 1 : 0)
                    .disabled(!path.isEmpty)
                    .accessibilityHidden(!path.isEmpty)
                }
            }
            .sheet(isPresented: $settingsPresented) {
                SettingsView()
            }
            .sheet(isPresented: $launchSheetPresented) {
                LaunchSessionSheet(preselectedDeviceId: initialDeviceId, onLaunchSelection: nil) { sessionId in
                    launchSheetPresented = false
                    path.append(SessionRoute(sessionId: sessionId, fallbackTitle: "New session"))
                }
            }
            .sheet(isPresented: $isShowingBugReport, onDismiss: finishBugReportDismissal) {
                BugReportSheet(
                    sourceSessionID: nil,
                    contextJSON: bugReportContextJSON,
                    screenshotData: bugReportScreenshot,
                    autoStartFix: bugReportAutoStartFix,
                    onSent: { sessionID in
                        bugReportSavedPending = false
                        bugReportSessionToOpen = sessionID
                        isShowingBugReport = false
                    },
                    onSaved: {
                        bugReportSessionToOpen = nil
                        bugReportSavedPending = true
                        isShowingBugReport = false
                    }
                )
            }
            .overlay(alignment: .bottom) {
                if isShowingBugReportSavedAlert {
                    BugReportSavedBanner(
                        onStartFix: {
                            isShowingBugReportSavedAlert = false
                            bugReportSavedPending = false
                            bugReportAutoStartFix = true
                            isShowingBugReport = true
                        },
                        onDone: {
                            isShowingBugReportSavedAlert = false
                        }
                    )
                    .padding(.horizontal, 16)
                    .padding(.bottom, 16)
                    .safeAreaPadding(.bottom, 8)
                    .transition(.move(edge: .bottom).combined(with: .opacity))
                } else if viewModel.doneToast != nil {
                    HStack(spacing: 12) {
                        Text("Moved to History")
                            .font(.subheadline.weight(.medium))
                            .foregroundStyle(Ember.text)
                        Spacer(minLength: 8)
                        Button("Undo") {
                            viewModel.undoMarkDone(using: appState)
                        }
                        .font(.subheadline.weight(.semibold))
                        .foregroundStyle(Ember.gold)
                        .accessibilityIdentifier("timeline-done-undo-button")
                    }
                    .padding(.horizontal, 14)
                    .padding(.vertical, 11)
                    .background(Ember.card, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                    .overlay {
                        RoundedRectangle(cornerRadius: 12, style: .continuous)
                            .stroke(Ember.hairline, lineWidth: 0.9)
                    }
                    .shadow(color: .black.opacity(0.28), radius: 10, y: 4)
                    .padding(.horizontal, 16)
                    .padding(.bottom, 16)
                    .safeAreaPadding(.bottom, 8)
                    .transition(.move(edge: .bottom).combined(with: .opacity))
                }
            }
            .refreshable {
                if normalizedSearch.isEmpty {
                    await viewModel.refresh(using: appState, reloadWidget: true, force: true)
                } else {
                    viewModel.searchRemote(query: normalizedSearch, using: appState)
                    await viewModel.awaitRemoteSearch()
                }
            }
            .task(id: normalizedSearch) {
                viewModel.cancelRemoteSearch()
                guard !normalizedSearch.isEmpty else { return }
                try? await Task.sleep(for: .milliseconds(300))
                guard !Task.isCancelled, viewModel.searchState == .idle else { return }
                viewModel.searchRemote(query: normalizedSearch, using: appState)
            }
            .task {
                await viewModel.load(using: appState)
                // No prewarm here: WebView creation is ~0.5 s of main thread
                // and ran before the cached timeline's first frame, ahead of
                // the stream and a tapped push. The idle task below warms it.
                // A cold scene starts inactive. Subscribe alongside the first
                // frame. Becoming active reuses this same stream.
                if scenePhase != .background && !Task.isCancelled {
                    viewModel.startStream(using: appState)
                }
                consumePendingPushIfNeeded()
                Task {
                    await appState.ensurePushRegistrationIfPossible()
                }
            }
            // Warm WebKit while the timeline is idle, not from the session
            // route where it would compete with the first detail request.
            .task {
                try? await Task.sleep(nanoseconds: 500_000_000)
                guard !Task.isCancelled else { return }
                WebTranscriptWebViewPool.prewarm()
            }
            .onChange(of: scenePhase) { _, phase in
                if phase == .active {
                    Task {
                        await viewModel.resumeFromForeground(using: appState)
                        if !normalizedSearch.isEmpty, viewModel.searchState != .idle {
                            viewModel.retrySearch(using: appState)
                        }
                        consumePendingPushIfNeeded()
                    }
                } else {
                    viewModel.didLeaveForeground()
                }
            }
            // Push payloads are posted from nonisolated APNs delegate code;
            // NotificationCenter delivers on the posting thread, so hop to main
            // before mutating SwiftUI state.
            .onReceive(NotificationCenter.default.publisher(for: .longhouseOpenSessionFromPush).receive(on: DispatchQueue.main)) { note in
                if let sessionID = note.object as? String {
                    openSession(sessionID: sessionID)
                }
            }
        }
        // The stream lives as long as the whole timeline, not its root content.
        // On the content it stopped every time a session was pushed, so the
        // rows went stale for exactly as long as the owner was looking at a
        // session, and came back showing whatever was true when they left.
        // The stream task is idempotent (`startStream` guards on an open task),
        // so the content's own `.task` restarting it on return is harmless.
        .onDisappear {
            viewModel.stopStream()
        }
    }
    private func finishBugReportDismissal() {
        if let sessionID = bugReportSessionToOpen {
            bugReportSessionToOpen = nil
            path.append(SessionRoute(sessionId: sessionID, fallbackTitle: "Bug report"))
        } else if bugReportSavedPending {
            bugReportSavedPending = false
            isShowingBugReportSavedAlert = true
        }
    }
    private func presentBugReport() {
        guard path.isEmpty else { return }
        bugReportAutoStartFix = false
        bugReportSavedPending = false
        bugReportSessionToOpen = nil
        bugReportScreenshot = nil
        bugReportContextJSON = BugReportContext.timeline(serverURL: appState.serverURL)
        Task { @MainActor in
            try? await Task.sleep(nanoseconds: 350_000_000)
            bugReportScreenshot = BugReportScreenCapture.captureJPEG()
            isShowingBugReport = true
        }
    }


    private func timelineBody(sessions: [SessionSummary]) -> some View {
        TimelineSessionList(
            sessions: sessions,
            connectivityBanner: effectiveConnectionBanner,
            revalidating: viewModel.isRevalidatingAfterBackground,
            onMarkDone: { session in
                viewModel.markSessionDone(session, using: appState)
            },
            onReopen: { session in
                viewModel.reopenSession(session, using: appState)
            }
        )
    }

    private var emptyView: some View {
        TimelineEmptyView(scopedToMachine: initialDeviceId != nil)
    }

    private func errorView(_ message: String) -> some View {
        VStack(spacing: 12) {
            Image(systemName: "exclamationmark.triangle")
                .font(.system(size: 36))
                .foregroundStyle(Ember.ember)
            Text(message)
                .multilineTextAlignment(.center)
                .foregroundStyle(.secondary)
            Button("Try again") {
                Task { await viewModel.refresh(using: appState, reloadWidget: true, force: true) }
            }
            .buttonStyle(.bordered)
        }
        .padding()
    }

    private func consumePendingPushIfNeeded() {
        if let sessionID = PushNotificationStore.consumePendingSessionID(), !sessionID.isEmpty {
            openSession(sessionID: sessionID)
        }
    }

    private func openSession(sessionID: String) {
        let trimmed = sessionID.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        PushNotificationStore.clearPendingSessionID(trimmed)
        path = [SessionRoute(sessionId: trimmed, fallbackTitle: "Session")]
    }
}

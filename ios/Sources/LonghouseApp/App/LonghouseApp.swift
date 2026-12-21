import OSLog
import SwiftUI
import UIKit
import WidgetKit

@main
struct LonghouseApp: App {
    private let logger = Logger(subsystem: "ai.longhouse.ios", category: "Startup")

    @StateObject private var appState = AppState()
    @UIApplicationDelegateAdaptor(LonghousePushAppDelegate.self) private var pushDelegate
    @Environment(\.scenePhase) private var scenePhase

    init() {
        EmberAppearance.install()
    }

    var body: some Scene {
        WindowGroup {
            ContentView()
                .environmentObject(appState)
                .emberChrome()
                .applyUITestAppearanceOverride()
                .onOpenURL { url in
                    _ = handleLonghouseURL(url)
                }
                .onReceive(NotificationCenter.default.publisher(for: .longhouseAPNSDeviceTokenUpdated).receive(on: DispatchQueue.main)) { _ in
                    Task {
                        await appState.syncStoredAPNSTokenIfPossible()
                    }
                }
                .onChange(of: scenePhase) { _, phase in
                    if phase == .background { ClientJourney.background() }
                    RunBreadcrumb.shared.updateScene(Self.sceneName(phase))
                }
                .task {
                    await RunBreadcrumb.shared.begin(scene: Self.sceneName(scenePhase))
#if DEBUG
                    MainThreadStallMonitor.shared.startIfEnabled()
#endif
                    let startedAt = Date()
                    let environment = ProcessInfo.processInfo.environment
                    logger.info("launch task started reset=\(UITestHooks.shouldResetState, privacy: .public) widget_probe_only=\((environment["LONGHOUSE_WIDGET_PROBE_ONLY"] == "1"), privacy: .public)")
                    if UITestHooks.shouldResetState {
                        await appState.resetForUITests()
                    }
                    if environment["LONGHOUSE_WIDGET_PROBE_ONLY"] == "1" {
                        let result = await WidgetSessionLoader.load()
                        WidgetSessionLoader.logProbeResult(result, source: "launch-probe-only")
                    } else if UITestHooks.shouldResetState {
                        appState.isValidating = false
                    } else {
                        await appState.adoptHeadlessCredentialsIfProvided()
                        await appState.restoreSession()
                        if environment["LONGHOUSE_WIDGET_PROBE_ON_LAUNCH"] == "1" {
                            let result = await WidgetSessionLoader.load()
                            WidgetSessionLoader.logProbeResult(result, source: "launch-probe")
                        }
                    }
                    logger.info("launch task finished elapsed_ms=\(Int(Date().timeIntervalSince(startedAt) * 1000), privacy: .public)")
                }
        }
    }

    private static func sceneName(_ phase: ScenePhase) -> String {
        switch phase {
        case .active: return "active"
        case .inactive: return "inactive"
        case .background: return "background"
        @unknown default: return "unknown"
        }
    }

    private func handleLonghouseURL(_ url: URL) -> Bool {
        guard url.scheme == "ai.longhouse.ios" else { return false }
        let sessionID: String?
        if url.host == "session" {
            sessionID = url.pathComponents.dropFirst().first
        } else if url.pathComponents.dropFirst().first == "session" {
            sessionID = url.pathComponents.dropFirst(2).first
        } else {
            sessionID = nil
        }
        guard let sessionID, !sessionID.isEmpty else { return true }
        PushNotificationStore.storePendingSessionID(sessionID)
        return true
    }
}

private extension View {
    @ViewBuilder
    func applyUITestAppearanceOverride() -> some View {
#if DEBUG
        modifier(UITestAppearanceOverrideModifier())
#else
        self
#endif
    }
}

#if DEBUG
private struct UITestAppearanceOverrideModifier: ViewModifier {
    /// A fixture command can change the appearance of the running app.
    @ObservedObject private var fixtureChannel = UITestFixtureChannel.shared

    private var colorScheme: ColorScheme? {
        switch UITestHooks.appearanceOverride {
        case "light":
            return .light
        case "dark":
            return .dark
        default:
            return nil
        }
    }

    private var interfaceStyle: UIUserInterfaceStyle? {
        switch UITestHooks.appearanceOverride {
        case "light":
            return .light
        case "dark":
            return .dark
        default:
            return nil
        }
    }

    func body(content: Content) -> some View {
        content
            .preferredColorScheme(colorScheme)
            .onAppear {
                applyInterfaceStyleOverride()
            }
    }

    @MainActor
    private func applyInterfaceStyleOverride() {
        guard let interfaceStyle else { return }
        for scene in UIApplication.shared.connectedScenes {
            guard let windowScene = scene as? UIWindowScene else { continue }
            for window in windowScene.windows {
                window.overrideUserInterfaceStyle = interfaceStyle
            }
        }
    }
}
#endif

@MainActor
final class AppState: ObservableObject {
    private let logger = Logger(subsystem: "ai.longhouse.ios", category: "Startup")

    @Published var serverURL: String
    @Published var isAuthenticated: Bool
    @Published var isValidating: Bool
    @Published private(set) var hasLocalSessionCandidate: Bool
    @Published var authError: String?
    @Published var hostedAuthAttemptURL: String?
    private var apnsSyncInFlightSignature: String?
    private var signedOutObserver: NSObjectProtocol?

    init() {
        // App-group defaults are the fast launch source. Keychain reads can
        // block for seconds after device unlock and must not run in init on the
        // main actor; restoreSession validates credentials asynchronously.
        let savedServerURL = SharedAuthStore.loadServerURL() ?? ""
        let trimmedServerURL = savedServerURL.trimmingCharacters(in: .whitespacesAndNewlines)
        // A configured server is enough to paint the cached shell immediately.
        // Missing/expired credentials are resolved by restoreSession moments
        // later without freezing timeline interaction.
        let hasCandidate = !trimmedServerURL.isEmpty
        self.serverURL = savedServerURL
        self.hasLocalSessionCandidate = hasCandidate
        self.isAuthenticated = false
        self.isValidating = hasCandidate
        signedOutObserver = NotificationCenter.default.addObserver(
            forName: LonghouseAPI.signedOutNotification,
            object: nil,
            queue: .main
        ) { [weak self] note in
            // An API call got a 401 and already cleared the token for that host.
            let host = note.object as? String
            MainActor.assumeIsolated {
                guard let self, host == self.serverURL else { return }
                self.handleExpiredSession()
            }
        }
        logger.info("local session candidate loaded has_server=\((!trimmedServerURL.isEmpty), privacy: .public) candidate=\(hasCandidate, privacy: .public)")
    }

    var shouldShowAuthenticatedShell: Bool {
        isAuthenticated || hasLocalSessionCandidate
    }

    /// Headless sign-in for the simulator lane: a Debug launch can carry the
    /// server URL and a session token in its environment, so an agent gets an
    /// authenticated app without tapping through sign-in. The credential is
    /// stored exactly where the hosted sign-in stores it; `restoreSession`
    /// then treats it like any other locally trusted token.
    static let headlessServerURLEnvironmentKey = "LONGHOUSE_HEADLESS_SERVER_URL"
    static let headlessAuthTokenEnvironmentKey = "LONGHOUSE_HEADLESS_AUTH_TOKEN"
    /// A session to open once the timeline is up, through the same pending-id
    /// path a push or deep link uses. A URL opened from outside the app would
    /// stop at the system's "Open in Longhouse?" prompt; the environment does not.
    static let headlessOpenSessionEnvironmentKey = "LONGHOUSE_HEADLESS_OPEN_SESSION"

    func adoptHeadlessCredentialsIfProvided() async {
        #if DEBUG
        let environment = ProcessInfo.processInfo.environment
        if let sessionID = environment[Self.headlessOpenSessionEnvironmentKey]?.trimmingCharacters(in: .whitespacesAndNewlines),
           !sessionID.isEmpty {
            PushNotificationStore.storePendingSessionID(sessionID)
            logger.info("headless open session queued session=\(sessionID, privacy: .public)")
        }
        guard let url = environment[Self.headlessServerURLEnvironmentKey]?.trimmingCharacters(in: .whitespacesAndNewlines),
              let token = environment[Self.headlessAuthTokenEnvironmentKey]?.trimmingCharacters(in: .whitespacesAndNewlines),
              !url.isEmpty, !token.isEmpty, URL(string: url) != nil
        else { return }
        serverURL = url
        // A relaunch repeats the same headless credentials. Keep the
        // generation stable so durable pending inputs can reconcile after
        // process death; rotate it only when the credential actually changes.
        if SharedAuthStore.sessionToken(for: url) != token {
            SharedAuthStore.advanceAuthGeneration(for: url)
        }
        SharedAuthStore.saveSessionToken(token, for: url)
        logger.info("headless credentials adopted server=\(url, privacy: .public)")
        #endif
    }

    func restoreSession() async {
        let startedAt = Date()
        let capturedServerURL = serverURL
        let expectedGeneration = SharedAuthStore.authGeneration(for: capturedServerURL)
        isValidating = true
        hostedAuthAttemptURL = nil
        SharedAuthStore.saveServerURL(capturedServerURL)
        let trimmedServerURL = capturedServerURL.trimmingCharacters(in: .whitespacesAndNewlines)
        logger.info("restore session started has_server=\((!trimmedServerURL.isEmpty), privacy: .public)")
        if trimmedServerURL.isEmpty {
            isAuthenticated = false
            hasLocalSessionCandidate = false
            authError = nil
            isValidating = false
            WidgetCenter.shared.reloadAllTimelines()
            logger.info("restore session finished result=no_server elapsed_ms=\(Int(Date().timeIntervalSince(startedAt) * 1000), privacy: .public)")
            return
        }

        // Security.framework calls are synchronous and occasionally take
        // several seconds on a freshly-unlocked physical device. Read the
        // token off the main actor so the cached timeline stays scrollable.
        let token = await Task.detached(priority: .userInitiated) {
            SharedAuthStore.sessionToken(for: trimmedServerURL)
        }.value
        guard serverURL == capturedServerURL,
              SharedAuthStore.isAuthGenerationCurrent(expectedGeneration, for: capturedServerURL) else {
            return
        }
        hasLocalSessionCandidate = token != nil

        let result: SessionRestoreResult
        if let token {
            result = await checkSessionStatus(serverURL: capturedServerURL, token: token)
        } else {
            result = .unauthenticated
        }

        guard serverURL == capturedServerURL,
              SharedAuthStore.isAuthGenerationCurrent(expectedGeneration, for: capturedServerURL) else {
            return
        }
        switch result {
        case .authenticated:
            isAuthenticated = true
            hasLocalSessionCandidate = true
            authError = nil
            Task { [weak self] in
                await self?.syncStoredAPNSTokenIfPossible()
            }
        case .indeterminate:
            // Offline or the server is down: the token may still be good, so
            // keep it and the cached shell. Never sign out on this.
            isAuthenticated = token != nil
        case .unauthenticated:
            await clearLocalSession()
        }
        isValidating = false
        WidgetCenter.shared.reloadAllTimelines()
        logger.info("restore session finished result=\(String(describing: result), privacy: .public) authenticated=\(self.isAuthenticated, privacy: .public) elapsed_ms=\(Int(Date().timeIntervalSince(startedAt) * 1000), privacy: .public)")
    }

    /// Stores a freshly minted session token and enters the app. Hosted
    /// handoff and self-host password sign-in both end here.
    func finishSignIn(token: String, expectedGeneration: String? = nil) async -> Bool {
        let capturedServerURL = serverURL
        let generation = expectedGeneration ?? SharedAuthStore.authGeneration(for: capturedServerURL)
        guard URL(string: capturedServerURL) != nil else {
            authError = "Invalid server URL"
            return false
        }
        guard serverURL == capturedServerURL,
              SharedAuthStore.isAuthGenerationCurrent(generation, for: capturedServerURL) else {
            return false
        }
        guard SharedAuthStore.saveSessionToken(token, for: capturedServerURL, expectedGeneration: generation) else {
            authError = "Signed in, but failed to store the session"
            isAuthenticated = false
            hasLocalSessionCandidate = false
            isValidating = false
            return false
        }
        SharedAuthStore.saveServerURL(capturedServerURL)
        authError = nil
        isAuthenticated = true
        hasLocalSessionCandidate = true
        isValidating = false
        await syncStoredAPNSTokenIfPossible()
        WidgetCenter.shared.reloadAllTimelines()
        return true
    }

    func prepareServerForHostedLogin(_ url: String) async {
        let trimmed = url.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            return
        }
        let previousURL = serverURL
        if previousURL != trimmed, !previousURL.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            SharedAuthStore.advanceAuthGeneration(for: previousURL)
        }
        serverURL = trimmed
        SharedAuthStore.advanceAuthGeneration(for: trimmed)
        KeychainHelper.saveServerURL(trimmed)
        isAuthenticated = false
        hasLocalSessionCandidate = false
        authError = nil

        if previousURL != trimmed, !previousURL.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            TimelineCacheStore.clear(serverURL: previousURL)
            TranscriptSnapshotStore.shared.clear(serverURL: previousURL)
            PushNotificationStore.clearAPNSDeviceSyncState()
            SharedAuthStore.clearSessionToken(for: previousURL)
            KeychainHelper.deleteAuthToken()
        }
    }

    func exchangeHostedHandoffCode(
        _ code: String,
        handoffVerifier: String,
        codeVerifier: String
    ) async -> Bool {
        let capturedServerURL = serverURL
        let generation = SharedAuthStore.authGeneration(for: capturedServerURL)
        let trimmedCode = code.trimmingCharacters(in: .whitespacesAndNewlines)
        let trimmedState = handoffVerifier.trimmingCharacters(in: .whitespacesAndNewlines)
        let trimmedVerifier = codeVerifier.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmedCode.isEmpty else {
            authError = "Hosted sign-in returned without a handoff code"
            return false
        }
        guard !trimmedState.isEmpty else {
            authError = "Hosted sign-in returned without a handoff state"
            return false
        }
        guard !trimmedVerifier.isEmpty else {
            authError = "Hosted sign-in returned without a code verifier"
            return false
        }
        guard let url = URL(string: "\(capturedServerURL)/api/auth/accept-native-handoff") else {
            authError = "Invalid server URL"
            return false
        }

        var request = URLRequest(url: url)
        request.httpMethod = "POST"
        request.addValue("application/json", forHTTPHeaderField: "Content-Type")
        request.timeoutInterval = 10

        do {
            request.httpBody = try JSONSerialization.data(
                withJSONObject: [
                    "code": trimmedCode,
                    "tenant_state": trimmedState,
                    "code_verifier": trimmedVerifier
                ]
            )
            let (data, response) = try await URLSession.shared.data(for: request)
            guard serverURL == capturedServerURL,
                  SharedAuthStore.isAuthGenerationCurrent(generation, for: capturedServerURL) else {
                return false
            }
            guard let httpResponse = response as? HTTPURLResponse, httpResponse.statusCode == 200 else {
                authError = Self.apiErrorMessage(from: data) ?? "Hosted sign-in failed"
                return false
            }
            guard let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
                  let token = json["token"] as? String,
                  !token.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
                authError = "Hosted sign-in returned no session token"
                return false
            }
            return await finishSignIn(token: token, expectedGeneration: generation)
        } catch {
            guard serverURL == capturedServerURL,
                  SharedAuthStore.isAuthGenerationCurrent(generation, for: capturedServerURL) else {
                return false
            }
            authError = "Network error: \(error.localizedDescription)"
            return false
        }
    }

    func clearAuthError() {
        authError = nil
    }

    func handleExpiredSession() {
        Task {
            await clearLocalSession()
            isValidating = false
            WidgetCenter.shared.reloadAllTimelines()
        }
    }

    func resetForUITests() async {
        let previousURL = serverURL

        serverURL = ""
        isAuthenticated = false
        hasLocalSessionCandidate = false
        isValidating = false
        authError = nil
        hostedAuthAttemptURL = nil

        if !previousURL.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            SharedAuthStore.clearSessionToken(for: previousURL)
        }

        KeychainHelper.deleteAuthToken()
        KeychainHelper.deleteServerURL()
        PushNotificationStore.clearAPNSDeviceSyncState()
        TimelineCacheStore.clear()
        TranscriptSnapshotStore.shared.clearAll()
        ReadingMemoryStore.shared.forgetAll()
        WidgetCenter.shared.reloadAllTimelines()
    }

    func recordHostedAuthAttempt(_ url: URL) {
        hostedAuthAttemptURL = url.absoluteString
    }

    /// Whether the user opted into plain http to the current server, a LAN
    /// address (see `PlaintextHTTP`). Stored with the address.
    var allowsInsecureHTTP: Bool {
        SharedAuthStore.hasInsecureHTTPOptIn(for: serverURL)
    }

    func setServer(_ url: String, allowInsecureHTTP: Bool = false) {
        let trimmed = url.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            return
        }

        let previousURL = serverURL
        if previousURL != trimmed {
            SharedAuthStore.advanceAuthGeneration(for: previousURL)
        }
        serverURL = trimmed
        SharedAuthStore.advanceAuthGeneration(for: trimmed)
        KeychainHelper.saveServerURL(trimmed)
        SharedAuthStore.saveInsecureHTTPOptIn(for: allowInsecureHTTP ? trimmed : nil)
        isAuthenticated = false
        hasLocalSessionCandidate = false
        authError = nil

        Task {
            if previousURL != trimmed {
                TimelineCacheStore.clear(serverURL: previousURL)
                TranscriptSnapshotStore.shared.clear(serverURL: previousURL)
                PushNotificationStore.clearAPNSDeviceSyncState()
                SharedAuthStore.clearSessionToken(for: previousURL)
                KeychainHelper.deleteAuthToken()
            }
            await restoreSession()
        }
    }

    func signOut() {
        Task {
            await signOutLocallyAndRemotely()
        }
    }

    func ensurePushRegistrationIfPossible() async {
        guard isAuthenticated else {
            return
        }
        let granted = await PushNotificationStore.ensureAuthorizedAndRegister()
        guard granted else {
            return
        }
        await syncStoredAPNSTokenIfPossible()
    }

    func syncStoredAPNSTokenIfPossible() async {
        let startedAt = Date()
        guard isAuthenticated, let api = LonghouseAPI(host: serverURL) else {
            return
        }
        guard let deviceToken = PushNotificationStore.storedDeviceToken() else {
            return
        }
        let signature = PushNotificationStore.apnsDeviceRegistrationSignature(
            serverURL: serverURL,
            deviceToken: deviceToken,
            pushEnvironment: PushNotificationStore.pushEnvironment,
            appBuildId: PushNotificationStore.currentAppBuildID,
            platform: "ios"
        )
        guard apnsSyncInFlightSignature != signature else {
            logger.debug("apns sync skipped reason=in_flight")
            return
        }
        guard PushNotificationStore.shouldSyncAPNSDevice(signature: signature) else {
            logger.debug("apns sync skipped reason=fresh")
            return
        }
        apnsSyncInFlightSignature = signature
        defer {
            if apnsSyncInFlightSignature == signature {
                apnsSyncInFlightSignature = nil
            }
        }
        do {
            try await api.registerAPNSDevice(
                deviceToken: deviceToken,
                pushEnvironment: PushNotificationStore.pushEnvironment,
                appBuildId: PushNotificationStore.currentAppBuildID
            )
            PushNotificationStore.markAPNSDeviceSynced(signature: signature)
            logger.debug("apns sync finished elapsed_ms=\(Int(Date().timeIntervalSince(startedAt) * 1000), privacy: .public)")
        } catch LonghouseAPIError.notAuthenticated {
            return
        } catch {
            logger.error("apns sync failed elapsed_ms=\(Int(Date().timeIntervalSince(startedAt) * 1000), privacy: .public) error=\(error.localizedDescription, privacy: .public)")
        }
    }

    private enum SessionRestoreResult: Equatable {
        case authenticated
        case unauthenticated
        case indeterminate
    }

    /// Asks the server whether the stored token is still signed in. Only a
    /// definite answer signs out: `authenticated:false` or a 401. A network
    /// error or a 5xx leaves the token alone.
    private func checkSessionStatus(serverURL: String, token: String) async -> SessionRestoreResult {
        guard let url = URL(string: "\(serverURL)/api/auth/status") else {
            return .unauthenticated
        }
        var request = URLRequest(url: url)
        request.timeoutInterval = 8
        request.httpShouldHandleCookies = false
        request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
        do {
            let (data, response) = try await URLSession.shared.data(for: request)
            guard let statusCode = (response as? HTTPURLResponse)?.statusCode else {
                return .indeterminate
            }
            if statusCode == 401 { return .unauthenticated }
            guard statusCode == 200,
                  let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
                  let authenticated = json["authenticated"] as? Bool else {
                return .indeterminate
            }
            return authenticated ? .authenticated : .unauthenticated
        } catch {
            logger.info("auth status check unreachable error=\(error.localizedDescription, privacy: .public)")
            return .indeterminate
        }
    }

    /// Best-effort server logout. The local token is cleared first and
    /// regardless of what the server says.
    private func signOutLocallyAndRemotely() async {
        let capturedServerURL = serverURL
        let authorizationHeader = SharedAuthStore.authorizationHeader(for: capturedServerURL)
        await clearLocalSession()
        if let authorizationHeader, let url = URL(string: "\(capturedServerURL)/api/auth/logout") {
            var request = URLRequest(url: url)
            request.httpMethod = "POST"
            request.timeoutInterval = 5
            request.httpShouldHandleCookies = false
            request.setValue(authorizationHeader, forHTTPHeaderField: "Authorization")
            do {
                _ = try await URLSession.shared.data(for: request)
            } catch {
                logger.error("signout request failed error=\(error.localizedDescription, privacy: .public)")
            }
        }
        isValidating = false
        WidgetCenter.shared.reloadAllTimelines()
    }

    private func clearLocalSession() async {
        let capturedServerURL = serverURL
        SharedAuthStore.advanceAuthGeneration(for: capturedServerURL)
        SharedAuthStore.clearSessionToken(for: capturedServerURL)
        WidgetSessionSnapshotStore.clear()
        WidgetCenter.shared.reloadAllTimelines()
        TimelineCacheStore.clear(serverURL: capturedServerURL)
        TranscriptSnapshotStore.shared.clear(serverURL: capturedServerURL)
        PushNotificationStore.clearAPNSDeviceSyncState()
        KeychainHelper.deleteAuthToken()
        isAuthenticated = false
        hasLocalSessionCandidate = false
    }

    private static func apiErrorMessage(from data: Data) -> String? {
        guard !data.isEmpty else {
            return nil
        }

        if let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
           let detail = json["detail"] as? String,
           !detail.isEmpty {
            return detail
        }

        if let body = String(data: data, encoding: .utf8)?
            .trimmingCharacters(in: .whitespacesAndNewlines),
           !body.isEmpty {
            return body
        }

        return nil
    }
}

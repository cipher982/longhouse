import SwiftUI

struct ContentView: View {
    @EnvironmentObject var appState: AppState
#if DEBUG
    @ObservedObject private var fixtureChannel = UITestFixtureChannel.shared
#endif

    var body: some View {
#if DEBUG
        Group {
            if fixtureChannel.isSwitching {
                Color.clear.onAppear {
                    DispatchQueue.main.async { fixtureChannel.finishSwitch() }
                }
            } else {
                root
            }
        }
            // A UI test's fixture command (UITestFixtureChannel) rebuilds everything below.
            .id(fixtureChannel.generation)
            .overlay(alignment: .topTrailing) {
                if UITestHooks.fixtureChannelDirectory != nil {
                    UITestFixtureReadyMarker(token: fixtureChannel.token)
                        .id(fixtureChannel.generation)
                }
            }
            .task { fixtureChannel.startIfRequested() }
#else
        root
#endif
    }

    private var root: some View {
        Group {
#if DEBUG
            if UITestHooks.shouldUseMachinesFixture {
                MachinesUITestFixtureView()
            } else if UITestHooks.shouldUseLaunchSessionFixture {
                LaunchSessionUITestFixtureView()
            } else if UITestHooks.shouldUseInboxGalleryFixture {
                InboxGalleryUITestFixtureView()
            } else if UITestHooks.shouldUseTimelineOpenFixture {
                TimelineOpenUITestFixtureView()
            } else if let fixtureName = UITestHooks.chatFixtureName {
                ChatUITestFixtureView(fixtureName: fixtureName)
            } else {
                normalContent
            }
#else
            normalContent
#endif
        }
    }

    @ViewBuilder
    private var normalContent: some View {
        if appState.shouldShowAuthenticatedShell {
            TimelineView()
        } else if appState.isValidating {
            LoadingScreen()
        } else {
            LoginView()
                .overlay(alignment: .topTrailing) {
                    ServerConfigButton()
                }
        }
    }
}

private struct LoadingScreen: View {
    var body: some View {
        ZStack {
            Ember.uiHex(0x0B0908).ignoresSafeArea()
            VStack(spacing: 18) {
                Image("LonghouseMascot")
                    .resizable()
                    .scaledToFit()
                    .frame(width: 56, height: 56)
                    .opacity(0.9)
                    .accessibilityHidden(true)
                ProgressView()
                    .tint(LoginInk.gold)
            }
        }
    }
}

private struct ServerConfigButton: View {
    @State private var showingSheet = false

    var body: some View {
        Button {
            showingSheet = true
        } label: {
            Image(systemName: "server.rack")
                .font(.system(size: 14, weight: .medium))
                .foregroundStyle(LoginInk.clay)
                .padding(10)
                .background(LoginInk.gold.opacity(0.10), in: Circle())
        }
        .accessibilityIdentifier("login.serverConfig")
        .padding(.trailing, 8)
        .padding(.top, 4)
        .sheet(isPresented: $showingSheet) {
            ServerConfigSheet()
        }
    }
}

struct ServerConfigSheet: View {
    @EnvironmentObject var appState: AppState
    @Environment(\.dismiss) private var dismiss
    @State private var urlText = ""
    @State private var allowInsecureHTTP = false
    /// The address the switch was turned on for. The opt-in covers that address
    /// only, so editing the URL to another one turns the switch off again.
    @State private var optInAddress: String?
    @State private var widgetProbeResult: WidgetLoadResult?
    @State private var isRunningWidgetProbe = false
    /// The verdict for the typed address once a .ts.net name in it was looked up.
    @State private var resolvedTransport: (address: String, outcome: PlaintextHTTP.Outcome)?

    /// Plain http to a LAN address is the one case the user can opt into. A
    /// .ts.net name that resolves outside the tailnet counts as LAN.
    private var offersInsecureHTTPOptIn: Bool {
        let outcome = resolvedTransport.flatMap { $0.address == urlText ? $0.outcome : nil }
            ?? PlaintextHTTP.check(urlText, allowInsecureHTTP: false)
        return outcome == .refusedLAN
    }

    /// Saved only when the switch is on and was turned on for this very address.
    private func optsIntoInsecureHTTP(for address: String) -> Bool {
        guard offersInsecureHTTPOptIn, allowInsecureHTTP, let optInAddress else { return false }
        return SharedAuthStore.isSameServerAddress(optInAddress, address)
    }

    var body: some View {
        NavigationStack {
            Form {
                Section("Longhouse Server") {
                    TextField("https://your-instance.longhouse.ai", text: $urlText)
                        .textContentType(.URL)
                        .autocorrectionDisabled()
                        .textInputAutocapitalization(.never)
                        .keyboardType(.URL)
                }
                .listRowBackground(Ember.card)
                Section {
                    Text("Enter the URL of your Longhouse instance. Plain http works over Tailscale (a 100.x address or a .ts.net name); anything else needs https.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                .listRowBackground(Ember.card)
                if offersInsecureHTTPOptIn {
                    Section {
                        Toggle("Allow plain http on my local network", isOn: $allowInsecureHTTP)
                            .accessibilityIdentifier("server.allowInsecureHTTP")
                    } footer: {
                        Text("Your password and everything this app sends to this address cross the network unencrypted. Turn it on only for a network you trust.")
                    }
                    .listRowBackground(Ember.card)
                }
#if DEBUG
                widgetDebugSection
#endif
            }
            .emberListGround()
            .navigationTitle("Server")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { dismiss() }
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Save") {
                        let trimmed = urlText.trimmingCharacters(in: .whitespacesAndNewlines)
                        if !trimmed.isEmpty {
                            appState.setServer(trimmed, allowInsecureHTTP: optsIntoInsecureHTTP(for: trimmed))
                        }
                        dismiss()
                    }
                }
            }
            .onAppear {
                urlText = appState.serverURL
                allowInsecureHTTP = appState.allowsInsecureHTTP
                optInAddress = allowInsecureHTTP ? urlText : nil
            }
            .task(id: urlText) {
                // Look the typed name up once typing pauses, off the main thread.
                let address = urlText
                try? await Task.sleep(for: .milliseconds(400))
                guard !Task.isCancelled else { return }
                let outcome = await PlaintextHTTP.checkResolving(address, allowInsecureHTTP: false)
                guard !Task.isCancelled else { return }
                resolvedTransport = (address, outcome)
            }
            .onChange(of: allowInsecureHTTP) { _, isOn in
                optInAddress = isOn ? urlText : nil
            }
            .onChange(of: urlText) { _, newValue in
                if allowInsecureHTTP, let optInAddress, !SharedAuthStore.isSameServerAddress(newValue, optInAddress) {
                    allowInsecureHTTP = false
                }
            }
        }
        .presentationDetents([.medium, .large])
    }

#if DEBUG
    @ViewBuilder
    private var widgetDebugSection: some View {
        let debugState = SharedAuthStore.debugState(for: appState.serverURL)

        Section("Widget Debug") {
            LabeledContent("App Group", value: debugState.appGroupAvailable ? "available" : "missing")
            if let containerPath = debugState.containerPath {
                Text(containerPath)
                    .font(.caption2)
                    .textSelection(.enabled)
            }
            LabeledContent("Shared Server", value: debugState.serverURL ?? "none")
            LabeledContent("Shared Cookies", value: "\(debugState.cookieCount)")
            if !debugState.cookieNames.isEmpty {
                Text(debugState.cookieNames.joined(separator: ", "))
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }

            Button {
                Task {
                    isRunningWidgetProbe = true
                    widgetProbeResult = await WidgetSessionLoader.load()
                    isRunningWidgetProbe = false
                }
            } label: {
                if isRunningWidgetProbe {
                    ProgressView()
                } else {
                    Text("Run Widget Probe")
                }
            }

            if let widgetProbeResult {
                Text(widgetProbeResult.statusTitle ?? (widgetProbeResult.isSignedIn ? "Signed in" : "Unavailable"))
                    .font(.subheadline.weight(.medium))
                if let message = widgetProbeResult.statusMessage {
                    Text(message)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                LabeledContent("Probe Cookies", value: "\(widgetProbeResult.debugState.cookieCount)")
            }
        }
        .listRowBackground(Ember.card)
    }
#endif
}

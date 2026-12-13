import OSLog
import SwiftUI

enum WorkspaceSelectionSource: Equatable {
    case implicitDefault
    case explicitUserChoice
}


struct ConsoleLaunchSelection: Sendable {
    let sessionId: String
    let deviceId: String
    let provider: String
    let cwd: String
}
struct WorkspaceSelectionResolution: Equatable {
    let path: String
    let source: WorkspaceSelectionSource
}

func resolveFreshWorkspaceSelection(
    currentPath: String,
    source: WorkspaceSelectionSource,
    suggestions: [WorkspaceSuggestion]
) -> WorkspaceSelectionResolution {
    let normalized = currentPath.trimmingCharacters(in: .whitespacesAndNewlines)
    if source == .explicitUserChoice, normalized.starts(with: "/") {
        return WorkspaceSelectionResolution(path: normalized, source: .explicitUserChoice)
    }
    return WorkspaceSelectionResolution(
        path: suggestions.first?.path ?? "",
        source: .implicitDefault
    )
}

@MainActor
struct LaunchSessionSheet: View {
    @EnvironmentObject private var appState: AppState
    @Environment(\.dismiss) private var dismiss
    let onLaunched: (String) -> Void
    let onLaunchSelection: ((ConsoleLaunchSelection) -> Void)?
    private let previewMachines: [MachineDirectoryEntry]?
    private let previewWorkspaces: [WorkspaceSuggestion]?
    private let previewModelChoices: MachineModelsResponse?
    private let preselectedDeviceId: String?
    @State private var machines: [MachineDirectoryEntry]
    @State private var loadError: String?
    @State private var loading = false
    @State private var submitting = false
    @State private var submitError: String?

    @State private var selectedDeviceId: String = ""
    @State private var selectedProvider: String = ""
    // The agent last picked by hand. A machine that cannot run it falls back
    // to its own default, and the next machine that can gets it back.
    @State private var preferredProvider: String = ""
    @State private var selectedModel: String?
    @State private var selectedEffort: String?
    @ObservedObject private var modelCatalogs = MachineModelCatalogStore.shared
    @State private var workspaces: [WorkspaceSuggestion]
    @State private var loadingWorkspaces = false
    @State private var workspaceError: String?
    @State private var workspaceSelectionSource: WorkspaceSelectionSource = .implicitDefault
    @State private var cwd: String = ""
    @State private var displayName: String = ""
    @State private var sessionId = UUID().uuidString
    @State private var threadId = UUID().uuidString
    @State private var launchIdentityKey: String?
    private let logger = Logger(subsystem: "ai.longhouse.ios", category: "LaunchSession")
    init(
        previewMachines: [MachineDirectoryEntry]? = nil,
        previewWorkspaces: [WorkspaceSuggestion]? = nil,
        previewModelChoices: MachineModelsResponse? = nil,
        preselectedDeviceId: String? = nil,
        onLaunchSelection: ((ConsoleLaunchSelection) -> Void)? = nil,
        onLaunched: @escaping (String) -> Void
    ) {
        self.previewMachines = previewMachines
        self.previewWorkspaces = previewWorkspaces
        self.previewModelChoices = previewModelChoices
        self.preselectedDeviceId = preselectedDeviceId
        self.onLaunchSelection = onLaunchSelection
        self.onLaunched = onLaunched
        _machines = State(initialValue: previewMachines ?? [])
        _selectedModel = State(initialValue: previewModelChoices?.launchStartModel)
        _workspaces = State(initialValue: previewWorkspaces ?? [])
        if let selected = preselectedDeviceId,
           let machine = previewMachines?.first(where: { $0.deviceId == selected }) {
            _selectedDeviceId = State(initialValue: machine.deviceId)
            _selectedProvider = State(initialValue: machine.defaultProvider ?? "")
        } else if let first = previewMachines?.first(where: { Self.canStartInteractiveSession($0) }) {
            let provider = first.defaultProvider ?? ""
            _selectedDeviceId = State(initialValue: first.deviceId)
            _selectedProvider = State(initialValue: provider)
        } else if let first = previewMachines?.first {
            _selectedDeviceId = State(initialValue: first.deviceId)
        } else if let preselectedDeviceId {
            _selectedDeviceId = State(initialValue: preselectedDeviceId)
        }
        if let firstPath = previewWorkspaces?.first?.path {
            _cwd = State(initialValue: firstPath)
        }
    }

    private var selectedMachine: MachineDirectoryEntry? {
        machines.first { $0.deviceId == selectedDeviceId }
    }

    private var launchableMachines: [MachineDirectoryEntry] {
        machines.filter(Self.canStartInteractiveSession)
    }

    private var unavailableMachines: [MachineDirectoryEntry] {
        machines.filter { !Self.canStartInteractiveSession($0) }
    }

    private var normalizedCwd: String {
        cwd.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private var normalizedModel: String? {
        guard let selectedModel else { return nil }
        let value = selectedModel.trimmingCharacters(in: .whitespacesAndNewlines)
        return value.isEmpty ? nil : value
    }

    private var normalizedEffort: String? {
        guard let selectedEffort else { return nil }
        let value = selectedEffort.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return value.isEmpty ? nil : value
    }

    private var effectiveLaunchEffort: String? {
        let activeRow = modelChoices.matchingRow(for: normalizedModel)
            ?? (normalizedModel == nil ? ModelEffortStyle.defaultMatchingRow(in: modelChoices) : nil)
        if let variants = activeRow?.effortVariants, !variants.isEmpty {
            return nil
        }
        guard let effort = normalizedEffort else { return nil }
        let allowed = ModelEffortStyle.availableEfforts(for: normalizedModel, in: modelChoices)
        if !allowed.isEmpty && !allowed.contains(effort) {
            return nil
        }
        return effort
    }

    /// This machine's catalog, from memory or disk at once; the network only
    /// revalidates it. Switching agents reads the same catalog.
    private var modelEntry: MachineModelCatalogStore.Entry {
        modelCatalogs.entry(serverURL: appState.serverURL, deviceId: selectedDeviceId)
    }

    private var modelChoices: MachineModelsResponse {
        if let previewModelChoices { return previewModelChoices }
        return modelEntry.catalog?.choices(for: selectedProvider) ?? .empty
    }

    // "Default" only when the machine named the model its CLI would run; a
    // default the reader cannot see is never the starting choice.
    private var selectedModelDisplay: ModelChipDisplay {
        ModelChipDisplay.resolve(
            model: normalizedModel,
            effort: normalizedEffort,
            choices: modelChoices,
            noModelTitle: modelEntry.loading ? "Loading models…" : "Choose a model"
        )
    }

    private var selectedModelSubtitle: String {
        if selectedModelDisplay.isUnlisted { return "Not on this machine's list" }
        var parts = ["Model"]
        if let route = selectedModelDisplay.route, !route.isEmpty {
            parts.append(route)
        }
        if normalizedModel != nil {
            parts.append("set for this session")
        }
        return parts.joined(separator: " · ")
    }

    private func applyLaunchEffort(_ level: String?) {
        guard let level else {
            selectedEffort = nil
            submitError = nil
            return
        }
        let resolved = ModelEffortStyle.resolveEffortSwitch(
            pickedEffort: level,
            selectedModel: normalizedModel,
            choices: modelChoices
        )
        if resolved.didChangeModel {
            selectedModel = resolved.model
            selectedEffort = nil
        } else {
            selectedEffort = resolved.effort
        }
        submitError = nil
    }

    /// A new session starts on the machine's default when it named one, else
    /// on the model last run. A model already picked stays.
    private func applyStartModelIfUnset() {
        guard normalizedModel == nil, let start = modelChoices.launchStartModel else { return }
        selectedModel = start
    }

    private var availableProviders: [String] {
        selectedMachine?.consoleLaunchProviders ?? []
    }

    private var canSubmit: Bool {
        !submitting
            && (selectedMachine?.isLaunchable ?? false)
            && !selectedProvider.isEmpty
            && normalizedCwd.starts(with: "/")
            && availableProviders.contains(selectedProvider)
    }

    private var usesPreviewData: Bool {
        previewMachines != nil
    }

    private var selectedWorkspaceTitle: String {
        if let workspace = workspaces.first(where: { $0.path == normalizedCwd }) {
            return workspace.label
        }
        guard !normalizedCwd.isEmpty else { return loadingWorkspaces ? "Loading workspaces…" : "Choose a workspace" }
        return LonghouseAPI.compactWorkspacePath(normalizedCwd)
    }

    private var selectedWorkspaceSubtitle: String {
        guard let gitLabel = workspaces.first(where: { $0.path == normalizedCwd })?.gitLabel else { return "Workspace" }
        return "Workspace · \(gitLabel)"
    }

    var body: some View {
        NavigationStack {
            Group {
                if loading {
                    ProgressView("Loading machines...")
                } else if let loadError {
                    errorView(loadError)
                } else if machines.isEmpty {
                    emptyView
                } else if launchableMachines.isEmpty && !machines.contains(where: Self.needsProviderSignIn) {
                    MachineSelectionView(
                        machines: machines,
                        selectedDeviceId: selectedDeviceId,
                        onSelect: selectMachine
                    )
                } else {
                    formView
                }
            }
            .navigationTitle("New Session")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .topBarLeading) {
                    Button("Cancel") { dismiss() }
                }
            }
        }
        .task { await loadMachines() }
        .task(id: selectedDeviceId) {
            await loadWorkspaceSuggestions(for: selectedDeviceId)
        }
        // One catalog per machine: switching agents never asks the server.
        .task(id: selectedDeviceId) {
            applyStartModelIfUnset()
            guard !usesPreviewData, !selectedDeviceId.isEmpty else { return }
            await modelCatalogs.refresh(serverURL: appState.serverURL, deviceId: selectedDeviceId)
            applyStartModelIfUnset()
        }
        .onChange(of: selectedProvider) { _, _ in applyStartModelIfUnset() }
    }

    private var formView: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 22) {
                launchSectionTitle("Machine")
                LaunchCard {
                    NavigationLink {
                        MachineSelectionView(
                            machines: machines,
                            selectedDeviceId: selectedDeviceId,
                            onSelect: selectMachine
                        )
                    } label: {
                        LaunchSummaryRow(
                            title: selectedMachine?.machineName ?? "Choose a machine",
                            subtitle: selectedMachine.map { machine in
                                let status = machineStatus(machine: machine)
                                return [status.text, status.detail].compactMap { $0 }.joined(separator: " · ")
                            },
                            status: selectedMachine.map(machineStatusStyle),
                            showsChevron: true
                        )
                    }
                    .buttonStyle(.plain)
                    .accessibilityIdentifier("launch-machine-picker")
                }

                launchSectionTitle("Session")
                LaunchCard {
                    if availableProviders.count > 1 {
                        NavigationLink {
                            ProviderSelectionView(
                                providers: availableProviders,
                                selectedProvider: selectedProvider,
                                displayName: providerDisplayName
                            ) { provider in
                                preferredProvider = provider
                                selectedProvider = provider
                                selectedModel = nil
                                selectedEffort = nil
                                submitError = nil
                            }
                        } label: {
                            LaunchSummaryRow(
                                title: providerDisplayName(selectedProvider),
                                subtitle: "Coding agent",
                                showsChevron: true
                            )
                        }
                        .buttonStyle(.plain)
                        .accessibilityIdentifier("launch-provider-picker")
                    } else {
                        LaunchSummaryRow(
                            title: providerDisplayName(selectedProvider),
                            subtitle: "Coding agent"
                        )
                    }

                    // Signed-out or missing providers are never offered, but a
                    // user who expected Claude here needs to know why it is not.
                    ForEach(selectedMachine?.launch.unavailableProviders ?? [], id: \.provider) { item in
                        ProviderSignInRow(
                            deviceId: selectedDeviceId,
                            machineName: selectedMachine?.machineName ?? selectedDeviceId,
                            item: item,
                            displayName: providerDisplayName(item.provider),
                            canRelay: item.reason == "not_authenticated"
                                && (selectedMachine?.supports.contains("\(item.provider).sign_in") ?? false),
                            makeAPI: { LonghouseAPI(host: appState.serverURL) },
                            refreshMachines: refreshMachinesQuietly
                        )
                    }

                    NavigationLink {
                        ModelPickerView(
                            choices: modelChoices,
                            selectedModel: normalizedModel,
                            selectedEffort: normalizedEffort,
                            providerName: providerDisplayName(selectedProvider),
                            currentDeviceId: selectedDeviceId,
                            machineNamesByDeviceId: Dictionary(
                                machines.map { ($0.deviceId, $0.machineName) },
                                uniquingKeysWith: { first, _ in first }
                            ),
                            allowsDefault: false,
                            loading: modelEntry.loading,
                            failed: modelEntry.failed,
                            onSelect: { model in
                                selectedModel = model
                                submitError = nil
                            },
                            onSelectWithEffort: { model, effort in
                                selectedModel = model
                                selectedEffort = effort
                                submitError = nil
                            }
                        )
                    } label: {
                        LaunchSummaryRow(
                            title: selectedModelDisplay.title,
                            // The provider row directly above already says
                            // "Coding agent", so "Coding model" here read as a
                            // near-duplicate label rather than as an answer.
                            subtitle: selectedModelSubtitle,
                            status: selectedModelDisplay.isUnlisted ? .warning : nil,
                            showsChevron: true
                        )
                    }
                    .buttonStyle(.plain)
                    .accessibilityIdentifier("launch-model-picker")

                    if !selectedModelDisplay.efforts.isEmpty {
                        Divider().padding(.leading, 16)

                        Menu {
                            if !selectedModelDisplay.isVariantEffort {
                                Button {
                                    applyLaunchEffort(nil)
                                } label: {
                                    if normalizedEffort == nil {
                                        Label("Default", systemImage: "checkmark")
                                    } else {
                                        Text("Default")
                                    }
                                }
                                Divider()
                            }
                            ForEach(selectedModelDisplay.efforts, id: \.self) { level in
                                let isSelected = selectedModelDisplay.isVariantEffort
                                    ? selectedModelDisplay.effort == level
                                    : (normalizedEffort != nil && selectedModelDisplay.effort == level)
                                Button {
                                    applyLaunchEffort(level)
                                } label: {
                                    if isSelected {
                                        Label(ModelEffortStyle.formatLabel(level), systemImage: "checkmark")
                                    } else {
                                        Text(ModelEffortStyle.formatLabel(level))
                                    }
                                }
                            }
                        } label: {
                            HStack(spacing: 12) {
                                VStack(alignment: .leading, spacing: 3) {
                                    HStack(spacing: 6) {
                                        EffortSignalBars(effort: selectedModelDisplay.effort)
                                        Text(selectedModelDisplay.effort.map(ModelEffortStyle.formatLabel) ?? "Default")
                                            .font(.body)
                                            .foregroundStyle(Ember.text)
                                    }
                                    Text("Reasoning")
                                        .font(.subheadline)
                                        .foregroundStyle(Ember.textSecondary)
                                }
                                Spacer(minLength: 12)
                                Image(systemName: "chevron.up.chevron.down")
                                    .font(.footnote.weight(.semibold))
                                    .foregroundStyle(Ember.textMuted)
                                    .accessibilityHidden(true)
                            }
                            .frame(minHeight: 48)
                            .padding(.horizontal, 16)
                            .padding(.vertical, 9)
                            .contentShape(Rectangle())
                        }
                        .buttonStyle(.plain)
                        .accessibilityIdentifier("launch-effort-picker")
                    }

                    Divider().padding(.leading, 16)

                    NavigationLink {
                        WorkspaceSelectionView(
                            workspaces: workspaces,
                            selectedPath: normalizedCwd,
                            loading: loadingWorkspaces,
                            errorMessage: workspaceError
                        ) { path in
                            cwd = path
                            workspaceSelectionSource = .explicitUserChoice
                            submitError = nil
                            logger.info("workspace selection committed path=\(path, privacy: .public)")
                        }
                    } label: {
                        LaunchSummaryRow(
                            title: selectedWorkspaceTitle,
                            subtitle: selectedWorkspaceSubtitle,
                            showsChevron: true
                        )
                    }
                    .buttonStyle(.plain)
                    .accessibilityIdentifier("launch-workspace-picker")
                }

                LaunchCard {
                    DisclosureGroup("Advanced options") {
                        VStack(alignment: .leading, spacing: 14) {
                            TextField("Session name (optional)", text: $displayName)
                                .textInputAutocapitalization(.never)
                                .autocorrectionDisabled(true)
                        }
                        .padding(.top, 14)
                    }
                    .padding(16)
                    .tint(Ember.textSecondary)
                }

                if let submitError {
                    Text(submitError)
                        .font(.footnote)
                        .foregroundStyle(Ember.ember)
                }
            }
            .padding(.horizontal, 20)
            .padding(.top, 18)
            .padding(.bottom, 24)
        }
        .background(Ember.page)
        .safeAreaInset(edge: .bottom, spacing: 0) {
            Button {
                Task { await submit() }
            } label: {
                if submitting {
                    ProgressView().frame(maxWidth: .infinity)
                } else {
                    Text("Start session")
                        .fontWeight(.semibold)
                        .frame(maxWidth: .infinity)
                }
            }
            .buttonStyle(EmberPrimaryButtonStyle())
            .disabled(!canSubmit)
            .accessibilityIdentifier("launch-submit")
            .padding(.horizontal, 20)
            .padding(.vertical, 12)
            .background {
                Ember.page
                    .overlay(alignment: .top) { Ember.hairline.frame(height: 0.75) }
                    .ignoresSafeArea()
            }
        }
    }

    private var emptyView: some View {
        VStack(spacing: 12) {
            Image(systemName: "desktopcomputer")
                .font(.system(size: 42))
                .foregroundStyle(.secondary)
            Text("No enrolled machines yet.")
                .font(.headline)
            Text("Install Longhouse on a machine first: run `curl -fsSL https://get.longhouse.ai/install.sh | LONGHOUSE_URL='\(appState.serverURL)' bash` in its terminal.")
                .multilineTextAlignment(.center)
                .foregroundStyle(.secondary)
                .padding(.horizontal)
        }
    }

    private func errorView(_ message: String) -> some View {
        VStack(spacing: 12) {
            Image(systemName: "exclamationmark.triangle")
                .font(.system(size: 32))
                .foregroundStyle(Ember.ember)
            Text(message)
                .multilineTextAlignment(.center)
                .padding(.horizontal)
            Button("Retry") {
                Task { await loadMachines() }
            }
        }
    }

    private func loadMachines() async {
        if usesPreviewData {
            return
        }
        guard let api = LonghouseAPI(host: appState.serverURL) else {
            loadError = "Not authenticated."
            return
        }
        loading = true
        loadError = nil
        do {
            let result = try await api.listMachines()
            machines = result
            let selectedStillExists = result.contains { $0.deviceId == selectedDeviceId }
            if (selectedDeviceId.isEmpty || !selectedStillExists),
               let first = result.first(where: { Self.canStartInteractiveSession($0) })
                ?? result.first(where: Self.needsProviderSignIn)
                ?? result.first {
                selectedDeviceId = first.deviceId
                selectedProvider = first.defaultProvider ?? ""
                selectedModel = nil
                selectedEffort = nil
                cwd = ""
                workspaceSelectionSource = .implicitDefault
            } else if selectedProvider.isEmpty,
                      let selected = result.first(where: { $0.deviceId == selectedDeviceId }) {
                selectedProvider = selected.defaultProvider ?? selected.consoleLaunchProviders.first ?? ""
            }
            await loadWorkspaceSuggestions(for: selectedDeviceId)
        } catch {
            loadError = (error as? LocalizedError)?.errorDescription ?? "Could not load machines."
        }
        loading = false
    }

    private func selectMachine(_ machine: MachineDirectoryEntry) {
        selectedDeviceId = machine.deviceId
        let kept = [preferredProvider, selectedProvider].first {
            !$0.isEmpty && machine.consoleLaunchProviders.contains($0)
        }
        let nextProvider = kept ?? machine.defaultProvider ?? ""
        if nextProvider != selectedProvider {
            selectedProvider = nextProvider
            selectedModel = nil
        }
        selectedEffort = nil
        cwd = ""
        workspaceSelectionSource = .implicitDefault
        workspaceError = nil
        submitError = nil
    }

    private func loadWorkspaceSuggestions(for deviceId: String) async {
        guard !usesPreviewData, !deviceId.isEmpty, let api = LonghouseAPI(host: appState.serverURL) else {
            return
        }
        guard deviceId == selectedDeviceId else { return }
        guard Self.canStartInteractiveSession(machines.first(where: { $0.deviceId == deviceId })) else {
            workspaces = []
            cwd = ""
            workspaceSelectionSource = .implicitDefault
            workspaceError = nil
            return
        }
        let startedAt = Date()
        var cacheHit = false
        // Render cached workspaces instantly, then revalidate.
        if let cached = WorkspaceSuggestionsCacheStore.load(serverURL: appState.serverURL, deviceId: deviceId) {
            cacheHit = true
            workspaces = cached
            if workspaceSelectionSource == .implicitDefault, normalizedCwd.isEmpty, let first = cached.first?.path {
                cwd = first
            }
        }
        loadingWorkspaces = true
        defer {
            if deviceId == selectedDeviceId {
                loadingWorkspaces = false
            }
        }
        workspaceError = nil
        logger.info("workspace suggestions load started device=\(deviceId, privacy: .public) cache_hit=\(cacheHit, privacy: .public) cached_count=\(self.workspaces.count, privacy: .public)")
        do {
            let suggestions = try await api.workspaceSuggestions(deviceId: deviceId)
            guard !Task.isCancelled, deviceId == selectedDeviceId else { return }
            workspaces = suggestions
            let selection = resolveFreshWorkspaceSelection(
                currentPath: normalizedCwd,
                source: workspaceSelectionSource,
                suggestions: suggestions
            )
            cwd = selection.path
            workspaceSelectionSource = selection.source
            WorkspaceSuggestionsCacheStore.save(workspaces: suggestions, serverURL: appState.serverURL, deviceId: deviceId)
            logger.info("workspace suggestions load finished device=\(deviceId, privacy: .public) count=\(suggestions.count, privacy: .public) elapsed_ms=\(Int(Date().timeIntervalSince(startedAt) * 1000), privacy: .public)")
        } catch {
            if Task.isCancelled || (error as? URLError)?.code == .cancelled {
                return
            }
            guard deviceId == selectedDeviceId else { return }
            if workspaces.isEmpty {
                workspaceError = "Recent workspaces unavailable."
            }
            logger.error("workspace suggestions load failed device=\(deviceId, privacy: .public) elapsed_ms=\(Int(Date().timeIntervalSince(startedAt) * 1000), privacy: .public) error=\(error.localizedDescription, privacy: .public)")
        }
    }
    private func submit() async {
        guard canSubmit, let api = LonghouseAPI(host: appState.serverURL) else { return }
        submitting = true
        submitError = nil
        defer { submitting = false }
        let identityKey = [
            selectedDeviceId,
            selectedProvider,
            normalizedCwd,
            normalizedModel ?? "",
            effectiveLaunchEffort ?? "",
        ].joined(separator: "\u{1F}")
        let requestSessionID: String
        let requestThreadID: String
        if launchIdentityKey == identityKey {
            requestSessionID = sessionId
            requestThreadID = threadId
        } else {
            requestSessionID = UUID().uuidString
            requestThreadID = UUID().uuidString
            sessionId = requestSessionID
            threadId = requestThreadID
            launchIdentityKey = identityKey
        }
        let trimmedDisplayName = displayName.trimmingCharacters(in: .whitespacesAndNewlines)
        do {
            let response = try await api.createConsoleSession(
                deviceId: selectedDeviceId,
                provider: selectedProvider,
                cwd: normalizedCwd,
                model: normalizedModel,
                effort: effectiveLaunchEffort,
                displayName: trimmedDisplayName.isEmpty ? nil : trimmedDisplayName,
                sessionId: requestSessionID,
                threadId: requestThreadID
            )
            onLaunchSelection?(
                ConsoleLaunchSelection(
                    sessionId: response.sessionId,
                    deviceId: selectedDeviceId,
                    provider: selectedProvider,
                    cwd: normalizedCwd
                )
            )
            onLaunched(response.sessionId)
        } catch let LonghouseAPIError.structured(_, _, message) {
            submitError = message.isEmpty ? "Launch failed." : message
        } catch {
            submitError = (error as? LocalizedError)?.errorDescription ?? "Launch failed."
        }
    }

    private static func canStartInteractiveSession(_ machine: MachineDirectoryEntry?) -> Bool {
        machine?.isLaunchable ?? false
    }

    /// Online, and blocked only because its providers are signed out: the
    /// launch form stays reachable so the user can sign in from here.
    private static func needsProviderSignIn(_ machine: MachineDirectoryEntry) -> Bool {
        machine.launch.blockedBy == "providers_not_ready"
    }

    /// Re-read machines without the full-screen loading state, so an
    /// in-progress sign-in row stays on screen while the machine confirms.
    private func refreshMachinesQuietly() async {
        guard !usesPreviewData, let api = LonghouseAPI(host: appState.serverURL),
              let result = try? await api.listMachines() else { return }
        machines = result
        if let machine = selectedMachine, !machine.consoleLaunchProviders.contains(selectedProvider) {
            selectedProvider = machine.consoleLaunchProviders.contains(preferredProvider)
                ? preferredProvider
                : machine.defaultProvider ?? ""
            selectedModel = nil
            selectedEffort = nil
        }
    }

    private func machineStatusStyle(_ machine: MachineDirectoryEntry) -> LaunchStatusStyle {
        switch machineStatus(machine: machine).role {
        case .live, .idle: return .ready
        case .quiet, .off: return .offline
        case .attention: return .warning
        case .fault: return .repair
        }
    }

    @ViewBuilder
    private func launchSectionTitle(_ title: String) -> some View {
        EmberSectionHeader(title: title, count: nil, size: 20)
    }

    private func providerDisplayName(_ provider: String) -> String {
        ProviderBrands.displayName(provider)
    }

}

/// Persists the launch-picker workspace list so the sheet renders instantly
/// on open, then revalidates from the server. Mirrors ``TimelineCacheStore``
/// but is keyed per (serverURL, identity, deviceId) so switching machines
/// never shows another machine's paths.
enum WorkspaceSuggestionsCacheStore {
    private static let cacheKey = "longhouse.launch.workspaces.cache.v2"
    private static let version = 2
    private static let maxItems = 24
    private static let defaultMaxAge: TimeInterval = 24 * 60 * 60

    private struct Payload: Codable {
        let version: Int
        let serverURL: String
        let identity: String?
        let deviceId: String
        let savedAt: Date
        let workspaces: [WorkspaceSuggestion]
    }

    static func save(
        workspaces: [WorkspaceSuggestion],
        serverURL: String,
        deviceId: String,
        identity: String? = nil,
        defaults: UserDefaults = .standard,
        now: Date = Date()
    ) {
        let normalizedServer = normalize(serverURL)
        guard !normalizedServer.isEmpty, !deviceId.isEmpty, !workspaces.isEmpty else { return }
        let payload = Payload(
            version: version,
            serverURL: normalizedServer,
            identity: normalizedIdentity(identity),
            deviceId: deviceId,
            savedAt: now,
            workspaces: Array(workspaces.prefix(maxItems))
        )
        guard let data = try? JSONEncoder().encode(payload) else { return }
        defaults.set(data, forKey: cacheKey)
    }

    static func load(
        serverURL: String,
        deviceId: String,
        identity: String? = nil,
        defaults: UserDefaults = .standard,
        now: Date = Date(),
        maxAge: TimeInterval = defaultMaxAge
    ) -> [WorkspaceSuggestion]? {
        guard let data = defaults.data(forKey: cacheKey),
              let payload = try? JSONDecoder().decode(Payload.self, from: data) else {
            return nil
        }
        guard payload.version == version else { return nil }
        guard payload.serverURL == normalize(serverURL) else { return nil }
        guard payload.identity == normalizedIdentity(identity) else { return nil }
        guard payload.deviceId == deviceId else { return nil }
        guard now.timeIntervalSince(payload.savedAt) <= maxAge else { return nil }
        guard !payload.workspaces.isEmpty else { return nil }
        return payload.workspaces
    }

    private static func normalize(_ serverURL: String) -> String {
        var value = serverURL.trimmingCharacters(in: .whitespacesAndNewlines)
        while value.hasSuffix("/") {
            value.removeLast()
        }
        return value
    }

    private static func normalizedIdentity(_ identity: String?) -> String? {
        let value = identity?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        return value.isEmpty ? nil : value
    }
}

private func previewMachine(
    deviceId: String = "cinder",
    machineName: String = "cinder",
    online: Bool = true,
    controlChannelStatus: String? = "connected",
    providers: [String] = ["claude", "codex", "opencode"],
    launchBlockedBy: String? = nil,
    lastSeenAt: String? = nil,
    unavailableProviders: [MachineLaunchUnavailableProvider] = []
) -> MachineDirectoryEntry {
    let launchProviders = online
        ? providers.map { MachineLaunchProviderOption(provider: $0) }
        : []
    return MachineDirectoryEntry(
        deviceId: deviceId,
        machineName: machineName,
        online: online,
        controlChannelStatus: controlChannelStatus,
        supports: ["codex.turn_start", "codex.send", "claude.turn_start"],
        controlOperationsByProvider: ["codex": ["turn_start", "send"], "claude": ["turn_start"]],
        lastSeenAt: lastSeenAt,
        engineBuild: "dev",
        launch: MachineLaunchProjection(
            blockedBy: launchProviders.isEmpty ? (launchBlockedBy ?? (online ? "no_launch_support" : "control_down")) : nil,
            providers: launchProviders,
            defaultProvider: launchProviders.isEmpty ? nil : (providers.contains("codex") ? "codex" : providers.first),
            unavailableProviders: unavailableProviders
        )
    )
}

#Preview("Sign-in relay · device code and paste-back") {
    ScrollView {
        LaunchCard {
            ProviderSignInRow(
                deviceId: "workbench",
                machineName: "workbench",
                item: MachineLaunchUnavailableProvider(provider: "codex", reason: "not_authenticated", remediation: "Sign in to codex on this machine"),
                displayName: "Codex",
                canRelay: true,
                makeAPI: { nil },
                refreshMachines: {},
                previewAttempt: try? JSONDecoder().decode(ProviderSignInStart.self, from: Data("""
                {"attempt_id":"a","provider":"codex","flow":"device_code","verification_url":"https://auth.openai.com/codex/device","user_code":"VWSN-8F9KZ","prerequisite":"Enable device code authorization in ChatGPT > Settings > Security first.","expires_in_secs":900}
                """.utf8))
            )
            ProviderSignInRow(
                deviceId: "workbench",
                machineName: "workbench",
                item: MachineLaunchUnavailableProvider(provider: "claude", reason: "not_authenticated", remediation: "Sign in to claude on this machine"),
                displayName: "Claude",
                canRelay: true,
                makeAPI: { nil },
                refreshMachines: {},
                previewAttempt: try? JSONDecoder().decode(ProviderSignInStart.self, from: Data("""
                {"attempt_id":"b","provider":"claude","flow":"paste_code","verification_url":"https://claude.com/cai/oauth/authorize","user_code":null,"prerequisite":null,"expires_in_secs":900}
                """.utf8))
            )
        }
        .padding(16)
    }
    .background(Ember.page)
    .preferredColorScheme(.dark)
    .emberChrome()
}

private func previewModelChoices(
    localDeviceId: String = previewMachine().deviceId,
    configuredDefault: MachineModelDefault? = nil
) -> MachineModelsResponse {
    let formatter = ISO8601DateFormatter()
    let now = Date()
    return MachineModelsResponse(
        configuredDefault: configuredDefault,
        models: [
            MachineModel(model: "gpt-6.2-sol", label: "GPT-6.2-Sol", source: .machine, deviceId: localDeviceId),
            MachineModel(model: "gpt-5.6-luna", source: .history, deviceId: localDeviceId, lastUsedAt: formatter.string(from: now.addingTimeInterval(-2 * 60 * 60))),
            MachineModel(model: "gpt-5.5", source: .history, deviceId: "other-mac", lastUsedAt: formatter.string(from: now.addingTimeInterval(-26 * 60 * 60))),
        ]
    )
}

#Preview("Launch session · sign-in required") {
    LaunchSessionSheet(
        previewMachines: [
            previewMachine(
                deviceId: "workbench",
                machineName: "workbench",
                providers: ["omp"],
                unavailableProviders: [
                    MachineLaunchUnavailableProvider(provider: "claude", reason: "not_authenticated", remediation: "Sign in to claude on this machine"),
                    MachineLaunchUnavailableProvider(provider: "codex", reason: "not_authenticated", remediation: "Sign in to codex on this machine"),
                ]
            ),
        ],
        previewWorkspaces: [WorkspaceSuggestion(path: "/Users/example/git/longhouse", label: "longhouse", score: 100, sessionCount: 3)]
    ) { _ in }
    .environmentObject(AppState())
    .preferredColorScheme(.dark)
    .emberChrome()
}

#Preview("Launch session") {
    LaunchSessionSheet(
        previewMachines: [previewMachine()],
        previewWorkspaces: [
            WorkspaceSuggestion(
                path: "/Users/example/git/zerg/longhouse",
                label: "longhouse (main)",
                gitRepo: "git@github.com:cipher982/longhouse.git",
                gitBranch: "main",
                score: 22590,
                sessionCount: 422
            ),
            WorkspaceSuggestion(path: "/Users/example/git/zerg", label: "zerg", score: 12590, sessionCount: 390),
            WorkspaceSuggestion(path: "/Users/example", label: "~", score: 5310, sessionCount: 120),
            WorkspaceSuggestion(
                path: "/Users/example/git/agent-observatory",
                label: "agent-observatory (ne-epic)",
                gitRepo: "git@github.com:cipher982/agent-observatory.git",
                gitBranch: "ne-epic",
                score: 2890,
                sessionCount: 31
            ),
        ],
        previewModelChoices: previewModelChoices()
    ) { _ in }
    .environmentObject(AppState())
    .preferredColorScheme(.dark)
    .emberChrome()
}

#Preview("Launch session without recent workspaces") {
    LaunchSessionSheet(
        previewMachines: [previewMachine(providers: ["codex"])],
        previewWorkspaces: []
    ) { _ in }
    .environmentObject(AppState())
    .preferredColorScheme(.dark)
    .emberChrome()
}

#Preview("Launch session offline machine") {
    LaunchSessionSheet(
        previewMachines: [
            previewMachine(
                online: false,
                controlChannelStatus: "disconnected",
                providers: ["codex"],
                launchBlockedBy: "control_down"
            )
        ],
        previewWorkspaces: []
    ) { _ in }
    .environmentObject(AppState())
    .preferredColorScheme(.dark)
    .emberChrome()
}

#if DEBUG
struct LaunchSessionUITestFixtureView: View {
    var body: some View {
        LaunchSessionSheet(
            previewMachines: [previewMachine()],
            previewWorkspaces: [
                WorkspaceSuggestion(path: "/Users/example/git/longhouse", label: "longhouse", score: 100, sessionCount: 20),
                WorkspaceSuggestion(path: "/Users/example/git/g55", label: "g55", score: 90, sessionCount: 12),
            ],
            previewModelChoices: previewModelChoices(),
            onLaunched: { _ in }
        )
    }
}
#endif

#Preview("Launch machine chooser") {
    NavigationStack {
        MachineSelectionView(
            machines: [
                previewMachine(),
                previewMachine(
                    deviceId: "cube-canary",
                    machineName: "cube",
                    online: false,
                    controlChannelStatus: "disconnected",
                    providers: [],
                    launchBlockedBy: "control_down"
                ),
                previewMachine(
                    deviceId: "old-engine",
                    machineName: "studio mac",
                    providers: [],
                    launchBlockedBy: "no_launch_support"
                ),
                previewMachine(
                    deviceId: "repair-host",
                    machineName: "lab",
                    providers: [],
                    launchBlockedBy: "auth_failed"
                ),
            ],
            selectedDeviceId: "cinder",
            onSelect: { _ in }
        )
    }
    .preferredColorScheme(.dark)
    .emberChrome()
}

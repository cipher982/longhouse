import AuthenticationServices
import OSLog
import SwiftUI

enum LaunchStatusStyle {
    case ready
    case offline
    case warning
    case repair

    var color: Color {
        switch self {
        case .ready: return Ember.signalLive
        case .offline: return Ember.signalQuiet
        case .warning: return Ember.signalAttention
        case .repair: return Ember.signalFault
        }
    }
}

struct LaunchCard<Content: View>: View {
    @ViewBuilder let content: Content

    var body: some View {
        VStack(spacing: 0) { content }
            .background(Ember.card, in: RoundedRectangle(cornerRadius: 14, style: .continuous))
            .overlay {
                RoundedRectangle(cornerRadius: 14, style: .continuous)
                    .strokeBorder(Ember.hairline, lineWidth: 0.75)
            }
    }
}

/// The provider's sign-in page, over the app. It shares Safari's cookies, so an
/// account already signed in there only has to approve. The page never calls
/// back: the user closes it, and the machine reports the result.
@MainActor
private final class ProviderSignInPage: ObservableObject {
    private let presentationContext = AuthPresentationContextProvider()
    private var session: ASWebAuthenticationSession?

    func open(_ url: URL) -> Bool {
        session?.cancel()
        let next = ASWebAuthenticationSession(url: url, callbackURLScheme: nil) { _, _ in }
        next.presentationContextProvider = presentationContext
        session = next
        return next.start()
    }
}

/// What one agent needs before it runs. When the engine can relay the agent's
/// own login, "Sign in" runs it on the machine and opens its page here; the
/// credential stays on that machine. While an attempt is open the machines are
/// re-read, so a confirmed sign-in makes this row disappear.
struct ProviderSignInRow: View {
    let machine: MachineDirectoryEntry
    let item: MachineLaunchUnavailableProvider
    let makeAPI: () -> LonghouseAPI?
    let refreshMachines: () async -> Void

    private var displayName: String { ProviderBrands.displayName(item.provider) }

    @State private var attempt: ProviderSignInStart?
    /// Previews only: render a row with a sign-in already in progress.
    var previewAttempt: ProviderSignInStart?
    @State private var busy = false
    @State private var errorText: String?
    @State private var code = ""
    @State private var codeSent = false
    @StateObject private var page = ProviderSignInPage()

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(alignment: .center, spacing: 10) {
                ProviderGlyph(
                    provider: item.provider,
                    size: 18,
                    variant: machineProviderGlyphVariant(for: item.provider)
                )
                VStack(alignment: .leading, spacing: 2) {
                    Text(displayName)
                        .font(.body)
                        .foregroundStyle(Ember.text)
                    if let remediation = item.remediation {
                        Text(remediation)
                            .font(.subheadline)
                            .foregroundStyle(Ember.textMuted)
                    }
                }
                Spacer(minLength: 8)
                if machine.canSignIn(item.provider) && attempt == nil {
                    Button(busy ? "Starting…" : "Sign in") { Task { await start() } }
                        .buttonStyle(.bordered)
                        .disabled(busy)
                        .accessibilityIdentifier("launch-signin-\(item.provider)")
                }
            }
            if let attempt {
                if let prerequisite = attempt.prerequisite {
                    Text(prerequisite).font(.footnote).foregroundStyle(Ember.textSecondary)
                }
                if attempt.flow == "device_code", let userCode = attempt.userCode {
                    HStack(spacing: 10) {
                        Text("Code").foregroundStyle(Ember.textSecondary)
                        Text(userCode)
                            .font(.system(.title3, design: .monospaced))
                            .foregroundStyle(Ember.text)
                            .textSelection(.enabled)
                        Button {
                            UIPasteboard.general.string = userCode
                        } label: {
                            Image(systemName: "doc.on.doc")
                        }
                        .accessibilityLabel("Copy code")
                    }
                }
                if !codeSent {
                    Button { openPage(attempt) } label: {
                        Label(
                            attempt.flow == "device_code" ? "Copy code and open sign-in page" : "Open sign-in page",
                            systemImage: "safari"
                        )
                    }
                    .buttonStyle(.bordered)
                    .accessibilityIdentifier("launch-signin-open-\(item.provider)")
                }
                if attempt.flow == "paste_code" && !codeSent {
                    HStack(spacing: 8) {
                        TextField("Code from the page", text: $code)
                            .textInputAutocapitalization(.never)
                            .autocorrectionDisabled()
                            .textFieldStyle(.roundedBorder)
                        Button("Submit") { Task { await sendCode() } }
                            .disabled(busy || code.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    }
                }
                Text(codeSent || attempt.flow != "paste_code"
                     ? "Waiting for \(machine.machineName) to confirm the sign-in…"
                     : "Approve on the \(displayName) page, copy the code it shows, then close the page and paste the code here.")
                    .font(.footnote)
                    .foregroundStyle(Ember.textMuted)
                Button("Cancel", role: .cancel) { Task { await cancel() } }
                    .font(.footnote)
            }
            if let errorText {
                Text(errorText).font(.footnote).foregroundStyle(Ember.ember)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(.horizontal, 14)
        .padding(.vertical, 11)
        .accessibilityIdentifier("launch-unavailable-provider-\(item.provider)")
        .onAppear { if attempt == nil, let previewAttempt { attempt = previewAttempt } }
        .task(id: attempt?.attemptId) {
            guard attempt != nil else { return }
            // Poll until the machine reports the provider ready (this row then
            // disappears) or the attempt's own lifetime runs out.
            let deadline = Date().addingTimeInterval(TimeInterval(attempt?.expiresInSecs ?? 900))
            while !Task.isCancelled, Date() < deadline {
                try? await Task.sleep(for: .seconds(3))
                await refreshMachines()
            }
        }
    }

    private func start() async {
        guard let api = makeAPI() else { return }
        busy = true
        errorText = nil
        defer { busy = false }
        do {
            let started = try await api.startProviderSignIn(deviceId: machine.deviceId, provider: item.provider)
            attempt = started
            // A device code is typed into the page, so it is shown first and
            // the button opens the page. The other pages have nothing to wait for.
            if started.flow != "device_code" { openPage(started) }
        } catch {
            errorText = (error as? LocalizedError)?.errorDescription ?? "Could not start sign-in."
        }
    }

    private func openPage(_ attempt: ProviderSignInStart) {
        if attempt.flow == "device_code", let userCode = attempt.userCode {
            UIPasteboard.general.string = userCode
        }
        guard let url = URL(string: attempt.verificationUrl),
              ["http", "https"].contains(url.scheme?.lowercased()),
              page.open(url)
        else {
            errorText = "Could not open the \(displayName) sign-in page."
            return
        }
        errorText = nil
    }

    private func sendCode() async {
        guard let api = makeAPI(), let attempt else { return }
        busy = true
        errorText = nil
        defer { busy = false }
        do {
            try await api.submitProviderSignInCode(
                deviceId: machine.deviceId,
                attemptId: attempt.attemptId,
                code: code.trimmingCharacters(in: .whitespacesAndNewlines)
            )
            codeSent = true
        } catch {
            errorText = (error as? LocalizedError)?.errorDescription ?? "Could not send the code."
        }
    }

    private func cancel() async {
        if let api = makeAPI(), let attempt {
            try? await api.cancelProviderSignIn(deviceId: machine.deviceId, attemptId: attempt.attemptId)
        }
        attempt = nil
        code = ""
        codeSent = false
    }
}

struct LaunchSummaryRow: View {
    let title: String
    let subtitle: String?
    var status: LaunchStatusStyle?
    var showsChevron = false

    var body: some View {
        HStack(spacing: 12) {
            if let status {
                ZStack {
                    if status == .offline {
                        Circle().stroke(status.color, lineWidth: 2)
                    } else {
                        Circle().fill(status.color)
                    }
                }
                .frame(width: 10, height: 10)
                .accessibilityHidden(true)
            }
            VStack(alignment: .leading, spacing: 3) {
                Text(title)
                    .font(.body)
                    .foregroundStyle(Ember.text)
                if let subtitle, !subtitle.isEmpty {
                    Text(subtitle)
                        .font(.subheadline)
                        .foregroundStyle(Ember.textSecondary)
                }
            }
            Spacer(minLength: 12)
            if showsChevron {
                Image(systemName: "chevron.right")
                    .font(.footnote.weight(.semibold))
                    .foregroundStyle(Ember.textMuted)
                    .accessibilityHidden(true)
            }
        }
        .frame(minHeight: 48)
        .padding(.horizontal, 16)
        .padding(.vertical, 9)
        .contentShape(Rectangle())
        .accessibilityElement(children: .combine)
    }
}

struct MachineSelectionView: View {
    @Environment(\.dismiss) private var dismiss

    let machines: [MachineDirectoryEntry]
    let selectedDeviceId: String
    let onSelect: (MachineDirectoryEntry) -> Void

    private var ready: [MachineDirectoryEntry] { machines.filter { !$0.agents.isEmpty } }
    private var unavailable: [MachineDirectoryEntry] { machines.filter(\.agents.isEmpty) }

    var body: some View {
        List {
            if ready.isEmpty {
                Section {
                    Text("No machines ready to launch")
                        .font(.headline)
                    Text("A machine comes back when it reconnects.")
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                }
                .listRowBackground(Ember.card)
            }

            if !ready.isEmpty {
                Section("Available") {
                    ForEach(ready, id: \.deviceId) { machine in
                        Button {
                            onSelect(machine)
                            dismiss()
                        } label: {
                            MachineRow(
                                machine: machine,
                                activity: nil,
                                sync: nil,
                                showsChevron: false,
                                showsCheckmark: machine.deviceId == selectedDeviceId
                            )
                        }
                        .buttonStyle(.plain)
                        .accessibilityIdentifier("launch-machine-row-\(machine.deviceId)")
                        .accessibilityLabel("\(machine.machineName), \(machineStatus(machine: machine).text)")
                        .accessibilityAddTraits(machine.deviceId == selectedDeviceId ? .isSelected : [])
                        .listRowInsets(EdgeInsets())
                    }
                }
                .listRowBackground(Ember.card)
            }

            if !unavailable.isEmpty {
                Section("Unavailable") {
                    ForEach(unavailable, id: \.deviceId) { machine in
                        MachineRow(
                            machine: machine,
                            activity: nil,
                            sync: nil,
                            showsChevron: false
                        )
                        .accessibilityIdentifier("launch-machine-row-\(machine.deviceId)")
                        .accessibilityLabel("\(machine.machineName), \(machineStatus(machine: machine).text), Not available")
                        .listRowInsets(EdgeInsets())
                    }
                }
                .listRowBackground(Ember.card)
            }
        }
        .emberListGround()
        // A pushed list, never a Menu, wheel or inline dropdown: the first build
        // used a Menu, and SwiftUI tinted the selection accent blue, shrank
        // "Ready" to caption size and merged the routing id and block reason
        // into one wrapping label. Passing API and snapshot tests did not catch
        // it. Rows keep separate fields (status symbol, name, human status,
        // selected check); unavailable rows stay visible and are not selectable.
        // Accent colour is only for the selected check, focus and the primary
        // action. Visual QA must capture this open state in light, dark and
        // accessibility Dynamic Type.
        .navigationTitle("Choose Machine")
        .navigationBarTitleDisplayMode(.inline)
    }
}

struct ProviderSelectionView: View {
    @Environment(\.dismiss) private var dismiss

    let machine: MachineDirectoryEntry
    let selectedProvider: String
    let onSelect: (String) -> Void

    var body: some View {
        List(machine.agents, id: \.self) { agent in
            Button {
                onSelect(agent)
                dismiss()
            } label: {
                HStack(spacing: 12) {
                    VStack(alignment: .leading, spacing: 2) {
                        Text(ProviderBrands.displayName(agent)).foregroundStyle(Ember.text)
                        if let remediation = machine.fix(for: agent)?.remediation {
                            Text(remediation)
                                .font(.subheadline)
                                .foregroundStyle(Ember.textMuted)
                        }
                    }
                    Spacer(minLength: 12)
                    if agent == selectedProvider { Image(systemName: "checkmark") }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityIdentifier("launch-provider-row-\(agent)")
            .accessibilityAddTraits(agent == selectedProvider ? .isSelected : [])
            .listRowBackground(Ember.card)
        }
        .emberListGround()
        .navigationTitle("Choose Agent")
        .navigationBarTitleDisplayMode(.inline)
    }
}

struct WorkspaceSelectionView: View {
    @Environment(\.dismiss) private var dismiss

    let workspaces: [WorkspaceSuggestion]
    let elsewhere: [WorkspaceSuggestion]
    let machineName: (String) -> String
    let selectedPath: String
    let loading: Bool
    let errorMessage: String?
    /// The folder, and the machine it is on when that is another one.
    let onSelect: (String, String?) -> Void

    @State private var search = ""
    @State private var manualPath = ""
    @State private var selectionStartedAt: Date?
    private let logger = Logger(subsystem: "ai.longhouse.ios", category: "LaunchSession")

    private func filtered(_ rows: [WorkspaceSuggestion]) -> [WorkspaceSuggestion] {
        let query = search.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        guard !query.isEmpty else { return rows }
        return rows.filter { $0.label.lowercased().contains(query) || $0.path.lowercased().contains(query) }
    }

    private var normalizedManualPath: String { manualPath.trimmingCharacters(in: .whitespacesAndNewlines) }

    var body: some View {
        List {
            if loading {
                ProgressView("Loading recent workspaces…")
                    .listRowBackground(Ember.card)
            }
            if let errorMessage, workspaces.isEmpty {
                Text(errorMessage).foregroundStyle(.secondary)
                    .listRowBackground(Ember.card)
            }
            let recent = filtered(workspaces)
            if !recent.isEmpty {
                Section("Recent") {
                    ForEach(recent) { workspace in
                        row(workspace, detail: workspace.gitLabel, selected: workspace.path == selectedPath) {
                            onSelect(workspace.path, nil)
                        }
                    }
                }
                .listRowBackground(Ember.card)
            }
            let others = filtered(elsewhere)
            if !others.isEmpty {
                Section("On other machines") {
                    ForEach(others) { workspace in
                        row(workspace, detail: "Starts on \(machineName(workspace.deviceId ?? ""))", selected: false) {
                            onSelect(workspace.path, workspace.deviceId)
                        }
                    }
                }
                .listRowBackground(Ember.card)
            }
            Section("Other") {
                TextField("Path, such as ~/git/project", text: $manualPath)
                    .textInputAutocapitalization(.never)
                    .autocorrectionDisabled(true)
                Button("Use this path") {
                    onSelect(normalizedManualPath, nil)
                    dismiss()
                }
                .foregroundStyle(isLaunchFolder(normalizedManualPath) ? Ember.gold : Ember.textMuted)
                .disabled(!isLaunchFolder(normalizedManualPath))
            }
            .listRowBackground(Ember.card)
        }
        .searchable(text: $search, prompt: "Filter workspaces")
        .emberListGround()
        .navigationTitle("Choose Workspace")
        .navigationBarTitleDisplayMode(.inline)
        .onAppear {
            logger.info("workspace picker appeared count=\(workspaces.count, privacy: .public) loading=\(loading, privacy: .public)")
        }
        .onDisappear {
            if let selectionStartedAt {
                logger.info("workspace picker dismissed after_selection=true elapsed_ms=\(Int(Date().timeIntervalSince(selectionStartedAt) * 1000), privacy: .public)")
            } else {
                logger.info("workspace picker dismissed after_selection=false")
            }
        }
        .task { await monitorMainActorStalls() }
    }

    private func row(
        _ workspace: WorkspaceSuggestion,
        detail: String?,
        selected: Bool,
        onPick: @escaping () -> Void
    ) -> some View {
        Button {
            selectionStartedAt = Date()
            logger.info("workspace row tapped path=\(workspace.path, privacy: .public) loading=\(loading, privacy: .public)")
            onPick()
            dismiss()
        } label: {
            HStack(spacing: 12) {
                VStack(alignment: .leading, spacing: 3) {
                    Text(workspace.label).foregroundStyle(.primary).lineLimit(1)
                    if let detail {
                        Text(detail)
                            .font(.subheadline)
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                    }
                }
                Spacer()
                if selected { Image(systemName: "checkmark") }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityIdentifier("launch-workspace-row-\(workspace.path)")
    }

    private func monitorMainActorStalls() async {
        let intervalNanoseconds: UInt64 = 250_000_000
        while !Task.isCancelled {
            let startedAt = Date()
            try? await Task.sleep(nanoseconds: intervalNanoseconds)
            if Task.isCancelled { return }
            let elapsedMs = Int(Date().timeIntervalSince(startedAt) * 1000)
            if elapsedMs >= 750 {
                logger.error("workspace picker main actor stall elapsed_ms=\(elapsedMs, privacy: .public)")
            }
        }
    }
}

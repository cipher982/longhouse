import SwiftUI

@MainActor
struct AgentHandoffSheet: View {
    let sessionId: String
    let target: SessionContinuationTarget
    let detail: SessionDetail
    let draft: String
    let serverURL: String
    let api: SessionWorkspaceClient?
    let onCreated: (String) -> Void

    @Environment(\.dismiss) private var dismiss
    @ObservedObject private var catalogs = MachineModelCatalogStore.shared
    @State private var agent = ""
    @State private var model = ""
    @State private var folder = ""
    @State private var message = ""
    @State private var preview: AgentHandoffPreview?
    @State private var attempt: (request: AgentHandoffRequest, id: String)?
    @State private var failure: String?
    @State private var sending = false

    private var request: AgentHandoffRequest? {
        let text = message.trimmingCharacters(in: .whitespacesAndNewlines)
        let cwd = folder.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let preview, !text.isEmpty, !text.hasPrefix("/"), !cwd.isEmpty,
              target.otherProviders?.contains(agent) == true else { return nil }
        return AgentHandoffRequest(deviceId: target.deviceId, provider: agent, model: model.isEmpty ? nil : model,
                                   cwd: cwd, message: text, digest: preview.digest)
    }

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    Text("Both sessions can edit files on \(target.machineName).")
                    if ["thinking", "executing"].contains(detail.stateFacts.activityState) {
                        Text("The original agent is working. Edits in the same folder could conflict.")
                            .foregroundStyle(Ember.signalAttentionText)
                    }
                    Picker("Agent", selection: $agent) {
                        ForEach(target.otherProviders ?? [], id: \.self) { name in
                            Text(ProviderBrands.displayName(name)).tag(name)
                        }
                    }
                    .onChange(of: agent) { _, _ in model = "" }
                    Picker("Model", selection: $model) {
                        Text("Default").tag("")
                        ForEach(catalogs.choices(serverURL: serverURL, deviceId: target.deviceId, provider: agent).models) { row in
                            Text(row.label + (row.upstreamProvider.map { " · " + $0 } ?? "")).tag(row.model)
                        }
                    }
                    TextField("Working directory", text: $folder, axis: .vertical)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                }
                Section("First message") {
                    TextField("Message", text: $message, axis: .vertical).lineLimit(3...10)
                    if message.trimmingCharacters(in: .whitespacesAndNewlines).hasPrefix("/") {
                        Text("Send a message before using slash commands.")
                    }
                }
                Section {
                    if let preview {
                        Text("\(ProviderBrands.displayName(agent)) will receive this message and selected history. Attachments stay here.")
                        DisclosureGroup("Review handoff · about \(preview.estimatedTokens) tokens") {
                            Text(verbatim: preview.text).font(.footnote).textSelection(.enabled)
                        }
                    } else if failure == nil {
                        ProgressView("Preparing history…")
                    }
                    if let failure {
                        Text(failure).foregroundStyle(Ember.signalAttentionText)
                        Button("Refresh handoff") { Task { await load() } }
                    }
                    Button(sending ? "Starting…" : "Continue in \(ProviderBrands.displayName(agent))") {
                        Task { await submit() }
                    }
                    .disabled(request == nil)
                    .accessibilityIdentifier("agent-handoff-submit")
                }
            }
            .disabled(sending)
            .navigationTitle("Continue in a new session")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { dismiss() }.disabled(sending)
                }
            }
        }
        .interactiveDismissDisabled(sending)
        .task {
            agent = target.otherProviders?.first ?? ""
            folder = detail.worktree?.path ?? detail.cwd ?? ""
            message = draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                ? "Continue where the previous agent stopped. Check the current changes first, then finish the remaining work."
                : draft
            await load()
        }
        .task { await catalogs.refresh(serverURL: serverURL, deviceId: target.deviceId) }
    }

    private func load() async {
        failure = nil
        preview = nil
        do {
            guard let api else { throw LonghouseAPIError.requestFailed }
            preview = try await api.previewAgentHandoff(id: sessionId)
        } catch {
            failure = "Couldn’t load the conversation."
        }
    }

    private func submit() async {
        guard !sending, let request, let api else { return }
        if attempt?.request != request { attempt = (request, UUID().uuidString) }
        guard let attempt else { return }
        sending = true
        defer { sending = false }
        do {
            let child = try await api.continueWithAgent(id: sessionId, handoff: request, clientRequestId: attempt.id)
            onCreated(child.sessionId)
        } catch {
            failure = error.localizedDescription
        }
    }
}

import SwiftUI

@MainActor
struct AgentHandoffSheet: View {
    let sessionId: String
    let target: SessionContinuationTarget
    let detail: SessionDetail
    let initialAgent: String?
    let draft: String
    let serverURL: String
    let api: SessionWorkspaceClient?
    let onCreated: (String) -> Void

    @Environment(\.dismiss) private var dismiss
    @ObservedObject private var catalogs = MachineModelCatalogStore.shared
    @State private var agent = ""
    @State private var pickedModel: String?
    @State private var folder = ""
    @State private var message = ""
    @State private var preview: AgentHandoffPreview?
    @State private var attempt: (request: AgentHandoffRequest, id: String)?
    @State private var failure: String?
    @State private var sending = false

    private var choices: MachineModelsResponse {
        catalogs.choices(serverURL: serverURL, deviceId: target.deviceId, provider: agent)
    }

    /// What a new session with this agent starts on. Cursor and Antigravity keep
    /// the effort in the id, so the recommended id can be one of a row's variants.
    private var startRow: MachineModel? { choices.matchingRow(for: choices.recommendedModel) }

    private var startModel: String { startRow == nil ? "" : choices.recommendedModel ?? "" }

    private var model: String { pickedModel ?? startModel }

    private var effort: String? {
        guard !startModel.isEmpty, model == startModel else { return nil }
        return ModelEffortStyle.effortToSend(model: startModel, effort: choices.recommendedEffort, in: choices)
    }

    private var modelSettled: Bool {
        pickedModel != nil || catalogs.entry(serverURL: serverURL, deviceId: target.deviceId).settled
    }

    private func modelLabel(_ row: MachineModel) -> String {
        let effort = row.model != startRow?.model ? nil
            : row.variantEffort(for: startModel)
                ?? ModelEffortStyle.effortToSend(model: startModel, effort: choices.recommendedEffort, in: choices)
        return [row.label, row.upstreamProvider, effort.map(ModelEffortStyle.formatLabel)]
            .compactMap { $0 }.joined(separator: " · ")
    }

    private var request: AgentHandoffRequest? {
        let text = message.trimmingCharacters(in: .whitespacesAndNewlines)
        let cwd = folder.trimmingCharacters(in: .whitespacesAndNewlines)
        guard modelSettled, let preview, !text.isEmpty, !text.hasPrefix("/"), !cwd.isEmpty,
              target.otherProviders?.contains(agent) == true else { return nil }
        return AgentHandoffRequest(deviceId: target.deviceId, provider: agent, model: model.isEmpty ? nil : model, effort: effort,
                                   cwd: cwd, message: text, digest: preview.digest)
    }

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    let targetLabel = agent.isEmpty ? "another agent" : ProviderBrands.displayName(agent)
                    let currentLabel = ProviderBrands.displayName(detail.provider)
                    Text("You are about to fork this conversation into a new \(targetLabel) session on \(target.machineName). The original \(currentLabel) session stays intact, and both sessions can edit the same files.")
                    if ["thinking", "executing"].contains(detail.stateFacts.activityState) {
                        Text("The original agent is working. Edits in the same folder could conflict.")
                            .foregroundStyle(Ember.signalAttentionText)
                    }
                    Picker("Agent", selection: $agent) {
                        ForEach(target.otherProviders ?? [], id: \.self) { name in
                            Text(ProviderBrands.displayName(name)).tag(name)
                        }
                    }
                    .onChange(of: agent) { _, _ in pickedModel = nil }
                    Picker("Model", selection: Binding(get: { model }, set: { pickedModel = $0 })) {
                        Text("Default").tag("")
                        ForEach(choices.models) { row in
                            Text(modelLabel(row)).tag(row.model == startRow?.model ? startModel : row.model)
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
                    Button(sending ? "Starting…" : "Fork to \(ProviderBrands.displayName(agent))") {
                        Task { await submit() }
                    }
                    .disabled(request == nil)
                    .accessibilityIdentifier("agent-handoff-submit")
                }
            }
            .disabled(sending)
            .navigationTitle(agent.isEmpty ? "Fork to another agent" : "Fork to \(ProviderBrands.displayName(agent))")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { dismiss() }.disabled(sending)
                }
            }
        }
        .interactiveDismissDisabled(sending)
        .task {
            if let initialAgent, target.otherProviders?.contains(initialAgent) == true {
                agent = initialAgent
            } else {
                agent = target.otherProviders?.first ?? ""
            }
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

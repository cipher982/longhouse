import SwiftUI

private func pickerChoices() -> MachineModelsResponse {
    let formatter = ISO8601DateFormatter()
    let now = Date()
    func ago(_ seconds: TimeInterval) -> String { formatter.string(from: now.addingTimeInterval(-seconds)) }
    return MachineModelsResponse(
        configuredDefault: MachineModelDefault(model: "opus", label: "Opus 5.5"),
        models: [
            MachineModel(model: "claude-opus-5-5", label: "Opus 5.5", source: .machine, deviceId: "cube-ws", lastUsedAt: ago(2 * 3600)),
            MachineModel(model: "claude-sonnet-5-5", label: "Sonnet 5.5", source: .machine, deviceId: "cube-ws", lastUsedAt: ago(26 * 3600)),
            MachineModel(model: "claude-haiku-5-5", label: "Haiku 5.5", source: .machine, deviceId: "cube-ws"),
            MachineModel(model: "claude-fable-5-2", label: "fable 5.2", source: .history, deviceId: "cinder", lastUsedAt: ago(4 * 86_400)),
            MachineModel(model: "claude-opus-4-8", label: "opus 4.8", source: .history, deviceId: "cube-ws", lastUsedAt: ago(40 * 86_400)),
        ]
    )
}

/// The picker's sheet content. Snapshot rendering does not present sheets,
/// so the preview renders the sheet's NavigationStack directly.
private struct ModelPickerSheetPreview: View {
    var query: String = ""
    var selected: String? = "claude-opus-5-5"

    var body: some View {
        NavigationStack {
            ModelPickerView(
                choices: pickerChoices(),
                selectedModel: selected,
                providerName: "Claude",
                currentDeviceId: "cube-ws",
                machineNamesByDeviceId: ["cube-ws": "cube-ws", "cinder": "cinder"],
                initialQuery: query,
                onSelect: { _ in }
            )
        }
        .background(Ember.page)
    }
}

#Preview("Model picker · full list · Dark") {
    ModelPickerSheetPreview()
        .preferredColorScheme(.dark)
        .emberChrome()
}

#Preview("Model picker · full list · Light") {
    ModelPickerSheetPreview()
        .preferredColorScheme(.light)
        .emberChrome()
}

#Preview("Model picker · failed id is current · Dark") {
    ModelPickerSheetPreview(selected: "claude-opus-5.5")
        .preferredColorScheme(.dark)
        .emberChrome()
}

#Preview("Model picker · failed id is current · Light") {
    ModelPickerSheetPreview(selected: "claude-opus-5.5")
        .preferredColorScheme(.light)
        .emberChrome()
}

#Preview("Model picker · did you mean · Dark") {
    ModelPickerSheetPreview(query: "claude-opus-5.5", selected: nil)
        .preferredColorScheme(.dark)
        .emberChrome()
}

#Preview("Model picker · custom id · Dark") {
    ModelPickerSheetPreview(query: "claude-opus-9", selected: nil)
        .preferredColorScheme(.dark)
        .emberChrome()
}

#Preview("Model picker · custom id · Light") {
    ModelPickerSheetPreview(query: "claude-opus-9", selected: nil)
        .preferredColorScheme(.light)
        .emberChrome()
}

#Preview("Model picker · loading · Dark") {
    NavigationStack {
        ModelPickerView(
            choices: .empty,
            selectedModel: nil,
            providerName: "Antigravity",
            currentDeviceId: "cube-ws",
            loading: true,
            onSelect: { _ in }
        )
    }
    .preferredColorScheme(.dark)
    .emberChrome()
}

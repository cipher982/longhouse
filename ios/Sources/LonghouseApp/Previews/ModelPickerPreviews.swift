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

private func multiProviderChoices() -> MachineModelsResponse {
    MachineModelsResponse(
        multiProvider: true,
        configuredDefault: MachineModelDefault(
            model: "cursor/gemini-4-neon",
            label: "gemini-4-neon",
            upstreamProvider: "cursor",
            effort: "high"
        ),
        defaultEfforts: ["low", "medium", "high", "xhigh"],
        defaultEffort: "high",
        models: [
            MachineModel(
                model: "bedrock/global.openai.gpt-6.2-sol",
                label: "global.openai.gpt-6.2-sol",
                source: .machine,
                deviceId: "laptop",
                upstreamProvider: "bedrock",
                efforts: ["low", "medium", "high", "xhigh"],
                defaultEffort: "high"
            ),
            MachineModel(
                model: "cursor/gemini-4-neon",
                label: "gemini-4-neon",
                source: .machine,
                deviceId: "laptop",
                upstreamProvider: "cursor",
                efforts: ["low", "medium", "high", "xhigh"],
                defaultEffort: "high"
            ),
            MachineModel(
                model: "openrouter/deepseek/deepseek-v4",
                label: "deepseek/deepseek-v4",
                source: .machine,
                deviceId: "laptop",
                upstreamProvider: "openrouter",
                efforts: ["low", "medium", "high"],
                defaultEffort: "medium"
            ),
        ]
    )
}

private func variantEffortChoices() -> MachineModelsResponse {
    MachineModelsResponse(
        configuredDefault: MachineModelDefault(model: "gemini-4-neon-high", label: "Gemini 4 Neon", effort: "high"),
        defaultEfforts: ["low", "medium", "high", "xhigh"],
        defaultEffort: "high",
        models: [
            MachineModel(
                model: "gemini-4-neon-high",
                label: "gemini-4-neon",
                source: .machine,
                deviceId: "workbench",
                efforts: ["low", "medium", "high", "xhigh"],
                defaultEffort: "high",
                effortVariants: [
                    "low": "gemini-4-neon-low",
                    "medium": "gemini-4-neon-medium",
                    "high": "gemini-4-neon-high",
                    "xhigh": "gemini-4-neon-xhigh",
                ]
            ),
        ]
    )
}

#Preview("Model picker · multi-provider + effort · Dark") {
    NavigationStack {
        ModelPickerView(
            choices: multiProviderChoices(),
            selectedModel: "bedrock/global.openai.gpt-6.2-sol",
            selectedEffort: "high",
            providerName: "OMP",
            currentDeviceId: "laptop",
            machineNamesByDeviceId: ["laptop": "laptop"],
            onSelectWithEffort: { _, _ in }
        )
    }
    .preferredColorScheme(.dark)
    .emberChrome()
}

private func fiveTierChoices() -> MachineModelsResponse {
    MachineModelsResponse(
        configuredDefault: MachineModelDefault(model: "gpt-6.3-astra", label: "GPT-6.3-Astra", effort: "medium"),
        defaultEfforts: ["low", "medium", "high", "xhigh", "max"],
        defaultEffort: "medium",
        models: [
            MachineModel(
                model: "gpt-6.3-astra",
                label: "GPT-6.3-Astra",
                source: .machine,
                deviceId: "workbench",
                efforts: ["low", "medium", "high", "xhigh", "max"],
                defaultEffort: "medium"
            ),
            MachineModel(
                model: "gpt-6.2-sol",
                label: "GPT-6.2-Sol",
                source: .machine,
                deviceId: "workbench",
                efforts: ["low", "medium", "high", "xhigh", "max"],
                defaultEffort: "medium"
            ),
        ]
    )
}

#Preview("Model picker · 5-tier detent slider · Dark") {
    NavigationStack {
        ModelPickerView(
            choices: fiveTierChoices(),
            selectedModel: "gpt-6.3-astra",
            selectedEffort: "xhigh",
            providerName: "Codex",
            currentDeviceId: "workbench",
            machineNamesByDeviceId: ["workbench": "workbench"],
            onSelectWithEffort: { _, _ in }
        )
    }
    .preferredColorScheme(.dark)
    .emberChrome()
}

#Preview("Model picker · 5-tier detent slider · Light") {
    NavigationStack {
        ModelPickerView(
            choices: fiveTierChoices(),
            selectedModel: "gpt-6.3-astra",
            selectedEffort: "xhigh",
            providerName: "Codex",
            currentDeviceId: "workbench",
            machineNamesByDeviceId: ["workbench": "workbench"],
            onSelectWithEffort: { _, _ in }
        )
    }
    .preferredColorScheme(.light)
    .emberChrome()
}

#Preview("Model picker · unset default · Dark") {
    NavigationStack {
        ModelPickerView(
            choices: MachineModelsResponse(
                configuredDefault: MachineModelDefault(model: "opus", label: "Opus 5.5"),
                defaultEfforts: ["low", "medium", "high", "xhigh", "max"],
                models: [
                    MachineModel(
                        model: "opus",
                        label: "Opus 5.5",
                        source: .machine,
                        deviceId: "workbench",
                        efforts: ["low", "medium", "high", "xhigh", "max"]
                    ),
                ]
            ),
            selectedModel: "opus",
            selectedEffort: nil,
            providerName: "Claude",
            currentDeviceId: "workbench",
            machineNamesByDeviceId: ["workbench": "workbench"],
            onSelectWithEffort: { _, _ in }
        )
    }
    .preferredColorScheme(.dark)
    .emberChrome()
}

#Preview("Model picker · 8-tier Codex · Dark") {
    NavigationStack {
        ModelPickerView(
            choices: MachineModelsResponse(
                configuredDefault: MachineModelDefault(model: "gpt-6.3-astra", label: "GPT-6.3-Astra", effort: "medium"),
                defaultEfforts: ["none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"],
                defaultEffort: "medium",
                models: [
                    MachineModel(
                        model: "gpt-6.3-astra",
                        label: "GPT-6.3-Astra",
                        source: .machine,
                        deviceId: "workbench",
                        efforts: ["none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"],
                        defaultEffort: "medium"
                    ),
                ]
            ),
            selectedModel: "gpt-6.3-astra",
            selectedEffort: "high",
            providerName: "Codex",
            currentDeviceId: "workbench",
            machineNamesByDeviceId: ["workbench": "workbench"],
            onSelectWithEffort: { _, _ in }
        )
    }
    .preferredColorScheme(.dark)
    .emberChrome()
}

#Preview("Toolbar target label · Dark") {
    VStack(alignment: .leading, spacing: 12) {
        SessionTargetLabel(
            provider: "codex",
            model: ModelChipDisplay.resolve(
                model: "bedrock/global.openai.gpt-6.2-sol",
                effort: "high",
                choices: multiProviderChoices(),
                noModelTitle: "Default"
            )
        )
        SessionTargetLabel(
            provider: "codex",
            model: ModelChipDisplay.resolve(
                model: "gemini-4-neon-xhigh",
                effort: nil,
                choices: variantEffortChoices(),
                noModelTitle: "Default"
            )
        )
    }
    .padding()
    .background(Ember.page)
    .preferredColorScheme(.dark)
    .emberChrome()
}

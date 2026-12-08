import SwiftUI

/// What a model chip says: the picked row's name, the raw id with a caution
/// dot when the machine does not list it, or the default when none is picked.
struct ModelChipDisplay: Equatable {
    let title: String
    let isUnlisted: Bool

    static func resolve(model: String?, choices: MachineModelsResponse, noModelTitle: String) -> ModelChipDisplay {
        let value = model?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        guard !value.isEmpty else {
            return ModelChipDisplay(title: choices.configuredDefault?.label ?? noModelTitle, isUnlisted: false)
        }
        if let row = choices.models.first(where: { $0.model.caseInsensitiveCompare(value) == .orderedSame }) {
            return ModelChipDisplay(title: row.label, isUnlisted: false)
        }
        // With no list yet there is nothing to doubt it against.
        return ModelChipDisplay(title: value, isUnlisted: !choices.models.isEmpty)
    }
}

/// The picker's filter. Pure, so the "did you mean" and custom-id rules are
/// tested without a view.
struct ModelPickerQuery: Equatable {
    /// With no search typed: the selected id when no row has it (the one a
    /// failed run just used), shown first with a caution.
    var current: String? = nil
    var didYouMean: MachineModel?
    var listed: [MachineModel]
    var history: [MachineModel]
    /// The typed id, offered as its own row when no row has exactly that id.
    var custom: String?

    /// Lowercase; `.`, `_`, space and `/` become `-`; repeated `-` collapse.
    static func normalize(_ value: String) -> String {
        var out = ""
        var lastWasDash = false
        for character in value.lowercased() {
            let mapped: Character = (character == "." || character == "_" || character == " " || character == "/") ? "-" : character
            if mapped == "-" {
                if lastWasDash { continue }
                lastWasDash = true
            } else {
                lastWasDash = false
            }
            out.append(mapped)
        }
        return out
    }

    static func filter(_ choices: MachineModelsResponse, query: String, selectedModel: String? = nil) -> ModelPickerQuery {
        let typed = query.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !typed.isEmpty else {
            // An id no row has leads the list, and a row it misspells sits
            // right under it.
            let selected = selectedModel?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            let unlisted = !selected.isEmpty
                && !choices.models.contains { $0.model.caseInsensitiveCompare(selected) == .orderedSame }
            let current = unlisted ? selected : nil
            let suggestion = current.flatMap { id in choices.models.first { normalize($0.model) == normalize(id) } }
            return ModelPickerQuery(
                current: current,
                didYouMean: suggestion,
                listed: choices.listed.filter { $0.model != suggestion?.model },
                history: choices.history.filter { $0.model != suggestion?.model },
                custom: nil
            )
        }
        let needle = normalize(typed)
        let exact = choices.models.contains { $0.model.caseInsensitiveCompare(typed) == .orderedSame }
        let suggestion = exact ? nil : choices.models.first { normalize($0.model) == needle }
        let matches: (MachineModel) -> Bool = { row in
            row.model != suggestion?.model
                && (normalize(row.model).contains(needle) || normalize(row.label).contains(needle))
        }
        return ModelPickerQuery(
            didYouMean: suggestion,
            listed: choices.listed.filter(matches),
            history: choices.history.filter(matches),
            custom: exact ? nil : typed
        )
    }
}

/// The one model picker: the launch sheet pushes it, a session presents it
/// in a sheet. Rows come from the server in order; this view holds no
/// provider knowledge.
struct ModelPickerView: View {
    @Environment(\.dismiss) private var dismiss

    let choices: MachineModelsResponse
    let selectedModel: String?
    let providerName: String
    let currentDeviceId: String?
    let machineNamesByDeviceId: [String: String]
    /// A live session keeps "Default" (no model: it goes on with the one it
    /// has). A launch offers it only when the machine named its default.
    let allowsDefault: Bool
    let loading: Bool
    let failed: Bool
    let onSelect: (String?) -> Void

    @State private var query: String

    init(
        choices: MachineModelsResponse,
        selectedModel: String?,
        providerName: String,
        currentDeviceId: String? = nil,
        machineNamesByDeviceId: [String: String] = [:],
        allowsDefault: Bool = true,
        loading: Bool = false,
        failed: Bool = false,
        initialQuery: String = "",
        onSelect: @escaping (String?) -> Void
    ) {
        self.choices = choices
        self.selectedModel = selectedModel
        self.providerName = providerName
        self.currentDeviceId = currentDeviceId
        self.machineNamesByDeviceId = machineNamesByDeviceId
        self.allowsDefault = allowsDefault
        self.loading = loading
        self.failed = failed
        self.onSelect = onSelect
        _query = State(initialValue: initialQuery)
    }

    private var machineName: String { Self.machineName(currentDeviceId, names: machineNamesByDeviceId) }
    private var showsDefault: Bool { allowsDefault || choices.configuredDefault != nil }
    private var filtered: ModelPickerQuery {
        ModelPickerQuery.filter(choices, query: query, selectedModel: selectedModel)
    }
    private var isSearching: Bool { !query.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty }

    nonisolated static func machineName(_ deviceId: String?, names: [String: String]) -> String {
        let id = deviceId?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        guard !id.isEmpty else { return "this machine" }
        let name = names[id]?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        return name.isEmpty ? id : name
    }

    /// The small line under a row's name: its exact id when the name differs,
    /// and the machine it ran on when that is another one.
    nonisolated static func rowDetail(
        for row: MachineModel,
        currentDeviceId: String?,
        machineNamesByDeviceId: [String: String] = [:]
    ) -> String? {
        var parts: [String] = []
        if row.label != row.model { parts.append(row.model) }
        if row.source == .history, let currentDeviceId, row.deviceId != currentDeviceId {
            parts.append("on \(machineName(row.deviceId, names: machineNamesByDeviceId))")
        }
        return parts.isEmpty ? nil : parts.joined(separator: " · ")
    }

    nonisolated static func relativeRecency(_ value: String?, now: Date = Date()) -> String? {
        guard let value, let date = LonghouseDateParser.parse(value) else { return nil }
        let seconds = max(0, now.timeIntervalSince(date))
        if seconds < 60 { return "now" }
        if seconds < 3600 { return "\(Int(seconds / 60))m ago" }
        if seconds < 86_400 { return "\(Int(seconds / 3600))h ago" }
        if seconds < 30 * 86_400 { return "\(Int(seconds / 86_400))d ago" }
        return date.formatted(.dateTime.month(.abbreviated).day())
    }

    private var listedHeading: String {
        let listedOn = choices.listed.first?.deviceId
        if let listedOn, listedOn != currentDeviceId {
            return "Listed on \(Self.machineName(listedOn, names: machineNamesByDeviceId))"
        }
        return "On \(machineName)"
    }

    private var defaultDetail: String {
        if let label = choices.configuredDefault?.label {
            return "\(label) from \(providerName)'s config"
        }
        return "\(providerName)'s config on \(machineName) decides"
    }

    var body: some View {
        let result = filtered
        ScrollViewReader { proxy in
            List {
                if let current = result.current {
                    Section {
                        currentRow(current)
                    } header: {
                        sectionHeader("Current")
                    }
                    .listRowBackground(Ember.signalAttention.opacity(0.10))
                }
                if let suggestion = result.didYouMean, result.current != nil {
                    Section {
                        modelRow(suggestion, highlighted: true)
                    } header: {
                        sectionHeader("Did you mean")
                    }
                    .listRowBackground(Ember.gold.opacity(0.10))
                }

                if showsDefault && !isSearching {
                    Section {
                        pickerRow(
                            name: "Default",
                            detail: defaultDetail,
                            monospacedDetail: false,
                            recency: nil,
                            selected: selectedModel == nil,
                            identifier: "launch-model-row-default"
                        ) { pick(nil) }
                        .id(Self.defaultRowId)
                    }
                    .listRowBackground(Ember.card)
                }

                if choices.models.isEmpty && !isSearching {
                    if loading {
                        statusRow {
                            HStack(spacing: 10) {
                                ProgressView().controlSize(.small)
                                Text("Loading models…")
                            }
                        }
                    } else if failed {
                        statusRow { Text("Couldn't load models. You can still enter an id.") }
                    }
                }

                if let suggestion = result.didYouMean, result.current == nil {
                    Section {
                        modelRow(suggestion, highlighted: true)
                    } header: {
                        sectionHeader("Did you mean")
                    }
                    .listRowBackground(Ember.gold.opacity(0.10))
                }
                if !result.listed.isEmpty {
                    Section {
                        ForEach(result.listed) { modelRow($0) }
                    } header: {
                        sectionHeader(listedHeading)
                    }
                    .listRowBackground(Ember.card)
                }
                if !result.history.isEmpty {
                    Section {
                        ForEach(result.history) { modelRow($0) }
                    } header: {
                        sectionHeader("Used before")
                    }
                    .listRowBackground(Ember.card)
                }
                if let custom = result.custom {
                    Section {
                        customRow(custom)
                    }
                    .listRowBackground(Ember.card)
                }
            }
            .listStyle(.insetGrouped)
            .listSectionSpacing(14)
            .emberListGround()
            // Open on the current choice, not the top of a long list. An
            // unlisted current id already leads the list.
            .onAppear {
                guard !isSearching, result.current == nil else { return }
                let target: String = selectedModel.map(Self.rowId) ?? Self.defaultRowId
                DispatchQueue.main.async { proxy.scrollTo(target, anchor: .center) }
            }
        }
        .searchable(
            text: $query,
            placement: .navigationBarDrawer(displayMode: .always),
            prompt: "Search or enter a model id"
        )
        .textInputAutocapitalization(.never)
        .autocorrectionDisabled(true)
        .onSubmit(of: .search) {
            // Return takes the first row on screen: the suggestion, then a
            // match, then the typed id itself.
            let result = filtered
            if let row = result.didYouMean ?? result.listed.first ?? result.history.first {
                pick(row.model)
            } else if let custom = result.custom {
                pick(custom)
            }
        }
        // The principal item draws the title; this names the bar for
        // accessibility and UI tests.
        .navigationTitle("Model")
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            ToolbarItem(placement: .principal) {
                VStack(spacing: 1) {
                    Text("Model")
                        .font(.headline)
                        .foregroundStyle(Ember.text)
                    Text("\(providerName) on \(machineName)")
                        .font(.caption)
                        .foregroundStyle(Ember.textMuted)
                        .lineLimit(1)
                }
                .accessibilityElement(children: .combine)
            }
        }
    }

    private static let defaultRowId = "model-row-default"
    private static func rowId(_ model: String) -> String { "model-row-\(model.lowercased())" }

    private func currentRow(_ id: String) -> some View {
        Button { pick(id) } label: {
            HStack(alignment: .center, spacing: 12) {
                VStack(alignment: .leading, spacing: 3) {
                    Text(id)
                        .font(.body.monospaced().weight(.semibold))
                        .foregroundStyle(Ember.text)
                        .lineLimit(1)
                        .truncationMode(.middle)
                    HStack(spacing: 5) {
                        Image(systemName: "exclamationmark.triangle.fill")
                            .font(.caption2)
                            .accessibilityHidden(true)
                        Text("Not on \(machineName)'s list. \(providerName) may reject it.")
                            .font(.caption)
                    }
                    .foregroundStyle(Ember.signalAttentionText)
                }
                Spacer(minLength: 8)
                Image(systemName: "checkmark")
                    .font(.footnote.weight(.bold))
                    .foregroundStyle(Ember.gold)
                    .accessibilityHidden(true)
            }
            .padding(.vertical, 2)
            .frame(maxWidth: .infinity, alignment: .leading)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityIdentifier("launch-model-row-current")
        .accessibilityAddTraits(.isSelected)
    }

    private func pick(_ model: String?) {
        onSelect(model)
        dismiss()
    }

    private func sectionHeader(_ title: String) -> some View {
        Text(title)
            .font(.caption.weight(.semibold))
            .foregroundStyle(Ember.textMuted)
            .textCase(nil)
    }

    private func statusRow<Content: View>(@ViewBuilder _ content: () -> Content) -> some View {
        content()
            .font(.subheadline)
            .foregroundStyle(Ember.textMuted)
            .listRowBackground(Ember.card)
    }

    private func modelRow(_ row: MachineModel, highlighted: Bool = false) -> some View {
        pickerRow(
            name: row.label,
            detail: Self.rowDetail(for: row, currentDeviceId: currentDeviceId, machineNamesByDeviceId: machineNamesByDeviceId),
            monospacedDetail: true,
            recency: Self.relativeRecency(row.lastUsedAt),
            selected: row.model.caseInsensitiveCompare(selectedModel ?? "") == .orderedSame,
            highlighted: highlighted,
            identifier: "launch-model-row-\(row.model)"
        ) { pick(row.model) }
        .id(Self.rowId(row.model))
    }

    private func pickerRow(
        name: String,
        detail: String?,
        monospacedDetail: Bool,
        recency: String?,
        selected: Bool,
        highlighted: Bool = false,
        identifier: String,
        action: @escaping () -> Void
    ) -> some View {
        Button(action: action) {
            HStack(alignment: .center, spacing: 12) {
                VStack(alignment: .leading, spacing: 3) {
                    Text(name)
                        .font(.body.weight(selected || highlighted ? .semibold : .regular))
                        .foregroundStyle(highlighted ? Ember.gold : Ember.text)
                        .lineLimit(1)
                    if let detail {
                        Text(detail)
                            .font(monospacedDetail ? .caption.monospaced() : .caption)
                            .foregroundStyle(Ember.textMuted)
                            .lineLimit(1)
                            .truncationMode(.middle)
                    }
                }
                Spacer(minLength: 8)
                if let recency {
                    Text(recency)
                        .font(.caption.monospacedDigit())
                        .foregroundStyle(Ember.textMuted)
                }
                Image(systemName: "checkmark")
                    .font(.footnote.weight(.bold))
                    .foregroundStyle(Ember.gold)
                    .opacity(selected ? 1 : 0)
                    .accessibilityHidden(true)
            }
            .padding(.vertical, 2)
            .frame(maxWidth: .infinity, alignment: .leading)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityIdentifier(identifier)
        .accessibilityAddTraits(selected ? .isSelected : [])
    }

    private func customRow(_ custom: String) -> some View {
        Button { pick(custom) } label: {
            HStack(alignment: .top, spacing: 12) {
                Image(systemName: "exclamationmark.triangle.fill")
                    .font(.footnote)
                    .foregroundStyle(Ember.signalAttention)
                    .padding(.top, 3)
                    .accessibilityHidden(true)
                VStack(alignment: .leading, spacing: 3) {
                    (Text("Use ") + Text("\u{201C}\(custom)\u{201D}").font(.body.monospaced()))
                        .foregroundStyle(Ember.text)
                        .lineLimit(1)
                        .truncationMode(.middle)
                    Text("Not on \(machineName)'s list. \(providerName) may reject it.")
                        .font(.caption)
                        .foregroundStyle(Ember.signalAttentionText)
                }
                Spacer(minLength: 0)
            }
            .padding(.vertical, 2)
            .frame(maxWidth: .infinity, alignment: .leading)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityIdentifier("launch-model-row-custom")
    }
}

/// A capsule that names the model a session sends next; taps open the picker.
struct ModelChip: View {
    let display: ModelChipDisplay
    let action: () -> Void

    var body: some View {
        Button(action: action) {
            HStack(spacing: 5) {
                if display.isUnlisted {
                    Circle()
                        .fill(Ember.signalAttention)
                        .frame(width: 6, height: 6)
                        .accessibilityHidden(true)
                } else {
                    Image(systemName: "cpu")
                        .font(.system(size: 9, weight: .semibold))
                        .foregroundStyle(Ember.textMuted)
                        .accessibilityHidden(true)
                }
                Text(display.title)
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(display.isUnlisted ? Ember.signalAttentionText : Ember.textSecondary)
                    .lineLimit(1)
                    .truncationMode(.middle)
                Image(systemName: "chevron.up.chevron.down")
                    .font(.system(size: 9, weight: .semibold))
                    .foregroundStyle(.secondary)
                    .accessibilityHidden(true)
            }
            .padding(.horizontal, 9)
            .padding(.vertical, 4)
            .background(Ember.well, in: Capsule())
            .overlay {
                Capsule().strokeBorder(
                    display.isUnlisted ? Ember.signalAttention.opacity(0.55) : Ember.hairline,
                    lineWidth: 1
                )
            }
        }
        .buttonStyle(.plain)
        .accessibilityLabel(display.isUnlisted ? "Model \(display.title), not on this machine's list" : "Model \(display.title)")
        .accessibilityIdentifier("session-model-chip")
    }
}

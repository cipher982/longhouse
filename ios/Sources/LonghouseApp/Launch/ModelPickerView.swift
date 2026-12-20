import SwiftUI

/// Pure reasoning-effort helpers shared by the model picker, split composer
/// capsule, and launch sheet.
enum ModelEffortStyle {
    static func formatLabel(_ effort: String) -> String {
        switch effort.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() {
        case "minimal": return "min"
        case "medium": return "med"
        default: return effort.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        }
    }

    static func signalBars(for effort: String?) -> Int {
        switch effort?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() ?? "" {
        case "", "off", "none": return 0
        case "minimal", "low": return 1
        case "medium", "auto": return 2
        default: return 3
        }
    }

    /// Match the row backing `configuredDefault` even when the CLI names its
    /// default only by label (e.g. Antigravity's `default.model == nil`, `label == "Gemini 4 Neon"`).
    static func defaultMatchingRow(in choices: MachineModelsResponse) -> MachineModel? {
        guard let cfg = choices.configuredDefault else { return nil }
        if let model = cfg.model, let row = choices.matchingRow(for: model) {
            return row
        }
        let target = ModelPickerQuery.normalize(cfg.label)
        guard !target.isEmpty else { return nil }
        return choices.models.first {
            ModelPickerQuery.normalize($0.label) == target || ModelPickerQuery.normalize($0.model) == target
        }
    }

    /// Resolve effective effort options for `selectedModel`, falling back to
    /// the configured default's matched row when `selectedModel` is nil.
    static func availableEfforts(for selectedModel: String?, in choices: MachineModelsResponse) -> [String] {
        if let row = choices.matchingRow(for: selectedModel) {
            return row.efforts
        }
        let trimmed = selectedModel?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        if trimmed.isEmpty, let defaultRow = defaultMatchingRow(in: choices), !defaultRow.efforts.isEmpty {
            return defaultRow.efforts
        }
        return choices.availableEfforts(for: selectedModel)
    }

    /// Resolve the wire `(model, effort)` pair when a user selects a model row.
    static func resolveSelection(
        row: MachineModel?,
        wireModel: String?,
        explicitEffort: String?,
        currentEffort: String?,
        choices: MachineModelsResponse
    ) -> (model: String?, effort: String?) {
        let cleanedExplicit = explicitEffort?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let cleanedCurrent = currentEffort?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()

        if let row, let variants = row.effortVariants, !variants.isEmpty {
            let picked: String? = {
                if let e = cleanedExplicit, !e.isEmpty, variants[e] != nil { return e }
                if let e = cleanedCurrent, !e.isEmpty, variants[e] != nil { return e }
                if let e = row.defaultEffort, variants[e] != nil { return e }
                return row.efforts.first { variants[$0] != nil }
            }()
            let resolvedWire = picked.flatMap { variants[$0] } ?? row.model
            return (model: resolvedWire, effort: nil)
        }

        let trimmedModel = wireModel?.trimmingCharacters(in: .whitespacesAndNewlines)
        let nextModel = (trimmedModel?.isEmpty == false) ? trimmedModel : nil
        // Returning to Default (nil model) clears explicit effort so the CLI's
        // configured default wins and variant harnesses never receive an orthogonal effort.
        guard let nextModel else {
            return (model: nil, effort: nil)
        }
        let levels = availableEfforts(for: nextModel, in: choices)
        guard !levels.isEmpty else { return (model: nextModel, effort: nil) }
        if let e = cleanedExplicit, !e.isEmpty, levels.contains(e) {
            return (model: nextModel, effort: e)
        }
        if let e = cleanedCurrent, !e.isEmpty, levels.contains(e) {
            return (model: nextModel, effort: e)
        }
        if let rowDefault = row?.defaultEffort, levels.contains(rowDefault) {
            return (model: nextModel, effort: rowDefault)
        }
        if let harnessDefault = choices.defaultEffort, levels.contains(harnessDefault) {
            return (model: nextModel, effort: harnessDefault)
        }
        return (model: nextModel, effort: nil)
    }

    /// Resolve the wire `(model, effort)` pair when a user changes ONLY the
    /// effort tier in the picker's reasoning control.
    static func resolveEffortSwitch(
        pickedEffort: String,
        selectedModel: String?,
        choices: MachineModelsResponse
    ) -> (model: String?, effort: String?, didChangeModel: Bool) {
        let level = pickedEffort.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let activeRow = choices.matchingRow(for: selectedModel)
            ?? ((selectedModel?.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ?? true)
                ? defaultMatchingRow(in: choices)
                : nil)
        if let row = activeRow, let variants = row.effortVariants, let wire = variants[level] {
            return (model: wire, effort: nil, didChangeModel: true)
        }
        return (model: selectedModel, effort: level.isEmpty ? nil : level, didChangeModel: false)
    }
}

/// What a model chip says: the picked row's name, optional upstream route pill,
/// active reasoning effort + supported effort tiers, or caution dot when unlisted.
struct ModelChipDisplay: Equatable {
    let title: String
    let route: String?
    let effort: String?
    let pinnedEffort: String?
    let efforts: [String]
    let isVariantEffort: Bool
    let isUnlisted: Bool

    init(
        title: String,
        route: String? = nil,
        effort: String? = nil,
        pinnedEffort: String? = nil,
        efforts: [String] = [],
        isVariantEffort: Bool = false,
        isUnlisted: Bool
    ) {
        self.title = title
        self.route = route
        self.effort = effort
        self.pinnedEffort = pinnedEffort
        self.efforts = efforts
        self.isVariantEffort = isVariantEffort
        self.isUnlisted = isUnlisted
    }

    static func resolve(
        model: String?,
        effort: String? = nil,
        choices: MachineModelsResponse,
        noModelTitle: String
    ) -> ModelChipDisplay {
        let value = model?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        let rawPinned = effort?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() ?? ""
        let efforts = ModelEffortStyle.availableEfforts(for: value.isEmpty ? nil : value, in: choices)
        let validExplicitPinned: String? =
            (!rawPinned.isEmpty && (efforts.isEmpty || efforts.contains(rawPinned))) ? rawPinned : nil
        let resolvedEffort = choices.resolvedEffort(
            for: value.isEmpty ? nil : value,
            explicitEffort: validExplicitPinned
        )

        guard !value.isEmpty else {
            let defaultRow = ModelEffortStyle.defaultMatchingRow(in: choices)
            let defaultTitle = choices.configuredDefault?.label ?? noModelTitle
            let defaultRoute = choices.configuredDefault?.upstreamProvider ?? defaultRow?.upstreamProvider
            let isVariant = !(defaultRow?.effortVariants?.isEmpty ?? true)
            return ModelChipDisplay(
                title: defaultTitle,
                route: defaultRoute,
                effort: resolvedEffort ?? defaultRow?.defaultEffort,
                pinnedEffort: isVariant ? nil : validExplicitPinned,
                efforts: efforts,
                isVariantEffort: isVariant,
                isUnlisted: false
            )
        }
        if let row = choices.matchingRow(for: value) {
            let isVariant = !(row.effortVariants?.isEmpty ?? true)
            return ModelChipDisplay(
                title: row.label,
                route: row.upstreamProvider,
                effort: resolvedEffort,
                pinnedEffort: isVariant ? resolvedEffort : validExplicitPinned,
                efforts: efforts,
                isVariantEffort: isVariant,
                isUnlisted: false
            )
        }
        // With no list yet there is nothing to doubt it against.
        return ModelChipDisplay(
            title: value,
            route: nil,
            effort: resolvedEffort,
            pinnedEffort: validExplicitPinned,
            efforts: efforts,
            isVariantEffort: false,
            isUnlisted: !choices.models.isEmpty
        )
    }
}

/// The picker's filter. Pure, so the "did you mean", recency grouping, and
/// custom-id rules are tested without a view.
struct ModelPickerQuery: Equatable {
    /// With no search typed: the selected id when no row has it (the one a
    /// failed run just used), shown first with a caution.
    var current: String? = nil
    var didYouMean: MachineModel?
    var recent: [MachineModel] = []
    var more: [MachineModel] = []
    var results: [MachineModel] = []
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

    static func filter(
        _ choices: MachineModelsResponse,
        query: String,
        selectedModel: String? = nil
    ) -> ModelPickerQuery {
        let all = choices.models
        let usedAt: (MachineModel) -> Date? = { $0.lastUsedAt.flatMap(LonghouseDateParser.parse) }
        let typed = query.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !typed.isEmpty else {
            // An id no row has leads the list, and a row it misspells sits
            // right under it. Everything else is ranked by recent use.
            let selected = selectedModel?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            let unlisted = !selected.isEmpty && !all.contains { $0.matches(modelId: selected) }
            let current = unlisted ? selected : nil
            let suggestion = current.flatMap { id in
                let normalizedId = normalize(id)
                return all.first {
                    normalize($0.model) == normalizedId || normalize($0.label) == normalizedId
                }
            }
            let candidates = all.filter { $0.model != suggestion?.model }
            let recent = candidates
                .filter { usedAt($0) != nil }
                .sorted { (usedAt($0) ?? .distantPast) > (usedAt($1) ?? .distantPast) }
                .prefix(4)
            let recentModels = Set(recent.map(\.model))
            return ModelPickerQuery(
                current: current,
                didYouMean: suggestion,
                recent: Array(recent),
                more: candidates.filter { !recentModels.contains($0.model) },
                custom: nil
            )
        }
        let needle = normalize(typed)
        let exact = all.contains { $0.matches(modelId: typed) }
        let suggestion = exact ? nil : all.first {
            normalize($0.model) == needle || normalize($0.label) == needle
        }
        let matches: (MachineModel) -> Bool = { row in
            guard row.model != suggestion?.model else { return false }
            if normalize(row.model).contains(needle) || normalize(row.label).contains(needle) {
                return true
            }
            if let route = row.upstreamProvider, normalize(route).contains(needle) {
                return true
            }
            if let variants = row.effortVariants,
               variants.values.contains(where: { normalize($0).contains(needle) }) {
                return true
            }
            return false
        }
        return ModelPickerQuery(
            didYouMean: suggestion,
            results: all.filter(matches),
            custom: exact ? nil : typed
        )
    }
}

/// Compact upstream route pill (e.g. `bedrock`, `cursor`, `openrouter`) shown
/// on multi-provider harnesses.
struct RoutePillBadge: View {
    let route: String
    var compact: Bool = false

    var body: some View {
        let badgeFont: Font = compact
            ? .system(size: 10, weight: .semibold, design: .monospaced)
            : .caption2.monospaced().weight(.semibold)
        Text(route)
            .font(badgeFont)
            .foregroundStyle(Ember.textSecondary)
            .padding(.horizontal, compact ? 5 : 6)
            .padding(.vertical, compact ? 1.5 : 2)
            .background(Ember.textMuted.opacity(0.14), in: Capsule())
            .lineLimit(1)
    }
}

/// Tiny 3-bar reasoning effort indicator matching the web model capsule.
struct EffortSignalBars: View {
    let effort: String?
    var activeColor: Color = Ember.gold

    var body: some View {
        let level = ModelEffortStyle.signalBars(for: effort)
        HStack(alignment: .bottom, spacing: 1.5) {
            ForEach(0..<3, id: \.self) { index in
                RoundedRectangle(cornerRadius: 0.75)
                    .fill(index < level ? activeColor : Ember.textMuted.opacity(0.32))
                    .frame(width: 2, height: CGFloat(4) + CGFloat(index) * 2.5)
            }
        }
        .frame(height: 9.5, alignment: .bottom)
        .accessibilityHidden(true)
    }
}

/// The one model picker: the launch sheet pushes it, a session presents it
/// in a sheet. Rows come from the server in order; this view holds no
/// provider knowledge.
struct ModelPickerView: View {
    @Environment(\.dismiss) private var dismiss

    let choices: MachineModelsResponse
    let selectedModel: String?
    let selectedEffort: String?
    let providerName: String
    let currentDeviceId: String?
    let machineNamesByDeviceId: [String: String]
    /// A live session keeps "Default" (no model: it goes on with the one it
    /// has). A launch offers it only when the machine named its default.
    let allowsDefault: Bool
    let loading: Bool
    let failed: Bool
    let onSelect: (String?) -> Void
    let onSelectWithEffort: ((String?, String?) -> Void)?

    @State private var query: String

    init(
        choices: MachineModelsResponse,
        selectedModel: String?,
        selectedEffort: String? = nil,
        providerName: String,
        currentDeviceId: String? = nil,
        machineNamesByDeviceId: [String: String] = [:],
        allowsDefault: Bool = true,
        loading: Bool = false,
        failed: Bool = false,
        initialQuery: String = "",
        onSelect: @escaping (String?) -> Void = { _ in },
        onSelectWithEffort: ((String?, String?) -> Void)? = nil
    ) {
        self.choices = choices
        self.selectedModel = selectedModel
        self.selectedEffort = selectedEffort
        self.providerName = providerName
        self.currentDeviceId = currentDeviceId
        self.machineNamesByDeviceId = machineNamesByDeviceId
        self.allowsDefault = allowsDefault
        self.loading = loading
        self.failed = failed
        self.onSelect = onSelect
        self.onSelectWithEffort = onSelectWithEffort
        _query = State(initialValue: initialQuery)
    }

    private var machineName: String { Self.machineName(currentDeviceId, names: machineNamesByDeviceId) }
    private var showsDefault: Bool { allowsDefault || choices.configuredDefault != nil }
    private var normalizedSelectedModel: String? {
        let trimmed = selectedModel?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        return trimmed.isEmpty ? nil : trimmed
    }
    private var filtered: ModelPickerQuery {
        ModelPickerQuery.filter(choices, query: query, selectedModel: normalizedSelectedModel)
    }
    private var isSearching: Bool { !query.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty }
    private var selectedRow: MachineModel? { choices.matchingRow(for: normalizedSelectedModel) }
    private var defaultMatchingRow: MachineModel? { ModelEffortStyle.defaultMatchingRow(in: choices) }
    private var activeEfforts: [String] {
        ModelEffortStyle.availableEfforts(for: normalizedSelectedModel, in: choices)
    }
    private var activeEffort: String? {
        choices.resolvedEffort(for: normalizedSelectedModel, explicitEffort: selectedEffort)
    }
    private var isVariantSelection: Bool {
        if let row = selectedRow { return !(row.effortVariants?.isEmpty ?? true) }
        if normalizedSelectedModel == nil, let row = defaultMatchingRow {
            return !(row.effortVariants?.isEmpty ?? true)
        }
        return false
    }
    private var hasExplicitEffort: Bool {
        guard !isVariantSelection else { return false }
        let cleaned = selectedEffort?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() ?? ""
        guard !cleaned.isEmpty else { return false }
        return activeEfforts.isEmpty || activeEfforts.contains(cleaned)
    }
    private var effectiveDefaultEffort: String? {
        if let row = selectedRow, let effort = row.defaultEffort { return effort }
        if normalizedSelectedModel == nil {
            if let effort = choices.configuredDefault?.effort, !effort.isEmpty { return effort }
            if let effort = defaultMatchingRow?.defaultEffort { return effort }
        }
        return choices.defaultEffort
    }
    private var reasoningIndex: Int {
        let value = activeEffort ?? effectiveDefaultEffort ?? activeEfforts.first
        return value.flatMap { activeEfforts.firstIndex(of: $0) } ?? 0
    }
    private var showsReasoning: Bool {
        onSelectWithEffort != nil && !activeEfforts.isEmpty
    }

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

    private var defaultDetail: String {
        if let cfg = choices.configuredDefault {
            var parts: [String] = []
            if let route = cfg.upstreamProvider, !route.isEmpty {
                parts.append(route)
            }
            parts.append(cfg.label)
            if let eff = cfg.effort, !eff.isEmpty {
                parts.append(ModelEffortStyle.formatLabel(eff))
            }
            return "\(parts.joined(separator: " · ")) · from \(providerName)'s config"
        }
        return "\(providerName)'s config on \(machineName) decides"
    }

    private func isReasoningLevelActive(_ level: String) -> Bool {
        if isVariantSelection { return level == activeEffort }
        if hasExplicitEffort { return level == activeEffort }
        return level == effectiveDefaultEffort
    }

    private var reasoningDock: some View {
        let count = activeEfforts.count
        let currentLabel: String = {
            if isVariantSelection || hasExplicitEffort { return activeEffort.map(ModelEffortStyle.formatLabel) ?? "" }
            return "Default"
        }()
        let defaultLabel: String = {
            if let effort = effectiveDefaultEffort { return "Model default: \(ModelEffortStyle.formatLabel(effort))" }
            return "Provider default"
        }()
        return VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 8) {
                Text("Reasoning")
                    .font(.subheadline.weight(.semibold))
                    .foregroundStyle(Ember.text)
                if let name = selectedRow?.label ?? (normalizedSelectedModel == nil ? defaultMatchingRow?.label : nil) {
                    Text(name)
                        .font(.caption)
                        .foregroundStyle(Ember.textMuted)
                        .lineLimit(1)
                        .truncationMode(.middle)
                }
                Spacer(minLength: 8)
                if !isVariantSelection {
                    Button {
                        applyEffort(nil)
                    } label: {
                        Text("Default")
                            .font(.caption.weight(hasExplicitEffort ? .medium : .semibold))
                            .foregroundStyle(hasExplicitEffort ? Ember.textSecondary : Ember.gold)
                            .padding(.horizontal, 9)
                            .padding(.vertical, 4)
                            .background(hasExplicitEffort ? Ember.well : Ember.gold.opacity(0.14), in: Capsule())
                            .overlay {
                                Capsule().strokeBorder(
                                    hasExplicitEffort ? Ember.hairline : Ember.gold.opacity(0.55),
                                    lineWidth: 1
                                )
                            }
                    }
                    .buttonStyle(.plain)
                    .accessibilityIdentifier("launch-model-reasoning-default")
                    .accessibilityAddTraits(hasExplicitEffort ? [] : .isSelected)
                }
            }
            if count <= 3 {
                HStack(spacing: 6) {
                    ForEach(activeEfforts, id: \.self) { level in
                        let isActive = isReasoningLevelActive(level)
                        Button {
                            applyEffort(level)
                        } label: {
                            Text(ModelEffortStyle.formatLabel(level))
                                .font(.caption.weight(isActive ? .semibold : .medium))
                                .foregroundStyle(isActive ? Ember.gold : Ember.textSecondary)
                                .frame(maxWidth: .infinity)
                                .frame(height: 30)
                                .background(isActive ? Ember.gold.opacity(0.14) : Ember.well, in: RoundedRectangle(cornerRadius: 7))
                                .overlay {
                                    RoundedRectangle(cornerRadius: 7).strokeBorder(
                                        isActive ? Ember.gold.opacity(0.55) : Ember.hairline,
                                        lineWidth: 1
                                    )
                                }
                        }
                        .buttonStyle(.plain)
                        .accessibilityIdentifier("launch-model-effort-\(level)")
                        .accessibilityAddTraits(isActive ? .isSelected : [])
                    }
                }
            } else {
                Slider(
                    value: Binding(
                        get: { Double(reasoningIndex) },
                        set: { raw in
                            let index = min(max(Int(raw.rounded()), 0), count - 1)
                            if index != reasoningIndex {
                                applyEffort(activeEfforts[index])
                            }
                        }
                    ),
                    in: 0...Double(max(1, count - 1)),
                    step: 1
                )
                .tint(Ember.gold)
                .accessibilityLabel("Reasoning effort")
                .accessibilityValue(ModelEffortStyle.formatLabel(activeEffort ?? effectiveDefaultEffort ?? activeEfforts[reasoningIndex]))
                .accessibilityIdentifier("launch-model-effort-slider")
                HStack(spacing: 2) {
                    ForEach(Array(activeEfforts.enumerated()), id: \.offset) { index, level in
                        let isActive = isReasoningLevelActive(level)
                        Button {
                            applyEffort(level)
                        } label: {
                            Text(ModelEffortStyle.formatLabel(level))
                                .font(.system(size: 10, weight: isActive ? .semibold : .regular))
                                .foregroundStyle(isActive ? Ember.gold : Ember.textMuted)
                                .lineLimit(1)
                                .minimumScaleFactor(0.75)
                                .frame(maxWidth: .infinity, alignment: index == 0 ? .leading : (index == count - 1 ? .trailing : .center))
                        }
                        .buttonStyle(.plain)
                        .accessibilityIdentifier("launch-model-effort-\(level)")
                        .accessibilityAddTraits(isActive ? .isSelected : [])
                    }
                }
            }
            HStack(spacing: 8) {
                Text(currentLabel)
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(Ember.text)
                Spacer(minLength: 8)
                Text(defaultLabel)
                    .font(.caption)
                    .foregroundStyle(Ember.textMuted)
            }
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 10)
        .background(Ember.card)
        .overlay(alignment: .top) {
            Rectangle().fill(Ember.hairline).frame(height: 1)
        }
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("launch-model-reasoning")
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
                            route: nil,
                            detail: defaultDetail,
                            monospacedDetail: false,
                            recency: nil,
                            selected: selectedModel == nil,
                            identifier: "launch-model-row-default"
                        ) { pick(model: nil, row: nil, explicitEffort: nil) }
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
                if isSearching {
                    if !result.results.isEmpty {
                        Section {
                            ForEach(result.results) { modelRow($0) }
                        } header: {
                            sectionHeader("Results")
                        }
                        .listRowBackground(Ember.card)
                    }
                } else {
                    if !result.recent.isEmpty {
                        Section {
                            ForEach(result.recent) { modelRow($0) }
                        } header: {
                            sectionHeader("Recent")
                        }
                        .listRowBackground(Ember.card)
                    }
                    if !result.more.isEmpty {
                        Section {
                            ForEach(result.more) { modelRow($0) }
                        } header: {
                            sectionHeader(result.recent.isEmpty ? "Models" : "More models")
                        }
                        .listRowBackground(Ember.card)
                    }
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
            .safeAreaInset(edge: .bottom, spacing: 0) {
                if showsReasoning {
                    reasoningDock
                }
            }
            // Open on the current choice, not the top of a long list. An
            // unlisted current id already leads the list.
            .onAppear {
                guard !isSearching, result.current == nil else { return }
                let matched = choices.matchingRow(for: selectedModel)
                let target: String = (matched?.model ?? selectedModel).map(Self.rowId) ?? Self.defaultRowId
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
            if let row = result.didYouMean ?? result.results.first ?? result.recent.first ?? result.more.first {
                pick(model: row.model, row: row, explicitEffort: nil)
            } else if let custom = result.custom {
                pick(model: custom, row: nil, explicitEffort: nil)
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
            if onSelectWithEffort != nil {
                ToolbarItem(placement: .confirmationAction) {
                    Button("Done") { dismiss() }
                        .accessibilityIdentifier("launch-model-done")
                }
            }
        }
    }

    private static let defaultRowId = "model-row-default"
    private static func rowId(_ model: String) -> String { "model-row-\(model.lowercased())" }

    private func currentRow(_ id: String) -> some View {
        Button { pick(model: id, row: nil, explicitEffort: nil) } label: {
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

    private func pick(model: String?, row: MachineModel?, explicitEffort: String?) {
        let resolved = ModelEffortStyle.resolveSelection(
            row: row,
            wireModel: model,
            explicitEffort: explicitEffort,
            currentEffort: activeEffort,
            choices: choices
        )
        if let onSelectWithEffort {
            // Keep the picker open so the reasoning dock can adjust the new model.
            onSelectWithEffort(resolved.model, resolved.effort)
            return
        }
        onSelect(resolved.model)
        dismiss()
    }

    private func applyEffort(_ level: String?) {
        guard let level else {
            if let onSelectWithEffort {
                onSelectWithEffort(normalizedSelectedModel, nil)
            } else {
                onSelect(normalizedSelectedModel)
            }
            return
        }
        let resolved = ModelEffortStyle.resolveEffortSwitch(
            pickedEffort: level,
            selectedModel: normalizedSelectedModel,
            choices: choices
        )
        if let onSelectWithEffort {
            onSelectWithEffort(resolved.model, resolved.effort)
        } else {
            onSelect(resolved.model)
        }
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
        let isSelected = selectedModel.map { row.matches(modelId: $0) } ?? false
        return pickerRow(
            name: row.label,
            route: row.upstreamProvider,
            detail: Self.rowDetail(for: row, currentDeviceId: currentDeviceId, machineNamesByDeviceId: machineNamesByDeviceId),
            monospacedDetail: true,
            recency: Self.relativeRecency(row.lastUsedAt),
            selected: isSelected,
            highlighted: highlighted,
            caution: row.source == .history,
            identifier: "launch-model-row-\(row.model)"
        ) {
            pick(model: row.model, row: row, explicitEffort: nil)
        }
        .id(Self.rowId(row.model))
    }

    private func pickerRow(
        name: String,
        route: String?,
        detail: String?,
        monospacedDetail: Bool,
        recency: String?,
        selected: Bool,
        highlighted: Bool = false,
        caution: Bool = false,
        identifier: String,
        action: @escaping () -> Void
    ) -> some View {
        Button(action: action) {
            HStack(alignment: .center, spacing: 12) {
                VStack(alignment: .leading, spacing: 3) {
                    HStack(spacing: 6) {
                        if caution {
                            Circle()
                                .fill(Ember.signalAttention)
                                .frame(width: 6, height: 6)
                                .accessibilityHidden(true)
                        }
                        Text(name)
                            .font(.body.weight(selected || highlighted ? .semibold : .regular))
                            .foregroundStyle(highlighted ? Ember.gold : Ember.text)
                            .lineLimit(1)
                            .truncationMode(.middle)
                        if let route, !route.isEmpty {
                            RoutePillBadge(route: route)
                        }
                    }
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
        Button { pick(model: custom, row: nil, explicitEffort: nil) } label: {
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

/// One combined capsule in the session composer. Tapping it opens the model
/// picker, where reasoning is adjusted for the selected model.
struct ModelChip: View {
    let display: ModelChipDisplay
    let action: () -> Void

    private var showsEffort: Bool { !display.efforts.isEmpty }

    var body: some View {
        Button(action: action) {
            HStack(spacing: 5) {
                if display.isUnlisted {
                    Circle()
                        .fill(Ember.signalAttention)
                        .frame(width: 6, height: 6)
                        .accessibilityHidden(true)
                } else if !showsEffort {
                    Image(systemName: "cpu")
                        .font(.system(size: 9, weight: .semibold))
                        .foregroundStyle(Ember.textMuted)
                        .accessibilityHidden(true)
                }
                if let route = display.route, !route.isEmpty {
                    RoutePillBadge(route: route, compact: true)
                }
                Text(display.title)
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(display.isUnlisted ? Ember.signalAttentionText : Ember.textSecondary)
                    .lineLimit(1)
                    .truncationMode(.middle)
                if showsEffort {
                    Rectangle()
                        .fill(Ember.hairline)
                        .frame(width: 1, height: 12)
                        .padding(.horizontal, 1)
                        .accessibilityHidden(true)
                    EffortSignalBars(effort: display.effort)
                    Text(display.effort.map(ModelEffortStyle.formatLabel) ?? "default")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(display.effort != nil ? Ember.gold : Ember.textSecondary)
                        .lineLimit(1)
                }
                Image(systemName: "chevron.up.chevron.down")
                    .font(.system(size: 9, weight: .semibold))
                    .foregroundStyle(.secondary)
                    .accessibilityHidden(true)
            }
            .padding(.horizontal, 9)
            .padding(.vertical, 4)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(
            "\(display.isUnlisted ? "Model \(display.title), not on this machine's list" : "Model \(display.title)")\(showsEffort ? ", reasoning \(display.effort ?? "default")" : "")"
        )
        .accessibilityIdentifier("session-model-chip")
        .background(Ember.well, in: Capsule())
        .overlay {
            Capsule().strokeBorder(
                display.isUnlisted ? Ember.signalAttention.opacity(0.55) : Ember.hairline,
                lineWidth: 1
            )
        }
    }
}

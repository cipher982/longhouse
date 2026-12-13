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

    /// Resolve the wire `(model, effort)` pair when a user selects a model row
    /// (optionally tapping one of its inline effort pills).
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
    /// effort tier from the split capsule or launch Reasoning menu.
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

/// The picker's filter. Pure, so the "did you mean", route filter, and custom-id
/// rules are tested without a view.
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

    static func filter(
        _ choices: MachineModelsResponse,
        query: String,
        selectedModel: String? = nil,
        routeFilter: String? = nil
    ) -> ModelPickerQuery {
        let activeRoute = routeFilter?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let filteredModels: [MachineModel] = {
            guard let activeRoute, !activeRoute.isEmpty else { return choices.models }
            return choices.models.filter {
                ($0.upstreamProvider?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() ?? "") == activeRoute
            }
        }()
        let listedPool = filteredModels.filter { $0.source == .machine }
        let historyPool = filteredModels.filter { $0.source == .history }

        let typed = query.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !typed.isEmpty else {
            // An id no row has leads the list (when not filtered by route),
            // and a row it misspells sits right under it.
            let selected = selectedModel?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            let unlisted = (activeRoute == nil || activeRoute?.isEmpty == true)
                && !selected.isEmpty
                && !choices.models.contains { $0.matches(modelId: selected) }
            let current = unlisted ? selected : nil
            let suggestion = current.flatMap { id in
                let normalizedId = normalize(id)
                return choices.models.first {
                    normalize($0.model) == normalizedId || normalize($0.label) == normalizedId
                }
            }
            return ModelPickerQuery(
                current: current,
                didYouMean: suggestion,
                listed: listedPool.filter { $0.model != suggestion?.model },
                history: historyPool.filter { $0.model != suggestion?.model },
                custom: nil
            )
        }
        let needle = normalize(typed)
        let exact = filteredModels.contains { $0.matches(modelId: typed) }
        let suggestion = exact ? nil : filteredModels.first {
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
            listed: listedPool.filter(matches),
            history: historyPool.filter(matches),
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

/// Tiny 3-bar reasoning effort indicator matching the web split capsule.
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
    @State private var routeFilter: String?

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
        initialRouteFilter: String? = nil,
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
        _routeFilter = State(initialValue: initialRouteFilter)
    }

    private var machineName: String { Self.machineName(currentDeviceId, names: machineNamesByDeviceId) }
    private var showsDefault: Bool { allowsDefault || choices.configuredDefault != nil }
    private var distinctRoutes: [String] { choices.distinctRoutes }
    private var filtered: ModelPickerQuery {
        ModelPickerQuery.filter(choices, query: query, selectedModel: selectedModel, routeFilter: routeFilter)
    }
    private var isSearching: Bool { !query.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty }
    private var activeEffort: String? {
        choices.resolvedEffort(for: selectedModel, explicitEffort: selectedEffort)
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

    private var listedHeading: String {
        let listedOn = choices.listed.first?.deviceId
        if let listedOn, listedOn != currentDeviceId {
            return "Listed on \(Self.machineName(listedOn, names: machineNamesByDeviceId))"
        }
        return "On \(machineName)"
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

    var body: some View {
        let result = filtered
        ScrollViewReader { proxy in
            List {
                if distinctRoutes.count > 1 {
                    Section {
                        routeFilterStrip
                    }
                    .listRowInsets(EdgeInsets(top: 6, leading: 12, bottom: 6, trailing: 12))
                    .listRowBackground(Color.clear)
                }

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

                if showsDefault && !isSearching && routeFilter == nil {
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
            if let row = result.didYouMean ?? result.listed.first ?? result.history.first {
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
        }
    }

    private var routeFilterStrip: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 6) {
                routeFilterButton(title: "All", route: nil)
                ForEach(distinctRoutes, id: \.self) { route in
                    routeFilterButton(title: route, route: route)
                }
            }
        }
        .accessibilityIdentifier("launch-model-route-filters")
    }

    private func routeFilterButton(title: String, route: String?) -> some View {
        let isSelected = routeFilter == route
        return Button {
            routeFilter = route
        } label: {
            Text(title)
                .font(.caption.weight(isSelected ? .semibold : .medium))
                .foregroundStyle(isSelected ? Ember.gold : Ember.textSecondary)
                .padding(.horizontal, 10)
                .padding(.vertical, 5)
                .background(isSelected ? Ember.gold.opacity(0.14) : Ember.card, in: Capsule())
                .overlay {
                    Capsule().strokeBorder(isSelected ? Ember.gold.opacity(0.55) : Ember.hairline, lineWidth: 1)
                }
        }
        .buttonStyle(.plain)
        .accessibilityIdentifier("launch-model-route-\(route ?? "all")")
        .accessibilityAddTraits(isSelected ? .isSelected : [])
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
            onSelectWithEffort(resolved.model, resolved.effort)
        } else {
            onSelect(resolved.model)
        }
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
        let isSelected = selectedModel.map { row.matches(modelId: $0) } ?? false
        let showEffortPills = onSelectWithEffort != nil && !row.efforts.isEmpty
        return VStack(alignment: .leading, spacing: 8) {
            pickerRow(
                name: row.label,
                route: row.upstreamProvider,
                detail: Self.rowDetail(for: row, currentDeviceId: currentDeviceId, machineNamesByDeviceId: machineNamesByDeviceId),
                monospacedDetail: true,
                recency: Self.relativeRecency(row.lastUsedAt),
                selected: isSelected,
                highlighted: highlighted,
                identifier: "launch-model-row-\(row.model)"
            ) {
                pick(model: row.model, row: row, explicitEffort: nil)
            }
            if showEffortPills {
                inlineEffortPills(for: row, isRowSelected: isSelected)
            }
        }
        .id(Self.rowId(row.model))
    }

    private func inlineEffortPills(for row: MachineModel, isRowSelected: Bool) -> some View {
        let highlightedEffort: String? = isRowSelected
            ? (row.variantEffort(for: selectedModel) ?? activeEffort ?? row.defaultEffort)
            : row.defaultEffort
        return ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 5) {
                ForEach(row.efforts, id: \.self) { level in
                    let isActive = isRowSelected && highlightedEffort == level
                    Button {
                        pick(model: row.model, row: row, explicitEffort: level)
                    } label: {
                        Text(ModelEffortStyle.formatLabel(level))
                            .font(.caption2.weight(isActive ? .semibold : .medium))
                            .foregroundStyle(isActive ? Ember.gold : Ember.textMuted)
                            .padding(.horizontal, 7)
                            .padding(.vertical, 3)
                            .background(isActive ? Ember.gold.opacity(0.14) : Ember.well, in: Capsule())
                            .overlay {
                                Capsule().strokeBorder(
                                    isActive ? Ember.gold.opacity(0.55) : Ember.hairline,
                                    lineWidth: 0.75
                                )
                            }
                    }
                    .buttonStyle(.plain)
                    .accessibilityIdentifier("launch-model-effort-\(row.model)-\(level)")
                }
            }
        }
    }

    private func pickerRow(
        name: String,
        route: String?,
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
                    HStack(spacing: 6) {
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

/// Direction B split capsule in the session composer: left half opens the Model
/// picker (with optional upstream route badge), right half opens an instant
/// native menu for reasoning effort whenever the selected model supports tiers.
struct ModelChip: View {
    let display: ModelChipDisplay
    let action: () -> Void
    var onEffortSelect: ((String?) -> Void)? = nil

    private var showsEffortSegment: Bool {
        !display.efforts.isEmpty && onEffortSelect != nil
    }

    var body: some View {
        HStack(spacing: 0) {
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
                    if let route = display.route, !route.isEmpty {
                        RoutePillBadge(route: route, compact: true)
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
                .padding(.leading, 9)
                .padding(.trailing, showsEffortSegment ? 7 : 9)
                .padding(.vertical, 4)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityLabel(
                display.isUnlisted
                    ? "Model \(display.title), not on this machine's list"
                    : "Model \(display.title)"
            )
            .accessibilityIdentifier("session-model-chip")

            if showsEffortSegment, let onEffortSelect {
                Rectangle()
                    .fill(Ember.hairline)
                    .frame(width: 1, height: 14)
                    .accessibilityHidden(true)

                Menu {
                    if !display.isVariantEffort {
                        Button {
                            onEffortSelect(nil)
                        } label: {
                            if display.pinnedEffort == nil || display.effort == nil {
                                Label("Default", systemImage: "checkmark")
                            } else {
                                Text("Default")
                            }
                        }
                        Divider()
                    }
                    ForEach(display.efforts, id: \.self) { level in
                        let isSelected = display.isVariantEffort
                            ? (display.effort == level)
                            : (display.pinnedEffort != nil && display.effort == level)
                        Button {
                            onEffortSelect(level)
                        } label: {
                            if isSelected {
                                Label(ModelEffortStyle.formatLabel(level), systemImage: "checkmark")
                            } else {
                                Text(ModelEffortStyle.formatLabel(level))
                            }
                        }
                    }
                } label: {
                    HStack(spacing: 4) {
                        EffortSignalBars(effort: display.effort)
                        Text(display.effort.map(ModelEffortStyle.formatLabel) ?? "default")
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(display.effort != nil ? Ember.gold : Ember.textSecondary)
                            .lineLimit(1)
                    }
                    .padding(.horizontal, 8)
                    .padding(.vertical, 4)
                    .contentShape(Rectangle())
                }
                .accessibilityLabel("Reasoning effort \(display.effort ?? "default")")
                .accessibilityIdentifier("session-effort-chip")
            }
        }
        .background(Ember.well, in: Capsule())
        .overlay {
            Capsule().strokeBorder(
                display.isUnlisted ? Ember.signalAttention.opacity(0.55) : Ember.hairline,
                lineWidth: 1
            )
        }
    }
}

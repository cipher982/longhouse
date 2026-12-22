import SwiftUI
import PhotosUI
import UIKit

@MainActor
struct SessionView: View {
    let sessionId: String
    let fallbackTitle: String
    let fallbackSubtitle: String?
    let onTranscriptDiagnostics: ((RenderBeaconReporter.WebKitDiagnostics) -> Void)?
    /// Pushes a worker transcript. Owned by the navigation stack, not this view.
    var onOpenSubagent: ((String) -> Void)? = nil
    /// Opens a newly created Console route from an in-session handoff.
    var onOpenSession: ((String) -> Void)? = nil

    @EnvironmentObject var appState: AppState
    @Environment(\.scenePhase) private var scenePhase
    @Environment(\.openURL) private var openURL
    @Environment(\.dismiss) private var dismiss
    @StateObject private var viewModel = SessionViewModel()
    @StateObject private var liveActivityManager = SessionLiveActivityManager()
    @State private var composerText: String = ""
    /// Counts sends, so the transcript follows the reader's own message.
    @State private var followRevision = 0
    @State private var composerModel: String?
    @State private var composerModelSessionId: String?
    @State private var composerModelWasChosen = false
    @State private var composerModelChoiceVersion = 0
    @State private var composerEffort: String?
    @State private var composerEffortWasChosen = false
    @State private var composerEffortChoiceVersion = 0
    @ObservedObject private var modelCatalogs = MachineModelCatalogStore.shared
    /// The failed run whose "Pick another model" was answered; its row hides.
    @State private var anotherModelChosenForRunId: String?
    /// Set when the picker opened from the failed-run row: a pick also puts
    /// the last message back in an empty composer.
    @State private var modelPickerRefillsLastMessage = false
    @FocusState private var composerFocused: Bool
    @StateObject private var attachmentStore = ComposerAttachmentStore()
    @State private var pickerSelection: [PhotosPickerItem] = []
    private struct HandoffSheetRequest: Identifiable {
        let id = UUID()
        let initialAgent: String?
    }

    @State private var isShowingPhotoPicker: Bool = false
    @State private var handoffRequest: HandoffSheetRequest?
    @State private var isShowingModelPicker: Bool = false
    @State private var isShowingSubagents = false
    @State private var isShowingBugReport = false
    @State private var bugReportAutoStartFix = false
    @State private var isShowingBugReportSavedAlert = false
    @State private var bugReportSavedPending = false
    @State private var bugReportSessionToOpen: String?
    @State private var branchedSessionRoute: SessionRoute?
    @State private var isShowingBranchSheet = false
    @State private var bugReportScreenshot: Data?
    @State private var bugReportContextJSON = Data("{}".utf8)
    @State private var editingClientRequestId: String?
    @State private var isLoadingPickerItems: Bool = false
    /// The tray image open full screen, if any.
    @State private var previewingAttachment: ComposerAttachment?
    /// Whether the system clipboard holds an image. Checking does not trigger
    /// the paste-permission prompt; only reading the image does.
    @State private var clipboardHasImages: Bool = UIPasteboard.general.hasImages
    @State private var dismissedRecapKey: String?
    init(
        sessionId: String,
        fallbackTitle: String,
        fallbackSubtitle: String? = nil,
        viewModel: SessionViewModel = SessionViewModel(),
        onTranscriptDiagnostics: ((RenderBeaconReporter.WebKitDiagnostics) -> Void)? = nil,
        onOpenSubagent: ((String) -> Void)? = nil,
        onOpenSession: ((String) -> Void)? = nil
    ) {
        self.sessionId = sessionId
        self.fallbackTitle = fallbackTitle
        self.fallbackSubtitle = fallbackSubtitle
        self.onTranscriptDiagnostics = onTranscriptDiagnostics
        self.onOpenSubagent = onOpenSubagent
        self.onOpenSession = onOpenSession
        _viewModel = StateObject(wrappedValue: viewModel)
    }

    var body: some View {
        // Let SwiftUI's safe-area inset own both composer clearance and keyboard
        // avoidance. The previous GeometryReader -> safe-area -> DOM-padding
        // feedback loop repeatedly resized and repinned WebKit while the user was
        // trying to focus the composer.
        transcript
        .safeAreaInset(edge: .top, spacing: 0) {
            // A bar over a scrolling transcript needs its own bottom edge, or
            // the text sliding under it reads as part of the banner.
            VStack(spacing: 0) {
                if let syncWarning = viewModel.detail?.syncWarning {
                    SessionSyncWarningBanner(warning: syncWarning)
                        .background(.bar)
                    Divider()
                }
                if let recap = activeRecap {
                    SessionRecapBanner(
                        recap: recap,
                        usage: viewModel.detail?.usageLatest,
                        detail: viewModel.detail,
                        onDismiss: {
                            dismissedRecapKey = recapKey(for: recap)
                        }
                    )
                    .background(.bar)
                    Divider()
                } else if viewModel.detail?.usageLatest != nil || hasTopHudDetails {
                    SessionUsageChip(
                        usage: viewModel.detail?.usageLatest,
                        detail: viewModel.detail
                    )
                    .padding(.vertical, 5)
                    .background(.bar)
                    Divider()
                }
            }
        }
        .safeAreaInset(edge: .bottom, spacing: 0) {
            bottomChrome
                .frame(maxWidth: .infinity)
        }
        .background(Ember.page.ignoresSafeArea())
        // The principal toolbar item owns the visible title surface. Keep a
        // stable fallback navigation title for the Back label; never bind the
        // navigation title to detail so it cannot resize during the push.
        .navigationTitle(fallbackTitle)
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            ToolbarItem(placement: .principal) {
                HStack(spacing: 6) {
                    SessionNavigationHeader(
                        title: viewModel.detail?.displayTitle ?? fallbackTitle,
                        subtitle: viewModel.detail?.identitySubtitle ?? fallbackSubtitle,
                        goalChipText: viewModel.detail?.goal?.trimmedObjective != nil
                            ? viewModel.detail?.goal?.headerChipLabel()
                            : nil
                    )
                    if viewModel.roster.activeCount > 0 {
                        SubagentBadge(count: viewModel.roster.activeCount) {
                            isShowingSubagents = true
                        }
                    }
                }
                .frame(maxWidth: 260)
            }
            // Keep one trailing toolbar slot mounted for the entire push. The
            // loading glyph is the bounded placeholder; replacing its content
            // does not insert a second control over the destination title.
            ToolbarItem(placement: .topBarTrailing) {
                overflowMenu
            }
        }
        .task(id: viewModel.roster.nextDeadline) {
            await viewModel.expireSubagents(at: viewModel.roster.nextDeadline)
        }
        .task(id: sessionId) {
            // The timeline owns the warm spare. A session route must issue its
            // primary request immediately; constructing WebKit here would
            // consume the same main-actor slice before the first network byte.
            await viewModel.start(sessionId: sessionId, appState: appState)
            synchronizeComposerModelFromSessionIfUnchosen()
            await viewModel.acknowledgeUnreadIfNeeded(
                sessionId: sessionId,
                appState: appState,
                sceneIsActive: scenePhase == .active
            )
        }
        .onDisappear {
            // The full-screen roster reads this route's live updates.
            if !isShowingSubagents { viewModel.pauseRealtime() }
        }
        .onChange(of: sessionId) { _, _ in
            isShowingSubagents = false
            composerModel = nil
            composerModelSessionId = nil
            composerModelWasChosen = false
            composerEffort = nil
            composerEffortWasChosen = false
        }

        .onChange(of: viewModel.detail?.selectedModel) { _, _ in
            synchronizeComposerModelFromSessionIfUnchosen()
        }
        .onChange(of: viewModel.detail?.selectedEffort) { _, _ in
            synchronizeComposerModelFromSessionIfUnchosen()
        }
        .onChange(of: viewModel.detail?.usageLatest?.effort) { _, _ in
            synchronizeComposerModelFromSessionIfUnchosen()
        }
        // Prefetch the machine's model catalog so the chip names the model
        // and the picker opens on rows, not a spinner.
        .task(id: composerModelDeviceId) { await refreshComposerModels() }
        .onChange(of: scenePhase) { _, newPhase in
            // SSE over URLSession is foreground-only per Apple's contract.
            // Pause (not stop) on background/inactive so we drop the dead
            // connection but keep the session + transcript; restart on return
            // to active. SwiftUI can also fire onDisappear during app switch,
            // so that path must be non-destructive too.
            switch newPhase {
            case .active:
                Task {
                    await viewModel.start(sessionId: sessionId, appState: appState)
                    await viewModel.loadContinuationTargets(sessionId: sessionId, appState: appState)
                    await viewModel.acknowledgeUnreadIfNeeded(
                        sessionId: sessionId,
                        appState: appState,
                        sceneIsActive: true
                    )
                }
            case .background, .inactive:
                viewModel.pauseRealtime()
            @unknown default:
                break
            }
        }
        .onChange(of: viewModel.detail?.stateFacts.lastResultAt) { previous, current in
            guard current != previous, scenePhase == .active else { return }
            Task {
                await viewModel.acknowledgeUnreadIfNeeded(
                    sessionId: sessionId,
                    appState: appState,
                    sceneIsActive: true
                )
            }
        }
        .onChange(of: viewModel.isTranscriptFrameReady) { _, ready in
            guard ready, scenePhase == .active else { return }
            viewModel.transcriptFrameDidBecomeReady(sessionId: sessionId, appState: appState)
            Task {
                await viewModel.acknowledgeUnreadIfNeeded(
                    sessionId: sessionId,
                    appState: appState,
                    sceneIsActive: true
                )
            }
        }
        .onChange(of: viewModel.renderedTranscriptReadThrough) { previous, current in
            guard current != previous, scenePhase == .active else { return }
            Task {
                await viewModel.acknowledgeUnreadIfNeeded(
                    sessionId: sessionId,
                    appState: appState,
                    sceneIsActive: true
                )
            }
        }
        .onReceive(NotificationCenter.default.publisher(for: UIApplication.didReceiveMemoryWarningNotification)) { _ in
            viewModel.handleMemoryWarning()
        }
        .onChange(of: viewModel.liveActivityFingerprint) { _, _ in
            guard let detail = viewModel.detail else { return }
            Task { await liveActivityManager.update(detail: detail) }
        }
        .onChange(of: viewModel.detail?.stateFacts.commitSeq) { _, _ in
            // Runtime-only catalog updates can leave the transcript payload
            // unchanged, so WebKit diagnostics are not guaranteed to fire.
            // The state view itself has rendered once SwiftUI observes the
            // canonical commit change; report that settlement independently.
            Task {
                await viewModel.recordStateRenderBeacon(
                    sessionId: sessionId,
                    appState: appState
                )
            }
        }
        .task(id: sessionId) {
            await viewModel.loadContinuationTargets(sessionId: sessionId, appState: appState)
        }
        .onChange(of: viewModel.branchedSessionId) { _, childSessionID in
            guard let childSessionID, !childSessionID.isEmpty else { return }
            if let onOpenSession {
                onOpenSession(childSessionID)
            } else {
                branchedSessionRoute = SessionRoute(
                    sessionId: childSessionID,
                    fallbackTitle: viewModel.lastCreatedWasContinuation
                        ? (viewModel.detail?.displayTitle ?? fallbackTitle)
                        : "New branch",
                    fallbackSubtitle: viewModel.lastCreatedWasContinuation
                        ? nil
                        : (viewModel.detail?.displayTitle ?? fallbackTitle)
                )
            }
            // The route owner consumes the child identity after it has been
            // handed off, preventing a SwiftUI redraw from pushing it twice.
            viewModel.branchedSessionId = nil
        }
        .navigationDestination(item: $branchedSessionRoute) { route in
            SessionView(
                sessionId: route.sessionId,
                fallbackTitle: route.fallbackTitle,
                fallbackSubtitle: route.fallbackSubtitle,
                onTranscriptDiagnostics: onTranscriptDiagnostics,
                onOpenSubagent: onOpenSubagent,
                onOpenSession: onOpenSession
            )
        }
        .fullScreenCover(isPresented: $isShowingSubagents) {
            SubagentRosterView(
                model: viewModel,
                refresh: {
                    if let api = viewModel.apiFactory(appState.serverURL) {
                        viewModel.loadSubagents(api: api, sessionId: sessionId)
                    }
                }
            )
        }
        .sheet(item: $viewModel.resumeIntent) { intent in
            ResumeCommandSheet(
                intent: intent,
                unexpectedStop: isUnexpectedResumeStop(
                    viewModel.detail?.stateFacts.runEndReason
                        ?? viewModel.detail?.runtimeDisplay.terminalReason
                        ?? viewModel.detail?.stateFacts.dispositionCloseReason
                )
            )
        }
        .sheet(item: $handoffRequest) { request in
            if let target = handoffTarget, let detail = viewModel.detail {
                AgentHandoffSheet(
                    sessionId: sessionId, target: target, detail: detail,
                    initialAgent: request.initialAgent, draft: composerText,
                    serverURL: appState.serverURL, api: viewModel.apiFactory(appState.serverURL)
                ) { child in
                    handoffRequest = nil
                    viewModel.lastCreatedWasContinuation = true
                    viewModel.branchedSessionId = child
                }
            }
        }
        .sheet(isPresented: $isShowingModelPicker, onDismiss: {
            modelPickerRefillsLastMessage = false
        }) {
            NavigationStack {
                ModelPickerView(
                    choices: composerModelChoices,
                    selectedModel: composerModel,
                    selectedEffort: composerEffort,
                    providerName: ProviderBrands.displayName(viewModel.detail?.provider ?? ""),
                    currentDeviceId: composerModelDeviceId,
                    machineNamesByDeviceId: composerMachineNames,
                    loading: composerModelEntry?.loading ?? false,
                    failed: composerModelEntry?.failed ?? false,
                    onSelect: { model in
                        chooseComposerModel(model)
                    },
                    onSelectWithEffort: { model, effort in
                        chooseComposerModel(model, effort: effort)
                    }
                )
            }
            .presentationDetents([.medium, .large])
            .presentationDragIndicator(.visible)
            .presentationBackground(Ember.page)
            .task { await refreshComposerModels() }
        }
        .sheet(isPresented: $isShowingBugReport, onDismiss: finishBugReportDismissal) {
            BugReportSheet(
                sourceSessionID: sessionId,
                contextJSON: bugReportContextJSON,
                screenshotData: bugReportScreenshot,
                autoStartFix: bugReportAutoStartFix,
                onSent: { newSessionID in
                    bugReportSavedPending = false
                    bugReportSessionToOpen = newSessionID
                    isShowingBugReport = false
                },
                onSaved: {
                    bugReportSessionToOpen = nil
                    bugReportSavedPending = true
                    isShowingBugReport = false
                }
            )
        }
        .overlay(alignment: .bottom) {
            if isShowingBugReportSavedAlert {
                BugReportSavedBanner(
                    onStartFix: {
                        isShowingBugReportSavedAlert = false
                        bugReportSavedPending = false
                        bugReportAutoStartFix = true
                        isShowingBugReport = true
                    },
                    onDone: {
                        isShowingBugReportSavedAlert = false
                    }
                )
                .padding(.horizontal, 16)
                .padding(.bottom, 96)
                .safeAreaPadding(.bottom, 8)
                .transition(.move(edge: .bottom).combined(with: .opacity))
            }
        }
    }

    private func finishBugReportDismissal() {
        if let sessionID = bugReportSessionToOpen {
            bugReportSessionToOpen = nil
            onOpenSession?(sessionID)
        } else if bugReportSavedPending {
            bugReportSavedPending = false
            isShowingBugReportSavedAlert = true
        }
    }

    private func synchronizeComposerModelFromSessionIfUnchosen() {
        guard let detail = viewModel.detail, detail.id == sessionId else { return }
        if composerModelSessionId != sessionId {
            composerModelSessionId = sessionId
            composerModelWasChosen = false
            composerEffortWasChosen = false
        }
        if !composerModelWasChosen {
            let value = detail.selectedModel?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            let selectedModel = value.isEmpty ? nil : value
            if composerModel != selectedModel {
                composerModel = selectedModel
            }
        }
        if !composerEffortWasChosen {
            // On Console sessions, detail.selectedEffort is authoritative (nil means
            // CLI default); falling back to usageLatest.effort would undo a Default reset.
            let rawEffort = detail.sendsViaConsole
                ? (detail.selectedEffort ?? "")
                : (detail.selectedEffort ?? detail.usageLatest?.effort ?? "")
            let cleanedEffort = rawEffort.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
            let selectedEffort = cleanedEffort.isEmpty ? nil : cleanedEffort
            if composerEffort != selectedEffort {
                composerEffort = selectedEffort
            }
        }
    }

    /// The machine the next send runs on: a picked continuation target, else
    /// the session's own. Nil where a send carries no model.
    private var composerModelDeviceId: String? {
        guard let detail = viewModel.detail,
              detail.sendsViaConsole || viewModel.selectedContinuationTarget != nil
        else { return nil }
        let deviceId = viewModel.selectedContinuationTarget?.deviceId ?? detail.deviceId ?? ""
        return deviceId.isEmpty ? nil : deviceId
    }

    private var composerModelEntry: MachineModelCatalogStore.Entry? {
        composerModelDeviceId.map { modelCatalogs.entry(serverURL: appState.serverURL, deviceId: $0) }
    }

    private var composerModelChoices: MachineModelsResponse {
        guard let provider = viewModel.detail?.provider, !provider.isEmpty else { return .empty }
        return composerModelEntry?.catalog?.choices(for: provider) ?? .empty
    }

    private var composerMachineNames: [String: String] {
        var names: [String: String] = [:]
        for target in viewModel.continuationTargets where !target.machineName.isEmpty {
            names[target.deviceId] = target.machineName
        }
        if let detail = viewModel.detail, let deviceId = detail.deviceId, let name = detail.targetMachineName, !name.isEmpty {
            names[deviceId] = name
        }
        return names
    }

    private var composerModelChip: ModelChipDisplay? {
        guard composerModelDeviceId != nil else { return nil }
        return ModelChipDisplay.resolve(
            model: composerModel,
            effort: composerEffort,
            choices: composerModelChoices,
            noModelTitle: "Default"
        )
    }

    private var composerEffectiveSendModel: String? {
        guard composerModelWasChosen else { return nil }
        let cleaned = composerModel?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        return cleaned.isEmpty ? nil : cleaned
    }

    private var composerEffectiveSendEffortSpecified: Bool {
        guard composerEffortWasChosen else { return false }
        let activeRow = composerModelChoices.matchingRow(for: composerModel)
            ?? (composerModel == nil ? ModelEffortStyle.defaultMatchingRow(in: composerModelChoices) : nil)
        let isVariant = !(activeRow?.effortVariants?.isEmpty ?? true)
        if isVariant {
            return viewModel.detail?.selectedEffort != nil
        }
        return true
    }

    private var composerEffectiveSendEffort: String? {
        let activeRow = composerModelChoices.matchingRow(for: composerModel)
            ?? (composerModel == nil ? ModelEffortStyle.defaultMatchingRow(in: composerModelChoices) : nil)
        if let variants = activeRow?.effortVariants, !variants.isEmpty {
            return nil
        }
        guard composerEffortWasChosen else { return nil }
        let cleaned = composerEffort?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() ?? ""
        guard !cleaned.isEmpty else { return nil }
        let allowed = ModelEffortStyle.availableEfforts(for: composerModel, in: composerModelChoices)
        if !allowed.isEmpty && !allowed.contains(cleaned) {
            return nil
        }
        return cleaned
    }

    /// "Model unavailable" while the provider said the model was the problem,
    /// no turn is running, and no other model was chosen for that run yet.
    /// Any other failure keeps its own headline and is never blamed on the model.
    private var composerFailedRunLabel: String? {
        guard let facts = viewModel.detail?.stateFacts, facts.modelUnavailable, let label = facts.primary?.label else { return nil }
        if facts.runLifecycle == "starting" || facts.runLifecycle == "running" { return nil }
        if let runId = facts.runId, runId == anotherModelChosenForRunId { return nil }
        return label
    }

    /// The newest user message this client has text for: the transcript's,
    /// else one this phone sent. Photos are not restored.
    private var lastUserMessageText: String? {
        let transcript = viewModel.items.last { item in
            item.kind == "event" && item.event?.role == "user"
                && !(item.event?.contentText?.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ?? true)
        }?.event?.contentText
        let text = transcript ?? viewModel.submittedInputs.last?.text
        let trimmed = text?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        return trimmed.isEmpty ? nil : trimmed
    }

    // Model and effort picks stay local until the user taps Send so an unsent
    // picker change never mutates server thread config or leaks into automated
    // messages arriving before Send.
    private func chooseComposerModel(_ model: String?, effort: String? = nil) {
        composerModel = model
        composerModelSessionId = sessionId
        composerModelWasChosen = true
        composerModelChoiceVersion += 1
        let cleanedEffort = effort?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let nextEffort = (cleanedEffort?.isEmpty == false) ? cleanedEffort : nil
        composerEffort = nextEffort
        composerEffortWasChosen = true
        composerEffortChoiceVersion += 1
        if modelPickerRefillsLastMessage {
            anotherModelChosenForRunId = viewModel.detail?.stateFacts.runId
            if composerText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty, let last = lastUserMessageText {
                composerText = last
            }
        }
        modelPickerRefillsLastMessage = false
    }

    private func refreshComposerModels() async {
        guard let deviceId = composerModelDeviceId else { return }
        await modelCatalogs.refresh(serverURL: appState.serverURL, deviceId: deviceId)
    }



    // The fused Balanced signal field: status and composer share one anchored
    // material. Semantic state changes are immediate; only that material and
    // measured context settle. liveActivity (a Lock-Screen failure, NOT
    // runtime status) rides above as its own quiet pill.
    @ViewBuilder
    private var bottomChrome: some View {
        VStack(spacing: 8) {
            liveActivityMessage
            if isSessionInteractionReady, let detail = viewModel.detail {
                SessionSignalField(
                    detail: detail,
                    activity: viewModel.activity
                ) {
                    VStack(alignment: .leading, spacing: 8) {
                        if let notice = detail.providerSignInNotice {
                            SessionSignInNotice(text: notice)
                        }
                        runtimeDock
                        composer
                    }
                }
                .accessibilityIdentifier("session-chat-bottom-chrome-card")
            } else if viewModel.isInitialLoading || transcriptState == .restoring {
                SessionLoadingDock()
            }
        }
        .padding(.horizontal, 12)
        .padding(.bottom, 10)
    }

    // One trailing glyph. The title keeps the bar; the once-per-session
    // actions (Lock Screen updates, link) live behind it.
    // Keep the toolbar slot mounted while the detail and transcript arrive.
    // Conditional insertion/removal during a NavigationStack push produces
    // the blurred ghost controls seen in the cold-open transition.
    private var overflowMenu: some View {
        Menu {
            if !viewModel.roster.entries.isEmpty {
                Button {
                    isShowingSubagents = true
                } label: {
                    Label("Subagents", systemImage: "person.2")
                }
                .accessibilityIdentifier("session-subagents-menu-item")
            }
            if let detail = viewModel.detail,
               let parent = detail.continuedFromSessionId,
               detail.continuationKind == "continuation" || detail.continuationKind == "fork" {
                Button {
                    if let onOpenSession {
                        onOpenSession(parent)
                    } else {
                        branchedSessionRoute = SessionRoute(sessionId: parent, fallbackTitle: detail.displayTitle, fallbackSubtitle: nil)
                    }
                } label: {
                    Label(
                        detail.continuationKind == "fork" ? "View original session" : "View previous session",
                        systemImage: "arrow.triangle.branch"
                    )
                }
            }
            if let detail = viewModel.detail, detail.stateFacts.resume.isAvailable {
                Button {
                    Task {
                        await viewModel.prepareResume(sessionId: detail.id, appState: appState)
                    }
                } label: {
                    Label("Show resume command", systemImage: "terminal")
                }
                .disabled(viewModel.isPreparingResume)
                .accessibilityIdentifier("session-resume-menu-item")
                Divider()
            }
            if let detail = viewModel.detail, detail.stateFacts.mode == "console" {
                if detail.stateFacts.workingSet == "open" {
                    Button {
                        Task {
                            let ok = await viewModel.setSessionDone(true, sessionId: detail.id, appState: appState)
                            if ok {
                                dismiss()
                            }
                        }
                    } label: {
                        Label("Mark Done", systemImage: "checkmark.circle")
                    }
                    .disabled(!detail.stateFacts.canMarkConsoleDone)
                    .accessibilityIdentifier("session-done-button")
                    Divider()
                } else if detail.stateFacts.canReopenConsole {
                    Button {
                        Task {
                            _ = await viewModel.setSessionDone(false, sessionId: detail.id, appState: appState)
                        }
                    } label: {
                        Label("Move back to Open", systemImage: "arrow.uturn.backward.circle")
                    }
                    .accessibilityIdentifier("session-reopen-button")
                    Divider()
                }
            }
            Button {
                bugReportSavedPending = false
                bugReportSessionToOpen = nil
                bugReportAutoStartFix = false
                bugReportContextJSON = viewModel.makeBugReportContext(
                    sessionId: sessionId,
                    serverURL: appState.serverURL
                )
                Task { @MainActor in
                    try? await Task.sleep(nanoseconds: 350_000_000)
                    bugReportScreenshot = BugReportScreenCapture.captureJPEG()
                    isShowingBugReport = true
                }
            } label: {
                Label("Report a problem", systemImage: "exclamationmark.bubble")
            }
            .accessibilityHint("Capture diagnostics for this session")
            .accessibilityIdentifier("session-report-problem")
            Divider()
            if let detail = viewModel.detail {
                let isWatching = liveActivityManager.isWatching(sessionId: detail.id)
                Button {
                    Task { await liveActivityManager.toggle(detail: detail, appState: appState) }
                } label: {
                    Label(
                        isWatching ? "Stop Lock Screen Updates" : "Lock Screen Updates",
                        systemImage: isWatching ? "bell.slash" : "bell"
                    )
                }
                .disabled(liveActivityManager.isBusy)
                Divider()
            }
            // These actions only need the route identity, so they remain
            // useful while compact metadata and transcript rows are loading.
            Button {
                UIPasteboard.general.url = sessionWebURL
            } label: {
                Label("Copy Link", systemImage: "link")
            }
            Button {
                if let url = sessionWebURL { openURL(url) }
            } label: {
                Label("Open on Web", systemImage: "safari")
            }
        } label: {
            if liveActivityManager.isBusy {
                ProgressView().controlSize(.small)
            } else {
                Label("Session actions", systemImage: "ellipsis")
                    .labelStyle(.iconOnly)
            }
        }
        // A standalone glass toolbar button resolves the app's adaptive Ember
        // foreground against the wrong appearance (ink on dark, parchment on
        // light). A concrete style here lets the gold tint through instead.
        .foregroundStyle(Color.primary)
        .accessibilityLabel("Session actions")
        .accessibilityIdentifier("session-overflow-menu")
    }

    private func recapKey(for recap: SessionRecap) -> String {
        "\(recap.at)|\(recap.text)"
    }

    private var activeRecap: SessionRecap? {
        guard let recap = viewModel.detail?.recap else { return nil }
        return dismissedRecapKey == recapKey(for: recap) ? nil : recap
    }

    private var hasTopHudDetails: Bool {
        guard let detail = viewModel.detail else { return false }
        let mode = detail.permissionMode?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        let nonDefaultMode = !mode.isEmpty && mode != "default"
        let hasWorktree = detail.worktree != nil
        let hasCrons = !(detail.sessionCrons ?? []).isEmpty
        return nonDefaultMode || hasWorktree || hasCrons
    }

    private var sessionWebURL: URL? {
        URL(string: appState.serverURL)?.appendingPathComponent("timeline/\(sessionId)")
    }

    private var goalTurnCount: Int? {
        guard let goalAt = viewModel.detail?.goal?.at,
              let started = LonghouseDateParser.parse(goalAt) else { return nil }
        var count = 0
        for item in viewModel.items {
            guard let event = item.event, event.role == "assistant", event.toolName == nil,
                  let ts = LonghouseDateParser.parse(event.timestamp),
                  ts >= started else { continue }
            count += 1
        }
        return count > 0 ? count : nil
    }

    @ViewBuilder
    private var runtimeDock: some View {
        if let detail = viewModel.detail {
            SessionRuntimeDock(
                detail: detail,
                activity: viewModel.activity,
                providerStartingLabel: viewModel.providerStartingLabel,
                realtimeConnection: viewModel.realtimeConnection,
                hostUpdateState: viewModel.hostUpdateState,
                hostUpdateNow: viewModel.hostUpdateNow,
                onHostUpdateClock: { viewModel.tickHostUpdateClock(at: $0) },
                onOpenSubagent: onOpenSubagent,
                turnStartedAt: turnStartedAt,
                goalTurnCount: goalTurnCount,
                onEndGoal: detail.canSendLive && detail.activePauseRequest == nil ? { text in
                    _ = await viewModel.sendResult(
                        text: text,
                        sessionId: sessionId,
                        appState: appState,
                        intent: SessionComposerControlState.primaryIntent,
                        model: nil,
                        effort: nil,
                        modelSpecified: false,
                        effortSpecified: false,
                        attachments: []
                    )
                } : nil
            )
        }
    }

    /// The turn clock's anchor: the server's turn start (the newest real user
    /// input of the current turn), the same fact the web composer and rail
    /// count from, so the phone and the browser show one number for "this
    /// turn". A message sent from this phone counts before its echo lands,
    /// and a Longhouse send the server recorded counts before the transcript
    /// carries it, so the clock never runs from an older turn. The loaded
    /// thread is read only when the server has no turn start.
    private var turnStartedAt: Date? {
        let served = viewModel.detail?.stateFacts.turn?.startedAt.flatMap(LonghouseDateParser.parse)
        let sent = viewModel.submittedInputs.map(\.createdAt).max()
        let recorded = viewModel.detail?.stateFacts.lastUserInputAt.flatMap(LonghouseDateParser.parse)
        let anchor = served ?? viewModel.items.reversed().lazy.compactMap { item -> Date? in
            guard let event = item.event, event.role == "user",
                  !["compaction_boundary", "provider_notification", "provider_reasoning"].contains(event.interactionKind)
            else { return nil }
            return LonghouseDateParser.parse(event.timestamp)
        }.first
        return [anchor, sent, recorded].compactMap { $0 }.max()
    }

    // Lock-Screen / Live Activity management failure — explicitly NOT session
    // runtime status. A small attention pill above the control card.
    @ViewBuilder
    private var liveActivityMessage: some View {
        if let error = liveActivityManager.errorMessage {
            HStack(spacing: 6) {
                Image(systemName: "bell.slash")
                    .font(.caption2)
                Text(error)
                    .font(.caption)
                    .lineLimit(2)
                Spacer(minLength: 0)
            }
            .foregroundStyle(Ember.ember)
            .padding(.horizontal, 12)
            .padding(.vertical, 8)
            .background(
                Capsule(style: .continuous).fill(.ultraThinMaterial)
            )
        }
    }

    private var isSessionInteractionReady: Bool {
        // Compact native chrome is owned by the primary detail lane. It may
        // become available while the transcript tail/WebKit render continues.
        viewModel.detail != nil
    }

    private var transcriptState: TranscriptDisplayState {
        TranscriptDisplayState.derive(
            isInitialLoading: viewModel.isInitialLoading,
            hasContent: !viewModel.items.isEmpty || !visibleSubmittedInputs.isEmpty,
            errorMessage: viewModel.errorMessage,
            refreshErrorMessage: viewModel.refreshErrorMessage,
            isSyncing: viewModel.detail?.isTranscriptSyncing == true,
            rendererReady: viewModel.isTranscriptFrameReady,
            rendererErrorMessage: viewModel.transcriptRendererErrorMessage
        )
    }
    private var visibleSubmittedInputs: [SubmittedInput] {
        let hostUpdateInputs = viewModel.submittedInputsForTranscript(at: viewModel.hostUpdateNow)
        let filteredInputs: [SubmittedInput]
        if let decisionId = viewModel.turnEndedDraft?.clientRequestId {
            filteredInputs = hostUpdateInputs.filter { $0.clientRequestId != decisionId }
        } else {
            filteredInputs = hostUpdateInputs
        }
        // Inputs stand where the server placed their rows (`inputs=rows`):
        // this phone's own sends draw themselves there, the rest from the
        // served rows, including completion notices.
        let inputRows = viewModel.items.filter(\.isInputRow)
        let localInputs = UnrecordedInputs.ownInputsAtRows(filteredInputs, rows: inputRows)
        let servedInputs = UnrecordedInputs.servedInputs(
            rows: inputRows,
            receipts: viewModel.detail?.inputReceipts ?? [],
            notificationEvents: viewModel.items.compactMap { item in
                guard let event = item.event else { return nil }
                if event.interactionKind == "provider_notification" { return event }
                if event.role == "system",
                   event.taskNotification != nil || event.waitingBackgroundAgents != nil || event.apiError != nil {
                    return event
                }
                return nil
            },
            excluding: Set(localInputs.map(\.clientRequestId)),
            machineName: viewModel.detail?.targetMachineName
        )
        return localInputs + servedInputs
    }

    private var transcript: some View {
        let state = transcriptState
        let showTranscript = state.showsTranscript

        return ZStack(alignment: .top) {
            if showTranscript {
                WebTranscriptView(
                    sessionId: sessionId,
                    serverURL: appState.serverURL,
                    provider: viewModel.detail?.provider,
                    items: viewModel.items,
                    subagents: viewModel.roster.transcriptChildren,
                    submittedInputs: visibleSubmittedInputs,
                    errorMessage: viewModel.errorMessage,
                    sessionUnread: viewModel.detail?.stateFacts.unread == true,
                    sessionActivityState: viewModel.detail?.stateFacts.activityState,
                    work: .init(detail: viewModel.detail),
                    sessionActiveCallCount: viewModel.detail?.stateFacts.turn?.activeCallCount,
                    sessionFactsLoaded: viewModel.hasFreshSessionFacts,
                    contentRevision: viewModel.transcriptRevision,
                    transcriptReadThrough: viewModel.transcriptReadThrough,
                    retryRevision: viewModel.transcriptRenderRetryRevision,
                    followRevision: followRevision,
                    sourceRevision: viewModel.benchmarkSourceRevision,
                    sourceOperation: viewModel.benchmarkSourceOperation,
                    liteBodies: viewModel.liteBodies,
                    onNearTop: {
                        Task { await viewModel.loadOlder(sessionId: sessionId, appState: appState) }
                    },
                    onNeedsMoreHistory: {
                        Task { await viewModel.fillHistoryForShortViewport(sessionId: sessionId, appState: appState) }
                    },
                    onDiagnostics: { diagnostics in
                        onTranscriptDiagnostics?(diagnostics)
                        Task {
                            await viewModel.recordTranscriptDiagnostics(
                                diagnostics,
                                sessionId: sessionId,
                                appState: appState
                            )
                        }
                    },
                    onLifecycle: { stage in
                        viewModel.recordTranscriptLifecycle(stage)
                    },
                    onRefresh: {
                        await viewModel.reload(sessionId: sessionId, appState: appState)
                    },
                    onOpenSubagent: onOpenSubagent,
                    onEditSubmittedInput: { clientRequestId in
                        guard let pending = viewModel.pendingInput(
                            clientRequestId: clientRequestId,
                            sessionId: sessionId,
                            appState: appState
                        ) else { return }
                        composerText = pending.text
                        composerModel = pending.model
                        composerModelSessionId = sessionId
                        composerModelWasChosen = pending.includesModel
                        composerModelChoiceVersion += 1
                        composerEffort = pending.effort
                        composerEffortWasChosen = pending.includesEffort
                        composerEffortChoiceVersion += 1
                        attachmentStore.restore(pending.attachments)
                        editingClientRequestId = clientRequestId
                        composerFocused = true
                    },
                    onDiscardSubmittedInput: { clientRequestId in
                        viewModel.discardPendingInput(
                            clientRequestId: clientRequestId,
                            sessionId: sessionId,
                            appState: appState
                        )
                    },
                    onRetrySubmittedInput: { clientRequestId in
                        Task {
                            _ = await viewModel.retrySubmittedInput(
                                clientRequestId: clientRequestId,
                                sessionId: sessionId,
                                appState: appState
                            )
                        }
                    },
                    onLoadToolBodies: { cursors in
                        Task {
                            await viewModel.loadToolBodies(cursors: cursors, sessionId: sessionId, appState: appState)
                        }
                    },
                    onFrameFailed: { receipt in
                        viewModel.recordTranscriptFrameFailed(receipt)
                    },
                    onFrameRendered: { receipt in
                        viewModel.recordTranscriptFrameRendered(receipt)
                    }
                )
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                // Keep stale WebKit DOM out of VoiceOver and hit testing until
                // its current document has acknowledged a frame. The native
                // overlay is the honest loading/retry surface during this gap.
                .accessibilityHidden(!viewModel.isTranscriptFrameReady)
                .allowsHitTesting(viewModel.isTranscriptFrameReady)
                .accessibilityIdentifier("session-chat-transcript")
            }

            TranscriptStateOverlay(
                state: state,
                onRetry: {
                    // Renderer recovery is independent from REST refresh.
                    // The transcript stays mounted behind this surface, so
                    // retrying a frame must not wait on a second network call.
                    if viewModel.transcriptRendererErrorMessage != nil {
                        viewModel.prepareTranscriptRetry()
                    } else {
                        Task { await viewModel.reload(sessionId: sessionId, appState: appState) }
                    }
                }
            )
        }
    }

    private var handoffTarget: SessionContinuationTarget? {
        guard !viewModel.isRelocationSelected else { return nil }
        return viewModel.continuationTargets.first {
            $0.isOrigin && $0.online && $0.otherProviders?.isEmpty == false
        }
    }

    @ViewBuilder
    private var composer: some View {
        if let detail = viewModel.detail {
            let composerUnavailable = !SessionComposerControlState.isVisible(for: detail) && !viewModel.isRelocationSelected
            if handoffTarget != nil && (detail.stateFacts.primary?.key == "provider_error"
                || detail.stateFacts.primary?.key == "provider_auth_required"
                || detail.stateFacts.primary?.key == "provider_model_unavailable"
                || detail.stateFacts.runEndReason == "provider_quota_exceeded"
                || detail.stateFacts.runEndReason == "provider_rate_limited"
                || composerUnavailable) {
                Button("Fork to another agent…") { handoffRequest = HandoffSheetRequest(initialAgent: nil) }
                    .foregroundStyle(Ember.gold)
                    .font(.callout.weight(.medium))
                    .accessibilityIdentifier("session-agent-recovery")
            }
            if let headId = detail.threadHeadSessionId,
               !headId.isEmpty,
               headId != detail.id {
                Button {
                    if let onOpenSession {
                        onOpenSession(headId)
                    } else {
                        branchedSessionRoute = SessionRoute(
                            sessionId: headId,
                            fallbackTitle: detail.displayTitle,
                            fallbackSubtitle: nil
                        )
                    }
                } label: {
                    HStack(spacing: 5) {
                        Image(systemName: "arrow.right.circle")
                            .font(.caption2.weight(.semibold))
                        Text("Open latest continuation")
                            .font(.caption.weight(.medium))
                    }
                    .foregroundStyle(Ember.gold)
                }
                .buttonStyle(.plain)
                .accessibilityIdentifier("session-continuation-head-link")
            }
            if SessionComposerControlState.isVisible(for: detail) || viewModel.isRelocationSelected {
                composerField(detail: detail)
            } else {
                unavailableComposerFooter(detail: detail)
            }
        }
    }

    /// Attaches the clipboard's images through the same compression path as
    /// the photo picker. Reading them shows the system paste prompt.
    private func pasteClipboardImages() {
        let slots = attachmentStore.slotsLeft
        guard slots > 0 else {
            attachmentStore.errorMessage = "Max \(ComposerAttachmentLimits.maxAttachments) attachments."
            return
        }
        let images = UIPasteboard.general.images ?? []
        let raw = images.prefix(slots).compactMap { image -> (filename: String, data: Data)? in
            guard let data = image.pngData() else { return nil }
            return (filename: "pasted-\(UUID().uuidString).png", data: data)
        }
        guard !raw.isEmpty else {
            attachmentStore.errorMessage = "Could not read the image on the clipboard."
            return
        }
        Task { await attachmentStore.ingest(rawImages: raw) }
    }

    private func composerField(detail: SessionDetail) -> some View {
        let pauseRequest = detail.activePauseRequest
        return SessionComposer(
            detail: detail,
            text: $composerText,
            focused: $composerFocused,
            modelChip: composerModelChip,
            onModelTap: {
                modelPickerRefillsLastMessage = false
                isShowingModelPicker = true
            },
            failedRunLabel: composerFailedRunLabel,
            onTryAnotherModel: {
                modelPickerRefillsLastMessage = true
                isShowingModelPicker = true
            },
            failedInputCount: viewModel.failedInputCount,
            queuedInputCount: viewModel.queuedInputCount,
            queuedElsewhereCount: viewModel.queuedElsewhereCount,
            isSending: viewModel.isSending || viewModel.isContinuing,
            isStopping: viewModel.isStoppingConsoleWork,
            stopErrorMessage: viewModel.stopErrorMessage,
            attachmentIsEmpty: attachmentStore.isEmpty,
            attachmentIsProcessing: attachmentStore.isProcessing,
            isLoadingPickerItems: isLoadingPickerItems,
            turnEndedDraft: viewModel.turnEndedDraft?.text,
            onFollowUpInstead: {
                guard let draft = viewModel.turnEndedDraft else { return }
                _ = await viewModel.followUpInsteadOfSteer(
                    clientRequestId: draft.clientRequestId,
                    sessionId: sessionId,
                    appState: appState
                )
            },
            onDismissTurnEnded: {
                viewModel.turnEndedDraft = nil
                viewModel.errorMessage = nil
            },
            pauseIsResponding: viewModel.isRespondingToPauseRequest,
            pauseErrorMessage: pauseRequest.flatMap { viewModel.pauseResponseError(for: $0.id) },
            onPauseRespond: { decision, answers, content, message in
                guard let pauseRequest else { return false }
                return await viewModel.respondToPauseRequest(
                    sessionId: sessionId,
                    appState: appState,
                    pauseRequest: pauseRequest,
                    decision: decision,
                    answers: answers,
                    content: content,
                    message: message
                )
            },
            onSend: { intent in await send(intent: intent) },
            onStop: {
                await viewModel.stopConsoleWork(sessionId: sessionId, appState: appState)
            },
            continuationTargets: viewModel.continuationTargets,
            selectedContinuationTarget: viewModel.selectedContinuationTarget,
            selectedContinuationTargetId: viewModel.selectedContinuationTargetId,
            selectedContinuationMachineName: viewModel.selectedContinuationMachineName,
            relocatedTargetUnavailableReason: viewModel.relocatedTargetUnavailableReason,
            selectedContinuationCwd: viewModel.selectedContinuationCwd,
            continuationErrorMessage: viewModel.continuationErrorMessage,
            onSelectContinuationTarget: { target in
                viewModel.selectContinuationTarget(target)
                composerModelChoiceVersion += 1
                composerEffortChoiceVersion += 1
                if target.isOrigin {
                    composerModelWasChosen = false
                    composerEffortWasChosen = false
                    synchronizeComposerModelFromSessionIfUnchosen()
                } else {
                    composerModel = nil
                    composerModelWasChosen = true
                    composerEffort = nil
                    composerEffortWasChosen = false
                }
            },
            onSelectContinuationCwd: { cwd in
                viewModel.selectContinuationCwd(cwd)
            },
            onResetContinuationTarget: {
                viewModel.resetContinuationTarget()
                composerModelChoiceVersion += 1
                composerEffortChoiceVersion += 1
                composerModelWasChosen = false
                composerEffortWasChosen = false
                synchronizeComposerModelFromSessionIfUnchosen()
            },
            handoffOtherProviders: handoffTarget?.otherProviders ?? [],
            onSelectOtherProvider: { provider in
                handoffRequest = HandoffSheetRequest(initialAgent: provider)
            },
            actionMenu: { menu in
                SessionComposerActionMenu(
                    detail: detail,
                    attachmentSlotsLeft: attachmentStore.slotsLeft,
                    isProcessing: attachmentStore.isProcessing || isLoadingPickerItems,
                    isSending: viewModel.isSending || viewModel.isContinuing,
                    onAttach: { isShowingPhotoPicker = true },
                    onPasteImage: clipboardHasImages ? { pasteClipboardImages() } : nil,
                    stopLabel: menu.stopLabel,
                    onArmStop: menu.armStop
                )
            },
            attachmentTray: { attachmentTray }
        )
        .onReceive(NotificationCenter.default.publisher(for: UIPasteboard.changedNotification)) { _ in
            clipboardHasImages = UIPasteboard.general.hasImages
        }
        .onReceive(NotificationCenter.default.publisher(for: UIApplication.didBecomeActiveNotification)) { _ in
            // Copying a screenshot in another app does not post changedNotification here.
            clipboardHasImages = UIPasteboard.general.hasImages
        }
        .fullScreenCover(item: $previewingAttachment) { item in
            if let image = item.thumbnail {
                AttachmentPreview(image: image)
            }
        }
        .photosPicker(
            isPresented: $isShowingPhotoPicker,
            selection: $pickerSelection,
            maxSelectionCount: max(1, attachmentStore.slotsLeft),
            matching: .images
        )
        .onChange(of: pickerSelection) { _, items in
            guard !items.isEmpty else { return }
            let slotsLeftAtSelection = attachmentStore.slotsLeft
            guard slotsLeftAtSelection > 0 else {
                attachmentStore.errorMessage = "Max \(ComposerAttachmentLimits.maxAttachments) attachments."
                pickerSelection = []
                return
            }
            let itemsToLoad = Array(items.prefix(slotsLeftAtSelection))
            let skippedSelectionCount = items.count - itemsToLoad.count
            isLoadingPickerItems = true
            Task {
                defer {
                    pickerSelection = []
                    isLoadingPickerItems = false
                }
                // Publish each selection as soon as it is ready. Keep only
                // one original in memory, even for a batch of large photos.
                var loadFailures = 0
                for item in itemsToLoad {
                    guard let data = try? await item.loadTransferable(type: Data.self), !data.isEmpty else {
                        loadFailures += 1
                        continue
                    }
                    await attachmentStore.ingest(rawImages: [("image-\(UUID().uuidString).jpg", data)])
                }
                if loadFailures > 0 {
                    attachmentStore.errorMessage = "Could not load \(loadFailures) selected image(s)."
                } else if skippedSelectionCount > 0 {
                    let slotNoun = slotsLeftAtSelection == 1 ? "slot" : "slots"
                    attachmentStore.errorMessage = "Only \(slotsLeftAtSelection) attachment \(slotNoun) left."
                }
            }
        }
    }


    @ViewBuilder
    private var attachmentTray: some View {
        if !attachmentStore.attachments.isEmpty || attachmentStore.errorMessage != nil {
            VStack(alignment: .leading, spacing: 6) {
                if !attachmentStore.attachments.isEmpty {
                    ScrollView(.horizontal, showsIndicators: false) {
                        HStack(spacing: 8) {
                            ForEach(attachmentStore.attachments) { item in
                                ZStack(alignment: .topTrailing) {
                                    if let thumb = item.thumbnail {
                                        Button {
                                            previewingAttachment = item
                                        } label: {
                                            Image(uiImage: thumb)
                                                .resizable()
                                                .scaledToFill()
                                                .frame(width: 56, height: 56)
                                                .clipShape(RoundedRectangle(cornerRadius: 6))
                                        }
                                        .buttonStyle(.plain)
                                        .accessibilityLabel("Preview \(item.filename)")
                                        .accessibilityIdentifier("session-chat-attachment-thumb")
                                    } else {
                                        RoundedRectangle(cornerRadius: 6)
                                            .fill(Color.secondary.opacity(0.2))
                                            .frame(width: 56, height: 56)
                                    }
                                    Button {
                                        attachmentStore.remove(item.id)
                                    } label: {
                                        Image(systemName: "xmark.circle.fill")
                                            .font(.system(size: 18))
                                            .foregroundStyle(.white, .black.opacity(0.7))
                                            .padding(2)
                                    }
                                    .accessibilityLabel("Remove \(item.filename)")
                                }
                            }
                        }
                    }
                    .accessibilityIdentifier("session-chat-attachment-tray")
                }
                if let err = attachmentStore.errorMessage {
                    Text(err)
                        .font(.caption)
                        .foregroundStyle(Ember.ember)
                        .onTapGesture { attachmentStore.errorMessage = nil }
                }
            }
        }
    }

    // Degraded/observe-only/offline/ended: composer is replaced by an
    // explanatory row. Copy comes straight from the capability model, with no
    // invented state strings (canSendLive remains the hard gate upstream).
    //
    // It is a strip, not a form: two lines of reason and a row of small
    // buttons. The branch prompt opens in a sheet, so an ended session keeps
    // its transcript on screen.
    private func unavailableComposerFooter(detail: SessionDetail) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            // The dock directly above already names this state. Repeating that
            // label here as a heading said the same words twice.
            if let message = detail.controlHealthMessage {
                HStack(alignment: .firstTextBaseline, spacing: 8) {
                    Image(systemName: detail.controlBlockIcon)
                        .font(.footnote)
                        .foregroundStyle(detail.isControlOffline ? Ember.ember : Ember.textSecondary)
                    Text(message)
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                        .lineLimit(2)
                    Spacer(minLength: 0)
                }
            }
            ViewThatFits(in: .horizontal) {
                HStack(spacing: 8) { footerActions(detail: detail) }
                VStack(alignment: .leading, spacing: 6) { footerActions(detail: detail) }
            }
            .controlSize(.small)
            // Gate on the run, not the disposition. Exiting a terminal ends the
            // run but never closes the session, so this line was suppressed for
            // exactly the sessions that needed it: an ended Helm session showed
            // no Resume button and no reason why.
            if !detail.stateFacts.resume.isAvailable,
               detail.isClosed || detail.stateFacts.runLifecycle == "ended",
               detail.stateFacts.mode == "helm",
               let reason = detail.stateFacts.resume.reason {
                Text("Resume unavailable: \(resumeReasonLabel(reason)).")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            if let error = viewModel.resumeErrorMessage {
                Text(error)
                    .font(.caption)
                    .foregroundStyle(Ember.ember)
            }
            // A branch that is not on offer says why only for the approval
            // reasons (`branchReasonLabel`); the card renders just that note.
            if isRunEnded(detail), !detail.stateFacts.branch.isAvailable {
                branchComposer(detail: detail)
            }
        }
        .padding(.horizontal, 4)
        .padding(.vertical, 2)
        .sheet(isPresented: $isShowingBranchSheet) {
            NavigationStack {
                branchComposer(detail: detail)
                    .padding()
                    .frame(maxHeight: .infinity, alignment: .top)
                    .navigationTitle("Pick up where this left off")
                    .navigationBarTitleDisplayMode(.inline)
                    .toolbar {
                        ToolbarItem(placement: .cancellationAction) {
                            Button("Close") { isShowingBranchSheet = false }
                        }
                    }
            }
            .presentationDetents([.medium, .large])
        }
    }

    private func isRunEnded(_ detail: SessionDetail) -> Bool {
        detail.stateFacts.runLifecycle == "ended" || detail.isClosed
    }

    @ViewBuilder
    private func footerActions(detail: SessionDetail) -> some View {
        ForEach(viewModel.otherAvailableContinuationTargets) { target in
            Button {
                viewModel.selectContinuationTarget(target)
                composerModelChoiceVersion += 1
                composerEffortChoiceVersion += 1
                composerModel = nil
                composerModelWasChosen = true
                composerEffort = nil
                composerEffortWasChosen = false
                composerFocused = true
            } label: {
                Label("Continue on \(target.machineName)", systemImage: "arrow.right.circle.fill")
            }
            .buttonStyle(.borderedProminent)
            .tint(Ember.gold)
            .accessibilityIdentifier("session-continue-on-\(target.deviceId)")
        }
        // Resume hands back a command to type on the laptop, the wrong shape
        // for a phone. Branching starts a new session that forks the provider's
        // conversation and leaves this one alone.
        if isRunEnded(detail), detail.stateFacts.branch.isAvailable {
            Button {
                isShowingBranchSheet = true
            } label: {
                Label("Continue here", systemImage: "arrow.branch")
            }
            .buttonStyle(.borderedProminent)
            .tint(Ember.gold)
            .accessibilityIdentifier("session-branch-open")
        }
        if detail.stateFacts.resume.isAvailable {
            Button {
                Task {
                    await viewModel.prepareResume(sessionId: detail.id, appState: appState)
                }
            } label: {
                Label("Show resume command", systemImage: "terminal")
            }
            .buttonStyle(.bordered)
            .disabled(viewModel.isPreparingResume)
            .accessibilityIdentifier("session-resume-button")
        }
    }

    @ViewBuilder
    private func branchComposer(detail: SessionDetail) -> some View {
        BranchComposerCard(
            available: detail.stateFacts.branch.isAvailable,
            unavailableReason: detail.stateFacts.mode == "helm" ? detail.stateFacts.branch.reason : nil,
            message: $viewModel.branchMessage,
            isSubmitting: viewModel.isBranching,
            errorMessage: viewModel.branchErrorMessage,
            submit: {
                Task {
                    await viewModel.startBranch(sessionId: detail.id, appState: appState)
                    // The new session opens behind the sheet; a failure keeps
                    // the sheet and the draft.
                    if viewModel.branchErrorMessage == nil, viewModel.branchMessage.isEmpty {
                        isShowingBranchSheet = false
                    }
                }
            }
        )
    }

    private func send(intent: String? = nil) async {
        guard !viewModel.isSending, !viewModel.isContinuing else { return }
        guard !attachmentStore.isProcessing else { return }
        guard !isLoadingPickerItems else { return }
        if viewModel.isRelocationSelected {
            guard viewModel.selectedContinuationTarget != nil else { return }
            let trimmed = composerText.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !trimmed.isEmpty else { return }
            composerFocused = false
            let ok = await viewModel.startContinuation(
                sessionId: sessionId,
                message: trimmed,
                model: composerEffectiveSendModel,
                effort: composerEffectiveSendEffort,
                appState: appState
            )
            if ok {
                composerText = ""
            }
            return
        }
        guard let detail = viewModel.detail, detail.canSendLive else { return }
        let trimmed = composerText.trimmingCharacters(in: .whitespacesAndNewlines)
        let pendingAttachments = attachmentStore.snapshot()
        guard !trimmed.isEmpty || !pendingAttachments.isEmpty else { return }
        let requestedIntent = intent ?? SessionComposerControlState.primaryIntent
        composerText = ""
        composerFocused = false
        followRevision += 1
        // Snapshot+clear before send so a slow request doesn't keep the
        // thumbnails next to a fresh empty draft.
        attachmentStore.clear()
        let replacedClientRequestId = editingClientRequestId
        let sentModel = composerEffectiveSendModel
        let sentModelSpecified = composerModelWasChosen
        let sentModelVersion = composerModelChoiceVersion
        let sentEffort = composerEffectiveSendEffort
        let sentEffortSpecified = composerEffectiveSendEffortSpecified
        let sentEffortVersion = composerEffortChoiceVersion
        let result = await viewModel.sendResult(
            text: trimmed,
            sessionId: sessionId,
            appState: appState,
            intent: requestedIntent,
            model: sentModel,
            effort: sentEffort,
            modelSpecified: sentModelSpecified,
            effortSpecified: sentEffortSpecified,
            attachments: pendingAttachments,
            replacingClientRequestId: replacedClientRequestId
        )
        if result == .persistenceFailed {
            // Only failure to persist the outbox operation makes it safe to
            // put the source payload back in the composer. Network/server
            // rejection or ambiguity stays as one transcript outbox row.
            composerText = trimmed
            attachmentStore.restore(pendingAttachments)
            composerFocused = true
        } else {
            editingClientRequestId = nil
            if result.isSuccessfulHandoff {
                viewModel.applyAcceptedInputConfig(
                    sessionId: sessionId,
                    includeModel: sentModelSpecified,
                    model: sentModel,
                    includeEffort: sentEffortSpecified,
                    effort: sentEffort
                )
                if composerModelChoiceVersion == sentModelVersion {
                    composerModelWasChosen = false
                }
                if composerEffortChoiceVersion == sentEffortVersion {
                    composerEffortWasChosen = false
                }
            }
        }
    }

}

/// Constrained principal title for the session route. The system navigation
/// title can participate in the push transition with an unconstrained width;
/// keeping the title and subtitle in one bounded view prevents long titles from
/// sliding under the trailing control while the transcript is still loading.
struct SessionNavigationHeader: View {
    let title: String
    let subtitle: String?
    var goalChipText: String? = nil

    var body: some View {
        VStack(spacing: 1) {
            HStack(spacing: 5) {
                Text(title)
                    .font(.subheadline.weight(.semibold))
                    .foregroundStyle(Ember.text)
                    .lineLimit(1)
                    .minimumScaleFactor(0.8)
                    .truncationMode(.tail)
                if let goalChipText {
                    HStack(spacing: 3) {
                        Image(systemName: "circle.inset.filled")
                            .font(.system(size: 8, weight: .semibold))
                        Text(goalChipText)
                            .font(.caption2.weight(.semibold))
                            .monospacedDigit()
                    }
                    .foregroundStyle(Ember.gold)
                    .padding(.horizontal, 6)
                    .padding(.vertical, 1)
                    .background(Ember.gold.opacity(0.14), in: Capsule())
                    .overlay(Capsule().strokeBorder(Ember.gold.opacity(0.35), lineWidth: 0.75))
                    .fixedSize()
                    .accessibilityIdentifier("session-header-goal-chip")
                }
            }
            if let subtitle, !subtitle.isEmpty {
                Text(subtitle)
                    .font(.caption2.monospaced())
                    .foregroundStyle(Ember.textSecondary)
                    .lineLimit(1)
                    .minimumScaleFactor(0.8)
                    .truncationMode(.tail)
            }
        }
        .frame(maxWidth: 260)
        .clipped()
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(
            [title, goalChipText, subtitle].compactMap { $0 }.joined(separator: ", ")
        )
        .accessibilityIdentifier("session-navigation-title")
    }
}

/// Stable native chrome shown until the primary session detail or a cache is
/// available. It keeps the route visibly finished while the transcript tail
/// continues in its own lane.
struct SessionLoadingDock: View {
    var body: some View {
        HStack(spacing: 10) {
            Image(systemName: "text.bubble")
                .foregroundStyle(.secondary)
                .font(.subheadline)
            VStack(alignment: .leading, spacing: 2) {
                Text("Loading session")
                    .font(.subheadline.weight(.semibold))
                Text("Getting the latest messages")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            Spacer(minLength: 0)
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 12)
        .background(
            RoundedRectangle(cornerRadius: 24, style: .continuous)
                .fill(Ember.card)
                .overlay(
                    RoundedRectangle(cornerRadius: 24, style: .continuous)
                        .strokeBorder(Ember.border.opacity(0.9), lineWidth: 0.75)
                )
        )
        .shadow(color: .black.opacity(0.28), radius: 16, y: 5)
        .accessibilityElement(children: .combine)
        .accessibilityIdentifier("session-loading-dock")
    }
}

/// Loud banner shown above the transcript when the session's host machine has
/// broken or stalled transcript shipping, so live activity never masks a stale view.
/// The machine reports this session's provider signed out. A warning above the
/// composer, never a gate: the report can be stale, so sending stays allowed.
struct SessionSignInNotice: View {
    let text: String

    var body: some View {
        HStack(alignment: .top, spacing: 6) {
            Image(systemName: "person.crop.circle.badge.exclamationmark")
                .font(.caption)
                .foregroundStyle(Ember.ember)
            Text(text)
                .font(.caption)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            Spacer(minLength: 0)
        }
        .accessibilityElement(children: .combine)
        .accessibilityIdentifier("session-sign-in-notice")
    }
}

struct SessionSyncWarningBanner: View {
    let warning: SessionSyncWarning

    var body: some View {
        HStack(alignment: .top, spacing: 8) {
            Image(systemName: "exclamationmark.triangle.fill")
                .font(.caption)
                .foregroundStyle(Ember.ember)
                .padding(.top, 2)
            VStack(alignment: .leading, spacing: 2) {
                Text(warning.headline)
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(Ember.ember)
                if let detail = warning.detail, !detail.isEmpty {
                    Text(detail)
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .lineLimit(2)
                }
            }
            Spacer(minLength: 0)
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 8)
        .accessibilityElement(children: .combine)
        .accessibilityIdentifier("session-sync-warning-banner")
    }
}

/// The provider's away recap, above the transcript: the catch-up line the
/// terminal prints in dim text when you come back. Collapsed to two lines;
/// tap to read all of it.
struct SessionRecapBanner: View {
    let recap: SessionRecap
    var usage: SessionUsageLatest? = nil
    var detail: SessionDetail? = nil
    var onDismiss: (() -> Void)? = nil
    @State private var expanded = false

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(alignment: .top, spacing: 8) {
                Button {
                    withAnimation(.easeInOut(duration: 0.15)) { expanded.toggle() }
                } label: {
                    HStack(alignment: .top, spacing: 8) {
                        Image(systemName: "text.quote")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .padding(.top, 2)
                        Text(recap.text)
                            .font(.footnote)
                            .foregroundStyle(.secondary)
                            .multilineTextAlignment(.leading)
                            .lineLimit(expanded ? nil : 2)
                            .frame(maxWidth: .infinity, alignment: .leading)
                    }
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityIdentifier("session-recap")
                // One control: say everything it shows, and that it expands.
                .accessibilityLabel(usage.map { "Recap: \(recap.text). Model: \($0.label)" } ?? "Recap: \(recap.text)")
                .accessibilityValue(expanded ? "Expanded" : "Collapsed")
                .accessibilityHint(expanded ? "Collapses the recap" : "Expands the recap")
                .accessibilityAddTraits(.isButton)

                if let onDismiss {
                    Button(action: onDismiss) {
                        Image(systemName: "xmark")
                            .font(.caption2.weight(.semibold))
                            .foregroundStyle(.secondary)
                            .frame(width: 24, height: 24)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel("Dismiss recap")
                    .accessibilityIdentifier("session-recap-dismiss")
                }
            }
            .padding(.horizontal, 16)

            if usage != nil || detail != nil {
                SessionUsageChip(usage: usage, detail: detail)
            }
        }
        .padding(.vertical, 8)
        .background(.bar)
    }
}

/// Top instrument strip: context ring, % of 1.0M, cost, duration, cwd/branch,
/// permission mode, active crons, and high rate-limit warnings.
struct SessionUsageChip: View {
    let usage: SessionUsageLatest?
    var detail: SessionDetail? = nil

    var body: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 6) {
                if let usage {
                    usageCapsule(usage)
                    ForEach(highRateLimits(for: usage), id: \.kind) { limit in
                        rateLimitPill(limit)
                    }
                }
                if let modeLabel = nonDefaultPermissionLabel {
                    hudPill(
                        text: modeLabel,
                        systemImage: isBypassPermission ? "bolt.shield.fill" : "shield",
                        tint: isBypassPermission ? TranscriptPalette.attention : Ember.textSecondary,
                        border: isBypassPermission ? TranscriptPalette.attention.opacity(0.42) : Ember.border
                    )
                    .accessibilityIdentifier("session-hud-permission-mode")
                }
                if let repoLabel {
                    hudPill(
                        text: repoLabel,
                        systemImage: detail?.worktree != nil ? "point.3.connected.trianglepath.dotted" : "arrow.triangle.branch",
                        tint: Ember.textSecondary
                    )
                    .accessibilityIdentifier("session-hud-repo")
                }
                if let crons = detail?.sessionCrons, !crons.isEmpty {
                    hudPill(
                        text: "\(crons.count) \(crons.count == 1 ? "cron" : "crons")",
                        systemImage: "clock.arrow.2.circlepath",
                        tint: Ember.textSecondary
                    )
                    .accessibilityIdentifier("session-hud-crons")
                }
            }
            .padding(.horizontal, 16)
            .frame(maxWidth: .infinity, alignment: detail == nil ? .trailing : .leading)
        }
        .mask(
            LinearGradient(
                stops: [
                    .init(color: .clear, location: 0),
                    .init(color: .black, location: 0.03),
                    .init(color: .black, location: 0.94),
                    .init(color: .clear, location: 1)
                ],
                startPoint: .leading,
                endPoint: .trailing
            )
        )
    }

    private func usageCapsule(_ usage: SessionUsageLatest) -> some View {
        let pctLabel = usage.formattedContextPercentOfWindow
        let baseLabel: String = {
            guard detail != nil, pctLabel != nil else { return usage.label }
            let filtered = usage.label
                .components(separatedBy: " · ")
                .filter { !$0.trimmingCharacters(in: .whitespacesAndNewlines).lowercased().hasSuffix(" ctx") }
            return filtered.isEmpty ? usage.label : filtered.joined(separator: " · ")
        }()
        var segments = [baseLabel]
        if let pctLabel, !baseLabel.contains("%") {
            segments.append(pctLabel)
        }
        if let cost = usage.formattedCost {
            segments.append(cost)
        }
        if detail == nil, let cum = usage.formattedCumulativeDuration {
            segments.append(cum)
        }
        let combined = segments.joined(separator: " · ")

        return HStack(spacing: 5) {
            if let pct = usage.usedPercent, pct.isFinite, (usage.contextWindow ?? 0) > 0 {
                let fraction = min(max(pct / 100.0, 0), 1)
                let ringColor = pct >= 85 ? Ember.ember : (pct >= 65 ? Ember.flame : Ember.sage)
                ZStack {
                    Circle()
                        .stroke(Ember.border, lineWidth: 2)
                    Circle()
                        .trim(from: 0, to: fraction)
                        .stroke(ringColor, style: StrokeStyle(lineWidth: 2, lineCap: .round))
                        .rotationEffect(.degrees(-90))
                }
                .frame(width: 11, height: 11)
                .accessibilityElement(children: .ignore)
                .accessibilityIdentifier("session-context-ring")
                .accessibilityLabel("Context \(Int(pct.rounded())) percent used")
            }
            Text(combined)
                .font(.caption2.monospacedDigit())
                .foregroundStyle(Ember.textSecondary)
                .lineLimit(1)
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 3)
        .background(Capsule().fill(Ember.well))
        .overlay(Capsule().stroke(Ember.border, lineWidth: 0.75))
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("session-usage-chip")
    }

    private func hudPill(
        text: String,
        systemImage: String,
        tint: Color,
        border: Color = Ember.border
    ) -> some View {
        Label(text, systemImage: systemImage)
            .font(.caption2.weight(.medium))
            .foregroundStyle(tint)
            .lineLimit(1)
            .padding(.horizontal, 8)
            .padding(.vertical, 3)
            .background(Capsule().fill(Ember.well))
            .overlay(Capsule().stroke(border, lineWidth: 0.75))
    }

    private func rateLimitPill(_ limit: SessionRateLimit) -> some View {
        let pct = Int((limit.percentUsed ?? 0).rounded())
        return hudPill(
            text: "\(limit.kind) \(pct)%",
            systemImage: "exclamationmark.triangle.fill",
            tint: TranscriptPalette.attention,
            border: TranscriptPalette.attention.opacity(0.42)
        )
        .accessibilityIdentifier("session-hud-rate-limit")
    }

    private func highRateLimits(for usage: SessionUsageLatest) -> [SessionRateLimit] {
        (usage.rateLimits ?? []).filter { ($0.percentUsed ?? 0) >= 75 }
    }

    private var isBypassPermission: Bool {
        detail?.permissionMode?.trimmingCharacters(in: .whitespacesAndNewlines) == "bypassPermissions"
    }

    private var nonDefaultPermissionLabel: String? {
        guard let raw = detail?.permissionMode?.trimmingCharacters(in: .whitespacesAndNewlines),
              !raw.isEmpty,
              raw != "default" else {
            return nil
        }
        switch raw {
        case "bypassPermissions": return "bypass permissions"
        case "acceptEdits": return "accept edits"
        case "dontAsk": return "don't ask"
        case "plan": return "plan mode"
        default: return raw
        }
    }

    private var repoLabel: String? {
        guard let detail else { return nil }
        let rawPath = detail.worktree?.path ?? detail.cwd
        let dirName = rawPath
            .map { URL(fileURLWithPath: $0).lastPathComponent }
            .flatMap { $0.isEmpty || $0 == "/" ? nil : $0 }
        let branch = detail.worktree?.branch ?? detail.gitBranch
        let wtName = detail.worktree?.name?.trimmingCharacters(in: .whitespacesAndNewlines)
        var parts: [String] = []
        if let wtName, !wtName.isEmpty {
            parts.append("wt:\(wtName)")
        } else if let dirName {
            parts.append(dirName)
        }
        if let branch = branch?.trimmingCharacters(in: .whitespacesAndNewlines), !branch.isEmpty {
            let wtLower = wtName?.lowercased()
            let branchLower = branch.lowercased()
            let branchLeaf = branchLower.split(separator: "/").last.map(String.init)
            let matchesWorktree = wtLower != nil && (branchLower == wtLower || branchLeaf == wtLower)
            if !matchesWorktree {
                parts.append("git:(\(branch))")
            }
        }
        return parts.isEmpty ? nil : parts.joined(separator: " ")
    }
}

import Foundation
import OSLog

/// What an action did, shown at the bottom of the panel.
public struct ActionFeedback: Equatable, Sendable {
    public enum Style: String, Sendable {
        case info
        case success
        case failure
    }

    public let style: Style
    public let title: String
    public let detail: String?

    public init(style: Style, title: String, detail: String? = nil) {
        self.style = style
        self.title = title
        self.detail = detail
    }
}

/// Reads this Mac's health on a timer and publishes what the panel shows.
@MainActor
public final class StatusStore: ObservableObject {
    /// While the panel is open, while the Mac is not set up (sign-in finishes
    /// in Terminal and the browser), and while something is wrong.
    public static let activeIntervalSeconds: TimeInterval = 5
    /// Otherwise only the icon needs to be current.
    public static let idleIntervalSeconds: TimeInterval = 30

    private static let logger = Logger(subsystem: "ai.longhouse.desktop", category: "status-store")

    @Published public private(set) var snapshot: HealthSnapshot?
    @Published public private(set) var rawJSON: Data?
    @Published public private(set) var load: LoadState = .checking
    /// The clock the panel's ages are computed against. Fixture renders pin it
    /// to the reading's own `collected_at`.
    @Published public private(set) var now: Date
    @Published public private(set) var isRefreshing = false
    @Published public private(set) var feedback: ActionFeedback?
    /// Names of projects held until the owner chooses (see `checkProjects`).
    @Published private(set) var newProjects: [String] = []
    private var projectsCheckedAt = Date.distantPast

    public let source: any HealthSource
    private let idleInterval: TimeInterval
    private var pollTask: Task<Void, Never>?
    private var feedbackClearTask: Task<Void, Never>?
    private var lastSuccessAt: Date?
    private var lastLoggedState: String?

    /// How many hosts (menu bar panel, status window) are on screen. An open
    /// panel polls faster and its ages tick.
    private var visiblePanels = 0

    public func panelDidAppear() {
        visiblePanels += 1
        guard visiblePanels == 1, source.isLive else { return }
        now = Date()
        refresh()
        restartPolling()
        checkProjects()
    }

    /// Look for projects the owner has not been asked about, when the panel
    /// opens. The scan reads every transcript's first lines, so at most every
    /// ten minutes, and never on a Mac that did not choose by project.
    private func checkProjects() {
        guard (snapshot?.machineSetup?.chosenProjects ?? 0) > 0,
              Date().timeIntervalSince(projectsCheckedAt) > 600 else { return }
        projectsCheckedAt = Date()
        Task {
            guard let list = try? await LiveSetup().projects() else { return }
            showNew(in: list)
        }
    }

    func showNew(in list: LocalProjects, defaults: UserDefaults = .standard) {
        let reviewed = Set(defaults.stringArray(forKey: SetupModel.reviewedKey) ?? [])
        let home = FileManager.default.homeDirectoryForCurrentUser.path
        newProjects = list.unseen(reviewed: reviewed).map { $0.name(home: home) }
    }

    /// The owner has just seen the whole list.
    func projectsReviewed() {
        newProjects = []
        projectsCheckedAt = Date()
    }

    public func panelDidDisappear() {
        visiblePanels = max(0, visiblePanels - 1)
        guard visiblePanels == 0 else { return }
        clearFeedback()
        restartPolling()
    }

    public init(source: any HealthSource, idleIntervalSeconds: TimeInterval? = nil) {
        self.source = source
        self.idleInterval = idleIntervalSeconds ?? Self.idleIntervalSeconds
        self.now = Date()
        if !source.isLive {
            // A fixture is one immutable reading, loaded synchronously so a
            // render or a UI test sees it on the first frame.
            apply(Result { try source.load() }, at: Date())
            if let collected = snapshot?.collectedAtDate {
                now = collected
                if case .loaded = load { load = .loaded(at: collected) }
            }
        }
    }

    public var model: ControlCenterModel {
        ControlCenterModel.make(snapshot: snapshot, load: load, now: now, newProjects: newProjects)
    }

    /// Begin polling a live source. Safe to call more than once.
    public func start() {
        guard source.isLive, pollTask == nil else { return }
        restartPolling()
    }

    public func stop() {
        pollTask?.cancel()
        pollTask = nil
    }

    /// Read health now unless a reading is already running.
    public func refresh() {
        guard source.isLive, !isRefreshing else { return }
        isRefreshing = true
        let source = self.source
        Task {
            let result = await Task.detached(priority: .userInitiated) {
                Result { try source.load() }
            }.value
            self.isRefreshing = false
            self.apply(result, at: Date())
        }
    }

    /// One blocking reading on the calling thread, for the offscreen snapshot
    /// tool. The app itself reads only through `refresh()`.
    public func readNow() {
        apply(Result { try source.load() }, at: Date())
    }

    public func setFeedback(_ feedback: ActionFeedback?) {
        self.feedback = feedback
        feedbackClearTask?.cancel()
        guard let feedback, feedback.style != .info else { return }
        // Results stay long enough to read, then the panel returns to state.
        feedbackClearTask = Task { [weak self] in
            try? await Task.sleep(for: .seconds(12))
            guard !Task.isCancelled else { return }
            if self?.feedback == feedback { self?.feedback = nil }
        }
    }

    public func clearFeedback() {
        feedbackClearTask?.cancel()
        feedback = nil
    }

    private func restartPolling() {
        guard source.isLive else { return }
        pollTask?.cancel()
        pollTask = Task { [weak self] in
            while !Task.isCancelled {
                guard let self else { return }
                self.refresh()
                let interval = self.pollInterval
                try? await Task.sleep(for: .seconds(interval))
                // Ages on screen move even when a reading changes nothing.
                self.now = Date()
            }
        }
    }

    private var pollInterval: TimeInterval {
        if visiblePanels > 0 { return Self.activeIntervalSeconds }
        let model = self.model
        if model.tone == .attention || model.tone == .problem || snapshot?.needsSetup == true {
            return Self.activeIntervalSeconds
        }
        return idleInterval
    }

    private func apply(_ result: Result<(snapshot: HealthSnapshot, raw: Data), Error>, at date: Date) {
        now = date
        switch result {
        case let .success(reading):
            if snapshot != reading.snapshot { snapshot = reading.snapshot }
            rawJSON = reading.raw
            lastSuccessAt = date
            load = .loaded(at: date)
        case let .failure(error):
            let message = error.localizedDescription
            Self.logger.error("Status check failed: \(message, privacy: .public)")
            load = .failed(message: message, command: source.describedCommand, lastSuccessAt: lastSuccessAt)
        }
        // What the panel says, once per change, so `log show` can answer
        // "what did the menu bar say then?".
        let model = self.model
        let state = "\(model.tone): \(model.title)"
        if state != lastLoggedState {
            lastLoggedState = state
            Self.logger.notice("Panel: \(state, privacy: .public)")
        }
    }
}

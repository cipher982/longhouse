import Foundation

/// Session-wide, including earlier turns. Only an exact session ID is a
/// navigation target. An assignment can arrive before its worker transcript.
struct SubagentRoster {
    // Match the five-second catalog allowance for parent/child clock skew.
    private static let clockSkew: TimeInterval = 5

    enum Status: String {
        case failed = "Failed"
        case cancelled = "Stopped"
        case blocked = "Blocked"
        case queued = "Queued"
        case starting = "Starting"
        case running = "Running"
        case waiting = "Waiting"
        case idle = "Idle"
        case finished = "Finished"
        case unknown = "Unknown"

        init(_ raw: String?) {
            switch raw?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() {
            case "failed", "error": self = .failed
            case "cancelled", "canceled", "stopped", "killed", "aborted": self = .cancelled
            case "blocked": self = .blocked
            case "running": self = .running
            case "queued": self = .queued
            case "starting": self = .starting
            case "waiting", "paused": self = .waiting
            case "idle": self = .idle
            case "finished", "completed", "done": self = .finished
            default: self = .unknown
            }
        }

        var terminal: Bool { self == .failed || self == .cancelled || self == .finished }

        var isActive: Bool {
            switch self {
            case .queued, .starting, .running, .waiting, .blocked: true
            case .failed, .cancelled, .idle, .finished, .unknown: false
            }
        }

        init(task: SessionDelegationTask) {
            let reported = Status(task.status)
            let progress = Status(task.nativeProgress?.status)
            self = reported.terminal || reported == .queued || progress == .unknown ? reported : progress
        }
    }

    struct Entry: Identifiable {
        let id: String
        let child: SessionSubagent?
        let task: SessionDelegationTask?
        let reference: SubagentReference?
        let taskDeadline: Date?
        var level: Int = 1

        var sessionId: String? { child?.sessionId ?? task?.sessionId }
        var title: String {
            if let child, child.description != nil || task?.description == nil {
                return Subagents.label(for: child)
            }
            let meta = reference?.metadata
            return [task?.description, meta?.description, meta?.role, meta?.name,
                    meta?.agentNickname, meta?.agentRole, meta?.subagentType, meta?.agentPath, task?.agentType]
                .compactMap { $0?.trimmingCharacters(in: .whitespacesAndNewlines) }
                .first { !$0.isEmpty } ?? reference?.providerSessionId ?? task?.id ?? "Subagent"
        }

        var startedAt: String {
            child?.startedAt ?? task?.startedAt ?? reference?.at ?? task?.firstObservedAt ?? ""
        }

        /// When the present assignment began: a resumed worker's own first
        /// record can be hours older.
        var workingSince: String? {
            task?.startedAt ?? task?.firstObservedAt ?? child?.startedAt
        }

        var lastActivity: Date? {
            [task?.nativeProgress?.observedAt, task?.lastActivityAt, child?.lastActivityAt,
             child?.metadata?.liveObservedAt, task?.endedAt, startedAt]
                .compactMap { $0.flatMap(LonghouseDateParser.parse) }.max()
        }

        // endedAt can be the last observed transcript event. It does not
        // prove completion. A live claim expires even if no push follows it.
        func status(at now: Date) -> Status {
            let live = Status(child?.liveStatus)
            let terminal = live.terminal || child?.finished == true
            let reported = task.map(Status.init(task:)) ?? .unknown
            let delegated = taskDeadline.map { $0 <= now } == true && !reported.terminal ? .unknown : reported
            if let task, let child, terminal != delegated.terminal, delegated != .unknown {
                // A later message can resume a completed worker. Require a new
                // observation outside the parent/child clock skew allowance.
                let latestActivity = [child.lastActivityAt, child.endedAt, child.metadata?.liveObservedAt]
                    .compactMap { $0.flatMap(LonghouseDateParser.parse) }.max()
                let observed = terminal
                    ? child.metadata?.finishedAt.flatMap(LonghouseDateParser.parse) ?? latestActivity
                    : latestActivity
                if let observed, let latest = task.workerTimestamp {
                    if terminal && latest.timeIntervalSince(observed) > SubagentRoster.clockSkew { return delegated }
                    if delegated.terminal && observed.timeIntervalSince(latest) > SubagentRoster.clockSkew {
                        return Status(child.expiringLiveStatus(at: now).liveStatus)
                    }
                }
            }
            if live == .failed || live == .cancelled { return live }
            if delegated == .failed || delegated == .cancelled { return delegated }
            if terminal || delegated == .finished { return .finished }
            if delegated != .unknown { return delegated }
            return Status(child?.expiringLiveStatus(at: now).liveStatus)
        }

        func transcriptChild(at now: Date) -> SessionSubagent? {
            guard var child else { return nil }
            let state = status(at: now)
            switch state {
            case .finished: child.liveStatus = nil
            case .cancelled: child.liveStatus = "cancelled"
            case .unknown: child.liveStatus = nil
            default: child.liveStatus = state.rawValue.lowercased()
            }
            if state.terminal { child.finished = true }
            else if state != .unknown { child.finished = false }
            return child
        }

        /// What it is doing now, while it is active.
        func step(at now: Date) -> String? {
            switch status(at: now) {
            case .running, .waiting, .blocked, .starting:
                let progress = taskDeadline.map { $0 <= now } == true ? nil : task?.nativeProgress
                return progress?.stepLabel ?? progress?.lastIntent ?? progress?.currentTool
                    ?? child?.metadata?.liveStepLabel ?? child?.metadata?.liveCurrentTool
            default: return nil
            }
        }

        func detail(at now: Date) -> String? { step(at: now) ?? child?.lastVisibleTextPreview }

        /// The provider's own id for it, normalized.
        var nativeId: String? { Subagents.normalizedAgentKey(child?.providerSessionId ?? task?.id) }
    }

    let entries: [Entry]
    let activeCount: Int
    let nextDeadline: Date?
    let transcriptChildren: [SessionSubagent]

    init(
        parentSessionId: String? = nil,
        children: [SessionSubagent] = [],
        references: [SubagentReference] = [],
        facts: SessionDelegationFacts? = nil,
        now: Date = Date()
    ) {
        var rows: [String: Entry] = [:]
        var nativeKeys: [String: String] = [:]
        for child in children {
            let key = "session:" + child.id
            let direct = child.parentSessionId.map { $0 == parentSessionId }
                ?? (child.parentAgentId == nil && (child.spawnDepth ?? 1) <= 1)
            if direct, child.metadata?.originKind != "hatch_automation",
               let native = Subagents.normalizedAgentKey(child.providerSessionId) {
                // A reused native ID alone cannot choose a transcript.
                if let other = nativeKeys[native], other != key {
                    nativeKeys[native] = "task:" + native
                } else {
                    nativeKeys[native] = key
                }
            }
            rows[key] = Entry(id: key, child: child, task: nil, reference: nil, taskDeadline: nil)
        }
        for ref in references where ref.kind == "delegation.spawn" && ref.sessionId == nil {
            guard let native = Subagents.normalizedAgentKey(ref.providerSessionId), nativeKeys[native] == nil else { continue }
            let key = "spawn:" + native
            nativeKeys[native] = key
            rows[key] = Entry(id: key, child: nil, task: nil, reference: ref, taskDeadline: nil)
        }
        let pending = facts?.state == "pending" && facts?.isValid(asOf: now) == true
        let active = pending ? facts?.items ?? [] : []
        let recent = (facts?.recentItems ?? []).filter { Status($0.status).terminal }
        // Recent outcomes survive expiry of the active snapshot. A bare,
        // unbound history ID cannot establish another worker by itself.
        for task in recent + active where task.isRosterWorker {
            guard let native = Subagents.normalizedAgentKey(task.id) else { continue }
            let exact = task.sessionId.map { "session:" + $0 }
            let key = exact ?? nativeKeys[native] ?? "task:" + native
            let terminal = Status(task: task).terminal
            if terminal && exact == nil && rows[key] == nil { continue }
            if let previous = rows[key]?.task, let previousAt = previous.workerTimestamp {
                if let current = task.workerTimestamp, current < previousAt { continue }
                if Status(task: previous).terminal, !terminal,
                   (task.workerTimestamp ?? .distantPast).timeIntervalSince(previousAt) <= SubagentRoster.clockSkew { continue }
            }
            var reference = rows[key]?.reference
            if let ref = nativeKeys[native], ref.hasPrefix("spawn:"), ref != key {
                reference = rows.removeValue(forKey: ref)?.reference
            }
            let deadline = terminal ? nil : facts?.validUntil.flatMap(SessionClock.deadline)
            rows[key] = Entry(id: key, child: rows[key]?.child, task: task, reference: reference,
                              taskDeadline: deadline)
        }
        transcriptChildren = children.compactMap { rows["session:" + $0.id]?.transcriptChild(at: now) }
        // Some harnesses expose an exact parent but omit spawn depth.
        // Count ancestors only within this roster, never by shared run ID.
        for (key, entry) in rows {
            var parent = entry.child?.parentSessionId
            var visited: Set<String> = [key]
            while let id = parent, let ancestor = rows["session:" + id]?.child {
                guard visited.insert("session:" + id).inserted else { break }
                parent = ancestor.parentSessionId
            }
            rows[key]?.level = max(visited.count, entry.child?.spawnDepth ?? entry.task?.spawnDepth ?? 1)
        }
        activeCount = rows.values.filter { $0.status(at: now).isActive }.count
        nextDeadline = (rows.values.compactMap(\.taskDeadline) + children.compactMap(\.liveDeadline)).min()
        // Provider timestamps can have different fractional precision and offsets.
        let timestamps = rows.mapValues { LonghouseDateParser.parse($0.startedAt) ?? Date.distantPast }
        entries = rows.values.sorted { lhs, rhs in
            let left = timestamps[lhs.id] ?? .distantPast
            let right = timestamps[rhs.id] ?? .distantPast
            if left == right { return lhs.id < rhs.id }
            return left > right
        }
    }
}

extension SubagentRoster {
    /// Those at work, and those that started since `turnStart` and are back:
    /// the branches under the live line. Oldest first, each with the agents it
    /// started right under it.
    func branches(since turnStart: Date?, at now: Date) -> [Entry] {
        let listed = entries.reversed().filter { entry in
            let status = entry.status(at: now)
            if status.isActive { return true }
            guard status.terminal, let turnStart, let started = entry.workingSince.flatMap(LonghouseDateParser.parse) else { return false }
            return started >= turnStart
        }
        let ids = Set(listed.compactMap(\.sessionId))
        let parentOf = { (entry: Entry) in entry.child?.parentSessionId.flatMap { ids.contains($0) && $0 != entry.sessionId ? $0 : nil } }
        let children = Dictionary(grouping: listed.filter { parentOf($0) != nil }) { parentOf($0)! }
        var out: [Entry] = []
        var placed: Set<String> = []
        func place(_ entry: Entry) {
            guard placed.insert(entry.id).inserted else { return }
            out.append(entry)
            for child in entry.sessionId.flatMap({ children[$0] }) ?? [] { place(child) }
        }
        listed.filter { parentOf($0) == nil }.forEach(place)
        // Two that name each other as parents still show.
        listed.forEach(place)
        return out
    }

    /// Whether the transcript's last line has agents at work to list.
    func listsAgents(at now: Date) -> Bool {
        entries.contains { $0.status(at: now).isActive }
    }
}

extension SessionDelegationFacts {
    /// The background work the transcript's live line does not list (web's
    /// `workBesideAgents`): commands, monitors, tasks, and an agent whose state
    /// nobody knows. What a listed agent runs itself stays too: its line does
    /// not say so. A report past its window comes back whole, because the live
    /// line then lists no one. Nil when only agents run.
    func besideAgents(asOf now: Date) -> SessionDelegationFacts? {
        guard state == "pending", isValid(asOf: now), let items else { return self }
        guard items.contains(where: { $0.isRosterWorker && SubagentRoster.Status(task: $0).isActive }) else { return self }
        let rest = items.filter { task in
            guard task.isRosterWorker else { return !task.isInternal }
            let status = SubagentRoster.Status(task: task)
            return !status.isActive && !status.terminal
        }
        let left = max(rest.count, (count ?? 0) - (items.count - rest.count))
        guard left > 0 else { return nil }
        return SessionDelegationFacts(
            state: state,
            count: left,
            kinds: Dictionary(rest.map { ($0.kind, 1) }, uniquingKeysWith: +),
            source: source,
            observedAt: observedAt,
            validUntil: validUntil,
            items: rest.isEmpty ? nil : rest,
            recentItems: recentItems?.filter { !$0.isRosterWorker },
            // `summary` counted the agents.
            blocksParent: blocksParent
        )
    }
}

extension SessionDelegationTask {
    var isRosterWorker: Bool {
        !isInternal && ["subagent", "agent", "teammate"].contains(kind)
    }

    fileprivate var workerTimestamp: Date? {
        let terminal = SubagentRoster.Status(task: self).terminal
        return [startedAt, lastActivityAt, nativeProgress?.observedAt, terminal ? endedAt : nil]
            .compactMap { $0.flatMap(LonghouseDateParser.parse) }.max()
    }
}

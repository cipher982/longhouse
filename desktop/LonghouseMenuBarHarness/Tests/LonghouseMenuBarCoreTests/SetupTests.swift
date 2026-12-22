import Foundation
import Testing
@testable import LonghouseMenuBarCore

/// Records what setup did, in order, and fails where a test asks it to.
private final class ScriptedSetup: SetupBackend, @unchecked Sendable {
    var steps: [String] = []
    var failure: (step: String, error: SetupFailure)?
    var list = LocalProjects(projects: [], unplaced: 0, errors: 0, chosen: false)
    var hasSyncedBefore = false

    private func step(_ name: String) throws {
        steps.append(name)
        if let failure, failure.step == name { throw failure.error }
    }

    func install() async throws { try step("install") }
    func connect(to address: ServerAddress, allowUnencrypted: Bool, approving: @escaping @Sendable () async -> Void) async throws {
        try step("connect \(address.url)\(allowUnencrypted ? " unencrypted" : "")")
        await approving()
    }
    func projects() async throws -> LocalProjects { try step("list"); return list }
    func save(_ projects: [(path: String, past: Bool)]) async throws {
        try step("save " + projects.map { "\($0.path)\($0.past ? "+past" : "")" }.joined(separator: ","))
    }
    func startSyncing() async throws { try step("start") }
}

// One at a time: a render holds the main actor the others wait on.
@MainActor
@Suite(.serialized)
struct SetupTests {
    private let backend = ScriptedSetup()
    private let defaults = UserDefaults(suiteName: "SetupTests-\(UUID().uuidString)")!

    private func model() -> SetupModel {
        SetupModel(backend: backend, machineName: "mac", home: "/Users/dana", defaults: defaults)
    }

    private func settle(_ model: SetupModel, until done: (SetupModel.Phase) -> Bool) async throws {
        let deadline = ContinuousClock.now.advanced(by: .seconds(5))
        while !done(model.phase), ContinuousClock.now < deadline { try await Task.sleep(for: .milliseconds(5)) }
        try #require(done(model.phase), "stuck at \(model.phase)")
        try await Task.sleep(for: .milliseconds(5))
    }

    private func project(_ path: String, daysAgo: Double = 0, exists: Bool = true, selected: Bool = false, past: Bool = false) -> LocalProject {
        LocalProject(
            path: path, agents: ["claude": 1], sessions: 1, bytes: 1,
            lastUsedMs: Int64((Date().timeIntervalSince1970 - daysAgo * 86_400) * 1000), exists: exists, selected: selected, past: past
        )
    }

    @Test func nothingIsTickedAndNothingStartsUntilTheOwnerChooses() async throws {
        backend.list.projects = [project("/w/app"), project("/w/client")]
        let setup = model()
        setup.typedAddress = "dana.longhouse.ai"
        setup.connect()
        try await settle(setup) { $0 == .choosing }
        // The empty choice is on disk before this Mac is signed in.
        #expect(backend.steps == ["install", "save ", "connect https://dana.longhouse.ai", "list"])
        #expect(setup.ticked.isEmpty)
        setup.sync()
        #expect(setup.phase == .choosing, "no project, no sync")

        setup.ticked = ["/w/app"]
        setup.includePast = false
        setup.sync()
        try await settle(setup) { $0 == .syncing }
        #expect(backend.steps.suffix(2) == ["save /w/app", "start"])
        #expect(setup.syncedCount == 1)
    }

    /// The browser covers this window, and the app has no Dock icon to find it by.
    @Test func theWindowReturnsWhenTheBrowserIsDone() async throws {
        let setup = model()
        var returns = 0
        setup.browserFinished = { returns += 1 }
        setup.typedAddress = "dana.longhouse.ai"
        setup.connect()
        try await settle(setup) { $0 == .choosing }
        #expect(returns == 1)
        setup.phase = .approving
        setup.cancel()
        #expect(returns == 1, "cancelling happens in the window itself")
    }

    @Test func theProjectBeingReadIsTickedButNoOther() async throws {
        backend.list.projects = [project("/w/app"), project("/w/client")]
        let setup = model()
        setup.suggest("/w/client")
        setup.choose(server: nil)
        try await settle(setup) { $0 == .choosing }
        #expect(setup.ticked == ["/w/client"])
    }

    @Test func changingProjectsKeepsAPastThatAlreadySyncs() async throws {
        backend.list.projects = [project("/w/app", selected: true, past: true), project("/w/new")]
        let setup = model()
        setup.choose(server: nil)
        try await settle(setup) { $0 == .choosing }
        #expect(setup.ticked == ["/w/app"])
        setup.ticked.insert("/w/new")
        setup.includePast = false
        setup.sync()
        try await settle(setup) { $0 == .syncing }
        #expect(backend.steps.contains("save /w/app+past,/w/new"))
    }

    @Test func reconnectingAMacThatHasSyncedKeepsItsChoice() async throws {
        backend.hasSyncedBefore = true
        let setup = model()
        setup.typedAddress = "https://dana.longhouse.ai"
        setup.connect()
        try await settle(setup) { $0 == .syncing }
        #expect(backend.steps == ["install", "connect https://dana.longhouse.ai", "start"])
    }

    @Test func aFailureSaysWhatHappenedAndTriesTheSameStepAgain() async throws {
        let failure = SetupFailure(title: "not encrypted", message: "", details: "", retry: .connectUnencrypted)
        backend.failure = ("connect http://10.0.0.5:8080", failure)
        let setup = model()
        setup.typedAddress = "http://10.0.0.5:8080"
        setup.connect()
        try await settle(setup) { $0 == .failed(failure) }
        #expect(!backend.steps.contains("list"))
        setup.retry(failure.retry)
        try await settle(setup) { $0 == .choosing }
        #expect(backend.steps.contains("connect http://10.0.0.5:8080 unencrypted"))
    }

    @Test func onlyFoldersThatExistAreOfferedFirst() async throws {
        backend.list.projects = [project("/w/app", daysAgo: 1), project("/tmp/gone", exists: false), project("/w/old", daysAgo: 90)]
        let setup = model()
        setup.choose(server: nil)
        try await settle(setup) { $0 == .choosing }
        #expect(setup.shown.map(\.path) == ["/w/app", "/w/old"])
        #expect(setup.goneCount == 1)
        setup.tickRecent()
        #expect(setup.ticked == ["/w/app"])
    }

    @Test func aProjectSeenAfterSetupIsNamedOnce() async throws {
        backend.list.projects = [project("/w/app", selected: true), project("/w/declined")]
        let setup = model()
        setup.choose(server: nil)
        try await settle(setup) { $0 == .choosing }
        setup.markReviewed()
        let reviewed = Set(defaults.stringArray(forKey: SetupModel.reviewedKey) ?? [])
        var later = backend.list
        later.chosen = true
        later.projects += [project("/w/acme-v2"), project("/tmp/x", exists: false)]
        #expect(later.unseen(reviewed: reviewed).map(\.path) == ["/w/acme-v2"])
        later.chosen = false
        #expect(later.unseen(reviewed: reviewed).isEmpty, "a Mac that syncs everything holds nothing")
    }

    @Test func addressesKeepOnlyTheServer() throws {
        #expect(ServerAddress(" Dana.longhouse.ai/timeline?x=1 ")?.url == "https://dana.longhouse.ai")
        #expect(ServerAddress("http://100.1.2.3:8080")?.host == "100.1.2.3:8080")
        for bad in ["", "dana", "ftp://a.b", "https://dana.longhouse.ai@evil.example", "javascript:alert(1)", "https://"] {
            #expect(ServerAddress(bad) == nil, "\(bad)")
        }
        let link = try #require(URL(string: "longhouse://connect?url=https%3A%2F%2Fdana.longhouse.ai%2Fx"))
        #expect(ServerAddress(link: link)?.url == "https://dana.longhouse.ai")
        for bad in ["longhouse://other?url=https://a.b", "https://connect?url=https://a.b", "longhouse://connect"] {
            #expect(ServerAddress(link: try #require(URL(string: bad))) == nil, "\(bad)")
        }
    }

    @Test func everySetupScreenRenders() throws {
        let folder = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: folder) }
        for screen in SetupSamples.screens {
            try SetupSamples.render(screen, to: folder.appending(path: screen + ".png"), appearance: .light)
        }
        #expect(throws: (any Error).self) {
            try SetupSamples.render("nope", to: folder.appending(path: "nope.png"), appearance: .light)
        }
    }

    @Test func aCommandReportsItsOutputAndStatus() async throws {
        let result = try await Command("/bin/sh", ["-c", "cat; echo bad >&2; exit 3"], input: Data("in".utf8)).run()
        #expect(result.status == 3)
        #expect(String(decoding: result.output, as: UTF8.self) == "in")
        #expect(result.text.contains("bad"))
    }

    /// Waiting on a run loop here lost some exits and hung setup for good.
    @Test(.timeLimit(.minutes(1))) func everyCommandReportsItsExit() async throws {
        try await withThrowingTaskGroup(of: Int32.self) { group in
            for _ in 0 ..< 200 { group.addTask { try await Command("/usr/bin/true", []).run().status } }
            for try await status in group { #expect(status == 0) }
        }
    }

    @Test func cancellingACommandEndsIt() async throws {
        let started = ContinuousClock.now
        let task = Task { try await Command("/bin/sleep", ["30"]).run() }
        try await Task.sleep(for: .milliseconds(100))
        task.cancel()
        await #expect(throws: CancellationError.self) { try await task.value }
        #expect(started.duration(to: .now) < .seconds(5))
    }
}

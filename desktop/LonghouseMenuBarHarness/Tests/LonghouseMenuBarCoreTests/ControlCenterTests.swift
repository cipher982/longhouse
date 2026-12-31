import Foundation
import Testing
@testable import LonghouseMenuBarCore

private let packageRoot = URL(fileURLWithPath: #filePath)
    .deletingLastPathComponent()
    .deletingLastPathComponent()
    .deletingLastPathComponent()

private func fixture(_ name: String) throws -> HealthSnapshot {
    try HealthSnapshot.decode(Data(contentsOf: packageRoot.appendingPathComponent("Fixtures/\(name).json")))
}

/// What the panel says for a fixture, measured from the fixture's own clock.
private func model(_ name: String) throws -> ControlCenterModel {
    let snapshot = try fixture(name)
    let now = try #require(snapshot.collectedAtDate)
    return ControlCenterModel.make(snapshot: snapshot, load: .loaded(at: now), now: now)
}

struct ControlCenterTests {
    // MARK: Decoding

    @Test func everyFixtureDecodes() throws {
        let names = try FileManager.default.contentsOfDirectory(atPath: packageRoot.appendingPathComponent("Fixtures").path)
            .filter { $0.hasSuffix(".json") }
        #expect(names.count >= 10)
        for name in names {
            _ = try fixture(String(name.dropLast(5)))
        }
    }

    /// The engine's golden envelope (`engine/src/device.rs`,
    /// `desktop_envelope_matches_the_swift_consumer_fixture`) must decode.
    @Test func engineGoldenEnvelopeDecodes() throws {
        let data = try Data(contentsOf: packageRoot.appendingPathComponent(
            "Tests/LonghouseMenuBarCoreTests/Fixtures/native-desktop-health.json"
        ))
        let snapshot = try HealthSnapshot.decode(data)
        #expect(snapshot.serverLabel == "fixture.invalid")
        #expect(snapshot.realtime?.machineName == "example-machine")
        #expect(snapshot.engineStatus?.payload != nil)
    }

    @Test func timestampsWithMicrosecondsAndOffsetsParse() throws {
        let snapshot = try fixture("healthy")
        let collected = try #require(snapshot.collectedAtDate)
        let uploaded = try #require(snapshot.lastUploadDate)
        #expect(collected.timeIntervalSince(uploaded).rounded() == 12)
    }

    // MARK: States

    @Test func healthyMacIsSyncingWithNothingToFix() throws {
        let m = try model("healthy")
        #expect(m.tone == .ok)
        #expect(m.title == "Syncing")
        #expect(m.subtitle == "example.longhouse.ai")
        #expect(m.card == nil)
        #expect(m.iconBadge == nil)
        #expect(m.facts.map(\.text) == ["Uploads up to date · last upload 12s ago", "All history imported"])
        #expect(m.footer == "laptop · Longhouse 0.1.108")
    }

    @Test func importIsProgressNotAProblem() throws {
        let m = try model("importing-history")
        #expect(m.tone == .ok)
        #expect(m.iconBadge == nil)
        #expect(m.facts.map(\.text).contains("Importing history · \(1240.formatted(.number)) conversations left"))
        #expect(m.facts.first?.text.hasPrefix("Uploading") == true)
    }

    @Test func unconnectedMacOffersConnectAndSearch() throws {
        let m = try model("setup-required")
        #expect(m.title == "Not connected yet")
        #expect(m.card?.action == .connect)
        #expect(m.card?.secondaryAction == .searchHistory)
        #expect(m.facts.isEmpty)
        #expect(m.iconBadge == nil, "A Mac that is not set up yet is not broken")
    }

    @Test func aConnectedMacWithNoChoiceAsksForOneInsteadOfReportingAFault() throws {
        let m = try model("choose-projects")
        #expect(m.title == "No projects selected")
        #expect(m.card?.action == .chooseProjects)
        #expect(m.subtitle == "example.longhouse.ai")
        #expect(m.card?.detail == nil)
        #expect(m.iconBadge == nil)
    }

    @Test func aNewProjectIsNamedWhileSyncingAndNeverHidesAProblem() throws {
        func make(_ fixture: String, _ names: [String]) throws -> ControlCenterModel {
            let url = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
                .appendingPathComponent("../../Fixtures/\(fixture).json")
            let snapshot = try HealthSnapshot.decode(Data(contentsOf: url))
            return ControlCenterModel.make(snapshot: snapshot, now: snapshot.collectedAtDate ?? Date(), newProjects: names)
        }
        let one = try make("healthy", ["acme-v2"])
        #expect(one.title == "Syncing" && one.iconBadge == nil)
        #expect(one.card?.detail == "acme-v2 isn’t syncing")
        #expect(one.card?.action == .chooseProjects)
        #expect(try make("healthy", ["a", "b", "c"]).card?.detail == "a and 2 other projects aren’t syncing")
        #expect(try make("not-running", ["acme-v2"]).card?.action == .repair)
    }

    @Test func noInstalledCommandMeansSetup() {
        let m = ControlCenterModel.make(snapshot: .notInstalled, load: .loaded(at: Date()), now: Date())
        #expect(m.title == "Not connected yet")
    }

    @Test func stoppedServiceIsRedWithRepair() throws {
        let m = try model("not-running")
        #expect(m.tone == .problem)
        #expect(m.title == "Longhouse isn't running")
        #expect(m.card?.action == .repair)
        #expect(m.iconBadge == .problem)
        #expect(m.facts.first?.text == "Uploads stopped · last upload 3h ago")
    }

    @Test func lowDiskOpensStorageSettings() throws {
        let m = try model("disk-low")
        #expect(m.tone == .attention)
        #expect(m.card?.action == .openStorageSettings)
        #expect(m.iconBadge == .attention)
    }

    @Test func unreachableServerNamesTheServer() throws {
        let m = try model("cant-reach-server")
        #expect(m.title == "Can't reach example.longhouse.ai")
        #expect(m.card?.detail == "Retrying…")
        #expect(m.card?.action == .showDetails)
        #expect(m.facts.first?.text == "Uploads stalled · last upload 21m ago")
        #expect(m.facts.first?.tone == .attention)
    }

    @Test func unreachableWithAnEmptyQueueShowsOnlyTheLastUpload() throws {
        let m = try model("retrying-no-backlog")
        #expect(m.card?.detail == "Retrying…")
        #expect(m.facts.first?.text == "Last upload 6m ago")
        #expect(m.facts.first?.tone == .neutral)
    }

    @Test func blockedUploadsShowDetails() throws {
        let m = try model("upload-blocked")
        #expect(m.title == "Some uploads failed")
        #expect(m.facts.first?.text == "Last upload 12s ago")
        #expect(m.facts.first?.tone == .neutral)
        #expect(m.card?.detail == nil)
        #expect(m.card?.action == .showDetails)
    }

    @Test func offlineIsInformationNotAProblem() throws {
        let m = try model("offline")
        #expect(m.title == "Offline")
        #expect(m.tone == .info)
        #expect(m.card == nil)
        #expect(m.iconBadge == nil)
        #expect(m.facts.first?.text == "Uploads paused · last upload 43m ago")
    }

    @Test func offlineHidesTheUnreachableCard() throws {
        var snapshot = try fixture("cant-reach-server")
        snapshot.engineStatus?.payload?.isOffline = true
        let now = try #require(snapshot.collectedAtDate)
        let m = ControlCenterModel.make(snapshot: snapshot, load: .loaded(at: now), now: now)
        #expect(m.title == "Offline")
    }

    @Test func serverUpdateIsInformation() throws {
        let m = try model("updating")
        #expect(m.title == "Server updating")
        #expect(m.tone == .info)
        #expect(m.iconBadge == nil)
    }

    @Test func unrecognizedReasonUsesTheEngineSummary() throws {
        let m = try model("unrecognized-reason")
        #expect(m.title == "Longhouse needs attention")
        #expect(m.card?.detail == "Session discovery failed")
        #expect(m.card?.action == .showDetails)
    }

    @Test func passingReasonsNeverEarnACard() {
        let snapshot = HealthSnapshot(healthState: "degraded", severity: "yellow", reasons: ["engine_reconciling"])
        let m = ControlCenterModel.make(snapshot: snapshot, load: .loaded(at: Date()), now: Date())
        #expect(m.card == nil)
        #expect(m.tone == .ok)
    }

    @Test func wrongInstallLocationSaysWhereItIs() {
        let m = ControlCenterModel.make(
            snapshot: .installLocationBlocked(path: "/Users/example/Downloads/Longhouse.app"),
            load: .loaded(at: Date()), now: Date()
        )
        #expect(m.title == "Move Longhouse to Applications")
        #expect(m.card?.detail?.contains("/Users/example/Downloads/Longhouse.app") == true)
        #expect(m.card?.action == .revealApp)
    }

    // MARK: Trust

    @Test func firstReadingIsChecking() {
        let m = ControlCenterModel.make(snapshot: nil, load: .checking, now: Date())
        #expect(m.title == "Checking this Mac…")
        #expect(m.tone == .neutral)
        #expect(m.iconBadge == nil)
    }

    @Test func failingCommandSaysSoAndOffersRetry() {
        let m = ControlCenterModel.make(
            snapshot: nil,
            load: .failed(message: "No such file", command: "/missing/longhouse local-health --json", lastSuccessAt: nil),
            now: Date()
        )
        #expect(m.title == "Can't read this Mac's status")
        #expect(m.card?.action == .refresh)
        #expect(m.card?.detail?.contains("/missing/longhouse") == true)
        #expect(m.iconBadge == .attention)
    }

    @Test func oneFailureAfterAGoodReadingKeepsTheReading() throws {
        let snapshot = try fixture("healthy")
        let now = Date()
        let brief = ControlCenterModel.make(
            snapshot: snapshot,
            load: .failed(message: "timed out", command: nil, lastSuccessAt: now.addingTimeInterval(-20)),
            now: now
        )
        #expect(brief.title == "Syncing")
        let long = ControlCenterModel.make(
            snapshot: snapshot,
            load: .failed(message: "timed out", command: nil, lastSuccessAt: now.addingTimeInterval(-600)),
            now: now
        )
        #expect(long.title == "Can't read this Mac's status")
    }

    @Test func aReadingThatStoppedUpdatingIsNotTrusted() throws {
        let snapshot = try fixture("healthy")
        let now = Date()
        let m = ControlCenterModel.make(snapshot: snapshot, load: .loaded(at: now.addingTimeInterval(-300)), now: now)
        #expect(m.title == "Can't read this Mac's status")
    }

    // MARK: Store, config and commands

    @MainActor
    @Test func fixtureStoreLoadsOnceOnItsOwnClock() throws {
        let store = StatusStore(source: FixtureHealthSource(fileURL: packageRoot.appendingPathComponent("Fixtures/healthy.json")))
        #expect(store.model.title == "Syncing")
        #expect(store.now == store.snapshot?.collectedAtDate)
        let raw = try #require(store.rawJSON)
        #expect(String(decoding: raw, as: UTF8.self).contains("\"collected_at\""))
    }

    @Test func configParsesTheFlagsScriptsPass() throws {
        let config = try AppConfig.parse(arguments: [
            "--live", "--health-exec", "/bin/cat", "--health-arg", "/tmp/health.json",
            "--refresh-seconds", "20", "--quit-after", "3", "--effect-mode", "log-only",
            "--exercise-actions", "refresh,repair,copyDiagnostics", "--ui-url", "https://example.longhouse.ai",
        ])
        #expect(config.source.isLive)
        #expect(config.source.describedCommand == "/bin/cat /tmp/health.json")
        #expect(config.idleRefreshSeconds == 20)
        #expect(config.quitAfterSeconds == 3)
        #expect(config.effectMode == .logOnly)
        #expect(config.exerciseActions == [.refresh, .repair, .copyDiagnostics])
        #expect(!config.showWindowOnLaunch)

        let opened = try AppConfig.parse(arguments: [])
        #expect(opened.showWindowOnLaunch)
        #expect(throws: HealthSourceError.self) { try AppConfig.parse(arguments: ["--bogus"]) }
        #expect(throws: HealthSourceError.self) { try AppConfig.parse(arguments: ["--exercise-actions", "dance"]) }
    }

    @Test func commandSourceReadsAnExplicitCommand() throws {
        let path = packageRoot.appendingPathComponent("Fixtures/healthy.json").path
        let source = CommandHealthSource(launchPath: "/bin/cat", arguments: [path], bundlePath: "/tmp/not-an-app")
        let reading = try source.load()
        #expect(reading.snapshot.serverLabel == "example.longhouse.ai")
    }

    @Test func commandSourceReportsTheFailure() {
        let source = CommandHealthSource(launchPath: "/bin/sh", arguments: ["-c", "echo broken >&2; exit 3"], bundlePath: "/tmp/not-an-app")
        #expect(throws: HealthSourceError.commandFailed("broken")) { try source.load() }
    }

    @Test func appOutsideApplicationsIsBlocked() throws {
        let source = CommandHealthSource(launchPath: "/bin/cat", arguments: ["/dev/null"], bundlePath: "/Users/example/Downloads/Longhouse.app")
        #expect(try source.load().snapshot.installLocationBlockedPath == "/Users/example/Downloads/Longhouse.app")
    }

    @Test func repairAddsServiceRepairOnlyForServiceReasons() throws {
        let home = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        let bin = home.appendingPathComponent(".local/bin")
        try FileManager.default.createDirectory(at: bin, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: home) }
        let executable = bin.appendingPathComponent("longhouse")
        FileManager.default.createFile(atPath: executable.path, contents: Data("#!/bin/sh\n".utf8), attributes: [.posixPermissions: 0o755])

        let plain = try #require(LonghouseCLI.repairInvocation(reasons: ["service_stopped"], homeDirectory: home, pathEnvironment: ""))
        #expect(plain.arguments == ["machine", "repair", "--json"])
        let service = try #require(LonghouseCLI.repairInvocation(reasons: ["service_not_installed"], homeDirectory: home, pathEnvironment: ""))
        #expect(service.arguments.last == "--repair-service")
    }

    @Test func repairOutputBecomesFeedback() {
        let recovered = RepairResult.feedback(for: Data(#"{"state":"service_recovered","headline":"Service restarted"}"#.utf8))
        #expect(recovered.style == .success)
        let refused = RepairResult.feedback(for: Data(#"{"state":"rejected_busy","headline":"Busy"}"#.utf8))
        #expect(refused.style == .failure && refused.title == "Repair refused")
        #expect(RepairResult.feedback(for: Data("not json".utf8)).style == .failure)
    }

    @Test func terminalScriptEscapesQuotes() {
        let script = ActionRunner.terminalScriptSource(command: #"'/a b/longhouse' local-health "x""#)
        #expect(script.contains(#"do script "'/a b/longhouse' local-health \"x\"""#))
        #expect(script.contains("activate"))
    }

    @Test func agesAreCompact() {
        #expect(AgeLabel.compact(12) == "12s")
        #expect(AgeLabel.compact(125) == "2m")
        #expect(AgeLabel.compact(7300) == "2h")
        #expect(AgeLabel.compact(200_000) == "2d")
        #expect(AgeLabel.ago(0) == "just now")
        #expect(AgeLabel.ago(-3) == "just now")
        #expect(AgeLabel.ago(12) == "12s ago")
    }

    @Test func noUploadSinceARestartIsNotNeverUploaded() throws {
        var snapshot = try fixture("healthy")
        snapshot.engineStatus?.payload?.lastShipAt = nil
        let now = try #require(snapshot.collectedAtDate)
        let m = ControlCenterModel.make(snapshot: snapshot, load: .loaded(at: now), now: now)
        #expect(m.facts.first?.text == "No uploads since Longhouse started")
        #expect(m.title == "Syncing")
    }
}

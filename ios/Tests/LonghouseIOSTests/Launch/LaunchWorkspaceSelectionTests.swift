import Foundation
import Testing
@testable import Longhouse

struct LaunchWorkspaceSelectionTests {
    private func workspace(_ path: String, score: Double) -> WorkspaceSuggestion {
        WorkspaceSuggestion(path: path, label: URL(fileURLWithPath: path).lastPathComponent, score: score)
    }

    @Test
    func freshRankingAlwaysReplacesImplicitCachedDefault() {
        let fresh = [
            workspace("/Users/example/git/zerg", score: 200),
            workspace("/Users/example/git/old", score: 100),
        ]

        let selection = resolveFreshWorkspaceSelection(
            currentPath: "/Users/example/git/old",
            source: .implicitDefault,
            suggestions: fresh
        )

        #expect(selection == WorkspaceSelectionResolution(
            path: "/Users/example/git/zerg",
            source: .implicitDefault
        ))
    }

    @Test
    func freshRankingReplacesRemovedImplicitDefault() {
        let selection = resolveFreshWorkspaceSelection(
            currentPath: "/Users/example/.longhouse/canaries/provider-live/cursor/workspace",
            source: .implicitDefault,
            suggestions: [workspace("/Users/example/git/zerg", score: 200)]
        )

        #expect(selection.path == "/Users/example/git/zerg")
        #expect(selection.source == .implicitDefault)
    }

    @Test
    func freshRankingPreservesExplicitValidChoice() {
        let fresh = [
            workspace("/Users/example/git/zerg", score: 200),
            workspace("/Users/example/git/g55", score: 100),
        ]

        let selection = resolveFreshWorkspaceSelection(
            currentPath: "/Users/example/git/g55",
            source: .explicitUserChoice,
            suggestions: fresh
        )

        #expect(selection == WorkspaceSelectionResolution(
            path: "/Users/example/git/g55",
            source: .explicitUserChoice
        ))
    }

    @Test
    func freshRankingPreservesExplicitAbsoluteManualChoice() {
        let selection = resolveFreshWorkspaceSelection(
            currentPath: "/Volumes/dev/project",
            source: .explicitUserChoice,
            suggestions: [workspace("/Users/example/git/zerg", score: 200)]
        )

        #expect(selection.path == "/Volumes/dev/project")
        #expect(selection.source == .explicitUserChoice)
    }

    @Test
    func aFolderUnderAnUnknownHomeCanBeLaunched() {
        #expect(["/srv/app", "~", "~/git/project"].allSatisfy(isLaunchFolder))
        #expect(!["", "git/project", "~other/project"].contains(where: isLaunchFolder))
        let selection = resolveFreshWorkspaceSelection(
            currentPath: "~/git/project",
            source: .explicitUserChoice,
            suggestions: [workspace("/home/example/git/other", score: 200)]
        )
        #expect(selection.path == "~/git/project")
    }

    @Test
    func aModelPickedByHandMovesOnlyToAMachineThatListsIt() {
        func choices(_ rows: [MachineModel], multi: Bool = false) -> MachineModelsResponse {
            MachineModelsResponse(multiProvider: multi, configuredDefault: nil, models: rows)
        }
        func row(_ source: MachineModel.Source, updateRequired: Bool = false) -> MachineModel {
            MachineModel(model: "gpt-6.3-astra", source: source, deviceId: "b", updateRequired: updateRequired)
        }
        let pick = LaunchModelPick(deviceId: "a", model: "gpt-6.3-astra", effort: "high")
        #expect(pick.holds(on: "a", choices: .empty))
        #expect(pick.holds(on: "b", choices: choices([row(.machine)])))
        #expect(!pick.holds(on: "b", choices: .empty))
        #expect(!pick.holds(on: "b", choices: choices([row(.history)])))
        #expect(!pick.holds(on: "b", choices: choices([row(.machine, updateRequired: true)])))
        #expect(!pick.holds(on: "b", choices: choices([row(.machine)], multi: true)))
        #expect(!LaunchModelPick(deviceId: "a", model: nil, effort: nil).holds(on: "b", choices: choices([row(.machine)])))
    }

    @Test
    func theModelIsSettledOnlyByAnAnswerFromThisRun() {
        var entry = MachineModelCatalogStore.Entry(catalog: MachineModelCatalog(deviceId: "a", providers: []))
        #expect(!entry.settled)
        entry.loading = true
        #expect(!entry.settled)
        entry.fetchedAt = Date()
        #expect(!entry.settled)
        entry.loading = false
        #expect(entry.settled)
        #expect(MachineModelCatalogStore.Entry(failed: true).settled)
    }

    @Test
    func versionTwoCacheIgnoresVersionOneKeyAndRoundTrips() throws {
        let suite = "LaunchWorkspaceSelectionTests.\(UUID().uuidString)"
        let defaults = try #require(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        defaults.set(Data("stale".utf8), forKey: "longhouse.launch.workspaces.cache.v1")

        #expect(WorkspaceSuggestionsCacheStore.load(
            serverURL: "https://demo.longhouse.ai",
            deviceId: "cinder",
            defaults: defaults
        ) == nil)

        let expected = [workspace("/Users/example/git/zerg", score: 200)]
        WorkspaceSuggestionsCacheStore.save(
            workspaces: expected,
            serverURL: "https://demo.longhouse.ai",
            deviceId: "cinder",
            defaults: defaults
        )
        #expect(WorkspaceSuggestionsCacheStore.load(
            serverURL: "https://demo.longhouse.ai",
            deviceId: "cinder",
            defaults: defaults
        ) == expected)
    }
}

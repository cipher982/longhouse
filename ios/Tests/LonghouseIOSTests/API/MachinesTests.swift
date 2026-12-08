import Foundation
import Testing
@testable import Longhouse

@Suite(.serialized)
struct MachinesTests {
    @Test
    func onlineLabelRollsOverToDaysLikeTheWebMachinePage() {
        let now = LonghouseDateParser.parse("2026-10-04T12:00:00Z")!
        #expect(machineOnlineLabel(connectedSince: nil, now: now) == "just connected")
        #expect(machineOnlineLabel(connectedSince: "2026-10-04T11:59:30Z", now: now) == "just connected")
        #expect(machineOnlineLabel(connectedSince: "2026-10-04T11:55:00Z", now: now) == "online for 5m")
        #expect(machineOnlineLabel(connectedSince: "2026-10-03T23:28:00Z", now: now) == "online for 12h 32m")
        // Three days used to read "online 74h 5m".
        #expect(machineOnlineLabel(connectedSince: "2026-10-01T09:55:00Z", now: now) == "online for 3d 2h")
    }

    @Test
    func contractSummaryDecodesAndDefaultsOptionalFields() throws {
        let data = try #require("""
        {
          "generated_at": "2026-10-03T16:40:00Z",
          "days": 14,
          "utc_offset_minutes": -300,
          "first_day": "2026-09-20",
          "last_day": "2026-10-03",
          "machines": [{
            "machine": {
              "device_id": "cinder",
              "machine_name": "cinder",
              "online": true,
              "control_channel_status": "connected",
              "supports": ["omp.sign_in"],
              "control_operations_by_provider": {},
              "last_seen_at": "2026-10-03T16:40:00Z",
              "engine_build": null,
              "launch": {
                "blocked_by": null,
                "providers": [{"provider": "omp"}],
                "default_provider": "omp",
                "unavailable_providers": []
              }
            },
            "activity": {
              "sessions_started": 254,
              "daily": [{"date": "2026-09-20", "total": 45, "by_provider": {"omp": 43, "cursor": 1, "opencode": 1}}],
              "top_projects": [{"project": "zerg", "sessions": 78}],
              "latest_session": null,
              "live_count": 9,
              "live_sessions": [{"session_id": "abc", "title": "Working", "project": "zerg", "provider": "omp", "last_activity_at": null, "activity_state": "working"}]
            },
            "sync": {
              "reported_at": "2026-10-03T16:40:00Z",
              "report_age_seconds": 8,
              "stale": false,
              "status": "healthy",
              "status_summary": "All imported",
              "engine_version": null,
              "last_upload_at": "2026-10-03T16:39:52Z",
              "upload_p95_ms": 42,
              "waiting_uploads": 0,
              "failed_uploads": 0,
              "history": {"state": "current", "source_count": 3, "remaining_bytes": 0, "remaining_records": 0, "acknowledged_records": 20}
            }
          }]
        }
        """.data(using: .utf8))

        let response = try JSONDecoder.snakeCase.decode(MachinesSummaryResponse.self, from: data)
        #expect(response.machines.count == 1)
        #expect(response.machines[0].machine.machineName == "cinder")
        #expect(response.machines[0].activity.liveCount == 9)
        #expect(response.machines[0].activity.daily[0].byProvider["omp"] == 43)
        #expect(response.machines[0].sync?.history.state == "current")

        let sparse = try #require("{\"machines\":[{\"machine\":{\"device_id\":\"old\",\"machine_name\":\"old\",\"online\":false,\"launch\":{\"providers\":[]}}}]}".data(using: .utf8))
        let sparseResponse = try JSONDecoder.snakeCase.decode(MachinesSummaryResponse.self, from: sparse)
        #expect(sparseResponse.days == 14)
        #expect(sparseResponse.machines[0].activity.liveSessions.isEmpty)
        #expect(sparseResponse.machines[0].sync == nil)
    }

    @Test
    func summaryURLUsesTimelineRouteAndLocalOffset() throws {
        let baseURL = try #require(URL(string: "https://demo.longhouse.ai"))
        let components = try #require(URLComponents(
            url: LonghouseAPI.machineSummariesURL(baseURL: baseURL, days: 14, utcOffsetMinutes: -300),
            resolvingAgainstBaseURL: false
        ))
        #expect(components.path == "/api/timeline/machines/summary")
        #expect(components.queryItems == [
            URLQueryItem(name: "days", value: "14"),
            URLQueryItem(name: "utc_offset_minutes", value: "-300"),
        ])
    }

    @Test
    func servedStatusDecodesAndMapsToneToRole() throws {
        let data = try #require("""
        {"machine": {"device_id": "cube", "machine_name": "cube", "online": true,
                     "launch": {"providers": [{"provider": "claude"}]},
                     "status": {"tone": "live", "label": "Ready", "hint": null, "quiet": false}},
         "status": {"tone": "idle", "label": "Online, idle", "hint": null, "quiet": false}}
        """.data(using: .utf8))
        let summary = try JSONDecoder.snakeCase.decode(MachineSummary.self, from: data)
        #expect(summary.machine.status?.label == "Ready")

        // The summary's status supersedes the directory's own.
        let status = machineStatus(machine: summary.machine, summaryStatus: summary.status)
        #expect(status.text == "Online, idle")
        #expect(status.role == .idle)

        let cases: [(String, MachineStatusRole)] = [
            ("live", .live), ("idle", .idle), ("attention", .attention),
            ("fault", .fault), ("quiet", .quiet), ("off", .off),
        ]
        for (tone, role) in cases {
            let served = MachineServedStatus(tone: tone, label: tone)
            #expect(machineStatus(machine: machine(online: true), summaryStatus: served).role == role)
        }
    }

    @Test
    func statusKeepsLastSeenSeparateFromRepairAction() {
        let now = Date(timeIntervalSince1970: 1_791_043_200)
        let offline = machineStatus(
            machine: machine(online: false, lastSeenAt: "2026-09-25T16:40:00Z"),
            summaryStatus: MachineServedStatus(tone: "off", label: "Offline"),
            now: now
        )
        #expect(offline.detail?.hasPrefix("last seen ") == true)

        let repair = machineStatus(
            machine: machine(online: false, blockedBy: "runtime_unreachable"),
            summaryStatus: MachineServedStatus(
                tone: "fault",
                label: "Needs repair",
                hint: "Run longhouse local-health on this machine to inspect the fault"
            ),
            now: now
        )
        #expect(repair.detail == "Run longhouse local-health on this machine to inspect the fault")
    }

    @Test
    func aHostWithoutServedStatusIsNeverCalledIdle() {
        let status = machineStatus(machine: machine(online: true))
        #expect(status.text == "Online")
        #expect(status.detail == nil)
    }

    @Test
    func machineModelCatalogDecodesEveryProviderFromOneResponse() throws {
        let data = try #require("""
        {
          "device_id": "workbench",
          "providers": [
            {
              "provider": "cursor",
              "default": {"model": "kimi-k3", "label": "Kimi K3 Max"},
              "models": [
                {"model": "kimi-k3", "label": "Kimi K3 Max", "source": "machine", "device_id": "workbench", "last_used_at": null},
                {"model": "grok-4.7", "label": "grok 4.7", "source": "history", "device_id": "laptop", "last_used_at": "2026-11-23T19:05:00Z"},
                {"model": "composer-2.5", "label": "composer-2.5", "source": "history", "device_id": "workbench", "last_used_at": null}
              ]
            },
            {"provider": "codex", "default": null, "models": [
              {"model": "gpt-6.2-sol", "label": "GPT-6.2-Sol", "source": "machine", "device_id": "workbench", "last_used_at": null}
            ]}
          ]
        }
        """.data(using: .utf8))

        let catalog = try JSONDecoder.snakeCase.decode(MachineModelCatalog.self, from: data)
        #expect(catalog.deviceId == "workbench")
        let response = catalog.choices(for: "cursor")
        #expect(response.configuredDefault == MachineModelDefault(model: "kimi-k3", label: "Kimi K3 Max"))
        #expect(response.listed.map(\.model) == ["kimi-k3"])
        #expect(response.history.map(\.model) == ["grok-4.7", "composer-2.5"])
        #expect(catalog.choices(for: "codex").models.map(\.model) == ["gpt-6.2-sol"])
        #expect(catalog.choices(for: "pi") == .empty)
        // A named default is the starting choice: the launch sends no model.
        #expect(response.launchStartModel == nil)
        #expect(MachineModelsResponse(configuredDefault: nil, models: response.models).launchStartModel == "grok-4.7")

        #expect(
            ModelPickerView.rowDetail(
                for: response.models[1],
                currentDeviceId: "workbench",
                machineNamesByDeviceId: ["laptop": "MacBook Pro"]
            ) == "grok-4.7 · on MacBook Pro"
        )
        #expect(ModelPickerView.rowDetail(for: response.models[0], currentDeviceId: "workbench") == "kimi-k3")
        #expect(ModelPickerView.rowDetail(for: response.models[2], currentDeviceId: "workbench") == nil)
    }

    @Test
    func machineModelsURLAsksOncePerMachine() throws {
        let base = try #require(URL(string: "https://david.longhouse.ai"))
        let url = LonghouseAPI.machineModelsURL(baseURL: base, deviceId: "cube-ws")
        #expect(url.absoluteString == "https://david.longhouse.ai/api/timeline/machines/cube-ws/models?limit=12")
    }

    private func claudeChoices() -> MachineModelsResponse {
        MachineModelsResponse(
            configuredDefault: MachineModelDefault(model: "opus", label: "Opus 5.5"),
            models: [
                MachineModel(model: "claude-opus-5-5", label: "Opus 5.5", source: .machine, deviceId: "cube-ws"),
                MachineModel(model: "claude-sonnet-5-5", label: "Sonnet 5.5", source: .machine, deviceId: "cube-ws"),
                MachineModel(model: "claude-opus-4-8", label: "opus 4.8", source: .history, deviceId: "cinder"),
            ]
        )
    }

    @Test
    func modelPickerNormalizesSeparatorsAndCase() {
        #expect(ModelPickerQuery.normalize("Claude Opus_5.5") == "claude-opus-5-5")
        #expect(ModelPickerQuery.normalize("vendor//model..x") == "vendor-model-x")
    }

    @Test
    func aTypoSuggestsTheListedIdAndStillOffersTheTypedOne() {
        let result = ModelPickerQuery.filter(claudeChoices(), query: " claude-opus-5.5 ")
        #expect(result.didYouMean?.model == "claude-opus-5-5")
        #expect(result.listed.isEmpty)
        #expect(result.custom == "claude-opus-5.5")
    }

    @Test
    func anUnlistedCurrentIdLeadsWithItsListedSpellingBelow() {
        let result = ModelPickerQuery.filter(claudeChoices(), query: "", selectedModel: "claude-opus-5.5")
        #expect(result.current == "claude-opus-5.5")
        #expect(result.didYouMean?.model == "claude-opus-5-5")
        #expect(result.listed.map(\.model) == ["claude-sonnet-5-5"])
        #expect(result.custom == nil)
        let listed = ModelPickerQuery.filter(claudeChoices(), query: "", selectedModel: "Claude-Sonnet-5-5")
        #expect(listed.current == nil && listed.didYouMean == nil && listed.listed.count == 2)
        let unknown = ModelPickerQuery.filter(claudeChoices(), query: "", selectedModel: "gpt-6")
        #expect(unknown.current == "gpt-6" && unknown.didYouMean == nil)
    }

    @Test
    func anExactIdOffersNoCustomRowAndNoSuggestion() {
        let result = ModelPickerQuery.filter(claudeChoices(), query: "CLAUDE-SONNET-5-5")
        #expect(result.didYouMean == nil)
        #expect(result.listed.map(\.model) == ["claude-sonnet-5-5"])
        #expect(result.custom == nil)
    }

    @Test
    func searchMatchesLabelsAndIdsAcrossSections() {
        let result = ModelPickerQuery.filter(claudeChoices(), query: "opus")
        #expect(result.listed.map(\.model) == ["claude-opus-5-5"])
        #expect(result.history.map(\.model) == ["claude-opus-4-8"])
        #expect(result.custom == "opus")
        let empty = ModelPickerQuery.filter(claudeChoices(), query: "")
        #expect(empty.listed.count == 2 && empty.history.count == 1 && empty.custom == nil)
    }

    @Test
    func theChipNamesTheRowAndFlagsAnIdTheMachineDoesNotList() {
        let choices = claudeChoices()
        #expect(ModelChipDisplay.resolve(model: "claude-opus-5-5", choices: choices, noModelTitle: "Default")
            == ModelChipDisplay(title: "Opus 5.5", isUnlisted: false))
        #expect(ModelChipDisplay.resolve(model: "claude-opus-5.5", choices: choices, noModelTitle: "Default")
            == ModelChipDisplay(title: "claude-opus-5.5", isUnlisted: true))
        #expect(ModelChipDisplay.resolve(model: nil, choices: choices, noModelTitle: "Default")
            == ModelChipDisplay(title: "Opus 5.5", isUnlisted: false))
        // Before any list arrives there is nothing to doubt a typed id against.
        #expect(ModelChipDisplay.resolve(model: "claude-opus-5.5", choices: .empty, noModelTitle: "Default")
            == ModelChipDisplay(title: "claude-opus-5.5", isUnlisted: false))
        #expect(ModelChipDisplay.resolve(model: nil, choices: .empty, noModelTitle: "Default").title == "Default")
    }

    private func machine(
        online: Bool,
        lastSeenAt: String? = "2026-10-03T16:40:00Z",
        blockedBy: String? = nil,
        unavailable: [MachineLaunchUnavailableProvider] = []
    ) -> MachineDirectoryEntry {
        MachineDirectoryEntry(
            deviceId: UUID().uuidString,
            machineName: "fixture",
            online: online,
            controlChannelStatus: online ? "connected" : "control_down",
            supports: [],
            lastSeenAt: lastSeenAt,
            engineBuild: nil,
            launch: MachineLaunchProjection(
                blockedBy: blockedBy,
                providers: [],
                defaultProvider: nil,
                unavailableProviders: unavailable
            )
        )
    }

    private func unavailable(_ provider: String, reason: String) -> MachineLaunchUnavailableProvider {
        MachineLaunchUnavailableProvider(provider: provider, reason: reason, remediation: nil)
    }
}

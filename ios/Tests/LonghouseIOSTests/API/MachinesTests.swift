import CoreGraphics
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
    func aNewSessionStartsOnTheServersMachineNotTheFirstOne() throws {
        func directory(_ launches: [(String, String)]) throws -> [MachineDirectoryEntry] {
            let rows = launches.map { id, launch in
                #"{"device_id":"\#(id)","machine_name":"\#(id)","online":true,"launch":\#(launch)}"#
            }
            let body = #"{"machines":[\#(rows.joined(separator: ","))]}"#
            return try JSONDecoder.snakeCase.decode(MachineDirectoryResponse.self, from: Data(body.utf8)).machines
        }
        let ready = #"{"providers":[{"provider":"codex"}],"default_provider":"codex","is_default":false}"#
        let chosen = #"{"providers":[{"provider":"codex"},{"provider":"claude"}],"default_provider":"claude","is_default":true}"#
        let signedOut = #"{"blocked_by":"providers_not_ready","providers":[],"default_provider":null,"unavailable_providers":[{"provider":"claude","reason":"not_authenticated"}]}"#
        let asleep = #"{"blocked_by":"control_down","providers":[],"default_provider":null}"#

        let start = try directory([("build-box", ready), ("workbench", chosen)]).launchDefault
        #expect(start?.deviceId == "workbench")
        #expect(start?.defaultProvider == "claude")
        #expect(try directory([("asleep", asleep), ("build-box", ready)]).launchDefault?.deviceId == "build-box")
        #expect(try directory([("asleep", asleep), ("out", signedOut)]).launchDefault?.deviceId == "out")
        #expect(try directory([("out", signedOut)]).launchDefault?.defaultProvider == "claude")
        #expect(try directory([]).launchDefault == nil)

        let refused = try directory([("a", #"{"providers":[{"provider":"claude"}],"unavailable_providers":[{"provider":"claude","reason":"auth_failed"},{"provider":"pi","reason":"not_authenticated"}]}"#)])
        #expect(refused[0].agents == ["claude", "pi"])

        let standIn = #"{"providers":[{"provider":"codex"}],"default_provider":"codex","is_default":true,"instead_of":"out"}"#
        let fleet = try directory([("build-box", standIn), ("spare", ready), ("out", signedOut)])
        #expect(fleet.standInNote(for: "build-box") == "out can't start sessions right now, using build-box.")
        #expect(fleet.standInNote(for: "spare") == nil)
    }

    @Test
    func effortIsSentOnlyWhereTheModelTakesItSeparately() {
        let choices = MachineModelsResponse(configuredDefault: nil, models: [
            MachineModel(model: "gem-low", source: .machine, deviceId: "a", efforts: ["low", "high"],
                         effortVariants: ["low": "gem-low", "high": "gem-high"]),
            MachineModel(model: "plain", source: .machine, deviceId: "a", efforts: ["low", "high"]),
        ])
        #expect(ModelEffortStyle.effortToSend(model: "gem-high", effort: "high", in: choices) == nil)
        #expect(ModelEffortStyle.effortToSend(model: "plain", effort: "high", in: choices) == "high")
        #expect(ModelEffortStyle.effortToSend(model: "plain", effort: "max", in: choices) == nil)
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
              "recommended_model": "grok-4.7",
              "recommended_effort": "high",
              "models": [
                {"model": "kimi-k3", "label": "Kimi K3 Max", "source": "machine", "device_id": "workbench", "last_used_at": null},
                {"model": "grok-4.7", "label": "grok 4.7", "source": "history", "device_id": "laptop", "last_used_at": "2026-11-23T19:05:00Z"},
                {"model": "composer-2.5", "label": "composer-2.5", "source": "history", "device_id": "workbench", "last_used_at": null}
              ]
            },
            {"provider": "codex", "default": null, "models": [
              {"model": "gpt-6.2-sol", "label": "GPT-6.2-Sol", "source": "machine", "device_id": "workbench", "last_used_at": null, "is_new": true}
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
        #expect(catalog.choices(for: "codex").models.map(\.isNew) == [true])
        #expect(response.models.allSatisfy { !$0.isNew })
        #expect(catalog.choices(for: "pi") == .empty)
        // The server picks the starting model, even over the CLI's own default.
        #expect(response.recommendedModel == "grok-4.7")
        #expect(response.recommendedEffort == "high")
        #expect(catalog.choices(for: "codex").recommendedModel == nil)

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
        #expect(result.recent.isEmpty && result.more.isEmpty && result.results.isEmpty)
        #expect(result.custom == "claude-opus-5.5")
    }

    @Test
    func anUnlistedCurrentIdLeadsWithItsListedSpellingBelow() {
        let result = ModelPickerQuery.filter(claudeChoices(), query: "", selectedModel: "claude-opus-5.5")
        #expect(result.current == "claude-opus-5.5")
        #expect(result.didYouMean?.model == "claude-opus-5-5")
        #expect(result.recent.isEmpty)
        #expect(result.more.map(\.model) == ["claude-sonnet-5-5", "claude-opus-4-8"])
        #expect(result.custom == nil)
        let listed = ModelPickerQuery.filter(claudeChoices(), query: "", selectedModel: "Claude-Sonnet-5-5")
        #expect(listed.current == nil && listed.didYouMean == nil && listed.recent.isEmpty && listed.more.count == 3)
        let unknown = ModelPickerQuery.filter(claudeChoices(), query: "", selectedModel: "gpt-6")
        #expect(unknown.current == "gpt-6" && unknown.didYouMean == nil && unknown.more.count == 3)
    }

    @Test
    func anExactIdOffersNoCustomRowAndNoSuggestion() {
        let result = ModelPickerQuery.filter(claudeChoices(), query: "CLAUDE-SONNET-5-5")
        #expect(result.didYouMean == nil)
        #expect(result.results.map(\.model) == ["claude-sonnet-5-5"])
        #expect(result.custom == nil)
    }

    @Test
    func searchMatchesLabelsIdsAndRoutes() {
        let result = ModelPickerQuery.filter(claudeChoices(), query: "opus")
        #expect(result.results.map(\.model) == ["claude-opus-5-5", "claude-opus-4-8"])
        #expect(result.custom == "opus")
        let empty = ModelPickerQuery.filter(claudeChoices(), query: "")
        #expect(empty.recent.isEmpty && empty.more.count == 3 && empty.custom == nil)
    }

    @Test
    func recentModelsRankByLastUseAndKeepUnlistedHistoryAsMore() {
        let now = Date()
        func ago(_ seconds: TimeInterval) -> String {
            ISO8601DateFormatter().string(from: now.addingTimeInterval(-seconds))
        }
        let choices = MachineModelsResponse(
            configuredDefault: nil,
            models: [
                MachineModel(model: "gpt-5.5", label: "gpt-5.5", source: .machine, deviceId: "cinder"),
                MachineModel(model: "gpt-6.3-astra", label: "GPT-6.3 Astra", source: .machine, deviceId: "cinder", lastUsedAt: ago(60)),
                MachineModel(model: "gpt-5.6-luna", label: "GPT-5.6 Luna", source: .machine, deviceId: "cinder"),
                MachineModel(model: "gpt-5.5-legacy", label: "legacy", source: .history, deviceId: "cinder", lastUsedAt: ago(3 * 86_400)),
                MachineModel(model: "gemini-4-neon", label: "Gemini 4 Neon", source: .history, deviceId: "cinder", lastUsedAt: ago(2 * 3600)),
            ]
        )
        let result = ModelPickerQuery.filter(choices, query: "")
        #expect(result.recent.map(\.model) == ["gpt-6.3-astra", "gemini-4-neon", "gpt-5.5-legacy"])
        #expect(result.more.map(\.model) == ["gpt-5.5", "gpt-5.6-luna"])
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

    @Test
    func modelCatalogDecodesUpstreamRouteEffortsAndVariants() throws {
        let data = try #require("""
        {
          "device_id": "workbench",
          "providers": [
            {
              "provider": "omp",
              "multi_provider": true,
              "default": {
                "model": "cursor/gemini-4-neon",
                "label": "gemini-4-neon",
                "upstream_provider": "cursor",
                "effort": "high"
              },
              "default_efforts": ["low", "medium", "high", "xhigh"],
              "default_effort": "high",
              "models": [
                {
                  "model": "amazon-bedrock/global.openai.gpt-6.2-sol",
                  "label": "global.openai.gpt-6.2-sol",
                  "source": "machine",
                  "device_id": "workbench",
                  "upstream_provider": "bedrock",
                  "efforts": ["low", "medium", "high", "xhigh"],
                  "default_effort": "high"
                },
                {
                  "model": "cursor/gemini-4-neon",
                  "label": "gemini-4-neon",
                  "source": "machine",
                  "device_id": "workbench",
                  "upstream_provider": "cursor",
                  "efforts": ["low", "medium", "high"],
                  "default_effort": "high"
                }
              ]
            },
            {
              "provider": "antigravity",
              "multi_provider": false,
              "default": {
                "model": null,
                "label": "Gemini 4 Neon",
                "effort": "high"
              },
              "default_efforts": ["low", "medium", "high", "xhigh"],
              "default_effort": "high",
              "models": [
                {
                  "model": "gemini-4-neon-high",
                  "label": "gemini-4-neon",
                  "source": "machine",
                  "device_id": "workbench",
                  "efforts": ["low", "medium", "high", "xhigh"],
                  "default_effort": "high",
                  "effort_variants": {
                    "low": "gemini-4-neon-low",
                    "medium": "gemini-4-neon-medium",
                    "high": "gemini-4-neon-high",
                    "xhigh": "gemini-4-neon-xhigh"
                  }
                }
              ]
            }
          ]
        }
        """.data(using: .utf8))

        let catalog = try JSONDecoder.snakeCase.decode(MachineModelCatalog.self, from: data)
        let omp = catalog.choices(for: "omp")
        #expect(omp.multiProvider == true)
        #expect(omp.distinctRoutes == ["bedrock", "cursor"])
        #expect(omp.configuredDefault?.upstreamProvider == "cursor")
        #expect(omp.configuredDefault?.effort == "high")

        // Search matches upstream route name.
        let cursorSearch = ModelPickerQuery.filter(omp, query: "cursor")
        #expect(cursorSearch.results.map(\.model) == ["cursor/gemini-4-neon"])

        // Multi-provider chip surfaces route pill + orthogonal effort.
        let ompChip = ModelChipDisplay.resolve(
            model: "amazon-bedrock/global.openai.gpt-6.2-sol",
            effort: "xhigh",
            choices: omp,
            noModelTitle: "Default"
        )
        #expect(ompChip.title == "global.openai.gpt-6.2-sol")
        #expect(ompChip.route == "bedrock")
        #expect(ompChip.effort == "xhigh")
        #expect(ompChip.pinnedEffort == "xhigh")
        #expect(ompChip.efforts == ["low", "medium", "high", "xhigh"])
        #expect(ompChip.isVariantEffort == false)
        #expect(ompChip.isUnlisted == false)

        // Unprefixed session model matches prefixed OMP catalog row without flagging unlisted,
        // and invalid explicit effort ("ultra") clamps back to row default instead of displaying bogus tier.
        let bareOmpChip = ModelChipDisplay.resolve(
            model: "global.openai.gpt-6.2-sol",
            effort: "ultra",
            choices: omp,
            noModelTitle: "Default"
        )
        #expect(bareOmpChip.title == "global.openai.gpt-6.2-sol")
        #expect(bareOmpChip.route == "bedrock")
        #expect(bareOmpChip.effort == "high")
        #expect(bareOmpChip.pinnedEffort == nil)
        #expect(bareOmpChip.isUnlisted == false)

        // Antigravity variant-encoded model is matched (never flagged unlisted) and resolves effort from variant wire id.
        let agy = catalog.choices(for: "antigravity")
        let agyQuery = ModelPickerQuery.filter(agy, query: "", selectedModel: "gemini-4-neon-xhigh")
        #expect(agyQuery.current == nil)
        #expect(agyQuery.results.isEmpty)
        #expect(agyQuery.recent.isEmpty && agyQuery.more.count == 1)

        let agyChip = ModelChipDisplay.resolve(
            model: "gemini-4-neon-xhigh",
            effort: nil,
            choices: agy,
            noModelTitle: "Default"
        )
        #expect(agyChip.title == "gemini-4-neon")
        #expect(agyChip.effort == "xhigh")
        #expect(agyChip.pinnedEffort == "xhigh")
        #expect(agyChip.efforts == ["low", "medium", "high", "xhigh"])
        #expect(agyChip.isVariantEffort == true)
        #expect(agyChip.isUnlisted == false)

        // Default-by-label (Antigravity default.model == nil) still resolves efforts and swaps wire model on effort switch.
        let agyDefaultChip = ModelChipDisplay.resolve(model: nil, effort: nil, choices: agy, noModelTitle: "Default")
        #expect(agyDefaultChip.title == "Gemini 4 Neon")
        #expect(agyDefaultChip.effort == "high")
        #expect(agyDefaultChip.pinnedEffort == nil)
        #expect(agyDefaultChip.efforts == ["low", "medium", "high", "xhigh"])

        // Tapping Default on Antigravity must NEVER emit an orthogonal effort (server rejects with 400).
        let agyDefaultPick = ModelEffortStyle.resolveSelection(
            row: nil,
            wireModel: nil,
            explicitEffort: nil,
            currentEffort: "xhigh",
            choices: agy
        )
        #expect(agyDefaultPick.model == nil)
        #expect(agyDefaultPick.effort == nil)

        let agySwitch = ModelEffortStyle.resolveEffortSwitch(
            pickedEffort: "xhigh",
            selectedModel: nil,
            choices: agy
        )
        #expect(agySwitch.didChangeModel == true)
        #expect(agySwitch.model == "gemini-4-neon-xhigh")
        #expect(agySwitch.effort == nil)

        // Orthogonal harness effort switch keeps model and returns explicit effort.
        let ompSwitch = ModelEffortStyle.resolveEffortSwitch(
            pickedEffort: "low",
            selectedModel: "amazon-bedrock/global.openai.gpt-6.2-sol",
            choices: omp
        )
        #expect(ompSwitch.didChangeModel == false)
        #expect(ompSwitch.model == "amazon-bedrock/global.openai.gpt-6.2-sol")
        #expect(ompSwitch.effort == "low")
    }

    @Test func reasoningDetentMathAlignsStopsAndClampsNearestIndex() {
        #expect(ReasoningDetentMath.fraction(index: 0, count: 5) == 0)
        #expect(ReasoningDetentMath.fraction(index: 2, count: 5) == 0.5)
        #expect(ReasoningDetentMath.fraction(index: 4, count: 5) == 1)
        #expect(ReasoningDetentMath.fraction(index: 0, count: 1) == 0)

        let width: CGFloat = 318
        let thumb: CGFloat = 18
        let start = ReasoningDetentMath.stopX(index: 0, count: 5, width: width, thumbDiameter: thumb)
        let mid = ReasoningDetentMath.stopX(index: 2, count: 5, width: width, thumbDiameter: thumb)
        let end = ReasoningDetentMath.stopX(index: 4, count: 5, width: width, thumbDiameter: thumb)
        #expect(start == thumb / 2)
        #expect(mid == width / 2)
        #expect(end == width - thumb / 2)

        for i in 0..<8 {
            let x = ReasoningDetentMath.stopX(index: i, count: 8, width: width, thumbDiameter: thumb)
            #expect(ReasoningDetentMath.nearestIndex(x: x, count: 8, width: width, thumbDiameter: thumb) == i)
        }
        #expect(ReasoningDetentMath.nearestIndex(x: -50, count: 5, width: width, thumbDiameter: thumb) == 0)
        #expect(ReasoningDetentMath.nearestIndex(x: 999, count: 5, width: width, thumbDiameter: thumb) == 4)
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

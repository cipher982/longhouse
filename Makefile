# Longhouse

# This checkout, wherever make runs from (`make -f <checkout>/Makefile` from another directory).
REPO_DIR := $(dir $(abspath $(firstword $(MAKEFILE_LIST))))

# Dispatch before reading dotenv: tests never inherit the operator's login.
# Only a live invocation-scoped child record can bypass host dispatch.
ISOLATED_GOALS := $(filter test test-% validate validate-% lint-% import-smoke simlab-run menubar-harness ios-ui-shot ios-previews benchmark-ios-transcript onboarding-funnel launch-gate-local hosted-shipper-mixed-bench render-canary cohort-journey qa-% provider-%,$(MAKECMDGOALS))
ifneq ($(shell python3 scripts/qa/test_boundary.py && printf isolated),isolated)
ifneq ($(strip $(ISOLATED_GOALS)),)
ifneq ($(words $(ISOLATED_GOALS)),$(words $(MAKECMDGOALS)))
$(error Run test/QA goals separately from host development or deployment goals)
endif
override LONGHOUSE_TEST_DISPATCH := 1
endif
endif

ifeq ($(LONGHOUSE_TEST_DISPATCH),1)
export ARGS TEST MODE FILES SCENARIOS CARGO_PROFILE LIFECYCLE VERBOSE PYTEST_XDIST_WORKERS PLAYWRIGHT_WORKERS IOS_TEST_SCHEMES IOS_TEST_FILTER PROJECT UNIVERSAL_PROVIDER PROVIDER PRODUCER_CLASS INVOCATION_ID RUN_REFERENCE LONGHOUSE_GIT_SHA PROVIDER_VERSION PROVIDER_EXECUTABLE_IDENTITY STORE_ROOT BUNDLE_OUTPUT ARTIFACT EVIDENCE_ROOT LONGHOUSE_NATIVE_SMOKE_REMOTE LONGHOUSE_NATIVE_SMOKE_EXPECTED_VERSION LONGHOUSE_NATIVE_SMOKE_EXPECTED_COMMIT LONGHOUSE_NATIVE_SMOKE_PREVIOUS_TAG
.PHONY: $(ISOLATED_GOALS)
$(ISOLATED_GOALS):
	@python3 scripts/qa/test-isolation.py --target "$@"
else

# Local convenience only; a runner checkout must not replace CI authority.
ifeq ($(CI),)
-include .env
export $(shell sed 's/=.*//' .env 2>/dev/null || true)
endif

# Every file that defines documented targets (help and validate-makefile read them).
TARGET_FILES := Makefile ios/ios.mk
CARGO_ENGINE := python3 scripts/build/cargo.py exec --
CARGO_ARTIFACT := python3 scripts/build/cargo.py artifact
# Engine test lanes build with `ci-test` (engine/Cargo.toml): an unoptimized
# engine crate over opt-3 dependencies, which is what CI has always run. A
# release-profile test build (fat LTO, one codegen unit) took 7m20s of the
# ~14 min `make test-ci` and needed more than the local guest's 4 GiB: rustc was
# OOM-killed during `make release` v0.1.58 (2026-09-29). Benchmarks and perf
# targets keep `release`; CARGO_PROFILE=<profile> still overrides.
ENGINE_TEST_PROFILE := $(or $(CARGO_PROFILE),ci-test)
# Test-profile engines carry the negative-control seams (engine/src/qa_fault.rs,
# the process-inventory fault in process_identity.rs); each fires only under its
# QA environment variable. One feature set for every ci-test build, so the
# builds below share one artifact instead of overwriting each other's.
ENGINE_TEST_FEATURES := --features qa-fault-injection
# The synthetic shipper benches build CARGO_PROFILE (release when unset). When
# that is the engine test profile they take its features too, so in
# test-shipper-premerge they run the engine test-shipper-e2e just built instead
# of compiling the crate again without the feature (38 s of the CI Engine tests
# job). The QA seams fire only under their QA variables, which a bench never sets.
BENCH_PROFILE := $(or $(CARGO_PROFILE),release)
BENCH_FEATURES := $(if $(filter $(ENGINE_TEST_PROFILE),$(BENCH_PROFILE)),$(ENGINE_TEST_FEATURES),)

E2E_BACKEND_PORT ?=
E2E_FRONTEND_PORT ?=
SOURCE_REVIEW_STATUS ?= not_run
SOURCE_REVIEW_NOTE ?= Provider release proof invoked from Makefile.
BASELINE_ROOT ?= .provider-release-proofs
PERF_PROOF_OUTPUT ?= artifacts/perf-proof/perf-proof.json

.PHONY: ios-transcript-stability help check-push-readiness install-precommit-autofix dev dev-demo stop test test-backend-single test-session-state test-session-propagation-sla test-ios test-ios-perf test-ios-session-open profile-ios-live-cold benchmark-ios-transcript ios-marketing test-mobile-chat test-mobile-chat-stress test-mobile-chat-replay test-ios-helper test-frontend test-engine test-codex-console-warm-canary test-claude-console-live-canary test-cursor-console-live-canary test-omp-console-live-canary test-opencode-console-live-canary test-opencode-console-product-e2e test-console-served-state-e2e test-cursor-helm-gate0 test-cursor-helm-product-e2e test-e2e test-e2e-core qa-landing-live public-site hero-frames test-e2e-a11y test-e2e-single test-ci test-full install-engine validate validate-web-api-routes validate-web-layout validate-web-polls validate-dockerignore-copies validate-codemap validate-ios-transcript generate-ios-transcript validate-ws validate-sdk validate-ios-api validate-provider-brands validate-tool-tiers validate-makefile validate-build-identity validate-build-scripts validate-public-surface validate-managed-codex-contract validate-managed-session-contract validate-session-state-contract validate-phase-contract generate-phase-contract generate-managed-identity validate-managed-identity validate-qa-scripts validate-ops-scripts validate-managed-provider-contracts validate-coordination-contract validate-provider-capabilities generate-provider-capabilities validate-provider-census validate-transcript-shape-vectors provider-parity validate-session-state-fault-matrix validate-session-state-deep-health validate-no-python-device-path validate-provider-cli-canaries validate-ship-monitor validate-ship-register prepush-gate provider-release-proof provider-release-proof-accept provider-release-proof-diff provider-release-proof-old-new provider-release-proof-staged-old-new provider-release-proof-universal-smoke provider-release-proof-status provider-release-proof-status-all regen-ws generate-sdk generate-ios-api generate-provider-brands generate-provider-census qa-live hosted-shipper-mixed-bench render-shadow-proof qa-unmanaged render-canary cold-open-probe session-propagation-sla transcript-latency managed-claude-truth-probe managed-claude-poc reprovision deploy-status launch-readiness funnel recall-eval ship-watch ship ci-sha prove release release-watch ui-capture ui-gallery ui-sweep test-ui-sweep test-transcript-stability test-ios-transcript-stability test-web-transcript-stability web-send-handoff test-web-send-handoff web-history-scroll test-web-history-scroll session-replay test-session-replay import-bench landing-screenshots demo-render qa-remote-scene qa-ui-workbench qa-ui-baseline qa-ui-baseline-update qa-ui-baseline-mobile qa-visual-compare test-shipper-e2e engine-compat test-engine-compat test-shipper-synthetic-bench test-shipper-premerge test-managed-launch-lifecycle test-install test-hosted-instance test-runtime-packaging-macos test-e2e-onboarding test-readmes test-codex-bridge-e2e test-hooks onboarding-funnel launch-gate-local lint-test-patterns import-smoke ensure-js-deps ensure-playwright-browser demo-db menubar-harness qa-oss vibetest dogfood dogfood-refresh dogfood-check dogfood-autorefresh observability-up observability-down send-timeline
.PHONY: lint-frontend lint-engine validate-web-dead-code build-runtime-host ensure-runtime-host-test-bins runtime-host-test
.PHONY: terminal-truth terminal-truth-selfcheck terminal-truth-mutations terminal-truth-all terminal-truth-engine web-paint
.PHONY: test-opencode-console-steer-live-canary
.PHONY: test-antigravity-conversation-reset test-claude-conversation-reset test-codex-conversation-reset test-cursor-conversation-reset test-opencode-conversation-reset
.PHONY: provider-fidelity-coverage test-provider-fidelity-coverage fidelity-coverage-gate fidelity-matrix
.PHONY: validate-dogfood-runtime validate-actions-storage validate-workflow-fork-guard validate-release-signing-key validate-terminal-truth-ci test-storage-v2-b2 test-shipper-synthetic-live-bench
.PHONY: phone-shot phone-deploy phone-logs sim-deploy sim-shot sim-logs simlab-run ios-ui-shot ios-previews
.PHONY: validate-playwright-install validate-public-docs-cli validate-release-install-contract
.PHONY: validate-deploy-window-probe
.PHONY: test-engine-single test-engine-omp-helm build-health build-clean
.PHONY: test-engine-projection-failure test-engine-focused
.PHONY: provider-interaction-probe
.PHONY: test-cursor-console-product-e2e
.PHONY: ios-project ios-project-check ios-package-update ios-unit ios-release-check testflight testflight-status

.PHONY: profile-ios-live-console
.PHONY: validate-native-device-entrypoints
.PHONY: validate-host-link-contract
.PHONY: perf-proof validate-perf-proof cohort-journey validate-cohort-journey
.PHONY: validate-format validate-python-types validate-legacy-nouns validate-engine-format validate-session-mode-definitions
.PHONY: validate-dogfood-sensitive-paths validate-precommit-autofix
.PHONY: validate-verifier-boundary
.PHONY: validate-backend-boundaries
.PHONY: provider-release-proof-universal-live-smoke provider-capability-coordination-proof
.PHONY: test-isolation
.PHONY: affected-check
.PHONY: validate-affected-check

# ---------------------------------------------------------------------------
# Help
# ---------------------------------------------------------------------------
help: ## Show this help message
	@echo "\nLonghouse"
	@echo "========="
	@echo ""
	@cat $(TARGET_FILES) | grep -E '^[a-zA-Z0-9_-]+:.*## ' | grep -v '## @internal' | sed 's/:.*## /: /' | column -t -s ':' | awk '{printf "  %-28s %s\n", $$1":", substr($$0, index($$0,$$2))}' | sort
	@echo ""

# ---------------------------------------------------------------------------
# Development
# ---------------------------------------------------------------------------
dev: ## Start local UI against this machine's linked Runtime Host
	@env -u DATABASE_URL -u VITE_PROXY_TARGET ./scripts/dev/dev.sh

dev-demo: ## Start demo environment (seeded SQLite DB)
	@env -u DATABASE_URL ./scripts/dev/dev-demo.sh

# Isolated, local-file-only design surface; never sends to provider sessions.
LAB_PORT ?= 47213
LAB_OUTPUT ?= artifacts/live-status-lab/session.json
LAB_SECONDS ?= 20
.PHONY: live-status-lab capture-live-status capture-live-status-frames
live-status-lab: ## Open the local real-data replay studio (LAB_PORT=47213)
	@echo "Design lab: http://127.0.0.1:$(LAB_PORT)/live-status-lab.html"
	@echo "Load a private capture from: make capture-live-status SESSION=<id>"
	@cd web && bun run dev --host 127.0.0.1 --port "$(LAB_PORT)" --strictPort

capture-live-status: ## Record a read-only session snapshot + SSE (SESSION=<id>)
	@test -n "$(SESSION)" || (echo "SESSION is required" >&2; exit 2)
	@bun scripts/qa/capture-live-status.ts "$(SESSION)" --output "$(LAB_OUTPUT)" --seconds "$(LAB_SECONDS)"

capture-live-status-frames: ## Capture replay states and motion (CAPTURE=<private.json>; optional SURFACE)
	@test -n "$(CAPTURE)" || (echo "CAPTURE is required" >&2; exit 2)
	@bun scripts/qa/capture-live-status-frames.ts --capture "$(CAPTURE)" --url "http://127.0.0.1:$(LAB_PORT)/live-status-lab.html" $(if $(OUTPUT),--output "$(OUTPUT)",) $(if $(SURFACE),--surface "$(SURFACE)",)

.PHONY: capture-ledger-journeys
capture-ledger-journeys: ## Exercise production Ledger with isolated HTTP/SSE facts and private frames
	@bun scripts/qa/capture-ledger-journeys.ts --url "http://127.0.0.1:$(LAB_PORT)" $(if $(CAPTURE),--capture "$(CAPTURE)",) $(if $(OUTPUT),--output "$(OUTPUT)",) $(if $(INSPECT),--inspect,)

demo-db: ## Build demo SQLite database
	@echo "Use longhouse-server serve --demo-fresh to initialize a fresh demo database."

stop: ## Stop dev services
	@pkill -f "longhouse-server serve" 2>/dev/null || true
	@pkill -f "vite" 2>/dev/null || true
	@echo "Stopped"

observability-up: ## Start Prometheus+Grafana god-view stack (needs LONGHOUSE_METRICS_TOKEN)
	@docker compose -f docker/observability/docker-compose.observability.yml up -d
	@echo "Grafana: http://localhost:$${GRAFANA_PORT:-3001}  (admin / $${GRAFANA_ADMIN_PASSWORD:-admin})"

observability-down: ## Stop the god-view observability stack
	@docker compose -f docker/observability/docker-compose.observability.yml down

# ---------------------------------------------------------------------------
# Testing — run the tier that matches your change
#
#  make test              backend (server/)          7,000+ tests: 14 min in the default 2-CPU guest on a loaded cube-ws (2026-12-03), less with LONGHOUSE_TEST_CPUS=8 (memory follows, 2 GiB per CPU; ARGS=--shuffle=7 for a seeded order)
#                         CI runs it on every push to main; before pushing, run the files you touched: make test-backend-single TEST=tests_lite/<file>.py
#  make test-ios          iOS (ios/)                 ~1m
#  make test-ios-session-open iOS tap-to-paint benchmark
#  make test-mobile-chat  mobile chat focused path
#  make test-ios-helper   iOS helper scripts         ~1s
#  make test-frontend     frontend (web/)            ~2min
#  make test-engine       engine (engine/)           ~20s
#  make test-e2e          browser E2E                ~2min
#  make test-ci           broad cutover, not default pre-push ~20min
#  make test-full         everything                 >10min
# Resolve committed BASE..HEAD plus staged, unstaged, and nonignored untracked files.
# Set JSON=1 for machine-readable output; RUN=1 executes supported local make targets.
affected-check: ## Committed diff vs origin/main: affected paths, CI lanes, pre-push gate plan (BASE=... HEAD=... JSON=1 RUN=1 DIRTY=1 GATE=1)
	@uv run --no-project --with pyyaml python3 scripts/ci/affected.py $(if $(BASE),--base "$(BASE)",) $(if $(HEAD),--head "$(HEAD)",) $(if $(filter 1 true yes,$(JSON)),--json,) $(if $(filter 1 true yes,$(RUN)),--run,) $(if $(filter 1 true yes,$(DIRTY)),--include-dirty,) $(if $(filter 1 true yes,$(GATE)),--gate,)

test: ## Backend unit tests (tests_lite/, xdist; TEST=tests_lite/test_file.py selects one)
	@cd server && $(if $(TEST),LONGHOUSE_TEST_TARGET="$(TEST)",) ./run_backend_tests_lite.sh $(ARGS)

test-backend-single: ## @internal Focused backend test file/node (TEST=tests_lite/test_file.py)
	@test -n "$(TEST)" || (echo "TEST is required" >&2; exit 2)
	@cd server && LONGHOUSE_TEST_TARGET="$(TEST)" ./run_backend_tests_lite.sh $(ARGS)

test-isolation: ## Exercise the real credential/filesystem/network isolation boundary
	@python3 scripts/qa/test-isolation-smoke.py


# Each matrix cell starts its own catalogd and spends 2-4 s waiting on it: one worker per guest CPU
# (--dist=load spreads the cells of this one file) instead of 40 cells in series.
test-storage-v2-b2: ## Disposable real-B2 Phase 3 object/restore proof (requires scoped env)
	@cd server && LONGHOUSE_B2_REAL_PROOF=1 uv run --extra dev pytest -q tests_lite/test_storage_v2_object_store.py tests_lite/test_catalogd_backup_restore.py

test-session-state: ## @internal Focused canonical session-state and Phase 7 fault proofs
	@NODEIDS="$$(uv run --no-project --with pyyaml python scripts/qa/session-state-fault-matrix.py --nodeids --server-relative)"; \
		cd server && uv run --extra dev pytest -q $$NODEIDS
	@python3 scripts/tests/session-state-deep-health.test.py

include $(REPO_DIR)ios/ios.mk

IOS_PERF_TEST_SCHEMES ?= LonghouseChatStress

ios-ui-shot: ## Run one iOS UI test and export its screenshots (TEST=SessionChatUITests/testName)
	@test -n "$(TEST)" || (echo "TEST is required, e.g. TEST=SessionChatUITests/testTurnFooterRendersUnderTheProviderReply" >&2; exit 2)
	@$(MAKE) ios-project
	@scripts/ci/ios_ui_shot.sh "$(TEST)"

ios-previews: ## Render every SwiftUI #Preview to PNG under artifacts/ios-previews/<timestamp>/
	@out="$(CURDIR)/artifacts/ios-previews/$$(date -u +%Y%m%dT%H%M%SZ)"; mkdir -p "$$out"; ios/scripts/render-previews.sh "$$out"

test-ios-perf: ## @internal iOS wall-clock benchmarks (simulator) — never gates a merge
	@$(MAKE) ios-project
	@DESTINATION="$$(python3 scripts/ci/select_ios_simulator.py ios/XcodeHarness/LonghouseIOS.xcodeproj Longhouse)"; \
	IOS_TEST_SCHEMES="$(IOS_PERF_TEST_SCHEMES)" IOS_TEST_FILTER="" ./scripts/ci/run_ios_tests.sh "$$DESTINATION"

test-ios-session-open: ## @internal iOS simulator timeline tap-to-transcript benchmark
	@$(MAKE) ios-project
	@DESTINATION="$$(python3 scripts/ci/select_ios_simulator.py ios/XcodeHarness/LonghouseIOS.xcodeproj LonghouseChatStress)"; \
	DERIVED_DATA_PATH="$${IOS_DERIVED_DATA_PATH:-$$HOME/Library/Developer/Xcode/DerivedData/LonghouseIOS-SessionOpen}"; \
	mkdir -p "$$DERIVED_DATA_PATH"; \
	LONGHOUSE_UI_TEST_MOBILE_TAIL_DELAY_MS="$${IOS_SESSION_OPEN_DELAY_MS:-0}" \
	xcodebuild \
		-project ios/XcodeHarness/LonghouseIOS.xcodeproj \
		-scheme LonghouseChatStress \
		-destination "$$DESTINATION" \
		-derivedDataPath "$$DERIVED_DATA_PATH" \
		-only-testing:LonghouseChatStressUITests/SessionOpenPerformanceUITests/testTimelineTapToTranscriptPaintPerformance \
		-only-testing:LonghouseChatStressUITests/SessionOpenPerformanceUITests/testTimelinePushKeepsLoadingChromeBounded \
		-only-testing:LonghouseChatStressUITests/SessionOpenPerformanceUITests/testComposerFocusRemainsResponsiveDuringStreaming \
		-only-testing:LonghouseChatStressUITests/SessionOpenPerformanceUITests/testWorkspacePickerSelectionRespondsImmediately \
		-only-testing:LonghouseChatStressUITests/SessionOpenPerformanceUITests/testCachedTimelineScrollRespondsImmediately \
		test

profile-ios-live-cold: ## @internal Side-effect-free cold-launch/scroll profile on a physical iPhone (IOS_DEVICE_ID required)
	@test -n "$(IOS_DEVICE_ID)" || (echo "Set IOS_DEVICE_ID to the physical iPhone UDID" >&2; exit 2)
	@$(MAKE) ios-project
	@STAMP="$$(date -u +%Y%m%dT%H%M%SZ)"; \
	RESULT="artifacts/ios-live-profile/$$STAMP-cold-launch.xcresult"; \
	mkdir -p artifacts/ios-live-profile; \
	rm -rf "$$RESULT"; \
	xcodebuild \
		-project ios/XcodeHarness/LonghouseIOS.xcodeproj \
		-scheme LonghouseChatStress \
		-destination "platform=iOS,id=$(IOS_DEVICE_ID)" \
		-derivedDataPath "$${IOS_DERIVED_DATA_PATH:-$$HOME/Library/Developer/Xcode/DerivedData/LonghouseIOS-LiveProfile}" \
		-resultBundlePath "$$RESULT" \
		-only-testing:LonghouseChatStressUITests/SessionOpenPerformanceUITests/testLiveDogfoodColdLaunchScrollProfile \
		LONGHOUSE_RUN_LIVE_COLD_LAUNCH_PROFILE=1 \
		test; STATUS=$$?; \
	echo "Live profile artifact: $$RESULT"; \
	exit $$STATUS

profile-ios-live-console: ## @internal Physical launch/workspace/Console/composer profile (creates one session)
	@test -n "$(IOS_DEVICE_ID)" || (echo "Set IOS_DEVICE_ID to the physical iPhone UDID" >&2; exit 2)
	@test -n "$(IOS_WORKSPACE_PATH)" || (echo "Set IOS_WORKSPACE_PATH to an absolute workspace path" >&2; exit 2)
	@$(MAKE) ios-project
	@STAMP="$$(date -u +%Y%m%dT%H%M%SZ)"; \
	RESULT="artifacts/ios-live-profile/$$STAMP-console-focus.xcresult"; \
	mkdir -p artifacts/ios-live-profile; \
	rm -rf "$$RESULT"; \
	xcodebuild \
		-project ios/XcodeHarness/LonghouseIOS.xcodeproj \
		-scheme LonghouseChatStress \
		-destination "platform=iOS,id=$(IOS_DEVICE_ID)" \
		-derivedDataPath "$${IOS_DERIVED_DATA_PATH:-$$HOME/Library/Developer/Xcode/DerivedData/LonghouseIOS-LiveProfile}" \
		-resultBundlePath "$$RESULT" \
		-only-testing:LonghouseChatStressUITests/SessionOpenPerformanceUITests/testLiveDogfoodLaunchScrollAndConsoleFocusProfile \
		LONGHOUSE_RUN_LIVE_DOGFOOD_PROFILE=1 \
		LONGHOUSE_LIVE_PROFILE_WORKSPACE_PATH="$(IOS_WORKSPACE_PATH)" \
		test; STATUS=$$?; \
	echo "Live profile artifact: $$RESULT"; \
	exit $$STATUS

benchmark-ios-transcript: ## @internal Deterministic iOS streaming transcript renderer benchmark
	@$(MAKE) ios-project
	@ios/scripts/run-transcript-renderer-benchmark.sh

ios-marketing: ## @internal Capture iOS marketing screenshots to /tmp/lh-shots/ (session-light.png, session-dark.png)
	@$(MAKE) ios-project
	@DESTINATION="$$(python3 scripts/ci/select_ios_simulator.py ios/XcodeHarness/LonghouseIOS.xcodeproj LonghouseMarketingCaptures)"; \
	rm -rf /tmp/lh-shots; \
	UDID="$$(printf '%s' "$$DESTINATION" | sed -n 's/.*id=\([0-9A-Fa-f-]*\).*/\1/p')"; \
	if [ -n "$$UDID" ]; then \
		xcrun simctl boot "$$UDID" 2>/dev/null || true; \
		xcrun simctl bootstatus "$$UDID" -b 2>/dev/null || true; \
		xcrun simctl status_bar "$$UDID" override --time "9:41" --batteryState charged --batteryLevel 100 --wifiBars 3 --cellularBars 4 2>/dev/null || true; \
	fi; \
	xcodebuild \
		-project ios/XcodeHarness/LonghouseIOS.xcodeproj \
		-scheme LonghouseMarketingCaptures \
		-destination "$$DESTINATION" \
		-derivedDataPath "$$(mktemp -d)" \
		-testPlan MarketingCaptures \
		test; \
	[ -n "$$UDID" ] && xcrun simctl status_bar "$$UDID" clear 2>/dev/null || true; \
	echo "Captures written to /tmp/lh-shots/"; \
	ls -lh /tmp/lh-shots/

phone-shot: ## Screenshot the paired iPhone into artifacts/phone/ (LABEL=name)
	@scripts/ops/phone.sh shot $(or $(LABEL),screen)

phone-deploy: ## Build the iOS app and install it on David's iPhone (off a Mac: via cinder, SHA=<rev> default origin/main)
	@PHONE_SHA=$(SHA) scripts/ops/phone.sh deploy

phone-logs: ## The phone's own diagnostics from the hosted tenant log (SINCE=30m SESSION=<id>)
	@scripts/ops/phone.sh logs --since $(or $(SINCE),30m) $(if $(SESSION),--session $(SESSION),)

sim-deploy: ## Boot the simulator, Debug-build, install, and launch signed in (SESSION=<id> opens it)
	@scripts/ops/sim.sh deploy $(SESSION)

sim-shot: ## Screenshot the simulator into artifacts/sim/ (LABEL=name)
	@scripts/ops/sim.sh shot $(or $(LABEL),screen)

sim-logs: ## The app's OSLog from the simulator (SINCE=5m, FOLLOW=1 to stream)
	@scripts/ops/sim.sh logs --since $(or $(SINCE),5m) $(if $(FOLLOW),--follow,)

simlab-run: ## Golden paths through a scratch runtime, engine, and the simulator app (SCENARIOS="a b")
	@python3 scripts/qa/simlab.py down >/dev/null 2>&1 || true
	@python3 scripts/qa/simlab.py up --build >/dev/null
	@python3 scripts/qa/simlab.py run --deploy $(SCENARIOS); STATUS=$$?; python3 scripts/qa/simlab.py down >/dev/null 2>&1; exit $$STATUS

send-timeline: ## Step-by-step web send timeline against a disposable local host + Codex Console (SCENARIO=single|midtool|midturn|restart|steer|stop)
	@python3 scripts/qa/send_timeline.py run $(or $(SCENARIO),single)

.PHONY: test-terminal-fidelity-web test-terminal-fidelity-ios test-terminal-fidelity-gate test-terminal-fidelity-gate-helper historical-convergence-check
test-terminal-fidelity-web: ## @internal Real hidden-session browser fidelity (FIDELITY_CASES, PLAYWRIGHT_BASE_URL required)
	@test -n "$(FIDELITY_CASES)" || (echo "Set FIDELITY_CASES to the campaign JSON manifest" >&2; exit 2)
	@test -n "$(PLAYWRIGHT_BASE_URL)" || (echo "Set PLAYWRIGHT_BASE_URL to the explicit Runtime Host or linked dev frontend" >&2; exit 2)
	@cd e2e && LONGHOUSE_FIDELITY_CASES_PATH="$(abspath $(FIDELITY_CASES))" bunx playwright test --config playwright.prod.config.js tests/live/terminal-fidelity.spec.ts --output "$(abspath $(or $(FIDELITY_OUTPUT),artifacts/terminal-fidelity/web))"

test-terminal-fidelity-ios: ## @internal Real-session iOS pixels and source immutability (FIDELITY_CASES, IOS_DESTINATION required)
	@test -n "$(FIDELITY_CASES)" || (echo "Set FIDELITY_CASES to the campaign JSON manifest" >&2; exit 2)
	@python3 scripts/qa/terminal-fidelity-ios.py --cases "$(abspath $(FIDELITY_CASES))" $(if $(FIDELITY_OUTPUT),--output "$(abspath $(FIDELITY_OUTPUT))",)

test-terminal-fidelity-gate: ## @internal Compose real Console, web, iOS and recovery proofs (ARGS=explicit targets)
	@uv run --project server python scripts/qa/terminal-fidelity-gate.py $(ARGS)

test-terminal-fidelity-gate-helper: ## @internal Focused fidelity composition and failure-retention boundaries
	@uv run --project server python scripts/tests/terminal-fidelity-gate.test.py

provider-fidelity-coverage: ## Provider→served content coverage (ARGS="--all-live" sweeps every managed session, or --provider/--session/--transcript for one)
	@python3 scripts/ops/managed_profiler/transcript_coverage.py $(ARGS)

test-provider-fidelity-coverage: ## @internal Focused provider-fidelity coverage boundaries
	@python3 scripts/tests/transcript-coverage.test.py

fidelity-coverage-gate: ## Gate Pi/OMP transcript fidelity (ARGS="--all-live", --coverage-floor, --stall-age-ms)
	@python3 scripts/ops/managed_profiler/transcript_coverage.py $(or $(ARGS),--all-live)
	@echo "fidelity coverage gate passed"

fidelity-matrix: ## Replay provider fidelity witnesses through real longhouse-engine + LiveCatalog + 6-bug mutation proofs
	@python3 scripts/build/generate_build_identity.py
	@$(CARGO_ENGINE) build --manifest-path engine/Cargo.toml --profile $(ENGINE_TEST_PROFILE) $(ENGINE_TEST_FEATURES) --bin longhouse-engine
	@engine_rel="$$( $(CARGO_ARTIFACT) --profile $(ENGINE_TEST_PROFILE) --bin longhouse-engine )"; \
	engine_bin="$$( python3 -c 'import os, sys; print(os.path.abspath(sys.argv[1]))' "$$engine_rel" )"; \
	cd server && LONGHOUSE_ENGINE_BIN="$$engine_bin" LONGHOUSE_REQUIRE_ENGINE=1 uv run --extra dev pytest tests_lite/test_fidelity_witness.py tests_lite/test_agents_ingest_health.py tests_lite/test_delegation_reconciliation.py -v

historical-convergence-check: ## Read-only historical publication diagnosis or bounded --wait qualification
	@cd server && uv run python -m zerg.cli.historical_convergence $(ARGS)

test-mobile-chat: ## @internal Focused mobile chat validation (web telemetry + iOS unit tests)
	@cd web && bun run test -- --run src/features/session/__tests__/RenderTelemetryPanel.test.tsx src/features/session/__tests__/SessionDetailPage.test.tsx
	@$(MAKE) ios-project
	@DESTINATION="$$(python3 scripts/ci/select_ios_simulator.py ios/XcodeHarness/LonghouseIOS.xcodeproj Longhouse)"; \
	DERIVED_DATA_PATH="$${IOS_DERIVED_DATA_PATH:-$$HOME/Library/Developer/Xcode/DerivedData/LonghouseIOS-MobileChat}"; \
	mkdir -p "$$DERIVED_DATA_PATH"; \
	xcodebuild \
		-project ios/XcodeHarness/LonghouseIOS.xcodeproj \
		-scheme Longhouse \
		-destination "$$DESTINATION" \
		-derivedDataPath "$$DERIVED_DATA_PATH" \
		test

test-mobile-chat-stress: ## @internal Holistic iOS mobile chat fixture stress test
	@$(MAKE) ios-project
	@rm -f /tmp/longhouse-chat-replay.json
	@DESTINATION="$$(python3 scripts/ci/select_ios_simulator.py ios/XcodeHarness/LonghouseIOS.xcodeproj LonghouseChatStress)"; \
	IOS_TEST_SCHEMES="LonghouseChatStress" IOS_TEST_FILTER="" ./scripts/ci/run_ios_tests.sh "$$DESTINATION"

test-mobile-chat-replay: ## @internal Replay a local SQLite transcript through the iOS mobile chat stress test
	@$(MAKE) ios-project
	@REPLAY_PATH="/tmp/longhouse-chat-replay.json"; \
	trap 'rm -f "$$REPLAY_PATH"' EXIT; \
	SESSION_ARGS=""; \
	if [ -n "$${MOBILE_CHAT_REPLAY_SESSION:-}" ]; then SESSION_ARGS="--session-id $$MOBILE_CHAT_REPLAY_SESSION"; fi; \
	python3 scripts/qa/export-ios-chat-replay.py \
		--db "$${MOBILE_CHAT_REPLAY_DB:-$$HOME/.longhouse/longhouse.db}" \
		$$SESSION_ARGS \
		--limit "$${MOBILE_CHAT_REPLAY_LIMIT:-800}" \
		--output "$$REPLAY_PATH"; \
	DESTINATION="$$(python3 scripts/ci/select_ios_simulator.py ios/XcodeHarness/LonghouseIOS.xcodeproj LonghouseChatStress)"; \
	LONGHOUSE_UI_TEST_CHAT_REPLAY_PATH="$$REPLAY_PATH" \
	IOS_TEST_SCHEMES="LonghouseChatStress" IOS_TEST_FILTER="" ./scripts/ci/run_ios_tests.sh "$$DESTINATION"

test-ios-helper: ## @internal iOS simulator and native-dispatch helper script tests
	@bash scripts/tests/select-ios-simulator.test.sh
	@python3 scripts/tests/simlab.test.py
	@python3 scripts/tests/simlab-proxy.test.py
	@python3 scripts/tests/native-test-isolation.test.py
	@python3 scripts/tests/ios-test-lanes.test.py

testflight: ## Ship a main revision to TestFlight via CI on wisp (SHA=<sha>, default HEAD; WHATS_NEW="tester note"; INTERNAL_ONLY=1; DRY_RUN=1 archives and exports only)
	@scripts/ops/testflight-ship.sh $(SHA)

testflight-status: ## TestFlight builds, review state and public link (needs ASC_API_* in the environment)
	@scripts/ops/testflight.py status

ios-release-check: ## @internal Unsigned Release archive + App Store upload preconditions (privacy manifest, export compliance)
	@ios/scripts/release-check.sh

ios-unit: ## Hermetic iOS unit tests on this machine (TEST=LonghouseIOSTests/Suite[/test] selects a case)
	@# Host development goal on purpose, like sim-deploy and phone-deploy: the
	@# `test-` prefix is reserved for goals that run inside the disposable
	@# boundary or dispatch to a hosted VM (Makefile:ISOLATED_GOALS), and this
	@# one drives Xcode on this machine. The dispatched lane (`test-ios`) owns
	@# the merge -- smoke scheme plus fixtures in a disposable VM -- so this is
	@# an iteration loop, one documented command instead of an xcodebuild
	@# invocation each agent re-derives with its own destination and scheme.
	@$(MAKE) ios-project
	@DESTINATION="$${IOS_DESTINATION:-$$(python3 scripts/ci/select_ios_simulator.py ios/XcodeHarness/LonghouseIOS.xcodeproj Longhouse)}"; \
	DERIVED_DATA_PATH="$${IOS_DERIVED_DATA_PATH:-$$HOME/Library/Developer/Xcode/DerivedData/LonghouseIOS-UnitLocal}"; \
	mkdir -p "$$DERIVED_DATA_PATH"; \
	xcodebuild \
		-project ios/XcodeHarness/LonghouseIOS.xcodeproj \
		-scheme Longhouse \
		-configuration Debug \
		-destination "$$DESTINATION" \
		-derivedDataPath "$$DERIVED_DATA_PATH" \
		-only-testing:$(or $(TEST),LonghouseIOSTests) \
		test

lint-frontend: ## @internal Frontend ESLint (zero warnings)
	@cd web && bun run lint --max-warnings 0

lint-engine: ## Rust engine Clippy gate (strict -D warnings, prod unwrap_used denied)
	@python3 scripts/build/generate_build_identity.py
	@$(CARGO_ENGINE) clippy --manifest-path engine/Cargo.toml --profile $(ENGINE_TEST_PROFILE) -p longhouse-core --all-targets -- -D warnings
	@$(CARGO_ENGINE) clippy --manifest-path engine/Cargo.toml --profile $(ENGINE_TEST_PROFILE) $(ENGINE_TEST_FEATURES) -p longhouse-engine --all-targets -- -D warnings

test-frontend: ## Frontend unit tests + type-check + lint (ARGS="src/path.test.ts" selects a focused run)
	@# One vitest worker per CPU the guest actually has (Node's
	@# availableParallelism honours the container's cgroup quota). --runInBand
	@# pinned the suite to one worker: 44s against 15s on a 4-CPU guest.
	@# tsc and eslint each run on one thread beside vitest instead of before it,
	@# and their output is printed after the tests. Any failing fails the target.
	@cd web && types_log=$$(mktemp) && lint_log=$$(mktemp) && \
		{ bun run validate:types >"$$types_log" 2>&1 & types_pid=$$!; } && \
		{ bun run lint --max-warnings 0 >"$$lint_log" 2>&1 & lint_pid=$$!; } && \
		bun run test -- --run --maxWorkers=100% $(ARGS); tests_rc=$$?; \
		wait $$types_pid; types_rc=$$?; cat "$$types_log"; rm -f "$$types_log"; \
		wait $$lint_pid; lint_rc=$$?; cat "$$lint_log"; rm -f "$$lint_log"; \
		test $$types_rc -eq 0 || echo "type-check failed (exit $$types_rc)" >&2; \
		test $$lint_rc -eq 0 || echo "lint failed (exit $$lint_rc)" >&2; \
		test $$tests_rc -eq 0 && test $$types_rc -eq 0 && test $$lint_rc -eq 0

ifeq ($(strip $(TEST)),)
test-engine: test-engine-omp-helm ## Rust engine tests (~20s; TEST=filter runs one)
	@python3 scripts/build/generate_build_identity.py
	@# One cargo invocation compiles the engine binaries and every test harness:
	@# cargo runs those crates side by side, where a `cargo build` followed by a
	@# second invocation for the harnesses waited on the first (44 s, then 72 s,
	@# on a 4-CPU CI guest). The integration tests need the binaries, so this
	@# leaves longhouse-engine in place for the projection-failure proof below.
	$(CARGO_ENGINE) nextest run --manifest-path engine/Cargo.toml --cargo-profile $(ENGINE_TEST_PROFILE) -p longhouse-core --lib --tests --no-run
	$(CARGO_ENGINE) nextest run --manifest-path engine/Cargo.toml --cargo-profile $(ENGINE_TEST_PROFILE) $(ENGINE_TEST_FEATURES) -p longhouse-engine --bins --tests --no-run
	@# The hosted normalizer bin compiles no tests (its module list cannot hold them); this fails when a
	@# module the render path needs is missing from engine/src/normalizer.rs, before the image build does.
	python3 scripts/build/cargo.py exec -- check --manifest-path engine/Cargo.toml --profile $(ENGINE_TEST_PROFILE) --bin longhouse-normalizer
	@# --bins is load-bearing: engine/src/longhouse.rs is a second bin
	@# target holding launch_managed_claude/opencode/codex, and every cargo test
	@# in this repo passed only --bin longhouse-engine, so its tests -- including
	@# the only coordination-token scoping assertion -- had never run in CI. The
	@# identical iOS scheme drift is documented above; the Rust lane had the same
	@# hole.
	@# The main binary's tests mutate process-wide HOME/PATH/config variables in
	@# several modules, which is unsafe between threads of one harness.
	@# nextest runs every test in its own process, so those mutations cannot
	@# race and the suite runs in parallel instead of serially (--test-threads=1
	@# took ~9 min on CI; engine/.config/nextest.toml bounds a hung test). A
	@# harness that vanishes mid-run fails nextest outright, which the old
	@# completion-summary grep existed to catch.
	@# The projection-failure proof (test-engine-projection-failure) spends ~30s
	@# waiting on a real daemon, nearly idle, so it runs beside the suite; both
	@# report, and either failing fails the target. One physical line on purpose:
	@# a backslash-continued recipe hands sh a command with newlines in it, and
	@# process_identity's procfs-versus-ps test, running meanwhile, finds ps
	@# printing that shell's command differently from /proc.
	@uv run --no-project python scripts/tests/daemon-projection-failure.test.py --engine "$$( $(CARGO_ARTIFACT) --profile $(ENGINE_TEST_PROFILE) --bin longhouse-engine )" & proof=$$!; status=0; $(CARGO_ENGINE) nextest run --manifest-path engine/Cargo.toml --cargo-profile $(ENGINE_TEST_PROFILE) -p longhouse-core --lib --tests && $(CARGO_ENGINE) test --manifest-path engine/Cargo.toml --profile $(ENGINE_TEST_PROFILE) -p longhouse-core --doc && $(CARGO_ENGINE) nextest run --manifest-path engine/Cargo.toml --cargo-profile $(ENGINE_TEST_PROFILE) $(ENGINE_TEST_FEATURES) -p longhouse-engine --bins --tests || status=$$?; wait $$proof || { proof_status=$$?; echo "daemon projection-failure proof failed ($$proof_status)" >&2; status=$$proof_status; }; exit $$status
else
test-engine: test-engine-single ## Rust engine tests (~20s; TEST=filter runs one)
endif

test-engine-omp-helm: ## @internal OMP and Pi Helm extension and Claude mod contract tests
	@cd engine && bun test assets/longhouse-omp-helm.test.ts assets/longhouse-pi-helm.test.ts assets/claude-mod.test.ts assets/extension-imports.test.ts

test-engine-projection-failure: ## @internal Isolated real-daemon failed-observation recovery
	@python3 scripts/build/generate_build_identity.py
	$(CARGO_ENGINE) build --manifest-path engine/Cargo.toml --profile $(ENGINE_TEST_PROFILE) $(ENGINE_TEST_FEATURES) --bin longhouse-engine
	uv run --no-project python scripts/tests/daemon-projection-failure.test.py --engine "$$( $(CARGO_ARTIFACT) --profile $(ENGINE_TEST_PROFILE) --bin longhouse-engine )"

test-engine-single: ## @internal Filtered Rust engine unit tests (TEST="module::tests::name" or substring)
	@test -n "$(TEST)" || (echo "TEST is required" >&2; exit 2)
	@python3 scripts/build/generate_build_identity.py
	@out=$$(mktemp); trap 'rm -f "$$out"' EXIT; \
	status=0; \
	$(CARGO_ENGINE) test --manifest-path engine/Cargo.toml --profile $(ENGINE_TEST_PROFILE) -p longhouse-core --lib --tests -- $(strip $(TEST)) --nocapture --test-threads=1 >"$$out" || status=$$?; \
	if [ "$$status" -eq 0 ]; then $(CARGO_ENGINE) test --manifest-path engine/Cargo.toml --profile $(ENGINE_TEST_PROFILE) $(ENGINE_TEST_FEATURES) -p longhouse-engine --bin longhouse-engine --tests -- $(strip $(TEST)) --nocapture --test-threads=1 >>"$$out" || status=$$?; fi; \
	cat "$$out"; \
	if [ "$$status" -ne 0 ]; then exit "$$status"; fi; \
	if ! grep -Eq "running [1-9][0-9]* test" "$$out"; then echo "No engine test matched TEST=$(strip $(TEST))" >&2; exit 1; fi

test-engine-focused: test-engine-single test-engine-projection-failure ## @internal Focused native checks sharing one isolated build (TEST required)

build-runtime-host: ## Build Rust runtime-host binaries (longhouse-server, longhouse-catalogd, longhouse-searchd)
	cd runtime-host && cargo build --locked --bin longhouse-server --bin longhouse-catalogd --bin longhouse-searchd

ensure-runtime-host-test-bins: ## @internal Build Rust runtime-host binaries with ci-test profile if missing
	@if [ -d /work/.build/runtime-host-target ] && [ "$(CURDIR)" = "/work" ]; then \
		rh_target="/work/.build/runtime-host-target"; \
	else \
		rh_target="$(CURDIR)/runtime-host/target"; \
	fi; \
	if [ ! -x "$$rh_target/ci-test/longhouse-server" ] || [ ! -x "$$rh_target/ci-test/longhouse-catalogd" ] || [ ! -x "$$rh_target/ci-test/longhouse-searchd" ]; then \
		(cd runtime-host && CARGO_TARGET_DIR="$$rh_target" cargo build --locked --profile ci-test --bin longhouse-server --bin longhouse-catalogd --bin longhouse-searchd); \
	fi

runtime-host-test: build-runtime-host ## Run Rust runtime-host workspace tests and integration suite
	cd runtime-host && cargo test --workspace --locked
	cd server && TESTING=1 \
		LONGHOUSE_SERVER_BIN="$(CURDIR)/runtime-host/target/debug/longhouse-server" \
		LONGHOUSE_RUNTIME_BIN="$(CURDIR)/runtime-host/target/debug/longhouse-server" \
		LONGHOUSE_CATALOGD_BIN="$(CURDIR)/runtime-host/target/debug/longhouse-catalogd" \
		LONGHOUSE_SEARCHD_BIN="$(CURDIR)/runtime-host/target/debug/longhouse-searchd" \
		uv run --extra dev pytest tests_lite/test_rust_runtime_inprocess.py -q

test-codex-console-warm-canary: ## @internal Real stock-Codex Console warm-path canary
	@python3 scripts/build/generate_build_identity.py
	$(CARGO_ENGINE) test --manifest-path engine/Cargo.toml --profile $(or $(CARGO_PROFILE),release) --bin longhouse-engine codex_exec::tests::installed_codex_completes_through_production_console_adapter -- --ignored --exact --nocapture

test-codex-conversation-reset: ## @internal Real managed-Codex /clear characterization canary
	@cd server && uv run python -m zerg.qa.codex_conversation_reset $(ARGS)

test-claude-console-live-canary: ## @internal Real stock-Claude native Console create/resume canary
	@python3 scripts/build/generate_build_identity.py
	$(CARGO_ENGINE) test --manifest-path engine/Cargo.toml --profile $(or $(CARGO_PROFILE),release) --bin longhouse-engine claude_print::tests::installed_claude_completes_and_resumes_through_production_console_adapter -- --ignored --exact --nocapture

test-claude-conversation-reset: ## @internal Real managed-Claude /clear characterization canary
	@cd server && uv run python -m zerg.qa.claude_conversation_reset $(ARGS)

test-omp-console-live-canary: ## @internal Real stock-OMP native Console create/resume canary (run after `omp update`)
	@python3 scripts/build/generate_build_identity.py
	$(CARGO_ENGINE) test --manifest-path engine/Cargo.toml --profile $(or $(CARGO_PROFILE),release) --bin longhouse-engine omp_print::tests::installed_omp_completes_and_resumes_through_production_console_adapter -- --ignored --exact --nocapture

test-cursor-console-live-canary: ## @internal Real stock-Cursor native Console create/resume canary
	@python3 scripts/build/generate_build_identity.py
	$(CARGO_ENGINE) test --manifest-path engine/Cargo.toml --profile $(or $(CARGO_PROFILE),release) --bin longhouse-engine cursor_print::tests::installed_cursor_completes_and_resumes_through_production_console_adapter -- --ignored --exact --nocapture

test-cursor-conversation-reset: ## @internal Real Cursor /clear characterization canary
	@$(MAKE) test-cursor-helm-gate0 ARGS="--conversation-reset-only $(ARGS)"

test-opencode-console-live-canary: ## @internal Real stock-OpenCode native Console create/resume canary
	@python3 scripts/build/generate_build_identity.py
	$(CARGO_ENGINE) test --manifest-path engine/Cargo.toml --profile $(or $(CARGO_PROFILE),release) --bin longhouse-engine opencode_run::tests::installed_opencode_completes_and_resumes_through_production_console_adapter -- --ignored --exact --nocapture

test-opencode-console-steer-live-canary: ## @internal Real stock-OpenCode Console steer canary (run it on the bench under a scratch HOME/XDG, never on this Mac)
	@python3 scripts/build/generate_build_identity.py
	$(CARGO_ENGINE) test --manifest-path engine/Cargo.toml --profile $(or $(CARGO_PROFILE),release) --bin longhouse-engine opencode_run::tests::installed_opencode_steer_reports_what_happened -- --ignored --exact --nocapture

test-opencode-conversation-reset: ## @internal Real managed-OpenCode /new characterization canary
	@cd server && uv run python -m zerg.qa.opencode_conversation_reset $(ARGS)

test-antigravity-conversation-reset: ## @internal Isolated-worker Antigravity /clear characterization canary
	@cd server && uv run python -m zerg.qa.antigravity_conversation_reset $(ARGS)

test-opencode-console-product-e2e: ## @internal Hosted Runtime Host -> Machine Agent -> stock OpenCode Console proof
	@uv run --project server python scripts/qa/opencode-console-product-e2e.py $(ARGS)

test-cursor-console-product-e2e: ## @internal Hosted Runtime Host -> Machine Agent -> stock Cursor Console proof
	@uv run --project server python scripts/qa/opencode-console-product-e2e.py --provider cursor $(ARGS)

test-console-served-state-e2e: ## @internal Console turn proved on the BROWSER-served surface (live frames + settlement)
	@uv run --project server python scripts/qa/console-served-state-e2e.py $(ARGS)

terminal-truth-selfcheck: ## Terminal truth harness checks itself (fake TUI schedule, late-lane negative control); no provider
	@uv run --project server python -m zerg.qa.terminal_truth selfcheck $(ARGS)

terminal-truth: ## Gate: where live reply text stops, per Helm and Console cell, scratch host, scripted model; exits 1 on any non-pass (ARGS="run --provider codex --mode helm --engine <engine> --longhouse-cli <longhouse> --out-dir DIR")
	@uv run --project server python -m zerg.qa.terminal_truth $(or $(ARGS),run)

web-paint: ## Real browser watches live thinking, tool and subagent rows on a scratch Runtime Host (builds web/dist; real provider CLIs, scripted model; ARGS="--cell claude/helm --out-dir DIR")
	@cd web && bunx vite build >/dev/null
	@uv run --project server python scripts/qa/web-paint-e2e.py $(or $(ARGS),--out-dir /tmp/agents/web-paint/out)

terminal-truth-all: ## Every terminal-truth check in one run, side by side: all cells of all five scenarios, then the mutation tests (ARGS="--engine <engine> --longhouse-cli <longhouse> --out-dir DIR [--jobs N] [--no-mutations]")
	@uv run --project server python -m zerg.qa.terminal_truth_parallel $(ARGS)

terminal-truth-engine: ## The engine and CLI a terminal-truth run measures, built with the ci profile or copied from a cache of that exact build (ARGS="--out DIR [--cache DIR] [--no-fault-engine]"; no QA engine when TT_MUTATIONS=0)
	@uv run --project server python -m zerg.qa.terminal_truth_engine $(ARGS)

terminal-truth-mutations: ## Reintroduce each 2026-11-11 live-text defect and require the gate to fail it (rebuilds the engine in a scratch worktree; ARGS="--engine <engine> --longhouse-cli <longhouse> [--only NAME] [--skip-engine]")
	@uv run --project server python -m zerg.qa.terminal_truth_mutations $(ARGS)

test-cursor-helm-gate0: ## @internal Real stock-Cursor Helm identity/hook proof (release-gated)
	@uv run --project server python scripts/qa/cursor-helm-gate0.py $(ARGS)

test-cursor-helm-product-e2e: ## @internal Real Longhouse↔Cursor launch/control/archive canary (release-gated)
	@uv run --project server python scripts/qa/cursor-helm-product-e2e.py $(ARGS)

test-e2e: ## Launch-surface E2E (core + a11y, one backend boot)
	$(MAKE) test-e2e-core

qa-landing-live: ## @internal Headless QA of the landing live demo (URL=... RUN=1 to execute an instruction)
	cd e2e && node scripts/qa-landing-live-demo.mjs $(or $(URL),http://localhost:5173/landing) $(if $(RUN),--run,) $(if $(SHOTS),--shots $(SHOTS),) $(if $(SEED),--seed=$(SEED),) $(ARGS)

public-site: ## Build longhouse.ai's public pages and publish them to clifford-caddy (DRY=1 builds and stages only)
	@DRY=$(DRY) ./scripts/ops/publish-public-site.sh

hero-frames: ## Render the landing hero demo frame by frame (STEP=1 VIEWPORT=desktop|mobile) to artifacts/hero-frames/
	bun scripts/qa/hero-frames.ts $(if $(STEP),--step=$(STEP),) $(if $(VIEWPORT),--viewport=$(VIEWPORT),)

test-e2e-core: ## @internal Core E2E plus accessibility — no retries
	@# The axe pages are read-only and cost seconds once the backend and
	@# frontend are up; a separate lane paid a whole container and boot for them.
	@$(MAKE) ensure-playwright-browser ensure-runtime-host-test-bins
	cd e2e && BACKEND_PORT=$(E2E_BACKEND_PORT) FRONTEND_PORT=$(E2E_FRONTEND_PORT) \
		LONGHOUSE_HISTORICAL_MIN_FREE_BYTES=0 LONGHOUSE_HISTORICAL_MIN_FREE_RATIO=0 \
		bunx playwright test --project=core --project=chromium --retries=0 --workers=1 \
		tests/core/ tests/accessibility.spec.ts

test-e2e-a11y: ## @internal Accessibility checks
	@$(MAKE) ensure-playwright-browser ensure-runtime-host-test-bins
	cd e2e && BACKEND_PORT=$(E2E_BACKEND_PORT) FRONTEND_PORT=$(E2E_FRONTEND_PORT) \
		LONGHOUSE_HISTORICAL_MIN_FREE_BYTES=0 LONGHOUSE_HISTORICAL_MIN_FREE_RATIO=0 \
		bunx playwright test --project=chromium --workers=1 tests/accessibility.spec.ts

test-e2e-single: ## @internal Run one E2E spec (TEST=tests/foo.spec.ts)
	@$(MAKE) ensure-playwright-browser ensure-runtime-host-test-bins
	@test -n "$(TEST)" || (echo "Usage: make test-e2e-single TEST=<spec>" && exit 1)
	cd e2e && BACKEND_PORT=$(E2E_BACKEND_PORT) FRONTEND_PORT=$(E2E_FRONTEND_PORT) \
		LONGHOUSE_HISTORICAL_MIN_FREE_BYTES=0 LONGHOUSE_HISTORICAL_MIN_FREE_RATIO=0 \
		bunx playwright test $(TEST)

test-e2e-onboarding: ## @internal Onboarding browser ring
	@ONBOARDING_PLAYWRIGHT_PROJECT="$(PROJECT)" ./scripts/qa/qa-oss.sh --workdir $(CURDIR) --no-unit --no-e2e

test-shipper-e2e: ## Shipper pipeline E2E (engine → API → DB)
	@python3 scripts/build/generate_build_identity.py
	@$(MAKE) ensure-runtime-host-test-bins
	$(CARGO_ENGINE) build --manifest-path engine/Cargo.toml --profile $(ENGINE_TEST_PROFILE) $(ENGINE_TEST_FEATURES)
	cd server && CARGO_PROFILE=$(ENGINE_TEST_PROFILE) LONGHOUSE_HISTORICAL_MIN_FREE_BYTES=0 LONGHOUSE_HISTORICAL_MIN_FREE_RATIO=0 \
		uv run --extra dev pytest tests/integration/test_shipper_e2e.py -m integration -v

# Deliberately not test-isolation-dispatched (not test-/qa-/provider-/ci-
# prefixed): it needs real network to fetch a public GitHub release, which
# the sandboxed `test-*` guests run with `--network none` and never have.
# Prove the candidate server still works for the engine that is actually running on users' machines
# right now (the newest published release that isn't the candidate's own already-tagged version). The host downloads
# the release (the test guest has no network); the guest runs it (test-engine-compat).
engine-compat: ## Previous released engine and facade against the candidate server (ARGS="--engine-tag vX --server-sha SHA": that release's engine against an older server): shipping for each launch-tier provider, send/interrupt, Console turn (writes .build/engine-compat/receipt.json; skips when no previous release exists for this platform)
	@python3 scripts/qa/engine_compat.py $(ARGS)

test-engine-compat: ## @internal Guest half of engine-compat; run `make engine-compat`
	@$(MAKE) ensure-runtime-host-test-bins
	@./scripts/qa/engine-compat-suite.sh

test-shipper-synthetic-bench: ## @internal Synthetic shipper bench fixture gate
	@python3 scripts/build/generate_build_identity.py
	$(CARGO_ENGINE) run --manifest-path engine/Cargo.toml --profile $(BENCH_PROFILE) $(BENCH_FEATURES) --bin longhouse-engine -- bench --synthetic-files 8 --synthetic-events-per-file 100 --synthetic-bytes-per-event 1024 --level L3 --compress --parallel --workers 2

test-shipper-synthetic-live-bench: ## @internal Synthetic mixed live/archive shipper bench
	@python3 scripts/build/generate_build_identity.py
	@port_file="$$(mktemp)"; \
	python3 scripts/qa/shipper_synthetic_echo.py --port-file "$$port_file" & server_pid="$$!"; \
	cleanup() { kill "$$server_pid" >/dev/null 2>&1 || true; rm -f "$$port_file"; }; \
	trap cleanup EXIT INT TERM; \
	for _ in 1 2 3 4 5 6 7 8 9 10; do test -s "$$port_file" && break; sleep 0.2; done; \
	test -s "$$port_file"; \
	port="$$(cat "$$port_file")"; \
	$(CARGO_ENGINE) run --manifest-path engine/Cargo.toml --profile $(BENCH_PROFILE) $(BENCH_FEATURES) --bin longhouse-engine -- bench --synthetic-files 6 --synthetic-events-per-file 50 --synthetic-bytes-per-event 1024 --level L3 --ship-url "http://127.0.0.1:$$port" --ship-token synthetic --ship-machine-id synthetic-machine --ship-concurrency 4 --mixed-live-count 8 --mixed-live-max-p95-ms 10000

import-bench: ## Disposable authenticated Claude-history import benchmark (ARGS required)
	@test -n "$(ARGS)" || (echo "ARGS is required; see scripts/qa/import_bench.py --help" >&2; exit 2)
	@python3 scripts/qa/import_bench.py $(ARGS)

perf-proof: ## Collect trendable startup/shipper/live perf proof JSON
	@python3 scripts/build/generate_build_identity.py
	$(CARGO_ENGINE) build --manifest-path engine/Cargo.toml --profile $(or $(CARGO_PROFILE),release)
	cd server && uv sync --extra dev
	@python3 scripts/ci/perf-proof.py --output "$(PERF_PROOF_OUTPUT)"

validate-perf-proof: ## Validate perf proof collector parsing and summary logic
	@python3 scripts/tests/perf-proof.test.py

test-shipper-premerge: ## Engine + shipper E2E (run before merging engine changes)
	$(MAKE) test-engine TEST=
	$(MAKE) test-shipper-e2e
	$(MAKE) test-shipper-synthetic-bench
	$(MAKE) test-shipper-synthetic-live-bench

test-codex-bridge-e2e: ## @internal Codex bridge E2E
	@bash scripts/qa/test-codex-bridge-e2e.sh

test-hooks: ## @internal Hook outbox pipeline E2E (requires daemon running)
	@./scripts/qa/test-hooks-e2e.sh

check-push-readiness: ## Before pushing: stale duplicate commits on main and verifier-boundary ratchet (~1s)
	@./scripts/ops/check-push-readiness.sh

install-precommit-autofix: ## Once per clone: self-staging pre-commit shims; retires only its own obsolete pre-push hook
	@./scripts/ops/install-precommit-autofix.sh

test-ci: ## Broad local check: backend, frontend, engine, runtime-host, shipper (CI covers the same on every push; the release no longer runs it)
	$(MAKE) validate
	$(MAKE) import-smoke
	$(MAKE) test TEST=
	$(MAKE) test-frontend
	$(MAKE) test-engine TEST=
	$(MAKE) runtime-host-test
	$(MAKE) test-shipper-e2e

test-full: ## Full suite — all tiers (>10min)
	$(MAKE) test TEST=
	$(MAKE) test-frontend
	$(MAKE) test-engine TEST=
	$(MAKE) test-shipper-e2e
	$(MAKE) test-e2e

# CI-referenced test helpers (keep for workflow compatibility)
test-managed-launch-lifecycle: ## @internal Real Runtime Host + real `longhouse <provider>` launch
	@# The one lane where a real FastAPI server answers a real launcher. The
	@# installer smoke traps python/uv on purpose, so its fake Runtime Host
	@# cannot refuse anything -- which is why five days of a dead
	@# `longhouse cursor` looked identical to five working ones.
	@$(MAKE) ensure-runtime-host-test-bins
	@./scripts/ci/managed-launch-lifecycle-smoke.sh

test-install: ## Installer syntax + first-run smoke
	@bash -n scripts/install.sh
	@bash scripts/ci/native-installer-smoke.sh
	@bash scripts/tests/native-installer-conversion.test.sh
	@bash scripts/tests/installer-first-run.test.sh
	@bash scripts/tests/installer-release-signature.test.sh

test-hosted-instance: ## @internal Hosted-instance helper tests
	@bash scripts/tests/hosted-instance-auth.test.sh
	@bash scripts/tests/hosted-build-identity.test.sh
	@bash scripts/tests/hosted-session-debug.test.sh
	@python3 scripts/tests/oci-registry.test.py
	@python3 scripts/tests/image-build-identity.test.py

test-runtime-packaging-macos: ## @internal Build/sign/zip Longhouse.app locally
	@./scripts/qa/test-local-runtime-packaging.sh

test-readmes: ## @internal README contract tests (MODE=smoke|full)
	@python3 scripts/tests/readme-tests.test.py
	@python3 scripts/qa/run-readme-tests.py --mode $(or $(MODE),smoke) $(FILES)

# ---------------------------------------------------------------------------
# Engine
# ---------------------------------------------------------------------------
install-engine: ## Build + install Rust engine binary
	@python3 scripts/build/generate_build_identity.py
	$(CARGO_ENGINE) build --manifest-path engine/Cargo.toml --release
	engine_binary="$$( $(CARGO_ARTIFACT) --profile release --bin longhouse-engine )"; \
	codesign -s - "$$engine_binary"
	@mkdir -p $$HOME/.local/bin
	@rm -f "$$HOME/.local/bin/longhouse-engine"
	@install -m 755 "$$( $(CARGO_ARTIFACT) --profile release --bin longhouse-engine )" "$$HOME/.local/bin/longhouse-engine"
	@echo "longhouse-engine installed"

build-health: ## Report managed Rust build output and profile sizes
	@python3 scripts/build/cargo.py health

build-clean: ## Remove the managed Rust build output after validating its ownership
	@python3 scripts/build/cargo.py clean

dogfood: dogfood-refresh ## Refresh the real local runtime (see dogfood-refresh)

dogfood-refresh: ## Reinstall this Mac's Longhouse runtime from one exact commit (SHA=<rev>, default the commit this Mac's Runtime Host serves), built in a disposable checkout; no-op if already installed; FORCE=1 reinstalls or takes a SHA whose CI did not pass; HERE=1 builds this working tree as it is
	@./scripts/dev/dogfood-runtime.sh refresh $(if $(SHA),--sha $(SHA),) $(if $(HERE),--here,) $(if $(FORCE),--force,)

dogfood-check: ## Show installed local runtime status + local health
	@./scripts/dev/dogfood-runtime.sh check

dogfood-autorefresh: ## Refresh this machine by itself: a LaunchAgent (macOS) or systemd user timer (Linux) follows the commit the Runtime Host serves every minute, on AC power (OFF=1 removes it, STATUS=1 shows it)
	@./scripts/dev/dogfood-runtime.sh autorefresh $(if $(OFF),off,$(if $(STATUS),status,on))

# ---------------------------------------------------------------------------
# Validation (contract drift checks)
# ---------------------------------------------------------------------------
# Independent contract checks, run concurrently. Listed longest-first (as
# measured on CI) so the critical path starts before the short checks; add new
# members anywhere. -O keeps each member's output together, -k reports every
# failing member instead of stopping at the first.
VALIDATE_MEMBERS := \
	validate-python-types \
	validate-codemap \
	validate-web-api-routes \
	validate-dogfood-sensitive-paths \
	validate-precommit-autofix \
	validate-verifier-boundary \
	validate-backend-boundaries \
	validate-provider-cli-canaries \
	validate-ops-scripts \
	validate-deploy-window-probe \
	validate-sdk \
	validate-build-scripts \
	validate-cohort-journey \
	validate-legacy-nouns \
	validate-managed-codex-contract \
	validate-qa-scripts \
	validate-provider-census \
	validate-transcript-shape-vectors \
	validate-ws \
	validate-makefile \
	validate-build-identity \
	validate-playwright-install \
	validate-public-surface \
	validate-public-docs-cli \
	validate-release-install-contract \
	validate-format \
	validate-engine-format \
	validate-session-mode-definitions \
	validate-provider-brands \
	validate-tool-tiers \
	validate-managed-session-contract \
	validate-host-link-contract \
	validate-session-state-contract \
	validate-phase-contract \
	validate-managed-identity \
	validate-managed-provider-contracts \
	validate-coordination-contract \
	validate-provider-capabilities \
	validate-session-state-fault-matrix \
	validate-session-state-deep-health \
	validate-no-python-device-path \
	validate-native-device-entrypoints \
	validate-affected-check \
	validate-ship-monitor \
	validate-ship-register \
	validate-dogfood-runtime \
	validate-actions-storage \
	validate-workflow-fork-guard \
	validate-release-signing-key \
	validate-terminal-truth-ci \
	validate-web-layout \
	validate-web-dead-code \
	validate-web-polls \
	validate-dockerignore-copies \
	validate-ios-transcript \
	lint-test-patterns

# The guest's CPU count: test-isolation exports it as CARGO_BUILD_JOBS; else the
# cgroup v2 quota (docker --cpus); else the visible cores. nproc alone ignores a
# CPU quota, which would be -j24 in cube's 2-CPU guests.
VALIDATE_JOBS ?= $(or $(CARGO_BUILD_JOBS),$(shell awk '$$1 != "max" { n = int(($$1 + $$2 - 1) / $$2) } END { if (!n) exit 1; print n }' /sys/fs/cgroup/cpu.max 2>/dev/null || nproc 2>/dev/null || echo 2))

validate: ## Run all contract checks
	@$(MAKE) --no-print-directory -k -j$(VALIDATE_JOBS) -O $(VALIDATE_MEMBERS)

validate-codemap: ## @internal Every path the ARCHITECTURE.md code map cites exists
	@python3 scripts/ci/check-codemap-paths.py

validate-web-api-routes: ## @internal Every API path the web client builds is a served route
	@python3 scripts/tests/check-web-api-routes.test.py
	@python3 scripts/ci/check-web-api-routes.py --frozen

validate-web-layout: ## @internal web/src stays in app/, features/, shared/ (no file-type roots)
	@bun web/scripts/check-layout.mjs

validate-web-dead-code: ## @internal Guard against unused web files, exports, and dependencies (knip)
	@$(MAKE) --no-print-directory ensure-js-deps
	@cd web && bun run validate:dead-code

validate-dockerignore-copies: ## @internal Every COPY source in docker/runtime.dockerfile survives .dockerignore
	@python3 scripts/ci/check-dockerignore-copies.py

validate-web-polls: ## @internal Every web/src poll, interval or endless animation is listed in web/poll-allowlist.json with a reason
	@bun web/scripts/check-polls.mjs

validate-ios-transcript: ## @internal ios/Resources/Transcript/transcript.html matches web/src/embeds/ios-transcript
	@$(MAKE) --no-print-directory ensure-js-deps
	@cd web && bun scripts/build-ios-transcript.mjs --check

validate-playwright-install: ## @internal Playwright installer wrapper and private browser store (lock, watchdog, coverage) regression tests
	@python3 scripts/tests/playwright-install.test.py
	@node --test --test-force-exit scripts/tests/playwright-store.test.mjs

validate-public-surface: ## @internal Guard public docs against private/local leakage
	@python3 scripts/tests/public-surface-scan.test.py

validate-public-docs-cli: ## @internal Public docs only advertise longhouse-server commands the Rust CLI implements
	@python3 scripts/tests/public-docs-cli.test.py

validate-release-install-contract: ## @internal Release assets, installer, and Quick Start agree on the Runtime Host archive
	@python3 scripts/tests/release-install-contract.test.py

validate-format: ## @internal Backend formatting and lint are uniform tree-wide
	@# Tree-wide on purpose. The pre-commit hook only checks files you staged,
	@# so anything nobody happens to touch drifts forever -- which is how 154
	@# files ended up unformatted. Fix drift with: cd server && uv run --extra dev ruff format zerg tests_lite
	@cd server && uv run --extra dev ruff format --check zerg tests_lite
	@cd server && uv run --extra dev ruff check zerg

validate-python-types: ## @internal Backend static type check (basedpyright baseline ratchet)
	@python3 scripts/tests/pyright-baseline.test.py
	@python3 scripts/ci/check_pyright_baseline.py
	@cd server && uv run --extra dev basedpyright --threads 1 --baselinemode=discard

validate-engine-format: ## @internal Engine Rust formatting, when a rustfmt is installed
	@# The same command as CI's "Engine rustfmt gate" step, run here so a
	@# formatting miss fails before a push instead of after a CI round trip.
	@# The test image carries rustfmt, so this runs wherever `make validate`
	@# does; on a machine with no rustfmt it says so and passes.
	@python3 scripts/ci/check-engine-format.py

validate-session-mode-definitions: ## @internal Session modes are defined once, in ARCHITECTURE.md
	@python3 scripts/ci/check-session-mode-definitions.py

validate-legacy-nouns: ## @internal Guard against pre-pivot product nouns
	@python3 scripts/qa/legacy-nouns-check

validate-dogfood-sensitive-paths: ## @internal Dogfood fast-lane sensitive-path classifier contract
	@python3 scripts/tests/dogfood-sensitive-paths.test.py

validate-precommit-autofix: ## @internal Self-staging pre-commit shim tests
	@python3 scripts/tests/precommit-autofix.test.py

# The verifier (server/zerg/qa/**, the canary) and the subject import nothing from each other outside the
# shrink-only allowlist. The guest has no git history, so "the allowlist did not grow" (--base) is checked
# outside it: by check-push-readiness on the host and by a step in contract-first CI.
# Design: control-plane specs/provider-factory-findings-loop.md 3.3a.
validate-verifier-boundary: ## @internal Verifier/subject import boundary and its shrink-only allowlist
	@python3 scripts/tests/verifier-boundary.test.py
	@python3 scripts/tests/separation-of-duties.test.py
	@python3 scripts/ci/verifier_boundary.py check

validate-backend-boundaries: ## @internal Backend layer, router commit, legacy runtime state, root /api, and AgentsBase ratchets
	@python3 scripts/tests/backend-boundaries.test.py
	@python3 scripts/ci/check_backend_boundaries.py check

validate-affected-check: ## @internal Affected-path glob and dirty-tree contract
	@cd server && uv run --no-sync python ../scripts/tests/affected.test.py
	@python3 scripts/tests/backend-select.test.py
	@python3 scripts/tests/prepush-gate.test.py
	@python3 scripts/tests/prove-control.test.py
	@python3 scripts/tests/prove-cells.test.py

validate-ship-monitor: ## @internal Ship monitor regression tests
	@python3 scripts/tests/ship-monitor.test.py
	@python3 scripts/tests/yield-failed-main-run.test.py
	@python3 scripts/tests/last-green-main.test.py

validate-ship-register: ## @internal make ship pushes, registers the watch ref, lands in memory and returns
	@python3 scripts/tests/ship-register.test.py

validate-dogfood-runtime: ## @internal Dogfood runtime helper regression tests
	@bash scripts/tests/dogfood-runtime.test.sh
	@python3 scripts/tests/dogfood-refresh-exact.test.py
	@python3 scripts/tests/dogfood-server-cli-install.test.py
	@python3 scripts/tests/ci-receipts.test.py
	@python3 scripts/tests/terminal-truth-cover.test.py
	@python3 scripts/tests/release-plan.test.py
	@python3 scripts/tests/normalizer-closure.test.py
	@python3 scripts/tests/release-health.test.py
	@python3 scripts/tests/remote.test.py

validate-terminal-truth-ci: ## @internal Terminal-truth CI lane: pinned provider versions, verdict script, workflow shape
	@python3 scripts/tests/terminal-truth-ci.test.py

validate-actions-storage: ## @internal No GitHub Actions artifact/cache storage; receipts live in the object store
	@python3 scripts/tests/check-actions-storage.test.py
	@python3 scripts/ci/check-actions-storage.py

validate-workflow-fork-guard: ## @internal A pull request never reaches a self-hosted runner
	@uv run --no-project --with pyyaml python scripts/tests/workflow-fork-guard.test.py

validate-release-signing-key: ## @internal Every pinned copy of the release signing key is the canonical one
	@python3 scripts/tests/release-signing-key.test.py

validate-build-identity: ## @internal Build identity freshness check
	@python3 scripts/build/generate_build_identity.py >/dev/null
	@python3 scripts/build/check_build_identity_fresh.py

validate-build-scripts: ## @internal Unit tests for the Rust build wrapper and build-identity generator
	@# The server venv already has pytest; `--no-project --with pytest` built a
	@# throwaway environment first (~5s on cube) to run the same pytest.
	@cd server && uv run --extra dev pytest -q ../scripts/build/test_cargo.py ../scripts/build/test_generate_build_identity.py ../scripts/build/test_stamp_release_version.py

validate-managed-codex-contract: ## @internal Guard against reintroducing packaged managed Codex runtimes
	@bash scripts/qa/check-managed-codex-contract.sh
	@python3 scripts/tests/managed-codex-contract.test.py

validate-managed-session-contract: ## @internal Guard managed provider session control/state contracts
	@bash scripts/qa/check-managed-session-contract.sh
	@python3 scripts/tests/managed-session-contract.test.py

validate-host-link-contract: ## @internal Guard canonical host-link and runtime lifecycle vocabulary
	@uv run --no-project --with pyyaml python scripts/generate/validate_host_link.py --check

validate-session-state-contract: ## @internal Guard canonical session-state vocabulary and generated client DTOs
	@uv run --no-project --with pyyaml python scripts/generate/generate_session_state_contract.py --check
generate-phase-contract: ## Regenerate the engine wire-phase vocabulary from the phase contract
	@python3 scripts/generate/managed_phase_contract_rs.py

generate-managed-identity: ## Regenerate the engine managed-identity vocabulary from the provider schema
	@cd server && uv run python ../scripts/generate/managed_identity_contract_rs.py

validate-qa-scripts: ## @internal Every scripts/qa check is reachable or declares why it is not
	@cd server && uv run python ../scripts/qa/check-qa-scripts-are-read.py

validate-ops-scripts: ## @internal Ops script contracts (backup/restore retention)
	@bash scripts/qa/test-zerg-ops.sh
	@uv run --no-project --with pyyaml python scripts/tests/release.test.py
	@python3 scripts/tests/ci-sha-make.test.py
	@python3 scripts/tests/test-isolation-image-key.test.py
	@python3 scripts/tests/summarise-console-served-state.test.py
	@python3 scripts/tests/console-served-state-mock-llm.test.py >/dev/null
	@python3 scripts/tests/hosted-qa-verdict.test.py
	@python3 scripts/tests/release-qa-isolation.test.py
	@python3 scripts/tests/engine-compat-receipt.test.py
	@python3 scripts/tests/machine-release-proof.test.py
	@python3 scripts/tests/promote-user-tenants.test.py
	@python3 scripts/tests/canary-tenant.test.py
	@cd server && uv run python ../scripts/tests/testflight.test.py
	@python3 scripts/tests/ios-upload-preconditions.test.py
	@python3 scripts/tests/ci-profile.test.py
	@python3 scripts/tests/bench-prune.test.py
	@python3 scripts/tests/provider-tool-smoke.test.py
	@python3 scripts/tests/provider-live-turns.test.py
	@python3 scripts/tests/transcript-coverage.test.py
	@python3 scripts/tests/session-propagation-sla.test.py

validate-deploy-window-probe: ## @internal Runtime Host restart measurement summary regression test
	@python3 scripts/tests/deploy-window-probe.test.py

validate-managed-identity: ## @internal Guard the generated managed-identity vocabulary and its launch sites
	@cd server && uv run python ../scripts/generate/managed_identity_contract_rs.py --check
	@cd server && uv run python ../scripts/qa/check-managed-identity-sites.py

validate-phase-contract: ## @internal Guard the generated engine wire-phase vocabulary
	@python3 scripts/generate/managed_phase_contract_rs.py --check

validate-managed-provider-contracts: ## @internal Guard the generated managed-provider contract manifest
	@# The engine include_str!s engine/src/managed_provider_contracts.generated.json
	@# (the same manifest without source digests), so the entire Rust-side
	@# provider authority rests on these generated files.
	@# The generator had a --check mode and no caller anywhere in the repo.
	@cd server && uv run python ../scripts/generate/generate_managed_provider_contracts.py --check

validate-coordination-contract: ## @internal Guard every rendering of schemas/coordination_contract.yml
	@# The engine MCP server's JSON, the server's delivery facts, the OMP and Pi
	@# Helm extensions and the session-start hook bootstrap are all rendered from
	@# this one contract; a stale copy drifts.
	@cd server && uv run python ../scripts/generate/generate_coordination_contract.py --check

generate-provider-capabilities: ## @internal Regenerate the web provider capability claims from the contract
	@python3 scripts/generate/provider_capabilities_ts.py

validate-provider-capabilities: ## @internal Guard the generated web provider capability claims
	@# web/src/shared/lib/providers.ts hand-mirrored the contract and drifted twice.
	@python3 scripts/generate/provider_capabilities_ts.py --check

validate-provider-census: ## @internal Guard the provider-name-literal census artifact
	@uv run --no-project --with pyyaml python scripts/generate/generate_provider_census.py --check

validate-transcript-shape-vectors: ## @internal The shape vectors the Runtime Host's shape canary is tested against match the census
	@python3 scripts/qa/transcript_census.py vectors

provider-parity: ## Print each provider's transcript signals, usage fields and control features (impl, gap, n/a, off)
	@cd server && uv run python ../scripts/ops/provider_parity.py

validate-session-state-fault-matrix: ## @internal Guard Phase 7 deterministic and live fault inventory
	@uv run --no-project --with pyyaml python scripts/qa/session-state-fault-matrix.py --check

validate-session-state-deep-health: ## @internal Guard Phase 7 deep-health verdicts
	@python3 scripts/tests/session-state-deep-health.test.py

validate-no-python-device-path: ## @internal Inventory Python still on the device provider-control path
	@python3 scripts/qa/check-no-python-device-path.py
	@python3 scripts/tests/no-python-device-path.test.py

validate-native-device-entrypoints: ## @internal Guard native replacements for Python device entrypoints
	@# Resolves an installed facade and parse-checks every available route
	@# against it. Without one the checker says so on stderr instead of
	@# reporting a silent pass.
	@python3 scripts/qa/check-native-device-entrypoints.py
	@python3 scripts/tests/native-device-entrypoints.test.py

# One prerequisite per test file so `make validate`'s -j pool interleaves them;
# run alone, they still execute one after another. Longest first.
PROVIDER_CLI_CANARY_TESTS := \
	codex-provider-release-canary \
	provider-live-canary \
	provider-release-proof \
	provider-release-proof-make \
	provider-release-proof-baseline \
	provider-control-e2e-canary \
	provider-release-proof-old-new

provider-cli-canary-test-%:
	@python3 scripts/tests/$*.test.py

validate-provider-cli-canaries: $(PROVIDER_CLI_CANARY_TESTS:%=provider-cli-canary-test-%) ## @internal Provider release canary wrapper tests
	@$(MAKE) provider-release-proof-universal-smoke UNIVERSAL_SCENARIO="adapter_conformance action_matrix control_surface old_new_release_diff"

provider-interaction-probe: ## Run the explicit provider-native interaction probe
	@cd server && uv run python -m zerg.qa.provider_interaction_probe $(ARGS)

provider-release-proof: ## @internal Emit provider release proof artifact; set PROVIDER=..., optional PROVIDER_BIN=..., scenario flags via ARGS
	@set -eu; \
	if [ -z "$(PROVIDER)" ]; then echo "PROVIDER is required" >&2; exit 2; fi; \
	if [ -n "$(QUALIFICATION_PROFILE)" ]; then \
		if [ -z "$(PROVIDER_BIN)" ]; then echo "PROVIDER_BIN is required with QUALIFICATION_PROFILE" >&2; exit 2; fi; \
		output_root="$(EVIDENCE_ROOT)"; \
		if [ -z "$$output_root" ]; then output_root=".build/canaries/provider-qualification/$(PROVIDER)-$(QUALIFICATION_PROFILE)"; fi; \
		uv run --project server python scripts/qa/provider-qualification.py --provider "$(PROVIDER)" --profile "$(QUALIFICATION_PROFILE)" --provider-bin "$(PROVIDER_BIN)" --output-root "$$output_root" --json; \
		exit $$?; \
	fi; \
	set -- scripts/qa/provider-release-proof.py \
		--provider "$(PROVIDER)" \
		--source-review-status "$(SOURCE_REVIEW_STATUS)" \
		--source-review-note "$(SOURCE_REVIEW_NOTE)" \
		--json; \
	if [ -n "$(PROVIDER_BIN)" ]; then set -- "$$@" --provider-bin "$(PROVIDER_BIN)"; fi; \
	if [ -n "$(ARTIFACT)" ]; then set -- "$$@" --artifact "$(ARTIFACT)"; fi; \
	if [ -n "$(EVIDENCE_ROOT)" ]; then set -- "$$@" --evidence-root "$(EVIDENCE_ROOT)"; fi; \
	python3 "$$@" $(ARGS)

provider-release-proof-accept: ## @internal Accept provider proof baseline; set PROOF=... and optional BASELINE_ROOT=...
	@set -eu; \
	if [ -z "$(PROOF)" ]; then echo "PROOF is required" >&2; exit 2; fi; \
	set -- scripts/qa/provider-release-proof-baseline.py accept \
		--proof "$(PROOF)" \
		--baseline-root "$(BASELINE_ROOT)" \
		--json; \
	if [ -n "$(ARTIFACT)" ]; then set -- "$$@" --artifact "$(ARTIFACT)"; fi; \
	python3 "$$@"

provider-release-proof-diff: ## @internal Diff provider proof artifact; set CANDIDATE=... and optional BASELINE_ROOT=... or BASE=...
	@set -eu; \
	if [ -z "$(CANDIDATE)" ]; then echo "CANDIDATE is required" >&2; exit 2; fi; \
	set -- scripts/qa/provider-release-proof-baseline.py diff \
		--candidate "$(CANDIDATE)" \
		--baseline-root "$(BASELINE_ROOT)" \
		--json; \
	if [ -n "$(BASE)" ]; then set -- "$$@" --base "$(BASE)"; fi; \
	if [ -n "$(ARTIFACT)" ]; then set -- "$$@" --artifact "$(ARTIFACT)"; fi; \
	python3 "$$@"

provider-release-proof-old-new: ## @internal Diff explicit old/new provider proof artifacts; set OLD=... and NEW=...
	@set -eu; \
	if [ -z "$(OLD)" ]; then echo "OLD is required" >&2; exit 2; fi; \
	if [ -z "$(NEW)" ]; then echo "NEW is required" >&2; exit 2; fi; \
	set -- scripts/qa/provider-release-proof-baseline.py old-new \
		--old "$(OLD)" \
		--new "$(NEW)" \
		--baseline-root "$(BASELINE_ROOT)" \
		--json; \
	if [ -n "$(ARTIFACT)" ]; then set -- "$$@" --artifact "$(ARTIFACT)"; fi; \
	python3 "$$@"

provider-release-proof-staged-old-new: ## @internal Run old/new staged provider binaries then diff; set PROVIDER=..., OLD_PROVIDER_BIN=..., NEW_PROVIDER_BIN=...
	@set -eu; \
	if [ -z "$(PROVIDER)" ]; then echo "PROVIDER is required" >&2; exit 2; fi; \
	if [ -z "$(OLD_PROVIDER_BIN)" ]; then echo "OLD_PROVIDER_BIN is required" >&2; exit 2; fi; \
	if [ -z "$(NEW_PROVIDER_BIN)" ]; then echo "NEW_PROVIDER_BIN is required" >&2; exit 2; fi; \
	set -- scripts/qa/provider-release-proof-old-new.py \
		--provider "$(PROVIDER)" \
		--old-provider-bin "$(OLD_PROVIDER_BIN)" \
		--new-provider-bin "$(NEW_PROVIDER_BIN)" \
		--baseline-root "$(BASELINE_ROOT)" \
		--source-review-status "$(SOURCE_REVIEW_STATUS)" \
		--source-review-note "$(SOURCE_REVIEW_NOTE)" \
		--json; \
	if [ -n "$(OLD_PROVIDER_VERSION)" ]; then set -- "$$@" --old-provider-version "$(OLD_PROVIDER_VERSION)"; fi; \
	if [ -n "$(NEW_PROVIDER_VERSION)" ]; then set -- "$$@" --new-provider-version "$(NEW_PROVIDER_VERSION)"; fi; \
	if [ -n "$(OLD_PROVIDER_SOURCE_URI)" ]; then set -- "$$@" --old-provider-source-uri "$(OLD_PROVIDER_SOURCE_URI)"; fi; \
	if [ -n "$(NEW_PROVIDER_SOURCE_URI)" ]; then set -- "$$@" --new-provider-source-uri "$(NEW_PROVIDER_SOURCE_URI)"; fi; \
	if [ -n "$(ARTIFACT)" ]; then set -- "$$@" --artifact "$(ARTIFACT)"; fi; \
	if [ -n "$(EVIDENCE_ROOT)" ]; then set -- "$$@" --evidence-root "$(EVIDENCE_ROOT)"; fi; \
	if [ -n "$(TIMEOUT_SECS)" ]; then set -- "$$@" --timeout-secs "$(TIMEOUT_SECS)"; fi; \
	if [ -n "$(SKIP_UNIVERSAL_HARNESS)" ]; then set -- "$$@" --skip-universal-harness; fi; \
	if [ -n "$(UNIVERSAL_SCENARIO)" ]; then set -- "$$@" --universal-scenario "$(UNIVERSAL_SCENARIO)"; fi; \
	if [ -n "$(UNIVERSAL_FIXTURE_PATH)" ]; then set -- "$$@" --universal-fixture-path "$(UNIVERSAL_FIXTURE_PATH)"; fi; \
	if [ -n "$(UNIVERSAL_PROMPT)" ]; then set -- "$$@" --universal-prompt "$(UNIVERSAL_PROMPT)"; fi; \
	python3 "$$@"

provider-release-proof-universal-smoke: ## @internal Run all-provider fake/no-token universal release-proof smoke
	@set -eu; \
	set -- scripts/qa/provider-release-proof-universal-smoke.py; \
	if [ -n "$(ARTIFACT)" ]; then set -- "$$@" --artifact "$(ARTIFACT)"; fi; \
	if [ -n "$(EVIDENCE_ROOT)" ]; then set -- "$$@" --evidence-root "$(EVIDENCE_ROOT)"; fi; \
	if [ -n "$(UNIVERSAL_PROVIDER)" ]; then for provider in $(UNIVERSAL_PROVIDER); do set -- "$$@" --provider "$$provider"; done; fi; \
	if [ -n "$(JSON)" ]; then set -- "$$@" --json; fi; \
	if [ -n "$(UNIVERSAL_SCENARIO)" ]; then for scenario in $(UNIVERSAL_SCENARIO); do set -- "$$@" --scenario "$$scenario"; done; fi; \
	uv run --project server python "$$@"

provider-release-proof-universal-live-smoke: ## @internal Run all-provider real-bin universal smoke including live-token streaming
	@set -eu; \
	set -- scripts/qa/provider-release-proof-universal-smoke.py --use-real-provider-bins; \
	if [ -z "$(UNIVERSAL_SCENARIO)" ] || [ -n "$(INCLUDE_LIVE_TOKEN_STREAMING)" ]; then set -- "$$@" --include-live-token-streaming; fi; \
	if [ -n "$(ARTIFACT)" ]; then set -- "$$@" --artifact "$(ARTIFACT)"; fi; \
	if [ -n "$(EVIDENCE_ROOT)" ]; then set -- "$$@" --evidence-root "$(EVIDENCE_ROOT)"; fi; \
	if [ -n "$(UNIVERSAL_PROVIDER)" ]; then for provider in $(UNIVERSAL_PROVIDER); do set -- "$$@" --provider "$$provider"; done; fi; \
	if [ -n "$(JSON)" ]; then set -- "$$@" --json; fi; \
	if [ -n "$(UNIVERSAL_SCENARIO)" ]; then for scenario in $(UNIVERSAL_SCENARIO); do set -- "$$@" --scenario "$$scenario"; done; fi; \
	uv run --project server python "$$@"

provider-capability-coordination-proof: ## @internal Emit local diagnostic Codex coordination bootstrap proof
	@set -eu; \
	set -- -m zerg.qa.provider_coordination_scenarios; \
	if [ -n "$(PROVIDER)" ]; then set -- "$$@" --provider "$(PROVIDER)"; fi; \
	if [ -n "$(STORE_ROOT)" ]; then set -- "$$@" --store-root "$(STORE_ROOT)"; fi; \
	if [ -n "$(PRODUCER_CLASS)" ]; then set -- "$$@" --producer-class "$(PRODUCER_CLASS)"; fi; \
	if [ -n "$(INVOCATION_ID)" ]; then set -- "$$@" --invocation-id "$(INVOCATION_ID)"; fi; \
	if [ -n "$(RUN_REFERENCE)" ]; then set -- "$$@" --run-reference "$(RUN_REFERENCE)"; fi; \
	if [ -n "$(LONGHOUSE_GIT_SHA)" ]; then set -- "$$@" --longhouse-git-sha "$(LONGHOUSE_GIT_SHA)"; fi; \
	if [ -n "$(PROVIDER_VERSION)" ]; then set -- "$$@" --provider-version "$(PROVIDER_VERSION)"; fi; \
	if [ -n "$(PROVIDER_EXECUTABLE_IDENTITY)" ]; then set -- "$$@" --provider-executable-identity "$(PROVIDER_EXECUTABLE_IDENTITY)"; fi; \
	if [ -n "$(BUNDLE_OUTPUT)" ]; then set -- "$$@" --bundle-output "$(BUNDLE_OUTPUT)"; fi; \
	cd server && uv run python "$$@"

provider-release-proof-status: ## @internal Inspect accepted proof baseline; set PROVIDER=... and SCENARIO_ID=...
	@set -eu; \
	if [ -z "$(PROVIDER)" ]; then echo "PROVIDER is required" >&2; exit 2; fi; \
	if [ -z "$(SCENARIO_ID)" ]; then echo "SCENARIO_ID is required" >&2; exit 2; fi; \
	set -- scripts/qa/provider-release-proof-baseline.py status \
		--provider "$(PROVIDER)" \
		--scenario-id "$(SCENARIO_ID)" \
		--baseline-root "$(BASELINE_ROOT)" \
		--json; \
	if [ -n "$(ARTIFACT)" ]; then set -- "$$@" --artifact "$(ARTIFACT)"; fi; \
	python3 "$$@"

provider-release-proof-status-all: ## @internal Inspect all accepted provider proof baselines from the coverage inventory
	@set -eu; \
	set -- scripts/qa/provider-release-proof-baseline.py status-all \
		--baseline-root "$(BASELINE_ROOT)" \
		--json; \
	if [ -n "$(COVERAGE)" ]; then set -- "$$@" --coverage "$(COVERAGE)"; fi; \
	if [ -n "$(ARTIFACT)" ]; then set -- "$$@" --artifact "$(ARTIFACT)"; fi; \
	python3 "$$@"

validate-ws: ## @internal WebSocket contract check
	@cd server && \
		export XDG_CACHE_HOME="$$PWD/.uv_cache" TMPDIR="$$PWD/.uv_tmp"; \
		mkdir -p "$$XDG_CACHE_HOME" "$$TMPDIR"; \
		uv run --no-project --with pyyaml python ../scripts/generate/generate-ws-types-modern.py schemas/ws-protocol-asyncapi.yml >/dev/null 2>&1
	@if ! git diff --quiet server/zerg/generated/ws_messages.py web/src/generated/ws-messages.ts schemas/ws-protocol.schema.json schemas/ws-protocol-v1.json; then \
		echo "WebSocket code out of sync — run 'make regen-ws'"; \
		exit 1; \
	fi

validate-sdk: ## @internal OpenAPI/SDK drift check
	@$(MAKE) generate-sdk >/dev/null
	@if ! git diff --quiet -- web/src/generated/openapi-types.ts ios/Sources/Shared/Generated/SessionAPI.generated.swift; then \
		echo "OpenAPI/SDK out of sync — run 'make generate-sdk'"; \
		exit 1; \
	fi

validate-ios-api: ## @internal iOS OpenAPI DTO drift check
	@python3 scripts/generate/ios_api_models.py --schema schemas/openapi.json --check

validate-provider-brands: ## @internal Provider brand config drift check
	@$(MAKE) generate-provider-brands >/dev/null
	@if ! git diff --quiet -- web/src/generated/provider-brands.ts ios/Sources/Shared/Generated/ProviderBrands.generated.swift desktop/LonghouseMenuBarHarness/Sources/LonghouseMenuBarCore/ProviderBrands.generated.swift server/zerg/generated/provider_brands.py; then \
		echo "Provider brands out of sync — run 'make generate-provider-brands'"; \
		exit 1; \
	fi

validate-tool-tiers: ## @internal Tool-tier config drift check (TypeScript output)
	@python3 scripts/generate/tool_tiers.py --check

validate-makefile: ## @internal Verify .PHONY vs documented targets
	@phony="$$( $(MAKE) --no-print-directory -pRrq help | sed -n 's/^\.PHONY: //p')"; failed=0; \
	for t in $$phony; do \
		case $$t in help|validate-makefile) continue ;; esac; \
		if ! grep -Eq "^$$t:.*##" $(TARGET_FILES); then echo "Missing ## for .PHONY: $$t"; failed=1; fi; \
	done; \
	for t in $$(cat $(TARGET_FILES) | grep -E '^[a-zA-Z0-9_-]+:.*##' | sed -E 's/:.*##.*$$//'); do \
		case " $$phony " in *" $$t "*) ;; *) echo "Not in .PHONY: $$t"; failed=1 ;; esac; \
	done; \
	web="$$( $(MAKE) --no-print-directory -n test-transcript-stability MODE=web-ci | grep '^bun scripts/ui/frontend.ts ' )"; \
	for t in test-web-transcript-stability test-web-send-handoff test-session-replay; do \
		case " $$web " in *" $$t "*) ;; *) echo "Missing CI replay: $$t"; failed=1 ;; esac; \
	done; \
	exit $$failed

lint-test-patterns: ## @internal Check for test anti-patterns
	@bash scripts/qa/lint-test-patterns.sh

regen-ws: ## Regenerate WebSocket contract code
	@cd server && \
		export XDG_CACHE_HOME="$$PWD/.uv_cache" TMPDIR="$$PWD/.uv_tmp"; \
		mkdir -p "$$XDG_CACHE_HOME" "$$TMPDIR"; \
		uv run --no-project --with pyyaml python ../scripts/generate/generate-ws-types-modern.py schemas/ws-protocol-asyncapi.yml

generate-sdk: ## Regenerate OpenAPI types
	@$(MAKE) ensure-js-deps
	@cd web && bun run openapi-typescript ../schemas/openapi.json --output src/generated/openapi-types.ts
	@python3 scripts/generate/ios_api_models.py --schema schemas/openapi.json

generate-ios-transcript: ## Rebuild the iOS transcript document from web/src/embeds/ios-transcript
	@$(MAKE) --no-print-directory ensure-js-deps
	@cd web && bun scripts/build-ios-transcript.mjs

generate-ios-api: ## Regenerate iOS OpenAPI DTOs from schemas/openapi.json
	@python3 scripts/generate/ios_api_models.py --schema schemas/openapi.json

generate-provider-brands: ## Regenerate provider identity config (Python + TS + Swift)
	@python3 scripts/generate/provider_brands.py

generate-provider-census: ## Regenerate the provider-name-literal census artifact
	@uv run --no-project --with pyyaml python scripts/generate/generate_provider_census.py --write

import-smoke: ## @internal Fast import + CSS reference smoke (<5s)
	@cd server && uv run python ../scripts/ci/import-smoke.py

# ---------------------------------------------------------------------------
# Production / QA
# ---------------------------------------------------------------------------
qa-live: ## Authenticated hosted browser smoke plus the separate binding audit
	@$(MAKE) ensure-js-deps
	@./scripts/qa/qa-live.sh
	@python3 scripts/qa/provider-binding-convergence-canary.py

hosted-shipper-mixed-bench: ## Hosted mixed live/archive ingest bench
	@./scripts/qa/hosted-shipper-mixed-bench.sh

render-shadow-proof: ## Ship every engine transcript fixture to the canary tenant and require its render shadow to match (CONTROL_PLANE_URL and CONTROL_PLANE_ADMIN_TOKEN of the canary control plane)
	@./scripts/qa/render-shadow-fixture-proof.sh

cold-open-probe: ## Time a cold first click from Timeline into a session (production build, fixture API, throttled link; ARGS="--runs=5 --settle-ms=0")
	@bunx tsx scripts/qa/cold-open-probe.ts --no-webgl $(ARGS)

render-canary: ## Playwright render-latency check against hosted (~2min)
	@$(MAKE) ensure-js-deps
	@./scripts/qa/render-canary.sh

cohort-journey: ## Privacy-safe product journey using owned isolated-canary fixtures
	@$(MAKE) ensure-js-deps
	@./scripts/qa/cohort-journey.sh

validate-cohort-journey: ## @internal Validate cohort selection and artifact privacy contracts
	@$(MAKE) ensure-js-deps
	@# element-timing.spec.ts below drives a real browser, so this target cannot
	@# assume one is already installed -- `make validate` runs on clean runners.
	@$(MAKE) ensure-playwright-browser
	@cd e2e && bun test tests/live/cohort-journey-helpers.test.ts reporters/privacy-reporter.test.ts tests/retryable-post.test.ts
	@bash scripts/tests/cohort-journey.test.sh
	@cd e2e && LONGHOUSE_JOURNEY_PRIVACY_MODE=1 PLAYWRIGHT_BASE_URL=http://127.0.0.1:9 PLAYWRIGHT_API_BASE_URL=http://127.0.0.1:9 bunx playwright test --config playwright.prod.config.js tests/live/element-timing.spec.ts
	@cd e2e && LONGHOUSE_JOURNEY_PRIVACY_MODE=1 PLAYWRIGHT_BASE_URL=http://127.0.0.1:9 PLAYWRIGHT_API_BASE_URL=http://127.0.0.1:9 bunx playwright test --config playwright.prod.config.js tests/live/cohort-journey.spec.ts --list

test-session-propagation-sla: ## @internal Deterministic tests for the managed-session promotion metric
	@python3 scripts/tests/session-propagation-sla.test.py

transcript-latency: ## Live transcript row latency per hop, provider write to browser paint (ARGS="--window 24h")
	@python3 scripts/ops/transcript-latency.py $(ARGS)

session-propagation-sla: ## Managed Codex warm realtime SLA probe with contaminated-run retries
	@./scripts/ci/session-propagation-sla.sh

managed-claude-truth-probe: ## Observe local/hosted truth for one managed Claude session
	@./scripts/ops/probe-managed-claude-truth.py $(ARGS)

managed-claude-poc: ## Launch one managed Claude channel POC and capture truth artifacts
	@./scripts/ops/run-managed-claude-poc.py $(ARGS)

qa-unmanaged: ## @internal Local smoke for bare Claude/Codex compatibility ingest
	@./scripts/qa/qa-unmanaged.sh

reprovision: ## Reprovision an explicit immutable image (SUBDOMAIN=..., IMAGE=...@sha256:...)
	@TARGET_SUBDOMAIN="$(or $(SUBDOMAIN),$(LONGHOUSE_DEFAULT_SUBDOMAIN),demo)" TARGET_IMAGE="$(IMAGE)" bash -c '\
		source scripts/lib/hosted-instance.sh && \
		lh_hosted_prepare_control_plane_auth && \
		lh_hosted_resolve_instance "$$TARGET_SUBDOMAIN" && \
		_lh_hosted_resolve_image_metadata "$$TARGET_IMAGE" && \
		LH_DEPLOYMENT_SOURCE_WORKFLOW="$${LH_DEPLOYMENT_SOURCE_WORKFLOW:-manual-reprovision}" && \
		LH_DEPLOYMENT_SOURCE_ORDER="$${LH_DEPLOYMENT_SOURCE_ORDER:-$$(date +%s)}" && \
		LH_DEPLOYMENT_QUALIFICATION_ID="$${LH_DEPLOYMENT_QUALIFICATION_ID:-operator-image-$${TARGET_IMAGE##*@sha256:}}" && \
		LH_DEPLOYMENT_IDEMPOTENCY_KEY="$${LH_DEPLOYMENT_IDEMPOTENCY_KEY:-manual-$$(python3 -c "import uuid; print(uuid.uuid4().hex)")}" && \
		LH_DEPLOYMENT_REASON="$${LH_DEPLOYMENT_REASON:-operator-requested immutable image metadata qualification}" && \
		export LH_DEPLOYMENT_SOURCE_WORKFLOW LH_DEPLOYMENT_SOURCE_ORDER LH_DEPLOYMENT_QUALIFICATION_ID \
			LH_DEPLOYMENT_IDEMPOTENCY_KEY LH_DEPLOYMENT_REASON && \
		lh_hosted_reprovision "$$LH_INSTANCE_ID" "$$TARGET_IMAGE"'

# The Release workflow (.github/workflows/release.yml) deploys every green main commit on its own. This is the
# manual rollback of dogfood to an earlier commit: the same chain (image reused, canary, QA gate), one run at a
# time, never cancelled. Read RELEASE.md "Rollback" first: an image that predates a schema migration may not
# read the newer data. The control plane fences nothing here because every Release run orders after the last.
.PHONY: rollback
rollback: ## Roll dogfood back to an earlier commit through Release (SHA=<full sha> required)
	@[ -n "$(SHA)" ] || { echo "SHA=<full commit sha to roll back to> is required" >&2; exit 2; }
	@gh workflow run release.yml -R cipher982/longhouse --ref main -f sha=$(SHA) -f dogfood=true -f rollback=true && echo "Dispatched; follow it: gh run list -R cipher982/longhouse --workflow release.yml --limit 1"

deploy-status: ## Show deployed SHA + health for all surfaces
	@./scripts/ops/deploy-status.sh

funnel: ## Newcomer funnel: robot time per stage against its target, from the stranger runs' receipts (JSON=1 for JSON)
	@./scripts/ops/launch-readiness.py funnel $(if $(JSON),--json,) $(ARGS)

launch-readiness: ## Verify launch-critical workflows, live surfaces, release, and runtime artifacts all match SHA; GATES=1 prints every launch gate with its last receipt
	@./scripts/ops/launch-readiness.py $(if $(GATES),gates,$(if $(SHA),--sha $(SHA),)) $(ARGS)

recall-eval: ## Recall quality gate against dogfood's serving commit (eval/recall), recorded as a launch receipt
	@./scripts/ops/launch-readiness.py run recall-eval $(ARGS)

prepush-gate: ## Opt-in pre-flight: the CI lanes for your committed diff vs origin/main, on the ci VM (HEAD=<sha> BASE=<ref> ONLY=lane,lane DRY=1)
	@python3 scripts/ci/prepush_gate.py $(if $(BASE),--base "$(BASE)",) $(if $(HEAD),--head "$(HEAD)",) $(if $(ONLY),--only "$(ONLY)",) $(if $(filter 1 true yes,$(DRY)),--dry-run,)

ship-watch: ## Wait for exact-SHA push workflows + live deploy verification (SHA defaults to HEAD)
	@./scripts/ops/ship-monitor.py $(if $(SHA),--sha $(SHA),) $(ARGS)

ship: ## Push the SHA and return (WAIT=1 blocks on the verdict with ship-monitor.py, DEADLINE_MIN=N)
	@./scripts/ops/ship.sh $(if $(SHA),--sha $(SHA),) $(if $(filter 1 true yes,$(WAIT)),--wait,) $(if $(DEADLINE_MIN),--deadline-min $(DEADLINE_MIN),) $(ARGS)

ci-sha: ## Run full CI on an exact main SHA whose own run was dropped for a newer push, so a release or proof has a green run for it (SHA=<full sha>)
	@test -n "$(SHA)" || (echo "Usage: make ci-sha SHA=<full sha>" >&2; exit 2)
	@./scripts/ops/ci-for-sha.sh $(SHA)

prove: ## Run named live cells against any commit on the Linux proof host (cube-proof): make prove CELLS="claude/helm:tool pi_helm_steer_active" [SHA=<commit>] [FAULT=pi_send_noop: run one producer cell as a blind negative control] (one PASS/FAIL line per cell, exit 1 on any failure)
	@python3 scripts/ops/prove.py --cells "$(CELLS)" --sha "$(or $(SHA),HEAD)" $(if $(TARGET),--target $(TARGET),) $(ARGS)

release: ## Start a CLI release in GitHub Actions (Cut Release) and return (VERSION=vX.Y.Z, default next patch; SHA=; DRY_RUN=1; WATCH=1 follows it)
	@python3 scripts/ops/cut_release.py dispatch $(if $(VERSION),--version $(VERSION),) $(if $(SHA),--sha $(SHA),) $(if $(DRY_RUN),--dry-run,) $(if $(WATCH),--watch,)

release-watch: ## Follow a Cut Release run once a minute until it ends (RUN=<run id>)
	@test -n "$(RUN)" || (echo "Usage: make release-watch RUN=<run id>" >&2; exit 2)
	@python3 scripts/ops/cut_release.py watch $(RUN)

# ---------------------------------------------------------------------------
# Tools
# ---------------------------------------------------------------------------
ui-capture: ## Render a web page to PNG (PAGE=, SCENE=, ACTION="click:<sel>;press:<key>"); fixture scenes need nothing running, Vite is started and stopped for you
	@bunx tsx scripts/ui/ui-capture.ts $(PAGE) $(if $(SCENE),--scene=$(SCENE),) $(if $(VIEWPORT),--viewport=$(VIEWPORT),) $(if $(OUTPUT),--output=$(OUTPUT),) $(if $(ALL),--all,) $(if $(NO_TRACE),--no-trace,) $(if $(PROBE),--probe=$(PROBE),) $(if $(WHEEL_MAP),--wheel-map,) $(if $(CSS_VARIANT),--css-variant=$(CSS_VARIANT),) $(if $(ACTION),--action="$(ACTION)",)

ios-transcript-stability: ## @internal Replay content changes against the iOS transcript document in WebKit; fail when the row being read moves (ONLY=a,b DARK=1 OUT=dir)
	@$(MAKE) --no-print-directory ensure-js-deps
	@$(MAKE) --no-print-directory generate-ios-transcript
	@node scripts/playwright-store.mjs ensure webkit
	@bun scripts/qa/ios-transcript-stability.ts $(if $(ONLY),--only=$(ONLY),) $(if $(DARK),--dark,) $(if $(FILM),--film,) $(if $(OUT),--out=$(OUT),)

ui-gallery: ## @internal Render every fixture page/scene at desktop, wide and phone sizes into one HTML contact sheet (ONLY=substring, JOBS=n)
	@bunx tsx scripts/ui/ui-gallery.ts $(if $(ONLY),--only=$(ONLY),) $(if $(JOBS),--jobs=$(JOBS),) $(if $(OUTPUT),--output=$(OUTPUT),)

ui-sweep: ## Open every menu on every fixture page/scene at desktop, wide and phone sizes; fail if one lands off-screen, covered or clipped (ONLY=, JOBS=)
	@$(MAKE) --no-print-directory ensure-playwright-browser
	@bunx tsx scripts/ui/ui-gallery.ts --sweep $(if $(ONLY),--only=$(ONLY),) $(if $(JOBS),--jobs=$(JOBS),) $(if $(OUTPUT),--output=$(OUTPUT),)

test-ui-sweep: ## @internal ui-sweep in the isolated test container (the CI lane; ARGS=--viewports=mobile shards it); report and frames land in artifacts/ui-sweep
	@$(MAKE) --no-print-directory ensure-playwright-browser
	@bun scripts/ui/ui-gallery.ts --sweep --jobs=2 --output=artifacts/ui-sweep $(ARGS)

# Share one isolated guest and one web bundle. CI selects iOS separately
# because native-only changes need WebKit without the web replay suite.
test-transcript-stability: $(if $(filter web-ci,$(MODE)),,test-ios-transcript-stability) ## Replay streaming/prepend stability checks for web and iOS
	@$(MAKE) --no-print-directory ensure-js-deps
	@bun scripts/ui/frontend.ts test-web-transcript-stability test-web-send-handoff $(if $(filter web-ci,$(MODE)),test-session-replay,test-web-history-scroll)

test-ios-transcript-stability: ## @internal ios-transcript-stability in the isolated test container (the CI lane; its image carries Playwright WebKit); evidence lands in artifacts/ios-transcript-stability
	@$(MAKE) --no-print-directory ensure-js-deps
	@$(MAKE) --no-print-directory generate-ios-transcript
	@bun scripts/qa/ios-transcript-stability.ts --out=artifacts/ios-transcript-stability

test-web-transcript-stability: ## @internal web-transcript-stability in the isolated test container; measures frame-by-frame CLS and anchor drift
	@$(MAKE) --no-print-directory ensure-js-deps
	@bun scripts/qa/web-transcript-stability.ts --out=artifacts/web-transcript-stability

web-send-handoff: ## Replay a send against the web session page frame by frame; fail when the message blanks, doubles, remounts, changes shape or moves (ONLY=a,b SWEEP=1 OUT=dir)
	@$(MAKE) --no-print-directory ensure-js-deps
	@bun scripts/qa/web-send-handoff.ts $(if $(ONLY),--only=$(ONLY),) $(if $(SWEEP),--sweep,) $(if $(OUT),--out=$(OUT),)

test-web-send-handoff: ## @internal web-send-handoff's recorded orderings in CI; evidence lands in artifacts/web-send-handoff
	@$(MAKE) --no-print-directory ensure-js-deps
	@bun scripts/qa/web-send-handoff.ts --out=artifacts/web-send-handoff

web-history-scroll: ## Scroll a long web transcript up without clicking and leave and return to a session; fail when the row under the reader's eye moves more than 2 px on its own, the reader waits at the top, or the return lands off the reply (ONLY=a,b OUT=dir BROWSER=webkit REAL=dir of captured sessions)
	@$(MAKE) --no-print-directory ensure-js-deps
	@bun scripts/qa/web-history-scroll.ts $(if $(ONLY),--only=$(ONLY),) $(if $(OUT),--out=$(OUT),) $(if $(BROWSER),--browser=$(BROWSER),) $(if $(REAL),--real=$(REAL),)

test-web-history-scroll: ## @internal web-history-scroll in the isolated test container; evidence lands in artifacts/web-history-scroll
	@$(MAKE) --no-print-directory ensure-js-deps
	@bun scripts/qa/web-history-scroll.ts --out=artifacts/web-history-scroll

session-replay: ## Replay whole turns on the web session page and judge every frame: nothing vanishes, moves, doubles or piles up (ONLY=a,b FAULTS=none,late_rows|all TAPE=file STRIPS=1 REPORT=1 OUT=dir)
	@$(MAKE) --no-print-directory ensure-js-deps
	@bun scripts/qa/session-replay.ts $(if $(ONLY),--only=$(ONLY),) $(if $(FAULTS),--faults=$(FAULTS),) $(if $(TAPE),--tape=$(TAPE),) $(if $(STRIPS),--strips,) $(if $(REPORT),--report,) $(if $(OUT),--out=$(OUT),)

test-session-replay: ## @internal session-replay in CI: every generated tape plain, and the tapes in FAULT_TAPES with rows the host never serves, a host restart, a flood of rows between reads, a call that finishes after leaving the tail, a row above the reader changing height, a settle pass that stops serving held rows, a rebuild into a new render generation (rows in place, or every row moved), a waiting wake refused once the wake it follows lands, or a flood onto a one-row transcript; evidence lands in artifacts/session-replay
	@$(MAKE) --no-print-directory ensure-js-deps
	@# One browser at a time: three on a 4-CPU CI container starved frames.
	@bun scripts/qa/session-replay.ts --faults=none,never_served,restart,flood,evicted_call,reflow,settle_rewrite,rebuild,rebuild_moved,refused_wake,one_row_flood --jobs=1 --out=artifacts/session-replay

landing-screenshots: ## @internal Regenerate the landing showcase images (Timeline/Search/Session Detail) from the current UI with curated fixtures
	@./scripts/ui/landing-screenshots.sh

demo-render: ## @internal Render the ControlRoom hero demo (mp4 + poster) from committed real-PTY grid timelines
	@# video/ is its own Bun project (Remotion stays out of the root install).
	@cd video && bun install --frozen-lockfile && bun run render:control && bun run render:control-poster
	@# Strip the silent AAC track Remotion muxes in (halves the asset size).
	@ffmpeg -y -v error -i video/out/control-room.mp4 -c:v copy -an web/public/videos/control-room.mp4
	@cp video/out/control-poster.png web/public/images/landing/control-poster.png
	@node scripts/generate/generate-og-image.mjs
	@echo "Wedge demo, poster, and social card rendered into web/public"

qa-remote-scene: ## @internal Capture sampled remote-scene frames for independent visual review (FRONTEND_URL=... EVERY=6)
	@$(MAKE) ensure-playwright-browser
	@bun scripts/ui/remote-scene-qa.ts $(if $(EVERY),--every=$(EVERY),) $(if $(OUTPUT),--output=$(OUTPUT),) $(if $(SEED),--seed=$(SEED),)

qa-ui-workbench: ## @internal Capture fixture-backed timeline/session workbench screenshots
	@set -e; \
	RUN_DIR="artifacts/ui-capture/workbench-$$(date -u +%Y%m%dT%H%M%SZ)"; \
	echo "Output: $$RUN_DIR"; \
	$(MAKE) ui-capture PAGE=timeline SCENE=timeline-card-stress VIEWPORT=desktop NO_TRACE=1 OUTPUT=$$RUN_DIR/timeline-desktop; \
	$(MAKE) ui-capture PAGE=timeline SCENE=timeline-card-stress VIEWPORT=mobile NO_TRACE=1 OUTPUT=$$RUN_DIR/timeline-mobile; \
	$(MAKE) ui-capture PAGE=session-detail SCENE=session-detail-stress VIEWPORT=desktop NO_TRACE=1 OUTPUT=$$RUN_DIR/session-detail-desktop; \
	$(MAKE) ui-capture PAGE=session-detail SCENE=session-detail-stress VIEWPORT=mobile NO_TRACE=1 OUTPUT=$$RUN_DIR/session-detail-mobile; \
	bunx tsx scripts/ui/ui-workbench-report.ts $$RUN_DIR; \
	echo "Workbench bundle: $$RUN_DIR"

qa-ui-baseline: ## @internal Visual baseline check for app and public pages (Linux renders: run remotely, scripts/ops/remote.sh run make qa-ui-baseline)
	@$(MAKE) ensure-playwright-browser ensure-runtime-host-test-bins
	cd e2e && BACKEND_PORT=$(E2E_BACKEND_PORT) FRONTEND_PORT=$(E2E_FRONTEND_PORT) \
		bunx playwright test --project=visual-baseline tests/ui_baseline_app.spec.ts tests/ui_baseline_public.spec.ts

qa-ui-baseline-update: ## @internal Rewrite visual baselines for app, public, and mobile pages (remotely via scripts/ops/remote.sh, so they stay Linux renders)
	@$(MAKE) ensure-playwright-browser ensure-runtime-host-test-bins
	cd e2e && BACKEND_PORT=$(E2E_BACKEND_PORT) FRONTEND_PORT=$(E2E_FRONTEND_PORT) \
		bunx playwright test --project=visual-baseline --update-snapshots=all
	@# Copied under artifacts/ because an isolated run returns only artifacts. Remotely:
	@#   scripts/ops/remote.sh run 'make qa-ui-baseline-update && cp -r artifacts/test-isolation "$$REMOTE_OUT"/'
	@# then copy .../files/1/ui-baselines/* into e2e/tests/ and commit.
	@mkdir -p artifacts/ui-baselines && cd e2e/tests && tar -cf - ui_baseline_app.spec.ts-snapshots ui_baseline_public.spec.ts-snapshots mobile/ui_baseline_mobile.spec.ts-snapshots | tar -xf - -C ../../artifacts/ui-baselines

qa-ui-baseline-mobile: ## @internal Visual baseline check for mobile app pages (Linux renders: run via scripts/ops/remote.sh)
	@$(MAKE) ensure-playwright-browser ensure-runtime-host-test-bins
	cd e2e && BACKEND_PORT=$(E2E_BACKEND_PORT) FRONTEND_PORT=$(E2E_FRONTEND_PORT) \
		bunx playwright test --project=visual-baseline tests/mobile/ui_baseline_mobile.spec.ts

qa-visual-compare: ## @internal Compare current app screenshots against baselines; set SKIP_LLM=1 to skip LLM triage
	@$(MAKE) ensure-playwright-browser
	cd e2e && BACKEND_PORT=$(E2E_BACKEND_PORT) FRONTEND_PORT=$(E2E_FRONTEND_PORT) \
		bunx playwright test --project=chromium tests/visual_compare.spec.ts --workers=1

menubar-harness: ## macOS menu bar harness, dispatched to the wisp runner (MODE=test|render-fixtures|render-trust-states|smoke|xcuitest)
	@./scripts/qa/menubar-harness.sh $(or $(MODE),test)

qa-oss: ## Full OSS QA (prepared isolated workspace + onboarding)
	@./scripts/qa/qa-oss.sh $(ARGS)

onboarding-funnel: ## @internal Onboarding funnel from README contract
	@./scripts/ops/run-onboarding-funnel.sh

launch-gate-local: ## @internal Native installer and portable onboarding gate
	$(error launch-gate-local must be dispatched from outside an isolated child)

vibetest: ## @internal LLM-powered browser QA (advisory, needs GOOGLE_API_KEY)
	@./scripts/qa/run-vibetest.sh --agents $(or $(AGENTS),3)

# ---------------------------------------------------------------------------
# Internal helpers
# ---------------------------------------------------------------------------
ensure-js-deps: ## @internal Install JS deps if missing
	@if [ ! -f node_modules/@playwright/test/package.json ]; then bun install --frozen-lockfile; fi

ensure-playwright-browser: ## @internal Make Longhouse's private Playwright Chromium available (instant when installed; see scripts/playwright-store.mjs)
	@$(MAKE) ensure-js-deps
	@node scripts/playwright-store.mjs ensure chromium

endif # LONGHOUSE_TEST_DISPATCH

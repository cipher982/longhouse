#!/usr/bin/env bash
set -euo pipefail
# bash 5.2 reads `&` in a ${var//pattern/replacement} replacement as the matched text; xml_escape needs it literal.
# macOS bash 3.2 has no such option.
shopt -u patsub_replacement 2>/dev/null || true

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
TOOLS_DIR="$ROOT_DIR"
ROOT_DIR="${LONGHOUSE_DOGFOOD_SOURCE_ROOT:-$ROOT_DIR}"
SERVER_PROJECT="$ROOT_DIR/server"
DESKTOP_PACKAGE_PATH="$ROOT_DIR/desktop/LonghouseMenuBarHarness"
ARTIFACT_DIR="$ROOT_DIR/artifacts/dogfood-runtime"
LH="$HOME/.local/bin/longhouse"
LH_SERVER="$HOME/.local/bin/longhouse-server"
APP_IDENTITY=/Applications/Longhouse.app/Contents/Resources/build-identity.json
GH_REPO=cipher982/longhouse
CI_WORKFLOW=contract-first-ci.yml

COMMAND="${1:-}"
if [[ -n "${COMMAND}" ]]; then
  shift
fi
ARGS=("$@")

ENGINE_PROFILE="${LONGHOUSE_DOGFOOD_ENGINE_PROFILE:-ci}"
READY_TIMEOUT="${LONGHOUSE_DOGFOOD_READY_TIMEOUT_SECS:-120}"
CLAUDE_DIR="${CLAUDE_CONFIG_DIR:-$HOME/.claude}"
MENUBAR=1
SKIP_ENGINE=0
FORCE=0
FULL_HEALTH="${LONGHOUSE_DOGFOOD_FULL_HEALTH:-0}"
SWIFT_BUILD_DIR=""
BUILT_APP_BUNDLE=""
SHA_REQUEST=""
HERE=0
FORWARD_ARGS=()

# Unattended refresh (autorefresh on|off|status): a LaunchAgent (macOS) or a
# systemd user timer (Linux) runs `auto-run` every AUTO_INTERVAL_SECS from its
# own worktree of origin/main. Most runs cost one health GET: a run does more only
# when the host serves another commit, or every AUTO_LOOK_MINS to see whether main
# has a newer tested commit for the same host (scripts/ops/dogfood_target.py).
#   $AUTO_DIR/looked   "<served> <target>", rewritten or touched at every look
#   $AUTO_DIR/handled  the last target installed, or found to need no install
#   $AUTO_DIR/status   "<epoch> <ok|failed> <sha>" of the last install attempt
AUTO_DIR="${LONGHOUSE_DOGFOOD_AUTO_DIR:-$HOME/.longhouse/dogfood-autorefresh}"
AUTO_LABEL=ai.longhouse.dogfood-autorefresh
AUTO_PLIST="$HOME/Library/LaunchAgents/$AUTO_LABEL.plist"
AUTO_UNIT=longhouse-dogfood-autorefresh
AUTO_UNIT_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
AUTO_INTERVAL_SECS="${LONGHOUSE_DOGFOOD_AUTO_INTERVAL_SECS:-60}"
AUTO_RETRY_SECS="${LONGHOUSE_DOGFOOD_AUTO_RETRY_SECS:-7200}"
# CI takes longer than this, and each look can spend a request of the GitHub budget every agent shares.
AUTO_LOOK_MINS=5
AUTO_TOOLS=(git uv cargo bun curl python3 gh)
[[ "$(uname -s)" != "Darwin" ]] || AUTO_TOOLS+=(swift)

cleanup_dogfood_scratch() {
  if [[ -n "$SWIFT_BUILD_DIR" && -d "$SWIFT_BUILD_DIR" ]]; then
    rm -rf "$SWIFT_BUILD_DIR"
  fi
}

trap cleanup_dogfood_scratch EXIT

resolve_longhouse_home() {
  local provider_home="$1"
  if [[ -n "${LONGHOUSE_HOME:-}" ]]; then
    printf '%s\n' "$LONGHOUSE_HOME"
    return
  fi
  local basename
  basename="$(basename "$provider_home")"
  if [[ "$basename" == ".longhouse" ]]; then
    printf '%s\n' "$provider_home"
    return
  fi
  printf '%s\n' "$(dirname "$provider_home")/.longhouse"
}

usage() {
  cat <<'EOF'
Usage:
  scripts/dev/dogfood-runtime.sh refresh [--sha <rev>] [--force] [--here] [--no-menubar] [--skip-engine] [--claude-dir <path>]
  scripts/dev/dogfood-runtime.sh check [--claude-dir <path>]
  scripts/dev/dogfood-runtime.sh autorefresh on|off|status

Purpose:
  Refresh installs the real local Longhouse runtime from one exact commit: the
  newest main commit that passed CI and has the same server as the one this
  machine's Runtime Host serves (/api/health build.commit), unless
  --sha names another. An explicit SHA needs green CI. Refresh skips an
  installed commit. Use --force to override both checks. It builds from a disposable worktree
  of that commit under /tmp/agents, removed on exit, under the machine-wide
  heavy-build lock, reusing the primary checkout's Cargo target. --here builds
  this working tree as it is instead (uncommitted edits included).
  The refresh runs detached and kept awake, so a dropped SSH session, a closed
  terminal or Ctrl-C stops only the log you are following; it ends by waiting
  (LONGHOUSE_DOGFOOD_READY_TIMEOUT_SECS, default 120) for the new Machine Agent
  to connect and get a heartbeat verdict before it prints the readiness summary.
  Check shows the installed runtime state and local health.
  Autorefresh on installs a LaunchAgent (macOS) or a systemd user timer (Linux)
  that refreshes this machine by itself: every minute it reads the commit the
  Runtime Host serves, and every 5 minutes it also looks for a newer tested
  commit with that same server, such as an engine-only fix. It runs the refresh
  script from origin/main. It skips builds on battery and when the
  installed commit already covers the local build inputs. It retries a
  failed commit once per 2 h. Each attempt is logged to $AUTO_DIR/autorefresh.log and its
  outcome to $AUTO_DIR/status. Off removes the timer or LaunchAgent.

Notes:
  - DMG/drag-install is release transport only. Daily dogfooding should use this script.
  - Engine builds use LONGHOUSE_DOGFOOD_ENGINE_PROFILE=ci by default. Set it to release to force the slower release-LTO profile.
  - Set LONGHOUSE_DOGFOOD_FULL_HEALTH=1 to also print the full human local-health report.
  - To point this Mac at another Runtime Host, run `longhouse auth --url <url>` first.
EOF
}

log() {
  printf '%s\n' "$*"
}

fail() {
  printf 'ERROR: %s\n' "$*" >&2
  exit 1
}

require_cmd() {
  command -v "$1" >/dev/null 2>&1 || fail "Missing required command: $1"
}

current_version() {
  python3 - "$SERVER_PROJECT/pyproject.toml" <<'PY'
import sys
import tomllib
from pathlib import Path

payload = tomllib.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))
print(payload["project"]["version"])
PY
}

resolve_url() {
  local state_path="$LONGHOUSE_HOME/machine/state.json" url=""
  [[ -f "$state_path" ]] && url="$(python3 -c 'import json, sys; print((json.load(open(sys.argv[1])).get("runtime_url") or "").strip())' "$state_path")"
  [[ -n "$url" ]] || fail "No canonical machine state found at $state_path. Run longhouse auth --url <runtime-url> once."
  printf '%s\n' "$url"
}

install_engine_from_source() {
  require_cmd cargo
  mkdir -p "$HOME/.local/bin"

  case "$ENGINE_PROFILE" in
    ci|release) ;;
    *) fail "Unsupported LONGHOUSE_DOGFOOD_ENGINE_PROFILE=$ENGINE_PROFILE (expected ci or release)" ;;
  esac

  local engine_binary
  local facade_binary

  log "==> Building Rust engine ($ENGINE_PROFILE profile)"
  # build-identity.json must be regenerated for the current HEAD before
  # cargo runs, otherwise engine/build.rs reads a stale identity and the
  # resulting binary reports the previous commit's SHA. See "BUILD DRIFT"
  # in the menu bar if this is wrong.
  python3 "$ROOT_DIR/scripts/build/generate_build_identity.py"
  python3 "$ROOT_DIR/scripts/build/cargo.py" exec -- build \
    --manifest-path "$ROOT_DIR/engine/Cargo.toml" \
    --profile "$ENGINE_PROFILE" --bin longhouse --bin longhouse-engine
  engine_binary="$(python3 "$ROOT_DIR/scripts/build/cargo.py" artifact --profile "$ENGINE_PROFILE" --bin longhouse-engine)"
  facade_binary="$(python3 "$ROOT_DIR/scripts/build/cargo.py" artifact --profile "$ENGINE_PROFILE" --bin longhouse)"

  if [[ "$(uname -s)" == "Darwin" ]] && command -v codesign >/dev/null 2>&1; then
    log "==> Ad-hoc signing engine"
    codesign -s - "$facade_binary" "$engine_binary" >/dev/null
  fi

  rm -f "$LH" "$HOME/.local/bin/longhouse-engine"
  install -m 755 "$facade_binary" "$LH"
  install -m 755 "$engine_binary" "$HOME/.local/bin/longhouse-engine"
  "$LH" verify-pair >/dev/null
  log "Native pair ready: $("$LH" build-identity)"
}

install_server_cli_from_source() (
  # Build the same archive as the release, with shared Cargo artifacts across
  # exact checkouts. The Runtime Host workspace has its own SQLite flags.
  local target="${LONGHOUSE_CARGO_TARGET_OWNER:-$ROOT_DIR}/.build/dogfood-runtime-target"
  local normalizer version
  cd "$ROOT_DIR"
  python3 scripts/build/generate_build_identity.py
  ensure_frontend_dist
  python3 scripts/build/cargo.py exec -- build --locked --manifest-path engine/Cargo.toml \
    --profile "$ENGINE_PROFILE" --bin longhouse-normalizer
  normalizer="$(python3 scripts/build/cargo.py artifact --profile "$ENGINE_PROFILE" --bin longhouse-normalizer)"
  (cd runtime-host && CARGO_TARGET_DIR="$target" cargo build --locked --profile "$ENGINE_PROFILE" \
    -p longhouse-runtime --features local-embedder --bin longhouse-server)
  version="$(git rev-parse --short=12 HEAD)"
  mkdir -p "$HOME/.local/share/longhouse/runtime"
  stage="$(mktemp -d "$HOME/.local/share/longhouse/runtime/stage.XXXXXXXX")"
  trap 'rm -rf "$stage"' EXIT
  bash scripts/release/package-runtime-host.sh --target local --server "$target/$ENGINE_PROFILE/longhouse-server" \
    --normalizer "$normalizer" --web-dist web/dist --output "$stage/runtime.tar.gz"
  export LONGHOUSE_TELEMETRY=0
  source "$TOOLS_DIR/scripts/install.sh"
  publish_runtime_archive "$stage/runtime.tar.gz" "$version" "$stage"
)

ensure_frontend_dist() {
  local dist_index="$ROOT_DIR/web/dist/index.html"
  local needs_build=0
  local reason="missing"

  if [[ -f "$dist_index" ]]; then
    reason="stale"
    needs_build=0
    if find \
      "$ROOT_DIR/web/src" \
      "$ROOT_DIR/web/public" \
      "$ROOT_DIR/web/index.html" \
      "$ROOT_DIR/web/package.json" \
      "$ROOT_DIR/web/vite.config.ts" \
      "$ROOT_DIR/bun.lock" \
      -newer "$dist_index" -print -quit | grep -q .; then
      needs_build=1
    fi
  else
    needs_build=1
  fi

  if (( needs_build == 0 )); then
    log "==> Reusing existing frontend dist"
    return
  fi

  require_cmd bun
  log "==> Building frontend dist for Runtime Host ($reason)"
  (
    cd "$ROOT_DIR"
    bun install --frozen-lockfile --silent
    cd "$ROOT_DIR/web"
    bun run build >/dev/null
  )
}

build_desktop_app_bundle() {
  require_cmd swift
  mkdir -p "$ARTIFACT_DIR"

  local scratch_path="$1"
  local bundle_version
  local menubar_binary
  bundle_version="$(current_version)"

  printf '==> Building Longhouse.app from current source\n' >&2
  menubar_binary="$("$ROOT_DIR/scripts/build/resolve-swift-product-path.sh" \
    --package-path "$DESKTOP_PACKAGE_PATH" \
    --product LonghouseMenuBarHarnessMenuBar \
    --configuration release \
    --scratch-path "$scratch_path")"

  # The bundled build identity is how the next refresh knows the app already runs this commit.
  "$ROOT_DIR/scripts/release/macos-package-app.sh" \
    --binary "$menubar_binary" \
    --engine "$HOME/.local/bin/longhouse-engine" \
    --app-name Longhouse \
    --exec-name Longhouse \
    --bundle-id ai.longhouse.app \
    --version "${bundle_version}-local" \
    --short-version "${bundle_version}-local" \
    --output-dir "$ARTIFACT_DIR" \
    --icon-png "$ROOT_DIR/web/public/favicon-512.png" \
    --build-identity "$ROOT_DIR/.build/build-identity.json" \
    --lsuielement true >/dev/null

  BUILT_APP_BUNDLE="$ARTIFACT_DIR/Longhouse.app"
  # Seal the final bundle, including its reader and resources, before replacing the installed app.
  "$ROOT_DIR/scripts/release/macos-sign-app.sh" --app "$BUILT_APP_BUNDLE" --identity - --mode adhoc
}

print_runtime_readiness_summary() {
  local snapshot_path="$1"
  python3 - "$snapshot_path" <<'PY'
import json
import sys
from pathlib import Path

snapshot = json.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))
launch = snapshot.get("launch_readiness") or {}
control = snapshot.get("control_channel") or {}

def render_list(value):
    items = [str(item) for item in list(value or []) if str(item).strip()]
    return ", ".join(items) if items else "-"

print("==> Runtime readiness summary")
print(f"  launch_readiness.state: {launch.get('state') or '-'}")
print(f"  control_channel_status: {control.get('status') or '-'}")
print(f"  console_blocked_by: {control.get('console_blocked_by') or '-'}")
print(f"  console_ready_providers: {render_list(control.get('console_ready_providers'))}")
print(f"  launch_readiness.reasons: {render_list(launch.get('reasons'))}")
print(f"  launch_readiness.warnings: {render_list(launch.get('warnings'))}")
# Whether the Runtime Host applied this machine's evidence. A 204 heartbeat
# with refused evidence looks healthy everywhere else (2026-11-17).
heartbeat = snapshot.get("heartbeat_transport") or {}
evidence = heartbeat.get("evidence_state") or "-"
refusal = heartbeat.get("evidence_refusal_summary")
print(f"  heartbeat.evidence_state: {evidence}" + (f" ({refusal})" if refusal else ""))
PY
}

# Exit 0 once a local-health snapshot shows the control channel connected and a
# heartbeat verdict (applied, partial or rejected): the Machine Agent has reported.
machine_agent_reported() {
  python3 - "$1" 2>/dev/null <<'PY'
import json
import sys

snapshot = json.load(open(sys.argv[1], encoding="utf-8"))
connected = (snapshot.get("control_channel") or {}).get("status") == "connected"
verdict = (snapshot.get("heartbeat_transport") or {}).get("evidence_state") not in (None, "", "unknown")
sys.exit(0 if connected and verdict else 1)
PY
}

# `machine repair` returns once the restarted agent writes fresh local status; the
# control channel and the first heartbeat verdict come later. Summarizing at that
# point printed disconnected/unknown after good refreshes (2026-11-28).
wait_for_machine_agent() {
  local snapshot deadline=$((SECONDS + READY_TIMEOUT))
  snapshot="$(mktemp -t longhouse-dogfood-ready.XXXXXX)"
  log "==> Waiting up to ${READY_TIMEOUT}s for the new Machine Agent to connect and report"
  until "$LH" local-health --json >"$snapshot" 2>/dev/null && machine_agent_reported "$snapshot"; do
    if (( SECONDS >= deadline )); then
      log "WARN: the Machine Agent did not connect and report within ${READY_TIMEOUT}s; the summary below is its current state."
      break
    fi
    sleep 2
  done
  rm -f "$snapshot"
}

run_check() {
  local snapshot_file=""
  log "==> Installed runtime status"
  [[ "$(uname -s)" != "Darwin" ]] || auto_status
  if command -v longhouse >/dev/null 2>&1; then
    log "CLI: $(command -v longhouse) ($(longhouse build-identity))"
  else
    log "CLI: not found on PATH"
  fi
  snapshot_file="$(mktemp -t longhouse-dogfood-health.XXXXXX)"
  if "$LH" local-health --json >"$snapshot_file"; then
    print_runtime_readiness_summary "$snapshot_file"
    if [[ "$FULL_HEALTH" == "1" || "$FULL_HEALTH" == "true" || "$FULL_HEALTH" == "yes" ]]; then
      log ""
      log "==> Local health"
      "$LH" local-health
    fi
  else
    log "WARN: local-health --json failed; falling back to human local-health output"
    log ""
    log "==> Local health"
    "$LH" local-health
  fi
  rm -f "$snapshot_file"
}

# Prints the first installed piece that does not run commit $1, or nothing. With
# "app" it also reads Longhouse.app's bundled identity, which only apps built by
# this script since 2026-11-28 carry, so the post-install check leaves it out.
installed_mismatch() {
  local sha="$1" short="${1:0:8}" got
  if (( SKIP_ENGINE == 0 )); then
    got="$("$LH" build-identity 2>/dev/null || true)"
    [[ "$got" == *"+$short"* ]] || { echo "Installed longhouse reports '$got', not $short."; return; }
  fi
  got="$("$LH_SERVER" version --json 2>/dev/null | python3 -c 'import json,sys; print(json.load(sys.stdin)["build"]["commit"])' 2>/dev/null || true)"
  [[ "$got" == "$sha" ]] || { echo "Installed longhouse-server reports '$got', not $short."; return; }
  if [[ "${2:-}" == app && "$(uname -s)" == "Darwin" ]] && (( MENUBAR == 1 )); then
    got="$(python3 -c 'import json, sys; print(json.load(open(sys.argv[1]))["commit"])' "$APP_IDENTITY" 2>/dev/null || true)"
    [[ "$got" == "$sha" ]] || echo "Longhouse.app reports '${got:-no build identity}', not $short."
  fi
  return 0
}

# The commit the Runtime Host serves. Release may deploy it before its CI finishes.
served_commit() {
  curl -fsS -m 15 "$1/api/health" 2>/dev/null \
    | python3 -c 'import json, sys; print(((json.load(sys.stdin).get("build") or {}).get("commit") or "").strip())' 2>/dev/null
}

# follow_target SERVED [CURRENT]: the commit this machine should run (scripts/ops/dogfood_target.py).
follow_target() {
  python3 "$TOOLS_DIR/scripts/ops/dogfood_target.py" --served "$1" --current "${2:-}" || printf '%s\n' "${2:-$1}"
}

ci_verdict() {
  gh run list -R "$GH_REPO" --workflow "$CI_WORKFLOW" --commit "$1" --json status,conclusion \
    -q '[.[] | if (.conclusion // "") == "" then .status else .conclusion end] | if index("success") then "success" else (first // "no CI run") end' \
    2>/dev/null || echo "unknown (gh run list failed)"
}

run_refresh_exact() {
  # shellcheck source=../lib/exact-checkout.sh
  . "$ROOT_DIR/scripts/lib/exact-checkout.sh"
  # shellcheck source=../lib/heavy-build-lock.sh
  . "$ROOT_DIR/scripts/lib/heavy-build-lock.sh"
  local rev="$SHA_REQUEST" served sha verdict url common owner mismatch status=0
  git -C "$ROOT_DIR" fetch --quiet origin main || log "WARN: could not fetch origin main"
  if [[ -z "$rev" ]]; then
    url="$(resolve_url)"
    served="$(served_commit "$url")" || true
    [[ -n "$served" ]] || fail "Could not read the build commit from $url/api/health. Pass --sha <rev>."
    rev="$(follow_target "$served")"
    log "==> $url serves ${served:0:10}; the newest tested commit with that server is ${rev:0:10} (origin/main is $(git -C "$ROOT_DIR" rev-parse --short=10 origin/main))"
  fi
  sha="$(git -C "$ROOT_DIR" rev-parse --verify --quiet "${rev}^{commit}")" || fail "$rev is not a commit in $ROOT_DIR (fetch it first)."
  if [[ -n "$SHA_REQUEST" ]] && (( FORCE == 0 )); then
    verdict="$(ci_verdict "$sha")"
    [[ "$verdict" == success ]] || fail "CI for ${sha:0:10} is '$verdict', not success. Pick a green commit, or pass --force (FORCE=1) to install it anyway."
  fi
  if (( FORCE == 0 )) && [[ -z "$(installed_mismatch "$sha" app)" ]]; then
    log "==> This machine already runs ${sha:0:8}; nothing to install (--force reinstalls)"
    run_check
    return
  fi
  trap 'cleanup_dogfood_scratch; lh_exact_checkout_cleanup' EXIT
  lh_exact_checkout "$ROOT_DIR" dogfood-refresh "$sha" || fail "Cannot check out $sha."
  # Build into the clone's primary checkout's Cargo target (scripts/build/cargo.py
  # LONGHOUSE_CARGO_TARGET_OWNER): one warm build output, not a cold one per refresh.
  common="$(git -C "$ROOT_DIR" rev-parse --path-format=absolute --git-common-dir)"
  owner="$ROOT_DIR"
  [[ "$(basename "$common")" != ".git" ]] || owner="$(dirname "$common")"
  log "==> Refreshing this machine from ${LH_EXACT_SHA} ($rev) in $LH_EXACT_CHECKOUT"
  (
    cd "$LH_EXACT_CHECKOUT"
    LONGHOUSE_DOGFOOD_CHECKOUT=1 LONGHOUSE_DOGFOOD_SOURCE_ROOT="$LH_EXACT_CHECKOUT" LONGHOUSE_CARGO_TARGET_OWNER="$owner" \
      lh_run_heavy bash "$TOOLS_DIR/scripts/dev/dogfood-runtime.sh" refresh ${FORWARD_ARGS[@]+"${FORWARD_ARGS[@]}"}
  ) || status=$?
  (( status == 0 )) || exit "$status"
  mismatch="$(installed_mismatch "$sha")"
  [[ -z "$mismatch" ]] || fail "$mismatch"
  (( SKIP_ENGINE == 1 )) || log "Installed exactly ${sha:0:8}: $("$LH" build-identity)"
  log "longhouse-server exactly ${sha:0:8}: $("$LH_SERVER" version)"
}

reload_launch_agent() {
  local domain="$1" label="$2" plist="$3" delay status error
  # bootout can return while launchd still holds the old label. During
  # that window bootstrap fails with EIO (5). Unload only once.
  if launchctl bootout "$domain/$label" 2>/dev/null; then
    for delay in 0.1 0.2 0.4 0.8 1.6; do
      error="$(launchctl bootstrap "$domain" "$plist" 2>&1)" && return 0
      status=$?
      if [[ "$status" != 5 ]]; then
        printf '%s\n' "$error" >&2
        return "$status"
      fi
      sleep "$delay"
    done
  fi
  launchctl bootstrap "$domain" "$plist"
}

install_desktop_agent() {
  local label=ai.longhouse.app domain="gui/$(id -u)" plist="$HOME/Library/LaunchAgents/ai.longhouse.app.plist"
  log "==> Reinstalling Longhouse.app launch agent"
  python3 - "$plist" "$LH" "$1" "$CLAUDE_DIR" <<'PYTHON'
import plistlib, sys
from pathlib import Path

path, cli, url, claude = sys.argv[1:]
dest = Path(path)
dest.parent.mkdir(parents=True, exist_ok=True)
settings = plistlib.loads(dest.read_bytes()) if dest.is_file() else {}
settings.update(
    Label="ai.longhouse.app", RunAtLoad=True, KeepAlive={"SuccessfulExit": False}, ProcessType="Interactive",
    ProgramArguments=["/Applications/Longhouse.app/Contents/MacOS/Longhouse", "--live",
                      "--health-exec", cli, "--health-arg", "local-health", "--health-arg", "--json", "--ui-url", url],
)
settings.setdefault("EnvironmentVariables", {})["CLAUDE_CONFIG_DIR"] = claude
tmp = dest.with_suffix(".plist.new")
tmp.write_bytes(plistlib.dumps(settings))
tmp.replace(dest)
PYTHON
  reload_launch_agent "$domain" "$label" "$plist"
}

run_refresh() {
  local url
  local app_bundle=""

  require_cmd python3
  url="$(resolve_url)"

  if (( SKIP_ENGINE == 0 )); then
    install_engine_from_source
  else
    log "==> Skipping engine rebuild"
  fi
  install_server_cli_from_source

  if [[ "$(uname -s)" == "Darwin" ]] && (( MENUBAR == 1 )); then
    SWIFT_BUILD_DIR="$(mktemp -d -t longhouse-dogfood-swift.XXXXXX)"
    build_desktop_app_bundle "$SWIFT_BUILD_DIR"
    app_bundle="$BUILT_APP_BUNDLE"
  fi

  log "==> Refreshing installed local runtime from repo source"
  log "URL: $url"

  if [[ -n "$app_bundle" ]]; then
    log "==> Installing Longhouse.app"
    rm -rf /Applications/Longhouse.app
    ditto "$app_bundle" /Applications/Longhouse.app

    install_desktop_agent "$url"
  fi
  "$LH" machine repair --repair-service --json >/dev/null
  wait_for_machine_agent

  run_check
}

on_ac_power() {
  if [[ "$(uname -s)" == "Darwin" ]]; then
    pmset -g batt 2>/dev/null | grep -q "AC Power"
    return
  fi
  # Linux: only a battery that reports Discharging means "on battery"; a
  # desktop or server has none.
  local status
  for status in /sys/class/power_supply/*/status; do
    [[ -r "$status" ]] || continue
    [[ "$(cat "$status" 2>/dev/null)" != Discharging ]] || return 1
  done
  return 0
}

# auto_should_try SHA NOW: 0 unless the last unattended refresh of SHA failed
# less than AUTO_RETRY_SECS ago. $AUTO_DIR/status is "<epoch> <ok|failed> <sha>".
auto_should_try() {
  local sha="$1" now="$2" at="" outcome="" last=""
  [[ -f "$AUTO_DIR/status" ]] || return 0
  read -r at outcome last <"$AUTO_DIR/status" || true
  [[ "$outcome" == failed && "$last" == "$sha" && "$at" =~ ^[0-9]+$ ]] || return 0
  (( now - at >= AUTO_RETRY_SECS ))
}

# Keep the LaunchAgent's log bounded: past 5 MB keep its last 1 MB. launchd
# appends (O_APPEND), so rewriting the file in place is safe.
auto_trim_log() {
  local path="$AUTO_DIR/autorefresh.log" tail_file
  [[ -f "$path" ]] || return 0
  (( $(wc -c <"$path") > 5242880 )) || return 0
  tail_file="$(mktemp "$AUTO_DIR/log.XXXXXX")"
  tail -c 1048576 "$path" >"$tail_file" && cat "$tail_file" >"$path"
  rm -f "$tail_file"
}

# Return 0 if the installed engine already covers this commit's local build inputs.
# The binaries keep reporting their own commit. The timer records the new one in handled.
auto_nothing_ships() {
  local sha="$1" installed
  installed="$("$LH" build-identity 2>/dev/null | sed -n 's/.*+\([0-9a-f]\{8,\}\).*/\1/p' | head -1)"
  [[ -n "$installed" ]] || return 1
  installed="$(git -C "$ROOT_DIR" rev-parse --verify --quiet "${installed}^{commit}")" || return 1
  # A failed refresh can leave a new engine beside a missing or stale server.
  [[ -z "$(installed_mismatch "$installed" app)" ]] || return 1
  git -C "$ROOT_DIR" merge-base --is-ancestor "$installed" "$sha" 2>/dev/null || return 1
  python3 - "$ROOT_DIR" "$installed" "$sha" <<'PY'
import sys
from pathlib import Path
root, base, head = sys.argv[1:]
sys.path.insert(0, str(Path(root) / "scripts" / "ops"))
import cut_release
# Local refresh builds the engine, Runtime Host and app. The release workflow alone
# builds the standalone runtime daemons and publishes the installer.
changes = cut_release.shipped_changes(base, head, Path(root))
sys.exit(any(cut_release.is_refresh_input(path) for path in changes))
PY
}

run_auto() {
  local url served sha now rc=0 stamp last_served="" current=""
  mkdir -p "$AUTO_DIR"
  auto_trim_log
  auto_write_bootstrap
  stamp="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
  if ! on_ac_power; then
    log "$stamp on battery; not building"
    [[ ! -f "$AUTO_DIR/looked" ]] || touch "$AUTO_DIR/looked"
    return 0
  fi
  url="$(resolve_url)"
  served="$(served_commit "$url")" || true
  [[ -n "$served" ]] || fail "$stamp could not read the build commit from $url/api/health"
  [[ ! -f "$AUTO_DIR/looked" ]] || read -r last_served current <"$AUTO_DIR/looked" || true
  [[ "$last_served" == "$served" ]] || current=""
  sha="$(follow_target "$served" "$current")"
  printf '%s %s\n' "$served" "$sha" >"$AUTO_DIR/looked"
  # Act only when the target moves, so a commit someone installed by hand stays until then.
  [[ ! -f "$AUTO_DIR/handled" || "$(cat "$AUTO_DIR/handled")" != "$sha" ]] || return 0
  if [[ -z "$(installed_mismatch "$sha" app)" ]] || auto_nothing_ships "$sha"; then
    printf '%s\n' "$sha" >"$AUTO_DIR/handled"
    return 0
  fi
  now="$(date +%s)"
  if ! auto_should_try "$sha" "$now"; then
    log "$stamp ${sha:0:10} failed less than $((AUTO_RETRY_SECS / 60)) min ago; waiting"
    return 0
  fi
  log "$stamp $url serves ${served:0:10}; refreshing to ${sha:0:10}"
  # --force skips the CI check: the target passed it, or is the served commit, which is followed whatever CI says.
  local awake=()
  ! command -v caffeinate >/dev/null 2>&1 || awake=(caffeinate -is)
  LONGHOUSE_DOGFOOD_DETACHED=1 ${awake[@]+"${awake[@]}"} bash "$ROOT_DIR/scripts/dev/dogfood-runtime.sh" refresh --sha "$sha" --force \
    ${FORWARD_ARGS[@]+"${FORWARD_ARGS[@]}"} </dev/null || rc=$?
  if (( rc == 0 )); then
    printf '%s ok %s\n' "$(date +%s)" "$sha" >"$AUTO_DIR/status"
    printf '%s\n' "$sha" >"$AUTO_DIR/handled"
  else
    printf '%s failed %s\n' "$(date +%s)" "$sha" >"$AUTO_DIR/status"
    log "$(date -u +%Y-%m-%dT%H:%M:%SZ) refresh to ${sha:0:10} failed ($rc)"
  fi
  return "$rc"
}

xml_escape() {
  local value="$1"
  value="${value//&/&amp;}"; value="${value//</&lt;}"; value="${value//>/&gt;}"
  printf '%s' "$value"
}

# What the LaunchAgent or timer runs: a fresh origin/main worktree each run, so
# the script that runs is never the primary checkout's, which may be days behind
# or mid-edit.
# Health first: a tick that finds the commit it last looked at, less than AUTO_LOOK_MINS ago, costs one GET and no git.
auto_bootstrap() {
  local root="$1"
  printf '%s' "set -eu
root=$(printf %q "$root"); wt=$(printf %q "$AUTO_DIR/checkout"); looked=$(printf %q "$AUTO_DIR/looked")
state=$(printf %q "${LONGHOUSE_HOME:-$HOME/.longhouse}/machine/state.json")
url=\$(python3 -c 'import json,sys; print((json.load(open(sys.argv[1])).get(\"runtime_url\") or \"\").strip())' \"\$state\" 2>/dev/null || true)
if [ -n \"\$url\" ] && [ -n \"\$(find \"\$looked\" -mmin -$AUTO_LOOK_MINS 2>/dev/null)\" ]; then
  served=\$(curl -fsS -m 15 \"\$url/api/health\" 2>/dev/null | python3 -c 'import json,sys; print(((json.load(sys.stdin).get(\"build\") or {}).get(\"commit\") or \"\").strip())' 2>/dev/null || true)
  [ -z \"\$served\" ] || [ \"\$served\" != \"\$(cut -d' ' -f1 \"\$looked\")\" ] || exit 0
fi
git -C \"\$root\" fetch --quiet origin main
[ -e \"\$wt/.git\" ] || git -C \"\$root\" worktree add --quiet --detach \"\$wt\" origin/main
git -C \"\$wt\" checkout --quiet --detach --force origin/main
exec /bin/bash \"\$wt/scripts/dev/dogfood-runtime.sh\" auto-run"
}

# The bootstrap lives in a file, so launchd and systemd read none of its $ or quotes and every auto-run can bring it
# up to date with main. It names the primary checkout: the worktree this runs from may not last.
auto_write_bootstrap() {
  local root
  root="$(dirname "$(git -C "$ROOT_DIR" rev-parse --path-format=absolute --git-common-dir)")"
  auto_bootstrap "$root" >"$AUTO_DIR/bootstrap.sh.new"
  mv "$AUTO_DIR/bootstrap.sh.new" "$AUTO_DIR/bootstrap.sh"
}

auto_plist() {
  local path="$1"
  cat <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$AUTO_LABEL</string>
  <key>ProgramArguments</key>
  <array>
    <string>/bin/bash</string>
    <string>$(xml_escape "$AUTO_DIR/bootstrap.sh")</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict><key>PATH</key><string>$(xml_escape "$path")</string></dict>
  <key>StartInterval</key><integer>$AUTO_INTERVAL_SECS</integer>
  <key>RunAtLoad</key><true/>
  <key>ProcessType</key><string>Background</string>
  <key>StandardOutPath</key><string>$(xml_escape "$AUTO_DIR/autorefresh.log")</string>
  <key>StandardErrorPath</key><string>$(xml_escape "$AUTO_DIR/autorefresh.log")</string>
</dict>
</plist>
PLIST
}

auto_systemd_units() {
  local path="$1"
  [[ "$path$AUTO_DIR" != *"%"* && "$path" != *"'"* ]] \
    || fail "PATH or $AUTO_DIR holds a quote or %, which a systemd unit cannot carry"
  cat >"$AUTO_UNIT_DIR/$AUTO_UNIT.service" <<UNIT
[Unit]
Description=Run the newest tested Longhouse commit for this machine's Runtime Host (dogfood autorefresh)

[Service]
Type=oneshot
Environment='PATH=$path'
ExecStart=/bin/bash $AUTO_DIR/bootstrap.sh
StandardOutput=append:$AUTO_DIR/autorefresh.log
StandardError=append:$AUTO_DIR/autorefresh.log
UNIT
  cat >"$AUTO_UNIT_DIR/$AUTO_UNIT.timer" <<UNIT
[Unit]
Description=Run $AUTO_UNIT every $AUTO_INTERVAL_SECS s

[Timer]
OnBootSec=60
OnUnitInactiveSec=$AUTO_INTERVAL_SECS
AccuracySec=5

[Install]
WantedBy=timers.target
UNIT
}

run_autorefresh_systemd() {
  local action="$1" tool missing=()
  case "$action" in
    on)
      for tool in "${AUTO_TOOLS[@]}"; do command -v "$tool" >/dev/null 2>&1 || missing+=("$tool"); done
      (( ${#missing[@]} == 0 )) || fail "Not on PATH, and the timer copies this PATH: ${missing[*]}. Run from a login shell."
      resolve_url >/dev/null
      mkdir -p "$AUTO_DIR" "$AUTO_UNIT_DIR"
      auto_write_bootstrap
      auto_systemd_units "$PATH"
      systemctl --user daemon-reload
      systemctl --user enable --now "$AUTO_UNIT.timer" >/dev/null
      log "==> Autorefresh on: every $AUTO_INTERVAL_SECS s ($AUTO_UNIT_DIR/$AUTO_UNIT.timer). Log: $AUTO_DIR/autorefresh.log"
      ;;
    off)
      systemctl --user disable --now "$AUTO_UNIT.timer" >/dev/null 2>&1 || true
      rm -f "$AUTO_UNIT_DIR/$AUTO_UNIT.service" "$AUTO_UNIT_DIR/$AUTO_UNIT.timer"
      systemctl --user daemon-reload
      log "==> Autorefresh off"
      ;;
    status)
      auto_status
      ;;
    *)
      fail "Usage: autorefresh on|off|status"
      ;;
  esac
}

run_autorefresh() {
  local action="${ARGS[0]:-status}" tool missing=() domain="gui/$(id -u)"
  if [[ "$(uname -s)" != "Darwin" ]]; then
    command -v systemctl >/dev/null 2>&1 || fail "autorefresh needs launchd (macOS) or systemd --user (Linux)"
    run_autorefresh_systemd "$action"
    return
  fi
  case "$action" in
    on)
      for tool in "${AUTO_TOOLS[@]}"; do command -v "$tool" >/dev/null 2>&1 || missing+=("$tool"); done
      (( ${#missing[@]} == 0 )) || fail "Not on PATH, and the LaunchAgent copies this PATH: ${missing[*]}. Run from a login shell."
      resolve_url >/dev/null
      mkdir -p "$AUTO_DIR" "$(dirname "$AUTO_PLIST")"
      auto_write_bootstrap
      auto_plist "$PATH" >"$AUTO_PLIST"
      plutil -lint -s "$AUTO_PLIST" || fail "Generated an invalid plist: $AUTO_PLIST"
      reload_launch_agent "$domain" "$AUTO_LABEL" "$AUTO_PLIST"
      log "==> Autorefresh on: every $((AUTO_INTERVAL_SECS / 60)) min ($AUTO_PLIST). Log: $AUTO_DIR/autorefresh.log"
      ;;
    off)
      launchctl bootout "$domain/$AUTO_LABEL" 2>/dev/null || true
      rm -f "$AUTO_PLIST"
      log "==> Autorefresh off"
      ;;
    status)
      auto_status
      ;;
    *)
      fail "Usage: autorefresh on|off|status"
      ;;
  esac
}

auto_status() {
  local at="" outcome="" sha="" handled="" served="" active=0
  local date_flag=-d
  if [[ "$(uname -s)" == "Darwin" ]]; then
    date_flag=-r
    if [[ -f "$AUTO_PLIST" ]]; then
      if launchctl print "gui/$(id -u)/$AUTO_LABEL" >/dev/null 2>&1; then
        active=1
      else
        log "autorefresh: plist present but not loaded ($AUTO_PLIST)"
      fi
    fi
  elif systemctl --user is-active --quiet "$AUTO_UNIT.timer" 2>/dev/null; then
    active=1
  fi
  if (( active )); then
    log "autorefresh: on, every $AUTO_INTERVAL_SECS s"
    on_ac_power || log "autorefresh paused on battery"
  else
    log "autorefresh: off (make dogfood-autorefresh turns it on)"
  fi
  if [[ -f "$AUTO_DIR/looked" ]] && read -r served sha <"$AUTO_DIR/looked"; then
    log "autorefresh follows: ${sha:0:10} (the server runs ${served:0:10})"
  fi
  if [[ -f "$AUTO_DIR/handled" ]] && read -r handled <"$AUTO_DIR/handled"; then
    log "autorefresh last handled: ${handled:0:10} (includes skipped builds)"
  fi
  if [[ -f "$AUTO_DIR/status" ]] && read -r at outcome sha <"$AUTO_DIR/status"; then
    [[ "$date_flag" != -d ]] || at="@$at"
    log "autorefresh last attempt: $outcome ${sha:0:10} at $(date "$date_flag" "$at" '+%Y-%m-%d %H:%M %Z' 2>/dev/null || echo "$at")"
  fi
}

# Replacing the runtime must not stop halfway because the SSH session dropped, the
# terminal closed or the Mac slept: run the refresh in the background, immune to
# hangup and Ctrl-C, kept awake by caffeinate, and follow its log. The exit code
# is the refresh's.
run_detached() {
  local log_path pid rc=0 awake=()
  ! command -v caffeinate >/dev/null 2>&1 || awake=(caffeinate -is)
  log_path="$(mktemp "${TMPDIR:-/tmp}/longhouse-dogfood-refresh.XXXXXX")"
  LONGHOUSE_DOGFOOD_DETACHED=1 nohup ${awake[@]+"${awake[@]}"} bash "$ROOT_DIR/scripts/dev/dogfood-runtime.sh" refresh \
    ${ARGS[@]+"${ARGS[@]}"} >"$log_path" 2>&1 </dev/null &
  pid=$!
  log "==> Refresh runs detached as pid $pid, so a dropped session does not interrupt it. Log: $log_path"
  follow_log "$log_path" "$pid"
  wait "$pid" || rc=$?
  return "$rc"
}

# Print $1 as it grows until process $2 exits, then whatever is left. It counts
# the bytes it printed, so the last lines are never lost: a `tail -f` follower
# given a fixed second to catch up dropped the refresh's final error on a
# loaded host. Portable to macOS bash 3.2 (no `tail --pid`).
follow_log() {
  local path="$1" pid="$2" offset=0 size
  while :; do
    size="$(wc -c <"$path" | tr -d ' ')"
    if ((size > offset)); then
      tail -c +"$((offset + 1))" "$path" | head -c "$((size - offset))"
      offset="$size"
    fi
    kill -0 "$pid" 2>/dev/null || break
    sleep 0.5
  done
  tail -c +"$((offset + 1))" "$path"
}

if [[ "${LONGHOUSE_DOGFOOD_RUNTIME_SOURCE_ONLY:-0}" == "1" ]]; then
  return 0 2>/dev/null || exit 0
fi

if [[ "$COMMAND" == autorefresh ]]; then
  set --
fi

while [[ $# -gt 0 ]]; do
  case "$1" in
    --claude-dir)
      CLAUDE_DIR="${2:-}"
      FORWARD_ARGS+=("$1" "${2:-}")
      shift 2
      ;;
    --no-menubar)
      MENUBAR=0
      FORWARD_ARGS+=("$1")
      shift
      ;;
    --skip-engine)
      SKIP_ENGINE=1
      FORWARD_ARGS+=("$1")
      shift
      ;;
    --sha)
      SHA_REQUEST="${2:-}"
      [[ -n "$SHA_REQUEST" ]] || fail "--sha needs a revision"
      shift 2
      ;;
    --force)
      FORCE=1
      shift
      ;;
    --here)
      HERE=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      fail "Unknown option: $1"
      ;;
  esac
done

LONGHOUSE_HOME="$(resolve_longhouse_home "$CLAUDE_DIR")"

case "$COMMAND" in
  refresh)
    if [[ "${LONGHOUSE_DOGFOOD_CHECKOUT:-0}" == "1" ]]; then
      run_refresh
    elif [[ "${LONGHOUSE_DOGFOOD_DETACHED:-0}" != "1" ]]; then
      run_detached
    elif (( HERE == 1 )); then
      run_refresh
    else
      run_refresh_exact
    fi
    ;;
  check)
    run_check
    ;;
  auto-run)
    run_auto
    ;;
  autorefresh)
    run_autorefresh
    ;;
  ""|-h|--help|help)
    usage
    ;;
  *)
    fail "Unknown command: $COMMAND"
    ;;
esac

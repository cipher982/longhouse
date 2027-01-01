#!/usr/bin/env bash
# First-run regressions for scripts/install.sh found by the 2026-09-30 cold-install proof
# (control-plane docs/specs/first-users-gtm.md, "Phase 0 cold-install proof"):
#   1. the native pair is staged beside its destination, never in $TMPDIR (a noexec /tmp made
#      `verify-pair` fail with a bare "Permission denied");
#   2. `longhouse machine repair` exits 0 even when it reports the service failed, so the
#      installer read "Connected" on a box with no systemd user session;
#   3. a failed connect still prints what failed and the next steps, then exits non-zero;
#   4. a placeholder LONGHOUSE_URL copied from the docs stops the install before anything else;
#   5. a Linux C library the release binaries cannot run on (musl, glibc below the floor) is refused
#      in one sentence before anything downloads;
#   6. DO_NOT_TRACK accepts the common truthy values, not only 1;
#   7. an install that connects nothing (the demo) records no import choice, and the "all" an older
#      installer saved without asking is not honoured by a later connect.
# A Mac account that cannot write /Applications is covered in installer-release-signature.test.sh,
# which serves a fake release (the native pair must still install there).
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
TEST_ROOT="$(mktemp -d)"
SOURCE_DIR="$TEST_ROOT/source"
trap 'rm -rf "$TEST_ROOT"' EXIT
mkdir -p "$SOURCE_DIR"

# A native pair whose facade answers just enough of the device CLI for a first run.
cat > "$SOURCE_DIR/longhouse" <<'EOF'
#!/usr/bin/env bash
echo "$*" >> "$HOME/calls"
case "${1:-}" in
    verify-pair) exit 0 ;;
    build-identity) echo "fake 0.0.0 (test)" ;;
    auth)
        [[ -z "${LONGHOUSE_TEST_AUTH_FAIL:-}" ]] || { echo "error: the device token was rejected (401)" >&2; exit 1; }
        mkdir -p "${LONGHOUSE_HOME:-$HOME/.longhouse}/machine"
        printf '{\n  "machine_name": "fake-box"\n}\n' > "${LONGHOUSE_HOME:-$HOME/.longhouse}/machine/state.json"
        ;;
    machine) echo "Longhouse repair: checking the local service and retained state."
             echo "${LONGHOUSE_TEST_REPAIR_VERDICT:?}"
             echo "Machine State"
             [[ -z "${LONGHOUSE_TEST_REPAIR_EXTRA:-}" ]] || echo "$LONGHOUSE_TEST_REPAIR_EXTRA" ;;
    *) exit 0 ;;
esac
EOF
printf '#!/usr/bin/env bash\nexit 0\n' > "$SOURCE_DIR/longhouse-engine"
chmod 755 "$SOURCE_DIR/longhouse" "$SOURCE_DIR/longhouse-engine"

run_installer() {
    local name="$1"; shift
    local home_dir="$TEST_ROOT/home-$name"
    mkdir -p "$home_dir" "$TEST_ROOT/tmp-$name"
    set +e
    env \
        HOME="$home_dir" LONGHOUSE_HOME="$home_dir/.longhouse" LONGHOUSE_TELEMETRY=0 \
        TMPDIR="$TEST_ROOT/tmp-$name" PATH="/usr/bin:/bin:/usr/sbin:/sbin" SHELL=/bin/bash \
        "$@" \
        bash "$ROOT_DIR/scripts/install.sh" >"$TEST_ROOT/$name.log" 2>&1
    STATUS=$?
    set -e
}

fail() { printf 'FAIL: %s\n' "$1" >&2; sed -e 's/\x1b\[[0-9;]*m//g' "$TEST_ROOT/$2.log" >&2; exit 1; }

# 1. staging never touches $TMPDIR, and leaves nothing behind
run_installer staging LONGHOUSE_NATIVE_BIN_DIR="$SOURCE_DIR"
[[ "$STATUS" == 0 ]] || fail "installer failed with a local pair" staging
[[ -z "$(ls -A "$TEST_ROOT/tmp-staging")" ]] || fail "installer staged files in \$TMPDIR: $(ls -A "$TEST_ROOT/tmp-staging")" staging
leftovers=("$TEST_ROOT/home-staging/.local/share/longhouse"/stage.*)
[[ ! -e "${leftovers[0]}" ]] || fail "staging directory left behind: ${leftovers[0]}" staging

# The installer runs in a child shell. A new user pasting the README into
# this terminal must be able to run the next command without reopening it.
client_path=$(awk '/^curl .*install.sh/ {line=""; next}
    /^export PATH=/ {line=$0}
    /^longhouse auth --url https:\/\/longhouse.example.com/ {print line; exit}' "$ROOT_DIR/README.md")
[[ "$client_path" == 'export PATH="$HOME/.local/bin:$PATH"' ]] || fail "README client PATH is missing" staging
env HOME="$TEST_ROOT/home-staging" PATH=/usr/bin:/bin bash --noprofile --norc -c \
    "$client_path"$'\n''command -v longhouse && command -v longhouse-engine' || fail "README client PATH failed" staging

# 2a. a failed service start is an installer failure, not "Connected"
run_installer repair-failed LONGHOUSE_NATIVE_BIN_DIR="$SOURCE_DIR" LONGHOUSE_URL=http://127.0.0.1:1 \
    LONGHOUSE_DEVICE_TOKEN=test-token \
    LONGHOUSE_TEST_REPAIR_VERDICT="Longhouse failed to activate the Machine Agent service artifact (failed)"
[[ "$STATUS" != 0 ]] || fail "installer reported success although the Machine Agent service failed" repair-failed
grep -q "did not start" "$TEST_ROOT/repair-failed.log" || fail "no explanation for the failed service start" repair-failed
grep -q "keep this running instead: longhouse-engine connect" "$TEST_ROOT/repair-failed.log" || fail "no way forward for a box with no systemd" repair-failed
! grep -q "Connected as" "$TEST_ROOT/repair-failed.log" || fail "installer claimed Connected after a failed start" repair-failed
grep -q "installed, but not connected" "$TEST_ROOT/repair-failed.log" || fail "the closing block does not say the machine is not connected" repair-failed
grep -q "Next, finish connecting this machine to http://127.0.0.1:1" "$TEST_ROOT/repair-failed.log" || fail "no next step after a failed connect" repair-failed
grep -q "Native device commands" "$TEST_ROOT/repair-failed.log" || fail "the next-steps block was skipped after a failed connect" repair-failed
! grep -q "installed successfully" "$TEST_ROOT/repair-failed.log" || fail "claimed success after a failed connect" repair-failed

# 2a'. a rejected device token is reported with its next step too
run_installer auth-failed LONGHOUSE_NATIVE_BIN_DIR="$SOURCE_DIR" LONGHOUSE_URL=http://127.0.0.1:1 \
    LONGHOUSE_DEVICE_TOKEN=test-token LONGHOUSE_TEST_AUTH_FAIL=1 LONGHOUSE_TEST_REPAIR_VERDICT=unused
[[ "$STATUS" != 0 ]] || fail "installer reported success although auth failed" auth-failed
grep -q "with that device token" "$TEST_ROOT/auth-failed.log" || fail "no explanation for the failed auth" auth-failed
grep -q "127.0.0.1:1/settings/devices" "$TEST_ROOT/auth-failed.log" || fail "no next step after a failed auth" auth-failed
grep -q "Native device commands" "$TEST_ROOT/auth-failed.log" || fail "the next-steps block was skipped after a failed auth" auth-failed

# 2b. a rejected repair (no machine state, unsupported platform, ...) is a failure too
run_installer repair-rejected LONGHOUSE_NATIVE_BIN_DIR="$SOURCE_DIR" LONGHOUSE_URL=http://127.0.0.1:1 \
    LONGHOUSE_DEVICE_TOKEN=test-token \
    LONGHOUSE_TEST_REPAIR_VERDICT="Longhouse needs complete machine state before native service repair can run (rejected_machine_state_incomplete)"
[[ "$STATUS" != 0 ]] || fail "installer reported success although repair was rejected" repair-rejected

# 2b'. a start that produced no fresh health evidence installs, but does not claim sessions will appear
run_installer repair-pending LONGHOUSE_NATIVE_BIN_DIR="$SOURCE_DIR" LONGHOUSE_URL=http://127.0.0.1:1 \
    LONGHOUSE_DEVICE_TOKEN=test-token \
    LONGHOUSE_TEST_REPAIR_VERDICT="Repair ran, but useful Machine Agent service is not yet verified (recovery_pending)"
[[ "$STATUS" == 0 ]] || fail "an unverified start must not fail the install" repair-pending
grep -q "has not confirmed it is healthy" "$TEST_ROOT/repair-pending.log" || fail "no warning for an unverified start" repair-pending
! grep -q "sessions will appear" "$TEST_ROOT/repair-pending.log" || fail "installer promised sessions after an unverified start" repair-pending
grep -q "First run longhouse local-health" "$TEST_ROOT/repair-pending.log" || fail "closing text does not send the user to local-health" repair-pending

# 2b''. a repair that printed nothing but progress is not proof, and does not abort the installer
run_installer repair-silent LONGHOUSE_NATIVE_BIN_DIR="$SOURCE_DIR" LONGHOUSE_URL=http://127.0.0.1:1 \
    LONGHOUSE_DEVICE_TOKEN=test-token \
    LONGHOUSE_TEST_REPAIR_VERDICT="Longhouse repair: still checking"
[[ "$STATUS" == 0 ]] || fail "a verdict-less repair aborted the installer" repair-silent
grep -q "has not confirmed it is healthy" "$TEST_ROOT/repair-silent.log" || fail "no warning when repair printed no verdict" repair-silent

# 2c. a recovered service still connects
run_installer repair-ok LONGHOUSE_NATIVE_BIN_DIR="$SOURCE_DIR" LONGHOUSE_URL=http://127.0.0.1:1 \
    LONGHOUSE_DEVICE_TOKEN=test-token \
    LONGHOUSE_TEST_REPAIR_VERDICT="The local Machine Agent is running again (service_recovered)"
[[ "$STATUS" == 0 ]] || fail "a recovered service must still install" repair-ok
grep -q "Connected as fake-box" "$TEST_ROOT/repair-ok.log" || fail "no Connected line after a recovered service" repair-ok

# 2d. only the verdict line decides: a later diagnostic ending in (failed) does not fail a recovered install
run_installer repair-noted LONGHOUSE_NATIVE_BIN_DIR="$SOURCE_DIR" LONGHOUSE_URL=http://127.0.0.1:1 \
    LONGHOUSE_DEVICE_TOKEN=test-token \
    LONGHOUSE_TEST_REPAIR_VERDICT="The local Machine Agent is running again (service_recovered)" \
    LONGHOUSE_TEST_REPAIR_EXTRA="Note: an earlier attempt (failed)"
[[ "$STATUS" == 0 ]] || fail "a diagnostic line failed a recovered install" repair-noted

# 3. a placeholder address from the docs is refused before anything is installed
for placeholder in https://you.longhouse.ai https://longhouse.example.com http://example.com/ "<your Longhouse address>"; do
    run_installer placeholder LONGHOUSE_NATIVE_BIN_DIR="$SOURCE_DIR" LONGHOUSE_URL="$placeholder" LONGHOUSE_DEVICE_TOKEN=test-token \
        LONGHOUSE_TEST_REPAIR_VERDICT="The local Machine Agent is running again (service_recovered)"
    [[ "$STATUS" != 0 ]] || fail "installer accepted the placeholder LONGHOUSE_URL=$placeholder" placeholder
    grep -q "still the example address" "$TEST_ROOT/placeholder.log" || fail "no reason given for the placeholder $placeholder" placeholder
    ! grep -q "Installing Longhouse" "$TEST_ROOT/placeholder.log" || fail "installed before refusing the placeholder $placeholder" placeholder
    rm -rf "$TEST_ROOT/home-placeholder"
done

# 4. the C library check, on a Linux machine whose getconf/ldd answer what each case needs. curl always
#    answers 404, so a passing check ends at the download and nothing leaves this machine.
[[ "$(sed -n 's/^LONGHOUSE_GLIBC_FLOOR="\(.*\)"$/\1/p' "$ROOT_DIR/scripts/install.sh")" == \
    "$(sed -n 's/^ *GLIBC_FLOOR: "\(.*\)"$/\1/p' "$ROOT_DIR/.github/workflows/local-runtime-release.yml")" ]] \
    || { echo "FAIL: LONGHOUSE_GLIBC_FLOOR in install.sh differs from GLIBC_FLOOR in local-runtime-release.yml" >&2; exit 1; }
LIBC_SHIM="$TEST_ROOT/libc-shim"
mkdir -p "$LIBC_SHIM"
cat > "$LIBC_SHIM/uname" <<'EOF'
#!/bin/sh
case "$1" in -s) echo Linux ;; -m) echo x86_64 ;; *) echo Linux ;; esac
EOF
cat > "$LIBC_SHIM/getconf" <<'EOF'
#!/bin/sh
[ "$1" = GNU_LIBC_VERSION ] && [ -n "$FAKE_GETCONF" ] && { echo "$FAKE_GETCONF"; exit 0; }
echo "getconf: Unrecognized variable" >&2; exit 1
EOF
cat > "$LIBC_SHIM/ldd" <<'EOF'
#!/bin/sh
printf '%b\n' "$FAKE_LDD" >&2; exit 1
EOF
cat > "$LIBC_SHIM/curl" <<'EOF'
#!/bin/sh
echo "curl: (22) The requested URL returned error: 404" >&2; exit 22
EOF
chmod 755 "$LIBC_SHIM"/*
run_libc_case() {
    run_installer "$1" PATH="$LIBC_SHIM:/usr/bin:/bin:/usr/sbin:/sbin" LONGHOUSE_INSTALL_VERSION=9.9.9 \
        FAKE_GETCONF="$2" FAKE_LDD="$3"
}
run_libc_case libc-musl "" "musl libc (x86_64)\nVersion 1.2.5"
[[ "$STATUS" != 0 ]] || fail "installer went on with musl libc" libc-musl
grep -q "uses musl libc (as Alpine Linux does), but Longhouse needs glibc 2.28 or newer; musl is not supported" "$TEST_ROOT/libc-musl.log" || fail "no plain reason for musl" libc-musl
! grep -q "Downloading" "$TEST_ROOT/libc-musl.log" || fail "downloaded before refusing musl" libc-musl
run_libc_case libc-old "glibc 2.17" ""
[[ "$STATUS" != 0 ]] || fail "installer went on with glibc 2.17" libc-old
grep -q "has glibc 2.17, but Longhouse needs glibc 2.28 or newer" "$TEST_ROOT/libc-old.log" || fail "no plain reason for an old glibc" libc-old
! grep -q "Downloading" "$TEST_ROOT/libc-old.log" || fail "downloaded before refusing an old glibc" libc-old
run_libc_case libc-old-ldd "" "ldd (Debian GLIBC 2.24-11+deb9u4) 2.24"
grep -q "has glibc 2.24, but" "$TEST_ROOT/libc-old-ldd.log" || fail "an old glibc reported only by ldd went through" libc-old-ldd
for ok in "glibc 2.28" "glibc 2.35" "glibc 3.0"; do
    run_libc_case libc-ok "$ok" ""
    ! grep -q "Longhouse needs glibc" "$TEST_ROOT/libc-ok.log" || fail "refused $ok" libc-ok
    grep -q "Downloading Longhouse v9.9.9" "$TEST_ROOT/libc-ok.log" || fail "$ok did not reach the download" libc-ok
    grep -q "Longhouse v9.9.9 was not found" "$TEST_ROOT/libc-ok.log" || fail "the failed download gave no reason" libc-ok
    rm -rf "$TEST_ROOT/home-libc-ok"
done

# 5. DO_NOT_TRACK=true (not only 1) turns telemetry off: the banner says so and nothing is posted
TELEMETRY_SHIM="$TEST_ROOT/telemetry-shim"
mkdir -p "$TELEMETRY_SHIM"
printf '#!/bin/sh\necho "$@" >> "%s/curl.log"\nexit 7\n' "$TEST_ROOT" > "$TELEMETRY_SHIM/curl"
chmod 755 "$TELEMETRY_SHIM/curl"
for dnt in true YES on; do
    : > "$TEST_ROOT/curl.log"
    run_installer dnt LONGHOUSE_NATIVE_BIN_DIR="$SOURCE_DIR" PATH="$TELEMETRY_SHIM:/usr/bin:/bin:/usr/sbin:/sbin" \
        LONGHOUSE_TELEMETRY= CI= DO_NOT_TRACK="$dnt" LONGHOUSE_TELEMETRY_ENDPOINT=http://127.0.0.1:1/events
    [[ "$STATUS" == 0 ]] || fail "install failed with DO_NOT_TRACK=$dnt" dnt
    grep -q "telemetry disabled" "$TEST_ROOT/dnt.log" || fail "banner does not say telemetry is off for DO_NOT_TRACK=$dnt" dnt
    ! grep -q "127.0.0.1:1/events" "$TEST_ROOT/curl.log" || fail "posted telemetry although DO_NOT_TRACK=$dnt" dnt
    rm -rf "$TEST_ROOT/home-dnt"
done

# 7. what history may sync is decided when connecting, never by an install nobody answered
RECOVERED="The local Machine Agent is running again (service_recovered)"
SILENT_ALL='{\n  "schema_version": 1,\n  "since": null,\n  "projects": [],\n  "chosen_via": "cli"\n}\n'
scope_calls() { grep -c "^machine scope --since $2" "$TEST_ROOT/home-$1/calls" || true; }
seed_scope() { mkdir -p "$TEST_ROOT/home-$1/.longhouse/machine"; printf "$2" > "$TEST_ROOT/home-$1/.longhouse/machine/import-scope.json"; }

seed_scope demo "$SILENT_ALL"
run_installer demo LONGHOUSE_NATIVE_BIN_DIR="$SOURCE_DIR" LONGHOUSE_TEST_REPAIR_VERDICT="$RECOVERED"
[[ "$STATUS" == 0 ]] || fail "a plain install failed" demo
grep -q 'longhouse" setup' "$TEST_ROOT/demo.log" || fail "missing local setup next step" demo
! grep -q "^machine scope" "$TEST_ROOT/home-demo/calls" || fail "an install that connects nothing recorded an import choice" demo
[[ ! -e "$TEST_ROOT/home-demo/.longhouse/machine/import-scope.json" ]] || fail "kept an everything nobody chose" demo
! grep -qi "importing everything" "$TEST_ROOT/demo.log" || fail "announced an import before anything was connected" demo

seed_scope silent "$SILENT_ALL"
run_installer silent LONGHOUSE_NATIVE_BIN_DIR="$SOURCE_DIR" LONGHOUSE_URL=http://127.0.0.1:1 LONGHOUSE_DEVICE_TOKEN=t \
    LONGHOUSE_TEST_REPAIR_VERDICT="$RECOVERED" </dev/null
[[ "$STATUS" == 0 && "$(scope_calls silent now)" == 1 && "$(scope_calls silent all)" == 0 ]] \
    || fail "a connect nobody could answer must import only new sessions" silent

seed_scope chosen "${SILENT_ALL/cli/prompt}"
run_installer chosen LONGHOUSE_NATIVE_BIN_DIR="$SOURCE_DIR" LONGHOUSE_URL=http://127.0.0.1:1 LONGHOUSE_DEVICE_TOKEN=t \
    LONGHOUSE_TEST_REPAIR_VERDICT="$RECOVERED"
[[ "$(scope_calls chosen now)" == 0 && -e "$TEST_ROOT/home-chosen/.longhouse/machine/import-scope.json" ]] \
    || fail "a choice the owner made was replaced" chosen

run_installer explicit LONGHOUSE_NATIVE_BIN_DIR="$SOURCE_DIR" LONGHOUSE_IMPORT_SCOPE=all LONGHOUSE_TEST_REPAIR_VERDICT="$RECOVERED"
[[ "$(scope_calls explicit all)" == 1 ]] || fail "LONGHOUSE_IMPORT_SCOPE was ignored" explicit

run_installer device LONGHOUSE_NATIVE_BIN_DIR="$SOURCE_DIR" LONGHOUSE_COMPONENTS=device LONGHOUSE_URL=http://127.0.0.1:1 \
    LONGHOUSE_TEST_REPAIR_VERDICT="$RECOVERED"
[[ "$STATUS" == 0 ]] || fail "the app's own install failed" device
! grep -Eq "^(auth|machine)" "$TEST_ROOT/home-device/calls" || fail "the app's own install connected or chose something" device

echo "installer first-run: ok"

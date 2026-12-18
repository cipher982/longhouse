#!/bin/bash

# Zerg Backend Lite Test Runner
# =============================
# SQLite-only, fast-running suite for OSS lite mode.
# Does not require Docker or Postgres.

set -euo pipefail
if ! python3 "$(dirname "${BASH_SOURCE[0]}")/../scripts/qa/test_boundary.py"; then
    cat >&2 <<'EOF'
Refusing direct backend test launch outside the isolated test runtime.
Use `make test` or `make test-backend-single TEST=tests_lite/<file.py>` from the repository root.
EOF
    exit 2
fi
# Use repository-local cache/temp for uv reliability
export XDG_CACHE_HOME="$(pwd)/.uv_cache"
test_uid="${UID:-$(id -u)}"
if [ -n "${LONGHOUSE_TEST_TMPDIR:-}" ]; then
    export TMPDIR="$LONGHOUSE_TEST_TMPDIR"
    cleanup_test_tmpdir=0
else
    export TMPDIR="$(mktemp -d "/tmp/longhouse-tests-${test_uid}-XXXXXX")"
    cleanup_test_tmpdir=1
fi
export UV_CACHE_DIR="$XDG_CACHE_HOME"

cleanup_runner_tmpdir() {
    if [ "$cleanup_test_tmpdir" -ne 1 ]; then
        return
    fi
    case "$TMPDIR" in
        "/tmp/longhouse-tests-${test_uid}-"*) rm -r -- "$TMPDIR" 2>/dev/null || true ;;
    esac
}
trap cleanup_runner_tmpdir EXIT

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
cd "$SCRIPT_DIR"

mkdir -p "$XDG_CACHE_HOME" "$TMPDIR"

# Ensure Rust runtime-host binaries (longhouse-catalogd, longhouse-searchd,
# longhouse-server) are available for supervisors and live-catalog tests.
if [ -d "$REPO_ROOT/runtime-host" ] && command -v cargo >/dev/null 2>&1; then
    if [ -d "/work/.build/runtime-host-target" ] && [ "$REPO_ROOT" = "/work" ]; then
        rh_target="/work/.build/runtime-host-target"
        rh_profile="ci-test"
    else
        rh_target="$REPO_ROOT/runtime-host/target"
        rh_profile="ci-test"
    fi
    rh_bin_dir="$rh_target/$rh_profile"
    if [ ! -x "$rh_bin_dir/longhouse-catalogd" ] || [ ! -x "$rh_bin_dir/longhouse-searchd" ] || [ ! -x "$rh_bin_dir/longhouse-server" ]; then
        (cd "$REPO_ROOT/runtime-host" && CARGO_TARGET_DIR="$rh_target" cargo build --locked --profile "$rh_profile" \
            --bin longhouse-catalogd --bin longhouse-searchd --bin longhouse-server)
    fi
    export PATH="$rh_bin_dir:$PATH"
fi

export TESTING=1

# Always use in-memory SQLite for lite tests - zero disk I/O
export DATABASE_URL="sqlite://"

# Pin auth-related test env before pytest imports any modules. Some test files
# call os.environ.setdefault(...) at import time, so leaving these unset makes
# collection order change the effective secrets.
export JWT_SECRET="${JWT_SECRET:-test-jwt-secret-1234}"
export INTERNAL_API_SECRET="${INTERNAL_API_SECRET:-test-internal-secret-1234}"
export GOOGLE_CLIENT_ID="${GOOGLE_CLIENT_ID:-test-google-client-id}"
export GOOGLE_CLIENT_SECRET="${GOOGLE_CLIENT_SECRET:-test-google-client-secret}"

# Production historical admission intentionally samples the real storage
# filesystem. The lite suite must not turn the developer/CI host's ambient disk
# pressure into unrelated archive-test failures; dedicated admission tests set
# explicit thresholds and mock disk usage themselves.
export LONGHOUSE_HISTORICAL_MIN_FREE_BYTES=0
export LONGHOUSE_HISTORICAL_MIN_FREE_RATIO=0

# Required by zerg/utils/crypto.py at import time (module-level Fernet init).
# Generate a throwaway Fernet-compatible key with the stdlib so CI does not
# depend on cryptography before uv creates the test venv.
if [ -z "${FERNET_SECRET:-}" ]; then
    export FERNET_SECRET="$(python3 -c 'import base64, os; print(base64.urlsafe_b64encode(os.urandom(32)).decode())')"
fi

test_target="${LONGHOUSE_TEST_TARGET:-tests_lite/}"
# LONGHOUSE_TEST_TARGET may name several files or nodes separated by spaces (the pre-push gate selects by import graph).
read -r -a test_targets <<<"$test_target"
pytest_args=("${test_targets[@]}" -p no:warnings --tb=short)

has_xdist_arg=0
for arg in "$@"; do
    case "$arg" in
        -n|--numprocesses|--numprocesses=*)
            has_xdist_arg=1
            ;;
    esac
done

if [ "$has_xdist_arg" -eq 0 ]; then
    # One xdist worker per guest CPU, one test at a time (--dist=loadgroup):
    # tests_lite/_xdist_schedule.py keeps the users of a shared (module or
    # broader) fixture on one worker and starts the slowest files first.
    # Under --dist=loadfile a file's long tests ran back to back on one worker
    # while the others idled, and that file was the job's tail.
    # LONGHOUSE_TEST_CPUS is the guest's --cpus, exported by the isolation
    # launcher: `-n auto` would count the Docker VM's CPUs instead (16 workers
    # in an 8-CPU guest, slower and 3x the memory). A worker costs ~0.7 GiB;
    # the guests are sized at 1 GiB or more per CPU (2/4g, 4/13g, 8/8g).
    # One worker per CPU is the optimum (8 CPUs: serial 214 s, 8 workers 39.5 s, 16 workers 47 to 55 s). The supported
    # envelope is at most twice the CPUs; at 3x a catalogd 1 s deadline trips. The suite has no order or shared-state
    # dependence (37 shuffled full runs at 2 to 24 workers): a July "xdist unsafe" hang was CPU contention on a shared
    # host, not xdist. The same 3,349 tests took 1,002 s on a contended host and 41 s on a dedicated 14 vCPU guest.
    # A single file or node (LONGHOUSE_TEST_TARGET) stays serial: worker
    # startup costs more than it saves. PYTEST_XDIST_WORKERS overrides either
    # way, 0 forces serial, and an explicit -n argument runs exactly as typed.
    # A crashed worker (pytest-timeout kills a hung one) ends the run at once:
    # xdist's replacement worker went idle with work unassigned and the run
    # sat for the whole job timeout.
    if [ -n "${PYTEST_XDIST_WORKERS:-}" ]; then
        xdist_workers="$PYTEST_XDIST_WORKERS"
    elif [ -n "${LONGHOUSE_TEST_TARGET:-}" ] && [ "${#test_targets[@]}" -le 1 ]; then
        xdist_workers=0
    else
        xdist_workers="${LONGHOUSE_TEST_CPUS:-1}"
    fi
    case "$xdist_workers" in
        ""|0|1|false|False|FALSE|off|Off|OFF|no|No|NO)
            ;;
        *)
            pytest_args+=(-n "$xdist_workers" --dist=loadgroup --max-worker-restart=0)
            ;;
    esac
fi

uv run --extra dev pytest "${pytest_args[@]}" "$@"

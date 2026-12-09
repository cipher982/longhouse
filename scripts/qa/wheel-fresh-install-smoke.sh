#!/usr/bin/env bash
# Install a built Longhouse wheel the way a newcomer does (`uv tool install`,
# fresh resolution: newest dependencies the wheel allows, not server/uv.lock)
# and walk the README's local trial with it:
#
#   1. `longhouse-server onboard --topology local` with no terminal,
#   2. the same onboard answering its first prompt through a real pty,
#   3. `sessions list` and `recall` against the trial with nothing else configured.
#
# uv.lock pinned typer 0.27.2 while every fresh install took 0.29.3, whose
# vendored click made onboard's first prompt crash; the locked test suite
# never saw it. This runs the wheel against what users actually resolve.
#
# Needs the network (it resolves from PyPI), so it runs on a runner, not in the
# no-network test isolation: Launch Gate's install job.
#
# Usage: scripts/qa/wheel-fresh-install-smoke.sh server/dist/longhouse-*.whl
#        scripts/qa/wheel-fresh-install-smoke.sh longhouse==0.1.96     (a published release)
set -euo pipefail

if [[ -f "$1" ]]; then
    WHEEL="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
else
    [[ "$1" == longhouse==* ]] || { echo "not a wheel file or longhouse==<version>: $1" >&2; exit 1; }
    WHEEL="$1"
fi
UV="$(command -v uv)" || { echo "uv is required" >&2; exit 1; }
command -v script >/dev/null || { echo "script (util-linux or BSD) is required for the pty check" >&2; exit 1; }

SCRATCH="$(mktemp -d)"
PORT="${LONGHOUSE_SMOKE_PORT:-$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1]); s.close()')}"
export HOME="$SCRATCH/home"
export UV_TOOL_DIR="$SCRATCH/tools"
export UV_TOOL_BIN_DIR="$SCRATCH/bin"
export PATH="$UV_TOOL_BIN_DIR:/usr/local/bin:/usr/bin:/bin"
export DO_NOT_TRACK=1
# Never the caller's real Longhouse state; no provider CLI on PATH, so onboard imports nothing.
unset LONGHOUSE_HOME LONGHOUSE_URL CLAUDE_CONFIG_DIR CODEX_HOME
mkdir -p "$HOME"
LH="$UV_TOOL_BIN_DIR/longhouse-server"

cleanup() {
    "$LH" serve --stop >/dev/null 2>&1 || true
    rm -rf "$SCRATCH"
}
trap cleanup EXIT

fail() {
    echo "wheel-fresh-install-smoke: $*" >&2
    exit 1
}

expect_clean() {
    local label="$1" log="$2"
    if grep -Eq "Traceback|AssertionError|Error:" "$log"; then
        cat "$log" >&2
        fail "$label crashed"
    fi
}

echo "Installing $(basename "$WHEEL") with fresh resolution..."
# --no-config: no repository uv.toml or lock steers the resolution. A uv-managed
# Python, as on a box with none, at the version the README's install line names.
# --refresh-package: a release check runs minutes after the upload, and the runner's
# shared uv cache can still hold a PyPI index page without the new version
# (v0.1.98: "no version of longhouse==0.1.98" right after PyPI listed it).
# PyPI's CDN can also serve the old index page for up to its max-age (600 s)
# after an upload (v0.1.99 failed 3 minutes after it), so a published version
# that does not resolve yet is retried for that long; any other failure is not.
install_attempts=1
[[ -f "$WHEEL" ]] || install_attempts="${LONGHOUSE_SMOKE_INDEX_ATTEMPTS:-12}"
for ((attempt = 1; ; attempt++)); do
    "$UV" tool install --no-config --refresh-package longhouse --python-preference only-managed --python 3.12 "$WHEEL" >"$SCRATCH/install.log" 2>&1 && break
    if ((attempt < install_attempts)) && grep -q "no version of $WHEEL" "$SCRATCH/install.log"; then
        echo "  $WHEEL is not on the PyPI index yet (attempt $attempt/$install_attempts); retrying in ${LONGHOUSE_SMOKE_INDEX_RETRY_S:-60}s"
        sleep "${LONGHOUSE_SMOKE_INDEX_RETRY_S:-60}"
        continue
    fi
    cat "$SCRATCH/install.log" >&2
    fail "uv tool install failed"
done
"$UV_TOOL_DIR/longhouse/bin/python" -c 'import sys, typer; print("  Python", sys.version.split()[0], "typer", typer.__version__)'

echo "1. onboard --topology local, no terminal"
"$LH" onboard --topology local --port "$PORT" --no-browser --no-shipper </dev/null >"$SCRATCH/onboard.log" 2>&1 \
    || { cat "$SCRATCH/onboard.log" >&2; fail "non-interactive onboard exited non-zero"; }
expect_clean "non-interactive onboard" "$SCRATCH/onboard.log"
grep -q "Setup complete" "$SCRATCH/onboard.log" || { cat "$SCRATCH/onboard.log" >&2; fail "non-interactive onboard did not finish"; }

echo "2. onboard answering its first prompt through a pty"
ONBOARD_CMD="'$LH' onboard --port $PORT --no-browser --no-shipper"
if script --version >/dev/null 2>&1; then
    printf '1\n' | script -qec "$ONBOARD_CMD" /dev/null >"$SCRATCH/onboard-tty.log" 2>&1 || true
else
    printf '1\n' | script -q /dev/null sh -c "$ONBOARD_CMD" >"$SCRATCH/onboard-tty.log" 2>&1 || true
fi
expect_clean "interactive onboard" "$SCRATCH/onboard-tty.log"
grep -q "Where should your Longhouse server run?" "$SCRATCH/onboard-tty.log" || { cat "$SCRATCH/onboard-tty.log" >&2; fail "interactive onboard never asked where the server runs"; }
grep -q "Setup complete" "$SCRATCH/onboard-tty.log" || { cat "$SCRATCH/onboard-tty.log" >&2; fail "interactive onboard did not finish"; }

echo "3. the README's next commands read the trial with nothing else configured"
"$LH" sessions list --limit 1 >"$SCRATCH/sessions.log" 2>&1 || { cat "$SCRATCH/sessions.log" >&2; fail "sessions list failed after onboard"; }
"$LH" recall "anything" >"$SCRATCH/recall.log" 2>&1 || { cat "$SCRATCH/recall.log" >&2; fail "recall failed after onboard"; }
if grep -q "HTTP Request:" "$SCRATCH/recall.log"; then
    cat "$SCRATCH/recall.log" >&2
    fail "recall printed an httpx INFO line"
fi

echo "OK: fresh install of $(basename "$WHEEL") onboards (with and without a terminal) and its CLI reads the trial"

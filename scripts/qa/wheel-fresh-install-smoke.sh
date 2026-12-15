#!/usr/bin/env bash
# The wheel ships metadata and shared resources. The shell installer supplies
# the native commands. verify-release-install.yml runs the installed demo.
set -euo pipefail

if [[ -f "$1" ]]; then
    WHEEL="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
else
    [[ "$1" == longhouse==* ]] || { echo "not a wheel file or longhouse==<version>: $1" >&2; exit 1; }
    WHEEL="$1"
fi
UV="$(command -v uv)" || { echo "uv is required" >&2; exit 1; }

SCRATCH="$(mktemp -d)"
trap 'rm -rf "$SCRATCH"' EXIT
export HOME="$SCRATCH/home"
mkdir -p "$HOME"
"$UV" venv --no-config --python-preference only-managed --python 3.12 "$SCRATCH/venv"
PYTHON="$SCRATCH/venv/bin/python"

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
    "$UV" pip install --no-config --refresh-package longhouse --python "$PYTHON" "$WHEEL" >"$SCRATCH/install.log" 2>&1 && break
    if ((attempt < install_attempts)) && grep -q "no version of $WHEEL" "$SCRATCH/install.log"; then
        echo "  $WHEEL is not on the PyPI index yet (attempt $attempt/$install_attempts); retrying in ${LONGHOUSE_SMOKE_INDEX_RETRY_S:-60}s"
        sleep "${LONGHOUSE_SMOKE_INDEX_RETRY_S:-60}"
        continue
    fi
    cat "$SCRATCH/install.log" >&2
    exit 1
done
"$PYTHON" -I - "$WHEEL" <<'PYTHON'
from importlib.metadata import distribution
import sys

dist = distribution("longhouse")
if sys.argv[1].startswith("longhouse=="):
    assert dist.version == sys.argv[1].split("==")[1]
assert dist.locate_file("zerg/_config/transcript_shapes/claude.json").is_file()
assert not any(ep.group == "console_scripts" and ep.name == "longhouse-server" for ep in dist.entry_points)
print("Installed Longhouse companion package", dist.version)
PYTHON

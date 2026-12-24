#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"

unset CONTROL_PLANE_ADMIN_TOKEN
unset ADMIN_TOKEN
unset CONTROL_PLANE_URL
unset CP_URL

# shellcheck disable=SC1091
source "$ROOT_DIR/lib/hosted-instance.sh"

# Keep this test focused on explicit env-token fallback behavior instead of
# ambient operator access to the control plane via `ssh runtime-host`.
ssh() {
  return 255
}

if lh_hosted_prepare_control_plane_auth >/dev/null 2>&1; then
  echo "Expected hosted auth prep to fail without explicit admin token"
  exit 1
fi

export ADMIN_TOKEN="admin-token-from-env"
lh_hosted_prepare_control_plane_auth >/dev/null

if [[ "$CONTROL_PLANE_ADMIN_TOKEN" != "admin-token-from-env" ]]; then
  echo "Expected ADMIN_TOKEN fallback to populate CONTROL_PLANE_ADMIN_TOKEN"
  exit 1
fi

if [[ "$CONTROL_PLANE_URL" != "https://control.longhouse.ai" ]]; then
  echo "Expected CONTROL_PLANE_URL default to be applied"
  exit 1
fi

json_payload="$(_lh_hosted_json_object email 'quote"@example.com' subdomain 'demo\slash')"
if [[ "$json_payload" != '{"email":"quote\"@example.com","subdomain":"demo\\slash"}' ]]; then
  echo "Expected hosted JSON helper to escape values safely"
  exit 1
fi

temp_json="$(mktemp)"
trap 'rm -f "$temp_json"' EXIT

cat >"$temp_json" <<'JSON'
{"id":"device-token-id","token":"zdt_smoke"}
JSON

if [[ "$(_lh_hosted_parse_device_token_payload "$temp_json")" != $'device-token-id\tzdt_smoke' ]]; then
  echo "Expected device-token parser to return token id and token"
  exit 1
fi

cat >"$temp_json" <<'JSON'
{"instances":[{"id":6,"url":"https://other.longhouse.ai","subdomain":"other"},
 {"id":7,"url":"https://demo.longhouse.ai","subdomain":"demo","status":"active","server":"canary","data_path":"/srv/longhouse/canary/demo"}]}
JSON

parsed="$(_lh_hosted_parse_instance_row "$temp_json" demo)"
if [[ "$parsed" != $'7\thttps://demo.longhouse.ai\tdemo\tactive\tcanary\t/srv/longhouse/canary/demo' ]]; then
  echo "Expected the instance row to name its server and data path"
  exit 1
fi

# Exercise the real entrypoints with a stale runner-local dotenv. The helper is
# deliberately absent in the scratch checkout: no network action can follow.
python3 - "$ROOT_DIR" <<'PY'
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

scripts = Path(sys.argv[1])
with tempfile.TemporaryDirectory(prefix="lh-ci-authority-") as directory:
    root = Path(directory)
    (root / ".env").write_text("echo STALE_AUTHORITY_LOADED >&2\nexit 93\n")
    for relative in (
        "ci/export-hosted-instance-env.sh",
        "qa/run-prod-e2e.sh",
        "qa/hosted-shipper-mixed-bench.sh",
        "qa/smoke-prod.sh",
        "qa/qa-live.sh",
        "qa/render-canary.sh",
    ):
        target = root / "scripts" / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(scripts / relative, target)
        environment = {"PATH": os.environ["PATH"]}
        local = subprocess.run(
            ["bash", str(target)], env=environment, capture_output=True, timeout=10
        )
        assert local.returncode == 93, (relative, local.stderr)
        ci = subprocess.run(
            ["bash", str(target)], env={**environment, "CI": "true"},
            capture_output=True, timeout=10,
        )
        assert ci.returncode != 93, (relative, ci.stderr)
        assert b"STALE_AUTHORITY_LOADED" not in ci.stderr, (relative, ci.stderr)

    # Make runs before these scripts and must preserve the same authority.
    (root / ".env").write_text("CONTROL_PLANE_URL=stale-checkout\n")
    probe = root / "authority.mk"
    probe.write_text('authority-probe:\n\t@printf "%s\\n" "$$CONTROL_PLANE_URL"\n')
    command = [
        "make", "--no-print-directory", "-f", str(scripts.parent / "Makefile"),
        "-f", str(probe), "authority-probe",
    ]
    environment = {"PATH": os.environ["PATH"], "CONTROL_PLANE_URL": "workflow-authority"}
    local = subprocess.run(
        command, cwd=root, env=environment, capture_output=True, check=True, timeout=10
    )
    assert local.stdout.strip() == b"stale-checkout", local.stdout
    ci = subprocess.run(
        command, cwd=root, env={**environment, "CI": "true"},
        capture_output=True, check=True, timeout=10,
    )
    assert ci.stdout.strip() == b"workflow-authority", ci.stdout
PY

# A control plane that is restarting (502, nothing answering) is waited out past the five tries; an application
# error is not, and neither is anything once the unavailability budget is spent.
_lh_hosted_should_retry 502 2 5 "$SECONDS" || { echo "Expected a 502 within the tries to retry" >&2; exit 1; }
_lh_hosted_should_retry 502 9 5 "$SECONDS" || { echo "Expected a restarting control plane to be waited out" >&2; exit 1; }
_lh_hosted_should_retry 000 9 5 "$SECONDS" || { echo "Expected an unreachable control plane to be waited out" >&2; exit 1; }
! _lh_hosted_should_retry 500 9 5 "$SECONDS" || { echo "Expected a 500 to stop after the five tries" >&2; exit 1; }
! _lh_hosted_should_retry 404 1 5 "$SECONDS" || { echo "Expected a 404 never to retry" >&2; exit 1; }
! LH_HOSTED_CP_UNAVAILABLE_SECONDS=10 _lh_hosted_should_retry 502 9 5 "$((SECONDS - 11))" || { echo "Expected the budget to end the wait" >&2; exit 1; }

echo "hosted-instance auth tests passed"

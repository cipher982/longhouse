#!/usr/bin/env bash
# A sample-only terminal trial. Start fresh even when a real Longhouse is configured.
set -euo pipefail
# Pass download settings through a pipe. A proxy URL can contain credentials
# and must stay out of command arguments and the demo server environment.
download_settings() {
    local key
    for key in HTTPS_PROXY https_proxy ALL_PROXY all_proxy NO_PROXY no_proxy CURL_CA_BUNDLE SSL_CERT_FILE SSL_CERT_DIR; do
        if [[ -n "${!key:-}" ]]; then
            printf '%s=%s\0' "$key" "${!key}"
        fi
    done
}
exec env -i PATH="$PATH" DO_NOT_TRACK=1 LLM_DISABLED=1 RUST_LOG=info \
    bash --noprofile --norc 3< <(download_settings) <<'TRIAL'
set -euo pipefail
trial="$(mktemp -d /tmp/longhouse-trial.XXXXXXXX)"
pid=""
cleanup() {
    if [[ -n "$pid" ]]; then
        kill "$pid" 2>/dev/null || true
        wait "$pid" 2>/dev/null || true
    fi
    rm -rf -- "$trial"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM HUP
cd "$trial"
export HOME="$trial" TMPDIR="$trial" LONGHOUSE_MACOS_APP_INSTALL_DIR="$trial/Applications"
# Use only the signed Runtime Host download from the release installer. Never
# run device setup, edit a profile, enroll a machine or open Longhouse.app.
# Pin the helpers so they can be inspected before the trial. They still
# resolve and verify the latest signed server. No device installer fetch event.
installer=6546049e2acb5747d2a7b0a9745488ab006b45cf
(
    while IFS= read -r -d '' setting <&3; do export "$setting"; done
    curl -qfsSL "https://raw.githubusercontent.com/cipher982/longhouse/$installer/scripts/install.sh" -o install.sh
    source ./install.sh
    check_linux_libc
    INSTALL_RELEASE_VERSION="$(resolve_release_version)"
    install_runtime_host
) >&2
exec 3<&-
port=$((20000 + RANDOM))
"$HOME/.local/bin/longhouse-server" serve --demo --host 127.0.0.1 --port "$port" >server.log 2>&1 &
pid=$!
# Do not query another service if the port was taken.
for ((i=0; i<100; i++)); do
    kill -0 "$pid" 2>/dev/null || break
    if [[ -f server.log ]] && grep -q 'longhouse-server listening' server.log; then
        path='/api/agents/sessions?query=sliding-window&limit=1'
        base="http://127.0.0.1:$port"
        sample=10000000-0000-4000-8000-000000000002
        if curl -qfsS --max-time 10 "$base$path" -o result.json &&
           grep -q '"environment":"demo"' result.json &&
           grep -q "\"id\":\"$sample\"" result.json; then
            echo "GET $path" >&2
            # Print the matched record. The listing also contains archive-wide
            # counters that count the built-in examples as real sessions.
            curl -qfsS --max-time 10 "$base/api/agents/sessions/$sample"
            echo
            exit 0
        fi
    fi
    sleep 0.2
done
echo "Could not find the sample session in the local demo." >&2
tail -10 server.log >&2
exit 1
TRIAL

#!/usr/bin/env bash
#
# Longhouse One-Liner Installer
#
# Usage:
#   curl -fsSL https://get.longhouse.ai/install.sh | bash
#
# Environment:
#   http_proxy/https_proxy Proxy settings (honored automatically)
#   LONGHOUSE_INSTALL_VERSION Pin the native release version (for release gates/debugging)
#   LONGHOUSE_NATIVE_BIN_DIR  Explicit directory containing paired longhouse
#                             and longhouse-engine binaries (local/dev only)
#   LONGHOUSE_MACOS_APP_INSTALL_DIR Explicit app destination directory
#                                  (default: /Applications; disposable install QA)
#
set -euo pipefail

# Track if PATH was updated (for final message)
PATH_UPDATED=0
INSTALL_COMPLETED=0
CURRENT_INSTALL_STAGE="startup"
INSTALL_TELEMETRY_SOURCE=""
INSTALL_TELEMETRY_PACKAGE_REF=""
INSTALL_RELEASE_VERSION=""

# Colors for output
RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[0;33m'
BLUE='\033[0;34m'
CYAN='\033[0;36m'
NC='\033[0m' # No Color
BOLD='\033[1m'

# Logging functions
info() { echo -e "${BLUE}[INFO]${NC} $*"; }
success() { echo -e "${GREEN}[OK]${NC} $*"; }
warn() { echo -e "${YELLOW}[WARN]${NC} $*"; }
error() { echo -e "${RED}[ERROR]${NC} $*" >&2; }
step() { echo -e "\n${BOLD}${CYAN}==> $*${NC}"; }

# DO_NOT_TRACK (https://consoledonottrack.com) is set to 1 by most tools, but
# true, yes and on are common too.
is_truthy() {
    case "$(printf '%s' "${1:-}" | tr '[:upper:]' '[:lower:]')" in
        1|true|yes|on) return 0 ;;
    esac
    return 1
}

telemetry_enabled() {
    case "$(printf '%s' "${LONGHOUSE_TELEMETRY:-}" | tr '[:upper:]' '[:lower:]')" in
        0|false|no|off) return 1 ;;
    esac
    is_truthy "${DO_NOT_TRACK:-}" && return 1
    is_truthy "${CI:-}" && return 1
    return 0
}

telemetry_safe_label() {
    printf '%s' "${1:-}" | tr -cd 'A-Za-z0-9_.:-' | cut -c1-80
}

telemetry_os_name() {
    case "$(uname -s 2>/dev/null || true)" in
        Darwin) printf 'darwin' ;;
        Linux) printf 'linux' ;;
        MINGW*|MSYS*|CYGWIN*) printf 'windows' ;;
        *) printf 'unknown' ;;
    esac
}

telemetry_arch() {
    case "$(uname -m 2>/dev/null || true)" in
        x86_64|amd64) printf 'x86_64' ;;
        arm64|aarch64) printf 'arm64' ;;
        *) printf 'unknown' ;;
    esac
}

telemetry_libc() {
    if [[ "$(uname -s 2>/dev/null || true)" != "Linux" ]]; then
        printf 'n/a'
        return 0
    fi
    local ldd_line
    ldd_line="$(ldd --version 2>&1 | head -1 | tr '[:upper:]' '[:lower:]' || true)"
    if [[ "$ldd_line" == *musl* ]]; then
        printf 'musl'
    elif [[ "$ldd_line" == *glibc* || "$ldd_line" == *"gnu libc"* ]]; then
        printf 'glibc'
    else
        printf 'unknown'
    fi
}

telemetry_package_ref_kind() {
    local package_ref="${1:-}"
    if [[ -z "$package_ref" ]]; then
        printf 'unversioned'
    elif [[ "$package_ref" == v* ]]; then
        printf 'release_version'
    elif [[ "$package_ref" == http://* || "$package_ref" == https://* || "$package_ref" == git+* ]]; then
        printf 'url'
    elif [[ "$package_ref" == /* || "$package_ref" == ./* || "$package_ref" == ../* ]]; then
        printf 'local_path'
    else
        printf 'custom'
    fi
}

telemetry_prior_installer() {
    if has_command longhouse; then
        printf 'path'
    else
        printf 'none'
    fi
}

telemetry_install_id() {
    local longhouse_home="${LONGHOUSE_HOME:-$HOME/.longhouse}"
    local install_id_path="$longhouse_home/install-id"
    local install_id=""

    if [[ -f "$install_id_path" ]]; then
        install_id="$(head -1 "$install_id_path" 2>/dev/null | tr -cd 'A-Za-z0-9_.:-' | cut -c1-128 || true)"
        if [[ -n "$install_id" ]]; then
            printf '%s' "$install_id"
            return 0
        fi
    fi

    if has_command uuidgen; then
        install_id="$(uuidgen | tr '[:upper:]' '[:lower:]')"
    elif [[ -r /proc/sys/kernel/random/uuid ]]; then
        install_id="$(cat /proc/sys/kernel/random/uuid)"
    elif has_command openssl; then
        install_id="$(openssl rand -hex 16 2>/dev/null || true)"
    fi
    if [[ -z "$install_id" ]]; then
        install_id="$(date +%s)-$$-${RANDOM:-0}"
    fi
    install_id="$(telemetry_safe_label "$install_id")"

    mkdir -p "$longhouse_home" 2>/dev/null || true
    chmod 700 "$longhouse_home" 2>/dev/null || true
    printf '%s\n' "$install_id" > "$install_id_path" 2>/dev/null || true
    printf '%s' "$install_id"
}

emit_installer_telemetry() {
    local event_name="$1"
    local stage="${2:-unknown}"
    local install_source="${3:-}"
    local package_ref="${4:-}"
    local exit_code="${5:-0}"

    telemetry_enabled || return 0
    has_command curl || return 0

    local endpoint="${LONGHOUSE_TELEMETRY_ENDPOINT:-https://control.longhouse.ai/api/acquisition/events}"
    [[ -z "$endpoint" ]] && return 0

    local install_id os_name arch shell_name libc package_ref_kind prior_installer props exit_prop
    install_id="$(telemetry_install_id)"
    os_name="$(telemetry_os_name)"
    arch="$(telemetry_arch)"
    shell_name="$(telemetry_safe_label "$(basename "${SHELL:-unknown}")")"
    libc="$(telemetry_libc)"
    package_ref_kind="$(telemetry_package_ref_kind "$package_ref")"
    prior_installer="$(telemetry_prior_installer)"
    stage="$(telemetry_safe_label "$stage")"
    install_source="$(telemetry_safe_label "$install_source")"

    exit_prop=""
    if [[ "$exit_code" =~ ^[0-9]+$ && "$exit_code" != "0" ]]; then
        exit_prop=",\"exit_code\":$exit_code"
    fi

    props="\"stage\":\"$stage\",\"shell\":\"$shell_name\",\"libc\":\"$libc\",\"package_ref_kind\":\"$package_ref_kind\",\"prior_installer\":\"$prior_installer\"$exit_prop"
    local payload
    payload="{\"event_name\":\"$event_name\",\"install_id\":\"$install_id\",\"source\":\"installer\",\"version\":null,\"os_name\":\"$os_name\",\"arch\":\"$arch\",\"command\":\"install_sh\",\"install_method\":\"native_binary\",\"install_source\":\"$install_source\",\"channel\":\"stable\",\"topology\":null,\"ci\":false,\"props\":{$props}}"

    curl -fsS --max-time 1.5 \
        -H "Content-Type: application/json" \
        -H "User-Agent: longhouse-installer/1.0" \
        --data "$payload" \
        "$endpoint" >/dev/null 2>&1 || true
}

record_install_failure() {
    local status="${1:-1}"
    if [[ "$INSTALL_COMPLETED" != "1" ]]; then
        emit_installer_telemetry \
            "install_failure" \
            "$CURRENT_INSTALL_STAGE" \
            "$INSTALL_TELEMETRY_SOURCE" \
            "$INSTALL_TELEMETRY_PACKAGE_REF" \
            "$status"
    fi
}

trap 'record_install_failure "$?"' ERR

# Detect platform
detect_platform() {
    local os arch

    case "$(uname -s)" in
        Darwin) os="darwin" ;;
        Linux) os="linux" ;;
        MINGW*|MSYS*|CYGWIN*) os="windows" ;;
        *) error "Unsupported OS: $(uname -s)"; record_install_failure 1; exit 1 ;;
    esac

    case "$(uname -m)" in
        x86_64|amd64) arch="x86_64" ;;
        arm64|aarch64) arch="arm64" ;;
        *) error "Unsupported architecture: $(uname -m)"; record_install_failure 1; exit 1 ;;
    esac

    # Detect WSL
    if [[ -f /proc/version ]] && grep -qi microsoft /proc/version; then
        warn "Running in WSL (Windows Subsystem for Linux)"
        warn "  - systemd may not be available for background services"
        warn "  - Native service setup requires systemd: longhouse machine repair --repair-service"
        echo ""
    fi

    echo "${os}-${arch}"
}

# Check if command exists
has_command() {
    command -v "$1" &>/dev/null
}

sha256_file() {
    if has_command shasum; then shasum -a 256 "$1" | awk '{print $1}'; else sha256sum "$1" | awk '{print $1}'; fi
}

native_target() {
    case "$(detect_platform)" in
        darwin-arm64) printf 'darwin-arm64' ;;
        linux-x86_64) printf 'linux-x64' ;;
        linux-arm64) printf 'linux-arm64' ;;
        *) error "No native Longhouse release is available for $(detect_platform)"; return 1 ;;
    esac
}

# The Linux release binaries ask the loader for no glibc symbol newer than this
# (GLIBC_FLOOR in .github/workflows/local-runtime-release.yml;
# scripts/tests/installer-first-run.test.sh keeps the two equal).
LONGHOUSE_GLIBC_FLOOR="2.28"

# Print the C library of this Linux machine as "glibc <version>", "musl", or
# nothing when it cannot tell.
detect_linux_libc() {
    local version ldd_out first_line path
    version="$(getconf GNU_LIBC_VERSION 2>/dev/null || true)"
    if [[ "$version" =~ ^glibc\ ([0-9]+\.[0-9]+) ]]; then
        printf 'glibc %s' "${BASH_REMATCH[1]}"
        return 0
    fi
    ldd_out="$(ldd --version 2>&1 || true)"
    first_line="$(printf '%s\n' "$ldd_out" | head -n 1 | tr '[:upper:]' '[:lower:]')"
    if [[ "$first_line" == *musl* ]]; then
        printf 'musl'
        return 0
    fi
    if [[ "$first_line" == *glibc* || "$first_line" == *"gnu libc"* ]] && [[ "$first_line" =~ ([0-9]+\.[0-9]+)[^0-9]*$ ]]; then
        printf 'glibc %s' "${BASH_REMATCH[1]}"
        return 0
    fi
    for path in /lib/ld-musl-*.so.1; do
        [[ -e "$path" ]] && { printf 'musl'; return 0; }
    done
    return 0
}

# Refuse a C library the release binaries cannot run on before anything is
# downloaded: one sentence instead of a loader error later. When the C library
# cannot be told, the install goes on and verify-pair has the last word.
check_linux_libc() {
    [[ "$(uname -s)" == "Linux" ]] || return 0
    [[ -z "${LONGHOUSE_NATIVE_BIN_DIR:-}" ]] || return 0  # a local pair is its own build
    CURRENT_INSTALL_STAGE="libc_check"
    local libc version floor_major floor_minor major minor
    libc="$(detect_linux_libc)"
    if [[ "$libc" == "musl" ]]; then
        error "This system uses musl libc (as Alpine Linux does), but Longhouse needs glibc ${LONGHOUSE_GLIBC_FLOOR} or newer; musl is not supported."
        record_install_failure 1
        exit 1
    fi
    [[ "$libc" == glibc\ * ]] || return 0
    version="${libc#glibc }"
    major="${version%%.*}"; minor="${version#*.}"
    floor_major="${LONGHOUSE_GLIBC_FLOOR%%.*}"; floor_minor="${LONGHOUSE_GLIBC_FLOOR#*.}"
    if (( 10#$major > 10#$floor_major || (10#$major == 10#$floor_major && 10#$minor >= 10#$floor_minor) )); then
        return 0
    fi
    error "This system has glibc ${version}, but Longhouse needs glibc ${LONGHOUSE_GLIBC_FLOOR} or newer (Debian 10, Ubuntu 20.04, RHEL 8 or later)."
    record_install_failure 1
    exit 1
}

# The README and docs show a placeholder address. A pasted placeholder stops the
# install here with the reason, instead of failing to connect at the very end.
reject_placeholder_url() {
    local url="${LONGHOUSE_URL:-}" host
    [[ -n "$url" ]] || return 0
    host="$(printf '%s' "$url" | tr '[:upper:]' '[:lower:]')"
    host="${host#*://}"; host="${host%%/*}"; host="${host##*@}"; host="${host%%:*}"
    case "$host" in
        you.longhouse.ai|example.com|*.example.com|example.org|*.example.org|example.net|*.example.net) ;;
        *) [[ "$url" == *"<"* || "$url" == *">"* ]] || return 0 ;;
    esac
    CURRENT_INSTALL_STAGE="url_check"
    error "LONGHOUSE_URL is still the example address ${url}; set it to your own Longhouse address, or leave it out to install without connecting."
    record_install_failure 1
    exit 1
}

resolve_release_version() {
    if [[ -n "${LONGHOUSE_INSTALL_VERSION:-}" ]]; then printf '%s\n' "${LONGHOUSE_INSTALL_VERSION#v}"; return 0; fi
    local latest_url curl_err
    if ! latest_url="$(curl -fsSIL -o /dev/null -w '%{url_effective}' https://github.com/cipher982/longhouse/releases/latest 2>/dev/null)"; then
        curl_err="$(curl -fsSIL -o /dev/null https://github.com/cipher982/longhouse/releases/latest 2>&1 || true)"
        error "Could not reach GitHub to find the latest Longhouse release: ${curl_err:-no answer}"
        error "  Check this machine's network or proxy (https_proxy), or pin a version with LONGHOUSE_INSTALL_VERSION."
        return 1
    fi
    case "$latest_url" in */releases/tag/v*) printf '%s\n' "${latest_url##*/releases/tag/v}" ;; *) error "Could not find the latest Longhouse release: GitHub sent $latest_url instead of a release tag"; return 1 ;; esac
}

# Download one asset of release v$version. On failure say which asset and why,
# because a bare `curl -f` exit tells the user nothing.
fetch_release_asset() {
    local base_url="$1" asset="$2" out="$3" version="$4" curl_err curl_status http_code
    curl_err="$(curl -fsSL "$base_url/$asset" -o "$out" 2>&1)" && return 0
    curl_status=$?
    http_code="$(printf '%s' "$curl_err" | sed -n 's/.*returned error: \([0-9][0-9][0-9]\).*/\1/p' | head -n 1)"
    if [[ "$http_code" == "404" && "$asset" == "local-runtime-checksums.txt" ]]; then
        error "Longhouse v$version was not found: GitHub has no $asset for that release (HTTP 404)."
        error "  Check the version, or unset LONGHOUSE_INSTALL_VERSION to install the latest release."
    elif [[ "$http_code" == "404" ]]; then
        error "Longhouse v$version does not publish $asset, which this machine needs (HTTP 404)."
    elif [[ -n "$http_code" ]]; then
        error "Could not download $asset of Longhouse v$version: GitHub answered HTTP $http_code."
    else
        error "Could not download $asset of Longhouse v$version: ${curl_err:-curl exited with status $curl_status}"
        error "  Check this machine's network or proxy (https_proxy), then run the installer again."
    fi
    error "  URL: $base_url/$asset"
    return 1
}

verify_release_checksum() {
    local checksums="$1" asset="$2" downloaded="$3" expected actual
    expected="$(awk -v asset="$asset" '$2 == asset || $2 == "*" asset { print $1; exit }' "$checksums")"
    if [[ -z "$expected" ]]; then
        error "The signed checksums of this release list no $asset; refusing to install it."
        return 1
    fi
    actual="$(sha256_file "$downloaded")"
    if [[ "$expected" != "$actual" ]]; then
        error "Checksum mismatch for $asset: the download has sha256 $actual, but the signed checksums say $expected."
        error "  The download was corrupted or changed on the way; run the installer again."
        return 1
    fi
}

# The public half of the key that signs every release's local-runtime-checksums.txt (ECDSA P-256 over
# SHA-256, a DER signature in local-runtime-checksums.txt.sig). Only the release workflow's signing job holds
# the private half, so a release asset changed after publication, the checksums included, fails here.
# config/release-signing-public-key.pem is the canonical copy; scripts/tests/release-signing-key.test.py keeps
# the copies equal.
RELEASE_SIGNING_PUBLIC_KEY='-----BEGIN PUBLIC KEY-----
MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEn3j33x3m5td020kwXvyetwQ02AEZ
/wdLet7tlupiG6iRQDfpzQB7JXouK4uwq0l18qODyh+tsYWMbvQhZSXNzQ==
-----END PUBLIC KEY-----'

# Fail closed unless the release key signed the checksums file for this tag. What it signs is the line
# "longhouse release vX.Y.Z" and then the checksums file, so one release's manifest and signature copied onto
# another tag do not verify there (no downgrade served as an upgrade).
verify_release_signature() {
    local tag="$1" checksums="$2" signature="$3" key_file signed
    if ! has_command openssl; then
        error "openssl is required to verify the Longhouse release signature; install it and run the installer again"
        return 1
    fi
    key_file="$(dirname "$checksums")/release-signing-public-key.pem"
    printf '%s\n' "$RELEASE_SIGNING_PUBLIC_KEY" > "$key_file"
    signed="$checksums.signed"
    { printf 'longhouse release %s\n' "$tag"; cat "$checksums"; } > "$signed"
    openssl dgst -sha256 -verify "$key_file" -signature "$signature" "$signed" >/dev/null 2>&1
}

# Replace the link itself, not the directory it points at. Both supported
# platforms provide an atomic same-filesystem rename with different flags.
replace_native_link() {
    if [[ "$(uname -s)" == "Darwin" ]]; then
        mv -h "$1" "$2"
    else
        mv -T "$1" "$2"
    fi
}

install_native_pair() {
    step "Installing Longhouse"
    CURRENT_INSTALL_STAGE="native_binary_install"
    local target source_dir="${LONGHOUSE_NATIVE_BIN_DIR:-}" version base_url tmp_dir checksums facade_asset engine_asset sqlite_asset sqlite_required
    local native_bin_dir="$HOME/.local/bin" native_root="$HOME/.local/share/longhouse" release_id release_dir legacy_release_id="" legacy_release_dir=""
    local current_link="$native_root/current" next_current existing_facade component component_path facade_link engine_link core_version legacy_conversion=0
    existing_facade="$native_bin_dir/longhouse"
    [[ ! -e "$current_link" || -L "$current_link" ]] || { error "Refusing to replace non-link native current path: $current_link"; return 1; }
    # Recognize our own links even when their previous target needs repair.
    # Other existing files require a working native pair before any mutation.
    for component in longhouse longhouse-engine; do
        component_path="$native_bin_dir/$component"
        if [[ ! -e "$component_path" && ! -L "$component_path" ]]; then continue; fi
        if [[ -L "$component_path" && "$(readlink "$component_path")" == "../share/longhouse/current/$component" ]]; then continue; fi
        if [[ -L "$component_path" || ! -x "$existing_facade" ]] || ! LONGHOUSE_ENGINE_BIN="$native_bin_dir/longhouse-engine" "$existing_facade" verify-pair >/dev/null 2>&1; then
            error "Refusing to overwrite unrecognized native path: $component_path"
            return 1
        fi
        legacy_conversion=1
    done
    target="$(native_target)"; facade_asset="longhouse-${target}"; engine_asset="longhouse-engine-${target}"
    # Stage beside the destination rather than in $TMPDIR: /tmp is often mounted
    # noexec on hardened hosts, and `verify-pair` executes the staged binaries.
    mkdir -p "$native_root" && tmp_dir="$(mktemp -d "$native_root/stage.XXXXXX")" || { error "Cannot create a staging directory under $native_root"; return 1; }
    if [[ -n "$source_dir" ]]; then
        INSTALL_TELEMETRY_SOURCE="local"; INSTALL_TELEMETRY_PACKAGE_REF="$source_dir"; INSTALL_RELEASE_VERSION=""
        [[ -x "$source_dir/longhouse" && -x "$source_dir/longhouse-engine" ]] || { error "LONGHOUSE_NATIVE_BIN_DIR must contain executable longhouse and longhouse-engine binaries"; rm -rf "$tmp_dir"; return 1; }
        cp "$source_dir/longhouse" "$tmp_dir/longhouse"; cp "$source_dir/longhouse-engine" "$tmp_dir/longhouse-engine"
        if [[ -x "$source_dir/longhouse-sqlite3" ]]; then
            cp "$source_dir/longhouse-sqlite3" "$tmp_dir/longhouse-sqlite3"
        fi
    else
        INSTALL_TELEMETRY_SOURCE="release"; version="$(resolve_release_version)"; INSTALL_RELEASE_VERSION="$version"; INSTALL_TELEMETRY_PACKAGE_REF="v$version"; base_url="https://github.com/cipher982/longhouse/releases/download/v${version}"; checksums="$tmp_dir/local-runtime-checksums.txt"; sqlite_asset="longhouse-sqlite3-${target}"
        # v0.1.48 introduced this required asset. Historical releases remain
        # installable for upgrade/rollback; never waive it for newer releases.
        core_version="${version%%[-+]*}"
        [[ "$core_version" =~ ^([0-9]+)\.([0-9]+)\.([0-9]+)$ ]] || { error "Invalid release version: $version"; rm -rf "$tmp_dir"; return 1; }
        sqlite_required=$((10#${BASH_REMATCH[1]} > 0 || 10#${BASH_REMATCH[2]} > 1 || (10#${BASH_REMATCH[2]} == 1 && 10#${BASH_REMATCH[3]} >= 48)))
        info "Downloading Longhouse v$version for $target"
        fetch_release_asset "$base_url" local-runtime-checksums.txt "$checksums" "$version" \
            && fetch_release_asset "$base_url" local-runtime-checksums.txt.sig "$checksums.sig" "$version" \
            || { rm -rf "$tmp_dir"; return 1; }
        verify_release_signature "v$version" "$checksums" "$checksums.sig" || { error "The checksums of Longhouse v$version are not signed by the Longhouse release key; refusing to install"; rm -rf "$tmp_dir"; return 1; }
        fetch_release_asset "$base_url" "$facade_asset" "$tmp_dir/longhouse" "$version" \
            && fetch_release_asset "$base_url" "$engine_asset" "$tmp_dir/longhouse-engine" "$version" \
            && verify_release_checksum "$checksums" "$facade_asset" "$tmp_dir/longhouse" \
            && verify_release_checksum "$checksums" "$engine_asset" "$tmp_dir/longhouse-engine" \
            || { rm -rf "$tmp_dir"; return 1; }
        if [[ "$sqlite_required" == "1" ]]; then
            fetch_release_asset "$base_url" "$sqlite_asset" "$tmp_dir/longhouse-sqlite3" "$version" \
                && verify_release_checksum "$checksums" "$sqlite_asset" "$tmp_dir/longhouse-sqlite3" \
                || { rm -rf "$tmp_dir"; return 1; }
        fi
    fi
    chmod 755 "$tmp_dir/longhouse" "$tmp_dir/longhouse-engine"
    [[ ! -e "$tmp_dir/longhouse-sqlite3" ]] || chmod 755 "$tmp_dir/longhouse-sqlite3"
    local pair_output
    if ! pair_output="$("$tmp_dir/longhouse" verify-pair 2>&1)"; then
        error "The downloaded longhouse and longhouse-engine do not run on this machine: ${pair_output:-verify-pair failed without output}"
        rm -rf "$tmp_dir"
        return 1
    fi
    (
        set -e
        release_id="${version:-local}-${tmp_dir##*/}"
        release_dir="$native_root/releases/$release_id"
        next_current="$native_root/.current-${tmp_dir##*/}"
        local previous_current="$native_root/.previous-${tmp_dir##*/}"
        local predecessor_current="$native_root/.predecessor-current-${tmp_dir##*/}"
        facade_link="$native_bin_dir/.longhouse-native-${tmp_dir##*/}"
        engine_link="$native_bin_dir/.longhouse-engine-native-${tmp_dir##*/}"

        cleanup_native_pair() {
            local status=$? rollback_failed=0 path saved current_target
            trap - EXIT INT TERM
            if [[ "$status" != 0 ]]; then
                # If candidate verification failed after publication, return all
                # linked entries to the predecessor before restoring any files.
                if [[ -n "$legacy_release_dir" && -L "$current_link" && "$(readlink "$current_link")" == "releases/$release_id" ]]; then
                    if ! ln -s "releases/$legacy_release_id" "$predecessor_current" || ! replace_native_link "$predecessor_current" "$current_link"; then
                        error "Native install rollback needs repair; retained files: $tmp_dir $release_dir $legacy_release_dir"
                        return "$status"
                    fi
                fi
                for component in longhouse longhouse-engine; do
                    path="$native_bin_dir/$component"; saved="$tmp_dir/previous-$component"
                    if [[ -L "$path" && "$(readlink "$path")" == "../share/longhouse/current/$component" ]]; then
                        if [[ -e "$saved" || -L "$saved" ]]; then
                            replace_native_link "$saved" "$path" || rollback_failed=1
                        elif [[ -f "$tmp_dir/created-$component" ]]; then
                            rm -f "$path" || rollback_failed=1
                        fi
                    fi
                done
                if [[ -L "$current_link" ]]; then
                    current_target="$(readlink "$current_link")"
                    if [[ "$current_target" == "releases/$release_id" || "$current_target" == "releases/$legacy_release_id" ]]; then
                        if [[ -L "$previous_current" ]]; then
                            replace_native_link "$previous_current" "$current_link" || rollback_failed=1
                        else
                            rm -f "$current_link" || rollback_failed=1
                        fi
                    fi
                fi
                if [[ "$rollback_failed" != 0 ]]; then
                    error "Native install rollback needs repair; retained files: $tmp_dir $release_dir $legacy_release_dir $previous_current"
                    return "$status"
                fi
                rm -rf "$release_dir"
                [[ -z "$legacy_release_dir" ]] || rm -rf "$legacy_release_dir"
            fi
            rm -f "$next_current" "$predecessor_current" "$previous_current" "$facade_link" "$engine_link"
            rm -rf "$tmp_dir"
            return "$status"
        }
        trap cleanup_native_pair EXIT
        trap 'exit 130' INT
        trap 'exit 143' TERM
        mkdir -p "$native_bin_dir" "$release_dir"
        [[ ! -L "$current_link" ]] || ln -s "$(readlink "$current_link")" "$previous_current"
        mv "$tmp_dir/longhouse" "$release_dir/longhouse"
        mv "$tmp_dir/longhouse-engine" "$release_dir/longhouse-engine"
        [[ ! -e "$tmp_dir/longhouse-sqlite3" ]] || mv "$tmp_dir/longhouse-sqlite3" "$release_dir/longhouse-sqlite3"
        "$release_dir/longhouse" verify-pair >/dev/null

        if [[ "$legacy_conversion" == "1" ]]; then
            legacy_release_id="legacy-${tmp_dir##*/}"
            legacy_release_dir="$native_root/releases/$legacy_release_id"
            mkdir -p "$legacy_release_dir"
            cp -pL "$native_bin_dir/longhouse" "$legacy_release_dir/longhouse"
            cp -pL "$native_bin_dir/longhouse-engine" "$legacy_release_dir/longhouse-engine"
            if [[ -L "$existing_facade" && -x "$current_link/longhouse-sqlite3" ]]; then
                cp -pL "$current_link/longhouse-sqlite3" "$legacy_release_dir/longhouse-sqlite3"
            elif [[ -x "$native_bin_dir/longhouse-sqlite3" ]]; then
                cp -pL "$native_bin_dir/longhouse-sqlite3" "$legacy_release_dir/longhouse-sqlite3"
            fi
            "$legacy_release_dir/longhouse" verify-pair >/dev/null

            # Keep both standalone predecessor binaries authoritative while the
            # two public entries are converted. The later current rename then
            # switches both public links to the complete candidate together.
            ln -s "releases/$legacy_release_id" "$predecessor_current"
            replace_native_link "$predecessor_current" "$current_link"
        else
            # A first install and an existing paired install can expose the
            # complete candidate directly. Existing paired installs require
            # this single current rename and no public-link conversion.
            ln -s "releases/$release_id" "$next_current"
            replace_native_link "$next_current" "$current_link"
        fi

        for component in longhouse longhouse-engine; do
            component_path="$native_bin_dir/$component"
            # Existing versioned installs need only the single current rename.
            if [[ -L "$component_path" && "$(readlink "$component_path")" == "../share/longhouse/current/$component" ]]; then continue; fi
            if [[ -e "$component_path" || -L "$component_path" ]]; then
                cp -pP "$component_path" "$tmp_dir/previous-$component"
            else
                touch "$tmp_dir/created-$component"
            fi
            component_path="$native_bin_dir/.$component-native-${tmp_dir##*/}"
            ln -s "../share/longhouse/current/$component" "$component_path"
            replace_native_link "$component_path" "$native_bin_dir/$component"
        done
        if [[ "$legacy_conversion" == "1" ]]; then
            # Both public entries now resolve through the same complete
            # predecessor generation. Only this atomic current rename exposes
            # the new generation to either public entry.
            "$native_bin_dir/longhouse" verify-pair >/dev/null
            ln -s "releases/$release_id" "$next_current"
            replace_native_link "$next_current" "$current_link"
            # Retain the predecessor like any other previous release: an
            # already-running facade may still need its adjacent engine/tool.
        fi
        "$native_bin_dir/longhouse" verify-pair >/dev/null
    )
    export PATH="$native_bin_dir:$PATH"
    emit_installer_telemetry "native_binary_install" "$CURRENT_INSTALL_STAGE" "$INSTALL_TELEMETRY_SOURCE" "$INSTALL_TELEMETRY_PACKAGE_REF" "0"
    success "Longhouse installed: $($native_bin_dir/longhouse build-identity)"
}

# Install the Rust Runtime Host from the same signed release as the native pair.
# The wrapper in ~/.local/bin points at the stable `current` symlink so upgrades
# replace the whole immutable release directory without editing the entrypoint.
install_runtime_host() {
    CURRENT_INSTALL_STAGE="runtime_host_install"
    [[ -n "${LONGHOUSE_NATIVE_BIN_DIR:-}" || -z "$INSTALL_RELEASE_VERSION" ]] && return 0

    step "Installing Runtime Host"
    local target version base_url runtime_root releases_root native_bin_dir tmp_dir archive checksums
    target="$(native_target)"
    version="$INSTALL_RELEASE_VERSION"
    base_url="https://github.com/cipher982/longhouse/releases/download/v${version}"
    runtime_root="$HOME/.local/share/longhouse/runtime"
    releases_root="$runtime_root/releases"
    native_bin_dir="$HOME/.local/bin"
    mkdir -p "$releases_root" "$native_bin_dir" || { error "Cannot create Runtime Host install directories"; return 1; }
    tmp_dir="$(mktemp -d "$runtime_root/stage.XXXXXX")" || { error "Cannot create a Runtime Host staging directory"; return 1; }
    archive="$tmp_dir/longhouse-runtime-${target}.tar.gz"
    checksums="$tmp_dir/local-runtime-checksums.txt"
    if ! fetch_release_asset "$base_url" local-runtime-checksums.txt "$checksums" "$version" \
        || ! fetch_release_asset "$base_url" local-runtime-checksums.txt.sig "$checksums.sig" "$version" \
        || ! verify_release_signature "v$version" "$checksums" "$checksums.sig" \
        || ! fetch_release_asset "$base_url" "longhouse-runtime-${target}.tar.gz" "$archive" "$version" \
        || ! verify_release_checksum "$checksums" "longhouse-runtime-${target}.tar.gz" "$archive"; then
        rm -rf "$tmp_dir"
        return 1
    fi
    publish_runtime_archive "$archive" "$version" "$tmp_dir"
    emit_installer_telemetry "runtime_host_install" "$CURRENT_INSTALL_STAGE" "$INSTALL_TELEMETRY_SOURCE" "$INSTALL_TELEMETRY_PACKAGE_REF" "0"
}

# Call only after verifying a release signature and checksum, or from a local
# source build. Keep the archive on the same filesystem as the current link.
publish_runtime_archive() {
    local archive="$1" version="$2" tmp_dir="$3"
    local runtime_root="$HOME/.local/share/longhouse/runtime" native_bin_dir="$HOME/.local/bin"
    local releases_root="$runtime_root/releases" release_id release_dir current_link wrapper wrapper_tmp
    mkdir -p "$releases_root" "$native_bin_dir" || return 1
    if ! mkdir -p "$tmp_dir/tree" || ! tar -xzf "$archive" -C "$tmp_dir/tree"; then
        error "Could not extract the Runtime Host archive"
        rm -rf "$tmp_dir"
        return 1
    fi
    if [[ ! -x "$tmp_dir/tree/longhouse-server" || ! -x "$tmp_dir/tree/longhouse-normalizer" \
        || ! -f "$tmp_dir/tree/web/dist/index.html" || ! -f "$tmp_dir/tree/config/models.json" ]]; then
        error "The Runtime Host archive is missing its server, normalizer, web UI, or config"
        rm -rf "$tmp_dir"
        return 1
    fi
    if ! "$tmp_dir/tree/longhouse-server" --help >/dev/null 2>&1; then
        error "The downloaded Runtime Host binary does not run on this machine"
        rm -rf "$tmp_dir"
        return 1
    fi

    release_id="${version}-${tmp_dir##*/}"
    release_dir="$releases_root/$release_id"
    if ! mv "$tmp_dir/tree" "$release_dir"; then
        error "Could not publish the Runtime Host release directory"
        rm -rf "$tmp_dir"
        return 1
    fi
    current_link="$runtime_root/current"
    if [[ -d "$current_link" && ! -L "$current_link" ]]; then
        error "Refusing to replace non-link Runtime Host current path: $current_link"
        rm -rf "$tmp_dir" "$release_dir"
        return 1
    fi
    ln -s "releases/$release_id" "$runtime_root/.current-${tmp_dir##*/}"
    replace_native_link "$runtime_root/.current-${tmp_dir##*/}" "$current_link"

    wrapper="$native_bin_dir/longhouse-server"
    if [[ -d "$wrapper" && ! -L "$wrapper" ]]; then
        error "Refusing to replace directory with longhouse-server wrapper: $wrapper"
        rm -rf "$tmp_dir" "$release_dir"
        return 1
    fi
    wrapper_tmp="$native_bin_dir/.longhouse-server-${tmp_dir##*/}"
    cat > "$wrapper_tmp" <<'WRAPPER'
#!/usr/bin/env bash
# Longhouse Runtime Host wrapper (managed by scripts/install.sh).
set -euo pipefail
root="${HOME}/.local/share/longhouse/runtime/current"
export FRONTEND_DIST_DIR="${FRONTEND_DIST_DIR:-$root/web/dist}"
export LONGHOUSE_NORMALIZER_BIN="${LONGHOUSE_NORMALIZER_BIN:-$root/longhouse-normalizer}"
export MODELS_CONFIG_PATH="${MODELS_CONFIG_PATH:-$root/config/models.json}"
export LONGHOUSE_DATA_DIR="${LONGHOUSE_DATA_DIR:-$HOME/.longhouse/data}"
exec "$root/longhouse-server" "$@"
WRAPPER
    chmod 755 "$wrapper_tmp"
    mv -f "$wrapper_tmp" "$wrapper"
    rm -rf "$tmp_dir"
    export PATH="$native_bin_dir:$PATH"
    success "Runtime Host installed: $("$native_bin_dir/longhouse-server" version 2>/dev/null | head -1 || echo "$version")"
}

download_and_install_macos_app_release_asset() {
    local cli_version="$1"
    local asset_name=""
    local base_url=""
    local tmp_dir=""
    local archive_path=""
    local checksums_path=""
    local app_install_dir="${LONGHOUSE_MACOS_APP_INSTALL_DIR:-/Applications}"
    local app_path="$app_install_dir/Longhouse.app"

    [[ "$app_install_dir" == /* ]] || { error "LONGHOUSE_MACOS_APP_INSTALL_DIR must be absolute"; return 1; }
    local extracted_app="" stage_dir="" backup_name=""
    if [[ -e "$app_path" || -L "$app_path" ]]; then
        if [[ -L "$app_path" ]] || [[ "$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$app_path/Contents/Info.plist" 2>/dev/null)" != "ai.longhouse.app" ]]; then
            error "Refusing to replace an unrecognized application: $app_path"
            return 1
        fi
    fi

    case "$(uname -m)" in
        arm64|aarch64)
            asset_name="Longhouse-macos-arm64.zip"
            ;;
        *)
            error "Direct Longhouse.app fallback is only defined for Apple Silicon Macs"
            return 1
            ;;
    esac

    base_url="https://github.com/cipher982/longhouse/releases/download/v${cli_version}"
    tmp_dir="$(mktemp -d)"
    archive_path="$tmp_dir/$asset_name"
    checksums_path="$tmp_dir/local-runtime-checksums.txt"
    extracted_app="$tmp_dir/Longhouse.app"

    info "Downloading Longhouse.app v${cli_version} (${asset_name})"

    if ! fetch_release_asset "$base_url" "$asset_name" "$archive_path" "$cli_version"; then
        rm -rf "$tmp_dir"
        return 1
    fi

    # Integrity check: the release publishes every asset digest in
    # local-runtime-checksums.txt — the same manifest install_native_pair
    # verifies the native pair against. Fail closed: a missing manifest or a
    # missing entry for this asset stops the install before it replaces
    # the destination Longhouse.app.
    if ! fetch_release_asset "$base_url" local-runtime-checksums.txt "$checksums_path" "$cli_version" \
        || ! fetch_release_asset "$base_url" local-runtime-checksums.txt.sig "$checksums_path.sig" "$cli_version"; then
        rm -rf "$tmp_dir"
        return 1
    fi
    if ! verify_release_signature "v${cli_version}" "$checksums_path" "$checksums_path.sig"; then
        rm -rf "$tmp_dir"
        error "The checksums of Longhouse v${cli_version} are not signed by the Longhouse release key; refusing to install"
        return 1
    fi
    if ! verify_release_checksum "$checksums_path" "$asset_name" "$archive_path"; then
        rm -rf "$tmp_dir"
        return 1
    fi
    info "Verified Longhouse.app checksum (sha256)"

    if ! ditto -x -k "$archive_path" "$tmp_dir"; then
        rm -rf "$tmp_dir"
        error "Could not extract Longhouse.app release asset"
        return 1
    fi

    if [[ ! -x "$extracted_app/Contents/MacOS/Longhouse" ]] || [[ "$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$extracted_app/Contents/Info.plist" 2>/dev/null)" != "ai.longhouse.app" ]]; then
        rm -rf "$tmp_dir"
        error "Release asset did not contain a valid Longhouse.app"
        return 1
    fi

    mkdir -p "$app_install_dir"
    stage_dir="$(mktemp -d "$app_install_dir/.longhouse-install.XXXXXX")"
    if ! ditto "$extracted_app" "$stage_dir/Longhouse.app"; then
        rm -rf "$stage_dir" "$tmp_dir"
        error "Could not stage Longhouse.app in $app_install_dir; existing app is unchanged"
        return 1
    fi
    if [[ -d "$app_path" ]]; then
        # Foundation's same-volume replacement preserves the original on
        # failure. A stock macOS interpreter avoids requiring developer tools.
        backup_name=".Longhouse-previous-${stage_dir##*/}.app"
        if ! /usr/bin/osascript -l JavaScript - "$stage_dir/Longhouse.app" "$app_path" "$backup_name" <<'APP_REPLACE'
ObjC.import("Foundation");
function run(argv) {
    const fm = $.NSFileManager.defaultManager;
    const error = Ref(), result = Ref();
    const source = $.NSURL.fileURLWithPath(argv[0]);
    const target = $.NSURL.fileURLWithPath(argv[1]);
    if (!fm.replaceItemAtURLWithItemAtURLBackupItemNameOptionsResultingItemURLError(
        target, source, argv[2], $.NSFileManagerItemReplacementUsingNewMetadataOnly, result, error)) {
        throw new Error(ObjC.unwrap(error[0].description));
    }
}
APP_REPLACE
        then
            if [[ ! -e "$app_path" && -d "$app_install_dir/$backup_name" ]]; then
                mv "$app_install_dir/$backup_name" "$app_path"
            fi
            error "Could not replace Longhouse.app; recovery files retained at $stage_dir and $tmp_dir"
            return 1
        fi
    else
        mv "$stage_dir/Longhouse.app" "$app_path"
    fi
    rm -rf "$stage_dir"

    rm -rf "$tmp_dir"
    success "Longhouse.app installed in $app_install_dir"
    return 0
}

# Longhouse.app only runs from /Applications. An account that cannot write there
# (a standard, non-admin user) still gets the longhouse command and the Machine
# Agent, which need neither; only the app is skipped, decided before anything
# downloads instead of failing in mktemp/ditto halfway through.
MACOS_APP_SKIPPED=0
check_macos_app_destination() {
    [[ "$(uname -s)" == "Darwin" ]] || return 0
    [[ -z "${LONGHOUSE_NATIVE_BIN_DIR:-}" ]] || return 0  # a local pair installs no app
    local app_install_dir="${LONGHOUSE_MACOS_APP_INSTALL_DIR:-/Applications}"
    [[ "$app_install_dir" == /* ]] || return 0  # rejected with its own message later
    if [[ -d "$app_install_dir" ]]; then
        [[ -w "$app_install_dir" ]] && return 0
    elif mkdir -p "$app_install_dir" 2>/dev/null; then
        return 0
    fi
    MACOS_APP_SKIPPED=1
    warn "This account cannot write to $app_install_dir, so Longhouse.app will be skipped."
    warn "  The longhouse command and the Machine Agent install as usual."
}

# Install Longhouse.app into the selected Applications directory on macOS
install_macos_app() {
    if [[ "$(uname -s)" != "Darwin" ]]; then
        return 0
    fi

    CURRENT_INSTALL_STAGE="desktop_app_install"
    step "Installing Longhouse.app"

    if ! has_command longhouse; then
        error "longhouse command not found; cannot install Longhouse.app"
        record_install_failure 1
        exit 1
    fi

    if [[ -z "$INSTALL_RELEASE_VERSION" ]]; then
        info "Skipping Longhouse.app for an explicit local native binary pair"
        return 0
    fi

    if [[ "$MACOS_APP_SKIPPED" == "1" ]]; then
        warn "Skipping Longhouse.app: this account cannot write to ${LONGHOUSE_MACOS_APP_INSTALL_DIR:-/Applications}"
        return 0
    fi

    if ! download_and_install_macos_app_release_asset "$INSTALL_RELEASE_VERSION"; then
        error "Could not install Longhouse.app from the matching native release"
        record_install_failure 1
        exit 1
    fi
}

# Update shell profile for PATH
update_shell_profile() {
    CURRENT_INSTALL_STAGE="shell_path_update"
    step "Updating shell PATH"

    local shell_name
    shell_name=$(basename "$SHELL")

    local profile_updated=false
    local path_line='export PATH="$HOME/.local/bin:$PATH"'

    case "$shell_name" in
        bash)
            local profile="$HOME/.bashrc"
            [[ "$(uname -s)" == "Darwin" ]] && profile="$HOME/.bash_profile"

            if [[ ! -f "$profile" ]]; then
                mkdir -p "$(dirname "$profile")"
                touch "$profile"
            fi

            if ! grep -q ".local/bin" "$profile"; then
                echo "" >> "$profile"
                echo "# Added by Longhouse installer" >> "$profile"
                echo "$path_line" >> "$profile"
                profile_updated=true
                info "Updated $profile"
            fi
            ;;

        zsh)
            local profile="$HOME/.zshrc"
            if [[ ! -f "$profile" ]]; then
                mkdir -p "$(dirname "$profile")"
                touch "$profile"
            fi

            if ! grep -q ".local/bin" "$profile"; then
                echo "" >> "$profile"
                echo "# Added by Longhouse installer" >> "$profile"
                echo "$path_line" >> "$profile"
                profile_updated=true
                info "Updated $profile"
            fi
            ;;

        fish)
            local fish_config="$HOME/.config/fish/config.fish"
            if [[ -f "$fish_config" ]] && ! grep -q ".local/bin" "$fish_config"; then
                echo "" >> "$fish_config"
                echo "# Added by Longhouse installer" >> "$fish_config"
                echo 'fish_add_path $HOME/.local/bin' >> "$fish_config"
                profile_updated=true
                info "Updated $fish_config"
            elif [[ ! -f "$fish_config" ]]; then
                mkdir -p "$HOME/.config/fish"
                echo "# Added by Longhouse installer" > "$fish_config"
                echo 'fish_add_path $HOME/.local/bin' >> "$fish_config"
                profile_updated=true
                info "Created $fish_config"
            fi
            ;;

        *)
            warn "Unknown shell: $shell_name"
            warn "  Add this to your shell profile:"
            warn "  $path_line"
            ;;
    esac

    if $profile_updated; then
        PATH_UPDATED=1
        success "Shell profile updated"
    else
        info "PATH already configured"
    fi
}

# Verify installation
verify_installation() {
    CURRENT_INSTALL_STAGE="verification"
    step "Verifying installation"

    local all_ok=true

    # Check longhouse
    if has_command longhouse; then
        if longhouse verify-pair >/dev/null 2>&1; then
            success "longhouse: native pair verified"
        else
            error "longhouse native pair is invalid"
            all_ok=false
        fi
    else
        error "longhouse not found in PATH"
        all_ok=false
    fi

    if [[ -n "$INSTALL_RELEASE_VERSION" ]]; then
        if has_command longhouse-server && longhouse-server --help >/dev/null 2>&1; then
            success "longhouse-server: Runtime Host verified"
        else
            error "longhouse-server not found or not runnable"
            all_ok=false
        fi
    fi

    # Check claude (optional)
    if has_command claude; then
        success "claude: $(which claude)"
    else
        info "claude: not installed (optional)"
    fi

    if [[ "$(uname -s)" == "Darwin" && -n "$INSTALL_RELEASE_VERSION" && "$MACOS_APP_SKIPPED" != "1" ]]; then
        local app_path="${LONGHOUSE_MACOS_APP_INSTALL_DIR:-/Applications}/Longhouse.app"
        if [[ -d "$app_path" ]]; then
            success "Longhouse.app: $app_path"
        else
            error "Longhouse.app not installed at $app_path"
            all_ok=false
        fi
    fi

    if ! $all_ok; then
        error "Installation verification failed"
        record_install_failure 1
        exit 1
    fi

    # Fresh-shell PATH verification
    verify_fresh_shell_path

    success "All checks passed!"
}

# Verify that longhouse and claude are on PATH in a fresh shell
verify_fresh_shell_path() {
    local shell_name shell_bin profile fresh_path marker_line
    shell_name=$(basename "$SHELL")

    # Resolve absolute shell path from $SHELL (handles Homebrew shells);
    # fall back to /bin/zsh or /bin/bash when $SHELL is unknown.
    case "$shell_name" in
        bash|zsh|fish)
            if [[ -x "$SHELL" ]]; then
                shell_bin="$SHELL"
            elif [[ -x "/bin/$shell_name" ]]; then
                shell_bin="/bin/$shell_name"
            else
                return 0
            fi
            ;;
        *)
            # Unknown shell — try common fallbacks
            if [[ -x /bin/zsh ]]; then
                shell_bin="/bin/zsh"; shell_name="zsh"
            elif [[ -x /bin/bash ]]; then
                shell_bin="/bin/bash"; shell_name="bash"
            else
                return 0
            fi
            ;;
    esac

    case "$shell_name" in
        bash)
            profile="$HOME/.bashrc"
            [[ "$(uname -s)" == "Darwin" ]] && profile="$HOME/.bash_profile"
            ;;
        zsh)
            profile="$HOME/.zshrc"
            ;;
        fish)
            profile="$HOME/.config/fish/config.fish"
            ;;
    esac

    [[ ! -f "$profile" ]] && return 0

    local lh_marker="__LH_PATH__"

    # Source the profile in a subshell with minimal PATH to simulate a fresh terminal.
    # - Profile path passed as positional arg ($1 / $argv[1]) to avoid injection.
    # - Interactive mode (-i) so rc files don't early-return for non-interactive shells.
    # - Marker line isolates PATH from noisy profile output.
    # - Source failure gates the marker print.
    if [[ "$shell_name" == "fish" ]]; then
        marker_line=$(HOME="$HOME" PATH="/usr/bin:/bin:/usr/sbin:/sbin" \
            "$shell_bin" -c \
            'source $argv[1] 2>/dev/null; and echo "'"$lh_marker"'=$PATH"' \
            -- "$profile" 2>/dev/null) || return 0
    else
        marker_line=$(HOME="$HOME" PATH="/usr/bin:/bin:/usr/sbin:/sbin" \
            "$shell_bin" -i -c \
            'source "$1" 2>/dev/null && echo "'"$lh_marker"'=$PATH" || exit 1' \
            _ "$profile" 2>/dev/null) || return 0
    fi

    # Extract the PATH value from the marker line (ignore any other output)
    fresh_path=""
    while IFS= read -r line; do
        if [[ "$line" == "${lh_marker}="* ]]; then
            fresh_path="${line#"${lh_marker}="}"
            break
        fi
    done <<< "$marker_line"

    [[ -z "$fresh_path" ]] && return 0

    # Check longhouse — exact segment matching with delimiters
    local longhouse_path
    longhouse_path=$(which longhouse 2>/dev/null) || true
    if [[ -n "$longhouse_path" ]]; then
        local longhouse_dir
        longhouse_dir=$(dirname "$longhouse_path")
        if ! grep -qF ":${longhouse_dir}:" <<< ":${fresh_path}:"; then
            warn "'longhouse' won't be on PATH in a new terminal"
            warn "  Fix: echo 'export PATH=\"$longhouse_dir:\$PATH\"' >> $profile"
            warn "  Then: source $profile"
        fi
    fi

    # Check claude (optional) — exact segment matching with delimiters
    local claude_path
    claude_path=$(which claude 2>/dev/null) || true
    if [[ -n "$claude_path" ]]; then
        local claude_dir
        claude_dir=$(dirname "$claude_path")
        if ! grep -qF ":${claude_dir}:" <<< ":${fresh_path}:"; then
            warn "'claude' won't be on PATH in a new terminal"
            warn "  Fix: echo 'export PATH=\"$claude_dir:\$PATH\"' >> $profile"
            warn "  Then: source $profile"
        fi
    fi
}

# Print final instructions
print_success() {
    local is_macos=0
    if [[ "$(uname -s)" == "Darwin" ]]; then
        is_macos=1
    fi

    echo ""
    if [[ -n "$CONNECT_FAILED_URL" ]]; then
        echo -e "${YELLOW}${BOLD}"
        echo "============================================"
        echo "  Longhouse installed, but not connected"
        echo "============================================"
    else
        echo -e "${GREEN}${BOLD}"
        echo "============================================"
        echo "  Longhouse installed successfully!"
        echo "============================================"
    fi
    echo -e "${NC}"
    echo ""
    if [[ "$MACOS_APP_SKIPPED" == "1" && "$is_macos" == "1" ]]; then
        local app_dir="${LONGHOUSE_MACOS_APP_INSTALL_DIR:-/Applications}"
        echo "Longhouse.app was not installed: this account cannot write to ${app_dir}."
        echo "  To add it later, an administrator can open Longhouse-macos-arm64.dmg from"
        echo "  https://github.com/cipher982/longhouse/releases/tag/v${INSTALL_RELEASE_VERSION}"
        echo "  and drag Longhouse.app into Applications, or run this installer from an administrator account."
        echo ""
    fi
    if [[ -n "$CONNECT_FAILED_URL" ]]; then
        echo "Next, finish connecting this machine to ${CONNECT_FAILED_URL}:"
        echo "  ${CONNECT_FAILED_NEXT}"
        echo "  Then check it: longhouse local-health --json"
    elif [[ "$CONNECTED_THIS_MACHINE" == "1" ]]; then
        echo "Next:"
        [[ "$AGENT_UNCONFIRMED" != "1" ]] || echo "  First run longhouse local-health --json: the Machine Agent has not confirmed it is healthy yet."
        echo "  Open Longhouse, start a session, and pick this machine."
        echo "  Sign in to each coding agent from the launcher's 'Sign in' button."
    elif [[ -n "$CONNECT_PENDING_URL" ]]; then
        echo "Next, connect this machine to ${CONNECT_PENDING_URL}:"
        echo "  On a desktop: longhouse auth --url ${CONNECT_PENDING_URL} && longhouse machine repair --repair-service"
        echo "  On a server:  run the command from ${CONNECT_PENDING_URL}/settings/devices"
    elif [[ "$is_macos" == "1" && "$MACOS_APP_SKIPPED" != "1" ]]; then
        if [[ "$APP_OPENED" == "1" ]]; then
            echo "Longhouse.app is open. Continue there:"
        else
            echo "Next, open ${LONGHOUSE_MACOS_APP_INSTALL_DIR:-/Applications}/Longhouse.app:"
        fi
        echo "  Search this Mac's past sessions, or connect and choose which projects sync."
        echo "  Nothing uploads until you choose."
        echo ""
        echo "To look around with sample sessions instead: longhouse-server serve --demo"
    else
        echo "Try it with sample sessions:"
        echo "  longhouse-server serve --demo      then open http://127.0.0.1:8080"
        echo ""
        echo "Connect your own when you are ready. Nothing uploads until you do:"
        echo "  1. Run longhouse auth --url <your Longhouse address>"
        echo "  2. Run longhouse machine repair --repair-service"
        echo "  Only sessions you start after that sync. For older ones: longhouse machine scope --since all"
        if has_command claude; then
            # Claude Console turns stay unavailable until the native lifecycle
            # hook is installed; nothing else tells a Linux user that.
            echo "  3. Run longhouse claude configure   (enables Claude Console sessions on this machine)"
        fi
    fi
    if has_command claude; then
      echo ""
      echo "Later, when you want control after launch:"
      echo "  longhouse claude"
    elif has_command codex; then
        echo ""
        echo "Later, when you want control after launch:"
        echo "  longhouse codex"
    fi
    echo ""
    echo "Native device commands:"
    echo "  longhouse auth              Connect this machine (browser approval)"
    echo "  longhouse local-health --json"
    echo "  longhouse machine repair --dry-run"
    echo "  longhouse machine scope     Choose which existing sessions are imported"
    echo "  longhouse uninstall         Remove Longhouse and revoke this machine's token"
    echo ""
    echo "For help: longhouse --help"
    echo "Docs: https://github.com/cipher982/longhouse#readme"
    echo ""

    # Remind about new shell if PATH was updated
    if [[ "$PATH_UPDATED" == "1" ]]; then
        warn "Open a new terminal or run: source ~/.$(basename "$SHELL")rc"
    fi
}

# A Runtime Host's first screen hands out
#   curl -fsSL https://get.longhouse.ai/install.sh | LONGHOUSE_URL=<its origin> bash
# so this machine learns its Runtime Host here and nothing later has to ask
# for it: the address is stored before anything else, and `longhouse auth`
# and Longhouse.app's setup read it back. Then connect: headlessly when the
# Devices page's server line also passed LONGHOUSE_DEVICE_TOKEN, otherwise
# through the browser approval of `longhouse auth` when a browser can open here.
CONNECTED_THIS_MACHINE=0
APP_OPENED=0
AGENT_UNCONFIRMED=0
CONNECT_PENDING_URL=""
# Set when connecting failed: the address, and the one command that finishes it.
CONNECT_FAILED_URL=""
CONNECT_FAILED_NEXT=""

# Record the Runtime Host address on a machine that has no machine state yet.
# An existing state file belongs to `longhouse auth`, which rewrites the URL
# itself once it connects.
remember_runtime_url() {
    local url="$1"
    local machine_dir="${LONGHOUSE_HOME:-$HOME/.longhouse}/machine"
    [[ -e "$machine_dir/state.json" ]] && return 0
    mkdir -p "$machine_dir"
    chmod 700 "$machine_dir" 2>/dev/null || true
    (umask 077 && printf '{\n  "schema_version": 1,\n  "runtime_url": "%s",\n  "written_by": "installer"\n}\n' "$url" > "$machine_dir/state.json")
}

# The browser approval hands a code back to a listener on this machine's
# loopback, so the browser has to open here, not on the far side of SSH.
can_approve_in_browser() {
    [[ -z "${SSH_CONNECTION:-}${SSH_TTY:-}" ]] || return 1
    [[ "$(uname -s)" == "Darwin" ]] && return 0
    [[ -n "${DISPLAY:-}${WAYLAND_DISPLAY:-}" ]] && has_command xdg-open
}

connect_this_machine() {
    [[ -n "${LONGHOUSE_URL:-}" ]] || return 0
    CURRENT_INSTALL_STAGE="connect"
    local url="${LONGHOUSE_URL%/}"
    # A bad address must not undo an install that already worked.
    if [[ ! "$url" =~ ^https?://[^[:space:]\"\\]+$ ]]; then
        warn "Ignoring LONGHOUSE_URL, which is not an http(s) address: ${LONGHOUSE_URL}"
        return 0
    fi
    if app_finishes_setup; then
        remember_runtime_url "$url" || warn "Could not store ${url} in this machine's Longhouse state"
        return 0
    fi
    step "Connecting this machine to ${url}"
    local longhouse_bin="$HOME/.local/bin/longhouse"
    local machine_name="${LONGHOUSE_MACHINE_NAME:-$(hostname -s 2>/dev/null || hostname)}"
    if [[ -n "${LONGHOUSE_DEVICE_TOKEN:-}" ]]; then
        # A device token already names its device, and `longhouse auth` adopts
        # that name from the Runtime Host. Only an explicit
        # LONGHOUSE_MACHINE_NAME is passed on, so auth can refuse a mismatch.
        local device_args=()
        [[ -n "${LONGHOUSE_MACHINE_NAME:-}" ]] && device_args=(--device "$LONGHOUSE_MACHINE_NAME")
        if ! "$longhouse_bin" auth --url "$url" ${device_args[@]+"${device_args[@]}"}; then
            error "Could not connect this machine to ${url} with that device token (the reason is printed above)."
            CONNECT_FAILED_URL="$url"
            CONNECT_FAILED_NEXT="Create a new server command at ${url}/settings/devices and run it here, or run: longhouse auth --url ${url} && longhouse machine repair --repair-service"
            return 1
        fi
    else
        remember_runtime_url "$url" || warn "Could not store ${url} in this machine's Longhouse state"
        if ! can_approve_in_browser; then
            CONNECT_PENDING_URL="$url"
            warn "No browser here to approve this machine."
            warn "  Create a server command at ${url}/settings/devices and run it on this machine."
            return 0
        fi
        info "Approve this machine in the browser page that opens (Ctrl-C to finish later)."
        # Ctrl-C ends only the wait for approval; the install already worked.
        local approved=1
        trap ':' INT
        "$longhouse_bin" auth --url "$url" --device "$machine_name" || approved=0
        trap - INT
        if [[ "$approved" != "1" ]]; then
            CONNECT_PENDING_URL="$url"
            warn "This machine is not connected yet."
            return 0
        fi
    fi
    # `machine repair` exits 0 whatever it found, and prints its verdict as the
    # first line, "<headline> (<state>)". Read the verdict: without it a box
    # with no systemd user session (a container, WSL, `sudo -u` without a
    # login) reports "Connected" while nothing will ever ship.
    local repair_log repair_status=0
    repair_log="$(mktemp)"
    "$longhouse_bin" machine repair --repair-service 2>&1 | tee "$repair_log" || repair_status=$?
    # The verdict is the first line that ends in "(<state>)"; progress lines before it do not.
    local repair_state
    repair_state="$(grep -Eo '\([a-z_]+\)[[:space:]]*$' "$repair_log" | head -n 1 | tr -d '() ' || true)"
    if [[ "$repair_status" != 0 ]] || [[ "$repair_state" == "failed" || "$repair_state" == rejected_* ]]; then
        rm -f "$repair_log"
        error "Stored credentials, but the Machine Agent service did not start, so nothing will sync yet."
        error "On Linux it needs a systemd user session (log in over SSH or a desktop, not su or sudo -u)."
        error "Fix that, then run: longhouse machine repair --repair-service"
        error "With no systemd at all (a container), keep this running instead: longhouse-engine connect"
        CONNECT_FAILED_URL="$url"
        CONNECT_FAILED_NEXT="Fix the service problem printed above, then run: longhouse machine repair --repair-service"
        return 1
    fi
    local repair_pending=0
    # No verdict at all (it printed nothing usable) is not proof either.
    if [[ -z "$repair_state" || "$repair_state" == "recovery_pending" ]]; then
        repair_pending=1
    fi
    rm -f "$repair_log"
    if has_command claude; then
        "$longhouse_bin" claude configure >/dev/null 2>&1 || warn "Could not configure Claude hooks; run: longhouse claude configure"
    fi
    if has_command loginctl && ! loginctl show-user "$(id -un)" -p Linger 2>/dev/null | grep -q "yes"; then
        warn "Run 'sudo loginctl enable-linger $(id -un)' so the Machine Agent keeps running after you log out"
    fi
    CONNECTED_THIS_MACHINE=1
    [[ "$repair_pending" != "1" ]] || AGENT_UNCONFIRMED=1
    # The name auth stored is the token's own; report that one.
    local stored_name
    stored_name="$(sed -n 's/^ *"machine_name": *"\([^"]*\)".*/\1/p' "${LONGHOUSE_HOME:-$HOME/.longhouse}/machine/state.json" 2>/dev/null | head -n 1 || true)"
    if [[ "$repair_pending" == "1" ]]; then
        # The service started but produced no fresh health evidence in the repair's wait
        # (a slow first start, or the engine refused to start): not proof that anything ships.
        warn "Connected as ${stored_name:-$machine_name}, but the Machine Agent has not confirmed it is healthy yet."
        warn "  Check in a minute: longhouse local-health --json"
    else
        success "Connected as ${stored_name:-$machine_name}; its sessions will appear in the timeline"
    fi
}

# Longhouse.app finishes setup on a Mac someone is sitting at: it connects in the
# browser and asks, project by project, what may sync. Not over SSH, not with a
# device token, not where the app could not be installed, and not on a Mac that
# is already connected.
app_finishes_setup() {
    [[ "$(uname -s)" == "Darwin" && "$MACOS_APP_SKIPPED" != "1" && -n "$INSTALL_RELEASE_VERSION" ]] || return 1
    [[ -z "${LONGHOUSE_DEVICE_TOKEN:-}" && -z "${LONGHOUSE_IMPORT_SCOPE:-}" ]] || return 1
    [[ ! -e "${LONGHOUSE_HOME:-$HOME/.longhouse}/machine/device-token" ]] || return 1
    can_approve_in_browser && [[ -t 1 ]]
}

# Choose which existing local history the Machine Agent may import, before it
# can start: old transcripts can hold code and secrets from any project someone
# ever ran an agent in. An installation that connects nothing has nowhere to
# send them, so it neither asks nor records an answer. Order of authority: an
# explicit LONGHOUSE_IMPORT_SCOPE (now, all, or a date), a choice made here
# before, Longhouse.app, a question when a terminal is available, and otherwise
# only sessions that start from now on.
choose_import_scope() {
    CURRENT_INSTALL_STAGE="import_scope"
    local longhouse_bin="$HOME/.local/bin/longhouse"
    local state_home="${LONGHOUSE_HOME:-$HOME/.longhouse}"
    local scope_file="$state_home/machine/import-scope.json"
    if [[ -n "${LONGHOUSE_IMPORT_SCOPE:-}" ]]; then
        step "Choosing what history to import"
        if "$longhouse_bin" machine scope --since "$LONGHOUSE_IMPORT_SCOPE"; then
            return 0
        fi
        error "LONGHOUSE_IMPORT_SCOPE must be now, all, or a date like 2026-09-01"
        return 1
    fi
    [[ ! -f "$state_home/agent/longhouse-shipper.db" ]] || return 0
    if [[ -f "$scope_file" ]]; then
        # Until v0.1.111 an install with no terminal recorded "all" for a person
        # who was never asked, and a later connect kept it. A machine that has
        # sent nothing yet is asked properly instead.
        if grep -q '"since": null' "$scope_file" && grep -q '"chosen_via": "cli"' "$scope_file"; then
            rm -f "$scope_file"
        else
            return 0
        fi
    fi
    [[ -n "${LONGHOUSE_URL:-}" ]] || return 0
    ! app_finishes_setup || return 0
    step "Choosing what history to import"
    if ! "$longhouse_bin" machine scope --help >/dev/null 2>&1; then
        warn "This Longhouse release predates import scopes: it imports ALL existing session history once connected."
        warn "Install a newer release before connecting a computer whose old sessions you do not want uploaded."
        return 0
    fi
    # `curl | bash` reads the script from stdin, so ask on the terminal itself.
    if { : < /dev/tty; } 2>/dev/null; then
        if "$longhouse_bin" machine scope --prompt < /dev/tty; then
            return 0
        fi
        warn "No choice recorded."
    fi
    if "$longhouse_bin" machine scope --since now; then
        info "To import older sessions too: longhouse machine scope --since all  (or a date, or --project FOLDER)"
    else
        warn "Could not write the import choice. The Machine Agent will import only sessions that start from now on."
    fi
}

# Main installation flow
main() {
    # Longhouse.app following the Machine Agent to a newer release: the app alone,
    # which is not an install of Longhouse and is not counted as one.
    if [[ "${LONGHOUSE_COMPONENTS:-}" == "app" ]]; then
        [[ "$(uname -s)" == "Darwin" ]] || { error "Longhouse.app runs only on macOS"; return 1; }
        check_macos_app_destination
        [[ "$MACOS_APP_SKIPPED" != "1" ]] || return 1
        download_and_install_macos_app_release_asset "$(resolve_release_version)"
        return
    fi

    echo -e "${BOLD}"
    cat <<'BANNER'
  _                      _
 | |    ___  _ __   __ _| |__   ___  _   _ ___  ___
 | |   / _ \| '_ \ / _` | '_ \ / _ \| | | / __|/ _ \
 | |__| (_) | | | | (_| | | | | (_) | |_| \__ \  __/
 |_____\___/|_| |_|\__, |_| |_|\___/ \__,_|___/\___|
                   |___/
BANNER
    echo -e "${NC}"
    echo "One-liner installer v1.0"
    echo ""
    if ! telemetry_enabled; then
        info "Anonymous install telemetry disabled"
    else
        info "Anonymous install telemetry is enabled (set LONGHOUSE_TELEMETRY=0 or DO_NOT_TRACK=1 to disable)"
        info "Telemetry excludes prompts, paths, secrets, and session contents"
    fi
    echo ""
    reject_placeholder_url

    local platform
    platform=$(detect_platform)
    info "Platform: $platform"
    emit_installer_telemetry "install_attempt" "installer_start" "" "" "0"
    check_linux_libc
    check_macos_app_destination

    install_native_pair
    # Longhouse.app runs its own bundled copy of this script for the command-line
    # pair alone, and does the rest of setup itself.
    if [[ "${LONGHOUSE_COMPONENTS:-}" != "device" ]]; then
        install_runtime_host
        install_macos_app
    fi

    # Update PATH in shell profile
    update_shell_profile

    # Verify everything works
    verify_installation

    if [[ "${LONGHOUSE_COMPONENTS:-}" == "device" ]]; then
        INSTALL_COMPLETED=1
        return 0
    fi

    # Decide what history may leave this machine before the agent can start.
    choose_import_scope

    # Connect and start the Machine Agent when the command carried this
    # machine's Runtime Host address (and, for a server, a device token). The
    # install itself already worked, so a failed connect still prints the next
    # steps, and then exits non-zero.
    local connect_status=0
    connect_this_machine || connect_status=$?
    if [[ "$connect_status" != 0 ]]; then
        record_install_failure "$connect_status"
    fi

    INSTALL_COMPLETED=1
    if app_finishes_setup; then
        APP_OPENED=1
        open "${LONGHOUSE_MACOS_APP_INSTALL_DIR:-/Applications}/Longhouse.app" || APP_OPENED=0
    fi
    print_success
    if [[ "$connect_status" != 0 ]]; then
        error "Longhouse is installed, but connecting this machine to ${CONNECT_FAILED_URL:-${LONGHOUSE_URL:-its Runtime Host}} failed; the steps above finish it."
        exit "$connect_status"
    fi
}

# Support direct invocation and curl | bash. The source refresh imports
# publish_runtime_archive in a subshell.
if [[ "${BASH_SOURCE[0]:-$0}" == "$0" ]]; then
    main "$@"
fi

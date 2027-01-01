#!/usr/bin/env bash
# scripts/install.sh installs a release only when the release key signed its checksums file and every binary
# matches it, and says which asset failed and why when one is missing or corrupt. The release is a local
# directory behind a fake curl, signed by a test key that a copy of the installer pins in place of the real
# one (the real private key exists only in the release workflow). Also covers a Mac account that cannot
# write /Applications: the native pair installs, only Longhouse.app is skipped.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
TEST_ROOT="$(mktemp -d)"
trap 'rm -rf "$TEST_ROOT"' EXIT
VERSION=9.9.9

case "$(uname -s)-$(uname -m)" in
    Linux-x86_64) TARGET=linux-x64 ;;
    Linux-aarch64 | Linux-arm64) TARGET=linux-arm64 ;;
    Darwin-arm64) TARGET=darwin-arm64 ;;
    *) echo "SKIP: no native release target for $(uname -s)-$(uname -m)"; exit 0 ;;
esac
command -v openssl >/dev/null || { echo "FAIL: openssl is required" >&2; exit 1; }

# The test signing key, and an installer that pins its public half.
openssl ecparam -name prime256v1 -genkey -noout -out "$TEST_ROOT/key.pem" 2>/dev/null
openssl pkey -in "$TEST_ROOT/key.pem" -pubout -out "$TEST_ROOT/pub.pem" 2>/dev/null
python3 - "$ROOT_DIR/scripts/install.sh" "$TEST_ROOT/pub.pem" "$TEST_ROOT/install.sh" <<'PY'
import re, sys
from pathlib import Path
source, key, out = sys.argv[1:]
text = Path(source).read_text()
pinned = re.compile(r"(RELEASE_SIGNING_PUBLIC_KEY=')-----BEGIN PUBLIC KEY-----\n.*?-----END PUBLIC KEY-----(')", re.S)
text, count = pinned.subn(lambda m: m.group(1) + Path(key).read_text().strip() + m.group(2), text)
assert count == 1, count
Path(out).write_text(text)
PY

# Fake curl: serves https://github.com/cipher982/longhouse/releases/download/v$VERSION/<name> from $FAKE_RELEASE_DIR,
# answers anything else the way `curl -fsS` reports a 404, and logs every URL asked for.
mkdir -p "$TEST_ROOT/fakebin" "$TEST_ROOT/macbin"
cat > "$TEST_ROOT/fakebin/curl" <<'EOF'
#!/usr/bin/env bash
url="" out=""
while [[ $# -gt 0 ]]; do
    case "$1" in
        -o) out="$2"; shift 2 ;;
        -*) shift ;;
        *) url="$1"; shift ;;
    esac
done
name="${url##*/}"
printf '%s\n' "$url" >> "$FAKE_RELEASE_DIR.requests"
if [[ "$url" != "https://github.com/cipher982/longhouse/releases/download/v$FAKE_VERSION/$name" || ! -f "$FAKE_RELEASE_DIR/$name" ]]; then
    echo "curl: (22) The requested URL returned error: 404" >&2
    exit 22
fi
if [[ -n "$out" ]]; then cp "$FAKE_RELEASE_DIR/$name" "$out"; else cat "$FAKE_RELEASE_DIR/$name"; fi
EOF
chmod 755 "$TEST_ROOT/fakebin/curl"

# A Mac seen from any host: uname says Darwin arm64, and BSD `mv -h` becomes GNU `mv -T` where mv is GNU.
cat > "$TEST_ROOT/macbin/uname" <<'EOF'
#!/bin/sh
case "$1" in -s) echo Darwin ;; -m) echo arm64 ;; *) echo Darwin ;; esac
EOF
cat > "$TEST_ROOT/macbin/mv" <<'EOF'
#!/usr/bin/env bash
if [[ "${1:-}" == "-h" ]] && /bin/mv --version >/dev/null 2>&1; then shift; exec /bin/mv -T "$@"; fi
exec /bin/mv "$@"
EOF
chmod 755 "$TEST_ROOT/macbin/uname" "$TEST_ROOT/macbin/mv"

# What the release job signs: the tag line, then the manifest.
sign_release() {
    local dir="$1" tag="$2"
    { printf 'longhouse release %s\n' "$tag"; cat "$dir/local-runtime-checksums.txt"; } > "$TEST_ROOT/signed"
    openssl dgst -sha256 -sign "$TEST_ROOT/key.pem" -out "$dir/local-runtime-checksums.txt.sig" "$TEST_ROOT/signed"
}

make_release() {
    local dir="$TEST_ROOT/release-$1" TARGET="${2:-$TARGET}"
    mkdir -p "$dir"
    cat > "$dir/longhouse-$TARGET" <<'EOF'
#!/usr/bin/env bash
case "${1:-}" in
    verify-pair) exit 0 ;;
    build-identity) echo "longhouse 9.9.9 (test)" ;;
    *) exit 0 ;;
esac
EOF
    printf '#!/usr/bin/env bash\nexit 0\n' > "$dir/longhouse-engine-$TARGET"
    printf '#!/usr/bin/env bash\nexit 0\n' > "$dir/longhouse-sqlite3-$TARGET"
    local runtime_stage="$dir/runtime-stage"
    mkdir -p "$runtime_stage/web/dist" "$runtime_stage/config"
    cat > "$runtime_stage/longhouse-server" <<'EOF'
#!/usr/bin/env bash
exit 0
EOF
    cp "$runtime_stage/longhouse-server" "$runtime_stage/longhouse-normalizer"
    chmod 755 "$runtime_stage/longhouse-server" "$runtime_stage/longhouse-normalizer"
    printf '<html></html>\n' > "$runtime_stage/web/dist/index.html"
    printf '{}\n' > "$runtime_stage/config/models.json"
    printf '{}\n' > "$runtime_stage/build_identity.json"
    tar -czf "$dir/longhouse-runtime-$TARGET.tar.gz" -C "$runtime_stage" .
    (cd "$dir" && sha256sum "longhouse-$TARGET" "longhouse-engine-$TARGET" "longhouse-sqlite3-$TARGET" "longhouse-runtime-$TARGET.tar.gz" 2>/dev/null \
        || shasum -a 256 "longhouse-$TARGET" "longhouse-engine-$TARGET" "longhouse-sqlite3-$TARGET" "longhouse-runtime-$TARGET.tar.gz") > "$dir/local-runtime-checksums.txt"
    sign_release "$dir" "v$VERSION"
    echo "$dir"
}

run_installer() {
    local name="$1" release="$2" home_dir="$TEST_ROOT/home-$1"
    shift 2
    mkdir -p "$home_dir"
    set +e
    env -i HOME="$home_dir" LONGHOUSE_HOME="$home_dir/.longhouse" LONGHOUSE_TELEMETRY=0 TMPDIR="$TEST_ROOT" \
        PATH="$TEST_ROOT/fakebin:/usr/bin:/bin:/usr/sbin:/sbin" SHELL=/bin/bash \
        LONGHOUSE_INSTALL_VERSION="$VERSION" FAKE_VERSION="$VERSION" FAKE_RELEASE_DIR="$release" \
        "$@" \
        bash "$TEST_ROOT/install.sh" >"$TEST_ROOT/$name.log" 2>&1
    STATUS=$?
    set -e
}

fail() { printf 'FAIL: %s\n' "$1" >&2; sed -e 's/\x1b\[[0-9;]*m//g' "$TEST_ROOT/$2.log" >&2; exit 1; }
installed() { [[ -e "$TEST_ROOT/home-$1/.local/share/longhouse/current/longhouse-engine" ]]; }

# 1. a signed release whose binaries match installs
good="$(make_release good)"
run_installer good "$good"
[[ "$STATUS" == 0 ]] || fail "a correctly signed release did not install" good
installed good || fail "no native pair after a successful install" good
[[ -L "$TEST_ROOT/home-good/.local/share/longhouse/runtime/current" ]] || fail "no Runtime Host release link" good
HOME="$TEST_ROOT/home-good" "$TEST_ROOT/home-good/.local/bin/longhouse-server" --help || fail "installed Runtime Host wrapper does not run" good

# 2. a checksums file changed after signing is refused before anything is installed
tampered="$(make_release tampered-checksums)"
printf '%s  longhouse-%s\n' "$(printf 0%.0s {1..64})" "$TARGET" >> "$tampered/local-runtime-checksums.txt"
run_installer tampered-checksums "$tampered"
[[ "$STATUS" != 0 ]] || fail "installed although the checksums file was changed after signing" tampered-checksums
grep -q "not signed by the Longhouse release key" "$TEST_ROOT/tampered-checksums.log" || fail "no signature error" tampered-checksums
! installed tampered-checksums || fail "a native pair was installed from a tampered release" tampered-checksums

# 3. a release without a signature is refused
unsigned="$(make_release unsigned)"
rm "$unsigned/local-runtime-checksums.txt.sig"
run_installer unsigned "$unsigned"
[[ "$STATUS" != 0 ]] || fail "installed a release with no signature" unsigned
! installed unsigned || fail "a native pair was installed from an unsigned release" unsigned

# 4. a binary swapped after signing fails its checksum
swapped="$(make_release swapped-binary)"
printf '#!/usr/bin/env bash\necho pwned\n' > "$swapped/longhouse-engine-$TARGET"
run_installer swapped-binary "$swapped"
[[ "$STATUS" != 0 ]] || fail "installed a binary that does not match the signed checksums" swapped-binary
grep -q "Checksum mismatch for longhouse-engine-$TARGET" "$TEST_ROOT/swapped-binary.log" || fail "no checksum error" swapped-binary
grep -q "corrupted or changed on the way" "$TEST_ROOT/swapped-binary.log" || fail "the checksum error does not say what it means" swapped-binary
! installed swapped-binary || fail "a native pair was installed with a swapped binary" swapped-binary

# 5. another release's manifest and signature, attached to this tag, are refused (a downgrade served as v9.9.9)
replayed="$(make_release replayed-tag)"
sign_release "$replayed" "v9.9.8"
run_installer replayed-tag "$replayed"
[[ "$STATUS" != 0 ]] || fail "installed a release whose signature names another tag" replayed-tag
grep -q "not signed by the Longhouse release key" "$TEST_ROOT/replayed-tag.log" || fail "no signature error" replayed-tag
! installed replayed-tag || fail "a native pair was installed from another tag's manifest" replayed-tag

# 6. a version that was never released names the version and the missing file, not a bare exit
run_installer no-such-release "$TEST_ROOT/release-does-not-exist"
[[ "$STATUS" != 0 ]] || fail "installed a release that does not exist" no-such-release
grep -q "Longhouse v$VERSION was not found" "$TEST_ROOT/no-such-release.log" || fail "no reason for a release that does not exist" no-such-release
grep -q "HTTP 404" "$TEST_ROOT/no-such-release.log" || fail "the missing-release error does not name the HTTP status" no-such-release

# 7. a release missing this machine's binary names that asset
missing="$(make_release missing-asset)"
rm "$missing/longhouse-engine-$TARGET"
run_installer missing-asset "$missing"
[[ "$STATUS" != 0 ]] || fail "installed a release without its engine" missing-asset
grep -q "does not publish longhouse-engine-$TARGET" "$TEST_ROOT/missing-asset.log" || fail "the missing asset is not named" missing-asset
! installed missing-asset || fail "a native pair was installed without its engine" missing-asset

# 8. a signed manifest without an entry for an asset is refused by name
unlisted="$(make_release unlisted-asset)"
grep -v "longhouse-engine-$TARGET" "$unlisted/local-runtime-checksums.txt" > "$unlisted/checksums.tmp"
cat "$unlisted/checksums.tmp" > "$unlisted/local-runtime-checksums.txt"
sign_release "$unlisted" "v$VERSION"
run_installer unlisted-asset "$unlisted"
[[ "$STATUS" != 0 ]] || fail "installed an asset the signed checksums do not list" unlisted-asset
grep -q "list no longhouse-engine-$TARGET" "$TEST_ROOT/unlisted-asset.log" || fail "the unlisted asset is not named" unlisted-asset

# 9. a Mac account that cannot write the Applications folder still gets the native pair; only the app is skipped
mac_release="$(make_release mac-readonly darwin-arm64)"
: > "$TEST_ROOT/not-a-directory"
run_installer mac-readonly "$mac_release" \
    PATH="$TEST_ROOT/macbin:$TEST_ROOT/fakebin:/usr/bin:/bin:/usr/sbin:/sbin" \
    LONGHOUSE_MACOS_APP_INSTALL_DIR="$TEST_ROOT/not-a-directory/Applications"
[[ "$STATUS" == 0 ]] || fail "a non-admin Mac install failed instead of skipping Longhouse.app" mac-readonly
installed mac-readonly || fail "no native pair on a non-admin Mac" mac-readonly
grep -q "Longhouse.app was not installed" "$TEST_ROOT/mac-readonly.log" || fail "no note that Longhouse.app was skipped" mac-readonly
grep -q "Longhouse-macos-arm64.dmg" "$TEST_ROOT/mac-readonly.log" || fail "the note does not say how to get Longhouse.app" mac-readonly
grep -q "longhouse setup --url" "$TEST_ROOT/mac-readonly.log" || fail "no command-line next step without the app" mac-readonly
! grep -q "Open .*Longhouse.app" "$TEST_ROOT/mac-readonly.log" || fail "next steps point at an app that was not installed" mac-readonly
! grep -q "Longhouse-macos-arm64.zip" "$mac_release.requests" || fail "downloaded Longhouse.app although it cannot be installed" mac-readonly

# 10. Longhouse.app following the Machine Agent asks for the app alone, and still refuses an unsigned release
app_release="$(make_release app-only darwin-arm64)"
printf 'app\n' > "$app_release/Longhouse-macos-arm64.zip"
(cd "$app_release" && { sha256sum Longhouse-macos-arm64.zip 2>/dev/null || shasum -a 256 Longhouse-macos-arm64.zip; }) >> "$app_release/local-runtime-checksums.txt"
run_installer app-only "$app_release" LONGHOUSE_COMPONENTS=app LONGHOUSE_MACOS_APP_INSTALL_DIR="$TEST_ROOT/Applications" \
    PATH="$TEST_ROOT/macbin:$TEST_ROOT/fakebin:/usr/bin:/bin:/usr/sbin:/sbin"
[[ "$STATUS" != 0 ]] || fail "installed the app from a manifest changed after signing" app-only
grep -q "not signed by the Longhouse release key" "$TEST_ROOT/app-only.log" || fail "no signature error for the app" app-only
grep -q "Longhouse-macos-arm64.zip" "$app_release.requests" || fail "the app was not asked for" app-only
! grep -q "longhouse-engine\|longhouse-runtime" "$app_release.requests" || fail "more than the app was downloaded" app-only
[[ ! -e "$TEST_ROOT/home-app-only/.longhouse" ]] && ! installed app-only || fail "following the Machine Agent touched the rest of the install" app-only

echo "PASS: installer verifies the release signature, its tag and every binary, names failed assets, skips only the app on a non-admin Mac, and installs the app alone when asked"

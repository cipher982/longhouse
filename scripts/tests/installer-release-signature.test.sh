#!/usr/bin/env bash
# scripts/install.sh installs a release only when the release key signed its checksums file and every binary
# matches it. The release is a local directory behind a fake curl, signed by a test key that a copy of the
# installer pins in place of the real one (the real private key exists only in the release workflow).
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

# Fake curl: serves https://github.com/cipher982/longhouse/releases/download/v$VERSION/<name> from $FAKE_RELEASE_DIR.
mkdir -p "$TEST_ROOT/fakebin"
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
[[ "$url" == "https://github.com/cipher982/longhouse/releases/download/v$FAKE_VERSION/$name" && -f "$FAKE_RELEASE_DIR/$name" ]] || exit 22
if [[ -n "$out" ]]; then cp "$FAKE_RELEASE_DIR/$name" "$out"; else cat "$FAKE_RELEASE_DIR/$name"; fi
EOF
chmod 755 "$TEST_ROOT/fakebin/curl"

# What the release job signs: the tag line, then the manifest.
sign_release() {
    local dir="$1" tag="$2"
    { printf 'longhouse release %s\n' "$tag"; cat "$dir/local-runtime-checksums.txt"; } > "$TEST_ROOT/signed"
    openssl dgst -sha256 -sign "$TEST_ROOT/key.pem" -out "$dir/local-runtime-checksums.txt.sig" "$TEST_ROOT/signed"
}

make_release() {
    local dir="$TEST_ROOT/release-$1"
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
    (cd "$dir" && sha256sum "longhouse-$TARGET" "longhouse-engine-$TARGET" "longhouse-sqlite3-$TARGET" 2>/dev/null \
        || shasum -a 256 "longhouse-$TARGET" "longhouse-engine-$TARGET" "longhouse-sqlite3-$TARGET") > "$dir/local-runtime-checksums.txt"
    sign_release "$dir" "v$VERSION"
    echo "$dir"
}

run_installer() {
    local name="$1" release="$2" home_dir="$TEST_ROOT/home-$1"
    mkdir -p "$home_dir"
    set +e
    env -i HOME="$home_dir" LONGHOUSE_HOME="$home_dir/.longhouse" LONGHOUSE_TELEMETRY=0 TMPDIR="$TEST_ROOT" \
        PATH="$TEST_ROOT/fakebin:/usr/bin:/bin:/usr/sbin:/sbin" SHELL=/bin/bash \
        LONGHOUSE_INSTALL_VERSION="$VERSION" FAKE_VERSION="$VERSION" FAKE_RELEASE_DIR="$release" \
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
! installed swapped-binary || fail "a native pair was installed with a swapped binary" swapped-binary

# 5. another release's manifest and signature, attached to this tag, are refused (a downgrade served as v9.9.9)
replayed="$(make_release replayed-tag)"
sign_release "$replayed" "v9.9.8"
run_installer replayed-tag "$replayed"
[[ "$STATUS" != 0 ]] || fail "installed a release whose signature names another tag" replayed-tag
grep -q "not signed by the Longhouse release key" "$TEST_ROOT/replayed-tag.log" || fail "no signature error" replayed-tag
! installed replayed-tag || fail "a native pair was installed from another tag's manifest" replayed-tag

echo "PASS: installer verifies the release signature, its tag and every binary"

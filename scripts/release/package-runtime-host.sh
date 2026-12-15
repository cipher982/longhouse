#!/usr/bin/env bash
# Package a self-hosted Rust Runtime Host archive for one target.
#
# The archive keeps the frontend, config and build identity beside the binary so
# the installed wrapper can point every runtime path at one immutable release.
set -euo pipefail

usage() {
    cat >&2 <<'EOF'
Usage: package-runtime-host.sh --target TARGET \
  --server PATH --normalizer PATH --web-dist DIR \
  --output ARCHIVE [--config-dir DIR] [--schemas-dir DIR] \
  [--build-identity PATH]
EOF
    exit 2
}

target="" server="" normalizer="" web_dist="" output=""
config_dir="config" schemas_dir="schemas" build_identity=".build/build-identity.json"
while [[ $# -gt 0 ]]; do
    case "$1" in
        --target) target="$2"; shift 2 ;;
        --server) server="$2"; shift 2 ;;
        --normalizer) normalizer="$2"; shift 2 ;;
        --web-dist) web_dist="$2"; shift 2 ;;
        --output) output="$2"; shift 2 ;;
        --config-dir) config_dir="$2"; shift 2 ;;
        --schemas-dir) schemas_dir="$2"; shift 2 ;;
        --build-identity) build_identity="$2"; shift 2 ;;
        -h|--help) usage ;;
        *) echo "unknown argument: $1" >&2; usage ;;
    esac
done

[[ -n "$target" && -n "$server" && -n "$normalizer" && -n "$web_dist" && -n "$output" ]] || usage
[[ -x "$server" ]] || { echo "server binary is not executable: $server" >&2; exit 1; }
[[ -x "$normalizer" ]] || { echo "normalizer binary is not executable: $normalizer" >&2; exit 1; }
[[ -f "$web_dist/index.html" ]] || { echo "web dist lacks index.html: $web_dist" >&2; exit 1; }
[[ -f "$build_identity" ]] || { echo "build identity missing: $build_identity" >&2; exit 1; }
[[ -f "$config_dir/models.json" ]] || { echo "config lacks models.json: $config_dir" >&2; exit 1; }
[[ -d "$schemas_dir/transcript_shapes" ]] || { echo "schemas lack transcript_shapes: $schemas_dir" >&2; exit 1; }

stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/config" "$stage/schemas" "$stage/web/dist"
install -m 0755 "$server" "$stage/longhouse-server"
install -m 0755 "$normalizer" "$stage/longhouse-normalizer"
install -m 0644 "$build_identity" "$stage/build_identity.json"
for file in \
    models.json \
    model-capabilities.json \
    tool-tiers.json \
    speed-slos.toml \
    longhouse-antigravity-hook.sh \
    native_device_entrypoints.json; do
    [[ -f "$config_dir/$file" ]] || continue
    install -m 0644 "$config_dir/$file" "$stage/config/$file"
done
cp -R "$schemas_dir/transcript_shapes" "$stage/schemas/"
cp -R "$web_dist/." "$stage/web/dist/"

mkdir -p "$(dirname "$output")"
COPYFILE_DISABLE=1 tar -czf "$output" -C "$stage" .
echo "packaged longhouse-runtime-$target -> $output"

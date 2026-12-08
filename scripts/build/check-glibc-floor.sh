#!/usr/bin/env bash
set -euo pipefail

# Fail when a Linux binary asks the dynamic loader for a glibc symbol version newer
# than MAX_VERSION. Weak references count too: glibc prints a "weak version not found"
# warning for them on every run. Reads the ELF version-needs table with readelf, so it
# checks a cross-built arm64 binary from an x86-64 host. A static binary needs nothing.

usage() {
    printf 'Usage: %s MAX_GLIBC_VERSION BINARY...\n' "$0" >&2
}

[[ $# -ge 2 ]] || { usage; exit 2; }
max_version="$1"
shift
command -v readelf >/dev/null 2>&1 || { echo "readelf is required (binutils)" >&2; exit 1; }

newer_than_floor() {
    [[ "$1" != "$max_version" && "$(printf '%s\n%s\n' "$1" "$max_version" | sort -V | tail -n 1)" == "$1" ]]
}

status=0
for binary in "$@"; do
    [[ -f "$binary" ]] || { echo "$binary: no such file" >&2; status=1; continue; }
    needed="$(readelf -W --version-info "$binary" | grep -o 'Name: GLIBC_[0-9.]*' | sed 's/^Name: GLIBC_//' | sort -uV || true)"
    if [[ -z "$needed" ]]; then
        echo "$binary: needs no glibc symbol versions"
        continue
    fi
    too_new=()
    while read -r version; do
        if newer_than_floor "$version"; then too_new+=("$version"); fi
    done <<<"$needed"
    if [[ ${#too_new[@]} -eq 0 ]]; then
        echo "$binary: highest glibc symbol version GLIBC_$(tail -n 1 <<<"$needed") (floor GLIBC_$max_version)"
        continue
    fi
    echo "$binary: needs glibc symbol versions newer than the GLIBC_$max_version floor:" >&2
    for version in "${too_new[@]}"; do
        readelf -W --dyn-syms "$binary" | grep -F "@GLIBC_$version " | awk '{print "  " $8 " (" $5 ")"}' >&2 || echo "  GLIBC_$version" >&2
    done
    status=1
done
exit "$status"

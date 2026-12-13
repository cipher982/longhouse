#!/usr/bin/env bash
# On the Linux host, pack only files selected by catalogd prepare-transfer.
# Mount the image read-only and run verify-staged against the mounted tree
# and the matching catalog digest before using it as an OverlayFS lowerdir.
set -euo pipefail
umask 077
if [[ $# != 2 ]]; then
    echo "usage: pack-transfer.sh OBJECT_ROOT TRANSFER_DIRECTORY" >&2
    exit 2
fi
root=$(realpath -e -- "$1")
transfer=$(realpath -e -- "$2")
list=$transfer/objects.list
image=$transfer/objects.sqfs
[[ -d "$root" && -f "$transfer/catalog.db" && -s "$list" && ! -e "$image" && ! -L "$image" ]] || {
    echo "expected prepared transfer with a nonempty list and no previous image" >&2
    exit 1
}
# Only a content-addressed v2 object may enter the archive. GNU tar
# accepts arbitrary absolute and parent-relative names in a file list.
pattern='^((raw|render)/v2/[0-9a-f]{2}/[0-9a-f]{64}\.zst|media/v2/sha256/[0-9a-f]{2}/[0-9a-f]{2}/[0-9a-f]{64}\.bin)$'
if LC_ALL=C grep -zEv -- "$pattern" "$list" >/dev/null; then
    echo "invalid v2 path in transfer list" >&2
    exit 1
elif [[ $? != 1 ]]; then
    exit 1
fi
work=$(mktemp -d "$transfer/.pack.XXXXXXXX")
trap 'rm -f -- "$work/objects.sqfs"; rmdir -- "$work"' EXIT
# Files are already compressed. Group small tails into uncompressed blocks
# to avoid decompressing unrelated neighbors on a random read.
tar --create --file=- --directory="$root" --no-recursion --null --verbatim-files-from --files-from="$list" |
    mksquashfs - "$work/objects.sqfs" -tar -noappend -noD -noF -noI -no-duplicates \
        -always-use-fragments -b 8192 -mem 64M -processors 2 -no-progress \
        -force-uid "$(stat -c %u "$root")" -force-gid "$(stat -c %g "$root")" -default-mode 0700 -root-mode 0700
ln -T -- "$work/objects.sqfs" "$image"
sha256sum -- "$image"

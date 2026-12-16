#!/usr/bin/env bash
set -euo pipefail
export LC_ALL=C

if [[ $# != 4 ]]; then
    printf 'Usage: %s STOCK_RUNTIME_TAR TEXYON_SUPPORT FIRST_RASTER OUTPUT_DIRECTORY\n' "$0" >&2
    exit 2
fi

stock=$(realpath -e -- "$1")
support=$(realpath -e -- "$2")
first_raster=$(realpath -e -- "$3")
lock=$(dirname -- "$0")/../../profiles/academic-xe.lock.json
size=$(jq -er .images.runtime.archive_bytes "$lock")
digest=$(jq -er .images.runtime.archive_sha256 "$lock")
test "$(stat -c '%s' "$stock")" = "$size"
printf '%s  %s\n' "$digest" "$stock" | sha256sum --strict --check --status
test -x "$support/engine" && test -f "$support/pack/manifest.json"
test -d "$support/cache/texyon/formats" && test -x "$first_raster"
test -f "$support/LICENSE" && test -f "$support/THIRD_PARTY_NOTICES.md"
test -z "$(find "$support" ! -type d ! -type f -print -quit)"

mkdir -p -- "$4"
out=$(realpath -- "$4")
work=$(mktemp -d -- "$out/.rootfs.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
mkdir "$work/rootfs"
tar -xf "$stock" --no-same-owner --same-permissions -C "$work/rootfs"
destination=$work/rootfs/usr/libexec/hlatex
install -d "$destination"
test ! -e "$destination/texyon-support"
cp -a -- "$support" "$destination/texyon-support"
chmod -R u+rwX,go+rX,go-w -- "$destination/texyon-support"
install -m 755 "$first_raster" "$destination/first-raster"
tar --sort=name --format=gnu --numeric-owner --owner=0 --group=0 \
    --mtime=@1735689600 -C "$work/rootfs" -cf "$work/runtime.tar" .
archive_sha256=$(sha256sum <"$work/runtime.tar" | cut -d' ' -f1)
archive_bytes=$(stat -c '%s' "$work/runtime.tar")
jq -n --arg archive_sha256 "$archive_sha256" --argjson archive_bytes "$archive_bytes" \
    '{archive_sha256: $archive_sha256, archive_bytes: $archive_bytes}' >"$work/accelerated.json"
mv -- "$work/runtime.tar" "$work/accelerated.json" "$out/"

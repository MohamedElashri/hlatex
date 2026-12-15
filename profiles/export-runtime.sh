#!/bin/bash
set -euo pipefail
export LC_ALL=C

if [[ $# -lt 1 || $# -gt 2 ]]; then
    printf 'Usage: bash profiles/export-runtime.sh NEW_RUNTIME_ARCHIVE [PROFILE]\n' >&2
    exit 2
fi

case ${2:-tl-pdf-1} in
    tl-pdf-1) lock=$(dirname -- "$0")/pdf.lock.json ;;
    tl-pdf-biber-1|tl-xe-1|tl-lua-1) lock=$(dirname -- "$0")/extended.lock.json ;;
    tl-xe-academic-1) lock=$(dirname -- "$0")/academic-xe.lock.json ;;
    *) printf 'Unknown profile: %s\n' "$2" >&2; exit 2 ;;
esac
image=$(jq -er '.images.runtime.manifest' "$lock")
digest=$(jq -er '.images.runtime.archive_sha256' "$lock")
bytes=$(jq -er '.images.runtime.archive_bytes' "$lock")
destination=$1
if [[ -e "$destination" || -L "$destination" ]]; then
    printf 'Destination already exists: %s\n' "$destination" >&2
    exit 2
fi

work=$(mktemp -d -- "$(dirname -- "$destination")/.hlatex-image.XXXXXXXX")
container=
cleanup() {
    if [[ -n "$container" ]]; then
        docker rm "$container" >/dev/null
    fi
    rm -rf -- "$work"
}
trap cleanup EXIT

mkdir "$work/rootfs"
container=$(docker create --pull=never "$image")
docker export "$container" | tar -xf - --no-same-owner --same-permissions -C "$work/rootfs"
chmod 0755 "$work/rootfs"
tar --sort=name --format=gnu --numeric-owner --owner=0 --group=0 \
    --mtime=@1735689600 -C "$work/rootfs" -cf "$work/runtime.tar" .
test "$(stat -c '%s' "$work/runtime.tar")" = "$bytes"
printf '%s  %s\n' "$digest" "$work/runtime.tar" | sha256sum --strict --check --status
ln -T -- "$work/runtime.tar" "$destination"

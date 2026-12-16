#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 2 ]]; then
    printf 'Usage: %s pdf|academic|academic-stock|extended DIRECTORY\n' "$0" >&2
    exit 2
fi
profiles=$(realpath "$(dirname -- "$0")/../profiles")
asset=$1
format=runtime
release_tag=runtime-20261212
case $1 in
    pdf) lock=$profiles/pdf.lock.json ;;
    academic)
        lock=$profiles/academic-xe.lock.json
        release_tag=$(jq -er .runtime_release "$lock")
        format=accelerated
        ;;
    academic-stock) lock=$profiles/academic-xe.lock.json; asset=academic ;;
    extended) lock=$profiles/extended.lock.json ;;
    *) printf 'Unknown runtime: %s\n' "$1" >&2; exit 2 ;;
esac
mkdir -p "$2/gvisor"
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
base=https://github.com/MohamedElashri/hlatex/releases/download/$release_tag
curl=(curl --fail --silent --show-error --location --retry 3 --proto '=https' --proto-redir '=https')
"${curl[@]}" "$base/$asset.tar.gz" -o "$work/runtime.tar.gz"
gzip -dc "$work/runtime.tar.gz" >"$work/runtime.tar"
(
    cd "$work"
    printf '%s  runtime.tar\n' "$(jq -er --arg format "$format" '.images[$format].archive_sha256' "$lock")" |
        sha256sum --strict --check
)
mv -- "$work/runtime.tar" "$2/runtime.tar"

release=$(jq -er .gvisor.release "$lock")
url=https://storage.googleapis.com/gvisor/releases/release/$release/x86_64/gvisor.tar.zstd
"${curl[@]}" "$url" -o "$work/gvisor.tar.zstd"
printf '%s  %s\n' "$(jq -er .gvisor.archive_sha512 "$lock")" "$work/gvisor.tar.zstd" |
    sha512sum --strict --check
tar --zstd -xf "$work/gvisor.tar.zstd" -C "$2/gvisor" --no-same-owner
if [[ ${HLATEX_KEEP_DOWNLOADS:-0} == 1 ]]; then
    mv "$work/runtime.tar.gz" "$2/$asset.tar.gz"
    mv "$work/gvisor.tar.zstd" "$2/gvisor.tar.zstd"
fi

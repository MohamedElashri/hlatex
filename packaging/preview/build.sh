#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 4 ]]; then
    printf 'Usage: %s TEXYON_SOURCE MUPDF_SOURCE_TAR POPPLER_INCLUDE POPPLER_LIBRARY\n' "$0" >&2
    exit 2
fi

directory=$(realpath "$(dirname -- "$0")")
source=$(realpath -e -- "$1")
mupdf=$(realpath -e -- "$2")
poppler_headers=$(realpath -e -- "$3")
poppler_library=$(realpath -e -- "$4")
printf '0b446aa0eecc114e9969dccd70c9789358fccb6589a81d470dc941a0874da98a  %s\n' "$mupdf" |
    sha256sum --strict --check --status

cd "$source"
cargo +1.99.1 run --locked --release --package xtask -- mupdf --source "$mupdf"
TEXYON_MUPDF_DIR="$source/deps/mupdf" \
    cargo +1.99.1 build --locked --release --features preview-mupdf --bin texyon
target=$(printenv CARGO_TARGET_DIR || printf target)
c++ -std=c++20 -O2 -Wall -Wextra -Werror -isystem "$poppler_headers" \
    "$directory/first-raster.cc" -Wl,--allow-shlib-undefined "$poppler_library" \
    -o "$target/first-raster"

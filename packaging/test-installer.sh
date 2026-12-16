#!/usr/bin/env bash
# Exercise the release installer with controlled downloads and the real pinned runtime.
set -euo pipefail

root=$(realpath "$(dirname -- "$0")/..")
engine=$(realpath "${1:?pass the built hlatex binary}")
editor=${2:-}
engine_version=$("$engine" --version | awk '{print $2}')
[[ $engine_version != 0.1.0 ]]
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
export INSTALL_TEST_FIXTURES="$work/releases"
export XDG_DATA_HOME="$work/data"
export HLATEX_BIN_DIR="$work/bin"
unset HLATEX_RUNTIME_ARCHIVE HLATEX_RUNTIME_ROOT HLATEX_RUNSC HLATEX_PROFILE HLATEX_SOCKET
stock='runtime-20261212'
current=$(jq -er .runtime_release "$root/profiles/academic-xe.lock.json")
mkdir -p "$work/tools" "$INSTALL_TEST_FIXTURES/"{"$stock","$current"}
if [[ -n ${HLATEX_TEST_DOWNLOADS:-} ]]; then
    cp "$HLATEX_TEST_DOWNLOADS"/{academic.tar.gz,gvisor.tar.zstd} "$INSTALL_TEST_FIXTURES/$current"
else
    HLATEX_KEEP_DOWNLOADS=1 "$root/packaging/fetch-runtime.sh" academic "$INSTALL_TEST_FIXTURES/$current"
fi
curl -fsSL --retry 3 "https://github.com/MohamedElashri/hlatex/releases/download/$stock/academic.tar.gz" \
    -o "$INSTALL_TEST_FIXTURES/$stock/academic.tar.gz"
for runtime in "$stock" "$current"; do
    (cd "$INSTALL_TEST_FIXTURES/$runtime" && sha256sum academic.tar.gz >SHA256SUMS)
done
ln -s "$INSTALL_TEST_FIXTURES/$current/gvisor.tar.zstd" "$INSTALL_TEST_FIXTURES/gvisor.tar.zstd"

archive() {
    local product=$1 executable=$2 version=$3 engine_tag=${4:-}
    local dir=$INSTALL_TEST_FIXTURES/$product/v$version
    mkdir -p "$dir" "$work/stage/bin"
    install -m 755 "$executable" "$work/stage/bin/$product"
    printf '%s\n' "$version" >"$work/stage/VERSION"
    if [[ $product == hlatex ]]; then
        jq -er '[.runtime_release,
            .gvisor.release, .gvisor.archive_sha512] | join(" ")' "$root/profiles/academic-xe.lock.json" >"$work/stage/RUNTIME"
    elif [[ $product == scrip ]]; then
        printf '%s\n' "$engine_tag" >"$work/stage/HLATEX_VERSION"
        install -Dm644 packaging/io.github.MohamedElashri.scrip.desktop \
            "$work/stage/share/applications/io.github.MohamedElashri.scrip.desktop"
        install -Dm644 "$root/install.sh" "$work/stage/share/scrip/install.sh"
        local icon=icons/hicolor/scalable/apps/io.github.MohamedElashri.scrip.svg
        if [[ -f packaging/$icon ]]; then
            install -Dm644 "packaging/$icon" "$work/stage/share/$icon"
        fi
    fi
    tar -czf "$dir/$product-linux-x86_64.tar.gz" -C "$work/stage" .
    (cd "$dir" && sha256sum "$product-linux-x86_64.tar.gz" >SHA256SUMS)
    rm -rf -- "$work/stage"
}

previous_release() {
    local product=$1 dir=$INSTALL_TEST_FIXTURES/$1/v0.1.0
    local url=https://github.com/MohamedElashri/$1/releases/download/v0.1.0
    mkdir -p "$dir"
    curl -fsSL --retry 3 "$url/$product-linux-x86_64.tar.gz" -o "$dir/$product-linux-x86_64.tar.gz"
    curl -fsSL --retry 3 "$url/SHA256SUMS" -o "$dir/SHA256SUMS"
}

previous_release hlatex
archive hlatex "$engine" "$engine_version"
if [[ -n $editor ]]; then
    editor_version=$("$editor" --version | awk '{print $2}')
    [[ $editor_version != 0.1.0 ]]
    previous_release scrip
    archive scrip "$editor" "$editor_version" "v$engine_version"
fi

cat >"$work/tools/curl" <<'PY'
#!/usr/bin/env python3
import os
from pathlib import Path
import shutil
import sys
from urllib.parse import urlparse

args = sys.argv[1:]
url = next(arg for arg in args if arg.startswith("https://"))
out = Path(args[args.index("--output") + 1])
root = Path(os.environ["INSTALL_TEST_FIXTURES"])
parts = urlparse(url).path.split("/")
if url.startswith("https://storage.googleapis.com/"):
    source = root / "gvisor.tar.zstd"
elif parts[4] == "download" and parts[5].startswith("runtime-"):
    source = root / parts[5] / parts[-1]
else:
    source = root / parts[2] / parts[5] / parts[-1]
if source.name == "academic.tar.gz":
    assert "--continue-at" in args
    if not out.exists():
        with source.open("rb") as stream:
            out.write_bytes(stream.read(1024 * 1024))
        sys.exit(18)
    with source.open("rb") as stream, out.open("ab") as output:
        stream.seek(output.tell())
        shutil.copyfileobj(stream, output)
else:
    shutil.copyfile(source, out)
PY
chmod +x "$work/tools/curl"
export PATH="$work/tools:$PATH"
if sh "$root/install.sh" --version=v0.1.0; then
    printf 'Interrupted runtime download should fail.\n' >&2
    exit 1
fi
test ! -e "$HLATEX_BIN_DIR/hlatex"
sh "$root/install.sh" --version=v0.1.0
"$HLATEX_BIN_DIR/hlatex" doctor
test "$(stat -c %a "$XDG_DATA_HOME/hlatex")" = 700
previous=$(readlink "$HLATEX_BIN_DIR/hlatex")
if sh "$root/install.sh" --version="v$engine_version"; then
    printf 'Interrupted runtime upgrade should fail.\n' >&2
    exit 1
fi
test "$(readlink "$HLATEX_BIN_DIR/hlatex")" = "$previous"
sh "$root/install.sh" --version="v$engine_version"
test "$(readlink "$HLATEX_BIN_DIR/hlatex")" != "$previous"
test -x "$previous"

if [[ -n $editor ]]; then
    sh "$root/install.sh" --with-scrip --version=v0.1.0
    previous=$(readlink "$HLATEX_BIN_DIR/scrip")
    sh "$root/install.sh" --with-scrip --version="v$editor_version"
    installed=$(readlink "$HLATEX_BIN_DIR/scrip")
    test "$installed" != "$previous"
    test -x "$previous"
    cmp "$root/install.sh" "${installed%/launch}/share/scrip/install.sh"
    "$HLATEX_BIN_DIR/scrip" --version
    desktop-file-validate "$XDG_DATA_HOME/applications/io.github.MohamedElashri.scrip.desktop"
    if [[ -f packaging/icons/hicolor/scalable/apps/io.github.MohamedElashri.scrip.svg ]]; then
        cmp packaging/icons/hicolor/scalable/apps/io.github.MohamedElashri.scrip.svg \
            "$XDG_DATA_HOME/icons/hicolor/scalable/apps/io.github.MohamedElashri.scrip.svg"
    fi
fi
printf 'Fresh install, interrupted download recovery, and upgrade passed.\n'

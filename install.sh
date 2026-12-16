#!/bin/sh
set -eu

fail() { printf '%s\n' "$*" >&2; exit 1; }

download() {
    curl --fail --silent --show-error --location --retry 3 \
        --proto '=https' --proto-redir '=https' --tlsv1.2 --output "$2" "$1"
}

verify_asset() (
    cd "$1"
    awk -v asset="$2" '$2 == asset && length($1) == 64 && $1 !~ /[^0-9a-f]/ {line=$0; matches++}
        END {if (matches != 1) exit 1; print line}' "$3" |
        sha256sum --strict --check --status
)

download_resumable() {
    if curl --fail --show-error --location --retry 3 --progress-bar --continue-at - \
        --proto '=https' --proto-redir '=https' --tlsv1.2 --output "$2" "$1"; then
        return
    else
        status=$?
    fi
    if [ "$status" != 33 ] && [ "$status" != 22 ]; then
        fail "Download incomplete. Run the installer again to resume."
    fi
    rm -f -- "$2"
    curl --fail --show-error --location --retry 3 --progress-bar \
        --proto '=https' --proto-redir '=https' --tlsv1.2 --output "$2" "$1" ||
        fail "Download incomplete. Run the installer again to resume."
}

verify_sha512() {
    printf '%s  %s\n' "$1" "$2" | sha512sum --strict --check --status
}

product=hlatex
version=
for arg in "$@"; do
    case "$arg" in
        --with-scrip) product=scrip ;;
        --version=v*) version=${arg#--version=} ;;
        *) fail "Usage: install.sh [--with-scrip] [--version=vMAJOR.MINOR.PATCH]" ;;
    esac
done
case "$version" in
    *[!a-zA-Z0-9.-]*) fail "Invalid release version: $version" ;;
esac
[ "$(uname -s):$(uname -m)" = Linux:x86_64 ] || fail "Releases require Linux x86_64."
[ "$(id -u)" -ne 0 ] || fail "Run the installer as your regular user."
for tool in curl tar gzip sha256sum sha512sum zstd flock; do
    command -v "$tool" >/dev/null || fail "Install $tool and try again."
done

data=${XDG_DATA_HOME:-"$HOME/.local/share"}
bin=${HLATEX_BIN_DIR:-"$HOME/.local/bin"}
case "$data:$bin" in
    /*:/*) ;;
    *) fail "Installation directories must be absolute paths." ;;
esac

store=$data/hlatex
umask 077
mkdir -p "$store/releases" "$store/runtimes" "$bin"
chmod 700 "$store"
exec 9>"$store/install.lock"
flock 9
work=$(mktemp -d "$store/.install.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
trap 'exit 1' HUP INT TERM

base=https://github.com/MohamedElashri
runtime_tag='runtime-20261212'
gvisor_release=20261207.4
gvisor_sha=f28c69c5312596b0fcb828158cb95476b58178b0062372f0c0ac3081bb2597316d2341ff2659fcc2c01f89c4d9dfde2e667ca8624af903c25f79fcb8bd2c4bf8

fetch_product() {
    name=$1
    tag=$2
    case "$tag" in
        '') origin=$base/$name/releases/latest/download ;;
        *) origin=$base/$name/releases/download/$tag ;;
    esac
    asset=$name-linux-x86_64.tar.gz
    download "$origin/SHA256SUMS" "$work/SHA256SUMS"
    download "$origin/$asset" "$work/$asset"
    verify_asset "$work" "$asset" SHA256SUMS || fail "Checksum verification failed for $asset."
    mkdir "$work/$name"
    tar -xzf "$work/$asset" -C "$work/$name" --no-same-owner --no-same-permissions
    test -x "$work/$name/bin/$name"
    if [ -n "$tag" ] && [ "v$(cat "$work/$name/VERSION")" != "$tag" ]; then
        fail "The $name archive does not match $tag."
    fi
}

if [ "$product" = scrip ]; then
    fetch_product scrip "$version"
    engine_tag=v0.1.0
    if [ -f "$work/scrip/HLATEX_VERSION" ]; then
        engine_tag=$(cat "$work/scrip/HLATEX_VERSION")
        case "$engine_tag" in
            v[0-9]*) ;;
            *) fail "Invalid hlatex release in the Scrip archive." ;;
        esac
        case "$engine_tag" in
            *[!0-9a-zA-Z.-]*) fail "Invalid hlatex release in the Scrip archive." ;;
        esac
    fi
    fetch_product hlatex "$engine_tag"
else
    fetch_product hlatex "$version"
fi

if [ -f "$work/hlatex/RUNTIME" ]; then
    IFS=' ' read -r runtime_tag gvisor_release gvisor_sha extra <"$work/hlatex/RUNTIME"
    case "$runtime_tag" in
        runtime-[0-9][0-9][0-9][0-9][0-9][0-9][0-9][0-9]) ;;
        *) fail "Invalid runtime release in the hlatex archive." ;;
    esac
    case "$gvisor_release" in
        ''|*[!0-9.]*) fail "Invalid gVisor release in the hlatex archive." ;;
    esac
    case "$gvisor_sha" in
        *[!0-9a-f]*) fail "Invalid gVisor checksum in the hlatex archive." ;;
    esac
    if [ "${#gvisor_sha}" != 128 ] || [ -n "$extra" ]; then
        fail "Invalid runtime metadata."
    fi
fi
runtime=$store/runtimes/$runtime_tag

if [ ! -d "$runtime" ]; then
    mkdir "$work/runtime" "$work/runtime/gvisor"
    cache=$store/downloads/$runtime_tag
    mkdir -p "$cache"
    runtime_base=$base/hlatex/releases/download/$runtime_tag
    download "$runtime_base/SHA256SUMS" "$cache/SHA256SUMS"
    if ! verify_asset "$cache" academic.tar.gz SHA256SUMS 2>/dev/null; then
        printf 'Downloading the TeX Live runtime…\n'
        download_resumable "$runtime_base/academic.tar.gz" "$cache/academic.tar.gz"
    fi
    if ! verify_asset "$cache" academic.tar.gz SHA256SUMS; then
        rm -f -- "$cache/academic.tar.gz"
        fail "Checksum verification failed for the TeX Live download."
    fi
    printf 'Installing the TeX Live runtime…\n'
    gzip -dc "$cache/academic.tar.gz" >"$work/runtime.tar"
    "$work/hlatex/bin/hlatex" --profile tl-xe-academic-1 install-runtime \
        --runtime-archive "$work/runtime.tar" --output "$work/runtime/academic"
    gvisor_archive=$cache/gvisor-$gvisor_release.tar.zstd
    if ! verify_sha512 "$gvisor_sha" "$gvisor_archive" 2>/dev/null; then
        printf 'Downloading gVisor…\n'
        download_resumable "https://storage.googleapis.com/gvisor/releases/release/$gvisor_release/x86_64/gvisor.tar.zstd" "$gvisor_archive"
    fi
    if ! verify_sha512 "$gvisor_sha" "$gvisor_archive"; then
        rm -f -- "$gvisor_archive"
        fail "Checksum verification failed for gVisor."
    fi
    tar --zstd -xf "$gvisor_archive" -C "$work/runtime/gvisor" --no-same-owner
    mv -T -- "$work/runtime" "$runtime"
    rm -f -- "$cache/academic.tar.gz" "$cache/SHA256SUMS" "$gvisor_archive"
fi

install_product() {
    name=$1
    installed_version=$(cat "$work/$name/VERSION")
    case "$installed_version" in
        ''|*[!0-9a-zA-Z.-]*|.*) fail "Invalid version in the $name archive." ;;
    esac
    destination=$store/releases/$name-$installed_version
    cat >"$work/$name/launch" <<'LAUNCH'
#!/bin/sh
set -eu
release=$(dirname -- "$(readlink -f -- "$0")")
name=${release##*/}
name=${name%%-*}
read -r runtime_tag <"$release/RUNTIME_TAG"
runtime=$release/../../runtimes/$runtime_tag
: "${HLATEX_PROFILE:=tl-xe-academic-1}"
export HLATEX_PROFILE
if [ "$name" = scrip ]; then
    if [ -n "${HLATEX_SOCKET:-}" ]; then
        exec "$release/bin/$name" "$@"
    fi
    for arg in "$@"; do
        case "$arg" in
            --socket|--socket=*) exec "$release/bin/$name" "$@" ;;
        esac
    done
    if [ "$HLATEX_PROFILE" = tl-xe-academic-1 ]; then
        set -- --live-checkpoints "$@"
    fi
fi
: "${HLATEX_RUNTIME_ARCHIVE:=$runtime/academic}"
: "${HLATEX_RUNTIME_ROOT:=$runtime/academic/rootfs}"
: "${HLATEX_RUNSC:=$runtime/gvisor/runsc}"
export HLATEX_RUNTIME_ARCHIVE HLATEX_RUNTIME_ROOT HLATEX_RUNSC
exec "$release/bin/$name" "$@"
LAUNCH
    chmod 755 "$work/$name/launch"
    printf '%s\n' "$runtime_tag" >"$work/$name/RUNTIME_TAG"
    if [ ! -d "$destination" ]; then
        mv -T -- "$work/$name" "$destination"
    fi
    if [ -e "$bin/$name" ] || [ -L "$bin/$name" ]; then
        case "$(readlink -- "$bin/$name" || :)" in
            "$store"/releases/"$name"-*/launch) ;;
            *) fail "$bin/$name already exists. Move it before installing." ;;
        esac
    fi
    temp_link=$(mktemp -d "$bin/.$name.XXXXXXXX")
    ln -s "$destination/launch" "$temp_link/$name"
    mv -Tf -- "$temp_link/$name" "$bin/$name"
    rmdir "$temp_link"
}

if [ "$product" = hlatex ] || [ ! -x "$bin/hlatex" ]; then
    install_product hlatex
fi
if [ "$product" = scrip ]; then
    install_product scrip
    mkdir -p "$data/applications"
    desktop=io.github.MohamedElashri.scrip.desktop
    install -m 644 "$destination/share/applications/$desktop" "$data/applications/$desktop"
    icon=icons/hicolor/scalable/apps/io.github.MohamedElashri.scrip.svg
    if [ -f "$destination/share/$icon" ]; then
        install -Dm644 "$destination/share/$icon" "$data/$icon"
    fi
fi
printf 'Installed %s in %s.\n' "$product" "$bin"
case ":$PATH:" in
    *":$bin:"*) ;;
    *) printf 'Add %s to PATH to launch it by name.\n' "$bin" ;;
esac

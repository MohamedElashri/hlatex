#!/bin/sh
set -eu

fail() { printf '%s\n' "$*" >&2; exit 1; }

download() {
    curl --fail --silent --show-error --location --retry 3 \
        --proto '=https' --proto-redir '=https' --tlsv1.2 --output "$2" "$1"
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
runtime=$store/runtimes/$runtime_tag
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
    (
        cd "$work"
        awk -v asset="$asset" '$2 == asset && length($1) == 64 && $1 !~ /[^0-9a-f]/ {line=$0; matches++}
            END {if (matches != 1) exit 1; print line}' SHA256SUMS |
            sha256sum --strict --check --status
    ) || fail "Checksum verification failed for $asset."
    mkdir "$work/$name"
    tar -xzf "$work/$asset" -C "$work/$name" --no-same-owner --no-same-permissions
    test -x "$work/$name/bin/$name"
}

if [ "$product" = scrip ]; then
    fetch_product hlatex v0.1.0
    fetch_product scrip "$version"
else
    fetch_product hlatex "$version"
fi

if [ ! -d "$runtime" ]; then
    mkdir "$work/runtime" "$work/runtime/gvisor"
    printf 'Downloading the TeX Live runtime…\n'
    download "$base/hlatex/releases/download/$runtime_tag/academic.tar.gz" "$work/runtime.tar.gz"
    gzip -dc "$work/runtime.tar.gz" >"$work/runtime.tar"
    "$work/hlatex/bin/hlatex" --profile tl-xe-academic-1 install-runtime \
        --runtime-archive "$work/runtime.tar" --output "$work/runtime/academic"
    download "https://storage.googleapis.com/gvisor/releases/release/$gvisor_release/x86_64/gvisor.tar.zstd" \
        "$work/gvisor.tar.zstd"
    printf '%s  %s\n' "$gvisor_sha" "$work/gvisor.tar.zstd" | sha512sum --strict --check --status ||
        fail "Checksum verification failed for gVisor."
    tar --zstd -xf "$work/gvisor.tar.zstd" -C "$work/runtime/gvisor" --no-same-owner
    mv -T -- "$work/runtime" "$runtime"
fi

install_product() {
    name=$1
    installed_version=$(cat "$work/$name/VERSION")
    case "$installed_version" in
        ''|*[!0-9a-zA-Z.-]*|.*) fail "Invalid version in the $name archive." ;;
    esac
    if [ "$name" = "$product" ] && [ -n "$version" ] && [ "v$installed_version" != "$version" ]; then
        fail "The $name archive does not match $version."
    fi
    destination=$store/releases/$name-$installed_version
    cat >"$work/$name/launch" <<'LAUNCH'
#!/bin/sh
set -eu
release=$(dirname -- "$(readlink -f -- "$0")")
name=${release##*/}
name=${name%%-*}
runtime=$release/../../runtimes/runtime-20261212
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
fi
printf 'Installed %s in %s.\n' "$product" "$bin"
case ":$PATH:" in
    *":$bin:"*) ;;
    *) printf 'Add %s to PATH to launch it by name.\n' "$bin" ;;
esac

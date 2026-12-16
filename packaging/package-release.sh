#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 3 ]]; then
    printf 'Usage: %s hlatex|scrip TAG OUTPUT_DIRECTORY\n' "$0" >&2
    exit 2
fi
product=$1
case "$product" in hlatex|scrip) ;; *) exit 2 ;; esac
version=$(cargo metadata --locked --format-version 1 --no-deps |
    jq -er --arg product "$product" '.packages[] | select(.name == $product) | .version')
[[ $2 == "v$version" ]]
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
stage=$work/package
mkdir -p "$stage/bin" "$stage/licenses" "$3"
output=$(realpath "$3")
asset=$product-linux-x86_64.tar.gz
sources=$product-dependency-sources.tar.gz
install -m 755 "${CARGO_TARGET_DIR:-target}/release/$product" "$stage/bin/$product"
install -m 644 LICENSE README.md "$stage"
if [[ -f CHANGELOG.md ]]; then
    install -m 644 CHANGELOG.md "$stage"
fi
printf '%s\n' "$version" >"$stage/VERSION"
rustdoc="$(rustc --print sysroot)/share/doc/rust"
cp -R "$rustdoc/licenses" "$stage/licenses/rust"
cp "$rustdoc/COPYRIGHT-library.html" "$stage/licenses/rust/"
if [[ $product == hlatex ]]; then
    jq -er '[.runtime_release,
        .gvisor.release, .gvisor.archive_sha512] | join(" ")' profiles/academic-xe.lock.json >"$stage/RUNTIME"
else
    engine_tag=$(cargo metadata --locked --format-version 1 --no-deps |
        jq -er '.packages[] | select(.name == "scrip") |
            .dependencies[] | select(.name == "hlatex") |
            .source | capture("[?&]tag=(?<tag>v[0-9][0-9a-zA-Z.-]*)$").tag')
    printf '%s\n' "$engine_tag" >"$stage/HLATEX_VERSION"
    install -Dm 644 packaging/io.github.MohamedElashri.scrip.desktop \
        "$stage/share/applications/io.github.MohamedElashri.scrip.desktop"
    install -Dm 644 "$(dirname -- "$0")/../install.sh" "$stage/share/scrip/install.sh"
    icon=icons/hicolor/scalable/apps/io.github.MohamedElashri.scrip.svg
    if [[ -f packaging/$icon ]]; then
        install -Dm644 "packaging/$icon" "$stage/share/$icon"
    fi
    if [[ -f docs/scrip.webp ]]; then
        install -Dm 644 docs/scrip.webp "$stage/docs/scrip.webp"
    fi
fi

cargo vendor --locked --versioned-dirs "$work/dependencies" >"$work/config.toml"
for dependency in "$work"/dependencies/*; do
    name=${dependency##*/}
    while IFS= read -r -d '' file; do
        install -Dm 644 "$file" "$stage/licenses/$name/${file#"$dependency/"}"
    done < <(find "$dependency" -type f \( -iname 'license*' -o -iname 'copying*' -o -iname 'notice*' -o -iname 'copyright*' \) -print0)
done

tar -czf "$output/$asset" -C "$stage" .
tar -czf "$output/$sources" -C "$work" dependencies
(cd "$output" && sha256sum "$asset" "$sources" >SHA256SUMS)

#!/bin/sh
set -eu

if [ "$#" -ne 3 ]; then
    printf 'Usage: %s INPUTS ACADEMIC_RUNTIME_ROOTFS NEW_BUILD_DIRECTORY\n' "$0" >&2
    exit 2
fi

# Use an amd64 Ubuntu 24.04 build host with GCC 13, make, dpkg-dev, patch,
# pkg-config, bison, and the development libraries for fontconfig, FreeType,
# Graphite2, HarfBuzz, libpng, and zlib. INPUTS contains the pinned Debian
# texlive-bin source package and the ICU/TECkit development archives below.
# Supply the authenticated academic rootfs from the locked runtime release.
# Use the same build tools and system library headers for byte-identical output.
export LC_ALL=C TZ=UTC SOURCE_DATE_EPOCH=1735689600
export PATH=/usr/bin:/bin
export CC=gcc-13 CXX=g++-13
umask 022
script_dir=$(dirname "$(realpath -e -- "$0")")
inputs=$(realpath -e -- "$1")
runtime=$(realpath -e -- "$2")
work=$(realpath -m -- "$3")
case "$work" in
    *[!A-Za-z0-9._/-]*) printf 'Use a build directory without shell metacharacters.\n' >&2; exit 2 ;;
esac
test "$(uname -m)" = x86_64

(
    cd "$inputs"
    sha256sum --strict --check <<'PINS'
965bf32798a7d5248ad669435263785ce5ac82734788953ffc9694f3478444a3  texlive-bin_2024.20240313.70630+ds-6.dsc
74f687abfb12d654326a9750e9a3a3c7be762224e1869388c1c7948d85f0430e  texlive-bin_2024.20240313.70630+ds-6.debian.tar.xz
b1ae2cc15232790f506f551ceb7d58455383a5322d3f8c7c6f761d57e82fa299  texlive-bin_2024.20240313.70630+ds.orig.tar.xz
856ea1b86a008d71d3ffaf6a4a465ff38edf3a257ebab3f0222ce05fe94a5c1a  libicu-dev_76.1-4_amd64.deb
ae2d9288f5df1737f602b823d223bc4e49f015aa95dcbec8f9af7061703982a9  libteckit-dev_2.5.12+ds1-1+b1_amd64.deb
PINS
)

runtime_libs="$runtime/usr/lib/x86_64-linux-gnu"
(
    cd "$runtime_libs"
    sha256sum --strict --check <<'PINS'
a8e433e81075732faf255b17d4a25ce28632e41fef1a75e727ee7f4ed73ab151  libicuuc.so.76
596132c352dc25d1e8a1f91e2c5790262ed02376d27afc14b545a1952341b3fc  libicui18n.so.76
a04b2b906193fa1e40f968a3d16d7d6c844a1fafbdd5bce6e9f67b01c124ff24  libicudata.so.76
fa244edf1d0793edec05c00c947a54573d414fa75d0d46459ce433d9ee1be31f  libicuio.so.76
75c43133ebe763c3544332dde5245568acf4ca7136f8bf0dde72b35d459ff22f  libTECkit.so.0
787f4e9c4cbc410095c157d04f87dfdae30aa0fd66047deb4ca589fa9c2f9960  libkpathsea.so.6
PINS
)

mkdir -- "$work"
mkdir -- "$work/sdk" "$work/lib" "$work/pkgconfig" "$work/build"
dpkg-source -x "$inputs/texlive-bin_2024.20240313.70630+ds-6.dsc" "$work/source"
dpkg-deb -x "$inputs/libicu-dev_76.1-4_amd64.deb" "$work/sdk"
dpkg-deb -x "$inputs/libteckit-dev_2.5.12+ds1-1+b1_amd64.deb" "$work/sdk"

for library in libicuuc libicui18n libicudata libicuio; do
    ln -s "$runtime_libs/$library.so.76" "$work/lib/$library.so.76"
    ln -s "$library.so.76" "$work/lib/$library.so"
done
for soname in libTECkit.so.0 libkpathsea.so.6; do
    ln -s "$runtime_libs/$soname" "$work/lib/$soname"
    ln -s "$soname" "$work/lib/${soname%.*}"
done
for name in icu-uc icu-i18n icu-io teckit; do
    # pkg-config resolves pcfiledir when it reads the file.
    # shellcheck disable=SC2016
    sed -e 's|^prefix *= .*|prefix=${pcfiledir}/../sdk/usr|' \
        -e 's|^libdir *= .*|libdir=${pcfiledir}/../lib|' \
        "$work/sdk/usr/lib/x86_64-linux-gnu/pkgconfig/$name.pc" > "$work/pkgconfig/$name.pc"
done

export PKG_CONFIG_LIBDIR=/usr/lib/x86_64-linux-gnu/pkgconfig:/usr/share/pkgconfig
export PKG_CONFIG_PATH="$work/pkgconfig"
export LD_LIBRARY_PATH="$work/lib"
export CPPFLAGS="-I$work/sdk/usr/include" LDFLAGS="-L$work/lib"
export CFLAGS="-O2 -ffile-prefix-map=$work=." CXXFLAGS="-O2 -ffile-prefix-map=$work=."
cd "$work/build"
if ! "$work/source/configure" \
    --disable-all-pkgs --enable-web2c --enable-xetex --disable-tex --disable-pdftex \
    --disable-luatex --disable-luajittex --disable-luahbtex --disable-luajithbtex \
    --disable-mp --disable-mflua --disable-mfluajit --disable-mf --disable-eptex \
    --disable-ptex --disable-uptex --disable-euptex --disable-hitex --disable-aleph \
    --disable-ttf2pk2 --without-x --disable-native-texlive-build --disable-shared \
    --with-system-icu --with-system-teckit --with-system-zlib --with-system-libpng \
    --with-system-freetype2 --with-system-harfbuzz --with-system-graphite2 \
    --without-system-gmp --without-system-mpfr --without-system-mpfi \
    > "$work/configure.log" 2>&1; then
    tail -n 25 "$work/configure.log" >&2
    exit 1
fi

# Use Web2C's XeTeX target directly. The top-level all target also attempts
# to prepare MetaPost dependencies that are absent from this source package.
if ! (
    set -e
    make -j5 recurse CONF_SUBDIRS=texk/kpathsea
    make -C libs -j5 recurse CONF_SUBDIRS=pplib
    mkdir -p texk/web2c
    sed 's,auxdir/auxsub,texk/web2c,g' subsubdir-conf.cmd > "$work/configure-web2c.sh"
    (cd texk/web2c && /bin/sh "$work/configure-web2c.sh")
    make -C texk/web2c -j5 xetex0.c
) > "$work/build.log" 2>&1; then
    tail -n 25 "$work/build.log" >&2
    exit 1
fi
# Patch the generated C so the guard does not change the format layout or the
# normal typesetting path. Relink against the distribution's kpathsea so the
# engine retains the academic runtime's search configuration.
printf '%s  texk/web2c/xetex0.c\n' 838088f6e243ba278c08d28d21a28f90c36587d3a4c4109a2e9fce85b9efef50 |
    sha256sum --strict --check
patch --batch --forward --fuzz=0 --ignore-whitespace -p1 < "$script_dir/xelatex-guard.patch"
if ! make -C texk/web2c -j5 KPATHSEA_LIBS="$work/lib/libkpathsea.so" xetex >> "$work/build.log" 2>&1; then
    tail -n 25 "$work/build.log" >&2
    exit 1
fi
readelf -d texk/web2c/xetex > "$work/links.txt"
grep -q 'Shared library: \[libkpathsea.so.6\]' "$work/links.txt"
if grep -Eq '\((RPATH|RUNPATH)\)' "$work/links.txt"; then
    printf 'Guarded XeLaTeX contains a build-time library search path.\n' >&2
    exit 1
fi
install -m 755 texk/web2c/xetex "$work/xelatex"
"$work/xelatex" --version > "$work/version.txt"
cd "$work"
sha256sum xelatex

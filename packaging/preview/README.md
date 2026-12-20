# Academic preview runtime

The runtime combines the pinned Debian academic runtime with a Poppler renderer and a separate TeXyoN process. Both helpers run inside the offline gVisor sandbox. Poppler renders the first page and can keep a PDF open while rendering pages for the continuous viewer. Scrip uses TeXyoN for resident document and chapter drafts. Verification and PDF export use XeLaTeX.

For Patras drafts, the academic runner supplies missing preview files such as `babel.sty`, `biblatex.sty`, and `glossaries.sty` from the authenticated TeX Live tree. The preview pack takes precedence when it already provides a file.

The source archive includes TeXyoN commit `e665e209408f4ce68ad5f5f5a156e0428d6dcd99`, its HarfBuzz submodule, the applied patch, the Cargo lockfile and dependency sources, and the MuPDF 1.24.9 source. TeXyoN with MuPDF is distributed under AGPL-3.0-or-later. See the included TeXyoN notices and licenses. The page renderer links to Poppler from the academic runtime. [Base runtime and Debian sources][base] · [ICU 74 source][icu] · [TeX Live sources][texlive]

To rebuild the executables, use the included patched TeXyoN tree and MuPDF source archive. Provide Poppler headers for the pinned `libpoppler.so.147` and that library from the Debian runtime. The TeXyoN build also needs ICU 74, Fontconfig, FreeType, Graphite2, libpng, zlib, OpenSSL, and the C and C++ toolchains.

```sh
packaging/preview/build.sh /path/to/texyon /path/to/mupdf-source.tar.gz \
  /path/to/poppler/headers /path/to/libpoppler.so.147
packaging/preview/assemble.sh stock-runtime.tar texyon-support first-raster output
```

In the support directory, install the built TeXyoN binary as `engine`. Keep the offline resource pack, cache, shared libraries, and notices from the released runtime. The assembler verifies the stock archive and emits the augmented archive and its pin.

[base]: https://github.com/MohamedElashri/hlatex/releases/tag/runtime-20261212
[icu]: https://launchpad.net/ubuntu/+source/icu/74.2-1ubuntu3.3
[texlive]: https://tug.org/texlive/

# Compatibility projects

- `patras/` comes from Lampros Konstantellos's University of Patras thesis
  template at commit `1ccf4e74b3004033da072e3fc2e221215049b917`. The
  fixture uses the MIT-licensed source, bibliography, cover, and illustration.
  It uses DejaVu Sans and LaTeX's in-document glossary for the pinned runtime.
  [Upstream source and license](https://github.com/lamproskonstantellos/patras-thesis-template-latex/tree/1ccf4e74b3004033da072e3fc2e221215049b917)
- `ccr/` comes from the Computational Communication Research journal article
  template at commit `e227f6026d224848b24b3dcc4797fbc83546fb11`. The class
  is MIT-licensed and the example content is CC BY 4.0. The XeLaTeX class
  uses the pinned TeX Gyre Pagella and Heros fonts in this fixture.
  [Upstream source and license](https://github.com/ccr-journal/ccr-latex/tree/e227f6026d224848b24b3dcc4797fbc83546fb11)

Each fixture retains its upstream license. The pinned academic reference image
from [the profile lock](../../../profiles/academic-xe.lock.json) builds the
expected PDFs with latexmk, XeLaTeX, and Biber. Use a fresh copy of each fixture
and run `latexmk -norc -xelatex -interaction=nonstopmode -halt-on-error
-latexoption=-no-shell-escape main.tex` with `LC_ALL=C`, `TZ=UTC`,
`SOURCE_DATE_EPOCH=1735689600`, and `FORCE_SOURCE_DATE=1`. With Poppler
24.02, run `python3 tests/compatibility.py --reference-dir DIR` to print the
reference page counts and text digests. Pass the hlatex executable to the script
to compare its builds with the checked-in reference.

## Patras desktop release check

Set `HLATEX_RUNTIME_ARCHIVE` and `HLATEX_RUNSC` to the locked academic runtime
and gVisor executable. Use the candidate Scrip launcher, Scrip's desktop
benchmark, and a stock hlatex build on a host with Xvfb, xdotool, GTK
accessibility, and the benchmark's Python dependencies.

```sh
python3 packaging/test-patras-release.py \
  --scrip /path/to/candidate-launcher \
  --desktop-benchmark /path/to/scrip/tests/desktop_benchmark.py \
  --stock-hlatex /path/to/stock-hlatex \
  --output-dir target/release-checks
```

The check requires each of six measured edits to change pixels in under one
second and paint a verified frame in under three seconds. It also checks the
syntax diagnostic, undo, and export through the desktop benchmark, and compares the
exported PDF byte for byte with a separate clean XeLaTeX build. The output
directory retains the benchmark report, logs, and clean reference PDF.

The native academic CI tests compare serial and replayed PDF, SyncTeX,
feedback, and page geometry for changes to prose, the preamble, pagination,
and the bibliography. The desktop gate measures the Patras prose edits on
the tested host.

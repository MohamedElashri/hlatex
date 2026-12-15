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

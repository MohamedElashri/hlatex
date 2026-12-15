# Contributing to hlatex

Open an issue for a bug or feature. Include the hlatex version, the output of `hlatex doctor`, and a small LaTeX project that reproduces the problem. Keep private documents out of reports and test fixtures.

Before submitting a pull request, run these checks.

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-features
```

On an x86-64 Linux host with rootless gVisor, set `HLATEX_TEST_RUNTIME_ARCHIVE` and `HLATEX_TEST_RUNSC` to the [pinned runtime and gVisor executable](https://github.com/MohamedElashri/hlatex/releases/tag/runtime-20261212).

```sh
# pdfLaTeX runtime
cargo test --release --locked -- --ignored --test-threads=1 --skip native_xelatex_first_page_matches_the_complete_pdf
# Academic XeLaTeX runtime
cargo test --release --locked native_xelatex_first_page_matches_the_complete_pdf -- --ignored
```

See the [compatibility fixtures](tests/fixtures/compatibility/README.md) to compare the academic profile with a pinned XeLaTeX reference build.

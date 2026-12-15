# Contributing to hlatex

Open an issue for a bug or feature. Include the hlatex version, the output of `hlatex doctor`, and a small LaTeX project that reproduces the problem. Keep private documents out of reports and test fixtures.

Before submitting a pull request, run these checks.

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-features
```

On an x86-64 Linux host with rootless gVisor, run the isolation tests with the [pinned pdfLaTeX runtime](https://github.com/MohamedElashri/hlatex/releases/tag/runtime-20261212). Decompress `pdf.tar.gz` and set `HLATEX_TEST_RUNTIME_ARCHIVE` to its absolute path and `HLATEX_TEST_RUNSC` to the pinned `runsc` executable. Then run `cargo test --release --locked -- --ignored --test-threads=1`.

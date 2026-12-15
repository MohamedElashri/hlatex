# hlatex

hlatex is a Linux LaTeX engine for isolated PDF builds and low-latency, source-linked previews. Use it from the command line, embed it as a Rust library, or write in [Scrip](https://github.com/MohamedElashri/scrip), its native Linux editor.

## Install

On x86-64 Linux, run as your regular user. The installer uses `curl`, GNU coreutils, `tar`, `gzip`, `zstd`, and `flock`. Compilation requires a systemd user session, cgroup v2, and unprivileged user namespaces.

```sh
curl -fsSL https://raw.githubusercontent.com/MohamedElashri/hlatex/main/install.sh | sh
export PATH="$HOME/.local/bin:$PATH"
hlatex doctor
```

The installer sets up a pinned XeLaTeX toolchain with TeX Live, Biber, and gVisor. Runtime downloads and corresponding sources are listed in the [runtime release](https://github.com/MohamedElashri/hlatex/releases/tag/runtime-20261212).

## Use the engine

```sh
hlatex build paper/main.tex --output "$PWD/paper.pdf"
mkdir -p "$HOME/.local/state"
hlatex serve --state-dir "$HOME/.local/state/hlatex"
# In another terminal
hlatex preview paper/main.tex --project paper \
  --socket "$HOME/.local/state/hlatex/service.sock" --output "$PWD/preview.png"
```

Put output files outside the directory containing the main `.tex` file. Use `--focus chapters/results.tex:30` to preview a source location and `--replace` to overwrite a previously exported PDF or PNG. Run `hlatex --help` for more commands.

For Rust integration, add this to `Cargo.toml`.

```toml
[dependencies]
hlatex = { git = "https://github.com/MohamedElashri/hlatex.git", tag = "v0.1.0" }
```

Use [`Profile::resolve`](src/profile.rs) to select a toolchain, [`Snapshot::capture`](src/snapshot.rs) to capture the project, and [`Runner::prepare`](src/runner/mod.rs) with [`build::build`](src/build.rs) to export a PDF. The [service client](src/service/client.rs) provides revision and preview calls over a Unix socket.

## Build and contribute

Install Rust 1.92 or newer, a C compiler, pkg-config, and SQLite development headers (`build-essential pkg-config libsqlite3-dev` on Debian or Ubuntu).

```sh
git clone https://github.com/MohamedElashri/hlatex.git
cd hlatex
cargo build --release --locked
cargo test --locked
```

Use the installed runtime paths with `target/release/hlatex --profile tl-xe-academic-1 build --help`. See [Contributing](CONTRIBUTING.md) for native integration checks.

[Apache License 2.0](LICENSE).

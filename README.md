# hlatex

[![Latest release](https://img.shields.io/github/v/release/MohamedElashri/hlatex)][releases]
[![CI](https://github.com/MohamedElashri/hlatex/actions/workflows/ci.yml/badge.svg?branch=main)][ci]
[![Apache 2.0](https://img.shields.io/badge/license-Apache%202.0-blue)](LICENSE)

**Isolated LaTeX builds and source-linked previews on Linux.**

Build a verified PDF from the command line, serve live previews over a Unix socket, or embed the engine in a Rust application. For an editor with hlatex built in, see [Scrip][scrip].

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/MohamedElashri/hlatex/main/install.sh | sh
export PATH="$HOME/.local/bin:$PATH"
hlatex doctor
```

The rootless installer downloads the [latest release][releases] and sets up a [pinned runtime][runtime] with XeLaTeX, Biber, and gVisor. The runtime includes [the native preview helpers and their sources](packaging/preview/README.md).

<details>
<summary>Linux requirements</summary>

- x86-64 Linux with a systemd user session, cgroup v2, and unprivileged user namespaces
- `curl`, GNU coreutils, `tar`, `gzip`, `zstd`, and `flock`

</details>

## Build a PDF

From the parent directory of your LaTeX project, run this command.

```sh
hlatex build paper/main.tex --output "$PWD/paper.pdf"
```

Keep the output outside the directory containing the main `.tex` file. Pass `--replace` to overwrite an existing output file.

<details>
<summary>Serve source-linked previews</summary>

Start the preview service in one terminal.

```sh
mkdir -p "$HOME/.local/state"
hlatex serve --state-dir "$HOME/.local/state/hlatex"
```

Request a preview from another terminal.

```sh
hlatex preview paper/main.tex --project paper \
  --socket "$HOME/.local/state/hlatex/service.sock" --output "$PWD/preview.png"
```

Add `--focus chapters/results.tex:30` to preview the page mapped to that source location.

</details>

## Embed in Rust

Add a checkout of hlatex as a dependency in your application.

```toml
[dependencies]
hlatex = { path = "../hlatex" }
```

Set `HLATEX_RUNTIME_ARCHIVE` and `HLATEX_RUNSC` to the runtime and gVisor paths from your installation. Set `HLATEX_PROFILE` when using a XeLaTeX or LuaLaTeX runtime.

```sh
cargo run --release --example build_pdf -- paper/main.tex "$PWD/paper.pdf"
```

Reuse a [`Runner`](src/runner/mod.rs) across builds with the same profile. For an editor integration, use the [Rust service client](src/service/client.rs) or the [local socket API](docs/socket-api.md).

## Build from source

Install Rust 1.92 or newer, a C compiler, pkg-config, and SQLite development headers (`build-essential pkg-config libsqlite3-dev` on Debian or Ubuntu).
Use `--features bundled-sqlite` to build with the pinned SQLite version and enable background WAL checkpointing on hosts with older system libraries.

```sh
git clone https://github.com/MohamedElashri/hlatex.git
cd hlatex
cargo build --release --locked
cargo test --locked
```

Run `target/release/hlatex build --help` to see how to supply the pinned runtime and gVisor. See [Contributing](CONTRIBUTING.md) for native integration checks.

[releases]: https://github.com/MohamedElashri/hlatex/releases/latest
[ci]: https://github.com/MohamedElashri/hlatex/actions/workflows/ci.yml
[runtime]: https://github.com/MohamedElashri/hlatex/releases/tag/runtime-20261216
[scrip]: https://github.com/MohamedElashri/scrip

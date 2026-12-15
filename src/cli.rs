use std::env;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, atomic::AtomicBool};

use clap::{Parser, Subcommand, ValueEnum};
use serde::Serialize;

use hlatex::build;
use hlatex::doctor;
use hlatex::model::{BuildError, ErrorCode, Stage};
use hlatex::profile::{DEFAULT_PROFILE, Profile};
use hlatex::runner::{Anchor, Budget, Cancellation, Runner};
use hlatex::snapshot::{Snapshot, SnapshotManifest};

#[derive(Parser)]
#[command(version, about)]
struct Args {
    /// Write one JSON event to stdout.
    #[arg(long, global = true)]
    json: bool,

    /// Select a locked toolchain profile.
    #[arg(long, global = true, default_value = DEFAULT_PROFILE, env = "HLATEX_PROFILE")]
    profile: String,

    /// Omit a project-relative file or directory from the source snapshot. Repeat as needed.
    #[arg(long = "exclude", global = true, value_name = "PATH")]
    excluded: Vec<String>,

    #[command(subcommand)]
    command: Operation,
}

#[derive(Subcommand)]
enum Operation {
    /// Authenticate and unpack a runtime archive for use by later processes.
    InstallRuntime {
        #[arg(long, value_name = "FILE", env = "HLATEX_RUNTIME_ARCHIVE")]
        runtime_archive: PathBuf,
        #[arg(long, value_name = "NEW_DIRECTORY")]
        output: PathBuf,
    },
    /// Report locked toolchain and host isolation capabilities.
    Doctor {
        /// Root filesystem unpacked from the pinned runtime image.
        #[arg(long, value_name = "DIRECTORY", env = "HLATEX_RUNTIME_ROOT")]
        runtime_root: Option<PathBuf>,

        /// Path to the pinned gVisor binary. Defaults to a search of PATH.
        #[arg(long, value_name = "FILE", env = "HLATEX_RUNSC")]
        runsc: Option<PathBuf>,
    },
    /// Capture the project containing MAIN and report its immutable manifest.
    Snapshot {
        /// Top-level TeX entry point. Its parent directory is the project tree.
        main: PathBuf,

        /// Materialize a src/ view in a new private directory outside the project.
        #[arg(long, value_name = "NEW_DIRECTORY")]
        output: Option<PathBuf>,
    },
    /// Run one isolated LaTeX pass and report provisional artifacts.
    Pass {
        /// Top-level TeX entry point. Its parent directory is the project tree.
        main: PathBuf,
        /// Locked runtime archive or owner-private installed runtime directory.
        #[arg(long, value_name = "PATH", env = "HLATEX_RUNTIME_ARCHIVE")]
        runtime_archive: PathBuf,
        /// Path to the pinned gVisor binary with its sidecars.
        #[arg(long, value_name = "FILE", env = "HLATEX_RUNSC")]
        runsc: PathBuf,
        /// Select the process, memory, scratch and wall-time budget.
        #[arg(long, value_enum, default_value_t = PassBudget::Verification)]
        budget: PassBudget,
    },
    /// Converge a clean, isolated build and atomically export its verified PDF.
    Build {
        main: PathBuf,
        #[arg(long, value_name = "FILE")]
        output: PathBuf,
        /// Locked runtime archive or owner-private installed runtime directory.
        #[arg(long, value_name = "PATH", env = "HLATEX_RUNTIME_ARCHIVE")]
        runtime_archive: PathBuf,
        #[arg(long, value_name = "FILE", env = "HLATEX_RUNSC")]
        runsc: PathBuf,
        #[arg(long, value_name = "DIRECTORY")]
        state_dir: Option<PathBuf>,
        /// Explicitly allow replacement of an existing PDF.
        #[arg(long)]
        replace: bool,
        /// Force a clean build.
        #[arg(long)]
        rebuild: bool,
    },
    /// Serve the owner-scoped revision API over a private Unix socket.
    Serve {
        #[arg(long, value_name = "DIRECTORY")]
        state_dir: PathBuf,
        /// Locked runtime archive or owner-private installed runtime directory.
        #[arg(long, value_name = "PATH", env = "HLATEX_RUNTIME_ARCHIVE")]
        runtime_archive: PathBuf,
        #[arg(long, value_name = "FILE", env = "HLATEX_RUNSC")]
        runsc: PathBuf,
        /// Run the TeX pass and page renderer in the same disposable scope.
        #[arg(long)]
        combined_preview_renderer: bool,
        /// Reuse qualified native checkpoints for academic XeLaTeX chapter previews.
        #[arg(long)]
        live_checkpoints: bool,
        /// CPU quota for an interactive TeX job (1 or 2 cores).
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..=2))]
        preview_cpus: u32,
        /// Acknowledge readiness to the supervising systemd unit.
        #[arg(long)]
        systemd_notify: bool,
    },
    /// Submit an edit to the private service and save a source-anchored PNG.
    Preview {
        main: PathBuf,
        #[arg(long, value_name = "SOCKET", env = "HLATEX_SOCKET")]
        socket: PathBuf,
        #[arg(long)]
        project: String,
        #[arg(long, value_name = "PATH:LINE[:COLUMN]", value_parser = parse_focus)]
        focus: Option<Anchor>,
        #[arg(long, value_name = "PNG")]
        output: PathBuf,
        /// Atomically replace an existing preview PNG for the current editor revision.
        #[arg(long)]
        replace: bool,
        /// Allow a focused draft for supported multi-chapter roots.
        #[arg(long)]
        chapter_preview: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum PassBudget {
    Preview,
    Verification,
}

#[derive(Serialize)]
struct Event<T> {
    v: u32,
    kind: &'static str,
    #[serde(flatten)]
    data: T,
}

#[derive(Serialize)]
struct SnapshotEvent<'a> {
    manifest: &'a SnapshotManifest,
    materialized: bool,
}

#[derive(Serialize)]
struct ErrorEvent<'a> {
    error: &'a BuildError,
}

pub fn run() -> u8 {
    let args = match Args::try_parse() {
        Ok(args) => args,
        Err(error) if !error.use_stderr() => {
            let _ = error.print();
            return 0;
        }
        Err(error) => {
            let json = env::args_os()
                .skip(1)
                .take_while(|arg| arg != "--")
                .any(|arg| arg == "--json");
            return print_error(
                json,
                &BuildError::new(Stage::Arguments, ErrorCode::InvalidInput, error.to_string()),
            );
        }
    };
    match execute(&args) {
        Ok(exit) => exit,
        Err(error) => print_error(args.json, &error),
    }
}

fn execute(args: &Args) -> Result<u8, BuildError> {
    let profile = Profile::resolve(&args.profile)?;
    match &args.command {
        Operation::InstallRuntime {
            runtime_archive,
            output,
        } => {
            Runner::install_runtime(&profile, runtime_archive, output, &cli_cancellation()?)?;
            if args.json {
                event("runtime_installed", serde_json::json!({"path": output}))?;
            } else {
                eprintln!("Installed the locked runtime at {}", output.display());
            }
            Ok(0)
        }
        Operation::Doctor {
            runtime_root,
            runsc,
        } => {
            let report = doctor::inspect(&profile, runtime_root.as_deref(), runsc.as_deref());
            if args.json {
                event("doctor", &report)?;
            } else {
                eprintln!("{} ({})", report.profile, report.expected_image);
                if let Some(error) = &report.runtime.error {
                    eprintln!("{error}");
                }
                for check in report.runtime.files.iter().chain(&report.isolation.checks) {
                    if let Some(error) = &check.error {
                        eprintln!("{}  {error}", check.name);
                    } else {
                        eprintln!("{}  {:?}", check.name, check.status);
                    }
                }
            }
            Ok(report.exit_code())
        }
        Operation::Snapshot { main, output } => {
            let snapshot = capture(main, &profile, &args.excluded)?;
            if let Some(path) = output {
                snapshot.materialize(path)?;
            }
            if args.json {
                event(
                    "snapshot",
                    SnapshotEvent {
                        manifest: snapshot.manifest(),
                        materialized: output.is_some(),
                    },
                )?;
            } else {
                writeln!(
                    io::stdout().lock(),
                    "{}",
                    snapshot.manifest().snapshot_sha256
                )
                .map_err(output_error)?;
                eprintln!(
                    "Captured {} entries ({} bytes)",
                    snapshot.manifest().entries.len(),
                    snapshot.manifest().source_bytes
                );
            }
            Ok(0)
        }
        Operation::Pass {
            main,
            runtime_archive,
            runsc,
            budget,
        } => {
            let cancellation = cli_cancellation()?;
            let snapshot = capture(main, &profile, &args.excluded)?;
            let runner = Runner::prepare(&profile, runtime_archive, runsc, &cancellation)?;
            let budget = match budget {
                PassBudget::Preview => Budget::Preview,
                PassBudget::Verification => Budget::Verification,
            };
            let report = runner.run_pass(&snapshot, budget, &cancellation)?;
            if args.json {
                event("pass_done", &report)?;
            } else {
                eprintln!(
                    "Provisional pdfLaTeX pass produced {} pages in {} ms",
                    report.pages.len(),
                    report.elapsed_ms
                );
            }
            Ok(0)
        }
        Operation::Build {
            main,
            output,
            runtime_archive,
            runsc,
            state_dir,
            replace,
            ..
        } => {
            let cancellation = cli_cancellation()?;
            let snapshot = capture(main, &profile, &args.excluded)?;
            let runner = Runner::prepare(&profile, runtime_archive, runsc, &cancellation)?;
            let report = build::build(
                &runner,
                &snapshot,
                output,
                state_dir.as_deref(),
                *replace,
                &cancellation,
            )?;
            if args.json {
                event("verified", &report)?;
            } else {
                eprintln!(
                    "Exported {} verified pages to {}",
                    report.pages.len(),
                    output.display()
                );
            }
            Ok(0)
        }
        Operation::Serve {
            state_dir,
            runtime_archive,
            runsc,
            combined_preview_renderer,
            live_checkpoints,
            preview_cpus,
            systemd_notify,
        } => {
            let cancellation = cli_cancellation()?;
            let options = hlatex::service::PreviewOptions {
                combined_renderer: *combined_preview_renderer,
                cpus: *preview_cpus,
            };
            if *systemd_notify {
                hlatex::service::serve_with_systemd_notification(
                    &profile,
                    runtime_archive,
                    runsc,
                    state_dir,
                    options,
                    *live_checkpoints,
                    &cancellation,
                )?;
                return Ok(0);
            }
            let serve = if *live_checkpoints {
                hlatex::service::serve_with_live_checkpoints
            } else {
                hlatex::service::serve_with_preview_options
            };
            serve(
                &profile,
                runtime_archive,
                runsc,
                state_dir,
                options,
                &cancellation,
            )?;
            Ok(0)
        }
        Operation::Preview {
            main,
            socket,
            project,
            focus,
            output,
            chapter_preview,
            replace,
        } => {
            let snapshot = capture(main, &profile, &args.excluded)?;
            let page = hlatex::service::client::preview(
                socket,
                project,
                &snapshot,
                focus.as_ref(),
                output,
                *chapter_preview,
                *replace,
            )?;
            if args.json {
                serde_json::to_writer(io::stdout().lock(), &page).map_err(output_error)?;
                writeln!(io::stdout().lock()).map_err(output_error)?;
            } else {
                eprintln!(
                    "Saved {} page at {}",
                    page["data"]["quality"].as_str().unwrap_or("preview"),
                    output.display()
                );
            }
            Ok(0)
        }
    }
}

fn parse_focus(value: &str) -> Result<Anchor, &'static str> {
    let mut parts = value.split(':');
    let path = parts
        .next()
        .filter(|part| !part.is_empty())
        .ok_or("focus file is required")?;
    let positive = |value: &str| {
        value
            .parse::<u32>()
            .ok()
            .filter(|&number| number > 0)
            .ok_or("focus positions must be one-based integers")
    };
    let line = positive(parts.next().ok_or("focus line is required")?)?;
    let column = parts.next().map(positive).transpose()?.unwrap_or(1);
    if parts.next().is_some() {
        return Err("focus must use PATH:LINE[:COLUMN]");
    }
    Ok(Anchor {
        path: path.into(),
        line,
        column,
    })
}
fn cli_cancellation() -> Result<Cancellation, BuildError> {
    let flag = Arc::new(AtomicBool::new(false));
    for signal in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
        signal_hook::flag::register(signal, Arc::clone(&flag)).map_err(|error| {
            BuildError::new(
                Stage::Runner,
                ErrorCode::StorageError,
                format!("cannot register cancellation: {error}"),
            )
        })?;
    }
    Ok(Cancellation::from_flag(flag))
}

fn capture(main: &Path, profile: &Profile, excluded: &[String]) -> Result<Snapshot, BuildError> {
    let invalid_root = || {
        BuildError::new(
            Stage::Arguments,
            ErrorCode::InvalidRoot,
            "specify a top-level TeX file",
        )
    };
    let root = main
        .file_name()
        .and_then(|path| path.to_str())
        .ok_or_else(invalid_root)?;
    let spelling = main.as_os_str().as_encoded_bytes();
    if spelling.ends_with(b"/") || spelling.ends_with(b"/.") {
        return Err(invalid_root());
    }
    let parent = main
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    Snapshot::capture_project(parent, root, profile, excluded)
}

fn event<T: Serialize>(kind: &'static str, data: T) -> Result<(), BuildError> {
    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, &Event { v: 1, kind, data }).map_err(output_error)?;
    writeln!(stdout).map_err(output_error)
}

fn output_error(error: impl std::fmt::Display) -> BuildError {
    BuildError::new(
        Stage::Arguments,
        ErrorCode::StorageError,
        format!("cannot write CLI output: {error}"),
    )
}

fn print_error(json: bool, error: &BuildError) -> u8 {
    if json {
        if let Err(write_error) = event("error", ErrorEvent { error }) {
            eprintln!("{write_error}");
            return write_error.code.exit_code();
        }
    } else {
        eprintln!("{error}");
    }
    error.code.exit_code()
}

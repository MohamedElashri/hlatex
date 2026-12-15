use std::env;
use std::io;
use std::path::{Path, PathBuf};

use hlatex::build::build;
use hlatex::profile::Profile;
use hlatex::runner::{Cancellation, Runner};
use hlatex::snapshot::Snapshot;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = env::args_os().skip(1).map(PathBuf::from).collect();
    let [source, output] = args.as_slice() else {
        return Err(io::Error::other("usage: build_pdf PROJECT/main.tex OUTPUT.pdf").into());
    };
    let source = source.canonicalize()?;
    let root = source
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| io::Error::other("the root file needs a UTF-8 name"))?;
    let project = source
        .parent()
        .ok_or_else(|| io::Error::other("missing project directory"))?;
    let profile =
        Profile::resolve(&env::var("HLATEX_PROFILE").unwrap_or_else(|_| "tl-pdf-1".into()))?;
    let runtime = env::var_os("HLATEX_RUNTIME_ARCHIVE").ok_or_else(|| {
        io::Error::other(
            "set HLATEX_RUNTIME_ARCHIVE to the pinned runtime archive or installed directory",
        )
    })?;
    let runsc = env::var_os("HLATEX_RUNSC")
        .ok_or_else(|| io::Error::other("set HLATEX_RUNSC to the bundled gVisor binary"))?;
    let cancellation = Cancellation::default();
    let runner = Runner::prepare(
        &profile,
        Path::new(&runtime),
        Path::new(&runsc),
        &cancellation,
    )?;
    let snapshot = Snapshot::capture(project, root, &profile)?;
    let result = build(&runner, &snapshot, output, None, false, &cancellation)?;
    println!("Built {} pages → {}", result.pages.len(), output.display());
    Ok(())
}

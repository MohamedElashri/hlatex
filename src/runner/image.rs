use std::fs::{self, File, Permissions};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rustix::fs::{self as unix, CWD, Mode, OFlags, ResolveFlags};
use sha2::{Digest as _, Sha256};
use tempfile::TempDir;

use crate::fs::read_regular;
use crate::model::{BuildError, ErrorCode, Sha256Digest};
use crate::profile::Profile;

use super::supervise::{Captured, Stop, capture, hash_stdout};
use super::{Cancellation, runner_error, storage_error};

pub(super) struct Runtime {
    work: Option<TempDir>,
    pub(super) rootfs: PathBuf,
    pub(super) runsc: PathBuf,
    pub(super) xelatex_inputs: Option<String>,
    #[cfg(feature = "texyon-preview")]
    pub(super) texyon_pack: Option<PathBuf>,
    unconfirmed: AtomicBool,
}

impl Runtime {
    pub(super) fn prepare(
        profile: &Profile,
        archive: &Path,
        runsc: &Path,
        cancellation: &Cancellation,
        parent: &Path,
    ) -> Result<Self, BuildError> {
        cancellation.check()?;
        if !cfg!(target_arch = "x86_64") {
            return Err(runner_error(
                ErrorCode::IncompatibleProfile,
                "the runtime requires Linux amd64",
            ));
        }
        let work = private_dir_in("hlatex-runtime-", parent)?;
        let source_runsc = fs::canonicalize(runsc).map_err(|error| {
            runner_error(
                ErrorCode::IsolationUnavailable,
                format!("cannot locate runsc: {error}"),
            )
        })?;
        let stage_tools = || {
            let started = Instant::now();
            let tools = Self::stage_tools(profile, &source_runsc, work.path(), cancellation)?;
            crate::timing::elapsed("runtime.stage_gvisor", started);
            Ok::<_, BuildError>(tools)
        };
        let prepare_root = || {
            let started = Instant::now();
            if fs::symlink_metadata(archive).is_ok_and(|entry| entry.is_dir()) {
                let root = installed_root(archive)?;
                authenticate_root(profile, &root, cancellation)?;
                crate::timing::elapsed("runtime.authenticate_root", started);
                Ok(root)
            } else {
                let root = extract(profile, archive, work.path(), cancellation)?;
                crate::timing::elapsed("runtime.extract_archive", started);
                Ok(root)
            }
        };
        let (target_runsc, rootfs) = std::thread::scope(|scope| {
            let Ok(root_worker) = std::thread::Builder::new().spawn_scoped(scope, prepare_root)
            else {
                return Ok((stage_tools()?, prepare_root()?));
            };
            let tools = stage_tools();
            let root = root_worker.join().map_err(|_| {
                runner_error(ErrorCode::StorageError, "runtime preparation worker failed")
            })?;
            Ok::<_, BuildError>((tools?, root?))
        })?;
        let xelatex_inputs = if profile.id() == "tl-xe-academic-1" {
            xelatex_inputs_without_empty_config(&rootfs)
        } else {
            None
        };
        #[cfg(feature = "texyon-preview")]
        let texyon_pack = if profile.id() == "tl-xe-academic-1" {
            super::texyon::supplemental_pack(&rootfs, work.path())
        } else {
            None
        };
        Ok(Self {
            work: Some(work),
            rootfs,
            runsc: target_runsc,
            xelatex_inputs,
            #[cfg(feature = "texyon-preview")]
            texyon_pack,
            unconfirmed: AtomicBool::new(false),
        })
    }

    fn stage_tools(
        profile: &Profile,
        source_runsc: &Path,
        work: &Path,
        cancellation: &Cancellation,
    ) -> Result<PathBuf, BuildError> {
        let bin = work.join("gvisor-bin");
        fs::create_dir(&bin).map_err(storage_error)?;
        let target_runsc = work.join("runsc");
        let gvisor = profile.gvisor();
        copy_pinned(
            source_runsc,
            &target_runsc,
            gvisor.runsc_sha256,
            64 << 20,
            None,
            true,
            cancellation,
        )?;
        for (name, digest) in &gvisor.sidecars {
            if Path::new(name)
                .file_name()
                .is_none_or(|part| part != name.as_str())
            {
                return Err(runner_error(
                    ErrorCode::IncompatibleProfile,
                    "invalid gVisor sidecar name in the profile",
                ));
            }
            copy_pinned(
                &source_runsc.with_file_name("gvisor-bin").join(name),
                &bin.join(name),
                *digest,
                64 << 20,
                None,
                true,
                cancellation,
            )?;
        }
        Ok(target_runsc)
    }

    pub(super) fn command(&self, state: &Path) -> Command {
        let mut command = Command::new(&self.runsc);
        command
            .env_clear()
            .current_dir("/")
            .env("PATH", "/usr/bin:/bin")
            .env("LC_ALL", "C")
            .env("GOMAXPROCS", "2");
        command.arg("--root").arg(state).args([
            "--rootless",
            "--platform=systrap",
            "--network=none",
            "--gofer-network-namespace=new",
            "--allow-suid=false",
            "--host-uds=none",
            "--host-fifo=none",
            "--overlay2=none",
            "--directfs=false",
        ]);
        command
    }

    pub(super) fn preserve(&self) {
        self.unconfirmed.store(true, Ordering::Relaxed);
    }

    pub(super) fn has_unconfirmed_job(&self) -> bool {
        self.unconfirmed.load(Ordering::Relaxed)
    }
}

fn xelatex_inputs_without_empty_config(rootfs: &Path) -> Option<String> {
    let system = fs::read_to_string(rootfs.join("etc/texmf/web2c/texmf.cnf")).ok()?;
    let distribution =
        fs::read_to_string(rootfs.join("usr/share/texlive/texmf-dist/web2c/texmf.cnf")).ok()?;
    let setting =
        |name| texmf_setting(&system, name).or_else(|| texmf_setting(&distribution, name));
    if setting("TEXMFSYSCONFIG")? != "/etc/texmf" {
        return None;
    }
    let tree = rootfs.join("etc/texmf/tex");
    if !fs::symlink_metadata(&tree).ok()?.is_dir() {
        return None;
    }
    let mut directories = vec![tree];
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(directory).ok()? {
            let entry = entry.ok()?;
            if !entry.file_type().ok()?.is_dir() {
                return None;
            }
            directories.push(entry.path());
        }
    }
    let texmf = setting("TEXMF")?;
    let inputs = setting("TEXINPUTS.xelatex")?;
    if inputs != "$TEXMFDOTDIR;$TEXMF/tex/{xelatex,latex,xetex,generic,}//"
        || setting("TEXINPUTS_xelatex").is_some()
        || !texmf.contains(",$TEXMFSYSCONFIG,")
    {
        return None;
    }
    // Keep every other search segment and leave the general TEXMF settings intact.
    let trees = texmf.replacen(",$TEXMFSYSCONFIG,", ",", 1);
    Some(inputs.replacen("$TEXMF/", &format!("{trees}/"), 1))
}

fn texmf_setting<'a>(configuration: &'a str, name: &str) -> Option<&'a str> {
    configuration.lines().find_map(|line| {
        let (key, value) = line.split_once('=')?;
        (key.trim() == name).then(|| value.trim())
    })
}

pub(super) fn install(
    profile: &Profile,
    archive: &Path,
    output: &Path,
    cancellation: &Cancellation,
) -> Result<(), BuildError> {
    let name = output.file_name().ok_or_else(|| {
        runner_error(
            ErrorCode::InvalidPath,
            "runtime output needs a directory name",
        )
    })?;
    let parent = output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = fs::canonicalize(parent).map_err(storage_error)?;
    let destination = parent.join(name);
    let exists = || {
        runner_error(
            ErrorCode::OutputExists,
            "runtime output directory already exists",
        )
    };
    match fs::symlink_metadata(&destination) {
        Ok(_) => return Err(exists()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(storage_error(error)),
    }
    let work = private_dir_in(".hlatex-install-", &parent)?;
    extract(profile, archive, work.path(), cancellation)?;
    cancellation.check()?;
    unix::renameat_with(
        CWD,
        work.path(),
        CWD,
        destination,
        unix::RenameFlags::NOREPLACE,
    )
    .map_err(|error| {
        if error == rustix::io::Errno::EXIST {
            exists()
        } else {
            storage_error(error)
        }
    })?;
    let _ = work.keep();
    Ok(())
}

fn installed_root(installation: &Path) -> Result<PathBuf, BuildError> {
    let handle = unix::openat2(
        CWD,
        installation,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_MAGICLINKS | ResolveFlags::NO_SYMLINKS,
    )
    .map_err(|error| {
        runner_error(
            ErrorCode::RuntimeNotConfigured,
            format!("cannot open installed runtime: {error}"),
        )
    })?;
    let metadata = File::from(handle).metadata().map_err(storage_error)?;
    if metadata.uid() != rustix::process::geteuid().as_raw() || metadata.mode() & 0o077 != 0 {
        return Err(runner_error(
            ErrorCode::RuntimeNotConfigured,
            "installed runtime must be in an owner-only directory",
        ));
    }
    let root = fs::canonicalize(installation)
        .map_err(storage_error)?
        .join("rootfs");
    if !fs::symlink_metadata(&root).is_ok_and(|entry| entry.is_dir()) {
        return Err(runner_error(
            ErrorCode::RuntimeNotConfigured,
            "installed runtime is missing its root filesystem",
        ));
    }
    Ok(root)
}

fn authenticate_root(
    profile: &Profile,
    root: &Path,
    cancellation: &Cancellation,
) -> Result<(), BuildError> {
    // Reproduce export-runtime.sh's archive stream and retain the actual
    // installed mtimes. Match its profile pin before exposing the root to runsc.
    let mut tar = Command::new("/usr/bin/tar");
    tar.env_clear()
        .env("LC_ALL", "C")
        .current_dir("/")
        .args([
            "--sort=name",
            "--format=gnu",
            "--numeric-owner",
            "--owner=0",
            "--group=0",
            "-C",
        ])
        .arg(root)
        .args(["-cf", "-", "."]);
    let result = runtime_result(
        hash_stdout(
            &mut tar,
            Instant::now() + Duration::from_secs(30),
            cancellation,
        )?,
        "authenticate the installed runtime",
    )?;
    if result.stdout.digest().is_none_or(|(digest, bytes)| {
        profile
            .runtime_archive(bytes)
            .is_none_or(|expected| *expected.bytes() != digest)
    }) {
        return Err(pin_error(root));
    }
    Ok(())
}

fn extract(
    profile: &Profile,
    archive: &Path,
    work: &Path,
    cancellation: &Cancellation,
) -> Result<PathBuf, BuildError> {
    let archive_copy = work.join("runtime.tar");
    let bytes = fs::metadata(archive).map_err(storage_error)?.len();
    let digest = profile
        .runtime_archive(bytes)
        .ok_or_else(|| pin_error(archive))?;
    copy_pinned(
        archive,
        &archive_copy,
        digest,
        bytes,
        Some(bytes),
        false,
        cancellation,
    )?;
    let rootfs = work.join("rootfs");
    fs::create_dir(&rootfs).map_err(storage_error)?;
    let mut tar = Command::new("/usr/bin/tar");
    tar.env_clear()
        .current_dir("/")
        .args([
            "--extract",
            "--no-same-owner",
            "--same-permissions",
            "--file",
        ])
        .arg(&archive_copy)
        .arg("--directory")
        .arg(&rootfs);
    let result = capture(
        &mut tar,
        Instant::now() + Duration::from_secs(30),
        cancellation,
        8192,
        8192,
        None,
        || {},
    )?;
    runtime_result(result, "extract the verified runtime")?;
    fs::remove_file(archive_copy).map_err(storage_error)?;
    Ok(rootfs)
}

fn runtime_result(result: Captured, action: &str) -> Result<Captured, BuildError> {
    match result.stop {
        Stop::Cancelled => Err(runner_error(
            ErrorCode::Cancelled,
            "runtime preparation was cancelled",
        )),
        Stop::Deadline => Err(runner_error(
            ErrorCode::TimeLimit,
            format!("could not {action} before the deadline"),
        )),
        Stop::Exited(status) if status.success() => Ok(result),
        Stop::Exited(_) => Err(runner_error(
            ErrorCode::StorageError,
            format!(
                "cannot {action}: {}",
                String::from_utf8_lossy(&result.stderr.data)
            ),
        )),
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        if self.has_unconfirmed_job()
            && let Some(work) = self.work.take()
        {
            let _ = work.keep();
        }
    }
}

pub(super) fn private_dir_in(prefix: &str, parent: &Path) -> Result<TempDir, BuildError> {
    tempfile::Builder::new()
        .prefix(prefix)
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(parent)
        .map_err(storage_error)
}

fn copy_pinned(
    source: &Path,
    target: &Path,
    digest: Sha256Digest,
    limit: u64,
    exact_bytes: Option<u64>,
    executable: bool,
    cancellation: &Cancellation,
) -> Result<(), BuildError> {
    let handle = unix::openat2(
        CWD,
        source,
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_MAGICLINKS | ResolveFlags::NO_SYMLINKS,
    )
    .map_err(|error| {
        runner_error(
            if executable {
                ErrorCode::IsolationUnavailable
            } else {
                ErrorCode::RuntimeNotConfigured
            },
            format!("cannot open the pinned input {}: {error}", source.display()),
        )
    })?;
    let file = read_regular(&handle).map_err(storage_error)?;
    let mut source = file.take(limit + 1);
    let mut output = File::create_new(target).map_err(storage_error)?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 128 * 1024];
    let mut total = 0;
    loop {
        cancellation.check()?;
        let read = source.read(&mut buffer).map_err(storage_error)?;
        if read == 0 {
            break;
        }
        total += read as u64;
        if total > limit {
            return Err(pin_error(target));
        }
        output.write_all(&buffer[..read]).map_err(storage_error)?;
        hash.update(&buffer[..read]);
    }
    // The target is private and is only exposed after the copied bytes match
    // the pin. Hash the buffers written to it to avoid rereading the archive.
    if exact_bytes.is_some_and(|expected| expected != total)
        || hash.finalize()[..] != digest.bytes()[..]
    {
        return Err(pin_error(target));
    }
    let mode = if executable { 0o500 } else { 0o400 };
    output
        .set_permissions(Permissions::from_mode(mode))
        .map_err(storage_error)?;
    Ok(())
}

fn pin_error(target: &Path) -> BuildError {
    let name = target.file_name().unwrap_or_default().to_string_lossy();
    runner_error(
        ErrorCode::IncompatibleProfile,
        format!("{name} does not match the selected toolchain lock"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xelatex_search_keeps_system_tree_when_it_contains_an_input() {
        let runtime = tempfile::tempdir().unwrap();
        let root = runtime.path();
        let tree = root.join("etc/texmf/tex/generic");
        fs::create_dir_all(&tree).unwrap();
        fs::create_dir_all(root.join("etc/texmf/web2c")).unwrap();
        fs::write(root.join("etc/texmf/web2c/texmf.cnf"), "").unwrap();
        let distribution = root.join("usr/share/texlive/texmf-dist/web2c");
        fs::create_dir_all(&distribution).unwrap();
        fs::write(
            distribution.join("texmf.cnf"),
            "TEXMFSYSCONFIG = /etc/texmf\n\
             TEXMF = {$TEXMFHOME,$TEXMFSYSCONFIG,!!$TEXMFDIST}\n\
             TEXINPUTS.xelatex = $TEXMFDOTDIR;$TEXMF/tex/{xelatex,latex,xetex,generic,}//\n",
        )
        .unwrap();
        assert_eq!(
            xelatex_inputs_without_empty_config(root).as_deref(),
            Some("$TEXMFDOTDIR;{$TEXMFHOME,!!$TEXMFDIST}/tex/{xelatex,latex,xetex,generic,}//")
        );
        fs::write(tree.join("local.cfg"), "").unwrap();
        assert!(xelatex_inputs_without_empty_config(root).is_none());
    }
}

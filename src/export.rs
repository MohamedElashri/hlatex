use std::ffi::OsString;
use std::fs::{self, File, Permissions};
use std::io::Write;
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use rustix::fs::{self as unix, AtFlags, FileType, Mode, OFlags, RenameFlags};
use rustix::io::Errno;

use crate::build::{Candidate, VerifiedManifest};
use crate::fs::{NodeId, descriptor_path, directory};
use crate::model::{BuildError, ErrorCode, Sha256Digest, Stage};
use crate::runner::Cancellation;
use crate::snapshot::Snapshot;

pub(crate) struct Destination {
    parent: OwnedFd,
    parent_path: PathBuf,
    name: OsString,
    state: OwnedFd,
    replace: bool,
}

impl Destination {
    pub(crate) fn prepare(
        snapshot: &Snapshot,
        output: &Path,
        state: Option<&Path>,
        replace: bool,
    ) -> Result<Self, BuildError> {
        let name = output
            .file_name()
            .filter(|_| !output.as_os_str().as_encoded_bytes().ends_with(b"/"))
            .ok_or_else(|| error(ErrorCode::InvalidPath, "output must name a PDF file"))?
            .to_owned();
        let parent_path = parent_path(output).to_owned();
        let parent = directory(&parent_path).map_err(invalid)?;
        snapshot.check_output_parent(&parent)?;
        validate_destination(&parent, &name, replace)?;
        let default_state = parent_path.join(".hlatex");
        let state = state.unwrap_or(&default_state);
        let state_parent = directory(self::parent_path(state)).map_err(invalid)?;
        snapshot.check_output_parent(&state_parent)?;
        let state_name = state
            .file_name()
            .ok_or_else(|| error(ErrorCode::InvalidPath, "state must name a directory"))?;
        match unix::mkdirat(&state_parent, state_name, Mode::from_bits_truncate(0o700)) {
            Ok(()) => sync_dir(&state_parent).map_err(storage)?,
            Err(Errno::EXIST) => {}
            Err(error) => return Err(storage(error)),
        }
        let state = unix::openat(
            &state_parent,
            state_name,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(invalid)?;
        snapshot.check_output_parent(&state)?;
        let metadata = unix::fstat(&state).map_err(storage)?;
        if metadata.st_uid != rustix::process::geteuid().as_raw() || metadata.st_mode & 0o077 != 0 {
            return Err(error(
                ErrorCode::InvalidPath,
                "state directory must be private and owned by the caller",
            ));
        }
        Ok(Self {
            parent,
            parent_path,
            name,
            state,
            replace,
        })
    }

    pub(crate) fn publish(
        self,
        snapshot: &Snapshot,
        result: Candidate,
        cancellation: &Cancellation,
    ) -> Result<VerifiedManifest, BuildError> {
        snapshot.check_output_parent(&self.state)?;
        retain(&self.state, &result)?;
        cancellation.check()?;
        self.publish_pdf(snapshot, result.pdf.bytes(), || cancellation.check())?;
        Ok(result.manifest)
    }

    fn publish_pdf(
        &self,
        snapshot: &Snapshot,
        bytes: &[u8],
        before_commit: impl FnOnce() -> Result<(), BuildError>,
    ) -> Result<(), BuildError> {
        publish_file(
            snapshot,
            &self.parent,
            &self.parent_path,
            &self.name,
            self.replace,
            bytes,
            before_commit,
        )
    }
}

pub(crate) struct ClientDestination {
    parent: OwnedFd,
    parent_path: PathBuf,
    name: OsString,
    replace: bool,
}

impl ClientDestination {
    pub(crate) fn prepare(
        snapshot: &Snapshot,
        output: &Path,
        replace: bool,
        extension: &'static str,
    ) -> Result<Self, BuildError> {
        let name = output
            .file_name()
            .filter(|name| name.as_encoded_bytes().ends_with(extension.as_bytes()))
            .filter(|_| !output.as_os_str().as_encoded_bytes().ends_with(b"/"))
            .ok_or_else(|| {
                error(
                    ErrorCode::InvalidPath,
                    format!("output must name a {extension} file"),
                )
            })?
            .to_owned();
        let parent_path = parent_path(output).to_owned();
        let parent = directory(&parent_path).map_err(invalid)?;
        snapshot.check_output_parent(&parent)?;
        validate_destination(&parent, &name, replace)?;
        Ok(Self {
            parent,
            parent_path,
            name,
            replace,
        })
    }

    pub(crate) async fn lock_for_replace(&self) -> Result<Option<OwnedFd>, BuildError> {
        if !self.replace {
            return Ok(None);
        }
        // Serialize the head check and the write across clients using this output directory.
        let guard = unix::openat(
            &self.parent,
            ".",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(storage)?;
        loop {
            match unix::flock(&guard, unix::FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => return Ok(Some(guard)),
                Err(Errno::AGAIN) => tokio::time::sleep(std::time::Duration::from_millis(10)).await,
                Err(error) => return Err(storage(error)),
            }
        }
    }

    pub(crate) fn publish(&self, snapshot: &Snapshot, bytes: &[u8]) -> Result<(), BuildError> {
        publish_file(
            snapshot,
            &self.parent,
            &self.parent_path,
            &self.name,
            self.replace,
            bytes,
            || Ok(()),
        )
    }
}

fn publish_file(
    snapshot: &Snapshot,
    parent: &OwnedFd,
    parent_path: &Path,
    name: &OsString,
    replace: bool,
    bytes: &[u8],
    before_commit: impl FnOnce() -> Result<(), BuildError>,
) -> Result<(), BuildError> {
    let mut staging = tempfile::NamedTempFile::new_in(descriptor_path(parent)).map_err(storage)?;
    staging.write_all(bytes).map_err(storage)?;
    staging.as_file().sync_all().map_err(storage)?;
    snapshot.check_output_parent(parent)?;
    let current = directory(parent_path).map_err(invalid)?;
    if NodeId::from_stat(&unix::fstat(parent).map_err(storage)?)
        != NodeId::from_stat(&unix::fstat(current).map_err(storage)?)
    {
        return Err(error(
            ErrorCode::InvalidPath,
            "output parent changed during export",
        ));
    }
    validate_destination(parent, name, replace)?;
    before_commit()?;
    let temporary_name = staging.path().file_name().expect("generated filename");
    if replace {
        unix::renameat(parent, temporary_name, parent, name).map_err(storage)?;
    } else {
        unix::renameat_with(parent, temporary_name, parent, name, RenameFlags::NOREPLACE)
            .map_err(rename_error)?;
    }
    sync_dir(parent).map_err(|detail| {
        error(
            ErrorCode::DurabilityUncertain,
            format!(
                "file rename succeeded but the output directory could not be synchronized: {detail}"
            ),
        )
    })?;
    Ok(())
}

fn retain(state: &OwnedFd, result: &Candidate) -> Result<(), BuildError> {
    let staging = tempfile::Builder::new()
        .prefix(".build-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(descriptor_path(state))
        .map_err(storage)?;
    let root = staging.path();
    durable(&root.join("document.pdf"), result.pdf.bytes())?;
    durable(&root.join("source.synctex.gz"), result.synctex.bytes())?;
    let state_dir = root.join("feedback");
    fs::create_dir(&state_dir).map_err(storage)?;
    for (name, data) in result.feedback.files() {
        let destination = state_dir.join(name);
        fs::create_dir_all(destination.parent().expect("subordinate feedback")).map_err(storage)?;
        durable(&destination, data)?;
    }
    sync_tree(&state_dir)?;
    let record = serde_json::to_vec(&result.manifest).map_err(storage)?;
    durable(&root.join("manifest.json"), &record)?;
    File::open(root)
        .and_then(|file| file.sync_all())
        .map_err(storage)?;
    let record_name = Sha256Digest::of(&record).to_string();
    let temporary_name = root.file_name().expect("generated directory name");
    match unix::renameat_with(
        state,
        temporary_name,
        state,
        &record_name,
        RenameFlags::NOREPLACE,
    ) {
        Ok(()) => {}
        Err(Errno::EXIST) => {
            let existing = descriptor_path(state).join(&record_name);
            if fs::read(existing.join("manifest.json")).map_err(storage)? != record
                || fs::read(existing.join("document.pdf")).map_err(storage)? != result.pdf.bytes()
                || fs::read(existing.join("source.synctex.gz")).map_err(storage)?
                    != result.synctex.bytes()
            {
                return Err(error(
                    ErrorCode::StorageError,
                    "existing immutable record failed verification",
                ));
            }
            for (name, bytes) in result.feedback.files() {
                if fs::read(existing.join("feedback").join(name)).map_err(storage)? != bytes {
                    return Err(error(
                        ErrorCode::StorageError,
                        "existing immutable feedback failed verification",
                    ));
                }
            }
        }
        Err(error) => return Err(storage(error)),
    }
    sync_dir(state).map_err(storage)
}

fn sync_tree(path: &Path) -> Result<(), BuildError> {
    for entry in fs::read_dir(path).map_err(storage)? {
        let entry = entry.map_err(storage)?;
        if entry.file_type().map_err(storage)?.is_dir() {
            sync_tree(&entry.path())?;
        }
    }
    File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(storage)
}

fn durable(path: &Path, bytes: &[u8]) -> Result<(), BuildError> {
    let mut file = File::create_new(path).map_err(storage)?;
    file.write_all(bytes).map_err(storage)?;
    file.set_permissions(Permissions::from_mode(0o400))
        .map_err(storage)?;
    file.sync_all().map_err(storage)
}

fn sync_dir(fd: &OwnedFd) -> std::io::Result<()> {
    let directory = unix::openat(
        fd,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    File::from(directory).sync_all()
}

fn validate_destination(
    parent: &OwnedFd,
    name: &OsString,
    replace: bool,
) -> Result<(), BuildError> {
    match unix::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(metadata)
            if replace && FileType::from_raw_mode(metadata.st_mode) == FileType::RegularFile =>
        {
            Ok(())
        }
        Ok(_) => Err(error(
            ErrorCode::OutputExists,
            "output exists; replacement requires --replace and a regular file",
        )),
        Err(Errno::NOENT) => Ok(()),
        Err(error) => Err(storage(error)),
    }
}

fn parent_path(path: &Path) -> &Path {
    path.parent()
        .filter(|part| !part.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn rename_error(detail: Errno) -> BuildError {
    if detail == Errno::EXIST {
        error(
            ErrorCode::OutputExists,
            "output appeared before publication",
        )
    } else {
        storage(detail)
    }
}

fn invalid(detail: impl std::fmt::Display) -> BuildError {
    error(
        ErrorCode::InvalidPath,
        format!("cannot open export directory: {detail}"),
    )
}

fn storage(detail: impl std::fmt::Display) -> BuildError {
    error(ErrorCode::StorageError, detail.to_string())
}

fn error(code: ErrorCode, message: impl Into<String>) -> BuildError {
    BuildError::new(Stage::Export, code, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::{DEFAULT_PROFILE, Profile};

    #[test]
    fn interrupted_promotion_preserves_the_previous_pdf() {
        let work = tempfile::tempdir().unwrap();
        let source = work.path().join("source");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("main.tex"), b"fixture").unwrap();
        let profile = Profile::resolve(DEFAULT_PROFILE).unwrap();
        let snapshot = Snapshot::capture(&source, "main.tex", &profile).unwrap();
        let output = work.path().join("document.pdf");
        fs::write(&output, b"previous export").unwrap();
        let destination = Destination::prepare(&snapshot, &output, None, true).unwrap();
        let failure = destination.publish_pdf(&snapshot, b"new output", || {
            Err(error(
                ErrorCode::Cancelled,
                "simulated cancellation after file sync",
            ))
        });
        assert_eq!(failure.unwrap_err().code, ErrorCode::Cancelled);
        assert_eq!(fs::read(&output).unwrap(), b"previous export");
        assert_eq!(fs::read_dir(work.path()).unwrap().count(), 3);
    }
}

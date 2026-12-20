use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, FileTimes, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use caseless::Caseless;
use rustix::fs::{self as unix, Dir, FileType, Mode, OFlags, ResolveFlags, Stat};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;

use crate::fs::{NodeId, descriptor_path, directory, read_regular};
use crate::model::{BuildError, ErrorCode, IdentityHash, Sha256Digest, Stage};
use crate::profile::{ClockPolicy, FIXED_CLOCK, LIMITS, Profile};

const SCHEMA: u32 = 1;
const FILE_MODE: u32 = 0o444;
const DIRECTORY_MODE: u32 = 0o755;
const PATH_BYTES: usize = 4095;
const COMPONENT_BYTES: usize = 255;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotManifest {
    pub schema_version: u32,
    pub project_scope: Sha256Digest,
    pub tree_sha256: Sha256Digest,
    pub snapshot_sha256: Sha256Digest,
    pub root: String,
    pub profile: String,
    pub profile_sha256: Sha256Digest,
    pub clock: ClockPolicy,
    pub source_bytes: u64,
    pub entries: Vec<ManifestEntry>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestEntry {
    pub path: String,
    pub mode: u32,
    pub mtime: u64,
    pub content: EntryContent,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum EntryContent {
    Directory,
    File { bytes: u64, sha256: Sha256Digest },
}

#[derive(Clone)]
pub struct Snapshot {
    manifest: Arc<SnapshotManifest>,
    files: Arc<BTreeMap<String, Arc<Vec<u8>>>>,
    source: Option<Arc<LocalSource>>,
}

/// Retain the last disk snapshot so new captures can reuse unchanged file bytes.
#[derive(Default)]
pub struct SnapshotCache {
    last: Option<Snapshot>,
}

impl SnapshotCache {
    /// Capture the current tree. The returned snapshot may be edited without changing the cache.
    pub fn capture_project(
        &mut self,
        project_dir: &Path,
        root: &str,
        profile: &Profile,
        excluded: &[String],
    ) -> Result<Snapshot, BuildError> {
        let current = capture(
            project_dir,
            root,
            profile,
            exclusions(root, excluded)?,
            self.last.as_ref(),
            || {},
        )?;
        self.last = Some(current.clone());
        Ok(current)
    }
}

struct LocalSource {
    path: PathBuf,
    root: Observation,
    entries: BTreeMap<String, Observation>,
    directories: HashSet<NodeId>,
    excluded: HashSet<String>,
    #[cfg(feature = "texyon-preview")]
    tree_sha256: Sha256Digest,
}

impl LocalSource {
    fn check(&self, root: &str) -> Result<(), BuildError> {
        let dir = directory(&self.path).map_err(|_| changed(root))?;
        let observe = || {
            unix::fstat(&dir)
                .map(Observation::new)
                .map_err(|_| changed(root))
        };
        if observe()? != self.root
            || !observations_match(&dir, &self.excluded, &self.entries)
            || observe()? != self.root
        {
            return Err(changed(root));
        }
        Ok(())
    }
}

impl SnapshotManifest {
    pub(crate) fn remote(
        scope: Sha256Digest,
        root: String,
        entries: Vec<ManifestEntry>,
        profile: &Profile,
    ) -> Result<Self, BuildError> {
        let mut source_bytes = 0;
        check_limits(entries.len(), 0)?;
        for entry in &entries {
            if let EntryContent::File { bytes, .. } = entry.content {
                source_bytes = add_bytes(source_bytes, bytes)?;
            }
        }
        let tree_sha256 = tree_digest(&entries);
        let profile_sha256 = profile.digest();
        let manifest = Self {
            schema_version: SCHEMA,
            project_scope: scope,
            tree_sha256,
            snapshot_sha256: snapshot_digest(scope, tree_sha256, &root, profile_sha256),
            root,
            profile: profile.id().into(),
            profile_sha256,
            clock: FIXED_CLOCK,
            source_bytes,
            entries,
        };
        manifest.validate(profile)?;
        Ok(manifest)
    }

    /// Validate metadata and its digests. Retained blobs are owned by Snapshot.
    pub fn validate(&self, profile: &Profile) -> Result<(), BuildError> {
        validate_root(&self.root)?;
        if self.schema_version != SCHEMA || self.clock != FIXED_CLOCK {
            return Err(input_error(
                ErrorCode::InvalidInput,
                "unsupported manifest schema or clock",
            ));
        }
        self.check_profile(profile)?;
        check_limits(self.entries.len(), self.source_bytes)?;
        let mut folded = HashSet::new();
        let mut directories = HashSet::new();
        let mut previous = None;
        let mut total = 0;
        let mut has_root = false;
        for entry in &self.entries {
            let path = entry.path.as_str();
            validate_path(path, &self.root, &mut folded)?;
            if previous.is_some_and(|last| last >= path) {
                return Err(
                    input_error(ErrorCode::InvalidInput, "manifest paths must be sorted").at(path),
                );
            }
            previous = Some(path);
            if let Some((parent, _)) = path.rsplit_once('/')
                && !directories.contains(parent)
            {
                return Err(input_error(
                    ErrorCode::InvalidPath,
                    "manifest parent directory is absent",
                )
                .at(path));
            }
            let mode = match entry.content {
                EntryContent::Directory => {
                    directories.insert(path);
                    DIRECTORY_MODE
                }
                EntryContent::File { bytes, .. } => {
                    total = add_bytes(total, bytes)?;
                    has_root |= path == self.root;
                    FILE_MODE
                }
            };
            if entry.mode != mode || entry.mtime != FIXED_CLOCK.source_date_epoch {
                return Err(input_error(
                    ErrorCode::InvalidInput,
                    "manifest metadata is not normalized",
                )
                .at(path));
            }
        }
        if !has_root {
            return Err(input_error(
                ErrorCode::InvalidRoot,
                "root is absent or not a regular file",
            )
            .at(&self.root));
        }
        if total != self.source_bytes
            || tree_digest(&self.entries) != self.tree_sha256
            || snapshot_digest(
                self.project_scope,
                self.tree_sha256,
                &self.root,
                self.profile_sha256,
            ) != self.snapshot_sha256
        {
            return Err(input_error(
                ErrorCode::InvalidInput,
                "manifest length or digest mismatch",
            ));
        }
        Ok(())
    }

    pub(crate) fn check_profile(&self, profile: &Profile) -> Result<(), BuildError> {
        if self.profile == profile.id() && self.profile_sha256 == profile.digest() {
            Ok(())
        } else {
            Err(BuildError::new(
                Stage::Profile,
                ErrorCode::IncompatibleProfile,
                "manifest profile does not match the resolved profile",
            ))
        }
    }
}

impl Snapshot {
    pub(crate) fn preview_root(
        &self,
        bytes: Vec<u8>,
        profile: &Profile,
    ) -> Result<Self, BuildError> {
        let mut entries = self.manifest.entries.clone();
        let root = &self.manifest.root;
        let entry = entries
            .iter_mut()
            .find(|entry| entry.path == *root)
            .expect("validated snapshot has a root");
        entry.content = EntryContent::File {
            bytes: bytes.len() as u64,
            sha256: Sha256Digest::of(&bytes),
        };
        let manifest =
            SnapshotManifest::remote(self.manifest.project_scope, root.clone(), entries, profile)?;
        let mut files = self.files.clone();
        Arc::make_mut(&mut files).insert(root.clone(), bytes.into());
        Ok(Self {
            manifest: Arc::new(manifest),
            files,
            source: None,
        })
    }

    pub(crate) fn from_manifest(
        manifest: SnapshotManifest,
        profile: &Profile,
        mut load: impl FnMut(Sha256Digest, u64) -> Result<Vec<u8>, BuildError>,
    ) -> Result<Self, BuildError> {
        manifest.validate(profile)?;
        let mut files = BTreeMap::new();
        let mut blobs = HashMap::new();
        for entry in &manifest.entries {
            if let EntryContent::File { bytes, sha256 } = entry.content {
                let blob = match blobs.entry((sha256, bytes)) {
                    std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::hash_map::Entry::Vacant(slot) => {
                        let data = load(sha256, bytes)?;
                        if data.len() as u64 != bytes || Sha256Digest::of(&data) != sha256 {
                            return Err(input_error(
                                ErrorCode::StorageError,
                                "snapshot blob failed verification",
                            )
                            .at(&entry.path));
                        }
                        slot.insert(Arc::new(data))
                    }
                };
                files.insert(entry.path.clone(), blob.clone());
            }
        }
        Ok(Self {
            manifest: Arc::new(manifest),
            files: Arc::new(files),
            source: None,
        })
    }

    pub fn capture(project_dir: &Path, root: &str, profile: &Profile) -> Result<Self, BuildError> {
        Self::capture_project(project_dir, root, profile, &[])
    }

    /// Capture inputs with explicit project-relative paths omitted, including directory subtrees.
    pub fn capture_project(
        project_dir: &Path,
        root: &str,
        profile: &Profile,
        excluded: &[String],
    ) -> Result<Self, BuildError> {
        capture(
            project_dir,
            root,
            profile,
            exclusions(root, excluded)?,
            None,
            || {},
        )
    }

    /// Substitute the contents of an existing source file with an editor buffer.
    /// The original disk observations are retained for publication checks.
    pub fn replace_file(
        &mut self,
        path: &str,
        bytes: Vec<u8>,
        profile: &Profile,
    ) -> Result<(), BuildError> {
        let manifest = &self.manifest;
        manifest.check_profile(profile)?;
        if self
            .files
            .get(path)
            .is_some_and(|current| current.as_slice() == bytes.as_slice())
        {
            return Ok(());
        }
        let invalid =
            || input_error(ErrorCode::InvalidPath, "buffer is outside the snapshot").at(path);
        let index = manifest
            .entries
            .binary_search_by(|entry| entry.path.as_str().cmp(path))
            .map_err(|_| invalid())?;
        let EntryContent::File {
            bytes: previous_size,
            ..
        } = manifest.entries[index].content
        else {
            return Err(invalid());
        };
        let size = bytes.len() as u64;
        let total = add_bytes(manifest.source_bytes - previous_size, size)?;
        // All path, mode and clock metadata was validated when the snapshot was created.
        let manifest = Arc::make_mut(&mut self.manifest);
        manifest.entries[index].content = EntryContent::File {
            bytes: size,
            sha256: Sha256Digest::of(&bytes),
        };
        manifest.source_bytes = total;
        manifest.tree_sha256 = tree_digest(&manifest.entries);
        manifest.snapshot_sha256 = snapshot_digest(
            manifest.project_scope,
            manifest.tree_sha256,
            &manifest.root,
            manifest.profile_sha256,
        );
        Arc::make_mut(&mut self.files).insert(path.into(), bytes.into());
        Ok(())
    }

    pub fn manifest(&self) -> &SnapshotManifest {
        &self.manifest
    }

    pub fn file(&self, path: &str) -> Option<&[u8]> {
        self.files.get(path).map(|data| data.as_slice())
    }

    pub(crate) fn shared_file(&self, path: &str) -> Option<Arc<Vec<u8>>> {
        self.files.get(path).cloned()
    }

    pub(crate) fn shared_manifest(&self) -> Arc<SnapshotManifest> {
        self.manifest.clone()
    }

    /// Refresh an exclusively owned sandbox source tree with the same layout.
    /// The caller discards the tree if a replacement fails.
    pub(crate) fn refresh_materialized(
        &self,
        previous: &SnapshotManifest,
        root: &Path,
        work: &Path,
    ) -> io::Result<bool> {
        let current = &self.manifest;
        if current.project_scope != previous.project_scope
            || current.profile_sha256 != previous.profile_sha256
            || current.root != previous.root
            || current.entries.len() != previous.entries.len()
            || !current
                .entries
                .iter()
                .zip(&previous.entries)
                .all(|(new, old)| {
                    new.path == old.path
                        && new.mode == old.mode
                        && (new.content == EntryContent::Directory)
                            == (old.content == EntryContent::Directory)
                })
        {
            return Ok(false);
        }

        let times = source_times();
        let mut changed_directories = HashSet::new();
        for (new, old) in current.entries.iter().zip(&previous.entries) {
            if new.content == old.content {
                continue;
            }
            let path = root.join(&new.path);
            let mut file = tempfile::NamedTempFile::new_in(work)?;
            write_source_file(file.as_file_mut(), &self.files[&new.path], new.mode, times)?;
            file.persist(&path).map_err(|error| error.error)?;
            changed_directories.insert(path.parent().expect("staged file parent").to_owned());
        }
        for path in changed_directories {
            File::open(path)?.set_times(times)?;
        }
        Ok(true)
    }

    /// Create a private directory with a sandbox-ready source view under src/.
    pub fn materialize(&self, output: &Path) -> Result<(), BuildError> {
        let name = output.file_name().ok_or_else(|| {
            materialize_error(ErrorCode::InvalidPath, "output must name a new directory")
        })?;
        if !matches!(output.components().next_back(), Some(Component::Normal(_))) {
            return Err(materialize_error(
                ErrorCode::InvalidPath,
                "output must name a new directory",
            ));
        }
        let parent_path = output
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let parent = directory(parent_path).map_err(|error| {
            materialize_error(
                ErrorCode::InvalidPath,
                format!("cannot open output parent: {error}"),
            )
        })?;
        self.check_output_parent(&parent)?;
        match unix::statat(&parent, name, unix::AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => {
                return Err(materialize_error(
                    ErrorCode::OutputExists,
                    "output already exists",
                ));
            }
            Err(Errno::NOENT) => {}
            Err(error) => {
                return Err(materialize_error(
                    ErrorCode::StorageError,
                    error.to_string(),
                ));
            }
        }

        let staging = tempfile::Builder::new()
            .prefix(".hlatex-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(descriptor_path(&parent))
            .map_err(materialize_io)?;
        fs::set_permissions(staging.path(), Permissions::from_mode(0o700))
            .map_err(materialize_io)?;
        let view = staging.path().join("src");
        fs::create_dir(&view).map_err(materialize_io)?;
        self.write_copy(&view).map_err(materialize_io)?;

        // Check the held directory again just before publication.
        self.check_output_parent(&parent)?;
        let current_parent = directory(parent_path).map_err(output_stat_error)?;
        let first = unix::fstat(&parent).map_err(output_stat_error)?;
        let current = unix::fstat(current_parent).map_err(output_stat_error)?;
        if NodeId::from_stat(&first) != NodeId::from_stat(&current) {
            return Err(materialize_error(
                ErrorCode::InvalidPath,
                "output parent changed during materialization",
            ));
        }
        let temporary_name = staging.path().file_name().expect("tempdir has a name");
        unix::renameat_with(
            &parent,
            temporary_name,
            &parent,
            name,
            unix::RenameFlags::NOREPLACE,
        )
        .map_err(|error| match error {
            Errno::EXIST => materialize_error(ErrorCode::OutputExists, "output already exists"),
            _ => materialize_error(ErrorCode::StorageError, error.to_string()),
        })?;
        // The atomic rename moved it away from TempDir's cleanup path.
        let _ = staging.keep();
        Ok(())
    }

    /// Check that the local tree still matches the observations made during capture.
    pub fn check_current_source(&self) -> Result<(), BuildError> {
        if let Some(source) = &self.source {
            source.check(&self.manifest.root)?;
        }
        Ok(())
    }

    pub(crate) async fn check_current_source_async(&self) -> Result<(), BuildError> {
        let Some(source) = &self.source else {
            return Ok(());
        };
        let source = source.clone();
        let root = self.manifest.root.clone();
        tokio::task::spawn_blocking(move || source.check(&root))
            .await
            .map_err(|error| input_error(ErrorCode::StorageError, error.to_string()))?
    }

    #[cfg(feature = "texyon-preview")]
    pub(crate) fn has_local_overlay(&self) -> bool {
        self.source
            .as_ref()
            .is_some_and(|source| source.tree_sha256 != self.manifest.tree_sha256)
    }

    pub(crate) fn check_output_parent(&self, parent: &OwnedFd) -> Result<(), BuildError> {
        let Some(source) = &self.source else {
            return Ok(());
        };
        let current_source = match directory(&source.path) {
            Ok(fd) => Some(NodeId::from_stat(
                &unix::fstat(fd).map_err(output_stat_error)?,
            )),
            Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => None,
            Err(error) => return Err(output_stat_error(error)),
        };
        let mut current = unix::openat(parent, ".", OFlags::PATH | OFlags::CLOEXEC, Mode::empty())
            .map_err(output_stat_error)?;
        loop {
            let id = NodeId::from_stat(&unix::fstat(&current).map_err(output_stat_error)?);
            if Some(id) == current_source || source.directories.contains(&id) {
                return Err(materialize_error(
                    ErrorCode::OutputInsideSource,
                    "output is inside the source tree",
                ));
            }
            let next = unix::openat(
                &current,
                "..",
                OFlags::PATH | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(output_stat_error)?;
            if NodeId::from_stat(&unix::fstat(&next).map_err(output_stat_error)?) == id {
                return Ok(());
            }
            current = next;
        }
    }

    fn write_copy(&self, root: &Path) -> io::Result<()> {
        fs::set_permissions(root, Permissions::from_mode(DIRECTORY_MODE))?;
        let times = source_times();
        for entry in &self.manifest.entries {
            let path = root.join(&entry.path);
            match entry.content {
                EntryContent::Directory => {
                    fs::create_dir(&path)?;
                    fs::set_permissions(&path, Permissions::from_mode(entry.mode))?;
                }
                EntryContent::File { .. } => {
                    let mut file = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .mode(0o600)
                        .open(path)?;
                    write_source_file(&mut file, &self.files[&entry.path], entry.mode, times)?;
                }
            }
        }
        for entry in &self.manifest.entries {
            if entry.content == EntryContent::Directory {
                File::open(root.join(&entry.path))?.set_times(times)?;
            }
        }
        File::open(root)?.set_times(times)
    }
}

fn source_times() -> FileTimes {
    let epoch = UNIX_EPOCH + Duration::from_secs(FIXED_CLOCK.source_date_epoch);
    FileTimes::new().set_modified(epoch).set_accessed(epoch)
}

fn write_source_file(file: &mut File, bytes: &[u8], mode: u32, times: FileTimes) -> io::Result<()> {
    file.write_all(bytes)?;
    file.set_permissions(Permissions::from_mode(mode))?;
    file.set_times(times)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Observation {
    id: NodeId,
    mode: u32,
    links: u64,
    size: i64,
    mtime: (i64, u64),
    ctime: (i64, u64),
}

impl Observation {
    fn new(stat: Stat) -> Self {
        Self {
            id: NodeId::from_stat(&stat),
            mode: stat.st_mode,
            links: stat.st_nlink,
            size: stat.st_size,
            mtime: (stat.st_mtime, stat.st_mtime_nsec),
            ctime: (stat.st_ctime, stat.st_ctime_nsec),
        }
    }

    fn kind(self) -> FileType {
        FileType::from_raw_mode(self.mode)
    }
}

fn capture(
    project_dir: &Path,
    root: &str,
    profile: &Profile,
    excluded: HashSet<String>,
    previous: Option<&Snapshot>,
    before_revalidation: impl FnOnce(),
) -> Result<Snapshot, BuildError> {
    validate_root(root)?;
    let project_dir = std::path::absolute(project_dir)
        .map_err(|error| input_error(ErrorCode::InvalidPath, error.to_string()))?;
    let base = directory(&project_dir).map_err(|error| directory_error(error, "project root"))?;
    let first_root =
        Observation::new(unix::fstat(&base).map_err(|error| snapshot_io(error, root))?);
    let invalid_root = || {
        input_error(
            ErrorCode::InvalidRoot,
            "root must be an existing regular file with one link",
        )
        .at(root)
    };
    let first_main = unix::statat(&base, root, unix::AtFlags::SYMLINK_NOFOLLOW)
        .map(Observation::new)
        .map_err(|error| match error {
            Errno::NOENT => invalid_root(),
            _ => snapshot_io(error, root),
        })?;
    if first_main.kind() != FileType::RegularFile || first_main.links != 1 {
        return Err(invalid_root());
    }
    let start = scan(&base, root, &excluded)?;
    if start.get(root) != Some(&first_main) {
        return Err(changed(root));
    }
    let mut scope = IdentityHash::new(b"hlatex/local-project/v1");
    scope.field(&rustix::process::geteuid().as_raw().to_be_bytes());
    scope.field(&first_root.id.device.to_be_bytes());
    scope.field(&first_root.id.inode.to_be_bytes());
    let project_scope = scope.finish();
    let profile_sha256 = profile.digest();
    let previous = previous.and_then(|snapshot| {
        let source = snapshot.source.as_ref()?;
        (source.path == project_dir
            && source.root.id == first_root.id
            && source.excluded == excluded)
            .then_some((snapshot, source))
    });
    let revalidate = || {
        let current = directory(&project_dir).map_err(|_| changed(root))?;
        let current_stat = unix::fstat(&current).map_err(|_| changed(root))?;
        if first_root != Observation::new(current_stat)
            || !observations_match(&base, &excluded, &start)
            || first_root != Observation::new(unix::fstat(&base).map_err(|_| changed(root))?)
        {
            return Err(changed(root));
        }
        Ok(())
    };
    if let Some((snapshot, source)) = previous
        && snapshot.manifest.root == root
        && snapshot.manifest.profile == profile.id()
        && snapshot.manifest.profile_sha256 == profile_sha256
        && snapshot.manifest.project_scope == project_scope
        && source.root == first_root
        && source.entries == start
    {
        before_revalidation();
        revalidate()?;
        return Ok(snapshot.clone());
    }

    let mut files = BTreeMap::new();
    let mut entries = Vec::with_capacity(start.len());
    let mut source_directories = HashSet::from([first_root.id]);
    let mut source_bytes = 0;
    for (path, expected) in &start {
        let (mode, content) = if expected.kind() == FileType::Directory {
            source_directories.insert(expected.id);
            (DIRECTORY_MODE, EntryContent::Directory)
        } else {
            let retained = previous.and_then(|(snapshot, source)| {
                if source.entries.get(path) != Some(expected) {
                    return None;
                }
                let entries = &snapshot.manifest.entries;
                let index = entries
                    .binary_search_by(|entry| entry.path.cmp(path))
                    .ok()?;
                let EntryContent::File { sha256, .. } = entries[index].content else {
                    return None;
                };
                Some((snapshot.files.get(path)?.clone(), sha256))
            });
            let (bytes, sha256) = match retained {
                Some(file) => file,
                None => {
                    let bytes = capture_file(&base, path, *expected)?;
                    let sha256 = Sha256Digest::of(&bytes);
                    (bytes.into(), sha256)
                }
            };
            let length = bytes.len() as u64;
            source_bytes = add_bytes(source_bytes, length)?;
            files.insert(path.clone(), bytes);
            (
                FILE_MODE,
                EntryContent::File {
                    bytes: length,
                    sha256,
                },
            )
        };
        entries.push(ManifestEntry {
            path: path.clone(),
            mode,
            mtime: FIXED_CLOCK.source_date_epoch,
            content,
        });
    }
    before_revalidation();
    revalidate()?;
    let tree_sha256 = tree_digest(&entries);
    let manifest = SnapshotManifest {
        schema_version: SCHEMA,
        project_scope,
        tree_sha256,
        snapshot_sha256: snapshot_digest(project_scope, tree_sha256, root, profile_sha256),
        root: root.into(),
        profile: profile.id().into(),
        profile_sha256,
        clock: FIXED_CLOCK,
        source_bytes,
        entries,
    };
    manifest.validate(profile)?;
    Ok(Snapshot {
        manifest: Arc::new(manifest),
        files: Arc::new(files),
        source: Some(Arc::new(LocalSource {
            path: project_dir,
            root: first_root,
            entries: start,
            directories: source_directories,
            excluded,
            #[cfg(feature = "texyon-preview")]
            tree_sha256,
        })),
    })
}

fn exclusions(root: &str, paths: &[String]) -> Result<HashSet<String>, BuildError> {
    paths
        .iter()
        .map(|path| {
            if path == root || !portable_relative(path) {
                return Err(input_error(ErrorCode::InvalidPath, "invalid excluded path").at(path));
            }
            Ok(path.clone())
        })
        .collect()
}

fn scan(
    base: &OwnedFd,
    root: &str,
    excluded: &HashSet<String>,
) -> Result<BTreeMap<String, Observation>, BuildError> {
    let mut entries = BTreeMap::new();
    let mut folded = HashSet::new();
    let mut total = 0;
    walk_source(base, excluded, |path| {
        check_limits(entries.len() + 1, total)?;
        validate_path(path, root, &mut folded)?;
        let observed = observe_entry(base, path)?;
        let kind = observed.kind();
        match kind {
            FileType::Directory => {}
            FileType::RegularFile if observed.links == 1 => {
                let size = u64::try_from(observed.size).map_err(|_| changed(path))?;
                total = add_bytes(total, size)?;
            }
            _ => {
                return Err(input_error(
                    ErrorCode::UnsupportedFile,
                    "source entries must be directories or regular files with one link",
                )
                .at(path));
            }
        }
        entries.insert(path.to_owned(), observed);
        Ok(kind)
    })?;
    Ok(entries)
}

fn observations_match(
    base: &OwnedFd,
    excluded: &HashSet<String>,
    expected: &BTreeMap<String, Observation>,
) -> bool {
    // Matching the already-validated paths and observations also matches their
    // names, types, sizes and limits. Keep checking the entire directory listing.
    let mut seen = HashSet::with_capacity(expected.len());
    let result = walk_source(base, excluded, |path| {
        let (key, previous) = expected.get_key_value(path).ok_or_else(|| changed(path))?;
        if !seen.insert(key.as_str()) || observe_entry(base, path)? != *previous {
            return Err(changed(path));
        }
        Ok(previous.kind())
    });
    result.is_ok() && seen.len() == expected.len()
}

fn observe_entry(base: &OwnedFd, path: &str) -> Result<Observation, BuildError> {
    let fd = open_source(base, path)?;
    unix::fstat(fd)
        .map(Observation::new)
        .map_err(|error| snapshot_io(error, path))
}

fn walk_source(
    base: &OwnedFd,
    excluded: &HashSet<String>,
    mut visit: impl FnMut(&str) -> Result<FileType, BuildError>,
) -> Result<(), BuildError> {
    let mut pending = vec![String::new()];
    while let Some(parent) = pending.pop() {
        let path = if parent.is_empty() { "." } else { &parent };
        let handle = open_source(base, path)?;
        let readable = unix::openat(
            handle,
            ".",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| snapshot_io(error, path))?;
        let children = Dir::new(readable).map_err(|error| snapshot_io(error, path))?;
        for child in children {
            let child = child.map_err(|error| snapshot_io(error, path))?;
            let name = child.file_name().to_str().map_err(|_| {
                input_error(ErrorCode::InvalidPath, "source path is not UTF-8").at(path)
            })?;
            if matches!(name, "." | "..") {
                continue;
            }
            let child = if parent.is_empty() {
                name.to_owned()
            } else {
                format!("{parent}/{name}")
            };
            if excluded.contains(&child) {
                continue;
            }
            if visit(&child)? == FileType::Directory {
                pending.push(child);
            }
        }
    }
    Ok(())
}

fn open_source(base: &OwnedFd, path: &str) -> Result<OwnedFd, BuildError> {
    unix::openat2(
        base,
        path,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH
            | ResolveFlags::NO_SYMLINKS
            | ResolveFlags::NO_MAGICLINKS
            | ResolveFlags::NO_XDEV,
    )
    .map_err(|error| match error {
        Errno::XDEV | Errno::LOOP => input_error(
            ErrorCode::InvalidPath,
            "source escaped its directory or crossed a mount",
        )
        .at(path),
        _ => snapshot_io(error, path),
    })
}

fn capture_file(base: &OwnedFd, path: &str, expected: Observation) -> Result<Vec<u8>, BuildError> {
    let handle = open_source(base, path)?;
    let current = unix::fstat(&handle).map_err(|error| snapshot_io(error, path))?;
    if Observation::new(current) != expected {
        return Err(changed(path));
    }
    let mut file = read_regular(&handle).map_err(|error| snapshot_io(error, path))?;
    let read_error = |error: io::Error| match error.kind() {
        io::ErrorKind::UnexpectedEof => changed(path),
        _ => input_error(ErrorCode::StorageError, error.to_string()).at(path),
    };
    let mut bytes = vec![0; expected.size as usize];
    file.read_exact(&mut bytes).map_err(read_error)?;
    let trailing = file.read(&mut [0]).map_err(read_error)?;
    let after = unix::fstat(file).map_err(|error| snapshot_io(error, path))?;
    if trailing != 0 || Observation::new(after) != expected {
        return Err(changed(path));
    }
    Ok(bytes)
}

fn validate_root(root: &str) -> Result<(), BuildError> {
    let valid = root.len() <= COMPONENT_BYTES
        && root
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && root.ends_with(".tex")
        && root
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'));
    if !valid {
        return Err(input_error(
            ErrorCode::InvalidRoot,
            "root must be a portable top-level .tex filename",
        ));
    }
    Ok(())
}

pub(crate) fn portable_relative(path: &str) -> bool {
    let invalid = |part: &str| {
        part.is_empty()
            || part.len() > COMPONENT_BYTES
            || matches!(part, "." | "..")
            || part.ends_with(['.', ' '])
            || part.chars().any(|ch| {
                ch.is_control() || matches!(ch, '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*')
            })
    };
    path.len() <= PATH_BYTES && !path.split('/').any(invalid)
}

fn validate_path(path: &str, root: &str, folded: &mut HashSet<String>) -> Result<(), BuildError> {
    if !portable_relative(path) {
        return Err(input_error(
            ErrorCode::InvalidPath,
            "source path is not a portable relative path",
        )
        .at(path));
    }
    let key = if path.is_ascii() {
        path.to_ascii_lowercase()
    } else {
        path.chars().nfd().default_case_fold().nfd().collect()
    };
    let name = key.rsplit('/').next().expect("split yields one part");
    let feedback = [
        ".aux",
        ".bbl",
        ".blg",
        ".bcf",
        ".run.xml",
        ".idx",
        ".ind",
        ".ilg",
        ".toc",
        ".lof",
        ".lot",
        ".out",
        ".fls",
        ".log",
        ".fdb_latexmk",
        ".synctex",
        ".synctex.gz",
    ];
    let stem = root
        .strip_suffix(".tex")
        .expect("validated root")
        .to_ascii_lowercase();
    let job_output = !key.contains('/')
        && [".pdf", ".dvi", ".xdv"]
            .iter()
            .any(|suffix| key.strip_suffix(suffix) == Some(stem.as_str()));
    if feedback.iter().any(|suffix| name.ends_with(suffix)) || job_output {
        return Err(input_error(
            ErrorCode::GeneratedCollision,
            "source path collides with generated TeX output",
        )
        .at(path));
    }
    if !folded.insert(key) {
        return Err(input_error(
            ErrorCode::DuplicatePath,
            "source path collides after Unicode normalization and case folding",
        )
        .at(path));
    }
    Ok(())
}

fn tree_digest(entries: &[ManifestEntry]) -> Sha256Digest {
    let mut hash = IdentityHash::new(b"hlatex/tree/v1");
    hash.field(&(entries.len() as u64).to_be_bytes());
    hash.field(&DIRECTORY_MODE.to_be_bytes());
    hash.field(&FIXED_CLOCK.source_date_epoch.to_be_bytes());
    for entry in entries {
        hash.field(entry.path.as_bytes());
        hash.field(&entry.mode.to_be_bytes());
        hash.field(&entry.mtime.to_be_bytes());
        match entry.content {
            EntryContent::Directory => hash.field(b"directory"),
            EntryContent::File { bytes, sha256 } => {
                hash.field(b"file");
                hash.field(&bytes.to_be_bytes());
                hash.field(sha256.bytes());
            }
        }
    }
    hash.finish()
}

pub(crate) fn snapshot_digest(
    project_scope: Sha256Digest,
    tree: Sha256Digest,
    root: &str,
    profile: Sha256Digest,
) -> Sha256Digest {
    let mut hash = IdentityHash::new(b"hlatex/snapshot/v1");
    hash.field(project_scope.bytes());
    hash.field(tree.bytes());
    hash.field(root.as_bytes());
    hash.field(profile.bytes());
    hash.finish()
}

fn check_limits(entries: usize, bytes: u64) -> Result<(), BuildError> {
    if entries > LIMITS.source_entries || bytes > LIMITS.source_bytes {
        return Err(input_error(
            ErrorCode::InputLimit,
            format!(
                "source limit is {} entries and {} bytes",
                LIMITS.source_entries, LIMITS.source_bytes
            ),
        ));
    }
    Ok(())
}

fn add_bytes(total: u64, size: u64) -> Result<u64, BuildError> {
    let total = total.saturating_add(size);
    check_limits(0, total)?;
    Ok(total)
}

fn input_error(code: ErrorCode, message: impl Into<String>) -> BuildError {
    BuildError::new(Stage::Snapshot, code, message)
}

fn changed(path: &str) -> BuildError {
    input_error(ErrorCode::SourceChanged, "source changed during capture").at(path)
}

fn directory_error(error: Errno, label: &str) -> BuildError {
    if error == Errno::NOSYS {
        return input_error(ErrorCode::IsolationUnavailable, "openat2 is unavailable");
    }
    input_error(
        ErrorCode::InvalidPath,
        format!("cannot open {label}: {error}"),
    )
}

fn snapshot_io(error: Errno, path: &str) -> BuildError {
    match error {
        Errno::NOENT | Errno::NOTDIR | Errno::STALE | Errno::AGAIN => changed(path),
        _ => input_error(ErrorCode::StorageError, error.to_string()).at(path),
    }
}

fn materialize_error(code: ErrorCode, message: impl Into<String>) -> BuildError {
    BuildError::new(Stage::Materialize, code, message)
}

fn materialize_io(error: io::Error) -> BuildError {
    materialize_error(ErrorCode::StorageError, error.to_string())
}

fn output_stat_error(error: Errno) -> BuildError {
    materialize_error(
        ErrorCode::InvalidPath,
        format!("cannot verify output parent: {error}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn refresh_changes_only_the_requested_file_and_rejects_a_new_layout() {
        let project = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let profile = Profile::resolve(DEFAULT_PROFILE).unwrap();
        fs::write(project.path().join("main.tex"), "original").unwrap();
        fs::create_dir(project.path().join("figures")).unwrap();
        fs::write(project.path().join("figures/unused.png"), b"retained").unwrap();
        let snapshot = Snapshot::capture(project.path(), "main.tex", &profile).unwrap();
        snapshot.materialize(&work.path().join("project")).unwrap();
        let staged = work.path().join("project/src");
        let asset = staged.join("figures/unused.png");
        let inode = fs::metadata(&asset).unwrap().ino();

        let mut edited = snapshot.clone();
        edited
            .replace_file("main.tex", b"changed".to_vec(), &profile)
            .unwrap();
        assert!(
            edited
                .refresh_materialized(snapshot.manifest(), &staged, work.path())
                .unwrap()
        );
        assert_eq!(fs::read(staged.join("main.tex")).unwrap(), b"changed");
        assert_eq!(fs::metadata(asset).unwrap().ino(), inode);
        for path in [&staged, &staged.join("main.tex")] {
            assert_eq!(
                fs::metadata(path).unwrap().mtime(),
                FIXED_CLOCK.source_date_epoch as i64
            );
        }

        fs::write(project.path().join("new.tex"), "new").unwrap();
        let reshaped = Snapshot::capture(project.path(), "main.tex", &profile).unwrap();
        assert!(
            !reshaped
                .refresh_materialized(edited.manifest(), &staged, work.path())
                .unwrap()
        );
        assert_eq!(fs::read(staged.join("main.tex")).unwrap(), b"changed");
        assert!(!staged.join("new.tex").exists());
    }

    #[test]
    fn remote_snapshot_validates_and_shares_identical_blobs() {
        let project = tempfile::tempdir().unwrap();
        let contents = b"identical source bytes";
        fs::write(project.path().join("main.tex"), contents).unwrap();
        fs::write(project.path().join("copy.tex"), contents).unwrap();
        let profile = Profile::resolve(crate::profile::DEFAULT_PROFILE).unwrap();
        let local = Snapshot::capture(project.path(), "main.tex", &profile).unwrap();
        let mut reads = 0;
        let remote = Snapshot::from_manifest(local.manifest().clone(), &profile, |_, _| {
            reads += 1;
            Ok(contents.to_vec())
        })
        .unwrap();
        assert_eq!(reads, 1);
        assert!(Arc::ptr_eq(
            &remote.files["main.tex"],
            &remote.files["copy.tex"]
        ));
        assert!(
            Snapshot::from_manifest(local.manifest().clone(), &profile, |_, size| {
                Ok(vec![0; size as usize])
            })
            .is_err()
        );
        for invalid in [
            b"short".as_slice(),
            b"identical source bytes with trailing data".as_slice(),
        ] {
            assert!(
                Snapshot::from_manifest(local.manifest().clone(), &profile, |_, _| Ok(
                    invalid.to_vec()
                ))
                .is_err()
            );
        }
    }
    use crate::profile::DEFAULT_PROFILE;

    #[test]
    fn detects_an_editor_save_after_capture_before_submission() {
        let work = tempfile::tempdir().unwrap();
        let project = work.path();
        fs::create_dir(project.join("chapters")).unwrap();
        fs::write(project.join("main.tex"), b"\\input{chapters/one}").unwrap();
        let text = project.join("chapters/one.tex");
        fs::write(&text, b"old").unwrap();
        let profile = Profile::resolve(DEFAULT_PROFILE).unwrap();
        let old = Snapshot::capture(project, "main.tex", &profile).unwrap();
        old.check_current_source().unwrap();
        fs::write(&text, b"new").unwrap();
        assert_eq!(
            old.check_current_source().unwrap_err().code,
            ErrorCode::SourceChanged
        );
        Snapshot::capture(project, "main.tex", &profile)
            .unwrap()
            .check_current_source()
            .unwrap();
    }

    #[test]
    fn unsaved_buffers_and_omitted_paths_preserve_disk_observation() {
        let directory = tempfile::tempdir().unwrap();
        let profile = Profile::resolve(crate::profile::DEFAULT_PROFILE).unwrap();
        let main = directory.path().join("main.tex");
        fs::write(&main, "on disk").unwrap();
        fs::create_dir(directory.path().join("build")).unwrap();
        fs::write(directory.path().join("build/main.aux"), "generated").unwrap();
        let capture = || {
            Snapshot::capture_project(directory.path(), "main.tex", &profile, &["build".into()])
                .unwrap()
        };
        let mut snapshot = capture();
        let original = snapshot.manifest().snapshot_sha256;
        snapshot
            .replace_file("main.tex", "unsaved λ".as_bytes().to_vec(), &profile)
            .unwrap();
        snapshot.manifest().validate(&profile).unwrap();
        assert_ne!(snapshot.manifest().snapshot_sha256, original);
        assert_eq!(snapshot.file("main.tex"), Some("unsaved λ".as_bytes()));
        assert_eq!(fs::read_to_string(&main).unwrap(), "on disk");
        assert!(snapshot.file("build/main.aux").is_none());
        snapshot.check_current_source().unwrap();
        assert!(
            snapshot
                .replace_file("absent.tex", vec![], &profile)
                .is_err()
        );
        fs::write(main, "external save").unwrap();
        assert_eq!(
            snapshot.check_current_source().unwrap_err().code,
            ErrorCode::SourceChanged
        );
    }

    #[test]
    fn editor_buffers_cannot_change_the_snapshot_profile() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("main.tex"), "original").unwrap();
        let profile = Profile::resolve(DEFAULT_PROFILE).unwrap();
        let other = Profile::resolve("tl-xe-academic-1").unwrap();
        let mut snapshot = Snapshot::capture(directory.path(), "main.tex", &profile).unwrap();
        let manifest = snapshot.manifest().clone();
        for contents in [b"original".as_slice(), b"modified"] {
            let error = snapshot
                .replace_file("main.tex", contents.to_vec(), &other)
                .unwrap_err();
            assert_eq!(error.code, ErrorCode::IncompatibleProfile);
            assert_eq!(snapshot.manifest(), &manifest);
            assert_eq!(snapshot.file("main.tex"), Some(b"original".as_slice()));
        }
    }

    #[test]
    fn refresh_reuses_only_unchanged_disk_bytes_and_matches_a_clean_capture() {
        let directory = tempfile::tempdir().unwrap();
        let profile = Profile::resolve(crate::profile::DEFAULT_PROFILE).unwrap();
        let root = directory.path().join("main.tex");
        fs::write(&root, "first").unwrap();
        fs::write(directory.path().join("figure.pdf"), b"fixed bytes").unwrap();
        let mut cache = SnapshotCache::default();
        let mut first = cache
            .capture_project(directory.path(), "main.tex", &profile, &[])
            .unwrap();
        first
            .replace_file("main.tex", b"buffer".to_vec(), &profile)
            .unwrap();
        let original = cache
            .capture_project(directory.path(), "main.tex", &profile, &[])
            .unwrap();
        let unchanged = cache
            .capture_project(directory.path(), "main.tex", &profile, &[])
            .unwrap();
        assert!(Arc::ptr_eq(&original.manifest, &unchanged.manifest));
        assert!(Arc::ptr_eq(&original.files, &unchanged.files));
        assert_eq!(original.file("main.tex"), Some(b"first".as_slice()));
        assert!(Arc::ptr_eq(
            &first.files["figure.pdf"],
            &original.files["figure.pdf"]
        ));

        let mtime = fs::metadata(&root).unwrap().modified().unwrap();
        // Same inode, length and restored mtime. The ctime check must still reject the old bytes.
        fs::write(&root, "later").unwrap();
        File::options()
            .write(true)
            .open(root)
            .unwrap()
            .set_times(FileTimes::new().set_modified(mtime))
            .unwrap();
        let next = cache
            .capture_project(directory.path(), "main.tex", &profile, &[])
            .unwrap();
        let clean = Snapshot::capture(directory.path(), "main.tex", &profile).unwrap();
        assert_eq!(next.manifest(), clean.manifest());
        assert_eq!(next.file("main.tex"), Some(b"later".as_slice()));
        assert!(Arc::ptr_eq(
            &next.files["figure.pdf"],
            &original.files["figure.pdf"]
        ));
        assert!(!Arc::ptr_eq(
            &next.files["main.tex"],
            &original.files["main.tex"]
        ));
    }

    #[test]
    fn catches_edits_replacements_and_new_files_during_capture() {
        let profile = Profile::resolve(DEFAULT_PROFILE).unwrap();
        let mutations: [fn(&Path); 3] = [
            |dir| fs::write(dir.join("main.tex"), b"new").unwrap(),
            |dir| {
                let replacement = dir.with_extension("replacement");
                fs::write(&replacement, b"old").unwrap();
                fs::rename(replacement, dir.join("main.tex")).unwrap();
            },
            |dir| fs::write(dir.join("new.tex"), b"new").unwrap(),
        ];
        for use_cache in [false, true] {
            for mutate in mutations {
                let work = tempfile::tempdir().unwrap();
                let dir = work.path().join("project");
                fs::create_dir(&dir).unwrap();
                fs::write(dir.join("main.tex"), b"old").unwrap();
                let prior =
                    use_cache.then(|| Snapshot::capture(&dir, "main.tex", &profile).unwrap());
                let result = capture(
                    &dir,
                    "main.tex",
                    &profile,
                    HashSet::new(),
                    prior.as_ref(),
                    || {
                        std::thread::scope(|scope| scope.spawn(|| mutate(&dir)).join().unwrap());
                    },
                );
                let error = result.err().expect("concurrent change must be rejected");
                assert_eq!(error.code, ErrorCode::SourceChanged, "{error}");
                assert!(error.retryable);
            }
        }
    }
}

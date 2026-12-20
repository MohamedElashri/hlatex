use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::Instant;

use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::build::{Candidate, VerifiedManifest};
use crate::model::{BuildError, ErrorCode, IdentityHash, Sha256Digest, Stage};
use crate::profile::{LIMITS, Profile};
use crate::runner::{Anchor, RenderedPage, Usage};
use crate::snapshot::{EntryContent, ManifestEntry, Snapshot, SnapshotManifest, portable_relative};

use super::{ApiError, ApiResult, EDIT_SOURCE_BYTES};

const STORE_OBJECT_BYTES: u64 = 8 * 1024 * 1024 * 1024;
const OBJECT_SYNC_GROUP: usize = 4;
const RETAINED_PAGE_GRANTS: i64 = 128;
// Leave space for the normal revision history below SQLite's hard page limit.
const INLINE_DATABASE_BYTES: i64 = 256 * 1024 * 1024;
const INLINE_DRAFT_BYTES: usize = 256 * 1024;
// Keep medium focused results in one durable transaction, without the
// additional syncs for individual artifacts and their directory.
const INLINE_RESULT_BYTES: usize = 2 * 1024 * 1024;
const BACKGROUND_WAL_PAGES: i64 = 1000;
const AUTOCHECKPOINT_FALLBACK_PAGES: u32 = 4096;

pub(super) struct Store {
    root: PathBuf,
    connection: Mutex<Connection>,
    reader: Mutex<Connection>,
    checkpoint: Option<Mutex<Connection>>,
    objects: Mutex<ObjectStore>,
}

#[derive(Default)]
struct ObjectStore {
    bytes: u64,
    dirty_projects: HashSet<String>,
    dirty_blob_dir: bool,
}

struct StagedObject {
    file: tempfile::NamedTempFile,
    destination: PathBuf,
    size: u64,
    replaced: u64,
}

struct StoredSource {
    size: i64,
    inline: Option<Vec<u8>>,
}

#[derive(Debug)]
pub(super) enum UploadPart {
    Data(axum::body::Bytes),
    Complete,
}

fn persist_object(project: &str, state: &mut ObjectStore, object: StagedObject) -> ApiResult<()> {
    if !state.dirty_projects.contains(project) {
        state.dirty_projects.insert(project.to_owned());
    }
    object
        .file
        .persist(&object.destination)
        .map_err(|error| error.error)?;
    state.bytes = state
        .bytes
        .saturating_sub(object.replaced)
        .saturating_add(object.size);
    Ok(())
}

fn publish_objects(
    project: &str,
    state: &mut ObjectStore,
    objects: Vec<StagedObject>,
) -> ApiResult<()> {
    let flushed = std::thread::scope(|scope| {
        let writes: Vec<_> = objects
            .iter()
            .map(|object| {
                let file = object.file.as_file();
                if objects.len() > 1
                    && let Ok(worker) =
                        std::thread::Builder::new().spawn_scoped(scope, || file.sync_all())
                {
                    return Ok(worker);
                }
                Err(file.sync_all())
            })
            .collect();
        writes
            .into_iter()
            .map(|write| match write {
                Ok(worker) => worker
                    .join()
                    .unwrap_or_else(|_| Err(io::Error::other("blob sync worker failed"))),
                Err(result) => result,
            })
            .collect::<Vec<_>>()
    });
    for (object, result) in objects.into_iter().zip(flushed) {
        result?;
        persist_object(project, state, object)?;
    }
    Ok(())
}

fn create_directory(path: &Path) -> ApiResult<bool> {
    match fs::create_dir(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if fs::symlink_metadata(path)?.is_dir() {
                Ok(false)
            } else {
                Err(ApiError::bad("object store path is not a directory"))
            }
        }
        Err(error) => Err(error.into()),
    }
}

fn sync_object_directories(
    state: &mut ObjectStore,
    project: &str,
    blobs: &Path,
    parent: &Path,
) -> ApiResult<()> {
    // Keep dirty entries on error so a later object hit still completes the sync.
    if state.dirty_projects.contains(project) {
        File::open(parent)?.sync_all()?;
        state.dirty_projects.remove(project);
    }
    if state.dirty_blob_dir {
        File::open(blobs)?.sync_all()?;
        state.dirty_blob_dir = false;
    }
    Ok(())
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SnapshotUpdate {
    pub parent: Option<i64>,
    pub root: String,
    pub changes: Vec<ManifestEntry>,
    #[serde(default)]
    pub deletions: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct EditUpdate {
    pub update: SnapshotUpdate,
    pub tree: Sha256Digest,
    pub request_id: String,
    pub focus: Anchor,
    #[serde(default)]
    pub verify_only: bool,
    pub blobs: Vec<EditBlob>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct EditBlob {
    pub digest: Sha256Digest,
    pub hex: String,
}

#[derive(Serialize, Deserialize)]
pub(super) struct EditReceipt {
    pub revision: Revision,
    pub build: i64,
}

pub(super) struct EditAdmission {
    pub revision: Revision,
    pub request: Request,
    pub accepted: Accepted,
    pub started: Option<Lease>,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Intent {
    Interactive,
    Export,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    pub snapshot: Sha256Digest,
    pub revision: i64,
    pub request_id: String,
    pub intent: Intent,
    #[serde(default)]
    pub focus: Option<Focus>,
    #[serde(default)]
    pub rebuild: bool,
    #[serde(default)]
    pub chapter_preview: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub verify_only: bool,
}

type Focus = Anchor;

pub(super) struct Accepted {
    pub id: i64,
    pub created: bool,
    pub revoked: Vec<i64>,
}

pub(super) enum Reuse {
    Clean,
    Record,
    Replay,
}

#[derive(Clone)]
pub(super) struct Lease {
    pub manifest: SnapshotManifest,
    pub request: Request,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Revision {
    pub revision: i64,
    pub snapshot: Sha256Digest,
    pub tree_sha256: Sha256Digest,
}

#[derive(PartialEq, Eq)]
pub(super) struct VerifiedHead {
    pub revision: i64,
    pub pdf: Sha256Digest,
    pub synctex: Sha256Digest,
    pub pages: usize,
}

pub(super) fn project_scope(project: &str) -> Sha256Digest {
    let mut scope = IdentityHash::new(b"hlatex/daemon-project/v1");
    scope.field(&rustix::process::geteuid().as_raw().to_be_bytes());
    scope.field(project.as_bytes());
    scope.finish()
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS blobs(project TEXT NOT NULL, digest TEXT NOT NULL, bytes INTEGER NOT NULL, PRIMARY KEY(project,digest));
CREATE TABLE IF NOT EXISTS inline_blobs(project TEXT NOT NULL, digest TEXT NOT NULL, data BLOB NOT NULL, PRIMARY KEY(project,digest));
CREATE TABLE IF NOT EXISTS snapshots(project TEXT NOT NULL, revision INTEGER NOT NULL, digest TEXT NOT NULL, manifest TEXT NOT NULL, PRIMARY KEY(project,revision));
CREATE TABLE IF NOT EXISTS heads(project TEXT PRIMARY KEY, revision INTEGER NOT NULL, verified INTEGER);
CREATE TABLE IF NOT EXISTS builds(id INTEGER PRIMARY KEY AUTOINCREMENT, project TEXT NOT NULL, revision INTEGER NOT NULL, intent TEXT NOT NULL,
    request_id TEXT NOT NULL, request TEXT NOT NULL, state TEXT NOT NULL, UNIQUE(project,request_id));
CREATE INDEX IF NOT EXISTS builds_active ON builds(project,state,intent);
CREATE TABLE IF NOT EXISTS build_usage(build INTEGER PRIMARY KEY, summary TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS events(build INTEGER NOT NULL, seq INTEGER NOT NULL, body TEXT NOT NULL, PRIMARY KEY(build,seq));
CREATE TABLE IF NOT EXISTS artifacts(project TEXT NOT NULL, digest TEXT NOT NULL, media TEXT NOT NULL, PRIMARY KEY(project,digest));
CREATE TABLE IF NOT EXISTS verified(project TEXT NOT NULL, build_key TEXT NOT NULL, manifest TEXT NOT NULL, PRIMARY KEY(project,build_key));
CREATE TABLE IF NOT EXISTS verified_attempts(project TEXT NOT NULL, build INTEGER NOT NULL, revision INTEGER NOT NULL,
    manifest TEXT NOT NULL, PRIMARY KEY(project,build));
CREATE INDEX IF NOT EXISTS verified_attempts_revision ON verified_attempts(project, revision DESC, build DESC);
CREATE TABLE IF NOT EXISTS page_cache(project TEXT NOT NULL, key TEXT NOT NULL, page TEXT NOT NULL, PRIMARY KEY(project,key));
CREATE TABLE IF NOT EXISTS page_grants(project TEXT NOT NULL, public TEXT NOT NULL, digest TEXT NOT NULL,
    PRIMARY KEY(project,public));
";

const RETAINED_OBJECTS: &str =
    "SELECT project,digest FROM blobs UNION SELECT project,digest FROM artifacts
    UNION SELECT project,digest FROM page_grants
    UNION SELECT project,json_extract(page,'$.sha256') FROM page_cache
    UNION SELECT project,json_extract(manifest,'$.synctex_sha256') FROM verified_attempts
    UNION SELECT a.project,json_extract(f.value,'$.sha256')
        FROM verified_attempts a,json_each(a.manifest,'$.feedback') f";

impl Store {
    pub(super) fn open(root: PathBuf) -> ApiResult<Self> {
        let db_path = root.join("revisions.sqlite3");
        if fs::symlink_metadata(&db_path).is_ok_and(|metadata| !metadata.is_file()) {
            return Err(ApiError::bad(
                "revision database path is not a regular file",
            ));
        }
        let connection = Connection::open(&db_path)?;
        connection.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA max_page_count=262144;",
        )?;
        connection.execute_batch(SCHEMA)?;
        let reader = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        // SQLite 3.51.3 fixed a race between WAL checkpoints and commits on
        // separate connections. Older system libraries keep automatic checkpointing.
        let checkpoint = if rusqlite::version_number() >= 3_051_003 {
            Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)
                .and_then(|checkpoint| {
                    checkpoint.pragma_update(None, "synchronous", "FULL")?;
                    checkpoint
                        .pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0))?;
                    Ok(Mutex::new(checkpoint))
                })
                .ok()
        } else {
            None
        };
        if checkpoint.is_some() {
            connection.pragma_update(None, "wal_autocheckpoint", AUTOCHECKPOINT_FALLBACK_PAGES)?;
        }
        let blobs = root.join("blobs");
        create_directory(&blobs)?;
        let mut store = Self {
            root,
            connection: Mutex::new(connection),
            reader: Mutex::new(reader),
            checkpoint,
            objects: Mutex::default(),
        };
        let mut connection = store.lock()?;
        let tx = connection.transaction()?;
        let abandoned = {
            let mut query =
                tx.prepare("SELECT id FROM builds WHERE state IN ('queued','running')")?;
            query
                .query_map([], |row| row.get::<_, i64>(0))?
                .collect::<Result<Vec<_>, _>>()?
        };
        for id in abandoned {
            finish(&tx, id, "failed", json!({"code":"SERVICE_RESTARTED"}))?;
        }
        tx.execute(
            "DELETE FROM page_grants WHERE rowid IN (SELECT rowid FROM (
                SELECT rowid,row_number() OVER (PARTITION BY project ORDER BY rowid DESC) AS position
                FROM page_grants) WHERE position>?)",
            [RETAINED_PAGE_GRANTS],
        )?;
        tx.execute(
            "DELETE FROM page_cache WHERE rowid IN (SELECT rowid FROM (
                SELECT rowid,row_number() OVER (PARTITION BY project ORDER BY rowid DESC) AS position
                FROM page_cache) WHERE position>?)",
            [RETAINED_PAGE_GRANTS],
        )?;
        tx.execute(
            &format!("DELETE FROM inline_blobs WHERE (project,digest) NOT IN ({RETAINED_OBJECTS})"),
            [],
        )?;
        tx.commit()?;
        let usage = store.collect_objects(&connection)?;
        // Make the initial namespaces durable before admitting concurrent writes.
        File::open(blobs)?.sync_all()?;
        File::open(&store.root)?.sync_all()?;
        drop(connection);
        store
            .objects
            .get_mut()
            .map_err(|_| ApiError::internal("object store lock failed"))?
            .bytes = usage;
        Ok(store)
    }

    // Called with the service directory lock held and before starting any request.
    fn collect_objects(&self, conn: &Connection) -> ApiResult<u64> {
        let mut query = conn.prepare(RETAINED_OBJECTS)?;
        let retained: HashSet<(String, String)> = query
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?;
        let objects = self.root.join("blobs");
        let mut size = 0u64;
        for area in fs::read_dir(objects)? {
            let area = area?;
            if !area.file_type()?.is_dir() {
                return Err(ApiError::internal(
                    "blob store contains an unexpected entry",
                ));
            }
            for record in fs::read_dir(area.path())? {
                let record = record?;
                if !record.file_type()?.is_file() {
                    return Err(ApiError::internal("blob store contains a non-file object"));
                }
                let pair = (
                    area.file_name().to_string_lossy().into_owned(),
                    record.file_name().to_string_lossy().into_owned(),
                );
                if retained.contains(&pair) {
                    size = size.saturating_add(record.metadata()?.len());
                } else {
                    fs::remove_file(record.path())?;
                }
            }
            File::open(area.path())?.sync_all()?;
        }
        Ok(size)
    }

    fn lock(&self) -> ApiResult<MutexGuard<'_, Connection>> {
        self.connection
            .lock()
            .map_err(|_| ApiError::internal("service storage lock failed"))
    }

    // Let viewers read committed WAL state while the next write waits for disk.
    fn read(&self) -> ApiResult<MutexGuard<'_, Connection>> {
        self.reader
            .lock()
            .map_err(|_| ApiError::internal("service read lock failed"))
    }

    pub(super) fn has_background_checkpoint(&self) -> bool {
        self.checkpoint.is_some()
    }

    pub(super) fn checkpoint_wal(&self) -> ApiResult<()> {
        let Some(checkpoint) = &self.checkpoint else {
            return Ok(());
        };
        let Ok(checkpoint) = checkpoint.try_lock() else {
            return Ok(());
        };
        let (busy, pages, copied) = wal_progress(&checkpoint)?;
        if busy != 0 || pages < BACKGROUND_WAL_PAGES || pages == copied {
            return Ok(());
        }
        {
            let Ok(writer) = self.connection.try_lock() else {
                return Ok(());
            };
            // A passive checkpoint can still compete with interactive WAL
            // commits for disk bandwidth. Defer it while an edit is active.
            let interactive: bool = writer.query_row(
                "SELECT EXISTS(SELECT 1 FROM heads h WHERE EXISTS(
                    SELECT 1 FROM builds WHERE project=h.project AND intent='interactive'
                    AND state IN ('queued','running')))",
                [],
                |row| row.get(0),
            )?;
            if interactive {
                return Ok(());
            }
        }
        let started = Instant::now();
        checkpoint.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(()))?;
        crate::timing::elapsed("storage.wal_checkpoint", started);
        Ok(())
    }

    fn object(&self, project: &str, digest: Sha256Digest) -> PathBuf {
        self.root
            .join("blobs")
            .join(project)
            .join(digest.to_string())
    }

    pub(super) fn save_object(
        &self,
        project: &str,
        digest: Sha256Digest,
        bytes: &[u8],
    ) -> ApiResult<()> {
        self.save_objects(project, &[(digest, bytes)])
    }

    pub(super) fn save_objects(
        &self,
        project: &str,
        objects: &[(Sha256Digest, &[u8])],
    ) -> ApiResult<()> {
        validate_objects(objects)?;
        self.save_checked_objects(project, objects)
    }

    pub(super) fn save_blob(
        &self,
        project: &str,
        digest: Sha256Digest,
        bytes: &[u8],
    ) -> ApiResult<()> {
        if Sha256Digest::of(bytes) != digest {
            return Err(super::blob_digest_mismatch());
        }
        let started = Instant::now();
        self.save_checked_objects(project, &[(digest, bytes)])?;
        crate::timing::elapsed("upload.store", started);
        let started = Instant::now();
        let result = self.allow_blob(project, digest, bytes.len());
        crate::timing::elapsed("upload.grant", started);
        result
    }

    fn save_checked_objects(
        &self,
        project: &str,
        objects: &[(Sha256Digest, &[u8])],
    ) -> ApiResult<()> {
        let mut state = self
            .objects
            .lock()
            .map_err(|_| ApiError::internal("object store lock failed"))?;
        let blobs = self.root.join("blobs");
        let parent = blobs.join(project);
        if create_directory(&parent)? {
            state.dirty_blob_dir = true;
        }
        let mut seen = HashSet::new();
        for group in objects.chunks(OBJECT_SYNC_GROUP) {
            let mut staged = Vec::new();
            let allocation = (|| {
                let mut projected = state.bytes;
                for &(digest, bytes) in group {
                    if !seen.insert(digest) {
                        continue;
                    }
                    let destination = self.object(project, digest);
                    if self
                        .open_object(project, digest)
                        .and_then(|file| {
                            Sha256Digest::read_bounded(file, bytes.len() as u64)
                                .map_err(ApiError::from)
                        })
                        .is_ok_and(|stored| stored == digest)
                    {
                        continue;
                    }
                    let replaced = fs::symlink_metadata(&destination)
                        .ok()
                        .map_or(0, |info| info.len());
                    let size = bytes.len() as u64;
                    if projected.saturating_add(size) > STORE_OBJECT_BYTES {
                        return Err(ApiError::busy("service object store is full"));
                    }
                    let mut file = tempfile::NamedTempFile::new_in(&parent)?;
                    file.write_all(bytes)?;
                    staged.push(StagedObject {
                        file,
                        destination,
                        size,
                        replaced,
                    });
                    projected = projected.saturating_sub(replaced).saturating_add(size);
                }
                Ok(())
            })();
            // Independent fsyncs can share device writeback. Publish only the
            // durable prefix if preparing or syncing a later object failed.
            publish_objects(project, &mut state, staged)?;
            allocation?;
        }
        sync_object_directories(&mut state, project, &blobs, &parent)
    }

    pub(super) fn receive_blob(
        &self,
        project: &str,
        digest: Sha256Digest,
        mut parts: tokio::sync::mpsc::Receiver<UploadPart>,
    ) -> ApiResult<()> {
        let started = Instant::now();
        let blobs = self.root.join("blobs");
        let parent = blobs.join(project);
        {
            let mut state = self
                .objects
                .lock()
                .map_err(|_| ApiError::internal("object store lock failed"))?;
            if create_directory(&parent)? {
                state.dirty_blob_dir = true;
            }
        }
        let mut file = tempfile::NamedTempFile::new_in(&parent)?;
        let mut output = BufWriter::with_capacity(256 * 1024, file.as_file_mut());
        let mut hash = Sha256::new();
        let mut size = 0u64;
        loop {
            match parts.blocking_recv() {
                Some(UploadPart::Data(data)) => {
                    size = size.saturating_add(data.len() as u64);
                    if size > LIMITS.source_bytes {
                        return Err(super::blob_too_large());
                    }
                    hash.update(&data);
                    output.write_all(&data)?;
                }
                Some(UploadPart::Complete) => break,
                None => return Err(ApiError::bad("blob upload was interrupted")),
            }
        }
        let actual: [u8; 32] = hash.finalize().into();
        if &actual != digest.bytes() {
            return Err(super::blob_digest_mismatch());
        }
        output.flush()?;
        drop(output);
        crate::timing::elapsed("upload.stream", started);
        let started = Instant::now();
        file.as_file().sync_all()?;
        crate::timing::elapsed("upload.fsync", started);
        let started = Instant::now();
        let destination = self.object(project, digest);
        let mut state = self
            .objects
            .lock()
            .map_err(|_| ApiError::internal("object store lock failed"))?;
        let replaced = fs::symlink_metadata(&destination)
            .ok()
            .map_or(0, |info| info.len());
        if state.bytes.saturating_sub(replaced).saturating_add(size) > STORE_OBJECT_BYTES {
            return Err(ApiError::busy("service object store is full"));
        }
        persist_object(
            project,
            &mut state,
            StagedObject {
                file,
                destination,
                size,
                replaced,
            },
        )?;
        sync_object_directories(&mut state, project, &blobs, &parent)?;
        drop(state);
        self.allow_blob(project, digest, size as usize)?;
        crate::timing::elapsed("upload.publish", started);
        Ok(())
    }

    pub(super) fn read_object(
        &self,
        project: &str,
        digest: Sha256Digest,
        limit: u64,
    ) -> ApiResult<Vec<u8>> {
        let inline: Option<Vec<u8>> = self
            .read()?
            .prepare_cached(
                "SELECT data FROM inline_blobs WHERE project=? AND digest=? AND length(data)<=?",
            )?
            .query_row(
                params![
                    project,
                    digest.to_string(),
                    i64::try_from(limit).unwrap_or(i64::MAX)
                ],
                |row| row.get(0),
            )
            .optional()?;
        let bytes = match inline {
            Some(bytes) => bytes,
            None => self.read_object_bytes(project, digest, limit)?,
        };
        if Sha256Digest::of(&bytes) != digest {
            return Err(ApiError::internal(
                "stored object failed integrity verification",
            ));
        }
        Ok(bytes)
    }

    fn read_object_bytes(
        &self,
        project: &str,
        digest: Sha256Digest,
        limit: u64,
    ) -> ApiResult<Vec<u8>> {
        let file = self.open_object(project, digest)?;
        let mut bytes = Vec::new();
        let size = file.metadata()?.len().min(limit);
        // Avoid growing and copying the buffer repeatedly for large inputs.
        bytes
            .try_reserve_exact(size as usize)
            .map_err(|error| ApiError::internal(error.to_string()))?;
        file.take(limit + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > limit {
            return Err(ApiError::internal(
                "stored object failed integrity verification",
            ));
        }
        Ok(bytes)
    }

    fn open_object(&self, project: &str, digest: Sha256Digest) -> ApiResult<File> {
        let path = self.object(project, digest);
        let handle = rustix::fs::openat2(
            rustix::fs::CWD,
            path,
            rustix::fs::OFlags::PATH | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
            rustix::fs::ResolveFlags::NO_SYMLINKS,
        )
        .map_err(io::Error::from)?;
        Ok(crate::fs::read_regular(&handle).map_err(io::Error::from)?)
    }

    pub(super) fn allow_blob(
        &self,
        project: &str,
        digest: Sha256Digest,
        size: usize,
    ) -> ApiResult<()> {
        let mut connection = self.lock()?;
        let tx = connection.transaction()?;
        let digest = digest.to_string();
        tx.execute(
            "INSERT OR IGNORE INTO blobs(project,digest,bytes) VALUES(?,?,?)",
            params![project, digest, size as i64],
        )?;
        tx.execute(
            "DELETE FROM inline_blobs WHERE project=? AND digest=?",
            params![project, digest],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(super) fn allow_blobs(
        &self,
        project: &str,
        objects: &[(Sha256Digest, &[u8])],
    ) -> ApiResult<()> {
        let mut connection = self.lock()?;
        let transaction = connection.transaction()?;
        {
            let mut insert = transaction.prepare_cached(
                "INSERT OR IGNORE INTO blobs(project,digest,bytes) VALUES(?,?,?)",
            )?;
            let mut replace = transaction
                .prepare_cached("DELETE FROM inline_blobs WHERE project=? AND digest=?")?;
            for &(digest, bytes) in objects {
                let digest = digest.to_string();
                insert.execute(params![project, digest, bytes.len() as i64])?;
                replace.execute(params![project, digest])?;
            }
        }
        transaction.commit()?;
        Ok(())
    }

    pub(super) fn load_snapshot_file(
        &self,
        project: &str,
        digest: Sha256Digest,
        size: u64,
    ) -> Result<Vec<u8>, BuildError> {
        self.read_source(project, digest, size, self.source_blob(project, digest))
    }

    fn read_source(
        &self,
        project: &str,
        digest: Sha256Digest,
        size: u64,
        source: ApiResult<Option<StoredSource>>,
    ) -> Result<Vec<u8>, BuildError> {
        let result = (|| {
            let source = source?.ok_or_else(ApiError::not_found)?;
            if u64::try_from(source.size) != Ok(size) {
                return Err(ApiError::internal("snapshot grant has the wrong length"));
            }
            // Snapshot::from_manifest validates the length and digest before using the bytes.
            match source.inline {
                Some(bytes) => Ok(bytes),
                None => self.read_object_bytes(project, digest, size),
            }
        })();
        result.map_err(|_| {
            BuildError::new(
                Stage::Snapshot,
                ErrorCode::StorageError,
                "snapshot blob is missing or corrupt",
            )
        })
    }

    fn source_blob(&self, project: &str, digest: Sha256Digest) -> ApiResult<Option<StoredSource>> {
        Self::source_blob_in(&*self.read()?, project, digest)
    }

    fn source_blob_in(
        connection: &Connection,
        project: &str,
        digest: Sha256Digest,
    ) -> ApiResult<Option<StoredSource>> {
        Ok(connection
            .prepare_cached(
                "SELECT b.bytes,i.data FROM blobs b LEFT JOIN inline_blobs i USING(project,digest)
             WHERE b.project=? AND b.digest=?",
            )?
            .query_row(params![project, digest.to_string()], |row| {
                Ok(StoredSource {
                    size: row.get(0)?,
                    inline: row.get(1)?,
                })
            })
            .optional()?)
    }

    pub(super) fn has_blob(
        &self,
        project: &str,
        digest: Sha256Digest,
        size: u64,
    ) -> ApiResult<bool> {
        let Some(source) = self.source_blob(project, digest)? else {
            return Ok(false);
        };
        if u64::try_from(source.size) != Ok(size) {
            return Ok(false);
        }
        if let Some(bytes) = source.inline {
            return Ok(bytes.len() as u64 == size && Sha256Digest::of(&bytes) == digest);
        }
        let verified = self.open_object(project, digest).and_then(|file| {
            if file.metadata()?.len() != size {
                return Ok(false);
            }
            Ok(Sha256Digest::read_bounded(file, size)? == digest)
        });
        // A missing or corrupt object must be uploaded again.
        Ok(verified.unwrap_or(false))
    }

    pub(super) fn head_identity(&self, project: &str) -> ApiResult<Option<(i64, String)>> {
        Ok(self.read()?.query_row(
            "SELECT h.revision,s.digest FROM heads h JOIN snapshots s ON s.project=h.project AND s.revision=h.revision WHERE h.project=?",
            [project], |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?)
    }

    pub(super) fn head(&self, project: &str) -> ApiResult<Option<(Revision, SnapshotManifest)>> {
        let connection = self.read()?;
        let row: Option<(i64, String)> = connection.query_row(
            "SELECT h.revision,s.manifest FROM heads h JOIN snapshots s ON s.project=h.project AND s.revision=h.revision WHERE h.project=?",
            [project], |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?;
        row.map(|(revision, body)| {
            let manifest: SnapshotManifest = serde_json::from_str(&body)?;
            Ok((
                Revision {
                    revision,
                    snapshot: manifest.snapshot_sha256,
                    tree_sha256: manifest.tree_sha256,
                },
                manifest,
            ))
        })
        .transpose()
    }

    pub(super) fn snapshot(
        &self,
        project: &str,
        update: SnapshotUpdate,
        profile: &Profile,
    ) -> ApiResult<(Revision, Vec<i64>)> {
        let mut connection = self.lock()?;
        let tx = connection.transaction()?;
        let (revision, revoked, _) = self.record_snapshot(&tx, project, update, profile)?;
        tx.commit()?;
        Ok((revision, revoked))
    }

    fn record_snapshot(
        &self,
        tx: &Transaction<'_>,
        project: &str,
        update: SnapshotUpdate,
        profile: &Profile,
    ) -> ApiResult<(Revision, Vec<i64>, SnapshotManifest)> {
        if update.changes.len() > LIMITS.source_entries
            || update.deletions.len() > LIMITS.source_entries
        {
            return Err(ApiError::bad(
                "snapshot update exceeds the source entry limit",
            ));
        }
        let head: Option<i64> = tx
            .query_row(
                "SELECT revision FROM heads WHERE project=?",
                [project],
                |row| row.get(0),
            )
            .optional()?;
        if update.parent != head {
            return Err(ApiError::conflict("snapshot parent is stale"));
        }
        let mut entries = std::collections::BTreeMap::new();
        if let Some(parent) = head {
            let parent = manifest(tx, project, parent)?;
            entries.extend(
                parent
                    .entries
                    .into_iter()
                    .map(|entry| (entry.path.clone(), entry)),
            );
        }
        let mut seen = std::collections::HashSet::new();
        for path in update.deletions {
            if !portable_relative(&path)
                || !seen.insert(path.clone())
                || entries.remove(&path).is_none()
            {
                return Err(ApiError::bad("invalid or duplicate deletion"));
            }
        }
        {
            let mut blobs = HashSet::new();
            let mut grant = tx.prepare_cached(
                "SELECT b.bytes,length(i.data) FROM blobs b LEFT JOIN inline_blobs i USING(project,digest)
                 WHERE b.project=? AND b.digest=?",
            )?;
            for entry in update.changes {
                if !seen.insert(entry.path.clone()) {
                    return Err(ApiError::bad("duplicate snapshot change"));
                }
                if let EntryContent::File { bytes, sha256 } = entry.content
                    && blobs.insert((sha256, bytes))
                {
                    let granted: Option<(i64, Option<i64>)> = grant
                        .query_row(params![project, sha256.to_string()], |row| {
                            Ok((row.get(0)?, row.get(1)?))
                        })
                        .optional()?;
                    let present = granted.is_some_and(|(granted, inline)| {
                        u64::try_from(granted) == Ok(bytes)
                            && inline.map_or_else(
                                || self.object(project, sha256).is_file(),
                                |size| size == granted,
                            )
                    });
                    if !present {
                        return Err(ApiError::conflict(
                            "a source blob is missing for this project",
                        ));
                    }
                }
                entries.insert(entry.path.clone(), entry);
            }
        }
        let manifest = SnapshotManifest::remote(
            project_scope(project),
            update.root,
            entries.into_values().collect(),
            profile,
        )
        .map_err(|error| ApiError::bad(error.to_string()))?;
        let revision = head
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| ApiError::internal("revision sequence exhausted"))?;
        tx.execute(
            "INSERT INTO snapshots(project,revision,digest,manifest) VALUES(?,?,?,?)",
            params![
                project,
                revision,
                manifest.snapshot_sha256.to_string(),
                serde_json::to_string(&manifest)?
            ],
        )?;
        tx.execute(
            "INSERT INTO heads(project,revision) VALUES(?,?) ON CONFLICT(project) DO UPDATE SET revision=excluded.revision",
            params![project,revision],
        )?;
        let revoked = {
            let mut query = tx.prepare("SELECT id FROM builds WHERE project=? AND intent='interactive' AND state IN ('queued','running') AND revision<>?")?;
            query
                .query_map(params![project, revision], |row| row.get::<_, i64>(0))?
                .collect::<Result<Vec<_>, _>>()?
        };
        for id in &revoked {
            finish(tx, *id, "cancelled", json!({"code":"SUPERSEDED"}))?;
        }
        Ok((
            Revision {
                revision,
                snapshot: manifest.snapshot_sha256,
                tree_sha256: manifest.tree_sha256,
            },
            revoked,
            manifest,
        ))
    }

    pub(super) fn enqueue(&self, project: &str, request: &Request) -> ApiResult<Accepted> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let result = Self::record_build(&tx, project, request, || {
            Ok(manifest(&tx, project, request.revision)?.snapshot_sha256)
        })?;
        tx.commit()?;
        Ok(result)
    }

    pub(super) fn edit(
        &self,
        project: &str,
        edit: EditUpdate,
        profile: &Profile,
        may_start: bool,
        before_commit: impl FnOnce(i64, &Lease, Snapshot) -> bool,
    ) -> ApiResult<EditAdmission> {
        let changed: HashSet<_> = edit
            .update
            .changes
            .iter()
            .filter_map(|entry| match entry.content {
                EntryContent::File { sha256, bytes } => Some((sha256, bytes)),
                EntryContent::Directory => None,
            })
            .collect();
        let mut size = 0;
        let mut seen = HashSet::new();
        let mut objects = Vec::new();
        for blob in edit.blobs {
            size += blob.hex.len();
            if size > 2 * EDIT_SOURCE_BYTES {
                return Err(super::edit_too_large());
            }
            let bytes =
                hex::decode(blob.hex).map_err(|_| ApiError::bad("invalid edit blob encoding"))?;
            if !changed.contains(&(blob.digest, bytes.len() as u64)) || !seen.insert(blob.digest) {
                return Err(ApiError::bad("unexpected or duplicate edit blob"));
            }
            if Sha256Digest::of(&bytes) != blob.digest {
                return Err(super::blob_digest_mismatch());
            }
            objects.push((blob.digest, bytes));
        }
        let started = Instant::now();
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        if !objects.is_empty() {
            if !inline_space(&tx)? {
                return Err(super::edit_too_large());
            }
            let mut grant = tx.prepare_cached(
                "INSERT OR IGNORE INTO blobs(project,digest,bytes) VALUES(?,?,?)",
            )?;
            for (digest, bytes) in &objects {
                grant.execute(params![project, digest.to_string(), bytes.len() as i64])?;
            }
            write_inline_objects(
                &tx,
                project,
                objects
                    .iter()
                    .map(|(digest, bytes)| (*digest, bytes.as_slice())),
            )?;
        }
        let (revision, revoked, manifest) =
            self.record_snapshot(&tx, project, edit.update, profile)?;
        if revision.tree_sha256 != edit.tree {
            return Err(ApiError::conflict(
                "edit does not match the captured source tree",
            ));
        }
        let request = Request {
            snapshot: revision.snapshot,
            revision: revision.revision,
            request_id: edit.request_id,
            intent: Intent::Interactive,
            focus: Some(edit.focus),
            rebuild: false,
            chapter_preview: true,
            verify_only: edit.verify_only,
        };
        let mut accepted =
            Self::record_build(&tx, project, &request, || Ok(manifest.snapshot_sha256))?;
        accepted.revoked.extend(revoked);
        let lease = if may_start && accepted.created {
            if request.verify_only {
                mark_running(&tx, accepted.id, request.revision)?;
            }
            let lease = Lease {
                manifest,
                request: request.clone(),
            };
            // Keep this small and best-effort. The normal worker can load the
            // committed sources if this read fails or the tree is larger.
            let prepared = lease.manifest.source_bytes <= 512 * 1024
                && lease.manifest.entries.len() <= 128
                && Snapshot::from_manifest(lease.manifest.clone(), profile, |digest, size| {
                    self.read_source(
                        project,
                        digest,
                        size,
                        Self::source_blob_in(&tx, project, digest),
                    )
                })
                .is_ok_and(|snapshot| before_commit(accepted.id, &lease, snapshot));
            if prepared && !request.verify_only {
                mark_running(&tx, accepted.id, request.revision)?;
            }
            (request.verify_only || prepared).then_some(lease)
        } else {
            None
        };
        tx.commit()?;
        crate::timing::elapsed("snapshot.edit_commit", started);
        Ok(EditAdmission {
            revision,
            request,
            accepted,
            started: lease,
        })
    }

    fn record_build(
        tx: &Transaction<'_>,
        project: &str,
        request: &Request,
        snapshot_digest: impl FnOnce() -> ApiResult<Sha256Digest>,
    ) -> ApiResult<Accepted> {
        let data = serde_json::to_string(request)?;
        let existing: Option<(i64, String)> = tx
            .query_row(
                "SELECT id,request FROM builds WHERE project=? AND request_id=?",
                params![project, request.request_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((id, old)) = existing {
            if data != old {
                return Err(ApiError::conflict(
                    "idempotency key already has a different request",
                ));
            }
            return Ok(Accepted {
                id,
                created: false,
                revoked: Vec::new(),
            });
        }
        if snapshot_digest()? != request.snapshot {
            return Err(ApiError::conflict("revision and snapshot disagree"));
        }
        if request.intent == Intent::Interactive {
            let head: i64 = tx.query_row(
                "SELECT revision FROM heads WHERE project=?",
                [project],
                |row| row.get(0),
            )?;
            if head != request.revision {
                return Err(ApiError::conflict(
                    "interactive build requires the current revision",
                ));
            }
        }
        let queued: i64 = tx.query_row(
            "SELECT count(*) FROM builds WHERE state IN ('queued','running')",
            [],
            |row| row.get(0),
        )?;
        let project_queue: i64 = tx.query_row(
            "SELECT count(*) FROM builds WHERE project=? AND state IN ('queued','running')",
            [project],
            |row| row.get(0),
        )?;
        if queued >= 64 || project_queue >= 8 {
            return Err(ApiError::busy("build queue is full"));
        }
        let intent = if request.intent == Intent::Export {
            "export"
        } else {
            "interactive"
        };
        let revoked = if request.intent == Intent::Interactive {
            let mut query = tx.prepare(
                "SELECT id FROM builds WHERE project=? AND intent='interactive' AND state='queued'",
            )?;
            query
                .query_map([project], |row| row.get::<_, i64>(0))?
                .collect::<Result<Vec<_>, _>>()?
        } else {
            Vec::new()
        };
        for id in &revoked {
            finish(tx, *id, "cancelled", json!({"code":"COALESCED"}))?;
        }
        tx.execute("INSERT INTO builds(project,revision,intent,request_id,request,state) VALUES(?,?,?,?,?,'queued')",
            params![project,request.revision,intent,request.request_id,data])?;
        let id = tx.last_insert_rowid();
        event(
            tx,
            id,
            "accepted",
            json!({"revision":request.revision,"snapshot":request.snapshot}),
        )?;
        Ok(Accepted {
            id,
            created: true,
            revoked,
        })
    }

    pub(super) fn start(&self, project: &str, id: i64) -> ApiResult<Option<Lease>> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let request: Option<String> = tx
            .query_row(
                "SELECT request FROM builds WHERE project=? AND id=? AND state='queued'",
                params![project, id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(request) = request else {
            return Ok(None);
        };
        let request: Request = serde_json::from_str(&request)?;
        let manifest = manifest(&tx, project, request.revision)?;
        mark_running(&tx, id, request.revision)?;
        tx.commit()?;
        Ok(Some(Lease { manifest, request }))
    }

    pub(super) fn start_prepared(
        &self,
        project: &str,
        id: i64,
        request: &Request,
    ) -> ApiResult<bool> {
        let starting = Instant::now();
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let updated = tx.execute(
            "UPDATE builds SET state='running'
             WHERE project=? AND id=? AND revision=? AND request_id=? AND state='queued'",
            params![project, id, request.revision, request.request_id],
        )?;
        if updated == 0 {
            return Ok(false);
        }
        started(&tx, id, request.revision)?;
        tx.commit()?;
        crate::timing::elapsed("verification.start_commit", starting);
        Ok(true)
    }

    pub(super) fn peek(&self, project: &str, id: i64) -> ApiResult<Option<Lease>> {
        let conn = self.read()?;
        let body: Option<String> = conn
            .query_row(
                "SELECT request FROM builds WHERE project=? AND id=? AND state='queued'",
                params![project, id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(body) = body else {
            return Ok(None);
        };
        let request: Request = serde_json::from_str(&body)?;
        let manifest = manifest(&conn, project, request.revision)?;
        Ok(Some(Lease { manifest, request }))
    }

    pub(super) fn ancestor(
        &self,
        project: &str,
        revision: i64,
    ) -> ApiResult<Option<(i64, SnapshotManifest, VerifiedManifest)>> {
        let conn = self.read()?;
        let row: Option<(i64, String)> = conn.query_row(
            "SELECT revision,manifest FROM verified_attempts WHERE project=? AND revision<? ORDER BY revision DESC,build DESC LIMIT 1",
            params![project,revision], |row| Ok((row.get(0)?,row.get(1)?)),
        ).optional()?;
        row.map(|(revision, report)| {
            Ok((
                revision,
                manifest(&conn, project, revision)?,
                serde_json::from_str(&report)?,
            ))
        })
        .transpose()
    }

    pub(super) fn previous_feedback(
        &self,
        project: &str,
        before: i64,
    ) -> ApiResult<Option<Sha256Digest>> {
        let digest: Option<String> = self
            .read()?
            .query_row(
                "SELECT json_extract(manifest,'$.passes[#-1].feedback_sha256')
             FROM verified_attempts WHERE project=? AND revision<?
             ORDER BY revision DESC,build DESC LIMIT 1",
                params![project, before],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        digest
            .as_deref()
            .map(Sha256Digest::parse)
            .transpose()
            .map_err(ApiError::internal)
    }

    pub(super) fn verified_head(
        &self,
        project: &str,
        snapshot: Sha256Digest,
    ) -> ApiResult<Option<VerifiedHead>> {
        let report: Option<(i64, String, String, u32)> = self.read()?.query_row(
            "SELECT h.revision, json_extract(a.manifest,'$.pdf_sha256'), json_extract(a.manifest,'$.synctex_sha256'),
                    json_array_length(a.manifest,'$.pages') FROM heads h
             JOIN verified_attempts a ON a.project=h.project AND a.build=h.verified AND a.revision=h.revision
             JOIN snapshots s ON s.project=h.project AND s.revision=h.revision
             WHERE h.project=? AND s.digest=?",
            params![project, snapshot.to_string()], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        ).optional()?;
        report
            .map(|(revision, pdf, synctex, pages)| {
                Ok(VerifiedHead {
                    revision,
                    pdf: Sha256Digest::parse(&pdf).map_err(ApiError::internal)?,
                    synctex: Sha256Digest::parse(&synctex).map_err(ApiError::internal)?,
                    pages: pages as usize,
                })
            })
            .transpose()
    }

    pub(super) fn verified_warnings(
        &self,
        project: &str,
        revision: i64,
    ) -> ApiResult<Vec<crate::build::BuildWarning>> {
        let warnings: Option<String> = self.read()?.query_row(
            "SELECT json_extract(a.manifest,'$.warnings') FROM heads h
             JOIN verified_attempts a ON a.project=h.project AND a.build=h.verified AND a.revision=h.revision
             WHERE h.project=? AND h.revision=?",
            params![project, revision], |row| row.get::<_, Option<String>>(0),
        ).optional()?.flatten();
        Ok(warnings
            .map(|json| serde_json::from_str(&json))
            .transpose()?
            .unwrap_or_default())
    }

    pub(super) fn focus_source(
        &self,
        project: &str,
        revision: i64,
        path: &str,
    ) -> ApiResult<Option<Vec<u8>>> {
        let captured = manifest(&*self.read()?, project, revision)?;
        let Some(EntryContent::File { bytes, sha256 }) = captured
            .entries
            .into_iter()
            .find(|entry| entry.path == path)
            .map(|entry| entry.content)
        else {
            return Ok(None);
        };
        self.read_object(project, sha256, bytes).map(Some)
    }

    pub(super) fn preview_started(&self, project: &str, id: i64, lease: &Lease) -> ApiResult<()> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        if current(&tx, project, id, lease.request.revision)? {
            started(&tx, id, lease.request.revision)?;
            tx.commit()?;
        }
        Ok(())
    }

    pub(super) fn preview_miss(
        &self,
        project: &str,
        id: i64,
        lease: &Lease,
        error: &BuildError,
    ) -> ApiResult<()> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        if current(&tx, project, id, lease.request.revision)? {
            event(
                &tx,
                id,
                "preview_miss",
                json!({"revision":lease.request.revision,"snapshot":lease.request.snapshot,"error":error}),
            )?;
            tx.commit()?;
        }
        Ok(())
    }

    pub(super) fn page(
        &self,
        project: &str,
        id: i64,
        lease: &Lease,
        page: &RenderedPage,
        seed: Option<Sha256Digest>,
    ) -> ApiResult<bool> {
        let object = (page.sha256, page.png.as_slice());
        validate_objects(&[object])?;
        if page.png.len() <= INLINE_DRAFT_BYTES {
            let waiting = Instant::now();
            let mut conn = self.lock()?;
            crate::timing::elapsed("preview.draft_writer_wait", waiting);
            let tx = conn.transaction()?;
            if !current(&tx, project, id, lease.request.revision)? {
                return Ok(false);
            }
            if inline_space(&tx)? {
                write_inline_objects(&tx, project, std::iter::once(object))?;
                Self::record_page(&tx, project, id, lease, page, seed, None)?;
                let committing = Instant::now();
                tx.commit()?;
                crate::timing::elapsed("preview.draft_wal_commit", committing);
                return Ok(true);
            }
        } else if !current(&*self.read()?, project, id, lease.request.revision)? {
            return Ok(false);
        }

        self.save_checked_objects(project, &[object])?;
        self.commit_page(project, id, lease, page, seed, None)
    }

    pub(super) fn commit_page(
        &self,
        project: &str,
        id: i64,
        lease: &Lease,
        page: &RenderedPage,
        seed: Option<Sha256Digest>,
        draft_pages: Option<usize>,
    ) -> ApiResult<bool> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        if !current(&tx, project, id, lease.request.revision)? {
            return Ok(false);
        }
        Self::record_page(&tx, project, id, lease, page, seed, draft_pages)?;
        tx.commit()?;
        Ok(true)
    }

    fn record_page(
        tx: &Transaction<'_>,
        project: &str,
        id: i64,
        lease: &Lease,
        page: &RenderedPage,
        seed: Option<Sha256Digest>,
        draft_pages: Option<usize>,
    ) -> ApiResult<()> {
        let quality = "provisional";
        let grant = grant_page(tx, project, id, page, quality)?;
        let mut payload = page_event(lease, page, quality, false, seed, grant, draft_pages);
        if draft_pages.is_some() {
            payload["scope"] = json!("document_draft");
        }
        event(tx, id, "page_ready", payload)
    }

    pub(super) fn replay_page(
        &self,
        project: &str,
        report: &VerifiedManifest,
        focus: Option<&Anchor>,
    ) -> ApiResult<Option<RenderedPage>> {
        self.cached_page(
            project,
            report.pdf_sha256,
            report.synctex_sha256,
            report.profile_sha256,
            focus,
        )
    }

    pub(super) fn cached_page(
        &self,
        project: &str,
        pdf: Sha256Digest,
        synctex: Sha256Digest,
        profile: Sha256Digest,
        focus: Option<&Anchor>,
    ) -> ApiResult<Option<RenderedPage>> {
        let key = page_key(pdf, synctex, profile, focus)?;
        let data: Option<String> = self
            .read()?
            .query_row(
                "SELECT page FROM page_cache WHERE project=? AND key=?",
                params![project, key.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        let Some(data) = data else {
            return Ok(None);
        };
        let mut page: RenderedPage = serde_json::from_str(&data)?;
        let Ok(png) = self.read_object(project, page.sha256, 64 * 1024 * 1024) else {
            return Ok(None);
        };
        page.png = png;
        Ok(Some(page))
    }

    pub(super) fn cancel(&self, project: &str, id: i64) -> ApiResult<bool> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let state = job_state(&tx, project, id)?;
        if terminal(&state) {
            return Ok(false);
        }
        finish(&tx, id, "cancelled", json!({"code":"CANCELLED"}))?;
        tx.commit()?;
        Ok(true)
    }

    pub(super) fn fail(&self, project: &str, id: i64, data: Value) -> ApiResult<()> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        if !terminal(&job_state(&tx, project, id)?) {
            finish(&tx, id, "failed", data)?;
            tx.commit()?;
        }
        Ok(())
    }

    pub(super) fn replay(
        &self,
        project: &str,
        key: Sha256Digest,
    ) -> ApiResult<Option<VerifiedManifest>> {
        let saved: Option<String> = self
            .read()?
            .query_row(
                "SELECT manifest FROM verified WHERE project=? AND build_key=?",
                params![project, key.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        let Some(saved) = saved else {
            return Ok(None);
        };
        let manifest: VerifiedManifest = serde_json::from_str(&saved)?;
        if self
            .read_object(project, manifest.pdf_sha256, manifest.pdf_bytes as u64)
            .is_err()
            || self
                .read_object(project, manifest.synctex_sha256, 32 * 1024 * 1024)
                .is_err()
        {
            return Ok(None);
        }
        Ok(Some(manifest))
    }

    pub(super) fn publish(
        &self,
        project: &str,
        id: i64,
        lease: &Lease,
        candidate: &Candidate,
        reuse: Reuse,
        usage: Usage,
    ) -> ApiResult<bool> {
        let started = Instant::now();
        let page = candidate.verified_page.as_ref();
        let mut objects = vec![
            (candidate.manifest.pdf_sha256, candidate.pdf.bytes()),
            (candidate.manifest.synctex_sha256, candidate.synctex.bytes()),
        ];
        if let Some(page) = page {
            objects.push((page.sha256, &page.png));
        }
        let feedback = candidate.feedback.files();
        if feedback.len() != candidate.manifest.feedback.len() {
            return Err(ApiError::internal(
                "verification feedback does not match the manifest",
            ));
        }
        for ((path, bytes), record) in feedback.zip(&candidate.manifest.feedback) {
            if path != record.path || bytes.len() != record.bytes {
                return Err(ApiError::internal(
                    "verification feedback does not match the manifest",
                ));
            }
            objects.push((record.sha256, bytes));
        }
        validate_objects(&objects)?;
        if lease.request.intent == Intent::Interactive
            && lease.request.chapter_preview
            && lease.request.focus.is_some()
            && objects.iter().map(|(_, bytes)| bytes.len()).sum::<usize>() <= INLINE_RESULT_BYTES
        {
            let mut connection = self.lock()?;
            crate::timing::elapsed("verification.writer_wait", started);
            let tx = connection.transaction()?;
            if inline_space(&tx)? {
                let committed = Self::record_verification(
                    &tx,
                    project,
                    id,
                    lease,
                    &candidate.manifest,
                    reuse,
                    page,
                )?;
                if committed {
                    write_inline_objects(&tx, project, objects.iter().copied())?;
                    write_usage(&tx, id, &serde_json::to_string(&usage)?)?;
                }
                let committing = Instant::now();
                tx.commit()?;
                crate::timing::elapsed("verification.wal_commit", committing);
                crate::timing::elapsed("verification.inline_commit", started);
                return Ok(committed);
            }
        }
        // A provisional page can already hold these exact bytes in the durable store.
        let objects = {
            let conn = self.read()?;
            let mut existing = conn.prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM inline_blobs WHERE project=? AND digest=? AND data=?)",
            )?;
            let mut pending = Vec::new();
            for (digest, bytes) in objects {
                if bytes.len() > INLINE_RESULT_BYTES
                    || !existing.query_row(params![project, digest.to_string(), bytes], |row| {
                        row.get::<_, bool>(0)
                    })?
                {
                    pending.push((digest, bytes));
                }
            }
            pending
        };
        if !objects.is_empty() {
            self.save_checked_objects(project, &objects)?;
        }
        crate::timing::elapsed("verification.retain", started);
        self.commit_verification(|tx| {
            let committed = Self::record_verification(
                tx,
                project,
                id,
                lease,
                &candidate.manifest,
                reuse,
                page,
            )?;
            if committed {
                write_usage(tx, id, &serde_json::to_string(&usage)?)?;
            }
            Ok(committed)
        })
    }

    pub(super) fn commit(
        &self,
        project: &str,
        id: i64,
        lease: &Lease,
        report: &VerifiedManifest,
        reuse: Reuse,
        final_page: Option<&RenderedPage>,
    ) -> ApiResult<bool> {
        self.commit_verification(|tx| {
            Self::record_verification(tx, project, id, lease, report, reuse, final_page)
        })
    }

    fn commit_verification(
        &self,
        record: impl FnOnce(&Transaction<'_>) -> ApiResult<bool>,
    ) -> ApiResult<bool> {
        let started = Instant::now();
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let result = record(&tx)?;
        tx.commit()?;
        crate::timing::elapsed("verification.commit", started);
        Ok(result)
    }

    fn record_verification(
        tx: &Transaction<'_>,
        project: &str,
        id: i64,
        lease: &Lease,
        report: &VerifiedManifest,
        reuse: Reuse,
        final_page: Option<&RenderedPage>,
    ) -> ApiResult<bool> {
        let cached = matches!(reuse, Reuse::Replay);
        let cacheable = !matches!(reuse, Reuse::Clean);
        if job_state(tx, project, id)? != "running" {
            return Ok(false);
        }
        if report.snapshot_sha256 != lease.manifest.snapshot_sha256
            || report.project_scope != lease.manifest.project_scope
        {
            return Err(ApiError::internal("worker returned the wrong snapshot"));
        }
        if lease.request.intent == Intent::Interactive {
            let head: i64 = tx.query_row(
                "SELECT revision FROM heads WHERE project=?",
                [project],
                |row| row.get(0),
            )?;
            if head != lease.request.revision {
                finish(tx, id, "cancelled", json!({"code":"SUPERSEDED"}))?;
                return Ok(false);
            }
            tx.execute(
                "UPDATE heads SET verified=? WHERE project=? AND revision=?",
                params![id, project, head],
            )?;
        }
        let data = serde_json::to_string(report)?;
        tx.execute(
            "INSERT INTO verified_attempts(project,build,revision,manifest) VALUES(?,?,?,?)",
            params![project, id, lease.request.revision, data],
        )?;
        if cacheable {
            tx.execute(
                "INSERT OR REPLACE INTO verified(project,build_key,manifest) VALUES(?,?,?)",
                params![project, report.build_key.to_string(), data],
            )?;
        }
        if let Some(page) = final_page {
            let grant = grant_page(tx, project, id, page, "verified")?;
            let key = page_key(
                report.pdf_sha256,
                report.synctex_sha256,
                report.profile_sha256,
                lease.request.focus.as_ref(),
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO page_cache(project,key,page) VALUES(?,?,?)",
                params![project, key.to_string(), serde_json::to_string(page)?],
            )?;
            event(
                tx,
                id,
                "page_ready",
                page_event(
                    lease,
                    page,
                    "verified",
                    cached,
                    None,
                    grant,
                    Some(report.pages.len()),
                ),
            )?;
        }
        tx.execute(
            "INSERT OR IGNORE INTO artifacts(project,digest,media) VALUES(?,?,'application/pdf')",
            params![project, report.pdf_sha256.to_string()],
        )?;
        finish(
            tx,
            id,
            "verified",
            json!({
                "revision":lease.request.revision,"snapshot":report.snapshot_sha256,
                "artifact":report.pdf_sha256,"page_count":report.pages.len(),"exact_replay":cached,"passes":if cached { &[][..] } else { report.passes.as_slice() },
            }),
        )?;
        Ok(true)
    }

    pub(super) fn record_usage(&self, id: i64, usage: Usage) -> ApiResult<()> {
        let summary = serde_json::to_string(&usage)?;
        let persisted = self.read()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM build_usage WHERE build=? AND summary=?)",
            params![id, summary],
            |row| row.get::<_, bool>(0),
        )?;
        if persisted {
            return Ok(());
        }
        write_usage(&*self.lock()?, id, &summary)
    }

    pub(super) fn usage(&self, project: &str, id: i64) -> ApiResult<Option<Usage>> {
        let conn = self.read()?;
        let _ = job_state(&conn, project, id)?;
        let row: Option<String> = conn
            .query_row(
                "SELECT summary FROM build_usage WHERE build=?",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        row.map(|body| serde_json::from_str(&body).map_err(ApiError::from))
            .transpose()
    }

    pub(super) fn events(
        &self,
        project: &str,
        id: i64,
        after: i64,
    ) -> ApiResult<(Vec<(i64, String)>, bool)> {
        let mut conn = self.read()?;
        let tx = conn.transaction()?;
        let state = job_state(&tx, project, id)?;
        let mut query = tx.prepare_cached(
            "SELECT seq,body FROM events WHERE build=? AND seq>? ORDER BY seq LIMIT 128",
        )?;
        let rows = query
            .query_map(params![id, after], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok((rows, terminal(&state)))
    }

    pub(super) fn artifact_media(
        &self,
        project: &str,
        digest: Sha256Digest,
    ) -> ApiResult<(String, Sha256Digest)> {
        let connection = self.read()?;
        if let Some(object) = connection
            .query_row(
                "SELECT digest FROM page_grants WHERE project=? AND public=?",
                params![project, digest.to_string()],
                |row| row.get::<_, String>(0),
            )
            .optional()?
        {
            return Ok((
                "image/png".into(),
                Sha256Digest::parse(&object).map_err(ApiError::internal)?,
            ));
        }
        connection
            .query_row(
                "SELECT media FROM artifacts WHERE project=? AND digest=?",
                params![project, digest.to_string()],
                |row| row.get(0),
            )
            .optional()?
            .map(|media| (media, digest))
            .ok_or_else(ApiError::not_found)
    }
}

fn validate_objects(objects: &[(Sha256Digest, &[u8])]) -> ApiResult<()> {
    for &(digest, bytes) in objects {
        if Sha256Digest::of(bytes) != digest {
            return Err(ApiError::bad("blob digest mismatch"));
        }
    }
    Ok(())
}

fn wal_progress(conn: &Connection) -> ApiResult<(i64, i64, i64)> {
    // Use logical frame counts so a recycled, preallocated WAL can stay idle.
    Ok(conn.query_row("PRAGMA wal_checkpoint(NOOP)", [], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
    })?)
}

fn write_usage(conn: &Connection, id: i64, summary: &str) -> ApiResult<()> {
    conn.execute(
        "INSERT INTO build_usage(build,summary) VALUES(?,?) ON CONFLICT(build)
         DO UPDATE SET summary=excluded.summary WHERE summary<>excluded.summary",
        params![id, summary],
    )?;
    Ok(())
}

fn inline_space(tx: &Transaction<'_>) -> ApiResult<bool> {
    let bytes: i64 = tx.query_row(
        "SELECT page_count * page_size FROM pragma_page_count(),pragma_page_size()",
        [],
        |row| row.get(0),
    )?;
    Ok(bytes < INLINE_DATABASE_BYTES)
}

fn write_inline_objects<'a>(
    tx: &Transaction<'_>,
    project: &str,
    objects: impl Iterator<Item = (Sha256Digest, &'a [u8])>,
) -> ApiResult<()> {
    let mut write = tx.prepare_cached(
        "INSERT INTO inline_blobs(project,digest,data) VALUES(?,?,?) ON CONFLICT(project,digest)
         DO UPDATE SET data=excluded.data WHERE data<>excluded.data",
    )?;
    for (digest, bytes) in objects {
        write.execute(params![project, digest.to_string(), bytes])?;
    }
    Ok(())
}

fn manifest(conn: &Connection, project: &str, revision: i64) -> ApiResult<SnapshotManifest> {
    let data: String = conn
        .query_row(
            "SELECT manifest FROM snapshots WHERE project=? AND revision=?",
            params![project, revision],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(ApiError::not_found)?;
    Ok(serde_json::from_str(&data)?)
}

fn started(tx: &Transaction<'_>, id: i64, revision: i64) -> ApiResult<()> {
    let seen: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM events WHERE build=? AND json_extract(body,'$.kind')='started')", [id], |row| row.get(0))?;
    if !seen {
        event(tx, id, "started", json!({"revision":revision}))?;
    }
    Ok(())
}

fn mark_running(tx: &Transaction<'_>, id: i64, revision: i64) -> ApiResult<()> {
    tx.execute("UPDATE builds SET state='running' WHERE id=?", [id])?;
    started(tx, id, revision)
}

fn current(conn: &Connection, project: &str, id: i64, revision: i64) -> ApiResult<bool> {
    let head: Option<i64> = conn
        .query_row(
            "SELECT revision FROM heads WHERE project=?",
            [project],
            |row| row.get(0),
        )
        .optional()?;
    Ok(head == Some(revision) && !terminal(&job_state(conn, project, id)?))
}

fn grant_page(
    tx: &Transaction<'_>,
    project: &str,
    id: i64,
    page: &RenderedPage,
    quality: &str,
) -> ApiResult<Sha256Digest> {
    let mut hash = IdentityHash::new(b"hlatex/page-grant/v1");
    hash.field(project.as_bytes());
    hash.field(&id.to_be_bytes());
    hash.field(page.sha256.bytes());
    hash.field(quality.as_bytes());
    let public = hash.finish();
    tx.execute(
        "INSERT OR IGNORE INTO page_grants(project,public,digest) VALUES(?,?,?)",
        params![project, public.to_string(), page.sha256.to_string()],
    )?;
    Ok(public)
}

fn page_event(
    lease: &Lease,
    render: &RenderedPage,
    quality: &str,
    cached: bool,
    seed: Option<Sha256Digest>,
    grant: Sha256Digest,
    page_count: Option<usize>,
) -> Value {
    json!({"revision":lease.request.revision,"snapshot":lease.request.snapshot,"artifact":grant,"artifact_sha256":render.sha256,
        "physical_page":(render.unit.is_none() && !render.title_draft).then_some(render.physical_page),"local_page":render.physical_page,"unit":render.unit,"page_count":page_count,
        "scope":if render.chapter_draft { "chapter_draft" } else if render.title_draft { "title_draft" } else if render.unit.is_some() { "unit" } else { "root" },
        "pending":if quality == "provisional" { vec!["verify"] } else { vec![] },
        "dpi":render.dpi,"width":render.width,"height":render.height,"checkpoint":render.checkpoint,
        "checkpoint_replay":render.checkpoint_replay,
        "timing":{"tex_ms":render.tex_ms,"render_ms":render.render_ms,"encode_ms":render.encode_ms,"total_ms":render.total_ms,"combined":render.combined},"mapping":render.mapping,"quality":quality,"exact_replay":cached,"focus":lease.request.focus,"seed_snapshot":seed})
}

fn page_key(
    pdf: Sha256Digest,
    synctex: Sha256Digest,
    profile: Sha256Digest,
    focus: Option<&Anchor>,
) -> ApiResult<Sha256Digest> {
    let mut hash = IdentityHash::new(b"hlatex/verified-pages/96dpi/rgb/v4");
    hash.field(pdf.bytes());
    hash.field(synctex.bytes());
    hash.field(profile.bytes());
    hash.field(include_bytes!("../runner/render.sh"));
    hash.field(&serde_json::to_vec(&focus)?);
    Ok(hash.finish())
}

fn job_state(conn: &Connection, project: &str, id: i64) -> ApiResult<String> {
    conn.query_row(
        "SELECT state FROM builds WHERE project=? AND id=?",
        params![project, id],
        |row| row.get(0),
    )
    .optional()?
    .ok_or_else(ApiError::not_found)
}

fn terminal(state: &str) -> bool {
    matches!(state, "verified" | "failed" | "cancelled")
}

fn event(tx: &Transaction<'_>, id: i64, kind: &str, body: Value) -> ApiResult<()> {
    let seq: i64 = tx.query_row(
        "SELECT coalesce(max(seq),0)+1 FROM events WHERE build=?",
        [id],
        |row| row.get(0),
    )?;
    let payload = json!({"v":1,"seq":seq,"kind":kind,"build":id,"data":body});
    tx.execute(
        "INSERT INTO events(build,seq,body) VALUES(?,?,?)",
        params![id, seq, payload.to_string()],
    )?;
    Ok(())
}

fn finish(tx: &Transaction<'_>, id: i64, state: &str, body: Value) -> ApiResult<()> {
    let updated = tx.execute(
        "UPDATE builds SET state=? WHERE id=? AND state IN ('queued','running')",
        params![state, id],
    )?;
    if updated != 0 {
        if matches!(state, "cancelled" | "failed") {
            tx.execute(
                "DELETE FROM page_grants WHERE project=(SELECT project FROM builds WHERE id=?)
                 AND public IN (SELECT json_extract(body,'$.data.artifact') FROM events WHERE build=?
                    AND json_extract(body,'$.kind')='page_ready' AND json_extract(body,'$.data.quality')='provisional')",
                params![id,id],
            )?;
        }
        event(tx, id, state, body)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::{DEFAULT_PROFILE, FIXED_CLOCK};

    #[test]
    fn focused_edit_commits_source_head_and_build_together() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path().to_owned()).unwrap();
        let profile = Profile::resolve(DEFAULT_PROFILE).unwrap();
        let entry = |bytes: &[u8]| ManifestEntry {
            path: "main.tex".into(),
            mode: 0o444,
            mtime: FIXED_CLOCK.source_date_epoch,
            content: EntryContent::File {
                bytes: bytes.len() as u64,
                sha256: Sha256Digest::of(bytes),
            },
        };
        let update = |parent, bytes: &[u8]| SnapshotUpdate {
            parent,
            root: "main.tex".into(),
            changes: vec![entry(bytes)],
            deletions: vec![],
        };
        let original = b"initial text";
        store
            .save_blob("paper", Sha256Digest::of(original), original)
            .unwrap();
        let (initial, _) = store
            .snapshot("paper", update(None, original), &profile)
            .unwrap();
        let previous = store
            .enqueue(
                "paper",
                &Request {
                    revision: initial.revision,
                    snapshot: initial.snapshot,
                    request_id: "old".into(),
                    intent: Intent::Interactive,
                    focus: None,
                    rebuild: false,
                    chapter_preview: false,
                    verify_only: false,
                },
            )
            .unwrap();
        let changed = b"edited text";
        let digest = Sha256Digest::of(changed);
        let manifest = SnapshotManifest::remote(
            project_scope("paper"),
            "main.tex".into(),
            vec![entry(changed)],
            &profile,
        )
        .unwrap();
        let edit = |tree| EditUpdate {
            update: update(Some(initial.revision), changed),
            tree,
            request_id: "editor request".into(),
            verify_only: true,
            focus: Anchor {
                path: "main.tex".into(),
                line: 1,
                column: 1,
            },
            blobs: vec![EditBlob {
                digest,
                hex: hex::encode(changed),
            }],
        };
        assert!(
            store
                .edit(
                    "paper",
                    edit(initial.tree_sha256),
                    &profile,
                    true,
                    |_, _, _| { panic!("a mismatched tree cannot start verification") }
                )
                .is_err()
        );
        assert!(store.peek("paper", previous.id).unwrap().is_some());
        assert!(
            !store
                .has_blob("paper", digest, changed.len() as u64)
                .unwrap()
        );

        // Force a failure at COMMIT, after the worker could have started.
        store.lock().unwrap().execute_batch(
            "PRAGMA foreign_keys=ON;
             CREATE TABLE allowed_edit(id INTEGER PRIMARY KEY);
             CREATE TABLE edit_gate(id INTEGER REFERENCES allowed_edit(id) DEFERRABLE INITIALLY DEFERRED);
             CREATE TRIGGER reject_edit AFTER INSERT ON builds BEGIN INSERT INTO edit_gate VALUES(new.id); END;",
        ).unwrap();
        let observe = |id, lease: &Lease, snapshot: Snapshot| {
            assert_eq!(
                lease.manifest.snapshot_sha256,
                snapshot.manifest().snapshot_sha256
            );
            assert_eq!(snapshot.file("main.tex"), Some(changed.as_slice()));
            assert_eq!(
                store.head_identity("paper").unwrap().unwrap().0,
                initial.revision
            );
            assert!(
                !store
                    .has_blob("paper", digest, changed.len() as u64)
                    .unwrap()
            );
            assert!(store.events("paper", id, 0).is_err());
            true
        };
        let mut captured = None;
        let focused_preview = EditUpdate {
            verify_only: false,
            ..edit(manifest.tree_sha256)
        };
        let rejected = store.edit(
            "paper",
            focused_preview,
            &profile,
            true,
            |id, lease, snapshot| {
                captured = Some(id);
                observe(id, lease, snapshot)
            },
        );
        assert!(rejected.is_err());
        assert!(store.events("paper", captured.unwrap(), 0).is_err());
        assert!(store.peek("paper", previous.id).unwrap().is_some());
        assert!(
            !store
                .has_blob("paper", digest, changed.len() as u64)
                .unwrap()
        );
        store
            .lock()
            .unwrap()
            .execute_batch("DROP TRIGGER reject_edit")
            .unwrap();

        let admission = store
            .edit("paper", edit(manifest.tree_sha256), &profile, true, observe)
            .unwrap();
        let revision = admission.revision;
        let accepted = admission.accepted;
        let lease = admission.started.unwrap();
        assert_eq!(accepted.revoked, vec![previous.id]);
        assert_eq!(lease.manifest.snapshot_sha256, revision.snapshot);
        assert!(store.start("paper", accepted.id).unwrap().is_none());
        assert!(
            store
                .edit(
                    "paper",
                    edit(manifest.tree_sha256),
                    &profile,
                    false,
                    |_, _, _| false
                )
                .is_err()
        );
        assert!(!store.object("paper", digest).exists());
        {
            // A concurrent writer must not block readers or expose its uncommitted head.
            let mut writer = store.lock().unwrap();
            let tx = writer.transaction().unwrap();
            tx.execute(
                "UPDATE heads SET revision=? WHERE project='paper'",
                [initial.revision],
            )
            .unwrap();
            assert_eq!(
                store.head_identity("paper").unwrap().unwrap().0,
                revision.revision
            );
            assert!(!store.events("paper", accepted.id, 0).unwrap().0.is_empty());
            assert!(store.peek("paper", previous.id).unwrap().is_none());
        }
        let png = b"preview pixels";
        let png_digest = Sha256Digest::of(png);
        let mut page: RenderedPage = serde_json::from_value(json!({
            "physical_page": 1, "dpi": 96, "width": 1, "height": 1,
            "sha256": png_digest, "mapping": "source"
        }))
        .unwrap();
        page.png = png.to_vec();
        let events = store.events("paper", accepted.id, 0).unwrap().0;
        store
            .lock()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER reject_preview AFTER INSERT ON page_grants
             BEGIN INSERT INTO edit_gate VALUES(-1); END;",
            )
            .unwrap();
        assert!(
            store
                .page("paper", accepted.id, &lease, &page, None)
                .is_err()
        );
        assert_eq!(store.events("paper", accepted.id, 0).unwrap().0, events);
        assert!(store.read_object("paper", png_digest, 128).is_err());
        store
            .lock()
            .unwrap()
            .execute_batch("DROP TRIGGER reject_preview")
            .unwrap();
        assert!(
            store
                .page("paper", accepted.id, &lease, &page, None)
                .unwrap()
        );
        assert!(!store.object("paper", png_digest).exists());
        assert_eq!(store.read_object("paper", png_digest, 128).unwrap(), png);
        let mut prepared = lease.request.clone();
        prepared.request_id = "prepared edit".into();
        let next = store.enqueue("paper", &prepared).unwrap().id;
        store
            .lock()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER reject_start AFTER INSERT ON events
             WHEN json_extract(new.body,'$.kind')='started'
             BEGIN INSERT INTO edit_gate VALUES(-1); END;",
            )
            .unwrap();
        assert!(store.start_prepared("paper", next, &prepared).is_err());
        assert!(store.peek("paper", next).unwrap().is_some());
        assert_eq!(store.events("paper", next, 0).unwrap().0.len(), 1);
        store
            .lock()
            .unwrap()
            .execute_batch("DROP TRIGGER reject_start")
            .unwrap();
        assert!(store.start_prepared("paper", next, &prepared).unwrap());
        assert!(!store.start_prepared("paper", next, &prepared).unwrap());
        assert_eq!(store.events("paper", next, 0).unwrap().0.len(), 2);
        store.record_usage(next, Usage::default()).unwrap();
        {
            let _writer = store.lock().unwrap();
            store.record_usage(next, Usage::default()).unwrap();
        }
        drop(store);
        let store = Store::open(directory.path().to_owned()).unwrap();
        assert!(store.read_object("paper", png_digest, 128).is_err());
        page.png = vec![0; INLINE_DRAFT_BYTES + 1];
        page.sha256 = Sha256Digest::of(&page.png);
        assert!(
            !store
                .page("paper", accepted.id, &lease, &page, None)
                .unwrap()
        );
        assert!(!store.object("paper", page.sha256).exists());
        assert_eq!(
            store
                .load_snapshot_file("paper", digest, changed.len() as u64)
                .unwrap(),
            changed
        );
        assert!(
            !store
                .has_blob("other", digest, changed.len() as u64)
                .unwrap()
        );
        // The separate upload/snapshot API can still use the same content.
        let (mut head, _) = store
            .snapshot("paper", update(Some(revision.revision), changed), &profile)
            .unwrap();
        store.save_blob("paper", digest, changed).unwrap();
        assert!(
            store
                .source_blob("paper", digest)
                .unwrap()
                .unwrap()
                .inline
                .is_none()
        );
        assert!(
            store
                .has_blob("paper", digest, changed.len() as u64)
                .unwrap()
        );
        for starts in [false, true] {
            let edit = EditUpdate {
                update: update(Some(head.revision), changed),
                request_id: format!("focused preview starts {starts}"),
                verify_only: false,
                blobs: vec![],
                ..edit(manifest.tree_sha256)
            };
            let admission = store
                .edit("paper", edit, &profile, true, |id, _, snapshot| {
                    assert!(store.events("paper", id, 0).is_err());
                    assert_eq!(snapshot.file("main.tex"), Some(changed.as_slice()));
                    starts
                })
                .unwrap();
            assert_eq!(admission.started.is_some(), starts);
            assert_eq!(
                store
                    .events("paper", admission.accepted.id, 0)
                    .unwrap()
                    .0
                    .len(),
                if starts { 2 } else { 1 }
            );
            head = admission.revision;
        }
    }

    #[test]
    fn background_checkpoint_retries_after_a_reader_finishes() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path().to_owned()).unwrap();
        let Some(checkpoint) = &store.checkpoint else {
            return;
        };
        store
            .lock()
            .unwrap()
            .execute_batch("CREATE TABLE checkpoint_payload(bytes BLOB)")
            .unwrap();
        let mut reader = store.read().unwrap();
        let reading = reader.transaction().unwrap();
        let count = |connection: &Connection| {
            connection
                .query_row("SELECT count(*) FROM checkpoint_payload", [], |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap()
        };
        assert_eq!(count(&reading), 0);
        {
            let writer = store.lock().unwrap();
            let page_size: i64 = writer
                .pragma_query_value(None, "page_size", |row| row.get(0))
                .unwrap();
            writer
                .execute(
                    "INSERT INTO checkpoint_payload VALUES(zeroblob(?))",
                    [BACKGROUND_WAL_PAGES * page_size],
                )
                .unwrap();
        }
        store.checkpoint_wal().unwrap();
        let (_, pages, copied) = wal_progress(&checkpoint.lock().unwrap()).unwrap();
        assert!(pages >= BACKGROUND_WAL_PAGES && copied < pages);
        assert_eq!(count(&reading), 0);
        reading.commit().unwrap();
        store
            .lock()
            .unwrap()
            .execute_batch(
                "INSERT INTO heads(project,revision) VALUES('paper',1);
                 INSERT INTO builds(id,project,revision,intent,request_id,request,state)
                 VALUES(1,'paper',1,'interactive','edit','{}','queued')",
            )
            .unwrap();
        for state in ["queued", "running"] {
            store
                .lock()
                .unwrap()
                .execute("UPDATE builds SET state=? WHERE id=1", [state])
                .unwrap();
            store.checkpoint_wal().unwrap();
            let (_, _, unchanged) = wal_progress(&checkpoint.lock().unwrap()).unwrap();
            assert_eq!(unchanged, copied);
        }
        assert!(store.cancel("paper", 1).unwrap());
        store.checkpoint_wal().unwrap();
        let (_, pages, copied) = wal_progress(&checkpoint.lock().unwrap()).unwrap();
        assert!(pages >= BACKGROUND_WAL_PAGES && copied == pages);
        assert_eq!(count(&reader), 1);
    }

    #[test]
    fn streamed_upload_publishes_only_after_eof_and_digest_verification() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path().to_owned()).unwrap();
        let digest = Sha256Digest::of(b"complete");
        let upload = |tail: &'static [u8], complete| {
            let (send, receive) = tokio::sync::mpsc::channel(3);
            send.try_send(UploadPart::Data(axum::body::Bytes::from_static(b"com")))
                .unwrap();
            send.try_send(UploadPart::Data(axum::body::Bytes::from_static(tail)))
                .unwrap();
            if complete {
                send.try_send(UploadPart::Complete).unwrap();
            }
            drop(send);
            store.receive_blob("paper", digest, receive)
        };
        assert!(upload(b"plete", false).is_err());
        assert!(upload(b"xxxx", true).is_err());
        assert!(store.load_snapshot_file("paper", digest, 8).is_err());
        assert_eq!(
            fs::read_dir(directory.path().join("blobs/paper"))
                .unwrap()
                .count(),
            0
        );
        upload(b"plete", true).unwrap();
        assert_eq!(
            store.load_snapshot_file("paper", digest, 8).unwrap(),
            b"complete"
        );
        assert!(store.has_blob("paper", digest, 8).unwrap());
        assert!(!store.has_blob("other", digest, 8).unwrap());
        assert!(!store.has_blob("paper", digest, 7).unwrap());
        fs::write(store.object("paper", digest), b"bad data").unwrap();
        assert!(!store.has_blob("paper", digest, 8).unwrap());
        upload(b"plete", true).unwrap();
        assert!(store.has_blob("paper", digest, 8).unwrap());
    }

    #[test]
    fn an_identical_pdf_with_a_different_mapping_has_a_distinct_page_key() {
        let pdf = Sha256Digest::of(b"pdf");
        let profile = Sha256Digest::of(b"profile");
        let focus = Anchor {
            path: "main.tex".into(),
            line: 42,
            column: 1,
        };
        let key = |map| page_key(pdf, Sha256Digest::of(map), profile, Some(&focus)).unwrap();
        assert_ne!(key(b"original source map"), key(b"edited source map"));
    }

    #[test]
    fn object_quota_failure_preserves_existing_bytes() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(root.path().to_owned()).unwrap();
        let original = b"previous verified object";
        let digest = Sha256Digest::of(original);
        store.save_object("paper", digest, original).unwrap();
        store.objects.lock().unwrap().bytes = STORE_OBJECT_BYTES;
        let new = b"cannot be published";
        let failure = store
            .save_object("paper", Sha256Digest::of(new), new)
            .unwrap_err();
        assert_eq!(failure.0, axum::http::StatusCode::TOO_MANY_REQUESTS);
        assert!(!store.object("paper", Sha256Digest::of(new)).exists());
        assert_eq!(
            store
                .read_object("paper", digest, original.len() as u64)
                .unwrap(),
            original
        );
    }

    #[test]
    fn retrying_a_partial_object_batch_syncs_already_renamed_objects() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(root.path().to_owned()).unwrap();
        let original = b"first object";
        let digest = Sha256Digest::of(original);
        let later = b"second object";
        store.objects.lock().unwrap().bytes = STORE_OBJECT_BYTES - original.len() as u64;
        assert!(
            store
                .save_objects(
                    "paper",
                    &[(digest, original), (Sha256Digest::of(later), later)]
                )
                .is_err()
        );
        assert!(
            store
                .objects
                .lock()
                .unwrap()
                .dirty_projects
                .contains("paper")
        );
        assert!(store.objects.lock().unwrap().dirty_blob_dir);

        store.save_object("paper", digest, original).unwrap();
        let state = store.objects.lock().unwrap();
        assert!(!state.dirty_projects.contains("paper"));
        assert!(!state.dirty_blob_dir);
        assert_eq!(
            store
                .read_object("paper", digest, original.len() as u64)
                .unwrap(),
            original
        );
    }

    #[test]
    fn ten_thousand_late_workers_cannot_commit_after_head_advance() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(root.path().into()).unwrap();
        store
            .lock()
            .unwrap()
            .execute_batch("PRAGMA synchronous=OFF")
            .unwrap();
        let profile = Profile::resolve(DEFAULT_PROFILE).unwrap();
        let bytes = b"fixture";
        let digest = Sha256Digest::of(bytes);
        store.save_object("p", digest, bytes).unwrap();
        store.allow_blob("p", digest, bytes.len()).unwrap();
        let (mut current, _) = store
            .snapshot(
                "p",
                SnapshotUpdate {
                    parent: None,
                    root: "main.tex".into(),
                    deletions: vec![],
                    changes: vec![ManifestEntry {
                        path: "main.tex".into(),
                        mode: 0o444,
                        mtime: FIXED_CLOCK.source_date_epoch,
                        content: EntryContent::File {
                            bytes: bytes.len() as u64,
                            sha256: digest,
                        },
                    }],
                },
                &profile,
            )
            .unwrap();
        let mut report = VerifiedManifest {
            schema_version: 1,
            snapshot_sha256: current.snapshot,
            tree_sha256: current.tree_sha256,
            project_scope: store.head("p").unwrap().unwrap().1.project_scope,
            build_key: digest,
            profile_sha256: profile.digest(),
            image: profile.image_manifest().into(),
            pdf_sha256: digest,
            pdf_bytes: bytes.len(),
            synctex_sha256: digest,
            pages: vec![],
            passes: vec![],
            dependencies: vec![],
            feedback: vec![],
            warnings: vec![],
        };
        for index in 0..10_000 {
            let id = store
                .enqueue(
                    "p",
                    &Request {
                        snapshot: current.snapshot,
                        revision: current.revision,
                        request_id: format!("interactive-{index}"),
                        intent: Intent::Interactive,
                        focus: None,
                        rebuild: false,
                        chapter_preview: false,
                        verify_only: false,
                    },
                )
                .unwrap()
                .id;
            let lease = store.start("p", id).unwrap().unwrap();
            let (advanced, revoked) = store
                .snapshot(
                    "p",
                    SnapshotUpdate {
                        parent: Some(current.revision),
                        root: "main.tex".into(),
                        changes: vec![],
                        deletions: vec![],
                    },
                    &profile,
                )
                .unwrap();
            assert_eq!(revoked, [id]);
            report.snapshot_sha256 = current.snapshot;
            assert!(
                !store
                    .commit("p", id, &lease, &report, Reuse::Clean, None)
                    .unwrap()
            );
            let (events, terminal) = store.events("p", id, 0).unwrap();
            assert!(terminal);
            assert_eq!(events.len(), 3);
            assert!(events[2].1.contains("SUPERSEDED"));
            current = advanced;
        }
        assert_eq!(store.head("p").unwrap().unwrap().0.revision, 10_001);
    }
}

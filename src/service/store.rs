use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::build::{Candidate, VerifiedManifest};
use crate::model::{BuildError, ErrorCode, IdentityHash, Sha256Digest, Stage};
use crate::profile::Profile;
use crate::runner::{Anchor, RenderedPage, Usage};
use crate::snapshot::{EntryContent, ManifestEntry, SnapshotManifest, portable_relative};

use super::{ApiError, ApiResult};

const STORE_OBJECT_BYTES: u64 = 8 * 1024 * 1024 * 1024;
const OBJECT_SYNC_GROUP: usize = 4;
const RETAINED_PAGE_GRANTS: i64 = 128;

pub(super) struct Store {
    root: PathBuf,
    connection: Mutex<Connection>,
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

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SnapshotUpdate {
    pub parent: Option<i64>,
    pub root: String,
    pub changes: Vec<ManifestEntry>,
    #[serde(default)]
    pub deletions: Vec<String>,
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

#[derive(Serialize)]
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
CREATE TABLE IF NOT EXISTS page_cache(project TEXT NOT NULL, key TEXT NOT NULL, page TEXT NOT NULL, PRIMARY KEY(project,key));
CREATE TABLE IF NOT EXISTS page_grants(project TEXT NOT NULL, public TEXT NOT NULL, digest TEXT NOT NULL,
    PRIMARY KEY(project,public));
";

impl Store {
    pub(super) fn open(root: PathBuf) -> ApiResult<Self> {
        let db_path = root.join("revisions.sqlite3");
        if fs::symlink_metadata(&db_path).is_ok_and(|metadata| !metadata.is_file()) {
            return Err(ApiError::bad(
                "revision database path is not a regular file",
            ));
        }
        let connection = Connection::open(db_path)?;
        connection.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA max_page_count=262144;",
        )?;
        connection.execute_batch(SCHEMA)?;
        let blobs = root.join("blobs");
        create_directory(&blobs)?;
        let mut store = Self {
            root,
            connection: Mutex::new(connection),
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
        let mut query = conn.prepare(
            "SELECT project,digest FROM blobs UNION SELECT project,digest FROM artifacts
              UNION SELECT project,digest FROM page_grants
              UNION SELECT project,json_extract(page,'$.sha256') FROM page_cache
              UNION SELECT project,json_extract(manifest,'$.synctex_sha256') FROM verified_attempts
              UNION SELECT a.project,json_extract(f.value,'$.sha256')
                    FROM verified_attempts a,json_each(a.manifest,'$.feedback') f",
        )?;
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
        for &(digest, bytes) in objects {
            if Sha256Digest::of(bytes) != digest {
                return Err(ApiError::bad("blob digest mismatch"));
            }
        }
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
                    if !seen.insert(digest)
                        || self
                            .read_object(project, digest, bytes.len() as u64)
                            .is_ok()
                    {
                        continue;
                    }
                    let destination = self.object(project, digest);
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
        // Keep dirty entries on error so a later object hit still completes the sync.
        if state.dirty_projects.contains(project) {
            File::open(&parent)?.sync_all()?;
            state.dirty_projects.remove(project);
        }
        if state.dirty_blob_dir {
            File::open(blobs)?.sync_all()?;
            state.dirty_blob_dir = false;
        }
        Ok(())
    }

    pub(super) fn read_object(
        &self,
        project: &str,
        digest: Sha256Digest,
        limit: u64,
    ) -> ApiResult<Vec<u8>> {
        let bytes = self.read_object_bytes(project, digest, limit)?;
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
        let path = self.object(project, digest);
        let handle = rustix::fs::openat2(
            rustix::fs::CWD,
            path,
            rustix::fs::OFlags::PATH | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
            rustix::fs::ResolveFlags::NO_SYMLINKS,
        )
        .map_err(io::Error::from)?;
        let mut bytes = Vec::new();
        crate::fs::read_regular(&handle)
            .map_err(io::Error::from)?
            .take(limit + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > limit {
            return Err(ApiError::internal(
                "stored object failed integrity verification",
            ));
        }
        Ok(bytes)
    }

    pub(super) fn allow_blob(
        &self,
        project: &str,
        digest: Sha256Digest,
        size: usize,
    ) -> ApiResult<()> {
        self.lock()?.execute(
            "INSERT OR IGNORE INTO blobs(project,digest,bytes) VALUES(?,?,?)",
            params![project, digest.to_string(), size as i64],
        )?;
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
            for &(digest, bytes) in objects {
                insert.execute(params![project, digest.to_string(), bytes.len() as i64])?;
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
    ) -> Result<Box<[u8]>, BuildError> {
        let result = (|| {
            let stored: i64 = self.lock()?.query_row(
                "SELECT bytes FROM blobs WHERE project=? AND digest=?",
                params![project, digest.to_string()],
                |row| row.get(0),
            )?;
            if u64::try_from(stored) != Ok(size) {
                return Err(ApiError::internal("snapshot grant has the wrong length"));
            }
            // Snapshot::from_manifest validates the length and digest before using the bytes.
            self.read_object_bytes(project, digest, size)
        })();
        result.map(Vec::into_boxed_slice).map_err(|_| {
            BuildError::new(
                Stage::Snapshot,
                ErrorCode::StorageError,
                "snapshot blob is missing or corrupt",
            )
        })
    }

    pub(super) fn head_identity(&self, project: &str) -> ApiResult<Option<(i64, String)>> {
        Ok(self.lock()?.query_row(
            "SELECT h.revision,s.digest FROM heads h JOIN snapshots s ON s.project=h.project AND s.revision=h.revision WHERE h.project=?",
            [project], |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?)
    }

    pub(super) fn head(&self, project: &str) -> ApiResult<Option<(Revision, SnapshotManifest)>> {
        let connection = self.lock()?;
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
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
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
            let parent = manifest(&tx, project, parent)?;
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
        for entry in update.changes {
            if !seen.insert(entry.path.clone()) {
                return Err(ApiError::bad("duplicate snapshot change"));
            }
            if let EntryContent::File { bytes, sha256 } = entry.content {
                let granted: Option<i64> = tx
                    .query_row(
                        "SELECT bytes FROM blobs WHERE project=? AND digest=?",
                        params![project, sha256.to_string()],
                        |row| row.get(0),
                    )
                    .optional()?;
                if granted.and_then(|size| u64::try_from(size).ok()) != Some(bytes)
                    || !self.object(project, sha256).is_file()
                {
                    return Err(ApiError::conflict(
                        "a source blob is missing for this project",
                    ));
                }
            }
            entries.insert(entry.path.clone(), entry);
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
            finish(&tx, *id, "cancelled", json!({"code":"SUPERSEDED"}))?;
        }
        tx.commit()?;
        Ok((
            Revision {
                revision,
                snapshot: manifest.snapshot_sha256,
                tree_sha256: manifest.tree_sha256,
            },
            revoked,
        ))
    }

    pub(super) fn enqueue(&self, project: &str, request: &Request) -> ApiResult<Accepted> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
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
        if manifest(&tx, project, request.revision)?.snapshot_sha256 != request.snapshot {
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
            finish(&tx, *id, "cancelled", json!({"code":"COALESCED"}))?;
        }
        tx.execute("INSERT INTO builds(project,revision,intent,request_id,request,state) VALUES(?,?,?,?,?,'queued')",
            params![project,request.revision,intent,request.request_id,data])?;
        let id = tx.last_insert_rowid();
        event(
            &tx,
            id,
            "accepted",
            json!({"revision":request.revision,"snapshot":request.snapshot}),
        )?;
        tx.commit()?;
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
        tx.execute("UPDATE builds SET state='running' WHERE id=?", [id])?;
        started(&tx, id, request.revision)?;
        tx.commit()?;
        Ok(Some(Lease { manifest, request }))
    }

    pub(super) fn peek(&self, project: &str, id: i64) -> ApiResult<Option<Lease>> {
        let conn = self.lock()?;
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
    ) -> ApiResult<Option<(SnapshotManifest, VerifiedManifest)>> {
        let conn = self.lock()?;
        let row: Option<(i64, String)> = conn.query_row(
            "SELECT revision,manifest FROM verified_attempts WHERE project=? AND revision<? ORDER BY revision DESC,build DESC LIMIT 1",
            params![project,revision], |row| Ok((row.get(0)?,row.get(1)?)),
        ).optional()?;
        row.map(|(revision, report)| {
            Ok((
                manifest(&conn, project, revision)?,
                serde_json::from_str(&report)?,
            ))
        })
        .transpose()
    }

    pub(super) fn verified_head(
        &self,
        project: &str,
        snapshot: Sha256Digest,
    ) -> ApiResult<Option<VerifiedHead>> {
        let report: Option<(i64, String, String, u32)> = self.lock()?.query_row(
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
        let warnings: Option<String> = self.lock()?.query_row(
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
        let captured = manifest(&*self.lock()?, project, revision)?;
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
        draft_pages: Option<usize>,
    ) -> ApiResult<bool> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        if current(&tx, project, id, lease.request.revision)? {
            let quality = "provisional";
            let grant = grant_page(&tx, project, id, page, quality)?;
            let mut payload = page_event(lease, page, quality, false, seed, grant, draft_pages);
            if draft_pages.is_some() {
                payload["scope"] = json!("document_draft");
            }
            event(&tx, id, "page_ready", payload)?;
            tx.commit()?;
            return Ok(true);
        }
        Ok(false)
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
            .lock()?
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
            .lock()?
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

    pub(super) fn retain(&self, project: &str, candidate: &Candidate) -> ApiResult<()> {
        self.save_object(
            project,
            candidate.manifest.pdf_sha256,
            candidate.pdf.bytes(),
        )?;
        self.save_object(
            project,
            candidate.manifest.synctex_sha256,
            candidate.synctex.bytes(),
        )?;
        for (_, bytes) in candidate.feedback.files() {
            self.save_object(project, Sha256Digest::of(bytes), bytes)?;
        }
        Ok(())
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
        let cached = matches!(reuse, Reuse::Replay);
        let cacheable = !matches!(reuse, Reuse::Clean);
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        if job_state(&tx, project, id)? != "running" {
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
                finish(&tx, id, "cancelled", json!({"code":"SUPERSEDED"}))?;
                tx.commit()?;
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
            let grant = grant_page(&tx, project, id, page, "verified")?;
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
                &tx,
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
            &tx,
            id,
            "verified",
            json!({
                "revision":lease.request.revision,"snapshot":report.snapshot_sha256,
                "artifact":report.pdf_sha256,"page_count":report.pages.len(),"exact_replay":cached,"passes":if cached { &[][..] } else { report.passes.as_slice() },
            }),
        )?;
        tx.commit()?;
        Ok(true)
    }

    pub(super) fn record_usage(&self, id: i64, usage: Usage) -> ApiResult<()> {
        self.lock()?.execute(
            "INSERT OR REPLACE INTO build_usage(build,summary) VALUES(?,?)",
            params![id, serde_json::to_string(&usage)?],
        )?;
        Ok(())
    }

    pub(super) fn usage(&self, project: &str, id: i64) -> ApiResult<Option<Usage>> {
        let conn = self.lock()?;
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
        let conn = self.lock()?;
        let state = job_state(&conn, project, id)?;
        let mut query = conn.prepare(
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
        let connection = self.lock()?;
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

fn current(tx: &Transaction<'_>, project: &str, id: i64, revision: i64) -> ApiResult<bool> {
    let head: Option<i64> = tx
        .query_row(
            "SELECT revision FROM heads WHERE project=?",
            [project],
            |row| row.get(0),
        )
        .optional()?;
    Ok(head == Some(revision) && !terminal(&job_state(tx, project, id)?))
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
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch(SCHEMA).unwrap();
        fs::create_dir(root.path().join("blobs")).unwrap();
        let store = Store {
            root: root.path().into(),
            connection: Mutex::new(connection),
            objects: Mutex::default(),
        };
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

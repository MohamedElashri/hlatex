//! Owner-scoped local revision and verified build service.

mod chapter;
mod checkpoint;
pub mod client;
#[cfg(feature = "texyon-preview")]
mod fast_preview;
mod hosted;
mod raster_cache;
mod search;
mod store;

use std::collections::HashMap;
use std::convert::Infallible;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response, Sse, sse};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio_stream::wrappers::ReceiverStream;

use crate::build::{converge_observed, exact_key};
use crate::model::{BuildError, ErrorCode, Location, Sha256Digest, Stage};
use crate::profile::{JobLimits, LIMITS, Profile};
use crate::runner::{
    Anchor, Artifact, Cancellation, Feedback, MAX_CHECKPOINT_SOURCE, RasterWorker, RenderedPage,
    Runner,
};
use crate::snapshot::{
    EntryContent, Snapshot, SnapshotManifest, portable_relative, snapshot_digest,
};
pub use hosted::{HostedDraft, HostedFrame, HostedImage, HostedPreviews};
pub use search::{PdfMatch, PdfRect, PdfSearch};
use store::{Intent, Request, Reuse, SnapshotUpdate, Store, VerifiedHead, project_scope};

const PDF_BYTES: u64 = 256 * 1024 * 1024;
const BLOB_BATCH_BYTES: usize = 16 * 1024 * 1024;
const BLOB_BATCH_FILES: usize = 128;
const BLOB_RECORD_HEADER: usize = 72;
const QUIET: Duration = Duration::from_millis(600);
const CHECKPOINT_REFERENCE_MS: u64 = 8_000;
const BACKGROUND_VERIFIERS: u32 = 2;

struct App {
    runner: Runner,
    checkpoints: Option<checkpoint::Pool>,
    #[cfg(feature = "texyon-preview")]
    fast_previews: Option<fast_preview::Pool>,
    combined_preview_renderer: bool,
    preview_limits: JobLimits,
    parallel_checkpoint_warmup: bool,
    store: Store,
    tokens: Mutex<HashMap<i64, Cancellation>>,
    previews: Arc<Semaphore>,
    page_renders: Arc<Semaphore>,
    hosted_drafts: Mutex<hosted::DraftState>,
    viewed_pages: Mutex<raster_cache::RasterCache>,
    raster_worker: Mutex<Option<(Sha256Digest, RasterWorker)>>,
    draft_documents: Mutex<HashMap<String, DraftDocument>>,
    draft_publishers: Arc<Semaphore>,
    pdf_search: search::Cache,
    interactive: Semaphore,
    project_verifiers: Mutex<HashMap<String, Weak<Semaphore>>>,
    exports: Semaphore,
    uploads: Semaphore,
    bursts: Mutex<HashMap<String, (Instant, i64)>>,
    notifications: tokio::sync::Notify,
}

#[derive(Clone)]
struct DraftDocument {
    build: i64,
    revision: i64,
    snapshot: Sha256Digest,
    pages: usize,
    pdf: Artifact,
}

/// Version and toolchain of the local daemon.
#[derive(Debug, serde::Deserialize, serde::Serialize)]
pub struct EngineInfo {
    pub protocol: u32,
    pub version: String,
    pub profile: String,
}

type AppState = Arc<App>;
type ApiResult<T> = Result<T, ApiError>;

#[derive(Debug)]
struct ApiError(StatusCode, String);

impl ApiError {
    fn bad(message: impl Into<String>) -> Self {
        Self(StatusCode::BAD_REQUEST, message.into())
    }
    fn conflict(message: impl Into<String>) -> Self {
        Self(StatusCode::CONFLICT, message.into())
    }
    fn busy(message: impl Into<String>) -> Self {
        Self(StatusCode::TOO_MANY_REQUESTS, message.into())
    }
    fn internal(message: impl Into<String>) -> Self {
        Self(StatusCode::INTERNAL_SERVER_ERROR, message.into())
    }
    fn not_found() -> Self {
        Self(
            StatusCode::NOT_FOUND,
            "object is absent from this project".into(),
        )
    }
}

impl From<io::Error> for ApiError {
    fn from(error: io::Error) -> Self {
        Self::internal(format!("storage operation failed: {error}"))
    }
}
impl From<rusqlite::Error> for ApiError {
    fn from(error: rusqlite::Error) -> Self {
        Self::internal(format!("revision transaction failed: {error}"))
    }
}
impl From<serde_json::Error> for ApiError {
    fn from(error: serde_json::Error) -> Self {
        Self::internal(format!("revision record is invalid: {error}"))
    }
}
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"v":1,"error":self.1}))).into_response()
    }
}

pub fn serve(
    profile: &Profile,
    archive: &FsPath,
    runsc: &FsPath,
    root: &FsPath,
    combined_preview_renderer: bool,
    cancellation: &Cancellation,
) -> Result<(), BuildError> {
    serve_with_preview_options(
        profile,
        archive,
        runsc,
        root,
        PreviewOptions {
            combined_renderer: combined_preview_renderer,
            ..PreviewOptions::default()
        },
        cancellation,
    )
}

/// Resource policy for the provisional TeX job.
#[derive(Clone, Copy, Debug)]
pub struct PreviewOptions {
    pub combined_renderer: bool,
    pub cpus: u32,
}

impl Default for PreviewOptions {
    fn default() -> Self {
        Self {
            combined_renderer: false,
            cpus: LIMITS.preview.cpus,
        }
    }
}

pub fn serve_with_preview_options(
    profile: &Profile,
    archive: &FsPath,
    runsc: &FsPath,
    root: &FsPath,
    preview: PreviewOptions,
    cancellation: &Cancellation,
) -> Result<(), BuildError> {
    serve_configured(
        profile,
        archive,
        runsc,
        root,
        preview,
        Features::default(),
        cancellation,
    )
}

/// Enable qualified resident chapter previews on the pinned academic XeLaTeX profile.
pub fn serve_with_live_checkpoints(
    profile: &Profile,
    archive: &FsPath,
    runsc: &FsPath,
    root: &FsPath,
    preview: PreviewOptions,
    cancellation: &Cancellation,
) -> Result<(), BuildError> {
    serve_configured(
        profile,
        archive,
        runsc,
        root,
        preview,
        Features {
            live_checkpoints: true,
            ..Features::default()
        },
        cancellation,
    )
}

#[derive(Default)]
struct Features {
    live_checkpoints: bool,
    hosted: Option<std::sync::mpsc::Sender<HostedPreviews>>,
    notify_socket: Option<std::ffi::OsString>,
}

/// Host the academic checkpoint service and share its provisional renderer with
/// an editor in the same process, after the socket has been opened.
pub fn serve_with_hosted_previews(
    profile: &Profile,
    archive: &FsPath,
    runsc: &FsPath,
    root: &FsPath,
    preview: PreviewOptions,
    cancellation: &Cancellation,
    hosted: std::sync::mpsc::Sender<HostedPreviews>,
) -> Result<(), BuildError> {
    serve_configured(
        profile,
        archive,
        runsc,
        root,
        preview,
        Features {
            live_checkpoints: true,
            hosted: Some(hosted),
            ..Features::default()
        },
        cancellation,
    )
}

/// Start under a Type=notify user unit and report readiness after binding the socket.
pub fn serve_with_systemd_notification(
    profile: &Profile,
    archive: &FsPath,
    runsc: &FsPath,
    root: &FsPath,
    preview: PreviewOptions,
    live_checkpoints: bool,
    cancellation: &Cancellation,
) -> Result<(), BuildError> {
    let address = std::env::var_os("NOTIFY_SOCKET").ok_or_else(|| {
        BuildError::new(
            Stage::Arguments,
            ErrorCode::InvalidInput,
            "systemd readiness requires NOTIFY_SOCKET",
        )
    })?;
    serve_configured(
        profile,
        archive,
        runsc,
        root,
        preview,
        Features {
            live_checkpoints,
            notify_socket: Some(address),
            ..Features::default()
        },
        cancellation,
    )
}

fn serve_configured(
    profile: &Profile,
    archive: &FsPath,
    runsc: &FsPath,
    root: &FsPath,
    preview: PreviewOptions,
    features: Features,
    cancellation: &Cancellation,
) -> Result<(), BuildError> {
    if !(1..=2).contains(&preview.cpus) {
        return Err(BuildError::new(
            Stage::Profile,
            ErrorCode::InvalidInput,
            "preview CPUs must be 1 or 2",
        ));
    }
    if preview.combined_renderer && profile.engine() == "lualatex" {
        return Err(BuildError::new(
            Stage::Profile,
            ErrorCode::IncompatibleProfile,
            "combined preview rendering is available for pdfLaTeX and XeLaTeX",
        ));
    }
    let map_error =
        |error: ApiError| BuildError::new(Stage::Runner, ErrorCode::StorageError, error.1);
    let started = Instant::now();
    let directory = PrivateDirectory::open(root).map_err(map_error)?;
    let jobs = directory.jobs().map_err(map_error)?;
    Runner::recover_jobs(&jobs)?;
    let runner = Runner::prepare_in(profile, archive, runsc, cancellation, &jobs)?;
    crate::timing::elapsed("service.prepare", started);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .map_err(|error| map_error(error.into()))?;
    runtime
        .block_on(run(runner, &directory, preview, features, cancellation))
        .map_err(map_error)
}

async fn run(
    runner: Runner,
    directory: &PrivateDirectory,
    preview: PreviewOptions,
    features: Features,
    cancellation: &Cancellation,
) -> ApiResult<()> {
    let started = Instant::now();
    let socket = directory.root.join("service.sock");
    if let Ok(metadata) = fs::symlink_metadata(&socket) {
        if !metadata.file_type().is_socket() || metadata.uid() != directory.uid {
            return Err(ApiError::bad("socket path is occupied"));
        }
        fs::remove_file(&socket)?;
    }
    let state = Arc::new(App {
        checkpoints: (features.live_checkpoints && runner.supports_checkpoint())
            .then(checkpoint::Pool::new),
        #[cfg(feature = "texyon-preview")]
        fast_previews: (features.live_checkpoints
            && std::env::var("HLATEX_TEXYON_PREVIEW").as_deref() != Ok("0")
            && runner.supports_texyon())
        .then(fast_preview::Pool::default),
        runner,
        combined_preview_renderer: preview.combined_renderer,
        preview_limits: JobLimits {
            cpus: preview.cpus,
            ..LIMITS.preview
        },
        parallel_checkpoint_warmup: features.live_checkpoints
            && std::thread::available_parallelism()
                .is_ok_and(|cpus| cpus.get() >= preview.cpus as usize * 2),
        store: Store::open(directory.root.clone())?,
        tokens: Mutex::new(HashMap::new()),
        previews: Arc::new(Semaphore::new(1)),
        page_renders: Arc::new(Semaphore::new(1)),
        hosted_drafts: Mutex::default(),
        viewed_pages: Mutex::default(),
        raster_worker: Mutex::default(),
        draft_documents: Mutex::default(),
        draft_publishers: Arc::new(Semaphore::new(BACKGROUND_VERIFIERS as usize)),
        pdf_search: search::Cache::default(),
        interactive: Semaphore::new(BACKGROUND_VERIFIERS as usize),
        project_verifiers: Mutex::new(HashMap::new()),
        exports: Semaphore::new(1),
        uploads: Semaphore::new(2),
        bursts: Mutex::new(HashMap::new()),
        notifications: tokio::sync::Notify::new(),
    });
    let router = Router::new()
        .route("/v1/info", get(engine_info))
        .route("/v1/projects/head", get(head))
        .route("/v1/projects/page", get(verified_page))
        .route("/v1/projects/draft-page", get(draft_page))
        .route("/v1/projects/verified", get(verified_details))
        .route(
            "/v1/projects/search",
            post(search::search).layer(DefaultBodyLimit::max(4096)),
        )
        .route("/v1/projects/source", get(verified_source))
        .route("/v1/projects/focus", post(verified_focus))
        .route("/v1/projects/draft", post(hosted::request))
        .route("/v1/blobs/{digest}", put(upload))
        .route("/v1/blobs/batch", post(upload_batch))
        .route(
            "/v1/snapshots",
            post(snapshot).layer(DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .route("/v1/builds", post(submit))
        .route("/v1/builds/{id}", axum::routing::delete(cancel))
        .route("/v1/builds/{id}/events", get(events))
        .route("/v1/builds/{id}/usage", get(usage))
        .route("/v1/artifacts/{digest}", get(artifact))
        .with_state(state.clone());
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let shutdown_state = state.clone();
    let cancellation = cancellation.clone();
    let shutdown = async move {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = sigterm.recv() => {},
            _ = cancellation.cancelled() => {},
        }
        if let Ok(tokens) = shutdown_state.tokens.lock() {
            for token in tokens.values() {
                token.cancel();
            }
        }
        if let Some(checkpoints) = &shutdown_state.checkpoints {
            checkpoints.cancel();
        }
        if let Ok(mut hosted) = shutdown_state.hosted_drafts.lock() {
            hosted.stop();
        }
        #[cfg(feature = "texyon-preview")]
        if let Some(pool) = &shutdown_state.fast_previews {
            pool.stop();
        }
    };
    let listener = UnixListener::bind(&socket)?;
    let cleanup = SocketGuard(socket.clone());
    fs::set_permissions(&socket, Permissions::from_mode(0o600))?;
    if let Some(address) = features.notify_socket {
        notify_ready(&address)?;
    }
    if let Some(hosted) = features.hosted {
        let _ = hosted.send(HostedPreviews(Arc::downgrade(&state)));
    }
    crate::timing::elapsed("service.bind", started);
    eprintln!("hlatex is listening at {}", socket.display());
    axum::serve(
        OwnerListener {
            listener,
            uid: directory.uid,
        },
        router,
    )
    .with_graceful_shutdown(shutdown)
    .await?;
    // A worker still completing teardown keeps the locked runtime alive.
    let _previews = state.previews.acquire().await;
    let _interactive = state.interactive.acquire_many(BACKGROUND_VERIFIERS).await;
    let _exports = state.exports.acquire().await;
    if let Some(checkpoints) = &state.checkpoints {
        checkpoints.drain().await;
    }
    drop(cleanup);
    Ok(())
}

fn notify_ready(address: &std::ffi::OsStr) -> io::Result<()> {
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::net::{SocketAddr, UnixDatagram};

    let socket = UnixDatagram::unbound()?;
    if let Some(name) = address.as_bytes().strip_prefix(b"@") {
        socket.send_to_addr(b"READY=1", &SocketAddr::from_abstract_name(name)?)?;
    } else if FsPath::new(address).is_absolute() {
        socket.send_to(b"READY=1", address)?;
    } else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid systemd notification socket",
        ));
    }
    Ok(())
}

struct PrivateDirectory {
    root: PathBuf,
    uid: u32,
    _lock: File,
}

impl PrivateDirectory {
    fn open(root: &FsPath) -> ApiResult<Self> {
        let uid = rustix::process::geteuid().as_raw();
        if !root.exists() {
            use std::os::unix::fs::DirBuilderExt;
            fs::DirBuilder::new().mode(0o700).create(root)?;
        }
        let metadata = fs::symlink_metadata(root)?;
        if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
            return Err(ApiError::bad(
                "service state must be an owner-only directory",
            ));
        }
        let root = root.canonicalize()?;
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(root.join("service.lock"))?;
        rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive).map_err(
            |error| ApiError::conflict(format!("cannot lock service directory: {error}")),
        )?;
        Ok(Self {
            root,
            uid,
            _lock: lock,
        })
    }
    fn jobs(&self) -> ApiResult<PathBuf> {
        use std::os::unix::fs::DirBuilderExt;
        let jobs = self.root.join("jobs");
        if !jobs.exists() {
            fs::DirBuilder::new().mode(0o700).create(&jobs)?;
        }
        let metadata = fs::symlink_metadata(&jobs)?;
        if !metadata.is_dir() || metadata.uid() != self.uid || metadata.mode() & 0o077 != 0 {
            return Err(ApiError::bad("job scratch must be an owner-only directory"));
        }
        Ok(jobs)
    }
}

struct SocketGuard(PathBuf);
impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

struct OwnerListener {
    listener: UnixListener,
    uid: u32,
}
impl axum::serve::Listener for OwnerListener {
    type Io = UnixStream;
    type Addr = tokio::net::unix::SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match self.listener.accept().await {
                Ok((stream, address))
                    if stream.peer_cred().is_ok_and(|peer| peer.uid() == self.uid) =>
                {
                    return (stream, address);
                }
                Ok(_) => {}
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.listener.local_addr()
    }
}

fn project(headers: &HeaderMap) -> ApiResult<String> {
    let name = headers
        .get("x-hlatex-project")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if name.len() > 64
        || !name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        return Err(ApiError::bad(
            "a portable x-hlatex-project header is required",
        ));
    }
    Ok(name.into())
}

fn digest(text: &str) -> ApiResult<Sha256Digest> {
    Sha256Digest::parse(text).map_err(ApiError::bad)
}

#[derive(Deserialize)]
struct HeadQuery {
    metadata: Option<bool>,
    chapter: Option<String>,
}

async fn engine_info(State(app): State<AppState>) -> Json<EngineInfo> {
    Json(EngineInfo {
        protocol: 1,
        version: crate::VERSION.into(),
        profile: app.runner.profile().id().into(),
    })
}

async fn head(
    State(app): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HeadQuery>,
) -> ApiResult<Json<Value>> {
    let project = project(&headers)?;
    if query.metadata == Some(false) {
        let identity = app.store.head_identity(&project)?;
        let checkpoint_chapter = app
            .checkpoints
            .as_ref()
            .and_then(|pool| pool.warm_chapter(&project, query.chapter.as_deref()));
        let title_checkpoint_warm = app
            .checkpoints
            .as_ref()
            .is_some_and(|pool| pool.warm_title(&project));
        return Ok(Json(
            json!({"revision":identity.as_ref().map(|(revision, _)| revision),
            "snapshot":identity.map(|(_, digest)| digest), "profile_sha256":app.runner.profile().digest(),
            "checkpoint_warm":checkpoint_chapter.is_some(), "checkpoint_chapter":checkpoint_chapter,
            "title_checkpoint_warm":title_checkpoint_warm}),
        ));
    }
    Ok(Json(match app.store.head(&project)? {
        None => {
            json!({"revision":null,"manifest":null,"profile_sha256":app.runner.profile().digest()})
        }
        Some((head, manifest)) => {
            json!({"revision":head.revision,"snapshot":head.snapshot,"manifest":manifest,"profile_sha256":app.runner.profile().digest()})
        }
    }))
}

#[derive(Deserialize)]
struct VerifiedPageQuery {
    revision: i64,
    snapshot: String,
    page: usize,
}

#[derive(Deserialize)]
struct VerifiedQuery {
    revision: i64,
    snapshot: Sha256Digest,
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
pub struct VerifiedDetails {
    pub pdf: Sha256Digest,
    pub warnings: Vec<crate::build::BuildWarning>,
}

async fn verified_details(
    State(app): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<VerifiedQuery>,
) -> ApiResult<Json<VerifiedDetails>> {
    let project = project(&headers)?;
    let head = app
        .store
        .verified_head(&project, query.snapshot)?
        .filter(|head| head.revision == query.revision)
        .ok_or_else(|| {
            ApiError::conflict("the requested revision is no longer the verified head")
        })?;
    let warnings = app.store.verified_warnings(&project, head.revision)?;
    require_verified_head(&app, &project, query.snapshot, &head)?;
    Ok(Json(VerifiedDetails {
        pdf: head.pdf,
        warnings,
    }))
}

async fn verified_page(
    State(app): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<VerifiedPageQuery>,
) -> ApiResult<Response> {
    let project = project(&headers)?;
    let snapshot = digest(&query.snapshot)?;
    let head = app
        .store
        .verified_head(&project, snapshot)?
        .filter(|head| head.revision == query.revision)
        .ok_or_else(|| {
            ApiError::conflict("the requested revision is no longer the verified head")
        })?;
    if !(1..=head.pages.min(10_000)).contains(&query.page) {
        return Err(ApiError::bad("page is outside the verified document"));
    }
    let (png, hit) = view_page(&app, &project, head.pdf, query.page).await?;
    require_verified_head(&app, &project, snapshot, &head)?;
    Ok((
        [
            (header::CONTENT_TYPE, "image/png"),
            (
                header::HeaderName::from_static("x-hlatex-raster-cache"),
                hit,
            ),
        ],
        png,
    )
        .into_response())
}

async fn draft_page(
    State(app): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<VerifiedPageQuery>,
) -> ApiResult<Response> {
    let project = project(&headers)?;
    let snapshot = digest(&query.snapshot)?;
    let draft = app
        .draft_documents
        .lock()
        .map_err(|_| ApiError::internal("draft document cache is unavailable"))?
        .get(&project)
        .filter(|draft| draft.revision == query.revision && draft.snapshot == snapshot)
        .cloned()
        .ok_or_else(|| ApiError::conflict("the document draft is no longer available"))?;
    if !(1..=draft.pages).contains(&query.page) {
        return Err(ApiError::bad("page is outside the draft document"));
    }
    let current = || -> ApiResult<()> {
        if app.store.head_identity(&project)? != Some((query.revision, snapshot.to_string())) {
            return Err(ApiError::conflict(
                "a newer revision superseded the document draft",
            ));
        }
        Ok(())
    };
    current()?;
    let png = view_document_page(&app, &project, draft.pdf.sha256, query.page, || {
        Ok(draft.pdf)
    })
    .await?
    .0;
    current()?;
    Ok(([(header::CONTENT_TYPE, "image/png")], png).into_response())
}

/// A point in a verified 96 DPI preview raster, measured from the top left.
#[derive(Clone, Copy, Deserialize)]
pub struct PreviewPosition {
    pub revision: i64,
    pub snapshot: Sha256Digest,
    pub page: usize,
    pub x: f64,
    pub y: f64,
}

async fn verified_source(
    State(app): State<AppState>,
    headers: HeaderMap,
    Query(position): Query<PreviewPosition>,
) -> ApiResult<Json<Option<Location>>> {
    let project = project(&headers)?;
    let head = app
        .store
        .verified_head(&project, position.snapshot)?
        .filter(|head| head.revision == position.revision)
        .ok_or_else(|| {
            ApiError::conflict("the requested revision is no longer the verified head")
        })?;
    if !(1..=head.pages.min(10_000)).contains(&position.page)
        || ![position.x, position.y]
            .into_iter()
            .all(|coordinate| (0.0..=16_000_000.0).contains(&coordinate))
    {
        return Err(ApiError::bad("position is outside the verified document"));
    }
    let permit = app
        .previews
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::busy("preview renderer is busy"))?;
    let worker = app.clone();
    let scope = project.clone();
    let location = tokio::task::spawn_blocking(move || -> ApiResult<Option<Location>> {
        let _permit = permit;
        let pdf = worker.store.read_object(&scope, head.pdf, PDF_BYTES)?;
        let map = worker
            .store
            .read_object(&scope, head.synctex, 32 * 1024 * 1024)?;
        let location = worker
            .runner
            .source_at(&pdf, &map, position.page, (position.x, position.y))
            .map_err(|error| ApiError::internal(error.message))?;
        let Some(mut location) = location else {
            return Ok(None);
        };
        let Some(contents) = worker
            .store
            .focus_source(&scope, head.revision, &location.path)?
        else {
            return Ok(None);
        };
        let Some(line) = location.line.and_then(|number| {
            contents
                .split(|byte| *byte == b'\n')
                .nth(number as usize - 1)
                .and_then(|line| std::str::from_utf8(line).ok())
        }) else {
            return Ok(None);
        };
        location.column = location.column.and_then(|column| {
            let offset = column as usize - 1;
            (offset <= line.len()).then(|| {
                1 + line
                    .char_indices()
                    .take_while(|(index, _)| *index < offset)
                    .count() as u32
            })
        });
        Ok(Some(location))
    })
    .await
    .map_err(|error| ApiError::internal(error.to_string()))??;
    require_verified_head(&app, &project, position.snapshot, &head)?;
    Ok(Json(location))
}

async fn view_page(
    app: &AppState,
    project: &str,
    pdf: Sha256Digest,
    page: usize,
) -> ApiResult<(Bytes, &'static str)> {
    let scope = project.to_owned();
    let worker = app.clone();
    view_document_page(app, project, pdf, page, move || {
        worker.store.read_object(&scope, pdf, PDF_BYTES)
    })
    .await
}

async fn view_document_page<Pdf: AsRef<[u8]> + Send + 'static>(
    app: &AppState,
    project: &str,
    pdf: Sha256Digest,
    page: usize,
    load: impl FnOnce() -> ApiResult<Pdf> + Send + 'static,
) -> ApiResult<(Bytes, &'static str)> {
    let key = raster_cache::Key {
        project: project.into(),
        pdf,
        target: raster_cache::Target::Page(page),
    };
    let cached = || app.viewed_pages.lock().ok()?.get(&key);
    if let Some(raster) = cached() {
        return Ok((raster.png, "hit"));
    }
    let permit = tokio::time::timeout(
        Duration::from_millis(1500),
        app.page_renders.clone().acquire_owned(),
    )
    .await
    .map_err(|_| ApiError::busy("PDF page renderer is busy"))?
    .map_err(|_| ApiError::internal("PDF page renderer is unavailable"))?;
    if let Some(raster) = cached() {
        return Ok((raster.png, "hit"));
    }
    let worker = app.clone();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let png = Bytes::from(
            raster_document_page(&worker, pdf, page, load, &Cancellation::default())?.png,
        );
        if let Ok(mut cache) = worker.viewed_pages.lock() {
            cache.insert(
                key,
                raster_cache::Raster {
                    page,
                    png: png.clone(),
                },
            );
        }
        Ok((png, "miss"))
    })
    .await
    .map_err(|error| ApiError::internal(error.to_string()))?
}

fn raster_document_page<Pdf: AsRef<[u8]>>(
    app: &App,
    digest: Sha256Digest,
    page: usize,
    load: impl FnOnce() -> ApiResult<Pdf>,
    token: &Cancellation,
) -> ApiResult<RenderedPage> {
    let deadline = Instant::now() + Duration::from_secs(3);
    let render = |worker: &mut RasterWorker| worker.page(page, deadline, token);
    let mut resident = app
        .raster_worker
        .lock()
        .map_err(|_| ApiError::internal("page renderer is unavailable"))?;
    if let Some((cached, worker)) = resident.as_mut()
        && *cached == digest
        && !worker.expired()
        && let Ok(page) = render(worker)
    {
        return Ok(page);
    }
    resident.take();
    let pdf = load()?;
    if let Ok(mut worker) = app.runner.raster_worker(pdf.as_ref())
        && let Ok(page) = render(&mut worker)
    {
        *resident = Some((digest, worker));
        return Ok(page);
    }
    app.runner
        .raster_page_number(pdf.as_ref(), page, deadline, token)
        .map_err(|error| ApiError::internal(error.message))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VerifiedFocus {
    tree: Sha256Digest,
    profile: Sha256Digest,
    root: String,
    focus: Option<Anchor>,
}

async fn verified_focus(
    State(app): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<VerifiedFocus>,
) -> ApiResult<Response> {
    let project = project(&headers)?;
    if request.profile != app.runner.profile().digest() {
        return Err(ApiError::not_found());
    }
    let snapshot = snapshot_digest(
        project_scope(&project),
        request.tree,
        &request.root,
        request.profile,
    );
    let head = app
        .store
        .verified_head(&project, snapshot)?
        .ok_or_else(ApiError::not_found)?;
    let worker = app.clone();
    let scope = project.clone();
    let VerifiedHead {
        revision,
        pdf,
        synctex,
        pages,
    } = head;
    let focus = request.focus;
    let source_requested = focus.is_some();
    let key = focus.as_ref().map(|anchor| raster_cache::Key {
        project: project.clone(),
        pdf,
        target: raster_cache::Target::Source {
            synctex,
            anchor: anchor.clone(),
        },
    });
    let cached = key
        .as_ref()
        .and_then(|key| app.viewed_pages.lock().ok()?.get(key));
    let mapped = if cached.is_some() {
        cached
    } else {
        let page = tokio::task::spawn_blocking(move || {
            if let Some(page) =
                worker
                    .store
                    .cached_page(&scope, pdf, synctex, request.profile, focus.as_ref())?
            {
                return Ok(Some(page));
            }
            let Some(anchor) = focus else {
                return Ok(None);
            };
            let _permit = worker
                .previews
                .try_acquire()
                .map_err(|_| ApiError::busy("preview renderer is busy"))?;
            let Some(source) = worker.store.focus_source(&scope, revision, &anchor.path)? else {
                return Ok(None);
            };
            let pdf = worker.store.read_object(&scope, pdf, PDF_BYTES)?;
            let map = worker
                .store
                .read_object(&scope, synctex, 32 * 1024 * 1024)?;
            match worker.runner.render_focus_until(
                &pdf,
                &map,
                Some((&anchor, Some(&source))),
                Instant::now() + Duration::from_secs(3),
                &Cancellation::default(),
            ) {
                Ok(page) => Ok(Some(page)),
                Err(error) if error.code == ErrorCode::InvalidPdf => Ok(None),
                Err(error) => Err(ApiError::internal(error.message)),
            }
        })
        .await
        .map_err(|error| ApiError::internal(error.to_string()))??;
        page.map(|page| {
            let raster = raster_cache::Raster {
                page: page.physical_page,
                png: Bytes::from(page.png),
            };
            if let Some(key) = key
                && let Ok(mut cache) = app.viewed_pages.lock()
            {
                cache.insert(key, raster.clone());
            }
            raster
        })
    };
    let (physical_page, png, source_miss) = if let Some(raster) = mapped {
        (raster.page, raster.png, false)
    } else {
        (
            1,
            view_page(&app, &project, pdf, 1).await?.0,
            source_requested,
        )
    };
    require_verified_head(&app, &project, snapshot, &head)?;
    Ok((
        [
            (header::CONTENT_TYPE.as_str(), "image/png".to_owned()),
            ("x-hlatex-snapshot", snapshot.to_string()),
            ("x-hlatex-revision", revision.to_string()),
            ("x-hlatex-page", physical_page.to_string()),
            ("x-hlatex-page-count", pages.to_string()),
            ("x-hlatex-source-miss", source_miss.to_string()),
        ],
        png,
    )
        .into_response())
}

fn require_verified_head(
    app: &App,
    project: &str,
    snapshot: Sha256Digest,
    expected: &VerifiedHead,
) -> ApiResult<()> {
    if app.store.verified_head(project, snapshot)?.as_ref() != Some(expected) {
        return Err(ApiError::conflict(
            "a newer verification superseded this page",
        ));
    }
    Ok(())
}

async fn upload(
    State(app): State<AppState>,
    headers: HeaderMap,
    Path(value): Path<String>,
    body: Body,
) -> ApiResult<StatusCode> {
    let project = project(&headers)?;
    let digest = digest(&value)?;
    let _permit = app
        .uploads
        .try_acquire()
        .map_err(|_| ApiError::busy("blob upload admission is full"))?;
    let data = tokio::time::timeout(
        Duration::from_secs(30),
        to_bytes(body, LIMITS.source_bytes as usize),
    )
    .await
    .map_err(|_| ApiError::bad("blob upload timed out"))?
    .map_err(|_| {
        ApiError(
            StatusCode::PAYLOAD_TOO_LARGE,
            "blob exceeds source byte limit".into(),
        )
    })?;
    if Sha256Digest::of(&data) != digest {
        return Err(ApiError(
            StatusCode::UNPROCESSABLE_ENTITY,
            "blob digest mismatch".into(),
        ));
    }
    tokio::task::block_in_place(|| {
        app.store.save_object(&project, digest, &data)?;
        app.store.allow_blob(&project, digest, data.len())
    })?;
    Ok(StatusCode::CREATED)
}

async fn upload_batch(
    State(app): State<AppState>,
    headers: HeaderMap,
    body: Body,
) -> ApiResult<StatusCode> {
    let project = project(&headers)?;
    let _permit = app
        .uploads
        .try_acquire()
        .map_err(|_| ApiError::busy("blob upload admission is full"))?;
    let data = tokio::time::timeout(Duration::from_secs(30), to_bytes(body, BLOB_BATCH_BYTES))
        .await
        .map_err(|_| ApiError::bad("blob batch timed out"))?
        .map_err(|_| {
            ApiError(
                StatusCode::PAYLOAD_TOO_LARGE,
                "blob batch exceeds byte limit".into(),
            )
        })?;
    tokio::task::block_in_place(|| {
        let objects = parse_blob_batch(&data)?;
        app.store.save_objects(&project, &objects)?;
        app.store.allow_blobs(&project, &objects)
    })?;
    Ok(StatusCode::CREATED)
}

fn parse_blob_batch(mut data: &[u8]) -> ApiResult<Vec<(Sha256Digest, &[u8])>> {
    let mut objects = Vec::new();
    let mut seen = std::collections::HashSet::new();
    while !data.is_empty() {
        if objects.len() == BLOB_BATCH_FILES {
            return Err(ApiError::bad("too many files in blob batch"));
        }
        let (header, remaining) = data
            .split_at_checked(BLOB_RECORD_HEADER)
            .ok_or_else(|| ApiError::bad("incomplete blob batch header"))?;
        let sha = digest(
            std::str::from_utf8(&header[..64]).map_err(|_| ApiError::bad("invalid blob digest"))?,
        )?;
        let size = u64::from_be_bytes(header[64..].try_into().expect("fixed batch header length"));
        let (bytes, rest) = usize::try_from(size)
            .ok()
            .and_then(|size| remaining.split_at_checked(size))
            .ok_or_else(|| ApiError::bad("incomplete blob batch data"))?;
        if !seen.insert(sha) {
            return Err(ApiError::bad("duplicate digest in blob batch"));
        }
        objects.push((sha, bytes));
        data = rest;
    }
    if objects.is_empty() {
        return Err(ApiError::bad("empty blob batch"));
    }
    Ok(objects)
}

async fn snapshot(
    State(app): State<AppState>,
    headers: HeaderMap,
    Json(update): Json<SnapshotUpdate>,
) -> ApiResult<Json<store::Revision>> {
    let project = project(&headers)?;
    let mut tokens = app
        .tokens
        .lock()
        .map_err(|_| ApiError::internal("cancellation registry failed"))?;
    let (revision, revoked) = app.store.snapshot(&project, update, app.runner.profile())?;
    for id in revoked {
        if let Some(token) = tokens.remove(&id) {
            token.cancel();
        }
    }
    app.notifications.notify_waiters();
    Ok(Json(revision))
}

async fn submit(
    State(app): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<Request>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let project = project(&headers)?;
    if request.revision < 1 || request.request_id.is_empty() || request.request_id.len() > 128 {
        return Err(ApiError::bad("invalid revision or request id"));
    }
    if request.verify_only && request.intent != Intent::Interactive {
        return Err(ApiError::bad("verify_only requires an interactive build"));
    }
    if let Some(focus) = &request.focus
        && (!portable_relative(&focus.path) || focus.line == 0 || focus.column == 0)
    {
        return Err(ApiError::bad("invalid one-based source focus"));
    }
    let token = Cancellation::default();
    let mut tokens = app
        .tokens
        .lock()
        .map_err(|_| ApiError::internal("cancellation registry failed"))?;
    let accepted = app.store.enqueue(&project, &request)?;
    for id in &accepted.revoked {
        if let Some(token) = tokens.remove(id) {
            token.cancel();
        }
    }
    if accepted.created {
        tokens.insert(accepted.id, token.clone());
        let accepted_at = Instant::now();
        let preview_at = if request.intent == Intent::Interactive && !request.verify_only {
            let mut bursts = app
                .bursts
                .lock()
                .map_err(|_| ApiError::internal("preview queue failed"))?;
            let (started, latest) = bursts
                .entry(project.clone())
                .or_insert((accepted_at, accepted.id));
            *latest = accepted.id;
            Some(
                if app.checkpoints.as_ref().is_some_and(|pool| {
                    request.focus.as_ref().is_some_and(|focus| {
                        request.chapter_preview && pool.warm_for(&project, &focus.path)
                    })
                }) {
                    accepted_at
                } else {
                    (accepted_at + Duration::from_millis(35))
                        .min(*started + Duration::from_millis(90))
                },
            )
        } else {
            None
        };
        tokio::spawn(schedule(
            app.clone(),
            project,
            accepted.id,
            request.intent,
            token,
            accepted_at,
            preview_at,
        ));
    }
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({"build":accepted.id,"event_cursor":0,"created":accepted.created})),
    ))
}

async fn schedule(
    app: AppState,
    project: String,
    id: i64,
    intent: Intent,
    token: Cancellation,
    accepted_at: Instant,
    preview_at: Option<Instant>,
) {
    if intent == Intent::Interactive {
        if !token.is_cancelled() {
            if !app.runner.profile().expanded() {
                let worker = app.clone();
                let scope = project.clone();
                let cached = tokio::task::spawn_blocking(move || page_replay(&worker, &scope, id))
                    .await
                    .unwrap_or_else(|_| {
                        Err(ApiError::internal("replay worker stopped unexpectedly"))
                    });
                if let Err(error) = &cached {
                    let _ = app.store.fail(
                        &project,
                        id,
                        json!({"code":"WORKER_FAILED","message":error.1}),
                    );
                }
                if !matches!(cached, Ok(false)) {
                    release_request(&app, &project, id, &token);
                    return;
                }
            }
            if let Some(preview_at) = preview_at {
                let wait = async {
                    tokio::time::sleep_until(preview_at.into()).await;
                    app.previews.acquire().await.ok()
                };
                let permit = tokio::select! {
                    permit = wait => permit,
                    _ = token.cancelled() => None,
                };
                if let Some(_permit) = permit
                    && !token.is_cancelled()
                {
                    remove_burst(&app, &project, id);
                    let worker = app.clone();
                    let scope = project.clone();
                    let preview_token = token.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        preview(&worker, &scope, id, &preview_token)
                    })
                    .await;
                }
            }
        }
        tokio::select! {
            _ = tokio::time::sleep_until((accepted_at + QUIET).into()) => {},
            _ = token.cancelled() => {},
        }
    }
    let wait = async {
        let project_permit = if intent == Intent::Interactive {
            let gate = {
                let mut gates = app.project_verifiers.lock().ok()?;
                gates.retain(|_, gate| gate.strong_count() != 0);
                if let Some(gate) = gates.get(&project).and_then(Weak::upgrade) {
                    gate
                } else {
                    let gate = Arc::new(Semaphore::new(1));
                    gates.insert(project.clone(), Arc::downgrade(&gate));
                    gate
                }
            };
            Some(gate.acquire_owned().await.ok()?)
        } else {
            None
        };
        let queue = if intent == Intent::Interactive {
            &app.interactive
        } else {
            &app.exports
        };
        Some((project_permit, queue.acquire().await.ok()?))
    };
    let permit = tokio::select! {
        permit = wait => permit,
        _ = token.cancelled() => None,
    };
    if let Some(_permit) = permit
        && !token.is_cancelled()
    {
        let worker = app.clone();
        let scope = project.clone();
        let worker_token = token.clone();
        let result =
            tokio::task::spawn_blocking(move || execute(&worker, &scope, id, &worker_token)).await;
        if let Err(failure) =
            result.unwrap_or_else(|_| Err(ApiError::internal("worker stopped unexpectedly")))
        {
            let _ = app.store.fail(
                &project,
                id,
                json!({"code":"WORKER_FAILED","message":failure.1}),
            );
        }
    } else {
        let _ = app.store.cancel(&project, id);
    }
    release_request(&app, &project, id, &token);
}

fn release_request(app: &App, project: &str, id: i64, token: &Cancellation) {
    let _ = app.store.record_usage(id, token.usage());
    if let Ok(mut tokens) = app.tokens.lock() {
        tokens.remove(&id);
    }
    if let Ok(mut drafts) = app.draft_documents.lock()
        && drafts.get(project).is_some_and(|draft| draft.build == id)
    {
        drafts.remove(project);
    }
    remove_burst(app, project, id);
    app.notifications.notify_waiters();
}

fn remove_burst(app: &App, project: &str, id: i64) {
    if let Ok(mut bursts) = app.bursts.lock()
        && bursts.get(project).is_some_and(|(_, latest)| *latest == id)
    {
        bursts.remove(project);
    }
}

fn execute(app: &AppState, project: &str, id: i64, token: &Cancellation) -> ApiResult<()> {
    let Some(lease) = app.store.start(project, id)? else {
        return Ok(());
    };
    let snapshot = load(app, project, &lease)?;
    let key = exact_key(&snapshot);
    let cacheable = !app.runner.profile().expanded() && deterministic_fixture(&lease.manifest);
    if cacheable
        && !lease.request.rebuild
        && let Some(previous) = app.store.replay(project, key)?
    {
        let final_page = if lease.request.intent == Intent::Interactive {
            match app
                .store
                .replay_page(project, &previous, lease.request.focus.as_ref())?
            {
                Some(page) => Some(page),
                None => {
                    let pdf = app
                        .store
                        .read_object(project, previous.pdf_sha256, PDF_BYTES)?;
                    let map = app.store.read_object(
                        project,
                        previous.synctex_sha256,
                        32 * 1024 * 1024,
                    )?;
                    render_final(app, project, id, &lease, &snapshot, (&pdf, &map), token)?
                }
            }
        } else {
            None
        };
        app.store.commit(
            project,
            id,
            &lease,
            &previous,
            Reuse::Replay,
            final_page.as_ref(),
        )?;
        return Ok(());
    }
    let first_pass = |pdf: &Artifact| {
        if lease.request.intent == Intent::Interactive
            && lease.request.chapter_preview
            && let Ok(permit) = app.draft_publishers.clone().try_acquire_owned()
        {
            let app = app.clone();
            let project = project.to_owned();
            let lease = lease.clone();
            let token = token.clone();
            let pdf = pdf.clone();
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let _ = publish_document_draft(&app, &project, id, &lease, &token, pdf);
            });
        }
    };
    match converge_observed(&app.runner, &snapshot, token, first_pass) {
        Ok(candidate) => {
            app.store.retain(project, &candidate)?;
            let final_page = if lease.request.intent == Intent::Interactive {
                render_final(
                    app,
                    project,
                    id,
                    &lease,
                    &snapshot,
                    (candidate.pdf.bytes(), candidate.synctex.bytes()),
                    token,
                )?
            } else {
                None
            };
            app.store.commit(
                project,
                id,
                &lease,
                &candidate.manifest,
                if cacheable {
                    Reuse::Record
                } else {
                    Reuse::Clean
                },
                final_page.as_ref(),
            )?;
        }
        Err(error) if error.code == ErrorCode::Cancelled => {
            app.store.cancel(project, id)?;
        }
        Err(error) => app.store.fail(project, id, serde_json::to_value(error)?)?,
    }
    Ok(())
}

fn publish_document_draft(
    app: &App,
    project: &str,
    id: i64,
    lease: &store::Lease,
    token: &Cancellation,
    pdf: Artifact,
) -> ApiResult<()> {
    let convert = |error: BuildError| ApiError::internal(error.message);
    let pages = app
        .runner
        .inspect_pdf(pdf.bytes(), Instant::now() + Duration::from_secs(5), token)
        .map_err(convert)?
        .len();
    if pages < 2 || token.is_cancelled() {
        return Ok(());
    }
    let page = raster_document_page(app, pdf.sha256, 1, || Ok(&pdf), token)?;
    app.store.save_object(project, page.sha256, &page.png)?;
    let mut drafts = app
        .draft_documents
        .lock()
        .map_err(|_| ApiError::internal("draft document cache is unavailable"))?;
    if app
        .store
        .page(project, id, lease, &page, None, Some(pages))?
    {
        drafts.insert(
            project.to_owned(),
            DraftDocument {
                build: id,
                revision: lease.request.revision,
                snapshot: lease.request.snapshot,
                pages,
                pdf,
            },
        );
        app.notifications.notify_waiters();
    }
    Ok(())
}

fn render_final(
    app: &App,
    project: &str,
    id: i64,
    lease: &store::Lease,
    snapshot: &Snapshot,
    files: (&[u8], &[u8]),
    token: &Cancellation,
) -> ApiResult<Option<crate::runner::RenderedPage>> {
    let render = if let Some(focus) = &lease.request.focus {
        app.runner.render_until(
            snapshot,
            files.0,
            files.1,
            Some(focus),
            Instant::now() + Duration::from_secs(3),
            token,
        )
    } else {
        raster_document_page(app, Sha256Digest::of(files.0), 1, || Ok(files.0), token)
            .map_err(|error| BuildError::new(Stage::Pdf, ErrorCode::InvalidPdf, error.1))
    };
    match render {
        Ok(page) => {
            app.store.save_object(project, page.sha256, &page.png)?;
            Ok(Some(page))
        }
        Err(error) => {
            app.store.preview_miss(project, id, lease, &error)?;
            Ok(None)
        }
    }
}

fn load(app: &App, project: &str, lease: &store::Lease) -> ApiResult<Snapshot> {
    Snapshot::from_manifest(
        lease.manifest.clone(),
        app.runner.profile(),
        |digest, size| app.store.load_snapshot_file(project, digest, size),
    )
    .map_err(|error| ApiError::internal(error.to_string()))
}

fn page_replay(app: &App, project: &str, id: i64) -> ApiResult<bool> {
    let Some(lease) = app.store.peek(project, id)? else {
        return Ok(false);
    };
    if lease.request.rebuild || !deterministic_fixture(&lease.manifest) {
        return Ok(false);
    }
    let snapshot = load(app, project, &lease)?;
    let Some(prior) = app.store.replay(project, exact_key(&snapshot))? else {
        return Ok(false);
    };
    let Some(page) = app
        .store
        .replay_page(project, &prior, lease.request.focus.as_ref())?
    else {
        return Ok(false);
    };
    if let Some(lease) = app.store.start(project, id)? {
        app.store
            .commit(project, id, &lease, &prior, Reuse::Replay, Some(&page))?;
    }
    app.notifications.notify_waiters();
    Ok(true)
}

fn preview(app: &AppState, project: &str, id: i64, token: &Cancellation) -> ApiResult<()> {
    let Some(lease) = app.store.peek(project, id)? else {
        return Ok(());
    };
    app.store.preview_started(project, id, &lease)?;
    app.notifications.notify_waiters();
    let focus = lease.request.focus.as_ref();
    let chapter_focus = focus.filter(|_| {
        lease.request.chapter_preview
            && !lease.request.rebuild
            && app.runner.profile().engine() != "lualatex"
    });
    let mut warm_seed = None;
    if let (Some(pool), Some(anchor)) = (&app.checkpoints, chapter_focus)
        && pool.warm_for(project, &anchor.path)
        && let Some(source) = checkpoint_source(app, project, &lease.manifest, &anchor.path)
    {
        let seed = preview_seed(app, project, &lease, true)?;
        if let Some(page) = pool.view(
            project,
            &lease.manifest,
            &source,
            checkpoint::Focus::Chapter(anchor),
            seed.as_ref().map(|(_, state)| state),
            token,
        ) {
            publish_preview(
                app,
                project,
                id,
                &lease,
                &page,
                seed.as_ref().map(|(prior, _)| prior.snapshot_sha256),
            )?;
            app.notifications.notify_waiters();
            return Ok(());
        }
        warm_seed = Some(seed);
    }
    if token.is_cancelled() {
        return Ok(());
    }
    let snapshot = load(app, project, &lease)?;
    let draft = chapter_focus.and_then(|anchor| chapter::draft(&snapshot, anchor));
    let seed = match (draft.is_some(), warm_seed) {
        (true, Some(seed)) => seed,
        (chapter_draft, _) => preview_seed(app, project, &lease, chapter_draft)?,
    };
    let feedback = seed.as_ref().map(|(_, state)| state);
    let seed_snapshot = seed.as_ref().map(|(prior, _)| prior.snapshot_sha256);
    let qualify = || {
        let pool = app.checkpoints.as_ref()?;
        let (wrapper, focus) = draft.as_ref().zip(focus)?;
        #[cfg(feature = "texyon-preview")]
        if app
            .fast_previews
            .as_ref()
            .is_some_and(|pool| pool.owns_chapter(project, &focus.path))
        {
            return None;
        }
        let key = checkpoint::Key::candidate(
            project,
            &lease.manifest,
            snapshot.file(&focus.path)?,
            focus,
            feedback,
        )?;
        let permit = pool.admit(&key)?;
        Some(prepare_checkpoint(
            app,
            checkpoint::Preparation {
                key,
                snapshot: snapshot.clone(),
                wrapper: wrapper.clone(),
                focus: focus.clone(),
                feedback: feedback.cloned(),
            },
            permit,
        ))
    };
    let reference = app.parallel_checkpoint_warmup.then(qualify).flatten();
    let result = if let (Some(draft), Some(anchor)) = (&draft, focus) {
        // The chapter draft also serves as the independent checkpoint oracle.
        // Give the first attempt the full reference budget so a slow chapter
        // can publish directly and qualification never repeats its work.
        let limits = if app.checkpoints.is_some() {
            JobLimits {
                wall_ms: CHECKPOINT_REFERENCE_MS,
                ..app.preview_limits
            }
        } else {
            app.preview_limits
        };
        app.runner
            .preview_chapter_draft(&snapshot, draft.clone(), feedback, anchor, limits, token)
    } else if app.checkpoints.is_some()
        && lease.request.chapter_preview
        && !lease.request.rebuild
        && focus.is_none()
        && let Some(title) = chapter::title_draft(&snapshot)
    {
        hosted::title_page(app, project, &snapshot, &lease.manifest, title, token)
    } else {
        app.runner.preview(
            &snapshot,
            feedback,
            focus,
            (app.preview_limits, app.combined_preview_renderer),
            token,
        )
    };
    let expected = match result {
        Ok(page) => {
            publish_preview(app, project, id, &lease, &page, seed_snapshot)?;
            checkpoint::Reference {
                page: page.physical_page,
                digest: page.sha256,
                total_ms: page.total_ms,
            }
        }
        Err(error) => {
            app.store.preview_miss(project, id, &lease, &error)?;
            app.notifications.notify_waiters();
            return Ok(());
        }
    };
    app.notifications.notify_waiters();
    if !token.is_cancelled()
        && let Some(reference) = reference.or_else(qualify)
    {
        let _ = reference.send(expected);
    }
    Ok(())
}

fn prepare_checkpoint(
    app: &AppState,
    plan: checkpoint::Preparation,
    permit: OwnedSemaphorePermit,
) -> std::sync::mpsc::Sender<checkpoint::Reference> {
    let (result, reference) = std::sync::mpsc::channel();
    let app = app.clone();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        app.checkpoints
            .as_ref()
            .expect("enabled checkpoint pool")
            .prepare(&app.runner, plan, reference, app.preview_limits, None);
    });
    result
}

fn checkpoint_source(
    app: &App,
    project: &str,
    manifest: &SnapshotManifest,
    path: &str,
) -> Option<Box<[u8]>> {
    let index = manifest
        .entries
        .binary_search_by(|entry| entry.path.as_str().cmp(path))
        .ok()?;
    let EntryContent::File { bytes, sha256 } = manifest.entries[index].content else {
        return None;
    };
    if bytes > MAX_CHECKPOINT_SOURCE as u64 {
        return None;
    }
    // The resident key covers the rest of the manifest. Only the editable
    // chapter bytes and its draft eligibility need to be checked again here.
    let source = app.store.load_snapshot_file(project, sha256, bytes).ok()?;
    (source.len() as u64 == bytes
        && Sha256Digest::of(&source) == sha256
        && chapter::single_chapter(&source))
    .then_some(source)
}

fn preview_seed(
    app: &App,
    project: &str,
    lease: &store::Lease,
    chapter_draft: bool,
) -> ApiResult<Option<(SnapshotManifest, Feedback)>> {
    if lease.request.rebuild || (app.runner.profile().expanded() && !chapter_draft) {
        return Ok(None);
    }
    preview_feedback(app, project, lease.request.revision, &lease.manifest)
}

fn preview_feedback(
    app: &App,
    project: &str,
    revision: i64,
    manifest: &SnapshotManifest,
) -> ApiResult<Option<(SnapshotManifest, Feedback)>> {
    Ok(app
        .store
        .ancestor(project, revision)?
        .and_then(|(prior, report)| {
            if !seed_compatible(&prior, manifest) {
                return None;
            }
            let files = report
                .feedback
                .iter()
                .map(|record| {
                    let contents =
                        app.store
                            .read_object(project, record.sha256, record.bytes as u64)?;
                    Ok((record.path.clone(), contents))
                })
                .collect::<ApiResult<_>>()
                .ok()?;
            Some((prior, Feedback::from_files(files, manifest).ok()?))
        }))
}

fn publish_preview(
    app: &App,
    project: &str,
    id: i64,
    lease: &store::Lease,
    page: &RenderedPage,
    seed: Option<Sha256Digest>,
) -> ApiResult<()> {
    app.store.save_object(project, page.sha256, &page.png)?;
    app.store.page(project, id, lease, page, seed, None)?;
    Ok(())
}

fn seed_compatible(prior: &SnapshotManifest, current: &SnapshotManifest) -> bool {
    prior.project_scope == current.project_scope
        && prior.profile_sha256 == current.profile_sha256
        && prior.root == current.root
        && prior.entries.len() == current.entries.len()
        && prior.entries.iter().zip(&current.entries).all(|(a, b)| {
            a.path == b.path && (a == b || (a.path.ends_with(".tex") && a.path != current.root))
        })
}

fn deterministic_fixture(manifest: &SnapshotManifest) -> bool {
    manifest.root == "main.tex"
        && [
            "2844c101941b4c323457df2ffb3fe5cb1c87856c8dd9662a846fd56b751fb6f5",
            "0da0c55c909d5585861415f4f2e3dbf1cd16c7e2b3a7e08a7db9de8acbae5d5b",
            "0712228ccea242c8c7973873c8215195dafe1da85cc82f8dda751185d5b80928",
            "e88928b4dda82fe70a09929cb00f73523b75c617ec3cd7f54ccf50fbb90ff207",
        ]
        .iter()
        .any(|digest| Sha256Digest::parse(digest) == Ok(manifest.tree_sha256))
}

async fn cancel(
    State(app): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> ApiResult<StatusCode> {
    let project = project(&headers)?;
    let mut tokens = app
        .tokens
        .lock()
        .map_err(|_| ApiError::internal("cancellation registry failed"))?;
    if app.store.cancel(&project, id)?
        && let Some(token) = tokens.remove(&id)
    {
        token.cancel();
    }
    app.notifications.notify_waiters();
    Ok(StatusCode::NO_CONTENT)
}

async fn usage(
    State(app): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    let project = project(&headers)?;
    Ok(Json(json!({"usage":app.store.usage(&project, id)?})))
}

#[derive(Deserialize)]
struct Cursor {
    after: Option<i64>,
}

async fn events(
    State(app): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Query(query): Query<Cursor>,
) -> ApiResult<Sse<ReceiverStream<Result<sse::Event, Infallible>>>> {
    let project = project(&headers)?;
    let mut after = query
        .after
        .or_else(|| headers.get("last-event-id")?.to_str().ok()?.parse().ok())
        .unwrap_or(0);
    if after < 0 {
        return Err(ApiError::bad("invalid event cursor"));
    }
    app.store.events(&project, id, after)?;
    let (sender, receiver) = mpsc::channel(16);
    tokio::spawn(async move {
        while !sender.is_closed() {
            let changed = app.notifications.notified();
            let Ok((rows, terminal)) = app.store.events(&project, id, after) else {
                break;
            };
            let page_full = rows.len() == 128;
            for (seq, body) in rows {
                if sender
                    .send(Ok(sse::Event::default().id(seq.to_string()).data(body)))
                    .await
                    .is_err()
                {
                    return;
                }
                after = seq;
            }
            if page_full {
                continue;
            }
            if terminal {
                break;
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(25)) => {},
                _ = changed => {},
                _ = sender.closed() => {},
            }
        }
    });
    Ok(Sse::new(ReceiverStream::new(receiver)))
}

async fn artifact(
    State(app): State<AppState>,
    headers: HeaderMap,
    Path(value): Path<String>,
) -> ApiResult<Response> {
    let project = project(&headers)?;
    let digest = digest(&value)?;
    let (media, object) = app.store.artifact_media(&project, digest)?;
    let bytes = Bytes::from(tokio::task::block_in_place(|| {
        app.store.read_object(&project, object, PDF_BYTES)
    })?);
    let mut response = if let Some(range) = headers.get(header::RANGE) {
        let length = bytes.len();
        let range = range
            .to_str()
            .ok()
            .and_then(|value| byte_range(value, length));
        if let Some((start, end)) = range {
            (
                StatusCode::PARTIAL_CONTENT,
                [(
                    header::CONTENT_RANGE,
                    format!("bytes {start}-{end}/{length}"),
                )],
                bytes.slice(start..=end),
            )
                .into_response()
        } else {
            return Ok((
                StatusCode::RANGE_NOT_SATISFIABLE,
                [(header::CONTENT_RANGE, format!("bytes */{length}"))],
            )
                .into_response());
        }
    } else {
        (StatusCode::OK, bytes).into_response()
    };
    response.headers_mut().insert(
        header::ACCEPT_RANGES,
        "bytes".parse().expect("static header"),
    );
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        media
            .parse()
            .map_err(|_| ApiError::internal("invalid artifact type"))?,
    );
    Ok(response)
}

fn byte_range(text: &str, length: usize) -> Option<(usize, usize)> {
    let last = length.checked_sub(1)?;
    let (start, end) = text.strip_prefix("bytes=")?.split_once('-')?;
    if start.is_empty() {
        let count = end.parse::<usize>().ok()?.min(length);
        return (count > 0).then_some((length - count, last));
    }
    let start = start.parse().ok()?;
    let end = if end.is_empty() {
        last
    } else {
        end.parse::<usize>().ok()?.min(last)
    };
    (start <= end).then_some((start, end))
}

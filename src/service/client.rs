use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::net::UnixStream;
use tokio::task::JoinSet;

use crate::export::ClientDestination;
use crate::model::{BuildError, ErrorCode, Location, Sha256Digest, Stage};
use crate::runner::Anchor;
use crate::snapshot::{EntryContent, Snapshot, SnapshotManifest};

use super::hosted::{DRAFT_REQUEST_BYTES, DraftRequest};
use super::{
    BLOB_BATCH_BYTES, BLOB_BATCH_FILES, BLOB_RECORD_HEADER, EngineInfo, HostedDraft,
    PreviewPosition,
};

/// Search text and locate matches in the current verified PDF.
pub async fn search_pdf(
    socket: &Path,
    project: &str,
    revision: i64,
    snapshot: Sha256Digest,
    query: &str,
) -> Result<super::PdfSearch, BuildError> {
    let request = super::search::Request {
        revision,
        snapshot,
        query: Cow::Borrowed(query),
    };
    let body = serde_json::to_vec(&request).map_err(failure)?;
    tokio::time::timeout(Duration::from_secs(18), async {
        let mut connection = JoinSet::new();
        let response = exchange_response(
            socket,
            project,
            Method::POST,
            "/v1/projects/search",
            body.into(),
            Some(&mut connection),
        )
        .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Err(failure("The connected engine does not support PDF search"));
        }
        let bytes = checked(response, 1024 * 1024).await?;
        serde_json::from_slice(&bytes).map_err(failure)
    })
    .await
    .map_err(|_| timeout_error())?
}

/// Identify the daemon and toolchain behind a local Unix socket.
pub async fn engine_info(socket: &Path) -> Result<EngineInfo, BuildError> {
    let response = exchange(socket, "info", Method::GET, "/v1/info", Bytes::new()).await?;
    let bytes = checked(response, 4096).await?;
    serde_json::from_slice(&bytes).map_err(failure)
}

#[derive(Deserialize)]
struct Head {
    profile_sha256: Sha256Digest,
    revision: Option<i64>,
    manifest: Option<SnapshotManifest>,
}

#[derive(Deserialize)]
struct Revision {
    revision: i64,
    snapshot: Sha256Digest,
}

#[derive(Deserialize)]
struct Accepted {
    build: i64,
}

/// A source-anchored page published by the local engine.
#[derive(Debug, Deserialize)]
pub struct PreviewPage {
    pub revision: i64,
    pub snapshot: Sha256Digest,
    pub physical_page: Option<usize>,
    pub page_count: Option<usize>,
    pub local_page: usize,
    pub scope: String,
    pub quality: String,
    pub unit: Option<String>,
    #[serde(default)]
    pub checkpoint: bool,
    #[serde(skip)]
    pub source_miss: bool,
    #[serde(skip)]
    pub png: Bytes,
}

/// Request provisional pixels from an already-running daemon. An unavailable
/// draft lets the caller proceed through the revision API.
pub async fn draft_preview(
    socket: &Path,
    project: &str,
    snapshot: &Snapshot,
    focus: Option<&Anchor>,
) -> Option<HostedDraft> {
    if snapshot.manifest().profile != "tl-xe-academic-1" {
        return None;
    }
    let inputs: Vec<_> = if let Some(focus) = focus {
        vec![snapshot.file(&focus.path)?]
    } else {
        snapshot
            .manifest()
            .entries
            .iter()
            .filter_map(|entry| snapshot.file(&entry.path))
            .collect()
    };
    let metadata = serde_json::to_vec(&DraftRequest {
        manifest: Cow::Borrowed(snapshot.manifest()),
        focus: focus.cloned(),
    })
    .ok()?;
    let size = 4 + metadata.len() + inputs.iter().map(|bytes| bytes.len()).sum::<usize>();
    if size > DRAFT_REQUEST_BYTES {
        return None;
    }
    let mut body = Vec::with_capacity(size);
    body.extend_from_slice(&(metadata.len() as u32).to_be_bytes());
    body.extend(metadata);
    for input in inputs {
        body.extend_from_slice(input);
    }
    let page = tokio::time::timeout(Duration::from_secs(6), async {
        // Dropping an editor generation also closes its transient connection.
        let mut connection = JoinSet::new();
        let response = exchange_response(
            socket,
            project,
            Method::POST,
            "/v1/projects/draft",
            body.into(),
            Some(&mut connection),
        )
        .await
        .ok()?;
        if response.status() != StatusCode::OK {
            return None;
        }
        let local_page: usize = response
            .headers()
            .get("x-hlatex-draft-page")?
            .to_str()
            .ok()?
            .parse()
            .ok()?;
        let chapter: bool = response
            .headers()
            .get("x-hlatex-draft-chapter")?
            .to_str()
            .ok()?
            .parse()
            .ok()?;
        if chapter != focus.is_some() || !(1..=10_000).contains(&local_page) {
            return None;
        }
        let checkpoint = response
            .headers()
            .get("x-hlatex-draft-checkpoint")
            .is_some_and(|value| value == "true");
        let png = checked(response, 64 * 1024 * 1024).await.ok()?;
        png.starts_with(b"\x89PNG\r\n\x1a\n").then(|| HostedDraft {
            png: png.into(),
            local_page,
            chapter,
            checkpoint,
        })
    })
    .await
    .ok()??;
    let captured = snapshot.clone();
    tokio::task::spawn_blocking(move || captured.check_current_source())
        .await
        .ok()?
        .ok()?;
    Some(page)
}

/// Render another page from a verified head without compiling the document again.
pub async fn verified_page(
    socket: &Path,
    project: &str,
    revision: i64,
    snapshot: Sha256Digest,
    page: usize,
) -> Result<Bytes, BuildError> {
    document_page(socket, project, revision, snapshot, page, "page").await
}

/// Render a page from the current first-pass document while verification runs.
pub async fn draft_document_page(
    socket: &Path,
    project: &str,
    revision: i64,
    snapshot: Sha256Digest,
    page: usize,
) -> Result<Bytes, BuildError> {
    document_page(socket, project, revision, snapshot, page, "draft-page").await
}

async fn document_page(
    socket: &Path,
    project: &str,
    revision: i64,
    snapshot: Sha256Digest,
    page: usize,
    resource: &str,
) -> Result<Bytes, BuildError> {
    let path =
        format!("/v1/projects/{resource}?revision={revision}&snapshot={snapshot}&page={page}");
    let png = tokio::time::timeout(Duration::from_secs(5), async {
        let response = exchange(socket, project, Method::GET, &path, Bytes::new()).await?;
        checked(response, 64 * 1024 * 1024).await
    })
    .await
    .map_err(|_| timeout_error())??;
    if !png.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err(failure("document page returned an invalid PNG"));
    }
    Ok(png)
}

/// Read the artifact identity and diagnostics of the current verified PDF.
pub async fn verified_details(
    socket: &Path,
    project: &str,
    revision: i64,
    snapshot: Sha256Digest,
) -> Result<super::VerifiedDetails, BuildError> {
    let path = format!("/v1/projects/verified?revision={revision}&snapshot={snapshot}");
    tokio::time::timeout(Duration::from_secs(5), async {
        let response = exchange(socket, project, Method::GET, &path, Bytes::new()).await?;
        let bytes = checked(response, 128 * 1024).await?;
        serde_json::from_slice(&bytes).map_err(failure)
    })
    .await
    .map_err(|_| timeout_error())?
}

/// Get the checked PDF bytes for a previously published verified artifact.
pub async fn download_verified_pdf(
    socket: &Path,
    project: &str,
    digest: Sha256Digest,
) -> Result<Bytes, BuildError> {
    tokio::time::timeout(
        Duration::from_secs(15),
        read_pdf_artifact(socket, project, digest),
    )
    .await
    .map_err(|_| timeout_error())?
}

/// Look up the source location under a point on the current verified page.
pub async fn verified_source(
    socket: &Path,
    project: &str,
    position: PreviewPosition,
) -> Result<Option<Location>, BuildError> {
    let PreviewPosition {
        revision,
        snapshot,
        page,
        x,
        y,
    } = position;
    let path = format!(
        "/v1/projects/source?revision={revision}&snapshot={snapshot}&page={page}&x={x}&y={y}"
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        let response = exchange(socket, project, Method::GET, &path, Bytes::new()).await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Err(failure(
                "PDF-to-source navigation requires hlatex 0.2 or newer",
            ));
        }
        decode(response).await
    })
    .await
    .map_err(|_| timeout_error())?
}

enum RequestMode<'a> {
    FirstPage,
    Watch {
        update: &'a mut (dyn FnMut(PreviewPage, bool) + Send),
        verify_only: bool,
    },
    Export,
}

struct PreviewWatch<'a> {
    socket: &'a Path,
    project: &'a str,
    build: i64,
    terminal: bool,
}

impl Drop for PreviewWatch<'_> {
    fn drop(&mut self) {
        if self.terminal {
            return;
        }
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let socket = self.socket.to_owned();
            let project = self.project.to_owned();
            let path = format!("/v1/builds/{}", self.build);
            runtime.spawn(async move {
                let _ = tokio::time::timeout(
                    Duration::from_secs(2),
                    exchange(&socket, &project, Method::DELETE, &path, Bytes::new()),
                )
                .await;
            });
        }
    }
}

pub fn preview(
    socket: &Path,
    project: &str,
    snapshot: &Snapshot,
    focus: Option<&Anchor>,
    output: &Path,
    chapter_preview: bool,
    replace: bool,
) -> Result<Value, BuildError> {
    let destination = ClientDestination::prepare(snapshot, output, replace, ".png")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(failure)?;
    runtime.block_on(async {
        tokio::time::timeout(build_timeout(snapshot), async {
            let (event, png) = receive(
                socket,
                project,
                snapshot,
                focus,
                chapter_preview,
                RequestMode::FirstPage,
            )
            .await?;
            let guard = destination.lock_for_replace().await?;
            snapshot.check_current_source()?;
            if guard.is_some() {
                let head = head_identity(socket, project).await?;
                require_current_page(&head, &event)?;
            }
            destination.publish(snapshot, &png)?;
            Ok(event)
        })
        .await
        .map_err(|_| timeout_error())?
    })
}

/// Observe provisional and verified source-anchored pages for an immutable snapshot.
/// A snapshot that already matches the verified head can be viewed without a build.
pub async fn watch_preview(
    socket: &Path,
    project: &str,
    snapshot: &Snapshot,
    focus: Option<&Anchor>,
    chapter_preview: bool,
    mut update: impl FnMut(PreviewPage) + Send,
) -> Result<(), BuildError> {
    watch_preview_with_readiness(
        socket,
        project,
        snapshot,
        focus,
        chapter_preview,
        |page, _| update(page),
    )
    .await
}

/// Observe preview pages with an advisory indication that their chapter is warm.
/// Dropping the watch after admission requests cancellation of its interactive build.
pub async fn watch_preview_with_readiness(
    socket: &Path,
    project: &str,
    snapshot: &Snapshot,
    focus: Option<&Anchor>,
    chapter_preview: bool,
    update: impl FnMut(PreviewPage, bool) + Send,
) -> Result<(), BuildError> {
    watch(
        socket,
        project,
        snapshot,
        focus,
        chapter_preview,
        false,
        update,
    )
    .await
}

/// Verify the snapshot and deliver its final page after the embedded engine
/// has already displayed a provisional page for the captured source.
pub async fn watch_preview_after_draft(
    socket: &Path,
    project: &str,
    snapshot: &Snapshot,
    focus: Option<&Anchor>,
    update: impl FnMut(PreviewPage, bool) + Send,
) -> Result<(), BuildError> {
    watch(socket, project, snapshot, focus, true, true, update).await
}

async fn watch(
    socket: &Path,
    project: &str,
    snapshot: &Snapshot,
    focus: Option<&Anchor>,
    chapter_preview: bool,
    verify_only: bool,
    mut update: impl FnMut(PreviewPage, bool) + Send,
) -> Result<(), BuildError> {
    tokio::time::timeout(build_timeout(snapshot), async {
        if let Some(page) = view_verified_focus(socket, project, snapshot, focus).await? {
            update(page, false);
            return Ok(());
        }
        receive(
            socket,
            project,
            snapshot,
            focus,
            chapter_preview,
            RequestMode::Watch {
                update: &mut update,
                verify_only,
            },
        )
        .await?;
        Ok(())
    })
    .await
    .map_err(|_| timeout_error())?
}

async fn view_verified_focus(
    socket: &Path,
    project: &str,
    snapshot: &Snapshot,
    focus: Option<&Anchor>,
) -> Result<Option<PreviewPage>, BuildError> {
    let manifest = snapshot.manifest();
    let request = encode(
        json!({"tree": manifest.tree_sha256, "profile": manifest.profile_sha256,
        "root": manifest.root, "focus": focus}),
    )?;
    let mut backoff = Duration::from_millis(20);
    let response = loop {
        let response = exchange(
            socket,
            project,
            Method::POST,
            "/v1/projects/focus",
            request.clone(),
        )
        .await?;
        if response.status() != StatusCode::TOO_MANY_REQUESTS
            || backoff > Duration::from_millis(640)
        {
            break response;
        }
        drop(response);
        tokio::time::sleep(backoff).await;
        backoff *= 2;
    };
    if response.status() == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !response.status().is_success() {
        checked(response, 4096).await?;
        return Err(failure("could not view verified source"));
    }
    let field = |key| {
        response
            .headers()
            .get(key)
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| failure(format!("verified page omitted {key}")))
    };
    let revision: i64 = field("x-hlatex-revision")?.parse().map_err(failure)?;
    let digest = Sha256Digest::parse(field("x-hlatex-snapshot")?).map_err(failure)?;
    let local_page: usize = field("x-hlatex-page")?.parse().map_err(failure)?;
    let page_count: usize = field("x-hlatex-page-count")?.parse().map_err(failure)?;
    let source_miss: bool = field("x-hlatex-source-miss")?.parse().map_err(failure)?;
    let png = checked(response, 64 * 1024 * 1024).await?;
    if !(1..=page_count).contains(&local_page) || !png.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err(failure("verified source returned an invalid page"));
    }
    snapshot.check_current_source()?;
    require_current_page(
        &head_identity(socket, project).await?,
        &json!({"data": {
            "revision": revision, "snapshot": digest,
        }}),
    )?;
    Ok(Some(PreviewPage {
        revision,
        snapshot: digest,
        physical_page: Some(local_page),
        page_count: Some(page_count),
        local_page,
        scope: "root".into(),
        quality: "verified".into(),
        unit: None,
        checkpoint: false,
        source_miss,
        png,
    }))
}

/// Request a clean verification and atomically export the resulting PDF outside the source tree.
pub async fn export_pdf(
    socket: &Path,
    project: &str,
    snapshot: &Snapshot,
    output: &Path,
    replace: bool,
) -> Result<(), BuildError> {
    let destination = ClientDestination::prepare(snapshot, output, replace, ".pdf")?;
    tokio::time::timeout(build_timeout(snapshot), async {
        let (_, pdf) = receive(socket, project, snapshot, None, false, RequestMode::Export).await?;
        destination.publish(snapshot, &pdf)
    })
    .await
    .map_err(|_| timeout_error())?
}

fn build_timeout(snapshot: &Snapshot) -> Duration {
    crate::profile::verification_timeout(&snapshot.manifest().profile) + Duration::from_secs(30)
}

fn timeout_error() -> BuildError {
    BuildError::new(
        Stage::Runner,
        ErrorCode::TimeLimit,
        "engine request timed out",
    )
}

async fn receive(
    socket: &Path,
    project: &str,
    snapshot: &Snapshot,
    focus: Option<&Anchor>,
    chapter_preview: bool,
    mut mode: RequestMode<'_>,
) -> Result<(Value, Bytes), BuildError> {
    let mut uploaded = HashSet::new();
    let mut attempts = 0;
    let revision = loop {
        match submit_snapshot(socket, project, snapshot, &mut uploaded).await {
            Err(error) if error.retryable && error.stage == Stage::Runner && attempts < 5 => {
                // Rebase an edit or retry admission only while the captured source is current.
                snapshot.check_current_source()?;
                attempts += 1;
                tokio::time::sleep(Duration::from_millis(10 << attempts)).await;
            }
            result => break result?,
        }
    };
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(failure)?
        .as_nanos();
    let intent = if matches!(mode, RequestMode::Export) {
        "export"
    } else {
        "interactive"
    };
    let mut request = json!({"snapshot":revision.snapshot,"revision":revision.revision,"request_id":format!("{}-{unique}",std::process::id()),"intent":intent,"focus":focus,"chapter_preview":chapter_preview});
    if matches!(
        mode,
        RequestMode::Watch {
            verify_only: true,
            ..
        }
    ) {
        request["verify_only"] = json!(true);
    }
    let accepted: Accepted = decode(
        exchange(
            socket,
            project,
            Method::POST,
            "/v1/builds",
            encode(request)?,
        )
        .await?,
    )
    .await?;
    let mut watch = matches!(mode, RequestMode::Watch { .. }).then(|| PreviewWatch {
        socket,
        project,
        build: accepted.build,
        terminal: false,
    });
    let events = exchange(
        socket,
        project,
        Method::GET,
        &format!("/v1/builds/{}/events", accepted.build),
        Bytes::new(),
    )
    .await?;
    if !events.status().is_success() {
        let _ = checked(events, 4096).await?;
        return Err(failure("could not subscribe to build events"));
    }
    let mut events = events.into_body();
    let mut pending = Vec::new();
    let mut miss = None;
    let mut verified_page = false;
    while let Some(frame) = events.frame().await {
        let Ok(bytes) = frame.map_err(failure)?.into_data() else {
            continue;
        };
        pending.extend(bytes);
        if pending.len() > 1024 * 1024 {
            return Err(failure("preview event exceeded message limit"));
        }
        let mut start = 0;
        while let Some(relative_end) = pending[start..].iter().position(|byte| *byte == b'\n') {
            let end = start + relative_end;
            let line = &pending[start..end];
            start = end + 1;
            let Some(data) = line.strip_prefix(b"data: ") else {
                continue;
            };
            let event: Value = serde_json::from_slice(data).map_err(failure)?;
            let kind = event["kind"].as_str();
            if matches!(kind, Some("failed" | "cancelled" | "verified"))
                && let Some(watch) = &mut watch
            {
                watch.terminal = true;
            }
            match kind {
                Some("page_ready")
                    if event["data"]["revision"] == revision.revision
                        && event["data"]["snapshot"].as_str()
                            == Some(&revision.snapshot.to_string()) =>
                {
                    let png = fetch_artifact(socket, project, &event, false).await?;
                    if let RequestMode::Watch { update, .. } = &mut mode {
                        snapshot.check_current_source()?;
                        let head = head_identity(socket, project).await?;
                        require_current_page(&head, &event)?;
                        let mut page: PreviewPage =
                            serde_json::from_value(event["data"].clone()).map_err(failure)?;
                        verified_page = page.quality == "verified";
                        page.png = png;
                        let ready = page.checkpoint
                            || (page.scope == "chapter_draft"
                                && head["checkpoint_chapter"]
                                    .as_str()
                                    .is_some_and(|chapter| page.unit.as_deref() == Some(chapter)));
                        update(page, ready);
                    } else {
                        return Ok((event, png));
                    }
                }
                Some("preview_miss") => {
                    miss = serde_json::from_value(event["data"]["error"].clone()).ok();
                }
                Some("failed" | "cancelled") => return Err(terminal_error(&event)),
                Some("verified") if matches!(mode, RequestMode::Export) => {
                    if event["data"]["revision"] != revision.revision
                        || event["data"]["snapshot"].as_str()
                            != Some(&revision.snapshot.to_string())
                    {
                        return Err(failure(
                            "verified PDF does not match the requested snapshot",
                        ));
                    }
                    let pdf = fetch_artifact(socket, project, &event, true).await?;
                    return Ok((event, pdf));
                }
                Some("verified") if verified_page => return Ok((event, Bytes::new())),
                Some("verified") if matches!(mode, RequestMode::Watch { .. }) => {
                    let Some(page_count) = event["data"]["page_count"]
                        .as_u64()
                        .and_then(|count| usize::try_from(count).ok())
                        .filter(|&count| count > 0)
                    else {
                        return Err(miss.unwrap_or_else(no_preview));
                    };
                    snapshot.check_current_source()?;
                    require_current_page(&head_identity(socket, project).await?, &event)?;
                    let png = self::verified_page(
                        socket,
                        project,
                        revision.revision,
                        revision.snapshot,
                        1,
                    )
                    .await
                    .map_err(|error| miss.unwrap_or(error))?;
                    snapshot.check_current_source()?;
                    if let RequestMode::Watch { update, .. } = &mut mode {
                        update(
                            PreviewPage {
                                revision: revision.revision,
                                snapshot: revision.snapshot,
                                physical_page: Some(1),
                                local_page: 1,
                                page_count: Some(page_count),
                                scope: "root".into(),
                                quality: "verified".into(),
                                unit: None,
                                checkpoint: false,
                                source_miss: focus.is_some(),
                                png,
                            },
                            false,
                        );
                    }
                    return Ok((event, Bytes::new()));
                }
                Some("verified") => return Err(miss.unwrap_or_else(no_preview)),
                _ => {}
            }
        }
        pending.drain(..start);
    }
    Err(miss.unwrap_or_else(no_preview))
}

async fn fetch_artifact(
    socket: &Path,
    project: &str,
    event: &Value,
    pdf: bool,
) -> Result<Bytes, BuildError> {
    let digest_field = |field: &str| {
        event["data"][field]
            .as_str()
            .ok_or_else(|| failure(format!("missing {field}")))
            .and_then(|value| Sha256Digest::parse(value).map_err(failure))
    };
    let artifact = digest_field("artifact")?;
    if pdf {
        return read_pdf_artifact(socket, project, artifact).await;
    }
    let digest = digest_field("artifact_sha256")?;
    let response = exchange(
        socket,
        project,
        Method::GET,
        &format!("/v1/artifacts/{artifact}"),
        Bytes::new(),
    )
    .await?;
    if response.status() == axum::http::StatusCode::NOT_FOUND {
        require_current_page(&head_identity(socket, project).await?, event)?;
    }
    let bytes = checked(response, 64 * 1024 * 1024).await?;
    if Sha256Digest::of(&bytes) != digest || !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err(failure("artifact failed integrity verification"));
    }
    Ok(bytes)
}

async fn read_pdf_artifact(
    socket: &Path,
    project: &str,
    digest: Sha256Digest,
) -> Result<Bytes, BuildError> {
    let response = exchange(
        socket,
        project,
        Method::GET,
        &format!("/v1/artifacts/{digest}"),
        Bytes::new(),
    )
    .await?;
    let bytes = checked(response, 256 * 1024 * 1024).await?;
    if Sha256Digest::of(&bytes) != digest || !bytes.starts_with(b"%PDF-") {
        return Err(failure("artifact failed integrity verification"));
    }
    Ok(bytes)
}

async fn submit_snapshot(
    socket: &Path,
    project: &str,
    snapshot: &Snapshot,
    uploaded: &mut HashSet<Sha256Digest>,
) -> Result<Revision, BuildError> {
    let head: Head = decode(
        exchange(
            socket,
            project,
            Method::GET,
            "/v1/projects/head",
            Bytes::new(),
        )
        .await?,
    )
    .await?;
    if head.profile_sha256 != snapshot.manifest().profile_sha256 {
        return Err(BuildError::new(
            Stage::Profile,
            ErrorCode::IncompatibleProfile,
            "preview daemon is running a different profile",
        ));
    }
    let previous: BTreeMap<_, _> = head
        .manifest
        .as_ref()
        .map(|manifest| {
            manifest
                .entries
                .iter()
                .map(|entry| (entry.path.as_str(), entry))
                .collect()
        })
        .unwrap_or_default();
    let current = &snapshot.manifest().entries;
    let changes: Vec<_> = current
        .iter()
        .filter(|entry| previous.get(entry.path.as_str()) != Some(entry))
        .collect();
    let current_paths: HashSet<_> = current.iter().map(|entry| entry.path.as_str()).collect();
    let deletions: Vec<_> = previous
        .keys()
        .filter(|path| !current_paths.contains(*path))
        .copied()
        .collect();
    let already_present: HashSet<_> = previous
        .values()
        .filter_map(|entry| match entry.content {
            EntryContent::File { sha256, .. } => Some(sha256),
            _ => None,
        })
        .collect();
    if !changes.is_empty() {
        snapshot.check_current_source()?;
    }
    let mut queued = HashSet::new();
    let mut batch = Vec::new();
    let mut size = 0;
    for entry in &changes {
        let EntryContent::File { sha256, .. } = entry.content else {
            continue;
        };
        if already_present.contains(&sha256) || uploaded.contains(&sha256) || !queued.insert(sha256)
        {
            continue;
        }
        let bytes = snapshot.file(&entry.path).expect("captured manifest file");
        let record_size = BLOB_RECORD_HEADER + bytes.len();
        if batch.len() == BLOB_BATCH_FILES || size + record_size > BLOB_BATCH_BYTES {
            upload_batch(socket, project, &batch, uploaded).await?;
            batch.clear();
            size = 0;
        }
        if record_size > BLOB_BATCH_BYTES {
            upload_single(socket, project, sha256, bytes).await?;
            uploaded.insert(sha256);
        } else {
            batch.push((sha256, bytes));
            size += record_size;
        }
    }
    upload_batch(socket, project, &batch, uploaded).await?;
    snapshot.check_current_source()?;
    decode(exchange(socket, project, Method::POST, "/v1/snapshots", encode(json!({
        "parent": head.revision, "root": snapshot.manifest().root, "changes": changes, "deletions": deletions,
    }))?).await?).await
}

async fn upload_single(
    socket: &Path,
    project: &str,
    digest: Sha256Digest,
    bytes: &[u8],
) -> Result<(), BuildError> {
    let response = exchange(
        socket,
        project,
        Method::PUT,
        &format!("/v1/blobs/{digest}"),
        Bytes::copy_from_slice(bytes),
    )
    .await?;
    checked(response, 4096).await?;
    Ok(())
}

async fn upload_batch(
    socket: &Path,
    project: &str,
    objects: &[(Sha256Digest, &[u8])],
    uploaded: &mut HashSet<Sha256Digest>,
) -> Result<(), BuildError> {
    match objects {
        [] => return Ok(()),
        [(digest, bytes)] => {
            upload_single(socket, project, *digest, bytes).await?;
            uploaded.insert(*digest);
            return Ok(());
        }
        _ => {}
    }
    let size = objects
        .iter()
        .map(|(_, bytes)| BLOB_RECORD_HEADER + bytes.len())
        .sum();
    let mut payload = Vec::with_capacity(size);
    for (digest, bytes) in objects {
        payload.extend_from_slice(digest.to_string().as_bytes());
        payload.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
        payload.extend_from_slice(bytes);
    }
    let response = exchange(
        socket,
        project,
        Method::POST,
        "/v1/blobs/batch",
        payload.into(),
    )
    .await?;
    if matches!(response.status().as_u16(), 404 | 405) {
        for &(digest, bytes) in objects {
            upload_single(socket, project, digest, bytes).await?;
            uploaded.insert(digest);
        }
    } else {
        checked(response, 4096).await?;
        uploaded.extend(objects.iter().map(|(digest, _)| *digest));
    }
    Ok(())
}

fn no_preview() -> BuildError {
    BuildError::new(
        Stage::Pdf,
        ErrorCode::InvalidPdf,
        "this revision produced no mappable preview",
    )
}

async fn head_identity(socket: &Path, project: &str) -> Result<Value, BuildError> {
    decode(
        exchange(
            socket,
            project,
            Method::GET,
            "/v1/projects/head?metadata=false",
            Bytes::new(),
        )
        .await?,
    )
    .await
}

fn require_current_page(head: &Value, event: &Value) -> Result<(), BuildError> {
    if head["revision"] != event["data"]["revision"]
        || head["snapshot"] != event["data"]["snapshot"]
    {
        return Err(BuildError::new(
            Stage::Runner,
            ErrorCode::Cancelled,
            "a newer revision superseded this preview",
        ));
    }
    Ok(())
}

fn terminal_error(event: &Value) -> BuildError {
    let data = &event["data"];
    if event["kind"] == "cancelled" {
        return BuildError::new(
            Stage::Runner,
            ErrorCode::Cancelled,
            data["code"].as_str().unwrap_or("preview cancelled"),
        );
    }
    serde_json::from_value(data.clone()).unwrap_or_else(|_| {
        BuildError::new(
            Stage::Runner,
            ErrorCode::StorageError,
            data["message"]
                .as_str()
                .or_else(|| data["code"].as_str())
                .unwrap_or("preview failed"),
        )
    })
}

async fn exchange(
    socket: &Path,
    project: &str,
    method: Method,
    path: &str,
    bytes: Bytes,
) -> Result<Response<Incoming>, BuildError> {
    exchange_response(socket, project, method, path, bytes, None).await
}

async fn exchange_response(
    socket: &Path,
    project: &str,
    method: Method,
    path: &str,
    bytes: Bytes,
    connection_tasks: Option<&mut JoinSet<()>>,
) -> Result<Response<Incoming>, BuildError> {
    let stream = UnixStream::connect(socket).await.map_err(|error| {
        BuildError::new(
            Stage::Runner,
            ErrorCode::IsolationUnavailable,
            format!("cannot connect to hlatex service: {error}"),
        )
    })?;
    let (mut client, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(failure)?;
    if let Some(tasks) = connection_tasks {
        tasks.spawn(async move {
            let _ = connection.await;
        });
    } else {
        tokio::spawn(connection);
    }
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "localhost")
        .header("x-hlatex-project", project)
        .header("content-type", "application/json")
        .header("connection", "close")
        .body(Full::new(bytes))
        .map_err(failure)?;
    client.send_request(request).await.map_err(failure)
}

async fn checked(response: Response<Incoming>, limit: usize) -> Result<Bytes, BuildError> {
    let status = response.status();
    let bytes = to_bytes(Body::new(response.into_body()), limit)
        .await
        .map_err(failure)?;
    if status.is_success() {
        return Ok(bytes);
    }
    let code = match status.as_u16() {
        409 => ErrorCode::SourceChanged,
        429 => ErrorCode::ResourceLimit,
        500..=599 => ErrorCode::StorageError,
        _ => ErrorCode::InvalidInput,
    };
    let body: Value = serde_json::from_slice(&bytes).unwrap_or_default();
    let message = String::from_utf8_lossy(&bytes);
    let mut error = BuildError::new(
        Stage::Runner,
        code,
        body["error"].as_str().unwrap_or(&message),
    );
    if status.as_u16() == 429 {
        error.retryable = true;
    }
    Err(error)
}

async fn decode<T: for<'a> Deserialize<'a>>(response: Response<Incoming>) -> Result<T, BuildError> {
    let bytes = checked(response, 64 * 1024 * 1024).await?;
    serde_json::from_slice(&bytes).map_err(failure)
}

fn encode(value: Value) -> Result<Bytes, BuildError> {
    serde_json::to_vec(&value).map(Bytes::from).map_err(failure)
}

fn failure(error: impl std::fmt::Display) -> BuildError {
    BuildError::new(Stage::Runner, ErrorCode::StorageError, error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires a host that allows a Unix domain socket listener"]
    async fn native_busy_verified_view_retries_without_submitting_a_build() {
        use axum::{
            Json, Router,
            response::IntoResponse,
            routing::{get, post},
        };
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let work = tempfile::tempdir().unwrap();
        let source = work.path().join("source");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("main.tex"), b"A test document").unwrap();
        let profile = crate::profile::Profile::resolve(crate::profile::DEFAULT_PROFILE).unwrap();
        let snapshot = Snapshot::capture(&source, "main.tex", &profile).unwrap();
        let digest = snapshot.manifest().snapshot_sha256;
        let socket = work.path().join("test.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let png = Bytes::from_static(b"\x89PNG\r\n\x1a\n");
        let router = Router::new()
            .route(
                "/v1/projects/focus",
                post({
                    let calls = calls.clone();
                    let png = png.clone();
                    move || async move {
                        if calls.fetch_add(1, Ordering::Relaxed) == 0 {
                            return StatusCode::TOO_MANY_REQUESTS.into_response();
                        }
                        (
                            [
                                ("x-hlatex-revision", "1".into()),
                                ("x-hlatex-snapshot", digest.to_string()),
                                ("x-hlatex-page", "1".into()),
                                ("x-hlatex-page-count", "1".into()),
                                ("x-hlatex-source-miss", "false".into()),
                            ],
                            png,
                        )
                            .into_response()
                    }
                }),
            )
            .route(
                "/v1/projects/head",
                get(move || async move { Json(json!({"revision": 1, "snapshot": digest})) }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let mut pages = Vec::new();
        watch_preview(&socket, "test", &snapshot, None, false, |page| {
            pages.push(page)
        })
        .await
        .unwrap();
        server.abort();
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert_eq!(pages.len(), 1);
        assert_eq!(pages[0].quality, "verified");
        assert_eq!(pages[0].png, png);
    }

    #[tokio::test]
    #[ignore = "requires a host that allows a Unix domain socket listener"]
    async fn native_dropping_an_admitted_watch_cancels_its_build() {
        use axum::{
            Json, Router,
            routing::{delete, get, post},
        };
        use tokio::sync::Notify;

        let work = tempfile::tempdir().unwrap();
        let source = work.path().join("source");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("main.tex"), b"A test document").unwrap();
        let profile = crate::profile::Profile::resolve(crate::profile::DEFAULT_PROFILE).unwrap();
        let snapshot = Snapshot::capture(&source, "main.tex", &profile).unwrap();
        let manifest = snapshot.manifest().clone();
        let digest = manifest.snapshot_sha256;
        let socket = work.path().join("test.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let observing = std::sync::Arc::new(Notify::new());
        let cancelled = std::sync::Arc::new(Notify::new());
        let router = Router::new()
            .route("/v1/projects/focus", post(|| async { StatusCode::NOT_FOUND }))
            .route("/v1/projects/head", get(move || async move {
                Json(json!({"revision": 1, "profile_sha256": manifest.profile_sha256, "manifest": manifest}))
            }))
            .route("/v1/snapshots", post(move || async move {
                Json(json!({"revision": 1, "snapshot": digest}))
            }))
            .route("/v1/builds", post(|| async { Json(json!({"build": 9})) }))
            .route("/v1/builds/9/events", get({
                let observing = observing.clone();
                move || async move {
                    observing.notify_one();
                    Body::from_stream(tokio_stream::pending::<Result<Bytes, std::convert::Infallible>>())
                }
            }))
            .route("/v1/builds/9", delete({
                let cancelled = cancelled.clone();
                move |headers: axum::http::HeaderMap| async move {
                    assert_eq!(headers["x-hlatex-project"], "test");
                    cancelled.notify_one();
                    StatusCode::NO_CONTENT
                }
            }));
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let watch = tokio::spawn(async move {
            watch_preview(&socket, "test", &snapshot, None, false, |_| {}).await
        });
        tokio::time::timeout(Duration::from_secs(2), observing.notified())
            .await
            .unwrap();
        watch.abort();
        assert!(watch.await.unwrap_err().is_cancelled());
        tokio::time::timeout(Duration::from_secs(2), cancelled.notified())
            .await
            .unwrap();
        server.abort();
    }

    #[test]
    fn batch_parser_checks_lengths_and_duplicate_digests() {
        let contents = b"\x00\xff\n";
        let digest = Sha256Digest::of(contents);
        let mut record = digest.to_string().into_bytes();
        record.extend_from_slice(&(contents.len() as u64).to_be_bytes());
        record.extend_from_slice(contents);
        assert_eq!(
            super::super::parse_blob_batch(&record).unwrap(),
            vec![(digest, contents.as_slice())]
        );
        assert!(super::super::parse_blob_batch(&record[..record.len() - 1]).is_err());
        assert!(super::super::parse_blob_batch(&record.repeat(2)).is_err());
    }

    #[test]
    fn keeps_document_errors_distinct_from_superseded_edits() {
        let error = BuildError::new(
            Stage::Tex,
            ErrorCode::UndefinedControlSequence,
            "undefined macro",
        )
        .at("chapters/one.tex");
        let reported = terminal_error(&json!({"kind":"failed","data":error}));
        assert_eq!(reported.code, ErrorCode::UndefinedControlSequence);
        assert_eq!(reported.location.unwrap().path, "chapters/one.tex");
        let cancelled = terminal_error(&json!({"kind":"cancelled","data":{"code":"SUPERSEDED"}}));
        assert_eq!(cancelled.code, ErrorCode::Cancelled);
        assert_eq!(cancelled.code.exit_code(), 130);
    }

    #[test]
    fn a_superseded_page_cannot_replace_the_latest_preview() {
        let page = json!({"data":{"revision":8,"snapshot":"old"}});
        let newer = json!({"revision":9,"snapshot":"new"});
        assert_eq!(
            require_current_page(&newer, &page).unwrap_err().code,
            ErrorCode::Cancelled
        );
        assert!(require_current_page(&page["data"], &page).is_ok());
    }
}

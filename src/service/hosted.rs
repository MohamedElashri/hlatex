use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::Duration;

use axum::body::{Body, Bytes, to_bytes};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};

use crate::model::{BuildError, ErrorCode, Sha256Digest, Stage};
pub use crate::runner::PreviewImage as HostedImage;
use crate::runner::{Anchor, Cancellation, FirstPass, RenderedPage};
use crate::snapshot::{EntryContent, Snapshot, SnapshotManifest, portable_relative};

use super::{
    ApiError, ApiResult, App, AppState, chapter, checkpoint, prepare_checkpoint, preview_feedback,
    project, project_scope,
};

pub(super) const DRAFT_REQUEST_BYTES: usize = 16 * 1024 * 1024;
const OPENING_PASS_BYTES: usize = 16 * 1024 * 1024;

pub(super) struct OpeningPass {
    snapshot: Sha256Digest,
    pass: FirstPass,
}

pub(super) fn take_opening_pass(app: &App, snapshot: Sha256Digest) -> Option<FirstPass> {
    let mut slot = app.first_pass.lock().ok()?;
    if slot.as_ref()?.snapshot == snapshot {
        return slot.take().map(|entry| entry.pass);
    }
    None
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DraftRequest<'a> {
    pub manifest: std::borrow::Cow<'a, SnapshotManifest>,
    pub focus: Option<Anchor>,
}

/// In-process access to the service's sandboxed provisional renderer.
#[derive(Clone)]
pub struct HostedPreviews(pub(super) Weak<App>);

pub struct HostedDraft {
    pub png: Vec<u8>,
    pub local_page: usize,
    pub chapter: bool,
    pub checkpoint: bool,
}

/// A provisional page for an in-process client that can display packed RGB.
pub struct HostedFrame {
    pub image: HostedImage,
    pub local_page: usize,
    pub chapter: bool,
    pub checkpoint: bool,
}

impl From<HostedDraft> for HostedFrame {
    fn from(page: HostedDraft) -> Self {
        Self {
            image: HostedImage::Png(page.png),
            local_page: page.local_page,
            chapter: page.chapter,
            checkpoint: page.checkpoint,
        }
    }
}

impl HostedFrame {
    fn png(self) -> Option<HostedDraft> {
        let HostedImage::Png(png) = self.image else {
            return None;
        };
        Some(HostedDraft {
            png,
            local_page: self.local_page,
            chapter: self.chapter,
            checkpoint: self.checkpoint,
        })
    }
}

#[derive(Default)]
pub(super) struct DraftState {
    stopped: bool,
    active: Option<Cancellation>,
    warming: Option<Cancellation>,
}

impl DraftState {
    pub(super) fn stop(&mut self) {
        self.stopped = true;
        for token in self.active.iter().chain(&self.warming) {
            token.cancel();
        }
    }
}

pub(super) struct CancelOnDrop(pub(super) Cancellation);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

impl HostedPreviews {
    #[cfg(feature = "texyon-preview")]
    pub fn fast_ready(&self, project: &str, chapter: &str) -> bool {
        self.0.upgrade().is_some_and(|app| {
            app.fast_previews
                .as_ref()
                .is_some_and(|pool| pool.ready_for(project, chapter))
        })
    }

    /// Attempt a title or a qualified chapter draft before durable admission.
    /// The caller must fence display by its current edit generation.
    pub async fn draft(
        &self,
        project: String,
        snapshot: Snapshot,
        focus: Option<Anchor>,
    ) -> Option<HostedDraft> {
        self.draft_with_format(project, snapshot, focus, false)
            .await?
            .png()
    }

    /// Attempt a local draft with RGB delivery for a qualified chapter replay.
    /// The caller must fence display by its current edit generation.
    pub async fn draft_frame(
        &self,
        project: String,
        snapshot: Snapshot,
        focus: Option<Anchor>,
    ) -> Option<HostedFrame> {
        self.draft_with_format(project, snapshot, focus, true).await
    }

    /// Attempt the first root preview while the initial snapshot is being admitted.
    /// `None` leaves preview admission to the caller. An error reports a failed attempt.
    /// The caller can proceed directly to clean verification after a completed attempt.
    pub async fn initial_page(
        &self,
        project: String,
        snapshot: Snapshot,
    ) -> Option<Result<HostedFrame, BuildError>> {
        let app = self.0.upgrade()?;
        if !app.combined_preview_renderer {
            return None;
        }
        render(app, move |app, token| {
            let manifest = scoped_manifest(app, &project, snapshot.manifest())?;
            // Admission may already have published this snapshot's head.
            if app
                .store
                .head_identity(&project)
                .ok()?
                .is_some_and(|(_, head)| head != manifest.snapshot_sha256.to_string())
                || chapter::title_draft(&snapshot).is_some()
            {
                return None;
            }
            let result = app.runner.initial_preview_image(&snapshot, token);
            snapshot.check_current_source().ok()?;
            token.check().ok()?;
            Some(result.map(|(image, pass)| {
                if let Some(pass) = pass
                    && pass.retained_bytes() <= OPENING_PASS_BYTES
                    && let Ok(mut slot) = app.first_pass.lock()
                {
                    *slot = Some(OpeningPass {
                        snapshot: manifest.snapshot_sha256,
                        pass,
                    });
                }
                HostedFrame {
                    image,
                    local_page: 1,
                    chapter: false,
                    checkpoint: false,
                }
            }))
        })
        .await
    }

    /// Warm a resident preview for the active source.
    /// Returns whether a qualified XeLaTeX chapter checkpoint is ready.
    pub async fn prewarm_chapter(
        &self,
        project: String,
        snapshot: Snapshot,
        mut focus: Anchor,
    ) -> bool {
        let Some(app) = self.0.upgrade() else {
            return false;
        };
        #[cfg(feature = "texyon-preview")]
        if app.fast_previews.is_some() {
            // Warm the editor's active source even when it needs the whole
            // document. Verified documents use their XeLaTeX raster as usual.
            fast_draft(
                app.clone(),
                project.clone(),
                snapshot.clone(),
                focus.clone(),
                false,
            )
            .await;
        }
        if focus.path == snapshot.manifest().root {
            return false;
        }
        // A newly opened chapter starts at its first line. Prepare the earliest
        // supported boundary so the same worker can serve edits further down.
        if focus.line < 5 {
            focus.line = 5;
            focus.column = 1;
        }
        let cancellation = CancelOnDrop(Cancellation::default());
        let worker_token = cancellation.0.clone();
        tokio::task::spawn_blocking(move || {
            let started = std::time::Instant::now();
            let app = &app;
            let token = &worker_token;
            let manifest = remote_manifest(app, &project, snapshot.manifest())?;
            let head = app
                .store
                .verified_head(&project, manifest.snapshot_sha256)
                .ok()??;
            let wrapper = chapter::draft(&snapshot, &focus)?;
            let seed = preview_feedback(app, &project, head.revision.checked_add(1)?, &manifest)
                .ok()?
                .map(|(_, seed)| seed);
            let pool = app.checkpoints.as_ref()?;
            let key = checkpoint::Key::candidate(
                &project,
                &manifest,
                snapshot.file(&focus.path)?,
                &focus,
                seed.as_ref(),
            )?;
            let Some(_permit) = pool.admit(&key) else {
                return Some(pool.contains(&key));
            };
            token.check().ok()?;
            snapshot.check_current_source().ok()?;
            {
                let mut state = app.hosted_drafts.lock().ok()?;
                if state.stopped || token.is_cancelled() {
                    return None;
                }
                state.warming = Some(token.clone());
            }
            let (send, receive) = std::sync::mpsc::channel();
            let limits = crate::profile::JobLimits {
                wall_ms: super::CHECKPOINT_REFERENCE_MS,
                ..app.preview_limits
            };
            let preparation = checkpoint::Preparation {
                key: key.clone(),
                snapshot: snapshot.clone(),
                wrapper: wrapper.clone(),
                focus: focus.clone(),
                feedback: seed.clone(),
            };
            let reference = move || {
                if let Ok(page) = app.runner.preview_chapter_draft(
                    &snapshot,
                    wrapper,
                    seed.as_ref(),
                    &focus,
                    limits,
                    token,
                ) && !token.is_cancelled()
                {
                    let _ = send.send(checkpoint::Reference {
                        page: page.physical_page,
                        digest: page.sha256,
                        total_ms: page.total_ms,
                    });
                }
            };
            if app.parallel_checkpoint_warmup {
                std::thread::scope(|scope| {
                    scope.spawn(reference);
                    pool.prepare(
                        &app.runner,
                        preparation,
                        receive,
                        app.preview_limits,
                        Some(token),
                    );
                });
            } else {
                reference();
                pool.prepare(
                    &app.runner,
                    preparation,
                    receive,
                    app.preview_limits,
                    Some(token),
                );
            }
            app.hosted_drafts.lock().ok()?.warming = None;
            crate::timing::elapsed("checkpoint.prewarm", started);
            Some(!token.is_cancelled() && pool.contains(&key))
        })
        .await
        .ok()
        .flatten()
        .unwrap_or_default()
    }

    async fn draft_with_format(
        &self,
        project: String,
        snapshot: Snapshot,
        focus: Option<Anchor>,
        rgb: bool,
    ) -> Option<HostedFrame> {
        let app = self.0.upgrade()?;
        #[cfg(feature = "texyon-preview")]
        if rgb
            && let Some(focus) = &focus
            && let Some(page) = fast_draft(
                app.clone(),
                project.clone(),
                snapshot.clone(),
                focus.clone(),
                true,
            )
            .await
        {
            return Some(page);
        }
        render(app, move |app, token| {
            let manifest = scoped_manifest(app, &project, snapshot.manifest())?;
            let page = if let Some(focus) = &focus {
                replay(
                    app,
                    &project,
                    &manifest,
                    focus,
                    snapshot.file(&focus.path)?,
                    token,
                    rgb,
                )?
            } else {
                title(app, &project, &manifest, &snapshot, token)?.into()
            };
            snapshot.check_current_source().ok()?;
            Some(page)
        })
        .await
    }
}

#[cfg(feature = "texyon-preview")]
async fn fast_draft(
    app: AppState,
    project: String,
    snapshot: Snapshot,
    focus: Anchor,
    publish: bool,
) -> Option<HostedFrame> {
    let permit = app.fast_previews.as_ref()?.admit().await?;
    let on_drop = CancelOnDrop(Cancellation::default());
    let token = on_drop.0.clone();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        token.check().ok()?;
        if snapshot.manifest().profile_sha256 != app.runner.profile().digest() {
            return None;
        }
        // Unsaved text can produce an in-memory draft before a revision exists.
        // Saved sources can still reuse the currently verified revision.
        let publish = publish
            && (snapshot.has_local_overlay()
                || scoped_manifest(&app, &project, snapshot.manifest()).is_some());
        let page = app
            .fast_previews
            .as_ref()?
            .view(&app, &project, &snapshot, &focus, &token, publish)?;
        snapshot.check_current_source().ok()?;
        token.check().ok()?;
        Some(page)
    })
    .await
    .ok()?
}

async fn render<T: Send + 'static>(
    app: Arc<App>,
    draft: impl FnOnce(&AppState, &Cancellation) -> Option<T> + Send + 'static,
) -> Option<T> {
    app.checkpoints.as_ref()?;
    let permit = match app.previews.clone().try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => {
            let restoring = app
                .hosted_drafts
                .lock()
                .ok()?
                .active
                .as_ref()
                .is_some_and(Cancellation::is_cancelled);
            if !restoring {
                return None;
            }
            // A superseded draft still owns its worker until it confirms rollback.
            tokio::time::timeout(
                Duration::from_millis(250),
                app.previews.clone().acquire_owned(),
            )
            .await
            .ok()?
            .ok()?
        }
    };
    let token = CancelOnDrop(Cancellation::default());
    let worker_token = token.0.clone();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        {
            let mut state = app.hosted_drafts.lock().ok()?;
            if state.stopped || worker_token.is_cancelled() {
                return None;
            }
            state.active = Some(worker_token.clone());
        }
        let page = draft(&app, &worker_token);
        app.hosted_drafts.lock().ok()?.active = None;
        worker_token.check().ok()?;
        page
    })
    .await
    .ok()?
}

fn scoped_manifest(app: &App, project: &str, local: &SnapshotManifest) -> Option<SnapshotManifest> {
    let manifest = remote_manifest(app, project, local)?;
    if app
        .store
        .verified_head(project, manifest.snapshot_sha256)
        .ok()?
        .is_some()
    {
        return None;
    }
    Some(manifest)
}

fn remote_manifest(app: &App, project: &str, local: &SnapshotManifest) -> Option<SnapshotManifest> {
    let profile = app.runner.profile();
    if local.profile_sha256 != profile.digest() {
        return None;
    }
    SnapshotManifest::remote(
        project_scope(project),
        local.root.clone(),
        local.entries.clone(),
        profile,
    )
    .ok()
}

fn replay(
    app: &App,
    project: &str,
    manifest: &SnapshotManifest,
    focus: &Anchor,
    source: &[u8],
    token: &Cancellation,
    rgb: bool,
) -> Option<HostedFrame> {
    let pool = app.checkpoints.as_ref()?;
    if !pool.warm_for(project, &focus.path) || !chapter::single_chapter(source) {
        return None;
    }
    let (revision, _) = app.store.head_identity(project).ok()??;
    let seed = preview_feedback(app, project, revision.checked_add(1)?, manifest).ok()?;
    let page = pool.view_with_format(
        project,
        manifest,
        source,
        checkpoint::Focus::Chapter(focus),
        seed.as_ref().map(|(_, seed)| seed),
        token,
        rgb,
    )?;
    let (image, local_page) = match page {
        checkpoint::View::Png(page) => (HostedImage::Png(page.png), page.physical_page),
        checkpoint::View::Rgb(page) => (
            HostedImage::Rgb {
                pixels: page.pixels,
                width: page.width,
                height: page.height,
            },
            page.page,
        ),
    };
    Some(HostedFrame {
        image,
        local_page,
        chapter: true,
        checkpoint: true,
    })
}

fn title(
    app: &AppState,
    project: &str,
    manifest: &SnapshotManifest,
    snapshot: &Snapshot,
    token: &Cancellation,
) -> Option<HostedDraft> {
    let draft = chapter::title_draft(snapshot)?;
    let page = title_page(app, project, snapshot, manifest, draft, token).ok()?;
    Some(HostedDraft {
        png: page.png,
        local_page: page.physical_page,
        chapter: false,
        checkpoint: page.checkpoint,
    })
}

pub(super) fn title_page(
    app: &AppState,
    project: &str,
    snapshot: &Snapshot,
    manifest: &SnapshotManifest,
    draft: chapter::TitleDraft,
    token: &Cancellation,
) -> Result<RenderedPage, BuildError> {
    let focus = Anchor {
        path: draft.path,
        line: 1,
        column: 1,
    };
    let source = snapshot.file(&focus.path).expect("validated title source");
    if let Some(pool) = &app.checkpoints
        && let Some(page) = pool.view(
            project,
            manifest,
            source,
            checkpoint::Focus::Title(&focus),
            None,
            token,
        )
    {
        return Ok(page);
    }
    let render = |wrapper| {
        app.runner
            .preview_title_draft(snapshot, wrapper, app.preview_limits, token)
    };
    let fast = draft
        .fast_wrapper
        .and_then(|wrapper| render(wrapper.clone()).ok().map(|page| (wrapper, page)));
    let (wrapper, page) = if let Some(result) = fast {
        result
    } else {
        token.check()?;
        let page = render(draft.wrapper.clone())?;
        (draft.wrapper, page)
    };
    if !token.is_cancelled()
        && let Some(pool) = &app.checkpoints
        && let Some(key) =
            checkpoint::Key::title(project, manifest, source, &focus.path, draft.prefix_bytes)
        && let Some(permit) = pool.admit(&key)
    {
        let reference = prepare_checkpoint(
            app,
            checkpoint::Preparation {
                key,
                snapshot: snapshot.clone(),
                wrapper,
                focus,
                feedback: None,
            },
            permit,
        );
        let _ = reference.send(checkpoint::Reference {
            page: page.physical_page,
            digest: page.sha256,
            total_ms: page.total_ms,
        });
    }
    Ok(page)
}

/// A provisional request is held in memory and never changes the project head.
pub(super) async fn request(
    State(app): State<AppState>,
    headers: HeaderMap,
    body: Body,
) -> ApiResult<Response> {
    let project = project(&headers)?;
    if app.checkpoints.is_none() {
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    let _admission = app
        .uploads
        .try_acquire()
        .map_err(|_| ApiError::busy("draft admission is full"))?;
    let bytes = tokio::time::timeout(Duration::from_secs(5), to_bytes(body, DRAFT_REQUEST_BYTES))
        .await
        .map_err(|_| ApiError::bad("draft request timed out"))?
        .map_err(|_| {
            ApiError(
                StatusCode::PAYLOAD_TOO_LARGE,
                "draft request exceeds byte limit".into(),
            )
        })?;
    let page = render(app.clone(), move |app, token| {
        remote_draft(app, &project, &bytes, token)
    })
    .await;
    Ok(match page {
        Some(page) => (
            [
                (header::CONTENT_TYPE, "image/png".to_owned()),
                (
                    header::HeaderName::from_static("x-hlatex-draft-page"),
                    page.local_page.to_string(),
                ),
                (
                    header::HeaderName::from_static("x-hlatex-draft-chapter"),
                    page.chapter.to_string(),
                ),
                (
                    header::HeaderName::from_static("x-hlatex-draft-checkpoint"),
                    page.checkpoint.to_string(),
                ),
            ],
            page.png,
        )
            .into_response(),
        None => StatusCode::NO_CONTENT.into_response(),
    })
}

fn remote_draft(
    app: &AppState,
    project: &str,
    bytes: &Bytes,
    token: &Cancellation,
) -> Option<HostedDraft> {
    let (length, rest) = bytes.split_at_checked(4)?;
    let size = u32::from_be_bytes(length.try_into().ok()?) as usize;
    let (metadata, mut payload) = rest.split_at_checked(size)?;
    let request: DraftRequest<'_> = serde_json::from_slice(metadata).ok()?;
    let manifest = scoped_manifest(app, project, &request.manifest)?;
    if let Some(focus) = &request.focus {
        if focus.line == 0 || focus.column == 0 || !portable_relative(&focus.path) {
            return None;
        }
        let entry = manifest
            .entries
            .iter()
            .find(|entry| entry.path == focus.path)?;
        if let EntryContent::File { bytes, sha256 } = entry.content
            && payload.len() as u64 == bytes
            && Sha256Digest::of(payload) == sha256
        {
            return replay(app, project, &manifest, focus, payload, token, false)?.png();
        }
        return None;
    }
    let mut blobs = HashMap::new();
    for entry in &manifest.entries {
        if let EntryContent::File { bytes, sha256 } = entry.content {
            let (contents, remaining) = payload.split_at_checked(usize::try_from(bytes).ok()?)?;
            if blobs
                .insert(sha256, contents)
                .is_some_and(|previous| previous != contents)
            {
                return None;
            }
            payload = remaining;
        }
    }
    if !payload.is_empty() {
        return None;
    }
    let snapshot = Snapshot::from_manifest(manifest.clone(), app.runner.profile(), |digest, _| {
        blobs
            .get(&digest)
            .map(|bytes| bytes.to_vec())
            .ok_or_else(|| {
                BuildError::new(
                    Stage::Snapshot,
                    ErrorCode::StorageError,
                    "draft blob is missing",
                )
            })
    })
    .ok()?;
    title(app, project, &manifest, &snapshot, token)
}

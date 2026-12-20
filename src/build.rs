//! Bounded LaTeX convergence and verified PDF export.

use std::collections::HashSet;
use std::os::fd::OwnedFd;
use std::path::Path;
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use rustix::io::Errno;
use rustix::pipe::{PipeFlags, pipe_with};
use serde::{Deserialize, Serialize};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::export;
use crate::model::{BuildError, ErrorCode, IdentityHash, Location, Sha256Digest, Stage};
use crate::profile::{LIMITS, verification_timeout};
use crate::runner::{
    Anchor, Artifact, Cancellation, Dependency, Feedback, FirstPass, Helper, Page, PageMapping,
    PdfInspection, PdfObserver, PredictedRaster, RenderedPage, Runner, STREAMED_ROOT_AUX_BYTES,
    TexInput, TexObservers, TexRender,
};
use crate::snapshot::{EntryContent, Snapshot, SnapshotManifest};

const MAX_PASSES: u32 = 6;
const MAX_HELPER_LAUNCHES: u32 = 8;
const SPECULATIVE_PDF_BYTES: usize = 16 * 1024 * 1024;
const EARLY_INSPECTION_PDF_BYTES: usize = 1024 * 1024;
const REPLAY_FEEDBACK_BYTES: usize = 1024 * 1024;
const REPLAY_PASSES: usize = 4;
const EARLY_INSPECTION_WRITE_TIME: Duration = Duration::from_millis(25);
const PARALLEL_PASS_TRIAL: Duration = Duration::from_secs(2);
const PREDICTED_PAGE_GRACE: Duration = Duration::from_millis(250);

#[derive(Debug, Serialize, Deserialize)]
pub struct VerifiedManifest {
    pub schema_version: u32,
    pub snapshot_sha256: Sha256Digest,
    pub tree_sha256: Sha256Digest,
    pub project_scope: Sha256Digest,
    pub build_key: Sha256Digest,
    pub profile_sha256: Sha256Digest,
    pub image: String,
    pub pdf_sha256: Sha256Digest,
    pub pdf_bytes: usize,
    pub synctex_sha256: Sha256Digest,
    pub pages: Vec<Page>,
    pub passes: Vec<PassTrace>,
    pub dependencies: Vec<Dependency>,
    pub feedback: Vec<FeedbackRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<BuildWarning>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct BuildWarning {
    pub message: String,
    pub location: Option<Location>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct FeedbackRecord {
    pub path: String,
    pub sha256: Sha256Digest,
    pub bytes: usize,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PassTrace {
    pub number: u32,
    pub elapsed_ms: u64,
    pub helper: Option<Helper>,
    #[serde(default)]
    pub helpers: Vec<Helper>,
    pub feedback_sha256: Sha256Digest,
    pub rerun: bool,
}

pub(crate) struct Candidate {
    pub(crate) manifest: VerifiedManifest,
    pub(crate) pdf: Artifact,
    pub(crate) synctex: Artifact,
    pub(crate) feedback: Feedback,
    pub(crate) verified_page: Option<RenderedPage>,
}

#[derive(Default)]
pub(crate) struct BuildPreview<'a> {
    pub(crate) first: Option<(&'a str, Option<&'a Anchor>)>,
    pub(crate) verified: Option<(&'a str, Option<&'a Anchor>)>,
    pub(crate) opening: Option<FirstPass>,
    pub(crate) second: Option<PredictedPass>,
    pub(crate) prestart_aux: bool,
    pub(crate) prior_bibliography: Option<&'a [u8]>,
    pub(crate) inspect_in_pass: bool,
    pub(crate) prefer_verified_raster: bool,
    pub(crate) inspection_slot: Option<&'a Arc<Semaphore>>,
    pub(crate) helper_slot: Option<&'a Arc<Semaphore>>,
}

#[derive(Default)]
pub(crate) struct CleanReplayCache {
    active: Mutex<()>,
    plan: Mutex<Option<CleanReplay>>,
}

#[derive(Clone)]
struct CleanReplay {
    key: Sha256Digest,
    passes: Vec<Feedback>,
    bytes: usize,
    biber: bool,
}

impl CleanReplay {
    fn key(manifest: &SnapshotManifest) -> Sha256Digest {
        let mut key = IdentityHash::new(b"hlatex/clean-replay/v1");
        key.field(manifest.project_scope.bytes());
        key.field(manifest.profile_sha256.bytes());
        key.field(manifest.root.as_bytes());
        for entry in &manifest.entries {
            key.field(entry.path.as_bytes());
            match entry.content {
                EntryContent::Directory => key.field(b"directory"),
                EntryContent::File { .. } if entry.path.ends_with(".tex") => key.field(b"tex"),
                EntryContent::File { sha256, .. } => key.field(sha256.bytes()),
            }
        }
        key.finish()
    }

    fn remember(&mut self, seed: &Feedback) -> bool {
        self.bytes += seed
            .files()
            .map(|(path, bytes)| path.len() + bytes.len())
            .sum::<usize>();
        if self.passes.len() == REPLAY_PASSES || self.bytes > REPLAY_FEEDBACK_BYTES {
            return false;
        }
        self.passes.push(seed.clone());
        true
    }
}

pub(crate) struct PredictedPass {
    pub(crate) seed: Feedback,
    pub(crate) permit: OwnedSemaphorePermit,
    pub(crate) raster: PredictedRaster,
}

struct FirstPreview<F> {
    publish: Option<F>,
    pending: Option<(Artifact, Artifact, Instant)>,
    raster: Option<(Sha256Digest, Sha256Digest, RenderedPage)>,
    guessed_page: bool,
}

impl<F: FnOnce(&Artifact, &Artifact, Option<RenderedPage>)> FirstPreview<F> {
    fn capture(
        &mut self,
        pdf: &Artifact,
        map: &Artifact,
        page: Option<RenderedPage>,
        defer: bool,
        guessed_page: bool,
    ) {
        self.raster = page.map(|page| (pdf.sha256, map.sha256, page));
        self.guessed_page = guessed_page;
        if defer {
            self.pending = Some((
                pdf.clone(),
                map.clone(),
                Instant::now() + PREDICTED_PAGE_GRACE,
            ));
        } else {
            self.send(pdf, map);
        }
    }

    fn send(&mut self, pdf: &Artifact, map: &Artifact) {
        if let Some(publish) = self.publish.take() {
            publish(
                pdf,
                map,
                self.raster
                    .as_ref()
                    .filter(|_| !self.guessed_page)
                    .map(|(_, _, page)| page.clone()),
            );
        }
    }

    fn flush(&mut self) {
        if let Some((pdf, map, _)) = self.pending.take() {
            self.send(&pdf, &map);
        }
    }

    fn flush_if_due(&mut self, cancellation: &Cancellation) {
        if self
            .pending
            .as_ref()
            .is_some_and(|(_, _, deadline)| Instant::now() >= *deadline)
            && !cancellation.is_cancelled()
        {
            self.flush();
        }
    }
}

type ReplayPass = (
    Sha256Digest,
    ParallelJob<(crate::runner::TexPass, Duration)>,
);

struct ParallelJob<T> {
    outcome: mpsc::Receiver<Result<T, BuildError>>,
    worker: Option<JoinHandle<()>>,
    token: Cancellation,
}

impl<T: Send + 'static> ParallelJob<T> {
    fn start(
        cancellation: &Cancellation,
        permit: OwnedSemaphorePermit,
        run: impl FnOnce(&Cancellation) -> Result<T, BuildError> + Send + 'static,
    ) -> Option<Self> {
        let token = cancellation.for_parallel_job();
        let worker_token = token.clone();
        let (send, outcome) = mpsc::channel();
        let worker = thread::Builder::new()
            .spawn(move || {
                let _permit = permit;
                let _ = send.send(run(&worker_token));
            })
            .ok()?;
        Some(Self {
            outcome,
            worker: Some(worker),
            token,
        })
    }

    fn receive(
        &self,
        cancellation: &Cancellation,
        waiting: impl FnMut(),
    ) -> Result<Option<T>, BuildError> {
        match self.wait(cancellation, waiting) {
            Ok(result) => Ok(Some(result)),
            Err(error) if error.code == ErrorCode::CleanupFailed || cancellation.is_cancelled() => {
                Err(error)
            }
            Err(_) => Ok(None),
        }
    }

    fn wait(
        &self,
        cancellation: &Cancellation,
        mut waiting: impl FnMut(),
    ) -> Result<T, BuildError> {
        loop {
            cancellation.check()?;
            match self.outcome.recv_timeout(Duration::from_millis(10)) {
                Ok(result) => return result,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(BuildError::new(
                        Stage::Build,
                        ErrorCode::SandboxFailed,
                        "parallel sandbox worker stopped unexpectedly",
                    ));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => waiting(),
            }
        }
    }

    fn discard(&mut self) -> Result<(), BuildError> {
        self.stop();
        if let Ok(Err(error)) = self.outcome.try_recv()
            && error.code == ErrorCode::CleanupFailed
        {
            return Err(error);
        }
        Ok(())
    }
}

impl<T> ParallelJob<T> {
    fn stop(&mut self) {
        if let Some(worker) = self.worker.take() {
            if !worker.is_finished() {
                self.token.cancel();
            }
            let _ = worker.join();
        }
    }
}

impl<T> Drop for ParallelJob<T> {
    fn drop(&mut self) {
        self.stop();
    }
}

struct PendingInspection {
    input: Arc<Mutex<InspectionInput>>,
    can_render: bool,
    job: ParallelJob<PdfInspection>,
}

struct InspectionInput {
    pdf: Option<Sha256Digest>,
    pipe: Option<OwnedFd>,
    deadline: Instant,
    token: Cancellation,
}

impl PendingInspection {
    fn start(
        runner: &Runner,
        focus: Option<(&str, &Anchor)>,
        deadline: Instant,
        cancellation: &Cancellation,
        permit: OwnedSemaphorePermit,
    ) -> Option<Self> {
        let (reader, writer) = pipe_with(PipeFlags::CLOEXEC).ok()?;
        fcntl_setfl(&writer, fcntl_getfl(&writer).ok()? | OFlags::NONBLOCK).ok()?;
        let runner = runner.clone();
        let can_render = focus.is_some();
        let focus = focus.map(|(argument, focus)| (argument.to_owned(), focus.clone()));
        let job = ParallelJob::start(cancellation, permit, move |token| {
            runner.inspect_waiting_for_artifacts(
                reader,
                focus
                    .as_ref()
                    .map(|(argument, focus)| (argument.as_str(), focus)),
                deadline,
                token,
            )
        })?;
        Some(Self {
            input: Arc::new(Mutex::new(InspectionInput {
                pdf: None,
                pipe: Some(writer),
                deadline,
                token: job.token.clone(),
            })),
            can_render,
            job,
        })
    }

    fn reuse(
        &self,
        pdf: &Artifact,
        render: Option<(&Artifact, Option<usize>)>,
        cancellation: &Cancellation,
        waiting: impl FnMut(),
    ) -> Result<Option<PdfInspection>, BuildError> {
        if render.is_some() && !self.can_render {
            return Ok(None);
        }
        let started = Instant::now();
        {
            let Ok(mut input) = self.input.lock() else {
                return Ok(None);
            };
            let deadline = input.deadline;
            if input.pdf.is_none() {
                input.send_pdf(pdf.bytes(), pdf.sha256, deadline, cancellation)?;
            }
            if input.pdf != Some(pdf.sha256) {
                return Ok(None);
            }
            if let Some((map, page)) = render {
                let header = format!("{}\n", page.unwrap_or(0));
                if !input.send(&[header.as_bytes(), map.bytes()], deadline, cancellation)? {
                    return Ok(None);
                }
            }
            // EOF tells the inspector there is no more input. With no map,
            // it returns just the geometry and skips rasterization.
            input.pipe.take();
        }
        let result = self.job.receive(cancellation, waiting)?.filter(|result| {
            render.is_none_or(|(_, page)| {
                result.raster.is_some() || page.is_some() && result.matched_page == page
            })
        });
        if result.is_some() {
            crate::timing::elapsed("sandbox.reuse_inspection", started);
        }
        Ok(result)
    }
}

impl InspectionInput {
    fn send_early(
        &mut self,
        bytes: &[u8],
        digest: Sha256Digest,
        cancellation: &Cancellation,
    ) -> Result<(), BuildError> {
        if self.pdf.is_none() {
            let deadline = self
                .deadline
                .min(Instant::now() + EARLY_INSPECTION_WRITE_TIME);
            self.send_pdf(bytes, digest, deadline, cancellation)?;
        }
        Ok(())
    }

    fn send_pdf(
        &mut self,
        bytes: &[u8],
        digest: Sha256Digest,
        deadline: Instant,
        cancellation: &Cancellation,
    ) -> Result<(), BuildError> {
        let header = format!("{}\n", bytes.len());
        if (1..=SPECULATIVE_PDF_BYTES).contains(&bytes.len())
            && self.send(&[header.as_bytes(), bytes], deadline, cancellation)?
        {
            self.pdf = Some(digest);
        }
        Ok(())
    }

    fn send(
        &mut self,
        parts: &[&[u8]],
        deadline: Instant,
        cancellation: &Cancellation,
    ) -> Result<bool, BuildError> {
        let Some(input) = self.pipe.take() else {
            return Ok(false);
        };
        for &part in parts {
            let mut bytes = part;
            while !bytes.is_empty() {
                cancellation.check()?;
                if Instant::now() >= deadline {
                    self.token.cancel();
                    return Ok(false);
                }
                match rustix::io::write(&input, bytes) {
                    Ok(n) if n != 0 => bytes = &bytes[n..],
                    Err(Errno::INTR) => {}
                    Err(Errno::AGAIN) => {
                        let timeout = Timespec {
                            tv_sec: 0,
                            tv_nsec: 5_000_000,
                        };
                        match poll(&mut [PollFd::new(&input, PollFlags::OUT)], Some(&timeout)) {
                            Ok(_) | Err(Errno::INTR) => {}
                            Err(_) => {
                                self.token.cancel();
                                return Ok(false);
                            }
                        }
                    }
                    _ => {
                        self.token.cancel();
                        return Ok(false);
                    }
                }
            }
        }
        self.pipe = Some(input);
        Ok(true)
    }
}

/// Run a clean build and publish only a converged, inspected PDF.
pub fn build(
    runner: &Runner,
    snapshot: &Snapshot,
    output: &Path,
    state: Option<&Path>,
    replace: bool,
    cancellation: &Cancellation,
) -> Result<VerifiedManifest, BuildError> {
    let destination = export::Destination::prepare(snapshot, output, state, replace)?;
    let result = converge(runner, snapshot, cancellation)?;
    cancellation.check()?;
    destination.publish(snapshot, result, cancellation)
}

pub(crate) fn exact_key(snapshot: &Snapshot) -> Sha256Digest {
    let mut hash = IdentityHash::new(b"hlatex/clean-verification/v2");
    hash.field(snapshot.manifest().snapshot_sha256.bytes());
    hash.field(env!("CARGO_PKG_VERSION").as_bytes());
    hash.field(include_bytes!("build.rs"));
    hash.field(include_bytes!("runner/capture.sh"));
    hash.field(include_bytes!("runner/emit.pl"));
    hash.field(include_bytes!("runner/mod.rs"));
    hash.field(include_bytes!("runner/feedback.rs"));
    hash.finish()
}

pub(crate) fn converge(
    runner: &Runner,
    snapshot: &Snapshot,
    cancellation: &Cancellation,
) -> Result<Candidate, BuildError> {
    converge_observed(
        runner,
        snapshot,
        cancellation,
        BuildPreview::default(),
        |_, _, _| {},
    )
}

pub(crate) fn converge_observed(
    runner: &Runner,
    snapshot: &Snapshot,
    cancellation: &Cancellation,
    preview: BuildPreview<'_>,
    first_pass: impl FnOnce(&Artifact, &Artifact, Option<RenderedPage>),
) -> Result<Candidate, BuildError> {
    let mut first_preview = FirstPreview {
        publish: Some(first_pass),
        pending: None,
        raster: None,
        guessed_page: false,
    };
    let result = converge_with_preview(runner, snapshot, cancellation, preview, &mut first_preview);
    if !cancellation.is_cancelled()
        && !result
            .as_ref()
            .is_ok_and(|candidate| candidate.verified_page.is_some())
    {
        first_preview.flush();
    }
    result
}

fn converge_with_preview(
    runner: &Runner,
    snapshot: &Snapshot,
    cancellation: &Cancellation,
    preview: BuildPreview<'_>,
    first_preview: &mut FirstPreview<impl FnOnce(&Artifact, &Artifact, Option<RenderedPage>)>,
) -> Result<Candidate, BuildError> {
    let limits = LIMITS.verification;
    let deadline = Instant::now() + verification_timeout(runner.profile().id());
    let job_deadline = || deadline.min(Instant::now() + Duration::from_millis(limits.wall_ms));
    let stem = snapshot
        .manifest()
        .root
        .strip_suffix(".tex")
        .expect("validated root");
    let mut state = Feedback::default();
    let mut previous_helpers = [None; 3];
    let mut helper_outputs = [None; 3];
    let mut helper_launches = 0;
    let mut previous = state.digest(None);
    let mut seen = HashSet::from([previous]);
    let mut trace = Vec::new();
    let mut dependencies = Vec::new();
    let mut known = HashSet::new();
    let mut opening_pass = preview.opening;
    let staged = Arc::new(
        runner
            .stage_source_for_build(snapshot, cancellation, preview.verified.is_some())
            .map_err(|mut error| {
                error.pass = Some(1);
                error
            })?,
    );
    let extra_raster_cpu_available =
        std::thread::available_parallelism().is_ok_and(|cpus| cpus.get() >= 8);
    let inspect_in_pass = preview.inspect_in_pass && preview.verified.is_some();
    let trial_deadline = || job_deadline().min(Instant::now() + PARALLEL_PASS_TRIAL);
    let predict_pass = |seed: Feedback,
                        root_aux: Option<OwnedFd>,
                        permit: OwnedSemaphorePermit,
                        render: Option<(String, PredictedRaster)>,
                        inspection: Option<Arc<Mutex<InspectionInput>>>,
                        deadline: Instant,
                        inline_inspection: bool| {
        let staged = staged.clone();
        let runner = runner.clone();
        // The global inspection permit admits at most one pass with a parallel raster.
        let extra_raster_cpu = extra_raster_cpu_available
            && render
                .as_ref()
                .is_some_and(|(_, raster)| *raster != PredictedRaster::PageIndex);
        let mut limits = limits;
        if extra_raster_cpu {
            limits.cpus += 1;
        }
        ParallelJob::start(cancellation, permit, move |token| {
            let started = Instant::now();
            let render = render.as_ref().map(|(anchor, raster)| {
                // A bounded raster can send the PDF while rendering under the
                // existing CPU budget, letting independent inspection start.
                if inline_inspection {
                    TexRender::Inspect(anchor, *raster)
                } else if extra_raster_cpu
                    || matches!(
                        raster,
                        PredictedRaster::Bounded | PredictedRaster::PageIndex
                    )
                {
                    TexRender::PredictedPage(anchor, *raster)
                } else {
                    TexRender::WithArtifacts(anchor)
                }
            });
            let mut observe_pdf = |bytes: &[u8], digest| {
                if let Some(inspection) = &inspection
                    && let Ok(mut input) = inspection.lock()
                {
                    let started = Instant::now();
                    let _ = input.send_early(bytes, digest, token);
                    if input.pdf.is_some() {
                        crate::timing::elapsed("sandbox.feed_predicted_pdf", started);
                    }
                }
            };
            let turn = runner.tex_staged_observed(
                &staged,
                Some(root_aux.map_or(TexInput::Feedback(&seed), TexInput::RootAux)),
                limits,
                deadline,
                token,
                (
                    render,
                    TexObservers {
                        pdf: inspection
                            .is_some()
                            .then_some(&mut observe_pdf as PdfObserver<'_>),
                        ..Default::default()
                    },
                ),
            )?;
            Ok((turn, started.elapsed()))
        })
    };
    let replay_lease = (runner.profile().expanded()
        && preview.verified.is_some()
        && preview.helper_slot.is_some()
        && preview.second.is_none()
        && snapshot.manifest().source_bytes <= 64 * 1024 * 1024
        && std::thread::available_parallelism().is_ok_and(|cpus| cpus.get() >= 12))
    .then(|| runner.clean_replay.active.try_lock().ok())
    .flatten();
    let replay_key = replay_lease
        .as_ref()
        .map(|_| CleanReplay::key(snapshot.manifest()));
    let mut recorded = replay_key.map(|key| CleanReplay {
        key,
        passes: Vec::new(),
        bytes: 0,
        biber: false,
    });
    let mut replay = recorded.as_ref().and_then(|record| {
        runner.clean_replay.plan.lock().ok().and_then(|cached| {
            cached
                .as_ref()
                .filter(|plan| plan.key == record.key)
                .cloned()
        })
    });
    let mut replay_passes: Vec<Option<ReplayPass>> = Vec::new();
    let start_pdf_inspection = || {
        preview.verified?;
        let permit = preview.inspection_slot?.clone().try_acquire_owned().ok()?;
        // The predicted pass renders from its own SyncTeX map. A separate
        // sandbox checks the geometry of the exact PDF accepted by convergence.
        PendingInspection::start(runner, None, job_deadline(), cancellation, permit)
    };
    let start_focused_inspection = || {
        let (argument, Some(focus)) = preview.verified? else {
            return None;
        };
        let permit = preview.inspection_slot?.clone().try_acquire_owned().ok()?;
        PendingInspection::start(
            runner,
            Some((argument, focus)),
            job_deadline(),
            cancellation,
            permit,
        )
    };
    let mut pending_inspection = preview
        .second
        .as_ref()
        .filter(|_| !inspect_in_pass)
        .and_then(|_| start_pdf_inspection());
    let inspect_prediction = inspect_in_pass && preview.second.is_some();
    let prediction_raster = preview.second.as_ref().map(|pass| pass.raster);
    let inspect_first_pdf = preview
        .second
        .as_ref()
        .is_some_and(|pass| pass.raster == PredictedRaster::FirstPage);
    // A stable one-page document can reuse the provisional raster if the final
    // SyncTeX map selects the same page.
    let confirm_first_raster =
        inspect_first_pdf && preview.first.is_some() && pending_inspection.is_some();
    let bounded_first_raster =
        prediction_raster == Some(PredictedRaster::Bounded) && pending_inspection.is_some();
    let mut predicted = preview.second.and_then(
        |PredictedPass {
             seed,
             permit,
             raster,
         }| {
            let expected = seed.digest(None);
            let render = preview
                .verified
                .filter(|_| inspect_in_pass || pending_inspection.is_some());
            predict_pass(
                seed,
                None,
                permit,
                render.map(|(argument, _)| {
                    let raster = if confirm_first_raster {
                        PredictedRaster::PageIndex
                    } else {
                        raster
                    };
                    (argument.to_owned(), raster)
                }),
                pending_inspection
                    .as_ref()
                    .filter(|_| raster != PredictedRaster::FirstPage)
                    .map(|pending| pending.input.clone()),
                trial_deadline(),
                inspect_in_pass,
            )
            .map(|job| (expected, job))
        },
    );
    // Let quick verification supply the first visible frame. A one-page
    // document still renders in the first pass, which supplies the shared raster.
    let defer_first_preview = preview.prefer_verified_raster
        && (bounded_first_raster || confirm_first_raster || inspect_prediction)
        && preview.first.is_some_and(|(_, focus)| focus.is_some())
        && predicted.is_some()
        && opening_pass.is_none();
    let defer_first_raster = defer_first_preview && (bounded_first_raster || inspect_prediction);
    // The predicted pass already maps the final anchor. Rasterize page one
    // directly and withhold these pixels until that mapping is confirmed.
    let guess_first_page = defer_first_preview && confirm_first_raster;
    for pass in 1..=MAX_PASSES {
        cancellation.check()?;
        let started = Instant::now();
        if recorded
            .as_mut()
            .is_some_and(|history| !history.remember(&state))
        {
            recorded = None;
        }
        let replay_turn = if let Some((expected, mut job)) = replay_passes
            .get_mut(pass as usize - 1)
            .and_then(Option::take)
        {
            // Every worker compiled the current snapshot. Its result is usable
            // only when the ordinary verifier reaches the same input state.
            if expected == state.digest(None) {
                let result =
                    job.receive(cancellation, || first_preview.flush_if_due(cancellation))?;
                if result.is_some() {
                    crate::timing::elapsed("sandbox.replay_tex_hit", started);
                }
                result
            } else {
                job.token.cancel();
                for (_, remaining) in replay_passes.iter().flatten() {
                    remaining.token.cancel();
                }
                job.discard()?;
                for (_, mut unused) in replay_passes.drain(..).flatten() {
                    unused.discard()?;
                }
                crate::timing::milliseconds("sandbox.replay_tex_miss", 0.0);
                None
            }
        } else {
            None
        };
        let render = preview.first.filter(|_| pass == 1 && !defer_first_raster);
        let mut rejected_pass = None;
        let predicted_turn = if replay_turn.is_some() {
            replay_turn
        } else if pass > 1
            && let Some((expected, job)) = predicted.take()
        {
            // Both the previous revision's seed and a pre-Biber seed must match
            // the actual inputs from this clean verification.
            if expected == previous {
                let result =
                    job.receive(cancellation, || first_preview.flush_if_due(cancellation))?;
                if result.is_some() {
                    crate::timing::elapsed(
                        if pass == 2 && prediction_raster.is_none() {
                            "sandbox.reuse_feedback_pass"
                        } else if pass == 2 {
                            "sandbox.reuse_second_pass"
                        } else {
                            "sandbox.reuse_post_biber_pass"
                        },
                        started,
                    );
                } else {
                    first_preview.flush();
                }
                result
            } else {
                job.token.cancel();
                first_preview.flush();
                rejected_pass = Some(job);
                crate::timing::elapsed(
                    if pass == 2 {
                        "sandbox.discard_second_pass"
                    } else {
                        "sandbox.discard_post_biber_pass"
                    },
                    started,
                );
                None
            }
        } else {
            None
        };
        let used_prediction = predicted_turn.is_some();
        let correction = if pass == 2
            && (inspect_in_pass || pending_inspection.is_some())
            && let Some((argument, _)) = preview.verified
            && let Some(raster) = prediction_raster
        {
            if rejected_pass.is_some() && inspect_in_pass {
                // Reap the cancelled prediction after the corrected pass has
                // started. Each pass has its own sandbox and output directory.
                Some((argument, raster))
            } else if let Some(mut rejected) = rejected_pass.take() {
                if let Some(stale) = &pending_inspection {
                    stale.job.token.cancel();
                }
                rejected.discard()?;
                if let Some(mut stale) = pending_inspection.take() {
                    stale.job.discard()?;
                }
                pending_inspection = start_pdf_inspection();
                pending_inspection.as_ref().map(|_| (argument, raster))
            } else {
                None
            }
        } else {
            None
        };
        let (mut turn, earlier_elapsed) = match (opening_pass.take(), predicted_turn) {
            (Some(opening), _) => {
                cancellation.add_usage(opening.usage);
                crate::timing::milliseconds(
                    "sandbox.reused_first_pass",
                    opening.elapsed.as_secs_f64() * 1000.0,
                );
                (opening.turn, opening.elapsed)
            }
            (None, Some((turn, elapsed))) => (turn, elapsed.saturating_sub(started.elapsed())),
            (None, None) => {
                let observe_feedback = pass == 1
                    && prediction_raster.is_none()
                    && preview.prefer_verified_raster
                    && render.is_some_and(|(_, focus)| focus.is_some())
                    && snapshot.manifest().source_bytes <= 64 * 1024 * 1024
                    && preview
                        .helper_slot
                        .is_some_and(|slot| slot.available_permits() != 0)
                    && preview
                        .inspection_slot
                        .is_some_and(|slot| slot.available_permits() != 0);
                let mut early_pass = None;
                let start_feedback_pass = |seed, root_aux: Option<OwnedFd>| {
                    let permit = preview.helper_slot?.clone().try_acquire_owned().ok()?;
                    let (render, inspection) = if inspect_in_pass {
                        (
                            preview.verified.map(|(argument, _)| {
                                (argument.to_owned(), PredictedRaster::PageIndex)
                            }),
                            None,
                        )
                    } else {
                        (None, Some(start_focused_inspection()?))
                    };
                    // A worker waiting for the current auxiliary bytes needs
                    // the regular pass budget, including the wait for input.
                    let deadline = if root_aux.is_some() {
                        job_deadline()
                    } else {
                        trial_deadline()
                    };
                    let job = predict_pass(
                        seed,
                        root_aux,
                        permit,
                        render,
                        inspection.as_ref().map(|pending| pending.input.clone()),
                        deadline,
                        inspect_in_pass,
                    )?;
                    Some((job, inspection))
                };
                // Start the isolated second worker while the clean pass is
                // running. It still needs the actual auxiliary bytes to run TeX.
                let mut waiting_pass = if observe_feedback && preview.prestart_aux {
                    (|| {
                        let (reader, writer) = pipe_with(PipeFlags::CLOEXEC).ok()?;
                        fcntl_setfl(&writer, fcntl_getfl(&writer).ok()? | OFlags::NONBLOCK).ok()?;
                        let (job, inspection) =
                            start_feedback_pass(Feedback::default(), Some(reader))?;
                        Some((writer, job, inspection))
                    })()
                } else {
                    None
                };
                let mut start_from_feedback = |seed: &Feedback| {
                    let Some(aux) = seed.root_aux_without_helpers(stem) else {
                        return;
                    };
                    if waiting_pass.is_some() {
                        if (1..=STREAMED_ROOT_AUX_BYTES).contains(&aux.len())
                            && waiting_pass.as_ref().is_some_and(|(writer, _, _)| {
                                rustix::io::write(writer, aux).ok() == Some(aux.len())
                            })
                            && let Some((writer, job, inspection)) = waiting_pass.take()
                        {
                            drop(writer);
                            crate::timing::elapsed("sandbox.feed_prestarted_aux", started);
                            early_pass = Some((seed.digest(None), job, inspection));
                        }
                    } else if started.elapsed() <= PARALLEL_PASS_TRIAL / 2
                        && let Some((job, inspection)) = start_feedback_pass(seed.clone(), None)
                    {
                        early_pass = Some((seed.digest(None), job, inspection));
                    }
                };
                let inspecting = pending_inspection.as_ref().filter(|pending| {
                    pending.can_render
                        || correction.is_some()
                        || (pass == 1 && predicted.is_some() && inspect_first_pdf)
                });
                let inspect_early = inspecting.is_some();
                let mut observe_pdf = |bytes: &[u8], digest| {
                    if let Some(pending) = inspecting
                        && let Ok(mut input) = pending.input.lock()
                    {
                        let started = Instant::now();
                        let _ = input.send_early(bytes, digest, cancellation);
                        if input.pdf.is_some() {
                            crate::timing::elapsed(
                                if pending.can_render {
                                    "sandbox.feed_converging_pdf"
                                } else if correction.is_some() {
                                    "sandbox.feed_corrected_pdf"
                                } else {
                                    "sandbox.feed_first_pdf"
                                },
                                started,
                            );
                        }
                    }
                };
                let mut pass_limits = limits;
                let inline_render = (inspect_in_pass && pass > 1)
                    .then(|| {
                        correction.or_else(|| {
                            preview
                                .verified
                                .map(|(argument, _)| (argument, PredictedRaster::PageIndex))
                        })
                    })
                    .flatten();
                let render = if let Some((argument, raster)) = inline_render {
                    Some(TexRender::Inspect(argument, raster))
                } else if let Some((argument, raster)) = correction {
                    if extra_raster_cpu_available {
                        pass_limits.cpus += 1;
                    }
                    if extra_raster_cpu_available || raster == PredictedRaster::Bounded {
                        Some(TexRender::PredictedPage(argument, raster))
                    } else {
                        Some(TexRender::WithArtifacts(argument))
                    }
                } else {
                    render.map(|(argument, _)| {
                        if observe_feedback {
                            // Send verification artifacts while the draft renders.
                            TexRender::EarlyFeedback(argument)
                        } else if guess_first_page {
                            TexRender::PredictedPage("", PredictedRaster::Full)
                        } else if confirm_first_raster {
                            // Send the clean PDF while its shared raster renders.
                            let raster = if extra_raster_cpu_available {
                                pass_limits.cpus += 1;
                                PredictedRaster::FirstPage
                            } else {
                                PredictedRaster::Full
                            };
                            TexRender::PredictedPage(argument, raster)
                        } else if bounded_first_raster {
                            TexRender::PredictedPage(argument, PredictedRaster::Bounded)
                        } else {
                            TexRender::WithArtifacts(argument)
                        }
                    })
                };
                let turn = runner
                    .tex_staged_observed(
                        &staged,
                        Some(TexInput::Feedback(&state)),
                        pass_limits,
                        job_deadline(),
                        cancellation,
                        (
                            render,
                            TexObservers {
                                pdf: inspect_early.then_some(&mut observe_pdf as PdfObserver<'_>),
                                feedback: observe_feedback.then_some(&mut start_from_feedback),
                            },
                        ),
                    )
                    .map_err(|mut error| {
                        error.pass = Some(pass);
                        error
                    })?;
                if let Some((writer, mut unused, inspection)) = waiting_pass {
                    unused.token.cancel();
                    drop(writer);
                    unused.discard()?;
                    if let Some(mut pending) = inspection {
                        pending.job.discard()?;
                    }
                }
                if let Some((expected, job, inspection)) = early_pass {
                    predicted = Some((expected, job));
                    pending_inspection = inspection;
                }
                (turn, Duration::ZERO)
            }
        };
        if let Some(mut rejected) = rejected_pass.take() {
            rejected.discard()?;
        }
        let log = &turn.artifacts[1];
        if log.truncated {
            return Err(failure(
                ErrorCode::OutputLimit,
                pass,
                "the log exceeded the strict diagnostics limit",
            ));
        }
        let diagnostics = diagnostics(log.bytes(), pass)?;
        if pass == 1 {
            let page = render.and_then(|(_, anchor)| {
                turn.rendered_page(anchor.filter(|_| !guess_first_page), started)
            });
            first_preview.capture(
                &turn.artifacts[0],
                &turn.artifacts[3],
                page,
                defer_first_preview,
                guess_first_page,
            );
        }
        for dependency in std::mem::take(&mut turn.dependencies) {
            if known.insert((
                dependency.access,
                dependency.origin,
                dependency.path.clone(),
            )) {
                dependencies.push(dependency);
            }
        }
        let mut next = std::mem::take(&mut turn.feedback);
        if !next
            .files()
            .any(|(path, _)| path.strip_suffix(".aux") == Some(stem))
        {
            return Err(failure(
                ErrorCode::UnsupportedFeedback,
                pass,
                "missing root auxiliary state",
            ));
        }
        let bibtex = next.helper_key(snapshot, stem)?;
        let [biber, makeindex] =
            next.additional_helpers(snapshot, stem, runner.profile().expanded())?;
        if bibtex.is_some() && biber.is_some() {
            return Err(failure(
                ErrorCode::UnsupportedFeedback,
                pass,
                "competing bibliography backends",
            ));
        }
        let keys = [bibtex, biber, makeindex];
        let backends = [
            (Helper::Bibtex, "bbl"),
            (Helper::Biber, "bbl"),
            (Helper::Makeindex, "ind"),
        ];
        let runs: [bool; 3] = std::array::from_fn(|index| {
            keys[index].is_some()
                && (previous_helpers[index] != keys[index]
                    || helper_outputs[index].is_none()
                    || helper_outputs[index] != next.helper_output(stem, backends[index].1))
        });
        if runs.iter().any(|&run| run) {
            first_preview.flush();
        }
        if pass == 1
            && runs[1]
            && !runs[2]
            && let Some(plan) = replay.take()
        {
            // Let the first preview leave before starting more TeX workers.
            // Biber still runs with current inputs on the ordinary path.
            let workers = Arc::new(Semaphore::new(plan.passes.len() - 1));
            let last = plan.passes.len() - 1;
            replay_passes.push(None);
            for (index, seed) in plan.passes.into_iter().enumerate().skip(1) {
                let expected = seed.digest(None);
                let render = if index == last {
                    preview
                        .verified
                        .map(|(argument, _)| (argument.to_owned(), PredictedRaster::Full))
                } else {
                    None
                };
                let job = workers.clone().try_acquire_owned().ok().and_then(|permit| {
                    // The last replay worker already holds the PDF for the raster.
                    predict_pass(seed, None, permit, render, None, job_deadline(), true)
                });
                replay_passes.push(job.map(|job| (expected, job)));
            }
            crate::timing::milliseconds("sandbox.replay_started", 0.0);
        }
        let mut identity = IdentityHash::new(b"hlatex/helper-state/v1");
        for key in keys {
            identity.field(key.as_ref().map_or(&[][..], |sha| &sha.bytes()[..]));
        }
        let helper_identity = keys.iter().any(Option::is_some).then(|| identity.finish());
        // Biber still runs with current inputs. Its output must match the
        // bibliography in the predicted pass before we accept that pass.
        if pass < MAX_PASSES
            && !replay_passes
                .get(pass as usize)
                .is_some_and(Option::is_some)
            && runs[1]
            && !runs[2]
            && helper_launches < MAX_HELPER_LAUNCHES
            && let Some(slot) = preview.helper_slot
        {
            let seed = if pass == 1 && next.helper_output(stem, "bbl").is_none() {
                preview.prior_bibliography.map(|bibliography| {
                    let mut seed = next.clone();
                    seed.set_output(format!("{stem}.bbl"), bibliography.to_vec());
                    seed
                })
            } else if pass > 1
                && helper_outputs[1].is_some()
                && helper_outputs[1] == next.helper_output(stem, "bbl")
                && next.repeats_biber_citations(&state, stem)
            {
                Some(next.clone())
            } else {
                None
            };
            if let Some(seed) = seed
                && let Ok(permit) = slot.clone().try_acquire_owned()
            {
                let expected = seed.digest(helper_identity);
                predicted = predict_pass(seed, None, permit, None, None, job_deadline(), false)
                    .map(|job| (expected, job));
                if pass == 1 && predicted.is_some() {
                    crate::timing::milliseconds("sandbox.predict_bibliography_pass", 0.0);
                }
            }
        }
        let mut index_job = if (runs[0] || runs[1])
            && runs[2]
            && helper_launches + 2 <= MAX_HELPER_LAUNCHES
            && let Some(slot) = preview.helper_slot
            && let Ok(permit) = slot.clone().try_acquire_owned()
        {
            let mut input = next.index_input(stem);
            let staged = staged.clone();
            let runner = runner.clone();
            let deadline = job_deadline();
            ParallelJob::start(cancellation, permit, move |token| {
                runner.helper(
                    Helper::Makeindex,
                    &staged,
                    &mut input,
                    limits,
                    deadline,
                    token,
                )?;
                Ok(input)
            })
        } else {
            None
        };
        let mut helpers = Vec::new();
        for (index, (backend, extension)) in backends.into_iter().enumerate() {
            if runs[index] {
                if helper_launches == MAX_HELPER_LAUNCHES {
                    return Err(failure(
                        ErrorCode::PassLimit,
                        pass,
                        "verification exceeded eight helper launches",
                    ));
                }
                helper_launches += 1;
                if let Some(mut history) = recorded.take()
                    && pass == 1
                    && matches!(backend, Helper::Biber)
                {
                    history.biber = true;
                    recorded = Some(history);
                }
                let result = if matches!(backend, Helper::Makeindex)
                    && let Some(job) = index_job.take()
                {
                    let started = Instant::now();
                    let result = job
                        .wait(cancellation, || {})
                        .map(|index| next.retain_index(stem, index));
                    crate::timing::elapsed("sandbox.makeindex_wait", started);
                    result
                } else {
                    runner.helper(
                        backend,
                        &staged,
                        &mut next,
                        limits,
                        job_deadline(),
                        cancellation,
                    )
                };
                result.map_err(|mut error| {
                    error.pass = Some(pass);
                    error
                })?;
                helper_outputs[index] = next.helper_output(stem, extension);
                helpers.push(backend);
            }
        }
        previous_helpers = keys;
        let digest = next.digest(helper_identity);
        let ran = !helpers.is_empty();
        trace.push(PassTrace {
            number: pass,
            elapsed_ms: (started.elapsed() + earlier_elapsed).as_millis() as u64,
            helper: helpers.first().copied(),
            helpers,
            feedback_sha256: digest,
            rerun: diagnostics.rerun,
        });
        if digest == previous && !ran {
            if let Some(line) = diagnostics.unresolved {
                let mut error = failure(ErrorCode::UndefinedReference, pass, line);
                error.location = message_location(snapshot, line);
                return Err(error);
            }
            if !diagnostics.rerun {
                let warnings = warnings(snapshot, log.bytes());
                let predicted_raster = preview
                    .verified
                    .filter(|_| used_prediction || correction.is_some())
                    .and_then(|(_, focus)| turn.rendered_page(focus, started));
                let mapped_page = turn.mapped_page;
                let inline_pages = turn.pages.take();
                let mut artifacts = turn.artifacts.into_iter();
                let pdf = artifacts.next().expect("TeX pass contains a PDF");
                let synctex = artifacts.nth(2).expect("TeX pass contains a source map");
                let reuse_first = first_preview.raster.as_ref().is_some_and(
                    |(rendered_pdf, rendered_map, page)| {
                        // Source-focused pixels also depend on the exact SyncTeX map.
                        let focused = preview.first.is_some_and(|(_, focus)| focus.is_some());
                        *rendered_pdf == pdf.sha256
                            && if focused {
                                (!first_preview.guessed_page && *rendered_map == synctex.sha256)
                                    || mapped_page == Some(page.physical_page)
                            } else {
                                page.physical_page == 1
                            }
                    },
                );
                if reuse_first
                    && first_preview.guessed_page
                    && let Some((_, _, page)) = &mut first_preview.raster
                {
                    page.mapping = PageMapping::Source;
                    first_preview.guessed_page = false;
                }
                let reusable_raster = predicted_raster.is_some() || reuse_first;
                if !reusable_raster {
                    first_preview.flush();
                }
                let render = preview.verified.filter(|_| {
                    !reusable_raster
                        && deadline.saturating_duration_since(Instant::now())
                            >= Duration::from_secs(8)
                });
                let render = render.map(|(argument, focus)| (synctex.bytes(), argument, focus));
                // SyncTeX can gain new input records without changing the PDF.
                // Ask the final map whether the draft already rendered its page.
                let raster_candidate = first_preview
                    .raster
                    .as_ref()
                    .filter(|(rendered_pdf, _, _)| *rendered_pdf == pdf.sha256)
                    .filter(|_| render.is_some_and(|(_, _, focus)| focus.is_some()))
                    .map(|(_, _, page)| page.physical_page);
                let reused = match pending_inspection.take() {
                    Some(mut pending) => {
                        let result = if inline_pages.is_some() && render.is_none() {
                            None
                        } else {
                            pending.reuse(
                                &pdf,
                                render.is_some().then_some((&synctex, raster_candidate)),
                                cancellation,
                                || first_preview.flush_if_due(cancellation),
                            )?
                        };
                        pending.job.discard()?;
                        result
                    }
                    None => None,
                };
                let inspection = match reused.or_else(|| {
                    inline_pages.map(|pages| {
                        crate::timing::milliseconds("sandbox.inline_inspection", 0.0);
                        PdfInspection {
                            pages,
                            raster: None,
                            matched_page: mapped_page,
                        }
                    })
                }) {
                    Some(inspection) => Ok(inspection),
                    None => {
                        first_preview.flush();
                        runner.inspect_with_preview(
                            pdf.bytes(),
                            render,
                            raster_candidate,
                            deadline,
                            cancellation,
                        )
                    }
                };
                let PdfInspection {
                    pages,
                    raster: verified_page,
                    matched_page,
                } = match inspection {
                    Err(error)
                        if render.is_some()
                            && matches!(
                                error.code,
                                ErrorCode::ResourceLimit | ErrorCode::TimeLimit
                            )
                            && Instant::now() < deadline =>
                    {
                        // The optional raster can exhaust the sandbox budget.
                        PdfInspection {
                            pages: runner.inspect_pdf(pdf.bytes(), deadline, cancellation)?,
                            raster: None,
                            matched_page: None,
                        }
                    }
                    result => result?,
                };
                if let Some((_, mut unused)) = predicted.take() {
                    unused.discard()?;
                }
                let reuse_mapped = matched_page.is_some() && matched_page == raster_candidate;
                let verified_page = predicted_raster
                    .or_else(|| {
                        first_preview
                            .raster
                            .take()
                            .filter(|_| reuse_first || reuse_mapped)
                            .map(|(_, _, mut page)| {
                                if reuse_mapped {
                                    page.mapping = PageMapping::Source;
                                    crate::timing::milliseconds("preview.reuse_mapped_raster", 0.0);
                                }
                                page
                            })
                    })
                    .filter(|page| page.physical_page <= pages.len())
                    .or(verified_page);
                let snapshot_manifest = snapshot.manifest();
                let manifest = VerifiedManifest {
                    schema_version: 1,
                    snapshot_sha256: snapshot_manifest.snapshot_sha256,
                    tree_sha256: snapshot_manifest.tree_sha256,
                    project_scope: snapshot_manifest.project_scope,
                    build_key: exact_key(snapshot),
                    profile_sha256: runner.profile().digest(),
                    image: runner.profile().image_manifest().into(),
                    pdf_sha256: pdf.sha256,
                    pdf_bytes: pdf.size,
                    synctex_sha256: synctex.sha256,
                    pages,
                    passes: trace,
                    dependencies,
                    warnings,
                    feedback: next
                        .files()
                        .map(|(path, contents)| FeedbackRecord {
                            path: path.into(),
                            sha256: Sha256Digest::of(contents),
                            bytes: contents.len(),
                        })
                        .collect(),
                };
                for (_, mut unused) in replay_passes.into_iter().flatten() {
                    unused.discard()?;
                }
                if let Some(key) = replay_key
                    && let Ok(mut cached) = runner.clean_replay.plan.lock()
                {
                    if let Some(history) =
                        recorded.filter(|history| history.biber && history.passes.len() >= 3)
                    {
                        *cached = Some(history);
                    } else if cached.as_ref().is_some_and(|plan| plan.key == key) {
                        cached.take();
                    }
                }
                return Ok(Candidate {
                    manifest,
                    pdf,
                    synctex,
                    feedback: next,
                    verified_page,
                });
            }
        }
        if pass == 2 {
            first_preview.flush();
        }
        if !seen.insert(digest) {
            return Err(failure(
                ErrorCode::NonConvergent,
                pass,
                "TeX feedback repeated with work still pending",
            ));
        }
        if pass == 1
            && !diagnostics.rerun
            && diagnostics.unresolved.is_none()
            && turn.artifacts[0].size <= EARLY_INSPECTION_PDF_BYTES
            && predicted
                .as_ref()
                .is_some_and(|(expected, _)| *expected == digest)
            && inspect_first_pdf
            && let Some(pending) = &pending_inspection
            && let Ok(mut input) = pending.input.lock()
        {
            // A stable first pass can feed the inspector before the predicted pass
            // finishes rasterizing. Reuse still requires the final PDF to match.
            let pdf = &turn.artifacts[0];
            input.send_early(pdf.bytes(), pdf.sha256, cancellation)?;
        }
        // Start inspection alongside the next pass and take its PDF directly.
        // Only send the map if convergence needs a fresh raster.
        let next_replay_inspects = replay_passes.len() == pass as usize + 1
            && replay_passes.last().is_some_and(Option::is_some);
        if pass < MAX_PASSES
            && !inspect_in_pass
            && !next_replay_inspects
            && pending_inspection.is_none()
            && predicted.is_none()
            && !ran
            && !diagnostics.rerun
            && diagnostics.unresolved.is_none()
            && turn.artifacts[0].size <= SPECULATIVE_PDF_BYTES
        {
            pending_inspection = start_focused_inspection();
        }
        previous = digest;
        state = next;
    }
    Err(failure(
        ErrorCode::PassLimit,
        MAX_PASSES,
        "TeX did not converge within six passes",
    ))
}

fn message_location(snapshot: &Snapshot, message: &str) -> Option<Location> {
    let number: u32 = message
        .split_once("on input line ")?
        .1
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()?;
    let token = message.split_once(['`', '\''])?.1.split_once('\'')?.0;
    if token.is_empty() || number == 0 {
        return None;
    }
    let mut matching = snapshot
        .manifest()
        .entries
        .iter()
        .filter(|file| matches!(file.path.rsplit_once('.'), Some((_, "tex" | "sty" | "cls"))))
        .filter(|file| {
            snapshot
                .file(&file.path)
                .and_then(|bytes| std::str::from_utf8(bytes).ok())
                .and_then(|text| text.lines().nth(number as usize - 1))
                .is_some_and(|line| line.contains(token))
        });
    let found = matching.next()?;
    matching.next().is_none().then(|| Location {
        path: found.path.clone(),
        line: Some(number),
        column: None,
    })
}

fn warnings(snapshot: &Snapshot, bytes: &[u8]) -> Vec<BuildWarning> {
    let log = String::from_utf8_lossy(bytes);
    let mut distinct = HashSet::new();
    log.lines()
        .map(str::trim)
        .filter(|line| {
            line.starts_with("LaTeX Warning:")
                || line.starts_with("LaTeX Font Warning:")
                || line.starts_with("Package ") && line.contains(" Warning:")
                || line.starts_with("Overfull ")
                || line.starts_with("Underfull ")
        })
        .map(|line| line.chars().take(240).collect::<String>())
        .filter(|line| distinct.insert(line.clone()))
        .take(64)
        .map(|message| BuildWarning {
            location: message_location(snapshot, &message),
            message,
        })
        .collect()
}

struct Diagnostics<'a> {
    rerun: bool,
    unresolved: Option<&'a str>,
}

fn diagnostics(log: &[u8], pass: u32) -> Result<Diagnostics<'_>, BuildError> {
    let log = std::str::from_utf8(log).map_err(|_| {
        failure(
            ErrorCode::TexFailed,
            pass,
            "the TeX log contains invalid UTF-8",
        )
    })?;
    let mut diagnostics = Diagnostics {
        rerun: false,
        unresolved: None,
    };
    for line in log.lines() {
        if line.contains("runsystem(") && line.contains("disabled") {
            return Err(failure(
                ErrorCode::ExternalCommandDenied,
                pass,
                "the pinned profile disables external TeX commands",
            ));
        }
        if line.contains("Missing character:") {
            return Err(failure(ErrorCode::MissingGlyph, pass, line));
        }
        if line.contains("multiply defined")
            || line.contains("multiply-defined")
            || line.contains("There were undefined references")
            || (line.contains("Warning:")
                && line.contains("undefined")
                && (line.contains("Reference")
                    || line.contains("Citation")
                    || line.contains("citation")))
        {
            diagnostics.unresolved.get_or_insert(line);
        }
        diagnostics.rerun |= line.contains("Rerun to get")
            || line.contains("Please rerun LaTeX")
            || line.contains("Please (re)run BibTeX")
            || line.contains("Please (re)run Biber");
    }
    Ok(diagnostics)
}

fn failure(code: ErrorCode, pass: u32, message: impl Into<String>) -> BuildError {
    let mut error = BuildError::new(Stage::Build, code, message);
    error.pass = Some(pass);
    error
}

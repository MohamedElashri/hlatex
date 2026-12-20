//! One stock pdfLaTeX pass using the locked offline gVisor runtime.

mod checkpoint;
mod feedback;
mod image;
mod preview;
mod report;
mod supervise;
#[cfg(feature = "texyon-preview")]
mod texyon;
mod wire;

#[cfg(test)]
mod tests;

use std::borrow::Cow;
use std::fs::{self, Permissions};
use std::ops::Range;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Value, json};
use tempfile::TempDir;

use crate::model::{BuildError, ErrorCode, Sha256Digest, Stage};
use crate::profile::{FIXED_CLOCK, JobLimits, LIMITS, Profile};
use crate::snapshot::{Snapshot, SnapshotManifest};

pub(crate) use checkpoint::{
    Checkpoint, CheckpointFrame, CheckpointInput, MAX_SOURCE as MAX_CHECKPOINT_SOURCE,
};
pub(crate) use feedback::Feedback;
use image::{Runtime, private_dir_in};
pub(crate) use preview::PageMapping;
pub(crate) use preview::RasterWorker;
pub(crate) use preview::sync_anchor;
pub use preview::{Anchor, PreviewImage, RenderedPage};
pub use report::{Access, Artifact, Dependency, Origin, Page};
use supervise::{Job, JobResult, Stop};
#[cfg(feature = "texyon-preview")]
pub(crate) use texyon::{Texyon, document_identity};

const CAPTURE_SCRIPT: &str = include_str!("capture.sh");
const MIB: u64 = 1024 * 1024;
const STAGING_CACHE_ENTRIES: usize = 128;
const STAGING_CACHE_BYTES: u64 = 4 * MIB;

#[derive(Clone, Debug, Default)]
pub struct Cancellation {
    flag: Arc<AtomicBool>,
    notify: Arc<tokio::sync::Notify>,
    usage: Arc<Mutex<Usage>>,
}

#[derive(Clone, Copy, Debug, Default, serde::Deserialize, Serialize)]
pub(crate) struct Usage {
    pub(crate) sandbox_jobs: u64,
    pub(crate) sampled_jobs: u64,
    pub(crate) sandbox_cpu_us: u64,
    pub(crate) sandbox_peak_memory_bytes: u64,
}

impl Cancellation {
    pub fn from_flag(flag: Arc<AtomicBool>) -> Self {
        Self {
            flag,
            notify: Arc::default(),
            usage: Arc::default(),
        }
    }

    pub fn cancel(&self) {
        self.flag.store(true, Ordering::Relaxed);
        self.notify.notify_one();
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Relaxed)
    }

    pub(crate) fn usage(&self) -> Usage {
        self.usage
            .lock()
            .map_or_else(|_| Usage::default(), |item| *item)
    }

    fn record_scope(&self, cpu_us: u64, memory_bytes: u64, sampled: bool) {
        self.add_usage(Usage {
            sandbox_jobs: 1,
            sampled_jobs: u64::from(sampled),
            sandbox_cpu_us: cpu_us,
            sandbox_peak_memory_bytes: memory_bytes,
        });
    }

    pub(crate) fn add_usage(&self, prior: Usage) {
        if let Ok(mut usage) = self.usage.lock() {
            usage.sandbox_jobs = usage.sandbox_jobs.saturating_add(prior.sandbox_jobs);
            usage.sampled_jobs = usage.sampled_jobs.saturating_add(prior.sampled_jobs);
            usage.sandbox_cpu_us = usage.sandbox_cpu_us.saturating_add(prior.sandbox_cpu_us);
            usage.sandbox_peak_memory_bytes = usage
                .sandbox_peak_memory_bytes
                .max(prior.sandbox_peak_memory_bytes);
        }
    }

    pub(crate) fn for_parallel_job(&self) -> Self {
        Self {
            usage: self.usage.clone(),
            ..Self::default()
        }
    }

    pub(crate) async fn cancelled(&self) {
        if !self.is_cancelled() {
            self.notify.notified().await;
        }
    }

    pub(crate) fn check(&self) -> Result<(), BuildError> {
        if self.is_cancelled() {
            return Err(runner_error(ErrorCode::Cancelled, "job was cancelled"));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Budget {
    Preview,
    Verification,
}

impl Budget {
    fn limits(self) -> JobLimits {
        match self {
            Self::Preview => LIMITS.preview,
            Self::Verification => LIMITS.verification,
        }
    }
}

pub(crate) struct TexPass {
    pub(crate) artifacts: Vec<Artifact>,
    pub(crate) dependencies: Vec<Dependency>,
    pub(crate) feedback: Feedback,
    pub(crate) pages: Option<Vec<Page>>,
    pub(crate) mapped_page: Option<usize>,
    raster: Option<(Arc<Vec<u8>>, Range<usize>)>,
    raster_timing: Option<(u64, u64)>,
    raster_slice: Option<u32>,
}

pub(crate) struct FirstPass {
    pub(crate) turn: TexPass,
    pub(crate) elapsed: Duration,
    pub(crate) usage: Usage,
}

impl FirstPass {
    pub(crate) fn retained_bytes(&self) -> usize {
        self.turn
            .raster
            .as_ref()
            .map_or(0, |(bytes, _)| bytes.len())
    }
}

impl TexPass {
    pub(crate) fn rendered_page(
        &self,
        anchor: Option<&Anchor>,
        started: Instant,
    ) -> Option<RenderedPage> {
        let (output, range) = self.raster.as_ref()?;
        let mut page = preview::read_render(&output[range.clone()], anchor, started, true).ok()?;
        // A raster touching the slice boundary may be clipped. Fall back to
        // the full PDF renderer rather than publishing it for this revision.
        if self
            .raster_slice
            .is_some_and(|side| page.width >= side || page.height >= side)
        {
            return None;
        }
        if let Some((tex_ms, render_ms)) = self.raster_timing {
            page.tex_ms = Some(tex_ms);
            page.render_ms = render_ms;
            crate::timing::milliseconds("preview.first_pass_raster", render_ms as f64);
        }
        Some(page)
    }
}

pub(crate) enum TexRender<'a> {
    Preview(&'a str),
    WithArtifacts(&'a str),
    EarlyFeedback(&'a str),
    PredictedPage(&'a str, PredictedRaster),
    Inspect(&'a str, PredictedRaster),
    Opening,
}

pub(crate) enum TexInput<'a> {
    Feedback(&'a Feedback),
    RootAux(std::os::fd::OwnedFd),
}

// Keep the complete seed within Linux's atomic pipe-write limit.
pub(crate) const STREAMED_ROOT_AUX_BYTES: usize = 4096;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PredictedRaster {
    FirstPage,
    Bounded,
    Full,
    PageIndex,
}

// Below three million pixels, the limit for the RGB transport in this path.
pub(crate) const PREDICTED_RASTER_SLICE: u32 = 1728;

pub(crate) type OutputObserver<'a> = &'a mut dyn FnMut(&[u8]);
pub(crate) type PdfObserver<'a> = &'a mut dyn FnMut(&[u8], Sha256Digest);

#[derive(Default)]
pub(crate) struct TexObservers<'a> {
    pub(crate) pdf: Option<PdfObserver<'a>>,
    pub(crate) feedback: Option<&'a mut dyn FnMut(&Feedback)>,
}

enum InspectionRaster<'a> {
    File(&'a [u8], &'a str, Option<&'a Anchor>, Option<usize>),
    Stream(std::os::fd::OwnedFd, Option<(&'a str, &'a Anchor)>),
}

pub(crate) struct PdfInspection {
    pub(crate) pages: Vec<Page>,
    pub(crate) raster: Option<RenderedPage>,
    pub(crate) matched_page: Option<usize>,
}

pub(crate) struct StagedSource {
    snapshot: Snapshot,
    work: Option<TempDir>,
    runtime: Arc<Runtime>,
    idle_source: Option<Arc<Mutex<Option<IdleSource>>>>,
}

struct IdleSource {
    manifest: Arc<SnapshotManifest>,
    work: TempDir,
}

impl StagedSource {
    fn path(&self) -> PathBuf {
        self.work
            .as_ref()
            .expect("staged source directory")
            .path()
            .join("project/src")
    }
}

impl Drop for StagedSource {
    fn drop(&mut self) {
        let Some(work) = self.work.take() else {
            return;
        };
        if self.runtime.has_unconfirmed_job() {
            let _ = work.keep();
        } else if let Some(cache) = &self.idle_source
            && let Ok(mut idle) = cache.lock()
        {
            // StagedSource is released only after the last pass using it exits.
            let previous = idle.replace(IdleSource {
                manifest: self.snapshot.shared_manifest(),
                work,
            });
            drop(idle);
            drop(previous);
        }
    }
}

#[derive(Debug, Serialize)]
pub struct PassReport {
    pub snapshot_sha256: Sha256Digest,
    pub profile_sha256: Sha256Digest,
    pub image: String,
    pub pass: u32,
    pub quality: Quality,
    pub elapsed_ms: u64,
    pub rerun_requested: bool,
    pub pages: Vec<Page>,
    pub dependencies: Vec<Dependency>,
    pub artifacts: Vec<Artifact>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Quality {
    Provisional,
}

#[derive(Clone, Copy, Debug, serde::Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Helper {
    Bibtex,
    Biber,
    Makeindex,
}

#[derive(Clone)]
pub struct Runner {
    profile: Profile,
    runtime: Arc<Runtime>,
    jobs: PathBuf,
    idle_source: Arc<Mutex<Option<IdleSource>>>,
    pub(crate) clean_replay: Arc<crate::build::CleanReplayCache>,
}

impl Runner {
    /// Authenticate the toolchain archive or an owner-private installed runtime.
    pub fn prepare(
        profile: &Profile,
        archive: &Path,
        runsc: &Path,
        cancellation: &Cancellation,
    ) -> Result<Self, BuildError> {
        Self::prepare_in(profile, archive, runsc, cancellation, Path::new("/tmp"))
    }

    /// Authenticate and unpack the runtime archive into a new owner-only directory.
    pub fn install_runtime(
        profile: &Profile,
        archive: &Path,
        output: &Path,
        cancellation: &Cancellation,
    ) -> Result<(), BuildError> {
        image::install(profile, archive, output, cancellation)
    }

    pub(crate) fn prepare_in(
        profile: &Profile,
        archive: &Path,
        runsc: &Path,
        cancellation: &Cancellation,
        jobs: &Path,
    ) -> Result<Self, BuildError> {
        Ok(Self {
            profile: profile.clone(),
            runtime: Arc::new(Runtime::prepare(
                profile,
                archive,
                runsc,
                cancellation,
                jobs,
            )?),
            jobs: jobs.to_owned(),
            idle_source: Arc::default(),
            clean_replay: Arc::default(),
        })
    }

    pub(crate) fn recover_jobs(jobs: &Path) -> Result<(), BuildError> {
        supervise::recover_jobs(jobs)
    }

    fn job_dir(&self, prefix: &str) -> Result<TempDir, BuildError> {
        private_dir_in(prefix, &self.jobs)
    }

    /// Return an inspected, provisional pass. This API has no export outcome.
    pub fn run_pass(
        &self,
        snapshot: &Snapshot,
        budget: Budget,
        cancellation: &Cancellation,
    ) -> Result<PassReport, BuildError> {
        let started = Instant::now();
        let limits = budget.limits();
        let deadline = started + Duration::from_millis(limits.wall_ms);
        self.pass_until(snapshot, None, limits, started, deadline, cancellation)
    }

    fn pass_until(
        &self,
        snapshot: &Snapshot,
        seed: Option<&Feedback>,
        limits: JobLimits,
        started: Instant,
        deadline: Instant,
        cancellation: &Cancellation,
    ) -> Result<PassReport, BuildError> {
        cancellation.check()?;
        let manifest = snapshot.manifest();
        let TexPass {
            artifacts,
            dependencies,
            ..
        } = self.tex(snapshot, seed, limits, deadline, cancellation, None)?;
        let pages = self.inspect_pdf(artifacts[0].bytes(), deadline, cancellation)?;
        let log = String::from_utf8_lossy(artifacts[1].bytes());
        let rerun_requested = log.lines().any(|line| {
            line.contains("Rerun to get")
                || line.contains("There were undefined references")
                || line.contains("Please (re)run BibTeX")
                || line.contains("Please rerun LaTeX")
        });
        Ok(PassReport {
            snapshot_sha256: manifest.snapshot_sha256,
            profile_sha256: self.profile.digest(),
            image: self.profile.image_manifest().into(),
            pass: 1,
            quality: Quality::Provisional,
            elapsed_ms: started.elapsed().as_millis() as u64,
            rerun_requested,
            pages,
            dependencies,
            artifacts,
        })
    }

    pub(crate) fn tex(
        &self,
        snapshot: &Snapshot,
        feedback: Option<&Feedback>,
        limits: JobLimits,
        deadline: Instant,
        cancellation: &Cancellation,
        render: Option<TexRender<'_>>,
    ) -> Result<TexPass, BuildError> {
        let staged = self.stage_source(snapshot, cancellation)?;
        self.tex_staged(&staged, feedback, limits, deadline, cancellation, render)
    }

    pub(crate) fn stage_source(
        &self,
        snapshot: &Snapshot,
        cancellation: &Cancellation,
    ) -> Result<StagedSource, BuildError> {
        self.stage_source_for_build(snapshot, cancellation, false)
    }

    pub(crate) fn stage_source_for_build(
        &self,
        snapshot: &Snapshot,
        cancellation: &Cancellation,
        interactive: bool,
    ) -> Result<StagedSource, BuildError> {
        cancellation.check()?;
        // Snapshot owns a validated manifest. The runner only needs to check
        // that it was resolved against this profile.
        let manifest = snapshot.manifest();
        manifest.check_profile(&self.profile)?;
        let cache = (interactive
            && (manifest.entries.len() >= STAGING_CACHE_ENTRIES
                || manifest.source_bytes >= STAGING_CACHE_BYTES))
            .then_some(&self.idle_source);
        let started = Instant::now();
        let idle = cache.and_then(|cache| {
            let mut idle = cache.lock().ok()?;
            if idle.as_ref()?.manifest.project_scope == manifest.project_scope {
                idle.take()
            } else {
                None
            }
        });
        let work = if let Some(idle) = idle
            && snapshot
                .refresh_materialized(
                    &idle.manifest,
                    &idle.work.path().join("project/src"),
                    idle.work.path(),
                )
                .is_ok_and(|reused| reused)
        {
            crate::timing::elapsed("sandbox.refresh_source", started);
            idle.work
        } else {
            let work = self.job_dir("hlatex-source-")?;
            snapshot.materialize(&work.path().join("project"))?;
            crate::timing::elapsed("sandbox.materialize", started);
            work
        };
        cancellation.check()?;
        Ok(StagedSource {
            snapshot: snapshot.clone(),
            work: Some(work),
            runtime: self.runtime.clone(),
            idle_source: cache.cloned(),
        })
    }

    pub(crate) fn tex_staged(
        &self,
        staged: &StagedSource,
        feedback: Option<&Feedback>,
        limits: JobLimits,
        deadline: Instant,
        cancellation: &Cancellation,
        render: Option<TexRender<'_>>,
    ) -> Result<TexPass, BuildError> {
        self.tex_staged_observed(
            staged,
            feedback.map(TexInput::Feedback),
            limits,
            deadline,
            cancellation,
            (render, TexObservers::default()),
        )
    }

    pub(crate) fn tex_staged_observed(
        &self,
        staged: &StagedSource,
        input: Option<TexInput<'_>>,
        limits: JobLimits,
        deadline: Instant,
        cancellation: &Cancellation,
        (render, mut observers): (Option<TexRender<'_>>, TexObservers<'_>),
    ) -> Result<TexPass, BuildError> {
        cancellation.check()?;
        let snapshot = &staged.snapshot;
        let manifest = snapshot.manifest();
        let work = self.job_dir("hlatex-pass-")?;
        let mounts = capture_control(work.path())?;
        let empty = Feedback::default();
        let (feedback, root_aux) = match input {
            Some(TexInput::Feedback(state)) => (Some(state), None),
            Some(TexInput::RootAux(pipe)) => (Some(&empty), Some(pipe)),
            None => (None, None),
        };
        let seed_directories = feedback
            .map(|state| state.materialize(&mounts.join("seed"), snapshot))
            .transpose()?
            .unwrap_or(false);
        let root = &manifest.root;
        let stem = root.strip_suffix(".tex").expect("validated root");
        let main = format!("./{root}");
        let engine = format!("/usr/bin/{}", self.profile.engine());
        let format = format!("-fmt={}", self.profile.engine());
        let inline_inspection = matches!(render, Some(TexRender::Inspect(..)));
        let (raster_format, raster_slice) = match render {
            Some(TexRender::EarlyFeedback(_)) => (Cow::Borrowed("rgb-early-feedback"), None),
            Some(TexRender::PredictedPage(_, raster) | TexRender::Inspect(_, raster)) => {
                match raster {
                    PredictedRaster::FirstPage => (Cow::Borrowed("rgb-first"), None),
                    PredictedRaster::Bounded => (
                        Cow::Owned(format!("rgb-slice:{PREDICTED_RASTER_SLICE}")),
                        Some(PREDICTED_RASTER_SLICE),
                    ),
                    PredictedRaster::Full => (Cow::Borrowed("rgb-parallel"), None),
                    PredictedRaster::PageIndex => (Cow::Borrowed("page-index"), None),
                }
            }
            _ => (Cow::Borrowed("rgb"), None),
        };
        let (mode, render_anchor) = match render {
            Some(TexRender::Opening) => ("opening", Some("")),
            Some(
                TexRender::WithArtifacts(anchor)
                | TexRender::EarlyFeedback(anchor)
                | TexRender::PredictedPage(anchor, _)
                | TexRender::Inspect(anchor, _),
            ) => ("build-preview", Some(anchor)),
            Some(TexRender::Preview(anchor)) if feedback.is_some() => {
                ("preview-seeded", Some(anchor))
            }
            Some(TexRender::Preview(anchor)) => ("preview", Some(anchor)),
            None if feedback.is_some() => ("build", None),
            None => ("pass", None),
        };
        let preview_only = matches!(mode, "preview" | "preview-seeded");
        let seed = match (seed_directories, root_aux.is_some()) {
            (true, true) => "seed-aux",
            (false, true) => "aux",
            (true, false) => "seed",
            (false, false) => "empty",
        };
        let mut arguments = vec!["/bin/sh", "/mnt/capture.sh", stem, mode, seed];
        if let Some(anchor) = render_anchor {
            fs::write(mounts.join("render.sh"), preview::RENDER_SCRIPT).map_err(storage_error)?;
            arguments.push(anchor);
            arguments.push(raster_format.as_ref());
        }
        if mode == "build-preview" {
            arguments.push(if inline_inspection {
                report::LAST_PAGE_ARGUMENT
            } else {
                "0"
            });
        }
        arguments.extend([
            &engine,
            &format,
            "-no-shell-escape",
            "-interaction=nonstopmode",
            "-halt-on-error",
            "-file-line-error",
            "-recorder",
            "-synctex=1",
            "-output-directory=/out",
        ]);
        if preview_only && self.profile.engine() == "xelatex" {
            // The preview consumes pixels from a disposable PDF. Keep every page
            // and special, with lower zlib effort in the XDV-to-PDF driver.
            arguments.push("-output-driver=/usr/bin/xdvipdfmx -q -E -z 1");
        }
        if self.profile.engine() == "lualatex" {
            arguments.push("--nosocket");
        } else {
            arguments.extend([
                "-no-parse-first-line",
                "-no-mktex=tex",
                "-no-mktex=tfm",
                "-no-mktex=pk",
            ]);
        }
        arguments.push(&main);
        let spec = self.spec(&staged.path(), Some(&mounts), &arguments, limits);
        let mut cap = match mode {
            "preview" | "preview-seeded" => wire::RASTER_CAP + 16 * MIB as usize,
            "opening" => wire::RASTER_CAP + 20 * MIB as usize,
            "build-preview" => wire::WIRE_CAP + wire::RASTER_CAP + 8192,
            _ => wire::WIRE_CAP,
        };
        if inline_inspection {
            cap += wire::PDFINFO_CAP;
        }
        let launch = Instant::now();
        let observe = observers.pdf.is_some() || observers.feedback.is_some();
        let mut observed_pdf = None;
        let mut observed_feedback = None;
        let decode_feedback = |name: &str, data: &[u8]| {
            if name == "root-aux" {
                Ok(Feedback::from_root_aux(stem, data))
            } else {
                Feedback::from_tar(data, snapshot)
            }
        };
        let mut observe_frame = |data: &[u8]| {
            if observers.pdf.is_some()
                && let Some(range) = wire::leading_pdf(data)
                && let Some(callback) = observers.pdf.take()
            {
                let pdf = &data[range.clone()];
                let digest = Sha256Digest::of(pdf);
                observed_pdf = Some((range, digest));
                callback(pdf, digest);
            }
            if observers.feedback.is_some()
                && let Some((name, range)) = wire::leading_feedback(data)
                && let Some(callback) = observers.feedback.take()
                && let Ok(feedback) = decode_feedback(name, &data[range.clone()])
            {
                callback(&feedback);
                observed_feedback = Some((range, feedback));
            }
        };
        let job = self.launch_with_stdin(
            work,
            spec,
            limits,
            deadline,
            cancellation,
            (
                cap,
                root_aux.map_or_else(std::process::Stdio::null, std::process::Stdio::from),
                observe.then_some(&mut observe_frame as OutputObserver<'_>),
            ),
        )?;
        crate::timing::elapsed(
            if preview_only {
                "sandbox.combined_preview"
            } else {
                "sandbox.tex_pass"
            },
            launch,
        );
        let captured = completed(job)?;
        if captured.stdout.truncated {
            return Err(runner_error(
                ErrorCode::OutputLimit,
                "sandbox output exceeded the transport limit",
            ));
        }
        let bytes = Arc::new(captured.stdout.data);
        let frames = wire::parse(&bytes)?;
        if frames.tex_status != 0 {
            if frames.tex_status == 128 + 9 || frames.tex_status == 128 + 25 {
                return Err(runner_error(
                    ErrorCode::ResourceLimit,
                    format!("{} hit a memory or file size limit", self.profile.engine()),
                ));
            }
            let streams = ["log", "stdout", "stderr"]
                .iter()
                .filter_map(|name| frames.files.get(name).map(|range| &bytes[range.clone()]))
                .collect::<Vec<_>>();
            return Err(report::tex_error(frames.tex_status, &streams));
        }
        if let Some(name) = frames.limited
            && !(mode == "build-preview"
                && (name == "raster" || inline_inspection && name == "pdfinfo"))
            && mode != "opening"
        {
            return Err(runner_error(
                ErrorCode::OutputLimit,
                format!("the {name} artifact exceeded its byte limit"),
            ));
        }
        let output = frames.files.get("raster");
        let (raster, mapped_page) = if raster_format == "page-index" {
            let page = output
                .and_then(|range| preview::split_raster(&bytes[range.clone()]).ok())
                .filter(|(_, payload)| payload.is_empty())
                .map(|(page, _)| page);
            (None, page)
        } else {
            (output.map(|range| (bytes.clone(), range.clone())), None)
        };
        let raster_timing = frames
            .files
            .get("timing")
            .and_then(|range| preview::sandbox_timings(&bytes[range.clone()]));
        if preview_only || (mode == "opening" && frames.limited.is_some()) {
            if raster.is_none() {
                let details = frames
                    .files
                    .get("raster-error")
                    .map(|range| String::from_utf8_lossy(&bytes[range.clone()]))
                    .unwrap_or_default();
                return Err(BuildError::new(
                    Stage::Pdf,
                    ErrorCode::InvalidPdf,
                    format!("page mapping or rasterization failed: {}", details.trim()),
                ));
            }
            return Ok(TexPass {
                artifacts: vec![],
                dependencies: vec![],
                feedback: Feedback::default(),
                pages: None,
                mapped_page,
                raster,
                raster_timing,
                raster_slice,
            });
        }
        let verification_artifacts = || {
            let names: &[&str] = if mode == "pass" {
                &["pdf", "log", "fls", "synctex", "stdout", "stderr"]
            } else {
                &["pdf", "log", "fls", "synctex"]
            };
            let mut artifacts = Vec::with_capacity(names.len());
            for &name in names {
                let range = frames.files.get(name).ok_or_else(|| {
                    let code = if name == "pdf" {
                        ErrorCode::InvalidPdf
                    } else {
                        ErrorCode::SandboxFailed
                    };
                    runner_error(code, format!("sandbox did not produce the {name} artifact"))
                })?;
                if name == "synctex" && !bytes[range.clone()].starts_with(&[0x1f, 0x8b]) {
                    return Err(runner_error(
                        ErrorCode::SandboxFailed,
                        "sandbox produced an invalid SyncTeX header",
                    ));
                }
                artifacts.push(Artifact::from_capture(
                    name,
                    range.clone(),
                    &bytes,
                    observed_pdf.as_ref(),
                ));
            }
            let dependencies = report::dependencies(artifacts[2].bytes())?;
            if self.profile.engine() == "lualatex"
                && let Some(read) = dependencies
                    .iter()
                    .find(|entry| entry.origin == Origin::Other)
            {
                return Err(runner_error(
                    ErrorCode::UnsupportedFeedback,
                    "LuaLaTeX recorded a read outside the declared source and runtime",
                )
                .at(&read.path));
            }
            let feedback = if feedback.is_some() {
                let (name, range) =
                    match (frames.files.get("root-aux"), frames.files.get("feedback")) {
                        (Some(range), None) => ("root-aux", range),
                        (None, Some(range)) => ("feedback", range),
                        _ => {
                            return Err(runner_error(
                                ErrorCode::SandboxFailed,
                                "sandbox did not produce exactly one feedback record",
                            ));
                        }
                    };
                let next = match observed_feedback {
                    Some((observed, next)) if observed == *range => next,
                    _ => decode_feedback(name, &bytes[range.clone()])?,
                };
                next.check_paths(&dependencies, stem, self.profile.engine() == "lualatex")?;
                if name == "root-aux" {
                    crate::timing::milliseconds("sandbox.raw_root_aux", 0.0);
                }
                next
            } else {
                Feedback::default()
            };
            Ok((artifacts, dependencies, feedback))
        };
        let (artifacts, dependencies, feedback) = match verification_artifacts() {
            Err(_) if mode == "opening" && raster.is_some() => {
                // A provisional page remains useful when verification rejects its artifacts.
                (vec![], vec![], Feedback::default())
            }
            result => result?,
        };
        Ok(TexPass {
            artifacts,
            dependencies,
            feedback,
            pages: frames
                .files
                .get("pdfinfo")
                .and_then(|range| report::pdf_pages(&bytes[range.clone()]).ok()),
            mapped_page,
            raster,
            raster_timing,
            raster_slice,
        })
    }

    pub(crate) fn helper(
        &self,
        helper: Helper,
        staged: &StagedSource,
        feedback: &mut Feedback,
        limits: JobLimits,
        deadline: Instant,
        cancellation: &Cancellation,
    ) -> Result<(), BuildError> {
        cancellation.check()?;
        let snapshot = &staged.snapshot;
        let work = self.job_dir("hlatex-helper-")?;
        let mounts = capture_control(work.path())?;
        let stem = snapshot
            .manifest()
            .root
            .strip_suffix(".tex")
            .expect("validated root");
        // MakeIndex reads the root index and an optional style from /src.
        // Give it the same index input whether bibliography runs before it or alongside it.
        let index = matches!(helper, Helper::Makeindex).then(|| feedback.index_input(stem));
        let seed = index
            .as_ref()
            .unwrap_or(feedback)
            .materialize(&mounts.join("seed"), snapshot)?;
        let (mode, executable, output, log) = match helper {
            Helper::Bibtex => ("bibtex", "/usr/bin/bibtex", "bbl", "blg"),
            Helper::Biber => ("biber", "/usr/bin/biber", "bbl", "blg"),
            Helper::Makeindex => ("makeindex", "/usr/bin/makeindex", "ind", "ilg"),
        };
        let style = format!("{stem}.ist");
        let style_path = format!("/src/{style}");
        let input = format!("{stem}.idx");
        let index = format!("{stem}.ind");
        let index_log = format!("{stem}.ilg");
        let seed = if seed { "seed" } else { "empty" };
        let mut arguments = vec!["/bin/sh", "/mnt/capture.sh", stem, mode, seed, executable];
        match helper {
            Helper::Bibtex => arguments.push(stem),
            Helper::Biber => arguments.extend([
                "--noconf",
                "--input-directory=/out",
                "--output-directory=/out",
                stem,
            ]),
            Helper::Makeindex => {
                if snapshot.file(&style).is_some() {
                    arguments.extend(["-s", &style_path]);
                }
                arguments.extend(["-o", &index, "-t", &index_log, &input]);
            }
        }
        let mut spec = self.spec(&staged.path(), Some(&mounts), &arguments, limits);
        let env = spec["process"]["env"]
            .as_array_mut()
            .expect("generated environment");
        env.extend([
            json!("BIBINPUTS=/src"),
            json!("BSTINPUTS=/src:"),
            json!("INDEXSTYLE=/src"),
        ]);
        let started = Instant::now();
        let job = self.launch(
            work,
            spec,
            limits,
            deadline,
            cancellation,
            wire::FEEDBACK_CAP + 3 * (wire::LOG_CAP + 1) + 1024,
        )?;
        crate::timing::elapsed(
            match helper {
                Helper::Bibtex => "sandbox.bibtex",
                Helper::Biber => "sandbox.biber",
                Helper::Makeindex => "sandbox.makeindex",
            },
            started,
        );
        let result = completed(job)?;
        if result.stdout.truncated {
            return Err(runner_error(
                ErrorCode::OutputLimit,
                "helper result exceeded the transport limit",
            ));
        }
        let data = &result.stdout.data;
        let frames = wire::parse(data)?;
        if frames.tex_status != 0
            || frames
                .files
                .get(log)
                .is_some_and(|range| range.len() > wire::LOG_CAP)
        {
            let detail = ["stdout", "stderr", log]
                .iter()
                .filter_map(|name| {
                    frames
                        .files
                        .get(name)
                        .map(|range| String::from_utf8_lossy(&data[range.clone()]))
                })
                .collect::<Vec<_>>()
                .join("\n");
            let code = if detail.contains("I didn't find a database entry for") {
                ErrorCode::UndefinedReference
            } else {
                ErrorCode::HelperFailed
            };
            return Err(BuildError::new(
                Stage::Build,
                code,
                format!(
                    "{mode} exited {}: {}",
                    frames.tex_status,
                    detail.trim().chars().take(4096).collect::<String>()
                ),
            ));
        }
        if matches!(helper, Helper::Makeindex)
            && let Some(range) = frames.files.get(log)
            && String::from_utf8_lossy(&data[range.clone()])
                .lines()
                .any(|line| {
                    line.split_once(" accepted, ")
                        .and_then(|(_, tail)| tail.split_once(" rejected"))
                        .and_then(|(count, _)| count.parse::<u64>().ok())
                        .is_some_and(|count| count > 0)
                })
        {
            return Err(BuildError::new(
                Stage::Build,
                ErrorCode::HelperFailed,
                "MakeIndex rejected index entries",
            ));
        }
        if frames.limited.is_some() {
            return Err(runner_error(
                ErrorCode::OutputLimit,
                "helper exceeded the artifact byte limit",
            ));
        }
        let range = frames
            .files
            .get(output)
            .filter(|range| !range.is_empty() || matches!(helper, Helper::Makeindex))
            .ok_or_else(|| {
                BuildError::new(
                    Stage::Build,
                    ErrorCode::HelperFailed,
                    format!("{mode} produced no {output} file"),
                )
            })?;
        feedback.set_output(format!("{stem}.{output}"), data[range.clone()].to_vec());
        Ok(())
    }

    pub(crate) fn profile(&self) -> &Profile {
        &self.profile
    }

    pub(crate) fn inspect_pdf(
        &self,
        bytes: &[u8],
        deadline: Instant,
        cancellation: &Cancellation,
    ) -> Result<Vec<Page>, BuildError> {
        self.inspect(Some(bytes), None, deadline, cancellation)
            .map(|inspection| inspection.pages)
    }

    pub(crate) fn inspect_with_preview(
        &self,
        bytes: &[u8],
        preview: Option<(&[u8], &str, Option<&Anchor>)>,
        reuse_page: Option<usize>,
        deadline: Instant,
        cancellation: &Cancellation,
    ) -> Result<PdfInspection, BuildError> {
        self.inspect(
            Some(bytes),
            preview.map(|(map, argument, focus)| {
                InspectionRaster::File(map, argument, focus, reuse_page)
            }),
            deadline,
            cancellation,
        )
    }

    pub(crate) fn inspect_waiting_for_artifacts(
        &self,
        stream: std::os::fd::OwnedFd,
        focus: Option<(&str, &Anchor)>,
        deadline: Instant,
        cancellation: &Cancellation,
    ) -> Result<PdfInspection, BuildError> {
        self.inspect(
            None,
            Some(InspectionRaster::Stream(stream, focus)),
            deadline,
            cancellation,
        )
    }

    fn inspect(
        &self,
        bytes: Option<&[u8]>,
        preview: Option<InspectionRaster<'_>>,
        deadline: Instant,
        cancellation: &Cancellation,
    ) -> Result<PdfInspection, BuildError> {
        let started = Instant::now();
        if bytes.is_some_and(|bytes| bytes.is_empty() || bytes.len() > wire::PDF_CAP) {
            return Err(BuildError::new(
                Stage::Pdf,
                ErrorCode::InvalidPdf,
                "invalid PDF byte length",
            ));
        }
        let work = self.job_dir("hlatex-pdf-")?;
        let src = work.path().join("input");
        fs::create_dir(&src).map_err(storage_error)?;
        fs::set_permissions(&src, Permissions::from_mode(0o755)).map_err(storage_error)?;
        if let Some(bytes) = bytes {
            fs::write(src.join("candidate.pdf"), bytes).map_err(storage_error)?;
        }
        let limits = JobLimits {
            cpus: 1,
            memory_bytes: 512 * MIB,
            processes: 32,
            scratch_bytes: if preview.is_some() { 128 } else { 32 } * MIB,
            wall_ms: if preview.is_some() { 7500 } else { 5000 },
        };
        let deadline = deadline.min(Instant::now() + Duration::from_millis(limits.wall_ms));
        let combined = preview.is_some();
        let mut stdin = std::process::Stdio::null();
        let mut focus = None;
        let (spec, cap) = if let Some(preview) = preview {
            let (argument, map_mode, reuse_page) = match preview {
                InspectionRaster::File(synctex, argument, anchor, reuse_page) => {
                    fs::write(src.join("candidate.synctex.gz"), synctex).map_err(storage_error)?;
                    focus = anchor;
                    (argument, "file", reuse_page.unwrap_or(0))
                }
                InspectionRaster::Stream(stream, Some((argument, anchor))) => {
                    stdin = std::process::Stdio::from(stream);
                    focus = Some(anchor);
                    (argument, "pdf-map", 0)
                }
                InspectionRaster::Stream(stream, None) => {
                    stdin = std::process::Stdio::from(stream);
                    ("", "pdf", 0)
                }
            };
            let control = work.path().join("control");
            fs::create_dir(&control).map_err(storage_error)?;
            fs::set_permissions(&control, Permissions::from_mode(0o755)).map_err(storage_error)?;
            fs::write(control.join("render.sh"), preview::RENDER_SCRIPT).map_err(storage_error)?;
            fs::write(
                control.join("inspect.sh"),
                include_bytes!("inspect_preview.sh"),
            )
            .map_err(storage_error)?;
            (
                self.spec(
                    &src,
                    Some(&control),
                    &[
                        "/bin/sh",
                        "/mnt/inspect.sh",
                        "/src/candidate.pdf",
                        argument,
                        report::LAST_PAGE_ARGUMENT,
                        map_mode,
                        &reuse_page.to_string(),
                    ],
                    limits,
                ),
                wire::PDFINFO_CAP + wire::RASTER_CAP + 1024,
            )
        } else {
            (
                self.spec(
                    &src,
                    None,
                    &[
                        "/usr/bin/pdfinfo",
                        "-box",
                        "-f",
                        "1",
                        "-l",
                        report::LAST_PAGE_ARGUMENT,
                        "/src/candidate.pdf",
                    ],
                    limits,
                ),
                wire::PDFINFO_CAP,
            )
        };
        let job = self.launch_with_stdin(
            work,
            spec,
            limits,
            deadline,
            cancellation,
            (cap, stdin, None),
        )?;
        let result = check_stop(job)?;
        let Stop::Exited(status) = result.stop else {
            unreachable!("checked exit status")
        };
        if combined && status.code() == Some(124) {
            return Err(runner_error(
                ErrorCode::TimeLimit,
                "isolated PDF inspection timed out",
            ));
        }
        if !status.success() {
            return Err(BuildError::new(
                Stage::Pdf,
                ErrorCode::InvalidPdf,
                format!(
                    "isolated PDF inspection failed: {}",
                    String::from_utf8_lossy(&result.stderr.data),
                ),
            ));
        }
        if result.stdout.truncated {
            return Err(BuildError::new(
                Stage::Pdf,
                ErrorCode::OutputLimit,
                "PDF metadata exceeds the inspection limit",
            ));
        }
        crate::timing::elapsed("sandbox.inspect_pdf", started);
        let (pages, raster) = if combined {
            let data = &result.stdout.data;
            let frames = wire::parse(data)?;
            if frames.limited == Some("pdfinfo") {
                return Err(BuildError::new(
                    Stage::Pdf,
                    ErrorCode::OutputLimit,
                    "PDF metadata exceeds the inspection limit",
                ));
            }
            let info = frames.files.get("pdfinfo").ok_or_else(|| {
                BuildError::new(Stage::Pdf, ErrorCode::InvalidPdf, "missing PDF metadata")
            })?;
            let pages = report::pdf_pages(&data[info.clone()])?;
            let raster = frames
                .files
                .get("raster")
                .and_then(|range| preview::split_raster(&data[range.clone()]).ok())
                .filter(|(page, _)| *page <= pages.len());
            (pages, raster)
        } else {
            (report::pdf_pages(&result.stdout.data)?, None)
        };
        let (raster, matched_page) = match raster {
            Some((page, [])) => (None, Some(page)),
            Some((page, payload)) => (
                preview::decode_raster(page, payload, focus, started, true).ok(),
                None,
            ),
            None => (None, None),
        };
        Ok(PdfInspection {
            pages,
            raster,
            matched_page,
        })
    }

    fn launch(
        &self,
        work: TempDir,
        spec: Value,
        limits: JobLimits,
        deadline: Instant,
        cancellation: &Cancellation,
        stdout_cap: usize,
    ) -> Result<JobResult, BuildError> {
        self.launch_with_stdin(
            work,
            spec,
            limits,
            deadline,
            cancellation,
            (stdout_cap, std::process::Stdio::null(), None),
        )
    }

    fn launch_with_stdin(
        &self,
        work: TempDir,
        spec: Value,
        limits: JobLimits,
        deadline: Instant,
        cancellation: &Cancellation,
        (stdout_cap, stdin, observe): (usize, std::process::Stdio, Option<OutputObserver<'_>>),
    ) -> Result<JobResult, BuildError> {
        cancellation.check()?;
        if Instant::now() >= deadline {
            return Err(runner_error(
                ErrorCode::TimeLimit,
                "job deadline reached before sandbox launch",
            ));
        }
        if self.runtime.has_unconfirmed_job() {
            return Err(runner_error(
                ErrorCode::CleanupFailed,
                "previous sandbox teardown is unconfirmed",
            ));
        }
        fs::write(
            work.path().join("config.json"),
            serde_json::to_vec(&spec).map_err(storage_error)?,
        )
        .map_err(storage_error)?;
        let name = work
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .expect("generated bundle name");
        let result = Job {
            runtime: &self.runtime,
            bundle: work.path(),
            unit: name,
            limits,
        }
        .run(
            deadline,
            cancellation,
            (stdout_cap, observe),
            wire::LOG_CAP,
            stdin,
        );
        if result
            .as_ref()
            .is_err_and(|error| error.code == ErrorCode::CleanupFailed)
        {
            self.runtime.preserve();
            let kept = work.keep();
            return Err(runner_error(
                ErrorCode::CleanupFailed,
                format!(
                    "{}. Preserved bundle at {}",
                    result.err().expect("cleanup error"),
                    kept.display(),
                ),
            ));
        }
        result
    }

    fn spec(
        &self,
        source: &Path,
        control: Option<&Path>,
        args: &[&str],
        limits: JobLimits,
    ) -> Value {
        let tmp_size = 16 * MIB;
        let mut mounts = vec![
            json!({"destination":"/proc","type":"proc","source":"proc",
                "options":["nosuid","noexec","nodev","ro"]}),
            bind(source, "/src"),
            tmpfs("/tmp", tmp_size),
            tmpfs("/out", limits.scratch_bytes - tmp_size),
        ];
        if let Some(path) = control {
            mounts.push(bind(path, "/mnt"));
        }
        let mut spec = json!({
            "ociVersion": "1.0.2",
            "root": {"path": self.runtime.rootfs, "readonly": true},
            "process": {
                "terminal": false, "cwd": "/src", "noNewPrivileges": true,
                "user": {"uid": 65534, "gid": 65534},
                "capabilities": {"bounding":[],"effective":[],"inheritable":[],"permitted":[],"ambient":[]},
                "rlimits": [
                    {"type":"RLIMIT_NPROC","soft":limits.processes,"hard":limits.processes},
                    {"type":"RLIMIT_CORE","soft":0,"hard":0},
                    {"type":"RLIMIT_FSIZE","soft":wire::PDF_CAP,"hard":wire::PDF_CAP}
                ],
                "env": [
                    "PATH=/usr/bin:/bin", "HOME=/nonexistent", "LC_ALL=C", "TZ=UTC",
                    "TEXMFHOME=/nonexistent", "TEXMFVAR=/nonexistent", "TEXMFCONFIG=/nonexistent",
                    "TEXMFCNF=/etc/texmf/web2c:/usr/share/texlive/texmf-dist/web2c",
                    format!("TEXFORMATS={}", self.profile.format_path().rsplit_once('/').expect("format path").0),
                    "TEXMFCACHE=/out", "TEXMFOUTPUT=/out",
                    "MKTEXFMT=0", "openout_any=p", "TMPDIR=/tmp", "XDG_CACHE_HOME=/tmp/hlatex-cache",
                    format!("SOURCE_DATE_EPOCH={}", FIXED_CLOCK.source_date_epoch),
                    "FORCE_SOURCE_DATE=1"
                ],
                "args": args,
            },
            "mounts": mounts,
            "linux": {"namespaces":[{"type":"mount"},{"type":"pid"},{"type":"ipc"},{"type":"uts"},{"type":"network"}]}
        });
        if let Some(inputs) = &self.runtime.xelatex_inputs {
            spec["process"]["env"]
                .as_array_mut()
                .expect("generated environment")
                .push(json!(format!("TEXINPUTS_xelatex={inputs}")));
        }
        spec
    }
}

fn bind(source: &Path, dest: &str) -> Value {
    json!({"destination":dest,"type":"bind","source":source,
           "options":["bind","ro","nodev","nosuid","noexec"]})
}

fn tmpfs(dest: &str, bytes: u64) -> Value {
    json!({"destination":dest,"type":"tmpfs","source":"tmpfs",
        "options":["noexec","nosuid","nodev","mode=1777",format!("size={bytes}")]})
}

fn check_stop(job: JobResult) -> Result<supervise::Captured, BuildError> {
    match job.captured.stop {
        Stop::Cancelled => Err(runner_error(ErrorCode::Cancelled, "job was cancelled")),
        Stop::Deadline => Err(runner_error(
            ErrorCode::TimeLimit,
            "sandbox deadline reached",
        )),
        Stop::Exited(_) if job.oom => Err(runner_error(
            ErrorCode::ResourceLimit,
            "cgroup memory limit was reached",
        )),
        Stop::Exited(_) if job.task_limit => Err(runner_error(
            ErrorCode::ResourceLimit,
            "cgroup host task limit was reached",
        )),
        Stop::Exited(_) => Ok(job.captured),
    }
}

fn capture_control(work: &Path) -> Result<PathBuf, BuildError> {
    let mounts = work.join("control");
    fs::create_dir(&mounts).map_err(storage_error)?;
    fs::set_permissions(&mounts, Permissions::from_mode(0o755)).map_err(storage_error)?;
    for (name, script) in [
        ("capture.sh", CAPTURE_SCRIPT.as_bytes()),
        ("emit.pl", include_bytes!("emit.pl").as_slice()),
    ] {
        let path = mounts.join(name);
        fs::write(&path, script).map_err(storage_error)?;
        fs::set_permissions(&path, Permissions::from_mode(0o444)).map_err(storage_error)?;
    }
    Ok(mounts)
}

fn completed(job: JobResult) -> Result<supervise::Captured, BuildError> {
    let captured = check_stop(job)?;
    if matches!(captured.stop, Stop::Exited(status) if status.success()) {
        return Ok(captured);
    }
    Err(runner_error(
        ErrorCode::SandboxFailed,
        format!(
            "gVisor pass failed: {}",
            String::from_utf8_lossy(&captured.stderr.data),
        ),
    ))
}

fn storage_error(error: impl std::fmt::Display) -> BuildError {
    runner_error(ErrorCode::StorageError, error.to_string())
}

fn runner_error(code: ErrorCode, message: impl Into<String>) -> BuildError {
    BuildError::new(Stage::Runner, code, message)
}

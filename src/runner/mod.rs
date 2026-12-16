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
use crate::snapshot::Snapshot;

pub(crate) use checkpoint::{
    Checkpoint, CheckpointFrame, CheckpointInput, MAX_SOURCE as MAX_CHECKPOINT_SOURCE,
};
pub(crate) use feedback::Feedback;
use image::{Runtime, private_dir_in};
pub(crate) use preview::RasterWorker;
pub use preview::{Anchor, PreviewImage, RenderedPage};
pub use report::{Access, Artifact, Dependency, Origin, Page};
use supervise::{Job, JobResult, Stop};
#[cfg(feature = "texyon-preview")]
pub(crate) use texyon::Texyon;

const CAPTURE_SCRIPT: &str = include_str!("capture.sh");
const MIB: u64 = 1024 * 1024;
const PDFINFO_CAP: usize = 4 * 1024 * 1024;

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
        if let Ok(mut usage) = self.usage.lock() {
            usage.sandbox_jobs = usage.sandbox_jobs.saturating_add(1);
            usage.sampled_jobs = usage.sampled_jobs.saturating_add(u64::from(sampled));
            usage.sandbox_cpu_us = usage.sandbox_cpu_us.saturating_add(cpu_us);
            usage.sandbox_peak_memory_bytes = usage.sandbox_peak_memory_bytes.max(memory_bytes);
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
    raster: Option<(Arc<Vec<u8>>, Range<usize>)>,
    raster_timing: Option<(u64, u64)>,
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

pub struct Runner {
    profile: Profile,
    runtime: Arc<Runtime>,
    jobs: PathBuf,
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
        render_anchor: Option<&str>,
    ) -> Result<TexPass, BuildError> {
        let manifest = snapshot.manifest();
        manifest.validate(&self.profile)?;
        let work = self.job_dir("hlatex-pass-")?;
        let source = work.path().join("project");
        let materialize = Instant::now();
        snapshot.materialize(&source)?;
        crate::timing::elapsed("sandbox.materialize", materialize);
        let mounts = work.path().join("control");
        fs::create_dir(&mounts).map_err(storage_error)?;
        fs::set_permissions(&mounts, Permissions::from_mode(0o755)).map_err(storage_error)?;
        fs::write(mounts.join("capture.sh"), CAPTURE_SCRIPT).map_err(storage_error)?;
        fs::set_permissions(mounts.join("capture.sh"), Permissions::from_mode(0o444))
            .map_err(storage_error)?;
        if let Some(state) = feedback {
            state.materialize(&mounts.join("seed"), snapshot)?;
        }
        let root = &manifest.root;
        let stem = root.strip_suffix(".tex").expect("validated root");
        let main = format!("./{root}");
        let engine = format!("/usr/bin/{}", self.profile.engine());
        let format = format!("-fmt={}", self.profile.engine());
        let mode = match (render_anchor, feedback.is_some()) {
            (Some(_), true) => "preview-seeded",
            (Some(_), false) => "preview",
            (None, true) => "build",
            (None, false) => "pass",
        };
        let mut arguments = vec!["/bin/sh", "/mnt/capture.sh", stem, mode];
        if let Some(anchor) = render_anchor {
            fs::write(mounts.join("render.sh"), preview::RENDER_SCRIPT).map_err(storage_error)?;
            arguments.push(anchor);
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
        if render_anchor.is_some() && self.profile.engine() == "xelatex" {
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
        let spec = self.spec(&source.join("src"), Some(&mounts), &arguments, limits);
        let cap = if render_anchor.is_some() {
            wire::RASTER_CAP + 16 * MIB as usize
        } else {
            wire::WIRE_CAP
        };
        let launch = Instant::now();
        let job = self.launch(work, spec, limits, deadline, cancellation, cap)?;
        crate::timing::elapsed(
            if render_anchor.is_some() {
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
        if let Some(name) = frames.limited {
            return Err(runner_error(
                ErrorCode::OutputLimit,
                format!("the {name} artifact exceeded its byte limit"),
            ));
        }
        if render_anchor.is_some() {
            let range = frames.files.get("raster").ok_or_else(|| {
                let details = frames
                    .files
                    .get("raster-error")
                    .map(|range| String::from_utf8_lossy(&bytes[range.clone()]))
                    .unwrap_or_default();
                BuildError::new(
                    Stage::Pdf,
                    ErrorCode::InvalidPdf,
                    format!("page mapping or rasterization failed: {}", details.trim()),
                )
            })?;
            return Ok(TexPass {
                artifacts: vec![],
                dependencies: vec![],
                feedback: Feedback::default(),
                raster: Some((bytes.clone(), range.clone())),
                raster_timing: frames
                    .files
                    .get("timing")
                    .and_then(|range| preview::sandbox_timings(&bytes[range.clone()])),
            });
        }
        let mut artifacts = Vec::new();
        for name in ["pdf", "log", "fls", "synctex", "stdout", "stderr"] {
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
            artifacts.push(Artifact::new(name, range.clone(), &bytes));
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
            let range = frames.files.get("feedback").ok_or_else(|| {
                runner_error(
                    ErrorCode::SandboxFailed,
                    "sandbox did not produce feedback state",
                )
            })?;
            let next = Feedback::from_tar(&bytes[range.clone()], snapshot)?;
            next.check_paths(&dependencies, stem, self.profile.engine() == "lualatex")?;
            next
        } else {
            Feedback::default()
        };
        Ok(TexPass {
            artifacts,
            dependencies,
            feedback,
            raster: None,
            raster_timing: None,
        })
    }

    pub(crate) fn helper(
        &self,
        helper: Helper,
        snapshot: &Snapshot,
        feedback: &mut Feedback,
        limits: JobLimits,
        deadline: Instant,
        cancellation: &Cancellation,
    ) -> Result<(), BuildError> {
        let work = self.job_dir("hlatex-helper-")?;
        let source = work.path().join("project");
        snapshot.materialize(&source)?;
        let mounts = work.path().join("control");
        fs::create_dir(&mounts).map_err(storage_error)?;
        fs::set_permissions(&mounts, Permissions::from_mode(0o755)).map_err(storage_error)?;
        fs::write(mounts.join("capture.sh"), CAPTURE_SCRIPT).map_err(storage_error)?;
        fs::set_permissions(mounts.join("capture.sh"), Permissions::from_mode(0o444))
            .map_err(storage_error)?;
        feedback.materialize(&mounts.join("seed"), snapshot)?;
        let stem = snapshot
            .manifest()
            .root
            .strip_suffix(".tex")
            .expect("validated root");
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
        let mut arguments = vec!["/bin/sh", "/mnt/capture.sh", stem, mode, executable];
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
        let mut spec = self.spec(&source.join("src"), Some(&mounts), &arguments, limits);
        let env = spec["process"]["env"]
            .as_array_mut()
            .expect("generated environment");
        env.extend([
            json!("BIBINPUTS=/src"),
            json!("BSTINPUTS=/src:"),
            json!("INDEXSTYLE=/src"),
        ]);
        let job = self.launch(
            work,
            spec,
            limits,
            deadline,
            cancellation,
            wire::FEEDBACK_CAP + 3 * (wire::LOG_CAP + 1) + 1024,
        )?;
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
        if bytes.is_empty() || bytes.len() > wire::PDF_CAP {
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
        fs::write(src.join("candidate.pdf"), bytes).map_err(storage_error)?;
        let limits = JobLimits {
            cpus: 1,
            memory_bytes: 512 * MIB,
            processes: 32,
            scratch_bytes: 32 * MIB,
            wall_ms: 5000,
        };
        let deadline = deadline.min(Instant::now() + Duration::from_millis(limits.wall_ms));
        let spec = self.spec(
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
        );
        let job = self.launch(work, spec, limits, deadline, cancellation, PDFINFO_CAP)?;
        let result = check_stop(job)?;
        let Stop::Exited(status) = result.stop else {
            unreachable!("checked exit status")
        };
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
        report::pdf_pages(&result.stdout.data)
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
        .run(deadline, cancellation, stdout_cap, wire::LOG_CAP);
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
        json!({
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
        })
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

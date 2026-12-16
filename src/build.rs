//! Bounded LaTeX convergence and verified PDF export.

use std::collections::HashSet;
use std::path::Path;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::export;
use crate::model::{BuildError, ErrorCode, IdentityHash, Location, Sha256Digest, Stage};
use crate::profile::{LIMITS, verification_timeout};
use crate::runner::{Artifact, Cancellation, Dependency, Feedback, Helper, Page, Runner};
use crate::snapshot::Snapshot;

const MAX_PASSES: u32 = 6;
const MAX_HELPER_LAUNCHES: u32 = 8;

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
    hash.field(include_bytes!("runner/mod.rs"));
    hash.field(include_bytes!("runner/feedback.rs"));
    hash.finish()
}

pub(crate) fn converge(
    runner: &Runner,
    snapshot: &Snapshot,
    cancellation: &Cancellation,
) -> Result<Candidate, BuildError> {
    converge_observed(runner, snapshot, cancellation, |_| {})
}

pub(crate) fn converge_observed(
    runner: &Runner,
    snapshot: &Snapshot,
    cancellation: &Cancellation,
    first_pass: impl FnOnce(&Artifact),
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
    let mut first_pass = Some(first_pass);
    for pass in 1..=MAX_PASSES {
        cancellation.check()?;
        let started = Instant::now();
        let turn = runner
            .tex(
                snapshot,
                Some(&state),
                limits,
                job_deadline(),
                cancellation,
                None,
            )
            .map_err(|mut error| {
                error.pass = Some(pass);
                error
            })?;
        let log = &turn.artifacts[1];
        if log.truncated {
            return Err(failure(
                ErrorCode::OutputLimit,
                pass,
                "the log exceeded the strict diagnostics limit",
            ));
        }
        let diagnostics = diagnostics(log.bytes(), pass)?;
        if let Some(first_pass) = first_pass.take() {
            first_pass(&turn.artifacts[0]);
        }
        for dependency in turn.dependencies {
            if known.insert((
                dependency.access,
                dependency.origin,
                dependency.path.clone(),
            )) {
                dependencies.push(dependency);
            }
        }
        let mut next = turn.feedback;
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
        let mut helpers = Vec::new();
        for (index, (backend, extension)) in [
            (Helper::Bibtex, "bbl"),
            (Helper::Biber, "bbl"),
            (Helper::Makeindex, "ind"),
        ]
        .into_iter()
        .enumerate()
        {
            if let Some(key) = keys[index]
                && (previous_helpers[index] != Some(key)
                    || helper_outputs[index].is_none()
                    || helper_outputs[index] != next.helper_output(stem, extension))
            {
                if helper_launches == MAX_HELPER_LAUNCHES {
                    return Err(failure(
                        ErrorCode::PassLimit,
                        pass,
                        "verification exceeded eight helper launches",
                    ));
                }
                helper_launches += 1;
                runner
                    .helper(
                        backend,
                        snapshot,
                        &mut next,
                        limits,
                        job_deadline(),
                        cancellation,
                    )
                    .map_err(|mut error| {
                        error.pass = Some(pass);
                        error
                    })?;
                helper_outputs[index] = next.helper_output(stem, extension);
                helpers.push(backend);
            }
        }
        previous_helpers = keys;
        let mut identity = IdentityHash::new(b"hlatex/helper-state/v1");
        for key in keys {
            identity.field(key.as_ref().map_or(&[][..], |sha| &sha.bytes()[..]));
        }
        let digest = next.digest(keys.iter().any(Option::is_some).then(|| identity.finish()));
        let ran = !helpers.is_empty();
        trace.push(PassTrace {
            number: pass,
            elapsed_ms: started.elapsed().as_millis() as u64,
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
                let mut artifacts = turn.artifacts.into_iter();
                let pdf = artifacts.next().expect("TeX pass contains a PDF");
                let synctex = artifacts.nth(2).expect("TeX pass contains a source map");
                let pages = runner.inspect_pdf(pdf.bytes(), deadline, cancellation)?;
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
                return Ok(Candidate {
                    manifest,
                    pdf,
                    synctex,
                    feedback: next,
                });
            }
        }
        if !seen.insert(digest) {
            return Err(failure(
                ErrorCode::NonConvergent,
                pass,
                "TeX feedback repeated with work still pending",
            ));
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

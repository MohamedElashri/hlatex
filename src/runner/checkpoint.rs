use std::fs::{self, Permissions};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::time::{Duration, Instant};

use serde_json::json;

use crate::model::{BuildError, ErrorCode};
use crate::profile::JobLimits;
use crate::snapshot::{Snapshot, portable_relative};

use super::preview::{MAX_RGB_PIXELS, encode_rgb_image, rendered_png, source_column};
use super::supervise::Resident;
use super::{Anchor, Cancellation, Feedback, RenderedPage, Runner, runner_error, storage_error};

const GATE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/checkpoint_gate.so"));
pub(crate) const MAX_SOURCE: usize = 2 * 1024 * 1024;

pub(crate) struct CheckpointInput<'a> {
    pub snapshot: &'a Snapshot,
    pub wrapper: Vec<u8>,
    pub chapter: &'a str,
    pub prefix_bytes: usize,
    pub feedback: Option<&'a Feedback>,
    pub title: bool,
}

pub(crate) struct Checkpoint {
    worker: Resident,
    previous_page: u32,
    expires: Instant,
    title: bool,
}

pub(crate) struct CheckpointFrame {
    pub(crate) page: usize,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) pixels: Vec<u8>,
}

impl Runner {
    pub(crate) fn supports_checkpoint(&self) -> bool {
        !GATE.is_empty() && self.profile().id() == "tl-xe-academic-1"
    }

    pub(crate) fn start_checkpoint(
        &self,
        input: CheckpointInput<'_>,
        limits: JobLimits,
        cancellation: &Cancellation,
    ) -> Result<Checkpoint, BuildError> {
        cancellation.check()?;
        if self.runtime.has_unconfirmed_job() {
            return Err(runner_error(
                ErrorCode::CleanupFailed,
                "previous sandbox teardown is unconfirmed",
            ));
        }
        if !self.supports_checkpoint() || !portable_relative(input.chapter) {
            return Err(protocol_error(
                "checkpoint profile or chapter is unsupported",
            ));
        }
        let contents = input
            .snapshot
            .file(input.chapter)
            .ok_or_else(|| protocol_error("checkpoint chapter is absent"))?;
        let prefix = contents
            .get(..input.prefix_bytes)
            .filter(|prefix| contents.len() <= MAX_SOURCE && prefix.ends_with(b"\n"))
            .ok_or_else(|| protocol_error("checkpoint is outside a complete source line"))?;
        let work = self.job_dir("hlatex-checkpoint-")?;
        let staged = work.path().join("project");
        // The ordinary draft was generated with a direct LaTeX \input. At the
        // boundary, the chapter only contains its immutable prefix, so use the
        // primitive input here to bypass LaTeX's file-size lookup before opening.
        let suffix = format!("\\input{{{}}}\n\\end{{document}}\n", input.chapter);
        let mut wrapper = input
            .wrapper
            .strip_suffix(suffix.as_bytes())
            .ok_or_else(|| protocol_error("unexpected chapter draft entry point"))?
            .to_vec();
        wrapper.extend_from_slice(
            format!(
                "\\csname @@input\\endcsname \"{}\"\\relax\n\\end{{document}}\n",
                input.chapter
            )
            .as_bytes(),
        );
        let draft = input.snapshot.preview_root(wrapper, self.profile())?;
        draft.materialize(&staged)?;
        let source = staged.join("src");
        let chapter = source.join(input.chapter);
        fs::remove_file(&chapter).map_err(storage_error)?;
        symlink("/out/hlatex-body.tex", chapter).map_err(storage_error)?;

        let control = work.path().join("control");
        let helpers = work.path().join("helpers");
        for dir in [&control, &helpers] {
            fs::create_dir(dir).map_err(storage_error)?;
            fs::set_permissions(dir, Permissions::from_mode(0o755)).map_err(storage_error)?;
        }
        fs::write(helpers.join("checkpoint_gate.so"), GATE).map_err(storage_error)?;
        fs::write(control.join("prefix.tex"), prefix).map_err(storage_error)?;
        fs::write(
            control.join("drive.sh"),
            include_bytes!("checkpoint_start.sh"),
        )
        .map_err(storage_error)?;
        if let Some(feedback) = input.feedback {
            let seed = control.join("seed");
            fs::create_dir(&seed).map_err(storage_error)?;
            for (name, contents) in feedback.files() {
                if name.contains('/') {
                    return Err(protocol_error("checkpoint feedback contains nested files"));
                }
                fs::write(seed.join(name), contents).map_err(storage_error)?;
            }
        }
        let root = &draft.manifest().root;
        let stem = root.strip_suffix(".tex").expect("validated root");
        let mut spec = self.spec(
            &source,
            Some(&control),
            &[
                "/bin/sh",
                "/mnt/drive.sh",
                root,
                stem,
                &format!("/src/{}", input.chapter),
                if input.title { "1" } else { "0" },
            ],
            limits,
        );
        let mounts = spec["mounts"].as_array_mut().expect("OCI mounts");
        let scratch = mounts
            .iter_mut()
            .find(|mount| mount["destination"] == "/tmp")
            .expect("guest temp mount");
        scratch["options"]
            .as_array_mut()
            .expect("temp options")
            .push(json!("ro"));
        mounts.push(json!({
            "destination": "/opt", "type": "bind", "source": helpers,
            "options": ["bind", "ro", "nosuid", "nodev"],
        }));
        fs::write(
            work.path().join("config.json"),
            serde_json::to_vec(&spec).map_err(storage_error)?,
        )
        .map_err(storage_error)?;
        let expires = Instant::now() + Duration::from_secs(110);
        let mut worker = Resident::start(self.runtime.clone(), work, limits)?;
        let mut ready = [0; 6];
        worker.read(
            &mut ready,
            Instant::now() + Duration::from_secs(10),
            cancellation,
        )?;
        if &ready != b"READY\n" {
            return Err(protocol_error("invalid checkpoint readiness marker"));
        }
        Ok(Checkpoint {
            worker,
            previous_page: 0,
            expires,
            title: input.title,
        })
    }
}

impl Checkpoint {
    pub(crate) fn expired(&self) -> bool {
        Instant::now() >= self.expires
    }

    pub(crate) fn render(
        &mut self,
        source: &[u8],
        prefix_bytes: usize,
        anchor: &Anchor,
        budget: Duration,
        cancellation: &Cancellation,
        request: Option<&Cancellation>,
    ) -> Result<Option<RenderedPage>, BuildError> {
        let started = Instant::now();
        let Some(frame) =
            self.render_frame(source, prefix_bytes, anchor, budget, cancellation, request)?
        else {
            return Ok(None);
        };
        let encoding = Instant::now();
        let png = encode_rgb_image(frame.width, frame.height, &frame.pixels)?;
        let mut page = rendered_png(
            frame.page,
            png,
            (!self.title).then_some(anchor),
            started,
            true,
            Some(encoding.elapsed().as_millis() as u64),
        )?;
        page.unit = (!self.title).then(|| anchor.path.clone());
        page.title_draft = self.title;
        page.chapter_draft = !self.title;
        page.checkpoint = true;
        Ok(Some(page))
    }

    pub(crate) fn render_frame(
        &mut self,
        source: &[u8],
        prefix_bytes: usize,
        anchor: &Anchor,
        budget: Duration,
        cancellation: &Cancellation,
        request: Option<&Cancellation>,
    ) -> Result<Option<CheckpointFrame>, BuildError> {
        let started = Instant::now();
        let deadline = started + budget;
        let column = source_column(anchor, Some(source))? as u32;
        let tail = source
            .get(prefix_bytes..)
            .filter(|tail| !tail.is_empty() && tail.len() + prefix_bytes <= MAX_SOURCE)
            .ok_or_else(|| protocol_error("checkpoint tail is empty or oversized"))?;
        let mut packet = Vec::with_capacity(tail.len() + 16);
        for word in [tail.len() as u32, self.previous_page, anchor.line, column] {
            packet.extend_from_slice(&word.to_ne_bytes());
        }
        packet.extend_from_slice(tail);
        self.worker.send(&packet, deadline, cancellation)?;
        self.worker.observe_request(request);

        let frame = self.line(6, deadline, cancellation)?;
        crate::timing::elapsed("checkpoint.replay_to_raster_header", started);
        if frame == b"MISS\n" {
            self.worker.observe_request(None);
            self.worker.trace_checkpoint_timings();
            return Ok(None);
        }
        let page = std::str::from_utf8(&frame[..frame.len() - 1])
            .ok()
            .and_then(|line| line.parse::<u32>().ok())
            .filter(|page| (1..=10_000).contains(page))
            .ok_or_else(|| protocol_error("checkpoint page number is invalid"))?;
        let magic = self.line(3, deadline, cancellation)?;
        let geometry = self.line(16, deadline, cancellation)?;
        let depth = self.line(4, deadline, cancellation)?;
        let dimensions = std::str::from_utf8(&geometry[..geometry.len() - 1])
            .ok()
            .and_then(|size| size.split_once(' '))
            .and_then(|(w, h)| Some((w.parse::<u64>().ok()?, h.parse::<u64>().ok()?)));
        let Some((width, height)) = dimensions.filter(|(w, h)| {
            (1..4096).contains(w) && (1..4096).contains(h) && w * h <= MAX_RGB_PIXELS
        }) else {
            return Err(protocol_error("checkpoint RGB geometry is unsupported"));
        };
        if magic != b"P6\n" || depth != b"255\n" {
            return Err(protocol_error("checkpoint returned an invalid RGB header"));
        }
        let mut pixels = vec![0; (width * height * 3) as usize];
        let transfer = Instant::now();
        self.worker.read(&mut pixels, deadline, cancellation)?;
        crate::timing::elapsed("checkpoint.raster_transfer", transfer);
        let mut done = [0; 5];
        let rollback = Instant::now();
        self.worker.read(&mut done, deadline, cancellation)?;
        crate::timing::elapsed("checkpoint.rollback", rollback);
        self.worker.observe_request(None);
        if &done != b"DONE\n" {
            return Err(protocol_error(
                "checkpoint did not confirm output restoration",
            ));
        }
        self.worker.trace_checkpoint_timings();
        if request.is_some_and(Cancellation::is_cancelled) {
            return Ok(None);
        }
        self.previous_page = page;
        Ok(Some(CheckpointFrame {
            page: page as usize,
            width: width as u32,
            height: height as u32,
            pixels,
        }))
    }
    fn line(
        &mut self,
        cap: usize,
        deadline: Instant,
        cancellation: &Cancellation,
    ) -> Result<Vec<u8>, BuildError> {
        let mut line = Vec::with_capacity(cap);
        for _ in 0..cap {
            let mut byte = [0];
            self.worker.read(&mut byte, deadline, cancellation)?;
            line.push(byte[0]);
            if byte[0] == b'\n' {
                return Ok(line);
            }
        }
        Err(protocol_error(
            "checkpoint line exceeded its protocol limit",
        ))
    }
}

fn protocol_error(message: &str) -> BuildError {
    runner_error(ErrorCode::InvalidPdf, message)
}

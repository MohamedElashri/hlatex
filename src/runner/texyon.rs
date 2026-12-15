use std::collections::BTreeMap;
use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_bytes::ByteBuf;
use serde_json::{Value, json};

use crate::model::{BuildError, ErrorCode};
use crate::profile::{FIXED_CLOCK, JobLimits};
use crate::snapshot::Snapshot;

use super::preview::MAX_RGB_PIXELS;
use super::supervise::Resident;
use super::{Anchor, Cancellation, PreviewImage, Runner, runner_error, storage_error};

const ENGINE: &str = "/usr/libexec/hlatex/texyon-support/engine";
const SCALE: f64 = 96.0 / 72.0;
const MAX_REPLY: usize = 32 * 1024 * 1024;
const MAX_PAGES: usize = 10_000;

pub(crate) struct Texyon {
    worker: Resident,
    primary: String,
    chapter: String,
    source: String,
    revision: u64,
    page: Option<usize>,
    page_count: usize,
    surfaces: BTreeMap<usize, Surface>,
    errors: Vec<bool>,
    qualified: bool,
    timings: bool,
    expires: Instant,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Reply {
    status: String,
    #[serde(default)]
    published: bool,
    #[serde(default)]
    tail_pending: bool,
    unsupported_pages: Option<usize>,
    outcome: Option<String>,
    aborted: Option<String>,
    message: Option<String>,
    diagnostics: Option<DiagnosticPatch>,
    #[serde(default)]
    messages: Vec<String>,
    #[serde(default)]
    changed: Vec<usize>,
    #[serde(default)]
    page_count: usize,
    tex_ms: Option<f64>,
    analyze_ms: Option<f64>,
    render_ms: Option<f64>,
    rect: Option<SearchRect>,
    #[serde(default)]
    rasters: Vec<Raster>,
    #[serde(default)]
    pages: Vec<Raster>,
}

#[derive(Deserialize)]
struct DiagnosticPatch {
    keep: usize,
    append: Vec<Diagnostic>,
}

#[derive(Deserialize)]
struct Diagnostic {
    severity: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchRect {
    page_index: usize,
}

#[derive(Deserialize)]
struct Raster {
    index: usize,
    data: ByteBuf,
    region: Option<Region>,
}

#[derive(Deserialize)]
struct Region {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

struct Surface {
    index: usize,
    pixels: Arc<[u8]>,
    width: u32,
    height: u32,
}

impl Runner {
    pub(crate) fn supports_texyon(&self) -> bool {
        self.profile.id() == "tl-xe-academic-1"
            && self.runtime.rootfs.join(&ENGINE[1..]).is_file()
            && self
                .runtime
                .rootfs
                .join("usr/libexec/hlatex/texyon-support/pack/manifest.json")
                .is_file()
    }

    pub(crate) fn start_texyon(
        &self,
        snapshot: &Snapshot,
        wrapper: Vec<u8>,
        focus: &Anchor,
        limits: JobLimits,
        cancellation: &Cancellation,
    ) -> Result<Texyon, BuildError> {
        cancellation.check()?;
        if self.runtime.has_unconfirmed_job() || !self.supports_texyon() {
            return Err(protocol("TeXyoN runtime is unavailable"));
        }
        let draft = snapshot.preview_root(wrapper, self.profile())?;
        let chapter = focus.path.as_str();
        let primary = draft.manifest().root.clone();
        let primary_text = source_text(&draft, &primary)?;
        let source = source_text(&draft, chapter)?;
        let work = self.job_dir("hlatex-texyon-")?;
        let staged = work.path().join("project");
        draft.materialize(&staged)?;
        let control = work.path().join("control");
        fs::create_dir(&control).map_err(storage_error)?;
        fs::set_permissions(&control, Permissions::from_mode(0o755)).map_err(storage_error)?;
        let drive = control.join("drive.sh");
        fs::write(&drive, include_bytes!("texyon_start.sh")).map_err(storage_error)?;
        fs::set_permissions(&drive, Permissions::from_mode(0o444)).map_err(storage_error)?;
        let spec = self.spec(
            &staged.join("src"),
            Some(&control),
            &["/bin/sh", "/mnt/drive.sh"],
            limits,
        );
        fs::write(
            work.path().join("config.json"),
            serde_json::to_vec(&spec).map_err(storage_error)?,
        )
        .map_err(storage_error)?;
        let expires = Instant::now() + Duration::from_secs(110);
        let worker = Resident::start(self.runtime.clone(), work, limits)?;
        let mut preview = Texyon {
            worker,
            primary,
            chapter: chapter.to_owned(),
            source: source.to_owned(),
            revision: 0,
            page: None,
            page_count: 0,
            surfaces: BTreeMap::new(),
            errors: Vec::new(),
            qualified: false,
            timings: std::env::var_os("HLATEX_TEXYON_TIMING").is_some(),
            expires,
        };
        let deadline = Instant::now() + Duration::from_secs(12);
        let open = preview.request(
            &json!({
                "op": "open", "root": "/src", "primary": preview.primary,
                "format": "latex", "raster": true, "patches": true,
                "initialFocus": { "path": chapter, "line": focus.line },
                "exactViewport": true,
                "buildDate": FIXED_CLOCK.source_date_epoch
            }),
            deadline,
            cancellation,
        )?;
        if open.status != "ok" {
            return Err(open.failure("TeXyoN refused to open the preview"));
        }
        let initial = preview.request(
            &json!({
                "op": "compile",
                "files": preview.files(0),
                "texts": BTreeMap::from([(preview.primary.as_str(), primary_text), (chapter, source)]),
                "edits": {}, "viewport": [0, 0], "scale": 0.25
            }),
            deadline,
            cancellation,
        )?;
        preview.compiled(&initial)?;
        preview.finish_tail(initial.tail_pending, deadline, cancellation)?;
        if !preview.qualified {
            return Err(protocol(
                "initial TeXyoN draft reported errors or missing rendering resources",
            ));
        }
        Ok(preview)
    }
}

impl Texyon {
    pub(crate) fn expired(&self) -> bool {
        Instant::now() >= self.expires
    }

    pub(crate) fn prime(&mut self, focus: &Anchor, token: &Cancellation) -> Result<(), BuildError> {
        let deadline = Instant::now() + Duration::from_secs(2);
        let Some(page) = self.locate(focus, deadline, token)? else {
            return Ok(());
        };
        for index in page.saturating_sub(1)..=page + 1 {
            if index < self.page_count {
                self.full_rasters(&[index], deadline, token)?;
            }
        }
        self.page = Some(page);
        Ok(())
    }

    pub(crate) fn render(
        &mut self,
        source: &str,
        focus: &Anchor,
    ) -> Result<Option<(usize, PreviewImage)>, BuildError> {
        let deadline = Instant::now() + Duration::from_millis(450);
        // Drain the reply even when Scribe supersedes the request. The next
        // generation can then reuse the session and follow up on its new state.
        let token = Cancellation::default();
        let mut edited = None;
        if source != self.source {
            let revision = self.revision + 1;
            let (from, to, insert, line) = replacement(&self.source, source);
            let hint = self.page.unwrap_or(0);
            let first_edit = usize::from(self.revision == 0 && self.page.is_some());
            let first = hint.saturating_sub(first_edit);
            // A change below the focus can contain an error past the visible
            // page. Such an edit must finish typesetting before it can replace
            // the last good preview.
            let viewport = (line <= focus.line as usize).then_some([first, hint]);
            let edit = json!({
                "base": self.revision, "from": from, "to": to, "insert": insert
            });
            let result = self.request(
                &json!({
                    "op": "compile", "files": self.files(revision), "texts": {},
                    "edits": BTreeMap::from([(self.chapter.as_str(), edit)]),
                    "viewport": viewport, "scale": viewport.map(|_| SCALE),
                    "rasterFocus": { "path": focus.path, "line": focus.line }
                }),
                deadline,
                &token,
            )?;
            self.compiled(&result)?;
            self.revision = revision;
            self.source.clear();
            self.source.push_str(source);
            if !self.qualified || !result.published {
                self.surfaces.clear();
                return Ok(None);
            }
            edited = Some(result);
        }
        if !self.qualified {
            return Ok(None);
        }
        let mut page = self.locate(focus, deadline, &token)?;
        if page.is_none() && edited.as_ref().is_some_and(|result| result.tail_pending) {
            self.update_surfaces(edited.take().expect("checked the pending report"))?;
            self.finish_tail(true, deadline, &token)?;
            if !self.qualified {
                return Ok(None);
            }
            page = self.locate(focus, deadline, &token)?;
        }
        let Some(page) = page else {
            self.surfaces.clear();
            return Ok(None);
        };
        self.page = Some(page);
        if let Some(result) = edited {
            self.update_surfaces(result)?;
        }
        if !self.surfaces.contains_key(&page) {
            self.full_rasters(&[page], deadline, &token)?;
        }
        Ok(self
            .surfaces
            .get(&page)
            .map(|surface| (page + 1, surface.image())))
    }

    fn full_rasters(
        &mut self,
        pages: &[usize],
        deadline: Instant,
        token: &Cancellation,
    ) -> Result<(), BuildError> {
        let reply = self.request(
            &json!({"op": "raster", "pages": pages, "scale": SCALE}),
            deadline,
            token,
        )?;
        if reply.status != "rastered" || reply.pages.len() != pages.len() {
            return Err(reply.failure("TeXyoN could not rasterize the selected pages"));
        }
        for (frame, &page) in reply.pages.into_iter().zip(pages) {
            if frame.index != page || frame.region.is_some() {
                return Err(protocol("TeXyoN did not return the requested full page"));
            }
            if let Some(surface) = frame.apply(None)? {
                self.surfaces.insert(page, surface);
            }
        }
        Ok(())
    }

    fn update_surfaces(&mut self, reply: Reply) -> Result<(), BuildError> {
        self.surfaces.retain(|page, _| {
            *page < reply.page_count
                && (!reply.changed.contains(page)
                    || reply.rasters.iter().any(|frame| frame.index == *page))
        });
        for frame in reply.rasters {
            let page = frame.index;
            let previous = self.surfaces.remove(&page);
            if (previous.is_some() || self.page == Some(page))
                && let Some(surface) = frame.apply(previous)?
            {
                self.surfaces.insert(page, surface);
            }
        }
        if let Some(page) = self.page {
            self.surfaces.retain(|cached, _| cached.abs_diff(page) <= 1);
        }
        Ok(())
    }

    fn files(&self, revision: u64) -> BTreeMap<&str, u64> {
        BTreeMap::from([
            (self.primary.as_str(), 0),
            (self.chapter.as_str(), revision),
        ])
    }

    fn locate(
        &mut self,
        focus: &Anchor,
        deadline: Instant,
        token: &Cancellation,
    ) -> Result<Option<usize>, BuildError> {
        let location = self.request(
            &json!({"op": "forwardSearch", "path": focus.path, "line": focus.line}),
            deadline,
            token,
        )?;
        Ok(location
            .rect
            .filter(|_| location.status == "located")
            .map(|rect| rect.page_index)
            .filter(|&page| page < MAX_PAGES))
    }

    fn finish_tail(
        &mut self,
        mut pending: bool,
        deadline: Instant,
        token: &Cancellation,
    ) -> Result<(), BuildError> {
        while pending {
            let reply = self.request(&json!({"op": "continueTail"}), deadline, token)?;
            if reply.status == "idle" {
                break;
            }
            self.compiled(&reply)?;
            pending = reply.tail_pending;
            if self.qualified {
                self.update_surfaces(reply)?;
            }
        }
        Ok(())
    }

    fn compiled(&mut self, reply: &Reply) -> Result<(), BuildError> {
        if reply.status != "compiled" || reply.aborted.is_some() {
            return Err(reply.failure("TeXyoN could not finish rendering the draft"));
        }
        let patch = reply
            .diagnostics
            .as_ref()
            .ok_or_else(|| protocol("TeXyoN omitted its diagnostics"))?;
        if patch.keep > self.errors.len() {
            return Err(protocol("TeXyoN diagnostics are out of sequence"));
        }
        self.errors.truncate(patch.keep);
        self.errors.extend(
            patch
                .append
                .iter()
                .map(|message| message.severity == "error"),
        );
        if reply.published {
            self.page_count = reply.page_count;
            self.qualified = reply.unsupported_pages == Some(0)
                && matches!(reply.outcome.as_deref(), Some("spotless" | "warnings"))
                && !self.errors.iter().any(|&error| error);
            if !self.qualified {
                self.surfaces.clear();
                if std::env::var_os("HLATEX_TEXYON_TRACE").is_some() {
                    eprintln!(
                        "HLATEX TeXyoN rejected frame: outcome={:?} unsupported_pages={:?} messages={:?}",
                        reply.outcome, reply.unsupported_pages, reply.messages
                    );
                }
            }
        } else if matches!(reply.outcome.as_deref(), Some("errors"))
            || self.errors.iter().any(|&error| error)
        {
            self.qualified = false;
            self.surfaces.clear();
        }
        Ok(())
    }

    fn request(
        &mut self,
        message: &Value,
        deadline: Instant,
        token: &Cancellation,
    ) -> Result<Reply, BuildError> {
        let started = self.timings.then(Instant::now);
        let mut packet = vec![0; 4];
        message
            .serialize(&mut rmp_serde::Serializer::new(&mut packet))
            .map_err(|_| protocol("cannot encode TeXyoN request"))?;
        let length = u32::try_from(packet.len() - 4)
            .map_err(|_| protocol("TeXyoN request exceeds the frame limit"))?;
        packet[..4].copy_from_slice(&length.to_le_bytes());
        self.worker.send(&packet, deadline, token)?;
        let mut header = [0; 4];
        self.worker.read(&mut header, deadline, token)?;
        let length = u32::from_le_bytes(header) as usize;
        if length == 0 || length > MAX_REPLY {
            return Err(protocol("TeXyoN response exceeds the frame limit"));
        }
        let mut bytes = vec![0; length];
        self.worker.read(&mut bytes, deadline, token)?;
        let reply: Reply =
            rmp_serde::from_slice(&bytes).map_err(|_| protocol("invalid TeXyoN response"))?;
        if let Some(started) = started {
            eprintln!(
                "HLATEX TeXyoN operation={} ms={} bytes={length} engine={:?}/{:?}/{:?}",
                message["op"].as_str().unwrap_or_default(),
                started.elapsed().as_millis(),
                reply.tex_ms,
                reply.analyze_ms,
                reply.render_ms,
            );
        }
        Ok(reply)
    }
}

impl Reply {
    fn failure(&self, context: &str) -> BuildError {
        let detail = self
            .aborted
            .as_deref()
            .or(self.message.as_deref())
            .unwrap_or(&self.status);
        protocol(&format!(
            "{context}: {}",
            detail.chars().take(240).collect::<String>()
        ))
    }
}

impl Raster {
    fn apply(self, previous: Option<Surface>) -> Result<Option<Surface>, BuildError> {
        let mut pixels = self.data.into_vec();
        let header: &[u8; 8] = pixels
            .first_chunk()
            .ok_or_else(|| protocol("TeXyoN raster is missing its dimensions"))?;
        let width = u32::from_le_bytes(header[..4].try_into().expect("four bytes"));
        let height = u32::from_le_bytes(header[4..].try_into().expect("four bytes"));
        let area = u64::from(width) * u64::from(height);
        if width >= 4096
            || height >= 4096
            || area > MAX_RGB_PIXELS
            || pixels.len() != 8 + area as usize * 4
        {
            return Err(protocol("invalid TeXyoN raster geometry"));
        }
        if let Some(region) = self.region {
            if width != region.width || height != region.height {
                return Err(protocol("TeXyoN patch dimensions disagree with its raster"));
            }
            let Some(mut surface) = previous.filter(|surface| surface.index == self.index) else {
                return Ok(None);
            };
            if region.x > surface.width
                || width > surface.width - region.x
                || region.y > surface.height
                || height > surface.height - region.y
            {
                return Err(protocol("TeXyoN patch is outside its base page"));
            }
            if area > 0 {
                let stride = surface.width as usize * 4;
                let left = region.x as usize * 4;
                let top = region.y as usize * stride;
                let page = Arc::make_mut(&mut surface.pixels);
                for (row, patch) in pixels[8..].chunks_exact(width as usize * 4).enumerate() {
                    let start = top + row * stride + left;
                    page[start..start + patch.len()].copy_from_slice(patch);
                }
            }
            return Ok(Some(surface));
        }
        if area == 0 {
            return Err(protocol("TeXyoN returned an empty full raster"));
        }
        pixels.drain(..8);
        Ok(Some(Surface {
            index: self.index,
            pixels: pixels.into(),
            width,
            height,
        }))
    }
}

impl Surface {
    fn image(&self) -> PreviewImage {
        PreviewImage::Rgba {
            pixels: Arc::clone(&self.pixels),
            width: self.width,
            height: self.height,
        }
    }
}

fn source_text<'a>(snapshot: &'a Snapshot, path: &str) -> Result<&'a str, BuildError> {
    snapshot
        .file(path)
        .filter(|bytes| bytes.len() <= super::MAX_CHECKPOINT_SOURCE)
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .ok_or_else(|| protocol("TeXyoN source is absent or unsupported"))
}

fn replacement<'a>(old: &str, new: &'a str) -> (usize, usize, &'a str, usize) {
    let mut start = old
        .bytes()
        .zip(new.bytes())
        .take_while(|(a, b)| a == b)
        .count();
    while !old.is_char_boundary(start) || !new.is_char_boundary(start) {
        start -= 1;
    }
    let mut end = old[start..]
        .bytes()
        .rev()
        .zip(new[start..].bytes().rev())
        .take_while(|(a, b)| a == b)
        .count();
    while !old.is_char_boundary(old.len() - end) || !new.is_char_boundary(new.len() - end) {
        end -= 1;
    }
    let from = old[..start].encode_utf16().count();
    let to = from + old[start..old.len() - end].encode_utf16().count();
    let line = 1 + old[..start].bytes().filter(|&byte| byte == b'\n').count();
    (from, to, &new[start..new.len() - end], line)
}

fn protocol(message: &str) -> BuildError {
    runner_error(ErrorCode::SandboxFailed, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacement_uses_utf16_and_keeps_complete_unicode() {
        assert_eq!(replacement("a😀éx", "a😀êx"), (3, 4, "ê", 1));
        assert_eq!(replacement("aéz", "añz"), (1, 2, "ñ", 1));
        assert_eq!(replacement("a😀z", "a😀abc z"), (3, 3, "abc ", 1));
        assert_eq!(replacement("a😀z", "az"), (1, 3, "", 1));
        assert_eq!(replacement("a😀\nz", "a😀\n!z"), (4, 4, "!", 2));
    }

    #[test]
    fn raster_patch_updates_the_correct_rows_and_keeps_previous_frame_intact() {
        let frame = |width: u32, height: u32, fill: u8, region| Raster {
            index: 3,
            data: ByteBuf::from(
                [
                    width.to_le_bytes().as_slice(),
                    height.to_le_bytes().as_slice(),
                    &vec![fill; (width * height * 4) as usize],
                ]
                .concat(),
            ),
            region,
        };
        let patch = || {
            frame(
                1,
                2,
                2,
                Some(Region {
                    x: 1,
                    y: 1,
                    width: 1,
                    height: 2,
                }),
            )
        };
        assert!(patch().apply(None).unwrap().is_none());
        let before = frame(3, 3, 1, None).apply(None).unwrap().unwrap();
        let original = Arc::clone(&before.pixels);
        let after = patch().apply(Some(before)).unwrap().unwrap();
        let changed: Vec<_> = after.pixels.chunks_exact(4).map(|p| p[0]).collect();
        assert_eq!(changed, [1, 1, 1, 1, 2, 1, 1, 2, 1]);
        assert_eq!(&*original, &[1; 36]);
        let out_of_bounds = frame(
            2,
            1,
            2,
            Some(Region {
                x: 2,
                y: 0,
                width: 2,
                height: 1,
            }),
        );
        assert!(out_of_bounds.apply(Some(after)).is_err());
    }
}

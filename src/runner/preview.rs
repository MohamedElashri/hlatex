use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::model::{BuildError, ErrorCode, Location, Sha256Digest, Stage};
use crate::profile::{JobLimits, LIMITS};
use crate::snapshot::{Snapshot, portable_relative};

use super::supervise::Resident;
use super::{Cancellation, Feedback, FirstPass, MIB, Runner, TexRender, completed, storage_error};

pub(super) const RENDER_SCRIPT: &str = include_str!("render.sh");
const PNG_CAP: usize = 64 * 1024 * 1024;
const MAX_PIXELS: u64 = 16_000_000;
pub(super) const MAX_RGB_PIXELS: u64 = 3_000_000;
const DPI: u16 = 96;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Anchor {
    pub path: String,
    pub line: u32,
    pub column: u32,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RenderedPage {
    pub physical_page: usize,
    pub dpi: u16,
    pub width: u32,
    pub height: u32,
    pub sha256: Sha256Digest,
    pub mapping: PageMapping,
    #[serde(default)]
    pub tex_ms: Option<u64>,
    #[serde(default)]
    pub render_ms: u64,
    #[serde(default)]
    pub encode_ms: Option<u64>,
    #[serde(default)]
    pub total_ms: u64,
    #[serde(default)]
    pub combined: bool,
    #[serde(default)]
    pub unit: Option<String>,
    #[serde(default)]
    pub chapter_draft: bool,
    #[serde(default)]
    pub(crate) title_draft: bool,
    #[serde(default)]
    pub checkpoint: bool,
    #[serde(skip)]
    pub(crate) checkpoint_replay: bool,
    #[serde(skip)]
    pub(crate) png: Vec<u8>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PageMapping {
    Source,
    FirstPage,
}

/// A checked full-page raster for clients that can display packed RGB.
pub enum PreviewImage {
    Png(Vec<u8>),
    Rgb {
        pixels: Vec<u8>,
        width: u32,
        height: u32,
    },
    #[cfg(feature = "texyon-preview")]
    Rgba {
        pixels: std::sync::Arc<[u8]>,
        width: u32,
        height: u32,
    },
}

pub(crate) struct RasterWorker {
    worker: Resident,
    expires: Instant,
}

impl RasterWorker {
    pub(crate) fn expired(&self) -> bool {
        Instant::now() >= self.expires
    }

    pub(crate) fn page(
        &mut self,
        page: usize,
        deadline: Instant,
        cancellation: &Cancellation,
    ) -> Result<Option<RenderedPage>, BuildError> {
        let started = Instant::now();
        self.worker
            .send(format!("{page}\n").as_bytes(), deadline, cancellation)?;
        let mut length = [0; 12];
        self.worker.read(&mut length, deadline, cancellation)?;
        if length == *b"000000000000" {
            return Ok(None);
        }
        let length = std::str::from_utf8(&length)
            .ok()
            .and_then(|text| text.parse::<usize>().ok())
            .filter(|&length| (1..=PNG_CAP).contains(&length))
            .ok_or_else(|| miss("invalid page raster length"))?;
        let mut payload = vec![0; length];
        self.worker.read(&mut payload, deadline, cancellation)?;
        let rendered = read_render(&payload, None, started, false)?;
        if rendered.physical_page != page {
            return Err(miss("renderer returned a different page"));
        }
        Ok(Some(rendered))
    }
}

impl Runner {
    pub(crate) fn raster_worker(&self, pdf: &[u8]) -> Result<RasterWorker, BuildError> {
        let input = self.job_dir("hlatex-page-input-")?;
        let source = input.path().join("input");
        let control = input.path().join("control");
        for dir in [&source, &control] {
            fs::create_dir(dir).map_err(storage_error)?;
            fs::set_permissions(dir, Permissions::from_mode(0o755)).map_err(storage_error)?;
        }
        fs::write(source.join("main.pdf"), pdf).map_err(storage_error)?;
        fs::write(control.join("render.sh"), RENDER_SCRIPT).map_err(storage_error)?;
        fs::write(control.join("pages.sh"), include_bytes!("render_pages.sh"))
            .map_err(storage_error)?;
        let limits = JobLimits {
            memory_bytes: 512 * MIB,
            scratch_bytes: 64 * MIB,
            ..LIMITS.preview
        };
        let spec = self.spec(
            &source,
            Some(&control),
            &["/bin/sh", "/mnt/pages.sh"],
            limits,
        );
        fs::write(
            input.path().join("config.json"),
            serde_json::to_vec(&spec).map_err(storage_error)?,
        )
        .map_err(storage_error)?;
        Ok(RasterWorker {
            expires: Instant::now() + Duration::from_secs(110),
            worker: Resident::start(self.runtime.clone(), input, limits)?,
        })
    }

    pub(crate) fn preview(
        &self,
        snapshot: &Snapshot,
        seed: Option<&Feedback>,
        anchor: Option<&Anchor>,
        policy: (JobLimits, bool),
        cancellation: &Cancellation,
    ) -> Result<RenderedPage, BuildError> {
        let deadline = Instant::now() + Duration::from_millis(policy.0.wall_ms);
        self.preview_until(snapshot, seed, anchor, deadline, policy, cancellation)
    }

    pub(crate) fn preview_chapter_draft(
        &self,
        snapshot: &Snapshot,
        wrapper: Vec<u8>,
        seed: Option<&Feedback>,
        anchor: &Anchor,
        limits: JobLimits,
        cancellation: &Cancellation,
    ) -> Result<RenderedPage, BuildError> {
        let deadline = Instant::now() + Duration::from_millis(limits.wall_ms.max(4000));
        let unit = snapshot.preview_root(wrapper, self.profile())?;
        let mut page = self.preview_until(
            &unit,
            seed,
            Some(anchor),
            deadline,
            (limits, true),
            cancellation,
        )?;
        page.unit = Some(anchor.path.clone());
        page.chapter_draft = true;
        Ok(page)
    }

    pub(crate) fn preview_title_draft(
        &self,
        snapshot: &Snapshot,
        wrapper: Vec<u8>,
        limits: JobLimits,
        cancellation: &Cancellation,
    ) -> Result<RenderedPage, BuildError> {
        // The title preview competes with full verification during cold opens.
        let deadline = Instant::now() + Duration::from_millis(limits.wall_ms.max(6_000));
        let unit = snapshot.preview_root(wrapper, self.profile())?;
        let mut page =
            self.preview_until(&unit, None, None, deadline, (limits, true), cancellation)?;
        page.title_draft = true;
        Ok(page)
    }

    pub(crate) fn initial_preview_image(
        &self,
        snapshot: &Snapshot,
        cancellation: &Cancellation,
    ) -> Result<(PreviewImage, Option<FirstPass>), BuildError> {
        let started = Instant::now();
        let pass = self.tex(
            snapshot,
            Some(&Feedback::default()),
            LIMITS.verification,
            started + Duration::from_millis(2_500),
            cancellation,
            Some(TexRender::Opening),
        )?;
        if let Some((tex, raster)) = pass.raster_timing {
            crate::timing::milliseconds("first_page.guest_tex", tex as f64);
            crate::timing::milliseconds("first_page.guest_raster", raster as f64);
        }
        let (output, range) = pass
            .raster
            .as_ref()
            .ok_or_else(|| miss("missing first-page raster"))?;
        let (page, payload) = split_raster(&output[range.clone()])?;
        if page != 1 {
            return Err(miss("renderer returned a different first page"));
        }
        let image = if payload.starts_with(b"P6\n") {
            let (width, height, rgb) = rgb_pixels(payload)?;
            if width > 4096 || height > 4096 {
                PreviewImage::Png(encode_rgb_image(width, height, rgb)?)
            } else {
                PreviewImage::Rgb {
                    pixels: rgb.to_vec(),
                    width,
                    height,
                }
            }
        } else {
            png_dimensions(payload)?;
            PreviewImage::Png(payload.to_vec())
        };
        Ok((
            image,
            (!pass.artifacts.is_empty() && !pass.artifacts[1].truncated).then(|| FirstPass {
                turn: pass,
                elapsed: started.elapsed(),
                usage: cancellation.usage(),
            }),
        ))
    }

    fn preview_until(
        &self,
        snapshot: &Snapshot,
        seed: Option<&Feedback>,
        anchor: Option<&Anchor>,
        deadline: Instant,
        (limits, combined): (JobLimits, bool),
        cancellation: &Cancellation,
    ) -> Result<RenderedPage, BuildError> {
        let started = Instant::now();
        if combined && self.profile().engine() != "lualatex" {
            let input_arg = sync_anchor(snapshot, anchor)?;
            let pass = self.tex(
                snapshot,
                seed,
                limits,
                deadline,
                cancellation,
                Some(TexRender::Preview(&input_arg)),
            )?;
            let (output, range) = pass.raster.expect("combined raster");
            let mut page = read_render(&output[range], anchor, started, true)?;
            if let Some((tex_ms, render_ms)) = pass.raster_timing {
                page.tex_ms = Some(tex_ms);
                page.render_ms = render_ms;
                crate::timing::milliseconds("preview.guest_tex", tex_ms as f64);
                crate::timing::milliseconds("preview.guest_raster", render_ms as f64);
            }
            return Ok(page);
        }
        let pass = self.tex(snapshot, seed, limits, deadline, cancellation, None)?;
        let tex_ms = started.elapsed().as_millis() as u64;
        let mut page = self.render_until(
            snapshot,
            pass.artifacts[0].bytes(),
            pass.artifacts[3].bytes(),
            anchor,
            deadline,
            cancellation,
        )?;
        page.tex_ms = Some(tex_ms);
        page.total_ms = started.elapsed().as_millis() as u64;
        Ok(page)
    }

    pub(crate) fn render_until(
        &self,
        snapshot: &Snapshot,
        pdf: &[u8],
        synctex: &[u8],
        anchor: Option<&Anchor>,
        deadline: Instant,
        cancellation: &Cancellation,
    ) -> Result<RenderedPage, BuildError> {
        self.render_focus_until(
            pdf,
            synctex,
            anchor.map(|anchor| (anchor, snapshot.file(&anchor.path))),
            deadline,
            cancellation,
        )
    }

    pub(crate) fn render_focus_until(
        &self,
        pdf: &[u8],
        synctex: &[u8],
        focus: Option<(&Anchor, Option<&[u8]>)>,
        deadline: Instant,
        cancellation: &Cancellation,
    ) -> Result<RenderedPage, BuildError> {
        let started = Instant::now();
        let input_arg = match focus {
            Some((anchor, bytes)) => sync_argument(anchor, bytes)?,
            None => String::new(),
        };
        let stdout = self.rasterize(pdf, Some(synctex), &input_arg, deadline, cancellation)?;
        read_render(&stdout, focus.map(|(anchor, _)| anchor), started, false)
    }

    pub(crate) fn raster_page_number(
        &self,
        pdf: &[u8],
        page: usize,
        deadline: Instant,
        cancellation: &Cancellation,
    ) -> Result<RenderedPage, BuildError> {
        let started = Instant::now();
        let stdout = self.rasterize(pdf, None, &format!("page:{page}"), deadline, cancellation)?;
        let rendered = read_render(&stdout, None, started, false)?;
        if rendered.physical_page != page {
            return Err(miss("renderer returned a different page"));
        }
        Ok(rendered)
    }

    pub(crate) fn source_at(
        &self,
        pdf: &[u8],
        synctex: &[u8],
        page: usize,
        pixels: (f64, f64),
    ) -> Result<Option<Location>, BuildError> {
        let to_points = 72.0 / f64::from(DPI);
        let (x, y) = (pixels.0 * to_points, pixels.1 * to_points);
        let output = self.rasterize(
            pdf,
            Some(synctex),
            &format!("edit:{page}:{x:.3}:{y:.3}"),
            Instant::now() + Duration::from_secs(3),
            &Cancellation::default(),
        );
        match output {
            Ok(output) => Ok(read_source_location(&output)),
            Err(error) if error.code == ErrorCode::InvalidPdf => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(crate) fn pdf_text(
        &self,
        pdf: &[u8],
        cancellation: &Cancellation,
    ) -> Result<Vec<u8>, BuildError> {
        self.rasterize(
            pdf,
            None,
            "text",
            Instant::now() + Duration::from_secs(15),
            cancellation,
        )
    }

    fn rasterize(
        &self,
        pdf: &[u8],
        synctex: Option<&[u8]>,
        input_arg: &str,
        deadline: Instant,
        cancellation: &Cancellation,
    ) -> Result<Vec<u8>, BuildError> {
        cancellation.check()?;
        if Instant::now() >= deadline {
            return Err(super::runner_error(
                ErrorCode::TimeLimit,
                "page raster deadline reached before staging inputs",
            ));
        }
        let input = self.job_dir("hlatex-page-input-")?;
        let source = input.path().join("input");
        fs::create_dir(&source).map_err(storage_error)?;
        fs::set_permissions(&source, Permissions::from_mode(0o755)).map_err(storage_error)?;
        fs::write(source.join("main.pdf"), pdf).map_err(storage_error)?;
        if let Some(synctex) = synctex {
            fs::write(source.join("main.synctex.gz"), synctex).map_err(storage_error)?;
        }
        let limits = JobLimits {
            memory_bytes: 512 * MIB,
            scratch_bytes: 32 * MIB,
            ..LIMITS.preview
        };
        let control = input.path().join("control");
        fs::create_dir(&control).map_err(storage_error)?;
        fs::set_permissions(&control, Permissions::from_mode(0o755)).map_err(storage_error)?;
        fs::write(control.join("render.sh"), RENDER_SCRIPT).map_err(storage_error)?;
        let spec = self.spec(
            &source,
            Some(&control),
            &[
                "/bin/sh",
                "/mnt/render.sh",
                "/src/main.pdf",
                input_arg,
                "rgb",
            ],
            limits,
        );
        let output_cap = match input_arg {
            "text" => 16 * MIB as usize,
            anchor if anchor.starts_with("edit:") => 64 * 1024,
            _ => PNG_CAP,
        };
        let result =
            completed(self.launch(input, spec, limits, deadline, cancellation, output_cap)?)
                .map_err(|error| {
                    if error.code == ErrorCode::SandboxFailed {
                        miss(&format!(
                            "page mapping or rasterization failed: {}",
                            error.message
                        ))
                    } else {
                        error
                    }
                })?;
        if result.stdout.truncated {
            return Err(miss("PDF view exceeded the byte limit"));
        }
        Ok(result.stdout.data)
    }
}

fn read_source_location(stdout: &[u8]) -> Option<Location> {
    let result = std::str::from_utf8(stdout)
        .ok()?
        .split_once("SyncTeX result begin")?
        .1
        .split_once("SyncTeX result end")?
        .0;
    for candidate in result.split("\nInput:").skip(1) {
        let mut lines = candidate.lines();
        let input = lines.next()?.trim_end_matches('\r');
        let path = input.strip_prefix("/src/").unwrap_or(input);
        let path = path.trim_start_matches("./");
        if !portable_relative(path) {
            continue;
        }
        let field = |key| {
            candidate.lines().skip(1).find_map(|line| {
                line.strip_prefix(key)?
                    .trim()
                    .parse::<u32>()
                    .ok()
                    .filter(|n| *n > 0)
            })
        };
        if let Some(line) = field("Line:") {
            return Some(Location {
                path: path.into(),
                line: Some(line),
                column: field("Column:"),
            });
        }
    }
    None
}

pub(crate) fn sync_anchor(
    snapshot: &Snapshot,
    anchor: Option<&Anchor>,
) -> Result<String, BuildError> {
    match anchor {
        Some(anchor) => sync_argument(anchor, snapshot.file(&anchor.path)),
        None => Ok(String::new()),
    }
}

pub(super) fn read_render(
    stdout: &[u8],
    anchor: Option<&Anchor>,
    started: Instant,
    combined: bool,
) -> Result<RenderedPage, BuildError> {
    let (page, payload) = split_raster(stdout)?;
    decode_raster(page, payload, anchor, started, combined)
}

pub(super) fn decode_raster(
    page: usize,
    payload: &[u8],
    anchor: Option<&Anchor>,
    started: Instant,
    combined: bool,
) -> Result<RenderedPage, BuildError> {
    let (png, encode_ms) = if payload.starts_with(b"P6\n") {
        let start = Instant::now();
        let png = encode_rgb(payload)?;
        (png, Some(start.elapsed().as_millis() as u64))
    } else {
        (payload.to_vec(), None)
    };
    rendered_png(page, png, anchor, started, combined, encode_ms)
}

pub(super) fn split_raster(stdout: &[u8]) -> Result<(usize, &[u8]), BuildError> {
    let end = stdout
        .iter()
        .take(6)
        .position(|byte| *byte == b'\n')
        .ok_or_else(|| miss("renderer returned no page index"))?;
    let page = std::str::from_utf8(&stdout[..end])
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|page| (1..=10_000).contains(page))
        .ok_or_else(|| miss("renderer returned an invalid page index"))?;
    Ok((page, &stdout[end + 1..]))
}

pub(super) fn rendered_png(
    page: usize,
    png: Vec<u8>,
    anchor: Option<&Anchor>,
    started: Instant,
    combined: bool,
    encode_ms: Option<u64>,
) -> Result<RenderedPage, BuildError> {
    let (width, height) = png_dimensions(&png)?;
    let elapsed = started.elapsed().as_millis() as u64;
    Ok(RenderedPage {
        physical_page: page,
        dpi: DPI,
        width,
        height,
        sha256: Sha256Digest::of(&png),
        mapping: if anchor.is_some() {
            PageMapping::Source
        } else {
            PageMapping::FirstPage
        },
        unit: None,
        chapter_draft: false,
        title_draft: false,
        checkpoint: false,
        checkpoint_replay: false,
        tex_ms: None,
        render_ms: elapsed,
        encode_ms,
        total_ms: elapsed,
        combined,
        png,
    })
}

pub(super) fn sandbox_timings(bytes: &[u8]) -> Option<(u64, u64)> {
    fn millis(value: &str) -> Option<u64> {
        let (seconds, centiseconds) = value.split_once('.')?;
        if centiseconds.len() != 2 || !centiseconds.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        seconds
            .parse::<u64>()
            .ok()?
            .checked_mul(1000)?
            .checked_add(centiseconds.parse::<u64>().ok()? * 10)
    }

    let mut stamps = std::str::from_utf8(bytes)
        .ok()?
        .split_ascii_whitespace()
        .map(millis);
    let tex_start = stamps.next()??;
    let tex_end = stamps.next()??;
    let render_start = stamps.next()??;
    let render_end = stamps.next()??;
    if stamps.next().is_some() || render_start < tex_end {
        return None;
    }
    Some((
        tex_end.checked_sub(tex_start)?,
        render_end.checked_sub(render_start)?,
    ))
}

fn sync_argument(anchor: &Anchor, bytes: Option<&[u8]>) -> Result<String, BuildError> {
    let column = source_column(anchor, bytes)?;
    Ok(format!("{}:{column}:/src/{}", anchor.line, anchor.path))
}

pub(super) fn source_column(anchor: &Anchor, bytes: Option<&[u8]>) -> Result<usize, BuildError> {
    if !portable_relative(&anchor.path) || anchor.line == 0 || anchor.column == 0 {
        return Err(miss("invalid source focus"));
    }
    let data = bytes.ok_or_else(|| miss("source focus is absent from the snapshot"))?;
    let line = data
        .split(|byte| *byte == b'\n')
        .nth(anchor.line as usize - 1)
        .and_then(|line| std::str::from_utf8(line).ok())
        .ok_or_else(|| miss("source line is absent or invalid UTF-8"))?;
    line.char_indices()
        .map(|(index, _)| index + 1)
        .chain([line.len() + 1])
        .nth(anchor.column as usize - 1)
        .ok_or_else(|| miss("source column is outside the line"))
}

fn png_dimensions(bytes: &[u8]) -> Result<(u32, u32), BuildError> {
    if bytes.len() < 33 || !bytes.starts_with(b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR") {
        return Err(miss("renderer returned an invalid PNG header"));
    }
    let width = u32::from_be_bytes(bytes[16..20].try_into().expect("checked length"));
    let height = u32::from_be_bytes(bytes[20..24].try_into().expect("checked length"));
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_PIXELS {
        return Err(miss("renderer returned an oversized page"));
    }
    Ok((width, height))
}

fn encode_rgb(ppm: &[u8]) -> Result<Vec<u8>, BuildError> {
    let (width, height, rgb) = rgb_pixels(ppm)?;
    encode_rgb_image(width, height, rgb)
}

fn rgb_pixels(ppm: &[u8]) -> Result<(u32, u32, &[u8]), BuildError> {
    // Poppler emits exactly P6, dimensions, and maxval 255 on separate lines.
    let invalid = || miss("renderer returned invalid RGB data");
    let ppm = ppm.strip_prefix(b"P6\n").ok_or_else(invalid)?;
    let header = &ppm[..ppm.len().min(61)];
    let end = header
        .iter()
        .position(|byte| *byte == b'\n')
        .ok_or_else(invalid)?;
    let (width, height) = std::str::from_utf8(&header[..end])
        .ok()
        .and_then(|line| line.split_once(' '))
        .and_then(|(width, height)| Some((width.parse::<u32>().ok()?, height.parse::<u32>().ok()?)))
        .ok_or_else(invalid)?;
    let pixels = u64::from(width) * u64::from(height);
    let rgb = ppm[end + 1..].strip_prefix(b"255\n").ok_or_else(invalid)?;
    if pixels == 0 || pixels > MAX_RGB_PIXELS || rgb.len() != pixels as usize * 3 {
        return Err(invalid());
    }
    Ok((width, height, rgb))
}

pub(super) fn encode_rgb_image(width: u32, height: u32, rgb: &[u8]) -> Result<Vec<u8>, BuildError> {
    let mut png = Vec::new();
    let encode = (|| -> Result<(), png::EncodingError> {
        let mut encoder = png::Encoder::new(&mut png, width, height);
        encoder.set_color(png::ColorType::Rgb);
        // Preserve the density metadata emitted by the pinned Poppler PNG renderer.
        let pixels_per_meter = u32::from(DPI) * 10_000 / 254;
        encoder.set_pixel_dims(Some(png::PixelDimensions {
            xppu: pixels_per_meter,
            yppu: pixels_per_meter,
            unit: png::Unit::Meter,
        }));
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(rgb)?;
        writer.finish()
    })();
    encode.map_err(|_| miss("could not encode the preview PNG"))?;
    Ok(png)
}

fn miss(message: &str) -> BuildError {
    BuildError::new(Stage::Pdf, ErrorCode::InvalidPdf, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inverse_sync_ignores_paths_outside_the_project() {
        let output = b"SyncTeX result begin\nInput:/usr/share/texlive/class.cls\nLine:10\nColumn:-1\nInput:/src/./chapters/part.tex\nLine:12\nColumn:-1\nSyncTeX result end\n";
        let location = read_source_location(output).unwrap();
        assert_eq!(location.path, "chapters/part.tex");
        assert_eq!(location.line, Some(12));
        assert_eq!(location.column, None);
        assert!(
            read_source_location(
                b"SyncTeX result begin\nInput:/src/../part.tex\nLine:1\nSyncTeX result end\n"
            )
            .is_none()
        );
    }

    #[test]
    fn preview_timing_requires_ordered_sandbox_clock_readings() {
        assert_eq!(
            sandbox_timings(b"21.90 22.20 22.21 22.29\n"),
            Some((300, 80))
        );
        assert_eq!(sandbox_timings(b"21.90 22.20 22.19 22.29\n"), None);
        assert_eq!(sandbox_timings(b"21.90 21.89 22.19 22.29\n"), None);
        assert_eq!(sandbox_timings(b"21.9 22.20 22.21 22.29\n"), None);
    }

    #[test]
    fn raw_raster_encoding_preserves_pixels_after_the_header() {
        let frame = b"17\nP6\n2 1\n255\n\x0a\x00\x20\xff\x0a\x0d";
        let page = read_render(frame, None, Instant::now(), false).unwrap();
        assert_eq!((page.physical_page, page.width, page.height), (17, 2, 1));
        let mut reader = png::Decoder::new(std::io::Cursor::new(&page.png))
            .read_info()
            .unwrap();
        assert_eq!(reader.info().pixel_dims.unwrap().xppu, 3779);
        let mut pixels = [0; 6];
        reader.next_frame(&mut pixels).unwrap();
        assert_eq!(pixels, [10, 0, 32, 255, 10, 13]);
    }

    #[test]
    fn raw_raster_requires_a_bounded_exact_rgb_payload() {
        for ppm in [
            b"P6\n0 0\n255\n".as_slice(),
            b"P6\n3000001 1\n255\n",
            b"P6\n1 1\n65535\nabc",
            b"P6\n1 1\n255\nab",
            b"P6\n1 1\n255\nabcd",
            b"P6\n4294967295 4294967295\n255\nabc",
        ] {
            assert!(encode_rgb(ppm).is_err(), "{ppm:?}");
        }
    }
}

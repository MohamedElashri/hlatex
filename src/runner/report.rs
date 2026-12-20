use std::collections::HashSet;
use std::ops::Range;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::model::{BuildError, ErrorCode, Sha256Digest, Stage};

use super::wire::LOG_CAP;

const MAX_PAGES: usize = 10_000;
const MAX_PIXELS: f64 = 16_000_000.0;
const INSPECT_DPI: f64 = 144.0;
pub(super) const LAST_PAGE_ARGUMENT: &str = "10000";

#[derive(Clone, Debug, Serialize)]
pub struct Artifact {
    pub name: &'static str,
    pub size: usize,
    pub sha256: Sha256Digest,
    pub truncated: bool,
    #[serde(skip)]
    storage: Arc<Vec<u8>>,
    #[serde(skip)]
    range: Range<usize>,
}

impl Artifact {
    pub fn bytes(&self) -> &[u8] {
        &self.storage[self.range.clone()]
    }

    pub(super) fn from_capture(
        name: &'static str,
        mut range: Range<usize>,
        storage: &Arc<Vec<u8>>,
        observed: Option<&(Range<usize>, Sha256Digest)>,
    ) -> Self {
        let truncated = matches!(name, "stdout" | "stderr" | "log") && range.len() > LOG_CAP;
        if truncated {
            range.end = range.start + LOG_CAP;
        }
        Self {
            name,
            size: range.len(),
            sha256: observed.filter(|(hashed, _)| *hashed == range).map_or_else(
                || Sha256Digest::of(&storage[range.clone()]),
                |(_, digest)| *digest,
            ),
            truncated,
            storage: Arc::clone(storage),
            range,
        }
    }
}

impl AsRef<[u8]> for Artifact {
    fn as_ref(&self) -> &[u8] {
        self.bytes()
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Page {
    pub number: usize,
    pub width_pt: f64,
    pub height_pt: f64,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    Read,
    Write,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    Project,
    Generated,
    Distribution,
    Other,
}

#[derive(Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct Dependency {
    pub path: String,
    pub access: Access,
    pub origin: Origin,
}

pub(super) fn dependencies(data: &[u8]) -> Result<Vec<Dependency>, BuildError> {
    let mut cwd = String::new();
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    let text = std::str::from_utf8(data).map_err(|_| invalid_recorder())?;
    for line in text.lines() {
        let (kind, path) = line.split_once(' ').ok_or_else(invalid_recorder)?;
        if path.is_empty() || path.len() > 4096 || path.chars().any(char::is_control) {
            return Err(invalid_recorder());
        }
        if kind == "PWD" && path.starts_with('/') {
            cwd = normalize(path);
            continue;
        }
        let access = match kind {
            "INPUT" => Access::Read,
            "OUTPUT" => Access::Write,
            _ => return Err(invalid_recorder()),
        };
        let absolute = if path.starts_with('/') {
            normalize(path)
        } else {
            if cwd.is_empty() {
                return Err(invalid_recorder());
            }
            normalize(&format!("{cwd}/{path}"))
        };
        let (origin, path) = match absolute.strip_prefix("/src/") {
            Some(project) => (Origin::Project, project.to_owned()),
            None if absolute.starts_with("/out/") || absolute.starts_with("/tmp/") => {
                (Origin::Generated, absolute)
            }
            None if absolute.starts_with("/usr/")
                || absolute.starts_with("/etc/")
                || absolute.starts_with("/var/lib/texmf/") =>
            {
                (Origin::Distribution, absolute)
            }
            None => (Origin::Other, absolute),
        };
        if seen.insert((access, origin, path.clone())) {
            entries.push(Dependency {
                path,
                access,
                origin,
            });
        }
    }
    if entries.is_empty() || cwd != "/src" {
        return Err(invalid_recorder());
    }
    Ok(entries)
}

fn normalize(path: &str) -> String {
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            item => parts.push(item),
        }
    }
    format!("/{}", parts.join("/"))
}

fn invalid_recorder() -> BuildError {
    BuildError::new(
        Stage::Tex,
        ErrorCode::InvalidRecorder,
        "invalid or incomplete TeX recorder file",
    )
}

pub(super) fn tex_error(status: u8, streams: &[&[u8]]) -> BuildError {
    for stream in streams {
        let text = String::from_utf8_lossy(&stream[..stream.len().min(LOG_CAP)]);
        let mut lines = text.lines().peekable();
        let mut earliest = None;
        while let Some(line) = lines.next() {
            if let Some((path, tail)) = line.split_once(':')
                && let Some((number, detail)) = tail.split_once(':')
                && let Ok(number) = number.parse::<u32>()
                && (path.starts_with("./")
                    || path.starts_with('/')
                    || path.ends_with(".tex")
                    || path.ends_with(".sty"))
            {
                let path = path
                    .strip_prefix("./")
                    .or_else(|| path.strip_prefix("/src/"))
                    .unwrap_or(path);
                let mut detail = detail.trim().to_owned();
                if let Some(package) = detail
                    .strip_prefix("Package ")
                    .and_then(|value| value.strip_suffix(" Error:"))
                {
                    let continuation = format!("({package})");
                    for _ in 0..6 {
                        let Some(extra) = lines
                            .peek()
                            .and_then(|line| line.trim_start().strip_prefix(&continuation))
                        else {
                            break;
                        };
                        let extra = extra.trim();
                        if !extra.is_empty() {
                            detail.push(' ');
                            detail.push_str(extra);
                        }
                        lines.next();
                    }
                }
                let mut error = earliest
                    .take()
                    .unwrap_or_else(|| causal_error(&detail))
                    .at(path);
                if let Some(location) = &mut error.location {
                    location.line = Some(number);
                }
                if error.message != detail {
                    error.related.push(causal_error(&detail));
                }
                for context in lines
                    .take(4)
                    .map(str::trim)
                    .take_while(|line| !line.is_empty())
                {
                    if context.starts_with("l.") || context.starts_with('<') {
                        error
                            .related
                            .push(BuildError::new(Stage::Tex, error.code, context));
                    }
                }
                return error;
            }
            if let Some(detail) = line.strip_prefix("! ") {
                earliest.get_or_insert_with(|| causal_error(detail));
            }
        }
        if let Some(error) = earliest {
            return error;
        }
    }
    causal_error(&format!("pdfLaTeX exited with status {status}"))
}

fn causal_error(message: &str) -> BuildError {
    let code = if message.contains("Undefined control sequence") {
        ErrorCode::UndefinedControlSequence
    } else if message.contains("not found")
        || message.contains("can't find file")
        || message.contains("cannot be found")
    {
        ErrorCode::MissingInput
    } else if message.contains("No space left on device")
        || message.contains("File size limit exceeded")
    {
        ErrorCode::ResourceLimit
    } else {
        ErrorCode::TexFailed
    };
    let mut error = BuildError::new(Stage::Tex, code, message);
    error.pass = Some(1);
    error
}

pub(super) fn pdf_pages(info: &[u8]) -> Result<Vec<Page>, BuildError> {
    let text = String::from_utf8_lossy(info);
    let count = text
        .lines()
        .find_map(|line| line.strip_prefix("Pages:"))
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|count| (1..=MAX_PAGES).contains(count))
        .ok_or_else(invalid_pdf)?;
    let mut pages = Vec::with_capacity(count);
    let mut media = HashSet::new();
    let mut crop = HashSet::new();
    for line in text.lines() {
        let mut words = line.split_ascii_whitespace();
        if words.next() != Some("Page") {
            continue;
        }
        let Some(number) = words.next().and_then(|word| word.parse::<usize>().ok()) else {
            continue;
        };
        if !(1..=count).contains(&number) {
            return Err(invalid_pdf());
        }
        match words.next() {
            Some("size:") => {
                let width_pt = dimension(words.next())?;
                if words.next() != Some("x") {
                    return Err(invalid_pdf());
                }
                let height_pt = dimension(words.next())?;
                cap_pixels(width_pt, height_pt)?;
                pages.push(Page {
                    number,
                    width_pt,
                    height_pt,
                });
            }
            Some(label @ ("MediaBox:" | "CropBox:")) => {
                let x = dimension(words.next())?;
                let y = dimension(words.next())?;
                let width = dimension(words.next())? - x;
                let height = dimension(words.next())? - y;
                cap_pixels(width, height)?;
                let found = if label == "MediaBox:" {
                    &mut media
                } else {
                    &mut crop
                };
                if !found.insert(number) {
                    return Err(invalid_pdf());
                }
            }
            _ => {}
        }
    }
    if pages.len() != count
        || media.len() != count
        || crop.len() != count
        || pages
            .iter()
            .enumerate()
            .any(|(index, page)| page.number != index + 1)
    {
        return Err(invalid_pdf());
    }
    Ok(pages)
}

fn dimension(value: Option<&str>) -> Result<f64, BuildError> {
    value
        .and_then(|number| number.parse::<f64>().ok())
        .filter(|value| value.is_finite())
        .ok_or_else(invalid_pdf)
}

fn cap_pixels(width: f64, height: f64) -> Result<(), BuildError> {
    if width <= 0.0 || height <= 0.0 {
        return Err(invalid_pdf());
    }
    let scale = INSPECT_DPI / 72.0;
    if (width * scale).ceil() * (height * scale).ceil() > MAX_PIXELS {
        return Err(BuildError::new(
            Stage::Pdf,
            ErrorCode::OutputLimit,
            "PDF page exceeds 16 million pixels at 144 dpi",
        ));
    }
    Ok(())
}

fn invalid_pdf() -> BuildError {
    BuildError::new(
        Stage::Pdf,
        ErrorCode::InvalidPdf,
        "invalid or incomplete PDF page metadata",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_spaces_and_classifies_recorder_paths() {
        let entries = dependencies(b"PWD /src\nINPUT ./with spaces/a.tex\nINPUT /usr/share/file.sty\nOUTPUT /out/main.pdf\nINPUT /dev/null\n").unwrap();
        assert_eq!(entries[0].path, "with spaces/a.tex");
        assert_eq!(entries[0].origin, Origin::Project);
        assert_eq!(entries[1].origin, Origin::Distribution);
        assert_eq!(entries[2].origin, Origin::Generated);
        assert_eq!(entries[2].access, Access::Write);
        assert_eq!(entries[3].origin, Origin::Other);
    }

    #[test]
    fn finds_file_line_diagnostic() {
        let error = tex_error(
            1,
            &[b"./with spaces/a.tex:12: Undefined control sequence.\n"],
        );
        assert_eq!(error.code, ErrorCode::UndefinedControlSequence);
        let location = error.location.unwrap();
        assert_eq!(location.path, "with spaces/a.tex");
        assert_eq!(location.line, Some(12));
        assert_eq!(location.column, None);
    }

    #[test]
    fn preserves_earlier_cause_before_emergency_stop() {
        let error = tex_error(1, &[b"! I can't find file 'unknown.tex'.\n./main.tex:3: Emergency stop.\nl.3 \\input{unknown}\n"]);
        assert_eq!(error.code, ErrorCode::MissingInput);
        assert_eq!(error.location.unwrap().line, Some(3));
        assert_eq!(error.related.len(), 2);
    }

    #[test]
    fn preserves_fontspec_continuation_and_location() {
        let error = tex_error(1, &[b"./cv.tex:24: Package fontspec Error:\n(fontspec) The font 'Test Face' cannot be\n(fontspec) found.\n\nl.24 \\setmainfont{Test Face}\n"]);
        assert_eq!(error.code, ErrorCode::MissingInput);
        assert!(error.message.contains("Test Face"));
        assert_eq!(error.location.unwrap().line, Some(24));
    }

    #[test]
    fn bounds_page_geometry() {
        let page_info = b"Pages: 1\nPage 1 size: 612 x 792 pts\nPage 1 MediaBox: 0 0 612 792\nPage 1 CropBox: 0 0 612 792\n";
        assert_eq!(pdf_pages(page_info).unwrap().len(), 1);
        let oversized = b"Pages: 1\nPage 1 size: 10000 x 10000 pts\n";
        assert_eq!(
            pdf_pages(oversized).unwrap_err().code,
            ErrorCode::OutputLimit
        );
        assert!(pdf_pages(b"Pages: 2\nPage 1 size: 612 x 792 pts\n").is_err());
    }
}

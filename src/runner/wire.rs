use std::collections::BTreeMap;
use std::ops::Range;
use std::str;

use crate::model::{BuildError, ErrorCode};

use super::runner_error;

pub(super) const LOG_CAP: usize = 2 * 1024 * 1024;
pub(super) const PDF_CAP: usize = 256 * 1024 * 1024;
const FLS_CAP: usize = 8 * 1024 * 1024;
pub(super) const RASTER_CAP: usize = 64 * 1024 * 1024;
pub(super) const PDFINFO_CAP: usize = 4 * 1024 * 1024;
const SYNCTEX_CAP: usize = 32 * 1024 * 1024;
pub(super) const FEEDBACK_CAP: usize = 8 * 1024 * 1024;
const EARLY_FRAME_CAP: usize = 64 * 1024;
pub(super) const WIRE_CAP: usize =
    PDF_CAP + FLS_CAP + SYNCTEX_CAP + FEEDBACK_CAP + 3 * (LOG_CAP + 1) + 1024;

pub(super) struct Frames<'a> {
    pub(super) tex_status: u8,
    pub(super) files: BTreeMap<&'a str, Range<usize>>,
    pub(super) limited: Option<&'a str>,
}

pub(super) fn leading_pdf(data: &[u8]) -> Option<Range<usize>> {
    let (name, range) = leading_frame(data)?;
    (name == "pdf").then_some(range)
}

pub(super) fn leading_feedback(data: &[u8]) -> Option<(&str, Range<usize>)> {
    let (name, range) = leading_frame(data)?;
    matches!(name, "feedback" | "root-aux").then_some((name, range))
}

fn leading_frame(data: &[u8]) -> Option<(&str, Range<usize>)> {
    let mut pos = 0;
    if line(data, &mut pos).ok()? != "HLATEX/1 0" {
        return None;
    }
    let (frame, bytes) = line(data, &mut pos)
        .ok()?
        .strip_prefix("F ")?
        .split_once(' ')?;
    let bytes = bytes
        .parse::<usize>()
        .ok()
        .filter(|&bytes| (1..=EARLY_FRAME_CAP).contains(&bytes))?;
    let range = pos..pos + bytes;
    data.get(range.clone()).map(|_| (frame, range))
}

pub(super) fn parse(data: &[u8]) -> Result<Frames<'_>, BuildError> {
    let mut pos = 0;
    let status = line(data, &mut pos)?
        .strip_prefix("HLATEX/1 ")
        .and_then(|value| value.parse::<u8>().ok())
        .ok_or_else(malformed)?;
    let mut files = BTreeMap::new();
    let mut limited = None;
    loop {
        let header = line(data, &mut pos)?;
        if header == "END" {
            if pos != data.len() {
                return Err(malformed());
            }
            return Ok(Frames {
                tex_status: status,
                files,
                limited,
            });
        }
        if let Some(name) = header.strip_prefix("L ") {
            if !matches!(
                name,
                "pdf"
                    | "fls"
                    | "synctex"
                    | "feedback"
                    | "root-aux"
                    | "bbl"
                    | "ind"
                    | "raster"
                    | "pdfinfo"
            ) {
                return Err(malformed());
            }
            limited.get_or_insert(name);
            continue;
        }
        let (name, count) = header
            .strip_prefix("F ")
            .and_then(|record| record.split_once(' '))
            .ok_or_else(malformed)?;
        let max = match name {
            "stdout" | "stderr" | "log" | "blg" | "ilg" => LOG_CAP + 1,
            "raster" => RASTER_CAP,
            "pdfinfo" => PDFINFO_CAP,
            "raster-error" => 4096,
            "timing" => 96,
            "pdf" => PDF_CAP,
            "fls" => FLS_CAP,
            "synctex" => SYNCTEX_CAP,
            "feedback" | "bbl" | "ind" => FEEDBACK_CAP,
            "root-aux" => EARLY_FRAME_CAP,
            _ => return Err(malformed()),
        };
        let count = count
            .parse::<usize>()
            .ok()
            .filter(|value| *value <= max)
            .ok_or_else(malformed)?;
        let end = pos
            .checked_add(count)
            .filter(|end| *end <= data.len())
            .ok_or_else(malformed)?;
        if files.insert(name, pos..end).is_some() {
            return Err(malformed());
        }
        pos = end;
    }
}

fn line<'a>(data: &'a [u8], pos: &mut usize) -> Result<&'a str, BuildError> {
    let rest = &data[*pos..];
    let length = rest
        .iter()
        .take(128)
        .position(|byte| *byte == b'\n')
        .ok_or_else(malformed)?;
    let text = str::from_utf8(&rest[..length]).map_err(|_| malformed())?;
    *pos += length + 1;
    Ok(text)
}

fn malformed() -> BuildError {
    runner_error(
        ErrorCode::SandboxFailed,
        "sandbox returned incomplete or invalid pass output",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speculatively_reads_only_a_complete_bounded_leading_pdf() {
        let frame = b"HLATEX/1 0\nF pdf 4\n%PDFEND\n";
        let range = leading_pdf(frame).unwrap();
        assert_eq!(&frame[range.clone()], b"%PDF");
        assert_eq!(parse(frame).unwrap().files["pdf"], range);
        assert_eq!(leading_pdf(b"HLATEX/1 0\nF pdf 4\n%PD"), None);
        assert_eq!(leading_pdf(b"HLATEX/1 0\nF pdf 65537\n%PDF"), None);
        assert_eq!(leading_pdf(b"HLATEX/1 1\nF pdf 4\n%PDF"), None);
        assert_eq!(leading_pdf(b"HLATEX/1 0\nF stderr 4\n%PDF"), None);
    }

    #[test]
    fn reads_binary_frames_and_rejects_oversized_or_duplicate_records() {
        let data = b"HLATEX/1 0\nF pdf 4\nx\n\0yF stdout 3\nlogEND\n";
        let frames = parse(data).unwrap();
        assert_eq!(&data[frames.files["pdf"].clone()], b"x\n\0y");
        assert!(parse(b"HLATEX/1 0\nF pdf 9999999999\nEND\n").is_err());
        assert!(parse(b"HLATEX/1 0\nF log 0\nF log 0\nEND\n").is_err());
        assert!(parse(b"HLATEX/1 0\nF log 5\nabc").is_err());
    }

    #[test]
    fn reads_complete_feedback_before_the_raster_arrives() {
        let bytes = b"HLATEX/1 0\nF feedback 4\naux\nF raster 6\n";
        let (name, range) = leading_feedback(bytes).unwrap();
        assert_eq!(name, "feedback");
        assert_eq!(&bytes[range], b"aux\n");
        assert!(parse(bytes).is_err());
        assert_eq!(leading_feedback(b"HLATEX/1 0\nF feedback 4\naux"), None);
        assert_eq!(leading_feedback(b"HLATEX/1 0\nL feedback\n"), None);
        assert_eq!(leading_feedback(b"HLATEX/1 1\nF feedback 4\naux\n"), None);
        assert_eq!(
            leading_feedback(b"HLATEX/1 0\nF feedback 65537\naux\n"),
            None
        );
        let bytes = b"HLATEX/1 0\nF root-aux 4\naux\nEND\n";
        let (name, range) = leading_feedback(bytes).unwrap();
        assert_eq!(name, "root-aux");
        assert_eq!(parse(bytes).unwrap().files[name], range.clone());
        assert_eq!(&bytes[range], b"aux\n");
        assert!(parse(b"HLATEX/1 0\nF root-aux 65537\nEND\n").is_err());
    }
}

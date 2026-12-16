use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::State;
use axum::http::HeaderMap;
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;
use unicode_normalization::UnicodeNormalization;

use crate::model::Sha256Digest;
use crate::runner::Cancellation;

use super::{ApiError, ApiResult, AppState, PDF_BYTES, project, require_verified_head};

const MAX_HITS: usize = 100;
const MAX_QUERY: usize = 256;

/// Search matches in the verified document, in reading order.
#[derive(Debug, Deserialize, Serialize)]
pub struct PdfSearch {
    pub matches: Vec<PdfMatch>,
    pub more: bool,
}

/// A search result and its position in the 96 DPI preview.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PdfMatch {
    pub page: usize,
    pub x: f64,
    pub y: f64,
    pub excerpt: String,
    #[serde(default)]
    pub rectangles: Vec<PdfRect>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub struct PdfRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request<'a> {
    pub revision: i64,
    pub snapshot: Sha256Digest,
    pub query: std::borrow::Cow<'a, str>,
}

#[derive(Default)]
struct Page {
    text: String,
    words: Vec<Word>,
}

struct Word {
    offset: usize,
    text: String,
    bounds: PdfRect,
}

type Cached = (String, Sha256Digest, Arc<Vec<Page>>);

pub(super) struct Cache {
    index: Mutex<Option<Cached>>,
    worker: Arc<Semaphore>,
}

impl Default for Cache {
    fn default() -> Self {
        Self {
            index: Mutex::default(),
            worker: Arc::new(Semaphore::new(1)),
        }
    }
}

pub(super) async fn search(
    State(app): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<Request<'static>>,
) -> ApiResult<Json<PdfSearch>> {
    let project = project(&headers)?;
    if request.query.len() > MAX_QUERY {
        return Err(ApiError::bad("PDF search query exceeds 256 bytes"));
    }
    let query = fold(
        &request
            .query
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "),
    );
    if query.is_empty() {
        return Err(ApiError::bad("Enter text to search for in the PDF"));
    }
    let head = app
        .store
        .verified_head(&project, request.snapshot)?
        .filter(|head| head.revision == request.revision)
        .ok_or_else(|| {
            ApiError::conflict("the requested revision is no longer the verified head")
        })?;
    let cancellation = super::hosted::CancelOnDrop(Cancellation::default());
    let token = cancellation.0.clone();
    let worker = app.clone();
    let scope = project.clone();
    let result = tokio::task::spawn_blocking(move || {
        let cached = worker.pdf_search.index.lock().ok().and_then(|cache| {
            cache
                .as_ref()
                .filter(|(owner, digest, _)| owner == &scope && *digest == head.pdf)
                .map(|(_, _, pages)| pages.clone())
        });
        let pages = if let Some(pages) = cached {
            pages
        } else {
            let _permit = worker
                .pdf_search
                .worker
                .clone()
                .try_acquire_owned()
                .map_err(|_| ApiError::busy("PDF search is already indexing a document"))?;
            let pdf = worker.store.read_object(&scope, head.pdf, PDF_BYTES)?;
            let xml = worker
                .runner
                .pdf_text(&pdf, &token)
                .map_err(|error| ApiError::internal(error.message))?;
            let pages = Arc::new(parse(&xml).ok_or_else(|| {
                ApiError::internal("PDF text extraction returned an invalid index")
            })?);
            if !token.is_cancelled()
                && let Ok(mut cache) = worker.pdf_search.index.lock()
            {
                *cache = Some((scope, head.pdf, pages.clone()));
            }
            pages
        };
        Ok::<_, ApiError>(find(&pages, &query))
    })
    .await
    .map_err(|error| ApiError::internal(error.to_string()))??;
    require_verified_head(&app, &project, request.snapshot, &head)?;
    Ok(Json(result))
}

fn fold(text: &str) -> String {
    caseless::default_case_fold_str(&text.nfkc().collect::<String>())
}

fn parse(xml: &[u8]) -> Option<Vec<Page>> {
    let html = std::str::from_utf8(xml).ok()?;
    let document = roxmltree::Document::parse_with_options(
        &html[html.find("<html")?..],
        roxmltree::ParsingOptions {
            nodes_limit: 1_000_000,
            ..Default::default()
        },
    )
    .ok()?;
    let mut pages = Vec::new();
    for node in document
        .descendants()
        .filter(|node| node.has_tag_name("page"))
    {
        let mut page = Page::default();
        for word in node.descendants().filter(|node| node.has_tag_name("word")) {
            let box_coordinate = |attribute| {
                word.attribute(attribute)?
                    .parse::<f64>()
                    .ok()
                    .filter(|number| (0.0..=12_000_000.0).contains(number))
            };
            let (Some(x0), Some(x1), Some(y0), Some(y1), Some(text)) = (
                box_coordinate("xMin"),
                box_coordinate("xMax"),
                box_coordinate("yMin"),
                box_coordinate("yMax"),
                word.text(),
            ) else {
                continue;
            };
            let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
            if text.is_empty() || x1 < x0 || y1 < y0 {
                continue;
            }
            if !page.text.is_empty() {
                page.text.push(' ');
            }
            page.words.push(Word {
                offset: page.text.len(),
                text: text.chars().take(120).collect(),
                bounds: PdfRect {
                    x: x0 * (4.0 / 3.0),
                    y: y0 * (4.0 / 3.0),
                    width: (x1 - x0) * (4.0 / 3.0),
                    height: (y1 - y0) * (4.0 / 3.0),
                },
            });
            page.text.push_str(&fold(&text));
        }
        pages.push(page);
    }
    (!pages.is_empty()).then_some(pages)
}

fn find(pages: &[Page], query: &str) -> PdfSearch {
    let mut matches = Vec::new();
    for (number, page) in pages.iter().enumerate() {
        for (start, _) in page.text.match_indices(query) {
            let index = page
                .words
                .partition_point(|word| word.offset <= start)
                .saturating_sub(1);
            let end = page
                .words
                .partition_point(|word| word.offset < start + query.len());
            if matches.len() == MAX_HITS {
                return PdfSearch {
                    matches,
                    more: true,
                };
            }
            let word = &page.words[index];
            let excerpt = page.words[index.saturating_sub(4)..(end + 5).min(page.words.len())]
                .iter()
                .map(|word| word.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            matches.push(PdfMatch {
                page: number + 1,
                x: word.bounds.x + word.bounds.width / 2.0,
                y: word.bounds.y + word.bounds.height / 2.0,
                excerpt: excerpt.chars().take(240).collect(),
                rectangles: match_rectangles(&page.words[index..end]),
            });
        }
    }
    PdfSearch {
        matches,
        more: false,
    }
}

fn match_rectangles(words: &[Word]) -> Vec<PdfRect> {
    let mut rectangles: Vec<PdfRect> = Vec::new();
    for next in words.iter().map(|word| word.bounds) {
        if let Some(line) = rectangles.last_mut()
            && (line.y - next.y).abs() <= 2.0
            && next.x <= line.x + line.width + 18.0
            && line.x <= next.x + next.width + 18.0
        {
            let right = (line.x + line.width).max(next.x + next.width);
            let bottom = (line.y + line.height).max(next.y + next.height);
            line.x = line.x.min(next.x);
            line.y = line.y.min(next.y);
            line.width = right - line.x;
            line.height = bottom - line.y;
        } else if rectangles.len() < 64 {
            rectangles.push(next);
        }
    }
    rectangles
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_unicode_phrases_with_page_and_preview_coordinates() {
        let xml = br#"<html xmlns="http://www.w3.org/1999/xhtml"><body><doc>
          <page></page>
          <page><word xMin="12" xMax="18" yMin="3" yMax="9">Stra&#xdf;e</word>
          <word xMin="20" xMax="30" yMin="3" yMax="9">field</word></page></doc></body></html>"#;
        let result = find(&parse(xml).unwrap(), &fold("STRASSE field"));
        let [hit] = result.matches.as_slice() else {
            panic!("expected one hit")
        };
        assert_eq!((hit.page, hit.x, hit.y), (2, 20.0, 8.0));
        assert_eq!(hit.excerpt, "Straße field");
        assert_eq!(hit.rectangles.len(), 1);
    }
}

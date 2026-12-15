use std::collections::VecDeque;

use axum::body::Bytes;

use crate::model::Sha256Digest;
use crate::runner::Anchor;

const MAX_PAGES: usize = 16;
const MAX_BYTES: usize = 16 * 1024 * 1024;

#[derive(PartialEq, Eq)]
pub(super) struct Key {
    pub(super) project: String,
    pub(super) pdf: Sha256Digest,
    pub(super) target: Target,
}

#[derive(PartialEq, Eq)]
pub(super) enum Target {
    Page(usize),
    Source {
        synctex: Sha256Digest,
        anchor: Anchor,
    },
}

#[derive(Clone)]
pub(super) struct Raster {
    pub(super) page: usize,
    pub(super) png: Bytes,
}

#[derive(Default)]
pub(super) struct RasterCache {
    pages: VecDeque<(Key, Raster)>,
    bytes: usize,
}

impl RasterCache {
    pub(super) fn get(&mut self, key: &Key) -> Option<Raster> {
        let index = self.pages.iter().position(|(stored, _)| stored == key)?;
        let entry = self.pages.remove(index)?;
        let raster = entry.1.clone();
        self.pages.push_back(entry);
        Some(raster)
    }

    pub(super) fn insert(&mut self, key: Key, raster: Raster) {
        let size = raster.png.len();
        if size > MAX_BYTES || self.get(&key).is_some() {
            return;
        }
        while self.pages.len() >= MAX_PAGES || self.bytes + size > MAX_BYTES {
            let (_, evicted) = self
                .pages
                .pop_front()
                .expect("cache contains an evictable page");
            self.bytes -= evicted.png.len();
        }
        self.bytes += size;
        self.pages.push_back((key, raster));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scopes_pages_by_verified_pdf_and_evicts_the_least_recently_viewed_page() {
        let pdf = Sha256Digest::of(b"verified PDF");
        let key = |project: &str, page| Key {
            project: project.into(),
            target: Target::Page(page),
            pdf,
        };
        let raster = |page| Raster {
            page,
            png: Bytes::from_static(b"page data"),
        };
        let mut cache = RasterCache::default();
        for page in 1..=MAX_PAGES {
            cache.insert(key("paper", page), raster(page));
        }
        assert!(cache.get(&key("other", 1)).is_none());
        assert!(
            cache
                .get(&Key {
                    pdf: Sha256Digest::of(b"other PDF"),
                    ..key("paper", 1)
                })
                .is_none()
        );
        assert!(cache.get(&key("paper", 1)).is_some());
        cache.insert(key("paper", MAX_PAGES + 1), raster(MAX_PAGES + 1));
        assert!(cache.get(&key("paper", 2)).is_none());
        assert!(cache.get(&key("paper", 1)).is_some());
    }

    #[test]
    fn scopes_source_views_by_synctex_map() {
        let key = |map| Key {
            project: "paper".into(),
            pdf: Sha256Digest::of(b"same PDF"),
            target: Target::Source {
                synctex: Sha256Digest::of(map),
                anchor: Anchor {
                    path: "body.tex".into(),
                    line: 12,
                    column: 1,
                },
            },
        };
        let mut cache = RasterCache::default();
        cache.insert(
            key(b"first map"),
            Raster {
                page: 3,
                png: Bytes::from_static(b"page"),
            },
        );
        assert!(cache.get(&key(b"other map")).is_none());
        assert_eq!(cache.get(&key(b"first map")).unwrap().page, 3);
    }
}

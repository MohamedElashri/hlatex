use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::model::{BuildError, ErrorCode, IdentityHash, Sha256Digest};
use crate::profile::JobLimits;
use crate::runner::{
    Anchor, Cancellation, Checkpoint, CheckpointFrame, CheckpointInput, Feedback, RenderedPage,
    Runner,
};
use crate::snapshot::{Snapshot, SnapshotManifest};

const MIN_TURN_MS: u64 = 1100;
const MAX_TURN_MS: u64 = 2100;
const READY_CHECKPOINTS: usize = 2;
const RECENT_PAGES: usize = 6;
const RECENT_BYTES: usize = 8 * 1024 * 1024;

pub(super) struct Pool {
    state: Mutex<State>,
    preparation: Arc<Semaphore>,
    stop: Cancellation,
}

#[derive(Default)]
struct State {
    ready: VecDeque<Ready>,
    rejected: Option<Key>,
}

pub(super) enum Focus<'a> {
    Chapter(&'a Anchor),
    Title(&'a Anchor),
}

pub(super) enum View {
    Png(RenderedPage),
    Rgb(CheckpointFrame),
}

struct Ready {
    key: Key,
    worker: Checkpoint,
    budget: Duration,
    recent: VecDeque<RecentPage>,
}

struct RecentPage {
    tree: Sha256Digest,
    focus: Anchor,
    page: RenderedPage,
}

impl Ready {
    fn remember(&mut self, tree: Sha256Digest, focus: &Anchor, page: &RenderedPage) {
        if page.png.len() > RECENT_BYTES {
            return;
        }
        while self.recent.len() >= RECENT_PAGES
            || self
                .recent
                .iter()
                .map(|saved| saved.page.png.len())
                .sum::<usize>()
                + page.png.len()
                > RECENT_BYTES
        {
            self.recent.pop_front();
        }
        self.recent.push_back(RecentPage {
            tree,
            focus: focus.clone(),
            page: page.clone(),
        });
    }

    fn replay(&mut self, tree: Sha256Digest, focus: &Anchor) -> Option<RenderedPage> {
        let index = self
            .recent
            .iter()
            .position(|saved| saved.tree == tree && saved.focus == *focus)?;
        let saved = self.recent.remove(index).expect("matched entry");
        let mut page = saved.page.clone();
        self.recent.push_back(saved);
        page.checkpoint_replay = true;
        page.tex_ms = Some(0);
        page.render_ms = 0;
        page.encode_ms = None;
        page.total_ms = 0;
        Some(page)
    }
}

impl State {
    fn ready_for<'a>(&'a self, project: &'a str) -> impl Iterator<Item = &'a Ready> {
        self.ready
            .iter()
            .rev()
            .filter(move |ready| ready.key.project == project && !ready.worker.expired())
    }

    fn keep(&mut self, ready: Ready) -> Option<Ready> {
        // Prefer reclaiming a stale sandbox, even if it was used recently.
        let expired = self.ready.iter().position(|entry| entry.worker.expired());
        let retired = if let Some(index) = expired {
            self.ready.remove(index)
        } else if self.ready.len() == READY_CHECKPOINTS {
            self.ready.pop_front()
        } else {
            None
        };
        self.ready.push_back(ready);
        retired
    }
}

#[derive(Clone, Eq, PartialEq)]
pub(super) struct Key {
    project: String,
    chapter: String,
    prefix_len: usize,
    digest: Sha256Digest,
    title: bool,
}

pub(super) struct Preparation {
    pub key: Key,
    pub snapshot: Snapshot,
    pub wrapper: Vec<u8>,
    pub focus: Anchor,
    pub feedback: Option<Feedback>,
}

pub(super) struct Reference {
    pub page: usize,
    pub digest: Sha256Digest,
    pub total_ms: u64,
}

impl Key {
    #[cfg(feature = "texyon-preview")]
    pub(super) fn matches_chapter(&self, project: &str, chapter: &str) -> bool {
        self.project == project && self.chapter == chapter && !self.title
    }

    #[cfg(feature = "texyon-preview")]
    pub(super) fn hot_chapter(
        project: &str,
        manifest: &SnapshotManifest,
        chapter: &str,
    ) -> Option<Self> {
        Self::at(project, manifest, chapter, &[], None, false)
    }

    pub(super) fn candidate(
        project: &str,
        manifest: &SnapshotManifest,
        source: &[u8],
        focus: &Anchor,
        feedback: Option<&Feedback>,
    ) -> Option<Self> {
        // Warm immediately before the line being edited. An earlier qualified
        // worker can still serve edits that invalidate this prefix.
        let preceding = focus.line.checked_sub(1)?;
        if preceding < 4 {
            return None;
        }
        let boundary = source
            .iter()
            .enumerate()
            .filter(|(_, byte)| **byte == b'\n')
            .nth(preceding as usize - 1)?
            .0
            + 1;
        Self::at(
            project,
            manifest,
            &focus.path,
            &source[..boundary],
            feedback,
            false,
        )
    }

    pub(super) fn title(
        project: &str,
        manifest: &SnapshotManifest,
        source: &[u8],
        path: &str,
        prefix_bytes: usize,
    ) -> Option<Self> {
        let prefix = source
            .get(..prefix_bytes)
            .filter(|prefix| prefix.ends_with(b"\n"))?;
        Self::at(project, manifest, path, prefix, None, true)
    }

    fn at(
        project: &str,
        manifest: &SnapshotManifest,
        chapter: &str,
        prefix: &[u8],
        feedback: Option<&Feedback>,
        title: bool,
    ) -> Option<Self> {
        let mut identity = IdentityHash::new(b"hlatex/chapter-checkpoint/v1");
        identity.field(manifest.project_scope.bytes());
        identity.field(manifest.profile_sha256.bytes());
        identity.field(manifest.root.as_bytes());
        identity.field(chapter.as_bytes());
        identity.field(&[u8::from(title)]);
        identity.field(prefix);
        let feedback = feedback.map(|seed| seed.digest(None));
        identity.field(feedback.as_ref().map_or(&[][..], |sha| &sha.bytes()[..]));
        // Freeze the entire other input tree. Equality also rules out a newly
        // created file satisfying an earlier failed lookup.
        for entry in &manifest.entries {
            if entry.path != chapter {
                identity.field(&serde_json::to_vec(entry).ok()?);
            }
        }
        Some(Self {
            project: project.into(),
            chapter: chapter.into(),
            prefix_len: prefix.len(),
            digest: identity.finish(),
            title,
        })
    }
}

impl Pool {
    pub(super) fn new() -> Self {
        Self {
            state: Mutex::default(),
            preparation: Arc::new(Semaphore::new(1)),
            stop: Cancellation::default(),
        }
    }

    pub(super) fn contains(&self, key: &Key) -> bool {
        self.state
            .try_lock()
            .ok()
            .is_some_and(|state| state.ready_for(&key.project).any(|ready| ready.key == *key))
    }

    pub(super) fn warm_for(&self, project: &str, chapter: &str) -> bool {
        self.state.try_lock().ok().is_some_and(|state| {
            state
                .ready_for(project)
                .any(|ready| !ready.key.title && chapter == ready.key.chapter)
        })
    }

    pub(super) fn warm_chapter(&self, project: &str, chapter: Option<&str>) -> Option<String> {
        let state = self.state.try_lock().ok()?;
        state
            .ready_for(project)
            .find(|ready| !ready.key.title && chapter.is_none_or(|path| path == ready.key.chapter))
            .map(|ready| ready.key.chapter.clone())
    }

    pub(super) fn warm_title(&self, project: &str) -> bool {
        self.state
            .try_lock()
            .ok()
            .is_some_and(|state| state.ready_for(project).any(|ready| ready.key.title))
    }

    pub(super) fn view(
        &self,
        project: &str,
        manifest: &SnapshotManifest,
        source: &[u8],
        focus: Focus<'_>,
        feedback: Option<&Feedback>,
        request: &Cancellation,
    ) -> Option<RenderedPage> {
        match self.view_with_format(project, manifest, source, focus, feedback, request, false)? {
            View::Png(page) => Some(page),
            View::Rgb(_) => None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn view_with_format(
        &self,
        project: &str,
        manifest: &SnapshotManifest,
        source: &[u8],
        focus: Focus<'_>,
        feedback: Option<&Feedback>,
        request: &Cancellation,
        rgb: bool,
    ) -> Option<View> {
        let (focus, title) = match focus {
            Focus::Chapter(focus) => (focus, false),
            Focus::Title(focus) => (focus, true),
        };
        let mut ready = {
            let mut state = self.state.lock().ok()?;
            if request.is_cancelled() {
                return None;
            }
            let mut selected = None;
            for (index, ready) in state.ready.iter_mut().enumerate() {
                let key = &ready.key;
                if key.project != project
                    || key.chapter != focus.path
                    || key.title != title
                    || ready.worker.expired()
                {
                    continue;
                }
                let current = source.get(..key.prefix_len).and_then(|prefix| {
                    Key::at(project, manifest, &focus.path, prefix, feedback, title)
                });
                if current.as_ref() != Some(key) {
                    continue;
                }
                let prefix_len = key.prefix_len;
                if let Some(page) = ready.replay(manifest.tree_sha256, focus) {
                    let ready = state.ready.remove(index)?;
                    state.ready.push_back(ready);
                    return (!request.is_cancelled()).then_some(View::Png(page));
                }
                if selected.is_none_or(|(_, length)| prefix_len >= length) {
                    selected = Some((index, prefix_len));
                }
            }
            state.ready.remove(selected?.0)?
        };
        // Keep the worker until it confirms rollback. A superseded request can
        // skip rasterization while the next edit waits for this boundary.
        let result = if rgb {
            ready
                .worker
                .render_frame(
                    source,
                    ready.key.prefix_len,
                    focus,
                    ready.budget,
                    &self.stop,
                    Some(request),
                )
                .map(|page| page.map(View::Rgb))
        } else {
            ready
                .worker
                .render(
                    source,
                    ready.key.prefix_len,
                    focus,
                    ready.budget,
                    &self.stop,
                    Some(request),
                )
                .map(|page| page.map(View::Png))
        };
        let mut state = self.state.lock().ok()?;
        match result {
            Ok(page) => {
                if let Some(View::Png(page)) = &page {
                    ready.remember(manifest.tree_sha256, focus, page);
                }
                let retired = state.keep(ready);
                drop(state);
                drop(retired);
                page.filter(|_| !request.is_cancelled())
            }
            Err(error) => {
                if stable_failure(&error) {
                    state.rejected = Some(ready.key);
                }
                drop(state);
                drop(ready.worker);
                None
            }
        }
    }

    pub(super) fn admit(&self, key: &Key) -> Option<OwnedSemaphorePermit> {
        let permit = self.preparation.clone().try_acquire_owned().ok()?;
        let state = self.state.lock().ok()?;
        if self.stop.is_cancelled()
            || state.rejected.as_ref() == Some(key)
            || state.ready.iter().any(|ready| {
                !ready.worker.expired() && (ready.key == *key || key.title && !ready.key.title)
            })
        {
            return None;
        }
        Some(permit)
    }

    pub(super) fn prepare(
        &self,
        runner: &Runner,
        plan: Preparation,
        reference: std::sync::mpsc::Receiver<Reference>,
        limits: JobLimits,
        request: Option<&Cancellation>,
    ) {
        let cancellation = request.unwrap_or(&self.stop);
        let result = (|| {
            let (worker, page) = runner
                .start_checkpoint(
                    CheckpointInput {
                        snapshot: &plan.snapshot,
                        wrapper: plan.wrapper.clone(),
                        chapter: &plan.key.chapter,
                        prefix_bytes: plan.key.prefix_len,
                        feedback: plan.feedback.as_ref(),
                        title: plan.key.title,
                    },
                    limits,
                    cancellation,
                )
                .and_then(|mut worker| {
                    let source = plan
                        .snapshot
                        .file(&plan.focus.path)
                        .expect("prepared chapter");
                    let page = worker.render(
                        source,
                        plan.key.prefix_len,
                        &plan.focus,
                        Duration::from_millis(MAX_TURN_MS),
                        cancellation,
                        None,
                    )?;
                    Ok((worker, page))
                })?;
            let expected = reference
                .recv_timeout(Duration::from_secs(8))
                .map_err(|_| {
                    BuildError::new(
                        crate::model::Stage::Runner,
                        ErrorCode::Cancelled,
                        "checkpoint preview no longer has a reference",
                    )
                })?;
            Ok::<_, BuildError>(page.and_then(|page| {
                if (page.physical_page, page.sha256) != (expected.page, expected.digest)
                    || page.total_ms * 100 > expected.total_ms * 85
                {
                    return None;
                }
                // Long replays get a larger bound only after the independent
                // comparison shows that they still save time on this chapter.
                let budget = (page.total_ms * 5 / 4).clamp(MIN_TURN_MS, MAX_TURN_MS);
                Some((worker, Duration::from_millis(budget), page))
            }))
        })();
        if let Ok(mut state) = self.state.lock() {
            match result {
                Ok(Some((worker, budget, page)))
                    if !self.stop.is_cancelled() && !cancellation.is_cancelled() =>
                {
                    let mut ready = Ready {
                        key: plan.key,
                        worker,
                        budget,
                        recent: VecDeque::new(),
                    };
                    ready.remember(plan.snapshot.manifest().tree_sha256, &plan.focus, &page);
                    let previous = state.keep(ready);
                    drop(state);
                    drop(previous);
                }
                result => {
                    if cancellation.is_cancelled() {
                        return;
                    }
                    if matches!(&result, Err(error) if error.code == ErrorCode::Cancelled) {
                        return;
                    }
                    if !self.stop.is_cancelled() {
                        if let Err(error) = &result {
                            eprintln!("hlatex checkpoint qualification failed: {}", error.message);
                        } else {
                            eprintln!(
                                "hlatex checkpoint did not match or improve on the fresh chapter draft"
                            );
                        }
                    }
                    if let Err(error) = &result
                        && !stable_failure(error)
                    {
                        return;
                    }
                    state.rejected = Some(plan.key);
                }
            }
        }
    }

    pub(super) fn cancel(&self) {
        self.stop.cancel();
    }

    pub(super) async fn drain(&self) {
        let _permit = self.preparation.acquire().await;
        let ready = self
            .state
            .lock()
            .ok()
            .map(|mut state| std::mem::take(&mut state.ready));
        if let Some(ready) = ready {
            let _ = tokio::task::spawn_blocking(move || drop(ready)).await;
        }
    }
}

fn stable_failure(error: &BuildError) -> bool {
    !matches!(
        error.code,
        ErrorCode::TimeLimit | ErrorCode::ResourceLimit | ErrorCode::Cancelled
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::Profile;
    use std::{collections::BTreeMap, fs};

    #[test]
    fn checkpoint_candidate_stops_before_the_focused_line() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        let chapter = root.join("chapter.tex");
        fs::write(root.join("main.tex"), b"root").unwrap();
        let profile = Profile::resolve("tl-xe-academic-1").unwrap();
        let prefix = b"one\r\ntwo\r\nthree\r\nfour\r\nfive\r\n";
        let focus = Anchor {
            path: "chapter.tex".into(),
            line: 6,
            column: 8,
        };
        let key = |prefix: &[u8], line: &[u8]| {
            fs::write(&chapter, [prefix, line].concat()).unwrap();
            let snapshot = Snapshot::capture(root, "main.tex", &profile).unwrap();
            Key::candidate(
                "book",
                snapshot.manifest(),
                snapshot.file(&focus.path).unwrap(),
                &focus,
                None,
            )
            .unwrap()
        };
        let first = key(prefix, b"editable text");
        assert_eq!(first.prefix_len, prefix.len());
        assert!(first == key(prefix, b"edited text\r\nnew line"));
        assert!(first != key(b"one\r\ntwo\r\nthree\r\nfour\r\nFIVE\r\n", b"editable text"));
    }

    #[test]
    fn checkpoint_key_allows_only_the_editable_tail_to_change() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        fs::write(root.join("main.tex"), b"root").unwrap();
        fs::write(root.join("chapter.tex"), b"prefix\noriginal tail\n").unwrap();
        fs::write(root.join("style.sty"), b"original package").unwrap();
        let profile = Profile::resolve("tl-xe-academic-1").unwrap();
        let snapshot = || Snapshot::capture(root, "main.tex", &profile).unwrap();
        let key = |snapshot: &Snapshot, seed: Option<&Feedback>| {
            Key::at(
                "paper",
                snapshot.manifest(),
                "chapter.tex",
                &snapshot.file("chapter.tex").unwrap()[..b"prefix\n".len()],
                seed,
                false,
            )
            .unwrap()
        };

        let first = snapshot();
        let expected = key(&first, None);
        fs::write(
            root.join("chapter.tex"),
            b"prefix\nchanged tail with a new line\nmore\n",
        )
        .unwrap();
        let tail = snapshot();
        assert!(key(&tail, None) == expected);

        let feedback = Feedback::from_files(
            BTreeMap::from([("main.aux".into(), b"new refs".to_vec())]),
            tail.manifest(),
        )
        .unwrap();
        assert!(key(&tail, Some(&feedback)) != expected);
        fs::write(root.join("later.tex"), b"was previously absent").unwrap();
        assert!(key(&snapshot(), None) != expected);
        fs::remove_file(root.join("later.tex")).unwrap();
        fs::write(root.join("style.sty"), b"changed package").unwrap();
        assert!(key(&snapshot(), None) != expected);
        fs::write(root.join("style.sty"), b"original package").unwrap();
        fs::write(root.join("chapter.tex"), b"PREFIX\noriginal tail\n").unwrap();
        assert!(key(&snapshot(), None) != expected);
    }
}

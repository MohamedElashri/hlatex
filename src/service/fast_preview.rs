use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::model::Sha256Digest;
use crate::runner::{Anchor, Cancellation, MAX_CHECKPOINT_SOURCE, Texyon, document_identity};
use crate::snapshot::{EntryContent, Snapshot};

use super::{AppState, HostedFrame, chapter, checkpoint};

pub(super) struct Pool {
    state: Mutex<State>,
    renderer: Arc<Semaphore>,
}

impl Default for Pool {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            renderer: Arc::new(Semaphore::new(1)),
        }
    }
}

#[derive(Default)]
struct State {
    ready: Option<(Key, Texyon)>,
    warming: Option<(Key, Cancellation)>,
    unavailable: Option<FailedWarmup>,
    stopped: bool,
}

#[derive(Clone, PartialEq, Eq)]
enum Key {
    Chapter(checkpoint::Key),
    Document { project: String, tree: Sha256Digest },
}

struct FailedWarmup {
    key: Key,
    tree: Sha256Digest,
    root: Sha256Digest,
    since: Instant,
    repeated: bool,
}

impl FailedWarmup {
    fn new(
        key: Key,
        tree: Sha256Digest,
        root: Sha256Digest,
        now: Instant,
        previous: Option<&Self>,
    ) -> Self {
        let repeated = matches!(key, Key::Document { .. })
            && previous.is_some_and(|failure| {
                failure.key == key
                    && failure.root == root
                    && (failure.repeated || failure.tree != tree)
                    && now.duration_since(failure.since) < Duration::from_secs(60)
            });
        Self {
            key,
            tree,
            root,
            since: now,
            repeated,
        }
    }

    fn suppresses(&self, key: &Key, tree: Sha256Digest, root: Sha256Digest, now: Instant) -> bool {
        let delay = if self.tree == tree || (self.repeated && self.root == root) {
            30
        } else {
            3
        };
        &self.key == key && now.duration_since(self.since) < Duration::from_secs(delay)
    }
}

impl Pool {
    pub(super) async fn admit(&self) -> Option<OwnedSemaphorePermit> {
        tokio::time::timeout(
            Duration::from_millis(250),
            self.renderer.clone().acquire_owned(),
        )
        .await
        .ok()?
        .ok()
    }

    pub(super) fn ready_for(&self, project: &str, path: &str) -> bool {
        self.state.try_lock().is_ok_and(|state| {
            state.ready.as_ref().is_some_and(|(key, worker)| {
                !worker.expired()
                    && match key {
                        Key::Chapter(key) => key.matches_chapter(project, path),
                        Key::Document { project: owner, .. } => {
                            owner == project && worker.supports_source(path)
                        }
                    }
            })
        })
    }

    pub(super) fn owns_chapter(&self, project: &str, chapter: &str) -> bool {
        self.state.try_lock().is_ok_and(|state| {
            matches!(&state.warming, Some((Key::Chapter(key), token))
                if key.matches_chapter(project, chapter) && !token.is_cancelled())
                || matches!(&state.ready, Some((Key::Chapter(key), worker))
                    if key.matches_chapter(project, chapter) && !worker.expired())
        })
    }

    pub(super) fn stop(&self) {
        self.renderer.close();
        if let Ok(mut state) = self.state.lock() {
            state.stopped = true;
            if let Some((_, token)) = state.warming.take() {
                token.cancel();
            }
            let worker = state.ready.take();
            drop(state);
            drop(worker);
        }
    }

    pub(super) fn view(
        &self,
        app: &AppState,
        project: &str,
        snapshot: &Snapshot,
        focus: &Anchor,
        token: &Cancellation,
        publish: bool,
    ) -> Option<HostedFrame> {
        token.check().ok()?;
        let manifest = snapshot.manifest();
        let bytes = snapshot.file(&focus.path)?;
        if bytes.len() > MAX_CHECKPOINT_SOURCE || !focus.path.ends_with(".tex") {
            return None;
        }
        std::str::from_utf8(bytes).ok()?;
        let wrapper = if focus.path != manifest.root && chapter::single_chapter(bytes) {
            chapter::draft(snapshot, focus)
        } else {
            None
        };
        let key = if wrapper.is_some() {
            Key::Chapter(checkpoint::Key::hot_source(project, manifest, &focus.path)?)
        } else {
            Key::Document {
                project: project.to_owned(),
                tree: document_identity(manifest)?,
            }
        };
        let root = manifest
            .entries
            .binary_search_by(|entry| entry.path.cmp(&manifest.root))
            .ok()?;
        let EntryContent::File { sha256: root, .. } = manifest.entries[root].content else {
            return None;
        };
        let mut state = self.state.lock().ok()?;
        let ready = state
            .ready
            .as_ref()
            .filter(|(previous, worker)| previous == &key && !worker.expired());
        let renewal_due = ready.is_some_and(|(_, worker)| worker.renewal_due());
        let ready = ready.is_some();
        let unavailable = state.unavailable.as_ref().is_some_and(|failure| {
            failure.suppresses(&key, manifest.tree_sha256, root, Instant::now())
        });
        if state.stopped || (!ready && unavailable) {
            return None;
        }
        if !ready && let Some((previous, warm)) = &state.warming {
            if publish {
                crate::timing::milliseconds("preview.resident_warming", 0.0);
            }
            if previous != &key {
                warm.cancel();
            }
            return None;
        }
        if (!ready || renewal_due) && !unavailable && state.warming.is_none() {
            let warm = Cancellation::default();
            let job = Warmup {
                key: key.clone(),
                tree: manifest.tree_sha256,
                root,
                token: warm.clone(),
                snapshot: snapshot.clone(),
                focus: focus.clone(),
                wrapper,
            };
            state.warming = Some((key.clone(), warm));
            crate::timing::milliseconds("preview.resident_warmup_start", 0.0);
            let retired = if ready { None } else { state.ready.take() };
            let app = app.clone();
            tokio::task::spawn_blocking(move || {
                drop(retired);
                job.run(&app);
            });
        }
        if !ready || !publish {
            return None;
        }
        let (_, worker) = state.ready.as_mut()?;
        let (page, image) = match worker.render(snapshot, focus) {
            Ok(frame) => frame?,
            Err(error) => {
                trace(&error.message);
                let retired = state.ready.take();
                drop(state);
                drop(retired);
                return None;
            }
        };
        token.check().ok()?;
        Some(HostedFrame {
            image,
            local_page: page,
            chapter: matches!(key, Key::Chapter(_)),
            checkpoint: true,
        })
    }
}

struct Warmup {
    key: Key,
    tree: Sha256Digest,
    root: Sha256Digest,
    token: Cancellation,
    snapshot: Snapshot,
    focus: Anchor,
    wrapper: Option<Vec<u8>>,
}

impl Warmup {
    fn run(self, app: &AppState) {
        let started = Instant::now();
        let Self {
            key,
            tree,
            root,
            token,
            snapshot,
            focus,
            wrapper,
        } = self;
        let result = app
            .runner
            .start_texyon(&snapshot, wrapper, &focus, app.preview_limits, &token)
            .and_then(|mut worker| {
                worker.prime(&focus, &token)?;
                Ok(worker)
            });
        if let Some(pool) = &app.fast_previews
            && let Ok(mut state) = pool.state.lock()
        {
            state.warming = None;
            if state.stopped || token.is_cancelled() {
                return;
            }
            match result {
                Ok(worker) => {
                    let retired = state.ready.replace((key, worker));
                    state.unavailable = None;
                    crate::timing::elapsed("preview.resident_warmup_ready", started);
                    drop(state);
                    drop(retired);
                }
                Err(error) => {
                    trace(&error.message);
                    crate::timing::elapsed("preview.resident_warmup_failed", started);
                    state.unavailable = Some(FailedWarmup::new(
                        key,
                        tree,
                        root,
                        Instant::now(),
                        state.unavailable.as_ref(),
                    ));
                }
            }
        }
    }
}

fn trace(message: &str) {
    if std::env::var_os("HLATEX_TEXYON_TRACE").is_some() {
        eprintln!("HLATEX TeXyoN draft: {message}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_document_failures_back_off_until_inputs_change_or_the_delay_expires() {
        let key = Key::Document {
            project: "paper".into(),
            tree: Sha256Digest::of(b"fixed inputs"),
        };
        let changed_key = Key::Document {
            project: "paper".into(),
            tree: Sha256Digest::of(b"changed fixed inputs"),
        };
        let root = Sha256Digest::of(b"main source");
        let changed_root = Sha256Digest::of(b"changed main source");
        let first = Sha256Digest::of(b"first revision");
        let second = Sha256Digest::of(b"second revision");
        let third = Sha256Digest::of(b"third revision");
        let started = Instant::now();
        let failed = FailedWarmup::new(key.clone(), first, root, started, None);
        assert!(failed.suppresses(&key, first, root, started + Duration::from_secs(29)));
        assert!(failed.suppresses(&key, second, root, started + Duration::from_secs(2)));
        assert!(!failed.suppresses(&key, second, root, started + Duration::from_secs(3)));

        let failed_at = started + Duration::from_secs(4);
        let repeated = FailedWarmup::new(key.clone(), second, root, failed_at, Some(&failed));
        assert!(repeated.suppresses(&key, third, root, failed_at + Duration::from_secs(29)));
        assert!(!repeated.suppresses(&key, third, root, failed_at + Duration::from_secs(30)));
        assert!(!repeated.suppresses(
            &key,
            third,
            changed_root,
            failed_at + Duration::from_secs(3)
        ));
        assert!(!repeated.suppresses(&changed_key, third, root, failed_at));
    }
}

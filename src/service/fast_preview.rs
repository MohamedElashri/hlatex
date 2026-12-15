use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::model::Sha256Digest;
use crate::runner::{Anchor, Cancellation, MAX_CHECKPOINT_SOURCE, Texyon};
use crate::snapshot::Snapshot;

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
    ready: Option<(checkpoint::Key, Texyon)>,
    warming: Option<(checkpoint::Key, Cancellation)>,
    unavailable: Option<(checkpoint::Key, Sha256Digest, Instant)>,
    stopped: bool,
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

    pub(super) fn ready_for(&self, project: &str, chapter: &str) -> bool {
        self.state.try_lock().is_ok_and(|state| {
            matches!(&state.ready, Some((key, worker))
                if key.matches_chapter(project, chapter) && !worker.expired())
        })
    }

    pub(super) fn owns_chapter(&self, project: &str, chapter: &str) -> bool {
        self.state.try_lock().is_ok_and(|state| {
            matches!(&state.warming, Some((key, token))
                if key.matches_chapter(project, chapter) && !token.is_cancelled())
                || matches!(&state.ready, Some((key, worker))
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
        if bytes.len() > MAX_CHECKPOINT_SOURCE || !chapter::single_chapter(bytes) {
            return None;
        }
        let source = std::str::from_utf8(bytes).ok()?;
        let key = checkpoint::Key::hot_chapter(project, manifest, &focus.path)?;
        let mut state = self.state.lock().ok()?;
        if state.stopped
            || matches!(&state.unavailable, Some((previous, tree, since))
            if previous == &key && since.elapsed() < Duration::from_secs(
                if tree == &manifest.tree_sha256 { 30 } else { 3 }
            ))
        {
            return None;
        }
        if !matches!(&state.ready, Some((previous, worker)) if previous == &key && !worker.expired())
        {
            if let Some((previous, warm)) = &state.warming {
                if previous != &key {
                    warm.cancel();
                }
                return None;
            }
            let wrapper = chapter::draft(snapshot, focus)?;
            let warm = Cancellation::default();
            let job = Warmup {
                key: key.clone(),
                tree: manifest.tree_sha256,
                token: warm.clone(),
                snapshot: snapshot.clone(),
                focus: focus.clone(),
                wrapper,
            };
            state.warming = Some((key, warm));
            let retired = state.ready.take();
            let app = app.clone();
            tokio::task::spawn_blocking(move || {
                drop(retired);
                job.run(&app);
            });
            return None;
        }
        if !publish {
            return None;
        }
        let (_, worker) = state.ready.as_mut()?;
        let (page, image) = match worker.render(source, focus) {
            Ok(frame) => frame?,
            Err(error) => {
                trace(&error.message);
                state.ready.take();
                return None;
            }
        };
        token.check().ok()?;
        Some(HostedFrame {
            image,
            local_page: page,
            chapter: true,
            checkpoint: true,
        })
    }
}

struct Warmup {
    key: checkpoint::Key,
    tree: Sha256Digest,
    token: Cancellation,
    snapshot: Snapshot,
    focus: Anchor,
    wrapper: Vec<u8>,
}

impl Warmup {
    fn run(self, app: &AppState) {
        let Self {
            key,
            tree,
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
                    state.ready = Some((key, worker));
                    state.unavailable = None;
                }
                Err(error) => {
                    trace(&error.message);
                    state.unavailable = Some((key, tree, Instant::now()));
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

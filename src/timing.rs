use std::sync::OnceLock;
use std::time::Instant;

pub(crate) fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("HLATEX_TRACE_TIMINGS").is_some())
}

pub(crate) fn elapsed(stage: &str, started: Instant) {
    if enabled() {
        milliseconds(stage, started.elapsed().as_micros() as f64 / 1000.0);
    }
}

pub(crate) fn milliseconds(stage: &str, ms: f64) {
    if enabled() {
        eprintln!(
            "hlatex-timing {}",
            serde_json::json!({"stage": stage, "ms": ms})
        );
    }
}

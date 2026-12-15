//! Isolated LaTeX builds, revision tracking, and source-linked preview on Linux.

#[cfg(not(target_os = "linux"))]
compile_error!("hlatex requires Linux");

pub mod build;
pub mod doctor;
pub mod model;
pub mod profile;
pub mod runner;
pub mod service;
pub mod snapshot;

/// Version of the engine linked into this process.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

mod export;
mod fs;
mod timing;

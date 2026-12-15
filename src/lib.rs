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

mod export;
mod fs;

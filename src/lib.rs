#![cfg_attr(feature = "laravel", doc = include_str!("../README.md"))]
//! FFmpeg for Laravel Rust, with FFprobe for inspecting media.
// Integration tests share the [lints] table, so the documentation lint lives here.
#![warn(missing_docs)]
pub mod artifacts;
#[cfg(feature = "laravel")]
mod disk_input;
mod engine;
pub mod export;
#[cfg(feature = "laravel")]
pub mod laravel;
mod media;
pub mod probe;
pub mod streaming;
#[cfg(feature = "laravel")]
pub mod testing;
pub mod transforms;
mod workspace;

pub use artifacts::{Artifact, ArtifactInventory, ArtifactRole, HlsGroup};
pub use engine::{
    Config, Error, Ffmpeg, ProcessOutput, ProcessSummary, Progress, ProgressPhase, Result,
};
pub use http::header::{HeaderMap, HeaderName, HeaderValue};
pub use media::{HardwareDecoding, Media};
pub use probe::{Capabilities, ProbeResult, Stream};
pub use workspace::{ExportResult, Workspace};
#[cfg(feature = "laravel")]
pub mod parallel_hls;
#[cfg(feature = "laravel")]
pub mod playback;

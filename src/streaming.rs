//! Adaptive streaming, live HLS publication and inventory-scoped playback.
mod dash;
mod hls;
mod live;
mod playlist;

pub use dash::{DashExport, DashRepresentation, DashResult};
pub use hls::{Encryption, HlsExport, HlsPaths, HlsVariant, PlaylistType, Rendition};
pub use live::{LiveHls, LiveResult, LiveStatus, LiveStop};
pub use playlist::{
    HlsPlaylist, MediaResource, PlaybackBody, PlaybackResponse, PlaylistReference, Presentation,
    ResourceKind, merge_hls,
};

#[cfg(feature = "laravel")]
pub(crate) use playlist::{Inventory, byte_range, merge_hls_parts, relative_url, render_playlist};

use crate::{Error, ExportResult, Media, Result, Workspace};
use std::fs;
use std::path::{Path, PathBuf};

impl Media {
    /// Starts a finite HLS export with the given target segment duration in seconds, passed
    /// to FFmpeg as `-hls_time`. Saving accepts 0.1 to 3,600 seconds.
    pub fn hls(&self, segment_seconds: f64) -> HlsExport {
        HlsExport::new(self.clone(), segment_seconds)
    }

    /// Starts a finite DASH export with the given segment duration in seconds, passed to FFmpeg
    /// as `-seg_duration`. Saving accepts 0.1 to 3,600 seconds.
    pub fn dash(&self, segment_seconds: f64) -> DashExport {
        DashExport::new(self.clone(), segment_seconds)
    }

    /// Starts a live HLS session that publishes `segment_seconds` segments (0.1 to 3,600) and
    /// lists the most recent `window` segments (2 to 1,000) in its playlist.
    pub fn live_hls(&self, segment_seconds: f64, window: usize) -> LiveHls {
        LiveHls::new(self.clone(), segment_seconds, window)
    }
}

/// Generated children live in a fresh directory, so an old manifest remains playable
/// throughout a replacement. Only the entry manifest uses the caller's stable name.
pub(super) struct Bundle {
    workspace: Workspace,
    target: PathBuf,
    assets: tempfile::TempDir,
    engine: crate::Ffmpeg,
}

impl Bundle {
    fn new(media: &Media, target: &Path, extension: &str) -> Result<Self> {
        if target.extension().and_then(|v| v.to_str()) != Some(extension) {
            return Err(Error::invalid(format!(
                "Streaming output requires a .{extension} extension"
            )));
        }
        let parent = target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(parent)?;
        let assets = tempfile::Builder::new()
            .prefix("media-")
            .tempdir_in(parent)?;
        Ok(Self {
            workspace: Workspace::new(&media.engine)?,
            engine: media.engine.clone(),
            target: target.into(),
            assets,
        })
    }

    fn stage(&self) -> &Path {
        self.workspace.path()
    }
    fn namespace(&self) -> &str {
        self.assets.path().file_name().unwrap().to_str().unwrap()
    }

    fn publish(self, entry: &Path, children: &[PathBuf]) -> Result<ExportResult> {
        self.engine
            .report_phase(crate::ProgressPhase::Publication)?;
        let mut files = vec![self.target.clone()];
        for local in children {
            let name = local
                .strip_prefix(entry.parent().unwrap())
                .map_err(|_| Error::invalid("Unowned streaming artifact"))?;
            let target = self.assets.path().join(name);
            self.engine.check()?;
            self.workspace.publish(local, &target)?;
            files.push(target);
        }
        self.engine.check()?;
        self.workspace.publish(entry, &self.target)?;
        let _ = self.assets.keep();
        Ok(ExportResult::new(files))
    }
}

fn name_ok(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

fn validate_segment(seconds: f64) -> Result<()> {
    if !(0.1..=3600.0).contains(&seconds) {
        return Err(Error::invalid(
            "Segment duration must be between 0.1 and 3600 seconds",
        ));
    }
    Ok(())
}

fn path_arg(path: &Path) -> Result<String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| Error::invalid("FFmpeg streaming paths must be UTF-8"))
}

fn push(args: &mut Vec<String>, key: &str, value: impl ToString) {
    args.push(key.to_owned());
    args.push(value.to_string());
}

fn keyframes(args: &mut Vec<String>, key: &str, seconds: f64) {
    push(args, key, format!("expr:gte(t,n_forced*{seconds})"));
}

fn progress_duration(
    media: &Media,
    others: &[Media],
    clip: Option<(f64, f64)>,
) -> Result<Option<f64>> {
    let seconds = media
        .engine
        .input_durations(std::iter::once(media).chain(others))?;
    Ok(seconds
        .map(|d| clip.map_or(d, |(start, len)| (d - start).max(0.).min(len)))
        .filter(|d| *d > 0.))
}

fn read_playlist(path: &Path) -> Result<String> {
    use std::io::Read;
    let mut buffer = String::new();
    fs::File::open(path)?
        .take(16 * 1024 * 1024 + 1)
        .read_to_string(&mut buffer)?;
    let buffer = buffer.replace("\r\n", "\n");
    if buffer.len() > 16 * 1024 * 1024
        || !buffer.starts_with("#EXTM3U\n")
        || buffer.chars().any(|c| c.is_control() && c != '\n')
    {
        return Err(Error::invalid("Invalid or oversized HLS playlist"));
    }
    Ok(buffer)
}

fn files_in(directory: &Path) -> Result<Vec<PathBuf>> {
    let mut result = Vec::new();
    let mut dirs = vec![directory.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                dirs.push(entry.path());
            } else if kind.is_file() && entry.metadata()?.len() > 0 {
                result.push(entry.path());
            } else {
                return Err(Error::invalid("Invalid or empty streaming artifact"));
            }
        }
    }
    result.sort();
    Ok(result)
}

/// Merge explicit per-track settings with a rendition's default encoder and target bitrate.
fn encoder(
    codec: Option<&str>,
    bitrate: u32,
    settings: &crate::export::Track,
    kind: &str,
    clip: bool,
) -> Result<Option<crate::export::Track>> {
    let Some(codec) = codec else { return Ok(None) };
    let mut track = settings.clone();
    let codec = track
        .params
        .entry("c".into())
        .or_insert_with(|| codec.to_owned());
    if codec != "copy" && !track.params.contains_key("crf") {
        track
            .params
            .entry("b".into())
            .or_insert_with(|| bitrate.to_string());
    }
    track.validate(kind, clip)?;
    Ok(Some(track))
}

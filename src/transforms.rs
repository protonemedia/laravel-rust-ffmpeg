//! Thumbnail extraction, media composition and audio analysis.
use crate::{Error, ExportResult, Media, ProgressPhase, Result, Workspace};
use std::path::{Path, PathBuf};

// Keep geometry identical on general exports and the builders that own a sampling or mixing graph.
#[derive(Debug, Default)]
struct FilterList {
    entries: Vec<String>,
    invalid: Option<String>,
}

impl FilterList {
    fn push(&mut self, filter: String) {
        if let Err(e) = crate::export::validate_filter(&filter) {
            self.invalid.get_or_insert_with(|| e.to_string());
        }
        self.entries.push(filter);
    }
    fn geometry(&mut self, edit: impl FnOnce(crate::export::Output) -> crate::export::Output) {
        match crate::export::video_filter_chain(edit) {
            Ok(filters) => self.entries.extend(filters),
            Err(error) => {
                self.invalid.get_or_insert_with(|| error.to_string());
            }
        }
    }
    fn checked(&self) -> Result<&[String]> {
        if let Some(reason) = &self.invalid {
            return Err(Error::invalid(reason.clone()));
        }
        Ok(&self.entries)
    }
}

// Specialized graphs retain the same geometry methods and validation as a regular export.
macro_rules! geometry {
    ($root:tt $(.$field:tt)*) => {
        /// Scales to this width in pixels and computes an even height that keeps the display
        /// aspect ratio. The width must be positive and even.
        #[must_use]
        pub fn width(self, width: u32) -> Self {
            self.resize(Some(width), None)
        }

        /// Scales to this height in pixels and computes an even width that keeps the display
        /// aspect ratio. The height must be positive and even.
        #[must_use]
        pub fn height(self, height: u32) -> Self {
            self.resize(None, Some(height))
        }

        /// Scales to the given size in pixels with square pixels, using FFmpeg's `scale` filter.
        /// `None` for one side computes an even value that keeps the display aspect ratio; given
        /// sides must be positive and even, and at least one side is required.
        #[must_use]
        pub fn resize(mut self, width: impl Into<Option<u32>>, height: impl Into<Option<u32>>) -> Self {
            self.$root$(.$field)*.geometry(|output| output.resize(width.into(), height.into()));
            self
        }

        /// Scales down to fit inside the positive even bounds without padding or enlarging.
        #[must_use]
        pub fn scale_down(mut self, width: u32, height: u32) -> Self {
            self.$root$(.$field)*.geometry(|output| output.scale_down(width, height));
            self
        }

        /// Scales the picture to fit inside a `width` by `height` canvas, keeping its aspect ratio,
        /// and pads the centered result with the `background` color. The size must be positive and
        /// even; the color is a name or an RGB or RGBA hex value with a `#` or `0x` prefix.
        #[must_use]
        pub fn contain(mut self, width: u32, height: u32, background: &str) -> Self {
            self.$root$(.$field)*.geometry(|output| output.contain(width, height, background));
            self
        }

        /// Scales the picture to fill a `width` by `height` canvas, keeping its aspect ratio, and
        /// crops the overflow around the center. The size must be positive and even.
        #[must_use]
        pub fn cover(mut self, width: u32, height: u32) -> Self {
            self.$root$(.$field)*.geometry(|output| output.cover(width, height));
            self
        }

        /// Crops a `width` by `height` region at the `x` and `y` pixel offsets with FFmpeg's `crop`
        /// filter. `None` centers the region on that axis; the size must be positive and even.
        #[must_use]
        pub fn crop(mut self, width: u32, height: u32, x: Option<u32>, y: Option<u32>) -> Self {
            self.$root$(.$field)*.geometry(|output| output.crop(width, height, x, y));
            self
        }

        /// Places the picture on a `width` by `height` canvas filled with `color`, at the `x` and
        /// `y` pixel offsets, with FFmpeg's `pad` filter. `None` centers the picture on that axis;
        /// the size must be positive and even and the color must be a name or hex value.
        #[must_use]
        pub fn pad(mut self, width: u32, height: u32, x: Option<u32>, y: Option<u32>, color: &str) -> Self {
            self.$root$(.$field)*.geometry(|output| output.pad(width, height, x, y, color));
            self
        }

        /// Rotates the picture clockwise by 90, 180 or 270 degrees; -90, -180 and -270 rotate
        /// counterclockwise. Any other angle makes the builder return an invalid-settings error.
        #[must_use]
        pub fn rotate(mut self, degrees: i32) -> Self {
            self.$root$(.$field)*.geometry(|output| output.rotate(degrees));
            self
        }

        /// Converts to a constant frame rate with FFmpeg's `fps` filter. The rate is a positive
        /// number or a rational such as `30000/1001`.
        #[must_use]
        pub fn frame_rate(mut self, rate: impl ToString) -> Self {
            self.$root$(.$field)*.geometry(|output| output.frame_rate(rate));
            self
        }

        /// Removes the color saturation with FFmpeg's `hue=s=0` filter.
        #[must_use]
        pub fn grayscale(mut self) -> Self {
            self.$root$(.$field)*.geometry(|output| output.grayscale());
            self
        }

        /// Mirrors the picture left to right with FFmpeg's `hflip` filter.
        #[must_use]
        pub fn flip_horizontally(mut self) -> Self {
            self.$root$(.$field)*.geometry(|output| output.flip_horizontally());
            self
        }

        /// Turns the picture upside down with FFmpeg's `vflip` filter.
        #[must_use]
        pub fn flip_vertically(mut self) -> Self {
            self.$root$(.$field)*.geometry(|output| output.flip_vertically());
            self
        }

        /// Deinterlaces with FFmpeg's `bwdif` filter. `mode` is `frame` (one frame per frame) or
        /// `field` (one frame per field), `parity` is `auto`, `tff` or `bff`, and `only_interlaced`
        /// skips frames that are not flagged as interlaced.
        #[must_use]
        pub fn deinterlace(mut self, mode: &str, parity: &str, only_interlaced: bool) -> Self {
            self.$root$(.$field)*.geometry(|output| output.deinterlace(mode, parity, only_interlaced));
            self
        }

    };
}

/// FFmpeg passes in execution order. Each argument is one argv token following the
/// engine's common flags. File and measurement placeholders stand in for values bound
/// during execution. Probes, Rust-side WebVTT/JSON generation and publication run
/// outside these FFmpeg passes.
#[derive(Clone, Debug, serde::Serialize, PartialEq, Eq)]
pub struct TransformInspection {
    /// The FFmpeg passes in the order they run.
    pub passes: Vec<TransformPass>,
}

/// One FFmpeg invocation in a [`TransformInspection`].
#[derive(Clone, Debug, serde::Serialize, PartialEq, Eq)]
pub struct TransformPass {
    /// The progress phase reported while this pass runs: analysis for passes that prepare
    /// intermediate files or measure the input, encoding for passes that encode the result.
    pub phase: ProgressPhase,
    /// The FFmpeg arguments, one argv token each. Placeholders such as `[input:0]` and
    /// `[output:0]` stand in for files, and URLs read `[url]` when credential redaction is on.
    pub args: Vec<String>,
}

impl TransformPass {
    fn new(phase: ProgressPhase, args: Vec<String>) -> Self {
        Self { phase, args }
    }

    fn run(
        &self,
        media: &Media,
        duration: Option<f64>,
        pass: usize,
        total: usize,
    ) -> Result<crate::ProcessOutput> {
        media
            .engine
            .run_pass(&self.args, self.phase, duration, pass, total)
    }
}

fn describe(media: &Media, mut passes: Vec<TransformPass>) -> TransformInspection {
    for pass in &mut passes {
        pass.args = media.engine.redact_args(&pass.args);
    }
    TransformInspection { passes }
}

// Bind file arguments at construction, so user filters containing bracketed text
// are never rewritten when a plan is executed.
#[derive(Clone, Copy)]
enum Files<'a> {
    Preview,
    Staged(&'a Workspace),
}

impl Files<'_> {
    fn input(self, media: &Media, index: usize) -> Result<Vec<String>> {
        match self {
            Self::Preview => media.inspect_input_args(index),
            Self::Staged(_) => media.input_args(),
        }
    }

    fn artifact(self, filename: &str, placeholder: &str) -> Result<String> {
        match self {
            Self::Preview => Ok(placeholder.into()),
            Self::Staged(work) => path_arg(&work.path().join(filename)),
        }
    }

    fn output(self, dest: &Path) -> Result<String> {
        self.artifact(&format!("output.{}", extension(dest)?), "[output:0]")
    }
}

macro_rules! default_inspect {
    ($destination:literal) => {
        /// Describe the proposed FFmpeg passes without accessing files or running processes.
        pub fn inspect(&self) -> Result<TransformInspection> {
            self.inspect_for($destination)
        }
    };
}

fn stage(media: &Media) -> Result<Workspace> {
    media.engine.report_phase(ProgressPhase::Staging)?;
    Workspace::new(&media.engine)
}

fn probe_source(media: &Media) -> Result<crate::ProbeResult> {
    media.engine.report_phase(ProgressPhase::Probing)?;
    media.probe()
}

fn progress_duration(media: &Media) -> Result<Option<f64>> {
    if media.local_path().is_none() {
        return Ok(None);
    }
    media.engine.report_phase(ProgressPhase::Probing)?;
    media.engine.progress_duration(media)
}

mod analysis;
mod composition;
mod images;

pub use analysis::*;
pub use composition::*;
pub use images::*;

fn tokens(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

use crate::media::path_text as path_arg;

use crate::export::{Track, valid_color, validate_filter};

/// Validated scalar encoder settings for a stream which may already have a filter graph.
fn encoder_args(track: &Track, kind: &str, filtered: bool) -> Result<Vec<String>> {
    let mut args = Vec::new();
    track.append_encoder_options(&mut args, kind)?;
    if filtered
        && args
            .as_chunks::<2>()
            .0
            .iter()
            .any(|p| p[0] == format!("-c:{kind}") && p[1] == "copy")
    {
        return Err(Error::invalid("Filtered streams must be encoded"));
    }
    Ok(args)
}

fn extension(path: &Path) -> Result<String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default();
    if ext.is_empty() || !ext.bytes().all(|c| c.is_ascii_alphanumeric()) {
        return Err(Error::invalid(
            "The output filename must have a media extension",
        ));
    }
    Ok(ext.to_ascii_lowercase())
}

fn output_path(work: &Workspace, dest: &Path) -> Result<PathBuf> {
    Ok(work.path().join(format!("output.{}", extension(dest)?)))
}

fn validate_output(path: &Path) -> Result<()> {
    if !path.is_file() || path.metadata()?.len() == 0 {
        return Err(Error::invalid(
            "FFmpeg did not produce the expected nonempty artifact",
        ));
    }
    Ok(())
}

fn publish(media: &Media, work: &Workspace, staged: &Path, dest: &Path) -> Result<ExportResult> {
    validate_output(staged)?;
    media.engine.report_phase(ProgressPhase::Publication)?;
    work.publish(staged, dest)?;
    Ok(ExportResult::new(vec![dest.to_owned()]))
}

fn publish_media(
    media: &Media,
    work: &Workspace,
    staged: &Path,
    dest: &Path,
    video: bool,
    audio: bool,
) -> Result<ExportResult> {
    media.engine.report_phase(ProgressPhase::Validation)?;
    let output = media.engine.open(staged).probe()?;
    if output.has_video() != video || output.has_audio() != audio {
        return Err(Error::invalid(
            "The encoded artifact is missing or has unexpected media streams",
        ));
    }
    publish(media, work, staged, dest)
}

#[derive(Debug, Clone, Copy)]
struct Clip {
    start: f64,
    duration: Option<f64>,
}

impl Clip {
    fn validate(self) -> Result<()> {
        if !self.start.is_finite()
            || self.start < 0.0
            || self.duration.is_some_and(|t| !t.is_finite() || t <= 0.0)
        {
            return Err(Error::invalid(
                "A clip requires a nonnegative start and a positive finite duration",
            ));
        }
        Ok(())
    }

    fn append_output_args(self, args: &mut Vec<String>) -> Result<()> {
        self.validate()?;
        args.extend(["-ss".into(), self.start.to_string()]);
        if let Some(duration) = self.duration {
            args.extend(["-t".into(), duration.to_string()]);
        }
        Ok(())
    }

    fn filter(self, audio: bool) -> Result<String> {
        self.validate()?;
        let (trim, pts) = if audio {
            ("atrim", "asetpts")
        } else {
            ("trim", "setpts")
        };
        let duration = self
            .duration
            .map(|t| format!(":duration={t}"))
            .unwrap_or_default();
        Ok(format!(
            "{trim}=start={}{duration},{pts}=PTS-STARTPTS",
            self.start
        ))
    }
}

#[derive(Debug, Default)]
struct Processing {
    clip: Option<Clip>,
    filters: FilterList,
}

impl Processing {
    fn chain(&self, audio: bool) -> Result<Vec<String>> {
        let mut chain = Vec::new();
        if let Some(clip) = self.clip {
            chain.push(clip.filter(audio)?);
        }
        chain.extend_from_slice(self.filters.checked()?);
        Ok(chain)
    }

    fn clipped_duration(&self, duration: f64) -> Result<f64> {
        let Some(clip) = self.clip else {
            return Ok(duration);
        };
        clip.validate()?;
        if clip.start >= duration {
            return Err(Error::invalid(
                "Clip starts at or beyond the media duration",
            ));
        }
        Ok(clip.duration.unwrap_or(duration).min(duration - clip.start))
    }

    fn estimate(&self, duration: Option<f64>) -> Option<f64> {
        match (duration, self.clip) {
            (Some(d), _) => self.clipped_duration(d).ok(),
            (None, clip) => clip.and_then(|clip| clip.duration),
        }
    }
}

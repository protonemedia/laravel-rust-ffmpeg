//! Fluent single- and multi-output encoding.
mod compiler;
mod options;
mod recipe;
pub use recipe::OutputRecipe;
#[cfg(feature = "laravel")]
pub(crate) use recipe::validate_queue_graph;
mod resources;
mod settings;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::{Error, ExportResult, Media, Result, Workspace};
pub(crate) use options::remove as remove_options;
use resources::Resource;
use settings::timestamp;
pub use settings::{HardwareDevice, Seek, Track, Watermark, timecode};
pub(crate) use settings::{valid_color, validate_filter};

pub(crate) fn validate_input_options(tokens: &[String], restricted: bool) -> Result<()> {
    options::validate(tokens, options::Scope::Input, restricted)
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
enum Map {
    Spec(String),
    #[serde(skip)]
    Probed(crate::Stream, Option<usize>, bool),
}

#[derive(Default, Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    video: Track,
    audio: Track,
    video_tracks: BTreeMap<usize, Track>,
    audio_tracks: BTreeMap<usize, Track>,
    maps: Vec<Map>,
    omit_video: bool,
    omit_audio: bool,
    require_video: bool,
    clip: Option<(f64, Option<f64>, Seek)>,
    metadata_from: Option<usize>,
    explicit_metadata: bool,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "recipe::chapter_source"
    )]
    chapters_from: Option<Option<usize>>,
    tags: Vec<(Option<String>, String, String)>,
    dispositions: Vec<(String, String)>,
    options: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    fast_start: bool,
    #[serde(skip)]
    resources: Vec<Resource>,
    #[serde(skip)]
    invalid: Option<String>,
    #[serde(skip)]
    configured: bool,
}

impl Settings {
    fn fresh() -> Self {
        Self {
            metadata_from: Some(0),
            ..Self::default()
        }
    }
    fn error(&mut self, message: &str) {
        self.invalid.get_or_insert_with(|| message.to_owned());
    }
}

/// Compile the fluent geometry and filter setters shared by the transform builders.
pub(crate) fn video_filter_chain(configure: impl FnOnce(Output) -> Output) -> Result<Vec<String>> {
    let output = configure(Output::default());
    if let Some(message) = output.settings.invalid {
        return Err(Error::invalid(message));
    }
    let filters = output.settings.video.filters;
    for expression in &filters {
        validate_filter(expression)?;
    }
    Ok(filters)
}

/// Settings for one destination. Export builders share the same fluent methods.
#[derive(Clone, Debug)]
#[must_use]
pub struct Output<C = ()> {
    settings: Settings,
    state: C,
}

#[doc(hidden)]
#[derive(Clone)]
pub struct Composition {
    inputs: Vec<Media>,
    outputs: Vec<(PathBuf, Output)>,
    graph: Vec<String>,
    watermarks: Vec<(usize, Watermark)>,
    cover: Option<usize>,
    global: Vec<String>,
    two_pass: bool,
    resources: BTreeMap<String, Resource>,
    timeout: Option<Duration>,
    idle_timeout: Option<Duration>,
    cancellation: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl std::fmt::Debug for Composition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Composition")
            .field("inputs", &self.inputs)
            .field("outputs", &self.outputs)
            .field("graph", &self.graph)
            .field("watermarks", &self.watermarks)
            .field("cover", &self.cover)
            .field("global", &self.global)
            .field("two_pass", &self.two_pass)
            .field("resources", &self.resources)
            .field("timeout", &self.timeout)
            .field("idle_timeout", &self.idle_timeout)
            .field("cancellation", &self.cancellation.is_some())
            .finish()
    }
}

/// An export from one or more inputs. The [`Output`] setters configure the destination
/// passed to [`Output::save`]; [`Output::output`] declares several destinations instead.
pub type Export = Output<Composition>;

impl Default for Output {
    fn default() -> Self {
        Self::with_state(())
    }
}

impl Media {
    /// Starts an export with this media as input 0.
    pub fn export(&self) -> Export {
        Output::with_state(Composition {
            inputs: vec![self.clone()],
            outputs: vec![],
            graph: vec![],
            watermarks: vec![],
            cover: None,
            global: vec![],
            two_pass: false,
            resources: BTreeMap::new(),
            timeout: None,
            idle_timeout: None,
            cancellation: None,
        })
    }
}
impl<C> Output<C> {
    pub(crate) fn with_state(state: C) -> Self {
        Self {
            settings: Settings::fresh(),
            state,
        }
    }

    #[cfg(feature = "laravel")]
    pub(crate) fn into_parts(self) -> (C, Output) {
        (
            self.state,
            Output {
                settings: self.settings,
                state: (),
            },
        )
    }

    fn change(mut self, act: impl FnOnce(&mut Settings)) -> Self {
        self.settings.configured = true;
        act(&mut self.settings);
        self
    }
    /// Sets the video codec (`-c:v`), such as `libx264`, or `copy` to keep the input stream.
    /// A codec other than `copy` makes the source's video stream required.
    pub fn video(self, codec: impl Into<String>) -> Self {
        self.change(|s| {
            s.require_video = true;
            s.video.params.insert("c".into(), codec.into());
        })
    }
    /// Sets the audio codec (`-c:a`), such as `aac`, or `copy` to keep the input stream.
    pub fn audio(self, codec: impl Into<String>) -> Self {
        self.change(|s| {
            s.audio.params.insert("c".into(), codec.into());
        })
    }
    /// Sets the subtitle codec (`-c:s`), such as `mov_text`, `webvtt`, or `copy` to keep the
    /// input stream. Map the subtitle streams to include them, as with `map("0:s?")`.
    pub fn subtitle(self, codec: impl Into<String>) -> Self {
        let codec = codec.into();
        self.change(|s| {
            options::remove(&mut s.options, &["-c:s"]);
            s.options.extend(["-c:s".into(), codec]);
        })
    }
    /// Sets the target video bitrate (`-b:v`) in bits per second, or with a unit such as
    /// `2500k`. Cannot be combined with [`Output::crf`].
    pub fn video_bitrate(self, value: impl ToString) -> Self {
        self.change(|s| {
            s.require_video = true;
            s.video.params.insert("b".into(), value.to_string());
        })
    }
    /// Sets the target audio bitrate (`-b:a`) in bits per second, or with a unit such as `128k`.
    pub fn audio_bitrate(self, value: impl ToString) -> Self {
        self.change(|s| {
            s.audio.params.insert("b".into(), value.to_string());
        })
    }
    /// Sets the number of channels of every audio track (`-ac:a`), such as `2` for stereo.
    /// A track's [`Track::channels`] overrides it.
    pub fn audio_channels(self, count: u32) -> Self {
        self.audio_option("ac", count)
    }
    /// Sets the pixel format of every video track (`-pix_fmt:v`), such as `yuv420p` or
    /// `yuv420p10le`. An explicit format replaces the `yuv420p` default of `libx264`.
    pub fn pixel_format(self, format: impl Into<String>) -> Self {
        self.video_option("pix_fmt", format.into())
    }
    /// Places a keyframe every `frames` frames on every video track, without extra keyframes
    /// at scene changes (`-g:v`, `-keyint_min:v` and `-sc_threshold:v 0`). Must be positive.
    pub fn keyframe_interval(self, frames: u32) -> Self {
        self.video_option("g", frames)
            .video_option("keyint_min", frames)
            .video_option("sc_threshold", 0)
    }
    /// Moves the MP4 index to the start of the file (`-movflags +faststart`), so playback can
    /// begin before the whole file has downloaded. The destination must be an MP4, M4V, M4A,
    /// MOV or 3GP file.
    pub fn fast_start(self) -> Self {
        self.change(|s| {
            if !s.fast_start {
                s.options.extend(["-movflags".into(), "+faststart".into()]);
                s.fast_start = true;
            }
        })
    }
    /// Sets the video constant rate factor (`-crf:v`), where lower values mean higher quality.
    /// Must be zero or more, and cannot be combined with a target bitrate.
    pub fn crf(self, value: f64) -> Self {
        self.change(|s| {
            s.require_video = true;
            s.video.params.insert("crf".into(), value.to_string());
        })
    }
    /// Sets the video encoder preset (`-preset:v`), such as `medium`. Faster presets such as
    /// `veryfast` usually produce larger files at the same quality.
    pub fn preset(self, value: impl Into<String>) -> Self {
        self.change(|s| {
            s.require_video = true;
            s.video.params.insert("preset".into(), value.into());
        })
    }
    /// Sets a video encoder option for every video track, such as `pix_fmt` or `x264-params`,
    /// passed as `-name:v`. A leading `-` is ignored. Only allowlisted options with valid
    /// values are accepted.
    pub fn video_option(self, name: &str, value: impl ToString) -> Self {
        self.change(|s| {
            s.require_video = true;
            s.video
                .params
                .insert(name.trim_start_matches('-').into(), value.to_string());
        })
    }
    /// Sets an audio encoder option for every audio track, such as `ac` or `sample_fmt`,
    /// passed as `-name:a`. A leading `-` is ignored. Only allowlisted options with valid
    /// values are accepted.
    pub fn audio_option(self, name: &str, value: impl ToString) -> Self {
        self.change(|s| {
            s.audio
                .params
                .insert(name.trim_start_matches('-').into(), value.to_string());
        })
    }
    /// Tags the video with color primaries, transfer characteristics, matrix and range, such
    /// as `bt709` and `tv`, without converting the pixels. A transfer other than PQ
    /// (`smpte2084`) or HLG (`arib-std-b67`) also removes HDR10 mastering-display and
    /// content-light metadata.
    pub fn color(self, primaries: &str, transfer: &str, space: &str, range: &str) -> Self {
        let result = self
            .video_option("color_primaries", primaries)
            .video_option("color_trc", transfer)
            .video_option("colorspace", space)
            .video_option("color_range", range);
        let tag = |v: &str| {
            if v == "unspecified" {
                "unknown".to_owned()
            } else {
                v.to_owned()
            }
        };
        let trc = match transfer {
            "gamma22" => "bt470m",
            "gamma28" => "bt470bg",
            v => v,
        };
        let space = if space == "rgb" { "gbr" } else { space };
        let range = match range {
            "tv" => "limited",
            "pc" => "full",
            v => v,
        };
        let result = result.video_filter(format!(
            "setparams=color_primaries={}:color_trc={}:colorspace={}:range={}",
            tag(primaries),
            tag(trc),
            tag(space),
            tag(range)
        ));
        if matches!(transfer, "smpte2084" | "arib-std-b67") {
            result
        } else {
            result.video_filter("sidedata=mode=delete:type=MASTERING_DISPLAY_METADATA,sidedata=mode=delete:type=CONTENT_LIGHT_LEVEL")
        }
    }
    /// Overrides the shared video settings for one output video track, counted from zero
    /// after mapping. Each track may be configured once.
    pub fn video_stream(self, index: usize, settings: Track) -> Self {
        self.change(|s| {
            s.require_video = true;
            if s.video_tracks.insert(index, settings).is_some() {
                s.error("Video track already configured");
            }
        })
    }
    /// Overrides the shared audio settings for one output audio track, counted from zero
    /// after mapping. Each track may be configured once.
    pub fn audio_stream(self, index: usize, settings: Track) -> Self {
        self.change(|s| {
            if s.audio_tracks.insert(index, settings).is_some() {
                s.error("Audio track already configured");
            }
        })
    }
    /// Leaves the video stream out of the default stream selection. Cannot be combined
    /// with explicit maps.
    pub fn without_video(self) -> Self {
        self.change(|s| s.omit_video = true)
    }
    /// Leaves the audio stream out of the default stream selection. Cannot be combined
    /// with explicit maps.
    pub fn without_audio(self) -> Self {
        self.change(|s| s.omit_audio = true)
    }
    /// Adds an FFmpeg stream map (`-map`), such as `0:a:1` or a graph label like `[full]`,
    /// replacing the default selection. A trailing `?` makes the map optional, and a leading
    /// `-` removes streams selected by earlier maps.
    pub fn map(self, spec: impl Into<String>) -> Self {
        self.change(|s| s.maps.push(Map::Spec(spec.into())))
    }
    /// Maps a stream returned by probing one of the export's inputs. Pass `input` to choose
    /// between inputs opened from the same source, since the stream must identify exactly one input.
    pub fn map_stream(self, stream: &crate::Stream, input: Option<usize>, optional: bool) -> Self {
        self.change(|s| s.maps.push(Map::Probed(stream.clone(), input, optional)))
    }
    /// Maps audio track `track` of input `input`, both counted from zero. An optional map is
    /// skipped when the track does not exist.
    pub fn map_audio(self, input: usize, track: usize, optional: bool) -> Self {
        self.map(format!(
            "{input}:a:{track}{}",
            if optional { "?" } else { "" }
        ))
    }
    /// Maps video track `track` of input `input`, both counted from zero. An optional map is
    /// skipped when the track does not exist.
    pub fn map_video(self, input: usize, track: usize, optional: bool) -> Self {
        self.map(format!(
            "{input}:v:{track}{}",
            if optional { "?" } else { "" }
        ))
    }
    /// Maps every audio track of input `input` whose language tag matches `language`, such
    /// as `eng`. An optional map is skipped when no track matches.
    pub fn map_language(self, input: usize, language: &str, optional: bool) -> Self {
        if !options::matches(r"^[a-zA-Z][a-zA-Z0-9_-]*$", language) {
            return self.change(|s| s.error("Invalid language selector"));
        }
        self.map(format!(
            "{input}:a:m:language:{language}{}",
            if optional { "?" } else { "" }
        ))
    }
    /// Keeps `duration` seconds starting at `start` seconds, with accurate seeking. `None`
    /// keeps the rest of the input. A clipped output omits chapters unless
    /// [`Output::chapters_from`] selects them.
    pub fn clip(self, start: f64, duration: Option<f64>) -> Self {
        self.clip_with_seek(start, duration, Seek::Accurate)
    }
    /// Keeps the range from `start` to `end` seconds, with accurate seeking.
    pub fn clip_to(self, start: f64, end: f64) -> Self {
        self.clip(start, Some(end - start))
    }
    /// Clips like [`Output::clip`] with the given [`Seek`] mode. [`Seek::Keyframe`] needs a
    /// single input and output and no complex filter graph.
    pub fn clip_with_seek(self, start: f64, duration: Option<f64>, seek: Seek) -> Self {
        self.change(|s| {
            if !start.is_finite()
                || start < 0.
                || duration.is_some_and(|v| !v.is_finite() || v <= 0.)
            {
                s.error("Invalid clip range");
            }
            s.clip = Some((start, duration, seek));
        })
    }
    /// Appends a trusted FFmpeg filter expression, such as `hqdn3d`, to the video chain
    /// (`-filter:v`). Filters run in the order added and make the video stream required.
    pub fn video_filter(self, expr: impl Into<String>) -> Self {
        self.change(|s| {
            s.require_video = true;
            s.video.filters.push(expr.into());
        })
    }
    /// Appends a trusted FFmpeg filter expression, such as `highpass=f=200`, to the audio
    /// chain (`-filter:a`). Filters run in the order added.
    pub fn audio_filter(self, expr: impl Into<String>) -> Self {
        self.change(|s| s.audio.filters.push(expr.into()))
    }
    /// Scale to this width and compute an even height that preserves the display aspect ratio.
    pub fn width(self, width: u32) -> Self {
        self.resize(Some(width), None)
    }
    /// Scale to this height and compute an even width that preserves the display aspect ratio.
    pub fn height(self, height: u32) -> Self {
        self.resize(None, Some(height))
    }
    /// Scales to `w` by `h` pixels with square pixels. With one dimension, the other is computed
    /// to keep the display aspect ratio; with both, the picture is stretched. Dimensions must
    /// be positive and even.
    pub fn resize(self, w: impl Into<Option<u32>>, h: impl Into<Option<u32>>) -> Self {
        let (w, h) = (w.into(), h.into());
        if w.is_none() && h.is_none() || !even(w.unwrap_or(2), h.unwrap_or(2)) {
            return self.change(|s| s.error("Resize needs positive even dimensions"));
        }
        self.video_filter(format!(
            "scale=w={}:h={}:reset_sar=1",
            w.map_or(-2, i64::from),
            h.map_or(-2, i64::from)
        ))
    }
    /// Scales down to fit within the given positive even bounds. Preserves the display
    /// aspect ratio with square pixels, without padding or enlarging smaller pictures.
    pub fn scale_down(self, width: u32, height: u32) -> Self {
        if !even(width, height) {
            return self.change(|s| s.error("Scale-down bounds must be positive even dimensions"));
        }
        self.video_filter(format!(
            "scale=w='min(iw*sar,{width})':h='min(ih,{height})':force_original_aspect_ratio=decrease:force_divisible_by=2:reset_sar=1"
        ))
    }
    /// Fits the whole picture inside `w` by `h` pixels and fills the remaining space with
    /// `color`, such as `black` or `#RRGGBB`. Dimensions must be positive and even.
    pub fn contain(self, w: u32, h: u32, color: &str) -> Self {
        self.canvas(w, h, Some(color))
    }
    /// Fills `w` by `h` pixels by scaling the picture and cropping the centered overflow.
    /// Dimensions must be positive and even.
    pub fn cover(self, w: u32, h: u32) -> Self {
        self.canvas(w, h, None)
    }
    fn canvas(self, w: u32, h: u32, color: Option<&str>) -> Self {
        if !even(w, h) || color.is_some_and(|v| !valid_color(v)) {
            return self.change(|s| s.error("Invalid canvas size or color"));
        }
        let (mode, finish) = match color {
            Some(c) => (
                "decrease",
                format!("pad=w={w}:h={h}:x=(ow-iw)/2:y=(oh-ih)/2:color={c}"),
            ),
            None => (
                "increase",
                format!("crop=w={w}:h={h}:x=(iw-ow)/2:y=(ih-oh)/2"),
            ),
        };
        self.video_filter(format!("scale=w={w}:h={h}:force_original_aspect_ratio={mode}:force_divisible_by=2:reset_sar=1,{finish}"))
    }
    /// Crops to `w` by `h` pixels at offset `x`, `y`, centering on an axis whose offset is
    /// `None`. Dimensions must be positive and even.
    pub fn crop(self, w: u32, h: u32, x: Option<u32>, y: Option<u32>) -> Self {
        if !even(w, h) {
            return self.change(|s| s.error("Crop needs positive even dimensions"));
        }
        self.video_filter(format!(
            "crop=w={w}:h={h}:x={}:y={}:exact=1",
            offset(x, "(iw-ow)/2"),
            offset(y, "(ih-oh)/2")
        ))
    }
    /// Places the picture on a `w` by `h` canvas filled with `color`, at offset `x`, `y` or
    /// centered on an axis whose offset is `None`. Dimensions must be positive and even.
    pub fn pad(self, w: u32, h: u32, x: Option<u32>, y: Option<u32>, color: &str) -> Self {
        if !even(w, h) || !valid_color(color) {
            return self.change(|s| s.error("Invalid padding size or color"));
        }
        self.video_filter(format!(
            "pad=w={w}:h={h}:x={}:y={}:color={color}",
            offset(x, "(ow-iw)/2"),
            offset(y, "(oh-ih)/2")
        ))
    }
    /// Rotates the video clockwise by 90, 180 or 270 degrees, or by the negative equivalents.
    /// Other angles are rejected. Runs after FFmpeg applies the input's rotation metadata.
    pub fn rotate(self, degrees: i32) -> Self {
        match degrees {
            90 | -270 => self.video_filter("transpose=clock"),
            180 | -180 => self.video_filter("hflip,vflip"),
            270 | -90 => self.video_filter("transpose=cclock"),
            _ => self.change(|s| s.error("Rotation must be a quarter, half or three-quarter turn")),
        }
    }
    /// Mirrors the video left to right (`hflip`).
    pub fn flip_horizontally(self) -> Self {
        self.video_filter("hflip")
    }
    /// Flips the video upside down (`vflip`).
    pub fn flip_vertically(self) -> Self {
        self.video_filter("vflip")
    }
    /// Removes the color from the video (`hue=s=0`).
    pub fn grayscale(self) -> Self {
        self.video_filter("hue=s=0")
    }
    /// Deinterlaces with `bwdif`. `mode` is `frame` for one frame per frame or `field` for one
    /// frame per field, `parity` is `auto`, `tff` or `bff`, and `only_interlaced` limits
    /// processing to frames marked as interlaced.
    pub fn deinterlace(self, mode: &str, parity: &str, only_interlaced: bool) -> Self {
        if !matches!(mode, "frame" | "field") || !matches!(parity, "auto" | "tff" | "bff") {
            return self.change(|s| s.error("Unsupported deinterlace mode or parity"));
        }
        self.video_filter(format!(
            "bwdif=mode=send_{mode}:parity={parity}:deint={}",
            if only_interlaced { "interlaced" } else { "all" }
        ))
    }
    /// Converts to a constant frame rate, such as `30` or `30000/1001`, by dropping or
    /// duplicating frames (`fps`). Playback speed is preserved.
    pub fn frame_rate(self, rate: impl ToString) -> Self {
        let rate = rate.to_string();
        let parts: Vec<_> = rate.split('/').collect();
        if parts.len() > 2
            || parts
                .iter()
                .any(|v| !v.parse::<f64>().is_ok_and(|n| n.is_finite() && n > 0.0))
        {
            return self.change(|s| s.error("Frame rate must be a positive number or rational"));
        }
        self.video_filter(format!("fps=fps={rate}"))
    }
    /// Multiplies the audio volume by a linear factor, where `0.0` mutes and `1.0` keeps the
    /// level. Negative values are rejected.
    pub fn volume(self, multiplier: f64) -> Self {
        if !multiplier.is_finite() || multiplier < 0. {
            return self.change(|s| s.error("Volume must be nonnegative"));
        }
        self.audio_filter(format!("volume={multiplier}"))
    }
    /// Delays every audio channel by `seconds`, inserting silence at the start (`adelay`).
    pub fn delay_audio(self, seconds: f64) -> Self {
        let ms = seconds * 1000.;
        if !ms.is_finite() || ms < 0. {
            return self.change(|s| s.error("Invalid audio delay"));
        }
        self.audio_filter(format!("adelay=delays={ms}:all=1"))
    }
    /// Fades in over `duration` seconds starting at `start` seconds. The `video` and `audio`
    /// flags select the streams to fade; at least one must be set.
    pub fn fade_in(self, duration: f64, start: f64, video: bool, audio: bool) -> Self {
        self.fade("in", duration, start, video, audio)
    }
    /// Fades out over `duration` seconds starting at `start` seconds. The `video` and `audio`
    /// flags select the streams to fade; at least one must be set.
    pub fn fade_out(self, duration: f64, start: f64, video: bool, audio: bool) -> Self {
        self.fade("out", duration, start, video, audio)
    }
    fn fade(self, direction: &str, duration: f64, start: f64, video: bool, audio: bool) -> Self {
        self.change(|s| {
            if !duration.is_finite()
                || duration <= 0.
                || !start.is_finite()
                || start < 0.
                || (!video && !audio)
            {
                s.error("Invalid fade");
                return;
            }
            let timing = format!("t={direction}:st={start}:d={duration}");
            if video {
                s.video.filters.push(format!("fade={timing}"));
            }
            if audio {
                s.audio.filters.push(format!("afade={timing}"));
            }
        })
    }
    /// Adds output options, such as `-movflags +faststart` or `-c:s copy`. With
    /// [`Config::restrict_options`](crate::Config::restrict_options), only allowlisted options
    /// are accepted; package-controlled flags such as `-map` are always rejected.
    pub fn output_options<I, S>(self, tokens: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.change(|s| s.options.extend(tokens.into_iter().map(Into::into)))
    }
    /// Drops the source's global metadata (`-map_metadata -1`). Pass `true` to drop the
    /// chapters as well.
    pub fn without_metadata(self, chapters: bool) -> Self {
        self.change(|s| {
            s.explicit_metadata = true;
            s.metadata_from = None;
            if chapters {
                s.chapters_from = Some(None);
            }
        })
    }
    /// Copies global metadata from input `input`, or none with `None` (`-map_metadata`).
    /// Defaults to input 0.
    pub fn metadata_from(self, input: Option<usize>) -> Self {
        self.change(|s| {
            s.explicit_metadata = true;
            s.metadata_from = input;
        })
    }
    /// Copies chapters from input `input`, or none with `None` (`-map_chapters`). By default,
    /// chapters come from input 0 unless the output is clipped.
    pub fn chapters_from(self, input: Option<usize>) -> Self {
        self.change(|s| s.chapters_from = Some(input))
    }
    /// Sets a global metadata tag, such as `title` (`-metadata key=value`).
    pub fn metadata(self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.change(|s| s.tags.push((None, key.into(), value.into())))
    }
    /// Sets a metadata tag on the output streams matching `selector`, such as `a:0`
    /// (`-metadata:s:a:0`). Selectors address the output stream order.
    pub fn stream_metadata(
        self,
        selector: impl Into<String>,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        self.change(|s| {
            s.tags
                .push((Some(selector.into()), key.into(), value.into()))
        })
    }
    /// Sets the disposition of the output streams matching `selector`, such as `a:0`. Join
    /// flags with `+`, as in `default+comment`; an empty string or `0` clears them.
    pub fn disposition(self, selector: impl Into<String>, flags: impl Into<String>) -> Self {
        self.change(|s| s.dispositions.push((selector.into(), flags.into())))
    }
}
fn even(w: u32, h: u32) -> bool {
    w > 0 && h > 0 && w.is_multiple_of(2) && h.is_multiple_of(2)
}
fn offset(n: Option<u32>, default: &str) -> String {
    n.map_or_else(|| default.into(), |v| v.to_string())
}

impl Export {
    /// Limit the complete operation, including probes, both passes and publication.
    pub fn timeout(mut self, duration: Duration) -> Self {
        if duration.is_zero() {
            self.settings
                .error("The operation timeout must be positive");
        }
        self.state.timeout = Some(duration);
        self
    }
    /// Stop a child after this much time without producing output.
    pub fn idle_timeout(mut self, duration: Duration) -> Self {
        if duration.is_zero() {
            self.settings.error("The idle timeout must be positive");
        }
        self.state.idle_timeout = Some(duration);
        self
    }
    /// Calls `observer` with the phase changes and FFmpeg progress of this export, including
    /// both passes of two-pass encoding. Replaces an observer set on the source's engine.
    pub fn on_progress(
        mut self,
        observer: impl Fn(&crate::Progress) + Send + Sync + 'static,
    ) -> Self {
        let media = &mut self.state.inputs[0];
        media.engine = media.engine.clone().on_progress(observer);
        self
    }
    /// Stops the export with [`Error::Cancelled`] once `predicate` returns `true`. Replaces an
    /// earlier predicate set on this export; checks registered on the engine still apply.
    pub fn cancel_when(mut self, predicate: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        self.state.cancellation = Some(Arc::new(predicate));
        self
    }
    /// Adds another input. Inputs are numbered from zero in insertion order, with the source
    /// media as input 0.
    pub fn input(mut self, media: Media) -> Self {
        self.state.inputs.push(media);
        self
    }
    /// Adds another input and returns its index for stream maps and graph labels.
    pub fn add_input(&mut self, media: Media) -> usize {
        let index = self.state.inputs.len();
        self.state.inputs.push(media);
        index
    }
    /// Appends a chain to the `-filter_complex` graph; repeated calls are joined with `;`.
    /// Outputs must then map their streams explicitly, and each graph label needs one
    /// producer and one consumer.
    pub fn filter_complex(mut self, expr: impl Into<String>) -> Self {
        self.state.graph.push(expr.into());
        self
    }
    /// Adds global FFmpeg options placed before the inputs, such as `-filter_threads` or
    /// `-init_hw_device`. With [`Config::restrict_options`](crate::Config::restrict_options),
    /// only allowlisted global options are accepted.
    pub fn global_options<I, S>(mut self, tokens: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.state.global.extend(tokens.into_iter().map(Into::into));
        self
    }
    /// Declares a hardware device before the inputs (`-init_hw_device`), and with
    /// [`HardwareDevice::for_filters`] also selects it for filters (`-filter_hw_device`).
    /// Declare a parent device before the devices derived from it. Declaring a name again
    /// replaces its earlier declaration.
    pub fn hardware_device(mut self, device: HardwareDevice) -> Self {
        let declaration = match device.declaration() {
            Ok(declaration) => declaration,
            Err(error) => {
                self.settings.error(&error.to_string());
                return self;
            }
        };
        let global = &mut self.state.global;
        let earlier = global.windows(2).position(|pair| {
            pair[0] == "-init_hw_device"
                && pair[1]
                    .split_once('=')
                    .is_some_and(|(_, rest)| rest.split(['@', ':']).next() == Some(&device.name))
        });
        match earlier {
            Some(i) => global[i + 1] = declaration,
            None => global.extend(["-init_hw_device".into(), declaration]),
        }
        if device.filters {
            options::remove(global, &["-filter_hw_device"]);
            global.extend(["-filter_hw_device".into(), device.name]);
        }
        self
    }
    /// Declares a local output at `path`, configured by `config` on a fresh [`Output`]. Run
    /// the declared outputs together with [`Output::save_outputs`].
    pub fn output(self, path: impl AsRef<Path>, config: impl FnOnce(Output) -> Output) -> Self {
        self.with_output(path, config(Output::default()))
    }

    /// Add a local output using settings prepared with [`Output::default`].
    pub fn with_output(mut self, path: impl AsRef<Path>, settings: Output) -> Self {
        self.state
            .outputs
            .push((path.as_ref().to_owned(), settings));
        self
    }
    /// Adds `image`, a PNG, JPEG or GIF, as an input and overlays it on the video of each
    /// output after the output's video filters. The video must be encoded, not copied.
    pub fn watermark(mut self, image: Media, mark: Watermark) -> Self {
        let index = self.add_input(image);
        self.state.watermarks.push((index, mark));
        self
    }
    /// Attaches a PNG or JPEG as cover art to a single MP4, M4A or MP3 output while copying
    /// the source's streams unchanged. Only one cover image may be attached.
    pub fn cover_art(mut self, image: Media) -> Self {
        let i = self.add_input(image);
        if self.state.cover.replace(i).is_some() {
            self.settings.error("Only one cover image can be attached");
        }
        self
    }
    /// Encodes each output in two passes with private encoder statistics. Each output needs a
    /// video encoder and a target bitrate, without per-track video overrides.
    pub fn two_pass(mut self) -> Self {
        self.state.two_pass = true;
        self
    }
}

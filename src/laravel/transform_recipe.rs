//! Serializable transformations for jobs that may run on another Laravel worker.
use super::{DiskPath, ExportOperation};
use crate::export::{OutputRecipe, Track};
use crate::transforms::{Fit, audio_only};
use crate::{Error, ExportResult, Media, Result};
use serde::{Deserialize, Deserializer, Serialize, de::DeserializeOwned};
use std::path::Path;

/// Audio layout that a transcoded join converts every input to. Defaults to 48 kHz stereo.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AudioConformance {
    /// Output sample rate in hertz. Must be positive.
    pub sample_rate: u32,
    /// Output channel count, 1 or 2.
    pub channels: u8,
    /// Optional zero-based channel of each input's first audio track.
    pub source_channel: Option<u32>,
}

impl Default for AudioConformance {
    fn default() -> Self {
        Self {
            sample_rate: 48000,
            channels: 2,
            source_channel: None,
        }
    }
}

/// Settings for [`TransformRecipe::AudioMix`] and [`TransformRecipe::BackgroundMusic`].
/// Gains are nonnegative amplitude multipliers.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MixSettings {
    /// Defaults to 1 for an audio mix and 0.2 for background music.
    pub added_volume: Option<f64>,
    /// Gain on the primary input's audio. `None` keeps the builder's default of 1.
    pub original_volume: Option<f64>,
    /// Halves each contribution while the original audio is present, to avoid clipping.
    pub normalize: bool,
    /// Delay of the added track in seconds, rounded to the nearest 48 kHz sample. Must be nonnegative.
    pub offset: f64,
    /// Defaults to false for an audio mix and true for background music.
    pub repeat: Option<bool>,
    /// Drops the video stream and writes audio only.
    pub without_video: bool,
    /// Video encoder settings and filters. Without filters, the video may use stream copy.
    pub video: Track,
    /// Audio encoder settings and filters for the mixed track.
    pub audio: Track,
}

/// Two-pass loudness normalization targets for [`TransformRecipe::Loudness`]. The defaults
/// match [`TransformRecipe::loudness`]: -23 LUFS, -2 dBTP, 7 LU, linear, 48 kHz, AAC.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LoudnessSettings {
    /// Integrated loudness target in LUFS, from -70 to -5.
    pub integrated: f64,
    /// True-peak ceiling in dBTP, from -9 to 0.
    pub true_peak: f64,
    /// Loudness range target in LU, from 1 to 50.
    pub range: f64,
    /// Requests linear normalization. FFmpeg may fall back to dynamic normalization.
    pub linear: bool,
    /// Output sample rate in hertz, from 8000 to 192000.
    pub sample_rate: u32,
    /// Zero-based index of the audio track to normalize.
    pub audio_track: u32,
    /// Accurate clip in seconds, given as (start, optional duration).
    pub clip: Option<(f64, Option<f64>)>,
    /// Audio encoder settings and filters. It may not set `ar`, `ac` or `channel_layout`.
    pub encoder: Track,
}

impl Default for LoudnessSettings {
    fn default() -> Self {
        Self {
            integrated: -23.,
            true_peak: -2.,
            range: 7.,
            linear: true,
            sample_rate: 48000,
            audio_track: 0,
            clip: None,
            encoder: Track::default().codec("aac"),
        }
    }
}

/// A track that a speed change maps explicitly, by zero-based ordinal within its type.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamSelection {
    /// The audio track with this ordinal.
    Audio(usize),
    /// The motion video track with this ordinal.
    Video(usize),
}

/// Transform inputs use named disks and keys. Encoder parameters and self-contained filters
/// are restored on the worker. Source-specific metadata is read again there.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum TransformRecipe {
    /// Turns a single image into a video without audio.
    Still {
        /// Video duration in seconds. Must be finite and positive.
        #[serde(deserialize_with = "restore_json")]
        duration: f64,
        /// Frame rate in frames per second, from 1 to 240.
        frame_rate: u32,
        /// Exact frame size as `[width, height]`, both even and positive. `None` keeps the image size.
        size: Option<[u32; 2]>,
        /// Video encoder settings and filters. Defaults to `libx264`.
        #[serde(default = "still_encoder")]
        encoder: Track,
    },
    /// Changes playback speed while preserving audio pitch.
    Speed {
        /// Speed multiplier, such as 2 for double speed. Must be finite and positive.
        #[serde(deserialize_with = "restore_json")]
        factor: f64,
        /// Tracks to keep, in output order. An empty list selects the first tracks automatically.
        /// Explicit maps cannot be combined with `without_video` or `without_audio`.
        #[serde(default)]
        maps: Vec<StreamSelection>,
        /// Drops video and writes audio only.
        #[serde(default)]
        without_video: bool,
        /// Drops audio. The output must still contain video.
        #[serde(default)]
        without_audio: bool,
        /// Requires a target bitrate in the video encoder settings.
        #[serde(default)]
        two_pass: bool,
        /// Video encoder settings and filters.
        #[serde(default)]
        video: Track,
        /// Audio encoder settings and filters.
        #[serde(default)]
        audio: Track,
    },
    /// Normalizes one audio track to a loudness target in two passes and writes audio only.
    Loudness {
        /// Targets, track, clip and encoder. Omitted fields use the [`LoudnessSettings`] defaults.
        #[serde(default, deserialize_with = "restore_json")]
        settings: LoudnessSettings,
    },
    /// A lossless concat input, then an ordinary output recipe. Defaults to stream copy.
    Concat {
        /// Clips appended after the primary input, in order. At least one.
        following: Vec<DiskPath>,
        /// Output settings for the joined stream. `None` copies video and audio.
        #[serde(default, deserialize_with = "restore_json")]
        output: Option<Box<OutputRecipe>>,
    },
    /// Encodes every clip to a common frame size, frame rate and audio layout, then joins them.
    ConcatTranscoded {
        /// Clips appended after the primary input, in order. At least one.
        following: Vec<DiskPath>,
        /// Canvas size as `[width, height]` in pixels.
        size: [u32; 2],
        /// Output frame rate as a positive number or rational, such as `30` or `30000/1001`.
        frame_rate: String,
        /// How each clip fills the canvas.
        fit: Fit,
        /// Omit this field or use null for video-only output.
        conform_audio: Option<AudioConformance>,
        /// Requires a target bitrate in the video encoder settings.
        #[serde(default)]
        two_pass: bool,
        /// Video encoder settings, without filters.
        #[serde(default)]
        video: Track,
        /// Audio encoder settings, without filters. Must be empty for video-only output.
        #[serde(default)]
        audio: Track,
    },
    /// Mixes an added audio track into the primary input. By default, both tracks have a gain
    /// of 1 and the added track plays once.
    AudioMix {
        /// The added audio source.
        audio: DiskPath,
        /// Levels, timing and encoder settings for the mix.
        #[serde(default, deserialize_with = "restore_json")]
        settings: MixSettings,
    },
    /// Mixes music under the primary input. By default, the music repeats at a gain of 0.2.
    BackgroundMusic {
        /// The music source.
        music: DiskPath,
        /// Levels, timing and encoder settings for the mix.
        #[serde(default, deserialize_with = "restore_json")]
        settings: MixSettings,
    },
}

// Internally tagged enums buffer JSON decimals. The framework enables arbitrary_precision,
// which encodes those tokens as private maps while buffering. Restore their numeric type
// before deserializing scalar values or nested settings such as clip tuples.
pub(crate) fn restore_json<'de, D: Deserializer<'de>, T: DeserializeOwned>(
    deserializer: D,
) -> std::result::Result<T, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    serde_json::from_value(value).map_err(serde::de::Error::custom)
}

fn still_encoder() -> Track {
    Track::default().codec("libx264")
}

impl TransformRecipe {
    /// Creates a [`TransformRecipe::Still`] of `duration` seconds at `frame_rate` frames per
    /// second, encoded with `libx264` at the image's size.
    pub fn still(duration: f64, frame_rate: u32) -> Self {
        Self::Still {
            duration,
            frame_rate,
            size: None,
            encoder: still_encoder(),
        }
    }
    /// Creates a [`TransformRecipe::Speed`] that multiplies playback speed by `factor` and keeps
    /// the automatically selected tracks.
    pub fn speed(factor: f64) -> Self {
        Self::Speed {
            factor,
            maps: Vec::new(),
            without_video: false,
            without_audio: false,
            two_pass: false,
            video: Track::default(),
            audio: Track::default(),
        }
    }
    /// Creates a [`TransformRecipe::Loudness`] with the default [`LoudnessSettings`].
    pub fn loudness() -> Self {
        Self::Loudness {
            settings: LoudnessSettings::default(),
        }
    }
    /// Creates a [`TransformRecipe::Concat`] that appends `following` to the primary input
    /// without re-encoding.
    pub fn concat(following: Vec<DiskPath>) -> Self {
        Self::Concat {
            following,
            output: None,
        }
    }
    /// Creates a [`TransformRecipe::ConcatTranscoded`] that fits every clip inside a `size`
    /// canvas at `frame_rate` and conforms audio to 48 kHz stereo.
    pub fn concat_transcoded(
        following: Vec<DiskPath>,
        size: [u32; 2],
        frame_rate: impl ToString,
    ) -> Self {
        Self::ConcatTranscoded {
            following,
            size,
            frame_rate: frame_rate.to_string(),
            fit: Fit::Contain,
            conform_audio: Some(AudioConformance::default()),
            two_pass: false,
            video: Track::default(),
            audio: Track::default(),
        }
    }
    /// Creates a [`TransformRecipe::AudioMix`] that adds the track at `audio` with default settings.
    pub fn mix_audio(audio: DiskPath) -> Self {
        Self::AudioMix {
            audio,
            settings: MixSettings::default(),
        }
    }
    /// Creates a [`TransformRecipe::BackgroundMusic`] that adds the music at `music` with
    /// default settings.
    pub fn background_music(music: DiskPath) -> Self {
        Self::BackgroundMusic {
            music,
            settings: MixSettings::default(),
        }
    }

    pub(crate) fn inputs(&self) -> Vec<&DiskPath> {
        match self {
            Self::Concat { following, .. } | Self::ConcatTranscoded { following, .. } => {
                following.iter().collect()
            }
            Self::AudioMix { audio, .. } => vec![audio],
            Self::BackgroundMusic { music, .. } => vec![music],
            _ => vec![],
        }
    }

    pub(crate) fn validate(&self, output: &DiskPath) -> Result<()> {
        output.validate()?;
        ExportOperation::Encode.validate(output)?;
        for extra in self.inputs() {
            extra.validate()?;
            crate::media::standalone_path(Path::new(&extra.path))?;
            if extra == output {
                return Err(Error::invalid(
                    "A transform cannot replace any of its input objects",
                ));
            }
        }
        let audio_file = audio_only(Path::new(&output.path))?;
        let valid = match self {
            Self::Still {
                duration,
                frame_rate,
                size,
                encoder,
            } => {
                validate_track(encoder, "v", true)?;
                !audio_file
                    && duration.is_finite()
                    && *duration > 0.0
                    && (1..=240).contains(frame_rate)
                    && size.is_none_or(even_size)
            }
            Self::Speed {
                factor,
                maps,
                without_video,
                without_audio,
                two_pass,
                video,
                audio,
            } => {
                validate_track(video, "v", true)?;
                validate_track(audio, "a", true)?;
                let maps_video = maps.iter().any(|m| matches!(m, StreamSelection::Video(_)));
                let can_write_video =
                    !audio_file && !without_video && (maps.is_empty() || maps_video);
                factor.is_finite()
                    && *factor > 0.0
                    && (!without_audio || can_write_video)
                    && (maps.is_empty() || !(*without_audio || *without_video))
                    && (!two_pass || (can_write_video && video.params.contains_key("b")))
                    && (!audio_file || !maps_video)
            }
            Self::Loudness { settings: s } => {
                validate_track(&s.encoder, "a", true)?;
                (-70.0..=-5.0).contains(&s.integrated)
                    && (-9.0..=0.0).contains(&s.true_peak)
                    && (1.0..=50.0).contains(&s.range)
                    && (8000..=192000).contains(&s.sample_rate)
                    && s.clip.is_none_or(|(start, duration)| {
                        start.is_finite()
                            && start >= 0.0
                            && duration.is_none_or(|d| d.is_finite() && d > 0.0)
                    })
                    && !s
                        .encoder
                        .params
                        .keys()
                        .any(|p| matches!(p.as_str(), "ar" | "ac" | "channel_layout"))
            }
            Self::Concat {
                following,
                output: recipe,
            } => {
                if let Some(recipe) = recipe {
                    crate::Ffmpeg::default()
                        .open("input")
                        .export()
                        .with_recipe(recipe)
                        .inspect_for(Some(Path::new(&output.path)))?;
                }
                !following.is_empty()
            }
            Self::ConcatTranscoded {
                following,
                size,
                frame_rate,
                fit,
                conform_audio,
                two_pass,
                video,
                audio,
            } => {
                if !video.filters.is_empty() || !audio.filters.is_empty() {
                    return Err(Error::invalid(
                        "Transcoded concat owns the conformance filters",
                    ));
                }
                validate_track(video, "v", true)?;
                validate_track(audio, "a", true)?;
                crate::export::video_filter_chain(|out| {
                    match fit {
                        Fit::Contain => out.contain(size[0], size[1], "black"),
                        Fit::Cover => out.cover(size[0], size[1]),
                        Fit::Stretch => out.resize(Some(size[0]), Some(size[1])),
                    }
                    .frame_rate(frame_rate)
                })?;
                !following.is_empty()
                    && !audio_file
                    && (!*two_pass || video.params.contains_key("b"))
                    && conform_audio
                        .as_ref()
                        .is_none_or(|c| c.sample_rate > 0 && matches!(c.channels, 1 | 2))
                    && (conform_audio.is_some() || audio.params.is_empty())
            }
            Self::BackgroundMusic { settings: s, .. } | Self::AudioMix { settings: s, .. } => {
                validate_track(&s.video, "v", false)?;
                validate_track(&s.audio, "a", true)?;
                s.offset.is_finite()
                    && s.offset >= 0.0
                    && [s.added_volume, s.original_volume]
                        .into_iter()
                        .flatten()
                        .all(|gain| gain.is_finite() && gain >= 0.0)
            }
        };
        if !valid {
            return Err(Error::invalid(
                "Invalid transform settings or incompatible output container",
            ));
        }
        Ok(())
    }

    pub(crate) fn render(
        &self,
        media: &Media,
        extras: &[Media],
        target: &Path,
    ) -> Result<ExportResult> {
        if self.inputs().len() != extras.len() {
            return Err(Error::invalid(
                "The staged input count does not match the transform recipe",
            ));
        }
        match self {
            Self::Still {
                duration,
                frame_rate,
                size,
                encoder,
            } => {
                let mut builder = media
                    .still(*duration, *frame_rate)
                    .video_settings(scalar(encoder));
                if let Some([w, h]) = size {
                    builder = builder.resize(*w, *h);
                }
                for f in &encoder.filters {
                    builder = builder.video_filter(f);
                }
                builder.save(target)
            }
            Self::Speed {
                factor,
                maps,
                without_video,
                without_audio,
                two_pass,
                video,
                audio,
            } => {
                let mut builder = media
                    .speed(*factor)
                    .video_settings(scalar(video))
                    .audio_settings(scalar(audio));
                for m in maps {
                    builder = match m {
                        StreamSelection::Audio(n) => builder.map_audio(*n),
                        StreamSelection::Video(n) => builder.map_video(*n),
                    }
                }
                if *without_video {
                    builder = builder.without_video();
                }
                if *without_audio {
                    builder = builder.without_audio();
                }
                if *two_pass {
                    builder = builder.two_pass(video_bitrate(video)?);
                }
                for f in &video.filters {
                    builder = builder.video_filter(f);
                }
                for f in &audio.filters {
                    builder = builder.audio_filter(f);
                }
                builder.save(target)
            }
            Self::Loudness { settings: s } => {
                let mut builder = media
                    .normalize_loudness()
                    .targets(s.integrated, s.true_peak, s.range)
                    .linear(s.linear)
                    .sample_rate(s.sample_rate)
                    .audio_track(s.audio_track)
                    .audio_settings(scalar(&s.encoder));
                if let Some((start, duration)) = s.clip {
                    builder = builder.clip(start, duration);
                }
                for f in &s.encoder.filters {
                    builder = builder.audio_filter(f);
                }
                Ok(builder.save(target)?.export)
            }
            Self::Concat { output, .. } => {
                let mut builder = media.concat(extras)?.export();
                builder = match output {
                    Some(recipe) => builder.with_recipe(recipe),
                    None => builder.video("copy").audio("copy"),
                };
                builder.save(target)
            }
            Self::ConcatTranscoded {
                size,
                frame_rate,
                fit,
                conform_audio,
                two_pass,
                video,
                audio,
                ..
            } => {
                let mut builder = media
                    .concat_transcoded(extras)
                    .conform_video(size[0], size[1], frame_rate, *fit)
                    .video_settings(video.clone())
                    .audio_settings(audio.clone());
                if *two_pass {
                    builder = builder.two_pass(video_bitrate(video)?);
                }
                match conform_audio {
                    Some(c) => builder.conform_audio(c.sample_rate, c.channels, c.source_channel),
                    None => builder.without_audio(),
                }
                .save(target)
            }
            Self::AudioMix { settings: s, .. } | Self::BackgroundMusic { settings: s, .. } => {
                let added = extras
                    .first()
                    .ok_or_else(|| Error::invalid("Audio mixing requires one extra input"))?;
                let mut builder = if matches!(self, Self::BackgroundMusic { .. }) {
                    media.background_music(added)
                } else {
                    media.mix_audio(added)
                };
                builder = builder
                    .at(s.offset)
                    .normalize(s.normalize)
                    .video_settings(scalar(&s.video))
                    .audio_settings(scalar(&s.audio));
                if let Some(gain) = s.added_volume {
                    builder = builder.added_volume(gain);
                }
                if let Some(gain) = s.original_volume {
                    builder = builder.original_volume(gain);
                }
                if let Some(repeat) = s.repeat {
                    builder = builder.repeat(repeat);
                }
                if s.without_video {
                    builder = builder.without_video();
                }
                for f in &s.video.filters {
                    builder = builder.video_filter(f);
                }
                for f in &s.audio.filters {
                    builder = builder.audio_filter(f);
                }
                builder.save(target)
            }
        }
    }
}

fn scalar(track: &Track) -> Track {
    let mut settings = track.clone();
    settings.filters.clear();
    settings
}

fn even_size(size: [u32; 2]) -> bool {
    size.into_iter().all(|n| n > 0 && n.is_multiple_of(2))
}

fn video_bitrate(track: &Track) -> Result<&str> {
    track
        .params
        .get("b")
        .map(String::as_str)
        .ok_or_else(|| Error::invalid("Two-pass encoding requires a video bitrate"))
}

fn validate_track(track: &Track, kind: &str, filtered: bool) -> Result<()> {
    track.validate(kind, filtered)?;
    if !track.filters.is_empty() {
        // Reuse ordinary queue recipe checks to reject resources and worker-local paths.
        OutputRecipe::new(|mut out| {
            for filter in &track.filters {
                out = if kind == "a" {
                    out.audio_filter(filter)
                } else {
                    out.video_filter(filter)
                };
            }
            out
        })?;
    }
    Ok(())
}

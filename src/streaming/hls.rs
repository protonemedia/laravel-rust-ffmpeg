use super::{
    Bundle, Presentation, files_in, keyframes, name_ok, path_arg, push, read_playlist,
    validate_segment,
};
use crate::{Error, ExportResult, Media, Result, export::Watermark};
use aes::cipher::{BlockModeEncrypt, KeyIvInit, block_padding::Pkcs7};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;

/// The playlist type written to each media playlist of a finite HLS export. Every type
/// publishes complete playlists that end with `EXT-X-ENDLIST`.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum PlaylistType {
    /// Writes `EXT-X-PLAYLIST-TYPE:VOD`. The default, and required for merging and parallel
    /// composition.
    Vod,
    /// Writes `EXT-X-PLAYLIST-TYPE:EVENT`.
    Event,
    /// Omits the `EXT-X-PLAYLIST-TYPE` tag.
    Live,
}

/// AES-128 key policy for an encrypted MPEG-TS HLS export. Every segment gets its own random IV.
#[derive(Clone)]
pub enum Encryption {
    /// Generates one random 16-byte key per save, shared by every variant and audio rendition.
    Random,
    /// Uses these 16 raw bytes as the only key.
    Fixed([u8; 16]),
    /// Generates a new random key every given number of segments in each playlist. Segments at
    /// the same position in different playlists share a key. Zero is rejected.
    RotateEvery(usize),
}

impl std::fmt::Debug for Encryption {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Random => f.write_str("Random"),
            Self::Fixed(_) => f.write_str("Fixed([redacted])"),
            Self::RotateEvery(segments) => f.debug_tuple("RotateEvery").field(segments).finish(),
        }
    }
}

/// Custom paths for one variant's or rendition's files, relative to the generation directory
/// beside the master. Unset paths keep the generated names. Each path must be a plain relative
/// path without `.` or `..` components, keeping the generated file's extension.
#[derive(Clone, Default, Debug, Serialize, Deserialize)]
pub struct HlsPaths {
    /// Path of the media playlist, ending in `.m3u8`.
    pub playlist: Option<String>,
    /// One %d or %01d through %09d conversion in the basename.
    pub segments: Option<String>,
    /// Path of the fMP4 initialization file, ending in `.mp4`. Used only with
    /// [`HlsExport::fmp4`].
    pub init: Option<String>,
}

impl HlsPaths {
    /// Sets the media playlist path, such as `lists/720p/index.m3u8`.
    #[must_use]
    pub fn playlist(mut self, path: impl Into<String>) -> Self {
        self.playlist = Some(path.into());
        self
    }

    /// Sets the segment path pattern, such as `segments/720p/part-%03d.ts`. The segment
    /// number replaces the one `%d` or `%01d` through `%09d` in the basename.
    #[must_use]
    pub fn segments(mut self, pattern: impl Into<String>) -> Self {
        self.segments = Some(pattern.into());
        self
    }

    /// Sets the fMP4 initialization file path, such as `video/720p/start.mp4`.
    #[must_use]
    pub fn init(mut self, path: impl Into<String>) -> Self {
        self.init = Some(path.into());
        self
    }
}

/// One entry in the master playlist: a video quality with optional in-band audio, or an
/// audio-only stream.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HlsVariant {
    /// Extra video encoder settings. A codec or bitrate set here overrides `video_codec` and
    /// `video_bitrate`, and a CRF replaces the target bitrate. Its filters run after
    /// `video_filters`.
    #[serde(default)]
    pub video_settings: crate::export::Track,
    /// Extra audio encoder settings, applied like `video_settings`.
    #[serde(default)]
    pub audio_settings: crate::export::Track,
    /// Custom paths for this variant's playlist, segments and initialization file.
    #[serde(default)]
    pub paths: HlsPaths,
    /// Name used for the generated files and as the master's `STABLE-VARIANT-ID`. ASCII
    /// letters, digits, `_` and `-`, unique, and not `entry`, `rendition-*` or `*-info`.
    pub name: String,
    /// Video encoder, `libx264` by default. `copy` keeps the source video, and `None` makes
    /// an audio-only variant.
    pub video_codec: Option<String>,
    /// Target video bitrate in bits per second, passed as `-b:v` unless a CRF is set. The
    /// master's `BANDWIDTH` is measured from the encoded segments instead.
    pub video_bitrate: u32,
    /// Encoder for in-band audio, `aac` by default. `None` leaves audio out of this
    /// variant's segments.
    pub audio_codec: Option<String>,
    /// Target in-band audio bitrate in bits per second, 128,000 by default.
    pub audio_bitrate: u32,
    /// Width in pixels for the variant's final scale filter. With only one dimension set,
    /// the other keeps the aspect ratio, rounded to an even number.
    pub width: Option<u32>,
    /// Height in pixels for the variant's final scale filter. With only one dimension set,
    /// the other keeps the aspect ratio, rounded to an even number.
    pub height: Option<u32>,
    /// FFmpeg `-map` for the video, `0:v:0` by default, or a `[label]` output of
    /// [`HlsExport::filter_complex`].
    pub video_map: String,
    /// FFmpeg `-map` for in-band audio. Defaults to `0:a:0?`, which tolerates a source
    /// without audio.
    pub audio_map: String,
    /// Audio rendition group written as the master's `AUDIO` attribute.
    pub audio_group: Option<String>,
    /// Subtitle rendition group written as the master's `SUBTITLES` attribute.
    pub subtitle_group: Option<String>,
    /// Video filter expressions for this variant, applied after the export-wide filters.
    pub video_filters: Vec<String>,
    /// Audio filter expressions for this variant, applied in order.
    pub audio_filters: Vec<String>,
}

impl HlsVariant {
    /// Set generation-relative paths for this variant's playlist, segments, and initialization file.
    #[must_use]
    pub fn paths(mut self, paths: HlsPaths) -> Self {
        self.paths = paths;
        self
    }

    /// Bit rates are in bits per second. By default video is required and audio is optional.
    pub fn new(name: impl Into<String>, video_bitrate: u32) -> Self {
        Self {
            video_settings: Default::default(),
            audio_settings: Default::default(),
            paths: HlsPaths::default(),
            name: name.into(),
            video_codec: Some("libx264".into()),
            video_bitrate,
            audio_codec: Some("aac".into()),
            audio_bitrate: 128000,
            width: None,
            height: None,
            video_map: "0:v:0".into(),
            audio_map: "0:a:0?".into(),
            audio_group: None,
            subtitle_group: None,
            video_filters: Vec::new(),
            audio_filters: Vec::new(),
        }
    }
    /// Select the video encoder for this variant.
    #[must_use]
    pub fn video(mut self, codec: impl Into<String>) -> Self {
        self.video_codec = Some(codec.into());
        self
    }

    /// Select the audio encoder for an in-band audio track.
    #[must_use]
    pub fn audio(mut self, codec: impl Into<String>) -> Self {
        self.audio_codec = Some(codec.into());
        self
    }

    /// Select the input video stream or filter graph label.
    #[must_use]
    pub fn video_map(mut self, map: impl Into<String>) -> Self {
        self.video_map = map.into();
        self
    }

    /// Select the input audio stream or filter graph label.
    #[must_use]
    pub fn audio_map(mut self, map: impl Into<String>) -> Self {
        self.audio_map = map.into();
        self
    }

    /// Set the video encoder's constant rate factor.
    #[must_use]
    pub fn crf(mut self, value: f64) -> Self {
        self.video_settings = self.video_settings.crf(value);
        self
    }

    /// Set the video encoder's preset.
    #[must_use]
    pub fn preset(mut self, value: impl Into<String>) -> Self {
        self.video_settings = self.video_settings.preset(value);
        self
    }

    /// Apply geometry helpers in call order, between export-wide filters and the final watermark.
    pub fn geometry(
        mut self,
        configure: impl FnOnce(crate::export::Output) -> crate::export::Output,
    ) -> Result<Self> {
        self.flush_scale();
        self.video_filters
            .extend(crate::export::video_filter_chain(configure)?);
        Ok(self)
    }
    fn scale_filter(&self) -> Option<String> {
        match (self.width, self.height) {
            (None, None) => None,
            (Some(w), Some(h)) => Some(format!("scale={w}:{h}")),
            (Some(w), None) => Some(format!("scale=w={w}:h=-2:reset_sar=1")),
            (None, Some(h)) => Some(format!("scale=w=-2:h={h}:reset_sar=1")),
        }
    }

    fn flush_scale(&mut self) {
        if let Some(filter) = self.scale_filter() {
            self.video_filters.push(filter);
            self.width = None;
            self.height = None;
        }
    }
    /// Scales the video to exactly `width` by `height` pixels. An earlier scale call stays
    /// in the filter chain before this one.
    #[must_use]
    pub fn resize(self, width: u32, height: u32) -> Self {
        self.scale_to(Some(width), Some(height))
    }
    /// Scales the video to `width` pixels, keeping the aspect ratio with an even height and
    /// square pixels.
    #[must_use]
    pub fn width(self, width: u32) -> Self {
        self.scale_to(Some(width), None)
    }
    /// Scales the video to `height` pixels, keeping the aspect ratio with an even width and
    /// square pixels.
    #[must_use]
    pub fn height(self, height: u32) -> Self {
        self.scale_to(None, Some(height))
    }
    fn scale_to(mut self, width: Option<u32>, height: Option<u32>) -> Self {
        self.flush_scale();
        self.width = width;
        self.height = height;
        self
    }
    /// Plays audio from the named rendition group, written as the master's `AUDIO` attribute,
    /// and drops this variant's in-band audio.
    #[must_use]
    pub fn audio_group(mut self, group: impl Into<String>) -> Self {
        self.audio_group = Some(group.into());
        self.audio_codec = None;
        self
    }
    /// Offers subtitles from the named rendition group, written as the master's `SUBTITLES`
    /// attribute.
    #[must_use]
    pub fn subtitle_group(mut self, group: impl Into<String>) -> Self {
        self.subtitle_group = Some(group.into());
        self
    }
    /// Leaves audio out of this variant's segments.
    #[must_use]
    pub fn video_only(mut self) -> Self {
        self.audio_codec = None;
        self
    }
    /// Drops the video and requires the first audio stream, replacing the audio map with
    /// `0:a:0`.
    #[must_use]
    pub fn audio_only(mut self) -> Self {
        self.video_codec = None;
        self.audio_map = "0:a:0".into();
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
enum Track {
    Audio,
    Subtitles,
}
impl Track {
    fn tag(self) -> &'static str {
        match self {
            Self::Audio => "AUDIO",
            Self::Subtitles => "SUBTITLES",
        }
    }
}

/// An alternate audio or subtitle track, listed in the master with `EXT-X-MEDIA` and offered
/// to every variant that references its group.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Rendition {
    /// Custom paths for this rendition's playlist, segments and initialization file.
    #[serde(default)]
    pub paths: HlsPaths,
    track: Track,
    /// Group written as `GROUP-ID` and referenced by variants. ASCII letters, digits, `_`
    /// and `-`, starting with a letter or digit.
    pub group: String,
    /// Display name written as `NAME`, unique within its group. Quotes, backslashes and
    /// control characters are rejected.
    pub name: String,
    /// FFmpeg `-map` for the rendition's single stream, such as `0:a:1` or `1:s:0`.
    pub map: String,
    /// Language written as `LANGUAGE`, such as `en`. ASCII letters, digits, `_` and `-`.
    pub language: Option<String>,
    /// Writes `DEFAULT=YES`. A group may have one default rendition, which must also be
    /// autoselectable.
    pub default: bool,
    /// Writes `AUTOSELECT=YES`. `true` by default.
    pub autoselect: bool,
    /// Writes `FORCED=YES` on a subtitle rendition. Audio renditions omit the attribute.
    pub forced: bool,
    /// Value written as `CHANNELS`, such as `2` or `6`, using ASCII letters, digits and `/`.
    /// It labels the playlist without changing the encoded channel count.
    pub channels: Option<String>,
    /// Target bitrate of an audio rendition in bits per second, 128,000 by default.
    pub audio_bitrate: u32,
}
impl Rendition {
    /// Set generation-relative paths for this rendition.
    #[must_use]
    pub fn paths(mut self, paths: HlsPaths) -> Self {
        self.paths = paths;
        self
    }

    /// Sets the `LANGUAGE` attribute, such as `en`.
    #[must_use]
    pub fn language(mut self, language: impl Into<String>) -> Self {
        self.language = Some(language.into());
        self
    }

    /// Set the HLS DEFAULT attribute for this rendition within its group.
    #[must_use]
    pub fn default_selection(mut self, enabled: bool) -> Self {
        self.default = enabled;
        self
    }

    /// Whether this is an audio rendition rather than subtitles.
    pub fn is_audio(&self) -> bool {
        self.track == Track::Audio
    }
    /// Creates an audio rendition encoded with AAC at 128,000 bits per second. It is
    /// autoselectable and not the default.
    pub fn audio(
        group: impl Into<String>,
        name: impl Into<String>,
        map: impl Into<String>,
    ) -> Self {
        Self {
            track: Track::Audio,
            group: group.into(),
            paths: HlsPaths::default(),
            name: name.into(),
            map: map.into(),
            language: None,
            default: false,
            autoselect: true,
            forced: false,
            channels: None,
            audio_bitrate: 128000,
        }
    }
    /// Creates a subtitle rendition, converted to one WebVTT segment spanning the presentation.
    /// It is autoselectable and neither the default nor forced.
    pub fn subtitles(
        group: impl Into<String>,
        name: impl Into<String>,
        map: impl Into<String>,
    ) -> Self {
        Self {
            track: Track::Subtitles,
            ..Self::audio(group, name, map)
        }
    }
    fn tag(&self, uri: &str) -> String {
        let flag = |v| if v { "YES" } else { "NO" };
        let mut line = format!(
            "#EXT-X-MEDIA:TYPE={},GROUP-ID=\"{}\",NAME=\"{}\",DEFAULT={},AUTOSELECT={}",
            self.track.tag(),
            self.group,
            self.name,
            flag(self.default),
            flag(self.autoselect)
        );
        if let Some(v) = &self.language {
            line.push_str(&format!(",LANGUAGE=\"{v}\""));
        }
        if let Some(v) = &self.channels {
            line.push_str(&format!(",CHANNELS=\"{v}\""));
        }
        if self.track == Track::Subtitles {
            line.push_str(&format!(",FORCED={}", flag(self.forced)));
        }
        line.push_str(&format!(",URI=\"{uri}\""));
        line
    }
}

type KeyUrl<'a> = dyn Fn(&Path, &str, usize) -> Result<String> + 'a;

type PlaylistHook = dyn Fn(&str, &Path, Option<&str>) -> Result<String> + Send + Sync;

/// Builder for a finite, adaptive HLS export with a master playlist, variants and optional
/// alternate renditions. Create one with [`Media::hls`].
pub struct HlsExport {
    hook: Option<Box<PlaylistHook>>,
    media: Media,
    inputs: Vec<Media>,
    seconds: f64,
    variants: Vec<HlsVariant>,
    renditions: Vec<Rendition>,
    encryption: Option<Encryption>,
    fragmented: bool,
    two_pass: bool,
    clip: Option<(f64, f64)>,
    graph: Option<String>,
    marks: Vec<(Media, Watermark)>,
    filters: Vec<String>,
    kind: PlaylistType,
}

impl std::fmt::Debug for HlsExport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HlsExport")
            .field("hook", &self.hook.is_some())
            .field("media", &self.media)
            .field("inputs", &self.inputs)
            .field("seconds", &self.seconds)
            .field("variants", &self.variants)
            .field("renditions", &self.renditions)
            .field("encryption", &self.encryption)
            .field("fragmented", &self.fragmented)
            .field("two_pass", &self.two_pass)
            .field("clip", &self.clip)
            .field("graph", &self.graph)
            .field("marks", &self.marks)
            .field("filters", &self.filters)
            .field("kind", &self.kind)
            .finish()
    }
}

impl HlsExport {
    pub(super) fn new(media: Media, seconds: f64) -> Self {
        Self {
            media,
            inputs: vec![],
            seconds,
            hook: None,
            variants: vec![],
            renditions: vec![],
            encryption: None,
            fragmented: false,
            two_pass: false,
            clip: None,
            graph: None,
            marks: vec![],
            filters: vec![],
            kind: PlaylistType::Vod,
        }
    }
    /// Add comments or non-resource metadata to finalized playlists.
    #[must_use]
    pub fn playlist_using(
        mut self,
        hook: impl Fn(&str, &Path, Option<&str>) -> Result<String> + Send + Sync + 'static,
    ) -> Self {
        self.hook = Some(Box::new(hook));
        self
    }

    /// Adds a variant to the master playlist. At least one is required.
    #[must_use]
    pub fn variant(mut self, variant: HlsVariant) -> Self {
        self.variants.push(variant);
        self
    }
    /// Adds an alternate audio or subtitle rendition, which variants reference through its group.
    #[must_use]
    pub fn rendition(mut self, rendition: Rendition) -> Self {
        self.renditions.push(rendition);
        self
    }
    /// Adds another input. The first added input is index 1 in stream maps.
    #[must_use]
    pub fn add_input(mut self, input: Media) -> Self {
        self.inputs.push(input);
        self
    }
    /// Overlays a standalone PNG, JPEG or GIF image on every variant, after the variant's
    /// filters and scaling. Watermarks require every variant to encode video and can't be
    /// combined with added inputs or [`HlsExport::filter_complex`].
    #[must_use]
    pub fn watermark(mut self, image: Media, position: Watermark) -> Self {
        self.marks.push((image, position));
        self
    }
    /// Adds a video filter that runs in every variant before the variant's own filters.
    #[must_use]
    pub fn video_filter(mut self, expression: impl Into<String>) -> Self {
        self.filters.push(expression.into());
        self
    }
    /// Sets a `-filter_complex` graph whose `[label]` outputs variants select as maps. Each
    /// variant's command sends the labels that only other variants map to null sinks.
    #[must_use]
    pub fn filter_complex(mut self, expression: impl Into<String>) -> Self {
        self.graph = Some(expression.into());
        self
    }
    /// Encodes `duration` seconds starting at `start` seconds, passed as `-ss` and `-t` after
    /// the inputs. Requires a non-negative start and a positive duration.
    #[must_use]
    pub fn clip(mut self, start: f64, duration: f64) -> Self {
        self.clip = Some((start, duration));
        self
    }
    /// Encrypts MPEG-TS segments with AES-128 using the given key policy. Not available with
    /// [`HlsExport::fmp4`] or subtitle renditions.
    #[must_use]
    pub fn encrypt(mut self, encryption: Encryption) -> Self {
        self.encryption = Some(encryption);
        self
    }
    /// Packages segments as fragmented MP4 (`.m4s`) with an initialization file per playlist
    /// instead of MPEG-TS, and writes `EXT-X-VERSION:7` in the master.
    #[must_use]
    pub fn fmp4(mut self) -> Self {
        self.fragmented = true;
        self
    }
    /// Encodes the video of each variant in two passes. Every video variant then needs a
    /// target bitrate, not a CRF or `copy`.
    #[must_use]
    pub fn two_pass(mut self) -> Self {
        self.two_pass = true;
        self
    }
    /// Sets the type of every media playlist. Defaults to [`PlaylistType::Vod`].
    #[must_use]
    pub fn playlist_type(mut self, kind: PlaylistType) -> Self {
        self.kind = kind;
        self
    }

    fn validate(&self) -> Result<()> {
        validate_segment(self.seconds)?;
        if self.variants.is_empty() {
            return Err(Error::invalid("HLS requires at least one variant"));
        }
        if self.fragmented && self.encryption.is_some()
            || matches!(self.encryption, Some(Encryption::RotateEvery(0)))
        {
            return Err(Error::invalid("Invalid HLS encryption settings"));
        }
        if self.encryption.is_some() && self.renditions.iter().any(|r| r.track == Track::Subtitles)
        {
            return Err(Error::invalid(
                "Encrypted HLS does not support alternate subtitles",
            ));
        }
        if self
            .clip
            .is_some_and(|(s, d)| s < 0. || d <= 0. || !s.is_finite() || !d.is_finite())
        {
            return Err(Error::invalid("Invalid HLS clip"));
        }
        if !self.marks.is_empty()
            && (!self.inputs.is_empty()
                || self.graph.is_some()
                || self.marks.iter().any(|(_, m)| m.invalid)
                || self
                    .variants
                    .iter()
                    .any(|v| v.video_codec.as_deref().is_none_or(|c| c == "copy")))
        {
            return Err(Error::invalid(
                "HLS watermarks require encoded video, a primary input and standalone images",
            ));
        }
        if let Some(g) = &self.graph {
            crate::export::validate_filter(g)?;
        }
        for filter in &self.filters {
            crate::export::validate_filter(filter)?;
        }
        let mut names = BTreeSet::new();
        let mut defaults = BTreeSet::new();
        let mut identities = BTreeSet::new();
        for r in &self.renditions {
            if !name_ok(&r.group)
                || r.name.is_empty()
                || r.name
                    .chars()
                    .any(|c| c.is_control() || matches!(c, '"' | '\\'))
                || r.language.as_ref().is_some_and(|v| !name_ok(v))
                || r.channels.as_ref().is_some_and(|v| {
                    v.is_empty() || !v.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'/')
                })
                || !identities.insert((r.track, &r.group, &r.name))
                || (r.default && (!r.autoselect || !defaults.insert((r.track, &r.group))))
            {
                return Err(Error::invalid("Invalid or duplicate rendition attributes"));
            }
        }
        for v in &self.variants {
            for filter in v.video_filters.iter().chain(&v.audio_filters) {
                crate::export::validate_filter(filter)?;
            }
            if !name_ok(&v.name)
                || !names.insert(&v.name)
                || v.name.starts_with("rendition-")
                || (v.name == "entry" || v.name.ends_with("-info"))
                || (v.video_codec.is_none() && v.audio_codec.is_none())
                || v.width == Some(0)
                || v.height == Some(0)
                || (v.video_codec.as_deref() != Some("copy")
                    && v.video_codec.is_some()
                    && v.video_bitrate == 0)
                || (v.audio_group.is_some() && v.audio_codec.is_some())
            {
                return Err(Error::invalid("Invalid or duplicate HLS variant"));
            }
            for (track, g) in [
                (Track::Audio, &v.audio_group),
                (Track::Subtitles, &v.subtitle_group),
            ] {
                if let Some(g) = g
                    && !self
                        .renditions
                        .iter()
                        .any(|r| r.track == track && r.group == *g)
                {
                    return Err(Error::invalid(
                        "HLS variant references an unknown rendition group",
                    ));
                }
            }
        }
        Ok(())
    }

    fn inputs(&self, inspect: bool) -> Result<Vec<String>> {
        let get = |m: &Media, i| {
            if inspect {
                m.inspect_input_args(i)
            } else {
                m.input_args()
            }
        };
        let mut args = get(&self.media, 0)?;
        for (i, input) in self.inputs.iter().enumerate() {
            args.extend(get(input, i + 1)?);
        }
        for (i, (image, config)) in self.marks.iter().enumerate() {
            if config.looping {
                push(&mut args, "-stream_loop", "-1");
            }
            args.extend(get(image, self.inputs.len() + 1 + i)?);
        }
        if let Some((start, duration)) = self.clip {
            push(&mut args, "-ss", start);
            push(&mut args, "-t", duration);
        }
        Ok(args)
    }

    fn commands(
        &self,
        variant: &HlsVariant,
        dir: &Path,
        inspect: bool,
    ) -> Result<Vec<Vec<String>>> {
        let name = &variant.name;
        let mut commands = Vec::new();
        let mut args = self.inputs(inspect)?;
        let video_encoder = super::encoder(
            variant.video_codec.as_deref(),
            variant.video_bitrate,
            &variant.video_settings,
            "v",
            self.clip.is_some(),
        )?;
        let audio_encoder = super::encoder(
            variant.audio_codec.as_deref(),
            variant.audio_bitrate,
            &variant.audio_settings,
            "a",
            self.clip.is_some(),
        )?;
        let mut graph = self
            .graph
            .iter()
            .map(|g| g.trim_end_matches(';').to_owned())
            .collect::<Vec<_>>();
        let mut filters = self.filters.clone();
        filters.extend(variant.video_filters.clone());
        filters.extend(variant.video_settings.filters.clone());
        if let Some(filter) = variant.scale_filter() {
            filters.push(filter);
        }
        let mut video = variant.video_map.clone();
        let mut audio = variant.audio_map.clone();
        if self.graph.is_some() {
            let mut used = BTreeSet::new();
            for v in &self.variants {
                for (map, sink) in [(&v.video_map, "nullsink"), (&v.audio_map, "anullsink")] {
                    if map.starts_with('[') && map != &video && map != &audio && used.insert(map) {
                        graph.push(format!("{map}{sink}"));
                    }
                }
            }
        }
        if variant.video_codec.is_some() && !self.marks.is_empty() {
            let first = if filters.is_empty() {
                "null".into()
            } else {
                filters.join(",")
            };
            graph.push(format!("[0:V:0]{first}[hlsmain0]"));
            filters.clear();
            for (i, (_, m)) in self.marks.iter().enumerate() {
                let image = if m.filters.is_empty() {
                    "format=rgba".into()
                } else {
                    m.filters.join(",")
                };
                graph.push(format!("[{}:v:0]{image}[hlsmark{i}]", i + 1));
                graph.push(format!("[hlsmain{i}][hlsmark{i}]overlay=x={}:y={}:eof_action=repeat:repeatlast=1:shortest={}[hlsmain{}]",m.x,m.y,i32::from(m.looping),i+1));
            }
            video = format!("[hlsmain{}]", self.marks.len());
        } else if video.starts_with('[') && !filters.is_empty() {
            graph.push(format!("{video}{}[hlsv]", filters.join(",")));
            filters.clear();
            video = "[hlsv]".into();
        }
        let mut audio_filters = variant.audio_filters.clone();
        audio_filters.extend(variant.audio_settings.filters.clone());
        if audio.starts_with('[') && !audio_filters.is_empty() {
            graph.push(format!("{audio}{}[hlsa]", audio_filters.join(",")));
            audio_filters.clear();
            audio = "[hlsa]".into();
        }
        if !graph.is_empty() {
            push(&mut args, "-filter_complex", graph.join(";"));
        }
        if let Some(settings) = &video_encoder {
            let codec = &settings.params["c"];
            push(&mut args, "-map", video);
            settings.append_params(
                &mut args,
                "v",
                codec == "libx264" && !settings.params.contains_key("pix_fmt"),
            );
            if codec != "copy" {
                keyframes(&mut args, "-force_key_frames", self.seconds);
                if !filters.is_empty() {
                    push(&mut args, "-vf", filters.join(","));
                }
                if codec == "libx265" {
                    push(&mut args, "-tag:v", "hvc1");
                }
            } else if !variant.video_filters.is_empty()
                || variant.width.is_some()
                || variant.height.is_some()
            {
                return Err(Error::invalid("Copied HLS video cannot be filtered"));
            }
        }
        if let Some(settings) = &audio_encoder {
            push(&mut args, "-map", audio);
            settings.append_params(&mut args, "a", false);
            if !audio_filters.is_empty() {
                push(&mut args, "-af", audio_filters.join(","));
            }
        }
        if self.two_pass && variant.video_codec.is_some() {
            if video_encoder
                .as_ref()
                .is_some_and(|t| t.params["c"] == "copy" || t.params.contains_key("crf"))
            {
                return Err(Error::invalid("Two-pass HLS needs a video encoder"));
            }
            let prefix = path_arg(&dir.join(format!("{name}-pass")))?;
            push(&mut args, "-passlogfile", &prefix);
            let mut first = args.clone();
            push(&mut first, "-pass:v", 1);

            push(&mut first, "-f", "null");
            first.push("-".into());
            commands.push(first);
            push(&mut args, "-pass:v", 2);
        }
        let playlist = dir.join(format!("{name}.m3u8"));
        push(&mut args, "-f", "hls");
        push(&mut args, "-hls_time", self.seconds);
        push(&mut args, "-hls_list_size", 0);
        if self.kind != PlaylistType::Live {
            push(
                &mut args,
                "-hls_playlist_type",
                if self.kind == PlaylistType::Vod {
                    "vod"
                } else {
                    "event"
                },
            );
        }
        let ext = if self.fragmented { "m4s" } else { "ts" };
        if self.fragmented {
            push(&mut args, "-hls_segment_type", "fmp4");
            push(
                &mut args,
                "-hls_fmp4_init_filename",
                format!("{name}-init.mp4"),
            );
        }
        push(
            &mut args,
            "-hls_segment_filename",
            path_arg(&dir.join(format!("{name}-%06d.{ext}")))?,
        );
        push(&mut args, "-master_pl_name", format!("{name}-info.m3u8"));
        args.push(path_arg(&playlist)?);
        commands.push(args);
        Ok(commands)
    }

    fn audio_variant(&self, r: &Rendition, name: &str) -> HlsVariant {
        let mut v = HlsVariant::new(name, 0).audio_only();
        v.audio_map = r.map.clone();
        v.audio_bitrate = r.audio_bitrate;
        v
    }

    fn subtitle_command(&self, r: &Rendition, path: &Path, inspect: bool) -> Result<Vec<String>> {
        let mut args = self.inputs(inspect)?;
        push(&mut args, "-map", &r.map);
        push(&mut args, "-c:s", "webvtt");
        push(&mut args, "-f", "webvtt");
        args.push(path_arg(path)?);
        Ok(args)
    }

    /// Compile the commands without opening inputs, creating files, or generating encryption keys.
    pub fn inspect(&self) -> Result<Vec<Vec<String>>> {
        self.validate()?;
        let root = Path::new("[workspace]");
        let mut commands = Vec::new();
        for v in &self.variants {
            commands.extend(self.commands(v, root, true)?);
        }
        for (i, r) in self.renditions.iter().enumerate() {
            let name = format!("rendition-{i}");
            if r.is_audio() {
                commands.extend(self.commands(&self.audio_variant(r, &name), root, true)?);
            } else {
                commands.push(self.subtitle_command(r, &root.join(format!("{name}.vtt")), true)?);
            }
        }
        Ok(commands
            .iter()
            .map(|args| self.media.engine.redact_args(args))
            .collect())
    }

    fn encode(
        &self,
        variant: &HlsVariant,
        dir: &Path,
        keys: &mut BTreeMap<usize, [u8; 16]>,
        progress: &mut EncodeProgress,
    ) -> Result<Stats> {
        for args in self.commands(variant, dir, false)? {
            progress.run(&self.media.engine, &args)?;
        }
        let name = &variant.name;
        let playlist = dir.join(format!("{name}.m3u8"));
        let info = dir.join(format!("{name}-info.m3u8"));
        let header = read_playlist(&info)?
            .lines()
            .find_map(|s| s.strip_prefix("#EXT-X-STREAM-INF:"))
            .unwrap_or("")
            .to_owned();
        fs::remove_file(info)?;
        if self.two_pass {
            for file in fs::read_dir(dir)? {
                let file = file?;
                if file
                    .file_name()
                    .to_string_lossy()
                    .starts_with(&format!("{name}-pass-"))
                {
                    fs::remove_file(file.path())?;
                }
            }
        }
        let mut stats = stats(&playlist, self.fragmented, self.kind)?;
        stats.attrs = super::playlist::stream_attributes(&header)?;
        let mut probe_args = vec![
            "-v".into(),
            "error".into(),
            "-show_streams".into(),
            "-show_data".into(),
            "-of".into(),
            "json".into(),
            "-protocol_whitelist".into(),
            "file,crypto".into(),
            "-i".into(),
        ];
        probe_args.push(path_arg(&playlist)?);
        let probe: serde_json::Value =
            serde_json::from_slice(&self.media.engine.run_probe(&probe_args)?.stdout)?;
        let streams = probe["streams"]
            .as_array()
            .ok_or_else(|| Error::invalid("Could not verify HLS streams"))?;
        let mut codecs = stats
            .attrs
            .iter()
            .find_map(|s| s.strip_prefix("CODECS="))
            .map(|s| {
                s.trim_matches('"')
                    .split(',')
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            });
        stats.attrs.retain(|a| !a.starts_with("CODECS="));
        if codecs.is_none() {
            codecs = streams
                .iter()
                .filter(|v| matches!(v["codec_type"].as_str(), Some("video" | "audio")))
                .map(codec_identifier)
                .collect::<Option<Vec<_>>>();
        }
        stats.codecs = codecs;
        let video = streams.iter().find(|s| s["codec_type"] == "video");
        if variant.video_codec.is_some() != video.is_some()
            || (variant.audio_codec.is_none() && streams.iter().any(|s| s["codec_type"] == "audio"))
        {
            return Err(Error::invalid("The HLS output contains unexpected tracks"));
        }
        if let Some(video) = video {
            let width = video["width"].as_u64().unwrap_or(0) as f64;
            let height = video["height"].as_u64().unwrap_or(0) as f64;
            let sar = ratio(video["sample_aspect_ratio"].as_str(), ':').unwrap_or(1.);
            stats
                .attrs
                .retain(|a| !a.starts_with("RESOLUTION=") && !a.starts_with("FRAME-RATE="));
            stats.attrs.push(format!(
                "RESOLUTION={:.0}x{:.0}",
                width * sar.max(1.),
                height / sar.min(1.)
            ));
            if let Some(rate) = ratio(video["avg_frame_rate"].as_str(), '/') {
                stats.attrs.push(format!("FRAME-RATE={rate:.3}"));
            }
            stats.start_time = video["start_time"]
                .as_str()
                .and_then(|v| v.parse::<f64>().ok())
                .unwrap_or_default();
        }
        if let Some(enc) = &self.encryption {
            encrypt_playlist(&playlist, enc, keys)?;
        }
        Ok(stats)
    }

    /// Encodes, validates and publishes the presentation. The master goes to `target`, which
    /// needs an `.m3u8` extension, and every other file, including any keys, goes to a new
    /// `media-*` directory beside it. The result's `artifacts` describe each published file.
    pub fn save(&self, target: impl AsRef<Path>) -> Result<ExportResult> {
        self.save_to(target.as_ref(), None)
    }

    /// Keep AES keys in a separate private directory and resolve their public or signed URLs per rendition.
    /// Returned files include key paths so the application can retain or remove the whole generation.
    pub fn save_with_private_keys(
        &self,
        target: impl AsRef<Path>,
        key_directory: impl AsRef<Path>,
        url: impl Fn(&Path, &str, usize) -> Result<String>,
    ) -> Result<ExportResult> {
        if self.encryption.is_none() {
            return Err(Error::invalid(
                "Private key storage requires HLS encryption",
            ));
        }
        self.save_to(target.as_ref(), Some((key_directory.as_ref(), &url)))
    }

    fn save_to(
        &self,
        target: &Path,
        key_store: Option<(&Path, &KeyUrl<'_>)>,
    ) -> Result<ExportResult> {
        self.validate()?;
        let engine = &self.media.engine;
        engine.report_phase(crate::ProgressPhase::Staging)?;
        let bundle = Bundle::new(&self.media, target, "m3u8")?;
        engine.report_phase(crate::ProgressPhase::Probing)?;
        for (image, mark) in &self.marks {
            let probe = image.probe()?;
            let codec = probe.video().and_then(|v| v.codec());
            let kind = probe.get("format.format_name").and_then(|v| v.as_str());
            let gif = kind == Some("gif") && codec == Some("gif");
            if probe.streams.len() != 1
                || !(gif
                    || matches!(kind, Some("png_pipe" | "jpeg_pipe" | "image2"))
                        && matches!(codec, Some("png" | "mjpeg")))
                || (mark.looping && !gif)
            {
                return Err(Error::invalid(
                    "Watermarks require a standalone PNG, JPEG or GIF",
                ));
            }
        }

        let dir = bundle.stage();
        let mut keys = BTreeMap::new();
        let mut variants = Vec::new();
        let extra = if self.two_pass {
            self.variants
                .iter()
                .filter(|v| v.video_codec.is_some())
                .count()
        } else {
            0
        };
        let altered = self
            .filters
            .iter()
            .chain(self.variants.iter().flat_map(|v| {
                v.video_filters
                    .iter()
                    .chain(&v.audio_filters)
                    .chain(&v.video_settings.filters)
                    .chain(&v.audio_settings.filters)
            }))
            .any(|f| crate::engine::changes_duration(f));
        let duration = if self.graph.is_none() && !altered {
            super::progress_duration(&self.media, &self.inputs, self.clip)?
        } else {
            None
        };
        let mut progress = EncodeProgress {
            duration,
            pass: 0,
            total: self.variants.len() + self.renditions.len() + extra,
        };
        for v in &self.variants {
            variants.push((v, self.encode(v, dir, &mut keys, &mut progress)?));
        }
        let duration = variants[0].1.duration;
        let mut master = format!(
            "#EXTM3U\n#EXT-X-VERSION:{}\n",
            if self.fragmented { 7 } else { 3 }
        );
        let mut overhead: BTreeMap<(Track, &String), (u64, u64)> = BTreeMap::new();
        let mut audio_codecs: BTreeMap<&str, Option<BTreeSet<String>>> = BTreeMap::new();
        for (i, r) in self.renditions.iter().enumerate() {
            let name = format!("rendition-{i}");
            let (peak, average) = if r.track == Track::Audio {
                let s =
                    self.encode(&self.audio_variant(r, &name), dir, &mut keys, &mut progress)?;
                let group = audio_codecs
                    .entry(r.group.as_str())
                    .or_insert_with(|| Some(BTreeSet::new()));
                if let Some(group) = group
                    && let Some(codecs) = s.codecs
                {
                    group.extend(codecs);
                } else {
                    *group = None;
                }
                (s.peak, s.average)
            } else {
                let path = dir.join(format!("{name}.vtt"));
                let args = self.subtitle_command(r, &path, false)?;
                progress.run(engine, &args)?;
                let text = fs::read_to_string(&path)?;
                let timestamp = (variants[0].1.start_time * 90_000.).round() as i64;
                let (_, rest) = text
                    .split_once('\n')
                    .ok_or_else(|| Error::invalid("Invalid WebVTT output"))?;
                fs::write(
                    &path,
                    format!(
                        "WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:{timestamp}\n{rest}"
                    ),
                )?;
                fs::write(
                    dir.join(format!("{name}.m3u8")),
                    format!(
                        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:{}\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:{duration:.6},\n{name}.vtt\n#EXT-X-ENDLIST\n",
                        duration.ceil().max(1.)
                    ),
                )?;
                let rate = (fs::metadata(path)?.len() as f64 * 8. / duration).ceil() as u64;
                (rate, rate)
            };
            let limit = overhead.entry((r.track, &r.group)).or_default();
            limit.0 = limit.0.max(peak);
            limit.1 = limit.1.max(average);
            master.push_str(&r.tag(&format!("{name}.m3u8")));
            master.push('\n');
        }
        engine.report_phase(crate::ProgressPhase::Validation)?;
        for (v, s) in variants {
            let mut peak = s.peak;
            let mut average = s.average;
            let mut groups = format!(",STABLE-VARIANT-ID=\"{}\"", v.name);
            for (track, group) in [
                (Track::Audio, &v.audio_group),
                (Track::Subtitles, &v.subtitle_group),
            ] {
                if let Some(g) = group {
                    let extra = overhead[&(track, g)];
                    peak += extra.0;
                    average += extra.1;
                    groups.push_str(&format!(",{}=\"{}\"", track.tag(), g));
                }
            }
            let mut attrs = s.attrs;
            let mut codec_set = s.codecs.map(|c| c.into_iter().collect::<BTreeSet<_>>());
            if let Some(group) = &v.audio_group {
                if let Some(ref mut set) = codec_set
                    && let Some(Some(extra)) = audio_codecs.get(group.as_str())
                {
                    set.extend(extra.iter().cloned());
                } else {
                    codec_set = None;
                }
            }
            if let Some(codecs) = codec_set
                && !codecs.is_empty()
            {
                attrs.push(format!(
                    "CODECS=\"{}\"",
                    codecs.into_iter().collect::<Vec<_>>().join(",")
                ));
            }
            for a in attrs {
                groups.push(',');
                groups.push_str(&a);
            }
            master.push_str(&format!(
                "#EXT-X-STREAM-INF:BANDWIDTH={peak},AVERAGE-BANDWIDTH={}{}\n{}.m3u8\n",
                average, groups, v.name
            ));
        }
        let entry = dir.join("entry.m3u8");
        fs::write(&entry, &master)?;
        let presentation = Presentation::open(&entry)?;
        let children = presentation
            .files()
            .filter(|r| r.id != "entry.m3u8")
            .map(|r| dir.join(r.id))
            .collect::<Vec<_>>();
        let mut all = files_in(dir)?;
        all.retain(|p| p != &entry);
        if all.len() != children.len() {
            return Err(Error::invalid("Unexpected generated HLS artifacts"));
        }
        let mut layouts: BTreeMap<String, &HlsPaths> = self
            .variants
            .iter()
            .map(|v| (v.name.clone(), &v.paths))
            .collect();
        layouts.extend(
            self.renditions
                .iter()
                .enumerate()
                .map(|(i, r)| (format!("rendition-{i}"), &r.paths)),
        );
        let layout = dir.join("layout");
        fs::create_dir(&layout)?;
        let mut destinations = BTreeMap::new();
        let mut seen = BTreeSet::new();
        for resource in presentation.files() {
            let name = layout_name(&resource.id, &layouts, self.fragmented)?;
            if !seen.insert(name.clone()) {
                return Err(Error::invalid("HLS output paths collide"));
            }
            destinations.insert(resource.id, name);
        }
        let private = key_store
            .map(|(directory, _)| {
                fs::create_dir_all(directory)?;
                tempfile::Builder::new()
                    .prefix("keys-")
                    .tempdir_in(directory)
            })
            .transpose()?;
        let mut private_files = Vec::new();
        if let Some(keys) = &private {
            for key in presentation
                .files()
                .filter(|r| r.kind == super::ResourceKind::Key)
            {
                let destination = keys.path().join(&key.id);
                bundle.workspace.publish(&dir.join(&key.id), &destination)?;
                private_files.push(destination);
            }
        }
        let mut children = Vec::new();
        for resource in presentation.files() {
            if private.is_some() && resource.kind == super::ResourceKind::Key {
                continue;
            }
            let name = &destinations[&resource.id];
            let path = layout.join(name);
            fs::create_dir_all(path.parent().unwrap())?;
            if resource.kind == super::ResourceKind::Playlist {
                let is_entry = resource.id == "entry.m3u8";
                let mut key_urls = BTreeMap::<String, String>::new();
                let text = presentation.render(&resource.id, |r| {
                    if r.kind == super::ResourceKind::Key
                        && let Some((_, resolver)) = key_store
                    {
                        if let Some(url) = key_urls.get(&r.id) {
                            return Ok(url.clone());
                        }
                        let rotation =
                            r.id.strip_prefix("key-")
                                .and_then(|v| v.strip_suffix(".key"))
                                .and_then(|v| v.parse().ok())
                                .ok_or_else(|| Error::invalid("Invalid generated HLS key name"))?;
                        let variant = resource.id.strip_suffix(".m3u8").unwrap();
                        let url = resolver(
                            &private.as_ref().unwrap().path().join(&r.id),
                            variant,
                            rotation,
                        )?;
                        if key_urls.values().any(|v| v == &url) {
                            return Err(Error::invalid(
                                "Rotated keys must resolve to distinct URLs",
                            ));
                        }
                        key_urls.insert(r.id.clone(), url.clone());
                        return Ok(url);
                    }
                    super::playlist::relative_url(name, &destinations[&r.id])
                })?;
                let (text, destination, variant) = if is_entry {
                    (
                        super::playlist::prefix_uris(&text, bundle.namespace())?,
                        target.to_owned(),
                        None,
                    )
                } else {
                    (
                        text,
                        bundle.assets.path().join(name),
                        resource.id.strip_suffix(".m3u8"),
                    )
                };
                let text = if let Some(hook) = &self.hook {
                    let modified = hook(&text, &destination, variant)?;
                    valid_custom_playlist(&text, &modified)?
                } else {
                    text
                };
                fs::write(&path, text)?;
            } else {
                fs::hard_link(dir.join(&resource.id), &path)?;
            }
            if resource.id != "entry.m3u8" {
                children.push(path);
            }
        }
        let artifacts = presentation.map_artifacts(|id, kind| {
            if kind == super::ResourceKind::Key
                && let Some(keys) = &private
            {
                let path = keys.path().join(id);
                let bytes = fs::metadata(&path)?.len();
                return Ok((path, bytes, true));
            }
            let name = &destinations[id];
            let bytes = fs::metadata(layout.join(name))?.len();
            let path = if id == presentation.entry() {
                target.to_owned()
            } else {
                bundle.assets.path().join(name)
            };
            Ok((path, bytes, true))
        })?;
        let entry = layout.join("entry.m3u8");
        let mut result = bundle.publish(&entry, &children)?;
        if let Some(keys) = private {
            let _ = keys.keep();
            result.files.extend(private_files);
        }
        result.artifacts = artifacts;
        Ok(result)
    }
}

fn ratio(text: Option<&str>, separator: char) -> Option<f64> {
    let (a, b) = text?.split_once(separator)?;
    let v = a.parse::<f64>().ok()? / b.parse::<f64>().ok()?;
    (v.is_finite() && v > 0.).then_some(v)
}

struct EncodeProgress {
    duration: Option<f64>,
    pass: usize,
    total: usize,
}
impl EncodeProgress {
    fn run(&mut self, engine: &crate::Ffmpeg, args: &[String]) -> Result<()> {
        self.pass += 1;
        engine.run_pass(
            args,
            crate::ProgressPhase::Encoding,
            self.duration,
            self.pass,
            self.total,
        )?;
        Ok(())
    }
}

struct Stats {
    start_time: f64,
    codecs: Option<Vec<String>>,
    peak: u64,
    average: u64,
    duration: f64,
    attrs: Vec<String>,
}

fn stats(path: &Path, fragmented: bool, kind: PlaylistType) -> Result<Stats> {
    let text = read_playlist(path)?;
    let dir = path.parent().unwrap();
    let lines = text.lines().collect::<Vec<_>>();
    let name = path.file_stem().and_then(|v| v.to_str()).unwrap();
    let expected_map = format!("#EXT-X-MAP:URI=\"{name}-init.mp4\"");
    let map = lines
        .iter()
        .copied()
        .filter(|l| l.starts_with("#EXT-X-MAP:"))
        .collect::<Vec<_>>();
    if lines.last() != Some(&"#EXT-X-ENDLIST")
        || map
            != if fragmented {
                vec![expected_map.as_str()]
            } else {
                vec![]
            }
        || lines.iter().any(|l| l.starts_with("#EXT-X-KEY:"))
        || !lines.contains(&"#EXT-X-MEDIA-SEQUENCE:0")
        || match kind {
            PlaylistType::Vod => !lines.contains(&"#EXT-X-PLAYLIST-TYPE:VOD"),
            PlaylistType::Event => !lines.contains(&"#EXT-X-PLAYLIST-TYPE:EVENT"),
            PlaylistType::Live => false,
        }
    {
        return Err(Error::invalid(
            "Unexpected HLS packaging or incomplete playlist",
        ));
    }
    let mut sequence = 0;
    let mut total = 0.;
    let mut bits = 0;
    let mut peak = 0;
    let mut duration = None;
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("#EXTINF:") {
            duration = v.split(',').next().and_then(|v| v.parse::<f64>().ok());
        } else if !line.is_empty() && !line.starts_with('#') {
            let d = duration
                .take()
                .filter(|d| d.is_finite() && *d > 0.)
                .ok_or_else(|| Error::invalid("Invalid HLS segment duration"))?;
            let ext = if fragmented { "m4s" } else { "ts" };
            if line != format!("{name}-{sequence:06}.{ext}") {
                return Err(Error::invalid("Unexpected HLS segment path"));
            }
            sequence += 1;
            let meta = fs::symlink_metadata(dir.join(line))?;
            if !meta.is_file() || meta.len() == 0 {
                return Err(Error::invalid("Invalid generated HLS segment"));
            }
            let len = meta.len() * 8;
            total += d;
            bits += len;
            peak = peak.max((len as f64 / d).ceil() as u64);
        }
    }
    if bits == 0 {
        return Err(Error::invalid("HLS has no encoded segments"));
    }
    Ok(Stats {
        start_time: 0.,
        codecs: None,
        peak,
        average: (bits as f64 / total).ceil() as u64,
        duration: total,
        attrs: vec![],
    })
}

// RFC 6381 IDs from actual encoded streams when the muxer omits CODECS.
fn codec_identifier(stream: &serde_json::Value) -> Option<String> {
    match stream["codec_name"].as_str()? {
        "aac" => {
            let object = match stream["profile"].as_str()? {
                "LC" => 2,
                "Main" => 1,
                "SSR" => 3,
                "LTP" => 4,
                "HE-AAC" => 5,
                "HE-AACv2" => 29,
                _ => return None,
            };
            Some(format!("mp4a.40.{object}"))
        }
        "ac3" => Some("ac-3".into()),
        "eac3" => Some("ec-3".into()),
        "opus" => Some("opus".into()),
        "h264" => {
            let mut bytes = Vec::new();
            for line in stream["extradata"]
                .as_str()?
                .lines()
                .filter(|l| !l.is_empty())
            {
                let hex = line
                    .split_once(": ")?
                    .1
                    .split("  ")
                    .next()?
                    .replace(' ', "");
                for part in hex.as_bytes().as_chunks::<2>().0 {
                    bytes.push(u8::from_str_radix(std::str::from_utf8(part).ok()?, 16).ok()?);
                }
            }
            let at = if bytes.first() == Some(&1) {
                1
            } else {
                bytes
                    .windows(4)
                    .position(|w| w[..3] == [0, 0, 1] && w[3] & 31 == 7)?
                    + 4
            };
            let params = bytes.get(at..at + 3)?;
            Some(format!(
                "avc1.{:02x}{:02x}{:02x}",
                params[0], params[1], params[2]
            ))
        }
        _ => None,
    }
}

fn random() -> Result<[u8; 16]> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes)
        .map_err(|_| Error::invalid("Failed to generate an HLS key or IV"))?;
    Ok(bytes)
}

fn encrypt_playlist(
    path: &Path,
    enc: &Encryption,
    keys: &mut BTreeMap<usize, [u8; 16]>,
) -> Result<()> {
    let dir = path.parent().unwrap();
    let mut out = String::new();
    let mut index = 0;
    for line in read_playlist(path)?.lines() {
        if line.starts_with("#EXTINF:") {
            let n = match enc {
                Encryption::RotateEvery(count) => index / count,
                _ => 0,
            };
            let key = match keys.entry(n) {
                std::collections::btree_map::Entry::Occupied(k) => *k.get(),
                std::collections::btree_map::Entry::Vacant(k) => {
                    let key = match enc {
                        Encryption::Fixed(key) => *key,
                        _ => random()?,
                    };
                    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
                    temp.write_all(&key)?;
                    temp.persist_noclobber(dir.join(format!("key-{n}.key")))
                        .map_err(|e| e.error)?;
                    *k.insert(key)
                }
            };
            let iv = random()?;
            let hex = iv
                .as_slice()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>();
            out.push_str(&format!(
                "#EXT-X-KEY:METHOD=AES-128,URI=\"key-{n}.key\",IV=0x{hex}\n"
            ));
            // The generated playlist was validated before encryption. Locate this segment's URI.
            let prefix = path.file_stem().and_then(|v| v.to_str()).unwrap();
            encrypt_file(&dir.join(format!("{prefix}-{index:06}.ts")), &key, &iv)?;
            index += 1;
        }
        out.push_str(line);
        out.push('\n');
    }
    fs::write(path, out)?;
    Ok(())
}

fn encrypt_file(path: &Path, key: &[u8; 16], iv: &[u8; 16]) -> Result<()> {
    let mut source = BufReader::new(fs::File::open(path)?);
    let mut temp = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    let mut output = BufWriter::new(temp.as_file_mut());
    let mut cipher = cbc::Encryptor::<aes::Aes128>::new(key.into(), iv.into());
    let mut buffer = [0; 16];
    loop {
        let mut n = 0;
        while n < 16 {
            let got = source.read(&mut buffer[n..])?;
            if got == 0 {
                break;
            }
            n += got;
        }
        if n < 16 {
            let last = cipher
                .encrypt_padded::<Pkcs7>(&mut buffer, n)
                .map_err(|_| Error::invalid("Invalid HLS padding"))?;
            output.write_all(last)?;
            break;
        }
        cipher.encrypt_block((&mut buffer).into());
        output.write_all(&buffer)?;
    }
    output.flush()?;
    drop(output);
    temp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

fn valid_custom_playlist(original: &str, modified: &str) -> Result<String> {
    let text = modified.replace("\r\n", "\n");
    if text.len() > 16 * 1024 * 1024
        || !text.starts_with("#EXTM3U\n")
        || text.chars().any(|c| c.is_control() && c != '\n')
    {
        return Err(Error::invalid("Invalid customized playlist"));
    }
    let mut expected = original.lines().filter(|v| !v.is_empty()).peekable();
    for line in text.lines().filter(|v| !v.is_empty()) {
        if expected.next_if_eq(&line).is_some() {
            continue;
        }
        let safe_tag = [
            "#EXT-X-START:",
            "#EXT-X-SESSION-DATA:",
            "#EXT-X-DATERANGE:",
            "#EXT-X-PROGRAM-DATE-TIME:",
        ]
        .iter()
        .any(|s| line.starts_with(s));
        let compact = line.replace(' ', "").to_ascii_uppercase();
        if !line.starts_with('#')
            || line.starts_with("#EXT") && (!safe_tag || compact.contains("URI="))
        {
            return Err(Error::invalid(
                "Playlist hooks may only add comments or non-resource metadata",
            ));
        }
    }
    if expected.next().is_some() {
        return Err(Error::invalid("Playlist hook removed a generated line"));
    }
    Ok(text)
}

fn layout_name(
    id: &str,
    layouts: &BTreeMap<String, &HlsPaths>,
    fragmented: bool,
) -> Result<String> {
    use std::path::Component;
    let path = Path::new(id);
    let stem = path
        .file_stem()
        .and_then(|v| v.to_str())
        .ok_or_else(|| Error::invalid("Invalid generated filename"))?;
    let ext = path.extension().and_then(|v| v.to_str()).unwrap_or("");
    let custom = match ext {
        "m3u8" => layouts.get(stem).and_then(|v| v.playlist.clone()),
        "mp4" if fragmented => stem
            .strip_suffix("-init")
            .and_then(|n| layouts.get(n))
            .and_then(|p| p.init.clone()),
        "ts" | "m4s" | "vtt" => {
            let (variant, index) = if ext == "vtt" {
                (stem, 0)
            } else {
                let (n, number) = stem
                    .rsplit_once('-')
                    .ok_or_else(|| Error::invalid("Invalid segment name"))?;
                (
                    n,
                    number
                        .parse()
                        .map_err(|_| Error::invalid("Invalid segment number"))?,
                )
            };
            layouts
                .get(variant)
                .and_then(|v| v.segments.as_ref())
                .map(|pattern| segment_name(pattern, index))
                .transpose()?
        }
        _ => None,
    };
    let name = custom.unwrap_or_else(|| id.into());
    let p = Path::new(&name);
    if p.extension().and_then(|v| v.to_str()) != Some(ext)
        || name.contains(['\\', ':'])
        || name.chars().any(|c| c.is_control())
        || name
            .split('/')
            .any(|piece| piece.is_empty() || piece == "." || piece == "..")
        || p.components().any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(Error::invalid(
            "HLS layout requires a canonical relative path with the correct extension",
        ));
    }
    Ok(name)
}

fn segment_name(pattern: &str, index: usize) -> Result<String> {
    let path = Path::new(pattern);
    let name = path
        .file_name()
        .and_then(|v| v.to_str())
        .ok_or_else(|| Error::invalid("Invalid segment pattern"))?;
    let (prefix, rest) = name
        .split_once('%')
        .ok_or_else(|| Error::invalid("HLS segment needs one decimal placeholder"))?;
    let (width, suffix) = rest
        .split_once('d')
        .ok_or_else(|| Error::invalid("Invalid HLS segment placeholder"))?;
    if suffix.contains('%')
        || !(width.is_empty()
            || width.len() == 2
                && width.starts_with('0')
                && matches!(width.as_bytes()[1], b'1'..=b'9'))
    {
        return Err(Error::invalid("HLS segment needs %d or %01d to %09d"));
    }
    let width = width.parse().unwrap_or(0);
    Ok(path
        .with_file_name(format!("{prefix}{index:0width$}{suffix}"))
        .to_str()
        .unwrap()
        .to_owned())
}

//! FFprobe's container, stream, chapter, packet and frame metadata.

use super::QueryBounds;
use crate::{Error, Result};
use serde::Serialize;
use serde_json::Value;

fn lookup<'a>(data: &'a Value, path: &str) -> Option<&'a Value> {
    if let Some(value) = data.get(path) {
        return Some(value);
    }
    path.split('.').try_fold(data, |value, key| match value {
        Value::Array(rows) => rows.get(key.parse::<usize>().ok()?),
        _ => value.get(key),
    })
}

fn number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .filter(|value| f64::is_finite(*value))
}

/// A stream in FFprobe order, retaining the fields supplied by the binary.
#[derive(Clone, Debug, Serialize)]
#[serde(transparent)]
pub struct Stream {
    data: Value,
    #[serde(skip)]
    source_identity: Option<u64>,
}

impl Stream {
    /// The [`Media::identity`](crate::Media::identity) of the probed input, which lets an
    /// export map this stream back to its input. `None` for a snapshot restored with
    /// [`ProbeResult::from_metadata`].
    pub fn source_identity(&self) -> Option<u64> {
        self.source_identity
    }

    /// Borrows this stream's raw object from FFprobe's `streams` section.
    pub fn as_json(&self) -> &Value {
        &self.data
    }

    /// Looks up a field by its exact key, then as a dotted path through nested objects and
    /// numeric array indexes, such as `tags.language` or `disposition.default`.
    pub fn get(&self, key: &str) -> Option<&Value> {
        lookup(&self.data, key)
    }

    /// The absolute index in the source, including streams omitted by a selector.
    pub fn index(&self) -> Option<u32> {
        self.get("index")?.as_u64()?.try_into().ok()
    }

    /// FFprobe's `codec_type`, such as `video`, `audio` or `subtitle`. `None` when it is
    /// missing or empty.
    pub fn codec_type(&self) -> Option<&str> {
        self.get("codec_type")?.as_str().filter(|s| !s.is_empty())
    }

    /// FFprobe's `codec_name`, such as `h264` or `aac`. `None` when it is missing or empty.
    pub fn codec(&self) -> Option<&str> {
        self.get("codec_name")?.as_str().filter(|s| !s.is_empty())
    }

    /// Tag names are literal and case sensitive, including names containing dots.
    pub fn tag(&self, key: &str) -> Option<&str> {
        self.get("tags")?.get(key)?.as_str()
    }

    /// The stream's `language` tag, usually an ISO 639-2 code such as `eng`.
    pub fn language(&self) -> Option<&str> {
        self.tag("language")
    }

    fn disposition(&self, name: &str) -> bool {
        self.data
            .get("disposition")
            .and_then(|v| v.get(name))
            .is_some_and(|v| {
                v.as_bool() == Some(true) || v.as_u64() == Some(1) || v.as_str() == Some("1")
            })
    }

    /// Whether FFprobe's `disposition.default` flag is set.
    pub fn is_default(&self) -> bool {
        self.disposition("default")
    }

    /// Whether FFprobe's `disposition.forced` flag is set, as on forced subtitles.
    pub fn is_forced(&self) -> bool {
        self.disposition("forced")
    }

    /// Whether the stream is an embedded cover image, from FFprobe's `disposition.attached_pic` flag.
    pub fn is_cover_art(&self) -> bool {
        self.disposition("attached_pic")
    }

    fn positive_integer(&self, name: &str) -> Option<u64> {
        let value = self.get(name)?;
        value
            .as_u64()
            .or_else(|| value.as_str()?.trim().parse().ok())
            .filter(|v| *v > 0)
    }

    /// Number of audio channels from FFprobe's `channels`. `None` when it is missing or zero.
    pub fn channels(&self) -> Option<u32> {
        self.positive_integer("channels")?.try_into().ok()
    }

    /// Audio sample rate in hertz from FFprobe's `sample_rate`. `None` when it is missing or zero.
    pub fn sample_rate(&self) -> Option<u32> {
        self.positive_integer("sample_rate")?.try_into().ok()
    }

    /// Bitrate in bits per second from FFprobe's `bit_rate`. `None` when it is missing or zero.
    pub fn bitrate(&self) -> Option<u64> {
        self.positive_integer("bit_rate")
    }

    fn dimension(&self, name: &str) -> Option<u32> {
        let pixels = number(self.get(name)?)?.trunc();
        (1.0..=u32::MAX as f64)
            .contains(&pixels)
            .then_some(pixels as u32)
    }

    /// Frame width in pixels from FFprobe's `width`, before any sample aspect ratio correction.
    /// `None` when it is missing or zero.
    pub fn width(&self) -> Option<u32> {
        self.dimension("width")
    }

    /// Frame height in pixels from FFprobe's `height`. `None` when it is missing or zero.
    pub fn height(&self) -> Option<u32> {
        self.dimension("height")
    }

    /// Average frames per second from FFprobe's `avg_frame_rate`, such as `30000/1001`.
    /// `None` when the rate is missing, zero or `0/0`.
    pub fn frame_rate(&self) -> Option<f64> {
        let rate = self.get("avg_frame_rate")?;
        let fps = if let Some((n, d)) = rate.as_str().and_then(|s| s.split_once('/')) {
            let denominator = d.trim().parse::<f64>().ok()?;
            if !denominator.is_finite() || denominator <= 0.0 {
                return None;
            }
            n.trim().parse::<f64>().ok()? / denominator
        } else {
            number(rate)?
        };
        (fps.is_finite() && fps > 0.0).then_some(fps)
    }

    fn is_video(&self) -> bool {
        self.codec_type() == Some("video") && !self.is_cover_art()
    }
}

/// A snapshot of the raw FFprobe sections. Serialization preserves the captured JSON.
#[derive(Clone, Debug, Serialize)]
#[serde(transparent)]
pub struct ProbeResult {
    data: Value,
    /// Typed streams in the order reported by FFprobe.
    #[serde(skip)]
    pub streams: Vec<Stream>,
    #[serde(skip)]
    bounds: Option<QueryBounds>,
}

impl ProbeResult {
    /// Restore a complete metadata snapshot, for example from an application cache.
    pub fn from_metadata(data: Value) -> Result<Self> {
        Self::from_sections(data, None, None)
    }

    pub(super) fn from_sections(
        data: Value,
        source: Option<u64>,
        bounds: Option<QueryBounds>,
    ) -> Result<Self> {
        if !data.is_object() || data.get("format").is_some_and(|format| !format.is_object()) {
            return Err(Error::invalid("Invalid FFprobe sections"));
        }
        if bounds.is_none() && (data.get("format").is_none() || data.get("streams").is_none()) {
            return Err(Error::invalid(
                "FFprobe metadata requires format and streams",
            ));
        }
        for key in ["streams", "packets", "frames", "chapters"] {
            if let Some(rows) = data.get(key)
                && !rows
                    .as_array()
                    .is_some_and(|rows| rows.iter().all(Value::is_object))
            {
                return Err(Error::invalid(format!("Invalid FFprobe {key} section")));
            }
        }
        let streams = data
            .get("streams")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|row| Stream {
                data: row.clone(),
                source_identity: source,
            })
            .collect();
        Ok(Self {
            data,
            streams,
            bounds,
        })
    }

    /// Borrows the captured FFprobe JSON, with sections such as `format` and `streams` at the top level.
    pub fn as_json(&self) -> &Value {
        &self.data
    }

    /// Looks up a field by its exact key, then as a dotted path through nested objects and
    /// numeric array indexes, such as `format.tags.title` or `streams.0.codec_name`.
    pub fn get(&self, key: &str) -> Option<&Value> {
        lookup(&self.data, key)
    }

    /// Container duration in seconds from FFprobe's `format.duration`. `None` when it is
    /// missing, negative or not a finite number, and in queries that omit the format section.
    pub fn duration(&self) -> Option<f64> {
        number(self.get("format.duration")?).filter(|v| *v >= 0.0)
    }

    /// A container tag from `format.tags`. Tag names are literal and case sensitive.
    pub fn tag(&self, key: &str) -> Option<&str> {
        self.get("format.tags")?.get(key)?.as_str()
    }

    fn rows(&self, section: &str) -> &[Value] {
        self.data
            .get(section)
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    /// Raw rows of FFprobe's `chapters` section. Empty when the source has no chapters or the
    /// query did not request them.
    pub fn chapters(&self) -> &[Value] {
        self.rows("chapters")
    }

    /// Raw rows of FFprobe's `frames` section, present in queries built with
    /// [`ProbeQuery::frames`](super::ProbeQuery::frames) or
    /// [`ProbeQuery::keyframes`](super::ProbeQuery::keyframes). Empty otherwise.
    pub fn frames(&self) -> &[Value] {
        self.rows("frames")
    }

    /// Raw rows of FFprobe's `packets` section, present in queries built with
    /// [`ProbeQuery::packets`](super::ProbeQuery::packets). Empty otherwise.
    pub fn packets(&self) -> &[Value] {
        self.rows("packets")
    }

    /// Bounds of a query. An ordinary metadata snapshot has no read interval.
    pub fn bounds(&self) -> Option<&QueryBounds> {
        self.bounds.as_ref()
    }

    /// Every stream in FFprobe order, the same list as the `streams` field.
    pub fn streams(&self) -> &[Stream] {
        &self.streams
    }

    /// Motion video streams in FFprobe order, excluding cover art.
    pub fn video_streams(&self) -> Vec<&Stream> {
        self.streams.iter().filter(|s| s.is_video()).collect()
    }

    /// Audio streams in FFprobe order.
    pub fn audio_streams(&self) -> Vec<&Stream> {
        self.streams
            .iter()
            .filter(|s| s.codec_type() == Some("audio"))
            .collect()
    }

    /// Subtitle streams in FFprobe order.
    pub fn subtitle_streams(&self) -> Vec<&Stream> {
        self.streams
            .iter()
            .filter(|s| s.codec_type() == Some("subtitle"))
            .collect()
    }

    /// Video streams flagged as embedded cover images through `disposition.attached_pic`.
    pub fn cover_art(&self) -> Vec<&Stream> {
        self.streams
            .iter()
            .filter(|s| s.codec_type() == Some("video") && s.is_cover_art())
            .collect()
    }

    /// The first motion video stream, skipping cover art.
    pub fn video(&self) -> Option<&Stream> {
        self.streams.iter().find(|s| s.is_video())
    }

    /// The first audio stream.
    pub fn audio(&self) -> Option<&Stream> {
        self.streams
            .iter()
            .find(|s| s.codec_type() == Some("audio"))
    }

    /// The first subtitle stream.
    pub fn subtitle(&self) -> Option<&Stream> {
        self.streams
            .iter()
            .find(|s| s.codec_type() == Some("subtitle"))
    }

    /// Whether the snapshot contains motion video. Cover art alone does not count.
    pub fn has_video(&self) -> bool {
        self.video().is_some()
    }

    /// Whether the snapshot contains an audio stream.
    pub fn has_audio(&self) -> bool {
        self.audio().is_some()
    }
}

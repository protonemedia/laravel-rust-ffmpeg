use std::collections::BTreeMap;

use super::options::{self, Scope};
use crate::{Error, Result};

/// How a clip finds its start point.
#[derive(Clone, Copy, PartialEq, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Seek {
    /// Starts exactly at the requested time by decoding and discarding the earlier frames
    /// (output `-ss`). The clipped streams must be encoded, not copied.
    Accurate,
    /// Seeks the input before opening it (input `-ss`), which allows stream copying. A copied
    /// stream may start at an earlier keyframe.
    Keyframe,
}

/// Encoder settings for one mapped output track.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Track {
    pub(crate) params: BTreeMap<String, String>,
    pub(crate) filters: Vec<String>,
}
impl Track {
    /// Sets this track's codec, such as `libx264` or `aac`, or `copy` to keep the input stream.
    #[must_use]
    pub fn codec(self, value: impl Into<String>) -> Self {
        self.set("c", value.into())
    }
    /// Sets the target bitrate in bits per second, or with a unit such as `800k`. Cannot be
    /// combined with a CRF, including one inherited from the shared settings.
    #[must_use]
    pub fn bitrate(self, value: impl ToString) -> Self {
        self.set("b", value.to_string())
    }
    /// Sets the constant rate factor of a video track, where lower values mean higher
    /// quality. Must be zero or more, and cannot be combined with a bitrate.
    #[must_use]
    pub fn crf(self, value: f64) -> Self {
        self.set("crf", value.to_string())
    }
    /// Sets the encoder preset of a video track, such as `medium`.
    #[must_use]
    pub fn preset(self, value: impl Into<String>) -> Self {
        self.set("preset", value.into())
    }
    /// Sets the audio sample rate in hertz, such as `48_000` (`-ar`).
    #[must_use]
    pub fn sample_rate(self, value: u32) -> Self {
        self.set("ar", value.to_string())
    }
    /// Sets the number of audio channels, such as `2` for stereo (`-ac`).
    #[must_use]
    pub fn channels(self, value: u32) -> Self {
        self.set("ac", value.to_string())
    }
    /// Sets the pixel format of a video track, such as `yuv420p` or `yuv420p10le` (`-pix_fmt`).
    /// An explicit format replaces the `yuv420p` default of `libx264`.
    #[must_use]
    pub fn pixel_format(self, format: impl Into<String>) -> Self {
        self.set("pix_fmt", format.into())
    }
    /// Places a keyframe every `frames` frames on a video track, without extra keyframes at
    /// scene changes (`-g`, `-keyint_min` and `-sc_threshold 0`). Must be positive. DASH sets
    /// its own keyframes and rejects this setting.
    #[must_use]
    pub fn keyframe_interval(self, frames: u32) -> Self {
        self.set("g", frames.to_string())
            .set("keyint_min", frames.to_string())
            .set("sc_threshold", "0".into())
    }
    /// Sets an allowlisted encoder option for this track, such as `pix_fmt` or `sample_fmt`.
    /// A leading `-` is ignored, and the value is validated even when options are unrestricted.
    #[must_use]
    pub fn option(self, name: &str, value: impl ToString) -> Self {
        self.set(name.trim_start_matches('-'), value.to_string())
    }
    /// Appends a filter expression that runs after the output's shared filters for this track.
    #[must_use]
    pub fn filter(mut self, expr: impl Into<String>) -> Self {
        self.filters.push(expr.into());
        self
    }
    fn set(mut self, name: &str, value: String) -> Self {
        self.params.insert(name.to_owned(), value);
        self
    }

    /// Append the validated shared encoder options of a specialized media operation.
    pub(crate) fn append_encoder_options(&self, args: &mut Vec<String>, kind: &str) -> Result<()> {
        if !matches!(kind, "a" | "v") || !self.filters.is_empty() {
            return Err(Error::invalid(
                "Expected scalar audio or video encoder settings",
            ));
        }
        self.validate(kind, false)?;
        self.append_params(args, kind, self.default_pixel_format());
        Ok(())
    }
    pub(super) fn default_pixel_format(&self) -> bool {
        self.params.get("c").is_some_and(|c| c == "libx264") && !self.params.contains_key("pix_fmt")
    }
    pub(crate) fn append_params(
        &self,
        args: &mut Vec<String>,
        scope: &str,
        default_pixel_format: bool,
    ) {
        for (key, value) in &self.params {
            args.push(format!("-{key}:{scope}"));
            args.push(value.clone());
        }
        if default_pixel_format {
            args.push(format!("-pix_fmt:{scope}"));
            args.push("yuv420p".into());
        }
    }
    pub(crate) fn validate(&self, kind: &str, accurate_clip: bool) -> Result<()> {
        if self.params.contains_key("b") && self.params.contains_key("crf") {
            return Err(Error::invalid("Choose either CRF or a target bitrate"));
        }
        if self.copying() && (!self.filters.is_empty() || self.params.len() > 1 || accurate_clip) {
            return Err(Error::invalid(
                "Stream copy cannot apply filters, encoder settings, or accurate clipping",
            ));
        }
        for f in &self.filters {
            validate_filter(f)?;
        }
        for (name, value) in &self.params {
            let ok = match name.as_str() {
                "c" => options::matches(r"^[A-Za-z0-9_][A-Za-z0-9_-]*$", value),
                "b" => options::bitrate(value),
                "crf" => {
                    kind == "v"
                        && value
                            .parse::<f64>()
                            .is_ok_and(|n| n.is_finite() && n >= 0.0)
                }
                _ => {
                    options::encoder_option(name, kind)
                        && options::validate(
                            &[format!("-{name}:{kind}"), value.clone()],
                            Scope::Output,
                            true,
                        )
                        .is_ok()
                }
            };
            if !ok {
                return Err(Error::invalid(format!(
                    "Invalid {kind} encoder setting '{name}'"
                )));
            }
        }
        Ok(())
    }
    pub(super) fn copying(&self) -> bool {
        self.params.get("c").is_some_and(|s| s == "copy")
    }
    pub(super) fn merged(&self, other: &Track) -> Track {
        let mut track = self.clone();
        track.params.extend(other.params.clone());
        track.filters.extend(other.filters.clone());
        track
    }
}

/// A hardware device declared with [`Export::hardware_device`](super::Export::hardware_device),
/// passed to FFmpeg as `-init_hw_device`. Open a device with [`HardwareDevice::path`], or
/// derive it from an earlier declaration with [`HardwareDevice::derived_from`], but not both.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HardwareDevice {
    pub(crate) kind: String,
    pub(crate) name: String,
    pub(crate) path: Option<String>,
    pub(crate) from: Option<String>,
    pub(crate) filters: bool,
}
impl HardwareDevice {
    /// Declares a device of type `kind`, such as `vaapi`, `qsv` or `cuda`, named `name`.
    #[must_use]
    pub fn new(kind: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            name: name.into(),
            path: None,
            from: None,
            filters: false,
        }
    }
    /// Opens the device at `path`, such as `/dev/dri/renderD128` or a GPU index like `0`
    /// (`TYPE=NAME:PATH`).
    #[must_use]
    pub fn path(mut self, path: impl Into<String>) -> Self {
        self.path = Some(path.into());
        self
    }
    /// Derives this device from the earlier declared device named `name` (`TYPE=NAME@FROM`).
    #[must_use]
    pub fn derived_from(mut self, name: impl Into<String>) -> Self {
        self.from = Some(name.into());
        self
    }
    /// Makes filters such as `hwupload` use this device (`-filter_hw_device NAME`).
    #[must_use]
    pub fn for_filters(mut self) -> Self {
        self.filters = true;
        self
    }
    pub(crate) fn declaration(&self) -> Result<String> {
        let target = match (&self.path, &self.from) {
            (Some(_), Some(_)) => {
                return Err(Error::invalid(
                    "A hardware device takes either a path or a parent device, not both",
                ));
            }
            (Some(path), None) => format!(":{path}"),
            (None, Some(from)) => format!("@{from}"),
            (None, None) => String::new(),
        };
        Ok(format!("{}={}{target}", self.kind, self.name))
    }
}

pub(crate) fn validate_filter(expr: &str) -> Result<()> {
    if expr.trim().is_empty() || expr.contains('\0') || expr.contains("://") {
        return Err(Error::invalid("Invalid filter expression"));
    }
    Ok(())
}

pub(crate) fn valid_color(value: &str) -> bool {
    options::matches(
        r"^(?:[A-Za-z]+|(?:#|0x)[0-9a-fA-F]{6}(?:[0-9a-fA-F]{2})?)$",
        value,
    )
}
pub(super) fn timestamp(value: f64) -> String {
    format!("{value:.6}")
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_string()
}

/// Parse a timecode with microsecond precision, e.g. 01:02:03.125.
pub fn timecode(s: &str) -> Result<f64> {
    if !options::matches(r"^[0-9]{2,}:[0-5][0-9]:[0-5][0-9](?:\.[0-9]{1,6})?$", s) {
        return Err(Error::invalid("Expected HH:MM:SS[.ffffff]"));
    }
    let mut parts = s
        .split(':')
        .map(|v| v.parse::<f64>().unwrap_or(f64::INFINITY));
    let seconds =
        parts.next().unwrap() * 3600.0 + parts.next().unwrap() * 60.0 + parts.next().unwrap();
    if !seconds.is_finite() {
        return Err(Error::invalid("Timecode is too large"));
    }
    Ok(seconds)
}

/// Placement and image edits for an overlay added with
/// [`Output::watermark`](super::Output::watermark). The default places the image at its
/// original size in the bottom-right corner. Position setters replace the earlier value on
/// their axis, and image edits run in the order added.
#[derive(Clone, Debug)]
pub struct Watermark {
    pub(crate) x: String,
    pub(crate) y: String,
    pub(crate) filters: Vec<String>,
    pub(crate) looping: bool,
    pub(crate) invalid: bool,
}
impl Default for Watermark {
    fn default() -> Self {
        Self {
            x: "main_w-overlay_w".into(),
            y: "main_h-overlay_h".into(),
            filters: vec![],
            looping: false,
            invalid: false,
        }
    }
}
impl Watermark {
    /// Places the image `margin` pixels from the video's left edge.
    #[must_use]
    pub fn left(mut self, margin: u32) -> Self {
        self.x = margin.to_string();
        self
    }
    /// Places the image `margin` pixels from the video's right edge.
    #[must_use]
    pub fn right(mut self, margin: u32) -> Self {
        self.x = format!("main_w-overlay_w-{margin}");
        self
    }
    /// Places the image `margin` pixels from the video's top edge.
    #[must_use]
    pub fn top(mut self, margin: u32) -> Self {
        self.y = margin.to_string();
        self
    }
    /// Places the image `margin` pixels from the video's bottom edge.
    #[must_use]
    pub fn bottom(mut self, margin: u32) -> Self {
        self.y = format!("main_h-overlay_h-{margin}");
        self
    }
    /// Centers the image on both axes. A later edge setter overrides the center on its own axis.
    #[must_use]
    pub fn center(mut self) -> Self {
        self.x = "(main_w-overlay_w)/2".into();
        self.y = "(main_h-overlay_h)/2".into();
        self
    }
    /// Scales the image to `w` by `h` pixels. With one dimension, the other keeps the image's
    /// aspect ratio. At least one is required, and zero is rejected.
    #[must_use]
    pub fn size(mut self, w: Option<u32>, h: Option<u32>) -> Self {
        self.invalid |= (w.is_none() && h.is_none()) || w == Some(0) || h == Some(0);
        self.filters.push(format!(
            "scale={}:{}",
            w.map_or(-1, i64::from),
            h.map_or(-1, i64::from)
        ));
        self
    }
    /// Sets the image's opacity from `0.0`, fully transparent, to `1.0`, fully opaque.
    /// Values outside that range are rejected.
    #[must_use]
    pub fn opacity(mut self, value: f64) -> Self {
        self.invalid |= !(0.0..=1.0).contains(&value);
        self.filters
            .push(format!("format=rgba,colorchannelmixer=aa={value}"));
        self
    }
    /// Loops an animated GIF for the length of the video. A looping watermark must be a GIF.
    #[must_use]
    pub fn looping(mut self, yes: bool) -> Self {
        self.looping = yes;
        self
    }
    /// Removes the color from the image (`hue=s=0`).
    #[must_use]
    pub fn grayscale(mut self) -> Self {
        self.filters.push("hue=s=0".into());
        self
    }
    /// Mirrors the image left to right (`hflip`).
    #[must_use]
    pub fn flip_horizontally(mut self) -> Self {
        self.filters.push("hflip".into());
        self
    }
    /// Flips the image upside down (`vflip`).
    #[must_use]
    pub fn flip_vertically(mut self) -> Self {
        self.filters.push("vflip".into());
        self
    }
    /// Applies a Gaussian blur with this sigma in pixels (`gblur`).
    #[must_use]
    pub fn blur(mut self, radius: u32) -> Self {
        self.filters.push(format!("gblur=sigma={radius}"));
        self
    }
    /// Sharpens the image with a 5x5 `unsharp` luma matrix of this strength. Negative values
    /// blur instead.
    #[must_use]
    pub fn sharpen(mut self, amount: f64) -> Self {
        self.invalid |= !amount.is_finite();
        self.filters.push(format!("unsharp=5:5:{amount}"));
        self
    }
    /// Crops the image to `w` by `h` pixels starting at offset `x`, `y` from its top-left corner.
    #[must_use]
    pub fn crop(mut self, w: u32, h: u32, x: u32, y: u32) -> Self {
        self.invalid |= w == 0 || h == 0;
        self.filters.push(format!("crop={w}:{h}:{x}:{y}"));
        self
    }
    /// Rotates the image clockwise by `degrees`, enlarging its canvas to fit and leaving the
    /// corners transparent.
    #[must_use]
    pub fn rotate(mut self, degrees: f64) -> Self {
        self.invalid |= !degrees.is_finite();
        self.filters.push(format!(
            "format=rgba,rotate={degrees}*PI/180:ow=rotw(iw):oh=roth(ih):c=none"
        ));
        self
    }
}

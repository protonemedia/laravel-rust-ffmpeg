use super::{read_sections, with_budget};
use crate::{Error, Media, Result};
use serde::Serialize;
use std::time::Duration;

/// The interval requested from the demuxer. Seeking can start at a nearby keyframe.
#[derive(Clone, Debug, Serialize)]
pub struct QueryBounds {
    pub start: f64,
    pub duration: Option<f64>,
    pub packets: Option<u32>,
    pub interval: String,
    pub output_bytes: usize,
    pub timeout: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Mode {
    Streams,
    Packets,
    Frames,
    Keyframes,
}

#[derive(Debug, Clone)]
enum Interval {
    Seconds(f64),
    Packets(u32),
}

fn seconds(value: f64) -> String {
    format!("{:.6}", value.max(0.0))
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_owned()
}

fn valid_selector(value: &str) -> bool {
    let index = |s: &str| (1..=6).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit());
    if index(value) {
        return true;
    }
    let (kind, ordinal) = value
        .split_once(':')
        .map_or((value, None), |(k, n)| (k, Some(n)));
    matches!(kind, "v" | "V" | "a" | "s" | "d" | "t") && ordinal.is_none_or(index)
}

fn valid_field(field: &str) -> bool {
    let valid = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    (1..=128).contains(&field.len())
        && valid(field.as_bytes()[0])
        && field.bytes().all(|b| valid(b) || matches!(b, b'.' | b'-'))
}

/// A lazy FFprobe query. Build the selector and limits, then execute with `get`.
#[derive(Debug, Clone)]
pub struct ProbeQuery {
    media: Media,
    selector: Option<String>,
    mode: Mode,
    fields: Option<Vec<(String, Vec<String>)>>,
    count_frames: bool,
    count_packets: bool,
    start: f64,
    interval: Interval,
    output_bytes: usize,
    timeout: f64,
}

impl ProbeQuery {
    pub(super) fn new(media: &Media) -> Self {
        Self {
            media: media.clone(),
            selector: None,
            mode: Mode::Streams,
            fields: None,
            count_frames: false,
            count_packets: false,
            start: 0.0,
            interval: Interval::Seconds(10.0),
            output_bytes: 4 * 1024 * 1024,
            timeout: 30.0,
        }
    }

    #[must_use]
    pub fn select_streams(mut self, selector: impl Into<String>) -> Self {
        self.selector = Some(selector.into());
        self
    }

    /// Replace the selected sections and their field names.
    #[must_use]
    pub fn entries<K, V, S>(mut self, entries: impl IntoIterator<Item = (K, V)>) -> Self
    where
        K: AsRef<str>,
        V: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.fields = Some(
            entries
                .into_iter()
                .map(|(key, fields)| {
                    (
                        key.as_ref().to_owned(),
                        fields.into_iter().map(|f| f.as_ref().to_owned()).collect(),
                    )
                })
                .collect(),
        );
        self
    }

    #[must_use]
    pub fn packets(mut self) -> Self {
        self.mode = Mode::Packets;
        self
    }

    #[must_use]
    pub fn frames(mut self) -> Self {
        self.mode = Mode::Frames;
        self
    }

    #[must_use]
    pub fn keyframes(mut self) -> Self {
        self.mode = Mode::Keyframes;
        self
    }

    #[must_use]
    pub fn count_frames(mut self) -> Self {
        self.count_frames = true;
        self
    }

    #[must_use]
    pub fn count_packets(mut self) -> Self {
        self.count_packets = true;
        self
    }

    #[must_use]
    pub fn read_interval(mut self, start: f64, duration: f64) -> Self {
        self.start = start;
        self.interval = Interval::Seconds(duration);
        self
    }

    #[must_use]
    pub fn read_packets(self, count: u32) -> Self {
        self.read_packets_from(count, 0.0)
    }

    /// Bound demuxed packets, which may differ from the number of decoded frames.
    #[must_use]
    pub fn read_packets_from(mut self, count: u32, start: f64) -> Self {
        self.start = start;
        self.interval = Interval::Packets(count);
        self
    }

    #[must_use]
    pub fn limits(mut self, output_bytes: usize, timeout_seconds: f64) -> Self {
        self.output_bytes = output_bytes;
        self.timeout = timeout_seconds;
        self
    }

    fn bounds(&self) -> Result<QueryBounds> {
        if !(0.0..=315_360_000.0).contains(&self.start) {
            return Err(Error::invalid(
                "Probe start must be between 0 and 315360000 seconds",
            ));
        }
        let (duration, packets, end) = match self.interval {
            Interval::Seconds(d) if (0.000001..=300.0).contains(&d) => (Some(d), None, seconds(d)),
            Interval::Packets(n @ 1..=100_000) => (None, Some(n), format!("#{n}")),
            _ => {
                return Err(Error::invalid(
                    "Probe interval requires 1 microsecond to 300 seconds or 1 to 100000 packets",
                ));
            }
        };
        if !(1..=16 * 1024 * 1024).contains(&self.output_bytes)
            || !(self.timeout > 0.0 && self.timeout <= 120.0)
        {
            return Err(Error::invalid(
                "Probe limits require 1 to 16777216 output bytes and a positive timeout up to 120 seconds",
            ));
        }
        Ok(QueryBounds {
            start: self.start,
            duration,
            packets,
            interval: format!("{}%+{end}", seconds(self.start)),
            output_bytes: self.output_bytes,
            timeout: self.timeout,
        })
    }

    fn entry_args(&self, args: &mut Vec<String>) -> Result<()> {
        let Some(sections) = &self.fields else {
            return Ok(());
        };
        if !(1..=9).contains(&sections.len()) {
            return Err(Error::invalid("Select between 1 and 9 FFprobe sections"));
        }
        let mut entries = Vec::new();
        for (i, (section, fields)) in sections.iter().enumerate() {
            if sections[..i].iter().any(|(s, _)| s == section) {
                return Err(Error::invalid("Duplicate FFprobe section"));
            }
            match section.as_str() {
                "format" | "format_tags" => args.push("-show_format".into()),
                "chapter" | "chapter_tags" => args.push("-show_chapters".into()),
                "stream" | "stream_tags" | "stream_disposition" | "packet" | "frame" => (),
                _ => return Err(Error::invalid("Unknown FFprobe section")),
            }
            if !(1..=64).contains(&fields.len()) || !fields.iter().all(|f| valid_field(f)) {
                return Err(Error::invalid(
                    "Each FFprobe section requires 1 to 64 valid field names",
                ));
            }
            entries.push(format!("{section}={}", fields.join(",")));
        }
        args.extend(["-show_entries".into(), entries.join(":")]);
        Ok(())
    }

    /// Run within the query budget and the engine's configured process limits.
    pub fn get(&self) -> Result<super::ProbeResult> {
        let bounds = self.bounds()?;
        let mut args = vec![
            "-read_intervals".into(),
            bounds.interval.clone(),
            "-show_streams".into(),
        ];
        if let Some(selector) = &self.selector {
            if !valid_selector(selector) {
                return Err(Error::invalid("Invalid FFprobe stream selector"));
            }
            args.extend(["-select_streams".into(), selector.clone()]);
        }
        match self.mode {
            Mode::Packets => args.push("-show_packets".into()),
            Mode::Frames | Mode::Keyframes => args.push("-show_frames".into()),
            Mode::Streams => (),
        }
        if self.mode == Mode::Keyframes {
            args.extend(["-skip_frame".into(), "nokey".into()]);
        }
        if self.count_frames {
            args.push("-count_frames".into());
        }
        if self.count_packets {
            args.push("-count_packets".into());
        }
        self.entry_args(&mut args)?;

        with_budget(
            &self.media.engine,
            Duration::from_secs_f64(self.timeout),
            |engine| read_sections(&self.media, engine, args, Some(bounds)),
        )
    }
}

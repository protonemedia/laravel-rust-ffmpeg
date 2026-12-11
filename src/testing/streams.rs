//! Parses FFmpeg commands and works out the streams each output gets: what its maps select, and
//! what its encoders, filters and options do to their size, rate and duration.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

use super::{layout, rate};

/// Options that take no value.
const FLAGS: &[&str] = &[
    "y",
    "n",
    "hide_banner",
    "nostdin",
    "nostats",
    "xerror",
    "re",
    "sn",
    "dn",
    "vn",
    "an",
    "shortest",
    "copyts",
    "start_at_zero",
    "noautorotate",
    "autorotate",
    "accurate_seek",
    "noaccurate_seek",
    "stats",
    "ignore_unknown",
    "copy_unknown",
];

/// Options that apply to the whole command rather than the next input or output.
const GLOBAL: &[&str] = &["filter_complex", "progress", "loglevel", "v", "threads"];

/// An input or output of a command with the options given before it, names without their dash.
#[derive(Debug, Default)]
pub(super) struct Endpoint {
    pub(super) options: Vec<(String, String)>,
    pub(super) path: String,
}

impl Endpoint {
    /// The last value of the option, such as `f` for `-f hls`.
    pub(super) fn value(&self, name: &str) -> Option<&str> {
        value(&self.options, name)
    }

    pub(super) fn has(&self, name: &str) -> bool {
        self.options.iter().any(|(key, _)| key == name)
    }
}

fn value<'a>(options: &'a [(String, String)], name: &str) -> Option<&'a str> {
    options
        .iter()
        .rev()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

/// An FFmpeg command split into its global options, inputs and outputs.
#[derive(Debug, Default)]
pub(super) struct Command {
    pub(super) global: Vec<(String, String)>,
    pub(super) inputs: Vec<Endpoint>,
    pub(super) outputs: Vec<Endpoint>,
}

impl Command {
    pub(super) fn parse(args: &[String]) -> Self {
        let mut command = Self::default();
        let mut pending = Vec::new();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            if arg == "-i" {
                command.inputs.push(Endpoint {
                    options: std::mem::take(&mut pending),
                    path: args.next().cloned().unwrap_or_default(),
                });
            } else if let Some(name) = arg.strip_prefix('-').filter(|name| !name.is_empty()) {
                let base = name.split(':').next().unwrap_or_default();
                let value = if FLAGS.contains(&base) {
                    String::new()
                } else {
                    args.next().cloned().unwrap_or_default()
                };
                // FFmpeg reads an option written as `-/name` from the file its value names.
                let (name, value) = match name.strip_prefix('/') {
                    Some(name) => (name, std::fs::read_to_string(&value).unwrap_or_default()),
                    None => (name, value),
                };
                let option = (name.to_owned(), value);
                if GLOBAL.contains(&base.trim_start_matches('/')) {
                    command.global.push(option);
                } else {
                    pending.push(option);
                }
            } else {
                command.outputs.push(Endpoint {
                    options: std::mem::take(&mut pending),
                    path: arg.clone(),
                });
            }
        }
        command
    }

    pub(super) fn global(&self, name: &str) -> Option<&str> {
        value(&self.global, name)
    }
}

/// A stream as FFmpeg decodes, filters and encodes it.
#[derive(Clone, Debug)]
pub(super) struct Stream {
    /// The FFprobe stream it started as, which carries its tags and dispositions.
    json: Map<String, Value>,
    pub(super) index: usize,
    pub(super) kind: String,
    pub(super) codec: Option<String>,
    pub(super) width: f64,
    pub(super) height: f64,
    pub(super) fps: f64,
    pub(super) sample_rate: Option<u64>,
    pub(super) channels: Option<u64>,
    /// Seconds of media, which an endlessly looped input has infinitely many of.
    pub(super) duration: f64,
    pub(super) bitrate: Option<u64>,
    cover: bool,
}

impl Stream {
    /// The streams of an input as FFmpeg reads them with these input options.
    pub(super) fn read(metadata: &Value, options: &[(String, String)]) -> Vec<Self> {
        let loops =
            value(options, "loop") == Some("1") || value(options, "stream_loop") == Some("-1");
        let frame_rate = value(options, "framerate").and_then(|v| eval(v, &[]));
        let container = number(&metadata["format"]["duration"]);
        metadata["streams"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
            .map(|(position, stream)| {
                let json = stream.as_object().cloned().unwrap_or_default();
                let fps = frame_rate
                    .or_else(|| fraction(&stream["avg_frame_rate"]).filter(|v| *v > 0.))
                    .or_else(|| fraction(&stream["r_frame_rate"]))
                    .unwrap_or(25.);
                let duration = match number(&stream["duration"]).or(container) {
                    _ if loops => f64::INFINITY,
                    Some(duration) => duration,
                    // A still image is a single frame.
                    None => 1. / fps,
                };
                let stream = Self {
                    index: stream["index"]
                        .as_u64()
                        .map_or(position, |index| index as usize),
                    kind: stream["codec_type"].as_str().unwrap_or("data").to_owned(),
                    codec: stream["codec_name"].as_str().map(str::to_owned),
                    width: number(&stream["width"]).unwrap_or(0.),
                    height: number(&stream["height"]).unwrap_or(0.),
                    fps,
                    sample_rate: number(&stream["sample_rate"]).map(|v| v as u64),
                    channels: number(&stream["channels"]).map(|v| v as u64),
                    duration,
                    bitrate: number(&stream["bit_rate"]).map(|v| v as u64),
                    cover: stream["disposition"]["attached_pic"] == 1,
                    json,
                };
                stream.clip(options)
            })
            .collect()
    }

    /// A stream that an FFmpeg source filter generates, such as `testsrc2=s=64x48:d=1`.
    pub(super) fn generated(source: &str) -> Self {
        let (name, args) = source.split_once('=').unwrap_or((source, ""));
        let args = Args::parse(args);
        let audio = matches!(name, "sine" | "anullsrc" | "aevalsrc" | "anoisesrc");
        let size = args
            .named(&["s", "size"])
            .and_then(|size| size.split_once('x'))
            .and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)))
            .unwrap_or((320., 240.));
        let duration = args
            .named(&["d", "duration"])
            .and_then(|v| eval(v, &[]))
            .unwrap_or(f64::INFINITY);
        Self {
            json: Map::new(),
            index: 0,
            kind: if audio { "audio" } else { "video" }.into(),
            codec: None,
            width: size.0,
            height: size.1,
            fps: args
                .named(&["r", "rate"])
                .and_then(|v| eval(v, &[]))
                .unwrap_or(25.),
            sample_rate: audio.then(|| {
                args.named(&["r", "sample_rate"])
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(44100)
            }),
            channels: audio.then_some(if name == "sine" { 1 } else { 2 }),
            duration,
            bitrate: None,
            cover: false,
        }
    }

    /// The stream in an output's FFprobe metadata, at this position.
    pub(super) fn to_json(&self, index: usize, keep_tags: bool) -> Value {
        let mut json = self.json.clone();
        json.insert("index".into(), json!(index));
        json.insert("codec_type".into(), json!(self.kind));
        match &self.codec {
            Some(codec) => json.insert("codec_name".into(), json!(codec)),
            None => json.remove("codec_name"),
        };
        if self.kind == "video" {
            json.insert("width".into(), json!(self.width.round() as u64));
            json.insert("height".into(), json!(self.height.round() as u64));
            json.insert("avg_frame_rate".into(), json!(rate(self.fps)));
            json.insert("r_frame_rate".into(), json!(rate(self.fps)));
            json.entry("sample_aspect_ratio").or_insert(json!("1:1"));
        }
        if self.kind == "audio" {
            let channels = self.channels.unwrap_or(2);
            json.insert(
                "sample_rate".into(),
                json!(self.sample_rate.unwrap_or(48000).to_string()),
            );
            json.insert("channels".into(), json!(channels));
            json.insert("channel_layout".into(), json!(layout(channels as u32)));
        }
        json.insert("start_time".into(), json!("0.000000"));
        if self.duration.is_finite() {
            json.insert("duration".into(), json!(format!("{:.6}", self.duration)));
        } else {
            json.remove("duration");
        }
        if let Some(bitrate) = self.bitrate {
            json.insert("bit_rate".into(), json!(bitrate.to_string()));
        }
        json.entry("disposition")
            .or_insert(json!({"default": 1, "forced": 0, "attached_pic": 0}));
        if !keep_tags {
            json.insert("tags".into(), json!({}));
        }
        Value::Object(json)
    }

    /// Seconds of one packet: a frame of video, or 1024 samples of audio.
    pub(super) fn packet_duration(&self) -> f64 {
        match self.kind.as_str() {
            "audio" => 1024. / self.sample_rate.unwrap_or(48000).max(1) as f64,
            _ => 1. / if self.fps > 0. { self.fps } else { 25. },
        }
    }

    /// Cuts the stream to the `-ss`, `-t` and `-to` options of an input or output.
    pub(super) fn clip(mut self, options: &[(String, String)]) -> Self {
        let start = value(options, "ss").and_then(seconds).unwrap_or(0.);
        let mut duration = (self.duration - start).max(0.);
        if let Some(end) = value(options, "to").and_then(seconds) {
            duration = duration.min((end - start).max(0.));
        }
        if let Some(length) = value(options, "t").and_then(seconds) {
            duration = duration.min(length);
        }
        self.duration = duration;
        self
    }

    fn letter(&self) -> &str {
        &self.kind[..1]
    }

    /// Whether a stream specifier type such as `v`, `V` or `a` selects this stream.
    pub(super) fn is(&self, kind: &str) -> bool {
        match kind {
            "V" => self.kind == "video" && !self.cover,
            "v" | "a" | "s" | "d" | "t" => self.letter() == kind,
            _ => false,
        }
    }
}

/// The indexes of the streams in this FFprobe metadata that `-select_streams` selects.
pub(super) fn selected(metadata: &Value, spec: &str) -> Vec<usize> {
    select(&[Stream::read(metadata, &[])], &format!("0:{spec}"))
        .into_iter()
        .map(|stream| stream.index)
        .collect()
}

/// The streams of these inputs that a stream specifier such as `0:V:0` selects.
fn select(inputs: &[Vec<Stream>], map: &str) -> Vec<Stream> {
    let map = map.trim_end_matches('?').trim_end_matches(':');
    let (input, spec) = map.split_once(':').unwrap_or((map, ""));
    let Some(streams) = input.parse::<usize>().ok().and_then(|i| inputs.get(i)) else {
        return vec![];
    };
    if spec.is_empty() {
        return streams.clone();
    }
    let (kind, nth) = spec.split_once(':').unwrap_or((spec, ""));
    if let Ok(index) = kind.parse::<usize>() {
        return streams
            .iter()
            .filter(|s| s.index == index)
            .cloned()
            .collect();
    }
    let matching = streams.iter().filter(|s| s.is(kind));
    match nth.parse::<usize>() {
        Ok(n) => matching.skip(n).take(1).cloned().collect(),
        Err(_) => matching.cloned().collect(),
    }
}

/// The labeled outputs of a `-filter_complex` graph, in the order the graph defines them.
pub(super) fn graph(text: Option<&str>, inputs: &[Vec<Stream>]) -> Vec<(String, Stream)> {
    let mut labels: Vec<(String, Stream)> = Vec::new();
    for chain in split(text.unwrap_or_default(), ';') {
        let mut rest = chain.trim();
        let mut sources = Vec::new();
        while let Some((label, after)) = rest.strip_prefix('[').and_then(|r| r.split_once(']')) {
            sources.push(label.to_owned());
            rest = after;
        }
        let mut sinks = Vec::new();
        while let Some(before) = rest.strip_suffix(']')
            && let Some((before, label)) = before.rsplit_once('[')
        {
            sinks.insert(0, label.to_owned());
            rest = before;
        }
        let mut streams = Vec::new();
        for label in &sources {
            if let Some(position) = labels.iter().position(|(name, _)| name == label) {
                streams.push(labels.remove(position).1);
            } else {
                streams.extend(select(inputs, label).into_iter().take(1));
            }
        }
        if streams.is_empty() {
            streams.extend(inputs.first().and_then(|input| input.first()).cloned());
        }
        for filter in split(rest, ',') {
            streams = combine(streams, filter);
        }
        for (position, sink) in sinks.into_iter().enumerate() {
            if let Some(stream) = streams.get(position).or(streams.last()) {
                labels.push((sink, stream.clone()));
            }
        }
    }
    labels
}

/// The streams a filter outputs from the streams it takes, such as one video from `hstack`.
fn combine(streams: Vec<Stream>, filter: &str) -> Vec<Stream> {
    let (name, args) = filter.split_once('=').unwrap_or((filter, ""));
    let name = name.trim().split('@').next().unwrap_or_default();
    let args = Args::parse(args);
    let Some(first) = streams.first().cloned() else {
        return streams;
    };
    let count = |key: &str, default: usize| {
        args.named(&[key])
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    };
    let longest = streams.iter().map(|s| s.duration).fold(0., f64::max);
    match name {
        "concat" => {
            let (videos, audios) = (count("v", 1), count("a", 0));
            let per = (videos + audios).max(1);
            (0..per)
                .filter_map(|track| {
                    let parts = streams.iter().skip(track).step_by(per);
                    let total = parts.clone().map(|s| s.duration).sum();
                    let mut stream = parts.clone().next()?.clone();
                    stream.duration = total;
                    Some(stream)
                })
                .collect()
        }
        "amix" | "amerge" | "join" => {
            let mut mixed = first;
            mixed.duration = match args.named(&["duration"]) {
                Some("first") => mixed.duration,
                Some("shortest") => streams
                    .iter()
                    .map(|s| s.duration)
                    .fold(f64::INFINITY, f64::min),
                _ => longest,
            };
            vec![mixed]
        }
        "hstack" | "vstack" | "xstack" => {
            let mut stacked = first;
            if name == "vstack" {
                stacked.height = streams.iter().map(|s| s.height).sum();
            } else {
                stacked.width = streams.iter().map(|s| s.width).sum();
            }
            stacked.duration = longest;
            vec![stacked]
        }
        "xfade" | "acrossfade" => {
            let mut faded = first.clone();
            let next = streams.get(1).map_or(0., |s| s.duration);
            let overlap = args
                .named(&["duration", "d"])
                .and_then(|v| eval(v, &[]))
                .unwrap_or(1.);
            faded.duration = match args.named(&["offset"]).and_then(|v| eval(v, &[])) {
                Some(offset) => offset + next,
                None => first.duration + next - overlap,
            };
            vec![faded]
        }
        "split" | "asplit" => vec![first; args.first().and_then(|v| v.parse().ok()).unwrap_or(2)],
        _ => vec![apply(first, name, &args)],
    }
}

/// The stream after a filter chain such as `scale=w=640:h=-2,fps=30`.
fn chain(mut stream: Stream, filters: &str) -> Stream {
    for filter in split(filters, ',') {
        let (name, args) = filter.split_once('=').unwrap_or((filter, ""));
        let name = name.trim().split('@').next().unwrap_or_default();
        stream = apply(stream, name, &Args::parse(args));
    }
    stream
}

/// The stream after one filter. Filters that don't change its size, rate or length leave it as is.
fn apply(mut stream: Stream, name: &str, args: &Args) -> Stream {
    let (iw, ih) = (stream.width, stream.height);
    let vars = [
        ("iw", iw),
        ("ih", ih),
        ("in_w", iw),
        ("in_h", ih),
        ("sar", 1.),
        ("a", iw / ih.max(1.)),
        ("dar", iw / ih.max(1.)),
    ];
    let expression = |keys: &[&str], position: usize| {
        args.named(keys)
            .or_else(|| args.positional(position))
            .and_then(|v| eval(v, &vars))
    };
    match name {
        "scale" => scale(&mut stream, args, &vars),
        "crop" => {
            stream.width = expression(&["w", "out_w"], 0).unwrap_or(iw).min(iw);
            stream.height = expression(&["h", "out_h"], 1).unwrap_or(ih).min(ih);
        }
        "pad" => {
            stream.width = expression(&["w", "width"], 0).unwrap_or(iw).max(iw);
            stream.height = expression(&["h", "height"], 1).unwrap_or(ih).max(ih);
        }
        "transpose" => (stream.width, stream.height) = (ih, iw),
        "fps" | "framerate" => {
            if let Some(fps) = args
                .named(&["fps"])
                .or_else(|| args.positional(0))
                .and_then(|v| eval(v, &[("ntsc", 30000. / 1001.), ("pal", 25.), ("film", 24.)]))
            {
                stream.fps = fps;
            }
        }
        "tile" => {
            let (columns, rows) = args
                .named(&["layout"])
                .or_else(|| args.positional(0))
                .and_then(|v| v.split_once('x'))
                .and_then(|(c, r)| Some((c.parse::<f64>().ok()?, r.parse::<f64>().ok()?)))
                .unwrap_or((6., 5.));
            let margin = expression(&["margin"], usize::MAX).unwrap_or(0.);
            let padding = expression(&["padding"], usize::MAX).unwrap_or(0.);
            stream.width = columns * iw + 2. * margin + (columns - 1.) * padding;
            stream.height = rows * ih + 2. * margin + (rows - 1.) * padding;
            stream.fps /= expression(&["nb_frames"], usize::MAX)
                .unwrap_or(columns * rows)
                .max(1.);
        }
        "trim" | "atrim" => {
            let start = expression(&["start"], 0).unwrap_or(0.);
            let mut duration = (stream.duration - start).max(0.);
            if let Some(end) = expression(&["end"], 1) {
                duration = duration.min((end - start).max(0.));
            }
            if let Some(length) = expression(&["duration", "dur"], usize::MAX) {
                duration = duration.min(length);
            }
            stream.duration = duration;
        }
        "atempo" => {
            if let Some(tempo) = expression(&["tempo"], 0).filter(|t| *t > 0.) {
                stream.duration /= tempo;
            }
        }
        "setpts" => {
            let expr = args
                .named(&["expr"])
                .or_else(|| args.positional(0))
                .unwrap_or_default();
            let expr = expr.replace(' ', "");
            if let Some(factor) = expr
                .strip_prefix("PTS/")
                .and_then(|v| v.parse::<f64>().ok())
            {
                stream.duration /= factor;
            } else if let Some(factor) = expr
                .strip_suffix("*PTS")
                .or_else(|| expr.strip_prefix("PTS*"))
                .and_then(|v| v.parse::<f64>().ok())
            {
                stream.duration *= factor;
            }
        }
        "aresample" => {
            if let Some(rate) = args.positional(0).and_then(|v| v.parse().ok()) {
                stream.sample_rate = Some(rate);
            }
        }
        "aformat" => {
            if let Some(rate) = args
                .named(&["sample_rates", "r"])
                .and_then(|v| v.split('|').next()?.parse().ok())
            {
                stream.sample_rate = Some(rate);
            }
            if let Some(channels) = args
                .named(&["channel_layouts", "cl"])
                .and_then(|v| channels(v.split('|').next()?))
            {
                stream.channels = Some(channels);
            }
        }
        "apad"
            if args
                .named(&["pad_dur", "whole_dur", "pad_len", "whole_len"])
                .is_none() =>
        {
            stream.duration = f64::INFINITY;
        }
        "loop" | "aloop" if args.named(&["loop"]).or_else(|| args.positional(0)) == Some("-1") => {
            stream.duration = f64::INFINITY;
        }
        "showwavespic" | "showspectrumpic" => {
            let (width, height) = args
                .named(&["s", "size"])
                .and_then(|v| v.split_once('x'))
                .and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)))
                .unwrap_or((600., 240.));
            stream = Stream {
                kind: "video".into(),
                codec: None,
                width,
                height,
                fps: 25.,
                duration: 1. / 25.,
                sample_rate: None,
                channels: None,
                ..stream
            };
        }
        "palettegen" => {
            (stream.width, stream.height) = (16., 16.);
            stream.duration = 1. / stream.fps;
        }
        _ => (),
    }
    stream
}

/// Applies `scale`, including the `-1` and `-2` sizes that keep the aspect ratio.
fn scale(stream: &mut Stream, args: &Args, vars: &[(&str, f64)]) {
    let (iw, ih) = (stream.width, stream.height);
    let size = args.named(&["s", "size"]).and_then(|v| v.split_once('x'));
    let w = size
        .map(|(w, _)| w)
        .or_else(|| args.named(&["w", "width"]))
        .or_else(|| args.positional(0));
    let h = size
        .map(|(_, h)| h)
        .or_else(|| args.named(&["h", "height"]))
        .or_else(|| args.positional(1));
    let mut width = w.and_then(|w| eval(w, vars)).unwrap_or(iw);
    let mut vars = vars.to_vec();
    vars.extend([("ow", width), ("out_w", width)]);
    let mut height = h.and_then(|h| eval(h, &vars)).unwrap_or(ih);
    if width == 0. {
        width = iw;
    }
    if height == 0. {
        height = ih;
    }
    let keep =
        |other: f64, ratio: f64, divisor: f64| (other * ratio / divisor).round().max(1.) * divisor;
    match (width < 0., height < 0.) {
        (true, true) => (width, height) = (iw, ih),
        (true, false) => width = keep(height, iw / ih, -width),
        (false, true) => height = keep(width, ih / iw, -height),
        (false, false) => (),
    }
    let mode = args.named(&["force_original_aspect_ratio"]);
    if let Some(mode @ ("decrease" | "increase" | "1" | "2")) = mode {
        let fit = (width / iw, height / ih);
        let factor = if matches!(mode, "decrease" | "1") {
            fit.0.min(fit.1)
        } else {
            fit.0.max(fit.1)
        };
        (width, height) = (iw * factor, ih * factor);
        let divisor = args
            .named(&["force_divisible_by"])
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(1.);
        let round = |v: f64| match mode {
            "decrease" | "1" => (v / divisor).floor() * divisor,
            _ => (v / divisor).ceil() * divisor,
        };
        (width, height) = (round(width), round(height));
    }
    stream.width = width.round().max(1.);
    stream.height = height.round().max(1.);
}

/// The streams an output gets: those its maps select, encoded and filtered as its options say.
pub(super) fn output(
    endpoint: &Endpoint,
    extension: &str,
    inputs: &[Vec<Stream>],
    labels: &[(String, Stream)],
) -> Vec<Stream> {
    let mut selected = Vec::new();
    for map in endpoint.options.iter().filter(|(key, _)| key == "map") {
        let map = map.1.as_str();
        match map.strip_prefix('[').and_then(|m| m.strip_suffix(']')) {
            Some(label) => selected.extend(
                labels
                    .iter()
                    .find(|(name, _)| name == label)
                    .map(|(_, stream)| stream.clone()),
            ),
            None => selected.extend(select(inputs, map)),
        }
    }
    if !endpoint.has("map") {
        selected = match labels.last() {
            Some((_, stream)) => vec![stream.clone()],
            None => ["V", "a"]
                .iter()
                .filter_map(|kind| inputs.iter().flatten().find(|s| s.is(kind)).cloned())
                .collect(),
        };
    }
    let mut tracks = HashMap::new();
    let mut streams = Vec::new();
    for stream in selected {
        if endpoint.has(&format!("{}n", stream.letter())) {
            continue;
        }
        let track = tracks.entry(stream.kind.clone()).or_insert(0);
        streams.push(encode(
            stream,
            &endpoint.options,
            *track,
            streams.len(),
            extension,
        ));
        *track += 1;
    }
    let finite = streams.iter().map(|s| s.duration).filter(|d| d.is_finite());
    let length = if endpoint.has("shortest") {
        finite.fold(f64::INFINITY, f64::min)
    } else {
        finite.fold(f64::NEG_INFINITY, f64::max)
    };
    let length = if length.is_finite() { length } else { 10. };
    for stream in &mut streams {
        stream.duration = stream.duration.min(length);
    }
    streams
}

/// Applies the encoder, filters and format options of an output to one of its streams.
fn encode(
    mut stream: Stream,
    options: &[(String, String)],
    track: usize,
    position: usize,
    extension: &str,
) -> Stream {
    let option = |name| option(options, name, &stream, track, position);
    let encoder = option("c").map(str::to_owned);
    let filters = option("filter").map(str::to_owned);
    let size = option("s").and_then(|v| v.split_once('x'));
    let size = size.and_then(|(w, h)| Some((w.parse::<f64>().ok()?, h.parse::<f64>().ok()?)));
    let fps = option("r").and_then(|v| eval(v, &[]));
    let sample_rate = option("ar").and_then(|v| v.parse().ok());
    let channel_count = option("ac").and_then(|v| v.parse().ok()).or_else(|| {
        option("ch_layout")
            .or_else(|| option("channel_layout"))
            .and_then(channels)
    });
    let bitrate = option("b").and_then(bitrate);
    let frames = option("frames").and_then(|v| v.parse::<f64>().ok());
    stream.codec = match encoder.as_deref() {
        Some("copy") => stream.codec,
        Some(encoder) => Some(codec(encoder).into()),
        None => default_codec(extension, &stream.kind)
            .map(str::to_owned)
            .or(stream.codec),
    };
    if encoder.as_deref() != Some("copy")
        && let Some(filters) = filters
    {
        stream = chain(stream, &filters);
    }
    if let Some((width, height)) = size.filter(|_| stream.kind == "video") {
        (stream.width, stream.height) = (width, height);
    }
    if let Some(fps) = fps.filter(|_| stream.kind == "video") {
        stream.fps = fps;
    }
    if stream.kind == "audio" {
        stream.sample_rate = sample_rate.or(stream.sample_rate);
        stream.channels = channel_count.or(stream.channels);
    }
    stream.bitrate = bitrate.or(stream.bitrate);
    if let Some(frames) = frames.filter(|_| stream.kind == "video" && stream.fps > 0.) {
        stream.duration = stream.duration.min(frames / stream.fps);
    }
    stream.clip(options)
}

/// The value of a per-stream option, such as `-c:v`, `-filter:a` or `-b:1`, for this stream.
fn option<'a>(
    options: &'a [(String, String)],
    name: &str,
    stream: &Stream,
    track: usize,
    position: usize,
) -> Option<&'a str> {
    let mut found = None;
    for (key, value) in options {
        let key = match key.as_str() {
            "vf" => "filter:v",
            "af" => "filter:a",
            "vcodec" => "c:v",
            "acodec" => "c:a",
            "scodec" => "c:s",
            "vframes" => "frames:v",
            "aspect" => continue,
            other => other,
        };
        let (base, spec) = key.split_once(':').unwrap_or((key, ""));
        if base != name && !(name == "c" && base == "codec") {
            continue;
        }
        let (kind, nth) = spec.split_once(':').unwrap_or((spec, ""));
        let matches = match kind.parse::<usize>() {
            Ok(index) => index == position,
            Err(_) => {
                kind.is_empty() || (stream.is(kind) && (nth.is_empty() || nth.parse() == Ok(track)))
            }
        };
        if matches {
            found = Some(value.as_str());
        }
    }
    found
}

/// The codec an encoder produces, such as `h264` for `libx264`.
fn codec(encoder: &str) -> &str {
    match encoder {
        "libx264" | "h264_nvenc" | "h264_qsv" | "h264_vaapi" | "h264_videotoolbox" => "h264",
        "libx265" | "hevc_nvenc" | "hevc_qsv" | "hevc_vaapi" | "hevc_videotoolbox" => "hevc",
        "libvpx" => "vp8",
        "libvpx-vp9" => "vp9",
        "libsvtav1" | "libaom-av1" | "librav1e" | "av1_nvenc" => "av1",
        "libmp3lame" => "mp3",
        "libopus" => "opus",
        "libvorbis" => "vorbis",
        "libfdk_aac" => "aac",
        "prores_ks" => "prores",
        other => other,
    }
}

/// The codec a container gets for a stream when the command names no encoder.
fn default_codec(extension: &str, kind: &str) -> Option<&'static str> {
    let (video, audio) = match extension {
        "mp4" | "mov" | "m4v" | "ts" | "m3u8" | "mpd" => (Some("h264"), Some("aac")),
        "m4a" | "aac" => (None, Some("aac")),
        "mkv" => (Some("h264"), Some("vorbis")),
        "webm" => (Some("vp9"), Some("opus")),
        "mp3" => (None, Some("mp3")),
        "wav" => (None, Some("pcm_s16le")),
        "flac" => (None, Some("flac")),
        "ogg" => (Some("theora"), Some("vorbis")),
        "opus" => (None, Some("opus")),
        "gif" => (Some("gif"), None),
        "png" => (Some("png"), None),
        "jpg" | "jpeg" => (Some("mjpeg"), None),
        "avi" => (Some("mpeg4"), Some("mp3")),
        _ => (None, None),
    };
    match kind {
        "video" => video,
        "audio" => audio,
        _ => None,
    }
}

/// The number of channels of a channel layout such as `stereo` or `5.1`.
fn channels(layout: &str) -> Option<u64> {
    match layout {
        "mono" => Some(1),
        "stereo" => Some(2),
        "5.1" | "5.1(side)" => Some(6),
        "7.1" => Some(8),
        other => other.trim_end_matches('c').parse().ok(),
    }
}

/// Bits per second of an FFmpeg bitrate such as `2500k` or `5M`.
fn bitrate(value: &str) -> Option<u64> {
    let (digits, multiplier) = match value.chars().last()? {
        'k' | 'K' => (&value[..value.len() - 1], 1e3),
        'm' | 'M' => (&value[..value.len() - 1], 1e6),
        _ => (value, 1.),
    };
    Some((digits.parse::<f64>().ok()? * multiplier).round() as u64)
}

/// Seconds of an FFmpeg time such as `90`, `1.5` or `00:01:30.5`.
fn seconds(value: &str) -> Option<f64> {
    value.split(':').try_fold(0., |total, part| {
        Some(total * 60. + part.parse::<f64>().ok()?)
    })
}

fn number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|v: &f64| v.is_finite())
}

fn fraction(value: &Value) -> Option<f64> {
    let (numerator, denominator) = value.as_str()?.split_once('/')?;
    let denominator = denominator.parse::<f64>().ok().filter(|d| *d != 0.)?;
    Some(numerator.parse::<f64>().ok()? / denominator)
}

/// Splits on a separator outside quotes, brackets and parentheses.
fn split(text: &str, separator: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let (mut depth, mut quoted, mut start) = (0, false, 0);
    let mut chars = text.char_indices();
    while let Some((at, c)) = chars.next() {
        match c {
            '\\' => {
                chars.next();
            }
            '\'' => quoted = !quoted,
            '(' | '[' if !quoted => depth += 1,
            ')' | ']' if !quoted => depth -= 1,
            c if c == separator && !quoted && depth == 0 => {
                parts.push(&text[start..at]);
                start = at + c.len_utf8();
            }
            _ => (),
        }
    }
    parts.push(&text[start..]);
    parts
        .into_iter()
        .filter(|part| !part.trim().is_empty())
        .collect()
}

/// The arguments of a filter, such as `w=640:h=-2` or `640:-2`.
struct Args<'a> {
    positional: Vec<&'a str>,
    named: Vec<(&'a str, &'a str)>,
}

impl<'a> Args<'a> {
    fn parse(text: &'a str) -> Self {
        let mut args = Self {
            positional: vec![],
            named: vec![],
        };
        for part in split(text, ':') {
            match part.split_once('=') {
                Some((key, value))
                    if key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') =>
                {
                    args.named.push((key, value));
                }
                _ => args.positional.push(part),
            }
        }
        args
    }

    fn named(&self, keys: &[&str]) -> Option<&'a str> {
        self.named
            .iter()
            .rev()
            .find(|(key, _)| keys.contains(key))
            .map(|(_, value)| *value)
    }

    fn positional(&self, position: usize) -> Option<&'a str> {
        self.positional.get(position).copied()
    }

    fn first(&self) -> Option<&'a str> {
        self.positional(0)
    }
}

/// Evaluates an FFmpeg expression such as `min(iw*sar,1280)` with these variables.
fn eval(text: &str, vars: &[(&str, f64)]) -> Option<f64> {
    let text = text.trim().trim_matches('\'');
    let mut parser = Parser {
        text: text.as_bytes(),
        at: 0,
        vars,
    };
    let value = parser.sum()?;
    (parser.at == parser.text.len()).then_some(value)
}

struct Parser<'a> {
    text: &'a [u8],
    at: usize,
    vars: &'a [(&'a str, f64)],
}

impl Parser<'_> {
    fn peek(&mut self) -> Option<u8> {
        while self.text.get(self.at) == Some(&b' ') {
            self.at += 1;
        }
        self.text.get(self.at).copied()
    }

    fn sum(&mut self) -> Option<f64> {
        let mut value = self.product()?;
        while let Some(op @ (b'+' | b'-')) = self.peek() {
            self.at += 1;
            let rhs = self.product()?;
            value = if op == b'+' { value + rhs } else { value - rhs };
        }
        Some(value)
    }

    fn product(&mut self) -> Option<f64> {
        let mut value = self.factor()?;
        while let Some(op @ (b'*' | b'/')) = self.peek() {
            self.at += 1;
            let rhs = self.factor()?;
            value = if op == b'*' { value * rhs } else { value / rhs };
        }
        Some(value)
    }

    fn factor(&mut self) -> Option<f64> {
        match self.peek()? {
            b'-' => {
                self.at += 1;
                Some(-self.factor()?)
            }
            b'+' => {
                self.at += 1;
                self.factor()
            }
            b'(' => {
                self.at += 1;
                let value = self.sum()?;
                (self.peek()? == b')').then(|| self.at += 1)?;
                Some(value)
            }
            c if c.is_ascii_digit() || c == b'.' => {
                let start = self.at;
                while self
                    .text
                    .get(self.at)
                    .is_some_and(|c| c.is_ascii_digit() || *c == b'.')
                {
                    self.at += 1;
                }
                std::str::from_utf8(&self.text[start..self.at])
                    .ok()?
                    .parse()
                    .ok()
            }
            c if c.is_ascii_alphabetic() => {
                let start = self.at;
                while self
                    .text
                    .get(self.at)
                    .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
                {
                    self.at += 1;
                }
                let name = std::str::from_utf8(&self.text[start..self.at]).ok()?;
                if self.peek() == Some(b'(') {
                    self.at += 1;
                    let mut args = vec![self.sum()?];
                    while self.peek()? == b',' {
                        self.at += 1;
                        args.push(self.sum()?);
                    }
                    (self.peek()? == b')').then(|| self.at += 1)?;
                    return match (name, args.as_slice()) {
                        ("min", [a, b]) => Some(a.min(*b)),
                        ("max", [a, b]) => Some(a.max(*b)),
                        ("trunc", [a]) => Some(a.trunc()),
                        ("floor", [a]) => Some(a.floor()),
                        ("ceil", [a]) => Some(a.ceil()),
                        ("round", [a]) => Some(a.round()),
                        ("abs", [a]) => Some(a.abs()),
                        _ => None,
                    };
                }
                self.vars
                    .iter()
                    .find(|(var, _)| *var == name)
                    .map(|(_, value)| *value)
            }
            _ => None,
        }
    }
}

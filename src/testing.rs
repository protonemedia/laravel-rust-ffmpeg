//! Replaces FFmpeg and FFprobe with a fake in feature tests and records the exports the
//! application saves.
//!
//! [`Ffmpeg::fake`] answers every probe and encode of the application's engine without starting
//! a process. Inputs probe as the [`FakeMedia`] that describes them, and every output is written
//! as a placeholder that carries the metadata of its encoded streams, so validation, publication,
//! events and queued jobs run as they do in production.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ::laravel::str::Str as _;
use serde_json::{Map, Value, json};

use crate::laravel::{DiskExportResult, DiskPath, ExportPlan};
use crate::{Error, Ffmpeg, Result};

mod files;
mod process;
mod streams;

pub(crate) use process::Exit;

impl Ffmpeg {
    /// Replaces FFmpeg and FFprobe with a fake for the current application, so feature tests need
    /// no binaries and don't wait for encodes.
    ///
    /// Keep the returned handle alive while the test runs the code under test. Every input probes
    /// as a ten-second 1920x1080 H.264 video at 30 frames per second with stereo AAC audio, unless
    /// [`FfmpegFake::with`] describes it or its extension names an image or audio file. Dropping the
    /// handle lets the binaries run again, or makes an enclosing fake active again.
    ///
    /// # Panics
    ///
    /// Panics outside the application, or when the application can't build its [`Ffmpeg`] engine.
    pub async fn fake() -> FfmpegFake {
        let engine = ::laravel::resolve::<Ffmpeg>()
            .await
            .unwrap_or_else(|error| {
                panic!("`Ffmpeg::fake()` could not resolve the engine: {error}")
            });
        let recording = Arc::new(Recording::default());
        lock(&engine.fake.fakes).push(recording.clone());
        FfmpegFake {
            hook: engine.fake.clone(),
            recording,
        }
    }

    /// Fails this engine's encoding passes the way `failure` describes.
    pub(crate) fn failing(mut self, failure: Failure) -> Self {
        self.fake.failure = Some(failure);
        self
    }
}

/// The fakes of one engine, most recent last. Every clone of the engine shares them.
#[derive(Clone, Default)]
pub(crate) struct Hook {
    fakes: Arc<Mutex<Vec<Arc<Recording>>>>,
    failure: Option<Failure>,
}

impl Hook {
    /// The fake that answers this engine's commands, if a test installed one.
    pub(crate) fn active(&self) -> Option<Arc<Recording>> {
        lock(&self.fakes).last().cloned()
    }
}

/// An active FFmpeg fake, with assertions about the exports the application saved.
///
/// The handle isn't `Clone`, because its lifetime decides when the fake is active.
#[must_use = "bind the FFmpeg fake to a name, as in `let ffmpeg = Ffmpeg::fake().await;`, because dropping it lets FFmpeg run again"]
pub struct FfmpegFake {
    hook: Hook,
    recording: Arc<Recording>,
}

impl fmt::Debug for FfmpegFake {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FfmpegFake")
            .field("saved", &self.recording.state().saved.len())
            .finish_non_exhaustive()
    }
}

impl Drop for FfmpegFake {
    fn drop(&mut self) {
        lock(&self.hook.fakes).retain(|recording| !Arc::ptr_eq(recording, &self.recording));
    }
}

impl FfmpegFake {
    /// Describes the inputs whose disk path matches `pattern`, in which `*` stands for any
    /// characters. A pattern also matches a URL the application opens directly. The first
    /// matching pattern wins.
    pub fn with(self, pattern: &str, media: FakeMedia) -> Self {
        self.recording
            .state()
            .inputs
            .push((pattern.to_owned(), media));
        self
    }

    /// Fails every input that no pattern describes, instead of probing it as the default video.
    /// Placeholders the fake wrote and real PNG and JPEG images still describe themselves.
    pub fn prevent_stray_media(self) -> Self {
        self.recording.state().prevent_stray_media = true;
        self
    }

    /// Fails the encoding of every export saved to a path that matches `pattern`. The inputs
    /// still probe successfully, so other exports of the same input still save.
    pub fn fail_saving(self, pattern: &str, kind: FailureKind) -> Self {
        self.fail(pattern, kind, None)
    }

    /// Fails the first `times` encodings of exports saved to a path that matches `pattern`, such
    /// as to test a job that is retried.
    ///
    /// # Panics
    ///
    /// Panics when `times` is zero.
    pub fn fail_saving_times(self, pattern: &str, kind: FailureKind, times: usize) -> Self {
        assert!(
            times > 0,
            "The number of failing attempts must be at least one"
        );
        self.fail(pattern, kind, Some(times))
    }

    fn fail(self, pattern: &str, kind: FailureKind, remaining: Option<usize>) -> Self {
        self.recording.state().failures.push(SavingFailure {
            pattern: pattern.to_owned(),
            failure: Failure::new(FailurePhase::Encoding, kind),
            remaining,
        });
        self
    }

    /// Lists more names in a capability category of the fake build, such as a hardware encoder.
    /// The categories are `encoders`, `muxers`, `filters`, `bitstream_filters`,
    /// `hardware_accelerators`, `input_protocols` and `output_protocols`. The fake encodes with
    /// any encoder, listed or not.
    ///
    /// # Panics
    ///
    /// Panics on an unknown category.
    pub fn with_capabilities(self, category: &str, names: &[&str]) -> Self {
        assert!(
            process::CAPABILITIES.contains(&category),
            "The capability category [{category}] must be one of: {}",
            process::CAPABILITIES.join(", ")
        );
        self.recording
            .state()
            .capabilities
            .entry(category.to_owned())
            .or_default()
            .extend(names.iter().map(|name| (*name).to_owned()));
        self
    }

    /// The exports the application saved, in order.
    pub fn saved(&self) -> Vec<SavedExport> {
        self.recording.state().saved.clone()
    }

    /// Asserts that an export was saved to a path that matches `pattern`, or published a file
    /// that matches it, such as an HLS segment.
    ///
    /// # Panics
    ///
    /// Panics when no saved export matches.
    #[track_caller]
    pub fn assert_saved(&self, pattern: &str) {
        let saved = self.saved();
        assert!(
            saved.iter().any(|export| export.matches(pattern)),
            "The expected export [{pattern}] was not saved.{}",
            listing(&saved)
        );
    }

    /// Asserts that an export for which `check` returns `true` was saved.
    ///
    /// # Panics
    ///
    /// Panics when no saved export passes the check.
    #[track_caller]
    pub fn assert_saved_where(&self, check: impl Fn(&SavedExport) -> bool) {
        let saved = self.saved();
        assert!(
            saved.iter().any(check),
            "The expected export was not saved.{}",
            listing(&saved)
        );
    }

    /// Asserts that exports matching `pattern` were saved exactly `times` times.
    ///
    /// # Panics
    ///
    /// Panics when the number of matching exports differs.
    #[track_caller]
    pub fn assert_saved_times(&self, pattern: &str, times: usize) {
        let count = self
            .saved()
            .iter()
            .filter(|export| export.matches(pattern))
            .count();
        assert_eq!(
            count, times,
            "The expected export [{pattern}] was saved {count} times instead of {times} times."
        );
    }

    /// Asserts that no export matching `pattern` was saved.
    ///
    /// # Panics
    ///
    /// Panics when an export matches.
    #[track_caller]
    pub fn assert_not_saved(&self, pattern: &str) {
        let saved = self.saved();
        assert!(
            !saved.iter().any(|export| export.matches(pattern)),
            "The unexpected export [{pattern}] was saved.{}",
            listing(&saved)
        );
    }

    /// Asserts that no export was saved.
    ///
    /// # Panics
    ///
    /// Panics when an export was saved.
    #[track_caller]
    pub fn assert_nothing_saved(&self) {
        let saved = self.saved();
        assert!(
            saved.is_empty(),
            "Exports were saved unexpectedly.{}",
            listing(&saved)
        );
    }
}

fn listing(saved: &[SavedExport]) -> String {
    if saved.is_empty() {
        return " Saved: none.".into();
    }
    let paths = saved
        .iter()
        .map(|export| format!("[{}]", export.output.path))
        .collect::<Vec<_>>();
    format!(" Saved: {}.", paths.join(", "))
}

/// An export the application saved while the fake was active.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct SavedExport {
    /// The plan of the export, or `None` for a composition, a parallel HLS export or a custom
    /// render through [`MediaService::execute`](crate::laravel::MediaService::execute).
    pub plan: Option<ExportPlan>,
    /// The disk inputs the export read: its input, then the extra inputs of a transform or the
    /// other files of a composition. A parallel HLS export records none, because its parts
    /// read them.
    pub inputs: Vec<DiskPath>,
    /// The destination the application saved to, such as the encoded file or master playlist.
    pub output: DiskPath,
    /// The receipt the application received, with every published file.
    pub result: DiskExportResult,
}

impl SavedExport {
    /// Whether the destination or a published file matches `pattern`, in which `*` stands for
    /// any characters.
    pub fn matches(&self, pattern: &str) -> bool {
        self.output.path.resembles(pattern)
            || self
                .result
                .files
                .iter()
                .any(|file| file.path.resembles(pattern))
    }
}

/// The step in which a fake failure stops FFmpeg or FFprobe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FailurePhase {
    /// FFprobe fails to read the input, like a corrupt upload.
    Probing,
    /// An FFmpeg measurement pass fails, such as the first pass of loudness normalization.
    Analysis,
    /// FFmpeg fails to encode, after the input probed successfully.
    Encoding,
}

impl FailurePhase {
    fn name(self) -> &'static str {
        match self {
            Self::Probing => "probing",
            Self::Analysis => "analysis",
            Self::Encoding => "encoding",
        }
    }
}

/// How a fake failure ends FFmpeg or FFprobe, and the error the application receives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FailureKind {
    /// The process exits with status 1, which returns [`Error::Process`].
    Exit,
    /// The process runs past its time limit, which returns [`Error::Timeout`].
    Timeout,
    /// Signal 9 kills the process, which returns [`Error::Interrupted`].
    Signal,
}

/// The failure a fake input or export raises.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Failure {
    phase: FailurePhase,
    kind: FailureKind,
    diagnostics: String,
}

impl Failure {
    fn new(phase: FailurePhase, kind: FailureKind) -> Self {
        let diagnostics = match (phase, kind) {
            (FailurePhase::Probing, FailureKind::Exit) => {
                "[input]: Invalid data found when processing input".into()
            }
            _ => String::new(),
        };
        Self {
            phase,
            kind,
            diagnostics,
        }
    }

    /// The same failure in the JSON of a placeholder, which the PHP package reads as well.
    fn to_json(&self) -> Value {
        let category = match self.kind {
            FailureKind::Exit if self.phase == FailurePhase::Probing => "input",
            FailureKind::Exit => "exit",
            FailureKind::Timeout => "timeout",
            FailureKind::Signal => "signal",
        };
        json!({"phase": self.phase.name(), "category": category, "diagnostics": self.diagnostics})
    }

    fn from_json(value: &Value) -> Option<Self> {
        let phase = match value["phase"].as_str()? {
            "probing" => FailurePhase::Probing,
            "analysis" => FailurePhase::Analysis,
            _ => FailurePhase::Encoding,
        };
        let kind = match value["category"].as_str()? {
            "timeout" => FailureKind::Timeout,
            "signal" => FailureKind::Signal,
            _ => FailureKind::Exit,
        };
        Some(Self {
            phase,
            kind,
            diagnostics: value["diagnostics"].as_str().unwrap_or_default().into(),
        })
    }
}

/// The FFprobe metadata the fake reports for an input, and the failure it raises, if any.
///
/// Start from [`FakeMedia::video`], [`FakeMedia::audio`], [`FakeMedia::image`],
/// [`FakeMedia::metadata`] or [`FakeMedia::failure`], and change it with the other methods:
///
/// ```
/// use laravel_ffmpeg::testing::FakeMedia;
///
/// let vertical = FakeMedia::video().size(1080, 1920).codec("hevc").without_audio();
/// let podcast = FakeMedia::audio().duration(3600.).channels(1);
/// ```
#[derive(Clone, Debug)]
pub struct FakeMedia {
    metadata: Value,
    failure: Option<Failure>,
}

impl FakeMedia {
    /// A ten-second 1920x1080 H.264 video at 30 frames per second with stereo AAC audio.
    #[must_use]
    pub fn video() -> Self {
        Self::document(
            vec![
                stream("video", json!({"codec_name": "h264", "duration": 10.})),
                stream("audio", json!({"duration": 10.})),
            ],
            Some(10.),
            "mp4",
        )
    }

    /// A ten-second stereo AAC audio file at 48 kHz.
    #[must_use]
    pub fn audio() -> Self {
        Self::document(
            vec![stream("audio", json!({"duration": 10.}))],
            Some(10.),
            "m4a",
        )
    }

    /// A still 1920x1080 PNG image.
    #[must_use]
    pub fn image() -> Self {
        Self::still(1920, 1080, false)
    }

    /// An input with this FFprobe JSON output, which needs a `format` object and a `streams` list.
    ///
    /// # Panics
    ///
    /// Panics when the output has no `format` object or no `streams` list.
    #[must_use]
    pub fn metadata(ffprobe: Value) -> Self {
        assert!(
            ffprobe["format"].is_object() && ffprobe["streams"].is_array(),
            "Fake metadata must have a format object and a list of streams"
        );
        let mut metadata = ffprobe;
        if metadata.get("chapters").is_none() {
            metadata["chapters"] = json!([]);
        }
        Self {
            metadata,
            failure: None,
        }
    }

    /// An input that FFprobe fails to read, like a corrupt upload. Exports of it fail with
    /// [`Error::Process`].
    #[must_use]
    pub fn failure() -> Self {
        Self::video().failing(FailurePhase::Probing, FailureKind::Exit)
    }

    /// Fails the input in `phase` the way `kind` describes, such as an encoding that a signal
    /// kills. An encoding failure probes successfully and fails the export.
    #[must_use]
    pub fn failing(mut self, phase: FailurePhase, kind: FailureKind) -> Self {
        self.failure = Some(Failure::new(phase, kind));
        self
    }

    /// Sets the duration of the container and of its audio and video streams, in seconds.
    #[must_use]
    pub fn duration(mut self, seconds: f64) -> Self {
        let text = format!("{seconds:.6}");
        self.metadata["format"]["duration"] = json!(text);
        for stream in self.streams_mut() {
            if stream.contains_key("duration") {
                stream.insert("duration".into(), json!(text));
            }
        }
        self
    }

    /// Sets the frame size of the video stream, in pixels.
    #[must_use]
    pub fn size(mut self, width: u32, height: u32) -> Self {
        if let Some(video) = self.first("video") {
            video.insert("width".into(), json!(width));
            video.insert("height".into(), json!(height));
        }
        self
    }

    /// Sets the frame rate of the video stream, in frames per second.
    #[must_use]
    pub fn frame_rate(mut self, fps: f64) -> Self {
        if let Some(video) = self.first("video") {
            video.insert("avg_frame_rate".into(), json!(rate(fps)));
            video.insert("r_frame_rate".into(), json!(rate(fps)));
        }
        self
    }

    /// Sets the codec of the first stream, such as `hevc` for a video or `mp3` for audio.
    #[must_use]
    pub fn codec(mut self, codec: &str) -> Self {
        if let Some(stream) = self.streams_mut().next() {
            stream.insert("codec_name".into(), json!(codec));
        }
        self
    }

    /// Removes the audio streams.
    #[must_use]
    pub fn without_audio(mut self) -> Self {
        if let Some(streams) = self.metadata["streams"].as_array_mut() {
            streams.retain(|stream| stream["codec_type"] != "audio");
            for (index, stream) in streams.iter_mut().enumerate() {
                stream["index"] = json!(index);
            }
            self.metadata["format"]["nb_streams"] = json!(streams.len());
        }
        self
    }

    /// Sets the number of channels of the audio streams, such as 1 for mono.
    #[must_use]
    pub fn channels(mut self, channels: u32) -> Self {
        for stream in self.streams_mut().filter(|s| s["codec_type"] == "audio") {
            stream.insert("channels".into(), json!(channels));
            stream.insert("channel_layout".into(), json!(layout(channels)));
        }
        self
    }

    /// Sets the sample rate of the audio streams, in hertz.
    #[must_use]
    pub fn sample_rate(mut self, hertz: u32) -> Self {
        for stream in self.streams_mut().filter(|s| s["codec_type"] == "audio") {
            stream.insert("sample_rate".into(), json!(hertz.to_string()));
        }
        self
    }

    /// The contents of a file that describes itself, to store on a disk the test reads. Every
    /// copy probes as this media without a pattern. An image is a real PNG or JPEG of its size.
    pub fn bytes(&self) -> Vec<u8> {
        let still = match self.metadata["format"]["format_name"].as_str() {
            Some("png_pipe") => Some(false),
            Some("jpeg_pipe") => Some(true),
            _ => None,
        };
        let video = &self.metadata["streams"][0];
        let size = video["width"].as_u64().zip(video["height"].as_u64());
        match (still, size, &self.failure) {
            (Some(jpeg), Some((width, height)), None) => {
                files::image(width as u32, height as u32, jpeg)
            }
            _ => files::placeholder(&self.metadata, self.failure.as_ref()),
        }
    }

    pub(crate) fn still(width: u32, height: u32, jpeg: bool) -> Self {
        let codec = if jpeg { "mjpeg" } else { "png" };
        let video = stream(
            "video",
            json!({"codec_name": codec, "width": width, "height": height, "avg_frame_rate": "0/0", "r_frame_rate": "25/1"}),
        );
        Self::document(vec![video], None, if jpeg { "jpg" } else { "png" })
    }

    /// Describes an input that nothing else describes from its extension.
    fn guess(path: &str) -> Self {
        let path = url::Url::parse(path)
            .map(|url| url.path().to_owned())
            .unwrap_or_else(|_| path.to_owned());
        let extension = Path::new(&path)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        match extension.as_str() {
            "png" => Self::image(),
            "jpg" | "jpeg" => Self::still(1920, 1080, true),
            "srt" | "vtt" | "ass" | "ssa" => {
                let codec = match extension.as_str() {
                    "srt" => "subrip",
                    "vtt" => "webvtt",
                    _ => "ass",
                };
                Self::document(
                    vec![stream("subtitle", json!({"codec_name": codec}))],
                    None,
                    &extension,
                )
            }
            "mp3" | "wav" | "m4a" | "aac" | "flac" | "ogg" | "oga" | "opus" => {
                let codec = match extension.as_str() {
                    "mp3" => "mp3",
                    "wav" => "pcm_s16le",
                    "flac" => "flac",
                    "ogg" | "oga" => "vorbis",
                    "opus" => "opus",
                    _ => "aac",
                };
                let audio = stream("audio", json!({"codec_name": codec, "duration": 10.}));
                Self::document(vec![audio], Some(10.), &extension)
            }
            _ => Self::video(),
        }
    }

    /// FFprobe output with these streams, duration and file extension.
    fn document(streams: Vec<Value>, duration: Option<f64>, extension: &str) -> Self {
        let streams = streams
            .into_iter()
            .enumerate()
            .map(|(index, mut stream)| {
                stream["index"] = json!(index);
                stream
            })
            .collect::<Vec<_>>();
        let mut format = json!({
            "filename": "",
            "nb_streams": streams.len(),
            "format_name": format_name(extension),
            "start_time": "0.000000",
            "probe_score": 100,
            "tags": {},
        });
        if let Some(duration) = duration {
            format["duration"] = json!(format!("{duration:.6}"));
        }
        Self {
            metadata: json!({"streams": streams, "chapters": [], "format": format}),
            failure: None,
        }
    }

    fn streams_mut(&mut self) -> impl Iterator<Item = &mut Map<String, Value>> {
        self.metadata["streams"]
            .as_array_mut()
            .into_iter()
            .flatten()
            .filter_map(Value::as_object_mut)
    }

    fn first(&mut self, kind: &str) -> Option<&mut Map<String, Value>> {
        self.streams_mut()
            .find(|stream| stream["codec_type"] == kind)
    }
}

/// An FFprobe stream of this type, with FFprobe's defaults for the attributes not given.
pub(crate) fn stream(kind: &str, attributes: Value) -> Value {
    let mut stream = match kind {
        "video" => json!({
            "codec_name": "h264", "width": 1920, "height": 1080, "sample_aspect_ratio": "1:1",
            "pix_fmt": "yuv420p", "avg_frame_rate": "30/1",
        }),
        "audio" => json!({
            "codec_name": "aac", "sample_fmt": "fltp", "sample_rate": "48000", "channels": 2,
            "channel_layout": "stereo",
        }),
        "subtitle" => json!({"codec_name": "webvtt"}),
        _ => json!({"codec_name": "bin_data"}),
    };
    stream["codec_type"] = json!(kind);
    for (key, value) in attributes.as_object().into_iter().flatten() {
        stream[key] = value.clone();
    }
    if kind == "video" && stream.get("r_frame_rate").is_none() {
        stream["r_frame_rate"] = stream["avg_frame_rate"].clone();
    }
    stream["start_time"] = json!("0.000000");
    if let Some(duration) = stream.get("duration").and_then(Value::as_f64) {
        stream["duration"] = json!(format!("{duration:.6}"));
    }
    stream["disposition"] = json!({"default": 1, "forced": 0, "attached_pic": 0});
    stream["tags"] = json!({"language": "und"});
    stream
}

/// FFprobe's container format name for a file extension.
pub(crate) fn format_name(extension: &str) -> &str {
    match extension {
        "mp4" | "m4v" | "m4a" | "m4s" | "mov" => "mov,mp4,m4a,3gp,3g2,mj2",
        "mkv" | "mka" | "webm" => "matroska,webm",
        "ts" => "mpegts",
        "png" => "png_pipe",
        "jpg" | "jpeg" => "jpeg_pipe",
        "vtt" => "webvtt",
        "ssa" => "ass",
        "opus" | "oga" => "ogg",
        other => other,
    }
}

/// FFprobe's fraction for a frame rate, such as `30000/1001` for 29.97.
pub(crate) fn rate(fps: f64) -> String {
    if fps.fract() == 0. {
        return format!("{}/1", fps as u64);
    }
    let ntsc = fps * 1.001;
    if (ntsc - ntsc.round()).abs() < 0.01 {
        return format!("{}/1001", ntsc.round() as u64 * 1000);
    }
    format!("{}/1000", (fps * 1000.).round() as u64)
}

pub(crate) fn layout(channels: u32) -> String {
    match channels {
        1 => "mono".into(),
        2 => "stereo".into(),
        6 => "5.1".into(),
        8 => "7.1".into(),
        n => format!("{n} channels"),
    }
}

/// What one fake records and how it answers, shared by every engine it is installed on.
#[derive(Default)]
pub(crate) struct Recording(Mutex<State>);

#[derive(Default)]
struct State {
    inputs: Vec<(String, FakeMedia)>,
    failures: Vec<SavingFailure>,
    capabilities: BTreeMap<String, Vec<String>>,
    prevent_stray_media: bool,
    /// The disk path of each input the application staged, keyed by its local copy.
    staged: HashMap<PathBuf, DiskPath>,
    /// The files the fake wrote, which describe themselves instead of matching patterns.
    written: HashSet<PathBuf>,
    saved: Vec<SavedExport>,
}

struct SavingFailure {
    pattern: String,
    failure: Failure,
    remaining: Option<usize>,
}

impl Recording {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Remembers the disk path of a staged input, which patterns match instead of its local copy.
    pub(crate) fn stage(&self, local: &Path, input: &DiskPath) {
        self.state().staged.insert(local.to_owned(), input.clone());
    }

    /// Records an export the application saved.
    pub(crate) fn record(&self, export: SavedExport) {
        self.state().saved.push(export);
    }

    /// The failure of an export saved to `path`, if a pattern of `fail_saving` matches it. Each
    /// call uses up one failing attempt.
    pub(crate) fn failure_for(&self, path: &str) -> Option<Failure> {
        let mut state = self.state();
        let failing = state
            .failures
            .iter_mut()
            .find(|f| f.remaining != Some(0) && path.resembles(&f.pattern))?;
        if let Some(remaining) = &mut failing.remaining {
            *remaining -= 1;
        }
        Some(failing.failure.clone())
    }

    fn wrote(&self, path: &Path) {
        self.state().written.insert(path.to_owned());
    }

    fn capabilities(&self, category: &str) -> Vec<String> {
        self.state()
            .capabilities
            .get(category)
            .cloned()
            .unwrap_or_default()
    }

    /// The fake media FFmpeg or FFprobe reads at `path`, a local path or a URL.
    fn media_for(&self, path: &str) -> Result<FakeMedia> {
        let local = Path::new(path);
        let (staged, stray) = {
            let state = self.state();
            let staged = state.staged.get(local).cloned();
            let candidate = match &staged {
                Some(input) => Some(input.path.as_str()),
                None if state.written.contains(local) => None,
                None => Some(path),
            };
            if let Some(candidate) = candidate
                && let Some((_, media)) = state
                    .inputs
                    .iter()
                    .find(|(pattern, _)| candidate.resembles(pattern))
            {
                return Ok(media.clone());
            }
            (staged, state.prevent_stray_media)
        };
        if let Some(media) = files::describe(local) {
            return Ok(media);
        }
        if stray {
            return Err(Error::invalid(match &staged {
                Some(input) => format!(
                    "Attempted to read [{}] on the [{}] disk without a matching fake input",
                    input.path, input.disk
                ),
                None => format!("Attempted to read [{path}] without a matching fake input"),
            }));
        }
        Ok(FakeMedia::guess(
            staged.as_ref().map_or(path, |input| input.path.as_str()),
        ))
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

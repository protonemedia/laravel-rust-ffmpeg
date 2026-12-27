//! Laravel services for exporting files between named storage disks.
//!
//! Register [`FfmpegServiceProvider`] with the application, then inject [`MediaService`]
//! into handlers and jobs. All storage and event operations run in the application scope.

pub mod composition_recipe;
pub mod disk_export;
pub mod specialized;
pub mod transform_recipe;
pub use transform_recipe::TransformRecipe;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ::laravel::config::{Config as AppConfig, Env, filesystems::LocalDisk};
use ::laravel::console::{Console, clap};
use ::laravel::container::{Inject, Registrar};
use ::laravel::context::Context;
use ::laravel::foundation::ServiceProvider;
use ::laravel::queue::{self, Attempt, Job, JobId, JobOptions, PendingDispatch, Queueable};
use ::laravel::storage::{self, Disk};
use ::laravel::time::ToSpan;
use ::laravel::{Result, cache, event, task};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::DeserializeOwned};

use crate::export::OutputRecipe;
use crate::playback::DiskInventory;
use crate::streaming::{DashRepresentation, HlsVariant, Presentation};
use crate::{
    Artifact, ArtifactInventory, Capabilities, Config, Error, ExportResult, Ffmpeg, Media,
    Progress, Workspace,
};

/// Registers a job that implements [`Job`] by hand so workers can restore it.
///
/// `#[job]` accepts only fixed tries, backoff and timeout, but these jobs read them from
/// [`LaravelConfig`]. laravel-rust 0.5 through 0.7 have no public way to register such a job, so
/// this uses the hidden registry that `#[job]` expands to. CI tests laravel-rust 0.5.0 and the
/// newest 0.7 release to catch a change to it.
macro_rules! register_job {
    ($job:ty) => {
        ::laravel::__inventory::submit! { ::laravel::queue::__Registration::new::<$job>() }
    };
}
pub(crate) use register_job;

/// The provider installs this typed section before the application's configuration runs.
#[derive(Clone, Debug)]
pub struct LaravelConfig {
    /// Settings for the [`Ffmpeg`] singleton. [`LaravelConfig::from_env`] reads them from
    /// `FFMPEG_BINARIES`, `FFPROBE_BINARIES`, `FFMPEG_TIMEOUT` and the other `FFMPEG_*` variables.
    pub engine: Config,
    /// Dispatches [`ExportEvent`] and parallel HLS completion events. Reads `FFMPEG_ENABLE_EVENTS`
    /// and defaults to true. Job receipts are written either way.
    pub enable_events: bool,
    /// Use a private disk shared by workers and processes that retrieve job results.
    pub results_disk: String,
    /// Queue connection for export jobs, from `FFMPEG_QUEUE_CONNECTION`. `None` uses the
    /// application's default connection.
    pub queue_connection: Option<String>,
    /// Queue name for export jobs, from `FFMPEG_QUEUE`. `None` uses the connection's default queue.
    pub queue: Option<String>,
    /// Total attempts, including the first execution.
    pub queue_tries: u32,
    /// Delays between failed attempts. Laravel repeats the final delay.
    pub queue_backoff: Vec<Duration>,
    /// Overrides the worker timeout derived from the engine's deadline.
    pub queue_timeout: Option<Duration>,
}

impl Default for LaravelConfig {
    fn default() -> Self {
        Self {
            engine: Config::default(),
            enable_events: true,
            results_disk: "local".into(),
            queue_connection: None,
            queue: None,
            queue_tries: 1,
            queue_backoff: vec![Duration::ZERO],
            queue_timeout: None,
        }
    }
}

impl LaravelConfig {
    /// Builds the section from `FFMPEG_*` environment variables, using [`Config::default`] for
    /// unset engine settings. Timeouts and backoff delays are whole seconds, and
    /// `FFMPEG_QUEUE_BACKOFF` is a comma-separated list. The results disk defaults to `local`.
    pub fn from_env(env: &Env) -> Self {
        let defaults = Config::default();
        Self {
            engine: Config {
                ffmpeg: env.get("FFMPEG_BINARIES").unwrap_or(defaults.ffmpeg),
                ffprobe: env.get("FFPROBE_BINARIES").unwrap_or(defaults.ffprobe),
                temporary_files_root: env
                    .get("FFMPEG_TEMPORARY_FILES_ROOT")
                    .unwrap_or(defaults.temporary_files_root),
                verify_version: env
                    .get("FFMPEG_VERIFY_VERSION")
                    .unwrap_or(defaults.verify_version),
                redact_credentials: env
                    .get("FFMPEG_REDACT_CREDENTIALS")
                    .unwrap_or(defaults.redact_credentials),
                threads: env.get("FFMPEG_THREADS").or(defaults.threads),
                timeout: env
                    .get("FFMPEG_TIMEOUT")
                    .map(Duration::from_secs)
                    .or(defaults.timeout),
                idle_timeout: env
                    .get("FFMPEG_IDLE_TIMEOUT")
                    .map(Duration::from_secs)
                    .or(defaults.idle_timeout),
                ..defaults
            },
            enable_events: env.get("FFMPEG_ENABLE_EVENTS").unwrap_or(true),
            results_disk: env
                .get("FFMPEG_RESULTS_DISK")
                .unwrap_or_else(|| "local".into()),
            queue_connection: env.get("FFMPEG_QUEUE_CONNECTION"),
            queue: env.get("FFMPEG_QUEUE"),
            queue_tries: env
                .get::<std::num::NonZeroU32>("FFMPEG_QUEUE_TRIES")
                .map_or(1, |n| n.get()),
            queue_backoff: env
                .get::<Backoff>("FFMPEG_QUEUE_BACKOFF")
                .map_or_else(|| vec![Duration::ZERO], |v| v.0),
            queue_timeout: env.get("FFMPEG_QUEUE_TIMEOUT").map(Duration::from_secs),
        }
    }
}

struct Backoff(Vec<Duration>);

impl std::str::FromStr for Backoff {
    type Err = std::num::ParseIntError;
    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        value
            .split(',')
            .map(|s| s.trim().parse::<u64>().map(Duration::from_secs))
            .collect::<std::result::Result<_, _>>()
            .map(Self)
    }
}

fn current_config() -> LaravelConfig {
    Context::current()
        .and_then(|_| ::laravel::config().get::<LaravelConfig>().cloned())
        .unwrap_or_default()
}

fn worker_timeout(config: &LaravelConfig) -> Duration {
    config.queue_timeout.unwrap_or_else(|| {
        config.engine.timeout.map_or(Duration::MAX, |limit| {
            limit.saturating_add(Duration::from_secs(30))
        })
    })
}

pub(crate) fn export_job_timeout() -> Duration {
    worker_timeout(&current_config())
}

pub(crate) fn export_job_options() -> JobOptions {
    let config = current_config();
    JobOptions::new()
        .tries(config.queue_tries)
        .backoff(config.queue_backoff.iter().copied())
        .timeout(export_job_timeout())
}

/// Laravel skips a dispatch only while a unique job holds its lock. None of these jobs is
/// unique, so every dispatch, chain and batch reaches the queue.
pub(crate) fn queued<T>(dispatched: Option<T>) -> T {
    dispatched.expect("FFmpeg jobs are not unique, so Laravel queues every dispatch")
}

/// Only the encrypted string enters a job, batch, chain or failed-job payload. The current
/// application key encrypts new jobs. Laravel also tries previous keys during restoration.
#[derive(Clone)]
pub(crate) struct Sealed<T>(pub(crate) T);

impl<T> std::fmt::Debug for Sealed<T> {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("Sealed(..)")
    }
}

impl<T: Serialize> Serialize for Sealed<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        if Context::current().is_none() {
            return Err(serde::ser::Error::custom(
                "Encrypt queued exports inside the Laravel application",
            ));
        }
        let encrypted = ::laravel::crypt::encrypt(&self.0).map_err(serde::ser::Error::custom)?;
        serializer.serialize_str(&encrypted)
    }
}

impl<'de, T: DeserializeOwned> Deserialize<'de> for Sealed<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let encrypted = String::deserialize(deserializer)?;
        if Context::current().is_none() {
            return Err(serde::de::Error::custom(
                "Restore queued exports inside the Laravel application",
            ));
        }
        ::laravel::crypt::decrypt::<T>(&encrypted)
            .map(Self)
            .map_err(serde::de::Error::custom)
    }
}

/// Registers [`LaravelConfig`] from the environment, the [`Ffmpeg`] and [`MediaService`]
/// singletons, and the `ffmpeg:doctor` console command.
#[derive(Debug)]
pub struct FfmpegServiceProvider;

impl ServiceProvider for FfmpegServiceProvider {
    fn config(&self, config: &mut AppConfig, env: &Env) {
        config.set(LaravelConfig::from_env(env));
    }

    fn register(&self, app: &mut Registrar) {
        app.singleton(async |app| {
            Ok(Ffmpeg::new(
                app.config().section::<LaravelConfig>().engine.clone(),
            ))
        });
        app.singleton(async |app| {
            Ok(MediaService {
                engine: app.resolve::<Ffmpeg>().await?,
                config: app.config().section::<LaravelConfig>().clone(),
            })
        });
        app.commands().add::<Doctor>();
    }
}

/// Check the configured FFmpeg, FFprobe, and workspace.
#[derive(clap::Parser)]
#[command(name = "ffmpeg:doctor")]
struct Doctor {
    #[arg(long)]
    json: bool,
    #[arg(long, visible_alias = "require-encoder")]
    encoder: Vec<String>,
    #[arg(long, visible_alias = "require-muxer")]
    muxer: Vec<String>,
    #[arg(long, visible_alias = "require-filter")]
    filter: Vec<String>,
    #[arg(long, visible_alias = "require-protocol")]
    protocol: Vec<String>,
    #[arg(long, visible_alias = "require-bsf")]
    bsf: Vec<String>,
    #[arg(long, visible_alias = "require-hwaccel")]
    hwaccel: Vec<String>,
    #[arg(long, value_name = "CATEGORY=NAME")]
    require: Vec<String>,
}

#[::laravel::console::command]
impl Doctor {
    async fn handle(self, service: Inject<MediaService>, console: &mut Console) -> Result<u8> {
        let capabilities = match service.doctor().await {
            Ok(capabilities) => capabilities,
            Err(error) if self.json => {
                console.line(serde_json::json!({"error": error.to_string()}).to_string());
                return Ok(1);
            }
            Err(error) => return Err(error),
        };
        let mut requirements = vec![
            ("encoders", self.encoder),
            ("muxers", self.muxer),
            ("filters", self.filter),
            ("input_protocols", self.protocol.clone()),
            ("ffprobe_input_protocols", self.protocol),
            ("bitstream_filters", self.bsf),
            ("hardware_accelerators", self.hwaccel),
        ];
        for spec in &self.require {
            let (category, name) = spec
                .split_once('=')
                .ok_or_else(|| Error::invalid("--require expects CATEGORY=NAME"))?;
            requirements.push((category, vec![name.to_owned()]));
        }
        let missing = capabilities.missing(requirements)?;
        if self.json {
            let mut report = serde_json::to_value(&capabilities)?;
            report["missing"] = serde_json::to_value(&missing)?;
            console.line(serde_json::to_string_pretty(&report)?);
        } else {
            console.line(format!(
                "FFmpeg {} / FFprobe {}",
                capabilities.versions.ffmpeg, capabilities.versions.ffprobe
            ));
            console.line(format!(
                "{} encoders, {} muxers, {} filters. Temporary directory is writable.",
                capabilities.encoders.len(),
                capabilities.muxers.len(),
                capabilities.filters.len()
            ));
            for (category, names) in &missing {
                console.error(format!("Missing {category}: {}", names.join(", ")));
            }
        }
        Ok(u8::from(!missing.is_empty()))
    }
}

/// A Laravel disk name and a key relative to that disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiskPath {
    /// Name of a disk in the application's filesystems configuration.
    pub disk: String,
    /// Object key relative to the disk root, such as `lessons/encoded.mp4`.
    pub path: String,
}

impl DiskPath {
    pub(crate) fn on_default(path: impl Into<String>) -> crate::Result<Self> {
        Self::new(::laravel::config().filesystems.default.clone(), path)
    }

    /// Creates a location and checks it with [`DiskPath::validate`].
    pub fn new(disk: impl Into<String>, path: impl Into<String>) -> crate::Result<Self> {
        let location = Self {
            disk: disk.into(),
            path: path.into(),
        };
        location.validate()?;
        Ok(location)
    }

    /// Checks that the disk name is not blank and that the path is a disk-relative key. A key may
    /// not contain a URL scheme, a backslash, a control character, or an empty, `.`, `..` or
    /// `.laravel-storage-*` segment.
    pub fn validate(&self) -> crate::Result<()> {
        if self.disk.trim().is_empty() || self.disk.chars().any(char::is_control) {
            return Err(Error::invalid("A named storage disk is required"));
        }
        validate_key(&self.path)
    }

    /// Resolve this location's disk through the application's storage manager.
    pub fn resolve_disk(&self) -> Result<Disk> {
        self.validate()?;
        storage::disk(&self.disk)
    }

    /// Returns the object's size in bytes.
    pub async fn size(&self) -> Result<u64> {
        self.resolve_disk()?.size(&self.path).await
    }
    /// Opens the object for a streaming read.
    pub async fn read_stream(&self) -> Result<storage::ReadFile> {
        self.resolve_disk()?.read_stream(&self.path).await
    }
    /// Returns the URL the disk reports for the object.
    pub async fn url(&self) -> Result<String> {
        self.resolve_disk()?.url(&self.path).await
    }
    /// Returns the disk's temporary URL for the object, valid until `expires`.
    pub async fn temporary_url(
        &self,
        expires: impl Into<::laravel::time::Moment>,
    ) -> Result<String> {
        self.resolve_disk()?
            .temporary_url(&self.path, expires)
            .await
    }
    /// Deletes the object from its disk.
    pub async fn delete(&self) -> Result<()> {
        self.resolve_disk()?.delete(&self.path).await
    }

    fn extension(&self) -> Option<&str> {
        Path::new(&self.path)
            .extension()?
            .to_str()
            .filter(|ext| !ext.is_empty() && ext.bytes().all(|b| b.is_ascii_alphanumeric()))
    }
}

fn validate_key(path: &str) -> crate::Result<()> {
    let scheme = path.split_once(':').is_some_and(|(prefix, _)| {
        prefix.starts_with(|c: char| c.is_ascii_alphabetic())
            && prefix
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'.' | b'-'))
    });
    if scheme
        || path.contains('\\')
        || path.chars().any(char::is_control)
        || path
            .split('/')
            .any(|part| matches!(part, "" | "." | "..") || part.starts_with(".laravel-storage-"))
    {
        return Err(Error::invalid("Expected a disk-relative object key"));
    }
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PlanData {
    input: DiskPath,
    output: DiskPath,
    #[serde(default, deserialize_with = "transform_recipe::restore_json")]
    recipe: Option<OutputRecipe>,
    #[serde(default)]
    operation: ExportOperation,
    video_codec: Option<String>,
    audio_codec: Option<String>,
}

/// A rendition used by a queued HLS or DASH export. Bitrates are bits per second.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VideoRendition {
    /// Unique name made of ASCII letters, digits, `-` and `_`, starting with a letter or digit.
    /// `entry` and names starting with `rendition-` are reserved.
    pub name: String,
    /// Target video bitrate in bits per second. Must be positive.
    pub bitrate: u32,
    /// Frame size as `[width, height]`, both even and positive. `None` keeps the source size.
    pub size: Option<[u32; 2]>,
}

/// Portable operations with fixed argument types. Every output is represented in the disk receipt.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExportOperation {
    /// Encodes one file. The destination extension must name a supported container, such as
    /// `mp4`, `mkv`, `webm`, `mp3` or `wav`. Only this operation accepts encoder settings.
    #[default]
    Encode,
    /// Runs a speed change, still, loudness pass, join or audio mix. The destination must be a
    /// container that [`ExportOperation::Encode`] accepts.
    Transform {
        /// The transform to render, including any extra disk inputs it reads.
        #[serde(deserialize_with = "transform_recipe::restore_json")]
        recipe: TransformRecipe,
    },
    /// Saves one frame to a `.jpg`, `.jpeg` or `.png` destination.
    Frame {
        /// Position of the frame in seconds. Must be finite and nonnegative.
        #[serde(deserialize_with = "transform_recipe::restore_json")]
        at: f64,
        /// Image size as `[width, height]` in pixels. `None` keeps the source size.
        size: Option<[u32; 2]>,
    },
    /// Renders an animated `.gif` preview.
    Gif {
        /// Output width in pixels, from 1 to 65535.
        width: u32,
        /// Frame rate in frames per second. Must be finite and positive.
        #[serde(deserialize_with = "transform_recipe::restore_json")]
        fps: f64,
    },
    /// Draws the audio waveform to a `.jpg`, `.jpeg` or `.png` destination.
    Waveform {
        /// Image size as `[width, height]` in pixels, both positive.
        size: [u32; 2],
    },
    /// Writes waveform peak data to a `.json` destination.
    WaveformPeaks {
        /// Audio samples summarized by each peak bucket. Must be positive.
        samples_per_bucket: u64,
    },
    /// Writes a `.vtt` thumbnail track. Its JPEG sheets are published in a fresh
    /// `sheets-<uuid>` directory beside the track.
    Storyboard {
        /// Seconds between thumbnails, a whole number of milliseconds and at least 0.001.
        #[serde(deserialize_with = "transform_recipe::restore_json")]
        interval: f64,
        /// Thumbnails per sheet as `[columns, rows]`, both positive.
        grid: [u32; 2],
        /// Thumbnail size as `[width, height]` in pixels, both positive.
        size: [u32; 2],
    },
    /// Renders an HLS presentation with an `.m3u8` master playlist as the destination.
    Hls {
        /// Target segment duration in seconds, from 0.1 to 3600.
        #[serde(deserialize_with = "transform_recipe::restore_json")]
        segment_seconds: f64,
        /// Video variants, at least one.
        renditions: Vec<VideoRendition>,
        /// Uses fragmented MP4 segments instead of MPEG-TS. Defaults to false.
        #[serde(default)]
        fmp4: bool,
    },
    /// Renders a DASH presentation with an `.mpd` manifest as the destination.
    Dash {
        /// Target segment duration in seconds, from 0.1 to 3600.
        #[serde(deserialize_with = "transform_recipe::restore_json")]
        segment_seconds: f64,
        /// Video representations of the first video stream, at least one.
        renditions: Vec<VideoRendition>,
        /// Bitrate in bits per second for an `audio` representation of the first audio stream.
        /// `None` omits audio. When set, it must be positive and no rendition may be named `audio`.
        audio_bitrate: Option<u32>,
    },
}

impl ExportOperation {
    fn validate(&self, output: &DiskPath) -> crate::Result<()> {
        let ext = output.extension().unwrap_or_default();
        let image = matches!(ext.to_ascii_lowercase().as_str(), "jpg" | "jpeg" | "png");
        let positive = |size: &[u32; 2]| !size.contains(&0);
        let valid = match self {
            Self::Transform { recipe } => return recipe.validate(output),
            Self::Encode => matches!(
                ext.to_ascii_lowercase().as_str(),
                "mp4"
                    | "m4v"
                    | "m4a"
                    | "mov"
                    | "mkv"
                    | "webm"
                    | "avi"
                    | "ts"
                    | "mpeg"
                    | "mpg"
                    | "flv"
                    | "ogg"
                    | "ogv"
                    | "oga"
                    | "opus"
                    | "mp3"
                    | "aac"
                    | "ac3"
                    | "wav"
                    | "flac"
            ),
            Self::Frame { at, size } => {
                image && at.is_finite() && *at >= 0.0 && size.as_ref().is_none_or(positive)
            }
            Self::Gif { width, fps } => {
                ext.eq_ignore_ascii_case("gif")
                    && (1..=65535).contains(width)
                    && fps.is_finite()
                    && *fps > 0.0
            }
            Self::Waveform { size } => image && positive(size),
            Self::WaveformPeaks { samples_per_bucket } => {
                ext.eq_ignore_ascii_case("json") && *samples_per_bucket > 0
            }
            Self::Storyboard {
                interval,
                grid,
                size,
            } => {
                let ms = interval * 1000.0;
                ext.eq_ignore_ascii_case("vtt")
                    && ms.is_finite()
                    && ms >= 1.0
                    && (ms - ms.round()).abs() <= 0.000001
                    && positive(grid)
                    && grid[0].checked_mul(grid[1]).is_some()
                    && positive(size)
            }
            Self::Hls {
                segment_seconds,
                renditions,
                ..
            }
            | Self::Dash {
                segment_seconds,
                renditions,
                ..
            } => {
                let mut names = BTreeSet::new();
                (0.1..=3600.0).contains(segment_seconds)
                    && !renditions.is_empty()
                    && renditions.iter().all(|v| {
                        v.name.starts_with(|c: char| c.is_ascii_alphanumeric())
                            && v.name
                                .bytes()
                                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
                            && v.name != "entry"
                            && !v.name.starts_with("rendition-")
                            && names.insert(&v.name)
                            && v.bitrate > 0
                            && v.size.as_ref().is_none_or(|size| {
                                positive(size) && size.iter().all(|v| v.is_multiple_of(2))
                            })
                    })
                    && match self {
                        Self::Dash { audio_bitrate, .. } => {
                            ext == "mpd"
                                && audio_bitrate.is_none_or(|rate| {
                                    rate > 0 && !names.iter().any(|name| name.as_str() == "audio")
                                })
                        }
                        _ => ext == "m3u8",
                    }
            }
        };
        if !valid {
            return Err(Error::invalid(
                "Invalid export parameters or destination extension for this operation",
            ));
        }
        Ok(())
    }
}

/// A serializable named-disk export. Deserialization repeats the constructor's validation.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(try_from = "PlanData")]
pub struct ExportPlan(PlanData);

impl ExportPlan {
    /// Run this plan with the current Laravel application's FFmpeg service.
    pub async fn run(&self) -> Result<DiskExportResult> {
        ::laravel::resolve::<MediaService>()
            .await?
            .export(self)
            .await
    }

    /// Dispatch this plan using the configured FFmpeg queue settings.
    pub async fn queue(self) -> Result<JobId> {
        ExportJob::new(self).dispatch().await.map(queued)
    }

    /// Creates a plain encode from `input` to `output`. See [`ExportPlan::for_operation`] for the checks.
    pub fn new(input: DiskPath, output: DiskPath) -> crate::Result<Self> {
        Self::for_operation(input, output, ExportOperation::Encode)
    }

    /// Creates a plan that runs `operation`, checking its parameters against the destination
    /// extension. Fails when the output replaces the input or an extra input, or when an input
    /// is a playlist or manifest such as `.m3u8` or `.mpd`.
    pub fn for_operation(
        input: DiskPath,
        output: DiskPath,
        operation: ExportOperation,
    ) -> crate::Result<Self> {
        PlanData {
            input,
            output,
            operation,
            recipe: None,
            video_codec: None,
            audio_codec: None,
        }
        .try_into()
    }

    /// Creates an encode that applies the output settings in `recipe`.
    pub fn from_recipe(
        input: DiskPath,
        output: DiskPath,
        recipe: OutputRecipe,
    ) -> crate::Result<Self> {
        Self::new(input, output)?.with_recipe(recipe)
    }

    /// Replaces the encode's output settings and validates the plan again. Fails unless the
    /// plan is an [`ExportOperation::Encode`].
    pub fn with_recipe(mut self, recipe: OutputRecipe) -> crate::Result<Self> {
        self.0.recipe = Some(recipe);
        self.0.try_into()
    }

    /// Sets the video and audio encoders, such as `libx264` and `aac`, which override the
    /// recipe's codecs. `None` leaves that stream to the recipe. Fails unless the plan is an encode.
    pub fn with_codecs(mut self, video: Option<&str>, audio: Option<&str>) -> crate::Result<Self> {
        self.0.video_codec = video.map(str::to_owned);
        self.0.audio_codec = audio.map(str::to_owned);
        self.0.try_into()
    }

    /// Returns the source location.
    pub fn input(&self) -> &DiskPath {
        &self.0.input
    }
    /// Returns the destination of the entry file, such as the encoded file or master playlist.
    pub fn output(&self) -> &DiskPath {
        &self.0.output
    }

    fn encoder(&self, media: &Media) -> crate::export::Export {
        let mut export = media.export();
        if let Some(recipe) = &self.0.recipe {
            export = export.with_recipe(recipe);
        }
        if let Some(codec) = &self.0.video_codec {
            export = export.video(codec);
        }
        if let Some(codec) = &self.0.audio_codec {
            export = export.audio(codec);
        }
        export
    }

    fn render(
        &self,
        media: &Media,
        extras: &[Media],
        target: &Path,
    ) -> crate::Result<ExportResult> {
        match &self.0.operation {
            ExportOperation::Transform { recipe } => recipe.render(media, extras, target),
            ExportOperation::Encode => self.encoder(media).save(target),
            ExportOperation::Frame { at, size } => {
                let mut frame = media.frame(*at);
                if let Some([w, h]) = size {
                    frame = frame.resize(*w, *h);
                }
                frame.save(target)
            }
            ExportOperation::Gif { width, fps } => media.gif(*width, *fps).save(target),
            ExportOperation::Waveform { size: [w, h] } => media.waveform(*w, *h).save(target),
            ExportOperation::WaveformPeaks { samples_per_bucket } => Ok(media
                .waveform_peaks(*samples_per_bucket)
                .save(target)?
                .export),
            ExportOperation::Storyboard {
                interval,
                grid: [cols, rows],
                size: [w, h],
            } => {
                let sheets = target.with_file_name(format!("sheets-{}", ::laravel::str::uuid7()));
                media
                    .storyboard(*interval)
                    .grid(*cols, *rows)
                    .resize(*w, *h)
                    .vtt(target)
                    .save(sheets.join("sheet-%06d.jpg"))
            }
            ExportOperation::Hls {
                segment_seconds,
                renditions,
                fmp4,
            } => {
                let mut hls = media.hls(*segment_seconds);
                if *fmp4 {
                    hls = hls.fmp4();
                }
                for v in renditions {
                    let mut variant = HlsVariant::new(&v.name, v.bitrate);
                    if let Some([w, h]) = v.size {
                        variant = variant.resize(w, h);
                    }
                    hls = hls.variant(variant);
                }
                hls.save(target)
            }
            ExportOperation::Dash {
                segment_seconds,
                renditions,
                audio_bitrate,
            } => {
                let mut dash = media.dash(*segment_seconds);
                for v in renditions {
                    let mut rep = DashRepresentation::video(&v.name, "video", "0:v:0", v.bitrate);
                    if let Some([w, h]) = v.size {
                        rep = rep.resize(w, h);
                    }
                    dash = dash.representation(rep);
                }
                if let Some(rate) = audio_bitrate {
                    dash = dash.representation(DashRepresentation::audio(
                        "audio", "audio", "0:a:0", *rate,
                    ));
                }
                Ok(dash.save(target)?.files)
            }
        }
    }
}

impl TryFrom<PlanData> for ExportPlan {
    type Error = Error;

    fn try_from(data: PlanData) -> crate::Result<Self> {
        data.input.validate()?;
        crate::media::standalone_path(Path::new(&data.input.path))?;
        data.output.validate()?;
        if data.input == data.output {
            return Err(Error::invalid("The export would replace its own input"));
        }
        data.operation.validate(&data.output)?;
        if let ExportOperation::Transform { recipe } = &data.operation {
            for source in recipe.inputs() {
                source.validate()?;
                crate::media::standalone_path(Path::new(&source.path))?;
                if source == &data.output {
                    return Err(Error::invalid(
                        "An extra input would be overwritten by the output",
                    ));
                }
            }
        }
        if !matches!(data.operation, ExportOperation::Encode)
            && (data.recipe.is_some() || data.video_codec.is_some() || data.audio_codec.is_some())
        {
            return Err(Error::invalid(
                "Encoder settings require an encode operation",
            ));
        }
        let plan = Self(data);
        if matches!(plan.0.operation, ExportOperation::Encode) {
            let placeholder = Ffmpeg::default().open("input");
            plan.encoder(&placeholder)
                .inspect_for(Some(Path::new(&plan.0.output.path)))?;
        }
        Ok(plan)
    }
}

/// Keeps the downloaded input alive and exposes its [`Media`] methods for probing and processing.
#[derive(Debug)]
pub struct StagedMedia {
    /// The input opened from its local copy.
    pub media: Media,
    workspace: Arc<Workspace>,
    path: PathBuf,
}

impl StagedMedia {
    /// Returns the path of the downloaded copy in the private workspace.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl std::ops::Deref for StagedMedia {
    type Target = Media;

    fn deref(&self) -> &Media {
        &self.media
    }
}

/// Receipt for the files an export published to named disks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskExportResult {
    /// Per-file metadata. Receipts written before this field existed deserialize with an empty inventory.
    #[serde(default, skip_serializing_if = "ArtifactInventory::is_empty")]
    pub artifacts: ArtifactInventory<DiskPath>,
    /// The entry file, such as the encoded file or master playlist. For a composition, the first output.
    pub output: DiskPath,
    /// Total size of the published files.
    pub bytes: u64,
    /// Every published location in upload order. Single-entry exports upload the entry last.
    pub files: Vec<DiskPath>,
    /// Retain the protected playback descriptor for exports made with an HLS plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playback: Option<DiskInventory>,
}

impl DiskExportResult {
    /// Returns every published location in upload order.
    pub fn files(&self) -> &[DiskPath] {
        &self.files
    }

    /// Delete only this recorded inventory, starting with the entry. Call before reusing its keys.
    pub async fn delete(&self) -> Result<()> {
        if !self.artifacts.is_empty() {
            for file in self
                .artifacts
                .files()
                .iter()
                .rev()
                .filter(|file| file.owned)
            {
                file.path.delete().await?;
            }
            return Ok(());
        }
        // Older export receipts only recorded paths created by this export.
        for file in self.files.iter().rev() {
            file.delete().await?;
        }
        Ok(())
    }
}

/// A disk write failed after zero or more inventory entries had already been stored.
#[derive(Debug, thiserror::Error)]
#[error("Could not publish {destination:?}: {source}")]
pub struct DiskPublicationError {
    /// The location whose write failed.
    pub destination: DiskPath,
    /// Locations written before the failure. They stay on their disks until the application deletes them.
    pub published: Vec<DiskPath>,
    #[source]
    source: Box<dyn std::error::Error + Send + Sync>,
}

impl DiskPublicationError {
    /// Wraps the storage error `cause` for `destination` and records the locations already `published`.
    pub fn new(destination: DiskPath, published: Vec<DiskPath>, cause: ::laravel::Error) -> Self {
        Self {
            destination,
            published,
            source: cause.into(),
        }
    }

    /// Returns the published locations when `error` is a [`DiskPublicationError`], or an empty
    /// slice for any other error.
    pub fn published_from(error: &::laravel::Error) -> &[DiskPath] {
        error
            .downcast_ref::<Self>()
            .map_or(&[], |e| e.published.as_slice())
    }
}

/// Identifies one worker attempt of a queued export.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueuedAttempt {
    /// ID of the queued job, which also names its receipt.
    pub job_id: JobId,
    /// Attempt number, starting at 1.
    pub number: u32,
}

/// The stage an [`ExportEvent`] reports.
#[derive(Debug, Clone)]
pub enum ExportState {
    /// The export is about to stage its input.
    Starting,
    /// The encoder reported progress. Updates may be combined, and the percentage may be unknown.
    Progress(Progress),
    /// Every file was published. Carries the receipt.
    Completed(DiskExportResult),
    /// The export failed.
    Failed {
        /// The error that ended the export.
        error: ::laravel::Error,
        /// Locations written before the failure. They remain on their disks.
        published: Vec<DiskPath>,
    },
    /// The export stopped with [`Error::Cancelled`].
    Cancelled,
}

/// Dispatched to Laravel listeners for direct exports and for each worker attempt.
#[derive(Debug, Clone)]
pub struct ExportEvent {
    /// The plan being run.
    pub plan: ExportPlan,
    /// The worker attempt of a queued export. `None` for a direct [`MediaService::export`] call.
    pub attempt: Option<QueuedAttempt>,
    /// The stage the export reached.
    pub state: ExportState,
}

/// A durable receipt on the configured results disk. A manually retried failure can become a success.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobResult {
    /// The job published every file.
    Completed {
        /// Number of the attempt that completed, starting at 1.
        attempt: u32,
        /// Receipt for the published files.
        result: DiskExportResult,
    },
    /// Laravel marked the job as failed.
    Failed {
        /// Number of the attempt that failed last.
        attempt: u32,
        /// The planned entry destination. For a composition, its first output.
        output: DiskPath,
        /// Locations written before the failure. Older receipts without this field have an empty list.
        #[serde(default)]
        published: Vec<DiskPath>,
    },
}

/// Stages named-disk inputs, renders on Laravel's blocking pool and publishes to named disks.
/// [`FfmpegServiceProvider`] registers it as a singleton.
#[derive(Debug)]
pub struct MediaService {
    engine: Arc<Ffmpeg>,
    config: LaravelConfig,
}

impl MediaService {
    /// Returns the engine built from [`LaravelConfig::engine`].
    pub fn engine(&self) -> &Ffmpeg {
        &self.engine
    }

    /// Inspects both binaries and checks the temporary directory on the blocking pool, as the
    /// `ffmpeg:doctor` command does.
    pub async fn doctor(&self) -> Result<Capabilities> {
        let engine = self.engine.clone();
        Ok(task::spawn_blocking(move || engine.doctor()).await??)
    }

    /// Download a standalone input through Laravel's storage adapter. Cloning the media
    /// keeps its backing file alive, even after the staging handle is dropped.
    pub async fn open(&self, input: &DiskPath) -> Result<StagedMedia> {
        let source = input.resolve_disk()?;
        crate::media::standalone_path(Path::new(&input.path))?;
        let engine = self.engine.clone();
        let (workspace, root) = task::spawn_blocking(move || -> crate::Result<_> {
            let workspace = Arc::new(Workspace::new(&engine)?);
            let root = workspace.path().canonicalize()?;
            Ok((workspace, root))
        })
        .await??;
        let disk = storage::build(LocalDisk::new(&root))?;
        let key = input
            .extension()
            .map_or_else(|| "input".into(), |ext| format!("input.{ext}"));
        source.copy_to_disk_as(&disk, &input.path, &key).await?;
        let path = root.join(key);
        if let Some(fake) = self.engine.fake.active() {
            fake.stage(&path, input);
        }
        let engine = self.engine.clone();
        let input = input.clone();
        Ok(task::spawn_blocking(move || -> crate::Result<_> {
            crate::media::reject_manifest_content(&path)?;
            let media = engine
                .open(&path)
                .retain_workspace(workspace.clone())
                .with_origin(("disk", &input.disk, &input.path), input.path.clone());
            Ok(StagedMedia {
                media,
                path,
                workspace,
            })
        })
        .await??)
    }

    /// Runs the plan now and returns its receipt. Emits [`ExportEvent`]s when events are enabled
    /// and writes no job receipt.
    pub async fn export(&self, plan: &ExportPlan) -> Result<DiskExportResult> {
        self.run(plan, None).await
    }

    /// Dispatch to the configured connection and queue. Use the returned ID with [`Self::result`].
    pub async fn queue(&self, plan: ExportPlan) -> Result<JobId> {
        plan.queue().await
    }

    /// Reads the receipt of a queued export or composition from `ffmpeg/jobs/{id}.json` on the
    /// results disk. Returns `None` until the job completes or fails.
    pub async fn result(&self, id: JobId) -> Result<Option<JobResult>> {
        let disk = storage::disk(&self.config.results_disk)?;
        match disk.json(&receipt_path(id)).await {
            Ok(result) => Ok(Some(result)),
            Err(error) if error.is::<storage::NotFound>() => Ok(None),
            Err(error) => Err(error),
        }
    }

    async fn record(&self, id: JobId, result: JobResult) -> Result<()> {
        storage::disk(&self.config.results_disk)?
            .put(&receipt_path(id), serde_json::to_vec(&result)?)
            .await
    }

    async fn emit(&self, plan: &ExportPlan, attempt: Option<QueuedAttempt>, state: ExportState) {
        if self.config.enable_events
            && let Err(error) = event::dispatch(ExportEvent {
                plan: plan.clone(),
                attempt,
                state,
            })
            .await
        {
            // An observer failure must not repeat a completed disk write.
            ::laravel::report(error);
        }
    }

    async fn run(
        &self,
        plan: &ExportPlan,
        attempt: Option<QueuedAttempt>,
    ) -> Result<DiskExportResult> {
        let deadline = attempt
            .and(self.config.engine.timeout)
            .and_then(|limit| tokio::time::Instant::now().checked_add(limit));
        self.emit(plan, attempt, ExportState::Starting).await;
        let recipe = plan.clone();
        let result: Result<DiskExportResult> = async {
            let mut extras = Vec::new();
            if let ExportOperation::Transform { recipe: transform } = &recipe.0.operation {
                for input in transform.inputs() {
                    extras.push(before_deadline(deadline, self.open(input)).await?.media);
                }
            }
            let result = self
                .render(
                    plan.input(),
                    plan.output(),
                    Some((plan, attempt)),
                    deadline,
                    move |media, target| {
                        for extra in &mut extras {
                            extra.engine = media.engine.clone();
                        }
                        recipe.render(media, &extras, target)
                    },
                )
                .await?;
            if let Some(run) = attempt {
                self.record(
                    run.job_id,
                    JobResult::Completed {
                        attempt: run.number,
                        result: result.clone(),
                    },
                )
                .await
                .map_err(|error| {
                    DiskPublicationError::new(
                        DiskPath {
                            disk: self.config.results_disk.clone(),
                            path: receipt_path(run.job_id),
                        },
                        result.files.clone(),
                        error,
                    )
                })?;
            }
            Ok(result)
        }
        .await;
        let state = match &result {
            Ok(result) => ExportState::Completed(result.clone()),
            Err(error) if matches!(error.downcast_ref::<Error>(), Some(Error::Cancelled)) => {
                ExportState::Cancelled
            }
            Err(error) => ExportState::Failed {
                error: error.clone(),
                published: DiskPublicationError::published_from(error).to_vec(),
            },
        };
        self.emit(plan, attempt, state).await;
        result
    }

    /// Run a local exporter on the blocking pool and stream its complete inventory to a named disk.
    /// The callback writes its entry at `target` and returns every referenced file. Use fresh,
    /// immutable names for children so an existing entry remains playable during replacement.
    pub async fn execute<F>(
        &self,
        input: &DiskPath,
        output: &DiskPath,
        render: F,
    ) -> Result<DiskExportResult>
    where
        F: FnOnce(&Media, &Path) -> crate::Result<ExportResult> + Send + 'static,
    {
        self.render(input, output, None, None, render).await
    }

    async fn render<F>(
        &self,
        input: &DiskPath,
        output: &DiskPath,
        events: Option<(&ExportPlan, Option<QueuedAttempt>)>,
        deadline: Option<tokio::time::Instant>,
        render: F,
    ) -> Result<DiskExportResult>
    where
        F: FnOnce(&Media, &Path) -> crate::Result<ExportResult> + Send + 'static,
    {
        let (receipt, ()) = self
            .render_with(
                input,
                output,
                events,
                deadline,
                specialized::Layout::EntryDirectory,
                move |media, target, _root| Ok((render(media, target)?, ())),
            )
            .await?;
        Ok(receipt)
    }

    async fn render_with<T, F>(
        &self,
        input: &DiskPath,
        output: &DiskPath,
        events: Option<(&ExportPlan, Option<QueuedAttempt>)>,
        deadline: Option<tokio::time::Instant>,
        layout: specialized::Layout,
        render: F,
    ) -> Result<(DiskExportResult, T)>
    where
        T: Send + 'static,
        F: FnOnce(&Media, &Path, &Path) -> crate::Result<(ExportResult, T)> + Send + 'static,
    {
        output.validate()?;
        if input == output {
            return Err(Error::invalid("The export would replace its own input").into());
        }
        let destination = storage::disk(&output.disk)?;
        let staged = before_deadline(deadline, self.open(input)).await?;
        let fake = self.engine.fake.active();
        let failure = fake
            .as_ref()
            .and_then(|fake| fake.failure_for(&output.path));
        let (prefix, entry_key) = layout.split(&output.path);
        let entry_key = entry_key.to_owned();
        let (progress_tx, mut progress_rx) = tokio::sync::watch::channel(None);
        let cancellation = progress_tx.clone();
        let observe = self.config.enable_events && events.is_some();
        let playback_master = events
            .filter(|(plan, _)| matches!(plan.0.operation, ExportOperation::Hls { .. }))
            .map(|_| output.clone());
        let mut worker = task::spawn_blocking(move || -> crate::Result<_> {
            let mut media = staged.media;
            if let Some(failure) = failure {
                media.engine = media.engine.failing(failure);
            }
            // Dropping the handler closes the receiver, even when progress events are disabled.
            media.engine = media.engine.cancel_when(move || cancellation.is_closed());
            if observe {
                media.engine = media.engine.on_progress(move |progress| {
                    progress_tx.send_replace(Some(progress.clone()));
                });
            }
            media.engine.check()?;
            let dir = staged.path.with_file_name("export");
            let target = dir.join(entry_key);
            std::fs::create_dir_all(target.parent().expect("entry in render workspace"))?;
            let (result, value) = render(&media, &target, &dir)?;
            media.engine.check()?;
            let inventory = Inventory::read_from(&dir, &target, &result)?;
            let playback = playback_master
                .map(|master| {
                    DiskInventory::new(master, &Presentation::open(&target)?.inventory()?)
                })
                .transpose()?;
            Ok((staged.workspace, inventory, playback, value))
        });
        let (_workspace, inventory, playback, value) = before_deadline(deadline, async {
            loop {
                tokio::select! {
                    // Deliver the final progress update before reporting completion.
                    biased;
                    changed = progress_rx.changed() => {
                        if changed.is_err() { return Ok(worker.await??); }
                        let progress = progress_rx.borrow_and_update().clone();
                        if let (Some((plan,attempt)),Some(progress)) = (events,progress) {
                            self.emit(plan,attempt,ExportState::Progress(progress)).await;
                        }
                    }
                    result = &mut worker => return Ok(result??),
                }
            }
        })
        .await?;
        let mut result = inventory
            .upload_under(
                &destination,
                output,
                prefix,
                Some(input),
                &self.config.results_disk,
                deadline,
            )
            .await?;
        result.playback = playback;
        if let Some(fake) = fake {
            let plan = events.map(|(plan, _)| plan.clone());
            let mut inputs = vec![input.clone()];
            if let Some(ExportOperation::Transform { recipe }) =
                plan.as_ref().map(|p| &p.0.operation)
            {
                inputs.extend(recipe.inputs().into_iter().cloned());
            }
            fake.record(crate::testing::SavedExport {
                plan,
                inputs,
                output: output.clone(),
                result: result.clone(),
            });
        }
        Ok((result, value))
    }

    /// Publish an existing local export, such as a finalizer's generated manifest. The entry and
    /// every file in the inventory must live in the entry's directory or its descendants.
    pub async fn publish(
        &self,
        entry: &Path,
        files: &ExportResult,
        output: &DiskPath,
    ) -> Result<DiskExportResult> {
        let destination = output.resolve_disk()?;
        let entry = entry.to_owned();
        let files = files.clone();
        let inventory = task::spawn_blocking(move || Inventory::read(&entry, &files)).await??;
        inventory
            .upload(&destination, output, &self.config.results_disk, None)
            .await
    }
}

/// Construct the inventory before writing any disk objects. Put the entry last so a reader can
/// resolve every referenced child as soon as the new entry becomes visible.
struct Inventory {
    root: PathBuf,
    children: Vec<Artifact<String>>,
    entry: Artifact<String>,
}

impl Inventory {
    fn read(entry: &Path, result: &ExportResult) -> crate::Result<Self> {
        let parent = entry
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        Self::read_from(parent, entry, result)
    }

    fn read_from(parent: &Path, entry: &Path, result: &ExportResult) -> crate::Result<Self> {
        let root = parent.canonicalize()?;
        let mut children = Vec::new();
        let mut main = None;
        let mut seen = BTreeSet::new();
        let artifacts: BTreeMap<_, _> = result
            .artifacts
            .files()
            .iter()
            .map(|f| (&f.path, f))
            .collect();
        for path in result.files() {
            let relative = path.strip_prefix(parent).or_else(|_| {
                if parent == Path::new(".") && path.is_relative() {
                    Ok(path.as_path())
                } else {
                    Err(Error::invalid("Artifact outside the export directory"))
                }
            })?;
            let key = relative
                .to_str()
                .ok_or_else(|| Error::invalid("Expected a UTF-8 artifact key"))?;
            validate_key(key)?;
            let key = key.to_owned();
            let metadata = path.symlink_metadata()?;
            if !metadata.is_file()
                || metadata.len() == 0
                || path.canonicalize()? != root.join(&key)
                || !seen.insert(key.clone())
            {
                return Err(Error::invalid(
                    "Expected a distinct nonempty regular file in the export directory",
                ));
            }
            let mut object = if let Some(&file) = artifacts.get(path) {
                file.clone().with_path(key)
            } else {
                Artifact::output(key, metadata.len())
            };
            object.bytes = metadata.len();
            // The disk transfer creates a new, owned copy even when the local source was borrowed.
            object.owned = true;
            if path == entry {
                main = Some(object);
            } else {
                children.push(object);
            }
        }
        Ok(Self {
            root,
            children,
            entry: main.ok_or_else(|| Error::invalid("The export inventory omits its entry"))?,
        })
    }

    async fn upload(
        self,
        destination: &Disk,
        output: &DiskPath,
        results_disk: &str,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<DiskExportResult> {
        let prefix = output.path.rsplit_once('/').map_or("", |(dir, _)| dir);
        self.upload_under(destination, output, prefix, None, results_disk, deadline)
            .await
    }

    async fn upload_under(
        self,
        destination: &Disk,
        output: &DiskPath,
        prefix: &str,
        input: Option<&DiskPath>,
        results_disk: &str,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<DiskExportResult> {
        let source = storage::build(LocalDisk::new(&self.root))?;
        let mut transfers = Vec::with_capacity(self.children.len() + 1);
        for artifact in self.children {
            let key = &artifact.path;
            let path = if prefix.is_empty() {
                key.clone()
            } else {
                format!("{prefix}/{key}")
            };
            if path == output.path {
                return Err(Error::invalid("Child artifact collides with the entry").into());
            }
            if input.is_some_and(|input| input.disk == output.disk && input.path == path) {
                return Err(Error::invalid("Child artifact would overwrite its input").into());
            }
            transfers.push((artifact, path));
        }
        transfers.push((self.entry, output.path.clone()));
        if output.disk == results_disk
            && transfers
                .iter()
                .any(|(_, path)| path.starts_with("ffmpeg/jobs/"))
        {
            return Err(
                Error::invalid("Job receipt paths are reserved on the results disk").into(),
            );
        }
        let bytes = transfers
            .iter()
            .try_fold(0_u64, |sum, (f, _)| sum.checked_add(f.bytes))
            .ok_or_else(|| Error::invalid("The export size exceeds the supported range"))?;
        let mut files = Vec::with_capacity(transfers.len());
        let mut artifacts = ArtifactInventory::default();
        for (artifact, path) in transfers {
            let file = DiskPath {
                disk: output.disk.clone(),
                path,
            };
            if let Err(cause) = before_deadline(
                deadline,
                source.copy_to_disk_as(destination, &artifact.path, &file.path),
            )
            .await
            {
                return Err(DiskPublicationError::new(file, files, cause).into());
            }
            artifacts.0.push(artifact.with_path(file.clone()));
            files.push(file);
        }
        Ok(DiskExportResult {
            artifacts,
            output: output.clone(),
            bytes,
            files,
            playback: None,
        })
    }
}

async fn before_deadline<T>(
    deadline: Option<tokio::time::Instant>,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    match deadline {
        Some(limit) => tokio::time::timeout_at(limit, work)
            .await
            .map_err(|_| Error::Timeout("queued export"))?,
        None => work.await,
    }
}

fn receipt_path(id: JobId) -> String {
    format!("ffmpeg/jobs/{id}.json")
}

/// The worker retries processing and storage errors with Laravel's native retry policy.
/// Configure a shared cache store when workers run in separate processes so duplicate deliveries
/// share the same lock. Completed receipts suppress later deliveries of the same job ID.
#[derive(Debug, Clone, Queueable, Serialize, Deserialize)]
pub struct ExportJob {
    plan: Sealed<ExportPlan>,
}

impl ExportJob {
    /// Wraps a plan in a job. The serialized payload holds the plan encrypted with the application key.
    pub fn new(plan: ExportPlan) -> Self {
        Self { plan: Sealed(plan) }
    }

    /// Use the provider's placement defaults, which the pending dispatch can override. Awaiting
    /// it returns `Some(JobId)`, because export jobs aren't unique.
    pub fn dispatch(self) -> PendingDispatch<Self> {
        let config = current_config();
        let mut pending = queue::dispatch(self);
        if let Some(connection) = config.queue_connection {
            pending = pending.on_connection(connection);
        }
        if let Some(queue) = config.queue {
            pending = pending.on_queue(queue);
        }
        pending
    }

    /// Runs the job in the current process through Laravel's synchronous dispatch.
    pub async fn dispatch_sync(self) -> Result<()> {
        queue::dispatch_sync(self).await
    }

    /// Returns the plan the job runs, such as to check its destination in a queue fake assertion.
    #[must_use]
    pub fn plan(&self) -> &ExportPlan {
        &self.plan.0
    }
}

impl Job for ExportJob {
    const NAME: &'static str = "laravel-ffmpeg.export.v1";

    fn options() -> JobOptions {
        export_job_options()
    }

    async fn handle(self, attempt: &Attempt) -> Result<()> {
        let service = ::laravel::resolve::<MediaService>().await?;
        with_export_lock(&format!("job:{}", attempt.id()), async {
            if matches!(
                service.result(attempt.id()).await?,
                Some(JobResult::Completed { .. })
            ) {
                return Ok(());
            }
            let run = QueuedAttempt {
                job_id: attempt.id(),
                number: attempt.number(),
            };
            service.run(&self.plan.0, Some(run)).await?;
            Ok(())
        })
        .await
    }

    async fn failed(self, error: &::laravel::Error, attempt: &Attempt) -> Result<()> {
        let service = ::laravel::resolve::<MediaService>().await?;
        with_export_lock(&format!("job:{}", attempt.id()), async {
            if matches!(
                service.result(attempt.id()).await?,
                Some(JobResult::Completed { .. })
            ) {
                return Ok(());
            }
            service
                .record(
                    attempt.id(),
                    JobResult::Failed {
                        attempt: attempt.number(),
                        output: self.plan.0.0.output,
                        published: DiskPublicationError::published_from(error).to_vec(),
                    },
                )
                .await
        })
        .await
    }
}

register_job!(ExportJob);

/// Keep the worker's lease alive during long encodes and stop publication on loss of ownership.
/// Workers on different machines need a shared cache store and a shared results disk.
pub(crate) async fn with_export_lock<T>(
    key: &str,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    let lock = cache::lock(&format!("laravel-ffmpeg:{key}"), 2.minutes())?;
    lock.block(export_job_timeout()).get(|| async {
        tokio::pin!(work);
        loop {
            tokio::select! {
                result = &mut work => return result,
                () = tokio::time::sleep(Duration::from_secs(30)) => {
                    if !lock.refresh().await? { return Err(Error::invalid("Lost export publication lock").into()); }
                }
            }
        }
    }).await
}

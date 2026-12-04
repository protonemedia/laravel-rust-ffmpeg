use regex::Regex;
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, LazyLock, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

/// The result type of this crate's operations, with [`Error`] as the error.
pub type Result<T> = std::result::Result<T, Error>;

/// Errors returned by media operations, from validation through publication.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// Returned when the package rejects a setting, option, path or input, or when an
    /// encoded output fails validation. The message describes the problem.
    #[error("{0}")]
    Invalid(String),
    /// Returned for filesystem and process I/O failures, including a binary that cannot be launched.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// Returned when JSON cannot be parsed or written, such as FFprobe output or a stored inventory.
    #[error("Invalid media JSON: {0}")]
    Json(#[from] serde_json::Error),
    /// Returned when FFmpeg or FFprobe exits with a nonzero status.
    #[error("{tool} failed ({code:?}): {diagnostics}")]
    Process {
        /// File name of the binary that failed, such as `ffmpeg`.
        tool: String,
        /// Exit status code, or `None` when the platform reports none.
        code: Option<i32>,
        /// The last 64 KiB of the process's standard error, redacted when
        /// [`Config::redact_credentials`] is enabled.
        diagnostics: String,
    },
    /// Returned when a time limit expires. The field names the limit, such as `process`,
    /// `idle` or `operation`.
    #[error("The media operation exceeded its {0} timeout")]
    Timeout(&'static str),
    /// Returned on Unix when a signal terminates FFmpeg or FFprobe.
    #[error("{tool} was interrupted by signal {signal}")]
    Interrupted {
        /// File name of the binary that was terminated, such as `ffmpeg`.
        tool: String,
        /// Number of the signal that terminated the process, such as `9` for `SIGKILL`.
        signal: i32,
    },
    /// Returned when a cancellation check, such as [`Ffmpeg::cancel_when`], requests a stop.
    #[error("The media operation was cancelled")]
    Cancelled,
    /// Returned when publishing an output fails after earlier outputs reached their destinations.
    #[error("Publication failed after writing {published:?}: {source}")]
    Publication {
        /// Destinations written before the failure. These files remain in place.
        published: Vec<PathBuf>,
        /// The error that stopped publication.
        #[source]
        source: Box<Error>,
    },
    /// Returned when FFmpeg writes a malformed `-progress` record, such as an unknown
    /// terminator or a record line longer than 8192 bytes.
    #[error("Invalid FFmpeg progress record during {phase}: {reason}")]
    Progress {
        /// Phase of the pass that produced the record.
        phase: ProgressPhase,
        /// Short description of what was wrong with the record.
        reason: &'static str,
    },
    /// Returned when a process writes more than [`Config::max_output_bytes`] to standard
    /// output. The field holds that limit in bytes.
    #[error("Process output exceeded the configured limit of {0} bytes")]
    OutputLimit(usize),
    /// Returned when a binary does not report release 9.0 or later, or when FFmpeg and
    /// FFprobe report different releases.
    #[error("Binary version check failed: {0}")]
    Version(String),
}

impl Error {
    /// Creates an [`Error::Invalid`] with this message.
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::Invalid(message.into())
    }
}

/// Binary paths, process limits and safety settings for an [`Ffmpeg`] engine.
/// [`Config::default`] reads several of them from environment variables.
#[derive(Clone, Debug)]
pub struct Config {
    /// Path or command name of the FFmpeg binary. Defaults to `FFMPEG_BINARIES`, or
    /// `ffmpeg` looked up on the `PATH`.
    pub ffmpeg: PathBuf,
    /// Path or command name of the FFprobe binary. Defaults to `FFPROBE_BINARIES`, or
    /// `ffprobe` looked up on the `PATH`.
    pub ffprobe: PathBuf,
    /// Thread count passed to FFmpeg's `-threads` option for each run and output, unless the
    /// output options set `-threads`. `None` lets FFmpeg choose. Defaults to 12.
    pub threads: Option<u32>,
    /// Checks before running a binary that FFmpeg and FFprobe report the same release,
    /// 9.0 or later. Defaults to `true`; `FFMPEG_VERIFY_VERSION=false` turns it off.
    pub verify_version: bool,
    /// Limits caller-supplied input, output and global options to the package's allowlists.
    /// Defaults to `true`. Package-controlled flags such as `-i` and `-map` stay reserved either way.
    pub restrict_options: bool,
    /// Replaces HTTP(S) and RTSP URLs with `[url]` and removes URL credentials and sensitive
    /// query values from diagnostics and process summaries. Defaults to `true`;
    /// `FFMPEG_REDACT_CREDENTIALS` set to `0`, `false` or `off` turns it off.
    pub redact_credentials: bool,
    /// Maximum run time of each FFmpeg or FFprobe process; `None` disables it. Defaults to
    /// one hour. HTTP downloads use it as well, capped at 60 seconds.
    pub timeout: Option<Duration>,
    /// Stops a process that writes nothing to stdout or stderr for this long; `None`
    /// disables it. Defaults to `None`. When set, FFmpeg also writes `-progress` records.
    pub idle_timeout: Option<Duration>,
    /// Directory in which private workspaces are created. Defaults to
    /// `FFMPEG_TEMPORARY_FILES_ROOT`, or the system temporary directory.
    pub temporary_files_root: PathBuf,
    /// Maximum number of bytes captured from one process's standard output; more fails with
    /// [`Error::OutputLimit`]. Defaults to 16 MiB.
    pub max_output_bytes: usize,
}

impl Default for Config {
    fn default() -> Self {
        let flag = |name, default| {
            std::env::var(name).map_or(default, |v| {
                !matches!(v.to_ascii_lowercase().as_str(), "0" | "false" | "off")
            })
        };
        Self {
            ffmpeg: std::env::var_os("FFMPEG_BINARIES")
                .unwrap_or_else(|| "ffmpeg".into())
                .into(),
            ffprobe: std::env::var_os("FFPROBE_BINARIES")
                .unwrap_or_else(|| "ffprobe".into())
                .into(),
            threads: Some(12),
            verify_version: flag("FFMPEG_VERIFY_VERSION", true),
            restrict_options: true,
            redact_credentials: flag("FFMPEG_REDACT_CREDENTIALS", true),
            timeout: Some(Duration::from_secs(3600)),
            idle_timeout: None,
            temporary_files_root: std::env::var_os("FFMPEG_TEMPORARY_FILES_ROOT")
                .map_or_else(std::env::temp_dir, PathBuf::from),
            max_output_bytes: 16 * 1024 * 1024,
        }
    }
}

/// The current stage of an operation. Two-pass encoding reports two encoding passes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProgressPhase {
    /// Preparing the private workspace and staged inputs.
    Staging,
    /// Reading the inputs' streams with FFprobe before encoding.
    Probing,
    /// Running an FFmpeg measurement pass, such as loudness or volume analysis.
    Analysis,
    /// Running an FFmpeg encoding pass. This is the default phase.
    #[default]
    Encoding,
    /// Checking the encoded files before publication.
    Validation,
    /// Copying the validated files to their destinations.
    Publication,
}

impl fmt::Display for ProgressPhase {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Staging => "staging",
            Self::Probing => "probing",
            Self::Analysis => "analysis",
            Self::Encoding => "encoding",
            Self::Validation => "validation",
            Self::Publication => "publication",
        })
    }
}

/// One update for a progress observer. A phase change arrives as a record with only
/// the phase and pass set. FFmpeg records arrive at most every 100 ms, apart from the
/// end-of-pass record.
#[derive(Clone, Debug)]
pub struct Progress {
    /// The stage this update belongs to.
    pub phase: ProgressPhase,
    /// Number of frames FFmpeg has output in this pass, when reported.
    pub frame: Option<u64>,
    /// Furthest observed output timestamp in the current pass, or zero before the first timestamp.
    pub time: Duration,
    /// Elapsed media time for this record. Phase transitions and unknown timestamps have no elapsed time.
    pub elapsed_seconds: Option<f64>,
    /// Completion of the current pass from 0 to 100, known only when the input duration
    /// could be estimated.
    pub percentage: Option<f64>,
    /// Estimated seconds left in the current pass, from the remaining media time and the speed.
    pub remaining_seconds: Option<f64>,
    /// Frames per second the encoder is processing, as reported by FFmpeg.
    pub fps: Option<f64>,
    /// Processing speed as a multiple of real time, such as `2.0` for twice real time.
    pub speed: Option<f64>,
    /// True for FFmpeg's end-of-pass record. Validation and publication may still follow.
    pub finished: bool,
    /// Number of the current pass, starting at 1.
    pub pass: usize,
    /// Number of passes in this run: 2 for two-pass encoding, otherwise 1.
    pub total_passes: usize,
}

impl Default for Progress {
    fn default() -> Self {
        Self {
            phase: ProgressPhase::Encoding,
            frame: None,
            time: Duration::ZERO,
            elapsed_seconds: None,
            percentage: None,
            remaining_seconds: None,
            fps: None,
            speed: None,
            finished: false,
            pass: 1,
            total_passes: 1,
        }
    }
}
impl Progress {
    /// Returns `true` when this update belongs to [`ProgressPhase::Encoding`].
    pub fn is_encoding(&self) -> bool {
        self.phase == ProgressPhase::Encoding
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ProgressPass {
    pub(crate) phase: ProgressPhase,
    duration: Option<f64>,
    pass: usize,
    total_passes: usize,
}
impl ProgressPass {
    fn single(phase: ProgressPhase) -> Self {
        Self {
            phase,
            duration: None,
            pass: 1,
            total_passes: 1,
        }
    }
    fn marker(self) -> Progress {
        Progress {
            phase: self.phase,
            pass: self.pass,
            total_passes: self.total_passes,
            ..Progress::default()
        }
    }
}

/// Diagnostic record for one completed child process, including unsuccessful exits.
#[derive(Clone, Debug)]
pub struct ProcessSummary {
    /// The binary's file name followed by its arguments, with URLs redacted when
    /// [`Config::redact_credentials`] is enabled.
    pub command: Vec<String>,
    /// Wall-clock time from launch to exit.
    pub elapsed: Duration,
    /// Exit status code, or `None` when a signal terminated the process.
    pub exit_code: Option<i32>,
    /// The last 64 KiB of standard error, redacted like [`Error::Process`] diagnostics.
    pub diagnostics: String,
}

/// Captured output of a successful FFmpeg or FFprobe run.
#[derive(Debug)]
pub struct ProcessOutput {
    /// Wall-clock time from launch to exit.
    pub elapsed: Duration,
    /// Everything the process wrote to standard output, at most [`Config::max_output_bytes`].
    pub stdout: Vec<u8>,
    /// The last 64 KiB of standard error, decoded lossily as UTF-8 and redacted when
    /// [`Config::redact_credentials`] is enabled. FFmpeg writes its measurements here.
    pub stderr: String,
}

struct VersionCache {
    bins: (PathBuf, PathBuf),
    output: (String, String),
}

type Observer = dyn Fn(&Progress) + Send + Sync;
type ProcessListener = dyn Fn(&ProcessSummary) + Send + Sync;
type Cancel = dyn Fn() -> bool + Send + Sync;

/// Runs the FFmpeg and FFprobe binaries and opens media for processing. Builder methods
/// such as [`Ffmpeg::on_progress`] return a configured copy; clones share the cached
/// version check.
#[derive(Clone)]
pub struct Ffmpeg {
    /// Binary paths and limits used by every process this engine starts.
    pub config: Config,
    versions: Arc<Mutex<Option<VersionCache>>>,
    progress: Option<Arc<Observer>>,
    listener: Option<Arc<ProcessListener>>,
    cancel: Option<Arc<Cancel>>,
    deadline: Option<Instant>,
    #[cfg(feature = "laravel")]
    pub(crate) fake: crate::testing::Hook,
}

impl fmt::Debug for Ffmpeg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ffmpeg")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl Default for Ffmpeg {
    fn default() -> Self {
        Self::new(Config::default())
    }
}

impl Ffmpeg {
    /// Creates an engine with this configuration and no progress observer, process
    /// listener, cancellation check or deadline.
    pub fn new(config: Config) -> Self {
        Self {
            config,
            versions: Default::default(),
            progress: None,
            listener: None,
            cancel: None,
            deadline: None,
            #[cfg(feature = "laravel")]
            fake: Default::default(),
        }
    }

    /// Whether a test replaced this engine's binaries with a fake.
    #[cfg(feature = "laravel")]
    fn faked(&self) -> bool {
        self.fake.active().is_some()
    }

    #[cfg(not(feature = "laravel"))]
    fn faked(&self) -> bool {
        false
    }

    /// Calls `callback` with the phase changes and FFmpeg progress of every operation on this
    /// engine, replacing an earlier observer. With an observer, FFmpeg runs with
    /// `-progress pipe:2` and exports probe local inputs to estimate a percentage.
    #[must_use]
    pub fn on_progress(mut self, callback: impl Fn(&Progress) + Send + Sync + 'static) -> Self {
        self.progress = Some(Arc::new(callback));
        self
    }

    pub(crate) fn report_phase(&self, phase: ProgressPhase) -> Result<()> {
        self.notify_pass(ProgressPass::single(phase))
    }

    fn notify_pass(&self, pass: ProgressPass) -> Result<()> {
        self.check()?;
        if let Some(notify) = &self.progress {
            notify(&pass.marker());
            self.check()?;
        }
        Ok(())
    }

    /// Probe regular local inputs for an estimate only when someone is observing progress.
    /// Network streams, cameras, and pipes may be unbounded and are never opened a second time here.
    pub(crate) fn progress_duration(&self, media: &crate::Media) -> Result<Option<f64>> {
        self.input_durations(std::iter::once(media))
    }

    pub(crate) fn input_durations<'a>(
        &self,
        inputs: impl IntoIterator<Item = &'a crate::Media>,
    ) -> Result<Option<f64>> {
        if self.progress.is_none() {
            return Ok(None);
        }
        let mut longest = 0_f64;
        for media in inputs {
            if !media.local_path().is_some_and(|p| p.is_file()) {
                return Ok(None);
            }
            let metadata = media.probe()?;
            if !metadata.has_audio() && !metadata.has_video() {
                continue;
            }
            let Some(duration) = metadata.duration().filter(|v| *v > 0.) else {
                return Ok(None);
            };
            longest = longest.max(duration);
        }
        Ok((longest > 0.).then_some(longest))
    }

    /// Receive a process summary after each exit. An operation may involve multiple probes and encodes.
    #[must_use]
    pub fn on_process(
        mut self,
        callback: impl Fn(&ProcessSummary) + Send + Sync + 'static,
    ) -> Self {
        self.listener = Some(Arc::new(callback));
        self
    }

    /// Collect the process summaries for one operation without sharing logs with concurrent operations.
    pub fn record<T>(
        &self,
        operation: impl FnOnce(&Self) -> Result<T>,
    ) -> (Result<T>, Vec<ProcessSummary>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let collector = log.clone();
        let listener = self.listener.clone();
        let engine = self.clone().on_process(move |summary| {
            if let Some(callback) = &listener {
                callback(summary);
            }
            collector
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(summary.clone());
        });
        let result = operation(&engine);
        let entries = std::mem::take(&mut *log.lock().unwrap_or_else(|e| e.into_inner()));
        (result, entries)
    }

    /// Adds a cancellation check, polled between steps and while a process runs. Once it returns
    /// `true`, the running process is killed and the operation fails with [`Error::Cancelled`].
    /// Earlier checks stay active.
    #[must_use]
    pub fn cancel_when(mut self, callback: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        let earlier = self.cancel.take();
        self.cancel = Some(Arc::new(move || {
            earlier.as_ref().is_some_and(|check| check()) || callback()
        }));
        self
    }

    /// One shared wall-clock deadline, including all subprocesses of a multi-pass job.
    #[must_use]
    pub fn with_deadline(mut self, deadline: Instant) -> Self {
        self.deadline = Some(
            self.deadline
                .map_or(deadline, |previous| previous.min(deadline)),
        );
        self
    }

    pub(crate) fn io_timeout(&self, maximum: Duration) -> Result<Duration> {
        self.check()?;
        let timeout = self.config.timeout.unwrap_or(maximum).min(maximum);
        Ok(self.deadline.map_or(timeout, |deadline| {
            timeout.min(deadline.saturating_duration_since(Instant::now()))
        }))
    }

    pub(crate) fn check(&self) -> Result<()> {
        if self.cancel.as_ref().is_some_and(|c| c()) {
            return Err(Error::Cancelled);
        }
        if self.deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(Error::Timeout("operation"));
        }
        Ok(())
    }

    /// Returns the `-version` output of FFmpeg and FFprobe, in that order. The output is
    /// cached per pair of binary paths. With [`Config::verify_version`], fails with
    /// [`Error::Version`] unless both report the same release, 9.0 or later.
    pub fn versions(&self) -> Result<(String, String)> {
        let bins = (self.config.ffmpeg.clone(), self.config.ffprobe.clone());
        // A fake's answers must not outlive the fake in the cache that the real binaries use.
        let faked = self.faked();
        let cached = self
            .versions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .filter(|cache| !faked && cache.bins == bins)
            .map(|cache| cache.output.clone());
        let output = if let Some(output) = cached {
            output
        } else {
            let version = |bin: &Path| -> Result<_> {
                let output = self.execute(bin, &["-version".into()], None, || Ok(()))?;
                Ok(String::from_utf8_lossy(&output.stdout).into_owned())
            };
            let output = (version(&bins.0)?, version(&bins.1)?);
            if !faked {
                *self.versions.lock().unwrap_or_else(|e| e.into_inner()) = Some(VersionCache {
                    bins,
                    output: output.clone(),
                });
            }
            output
        };
        if self.config.verify_version {
            let ffmpeg = release(&output.0, "ffmpeg")?;
            let ffprobe = release(&output.1, "ffprobe")?;
            if ffmpeg != ffprobe {
                return Err(Error::Version(format!(
                    "FFmpeg {ffmpeg} and FFprobe {ffprobe} must match"
                )));
            }
        }
        Ok(output)
    }

    fn verify(&self) -> Result<()> {
        self.check()?;
        if self.config.verify_version {
            self.versions()?;
        }
        Ok(())
    }

    /// Runs FFmpeg with exactly these arguments for an informational query, such as
    /// `-encoders`. Unlike [`Ffmpeg::run`], it adds no default flags, threads or progress.
    pub fn ffmpeg_info(&self, args: &[String]) -> Result<ProcessOutput> {
        self.verify()?;
        self.execute(&self.config.ffmpeg, args, None, || Ok(()))
    }

    /// Runs FFprobe with exactly these arguments and returns its raw output.
    pub fn run_probe(&self, args: &[String]) -> Result<ProcessOutput> {
        self.verify()?;
        self.execute(&self.config.ffprobe, args, None, || Ok(()))
    }

    /// Execute trusted, application-supplied FFmpeg arguments. For validated options, use a media builder.
    pub fn run(&self, args: &[String]) -> Result<ProcessOutput> {
        self.run_monitored(args, || Ok(()))
    }

    /// Runs FFmpeg like [`Ffmpeg::run`] and calls `tick` about every 100 ms while it runs.
    /// An error from `tick` stops the process and is returned.
    pub fn run_monitored(
        &self,
        args: &[String],
        tick: impl FnMut() -> Result<()>,
    ) -> Result<ProcessOutput> {
        self.run_in_pass(args, ProgressPass::single(ProgressPhase::Encoding), tick)
    }

    pub(crate) fn run_pass(
        &self,
        args: &[String],
        phase: ProgressPhase,
        duration: Option<f64>,
        pass: usize,
        total_passes: usize,
    ) -> Result<ProcessOutput> {
        let duration = duration.filter(|s| s.is_finite() && *s > 0.);
        self.run_in_pass(
            args,
            ProgressPass {
                phase,
                duration,
                pass,
                total_passes,
            },
            || Ok(()),
        )
    }

    fn run_in_pass(
        &self,
        args: &[String],
        pass: ProgressPass,
        tick: impl FnMut() -> Result<()>,
    ) -> Result<ProcessOutput> {
        self.notify_pass(pass)?;
        self.verify()?;
        let mut argv: Vec<String> = ["-hide_banner", "-nostdin", "-nostats", "-xerror", "-y"]
            .into_iter()
            .map(String::from)
            .collect();
        if self.progress.is_some() || self.config.idle_timeout.is_some() {
            argv.extend(["-progress".into(), "pipe:2".into()]);
        }
        if let Some(threads) = self.config.threads {
            argv.extend(["-threads".into(), threads.to_string()]);
        }
        argv.extend_from_slice(args);
        // FFmpeg can read large graphs from a file, avoiding platform argv limits.
        let mut graph_workspace = None;
        for i in 0..argv.len().saturating_sub(1) {
            if (matches!(
                argv[i].as_str(),
                "-filter_complex" | "-vf" | "-af" | "-filter"
            ) || argv[i].starts_with("-filter:"))
                && argv[i + 1].len() > 16384
            {
                if graph_workspace.is_none() {
                    graph_workspace = Some(crate::Workspace::new(self)?);
                }
                let path = graph_workspace
                    .as_ref()
                    .unwrap()
                    .path()
                    .join(format!("filter-{i}.txt"));
                std::fs::write(&path, &argv[i + 1])?;
                argv[i].insert(1, '/');
                argv[i + 1] = path
                    .to_str()
                    .ok_or_else(|| Error::invalid("Invalid filter file path"))?
                    .into();
            }
        }
        self.execute(&self.config.ffmpeg, &argv, Some(pass), tick)
    }

    /// Replaces every HTTP(S) and RTSP(S) URL in `text` with `[url]` when
    /// [`Config::redact_credentials`] is enabled. Otherwise returns the text unchanged.
    pub fn redact(&self, text: &str) -> String {
        if !self.config.redact_credentials {
            return text.into();
        }
        static URL: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r#"(?i)\b(?:https?|rtsps?)://[^\s'"><]+"#).unwrap());
        URL.replace_all(text, "[url]").into_owned()
    }

    /// Applies [`Ffmpeg::redact`] to each argument.
    pub fn redact_args(&self, args: &[String]) -> Vec<String> {
        args.iter().map(|arg| self.redact(arg)).collect()
    }

    fn execute(
        &self,
        binary: &Path,
        args: &[String],
        pass: Option<ProgressPass>,
        mut tick: impl FnMut() -> Result<()>,
    ) -> Result<ProcessOutput> {
        self.check()?;
        #[cfg(feature = "laravel")]
        if let Some(fake) = self.fake.active() {
            return self.answer_fake(&fake, binary, args, pass);
        }
        let mut command = Command::new(binary);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let mut child = Running(Some(command.spawn().map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("Could not launch the configured media binary: {e}"),
            )
        })?));
        let proc = child.0.as_mut().unwrap();
        let (sender, receiver) = mpsc::sync_channel(16);
        read_pipe(proc.stdout.take().unwrap(), true, sender.clone());
        read_pipe(proc.stderr.take().unwrap(), false, sender);
        let start = Instant::now();
        let mut last_output = start;
        let mut last_tick = None;
        let mut stdout = Vec::new();
        let mut diagnostics = VecDeque::new();
        let mut parser = pass
            .filter(|_| self.progress.is_some())
            .map(ProgressParser::new);
        let mut eof = false;
        let mut status = None;
        loop {
            self.check()?;
            if self.config.timeout.is_some_and(|t| start.elapsed() >= t) {
                return Err(Error::Timeout("process"));
            }
            if self
                .config
                .idle_timeout
                .is_some_and(|t| last_output.elapsed() >= t)
            {
                return Err(Error::Timeout("idle"));
            }
            if last_tick.is_none_or(|last: Instant| last.elapsed() >= Duration::from_millis(100)) {
                tick()?;
                last_tick = Some(Instant::now());
            }
            if !eof {
                match receiver.recv_timeout(Duration::from_millis(20)) {
                    Ok((is_stdout, data)) => {
                        let data = data?;
                        last_output = Instant::now();
                        if is_stdout {
                            if data.len()
                                > self.config.max_output_bytes.saturating_sub(stdout.len())
                            {
                                return Err(Error::OutputLimit(self.config.max_output_bytes));
                            }
                            stdout.extend_from_slice(&data);
                        } else {
                            const KEEP: usize = 65536;
                            let remove = (diagnostics.len() + data.len()).saturating_sub(KEEP);
                            diagnostics.drain(..remove.min(diagnostics.len()));
                            diagnostics.extend(data.iter().copied());
                            if let Some(parser) = &mut parser {
                                parser.push(&data)?;
                            }
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => eof = true,
                    Err(mpsc::RecvTimeoutError::Timeout) => (),
                }
            } else if status.is_none() {
                thread::sleep(Duration::from_millis(10));
            }
            if let Some(parser) = &mut parser
                && let Some(callback) = &self.progress
            {
                if eof {
                    parser.finish()?;
                }
                parser.notify(callback.as_ref(), eof);
                self.check()?;
            }
            if status.is_none() {
                status = child.0.as_mut().unwrap().try_wait()?;
            }
            if let Some(exit) = status
                && eof
            {
                child.0.take();
                let mut stderr =
                    self.redact(&String::from_utf8_lossy(diagnostics.make_contiguous()));
                if self.config.redact_credentials {
                    // Some protocols log a query value or username separately from the URL.
                    for url in args
                        .iter()
                        .filter_map(|s| url::Url::parse(s).ok())
                        .filter(|u| matches!(u.scheme(), "http" | "https" | "rtsp" | "rtsps"))
                    {
                        for value in [Some(url.username()), url.password()]
                            .into_iter()
                            .flatten()
                            .filter(|v| !v.is_empty())
                        {
                            stderr = stderr.replace(value, "[redacted]");
                        }
                        for (key, value) in url.query_pairs() {
                            if !value.is_empty()
                                && (value.len() >= 16
                                    || ["token", "key", "pass", "auth", "sig", "credential"]
                                        .iter()
                                        .any(|k| key.to_ascii_lowercase().contains(k)))
                            {
                                stderr = stderr.replace(value.as_ref(), "[redacted]");
                            }
                        }
                    }
                }
                #[cfg(unix)]
                let signal = std::os::unix::process::ExitStatusExt::signal(&exit);
                #[cfg(not(unix))]
                let signal = None;
                return self.conclude(
                    binary,
                    args,
                    start.elapsed(),
                    (exit.code(), signal),
                    stdout,
                    stderr,
                );
            }
        }
    }

    /// Reports an exited process to the listener and turns its exit status into the result.
    fn conclude(
        &self,
        binary: &Path,
        args: &[String],
        elapsed: Duration,
        (code, signal): (Option<i32>, Option<i32>),
        stdout: Vec<u8>,
        stderr: String,
    ) -> Result<ProcessOutput> {
        let tool = || {
            binary
                .file_name()
                .unwrap_or(binary.as_os_str())
                .to_string_lossy()
                .into_owned()
        };
        if let Some(listener) = &self.listener {
            let mut command = vec![tool()];
            command.extend(self.redact_args(args));
            listener(&ProcessSummary {
                command,
                elapsed,
                exit_code: code,
                diagnostics: stderr.clone(),
            });
        }
        if let Some(signal) = signal {
            return Err(Error::Interrupted {
                tool: tool(),
                signal,
            });
        }
        if code != Some(0) {
            return Err(Error::Process {
                tool: tool(),
                code,
                diagnostics: stderr,
            });
        }
        Ok(ProcessOutput {
            stdout,
            stderr,
            elapsed,
        })
    }

    /// Answers a command from the active fake instead of starting a process. An encoding
    /// reports 0, 50 and 100 percent to the progress observer.
    #[cfg(feature = "laravel")]
    fn answer_fake(
        &self,
        fake: &crate::testing::Recording,
        binary: &Path,
        args: &[String],
        pass: Option<ProgressPass>,
    ) -> Result<ProcessOutput> {
        use crate::testing::Exit;
        let ffprobe = binary == self.config.ffprobe && binary != self.config.ffmpeg;
        let answer = fake.answer(self, ffprobe, args, pass.map(|p| p.phase))?;
        if answer.stdout.len() > self.config.max_output_bytes {
            return Err(Error::OutputLimit(self.config.max_output_bytes));
        }
        if let (Some(pass), Some(observer), Some(duration)) =
            (pass, &self.progress, answer.duration)
        {
            for fraction in [0., 0.5, 1.] {
                let elapsed = duration * fraction;
                observer(&Progress {
                    time: Duration::from_secs_f64(elapsed),
                    elapsed_seconds: Some(elapsed),
                    percentage: Some(fraction * 100.),
                    finished: fraction == 1.,
                    ..pass.marker()
                });
                self.check()?;
            }
        }
        let status = match answer.exit {
            Exit::Code(code) => (Some(code), None),
            Exit::Signal(signal) => (None, Some(signal)),
            Exit::Timeout => return Err(Error::Timeout("process")),
        };
        let stderr = self.redact(&answer.stderr);
        self.conclude(binary, args, Duration::ZERO, status, answer.stdout, stderr)
    }
}

/// A time-altering filter makes an estimate based on container duration unreliable.
pub(crate) fn changes_duration(filter: &str) -> bool {
    filter
        .split(',')
        .map(|part| part.trim().split(['=', '@']).next().unwrap_or(""))
        .any(|name| {
            matches!(
                name,
                "adelay"
                    | "atempo"
                    | "setpts"
                    | "asetpts"
                    | "trim"
                    | "atrim"
                    | "tpad"
                    | "apad"
                    | "loop"
                    | "aloop"
                    | "concat"
            )
        })
}

fn release<'a>(output: &'a str, tool: &str) -> Result<&'a str> {
    static VERSION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(ffmpeg|ffprobe) version n?([0-9]+\.[0-9]+(?:\.[0-9]+)?)(?:\s|-|$)").unwrap()
    });
    if let Some(c) = VERSION.captures(output)
        && &c[1] == tool
    {
        let version = c.get(2).unwrap().as_str();
        if version
            .split('.')
            .next()
            .and_then(|v| v.parse::<u32>().ok())
            .is_some_and(|v| v >= 9)
        {
            return Ok(version);
        }
    }
    Err(Error::Version(format!(
        "{tool} must report release 9.0 or later"
    )))
}

type Chunk = (bool, io::Result<Vec<u8>>);

fn read_pipe(
    mut reader: impl Read + Send + 'static,
    stdout: bool,
    sender: mpsc::SyncSender<Chunk>,
) {
    thread::spawn(move || {
        let mut buf = [0; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if sender.send((stdout, Ok(buf[..n].to_vec()))).is_err() {
                        break;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    let _ = sender.send((stdout, Err(e)));
                    break;
                }
            }
        }
    });
}

struct Running(Option<Child>);

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(child) = self.0.as_mut() {
            #[cfg(unix)]
            {
                // The child was launched in its own process group. Its descendants may hold both pipes open.
                #[expect(unsafe_code, reason = "libc::kill has no safe wrapper in std")]
                unsafe {
                    libc::kill(-(child.id() as i32), libc::SIGKILL);
                }
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

struct ProgressParser {
    pass: ProgressPass,
    line: Vec<u8>,
    skip_diagnostic: bool,
    block: BTreeMap<String, String>,
    furthest: Duration,
    pending: Option<Progress>,
    last_delivery: Option<Instant>,
}

impl ProgressParser {
    fn new(pass: ProgressPass) -> Self {
        Self {
            pass,
            line: Vec::new(),
            skip_diagnostic: false,
            block: BTreeMap::new(),
            furthest: Duration::ZERO,
            pending: None,
            last_delivery: None,
        }
    }

    fn push(&mut self, bytes: &[u8]) -> Result<()> {
        for &byte in bytes {
            if byte == b'\n' {
                if !self.skip_diagnostic {
                    self.record_line()?;
                }
                self.line.clear();
                self.skip_diagnostic = false;
            } else if !self.skip_diagnostic {
                if self.line.len() >= 8192 {
                    // stderr also contains ordinary FFmpeg diagnostics, which may contain a very long filter string.
                    if [
                        b"frame=".as_slice(),
                        b"fps=",
                        b"out_time_us=",
                        b"speed=",
                        b"progress=",
                    ]
                    .iter()
                    .any(|key| self.line.starts_with(key))
                    {
                        return Err(Error::Progress {
                            phase: self.pass.phase,
                            reason: "record exceeds 8192 bytes",
                        });
                    }
                    self.skip_diagnostic = true;
                } else {
                    self.line.push(byte);
                }
            }
        }
        Ok(())
    }

    fn record_line(&mut self) -> Result<()> {
        let line = String::from_utf8_lossy(&self.line);
        let Some((key, value)) = line.trim_end().split_once('=') else {
            return Ok(());
        };
        match key {
            "frame" | "fps" | "out_time_us" | "speed" => {
                self.block.insert(key.into(), value.trim().into());
            }
            "progress" => {
                let finished = match value {
                    "end" => true,
                    "continue" => false,
                    _ => {
                        return Err(Error::Progress {
                            phase: self.pass.phase,
                            reason: "unknown record terminator",
                        });
                    }
                };
                let val = |key| self.block.get(key).map(String::as_str);
                let number = |text: &str| text.parse::<f64>().ok().filter(|n| n.is_finite());
                let elapsed = val("out_time_us")
                    .and_then(|v| v.parse::<i64>().ok())
                    .map(|us| {
                        self.furthest = self.furthest.max(Duration::from_micros(us.max(0) as u64));
                        self.furthest.as_secs_f64()
                    });
                let speed = val("speed")
                    .and_then(|v| number(v.strip_suffix('x').unwrap_or(v)))
                    .filter(|n| *n > 0.);
                let timing = elapsed.zip(self.pass.duration);
                self.pending = Some(Progress {
                    frame: val("frame").and_then(|v| v.parse().ok()),
                    fps: val("fps").and_then(number).filter(|n| *n >= 0.),
                    time: self.furthest,
                    elapsed_seconds: elapsed,
                    speed,
                    percentage: timing
                        .map(|(elapsed, duration)| (elapsed / duration * 100.).clamp(0., 100.)),
                    remaining_seconds: timing
                        .zip(speed)
                        .map(|((elapsed, duration), speed)| (duration - elapsed).max(0.) / speed)
                        .filter(|v| v.is_finite()),
                    finished,
                    ..self.pass.marker()
                });
                self.block.clear();
            }
            _ => (),
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        if !self.skip_diagnostic && !self.line.is_empty() {
            self.record_line()?;
        }
        self.line.clear();
        Ok(())
    }

    fn notify(&mut self, observer: &Observer, final_read: bool) {
        if let Some(report) = &self.pending
            && (final_read
                || report.finished
                || self
                    .last_delivery
                    .is_none_or(|t| t.elapsed() >= Duration::from_millis(100)))
        {
            observer(report);
            self.pending = None;
            self.last_delivery = Some(Instant::now());
        }
    }
}

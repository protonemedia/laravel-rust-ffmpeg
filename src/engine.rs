use regex::Regex;
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, LazyLock, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("Invalid media JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("{tool} failed ({code:?}): {diagnostics}")]
    Process {
        tool: String,
        code: Option<i32>,
        diagnostics: String,
    },
    #[error("The media operation exceeded its {0} timeout")]
    Timeout(&'static str),
    #[error("{tool} was interrupted by signal {signal}")]
    Interrupted { tool: String, signal: i32 },
    #[error("The media operation was cancelled")]
    Cancelled,
    #[error("Publication failed after writing {published:?}: {source}")]
    Publication {
        published: Vec<PathBuf>,
        #[source]
        source: Box<Error>,
    },
    #[error("Invalid FFmpeg progress record during {phase}: {reason}")]
    Progress {
        phase: ProgressPhase,
        reason: &'static str,
    },
    #[error("Process output exceeded the configured limit of {0} bytes")]
    OutputLimit(usize),
    #[error("Binary version check failed: {0}")]
    Version(String),
}

impl Error {
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::Invalid(message.into())
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
    pub threads: Option<u32>,
    pub verify_version: bool,
    pub restrict_options: bool,
    pub redact_credentials: bool,
    pub timeout: Option<Duration>,
    pub idle_timeout: Option<Duration>,
    pub temporary_files_root: PathBuf,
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
            redact_credentials: flag("FFMPEG_REDACT_CREDENTIALS", false),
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
    Staging,
    Probing,
    Analysis,
    #[default]
    Encoding,
    Validation,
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

#[derive(Clone, Debug)]
pub struct Progress {
    pub phase: ProgressPhase,
    pub frame: Option<u64>,
    /// Furthest observed output timestamp in the current pass, or zero before the first timestamp.
    pub time: Duration,
    /// Elapsed media time for this record. Phase transitions and unknown timestamps have no elapsed time.
    pub elapsed_seconds: Option<f64>,
    pub percentage: Option<f64>,
    pub remaining_seconds: Option<f64>,
    pub fps: Option<f64>,
    pub speed: Option<f64>,
    /// True for FFmpeg's end-of-pass record. Validation and publication may still follow.
    pub finished: bool,
    pub pass: usize,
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
    pub fn is_encoding(&self) -> bool {
        self.phase == ProgressPhase::Encoding
    }
}

#[derive(Clone, Copy)]
struct ProgressPass {
    phase: ProgressPhase,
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
    pub command: Vec<String>,
    pub elapsed: Duration,
    pub exit_code: Option<i32>,
    pub diagnostics: String,
}

#[derive(Debug)]
pub struct ProcessOutput {
    pub elapsed: Duration,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

struct VersionCache {
    bins: (PathBuf, PathBuf),
    output: (String, String),
}

type Observer = dyn Fn(&Progress) + Send + Sync;
type ProcessListener = dyn Fn(&ProcessSummary) + Send + Sync;
type Cancel = dyn Fn() -> bool + Send + Sync;

#[derive(Clone)]
pub struct Ffmpeg {
    pub config: Config,
    versions: Arc<Mutex<Option<VersionCache>>>,
    progress: Option<Arc<Observer>>,
    listener: Option<Arc<ProcessListener>>,
    cancel: Option<Arc<Cancel>>,
    deadline: Option<Instant>,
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
    pub fn new(config: Config) -> Self {
        Self {
            config,
            versions: Default::default(),
            progress: None,
            listener: None,
            cancel: None,
            deadline: None,
        }
    }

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

    pub fn versions(&self) -> Result<(String, String)> {
        let bins = (self.config.ffmpeg.clone(), self.config.ffprobe.clone());
        let cached = self
            .versions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .filter(|cache| cache.bins == bins)
            .map(|cache| cache.output.clone());
        let output = if let Some(output) = cached {
            output
        } else {
            let version = |bin: &Path| -> Result<_> {
                let output = self.execute(bin, &["-version".into()], None, || Ok(()))?;
                Ok(String::from_utf8_lossy(&output.stdout).into_owned())
            };
            let output = (version(&bins.0)?, version(&bins.1)?);
            *self.versions.lock().unwrap_or_else(|e| e.into_inner()) = Some(VersionCache {
                bins,
                output: output.clone(),
            });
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

    pub fn ffmpeg_info(&self, args: &[String]) -> Result<ProcessOutput> {
        self.verify()?;
        self.execute(&self.config.ffmpeg, args, None, || Ok(()))
    }

    pub fn run_probe(&self, args: &[String]) -> Result<ProcessOutput> {
        self.verify()?;
        self.execute(&self.config.ffprobe, args, None, || Ok(()))
    }

    /// Execute trusted, application-supplied FFmpeg arguments. For validated options, use a media builder.
    pub fn run(&self, args: &[String]) -> Result<ProcessOutput> {
        self.run_monitored(args, || Ok(()))
    }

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
        self.execute(
            &self.config.ffmpeg,
            &argv,
            self.progress.as_ref().map(|_| pass),
            tick,
        )
    }

    pub fn redact(&self, text: &str) -> String {
        if !self.config.redact_credentials {
            return text.into();
        }
        static URL: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r#"(?i)\b(?:https?|rtsps?)://[^\s'"><]+"#).unwrap());
        URL.replace_all(text, "[url]").into_owned()
    }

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
        let mut parser = pass.map(ProgressParser::new);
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
                let elapsed = start.elapsed();
                if let Some(listener) = &self.listener {
                    let mut command = vec![
                        binary
                            .file_name()
                            .unwrap_or(binary.as_os_str())
                            .to_string_lossy()
                            .into_owned(),
                    ];
                    command.extend(self.redact_args(args));
                    listener(&ProcessSummary {
                        command,
                        elapsed,
                        exit_code: exit.code(),
                        diagnostics: stderr.clone(),
                    });
                }
                #[cfg(unix)]
                {
                    use std::os::unix::process::ExitStatusExt;
                    if let Some(signal) = exit.signal() {
                        return Err(Error::Interrupted {
                            tool: binary
                                .file_name()
                                .unwrap_or(binary.as_os_str())
                                .to_string_lossy()
                                .into(),
                            signal,
                        });
                    }
                }
                if !exit.success() {
                    return Err(Error::Process {
                        tool: binary
                            .file_name()
                            .unwrap_or(binary.as_os_str())
                            .to_string_lossy()
                            .into(),
                        code: exit.code(),
                        diagnostics: stderr,
                    });
                }
                return Ok(ProcessOutput {
                    stdout,
                    stderr,
                    elapsed,
                });
            }
        }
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

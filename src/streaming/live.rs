use super::{keyframes, path_arg, push, read_playlist, validate_segment};
use crate::{Error, Media, Result, Workspace};
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// State of a live HLS session, reported in each [`LiveResult`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveStatus {
    /// The session is still publishing. Only the publish callback sees this state.
    Running,
    /// The source ended cleanly, and the playlist ends with `EXT-X-ENDLIST`.
    Completed,
    /// The stop handle or a cancellation callback ended the session. The last playlist stays
    /// playable without an end marker.
    Cancelled,
    /// The session timeout or the process deadline elapsed. The last playlist stays playable
    /// without an end marker.
    TimedOut,
}

/// A snapshot of a live session's published playlist window.
#[derive(Debug, Clone)]
pub struct LiveResult {
    /// Path of the published `index.m3u8` in the destination directory.
    pub playlist: PathBuf,
    /// Paths of the segments listed in the current playlist, oldest first.
    pub segments: Vec<PathBuf>,
    /// Session state when the snapshot was taken.
    pub status: LiveStatus,
    /// Number of FFmpeg runs so far, counting the first run and each reconnect.
    pub attempts: usize,
    /// Total segments published since the session started, including expired ones.
    pub published_segments: usize,
    /// Media sequence number of the oldest listed segment. `None` before the first segment.
    pub first_sequence: Option<usize>,
    /// Media sequence number of the newest listed segment. `None` before the first segment.
    pub last_sequence: Option<usize>,
}

type Callback = dyn Fn(&LiveResult) -> Result<()> + Send + Sync;

/// A live HLS publisher that encodes one H.264/AAC MPEG-TS rendition and updates a
/// sliding-window playlist while FFmpeg runs. Create one with [`Media::live_hls`].
pub struct LiveHls {
    media: Media,
    seconds: f64,
    window: usize,
    retries: usize,
    delay: Duration,
    reconnect_eof: bool,
    timeout: Option<Duration>,
    stopped: Arc<AtomicBool>,
    cancel: Option<Box<dyn Fn() -> bool + Send + Sync>>,
    callback: Option<Box<Callback>>,
}

/// A handle that stops a running [`LiveHls`] session from another thread.
#[derive(Debug, Clone)]
pub struct LiveStop(Arc<AtomicBool>);
impl LiveStop {
    /// Asks the session to stop. It ends with [`LiveStatus::Cancelled`] at its next check.
    pub fn stop(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

struct NamespaceLock(PathBuf);
impl Drop for NamespaceLock {
    fn drop(&mut self) {
        let _ = fs::remove_dir(&self.0);
    }
}

impl std::fmt::Debug for LiveHls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveHls")
            .field("media", &self.media)
            .field("seconds", &self.seconds)
            .field("window", &self.window)
            .field("retries", &self.retries)
            .field("delay", &self.delay)
            .field("reconnect_eof", &self.reconnect_eof)
            .field("timeout", &self.timeout)
            .field("stopped", &self.stopped)
            .field("cancel", &self.cancel.is_some())
            .field("callback", &self.callback.is_some())
            .finish()
    }
}

impl LiveHls {
    pub(super) fn new(media: Media, seconds: f64, window: usize) -> Self {
        Self {
            media,
            seconds,
            window,
            retries: 0,
            delay: Duration::ZERO,
            reconnect_eof: false,
            timeout: None,
            stopped: Default::default(),
            cancel: None,
            callback: None,
        }
    }
    /// Restarts FFmpeg up to `max` times (at most 10,000) after a process failure, waiting
    /// `delay` (at most an hour) before each restart. With `reconnect_on_eof`, a clean end of
    /// input also restarts. A restart continues the segment sequence and marks a discontinuity.
    /// Retries are disabled by default.
    #[must_use]
    pub fn retry(mut self, max: usize, delay: Duration, reconnect_on_eof: bool) -> Self {
        self.retries = max;
        self.delay = delay;
        self.reconnect_eof = reconnect_on_eof;
        self
    }
    /// Ends the session with [`LiveStatus::TimedOut`] once `duration` has elapsed. The
    /// duration must be positive. Without it, only the engine's deadline limits the session.
    #[must_use]
    pub fn timeout(mut self, duration: Duration) -> Self {
        self.timeout = Some(duration);
        self
    }
    /// Calls `cb` with a [`LiveStatus::Running`] snapshot after each playlist update, once the
    /// playlist and its segments are readable. An error from the callback stops the session.
    #[must_use]
    pub fn on_publish(
        mut self,
        cb: impl Fn(&LiveResult) -> Result<()> + Send + Sync + 'static,
    ) -> Self {
        self.callback = Some(Box::new(cb));
        self
    }
    /// Polls `cb` while the session runs, and ends it with [`LiveStatus::Cancelled`] when it
    /// returns `true`.
    #[must_use]
    pub fn cancel_when(mut self, cb: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        self.cancel = Some(Box::new(cb));
        self
    }
    /// Returns a handle that stops this session from another thread. Take it before calling
    /// [`LiveHls::run`], which consumes the builder.
    pub fn stop_handle(&self) -> LiveStop {
        LiveStop(self.stopped.clone())
    }

    fn check(&self, start: Instant) -> Result<()> {
        if self.stopped.load(Ordering::Relaxed) || self.cancel.as_ref().is_some_and(|c| c()) {
            return Err(Error::Cancelled);
        }
        if self.timeout.is_some_and(|d| start.elapsed() >= d) {
            return Err(Error::Timeout("live session"));
        }
        self.media.engine.check()
    }

    /// Publishes `index.m3u8` and its segments into `destination`, which must be empty, and
    /// blocks until the source ends, the session stops or it times out. Expired segments stay
    /// on disk for one more window for viewers reading the previous playlist. Source and
    /// storage failures return an error once applicable retries are exhausted.
    pub fn run(self, destination: impl AsRef<Path>) -> Result<LiveResult> {
        let dir = destination.as_ref();
        validate_segment(self.seconds)?;
        if !(2..=1000).contains(&self.window)
            || self.retries > 10000
            || self.delay > Duration::from_secs(3600)
            || self.timeout.is_some_and(|d| d.is_zero())
        {
            return Err(Error::invalid(
                "Invalid live HLS window, retry policy or timeout",
            ));
        }
        let start = Instant::now();
        fs::create_dir_all(dir)?;
        let lock = dir.join(".live-hls.lock");
        fs::create_dir(&lock)?;
        let _lock = NamespaceLock(lock.clone());
        for entry in fs::read_dir(dir)? {
            if entry?.path() != lock {
                return Err(Error::invalid(
                    "Live HLS requires an empty destination directory",
                ));
            }
        }
        let mut state = Session {
            window: self.window,
            dir,
            pending: VecDeque::new(),
            retained: VecDeque::new(),
            attempts: 0,
            next: 0,
            discontinuities: 0,
            target: self.seconds.ceil().max(1.) as u64,
        };
        let run = (|| -> Result<()> {
            self.check(start)?;
            self.media
                .engine
                .report_phase(crate::ProgressPhase::Staging)?;
            let workspace = Workspace::new(&self.media.engine)?;
            loop {
                state.attempts += 1;
                let start_number = state.next;
                let stage = workspace.path().join(format!("attempt-{}", state.attempts));
                fs::create_dir(&stage)?;
                let playlist = stage.join("local.m3u8");
                let input = self.media.input_args()?;
                let remote = input
                    .last()
                    .and_then(|v| url::Url::parse(v).ok())
                    .is_some_and(|u| matches!(u.scheme(), "http" | "https" | "rtsp"));
                let mut args = if remote { vec![] } else { vec!["-re".into()] };
                args.extend(input);
                push(&mut args, "-map", "0:v:0?");
                push(&mut args, "-map", "0:a:0?");
                args.extend(["-sn".into(), "-dn".into()]);
                push(&mut args, "-c:v", "libx264");
                push(&mut args, "-preset", "veryfast");
                push(&mut args, "-tune", "zerolatency");
                push(&mut args, "-c:a", "aac");
                push(&mut args, "-af", "aresample=async=1");
                keyframes(&mut args, "-force_key_frames", self.seconds);
                push(&mut args, "-flags:v", "+cgop");
                push(&mut args, "-f", "hls");
                push(&mut args, "-hls_time", self.seconds);
                // The staged playlist keeps 30 seconds beyond the window, so a slow poll or
                // publish callback does not lose segments before they are published.
                let staged = self.window + (30. / self.seconds).ceil() as usize;
                push(&mut args, "-hls_list_size", staged);
                push(&mut args, "-hls_delete_threshold", staged);
                push(&mut args, "-hls_flags", "delete_segments+temp_file");
                push(&mut args, "-start_number", start_number);
                push(
                    &mut args,
                    "-hls_segment_filename",
                    path_arg(&stage.join("segment-%012d.ts"))?,
                );
                args.push(path_arg(&playlist)?);
                let mut tick = || {
                    self.check(start)?;
                    state.poll(
                        &workspace,
                        &playlist,
                        start_number,
                        self.callback.as_deref(),
                    )?;
                    self.check(start)
                };
                let mut observer_error = None;
                let result = self.media.engine.run_monitored(&args, || {
                    if let Err(e) = tick() {
                        observer_error = Some(e);
                        return Err(Error::Cancelled);
                    }
                    Ok(())
                });
                if let Some(error) = observer_error {
                    return Err(error);
                }
                // After a fast exit the final playlist may have been renamed since the last tick.
                if result.is_ok() || matches!(result, Err(Error::Process { .. })) {
                    tick()?;
                }
                match result {
                    Ok(_) if !self.reconnect_eof || state.attempts > self.retries => {
                        self.media
                            .engine
                            .report_phase(crate::ProgressPhase::Validation)?;
                        if state.next == start_number {
                            return Err(Error::invalid("Live source produced no segments"));
                        }
                        self.media
                            .engine
                            .report_phase(crate::ProgressPhase::Publication)?;
                        state.publish(&workspace, true)?;
                        return Ok(());
                    }
                    Ok(_) => (),
                    Err(Error::Process { .. }) if state.attempts <= self.retries => (),
                    Err(error) => return Err(error),
                }
                fs::remove_dir_all(stage)?;
                let waiting = Instant::now();
                while waiting.elapsed() < self.delay {
                    self.check(start)?;
                    std::thread::sleep(
                        self.delay
                            .saturating_sub(waiting.elapsed())
                            .min(Duration::from_millis(50)),
                    );
                }
            }
        })();
        let status = match run {
            Ok(()) => LiveStatus::Completed,
            Err(Error::Timeout(_)) => LiveStatus::TimedOut,
            Err(Error::Cancelled) => LiveStatus::Cancelled,
            Err(e) => return Err(e),
        };
        Ok(state.snapshot(status))
    }
}

struct Entry {
    number: usize,
    duration: f64,
    name: String,
    discontinuity: bool,
}
struct Session<'a> {
    window: usize,
    dir: &'a Path,
    pending: VecDeque<Entry>,
    retained: VecDeque<String>,
    attempts: usize,
    next: usize,
    discontinuities: usize,
    target: u64,
}

impl Session<'_> {
    fn snapshot(&self, status: LiveStatus) -> LiveResult {
        LiveResult {
            playlist: self.dir.join("index.m3u8"),
            segments: self
                .pending
                .iter()
                .map(|s| self.dir.join(&s.name))
                .collect(),
            attempts: self.attempts,
            published_segments: self.next,
            first_sequence: self.pending.front().map(|v| v.number),
            last_sequence: self.pending.back().map(|v| v.number),
            status,
        }
    }
    fn poll(
        &mut self,
        workspace: &Workspace,
        path: &Path,
        start: usize,
        callback: Option<&Callback>,
    ) -> Result<()> {
        if !path.try_exists()? {
            return Ok(());
        }
        let text = read_playlist(path)?;
        let mut number = text
            .lines()
            .find_map(|s| s.strip_prefix("#EXT-X-MEDIA-SEQUENCE:"))
            .and_then(|v| v.parse::<usize>().ok())
            .ok_or_else(|| Error::invalid("Invalid live media sequence"))?;
        let mut duration = None;
        let mut expired = Vec::new();
        let mut changed = false;
        for line in text.lines() {
            if let Some(extinf) = line.strip_prefix("#EXTINF:") {
                duration = extinf.split(',').next().and_then(|v| v.parse::<f64>().ok());
            } else if !line.is_empty() && !line.starts_with('#') {
                let d = duration
                    .take()
                    .filter(|v| v.is_finite() && *v > 0.)
                    .ok_or_else(|| Error::invalid("Invalid live segment duration"))?;
                if line != format!("segment-{number:012}.ts")
                    || number < start
                    || number > self.next
                {
                    return Err(Error::invalid("Unexpected live segment or sequence gap"));
                }
                if number == self.next {
                    let source = path.parent().unwrap().join(line);
                    workspace.publish(&source, &self.dir.join(line))?;
                    self.pending.push_back(Entry {
                        number,
                        duration: d,
                        name: line.into(),
                        discontinuity: number == start && start > 0,
                    });
                    self.next += 1;
                    changed = true;
                    self.target = self.target.max(d.round() as u64);
                    if self.pending.len() > self.window {
                        let old = self.pending.pop_front().unwrap();
                        self.discontinuities += usize::from(old.discontinuity);
                        self.retained.push_back(old.name);
                        if self.retained.len() > self.window {
                            expired.push(self.retained.pop_front().unwrap());
                        }
                    }
                }
                number += 1;
            }
        }
        if changed {
            self.publish(workspace, false)?;
            for name in expired {
                fs::remove_file(self.dir.join(name))?;
            }
            if let Some(cb) = callback {
                cb(&self.snapshot(LiveStatus::Running))?;
            }
        }
        Ok(())
    }
    fn publish(&self, workspace: &Workspace, finished: bool) -> Result<()> {
        let first = self
            .pending
            .front()
            .ok_or_else(|| Error::invalid("Cannot publish an empty live window"))?;
        let mut lines = format!(
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:{}\n#EXT-X-MEDIA-SEQUENCE:{}\n#EXT-X-DISCONTINUITY-SEQUENCE:{}\n",
            self.target, first.number, self.discontinuities
        );
        for entry in &self.pending {
            if entry.discontinuity {
                lines.push_str("#EXT-X-DISCONTINUITY\n");
            }
            lines.push_str(&format!("#EXTINF:{:.6},\n{}\n", entry.duration, entry.name));
        }
        if finished {
            lines.push_str("#EXT-X-ENDLIST\n");
        }
        let local = workspace.path().join("published.m3u8");
        fs::write(&local, lines)?;
        workspace.publish(&local, &self.dir.join("index.m3u8"))
    }
}

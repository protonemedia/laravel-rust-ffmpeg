use crate::{Error, Ffmpeg, Result, Workspace};
use regex::Regex;
use reqwest::{blocking::Client, header::HeaderMap};
use std::fmt;
use std::fs::{self, File};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use url::Url;

/// Hardware decoding of an input, applied with [`Media::hardware_decoding`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HardwareDecoding {
    kind: String,
    device: Option<String>,
    output_format: Option<String>,
}
impl HardwareDecoding {
    /// Decodes with the hardware acceleration method `kind`, such as `cuda`, `vaapi` or `qsv`
    /// (`-hwaccel`).
    #[must_use]
    pub fn new(kind: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            device: None,
            output_format: None,
        }
    }
    /// Selects the device to decode on, such as `0` or `/dev/dri/renderD128`
    /// (`-hwaccel_device`).
    #[must_use]
    pub fn device(mut self, device: impl Into<String>) -> Self {
        self.device = Some(device.into());
        self
    }
    /// Keeps decoded frames in this format, such as `cuda`, so hardware filters and encoders
    /// can use them without a copy to system memory (`-hwaccel_output_format`).
    #[must_use]
    pub fn output_format(mut self, format: impl Into<String>) -> Self {
        self.output_format = Some(format.into());
        self
    }
}

#[derive(Clone, Hash)]
enum Source {
    File(PathBuf),
    Prepared {
        path: PathBuf,
        label: &'static str,
    },
    Url(Url),
    Rtsp {
        url: Url,
        transport: String,
        timeout_us: u64,
    },
    Live(Url),
}

/// An input opened by an [`Ffmpeg`] engine: a local file, a URL, a camera, or a prepared
/// download, image sequence or concat list. Clones keep a prepared input's private
/// workspace alive until the last one is dropped.
#[derive(Clone)]
pub struct Media {
    /// The engine that probes and processes this input. RTSP and live sources get a copy
    /// with credential redaction turned on.
    pub engine: Ffmpeg,
    source: Source,
    origin: Option<(u64, String)>,
    transport: Vec<String>,
    options: Vec<String>,
    // A prepared sequence or concat file remains readable until every cloned builder has finished.
    workspace: Option<Arc<Workspace>>,
}

impl fmt::Debug for Media {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Media")
            .field("source", &self.label())
            .finish_non_exhaustive()
    }
}

impl Ffmpeg {
    /// Opens a trusted local file in place, including a local playlist next to its segments.
    /// The file is read when the media is probed or processed.
    pub fn open(&self, path: impl AsRef<Path>) -> Media {
        Media::new(self.clone(), Source::File(path.as_ref().to_owned()))
    }

    /// Stream a standalone HTTP(S) input through FFmpeg with a per-input protocol allowlist.
    pub fn open_url(&self, url: &str) -> Result<Media> {
        let url = parse_url(url, &["https", "http"], false)?;
        standalone_path(Path::new(url.path()))?;
        Ok(Media::new(self.clone(), Source::Url(url)))
    }

    /// Stage an authenticated download before passing the private local file to FFmpeg.
    pub fn download_url(&self, url: &str, headers: HeaderMap) -> Result<Media> {
        let url = parse_url(url, &["https", "http"], false)?;
        standalone_path(Path::new(url.path()))?;
        if headers
            .values()
            .any(|value| value.as_bytes().iter().any(|b| b.is_ascii_control()))
        {
            return Err(Error::invalid(
                "HTTP header values must be single-line text without control characters",
            ));
        }
        let workspace = Workspace::new(self)?;
        let target = workspace.path().join("download");
        let mut header_values: Vec<_> = headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_bytes()))
            .collect();
        header_values.sort();
        let origin = hash_of(("download", &url, header_values));
        self.check()?;
        // A blocking HTTP client must be created and dropped outside the application's async runtime.
        std::thread::scope(|scope| {
            scope
                .spawn(|| -> Result<()> {
                    let _ = rustls::crypto::ring::default_provider().install_default();
                    let timeout = self.io_timeout(Duration::from_secs(60))?;
                    let client = Client::builder()
                        .connect_timeout(Duration::from_secs(10))
                        .timeout(timeout)
                        .redirect(reqwest::redirect::Policy::none())
                        .build()
                        .map_err(|_| Error::invalid("Could not initialize the HTTP client"))?;
                    let response = client
                        .get(url)
                        .headers(headers)
                        .send()
                        .map_err(|_| Error::invalid("Could not download the media input"))?;
                    self.stage_response(
                        &target,
                        response.status(),
                        response.content_length(),
                        response,
                    )
                })
                .join()
        })
        .map_err(|_| Error::invalid("HTTP download worker failed"))??;
        Ok(
            Media::prepared(self, workspace, target, "[download]", vec![])
                .with_origin(origin, "[download]"),
        )
    }

    fn stage_response(
        &self,
        target: &Path,
        status: reqwest::StatusCode,
        length: Option<u64>,
        mut body: impl Read,
    ) -> Result<()> {
        if status != reqwest::StatusCode::OK {
            return Err(Error::invalid(
                "Media download requires a complete HTTP 200 response",
            ));
        }
        let mut output = File::create_new(target)?;
        let mut bytes = 0u64;
        let mut buf = [0; 65536];
        loop {
            self.check()?;
            let n = body
                .read(&mut buf)
                .map_err(|_| Error::invalid("Could not read the HTTP response"))?;
            if n == 0 {
                break;
            }
            bytes += n as u64;
            output.write_all(&buf[..n])?;
        }
        if bytes == 0 || length.is_some_and(|expected| bytes != expected) {
            return Err(Error::invalid("Incomplete media download"));
        }
        reject_manifest_content(target)
    }

    /// Opens an RTSP camera over `tcp` or `udp`. `timeout`, at most 300 seconds, becomes
    /// FFmpeg's socket timeout and caps the process timeout. The URL may contain credentials;
    /// credential redaction is always on for this input.
    pub fn open_rtsp(&self, url: &str, transport: &str, timeout: Duration) -> Result<Media> {
        let url = parse_url(url, &["rtsp"], true)?;
        if !matches!(transport, "tcp" | "udp")
            || timeout.is_zero()
            || timeout > Duration::from_secs(300)
        {
            return Err(Error::invalid(
                "RTSP requires tcp or udp and a positive timeout of at most 300 seconds",
            ));
        }
        let mut engine = self.clone();
        engine.config.timeout = Some(
            engine
                .config
                .timeout
                .map_or(timeout, |limit| limit.min(timeout)),
        );
        engine.config.redact_credentials = true;
        Ok(Media::new(
            engine,
            Source::Rtsp {
                url,
                transport: transport.into(),
                timeout_us: timeout.as_micros().max(1) as u64,
            },
        ))
    }

    /// Opens a continuous HTTP(S) or RTSP stream, such as the source of a live HLS session,
    /// with a 15-second network timeout and credential redaction always on. HTTP sources are
    /// limited to the MPEG-TS, Matroska, WebM, MOV and FLV formats.
    pub fn live_source(&self, url: &str) -> Result<Media> {
        let url = parse_url(url, &["http", "https", "rtsp"], false)?;
        let mut engine = self.clone();
        engine.config.redact_credentials = true;
        Ok(Media::new(engine, Source::Live(url)))
    }

    /// Read exactly `count` contiguous PNG or JPEG files. A pattern has one %d or %0Nd in its filename.
    pub fn open_sequence(
        &self,
        pattern: impl AsRef<Path>,
        count: usize,
        rate: impl ToString,
        start: usize,
    ) -> Result<Media> {
        let sequence = Sequence::new(pattern.as_ref(), count, rate.to_string(), start)?;
        let workspace = Workspace::new(self)?;
        for offset in 0..count {
            self.check()?;
            link_or_copy(
                &sequence.source(offset),
                &workspace.path().join(sequence.staged_name(offset)),
            )?;
        }
        sequence.finish(self, workspace)
    }
}

#[derive(Hash)]
pub(crate) struct Sequence {
    parent: PathBuf,
    prefix: String,
    suffix: String,
    width: usize,
    ext: String,
    start: usize,
    count: usize,
    rate: String,
}

impl Sequence {
    pub(crate) fn new(pattern: &Path, count: usize, rate: String, start: usize) -> Result<Self> {
        static RATE: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"^\d+(?:\.\d+|/[1-9]\d*)?$").unwrap());
        static PATTERN: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"^([^%]*)%(?:0([1-9][0-9]?))?d([^%]*)$").unwrap());
        if count == 0 || start.checked_add(count - 1).is_none() {
            return Err(Error::invalid("Invalid image sequence range"));
        }
        if !RATE.is_match(&rate)
            || !rate
                .split('/')
                .all(|n| n.parse::<f64>().is_ok_and(|f| f.is_finite() && f > 0.))
        {
            return Err(Error::invalid(
                "Image sequence frame rate must be a positive decimal or rational",
            ));
        }
        let name = pattern
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| Error::invalid("Missing image sequence filename"))?;
        let captures = PATTERN
            .captures(name)
            .ok_or_else(|| Error::invalid("Expected one %d or %0Nd placeholder"))?;
        let ext = pattern
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let parent = pattern.parent().unwrap_or(Path::new("."));
        if parent.to_string_lossy().contains('%') || !matches!(ext.as_str(), "png" | "jpg" | "jpeg")
        {
            return Err(Error::invalid(
                "Expected a PNG or JPEG sequence with a placeholder in its filename",
            ));
        }
        let width = captures
            .get(2)
            .map_or(0, |v| v.as_str().parse::<usize>().unwrap());

        Ok(Self {
            parent: parent.to_owned(),
            prefix: captures[1].into(),
            suffix: captures[3].into(),
            width,
            ext,
            start,
            count,
            rate,
        })
    }

    pub(crate) fn source(&self, offset: usize) -> PathBuf {
        let n = self.start + offset;
        self.parent.join(format!(
            "{}{n:0width$}{}",
            self.prefix,
            self.suffix,
            width = self.width
        ))
    }

    pub(crate) fn staged_name(&self, offset: usize) -> String {
        format!("image-{offset:08}.{}", self.ext)
    }

    pub(crate) fn finish(self, engine: &Ffmpeg, workspace: Workspace) -> Result<Media> {
        let origin = hash_of(("sequence", &self));
        let mut dimensions = None;
        for offset in 0..self.count {
            engine.check()?;
            let target = workspace.path().join(self.staged_name(offset));
            let ext = &self.ext;
            let size = image_size(&target, ext).map_err(|_| {
                Error::invalid(format!(
                    "Sequence image {offset} has an invalid {ext} header"
                ))
            })?;
            if size.0 == 0 || size.1 == 0 || dimensions.is_some_and(|prev| prev != size) {
                return Err(Error::invalid(format!(
                    "Sequence image {offset} has inconsistent dimensions"
                )));
            }
            dimensions = Some(size);
        }

        let target = workspace.path().join(format!("image-%08d.{}", self.ext));
        let transport = vec![
            "-f".into(),
            "image2".into(),
            "-pattern_type".into(),
            "sequence".into(),
            "-framerate".into(),
            self.rate,
            "-start_number".into(),
            "0".into(),
            "-start_number_range".into(),
            "1".into(),
        ];
        Ok(
            Media::prepared(engine, workspace, target, "[image sequence]", transport)
                .with_origin(origin, "[image sequence]"),
        )
    }
}

impl Media {
    fn new(engine: Ffmpeg, source: Source) -> Self {
        Self {
            engine,
            source,
            origin: None,
            transport: Vec::new(),
            options: Vec::new(),
            workspace: None,
        }
    }

    fn prepared(
        engine: &Ffmpeg,
        workspace: Workspace,
        path: PathBuf,
        label: &'static str,
        transport: Vec<String>,
    ) -> Self {
        let mut media = Self::new(engine.clone(), Source::Prepared { path, label });
        media.workspace = Some(Arc::new(workspace));
        media.transport = transport;
        media
    }

    #[cfg(feature = "laravel")]
    pub(crate) fn retain_workspace(mut self, workspace: Arc<Workspace>) -> Self {
        self.workspace = Some(workspace);
        self
    }

    /// Returns the local path FFmpeg reads: the opened file, or the staged file or manifest
    /// of a prepared input. Returns `None` for URL, RTSP and live sources.
    pub fn local_path(&self) -> Option<&Path> {
        match &self.source {
            Source::File(p) | Source::Prepared { path: p, .. } => Some(p),
            _ => None,
        }
    }

    /// Returns `true` for a camera opened with [`Ffmpeg::open_rtsp`].
    pub fn is_rtsp(&self) -> bool {
        matches!(self.source, Source::Rtsp { .. })
    }

    /// Returns `true` when [`Media::with_input_options`] added options to this input.
    pub fn has_input_options(&self) -> bool {
        !self.options.is_empty()
    }

    pub(crate) fn with_origin(mut self, identifier: impl Hash, label: impl Into<String>) -> Self {
        self.origin = Some((hash_of(identifier), label.into()));
        self
    }

    /// Returns a display name that hides URLs: the local file path, or a placeholder such as
    /// `[url]`, `[RTSP camera]`, `[download]` or `[concat]`. Probe results use it as the
    /// format's filename.
    pub fn label(&self) -> String {
        if let Some((_, label)) = &self.origin {
            return label.clone();
        }
        match &self.source {
            Source::File(p) => p.display().to_string(),
            Source::Url(_) => "[url]".into(),
            Source::Rtsp { .. } => "[RTSP camera]".into(),
            Source::Live(_) => "[live source]".into(),
            Source::Prepared { label, .. } => label.to_string(),
        }
    }

    /// Returns a hash of the source, its input options and the FFprobe binary. Probe caches
    /// and probed stream maps use it to recognize the same input. Do not persist it, since the
    /// hash algorithm may change between Rust releases.
    pub fn identity(&self) -> u64 {
        let source = self
            .origin
            .as_ref()
            .map_or_else(|| hash_of(&self.source), |(id, _)| *id);
        hash_of((
            source,
            &self.options,
            &self.transport,
            &self.engine.config.ffprobe,
        ))
    }

    /// Adds options placed before this input's `-i`, such as `-hwaccel cuda` or `-probesize`.
    /// Fails for options outside the input allowlist under
    /// [`Config::restrict_options`](crate::Config::restrict_options), and always for
    /// package-controlled flags.
    pub fn with_input_options(
        mut self,
        options: impl IntoIterator<Item = impl Into<String>>,
    ) -> Result<Self> {
        self.options.extend(options.into_iter().map(Into::into));
        crate::export::validate_input_options(&self.options, self.engine.config.restrict_options)?;
        Ok(self)
    }

    /// Decodes this input on a hardware device (`-hwaccel`, with `-hwaccel_device` and
    /// `-hwaccel_output_format` when set). Replaces an earlier hardware decoding setting, and
    /// is validated like [`Media::with_input_options`].
    pub fn hardware_decoding(mut self, decoding: HardwareDecoding) -> Result<Self> {
        crate::export::remove_options(
            &mut self.options,
            &["-hwaccel", "-hwaccel_device", "-hwaccel_output_format"],
        );
        let mut options = vec!["-hwaccel".to_owned(), decoding.kind];
        if let Some(device) = decoding.device {
            options.extend(["-hwaccel_device".into(), device]);
        }
        if let Some(format) = decoding.output_format {
            options.extend(["-hwaccel_output_format".into(), format]);
        }
        self.with_input_options(options)
    }

    /// Returns the FFmpeg arguments that open this input, ending with `-i` and its path or URL.
    /// They include a protocol allowlist, transport options and the input options. Fails when
    /// a local file is missing.
    pub fn input_args(&self) -> Result<Vec<String>> {
        self.args(false, None)
    }
    /// Returns the FFprobe arguments for this input. Like [`Media::input_args`], but only
    /// `-analyzeduration` and `-probesize` are kept from the input options.
    pub fn probe_args(&self) -> Result<Vec<String>> {
        self.args(true, None)
    }

    /// Returns the arguments of [`Media::input_args`] with the path or URL replaced by
    /// `[input:index]`, without checking that a local file exists.
    pub fn inspect_input_args(&self, index: usize) -> Result<Vec<String>> {
        self.args(false, Some(index))
    }

    fn args(&self, probe: bool, inspect: Option<usize>) -> Result<Vec<String>> {
        let mut args = vec!["-protocol_whitelist".into()];
        let path = match &self.source {
            Source::File(p) => {
                if inspect.is_none() && !p.is_file() {
                    return Err(Error::invalid(format!(
                        "Cannot read local media file {}",
                        p.display()
                    )));
                }
                args.push("file".into());
                if inspect.is_some() {
                    String::new()
                } else {
                    path_text(&p.canonicalize()?)?
                }
            }
            Source::Prepared { path, .. } => {
                args.push("file".into());
                path_text(path)?
            }
            Source::Rtsp {
                url,
                transport,
                timeout_us,
            } => {
                args.extend([
                    if transport == "tcp" {
                        "tcp"
                    } else {
                        "tcp,udp,rtp"
                    }
                    .into(),
                    "-rtsp_transport".into(),
                    transport.clone(),
                    "-timeout".into(),
                    timeout_us.to_string(),
                ]);
                url.to_string()
            }
            Source::Live(url) if url.scheme() == "rtsp" => {
                args.extend(
                    [
                        "tcp,udp,rtp",
                        "-rtsp_transport",
                        "tcp",
                        "-timeout",
                        "15000000",
                        "-format_whitelist",
                        "rtsp",
                    ]
                    .map(String::from),
                );
                url.to_string()
            }
            Source::Url(url) | Source::Live(url) => {
                args.extend(
                    [
                        if url.scheme() == "https" {
                            "https,tls,tcp"
                        } else {
                            "http,tcp"
                        },
                        "-rw_timeout",
                        "15000000",
                    ]
                    .map(String::from),
                );
                if url.scheme() == "https" {
                    args.extend(["-tls_verify".into(), "1".into()]);
                }
                if matches!(self.source, Source::Live(_)) {
                    args.extend([
                        "-format_whitelist".into(),
                        "mpegts,matroska,webm,mov,flv".into(),
                    ]);
                }
                url.to_string()
            }
        };
        args.extend_from_slice(&self.transport);
        if probe {
            for pair in self
                .options
                .windows(2)
                .filter(|p| matches!(p[0].as_str(), "-analyzeduration" | "-probesize"))
            {
                args.extend_from_slice(pair);
            }
        } else {
            args.extend_from_slice(&self.options);
        }
        args.extend([
            "-i".into(),
            inspect.map_or(path, |n| format!("[input:{n}]")),
        ]);
        Ok(args)
    }

    /// Lossless concat demuxing, with compatible stream layout checked before the manifest is written.
    pub fn concat(&self, following: &[Media]) -> Result<Media> {
        if following.is_empty() {
            return Err(Error::invalid("Concat needs at least two inputs"));
        }
        let workspace = Workspace::new(&self.engine)?;
        let manifest = workspace.path().join("inputs.ffconcat");
        let mut list = File::create_new(&manifest)?;
        writeln!(list, "ffconcat version 1.0")?;
        let mut previous = None;
        for (index, media) in std::iter::once(self).chain(following).enumerate() {
            let path = match &media.source {
                Source::File(p) | Source::Prepared { path: p, .. }
                    if media.transport.is_empty() && media.options.is_empty() =>
                {
                    p
                }
                _ => {
                    return Err(Error::invalid(
                        "Concat requires standalone local inputs without extra options",
                    ));
                }
            };
            standalone_path(path)?;
            reject_manifest_content(path)?;
            let probe = media.probe()?;
            let start = probe.get("format.start_time").map(|value| {
                value
                    .as_str()
                    .and_then(|s| s.parse().ok())
                    .or_else(|| value.as_f64())
                    .unwrap_or(f64::NAN)
            });
            let duration = probe
                .duration()
                .filter(|x| x.is_finite() && *x > 0.)
                .ok_or_else(|| {
                    Error::invalid("Concat requires inputs with a finite positive duration")
                })?;
            let fields = [
                "codec_type",
                "codec_name",
                "codec_tag_string",
                "profile",
                "level",
                "time_base",
                "width",
                "height",
                "pix_fmt",
                "sample_aspect_ratio",
                "r_frame_rate",
                "sample_rate",
                "channels",
                "channel_layout",
                "extradata_size",
            ];
            let layout: Vec<_> = probe
                .streams
                .iter()
                .map(|s| fields.map(|f| s.get(f).cloned()))
                .collect();
            if layout.is_empty()
                || start.is_some_and(|v| v != 0.)
                || previous.as_ref().is_some_and(|p| *p != layout)
            {
                return Err(Error::invalid(format!(
                    "Concat input {index} has incompatible streams or start time"
                )));
            }
            previous = Some(layout);
            let name = format!("part-{index}");
            link_or_copy(path, &workspace.path().join(&name))?;
            writeln!(list, "file '{name}'\nduration {duration:.6}")?;
        }
        list.flush()?;
        Ok(Self::prepared(
            &self.engine,
            workspace,
            manifest,
            "[concat]",
            ["-f", "concat", "-safe", "1"].map(String::from).to_vec(),
        )
        .with_origin(
            (
                "concat",
                std::iter::once(self)
                    .chain(following)
                    .map(Media::identity)
                    .collect::<Vec<_>>(),
            ),
            "[concat]",
        ))
    }
}

fn hash_of(value: impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

fn parse_url(input: &str, schemes: &[&str], credentials: bool) -> Result<Url> {
    let bad =
        || Error::invalid("Invalid media URL scheme, credentials, fragment or control characters");
    if input.bytes().any(|b| b <= 32 || b == 127) {
        return Err(bad());
    }
    let (_, address) = input.split_once("://").ok_or_else(bad)?;
    let authority = address.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() || input.contains('\\') || (!credentials && authority.contains('@')) {
        return Err(bad());
    }
    let url = Url::parse(input).map_err(|_| bad())?;
    if !schemes.contains(&url.scheme())
        || !url.has_host()
        || url.fragment().is_some()
        || (!credentials && (!url.username().is_empty() || url.password().is_some()))
    {
        return Err(bad());
    }
    Ok(url)
}

pub(crate) fn path_text(path: &Path) -> Result<String> {
    path.to_str()
        .map(String::from)
        .ok_or_else(|| Error::invalid("Expected a UTF-8 media path"))
}

pub(crate) fn standalone_path(path: &Path) -> Result<()> {
    if path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        matches!(
            e.to_ascii_lowercase().as_str(),
            "m3u8" | "m3u" | "mpd" | "ffconcat"
        )
    }) {
        return Err(Error::invalid(
            "This input requires a standalone media file",
        ));
    }
    Ok(())
}

pub(crate) fn reject_manifest_content(path: &Path) -> Result<()> {
    let mut prefix = Vec::new();
    File::open(path)?.take(4096).read_to_end(&mut prefix)?;
    let prefix = String::from_utf8_lossy(&prefix);
    static MANIFEST: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(?:\x{feff})?\s*(?:#EXTM3U|ffconcat\s)|<(?:\w+:)?MPD(?:\s|>)").unwrap()
    });
    if MANIFEST.is_match(&prefix) {
        Err(Error::invalid(
            "Cannot stage a manifest as a standalone media file",
        ))
    } else {
        Ok(())
    }
}

pub(crate) fn link_or_copy(from: &Path, to: &Path) -> Result<()> {
    if !from.is_file() {
        return Err(Error::invalid(format!(
            "Missing media input {}",
            from.display()
        )));
    }
    // Hard links retain the bytes if the caller renames or removes their input during the operation.
    if fs::hard_link(from, to).is_err() {
        fs::copy(from, to)?;
    }
    Ok(())
}

/// Only inspect the image header. Starting FFprobe for every frame makes long timelapses impractical.
pub(crate) fn image_size(path: &Path, extension: &str) -> Result<(u32, u32)> {
    use std::io::BufReader;
    let mut file = BufReader::new(File::open(path)?);
    if extension == "png" {
        let mut header = [0; 24];
        file.read_exact(&mut header)?;
        if &header[..16] != b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR" {
            return Err(Error::invalid("Invalid PNG header"));
        }
        let width = u32::from_be_bytes(header[16..20].try_into().unwrap());
        let height = u32::from_be_bytes(header[20..24].try_into().unwrap());
        return Ok((width, height));
    }
    let short = |file: &mut BufReader<File>| -> Result<u16> {
        let mut bytes = [0; 2];
        file.read_exact(&mut bytes)?;
        Ok(u16::from_be_bytes(bytes))
    };
    if short(&mut file)? != 0xffd8 {
        return Err(Error::invalid("Invalid JPEG header"));
    }
    loop {
        let mut marker = [0; 2];
        file.read_exact(&mut marker)?;
        if marker[0] != 0xff {
            return Err(Error::invalid("Invalid JPEG marker"));
        }
        while marker[1] == 0xff {
            file.read_exact(&mut marker[1..])?;
        }
        if matches!(marker[1], 0xda | 0xd9) {
            return Err(Error::invalid("JPEG contains no frame header"));
        }
        if matches!(marker[1], 0x01 | 0xd0..=0xd7) {
            continue;
        }
        let length = short(&mut file)?;
        if length < 2 {
            return Err(Error::invalid("Invalid JPEG segment length"));
        }
        if matches!(marker[1],0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf) {
            if length < 8 {
                return Err(Error::invalid("Incomplete JPEG frame header"));
            }
            file.seek_relative(1)?;
            let height = short(&mut file)?;
            let width = short(&mut file)?;
            return Ok((width.into(), height.into()));
        }
        file.seek_relative(i64::from(length - 2))?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::StatusCode;

    #[test]
    fn downloads_require_complete_standalone_objects() {
        let ff = Ffmpeg::default();
        for (status, length, body, ok) in [
            (StatusCode::OK, None, &b"media"[..], true),
            (StatusCode::OK, Some(4), &b"data"[..], true),
            (StatusCode::PARTIAL_CONTENT, Some(4), &b"data"[..], false),
            (StatusCode::FOUND, None, &b"redirect"[..], false),
            (StatusCode::OK, Some(17), &b"data"[..], false),
            (StatusCode::OK, Some(0), &b""[..], false),
            (StatusCode::OK, None, &b"\xEF\xBB\xBF #EXTM3U\n"[..], false),
            (
                StatusCode::OK,
                None,
                &b"<?xml version='1.0'?><mpd:MPD >"[..],
                false,
            ),
        ] {
            let w = Workspace::new(&ff).unwrap();
            assert_eq!(
                ff.stage_response(&w.path().join("input"), status, length, body)
                    .is_ok(),
                ok
            );
        }
    }

    #[test]
    fn control_characters_in_download_headers_are_rejected_before_io() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            reqwest::header::HeaderValue::from_static("token\tdata"),
        );
        assert!(
            Ffmpeg::default()
                .download_url("https://media.example/lesson.mp4", headers)
                .unwrap_err()
                .to_string()
                .contains("header values")
        );
    }
}

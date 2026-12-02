use super::*;
use std::fs::{self, File};
use std::io::{BufWriter, Write};

const SQUARE_PIXELS: &str = "scale=w=-1:h=ih:reset_sar=1";

pub(super) fn codec(dest: &Path) -> Result<&'static str> {
    match extension(dest)?.as_str() {
        "jpg" | "jpeg" => Ok("mjpeg"),
        "png" => Ok("png"),
        _ => Err(Error::invalid(
            "Image output requires a .jpg, .jpeg or .png extension",
        )),
    }
}

pub(super) fn image_args(codec: &str) -> Vec<String> {
    tokens(&[
        "-map_metadata",
        "-1",
        "-map_chapters",
        "-1",
        "-c:v",
        codec,
        "-threads",
        "1",
        "-f",
        "image2",
    ])
}

pub(super) fn image_dimensions(media: &Media, path: &Path, encoder: &str) -> Result<(u32, u32)> {
    let probe = media.engine.open(path).probe()?;
    let stream = probe
        .video()
        .ok_or_else(|| Error::invalid("The image has no video stream"))?;
    if stream.get("codec_name").and_then(|v| v.as_str()) != Some(encoder) {
        return Err(Error::invalid("Encoded image has the wrong format"));
    }
    stream
        .width()
        .zip(stream.height())
        .filter(|(w, h)| *w > 0 && *h > 0)
        .ok_or_else(|| Error::invalid("Encoded image has no dimensions"))
}

/// Extracts one frame of the first video stream as a JPEG or PNG image with square pixels.
/// Created by [`Media::frame`].
#[derive(Debug)]
pub struct Frame<'a> {
    media: &'a Media,
    at: f64,
    quality: Option<u8>,
    filters: FilterList,
}

impl Frame<'_> {
    /// Sets the JPEG quality scale from 1 to 31. Lower numbers retain more detail.
    /// Applies to both in-memory JPEGs and files. PNG is lossless and has no quality scale.
    #[must_use]
    pub fn quality(mut self, quality: u8) -> Self {
        self.quality = Some(quality);
        self
    }

    /// Appends an FFmpeg video filter. Geometry methods add to the same chain in call order.
    #[must_use]
    pub fn video_filter(mut self, expression: impl Into<String>) -> Self {
        self.filters.push(expression.into());
        self
    }

    geometry!(filters);

    fn command(&self, files: Files, dest: &Path) -> Result<TransformPass> {
        let encoder = codec(dest)?;
        if !self.at.is_finite() || self.at < 0.0 {
            return Err(Error::invalid("Frame time must be finite and nonnegative"));
        }
        let mut filters = vec![SQUARE_PIXELS.to_owned()];
        // Output seeking drops frames whose PTS precedes the requested time. Keep the
        // final frame available through its display interval on finite local inputs.
        if self.at > 0.0 && self.media.local_path().is_some() {
            filters.push("tpad=stop_mode=clone:stop=1".to_owned());
        }
        filters.extend_from_slice(self.filters.checked()?);
        if self.media.is_rtsp() && self.at != 0.0 {
            return Err(Error::invalid(
                "RTSP snapshots capture the current frame at time zero",
            ));
        }
        let mut args = files.input(self.media, 0)?;
        args.extend(tokens(&[
            "-map",
            "0:V:0",
            "-ss",
            &self.at.to_string(),
            "-vf",
            &filters.join(","),
            "-frames:v",
            "1",
            "-update",
            "1",
        ]));
        if let Some(quality) = self.quality {
            if encoder != "mjpeg" {
                return Err(Error::invalid("Frame quality is only supported for JPEG"));
            }
            if !(1..=31).contains(&quality) {
                return Err(Error::invalid(
                    "JPEG frame quality must be between 1 and 31",
                ));
            }
            args.extend(tokens(&["-q:v", &quality.to_string()]));
        }
        args.extend(image_args(encoder));
        args.push(files.output(dest)?);
        Ok(TransformPass::new(ProgressPhase::Encoding, args))
    }

    default_inspect!("frame.jpg");
    /// Describes the FFmpeg pass for saving to `dest` without accessing files or running
    /// processes. The extension of `dest` selects JPEG or PNG encoding.
    pub fn inspect_for(&self, dest: impl AsRef<Path>) -> Result<TransformInspection> {
        Ok(describe(
            self.media,
            vec![self.command(Files::Preview, dest.as_ref())?],
        ))
    }

    fn render(&self, work: &Workspace, dest: &Path) -> Result<PathBuf> {
        let pass = self.command(Files::Staged(work), dest)?;
        if self.at > 0.0
            && self.media.local_path().is_some()
            && probe_source(self.media)?
                .duration()
                .is_some_and(|d| self.at >= d)
        {
            return Err(Error::invalid(
                "Frame time must be earlier than the media duration",
            ));
        }
        let path = output_path(work, dest)?;
        pass.run(self.media, None, 1, 1)?;
        self.media.engine.report_phase(ProgressPhase::Validation)?;
        image_dimensions(self.media, &path, codec(dest)?)?;
        Ok(path)
    }

    /// Returns the frame as JPEG bytes without publishing a file. On a local source, fails
    /// when the time is at or beyond the media duration.
    pub fn get(&self) -> Result<Vec<u8>> {
        let work = stage(self.media)?;
        Ok(fs::read(self.render(&work, Path::new("frame.jpg"))?)?)
    }

    /// Extracts the frame and publishes it at `destination`, which needs a `.jpg`, `.jpeg` or
    /// `.png` extension. On a local source, fails when the time is at or beyond the media
    /// duration.
    pub fn save(&self, destination: impl AsRef<Path>) -> Result<ExportResult> {
        let dest = destination.as_ref();
        let work = stage(self.media)?;
        let staged = self.render(&work, dest)?;
        publish(self.media, &work, &staged, dest)
    }
}

/// Sampling interval in seconds, or the exact number of evenly spaced frames.
#[derive(Clone, Copy, Debug)]
pub enum FrameSampling {
    /// One frame per interval of this many seconds; the interval is at least one microsecond.
    Every(f64),
    /// Exactly this many frames spread evenly over the clipped duration, which requires a
    /// known positive media duration.
    Count(u32),
}

struct Pattern<'a> {
    path: &'a Path,
    before: &'a str,
    after: &'a str,
    width: usize,
}

impl<'a> Pattern<'a> {
    fn parse(path: &'a Path) -> Result<Self> {
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        let (before, tail) = name.split_once('%').ok_or_else(|| {
            Error::invalid("A numbered image pattern requires %d or %01d to %09d")
        })?;
        let (spec, after) = tail
            .split_once('d')
            .ok_or_else(|| Error::invalid("Invalid image number placeholder"))?;
        let width = match spec.as_bytes() {
            [] => 0,
            [b'0', n @ b'1'..=b'9'] => (n - b'0') as usize,
            _ => return Err(Error::invalid("Invalid image number placeholder")),
        };
        if after.contains('%') {
            return Err(Error::invalid(
                "A filename requires exactly one image number placeholder",
            ));
        }
        Ok(Self {
            path,
            before,
            after,
            width,
        })
    }

    fn numbered(&self, n: usize) -> PathBuf {
        self.path.with_file_name(format!(
            "{}{:0width$}{}",
            self.before,
            n,
            self.after,
            width = self.width
        ))
    }
}

type SheetUrl<'a> = Box<dyn Fn(&Path, usize) -> Result<String> + 'a>;

struct Board<'a> {
    columns: u32,
    rows: u32,
    margin: u32,
    padding: u32,
    cues: Option<PathBuf>,
    sheet_url: Option<SheetUrl<'a>>,
}

impl std::fmt::Debug for Board<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Board")
            .field("columns", &self.columns)
            .field("rows", &self.rows)
            .field("margin", &self.margin)
            .field("padding", &self.padding)
            .field("cues", &self.cues)
            .field("sheet_url", &self.sheet_url.is_some())
            .finish()
    }
}

/// Extracts a numbered image sequence from the first video stream at a fixed interval or as a
/// fixed number of frames. Created by [`Media::frames`].
#[derive(Debug)]
pub struct Frames<'a> {
    media: &'a Media,
    sampling: FrameSampling,
    processing: Processing,
    board: Option<Board<'a>>,
    quality: Option<u8>,
}

/// Packs thumbnails sampled at a fixed interval into grid sheets with FFmpeg's `tile` filter
/// and can write WebVTT cues that point at each thumbnail. Created by [`Media::storyboard`].
#[derive(Debug)]
pub struct Storyboard<'a>(Frames<'a>);

impl<'a> Storyboard<'a> {
    /// Sets the number of thumbnail columns and rows on each sheet. Defaults to 5 by 5.
    #[must_use]
    pub fn grid(mut self, columns: u32, rows: u32) -> Self {
        let board = self.0.board.as_mut().unwrap();
        board.columns = columns;
        board.rows = rows;
        self
    }
    /// Sets the outer border and the gap between thumbnails in pixels, as the `margin` and
    /// `padding` options of FFmpeg's `tile` filter. Both default to 0.
    #[must_use]
    pub fn spacing(mut self, margin: u32, padding: u32) -> Self {
        let board = self.0.board.as_mut().unwrap();
        board.margin = margin;
        board.padding = padding;
        self
    }
    /// Writes WebVTT cues to `dest`, which needs a `.vtt` extension. Each cue covers one
    /// interval and points at its thumbnail with a `#xywh=` fragment; sheet URLs are relative
    /// to the cue file unless [`Storyboard::sheet_url`] builds them.
    #[must_use]
    pub fn vtt(mut self, dest: impl Into<PathBuf>) -> Self {
        self.0.board.as_mut().unwrap().cues = Some(dest.into());
        self
    }
    /// Builds the sheet URL used in the WebVTT cues from each sheet's destination path and its
    /// 1-based number. URLs must be nonempty and cannot contain whitespace, control characters
    /// or `#`.
    #[must_use]
    pub fn sheet_url(mut self, f: impl Fn(&Path, usize) -> Result<String> + 'a) -> Self {
        self.0.board.as_mut().unwrap().sheet_url = Some(Box::new(f));
        self
    }
    /// Covers only `duration` seconds from `start` seconds; `None` continues to the end. Cue
    /// times start at zero at the clip start.
    #[must_use]
    pub fn clip(mut self, start: f64, duration: Option<f64>) -> Self {
        self.0 = self.0.clip(start, duration);
        self
    }
    geometry!(0.processing.filters);
    /// Sets FFmpeg's `-q:v` encoder quality for the sheets. For JPEG, lower values mean higher
    /// quality.
    #[must_use]
    pub fn quality(mut self, quality: u8) -> Self {
        self.0 = self.0.quality(quality);
        self
    }
    /// Appends an FFmpeg video filter that runs on each frame before sampling and tiling.
    /// Geometry methods add to the same chain in call order and size each thumbnail.
    #[must_use]
    pub fn video_filter(mut self, expression: impl Into<String>) -> Self {
        self.0 = self.0.video_filter(expression);
        self
    }
    default_inspect!("sheet-%d.jpg");
    /// Describes the FFmpeg pass for the sheet `pattern` without probing the source or running
    /// FFmpeg. The sheet count appears as the `[sheets]` placeholder.
    pub fn inspect_for(&self, pattern: impl AsRef<Path>) -> Result<TransformInspection> {
        self.0.inspect_for(pattern)
    }

    /// Probes the clipped source duration to resolve the sheet count, then describes the
    /// FFmpeg pass. No sheets or cues are written.
    pub fn analyze_for(&self, pattern: impl AsRef<Path>) -> Result<TransformInspection> {
        self.0.analyze_for(pattern)
    }

    /// Renders the sheets as numbered images following `pattern`, such as `sheet-%03d.jpg`,
    /// writes the cues when [`Storyboard::vtt`] is set, and publishes the sheets before the
    /// cue file. Requires a known positive media duration.
    pub fn save(&self, pattern: impl AsRef<Path>) -> Result<ExportResult> {
        self.0.save(pattern)
    }
}

struct SequenceCommand {
    pass: TransformPass,
    expected: Option<usize>,
    // Interval, end timestamp and thumbnail count for writing WebVTT.
    cues: Option<(u64, u64, u64)>,
}

impl Frames<'_> {
    /// Samples only `duration` seconds from `start` seconds; `None` continues to the end.
    #[must_use]
    pub fn clip(mut self, start: f64, duration: Option<f64>) -> Self {
        self.processing.clip = Some(Clip { start, duration });
        self
    }

    /// Appends an FFmpeg video filter that runs on each frame before sampling. Geometry methods
    /// add to the same chain in call order.
    #[must_use]
    pub fn video_filter(mut self, expression: impl Into<String>) -> Self {
        self.processing.filters.push(expression.into());
        self
    }

    geometry!(processing.filters);

    /// Sets FFmpeg's `-q:v` encoder quality for the images. For JPEG, lower values mean higher
    /// quality.
    #[must_use]
    pub fn quality(mut self, quality: u8) -> Self {
        self.quality = Some(quality);
        self
    }

    default_inspect!("frame-%d.jpg");
    /// Describes the FFmpeg pass for the numbered `dest` pattern without accessing files or
    /// running processes. With [`FrameSampling::Count`] the duration appears as `[duration]`.
    pub fn inspect_for(&self, dest: impl AsRef<Path>) -> Result<TransformInspection> {
        let command = self.command(Files::Preview, dest.as_ref(), None)?;
        Ok(describe(self.media, vec![command.pass]))
    }

    /// Resolve count-based sampling or sheet counts from the clipped source duration.
    /// No frames are generated and WebVTT callbacks run only when saving.
    pub fn analyze_for(&self, dest: impl AsRef<Path>) -> Result<TransformInspection> {
        let duration = self.required_duration()?;
        let command = self.command(Files::Preview, dest.as_ref(), duration)?;
        Ok(describe(self.media, vec![command.pass]))
    }

    fn required_duration(&self) -> Result<Option<f64>> {
        if self.board.is_none() && matches!(self.sampling, FrameSampling::Every(_)) {
            return Ok(None);
        }
        let duration = probe_source(self.media)?
            .duration()
            .filter(|d| *d > 0.0)
            .ok_or_else(|| {
                Error::invalid("This operation requires a known positive media duration")
            })?;
        Ok(Some(self.processing.clipped_duration(duration)?))
    }

    fn command(&self, files: Files, dest: &Path, duration: Option<f64>) -> Result<SequenceCommand> {
        let encoder = codec(dest)?;
        Pattern::parse(dest)?;
        let mut filters = vec![SQUARE_PIXELS.to_owned()];
        filters.extend_from_slice(self.processing.filters.checked()?);
        let start = match self.processing.clip {
            Some(clip) if self.board.is_some() => {
                filters.push(clip.filter(false)?);
                0.0
            }
            Some(clip) => {
                clip.validate()?;
                clip.start
            }
            None => 0.0,
        };
        let mut expected = None;
        let mut cues = None;
        let rate = match self.sampling {
            FrameSampling::Every(t) if t.is_finite() && t >= 0.000001 => format!("1/{t}"),
            FrameSampling::Count(n) if n > 0 => {
                let duration = duration.map_or_else(|| "[duration]".into(), |d| d.to_string());
                expected = Some(n as usize);
                format!("{n}/{duration}")
            }
            _ => {
                return Err(Error::invalid(
                    "Frames need a positive count or an interval of at least one microsecond",
                ));
            }
        };
        filters.push(format!(
            "fps=fps={rate}:start_time={start}:round=near:eof_action=pass"
        ));
        if let Some(count) = expected {
            filters.push(format!("tpad=stop_mode=clone:stop={count}"));
        }
        if let Some(board) = &self.board {
            let FrameSampling::Every(t) = self.sampling else {
                unreachable!()
            };
            let ms = t * 1000.0;
            if ms < 1.0 || ms > u64::MAX as f64 / 1000.0 || (ms - ms.round()).abs() > 0.000001 {
                return Err(Error::invalid(
                    "Storyboard intervals must be a positive whole number of milliseconds",
                ));
            }
            let cells = board
                .columns
                .checked_mul(board.rows)
                .filter(|n| *n > 0)
                .ok_or_else(|| {
                    Error::invalid(
                        "The storyboard grid needs a positive representable number of cells",
                    )
                })?;
            if let Some(duration) = duration {
                if duration > u64::MAX as f64 / 1e6 {
                    return Err(Error::invalid(
                        "Storyboard duration exceeds the supported range",
                    ));
                }
                let end_ms = ((duration * 1e6).round() as u64).div_ceil(1000);
                let interval_ms = ms.round() as u64;
                let thumbnails = end_ms.div_ceil(interval_ms);
                expected = Some(
                    usize::try_from(thumbnails.div_ceil(cells.into()))
                        .map_err(|_| Error::invalid("Too many storyboard sheets"))?,
                );
                cues = Some((interval_ms, end_ms, thumbnails));
            }
            filters.push(format!(
                "tile=layout={}x{}:nb_frames={cells}:margin={}:padding={}:color=black",
                board.columns, board.rows, board.margin, board.padding
            ));
            if let Some(vtt_path) = &board.cues
                && extension(vtt_path)? != "vtt"
            {
                return Err(Error::invalid("Storyboard cues require a .vtt extension"));
            }
        }
        let mut args = files.input(self.media, 0)?;
        args.extend(tokens(&[
            "-map",
            "0:V:0",
            "-vf",
            &filters.join(","),
            "-start_number",
            "1",
        ]));
        if self.board.is_none()
            && let Some(clip) = self.processing.clip
        {
            clip.append_output_args(&mut args)?;
        }
        args.extend(image_args(encoder));
        if let Some(count) = expected {
            args.extend(tokens(&["-frames:v", &count.to_string()]));
        } else if self.board.is_some() {
            args.extend(tokens(&["-frames:v", "[sheets]"]));
        }
        if let Some(q) = self.quality {
            args.extend(tokens(&["-q:v", &q.to_string()]));
        }
        let ext = extension(dest)?;
        args.push(files.artifact(&format!("pictures/frame-%08d.{ext}"), "[output:0]")?);
        Ok(SequenceCommand {
            pass: TransformPass::new(ProgressPhase::Encoding, args),
            expected,
            cues,
        })
    }

    /// Extracts the images and publishes them as numbered files following `destination`, a
    /// pattern such as `frame-%05d.jpg` with one `%d` or `%01d` to `%09d` placeholder. Numbers
    /// start at 1, and the result lists every published file. If publication stops partway,
    /// [`Error::Publication`] lists the files already written.
    pub fn save(&self, destination: impl AsRef<Path>) -> Result<ExportResult> {
        let dest = destination.as_ref();
        let encoder = codec(dest)?;
        let pattern = Pattern::parse(dest)?;
        let ext = extension(dest)?;
        let work = stage(self.media)?;
        let duration = match self.required_duration()? {
            Some(duration) => Some(duration),
            None => self.processing.estimate(progress_duration(self.media)?),
        };
        let SequenceCommand {
            pass,
            expected,
            cues,
        } = self.command(Files::Staged(&work), dest, duration)?;
        let pictures = work.path().join("pictures");
        fs::create_dir(&pictures)?;
        pass.run(self.media, duration, 1, 1)?;
        self.media.engine.report_phase(ProgressPhase::Validation)?;
        let count = fs::read_dir(&pictures)?
            .collect::<std::io::Result<Vec<_>>>()?
            .len();
        if count == 0 || expected.is_some_and(|n| n != count) {
            return Err(Error::invalid(
                "FFmpeg returned an incomplete image sequence",
            ));
        }
        let mut artifacts = Vec::with_capacity(count);
        let mut size = None;
        for i in 1..=count {
            let staged = pictures.join(format!("frame-{i:08}.{ext}"));
            let dimensions = image_dimensions(self.media, &staged, encoder)?;
            if self.board.is_some() && size.is_some_and(|s| s != dimensions) {
                return Err(Error::invalid(
                    "Storyboard sheets have inconsistent dimensions",
                ));
            }
            size = Some(dimensions);
            artifacts.push((staged, pattern.numbered(i)));
        }
        if let Some((interval, end, thumbnails)) = cues
            && let Some(board) = &self.board
            && let Some(dest) = &board.cues
        {
            let staged = work.path().join("cues.vtt");
            board.write_cues(
                dest,
                &staged,
                &artifacts,
                size.unwrap(),
                interval,
                end,
                thumbnails,
            )?;
            artifacts.push((staged, dest.clone()));
        }
        self.media.engine.report_phase(ProgressPhase::Publication)?;
        let mut published = Vec::new();
        for (staged, dest) in artifacts {
            if let Err(source) = self
                .media
                .engine
                .check()
                .and_then(|()| work.publish(&staged, &dest))
            {
                if published.is_empty() {
                    return Err(source);
                }
                return Err(Error::Publication {
                    published,
                    source: Box::new(source),
                });
            }
            published.push(dest);
        }
        Ok(ExportResult::new(published))
    }
}

fn uri(from: &Path, to: &Path) -> Result<String> {
    // Normalize relative paths against the same directory without requiring them to exist yet.
    let cwd = std::env::current_dir()?;
    let source = cwd.join(from.parent().unwrap_or(Path::new("")));
    let target = cwd.join(to);
    let mut from = source.components().peekable();
    let mut to = target.components().peekable();
    while from.peek().is_some() && from.peek() == to.peek() {
        from.next();
        to.next();
    }
    let mut parts = vec!["..".to_owned(); from.count()];
    for c in to {
        let text = c
            .as_os_str()
            .to_str()
            .ok_or_else(|| Error::invalid("Storyboard URLs require UTF-8 filenames"))?;
        let mut encoded = String::new();
        for b in text.bytes() {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                encoded.push(b as char);
            } else {
                encoded.push_str(&format!("%{b:02X}"));
            }
        }
        parts.push(encoded);
    }
    Ok(parts.join("/"))
}

fn timestamp(ms: u64) -> String {
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

impl Board<'_> {
    #[allow(clippy::too_many_arguments)]
    fn write_cues(
        &self,
        dest: &Path,
        staged: &Path,
        sheets: &[(PathBuf, PathBuf)],
        size: (u32, u32),
        interval: u64,
        end: u64,
        count: u64,
    ) -> Result<()> {
        let tile = |length: u32, cells: u32| -> Result<u64> {
            let usable = i128::from(length)
                - 2 * i128::from(self.margin)
                - i128::from(cells - 1) * i128::from(self.padding);
            if usable <= 0 || usable % i128::from(cells) != 0 {
                return Err(Error::invalid("Invalid storyboard sheet dimensions"));
            }
            Ok((usable / i128::from(cells)) as u64)
        };
        let w = tile(size.0, self.columns)?;
        let h = tile(size.1, self.rows)?;
        let mut file = BufWriter::new(File::create(staged)?);
        writeln!(file, "WEBVTT\n")?;
        let cells = u64::from(self.columns) * u64::from(self.rows);
        for (i, (_, sheet)) in sheets.iter().enumerate() {
            let url = match &self.sheet_url {
                Some(callback) => callback(sheet, i + 1)?,
                None => uri(dest, sheet)?,
            };
            if url.is_empty() || url.bytes().any(|b| b <= 32 || b == 127 || b == b'#') {
                return Err(Error::invalid(
                    "Storyboard image URLs cannot contain whitespace or fragments",
                ));
            }
            let first = i as u64 * cells;
            for index in first..(first.saturating_add(cells)).min(count) {
                let start = index * interval;
                let x = u64::from(self.margin)
                    + index % cells % u64::from(self.columns) * (w + u64::from(self.padding));
                let y = u64::from(self.margin)
                    + index % cells / u64::from(self.columns) * (h + u64::from(self.padding));
                writeln!(
                    file,
                    "{} --> {}\n{url}#xywh={x},{y},{w},{h}\n",
                    timestamp(start),
                    timestamp(start.saturating_add(interval).min(end))
                )?;
            }
        }
        file.flush()?;
        Ok(())
    }
}

impl Media {
    /// Starts a [`Frame`] at `at` seconds, which must be finite and nonnegative. RTSP sources
    /// accept only 0, which captures the current frame.
    pub fn frame(&self, at: f64) -> Frame<'_> {
        Frame {
            media: self,
            at,
            quality: None,
            filters: FilterList::default(),
        }
    }
    /// Starts a [`Frames`] sequence sampled at a fixed interval or as a fixed number of frames.
    pub fn frames(&self, sampling: FrameSampling) -> Frames<'_> {
        Frames {
            media: self,
            sampling,
            processing: Processing::default(),
            board: None,
            quality: None,
        }
    }
    /// Starts a [`Storyboard`] with one thumbnail every `every` seconds, which must be a
    /// positive whole number of milliseconds, on 5 by 5 sheets without margin or padding.
    pub fn storyboard(&self, every: f64) -> Storyboard<'_> {
        let mut frames = self.frames(FrameSampling::Every(every));
        frames.board = Some(Board {
            columns: 5,
            rows: 5,
            margin: 0,
            padding: 0,
            cues: None,
            sheet_url: None,
        });
        Storyboard(frames)
    }
}

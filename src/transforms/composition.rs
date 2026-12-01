use super::*;
use crate::{ProbeResult, Stream};
use serde_json::Value;

#[derive(Debug)]
pub struct Gif<'a> {
    media: &'a Media,
    width: u32,
    fps: f64,
    loop_count: i32,
    processing: Processing,
}

impl Gif<'_> {
    geometry!(processing.filters);
    /// Set -1 to play once, 0 to loop forever, or a positive repetition count.
    #[must_use]
    pub fn loops(mut self, count: i32) -> Self {
        self.loop_count = count;
        self
    }
    #[must_use]
    pub fn clip(mut self, start: f64, duration: Option<f64>) -> Self {
        self.processing.clip = Some(Clip { start, duration });
        self
    }
    #[must_use]
    pub fn video_filter(mut self, filter: impl Into<String>) -> Self {
        self.processing.filters.push(filter.into());
        self
    }
    default_inspect!("inspection.gif");
    pub fn inspect_for(&self, _dest: impl AsRef<Path>) -> Result<TransformInspection> {
        Ok(describe(self.media, self.commands(Files::Preview)?))
    }

    fn commands(&self, files: Files) -> Result<Vec<TransformPass>> {
        if !(1..=65535).contains(&self.width)
            || !self.fps.is_finite()
            || self.fps <= 0.0
            || !(-1..=65535).contains(&self.loop_count)
        {
            return Err(Error::invalid(
                "Invalid GIF width, frame rate or loop count",
            ));
        }
        let mut chain = vec!["setpts=PTS-STARTPTS".to_owned()];
        if let Some(clip) = self.processing.clip {
            chain.push(clip.filter(false)?);
        }
        chain.push(format!("scale=w={}:h=-2:reset_sar=1", self.width));
        chain.push(format!("fps={}", self.fps));
        chain.extend_from_slice(self.processing.filters.checked()?);
        let spool = files.artifact("frames.nut", "[gif-frames]")?;
        let palette = files.artifact("palette.png", "[palette]")?;
        let staged = files.artifact("output.gif", "[output:0]")?;
        let mut args = files.input(self.media, 0)?;
        args.extend(tokens(&[
            "-map",
            "0:V:0",
            "-vf",
            &chain.join(","),
            "-c:v",
            "ffv1",
            "-level",
            "3",
            "-pix_fmt",
            "bgr0",
            "-fps_mode:v",
            "passthrough",
            "-threads",
            "1",
            "-f",
            "nut",
        ]));
        args.push(spool.clone());
        let generate = tokens(&[
            "-i",
            &spool,
            "-vf",
            "palettegen",
            "-frames:v",
            "1",
            "-threads",
            "1",
            "-update",
            "1",
            &palette,
        ]);
        let encode = tokens(&[
            "-i",
            &spool,
            "-i",
            &palette,
            "-filter_complex",
            "[0:v:0][1:v:0]paletteuse[out]",
            "-map",
            "[out]",
            "-f",
            "gif",
            "-loop",
            &self.loop_count.to_string(),
            &staged,
        ]);
        Ok(vec![
            TransformPass::new(ProgressPhase::Analysis, args),
            TransformPass::new(ProgressPhase::Analysis, generate),
            TransformPass::new(ProgressPhase::Encoding, encode),
        ])
    }

    pub fn save(&self, destination: impl AsRef<Path>) -> Result<ExportResult> {
        let dest = destination.as_ref();
        let work = stage(self.media)?;
        let passes = self.commands(Files::Staged(&work))?;
        let duration = if self.processing.clip.is_some() && self.media.local_path().is_some() {
            probe_source(self.media)?
                .duration()
                .map(|d| self.processing.clipped_duration(d))
                .transpose()?
        } else if self.processing.filters.entries.is_empty() {
            self.processing.estimate(progress_duration(self.media)?)
        } else {
            None
        };
        for (i, pass) in passes.iter().enumerate() {
            pass.run(
                self.media,
                if i == 1 { None } else { duration },
                i + 1,
                passes.len(),
            )?;
            if i + 1 < passes.len() {
                validate_output(Path::new(pass.args.last().unwrap()))?;
            }
        }
        let staged = work.path().join("output.gif");
        publish_media(self.media, &work, &staged, dest, true, false)
    }
}

#[derive(Debug)]
pub struct Still<'a> {
    media: &'a Media,
    duration: f64,
    fps: u32,
    video_encoder: Track,
    filters: FilterList,
}

impl Still<'_> {
    geometry!(filters);
    #[must_use]
    pub fn video_codec(mut self, codec: impl Into<String>) -> Self {
        self.video_encoder = self.video_encoder.codec(codec);
        self
    }
    #[must_use]
    pub fn video_settings(mut self, settings: Track) -> Self {
        self.video_encoder = settings;
        self
    }
    #[must_use]
    pub fn video_filter(mut self, filter: impl Into<String>) -> Self {
        self.filters.push(filter.into());
        self
    }
    default_inspect!("inspection.mp4");
    pub fn inspect_for(&self, dest: impl AsRef<Path>) -> Result<TransformInspection> {
        Ok(describe(
            self.media,
            vec![self.command(Files::Preview, dest.as_ref())?],
        ))
    }

    fn command(&self, files: Files, dest: &Path) -> Result<TransformPass> {
        if !self.duration.is_finite() || self.duration <= 0.0 || !(1..=240).contains(&self.fps) {
            return Err(Error::invalid(
                "A still needs positive finite seconds and 1 to 240 fps",
            ));
        }
        let filters = self.filters.checked()?;
        if self.media.local_path().is_none() {
            return Err(Error::invalid(
                "Still video requires a local or downloaded image",
            ));
        }
        if self.media.has_input_options() {
            return Err(Error::invalid(
                "Still video requires a single image without input options",
            ));
        }
        let mut args = tokens(&["-loop", "1", "-framerate", &self.fps.to_string()]);
        args.extend(files.input(self.media, 0)?);
        args.extend(tokens(&["-map", "0:V:0", "-t", &self.duration.to_string()]));
        args.extend(encoder_args(&self.video_encoder, "v", true)?);
        if !filters.is_empty() {
            args.extend(tokens(&["-vf", &filters.join(",")]));
        }
        args.push(files.output(dest)?);
        Ok(TransformPass::new(ProgressPhase::Encoding, args))
    }

    pub fn save(&self, destination: impl AsRef<Path>) -> Result<ExportResult> {
        let dest = destination.as_ref();
        let work = stage(self.media)?;
        let pass = self.command(Files::Staged(&work), dest)?;
        let image = probe_source(self.media)?;
        if image.streams().len() != 1
            || !matches!(image.video().and_then(Stream::codec), Some("png" | "mjpeg"))
            || !image
                .get("format.format_name")
                .and_then(Value::as_str)
                .is_some_and(|format| matches!(format, "image2" | "png_pipe" | "jpeg_pipe"))
        {
            return Err(Error::invalid("Still video requires a PNG or JPEG image"));
        }
        let staged = output_path(&work, dest)?;
        pass.run(self.media, Some(self.duration), 1, 1)?;
        publish_media(self.media, &work, &staged, dest, true, false)
    }
}

pub(crate) fn audio_only(dest: &Path) -> Result<bool> {
    Ok(matches!(
        extension(dest)?.as_str(),
        "mp3"
            | "aac"
            | "m4a"
            | "m4b"
            | "caf"
            | "oga"
            | "wav"
            | "flac"
            | "ogg"
            | "opus"
            | "mka"
            | "aiff"
            | "aif"
            | "ac3"
            | "eac3"
    ))
}

fn field_number(value: Option<&Value>) -> Option<f64> {
    let value = value?;
    value
        .as_f64()
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|v| v.is_finite())
}

fn origin(s: &Stream) -> Option<f64> {
    field_number(s.get("start_time"))
}

fn check_origin(p: &ProbeResult, allow_audio_origin: bool) -> Result<()> {
    if (!allow_audio_origin || p.video().is_some())
        && !field_number(p.get("format.start_time")).is_some_and(|v| v.abs() <= 1e-6)
    {
        return Err(Error::invalid("A zero presentation origin is required"));
    }
    if p.video_streams()
        .iter()
        .any(|s| !origin(s).is_some_and(|v| v.abs() <= 1e-6))
    {
        return Err(Error::invalid(
            "Every video stream requires a zero timestamp origin",
        ));
    }

    Ok(())
}

fn protect_composition_input(files: Files, media: &Media, dest: &Path) -> Result<()> {
    if let Some(input) = media.local_path()
        && (input == dest
            || (matches!(files, Files::Staged(_))
                && dest.exists()
                && input.canonicalize()? == dest.canonicalize()?))
    {
        return Err(Error::invalid(
            "Composition outputs cannot overwrite their inputs",
        ));
    }
    Ok(())
}

#[derive(Debug, Default)]
struct Encoders {
    video: Track,
    audio: Track,
    two_pass: bool,
}

impl Encoders {
    fn passes(
        &self,
        files: Files,
        mut args: Vec<String>,
        dest: &Path,
        video: bool,
        audio: bool,
    ) -> Result<Vec<TransformPass>> {
        let mut passes = Vec::new();
        if video {
            let video_args = encoder_args(&self.video, "v", true)?;
            if self.two_pass && !video_args.iter().any(|arg| arg == "-b:v") {
                return Err(Error::invalid("Two-pass encoding requires a video bitrate"));
            }
            if self.two_pass && !video_args.iter().any(|arg| arg == "-c:v") {
                args.extend(tokens(&["-c:v", "libx264", "-pix_fmt", "yuv420p"]));
            }
            args.extend(video_args);
        }
        if audio {
            args.extend(encoder_args(&self.audio, "a", true)?);
        }
        if self.two_pass {
            if !video {
                return Err(Error::invalid(
                    "Two-pass encoding requires selected video and a video bitrate",
                ));
            }
            args.extend(tokens(&[
                "-passlogfile",
                &files.artifact("pass", "[passlog]")?,
            ]));
            let mut first = args.clone();
            first.extend(tokens(&["-pass", "1", "-f", "null", "-"]));
            passes.push(TransformPass::new(ProgressPhase::Encoding, first));
            args.extend(tokens(&["-pass", "2"]));
        }
        args.push(files.output(dest)?);
        passes.push(TransformPass::new(ProgressPhase::Encoding, args));
        Ok(passes)
    }
}

#[derive(Debug, Clone, Copy)]
enum SelectedTrack {
    Video(usize),
    Audio(usize),
}

#[derive(Debug)]
pub struct Speed<'a> {
    media: &'a Media,
    factor: f64,
    selection: Vec<SelectedTrack>,
    omit_video: bool,
    omit_audio: bool,
    codecs: Encoders,
    video_filters: FilterList,
    audio_filters: Vec<String>,
}

impl Speed<'_> {
    geometry!(video_filters);
    /// Select a motion video by ordinal. Explicit maps preserve call order.
    #[must_use]
    pub fn map_video(mut self, track: usize) -> Self {
        self.selection.push(SelectedTrack::Video(track));
        self
    }
    /// Select an audio track by ordinal. This replaces the automatic first-track selection.
    #[must_use]
    pub fn map_audio(mut self, track: usize) -> Self {
        self.selection.push(SelectedTrack::Audio(track));
        self
    }
    #[must_use]
    pub fn without_video(mut self) -> Self {
        self.omit_video = true;
        self
    }
    #[must_use]
    pub fn without_audio(mut self) -> Self {
        self.omit_audio = true;
        self
    }
    #[must_use]
    pub fn audio_filter(mut self, filter: impl Into<String>) -> Self {
        self.audio_filters.push(filter.into());
        self
    }
    #[must_use]
    pub fn video_filter(mut self, filter: impl Into<String>) -> Self {
        self.video_filters.push(filter.into());
        self
    }
    #[must_use]
    pub fn video_codec(mut self, codec: impl Into<String>) -> Self {
        self.codecs.video = self.codecs.video.codec(codec);
        self
    }
    #[must_use]
    pub fn audio_codec(mut self, codec: impl Into<String>) -> Self {
        self.codecs.audio = self.codecs.audio.codec(codec);
        self
    }
    #[must_use]
    pub fn video_settings(mut self, settings: Track) -> Self {
        self.codecs.video = settings;
        self
    }
    #[must_use]
    pub fn audio_settings(mut self, settings: Track) -> Self {
        self.codecs.audio = settings;
        self
    }
    #[must_use]
    pub fn two_pass(mut self, bitrate: impl Into<String>) -> Self {
        self.codecs.two_pass = true;
        self.codecs.video = self.codecs.video.bitrate(bitrate.into());
        self
    }
    fn validate_settings(&self) -> Result<()> {
        let factor = self.factor;
        if !factor.is_finite() || factor <= 0.0 {
            return Err(Error::invalid("Speed factor must be finite and positive"));
        }
        self.video_filters.checked()?;
        for f in &self.audio_filters {
            validate_filter(f)?;
        }
        if self.media.has_input_options() {
            return Err(Error::invalid(
                "Speed requires a source without input options",
            ));
        }
        Ok(())
    }

    default_inspect!("inspection.mp4");
    /// Automatic maps describe the candidate streams. Analyze the source to resolve availability.
    pub fn inspect_for(&self, dest: impl AsRef<Path>) -> Result<TransformInspection> {
        self.validate_settings()?;
        let (passes, _, _) = self.commands(Files::Preview, dest.as_ref(), None)?;
        Ok(describe(self.media, passes))
    }

    /// Probe the source and resolve automatic maps while keeping output paths symbolic.
    pub fn analyze_for(&self, dest: impl AsRef<Path>) -> Result<TransformInspection> {
        self.validate_settings()?;
        let p = probe_source(self.media)?;
        let (passes, _, _) = self.commands(Files::Preview, dest.as_ref(), Some(&p))?;
        Ok(describe(self.media, passes))
    }

    fn commands(
        &self,
        files: Files,
        dest: &Path,
        p: Option<&ProbeResult>,
    ) -> Result<(Vec<TransformPass>, bool, bool)> {
        let factor = self.factor;
        let video_filters = &self.video_filters.entries;
        if let Some(p) = p {
            check_origin(p, true)?;
            if p.audio_streams()
                .iter()
                .any(|s| !origin(s).is_some_and(|v| v >= 0.0))
            {
                return Err(Error::invalid(
                    "Speed requires a known nonnegative origin on every audio stream",
                ));
            }
        }
        let mut args = files.input(self.media, 0)?;
        let mut selected = self.selection.clone();
        if selected.is_empty() {
            if p.is_none_or(ProbeResult::has_video) && !self.omit_video && !audio_only(dest)? {
                selected.push(SelectedTrack::Video(0));
            }
            if p.is_none_or(ProbeResult::has_audio) && !self.omit_audio {
                selected.push(SelectedTrack::Audio(0));
            }
        } else if self.omit_video || self.omit_audio {
            return Err(Error::invalid("Use explicit maps alone to omit streams"));
        }
        let mut video = false;
        let mut audio = false;
        for track in selected {
            let map = match track {
                SelectedTrack::Video(n) if p.is_none_or(|p| n < p.video_streams().len()) => {
                    video = true;
                    format!("0:V:{n}")
                }
                SelectedTrack::Audio(n) if p.is_none_or(|p| n < p.audio_streams().len()) => {
                    audio = true;
                    format!("0:a:{n}")
                }
                _ => return Err(Error::invalid("A retimed source track does not exist")),
            };
            let map = if self.selection.is_empty() && p.is_none() {
                format!("{map}?")
            } else {
                map
            };
            args.extend(["-map".to_owned(), map]);
        }
        if !audio && !video {
            return Err(Error::invalid(
                "Speed requires at least one selected stream",
            ));
        }
        if video {
            let mut filters = video_filters.to_vec();
            filters.push(format!("settb=AVTB,setpts=PTS/{factor}"));
            args.extend(tokens(&[
                "-vf",
                &filters.join(","),
                "-enc_time_base:v",
                "filter",
                "-fps_mode:v",
                "passthrough",
            ]));
        }
        if audio {
            let mut filters = self.audio_filters.clone();
            filters.push(format!("asetpts=PTS-STARTPTS+STARTPTS/{factor}"));
            let mut rem = factor;
            while rem > 2.0 {
                filters.push("atempo=2".into());
                rem /= 2.0;
            }
            while rem < 0.5 {
                filters.push("atempo=0.5".into());
                rem *= 2.0;
            }
            filters.push(format!("atempo={rem}"));
            args.extend(tokens(&["-af", &filters.join(",")]));
        }
        args.extend(tokens(&["-map_chapters", "-1"]));
        Ok((
            self.codecs.passes(files, args, dest, video, audio)?,
            video,
            audio,
        ))
    }

    pub fn save(&self, destination: impl AsRef<Path>) -> Result<ExportResult> {
        let dest = destination.as_ref();
        let work = stage(self.media)?;
        self.validate_settings()?;
        let p = probe_source(self.media)?;
        let (passes, video, audio) = self.commands(Files::Staged(&work), dest, Some(&p))?;
        let simple = self.selection.is_empty()
            && !self.omit_video
            && !self.omit_audio
            && self.video_filters.entries.is_empty()
            && self.audio_filters.is_empty()
            && p.streams.len() == usize::from(video) + usize::from(audio);
        let duration = p.duration().filter(|_| simple).map(|d| d / self.factor);
        for (i, pass) in passes.iter().enumerate() {
            pass.run(self.media, duration, i + 1, passes.len())?;
        }
        publish_media(
            self.media,
            &work,
            &output_path(&work, dest)?,
            dest,
            video,
            audio,
        )
    }
}

#[derive(Debug)]
pub struct AudioMix<'a> {
    media: &'a Media,
    added: &'a Media,
    volume: f64,
    original: f64,
    normalize: bool,
    offset: f64,
    loop_audio: bool,
    omit_video: bool,
    audio_encoder: Track,
    video_encoder: Track,
    video_filters: FilterList,
    filters: FilterList,
}

struct MixSources {
    duration: f64,
    added_duration: f64,
    video: bool,
    audio: bool,
}

impl AudioMix<'_> {
    geometry!(video_filters);
    /// Gain to apply to the added track before mixing.
    #[must_use]
    pub fn added_volume(mut self, volume: f64) -> Self {
        self.volume = volume;
        self
    }
    /// Apply a gain to the mixed result, in filter registration order.
    #[must_use]
    pub fn volume(mut self, volume: f64) -> Self {
        if !volume.is_finite() || volume < 0.0 {
            self.filters.invalid = Some("Volume must be nonnegative and finite".into());
        }
        self.audio_filter(format!("volume={volume}"))
    }
    #[must_use]
    pub fn original_volume(mut self, volume: f64) -> Self {
        self.original = volume;
        self
    }
    #[must_use]
    pub fn normalize(mut self, enabled: bool) -> Self {
        self.normalize = enabled;
        self
    }
    #[must_use]
    pub fn at(mut self, offset: f64) -> Self {
        self.offset = offset;
        self
    }
    #[must_use]
    pub fn repeat(mut self, enabled: bool) -> Self {
        self.loop_audio = enabled;
        self
    }
    #[must_use]
    pub fn without_video(mut self) -> Self {
        self.omit_video = true;
        self
    }
    #[must_use]
    pub fn audio_codec(mut self, codec: impl Into<String>) -> Self {
        self.audio_encoder = self.audio_encoder.codec(codec);
        self
    }
    #[must_use]
    pub fn video_codec(mut self, codec: impl Into<String>) -> Self {
        self.video_encoder = self.video_encoder.codec(codec);
        self
    }
    #[must_use]
    pub fn video_settings(mut self, settings: Track) -> Self {
        self.video_encoder = settings;
        self
    }
    #[must_use]
    pub fn audio_settings(mut self, settings: Track) -> Self {
        self.audio_encoder = settings;
        self
    }
    #[must_use]
    pub fn video_filter(mut self, filter: impl Into<String>) -> Self {
        self.video_filters.push(filter.into());
        self
    }
    #[must_use]
    pub fn audio_filter(mut self, filter: impl Into<String>) -> Self {
        self.filters.push(filter.into());
        self
    }
    fn validate_settings(&self, files: Files, dest: &Path) -> Result<()> {
        protect_composition_input(files, self.media, dest)?;
        protect_composition_input(files, self.added, dest)?;
        if [self.offset, self.volume, self.original]
            .into_iter()
            .any(|v| !v.is_finite() || v < 0.0)
        {
            return Err(Error::invalid(
                "Audio mixing requires finite nonnegative offsets and gains and an audio encoder",
            ));
        }
        self.filters.checked()?;
        self.video_filters.checked()?;
        if self.loop_audio && self.added.local_path().is_none() {
            return Err(Error::invalid(
                "Looped audio must be local or downloaded first",
            ));
        }
        Ok(())
    }

    default_inspect!("inspection.mp4");
    /// The proposed graph includes primary audio. Source analysis resolves absent tracks and clamps the delay.
    pub fn inspect_for(&self, dest: impl AsRef<Path>) -> Result<TransformInspection> {
        self.validate_settings(Files::Preview, dest.as_ref())?;
        let (passes, _) = self.commands(Files::Preview, dest.as_ref(), None)?;
        Ok(describe(self.media, passes))
    }

    pub fn analyze_for(&self, dest: impl AsRef<Path>) -> Result<TransformInspection> {
        self.validate_settings(Files::Preview, dest.as_ref())?;
        let sources = self.sources()?;
        let (passes, _) = self.commands(Files::Preview, dest.as_ref(), Some(&sources))?;
        Ok(describe(self.media, passes))
    }

    fn commands(
        &self,
        files: Files,
        dest: &Path,
        sources: Option<&MixSources>,
    ) -> Result<(Vec<TransformPass>, bool)> {
        let audio_filters = &self.filters.entries;
        let video_filters = &self.video_filters.entries;
        let mut passes = Vec::new();
        let duration =
            sources.map_or_else(|| "[source-duration]".into(), |s| s.duration.to_string());
        let added_duration = sources.map_or_else(
            || "[added-duration]".into(),
            |s| s.added_duration.to_string(),
        );
        let mut args = files.input(self.media, 0)?;
        let mut added_args = files.input(self.added, 1)?;
        if self.loop_audio {
            let prepared = files.artifact("loop.wav", "[loop-audio]")?;
            added_args.extend(tokens(&[
                "-map",
                "0:a:0",
                "-af",
                &format!("atrim=duration={added_duration},asetpts=PTS-STARTPTS"),
                "-c:a",
                "pcm_f64le",
                "-f",
                "wav",
                "-rf64",
                "auto",
            ]));
            added_args.push(prepared.clone());
            passes.push(TransformPass::new(ProgressPhase::Analysis, added_args));
            args.extend(tokens(&["-stream_loop", "-1", "-i", &prepared]));
        } else {
            args.extend(added_args);
        }
        let format =
            "aresample=48000:async=1:first_pts=0,aformat=sample_rates=48000:channel_layouts=stereo";
        let delay =
            (sources.map_or(self.offset, |s| self.offset.min(s.duration)) * 48000.0).round() as u64;
        let mut graph = format!(
            "[1:a:0]asetpts=PTS-STARTPTS,{format},volume={},adelay={delay}S:all=1,apad[added]",
            self.volume
        );
        if sources.is_none_or(|s| s.audio) {
            graph.push_str(&format!(";[0:a:0]{format},volume={},apad[primary];[primary][added]amix=inputs=2:duration=first:dropout_transition=0:normalize={}[mix]",self.original,u8::from(self.normalize)));
        } else {
            graph.push_str(";[added]anull[mix]");
        }
        let filters = if audio_filters.is_empty() {
            "anull".to_owned()
        } else {
            audio_filters.join(",")
        };
        graph.push_str(&format!(";[mix]{filters}[out]"));
        args.extend(tokens(&["-filter_complex", &graph]));
        let video = sources.is_none_or(|s| s.video) && !self.omit_video && !audio_only(dest)?;
        if video {
            args.extend(tokens(&["-map", "0:V:0?"]));
            args.extend(encoder_args(
                &self.video_encoder,
                "v",
                !video_filters.is_empty(),
            )?);
            if !video_filters.is_empty() {
                args.extend(tokens(&["-vf", &video_filters.join(",")]));
            }
        }
        args.extend(tokens(&[
            "-map",
            "[out]",
            "-map_metadata",
            "0",
            "-map_chapters",
            "0",
            "-t",
            &duration,
        ]));
        args.extend(encoder_args(&self.audio_encoder, "a", true)?);
        args.push(files.output(dest)?);
        passes.push(TransformPass::new(ProgressPhase::Encoding, args));
        Ok((passes, video))
    }

    fn sources(&self) -> Result<MixSources> {
        let primary = probe_source(self.media)?;
        check_origin(&primary, true)?;
        if primary.has_video()
            && primary
                .audio()
                .is_some_and(|s| !origin(s).is_some_and(|v| v >= 0.0))
        {
            return Err(Error::invalid(
                "Original audio requires a known nonnegative timestamp relative to video",
            ));
        }
        let duration = primary
            .duration()
            .filter(|v| v.is_finite() && *v > 0.0)
            .ok_or_else(|| Error::invalid("Mixing requires a finite primary presentation"))?;
        let source = self.added.probe()?;
        if source.audio().is_none() {
            return Err(Error::invalid("The added media has no audio stream"));
        }
        let added_duration = source
            .duration()
            .filter(|v| v.is_finite() && *v > 0.0)
            .ok_or_else(|| Error::invalid("The added media requires a finite duration"))?;
        Ok(MixSources {
            duration,
            added_duration,
            video: primary.has_video(),
            audio: primary.has_audio(),
        })
    }

    pub fn save(&self, destination: impl AsRef<Path>) -> Result<ExportResult> {
        let dest = destination.as_ref();
        let work = stage(self.media)?;
        self.validate_settings(Files::Staged(&work), dest)?;
        let sources = self.sources()?;
        let (passes, video) = self.commands(Files::Staged(&work), dest, Some(&sources))?;
        for (i, pass) in passes.iter().enumerate() {
            let duration = if pass.phase == ProgressPhase::Analysis {
                Some(sources.added_duration)
            } else if self.filters.entries.is_empty() {
                Some(sources.duration)
            } else {
                None
            };
            pass.run(self.media, duration, i + 1, passes.len())?;
            if i + 1 < passes.len() {
                validate_output(Path::new(pass.args.last().unwrap()))?;
            }
        }
        publish_media(
            self.media,
            &work,
            &output_path(&work, dest)?,
            dest,
            video,
            true,
        )
    }
}

#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Fit {
    Contain,
    Cover,
    Stretch,
}

#[derive(Debug)]
pub struct Concat<'a> {
    media: &'a Media,
    following: &'a [Media],
    video: Option<(u32, u32, String, Fit)>,
    audio: Option<(u32, u8, Option<u32>)>,
    omit_audio: bool,
    codecs: Encoders,
}

impl Concat<'_> {
    #[must_use]
    pub fn conform_video(
        mut self,
        width: u32,
        height: u32,
        frame_rate: impl ToString,
        fit: Fit,
    ) -> Self {
        self.video = Some((width, height, frame_rate.to_string(), fit));
        self
    }
    #[must_use]
    pub fn conform_audio(mut self, rate: u32, channels: u8, source_channel: Option<u32>) -> Self {
        self.audio = Some((rate, channels, source_channel));
        self
    }
    #[must_use]
    pub fn without_audio(mut self) -> Self {
        self.omit_audio = true;
        self
    }
    #[must_use]
    pub fn video_codec(mut self, codec: impl Into<String>) -> Self {
        self.codecs.video = self.codecs.video.codec(codec);
        self
    }
    #[must_use]
    pub fn audio_codec(mut self, codec: impl Into<String>) -> Self {
        self.codecs.audio = self.codecs.audio.codec(codec);
        self
    }
    #[must_use]
    pub fn video_settings(mut self, settings: Track) -> Self {
        self.codecs.video = settings;
        self
    }
    #[must_use]
    pub fn audio_settings(mut self, settings: Track) -> Self {
        self.codecs.audio = settings;
        self
    }
    #[must_use]
    pub fn two_pass(mut self, bitrate: impl Into<String>) -> Self {
        self.codecs.two_pass = true;
        self.codecs.video = self.codecs.video.bitrate(bitrate.into());
        self
    }
    default_inspect!("inspection.mp4");
    pub fn inspect_for(&self, destination: impl AsRef<Path>) -> Result<TransformInspection> {
        Ok(describe(
            self.media,
            self.commands(Files::Preview, destination.as_ref())?,
        ))
    }

    fn commands(&self, files: Files, destination: &Path) -> Result<Vec<TransformPass>> {
        if self.following.is_empty() {
            return Err(Error::invalid("Concat requires at least two inputs"));
        }
        let (w, h, fps, fit) = self.video.as_ref().ok_or_else(|| {
            Error::invalid("Call conform_video before saving a transcoded concat")
        })?;
        let scale = crate::export::video_filter_chain(|output| {
            let output = match fit {
                Fit::Contain => output.contain(*w, *h, "black"),
                Fit::Cover => output.cover(*w, *h),
                Fit::Stretch => output.resize(Some(*w), Some(*h)),
            };
            output.frame_rate(fps)
        })?
        .join(",");
        if self.omit_audio == self.audio.is_some() {
            return Err(Error::invalid(
                "Choose either conform_audio or without_audio",
            ));
        }
        if self
            .audio
            .is_some_and(|(rate, channels, _)| rate == 0 || !matches!(channels, 1 | 2))
        {
            return Err(Error::invalid(
                "Audio conformance requires a positive rate and one or two channels",
            ));
        }
        let mut args = Vec::new();
        let mut branches = Vec::new();
        let mut pads = String::new();
        for (i, media) in std::iter::once(self.media)
            .chain(self.following.iter())
            .enumerate()
        {
            if media.has_input_options() {
                return Err(Error::invalid(
                    "Transcoded concat requires inputs without timing overrides",
                ));
            }
            protect_composition_input(files, media, destination)?;
            args.extend(files.input(media, i)?);
            branches.push(format!(
                "[{i}:V:0]{scale},setsar=1,setpts=PTS-STARTPTS[v{i}]"
            ));
            pads.push_str(&format!("[v{i}]"));
            if let Some((rate, channels, selected)) = self.audio {
                let pan = selected
                    .map(|ch| format!("pan=mono|c0=c{ch},"))
                    .unwrap_or_default();
                let layout = if channels == 1 { "mono" } else { "stereo" };
                branches.push(format!("[{i}:a:0]{pan}aresample={rate}:async=1:first_pts=0,aformat=sample_rates={rate}:channel_layouts={layout}[a{i}]"));
                pads.push_str(&format!("[a{i}]"));
            }
        }
        let audio = self.audio.is_some();
        let outputs = if audio { "[video][audio]" } else { "[video]" };
        branches.push(format!(
            "{pads}concat=n={}:v=1:a={}{outputs}",
            self.following.len() + 1,
            u8::from(audio)
        ));
        args.extend(tokens(&[
            "-filter_complex",
            &branches.join(";"),
            "-map",
            "[video]",
            "-map_metadata",
            "-1",
            "-map_chapters",
            "-1",
        ]));
        if audio {
            args.extend(tokens(&["-map", "[audio]"]));
        }
        self.codecs.passes(files, args, destination, true, audio)
    }

    pub fn save(&self, destination: impl AsRef<Path>) -> Result<ExportResult> {
        let dest = destination.as_ref();
        let work = stage(self.media)?;
        let passes = self.commands(Files::Staged(&work), dest)?;
        self.media.engine.report_phase(ProgressPhase::Probing)?;
        let mut duration = 0.0;
        for media in std::iter::once(self.media).chain(self.following.iter()) {
            let p = media.probe()?;
            check_origin(&p, false)?;
            duration += p
                .duration()
                .filter(|d| *d > 0.0 && p.has_video())
                .ok_or_else(|| {
                    Error::invalid("Every concat source needs video and a finite positive duration")
                })?;
            if let Some((_, _, selected)) = self.audio {
                let stream = p
                    .audio()
                    .ok_or_else(|| Error::invalid("Every concat input requires audio"))?;
                if !origin(stream).is_some_and(|v| v >= 0.0) {
                    return Err(Error::invalid(
                        "Every concat audio track requires a known nonnegative origin",
                    ));
                }
                if selected.is_some_and(|ch| {
                    stream
                        .get("channels")
                        .and_then(Value::as_u64)
                        .is_none_or(|n| u64::from(ch) >= n)
                }) {
                    return Err(Error::invalid(
                        "A concat input is missing the selected channel",
                    ));
                }
            }
        }
        for (i, pass) in passes.iter().enumerate() {
            pass.run(self.media, Some(duration), i + 1, passes.len())?;
        }
        publish_media(
            self.media,
            &work,
            &output_path(&work, dest)?,
            dest,
            true,
            self.audio.is_some(),
        )
    }
}

impl Media {
    pub fn gif(&self, width: u32, frame_rate: f64) -> Gif<'_> {
        Gif {
            media: self,
            width,
            fps: frame_rate,
            loop_count: 0,
            processing: Processing::default(),
        }
    }
    pub fn still(&self, duration: f64, frame_rate: u32) -> Still<'_> {
        Still {
            media: self,
            duration,
            fps: frame_rate,
            video_encoder: Track::default().codec("libx264"),
            filters: FilterList::default(),
        }
    }
    pub fn speed(&self, factor: f64) -> Speed<'_> {
        Speed {
            media: self,
            factor,
            selection: Vec::new(),
            omit_video: false,
            omit_audio: false,
            codecs: Encoders::default(),
            video_filters: FilterList::default(),
            audio_filters: vec![],
        }
    }
    pub fn mix_audio<'a>(&'a self, added: &'a Media) -> AudioMix<'a> {
        AudioMix {
            media: self,
            added,
            volume: 1.0,
            original: 1.0,
            normalize: false,
            offset: 0.0,
            loop_audio: false,
            omit_video: false,
            audio_encoder: Track::default(),
            video_encoder: Track::default(),
            video_filters: FilterList::default(),
            filters: FilterList::default(),
        }
    }
    pub fn background_music<'a>(&'a self, music: &'a Media) -> AudioMix<'a> {
        self.mix_audio(music).added_volume(0.2).repeat(true)
    }
    pub fn concat_transcoded<'a>(&'a self, following: &'a [Media]) -> Concat<'a> {
        Concat {
            media: self,
            following,
            video: None,
            audio: None,
            omit_audio: false,
            codecs: Encoders::default(),
        }
    }
}

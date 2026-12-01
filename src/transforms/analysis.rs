use super::*;
use serde::Serialize;
use serde_json::Value;
use std::fs::{self, File};
use std::io::{BufReader, Read};

#[derive(Debug)]
pub struct Waveform<'a> {
    media: &'a Media,
    width: u32,
    height: u32,
    colors: Vec<String>,
    processing: Processing,
    video_filters: FilterList,
}

impl Waveform<'_> {
    geometry!(video_filters);
    #[must_use]
    pub fn colors(mut self, colors: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.colors = colors.into_iter().map(Into::into).collect();
        self
    }
    #[must_use]
    pub fn clip(mut self, start: f64, duration: Option<f64>) -> Self {
        self.processing.clip = Some(Clip { start, duration });
        self
    }
    #[must_use]
    pub fn audio_filter(mut self, filter: impl Into<String>) -> Self {
        self.processing.filters.push(filter.into());
        self
    }
    #[must_use]
    pub fn video_filter(mut self, filter: impl Into<String>) -> Self {
        self.video_filters.push(filter.into());
        self
    }

    default_inspect!("waveform.png");
    pub fn inspect_for(&self, dest: impl AsRef<Path>) -> Result<TransformInspection> {
        Ok(describe(
            self.media,
            vec![self.command(Files::Preview, dest.as_ref())?],
        ))
    }

    fn command(&self, files: Files, dest: &Path) -> Result<TransformPass> {
        let encoder = super::images::codec(dest)?;
        if self.width == 0
            || self.height == 0
            || self.colors.is_empty()
            || self.colors.iter().any(|color| !valid_color(color))
        {
            return Err(Error::invalid(
                "Waveform images require positive dimensions and valid colors",
            ));
        }
        let mut chain = Vec::new();
        chain.extend_from_slice(self.processing.filters.checked()?);
        if let Some(clip) = self.processing.clip {
            chain.push(clip.filter(true)?);
        }
        chain.push(format!(
            "showwavespic=s={}x{}:colors={}",
            self.width,
            self.height,
            self.colors.join("|")
        ));
        chain.extend_from_slice(self.video_filters.checked()?);
        let mut args = files.input(self.media, 0)?;
        args.extend(tokens(&[
            "-filter_complex",
            &format!("[0:a:0]{}[waveform]", chain.join(",")),
            "-map",
            "[waveform]",
            "-frames:v",
            "1",
            "-update",
            "1",
        ]));
        args.extend(super::images::image_args(encoder));
        args.push(files.output(dest)?);
        Ok(TransformPass::new(ProgressPhase::Encoding, args))
    }

    pub fn save(&self, destination: impl AsRef<Path>) -> Result<ExportResult> {
        let dest = destination.as_ref();
        let work = stage(self.media)?;
        let staged = output_path(&work, dest)?;
        let pass = self.command(Files::Staged(&work), dest)?;
        // showwavespic emits a single timestamp irrespective of the source length.
        pass.run(self.media, None, 1, 1)?;
        self.media.engine.report_phase(ProgressPhase::Validation)?;
        super::images::image_dimensions(self.media, &staged, super::images::codec(dest)?)?;
        publish(self.media, &work, &staged, dest)
    }
}

/// Version 1 waveform data, compatible with the PHP package's JSON representation.
/// Each channel contains one signed [minimum, maximum] pair per bucket.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WaveformPeaks {
    pub version: u8,
    pub encoding: &'static str,
    pub sample_rate: u32,
    pub input_channels: usize,
    pub audio_track: usize,
    pub channel_mode: &'static str,
    pub frames: u64,
    pub duration: f64,
    pub samples_per_bucket: Option<u64>,
    pub bucket_count: usize,
    pub bucket_frames: Vec<u64>,
    pub bucket_durations: Vec<f64>,
    pub channels: Vec<Vec<[i16; 2]>>,
}

#[derive(Debug)]
pub struct Peaks<'a> {
    media: &'a Media,
    width: u64,
    target: Option<u32>,
    mono: bool,
    track: usize,
    processing: Processing,
}

#[derive(Debug)]
pub struct WaveformPeaksResult<E = ExportResult> {
    pub export: E,
    pub peaks: WaveformPeaks,
}

fn number(val: &Value) -> Option<f64> {
    val.as_f64()
        .or_else(|| val.as_str()?.parse().ok())
        .filter(|n| n.is_finite())
}

struct PcmFormat {
    rate: u32,
    channels: usize,
    layout: Option<String>,
}

impl Peaks<'_> {
    #[must_use]
    pub fn audio_track(mut self, track: usize) -> Self {
        self.track = track;
        self
    }
    #[must_use]
    pub fn mono(mut self, enabled: bool) -> Self {
        self.mono = enabled;
        self
    }
    #[must_use]
    pub fn buckets(mut self, count: u32) -> Self {
        self.target = Some(count);
        self
    }
    #[must_use]
    pub fn clip(mut self, start: f64, duration: Option<f64>) -> Self {
        self.processing.clip = Some(Clip { start, duration });
        self
    }
    #[must_use]
    pub fn audio_filter(mut self, filter: impl Into<String>) -> Self {
        self.processing.filters.push(filter.into());
        self
    }

    fn validate_settings(&self) -> Result<()> {
        if self.width == 0 || self.target.is_some_and(|n| n == 0 || n > 100_000) {
            return Err(Error::invalid(
                "Peaks require positive samples per bucket and at most 100000 buckets",
            ));
        }
        self.processing.filters.checked()?;
        if let Some(clip) = self.processing.clip {
            clip.validate()?;
        }
        Ok(())
    }

    default_inspect!("peaks.json");
    pub fn inspect_for(&self, _dest: impl AsRef<Path>) -> Result<TransformInspection> {
        self.validate_settings()?;
        Ok(describe(
            self.media,
            vec![self.command(Files::Preview, None)?],
        ))
    }

    /// Resolve the selected audio track’s sample rate, layout and downmix coefficients with FFprobe.
    pub fn analyze_for(&self, _dest: impl AsRef<Path>) -> Result<TransformInspection> {
        self.validate_settings()?;
        let metadata = probe_source(self.media)?;
        let format = self.pcm_format(&metadata)?;
        Ok(describe(
            self.media,
            vec![self.command(Files::Preview, Some(&format))?],
        ))
    }

    fn command(&self, files: Files, format: Option<&PcmFormat>) -> Result<TransformPass> {
        let mut chain = self.processing.filters.entries.clone();
        let mut args = files.input(self.media, 0)?;
        if self.mono {
            let terms = format.map_or_else(
                || "[channel-weights]".into(),
                |format| {
                    let coeff = 1.0 / format.channels as f64;
                    (0..format.channels)
                        .map(|n| format!("{coeff}*c{n}"))
                        .collect::<Vec<_>>()
                        .join("+")
                },
            );
            chain.push(format!("pan=mono|c0={terms}"));
        }
        if !chain.is_empty() {
            args.extend(tokens(&["-af", &chain.join(",")]));
        }
        args.extend(tokens(&[
            "-map",
            &format!("0:a:{}", self.track),
            "-vn",
            "-sn",
            "-dn",
            "-c:a",
            "pcm_s16le",
            "-ar",
            &format.map_or_else(|| "[sample-rate]".into(), |f| f.rate.to_string()),
        ]));
        if let Some(layout) = format
            .and_then(|f| f.layout.as_deref())
            .filter(|_| !self.mono)
        {
            args.extend(tokens(&["-ch_layout", layout]));
        } else {
            let channels = if self.mono {
                "1".into()
            } else {
                format.map_or_else(|| "[channels]".into(), |f| f.channels.to_string())
            };
            args.extend(tokens(&["-ac", &channels]));
        }
        if let Some(clip) = self.processing.clip {
            clip.append_output_args(&mut args)?;
        }
        args.extend(tokens(&[
            "-f",
            "s16le",
            &files.artifact("decoded.s16le", "[decoded-pcm]")?,
        ]));
        Ok(TransformPass::new(ProgressPhase::Analysis, args))
    }

    fn pcm_format(&self, metadata: &crate::ProbeResult) -> Result<PcmFormat> {
        let streams = metadata.audio_streams();
        let stream = streams
            .get(self.track)
            .ok_or_else(|| Error::invalid("The selected audio track does not exist"))?;
        let rate = stream
            .sample_rate()
            .ok_or_else(|| Error::invalid("The audio track requires a known sample rate"))?;
        let input_channels = stream
            .channels()
            .filter(|v| (1..=64).contains(v))
            .ok_or_else(|| Error::invalid("Audio tracks must have between 1 and 64 channels"))?
            as usize;
        let layout = stream
            .get("channel_layout")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && *s != "unknown");
        let layout = layout.map(|s| {
            s.split_once(" channels (")
                .and_then(|(_, v)| v.strip_suffix(')'))
                .unwrap_or(s)
                .to_owned()
        });
        Ok(PcmFormat {
            rate,
            channels: input_channels,
            layout,
        })
    }

    pub fn get(&self) -> Result<WaveformPeaks> {
        let work = stage(self.media)?;
        self.validate_settings()?;
        let metadata = probe_source(self.media)?;
        let format = self.pcm_format(&metadata)?;
        let input_channels = format.channels;
        let channels = if self.mono { 1 } else { input_channels };
        let rate = format.rate;
        let pass = self.command(Files::Staged(&work), Some(&format))?;
        let duration = self
            .processing
            .estimate(metadata.duration())
            .filter(|_| self.processing.filters.entries.is_empty());
        pass.run(self.media, duration, 1, 1)?;
        self.media.engine.report_phase(ProgressPhase::Validation)?;
        let pcm = work.path().join("decoded.s16le");
        let bytes = fs::metadata(&pcm)?.len();
        let frame_bytes = channels * 2;
        if bytes % frame_bytes as u64 != 0 {
            return Err(Error::invalid("The PCM stream has an incomplete frame"));
        }
        let frames = bytes / frame_bytes as u64;
        let count = self
            .target
            .map(|n| frames.min(n.into()))
            .unwrap_or_else(|| frames.div_ceil(self.width));
        if count > 100_000 / channels as u64 {
            return Err(Error::invalid(
                "Peaks exceed 100000 channel buckets; request fewer buckets",
            ));
        }
        let mut file = BufReader::new(File::open(&pcm)?);
        let mut data = vec![Vec::with_capacity(count as usize); channels];
        let mut lengths = Vec::with_capacity(count as usize);
        let mut buffer = vec![0u8; (32768 / frame_bytes) * frame_bytes];
        for i in 0..count {
            let length = if self.target.is_some() {
                frames / count + u64::from(i < frames % count)
            } else {
                self.width.min(frames - i * self.width)
            };
            lengths.push(length);
            let mut extrema = vec![[i16::MAX, i16::MIN]; channels];
            let mut remaining = length;
            while remaining > 0 {
                self.media.engine.check()?;
                let read_frames = remaining.min((buffer.len() / frame_bytes) as u64);
                let bytes = &mut buffer[..read_frames as usize * frame_bytes];
                file.read_exact(bytes)?;
                for frame in bytes.chunks_exact(frame_bytes) {
                    for (ch, pair) in frame.as_chunks::<2>().0.iter().enumerate() {
                        let value = i16::from_le_bytes(*pair);
                        extrema[ch][0] = extrema[ch][0].min(value);
                        extrema[ch][1] = extrema[ch][1].max(value);
                    }
                }
                remaining -= read_frames;
            }
            for (dest, peak) in data.iter_mut().zip(extrema) {
                dest.push(peak);
            }
        }
        Ok(WaveformPeaks {
            version: 1,
            encoding: "signed-16-bit",
            sample_rate: rate,
            input_channels,
            audio_track: self.track,
            channel_mode: if self.mono { "mono" } else { "separate" },
            frames,
            duration: frames as f64 / f64::from(rate),
            samples_per_bucket: self.target.is_none().then_some(self.width),
            bucket_count: count as usize,
            bucket_durations: lengths
                .iter()
                .map(|n| *n as f64 / f64::from(rate))
                .collect(),
            bucket_frames: lengths,
            channels: data,
        })
    }

    pub fn save(&self, destination: impl AsRef<Path>) -> Result<WaveformPeaksResult> {
        let dest = destination.as_ref();
        let peaks = self.get()?;
        let work = Workspace::new(&self.media.engine)?;
        let staged = work.path().join("peaks.json");
        fs::write(
            &staged,
            serde_json::to_vec(&peaks).map_err(|e| Error::invalid(e.to_string()))?,
        )?;
        Ok(WaveformPeaksResult {
            export: publish(self.media, &work, &staged, dest)?,
            peaks,
        })
    }
}

#[derive(Clone, Debug)]
pub struct LoudnessStats {
    pub input_integrated: Option<f64>,
    pub input_true_peak: Option<f64>,
    pub input_range: Option<f64>,
    pub input_threshold: Option<f64>,
    pub output_integrated: Option<f64>,
    pub output_true_peak: Option<f64>,
    pub output_range: Option<f64>,
    pub output_threshold: Option<f64>,
    pub target_offset: Option<f64>,
    pub mode: String,
}

impl LoudnessStats {
    fn from_output(text: &str) -> Result<Self> {
        // FFmpeg writes diagnostics around a standalone JSON report to stderr.
        let (start, end) = text
            .rfind('{')
            .zip(text.rfind('}'))
            .filter(|(s, e)| s < e)
            .ok_or_else(|| Error::invalid("Missing loudness report"))?;
        let obj: Value = serde_json::from_str(&text[start..=end])
            .map_err(|_| Error::invalid("Invalid loudness report"))?;
        let read = |key: &str| -> Result<Option<f64>> {
            let value = obj
                .get(key)
                .ok_or_else(|| Error::invalid(format!("Missing loudness statistic {key}")))?;
            if let Some(s) = value.as_str()
                && matches!(
                    s.to_ascii_lowercase().as_str(),
                    "-inf" | "+inf" | "inf" | "nan"
                )
            {
                return Ok(None);
            }
            number(value)
                .map(Some)
                .ok_or_else(|| Error::invalid(format!("Invalid loudness statistic {key}")))
        };
        let mode = obj
            .get("normalization_type")
            .and_then(Value::as_str)
            .filter(|m| matches!(*m, "linear" | "dynamic"))
            .ok_or_else(|| Error::invalid("Invalid loudness normalization mode"))?;
        Ok(Self {
            input_integrated: read("input_i")?,
            input_true_peak: read("input_tp")?,
            input_range: read("input_lra")?,
            input_threshold: read("input_thresh")?,
            output_integrated: read("output_i")?,
            output_true_peak: read("output_tp")?,
            output_range: read("output_lra")?,
            output_threshold: read("output_thresh")?,
            target_offset: read("target_offset")?,
            mode: mode.into(),
        })
    }
    pub fn silent(&self) -> bool {
        self.input_integrated.is_none() && self.input_true_peak.is_none()
    }
    pub fn finite(&self) -> bool {
        [
            self.input_integrated,
            self.input_true_peak,
            self.input_range,
            self.input_threshold,
            self.target_offset,
        ]
        .iter()
        .all(Option::is_some)
    }
    fn measurements(&self) -> Option<String> {
        let (i, tp, lra, thresh, offset) = (
            self.input_integrated?,
            self.input_true_peak?,
            self.input_range?,
            self.input_threshold?,
            self.target_offset?,
        );
        if !(-99.0..=0.0).contains(&i)
            || !(-99.0..=99.0).contains(&tp)
            || !(0.0..=99.0).contains(&lra)
            || !(-99.0..=0.0).contains(&thresh)
            || offset.abs() > 99.0
        {
            return None;
        }
        Some(format!(
            ":measured_I={i}:measured_TP={tp}:measured_LRA={lra}:measured_thresh={thresh}:offset={offset}"
        ))
    }
}

#[derive(Debug)]
pub struct Loudness<'a> {
    media: &'a Media,
    integrated: f64,
    true_peak: f64,
    range: f64,
    linear: bool,
    rate: u32,
    track: u32,
    encoder: Track,
    processing: Processing,
}

#[derive(Debug)]
pub struct LoudnessResult<E = ExportResult> {
    pub export: E,
    pub measurement: LoudnessStats,
    pub normalization: LoudnessStats,
    pub requested_mode: &'static str,
    pub sample_rate: u32,
}

impl<E> LoudnessResult<E> {
    pub fn actual_mode(&self) -> &str {
        &self.normalization.mode
    }
}

impl Loudness<'_> {
    #[must_use]
    pub fn targets(mut self, integrated: f64, true_peak: f64, range: f64) -> Self {
        self.integrated = integrated;
        self.true_peak = true_peak;
        self.range = range;
        self
    }
    #[must_use]
    pub fn linear(mut self, enabled: bool) -> Self {
        self.linear = enabled;
        self
    }
    #[must_use]
    pub fn sample_rate(mut self, hz: u32) -> Self {
        self.rate = hz;
        self
    }
    #[must_use]
    pub fn audio_track(mut self, track: u32) -> Self {
        self.track = track;
        self
    }
    #[must_use]
    pub fn audio_codec(mut self, codec: impl Into<String>) -> Self {
        self.encoder = self.encoder.codec(codec);
        self
    }
    #[must_use]
    pub fn audio_settings(mut self, settings: Track) -> Self {
        self.encoder = settings;
        self
    }
    #[must_use]
    pub fn audio_filter(mut self, filter: impl Into<String>) -> Self {
        self.processing.filters.push(filter.into());
        self
    }
    #[must_use]
    pub fn clip(mut self, start: f64, duration: Option<f64>) -> Self {
        self.processing.clip = Some(Clip { start, duration });
        self
    }

    default_inspect!("inspection.wav");
    pub fn inspect_for(&self, dest: impl AsRef<Path>) -> Result<TransformInspection> {
        let files = Files::Preview;
        let prepare = self.prepare(files)?;
        let measure = self.measure(files)?;
        let normalize=self.normalize(files,dest.as_ref(),":measured_I=[measured_I]:measured_TP=[measured_TP]:measured_LRA=[measured_LRA]:measured_thresh=[measured_thresh]:offset=[offset]")?;
        Ok(describe(self.media, vec![prepare, measure, normalize]))
    }

    fn encoder(&self) -> Result<Vec<String>> {
        if !(-70.0..=-5.0).contains(&self.integrated)
            || !(-9.0..=0.0).contains(&self.true_peak)
            || !(1.0..=50.0).contains(&self.range)
            || !(8000..=192000).contains(&self.rate)
        {
            return Err(Error::invalid(
                "Unsupported loudness targets, sample rate or audio codec",
            ));
        }
        let encoder = encoder_args(&self.encoder, "a", true)?;
        if encoder
            .as_chunks::<2>()
            .0
            .iter()
            .any(|p| matches!(&*p[0], "-ar:a" | "-ac:a" | "-channel_layout:a"))
        {
            return Err(Error::invalid(
                "Set sample_rate on the loudness builder and use audio_filter for channel processing",
            ));
        }
        Ok(encoder)
    }

    fn prepare(&self, files: Files) -> Result<TransformPass> {
        let mut filters = self.processing.chain(true)?;
        filters.push(format!("aresample={}", self.rate));
        let source = files.artifact("prepared.nut", "[prepared-audio]")?;
        let mut args = files.input(self.media, 0)?;
        args.extend(tokens(&[
            "-map",
            &format!("0:a:{}", self.track),
            "-vn",
            "-af",
            &filters.join(","),
            "-map_metadata",
            "0",
            "-c:a",
            "pcm_f64le",
            "-f",
            "nut",
        ]));
        args.push(source);
        Ok(TransformPass::new(ProgressPhase::Analysis, args))
    }

    fn filter(&self) -> String {
        format!(
            "loudnorm=I={}:TP={}:LRA={}:linear={}:print_format=json",
            self.integrated, self.true_peak, self.range, self.linear
        )
    }

    fn measure(&self, files: Files) -> Result<TransformPass> {
        let src = files.artifact("prepared.nut", "[prepared-audio]")?;
        Ok(TransformPass::new(
            ProgressPhase::Analysis,
            tokens(&[
                "-loglevel",
                "info",
                "-i",
                &src,
                "-af",
                &self.filter(),
                "-f",
                "null",
                "-",
            ]),
        ))
    }

    fn normalize(&self, files: Files, dest: &Path, measurements: &str) -> Result<TransformPass> {
        let src = files.artifact("prepared.nut", "[prepared-audio]")?;
        let final_filter = self.filter() + measurements;
        let mut final_args = tokens(&[
            "-loglevel",
            "info",
            "-i",
            &src,
            "-map",
            "0:a:0",
            "-vn",
            "-af",
            &final_filter,
            "-ar",
            &self.rate.to_string(),
        ]);
        final_args.extend(self.encoder()?);
        final_args.push(files.output(dest)?);
        Ok(TransformPass::new(ProgressPhase::Encoding, final_args))
    }

    pub fn save(&self, destination: impl AsRef<Path>) -> Result<LoudnessResult> {
        let dest = destination.as_ref();
        let work = stage(self.media)?;
        let files = Files::Staged(&work);
        let staged = output_path(&work, dest)?;
        self.encoder()?;
        let prepare = self.prepare(files)?;
        let duration = if self.processing.filters.entries.is_empty() {
            self.processing.estimate(progress_duration(self.media)?)
        } else {
            None
        };
        prepare.run(self.media, duration, 1, 3)?;
        validate_output(&work.path().join("prepared.nut"))?;
        let report = self.measure(files)?.run(self.media, duration, 2, 3)?;
        let measurement = LoudnessStats::from_output(&report.stderr)?;
        let output = self
            .normalize(files, dest, &measurement.measurements().unwrap_or_default())?
            .run(self.media, duration, 3, 3)?;
        let normalization = LoudnessStats::from_output(&output.stderr)?;
        Ok(LoudnessResult {
            export: publish_media(self.media, &work, &staged, dest, false, true)?,
            measurement,
            normalization,
            requested_mode: if self.linear { "linear" } else { "dynamic" },
            sample_rate: self.rate,
        })
    }
}

impl Media {
    pub fn waveform(&self, width: u32, height: u32) -> Waveform<'_> {
        Waveform {
            media: self,
            width,
            height,
            colors: vec!["blue".into()],
            processing: Processing::default(),
            video_filters: FilterList::default(),
        }
    }
    pub fn waveform_peaks(&self, samples_per_bucket: u64) -> Peaks<'_> {
        Peaks {
            media: self,
            width: samples_per_bucket,
            target: None,
            mono: false,
            track: 0,
            processing: Processing::default(),
        }
    }
    pub fn normalize_loudness(&self) -> Loudness<'_> {
        Loudness {
            media: self,
            integrated: -23.0,
            true_peak: -2.0,
            range: 7.0,
            linear: true,
            rate: 48000,
            track: 0,
            encoder: Track::default().codec("aac"),
            processing: Processing::default(),
        }
    }
    pub fn analyze_audio(&self, filter: &str, track: u32) -> Result<crate::ProcessOutput> {
        validate_filter(filter)?;
        self.engine.report_phase(ProgressPhase::Staging)?;
        let mut args = self.input_args()?;
        args.extend(tokens(&[
            "-loglevel",
            "info",
            "-map",
            &format!("0:a:{track}"),
            "-vn",
            "-sn",
            "-dn",
            "-af",
            filter,
            "-f",
            "null",
            "-",
        ]));
        self.engine
            .run_pass(&args, ProgressPhase::Analysis, None, 1, 1)
    }
    pub fn volume_detect(&self, track: u32) -> Result<crate::ProcessOutput> {
        self.analyze_audio("volumedetect", track)
    }
}

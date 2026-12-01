use super::*;
use serde::Serialize;
use serde_json::Value;
use std::fs::{self, File};
use std::io::{BufReader, Read};

/// Renders the first audio track as a single waveform image with FFmpeg's `showwavespic`
/// filter. Created by [`Media::waveform`].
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
    /// Replaces the drawing colors, which default to blue. `showwavespic` uses one color per
    /// channel; each is a name or an RGB or RGBA hex value with a `#` or `0x` prefix.
    #[must_use]
    pub fn colors(mut self, colors: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.colors = colors.into_iter().map(Into::into).collect();
        self
    }
    /// Draws only `duration` seconds of audio from `start` seconds; `None` continues to the end.
    #[must_use]
    pub fn clip(mut self, start: f64, duration: Option<f64>) -> Self {
        self.processing.clip = Some(Clip { start, duration });
        self
    }
    /// Appends an FFmpeg audio filter. Audio filters run before the clip, so their timestamps
    /// are source times.
    #[must_use]
    pub fn audio_filter(mut self, filter: impl Into<String>) -> Self {
        self.processing.filters.push(filter.into());
        self
    }
    /// Appends an FFmpeg video filter that processes the rendered waveform image. Geometry
    /// methods add to the same chain in call order.
    #[must_use]
    pub fn video_filter(mut self, filter: impl Into<String>) -> Self {
        self.video_filters.push(filter.into());
        self
    }

    default_inspect!("waveform.png");
    /// Describes the FFmpeg pass for saving to `dest` without accessing files or running
    /// processes. The extension of `dest` selects PNG or JPEG encoding.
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

    /// Renders the waveform and publishes it at `destination`, which needs a `.png`, `.jpg` or
    /// `.jpeg` extension. The image format and dimensions are checked before publication.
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
    /// The format version, always 1.
    pub version: u8,
    /// The sample encoding of the extrema, always `signed-16-bit`.
    pub encoding: &'static str,
    /// The sample rate of the decoded audio track in hertz.
    pub sample_rate: u32,
    /// The number of channels in the audio track before any mono downmix.
    pub input_channels: usize,
    /// The zero-based index of the analyzed track among the audio streams.
    pub audio_track: usize,
    /// `mono` when the channels were mixed into one, or `separate` when each channel keeps
    /// its own extrema.
    pub channel_mode: &'static str,
    /// The number of decoded sample frames, after clipping and filters.
    pub frames: u64,
    /// The length of the decoded audio in seconds, computed from `frames` and `sample_rate`.
    pub duration: f64,
    /// The fixed number of sample frames per bucket, or `None` when [`Peaks::buckets`]
    /// requested a bucket count instead.
    pub samples_per_bucket: Option<u64>,
    /// The number of buckets in each channel.
    pub bucket_count: usize,
    /// The number of sample frames in each bucket.
    pub bucket_frames: Vec<u64>,
    /// The length of each bucket in seconds.
    pub bucket_durations: Vec<f64>,
    /// The extrema grouped by channel, then by bucket, as signed 16-bit `[minimum, maximum]`
    /// pairs.
    pub channels: Vec<Vec<[i16; 2]>>,
}

/// Decodes one audio track to signed 16-bit PCM and reports the minimum and maximum sample of
/// each bucket. Created by [`Media::waveform_peaks`].
#[derive(Debug)]
pub struct Peaks<'a> {
    media: &'a Media,
    width: u64,
    target: Option<u32>,
    mono: bool,
    track: usize,
    processing: Processing,
}

/// Waveform peaks together with the receipt of their published JSON file.
#[derive(Debug)]
pub struct WaveformPeaksResult<E = ExportResult> {
    /// The receipt of the JSON file: an [`ExportResult`] from [`Peaks::save`], or a disk
    /// receipt from the Laravel service.
    pub export: E,
    /// The peaks written to the JSON file.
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
    /// Selects the audio track by its zero-based index among the audio streams. Defaults to
    /// the first audio track.
    #[must_use]
    pub fn audio_track(mut self, track: usize) -> Self {
        self.track = track;
        self
    }
    /// Mixes all channels into one with equal weights, using FFmpeg's `pan` filter. Off by
    /// default, which keeps separate extrema for each channel.
    #[must_use]
    pub fn mono(mut self, enabled: bool) -> Self {
        self.mono = enabled;
        self
    }
    /// Splits the audio into this many buckets of nearly equal length instead of a fixed number
    /// of samples per bucket. Accepts 1 to 100,000; audio with fewer frames than `count`
    /// returns one bucket per frame.
    #[must_use]
    pub fn buckets(mut self, count: u32) -> Self {
        self.target = Some(count);
        self
    }
    /// Analyzes only `duration` seconds from `start` seconds; `None` continues to the end.
    #[must_use]
    pub fn clip(mut self, start: f64, duration: Option<f64>) -> Self {
        self.processing.clip = Some(Clip { start, duration });
        self
    }
    /// Appends an FFmpeg audio filter. Audio filters run before the clip and the mono downmix,
    /// so their timestamps are source times.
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
    /// Describes the PCM decode pass without probing the source or running FFmpeg. The sample
    /// rate, channel count and mono weights appear as placeholders; the destination is unused.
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

    /// Decodes the selected track and returns the peaks in memory without writing a file.
    /// Fails when the result would exceed 100,000 buckets across all channels.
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

    /// Computes the peaks, publishes them as version 1 JSON at `destination` and returns them
    /// with the file receipt.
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

/// Statistics from one run of FFmpeg's `loudnorm` filter. Values that FFmpeg reports as
/// infinite or NaN, as it can for silence, are `None`.
#[derive(Clone, Debug)]
pub struct LoudnessStats {
    /// The integrated loudness of the input in LUFS (`input_i`).
    pub input_integrated: Option<f64>,
    /// The true peak of the input in dBTP (`input_tp`).
    pub input_true_peak: Option<f64>,
    /// The loudness range of the input in LU (`input_lra`).
    pub input_range: Option<f64>,
    /// The gating threshold of the input in LUFS (`input_thresh`).
    pub input_threshold: Option<f64>,
    /// The integrated loudness of the output in LUFS (`output_i`).
    pub output_integrated: Option<f64>,
    /// The true peak of the output in dBTP (`output_tp`).
    pub output_true_peak: Option<f64>,
    /// The loudness range of the output in LU (`output_lra`).
    pub output_range: Option<f64>,
    /// The gating threshold of the output in LUFS (`output_thresh`).
    pub output_threshold: Option<f64>,
    /// The gain offset in LU that `loudnorm` suggests for a second pass (`target_offset`).
    /// The normalization pass feeds it back as the `offset` option.
    pub target_offset: Option<f64>,
    /// The normalization type FFmpeg used: `linear` or `dynamic`.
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
    /// Returns true when the input has neither a finite integrated loudness nor a finite true
    /// peak, as FFmpeg reports for silence.
    pub fn silent(&self) -> bool {
        self.input_integrated.is_none() && self.input_true_peak.is_none()
    }
    /// Returns true when the input integrated loudness, true peak, loudness range, threshold
    /// and target offset are all finite.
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

/// Normalizes one audio track to a loudness target with FFmpeg's `loudnorm` filter. A
/// measurement pass and a normalization pass read the same private lossless decode. Created
/// by [`Media::normalize_loudness`].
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

/// The receipt of a normalized audio file and the `loudnorm` statistics of both passes.
#[derive(Debug)]
pub struct LoudnessResult<E = ExportResult> {
    /// The receipt of the audio file: an [`ExportResult`] from [`Loudness::save`], or a disk
    /// receipt from the Laravel service.
    pub export: E,
    /// The statistics of the measurement pass, which describe the prepared input.
    pub measurement: LoudnessStats,
    /// The statistics of the normalization pass, including the output loudness and the mode
    /// FFmpeg used.
    pub normalization: LoudnessStats,
    /// `linear` or `dynamic`, as requested with [`Loudness::linear`].
    pub requested_mode: &'static str,
    /// The sample rate of the normalized audio in hertz.
    pub sample_rate: u32,
}

impl<E> LoudnessResult<E> {
    /// Returns the normalization mode FFmpeg used. It can be `dynamic` even when `linear` was
    /// requested, because FFmpeg may fall back to dynamic normalization.
    pub fn actual_mode(&self) -> &str {
        &self.normalization.mode
    }
}

impl Loudness<'_> {
    /// Sets the integrated loudness target in LUFS (-70 to -5), the true-peak ceiling in dBTP
    /// (-9 to 0) and the loudness range target in LU (1 to 50). Defaults to -23, -2 and 7.
    #[must_use]
    pub fn targets(mut self, integrated: f64, true_peak: f64, range: f64) -> Self {
        self.integrated = integrated;
        self.true_peak = true_peak;
        self.range = range;
        self
    }
    /// Requests linear normalization, which applies one gain to the whole track, instead of
    /// dynamic normalization. Enabled by default.
    #[must_use]
    pub fn linear(mut self, enabled: bool) -> Self {
        self.linear = enabled;
        self
    }
    /// Sets the sample rate in hertz for the prepared decode and the output, from 8,000 to
    /// 192,000. Defaults to 48,000.
    #[must_use]
    pub fn sample_rate(mut self, hz: u32) -> Self {
        self.rate = hz;
        self
    }
    /// Selects the audio track by its zero-based index among the audio streams. Defaults to
    /// the first audio track.
    #[must_use]
    pub fn audio_track(mut self, track: u32) -> Self {
        self.track = track;
        self
    }
    /// Sets the output audio encoder, such as `pcm_s24le`. Defaults to `aac`; stream copy is
    /// rejected because the audio is always filtered.
    #[must_use]
    pub fn audio_codec(mut self, codec: impl Into<String>) -> Self {
        self.encoder = self.encoder.codec(codec);
        self
    }
    /// Replaces the output encoder settings, including the default `aac` codec. Settings for
    /// the sample rate or channels are rejected; use [`Loudness::sample_rate`] and an audio
    /// filter instead.
    #[must_use]
    pub fn audio_settings(mut self, settings: Track) -> Self {
        self.encoder = settings;
        self
    }
    /// Appends an FFmpeg audio filter, such as a `pan` downmix, that runs before measurement.
    /// Audio filters run after the clip, so their timestamps are relative to the clip start.
    #[must_use]
    pub fn audio_filter(mut self, filter: impl Into<String>) -> Self {
        self.processing.filters.push(filter.into());
        self
    }
    /// Normalizes only `duration` seconds from `start` seconds; `None` continues to the end.
    #[must_use]
    pub fn clip(mut self, start: f64, duration: Option<f64>) -> Self {
        self.processing.clip = Some(Clip { start, duration });
        self
    }

    default_inspect!("inspection.wav");
    /// Describes the decode, measurement and normalization passes without running FFmpeg.
    /// Placeholders such as `[measured_I]` stand in for the values the measurement supplies.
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

    /// Runs the decode, measurement and normalization passes, publishes the audio-only result
    /// at `destination` and returns it with both `loudnorm` reports.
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
    /// Starts a [`Waveform`] image of `width` by `height` pixels, drawn in blue unless
    /// [`Waveform::colors`] changes it.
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
    /// Starts a [`Peaks`] builder that reads the first audio track in buckets of
    /// `samples_per_bucket` sample frames, keeping the channels separate.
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
    /// Starts a [`Loudness`] builder for the first audio track with targets of -23 LUFS,
    /// -2 dBTP and 7 LU, linear mode, 48 kHz output and AAC encoding.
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
    /// Runs an FFmpeg audio filter, such as `volumedetect`, over the audio track with the given
    /// zero-based index and discards the audio. The filter's report is in the returned `stderr`.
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
    /// Measures the audio track with the given zero-based index using FFmpeg's `volumedetect`
    /// filter. The mean and maximum volume in decibels are in the returned `stderr`.
    pub fn volume_detect(&self, track: u32) -> Result<crate::ProcessOutput> {
        self.analyze_audio("volumedetect", track)
    }
}

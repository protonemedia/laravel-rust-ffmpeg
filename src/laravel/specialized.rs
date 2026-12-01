//! Specialized exports that render on Laravel's blocking pool and publish to named disks.
use super::{DiskExportResult, DiskPath, ExportOperation, MediaService};
use crate::Error;
use crate::transforms::{Loudness, LoudnessResult, Peaks, Storyboard, WaveformPeaksResult};
use ::laravel::Result;
use std::path::Path;

/// Loudness measurements with the disk receipt, returned by [`MediaService::normalize_loudness`].
pub type DiskLoudnessResult = LoudnessResult<DiskExportResult>;
/// Decoded peaks with the disk receipt, returned by [`MediaService::waveform_peaks`].
pub type DiskWaveformPeaksResult = WaveformPeaksResult<DiskExportResult>;

pub(super) enum Layout {
    /// Stage the entry and its descendants together, as in ordinary single-entry exports.
    EntryDirectory,
    /// Reproduce the disk's key hierarchy so references between sibling directories resolve.
    DiskKeys,
}

impl Layout {
    pub(super) fn split<'a>(&self, key: &'a str) -> (&'a str, &'a str) {
        match self {
            Self::EntryDirectory => key.rsplit_once('/').unwrap_or(("", key)),
            Self::DiskKeys => ("", key),
        }
    }
}

impl MediaService {
    /// Normalize and publish an audio track. The receipt and measurements come from one render.
    pub async fn normalize_loudness<F>(
        &self,
        input: &DiskPath,
        output: &DiskPath,
        configure: F,
    ) -> Result<DiskLoudnessResult>
    where
        F: for<'a> FnOnce(Loudness<'a>) -> Loudness<'a> + Send + 'static,
    {
        if !crate::transforms::audio_only(Path::new(&output.path))? {
            ExportOperation::Encode.validate(output)?;
        }
        let (export, local) = self
            .render_with(
                input,
                output,
                None,
                None,
                Layout::EntryDirectory,
                move |media, target, _| {
                    let result = configure(media.normalize_loudness()).save(target)?;
                    Ok((result.export.clone(), result))
                },
            )
            .await?;
        Ok(LoudnessResult {
            export,
            measurement: local.measurement,
            normalization: local.normalization,
            requested_mode: local.requested_mode,
            sample_rate: local.sample_rate,
        })
    }

    /// Publish the versioned waveform JSON and return the same decoded extrema in memory.
    pub async fn waveform_peaks<F>(
        &self,
        input: &DiskPath,
        output: &DiskPath,
        samples_per_bucket: u64,
        configure: F,
    ) -> Result<DiskWaveformPeaksResult>
    where
        F: for<'a> FnOnce(Peaks<'a>) -> Peaks<'a> + Send + 'static,
    {
        ExportOperation::WaveformPeaks { samples_per_bucket }.validate(output)?;
        let (export, peaks) = self
            .render_with(
                input,
                output,
                None,
                None,
                Layout::EntryDirectory,
                move |media, target, _| {
                    let result =
                        configure(media.waveform_peaks(samples_per_bucket)).save(target)?;
                    Ok((result.export, result.peaks))
                },
            )
            .await?;
        Ok(WaveformPeaksResult { export, peaks })
    }

    /// Publish each numbered sheet on the same disk as the VTT, then replace the VTT entry.
    /// Use a fresh sheet prefix when replacing a storyboard that might still be playing.
    pub async fn storyboard<F>(
        &self,
        input: &DiskPath,
        sheets: &DiskPath,
        vtt: &DiskPath,
        every: f64,
        configure: F,
    ) -> Result<DiskExportResult>
    where
        F: for<'a> FnOnce(Storyboard<'a>) -> Storyboard<'a> + Send + 'static,
    {
        sheets.validate()?;
        vtt.validate()?;
        if sheets.disk != vtt.disk
            || !vtt
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("vtt"))
        {
            return Err(
                Error::invalid("Choose a sheet pattern and a .vtt entry on the same disk").into(),
            );
        }
        let pattern = sheets.path.clone();
        let (receipt, ()) = self
            .render_with(
                input,
                vtt,
                None,
                None,
                Layout::DiskKeys,
                move |media, target, root| {
                    let files = configure(media.storyboard(every))
                        .vtt(target)
                        .save(root.join(pattern))?;
                    Ok((files, ()))
                },
            )
            .await?;
        Ok(receipt)
    }
}

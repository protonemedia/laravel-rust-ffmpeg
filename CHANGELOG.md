# Changelog

<a name="unreleased"></a>

## Unreleased

## 0.3.0-beta.2 - 2026-12-27

- Support Laravel Rust 0.6 and 0.7. The crate still supports Laravel Rust 0.5.

## 0.3.0-beta.1 - 2026-12-22

- Require Laravel Rust 0.5. Applications on Laravel Rust 0.3 should stay on 0.2.0-beta.2.
- Awaiting `dispatch` on an export or composition now returns Laravel's `Option<JobId>`. It's always `Some`, because these jobs aren't unique. The `queue` methods still return a `JobId`.

## 0.2.0-beta.2 - 2026-12-12

- Add `Output::subtitle(codec)` to set the subtitle codec (`-c:s`), such as `mov_text` or `webvtt`.
- Add `pixel_format(format)` on export settings and `Track` (`-pix_fmt`). An explicit format replaces the `yuv420p` default of `libx264`.
- Add `Output::audio_channels(count)` to set the channel count of every audio track (`-ac`). A track's `channels` still overrides it.
- Add `Output::fast_start()` to move the MP4 index to the start of the file (`-movflags +faststart`). Only MP4, M4V, M4A, MOV and 3GP destinations accept it.
- Add `keyframe_interval(frames)` on export settings and `Track` for fixed GOPs (`-g`, `-keyint_min` and `-sc_threshold 0`). DASH exports reject these settings, since DASH sets each segment's keyframes.
- Add `Media::hardware_decoding` with `HardwareDecoding::new("cuda").device("0").output_format("cuda")` to decode an input on a hardware device (`-hwaccel`).
- Add `Export::hardware_device` with `HardwareDevice::new("vaapi", "base").path("/dev/dri/renderD128")` and `HardwareDevice::new("qsv", "derived").derived_from("base").for_filters()` to declare hardware devices (`-init_hw_device` and `-filter_hw_device`).
- Keep live HLS sessions running when a poll or an `on_publish` callback falls behind FFmpeg. Before, a delay longer than the window failed the session with a sequence gap error.

## 0.2.0-beta.1 - 2026-12-11

- Require Laravel Rust 0.3. Applications on Laravel Rust 0.1 should stay on 0.1.0-beta.3.
- Add `ExportJob::plan`, `CompositionJob::plan`, and `ParallelHlsJob::export`, with `CompositionPlan::inputs`, `CompositionPlan::outputs`, and `CompositionOutput::destination`, so tests may check a queued export's destination with Laravel's queue fake.
- Add `Ffmpeg::fake`, which answers FFmpeg and FFprobe in feature tests without the binaries and records the exports the application saves. Describe inputs with `FakeMedia`, fail inputs or destinations, and check exports with `assert_saved` and the other assertions. Its placeholders use the same format as Laravel PHP's `FFMpeg::fake`.
- Answer DASH exports, waveform peaks, loudness normalization, and the `volumedetect` filter with the FFmpeg fake, and record compositions and parallel HLS exports.

## 0.1.0-beta.3

- Set JPEG quality on a single frame with `frame(at).quality(3)` before calling `get` or `save`.
- Accept plain dimensions in `Output::resize`, as on frame builders. Existing optional dimensions are still accepted.
- Add `scale_down(width, height)` for exports and transforms with a maximum display size.
- Capture the last displayed video frame when seeking within its final frame interval on local or staged clips.

## 0.1.0-beta.2

- Redact credentials in diagnostics, recorded commands and probe output by default. Set `FFMPEG_REDACT_CREDENTIALS=false` to restore the previous behavior.
- Accept every `laravel-rust` 0.1 release from 0.1.0, so the crate resolves alongside packages that pin an earlier 0.1 version.
- Mark `Error` as `#[non_exhaustive]`. Add a wildcard arm to exhaustive matches on it.
- Re-export `HeaderMap`, `HeaderName` and `HeaderValue` from the `http` crate instead of `reqwest`. They are the same types.
- Implement `Debug` for every public type. Fixed encryption keys print as `[redacted]`.
- Mark builder methods and constructors `#[must_use]`, so discarding a configured builder raises a warning.

## 0.1.0-beta.1

- Rename the Cargo package to `laravel-ffmpeg` and update Rust imports to `laravel_ffmpeg`.
- Open media on Laravel disks with `Ffmpeg::open_default` and `open_disk`, or start an export with `Ffmpeg::from_default` and `from_disk`.
- Run or queue an `ExportPlan` or `CompositionPlan` directly. Use `DiskExport::dispatch` to customize placement and `Ffmpeg::result` to retrieve a job receipt.
- Configure HLS variant codecs, stream maps, CRF and presets in a chain. Set a DASH representation's `width` or `height` independently.
- Chain encoding settings directly after `MediaService::from_default` or `from_disk` for immediate and queued exports.
- Prepare output settings with `Output::default`. Pass them to `with_output` for local exports, call `to_disk` for named-disk compositions, or use `into_recipe` to build a reusable queue recipe.

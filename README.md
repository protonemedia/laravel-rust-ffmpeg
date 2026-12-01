# FFmpeg for Laravel Rust

> [!IMPORTANT]
> **FFmpeg for Laravel Rust is in beta.** Its public API may change before the first stable release.

Encode video, process audio, and publish adaptive streams in a Laravel Rust application. You may export between Laravel disks, dispatch a conversion to a worker, or process local files with the synchronous media API.

- [Read the documentation](https://protone.media/open-source-docs/laravel-ffmpeg)
- [Install Locally](#install-locally)
- [Probe and Encode](#probe-and-encode)
- [Adaptive Streaming](#adaptive-streaming)
- [Laravel Applications](#laravel-applications)
- [Runtime and Verification](#runtime-and-verification)

<a name="documentation"></a>

## Documentation

The [guide](https://protone.media/open-source-docs/laravel-ffmpeg) walks through encoding, queuing conversions, and serving protected streams. Select the **Laravel Rust** tab for Rust examples.

For the PHP package, see [protonemedia/laravel-ffmpeg](https://github.com/protonemedia/laravel-ffmpeg).

To serve the guide locally, use Node 24 and pnpm 11.5.0.

```sh
pnpm install --frozen-lockfile
pnpm docs:dev
```

Run `pnpm docs:build` to generate the static site under `docs/dist/open-source-docs/laravel-ffmpeg/`.

<a name="install-locally"></a>

## Install Locally

Install Rust 1.99 or later and matching FFmpeg and FFprobe releases, version 9.0 or later. Add the package to your application's `Cargo.toml`. This example places the FFmpeg checkout beside the application.

```toml
[dependencies]
laravel-rust-ffmpeg = { path = "../laravel-rust-ffmpeg" }
```

The default `laravel` feature uses the published `laravel-rust` crate, version 0.1.2 or later in the 0.1 series. It includes the service provider, storage disks, queues and playback routes. Use `default-features = false` for the synchronous media API alone.

<a name="probe-and-encode"></a>

## Probe and Encode

Open a local video, read its duration, and encode H.264 video with AAC audio. For exports between Laravel storage disks, see the [encoding guide](https://protone.media/open-source-docs/laravel-ffmpeg/working-with-media/encode-and-copy).

```rust,no_run
use laravel_rust_ffmpeg::{Ffmpeg, Result};

fn main() -> Result<()> {
    let engine = Ffmpeg::default();
    let media = engine.open("uploads/lesson.mp4");
    let metadata = media.probe()?;
    println!("Duration in seconds: {:?}", metadata.duration());

    let result = media.export()
        .video("libx264").preset("fast").crf(23.0)
        .width(640).audio("aac")
        .save("exports/lesson.mp4")?;

    for file in result.files() {
        println!("{}", file.display());
    }
    Ok(())
}
```

The `inspect` method shows the export arguments without opening the input. Use `probe_query` to select streams, frames, packets, and fields and to bound the query by bytes, time, or packet count. For reusable probe results, pass an application-owned `ProbeCache` and a version key that changes with the input bytes.

Specialized transforms also provide the `inspect` and `inspect_for` methods. They return the ordered passes with placeholders for temporary paths and values that FFmpeg measures during execution.

| Task | Entry point |
| --- | --- |
| Open a file, HTTP(S) URL or RTSP camera | `Ffmpeg::open`, `open_url`, `download_url`, `open_rtsp` |
| Build a video from a numbered image sequence | `open_sequence(pattern, count, rate, start)` |
| Set codecs, map tracks, attach art, apply filters or write multiple outputs | `Media::export` |
| Extract a thumbnail, frames or a WebVTT storyboard | `frame`, `frames`, `storyboard` |
| Make a still video or a GIF, or change playback speed | `still`, `gif`, `speed` |
| Mix or analyze audio | `mix_audio`, `background_music`, `waveform`, `waveform_peaks`, `normalize_loudness`, `volume_detect` |
| Join compatible clips or normalize and re-encode them | `concat`, `concat_transcoded` |
| Package streams | `hls`, `dash`, `live_hls`, `streaming::merge_hls` |

For Laravel request uploads, pass the framework's `UploadedFile` to `Ffmpeg::open_upload`. For files on Laravel disks, `MediaService::open_default` selects the app's default disk and `MediaService::open_sequence` stages a specific numbered range from a named disk. Disk staging accepts standalone media. Use `Ffmpeg::open` when a local manifest needs its adjacent files.

For authenticated HTTP downloads, pass headers to `download_url`. It streams into a private file and disables redirects. Direct HTTP and RTSP sources pass a protocol allowlist to the binary. Choose input URLs and raw FFmpeg expressions in trusted application code.

<a name="adaptive-streaming"></a>

## Adaptive Streaming

Assign a name and a bitrate in bits per second to each HLS variant. Store the resulting inventory to serve signed playback requests.

```rust,no_run
use laravel_rust_ffmpeg::{Ffmpeg, Result};
use laravel_rust_ffmpeg::streaming::{Encryption, HlsVariant, Presentation};

fn main() -> Result<()> {
    let media = Ffmpeg::default().open("uploads/lesson.mp4");
    let master = "private/lesson/master.m3u8";
    media.hls(4.0)
        .variant(HlsVariant::new("small", 800_000).resize(640, 360))
        .variant(HlsVariant::new("large", 2_400_000).resize(1280, 720))
        .encrypt(Encryption::RotateEvery(6))
        .save(master)?;
    let inventory = Presentation::open(master)?.inventory()?;
    // Keep this inventory in trusted application storage for protected playback.
    println!("Inventory size in bytes: {}", inventory.len());
    Ok(())
}
```

In this example the playlist, segments and AES keys all live in a private directory. Use `save_with_private_keys` and a key URL resolver to keep keys on a separate private filesystem when distributing the media files elsewhere.

HLS publishes its child artifacts under a fresh directory before replacing the entry playlist. DASH can share its fMP4 segments with an HLS playlist. For a live source use `ffmpeg.live_source(url)?.live_hls(segment_seconds, window)`. The live builder supports retries, cancellation and status callbacks.

<a name="laravel-applications"></a>

## Laravel Applications

Register the service provider on the application's existing builder.

```rust,no_run
use laravel::Application;
use laravel_rust_ffmpeg::laravel::FfmpegServiceProvider;

let app = Application::configure().with_providers(|providers| {
    providers.add(FfmpegServiceProvider);
});
```

Inject `MediaService` into a handler or job. Choose the source disk, configure the encoding, and give the output a destination. Call `run().await` to publish immediately or `queue().await` to dispatch the export.

```rust,no_run
use laravel::container::Inject;
use laravel_rust_ffmpeg::laravel::MediaService;

async fn queue_lesson(ffmpeg: Inject<MediaService>) -> laravel::Result<laravel::queue::JobId> {
    ffmpeg.from_disk("uploads", "lessons/original.mp4")?
        .video("libx264").width(640).crf(23.0)
        .audio("aac")
        .to_disk("media", "lessons/encoded.mp4")?
        .queue().await
}
```

Queued workers need the configured binaries, the same Laravel application encryption key, writable temporary space, and access to the named input, output and results disks. `MediaService::result` reads a job's durable receipt. Set `FFMPEG_QUEUE_TRIES`, `FFMPEG_QUEUE_BACKOFF` and `FFMPEG_QUEUE_TIMEOUT` to override the worker policy. The default worker timeout gives the encoder 30 seconds to clean up after its process deadline.

For queued mixes, speed changes, loudness normalization and joins, use `laravel::TransformRecipe`. For multiple inputs, filter graphs and multiple output disks, build a `CompositionPlan` and call `MediaService::queue_composition`. A `DiskPublicationError` carries the files already transferred when a later destination fails.

For distributed HLS, `parallel_hls::ParallelHls` groups variants that share renditions, dispatches them through Laravel batching, and finalizes a versioned master. Workers need a shared cache that supports locks as well as a shared batch repository with Laravel's batch migrations. Use a private results disk and set `key_disk` for encryption keys if it should be a different private disk.

The `playback` module registers signed GET and HEAD routes. Implement `PlaybackModel` on a Laravel route-bound model to load it once and check its playback policy on every request. Use `PlaybackSource` for custom authorization and inventory resolution. Direct and queued HLS plans return a `DiskInventory` in the result's `playback` field. Pass it to `PlaybackInventory::from_disk` to serve the presentation from Laravel storage. Child URLs for playlists, segments, and keys inherit the entry URL's expiration.

<a name="runtime-and-verification"></a>

## Runtime and Verification

Set `FFMPEG_BINARIES` and `FFPROBE_BINARIES` to executable paths when your application or worker has a different PATH. `FFMPEG_TEMPORARY_FILES_ROOT` selects an existing writable staging directory. Enable `FFMPEG_REDACT_CREDENTIALS` to remove URL credentials from diagnostics. Run the registered `ffmpeg:doctor` console command or call `Ffmpeg::doctor()` to inspect installed codecs, filters, formats and protocols.

`Ffmpeg::on_progress` receives the phase and pass number, with a percentage and remaining-time estimate when the output duration is known. `cancel_when` stops a running process and `with_deadline` caps the whole operation, including multiple subprocesses. `Ffmpeg::record` returns the operation's result and subprocess summaries. Per-file publication uses a temporary file on the destination filesystem followed by a rename. A multi-file export can return `Error::Publication` with paths already written.

Run from the crate directory with both binaries on PATH.

```sh
cargo test --locked --offline --all-features
cargo test --locked --offline --no-default-features
```

The tests generate short media fixtures, run the binaries, and inspect the resulting files and manifests.

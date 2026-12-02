# Opening and Probing Media

## Opening Files

To open a file on the application's default disk, provide its key relative to the disk root.

::: code-group

```php [Laravel PHP]
use ProtoneMedia\LaravelFFMpeg\Support\FFMpeg;

$media = FFMpeg::open('lesson.mp4');
```

```rust [Laravel Rust]
use laravel_ffmpeg::Ffmpeg;

let media = Ffmpeg::open_default("lesson.mp4").await?;
```

:::

You may choose a named disk for files stored elsewhere.

::: code-group

```php [Laravel PHP]
use Illuminate\Support\Facades\Storage;
use ProtoneMedia\LaravelFFMpeg\Support\FFMpeg;

$media = FFMpeg::disk(Storage::disk('s3'))
    ->open('lesson.mp4');
```

```rust [Laravel Rust]
use laravel_ffmpeg::Ffmpeg;

let media = Ffmpeg::open_disk("s3", "lesson.mp4").await?;
```

:::

PHP remembers the selected disk and reads the file at processing time. It reads local files in place and streams remote files into private storage. Scoped and read-only input disks retain their boundaries. PHP checks the nearest existing local destination directory before encoding and reports `permission` if it isn't writable. A remote write to a read-only destination fails during publication.

Rust's `Ffmpeg::open_default` and `Ffmpeg::open_disk` stage a standalone disk file as soon as you await the call. You may call media methods such as `probe` on the returned `StagedMedia`, or use `path` to access its temporary file. To defer the read for an encode, build a plan with `from_disk` or `from_default`. A destination write may fail after encoding.

### Uploads and Local Files

In a request handler, you may open an `UploadedFile` directly. PHP retrieves the file from the current `Request`. The Rust handler receives `ffmpeg: Inject<MediaService>` and borrows `upload` from its validated form.

::: code-group

```php [Laravel PHP]
use ProtoneMedia\LaravelFFMpeg\Support\FFMpeg;

// $request is the current HTTP request.
$media = FFMpeg::open($request->file('video'));
```

```rust [Laravel Rust]
let media = ffmpeg.engine().open_upload(upload)?;
```

:::

For a trusted file outside a Laravel disk, pass a local file object in PHP or open its filesystem path in Rust. This reads the file in place. Disk keys accept relative paths.

::: code-group

```php [Laravel PHP]
use Illuminate\Http\File;
use ProtoneMedia\LaravelFFMpeg\Support\FFMpeg;

$media = FFMpeg::open(new File('/absolute/path/lesson.mp4'));
```

```rust [Laravel Rust]
let media = ffmpeg.engine().open("/absolute/path/lesson.mp4");
```

:::

### HTTP Sources

To stream a public HTTP or HTTPS source, supply its URL explicitly.

::: code-group

```php [Laravel PHP]
use ProtoneMedia\LaravelFFMpeg\Support\FFMpeg;

$public = FFMpeg::openUrl('https://cdn.example.com/lesson.mp4');
```

```rust [Laravel Rust]
let public = ffmpeg.engine().open_url("https://cdn.example.com/lesson.mp4")?;
```

:::

For a source that requires headers, download it into a private file before handing it to FFmpeg. Rust's `download_url` performs the download immediately.

::: code-group

```php [Laravel PHP]
use ProtoneMedia\LaravelFFMpeg\Support\FFMpeg;

$private = FFMpeg::openUrl(
    'https://media.example.com/private/lesson.mp4',
    headers: ['Authorization' => 'Bearer '.config('services.media.token')],
    download: true,
);
```

```rust [Laravel Rust]
use laravel_ffmpeg::HeaderMap;

let token = std::env::var("MEDIA_TOKEN")?;
let mut headers = HeaderMap::new();
headers.insert("Authorization", format!("Bearer {token}").parse()?);

let engine = ffmpeg.engine().clone();
let private = laravel::task::spawn_blocking(move || {
    engine.download_url("https://media.example.com/private/lesson.mp4", headers)
}).await??;
```

:::

> [!WARNING]
> Direct input URLs appear in FFmpeg's process arguments. Keep reusable credentials out of them. Authenticated downloads enforce deadlines, reject redirects and verify TLS for HTTPS. PHP requires `download: true` for headers and publishes URL inputs to `filesystems.default` unless you choose another disk.

## Inspecting Media {#inspecting-media}

A full probe returns the duration in seconds, available streams, chapters and raw container metadata. The duration and first video stream may be absent.

::: code-group

```php [Laravel PHP]
// $media is the opened source.
$metadata = $media->probe();

$metadata->duration(); // Nullable seconds.
$video = $metadata->video();
$width = $video?->width();
$metadata->audioStreams();
$metadata->chapters();
$metadata->get('format.tags.title');
$metadata->toArray();
```

```rust [Laravel Rust]
let metadata = media.probe()?;
let duration = metadata.duration();                        // Option<f64>, in seconds
let width = metadata.video().and_then(|stream| stream.width());
let audio_tracks = metadata.audio_streams();
let chapters = metadata.chapters();
let title = metadata.get("format.tags.title");
let json = metadata.as_json();
```

:::

Rust returns a `ProbeResult`. Its `as_json` method borrows the FFprobe data. Run a synchronous probe on a blocking worker inside an async request handler.

### Validating an Upload

The validity check returns `false` when FFprobe cannot read the upload or finds neither motion video nor audio. You may use it to reject the file before processing.

::: code-group

```php [Laravel PHP]
use ProtoneMedia\LaravelFFMpeg\Support\FFMpeg;

// $request is the current HTTP request.
$upload = FFMpeg::open($request->file('video'));
abort_unless($upload->isValid(), 422);
```

```rust [Laravel Rust]
use laravel::{container::Inject, http::UploadedFile, validation::Valid};
use laravel_ffmpeg::laravel::MediaService;

#[laravel::input]
#[validate(authenticated)]
struct UploadLesson {
    video: UploadedFile,
}

async fn validate_video(
    ffmpeg: Inject<MediaService>,
    Valid(form): Valid<UploadLesson>,
) -> laravel::Result<()> {
    let media = ffmpeg.engine().open_upload(&form.video)?;
    let valid = laravel::task::spawn_blocking(move || media.is_valid()).await?;
    laravel::abort_unless(valid, 422)
}
```

:::

A successful probe reads enough of the container to identify its streams. A truncated faststart MP4 may still pass because the header precedes the damaged frames. The subsequent encode may fail while decoding. PHP classifies that failure as `input`.

### Caching Metadata {#caching-metadata}

For repeated reads of the same version, supply a cache, a versioned key and an expiry. This example keeps the metadata for ten minutes.

::: code-group

```php [Laravel PHP]
use Illuminate\Support\Facades\Cache;

// $media is the opened source.
$metadata = $media->probeCached(
    Cache::store('redis'),
    versionedKey: 'tenant:42:lesson:7:object-version:abc123',
    ttl: 600,
);
```

```rust [Laravel Rust]
use std::time::Duration;
use laravel_ffmpeg::probe::ProbeCache;

let mut cache = ProbeCache::default();
let metadata = media.probe_cached(
    &mut cache,
    "tenant:42:lesson:7:object-version:abc123",
    Duration::from_secs(600),
)?;
```

:::

PHP accepts a Laravel cache repository, including Redis. Rust's `ProbeCache` keeps snapshots in memory. Reuse the same instance across calls, or integrate a shared cache in your application. A disk object opened with Rust's `MediaService` has already been staged before the cache lookup.

> [!WARNING]
> A cache hit skips the probe and does not reauthorize the source. Scope keys to the tenant and change them whenever the bytes or object version changes. Your application controls access, eviction and freshness. Ordinary exports still probe their staged inputs.

### Querying Frames and Packets {#query-frames-and-packets}

To inspect keyframes around a point in the video, choose a stream, reading interval and fields. The result includes the requested bounds and raw FFprobe output.

::: code-group

```php [Laravel PHP]
// $media is the opened source.
$query = $media->probeQuery()
    ->selectStreams('v:0')
    ->keyframes()
    ->readInterval(12, 5)
    ->entries(['frame' => ['pts_time', 'key_frame', 'pict_type']])
    ->limits(outputBytes: 4194304, timeout: 30)
    ->get();

$query->frames();
$query->bounds();
$query->toArray();
```

```rust [Laravel Rust]
let query = media.probe_query()
    .select_streams("v:0")
    .keyframes()
    .read_interval(12.0, 5.0)
    .entries([("frame", ["pts_time", "key_frame", "pict_type"])])
    .limits(4 * 1024 * 1024, 30.0)
    .get()?;

let frames = query.frames();
let bounds = query.bounds();
let json = query.as_json();
```

:::

You may instead limit a packet query by packet count. The following query counts audio packets starting near the two-second mark.

::: code-group

```php [Laravel PHP]
// $media is the opened source.
$packets = $media->probeQuery()
    ->selectStreams('a:0')
    ->packets()
    ->readPackets(100, start: 2)
    ->countPackets()
    ->get();
```

```rust [Laravel Rust]
let packets = media.probe_query()
    .select_streams("a:0")
    .packets()
    .read_packets_from(100, 2.0)
    .count_packets()
    .get()?;
```

:::

The default query reads the first 10 seconds. FFprobe seeks approximately, and a packet count limits packets rather than decoded frames. PHP returns `Metadata` from a full probe and `ProbeResult` from a query. Rust uses `ProbeResult` for both.

| Limit | Default | Maximum |
| --- | --- | --- |
| Read interval | 10 seconds | 300 seconds |
| Packet count, when selected | Set by the caller | 100,000 packets |
| Output | 4 MiB | 16 MiB |
| Cumulative timeout | 30 seconds | 120 seconds |

The engine's process limits and the input's staging, transport and credential-redaction rules still apply.

## Hardware Acceleration {#hardware-acceleration}

To decode on a GPU, pass input options for the device and choose a compatible encoder. This example decodes and encodes on CUDA while copying the audio.

::: code-group

```php [Laravel PHP]
use ProtoneMedia\LaravelFFMpeg\Support\FFMpeg;

$gpuInput = FFMpeg::disk('uploads')
    ->open('lesson.mp4', inputOptions: [
        '-hwaccel', 'cuda', '-hwaccel_device', '0', '-hwaccel_output_format', 'cuda',
    ]);

$gpuInput->export()
    ->video('h264_nvenc')
    ->audio('copy')
    ->save('gpu.mp4');
```

```rust [Laravel Rust]
use laravel_ffmpeg::laravel::DiskPath;

let source = DiskPath::new("uploads", "lesson.mp4")?;
let destination = DiskPath::new("uploads", "gpu.mp4")?;
ffmpeg.execute(&source, &destination, |media, target| {
    let gpu = media.clone().with_input_options([
        "-hwaccel", "cuda",
        "-hwaccel_device", "0",
        "-hwaccel_output_format", "cuda",
    ])?;
    gpu.export()
        .video("h264_nvenc")
        .audio("copy")
        .save(target)
}).await?;
```

:::

The accepted `-hwaccel` values are `cuda`, `vaapi`, `qsv`, `vulkan`, `videotoolbox`, `d3d11va` and `dxva2`. The `auto` setting is rejected. Filters that expect CPU frames may need an explicit hardware download and format conversion.

> [!NOTE]
> Hardware decoding requires a compatible device, decoder, encoder and FFmpeg build. This CUDA example requires an NVIDIA device. There is no automatic CPU fallback.

## Capturing Camera Snapshots {#capturing-camera-snapshots}

To publish the current frame from an RTSP camera, select the transport and a positive timeout of up to 300 seconds. Use `tcp` or `udp`.

::: code-group

```php [Laravel PHP]
use ProtoneMedia\LaravelFFMpeg\Support\FFMpeg;

FFMpeg::openRtsp(config('services.camera.url'), transport: 'tcp', timeout: 10)
    ->frame()
    ->resize(width: 640)
    ->toDisk('images')
    ->save('camera.jpg');
```

```rust [Laravel Rust]
use std::time::Duration;

let camera_url = std::env::var("CAMERA_URL")?;
let camera = ffmpeg.engine().open_rtsp(&camera_url, "tcp", Duration::from_secs(10))?;
let jpeg = laravel::task::spawn_blocking(move || {
    camera.frame(0.0)
        .width(640)
        .get()
}).await??;

laravel::storage::disk("images")?.put("camera.jpg", jpeg.as_slice()).await?;
```

:::

PHP's `openRtsp` returns an `RtspCamera` and captures a private PNG before applying image filters. Rust's `frame(0.0)` requests the current frame. The `get` method returns JPEG bytes ready to write to the disk.

> [!WARNING]
> Take camera URLs from trusted configuration. Limit reachable hosts and protect camera credentials, which may appear in process arguments.

# Adaptive HLS and Encryption

An HLS master playlist lists the variants of a video so the player may choose a bitrate as the connection changes. A finite HLS or DASH export publishes after validation. For playback during encoding, see [Publishing Continuous HLS](/streaming/publish-continuous-hls).

## Defining Variants

To offer a lesson at two resolutions, give each variant a name, height and bitrate. This example rotates the encryption key every three segments. The application supplies a URL for each key and authorizes requests to that URL.

::: code-group

```php [Laravel PHP]
use ProtoneMedia\LaravelFFMpeg\HlsVariant;

// $media is the opened lesson video.
$result = $media->hls(segmentDuration: 6)
    ->variant('360p', fn (HlsVariant $variant) => $variant
        ->resize(height: 360)
        ->video('libx264', bitrate: '800k'))
    ->variant('720p', fn (HlsVariant $variant) => $variant
        ->resize(height: 720)
        ->video('libx264', bitrate: '2500k'),
        playlist: 'lists/720p/index.m3u8', segments: 'segments/720p/part-%03d.ts')
    ->encrypt('secrets', static fn (string $keyPath) => route('lesson.key', ['key' => basename($keyPath)]),
        rotateEvery: 3, directory: 'lessons/42/keys')
    ->toDisk('streams')
    ->save('lessons/42/master.m3u8');

$result->playlist();

$result->variant('720p')
    ->files();

$result->files()
    ->where('role', 'hls-key');
```

```rust [Laravel Rust]
use laravel_rust_ffmpeg::{ExportResult, Media, Result};
use laravel_rust_ffmpeg::streaming::{Encryption, HlsPaths, HlsVariant};
use std::path::Path;

fn publish_lesson(
    media: &Media,
    key_url: impl Fn(&Path) -> Result<String>,
) -> Result<ExportResult> {
    let low = HlsVariant::new("360p", 800_000).height(360);
    let high = HlsVariant::new("720p", 2_500_000).height(720).paths(
        HlsPaths::default()
            .playlist("lists/720p/index.m3u8")
            .segments("segments/720p/part-%03d.ts"),
    );

    let result = media.hls(6.0)
        .variant(low)
        .variant(high)
        .encrypt(Encryption::RotateEvery(3))
        .save_with_private_keys(
            "streams/lessons/42/master.m3u8",
            "secrets/lessons/42/keys",
            |key, _variant, _rotation| key_url(key),
        )?;

    let master = result.file();
    let high_segments: Vec<_> = result.artifacts.variant("720p")?.segments().collect();
    let keys: Vec<_> = result.artifacts.keys().collect();
    // Each artifact includes its published path, byte size, role and ownership.
    Ok(result)
}
```

:::

The PHP example publishes to the `streams` disk and keeps the keys on `secrets`. The Rust example writes to local paths and accepts bitrates in bits per second. Its key URL callback receives the full generated path. Keep the generation directory in your key lookup because successive exports may both produce a file named `key-0.key`. For named disks in a Rust queue, use `ParallelHls::key_disk` with `rotate_keys`. See [Queueing Conversions](/running-exports/queue-conversions).

To keep the source codecs, you may select `copy` for video or audio. A copied video cuts only at existing keyframes. A source with a keyframe every ten seconds still produces segments around ten seconds long when you request six.

> [!NOTE]
> Apple recommends six-second HLS segments. FFmpeg omits `RESOLUTION` and `CODECS` from its variant information when no segment exceeds half a second. The PHP master inherits that omission. The Rust exporter measures bandwidth from completed segments and probes the encoded video for its display resolution. See [Apple's HLS authoring specification](https://developer.apple.com/documentation/http-live-streaming/hls-authoring-specification-for-apple-devices/).

### Playlist Types {#playlist-types}

The default `vod` playlist contains every segment and ends with `EXT-X-ENDLIST`. The `event` type writes `EXT-X-PLAYLIST-TYPE:EVENT`, and the `live` type omits the playlist-type tag. All three are finite exports and publish their complete playlists once encoding finishes.

To choose a type, pass `vod`, `event` or `live` to PHP's `playlistType`, or pass `PlaylistType::Vod`, `PlaylistType::Event` or `PlaylistType::Live` to Rust's `playlist_type`. Parallel queued composition and merging completed presentations require VOD.

### HEVC and Hardware Encoders {#hevc-and-hardware-encoders}

To encode HEVC video, you may select `libx265` with a constant rate factor. FFmpeg uses the `hvc1` tag to advertise the codec. The PHP example supplies this tag explicitly, and the Rust HLS builder adds it for `libx265`.

::: code-group

```php [Laravel PHP]
use ProtoneMedia\LaravelFFMpeg\HlsVariant;

// $media is the opened lesson video.
$result = $media->hls()
    ->video('libx265', crf: 28, preset: 'fast')
    ->outputOptions(['-tag:v', 'hvc1'])
    ->variant('720p', fn (HlsVariant $variant) => $variant->resize(height: 720))
    ->toDisk('streams')
    ->save('lessons/42/master.m3u8');
```

```rust [Laravel Rust]
use laravel_rust_ffmpeg::streaming::HlsVariant;

let mut high = HlsVariant::new("720p", 2_500_000).height(720);
high.video_codec = Some("libx265".into());
high.video_settings = high.video_settings.crf(28.0).preset("fast");

let result = media.hls(6.0)
    .variant(high)
    .save("streams/lessons/42/master.m3u8")?;
```

:::

The Rust variant's CRF setting overrides its constructor bitrate. Both MPEG-TS and fragmented MP4 support HEVC. Check the target players before choosing a container.

Hardware encoders such as `hevc_nvenc` require support in your FFmpeg binary, driver, device and filter graph. Select the encoder explicitly. An unavailable hardware encoder fails the export.

## Watermarks and Variant Selection {#watermarks-and-variant-selection}

To place a badge at the same margin in every variant, add it to the HLS export. Each variant applies its video filters and resize before drawing the watermark.

::: code-group

```php [Laravel PHP]
use ProtoneMedia\LaravelFFMpeg\HlsVariant;
use ProtoneMedia\LaravelFFMpeg\Support\FFMpeg;
use ProtoneMedia\LaravelFFMpeg\Watermark;

// $media is the opened lesson video.
$animated = FFMpeg::disk('assets')
    ->open('badge.gif');

$result = $media->hls()
    ->watermark($animated, fn (Watermark $watermark) => $watermark
        ->right(16)
        ->bottom(16)
        ->size(width: 96)
        ->loop())
    ->variant('720p', fn (HlsVariant $variant) => $variant
        ->resize(height: 720)
        ->video('libx264', bitrate: '2500k'))
    ->toDisk('streams')
    ->save('animated/master.m3u8');
```

```rust [Laravel Rust]
use laravel_rust_ffmpeg::{export::Watermark, streaming::HlsVariant};

let animated = media.engine.open("assets/badge.gif");
let position = Watermark::default()
    .right(16).bottom(16).size(Some(96), None).looping(true);
let high = HlsVariant::new("720p", 2_500_000)
    .height(720);

let result = media.hls(6.0)
    .watermark(animated, position)
    .variant(high)
    .save("streams/animated/master.m3u8")?;
```

:::

Watermarks accept standalone PNG, JPEG and animated GIF images without additional input options. A GIF plays once and holds its final frame regardless of its embedded loop count. Enable looping to repeat the animation.

To limit a viewer to particular resolutions, save the playback inventory for those variants. Here the lesson grants access to the 720p variant.

::: code-group

```php [Laravel PHP]
// $result is the completed export. $lesson is the model that owns it.
$lesson->hls_playback = $result->playbackForVariants(['720p'])
    ->toArray();
```

```rust [Laravel Rust]
use laravel_rust_ffmpeg::streaming::Presentation;

let selected = Presentation::open("streams/animated/master.m3u8")?
    .select_variants(&["720p"])?;
let inventory_json = selected.inventory()?;
// Store inventory_json with the lesson and retain this publication's files.
```

:::

A selection includes its audio, subtitles, initialization files and keys. The signed route renders the filtered master on demand, leaving the published playlists intact.

For a Rust presentation on a private filesystem, restore the saved JSON with `Presentation::from_inventory` and the master directory. For named disks, use `DiskInventory::new` with the master object and the selected inventory, and record any per-file locations. Local inventory discovery requires local key references. An export that writes external key URLs relies on your key route. A parallel export with a separate key disk retains relative logical references and records each physical key location.

See [Serving Protected HLS](/streaming/serve-protected-hls-with-laravel).

## Encryption and Publication {#encryption-and-publication}

Segments use MPEG-TS by default. Local media references are relative to the containing playlist. An encrypted playlist references each key by the URI supplied by your resolver. A player reading the published playlist uses that URI directly. PHP's protected playback handler rewrites it to a signed key route. For application-managed playback, rewrite it with PHP's `keyUrlsUsing` or the Rust playlist resolver. See [Customizing Raw HLS Responses](/streaming/customize-raw-hls-responses).

For each save, the exporter generates a fresh 16-byte key for each rotation group and shares it across variants encoded together. Each segment receives a random IV. You may supply a fixed key as 16 raw bytes for an export without rotation. PHP uses OpenSSL for AES-128-CBC. Rust implements the cipher through its Rust dependencies.

PHP publishes private keys before media, then segments, child playlists and the master. The Rust exporter writes private keys and the files for a new generation before replacing its local master. Individual files become visible separately.

> [!WARNING]
> Authorize every key request before returning its 16 raw bytes. AES-128 encryption doesn't provide DRM. An absolute PHP `route` URL uses the writer's host, including a queue worker's `APP_URL`. To serve keys on the playback host, you may pass `absolute: false` to the route helper.

## Customizing Playlists {#customizing-playlists}

To add a comment or a supported tag, return the updated playlist text from the export callback. It receives the text, the destination path and the variant name for a child playlist.

::: code-group

```php [Laravel PHP]
use ProtoneMedia\LaravelFFMpeg\HlsVariant;

// $media is the opened lesson video.
$media->hls()
    ->variant('720p', fn (HlsVariant $variant) => $variant->resize(height: 720))
    ->playlistUsing(fn (string $text, string $path, ?string $variant) => str_replace("#EXTM3U\n", "#EXTM3U\n# Lesson playlist\n", $text))
    ->save('master.m3u8');
```

```rust [Laravel Rust]
use laravel_rust_ffmpeg::streaming::HlsVariant;

let high = HlsVariant::new("720p", 2_500_000)
    .height(720);
media.hls(6.0)
    .variant(high)
    .playlist_using(|text, _path, _variant| {
        Ok(text.replacen("#EXTM3U\n", "#EXTM3U\n# Lesson playlist\n", 1))
    })
    .save("master.m3u8")?;
```

:::

The callback must preserve generated timing, resource references, stream attributes and encryption directives. To rewrite URLs while serving an existing playlist, see [Customizing Raw HLS Responses](/streaming/customize-raw-hls-responses).

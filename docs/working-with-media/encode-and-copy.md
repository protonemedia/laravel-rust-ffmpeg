# Encoding and Copying

An export reads the source, applies the settings you choose and publishes the finished file. Each export starts with its own settings.

## Encoding on Laravel Disks

To encode a lesson on your application's default disk, give the export a new key on that disk. The Rust examples use an injected `MediaService` named `service`.

::: code-group

```php [Laravel PHP]
use ProtoneMedia\LaravelFFMpeg\Support\FFMpeg;

$result = FFMpeg::open('lesson.mov')
    ->export()
    ->video('libx264', crf: 23)
    ->audio('aac')
    ->save('encoded/lesson.mp4');
```

```rust [Laravel Rust]
let plan = service.from_default("lesson.mov")?
    .encode(|out| out.video("libx264").crf(23.0).audio("aac"))
    .to("encoded/lesson.mp4")?;
let result = plan.run().await?;
```

:::

You may also read from one disk and publish to another. This example writes a private MP4 to the `videos` disk.

::: code-group

```php [Laravel PHP]
use ProtoneMedia\LaravelFFMpeg\Support\FFMpeg;

$media = FFMpeg::disk('uploads')
    ->open('lesson.mov');

$result = $media->export()
    ->video('libx264', crf: 23, preset: 'medium')
    ->audio('aac', bitrate: '128k')
    ->resize(width: 1280)
    ->toDisk('videos', ['visibility' => 'private'])
    ->save('lesson.mp4');
```

```rust [Laravel Rust]
let plan = service.from_disk("uploads", "lesson.mov")?
    .encode(|out| out
        .video("libx264").crf(23.0).preset("medium")
        .audio("aac").audio_bitrate("128k")
        .width(1280))
    .to_disk("videos", "lesson.mp4")?;

let result = plan.run().await?;
```

:::

PHP uses the first input's disk by default. Uploads, local file objects and URLs use `filesystems.default`. The `toDisk` method selects another disk. The `visibility` method changes access for the published file, such as `public`.

Rust's `from_default` captures the configured disk name. The `to` method reuses that disk and `to_disk` selects another one. Configure private access on the destination disk. Building a plan validates the paths and settings. The `run` method opens the input and publishes the encode. The `queue` method dispatches the same plan to a worker.

### Choosing a Container

The destination extension selects the container. To produce WebM, you may encode the picture with VP9 and the audio with Opus. The remaining examples use an opened source named `media`. Rust's native `save` method writes to a local path.

::: code-group

```php [Laravel PHP]
// $media is the opened source.
$media->export()
    ->video('libvpx-vp9', crf: 31)
    ->audio('libopus', bitrate: '128k')
    ->videoOptions(['-row-mt', '1'])
    ->save('lesson.webm');
```

```rust [Laravel Rust]
media.export()
    .video("libvpx-vp9").crf(31.0)
    .audio("libopus").audio_bitrate("128k")
    .video_option("row-mt", 1)
    .save("lesson.webm")?;
```

:::

An audio-only destination such as MP3, M4A or WAV selects the first audio stream. To write an MP3, choose the audio encoder and bitrate.

::: code-group

```php [Laravel PHP]
// $media is the opened source.
$media->export()
    ->audio('libmp3lame', bitrate: '192k')
    ->save('lesson.mp3');
```

```rust [Laravel Rust]
media.export()
    .audio("libmp3lame").audio_bitrate("192k")
    .save("lesson.mp3")?;
```

:::

## Copying Streams {#copying-streams}

To change the container without re-encoding, use the `copy` codec for each stream. The destination must support those codecs. Filters and accurate clips require decoding.

::: code-group

```php [Laravel PHP]
// $media is the opened source.
$media->export()
    ->video('copy')
    ->audio('copy')
    ->save('lesson.mkv');
```

```rust [Laravel Rust]
media.export()
    .video("copy")
    .audio("copy")
    .save("lesson.mkv")?;
```

:::

You may also copy an unencrypted HLS variant into one MP4 for download.

::: code-group

```php [Laravel PHP]
use ProtoneMedia\LaravelFFMpeg\Support\FFMpeg;

FFMpeg::disk('streams')
    ->open('lessons/42/720p/index.m3u8')
    ->export()
    ->video('copy')
    ->audio('copy')
    ->save('downloads/lesson-42.mp4');
```

```rust [Laravel Rust]
use laravel_rust_ffmpeg::Ffmpeg;

let variant = Ffmpeg::default().open("streams/lessons/42/720p/index.m3u8");
variant.export()
    .video("copy")
    .audio("copy")
    .save("streams/downloads/lesson-42.mp4")?;
```

:::

Rust opens a trusted local playlist alongside its segments and initialization files. Its named-disk input accepts standalone files.

## Configuring Video Quality {#configuring-video-quality}

Choose a constant quality with `crf` or a target bitrate. A positive integer such as `2500000` means bits per second. A string such as `2500k` carries a unit. PHP rejects floats and strings without units. Rust also accepts a positive integer string without a unit.

The encoder preset controls how much work the encoder spends on compression. A faster x264 preset such as `veryfast` usually produces a larger file at the same quality.

### Pixel Formats {#pixel-formats}

The default `libx264` pixel format is 8-bit 4:2:0, or `yuv420p`, including for HLS variants and two-pass outputs. This gives browsers and Apple devices a widely supported format even for 10-bit HEVC or 4:2:2 ProRes sources. Other encoders use their own pixel-format negotiation.

To encode 10-bit H.264 for a player that supports the High 10 profile, you may choose `yuv420p10le`.

::: code-group

```php [Laravel PHP]
// $media is the opened source.
$media->export()
    ->video('libx264')
    ->videoOptions(['-pix_fmt', 'yuv420p10le'])
    ->save('lesson-10-bit.mp4');
```

```rust [Laravel Rust]
media.export()
    .video("libx264")
    .video_option("pix_fmt", "yuv420p10le")
    .save("lesson-10-bit.mp4")?;
```

:::

### HDR and SDR Video {#hdr-and-sdr-video}

An HDR source carries PQ (`smpte2084`) or HLG (`arib-std-b67`) color tags. Changing the pixel format alone preserves the tags and HDR10 mastering-display and content-light metadata. The `color` method changes the tags. A transfer other than PQ or HLG also removes the HDR10 metadata.

Converting the picture to SDR requires a tonemapping filter. This example checks for `zscale` and `tonemap`, converts the pixels and marks the result as limited-range BT.709.

::: code-group

```php [Laravel PHP]
use ProtoneMedia\LaravelFFMpeg\Support\FFMpeg;

// $media is the opened source.
$capabilities = FFMpeg::capabilities();

if ($capabilities->has('filters', 'zscale') && $capabilities->has('filters', 'tonemap')) {
    $media->export()
        ->videoFilter('zscale=t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,'
            .'tonemap=tonemap=hable:desat=0,zscale=t=bt709:m=bt709:r=tv,format=yuv420p')
        ->color('bt709', 'bt709', 'bt709')
        ->video('libx264')
        ->save('lesson-sdr.mp4');
}
```

```rust [Laravel Rust]
let capabilities = media.engine.capabilities()?;

if capabilities.has("filters", "zscale") && capabilities.has("filters", "tonemap") {
    media.export()
        .video_filter(concat!(
            "zscale=t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,",
            "tonemap=tonemap=hable:desat=0,zscale=t=bt709:m=bt709:r=tv,format=yuv420p",
        ))
        .color("bt709", "bt709", "bt709", "tv")
        .video("libx264")
        .save("lesson-sdr.mp4")?;
}
```

:::

Rust takes the signal range as the fourth argument to `color`. The value `tv` matches the final filter. An FFmpeg build with `libplacebo` also supports tonemapping.

## Two-Pass Encoding and Clipping {#two-pass-encoding-and-clipping}

Two-pass encoding targets a video bitrate. Each output gets private statistics that the second pass uses to allocate its bits.

::: code-group

```php [Laravel PHP]
// $media is the opened source.
$media->export()
    ->video('libx264', bitrate: '2500k')
    ->audio('aac')
    ->twoPass()
    ->save('two-pass.mp4');
```

```rust [Laravel Rust]
media.export()
    .video("libx264").video_bitrate("2500k")
    .audio("aac")
    .two_pass()
    .save("two-pass.mp4")?;
```

:::

### Choosing a Clip Boundary

Accurate seeking is the default. To cut eight seconds starting at 12.5 seconds, encode the affected streams.

::: code-group

```php [Laravel PHP]
// $media is the opened source.
$media->export()
    ->video('libx264')
    ->audio('aac')
    ->clip('00:00:12.500', duration: 8)
    ->save('accurate.mp4');
```

```rust [Laravel Rust]
media.export()
    .video("libx264").audio("aac")
    .clip(laravel_rust_ffmpeg::export::timecode("00:00:12.500")?, Some(8.0))
    .save("accurate.mp4")?;
```

:::

Keyframe seeking allows stream copying. The clip may start at an earlier keyframe.

::: code-group

```php [Laravel PHP]
// $media is the opened source.
$media->export()
    ->video('copy')
    ->audio('copy')
    ->clip(12.5, end: 20.5, seek: 'keyframe')
    ->save('keyframe.mkv');
```

```rust [Laravel Rust]
media.export()
    .video("copy").audio("copy")
    .clip_with_seek(12.5, Some(8.0), laravel_rust_ffmpeg::export::Seek::Keyframe)
    .save("keyframe.mkv")?;
```

:::

Omit the duration and end to keep the remainder of the source. For example, PHP's `clip(30)` and Rust's `clip(30.0, None)` drop the first 30 seconds. Rust also accepts an absolute end for an accurate cut through `clip_to`. Timeline changes omit chapters unless you map them explicitly.

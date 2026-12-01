# Selecting Tracks and Metadata

## Selecting Streams

An export normally picks the first motion-video stream and the first audio stream. Either stream may be absent. Audio-only extensions select the first audio stream and require it to exist: `aac`, `aif`, `aiff`, `caf`, `flac`, `m4a`, `m4b`, `mka`, `mp3`, `oga`, `ogg`, `opus` and `wav`.

### Mapping by Language

You may replace the default selection with explicit maps. This export copies the first video track and English audio, sets the title and marks the first output audio track as the default commentary track.

::: code-group

```php [Laravel PHP]
// $media is the opened source.
$media->export()
    ->mapVideo()
    ->mapAudio(language: 'eng')
    ->video('copy')
    ->audio('copy')
    ->metadata('title', 'English lesson')
    ->streamMetadata('a:0', 'language', 'eng')
    ->disposition('a:0', ['default', 'comment'])
    ->save('english.mkv');
```

```rust [Laravel Rust]
media.export()
    .map_video(0, 0, false)
    .map_language(0, "eng", false)
    .video("copy").audio("copy")
    .metadata("title", "English lesson")
    .stream_metadata("a:0", "language", "eng")
    .disposition("a:0", "default+comment")
    .save("english.mkv")?;
```

:::

Stream metadata and dispositions address the output order. Rust's `map_video` takes the zero-based input and track indices and an optional-map flag. Join multiple dispositions with `+`.

A probe exposes each stream's language, default and forced dispositions, cover-art status and raw fields. In PHP, use `language`, `isDefault`, `isForced`, `isCoverArt` and `get`. Rust provides `language`, `is_default`, `is_forced`, `is_cover_art` and `get`.

### Mapping Subtitles and Cover Art

Map subtitles and attached pictures explicitly. Choose a subtitle codec the destination accepts. For example, MP4 accepts `mov_text` for text subtitles. This example copies subtitles already compatible with MP4.

::: code-group

```php [Laravel PHP]
// $media is the opened source.
$media->export()
    ->map('0:V:0')
    ->map('0:a')
    ->map('0:s')
    ->map('0:v:1')
    ->video('copy')
    ->audio('copy')
    ->outputOptions(['-c:s', 'copy'])
    ->save('subtitles-and-cover.mp4');
```

```rust [Laravel Rust]
media.export()
    .map("0:V:0").map("0:a").map("0:s").map("0:v:1")
    .video("copy").audio("copy")
    .output_options(["-c:s", "copy"])
    .save("subtitles-and-cover.mp4")?;
```

:::

To strip the source metadata and chapters while copying its tracks, enable chapter removal as well.

::: code-group

```php [Laravel PHP]
// $media is the opened source.
$media->export()
    ->video('copy')
    ->audio('copy')
    ->withoutMetadata(chapters: true)
    ->save('without-tags.mkv');
```

```rust [Laravel Rust]
media.export()
    .video("copy").audio("copy")
    .without_metadata(true)
    .save("without-tags.mkv")?;
```

:::

### Generating Video from Audio

Selecting a video encoder, resizing or adding a video filter requires a video stream for a video export or HLS variant. PHP reports a `mapping` error when the source has only audio. Rust returns `laravel_rust_ffmpeg::Error::Invalid` for an unmatched required stream map. Using `copy` for video allows the default selection to keep audio alone.

An audio-only destination ignores video encoder settings. It rejects watermarks and two-pass encoding. To give a podcast a picture, you may instead generate a black video stream for the duration of its audio.

::: code-group

```php [Laravel PHP]
use ProtoneMedia\LaravelFFMpeg\Support\FFMpeg;

$podcast = FFMpeg::disk('uploads')
    ->open('episode.mp3');

$metadata = $podcast->probe();
$duration = $metadata->duration() ?? throw new \RuntimeException('The episode has no duration.');

$podcast->export()
    ->filterComplex("color=c=black:s=1280x720:r=25:d={$duration}[video]")
    ->map('[video]')
    ->map('0:a:0')
    ->video('libx264')
    ->audio('aac')
    ->save('episode.mp4');
```

```rust [Laravel Rust]
use laravel_rust_ffmpeg::{Error, laravel::DiskPath};

let source = DiskPath::new("uploads", "episode.mp3")?;
let destination = DiskPath::new("uploads", "episode.mp4")?;
service.execute(&source, &destination, |podcast, target| {
    let duration = podcast.probe()?.duration()
        .ok_or_else(|| Error::invalid("The episode has no known duration"))?;
    podcast.export()
        .filter_complex(format!("color=c=black:s=1280x720:r=25:d={duration}[video]"))
        .map("[video]").map("0:a:0")
        .video("libx264").audio("aac")
        .save(target)
}).await?;
```

:::

A `[0:a]showwaves=s=1280x720:mode=line,format=yuv420p[video]` graph draws the waveform. See [Custom Filter Graphs](/transforming-media/compose-multiple-inputs-and-outputs#custom-filter-graphs).

## Attaching Cover Art {#attaching-cover-art}

To attach a PNG or JPEG to MP4, M4A or MP3, open the image and keep the original tracks. The source may contain only motion video and audio. It must have no existing cover, subtitle or data track. This operation excludes encoding, filters, clipping, custom maps and disposition overrides.

::: code-group

```php [Laravel PHP]
use ProtoneMedia\LaravelFFMpeg\Support\FFMpeg;

// $media is the opened source.
$cover = FFMpeg::disk('assets')
    ->open('album.png');

$media->export()
    ->coverArt($cover)
    ->toDisk('videos')
    ->save('with-cover.mp4');
```

```rust [Laravel Rust]
use laravel_rust_ffmpeg::export::OutputRecipe;
use laravel_rust_ffmpeg::laravel::{
    DiskPath, composition_recipe::{CompositionOutput, CompositionPlan},
};

let plan = CompositionPlan::new(DiskPath::new("uploads", "lesson-no-art.mp4")?)
    .cover_art(DiskPath::new("assets", "album.png")?)?
    .output(CompositionOutput::new(
        DiskPath::new("videos", "with-cover.mp4")?,
        OutputRecipe::new(|output| output)?,
    ));
let result = service.compose(&plan).await?;
```

:::

A Rust `CompositionPlan` accepts separate disk locations for the media, image and result. For local files, pass the opened image to the `cover_art` method on the export.

## Extracting WebVTT Subtitles {#extracting-webvtt-subtitles}

To extract an existing text subtitle track, map it and choose the `webvtt` encoder. This requires text subtitles. It does not transcribe speech or convert bitmap subtitles.

::: code-group

```php [Laravel PHP]
// $media is the opened source.
$media->export()
    ->map('0:s:0')
    ->outputOptions(['-c:s', 'webvtt'])
    ->toDisk('captions')
    ->save('english.vtt');
```

```rust [Laravel Rust]
use laravel_rust_ffmpeg::laravel::DiskPath;

let source = DiskPath::new("uploads", "lesson.mkv")?;
let destination = DiskPath::new("captions", "english.vtt")?;
service.execute(&source, &destination, |media, target| {
    media.export()
        .map("0:s:0")
        .output_options(["-c:s", "webvtt"])
        .save(target)
}).await?;
```

:::

## Configuring Individual Video Tracks {#configuring-individual-video-tracks}

Per-track settings override shared settings. Each output video track may be configured once, counted from zero after mapping. You may map the same source twice to encode one copy with x264 and another with MPEG-4.

::: code-group

```php [Laravel PHP]
// $media is the opened source.
$media->export()
    ->map('0:a:0')
    ->map('0:v:0')
    ->map('0:v:0')
    ->audio('copy')
    ->videoStream(0, fn ($track) => $track
        ->codec('libx264')
        ->crf(20)
        ->preset('medium'))
    ->videoStream(1, fn ($track) => $track
        ->codec('mpeg4')
        ->bitrate('800k'))
    ->save('two-video-tracks.mp4');
```

```rust [Laravel Rust]
use laravel_rust_ffmpeg::export::Track;

media.export()
    .map("0:a:0").map("0:v:0").map("0:v:0")
    .audio("copy")
    .video_stream(0, Track::default().codec("libx264").crf(20.0).preset("medium"))
    .video_stream(1, Track::default().codec("mpeg4").bitrate("800k"))
    .save("two-video-tracks.mp4")?;
```

:::

CRF and bitrate are mutually exclusive, including inherited settings. Two-pass encoding requires shared video settings.

## Configuring Encoders and Individual Audio Tracks {#configure-encoders-and-individual-audio-tracks}

The order of the audio maps determines which track gets each override. In this example, the source's second audio track becomes the first output track and is encoded as 48 kHz stereo.

::: code-group

```php [Laravel PHP]
// $media is the opened source.
$media->export()
    ->map('0:v:0')
    ->map('0:a:1')
    ->map('0:a:0')
    ->video('libx264', crf: 22)
    ->audio('aac', bitrate: '128k')
    ->videoOptions(['-x264-params', 'keyint=48:scenecut=0'])
    ->color('bt709', 'bt709', 'bt709')
    ->audioStream(0, fn ($audio) => $audio
        ->sampleRate(48000)
        ->channels(2))
    ->audioStream(1, fn ($audio) => $audio
        ->bitrate('96k')
        ->filter('volume=0.5'))
    ->save('selected.mp4');
```

```rust [Laravel Rust]
use laravel_rust_ffmpeg::export::Track;

media.export()
    .map("0:v:0").map("0:a:1").map("0:a:0")
    .video("libx264").crf(22.0)
    .audio("aac").audio_bitrate("128k")
    .video_option("x264-params", "keyint=48:scenecut=0")
    .color("bt709", "bt709", "bt709", "tv")
    .audio_stream(0, Track::default().sample_rate(48_000).channels(2))
    .audio_stream(1, Track::default().bitrate("96k").filter("volume=0.5"))
    .save("selected.mp4")?;
```

:::

Track settings include the codec, bitrate, quality, sample rate, channels, sample format, channel layout, compression level and filters. Shared filters run before per-track filters. PHP retains the scalar settings from the callback. A missing configured track fails before encoding in PHP. Rust validates the resulting track list before publication.

### Encoding Stereo Audio

AAC preserves the source's channel layout by default, including 5.1. To encode all mapped audio as stereo, set the shared channel count.

::: code-group

```php [Laravel PHP]
// $media is the opened source.
$media->export()
    ->video('libx264')
    ->audio('aac', bitrate: '128k')
    ->audioOptions(['-ac', '2'])
    ->save('stereo.mp4');
```

```rust [Laravel Rust]
media.export()
    .video("libx264").audio("aac").audio_bitrate("128k")
    .audio_option("ac", 2)
    .save("stereo.mp4")?;
```

:::

To change only the first output audio track, set its channel count individually.

::: code-group

```php [Laravel PHP]
// $media is the opened source.
$media->export()
    ->video('libx264')
    ->audio('aac', bitrate: '128k')
    ->audioStream(0, fn ($audio) => $audio->channels(2))
    ->save('stereo-track.mp4');
```

```rust [Laravel Rust]
media.export()
    .video("libx264").audio("aac").audio_bitrate("128k")
    .audio_stream(0, laravel_rust_ffmpeg::export::Track::default().channels(2))
    .save("stereo-track.mp4")?;
```

:::

### Encoder and Muxer Options

Video and audio options accept curated pairs. They include numeric x264 and x265 settings, SVT-AV1's `lp` parallelism setting, selected VPx, AV1 and NVENC settings, color tags and audio quality. For example, `-q 4` selects variable quality for `libmp3lame`, and `-strict experimental` enables FFmpeg's experimental native `vorbis` encoder. Unknown or file-producing options are rejected under the default restrictions.

Output options accept single-file muxer settings and argument-free bitstream filters such as `-bsf:v h264_mp4toannexb`. The default restrictions reject sidecar paths. The `-fpsmax` option caps the frame rate without raising a lower one. The `-shortest` flag ends the output with its shortest stream and is the only allowed output option that takes no value. Give a generated video source its own duration because the encoder may buffer extra frames. See [Option Restrictions](/deployment-and-development/configuration-and-security#option-restrictions).

Changing a color tag does not convert the pixels. A non-PQ, non-HLG transfer removes HDR10 mastering-display and content-light metadata. See [HDR and SDR Video](/working-with-media/encode-and-copy#hdr-and-sdr-video). GIF, loudness, audio-mix, concat and DASH builders use their own settings. DASH representations do not accept per-track overrides.

### Declaring Hardware Devices

You may declare named devices in the global options. A derived device must refer to an earlier declaration.

::: code-group

```php [Laravel PHP]
// $media is the opened source.
$export = $media->export()
    ->globalOptions([
        '-init_hw_device', 'vaapi=base:/dev/dri/renderD128',
        '-init_hw_device', 'qsv=derived@base',
        '-filter_hw_device', 'derived',
    ]);
```

```rust [Laravel Rust]
let export = media.export().global_options([
    "-init_hw_device", "vaapi=base:/dev/dri/renderD128",
    "-init_hw_device", "qsv=derived@base",
    "-filter_hw_device", "derived",
]);
```

:::

> [!WARNING]
> Multithreaded SVT-AV1 2.3 encodes, including Ubuntu 26.04's `libsvtav1enc2`, may vary between runs and produce a frame a decoder rejects. Use SVT-AV1 3.1.2 or later, or pass `-svtav1-params lp=1` to encode with one level of parallelism at a lower speed.

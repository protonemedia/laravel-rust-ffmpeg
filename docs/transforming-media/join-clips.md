# Joining Clips

You may join compatible clips without re-encoding their video. For recordings with different formats, you may encode each input to a common frame size, frame rate and audio layout.

## Joining Different Formats {#joining-different-formats}

These examples fit clips from two disks to a 720p canvas and produce stereo audio at 48 kHz. Rust's `service` is an injected `MediaService`. It stages the source and publishes the result to the chosen disk.

::: code-group

```php [Laravel PHP]
use ProtoneMedia\LaravelFFMpeg\Support\FFMpeg;

$first = FFMpeg::disk('clips')
    ->open('first.mp4');

$second = FFMpeg::disk('archive')
    ->open('second.mp4');

$first->concatTranscoded($second)
    ->conformVideo(1280, 720, frameRate: 30, fit: 'contain') // Or 'cover' or 'stretch'.
    ->conformAudio(sampleRate: 48000, channels: 2)
    ->video('libx264')
    ->audio('aac')
    ->toDisk('videos')
    ->save('joined.mp4');
```

```rust [Laravel Rust]
use laravel_rust_ffmpeg::{laravel::DiskPath, transforms::Fit};

let first = DiskPath::new("clips", "first.mp4")?;
let second = service.open(&DiskPath::new("archive", "second.mp4")?).await?;
let output = DiskPath::new("videos", "joined.mp4")?;
service.execute(&first, &output, move |clip, target| {
    clip.concat_transcoded(&[second.media])
        .conform_video(1280, 720, 30, Fit::Contain)
        .conform_audio(48000, 2, None)
        .video_codec("libx264").audio_codec("aac")
        .save(target)
}).await?;
```

:::

Transcoded concatenation uses each source's first video and audio tracks. Set a video size and frame rate and choose contain, cover or stretch. Select either audio conformance or video-only output. PHP exposes `conformVideo`, `conformAudio` and `withoutAudio`. Rust exposes `conform_video`, `conform_audio` and `without_audio`.

The container and video timestamps must start at zero. Every source needs an audio track when conforming audio. Transcoded concatenation requires encoding for every selected stream.

## Joining Compatible Clips {#joining-compatible-clips}

Clips with matching codec parameters may use the concat demuxer. This example copies video and encodes AAC audio to avoid overlapping AAC timestamps at the join.

::: code-group

```php [Laravel PHP]
// $first and $second are the two opened clips.
$first->concat($second)
    ->export()
    ->video('copy')
    ->audio('aac')
    ->save('joined.mkv');
```

```rust [Laravel Rust]
use laravel_rust_ffmpeg::laravel::DiskPath;

let first = DiskPath::new("clips", "first.mp4")?;
let second = service.open(&DiskPath::new("archive", "second.mp4")?).await?;
let output = DiskPath::new("clips", "joined.mkv")?;
service.execute(&first, &output, move |clip, target| {
    clip.concat(&[second.media])?
        .export().video("copy").audio("aac").save(target)
}).await?;
```

:::

The concat demuxer rejects incompatible inputs. It does not fall back to transcoding. Download URL inputs first with PHP's `download: true` or Rust's `download_url`. Neither joining method keeps chapters.

PHP publishes to the first input's disk unless you select another with `toDisk`. Rust accepts additional inputs as a slice and a disk key for each published output. Local Rust builders take an explicit filesystem path. To defer the work, you may use `TransformRecipe::Concat` or `TransformRecipe::ConcatTranscoded` in a queue plan.

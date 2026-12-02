# Frames, Timelapses, and Storyboards

You may save a single video frame as an image, sample a sequence, or combine thumbnails into a storyboard. These images use square pixels. Anamorphic footage is resized to its display aspect ratio before extraction because image viewers ignore the video's pixel aspect ratio.

## Extracting Frames {#extracting-frames}

This example saves a poster from 12.5 seconds into a video on the built-in `local` disk. With the default disk configuration, you will find the image at `storage/app/private/posters/lesson.jpg`. In Rust, `ffmpeg` is an injected `MediaService` and `source` is a reference to the video's `DiskPath`.

::: code-group

```php [Laravel PHP]
// $media is an opened video on a Laravel disk.
$media->frame(at: 12.5)
    ->resize(width: 640)
    ->toDisk('local')
    ->save('posters/lesson.jpg');
```

```rust [Laravel Rust]
use laravel_ffmpeg::laravel::DiskPath;

let poster = DiskPath::new("local", "posters/lesson.jpg")?;
ffmpeg.execute(source, &poster, |media, target| {
    media.frame(12.5)
        .width(640)
        .save(target)
}).await?;
```

:::

For an in-memory JPEG, call `get` on the frame builder. A JPEG quality scale of 3 preserves more detail than 20. Rust accepts 1 through 31 and reports an error if you set JPEG quality on a PNG. The handler can return the bytes as a download without creating a file on your application disk.

::: code-group

```php [Laravel PHP]
// $media is an opened video on a Laravel disk.
$bytes = $media->frame(at: 12.5)
    ->outputOptions(['-q:v', '3'])
    ->get();

return response($bytes, 200, [
    'Content-Type' => 'image/jpeg',
    'Content-Disposition' => 'attachment; filename="poster.jpg"',
]);
```

```rust [Laravel Rust]
let staged = ffmpeg.open(source).await?;
let bytes = laravel::task::spawn_blocking(move || staged.frame(12.5).quality(3).get()).await??;
let download = laravel::http::Download::new("poster.jpg", bytes).content_type("image/jpeg");
// Return Ok(download) from a handler returning laravel::Result<laravel::http::Download>.
```

:::

PHP rejects a frame time or GIF clip start at or beyond a known source duration with a `MediaException` in the `duration` category. Rust returns `Error::Invalid` for that range on a local or staged source. In Rust, a timestamp in the last frame interval of a local or staged constant-frame-rate video returns that final frame. For example, on a one-second, 24 fps clip, you can capture the last frame at 0.99 seconds. On PHP revisions before the final-frame fix, request the last frame’s presentation timestamp to avoid seeking past it. A queued Rust `ExportOperation::Frame` accepts a timestamp and an optional exact size. The native frame builder also supports width-only scaling and retrieving JPEG bytes.

### Sampling a Sequence {#sampling-a-sequence}

To extract thumbnails at regular intervals, you may supply the interval in seconds and a filename pattern with one integer placeholder.

::: code-group

```php [Laravel PHP]
// $media is an opened video on a Laravel disk.
$media->frames(every: 2)
    ->resize(width: 320)
    ->outputOptions(['-q:v', '3']) // JPEG quality.
    ->save('frames/frame-%05d.jpg');
```

```rust [Laravel Rust]
use laravel_ffmpeg::transforms::FrameSampling;

media.frames(FrameSampling::Every(2.0))
    .width(320)
    .quality(3)
    .save("frames/frame-%05d.jpg")?;
```

:::

To extract an evenly spaced count instead, you may supply the number of frames.

::: code-group

```php [Laravel PHP]
// $media is an opened video on a Laravel disk.
$media->frames(count: 10)
    ->save('frames/frame-%05d.png');
```

```rust [Laravel Rust]
use laravel_ffmpeg::transforms::FrameSampling;

media.frames(FrameSampling::Count(10))
    .save("frames/frame-%05d.png")?;
```

:::

The local Rust frame-sequence example runs on a blocking worker and returns every generated path through `ExportResult::files`. You may run that builder inside an application job to defer sequence extraction.

## Building a Timelapse {#building-a-timelapse}

The numbered-image input reads contiguous PNG or JPEG files. These examples read 90 images starting at frame 1 and encode them at 30000/1001 frames per second.

::: code-group

```php [Laravel PHP]
use ProtoneMedia\LaravelFFMpeg\Support\FFMpeg;

FFMpeg::disk('images')
    ->openSequence('frame-%04d.png', count: 90, framerate: '30000/1001', start: 1)
    ->export()
    ->video('libx264')
    ->save('timelapse.mp4');
```

```rust [Laravel Rust]
use laravel_ffmpeg::laravel::DiskPath;
use laravel_ffmpeg::Workspace;

let sequence = ffmpeg.open_sequence(
    &DiskPath::new("images", "frame-%04d.png")?,
    90, "30000/1001", 1,
).await?;
let work = Workspace::new(ffmpeg.engine())?;
let movie = work.path().join("timelapse.mp4");
let target = movie.clone();
let files = laravel::task::spawn_blocking(move || {
    sequence.export()
        .video("libx264")
        .save(target)
}).await??;
ffmpeg.publish(&movie, &files, &DiskPath::new("images", "timelapse.mp4")?).await?;
```

:::

PHP saves to the input disk by default. In Rust, `open_sequence` returns prepared media. This example keeps the workspace alive until `publish` finishes copying the encoded video to the images disk.

## Building a Storyboard {#building-a-storyboard}

A storyboard packs thumbnail images into sheets and writes WebVTT cues with their positions. You may put the sheets and the cue file in sibling directories on the same disk.

::: code-group

```php [Laravel PHP]
// $media is an opened video on a Laravel disk.
$media->storyboard(every: 5, columns: 5, rows: 3, margin: 2, padding: 1)
    ->resize(width: 160)
    ->vtt('cues/lesson.vtt')
    ->toDisk('images')
    ->save('sheets/lesson-%03d.jpg');
```

```rust [Laravel Rust]
use laravel_ffmpeg::laravel::DiskPath;

let sheets = DiskPath::new("images", "sheets/lesson-%03d.jpg")?;
let cues = DiskPath::new("images", "cues/lesson.vtt")?;
let receipt = ffmpeg.storyboard(source, &sheets, &cues, 5.0, |board| {
    board.grid(5, 3)
        .spacing(2, 1)
        .width(160)
}).await?;
```

:::

The default grid is five columns by five rows with zero margin and padding. Each tile uses the frame nearest the middle of its interval. The first tile above is near 2.5 seconds. The final tile shows the last available frame when the video ends before the midpoint.

The Rust service publishes the sheets before the VTT and returns their keys in publication order. Choose a fresh sheet prefix to keep existing cue references playable while you replace a storyboard. A queued `ExportOperation::Storyboard` accepts the interval, grid and exact tile size and writes the sheets beneath the destination VTT directory.

## Rendering a Waveform {#rendering-a-waveform}

You may render a waveform as a PNG. A named color or an RGB or RGBA hex value with a `#` or `0x` prefix selects a color. PHP accepts one color or a list and treats a single string as one color. Rust accepts an iterable of colors.

::: code-group

```php [Laravel PHP]
// $media is an opened video on a Laravel disk.
$media->waveform(width: 800, height: 120, colors: 'blue')
    ->clip(2, duration: 10)
    ->save('waveform.png');
```

```rust [Laravel Rust]
media.waveform(800, 120)
    .colors(["blue"])
    .clip(2.0, Some(10.0))
    .save("waveform.png")?;
```

:::

The Rust `Waveform` queue operation accepts a canvas size. PHP defaults to a 640 by 120 image. Rust requires both dimensions. Both builders default to blue. The local builder also accepts clips and colors. Run its synchronous render on a blocking worker. For sample values you may draw yourself, see [Waveform Peaks Data](/transforming-media/waveform-peaks-data).

## Creating Videos From Images {#creating-videos-from-images}

The still builder turns a PNG or JPEG into a video, such as a title card. Its default encoder is H.264 with the `yuv420p` pixel format.

::: code-group

```php [Laravel PHP]
use ProtoneMedia\LaravelFFMpeg\Support\FFMpeg;

FFMpeg::disk('images')
    ->open('title.png')
    ->still(duration: 5, frameRate: 25)
    ->resize(width: 1280)
    ->toDisk('videos')
    ->save('title.mp4');
```

```rust [Laravel Rust]
use laravel_ffmpeg::laravel::DiskPath;

let image = DiskPath::new("images", "title.png")?;
let video = DiskPath::new("videos", "title.mp4")?;
ffmpeg.execute(&image, &video, |media, target| {
    media.still(5.0, 25)
        .width(1280)
        .save(target)
}).await?;
```

:::

The image may come from a disk or a downloaded URL. A still accepts no input options. PHP defaults to 25 frames per second. Rust requires an explicit frame rate. The frame rate is an integer from 1 to 240, and rounding to whole frames affects the duration. Resize or crop odd dimensions for an encoder that requires an even frame size.

Both builders offer video encoding, geometry and filters. A still has one image and no audio track, so it has no audio, clipping or extra-input settings. PHP also provides metadata and disk publication methods on the builder. Rust publishes through `MediaService::execute` here. For a queued title card, `TransformRecipe::Still` carries a frame rate, duration, optional exact size and video encoder settings.

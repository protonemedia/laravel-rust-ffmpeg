# Adding a Watermark

You may overlay a PNG, JPEG or GIF on a video. The default mark appears at its original size in the bottom-right corner. Marks are drawn after the output's video filters.

## Positioning a Watermark {#positioning-a-watermark}

This example places a 160-pixel-wide logo inside the lower-right corner of a lesson. PHP configures a `Watermark` in a closure. Rust uses a named-disk `Overlay` in a `CompositionPlan` and an injected `MediaService` named `service`.

::: code-group

```php [Laravel PHP]
use ProtoneMedia\LaravelFFMpeg\Support\FFMpeg;
use ProtoneMedia\LaravelFFMpeg\Watermark;

// $media is an opened video on a Laravel disk.
$logo = FFMpeg::disk('assets')
    ->open('logo.png');

$media->export()
    ->resize(width: 1280)
    ->watermark($logo, fn (Watermark $watermark) => $watermark
        ->right(20)
        ->bottom(15)
        ->size(width: 160)
        ->opacity(0.8))
    ->video('libx264')
    ->audio('copy')
    ->toDisk('videos')
    ->save('branded.mp4');
```

```rust [Laravel Rust]
use laravel_rust_ffmpeg::export::OutputRecipe;
use laravel_rust_ffmpeg::laravel::{DiskPath, composition_recipe::{
    CompositionOutput, CompositionPlan, Edge, Overlay,
}};

let logo = Overlay {
    horizontal: Edge::Far(20),
    vertical: Edge::Far(15),
    size: Some((Some(160), None)),
    opacity: 0.8,
    ..Overlay::new(DiskPath::new("assets", "logo.png")?)
};
let output = CompositionOutput::new(
    DiskPath::new("videos", "branded.mp4")?,
    OutputRecipe::new(|out| out.width(1280).video("libx264").audio("copy"))?,
);
let source = DiskPath::new("uploads", "lesson.mp4")?;
let plan = CompositionPlan::new(source).watermark(logo).output(output);
service.compose(&plan).await?;
```

:::

The PHP `center` method centers each axis without a pinned edge. Pinning opposite edges raises an exception. A Rust `Overlay` takes one `Edge` per axis. The local Rust `Watermark` builder uses the last position setter on each axis. Call `center` before an edge setter to center only the other axis.

You may add multiple marks by calling `watermark` again. Both packages support multiple outputs, HLS variants and images staged from other disks. The video requires encoding. For custom maps, graphs or additional inputs, see [Custom Filter Graphs](/transforming-media/compose-multiple-inputs-and-outputs#custom-filter-graphs).

A Rust composition retains the disk keys for its media and image. You may run it with `compose` or send it to a worker with `queue_composition`.

## Editing the Watermark Image {#editing-the-watermark-image}

You may apply grayscale, blur, sharpen, rotation, cropping or horizontal and vertical flips to a watermark. Cropping takes both the x and y offsets. These examples apply grayscale and blur before drawing the image.

::: code-group

```php [Laravel PHP]
use ProtoneMedia\LaravelFFMpeg\Support\FFMpeg;

// $media is an opened video on a Laravel disk.
$logo = FFMpeg::disk('assets')
    ->open('logo.png');

$media->export()
    ->watermark($logo, fn (Watermark $watermark) => $watermark
        ->right(25)
        ->bottom(25)
        ->size(width: 100)
        ->grayscale()
        ->blur(10))
    ->video('libx264')
    ->save('branded.mp4');
```

```rust [Laravel Rust]
use laravel_rust_ffmpeg::{export::Watermark, laravel::DiskPath};

let logo = service.open(&DiskPath::new("assets", "logo.png")?).await?;
let mark = Watermark::default()
    .right(25).bottom(25)
    .grayscale().blur(10)
    .size(Some(100), None);

let media = media.clone();
laravel::task::spawn_blocking(move || {
    media.export()
        .watermark(logo.media, mark)
        .video("libx264")
        .save("branded.mp4")
}).await??;
```

:::

PHP applies pixel edits in registration order to a private copy of the image with `intervention/image`. Edits use the original image's pixels. Placement and sizing use output pixels, and opacity controls the final overlay. See [Laravel Images](https://laravel.com/docs/13.x/images).

Rust performs the edits with FFmpeg. Image filters and sizing run in registration order, so the example applies the blur before the resize. The portable `Overlay` recipe carries position, size, opacity and looping. You may prepare the edited image separately before queuing it.

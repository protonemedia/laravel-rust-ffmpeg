# Composing Multiple Inputs and Outputs

You may render several outputs together and give each its own filters, stream maps, codecs and destination. Resources such as color lookup tables are staged privately for FFmpeg.

## Configuring Each Output {#configuring-each-output}

This example applies a LUT before resizing each output, then publishes the two renditions to different disks. Rust's `source` is a reference to the input's `DiskPath` and `service` is an injected `MediaService`.

::: code-group

```php [Laravel PHP]
use ProtoneMedia\LaravelFFMpeg\Support\FFMpeg;
use ProtoneMedia\LaravelFFMpeg\ExportOutput;

// $media is an opened video on a Laravel disk.
$look = FFMpeg::disk('assets')
    ->open('looks/grade.cube');

$media->export()
    ->output('full.mp4', fn (ExportOutput $out) => $out
        ->lut3d($look)
        ->resize(width: 1920)
        ->video('libx264')
        ->audio('aac')
        ->toDisk('videos'))
    ->output('preview.mp4', fn (ExportOutput $out) => $out
        ->lut3d($look)
        ->resize(width: 640)
        ->video('libx264')
        ->audio('aac')
        ->toDisk('previews'))
    ->save();
```

```rust [Laravel Rust]
use laravel_rust_ffmpeg::export::OutputRecipe;
use laravel_rust_ffmpeg::laravel::composition_recipe::{
    CompositionOutput, CompositionPlan, Resource, ResourceFilter,
};
use laravel_rust_ffmpeg::laravel::DiskPath;

let look = DiskPath::new("assets", "looks/grade.cube")?;
let mut plan = CompositionPlan::new(source.clone())
    .resource("look", Resource::File { path: look })?;

for (disk, name, width) in [("videos", "full.mp4", 1920), ("previews", "preview.mp4", 640)] {
    let recipe = OutputRecipe::new(|out| out.width(width).video("libx264").audio("aac"))?;
    let output = CompositionOutput::new(DiskPath::new(disk, name)?, recipe)
        .before_filters(ResourceFilter::Lut3d { name: "look".into() });
    plan = plan.output(output);
}
let result = service.compose(&plan).await?;
```

:::

PHP configures each destination in its `output` closure. Rust's `CompositionOutput::before_filters` places a resource filter before the output recipe. Its `filter` method places one after the recipe. Each group preserves registration order. A local Rust builder also accepts output closures and runs its configured outputs with `save_outputs`.

To grade the input once before branching, you may use a named resource and `split` in a local or PHP graph. Rust queue graphs accept self-contained operations. A portable composition attaches its LUT to each output with `ResourceFilter::Lut3d`.

## Custom Filter Graphs {#custom-filter-graphs}

This graph overlays a logo, then branches the result for a second size. The full rendition retains the original audio and metadata. The preview contains video only and drops its metadata and chapters.

::: code-group

```php [Laravel PHP]
use ProtoneMedia\LaravelFFMpeg\Support\FFMpeg;
use ProtoneMedia\LaravelFFMpeg\ExportOutput;

// $media is an opened video on a Laravel disk.
$export = $media->export();

$image = FFMpeg::disk('assets')
    ->open('logo.png');

$logo = $export->addInput($image);

$result = $export
    ->filterComplex('[0:v]['.$logo.':v]overlay=x=W-w-20:y=H-h-20,split[full][small];[small]scale=640:360[preview]')
    ->output('full.mp4', fn (ExportOutput $out) => $out
        ->map('[full]')
        ->map('0:a:0?')
        ->video('libx264')
        ->audio('copy')
        ->metadataFrom(0)
        ->chaptersFrom(null)
        ->toDisk('videos'))
    ->output('preview.mp4', fn (ExportOutput $out) => $out
        ->map('[preview]')
        ->video('libx264')
        ->withoutMetadata(chapters: true)
        ->toDisk('previews'))
    ->save();
```

```rust [Laravel Rust]
use laravel_rust_ffmpeg::export::OutputRecipe;
use laravel_rust_ffmpeg::laravel::{DiskPath, composition_recipe::{
    CompositionOutput, CompositionPlan,
}};

let full = CompositionOutput::new(
    DiskPath::new("videos", "full.mp4")?,
    OutputRecipe::new(|out| out.video("libx264").audio("copy"))?,
).map("[full]").map("0:a:0?").metadata_from(Some(0)).chapters_from(None);

let preview = CompositionOutput::new(
    DiskPath::new("previews", "preview.mp4")?,
    OutputRecipe::new(|out| out.video("libx264"))?,
).map("[preview]").metadata_from(None).chapters_from(None);

let plan = CompositionPlan::new(source.clone())
    .input(DiskPath::new("assets", "logo.png")?)
    .filter_complex(concat!(
        "[0:v][1:v]overlay=x=W-w-20:y=H-h-20,split[full][small];",
        "[small]scale=640:360[preview]",
    ))
    .output(full).output(preview);
let result = service.compose(&plan).await?;
```

:::

Inputs are numbered in insertion order, starting at zero. PHP's `addInput` and the local Rust builder's `add_input` return the new index. The Rust disk plan knows the logo is its second input. You may run it with `compose` or defer publication with `queue_composition`.

A multi-input graph needs explicit output maps and a metadata and chapter policy for each output. Each output label is consumed once. Use `split` for video branches and `asplit` for audio. Repeated graph calls append chains separated by a semicolon. For a local or PHP graph, declare files with `resource` and use the placeholder as the entire option value, as in `lut3d=file={{look}}`.

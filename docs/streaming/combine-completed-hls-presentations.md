# Combining Completed HLS Presentations

You may combine two or more completed HLS exports of the same lesson into one master. The player reads the original media and child playlists, so merging requires neither encoding nor copying segments.

## Merging the Masters

Choose completed VOD sources with separate destinations, matching packaging and the same playback timeline. The examples give each source an alias to distinguish its variants.

::: code-group

```php [Laravel PHP]
use ProtoneMedia\LaravelFFMpeg\Support\FFMpeg;

// $firstResult and $secondResult are HlsExportResult instances from earlier hls() exports,
// and $lesson is the model that stores playback.
$merged = FFMpeg::mergeHls(['main' => $firstResult, 'alternate' => $secondResult])
    ->toDisk('streams')
    ->save('combined/master.m3u8');

$publishedPath = $merged->playlist()->path; // Includes a generated version suffix.

$lesson->hls_playback = $merged->playback()
    ->toArray();
```

```rust [Laravel Rust]
use laravel_rust_ffmpeg::streaming::{merge_hls, Presentation};
use std::path::Path;

let releases = Path::new("streams/lessons/42");
let main = Presentation::open(releases.join("main/master.m3u8"))?;
let alternate = Presentation::open(releases.join("alternate/master.m3u8"))?;
let published = releases.join("combined-v1.m3u8");
let merged = merge_hls(&[("main", &main), ("alternate", &alternate)], &published)?;
let inventory_json = merged.inventory()?;
let artifacts = merged.artifacts()?;
// Persist the playback inventory and the separate ownership receipt with the lesson.
```

:::

## Locating the Published Files

PHP accepts v9 `HlsExportResult` objects, `HlsPresentation` objects and stored inventories. String aliases are optional. The sources must share their media disk, which becomes the default output disk for `toDisk`. Keys may reside on other disks. Persist the returned playlist path, which includes a generated version suffix.

The Rust merger takes a `Presentation` for each source and requires a distinct alias for each one. Choose a fresh master filename in a directory above both source trees. Persist that exact path and the returned inventory. Rust checks the completed VOD playlists, packaging and segment boundaries. Supply sources clipped from the same material.

> [!WARNING]
> The merged result owns only its master. Keep the source inventories and track their references until every dependent presentation is retired. Deleting a source early breaks playback. In Rust, the merged artifact inventory's `delete_owned` method removes the master while preserving its source files.

# Introduction

Laravel FFmpeg lets you encode video, extract frames, process audio, and publish adaptive streams from Laravel PHP or Laravel Rust. You may run an export in the current request or send it to a queue worker.

**FFmpeg for Laravel Rust is in beta.** Its public API may change before the first stable release.

The following example encodes a lesson on your application's default disk. It preserves the aspect ratio and writes H.264 video with AAC audio.

::: code-group

```php [Laravel PHP]
use ProtoneMedia\LaravelFFMpeg\Support\FFMpeg;

$result = FFMpeg::open('lessons/original.mp4')
    ->export()
    ->resize(width: 1280)
    ->video('libx264', crf: 23)
    ->audio('aac', bitrate: '128k')
    ->save('lessons/720p.mp4');
```

```rust [Laravel Rust]
use laravel::container::Inject;
use laravel_rust_ffmpeg::laravel::MediaService;

async fn encode_lesson(ffmpeg: Inject<MediaService>) -> laravel::Result<()> {
    ffmpeg.from_default("lessons/original.mp4")?
        .width(1280)
        .video("libx264").crf(23.0)
        .audio("aac").audio_bitrate("128k")
        .to("lessons/720p.mp4")?
        .run().await?;

    Ok(())
}
```

:::

A completed export lists the files it published, including any playlists, segments, and keys. See [Queueing Conversions](/running-exports/queue-conversions) to dispatch the same work to a worker.

Choose **Laravel PHP** or **Laravel Rust** above an example. The guide remembers your choice across pages. PHP examples use the `FFMpeg` facade. In Rust, Laravel supplies the `ffmpeg` parameter from its container once you register `FfmpegServiceProvider`. See [Installation](/installation#publishing-the-configuration).

In the Rust examples, `media` is an opened `Media`. Use a function that returns `Result` for examples that propagate errors with `?`. See [Laravel PHP and Laravel Rust](/php-and-rust) for storage, queue, and playback conventions.

> [!NOTE]
> Applications upgrading Laravel PHP from version 8 should follow the [upgrade guide](https://github.com/protonemedia/laravel-ffmpeg/blob/main/UPGRADE.md). Version 9 uses Laravel's Process, Storage, HTTP, and Queue facilities and replaces the PHP-FFMpeg format and filter objects. The [version 8 documentation](https://github.com/protonemedia/laravel-ffmpeg/tree/8.x) remains available.

## Support Laravel FFmpeg {#sponsor-us}

[<img src="https://inertiaui.com/visit-card.jpg" alt="Inertia UI: The parts every serious Inertia app needs, already built." />](https://inertiaui.com/?utm_source=github&utm_campaign=laravel-ffmpeg)

You may support Laravel FFmpeg through [Inertia UI](https://inertiaui.com/?utm_source=github&utm_campaign=laravel-ffmpeg), a set of Laravel-first components for Inertia.js apps with Vue 3 and React 19. Inertia Table and Inertia Forms are premium packages, and Inertia Modal and Inertia Notifications are free.

- [Inertia Table](https://inertiaui.com/inertia-table?utm_source=github&utm_campaign=laravel-ffmpeg) defines the query, sorting, filters, exports, saved views, and bulk actions of a table in one PHP class.
- [Inertia Forms](https://inertiaui.com/inertia-forms?utm_source=github&utm_campaign=laravel-ffmpeg) builds forms with over 30 field types, validation, uploads, model binding, and wizards from one PHP class.
- [Inertia Modal](https://inertiaui.com/inertia-modal/docs/introduction?utm_source=github&utm_campaign=laravel-ffmpeg) opens any route in a modal or slideover without changes to your routes or controllers.
- [Inertia Notifications](https://inertiaui.com/inertia-notifications?utm_source=github&utm_campaign=laravel-ffmpeg) adds toasts, a notification inbox, and preferences that users set themselves.

Sponsorship is also available through [GitHub Sponsors](https://github.com/sponsors/pascalbaljet).

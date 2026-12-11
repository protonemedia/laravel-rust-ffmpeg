# FFmpeg for Laravel Rust

> [!IMPORTANT]
> **FFmpeg for Laravel Rust is in beta.** Its public API may change before the first stable release.

Encode video, process audio, and publish adaptive streams in a Laravel Rust application. You may export between Laravel disks, dispatch a conversion to a worker, or process local files with the synchronous media API.

## Documentation

The [documentation](https://protone.media/open-source-docs/laravel-ffmpeg) covers encoding, transforms, streaming, queued exports, and testing your application. Each example has a **Laravel Rust** tab, next to tabs for [Laravel FFmpeg](https://github.com/protonemedia/laravel-ffmpeg) on Laravel PHP and [FFmpeg for Laravel Go](https://github.com/protonemedia/laravel-go-ffmpeg).

## Installation

Install Rust 1.99 or later and matching FFmpeg and FFprobe releases, version 9.0 or later. Add the beta to your application's `Cargo.toml`:

```toml
[dependencies]
laravel-ffmpeg = "0.2.0-beta.1"
```

## Contributing and Security

See [CONTRIBUTING](CONTRIBUTING.md) and [CHANGELOG](CHANGELOG.md). Report security issues as described in [SECURITY](SECURITY.md).

## License

The [MIT license](LICENSE.md).

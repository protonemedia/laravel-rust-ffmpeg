# Laravel PHP and Laravel Rust {#php-and-rust-differences}

Laravel FFmpeg uses the same media concepts in both languages. Open an input, configure an export, and choose where to publish it. The tabs throughout this guide show how to do that in your application.

## Installation and Application Setup {#installation-and-application-setup}

| Task | Laravel PHP | Laravel Rust |
| --- | --- | --- |
| Install | Require `pbmedia/laravel-ffmpeg` with Composer | Add `laravel-ffmpeg = "0.1.0-beta.3"` to your Cargo dependencies. |
| Configure | Composer discovers the provider and facade. Publish `config/laravel-ffmpeg.php` to change the defaults. | Register `FfmpegServiceProvider` and configure the typed `LaravelConfig` section. |
| Open a file | Use the `FFMpeg` facade. The `open` method reads from the default disk, and `disk` selects a named disk. | Start an encode with `Ffmpeg::from_default` or `Ffmpeg::from_disk`. Use `Ffmpeg::open` for a local path. |
| Publish | The `save` method writes to the input disk or the application default. The `toDisk` method selects another disk. | The `to` method keeps an encode on its input disk. Choose another disk with `to_disk`, then call `run` or `queue`. The local `Media` API writes with `save`. |

See [Installation](/installation) for the toolchain requirements and [Opening and Probing Media](/working-with-media/inputs-and-probing) for supported inputs.

## Storage, Queues, and Playback {#workflows-with-different-behavior}

| Task | Laravel PHP | Laravel Rust |
| --- | --- | --- |
| [Cache probe metadata](/working-with-media/inputs-and-probing#caching-metadata) | Pass a Laravel cache repository, such as Redis, to `probeCached`. | Pass an application-owned, in-memory `ProbeCache` to `probe_cached`. Supply a separate cache integration to share snapshots across workers. |
| [Queue a conversion](/running-exports/queue-conversions) | Use `queued` before saving the configured export. Queued transforms include numbered frame sequences. | Dispatch an encode with `queue`. Use `ExportPlan`, `TransformRecipe`, `CompositionPlan`, or `ParallelHls` for other operations. The built-in frame jobs produce a single frame or a storyboard. Use an application job to run the local `frames` builder for a numbered sequence. |
| [Publish continuous HLS](/streaming/publish-continuous-hls) | Select the storage disk with `toDisk` on a `liveHls` export. | The `live_hls` builder publishes the rolling window to a local directory. Publishing that window to object storage requires an application publisher. Finite HLS exports support named disks. |
| [Track published files](/running-exports/progress-results-and-failures#deleting-generated-files) | Each generated file records its disk, path, byte size, role, and ownership. | The `artifacts` field on a `DiskExportResult` records the same details. Look up HLS tracks by variant or rendition. A freshly merged local master owns its entry. Reopening a playlist treats its files as borrowed. |
| [Handle failures](/running-exports/progress-results-and-failures) | Catch a `MediaException` to inspect its phase, category, and diagnostics. Synchronous progress callbacks and event listeners may interrupt an export. | Handle the returned `Result`. Native exports support `cancel_when`. The Laravel service reports listener errors to the framework. A `DiskPublicationError` lists the paths already written. |
| [Test your application](/deployment-and-development/testing-your-application) | The `FFMpeg::fake` method answers FFmpeg and FFprobe without the binaries and records saved and queued exports. | The `Ffmpeg::fake` method answers FFmpeg and FFprobe for the application and records saved exports. Assert a queued export with Laravel's `queue::fake` and the job's `plan` method. |
| [Edit a watermark](/transforming-media/add-a-watermark) | The optional Intervention Image integration edits a private copy before FFmpeg applies it. | Configure FFmpeg's overlay filters to place, scale, and blend the image. Prepare other edits before opening the watermark. |

## Running an Export {#running-code-in-a-laravel-rust-application}

Both packages let you wait for an export or dispatch it to a worker. Laravel PHP returns the generated files from a direct export and dispatches a completion event for queued work. In Laravel Rust, the synchronous `Ffmpeg` and `Media` APIs wait for their subprocesses. For named disks, awaiting `run` stages the input, renders on the blocking pool, and publishes the files.

Keep the Rust job ID returned by `queue` to read its durable receipt with `Ffmpeg::result`. An injected service provides the same lookup through `MediaService::result`. A distributed HLS export returns a ticket with its own `result` method. See [Queueing Conversions](/running-exports/queue-conversions) for the completion and failure paths in both languages.

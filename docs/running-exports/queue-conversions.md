# Queueing Conversions

## Dispatching an Export

A queue worker can encode a long video after your web request returns. Give the worker named input and destination disks it can access. This example delays the job for ten seconds and selects the Redis connection and `conversions` queue.

::: code-group

```php [Laravel PHP]
use ProtoneMedia\LaravelFFMpeg\Support\FFMpeg;

$pending = FFMpeg::disk('uploads')
    ->open('lesson.mp4')
    ->export()
    ->toDisk('media')
    ->video('libx264', preset: 'fast')
    ->audio('aac')
    ->queued(connection: 'redis', queue: 'conversions', delay: 10)
    ->configureJob(function ($job) {
        $job->tries = 3;
        $job->backoff = [30, 120];
        $job->timeout = 1800;
    });

$exportId = $pending->id; // Also carried by the completion event.

$pending->save('lessons/encoded.mp4')
    ->afterCommit();
```

```rust [Laravel Rust]
use laravel::time::ToSpan;
use laravel_ffmpeg::Ffmpeg;

let plan = Ffmpeg::from_disk("uploads", "lesson.mp4")?
    .video("libx264")
    .preset("fast")
    .audio("aac")
    .to_disk("media", "lessons/encoded.mp4")?;

let id = plan.dispatch()
    .on_connection("redis")
    .on_queue("conversions")
    .delay(10.seconds()).await?;
```

:::

PHP's `queued` method prepares the conversion, `configureJob` customizes its job, and `save` returns Laravel's `PendingDispatch`. The export ID is available before dispatch and travels with the completion event.

In Rust, `plan.queue().await?` uses the configured queue. Call `plan.dispatch()` to choose a connection, queue, or delay. Use `into_job` when a chain or batch needs the job itself. A dispatch inside a database transaction waits for commit. Keep its job ID to look up the receipt.

Store request uploads on a named disk before dispatch. A worker cannot reopen a request's upload or stream. PHP worker callbacks must be static closures capturing only scalars or arrays. Rust jobs serialize settings created by the builder. Use an application job to run a custom callback on a worker. PHP jobs implement `ShouldBeEncrypted`, and Rust encrypts the serialized plan. Workers need the application's encryption key.

### Job Chains and Batches {#job-chains-and-batches}

You may build an export job without dispatching it. To notify a listener only after a successful conversion, put the export and notification jobs in a chain.

::: code-group

```php [Laravel PHP]
use ProtoneMedia\LaravelFFMpeg\Support\FFMpeg;

use Illuminate\Support\Facades\Bus;

$job = FFMpeg::disk('uploads')
    ->open('lesson.mp4')
    ->frame(2)
    ->toDisk('media')
    ->queued()
    ->job('lessons/preview.jpg');

// $lessonId identifies the lesson in your application.
Bus::chain([$job, new \App\Jobs\NotifyLessonReady($lessonId)])
    ->onConnection('redis')
    ->onQueue('conversions')
    ->dispatch();
```

```rust [Laravel Rust]
use laravel_ffmpeg::laravel::{DiskPath, ExportJob, ExportOperation, ExportPlan};

let plan = ExportPlan::for_operation(
    DiskPath::new("uploads", "lesson.mp4")?,
    DiskPath::new("media", "lessons/preview.jpg")?,
    ExportOperation::Frame { at: 2.0, size: None },
)?;
# let notify_lesson_ready = crate::jobs::NotifyLessonReady { lesson_id: 42 };
// notify_lesson_ready is the application's Laravel job for this lesson.
laravel::queue::chain((ExportJob::new(plan), notify_lesson_ready))
    .on_connection("redis")
    .on_queue("conversions").await?;
```

:::

PHP batch cancellation skips pending exports and stops active encoders at their next progress check without failing the skipped job. Laravel Rust's parallel HLS jobs check batch cancellation as work proceeds. Files already published remain in storage.

## Timeouts and Retries {#timeouts-and-retries}

Job deadlines begin on the worker. In PHP, the job timeout defaults to the operation timeout or the configured FFmpeg timeout, plus 30 seconds. With neither timeout configured, the PHP value is zero. Settings supplied to `queued` override the queue configuration, and `configureJob` runs last.

Rust uses the engine timeout plus 30 seconds unless `LaravelConfig` specifies a job timeout. Set `FFMPEG_QUEUE_TRIES`, `FFMPEG_QUEUE_BACKOFF` and `FFMPEG_QUEUE_TIMEOUT` to configure the worker policy. For example, values of `3`, `30,120` and `1800` give three attempts with those backoff intervals and a 30-minute job limit.

> [!WARNING]
> Set the connection's `retry_after` or visibility timeout above the job timeout. The default job timeout is 3,630 seconds. Laravel's database and Redis connections commonly reserve a job for only 90 seconds. Otherwise a second worker may start the same conversion. Retries restart the encode. PHP's `ffmpeg:doctor` warns about a reservation shorter than or equal to the job timeout.

### Stopping Workers

A PHP export interrupted by `SIGTERM`, `SIGINT` or `SIGQUIT` stops FFmpeg, cleans up and reports `interrupted` without publishing further files. Laravel retries while attempts remain. A PHP job timeout also stops FFmpeg and cleans up before Laravel fails the job.

A worker killed by `SIGKILL` cannot perform cleanup. A child process may survive the worker, and retries do not reclaim its workspace. With Supervisor, send signals to the process group and allow enough time for the longest storage transfer and cleanup.

::: code-group

```ini [Laravel PHP]
[program:laravel-worker]
command=php /var/www/html/artisan queue:work redis --queue=conversions
stopasgroup=true
killasgroup=true
stopwaitsecs=60
```

```ini [Laravel Rust]
[program:laravel-worker]
; Set this path to the deployed Laravel Rust application binary.
command=/srv/lessons/bin/lessons queue:work redis --queue=conversions
stopasgroup=true
killasgroup=true
stopwaitsecs=60
```

:::

Point Supervisor at the deployed application executable, built with its queue driver, for Rust. Give workers access to the named disks, the encryption key and a private results disk. Use a shared cache that supports locks across workers. Prune stale workspaces only after confirming that no active job uses them. See [Supervisor Configuration](https://laravel.com/docs/queues#supervisor-configuration).

For concurrent PHP workers using SQLite batch metadata, enable WAL, set a busy timeout and set `transaction_mode` to `IMMEDIATE`.

## Running HLS Conversions in Parallel {#run-independent-hls-conversions-in-parallel}

To distribute independent HLS variants across workers, submit a parallel export. Variants that share audio or subtitle groups stay in the same job. Independent groups use Laravel's batch repository and its migrations.

::: code-group

```php [Laravel PHP]
use ProtoneMedia\LaravelFFMpeg\Support\FFMpeg;

FFMpeg::disk('uploads')
    ->open('lesson.mp4')
    ->hls(segmentDuration: 4)
    ->toDisk('media')
    ->video(preset: 'fast')
    ->audio('aac')
    ->variant('small', fn ($v) => $v
        ->resize(width: 640)
        ->video(bitrate: '800k'))
    ->variant('large', fn ($v) => $v
        ->resize(width: 1280)
        ->video(bitrate: '2400k'))
    ->queued(connection: 'redis', queue: 'conversions', parallel: true)
    ->save('lessons/master.m3u8');
```

```rust [Laravel Rust]
use laravel_ffmpeg::{laravel::DiskPath, parallel_hls::ParallelHls, streaming::HlsVariant};

let small = HlsVariant::new("small", 800_000)
    .width(640)
    .preset("fast");
let large = HlsVariant::new("large", 2_400_000)
    .width(1280)
    .preset("fast");

let dispatched = ParallelHls::new(
    DiskPath::new("uploads", "lesson.mp4")?,
    DiskPath::new("media", "lessons/master.m3u8")?, 4.0,
)
.variant(small)
.variant(large)
.on_connection("redis")
.on_queue("conversions")
.dispatch().await?;
let ticket_json = serde_json::to_string(&dispatched.export)?;
```

:::

Workers publish playable parts under `laravel-ffmpeg/queued/{exportId}/parts/` in PHP. Rust uses a versioned subtree under the master directory for playable parts and stores control records on the private results disk. The finalizer publishes a versioned master, such as `lessons/master.<version>.m3u8`, and removes temporary part masters and inventories on success.

Keep the versioned entry from the PHP completion event or persist the serializable Rust `ParallelExport` ticket. The final export owns its parts and their keys. For encrypted parallel output in Rust, the private key disk must differ from the media disk.

Parallel exports exclude custom playlist callbacks, arbitrary filter graphs and unreferenced alternate groups. Compose the PHP batch with `Bus::chain` outside another batch. Keep batch records until finalization finishes.

### Handling a Failed Batch

A failed part prevents final publication and downstream jobs. Completed parts remain for cleanup. After all parts settle or the finalizer fails, PHP's `ExportFailed` event identifies the export by `operationId`. Its `published` list includes the completed files, keys and private inventories.

::: code-group

```php [Laravel PHP]
use Illuminate\Support\Facades\Event;
use Illuminate\Support\Facades\Storage;
use ProtoneMedia\LaravelFFMpeg\Events\ExportFailed;

Event::listen(ExportFailed::class, function (ExportFailed $event) {
    // Other failed exports report their own operation ID, so only stored export IDs match.
    $conversion = \App\Models\Conversion::firstWhere('export_id', $event->operationId);

    if ($conversion === null) {
        return;
    }

    foreach ($event->published as $file) {
        Storage::disk($file['disk'])
            ->delete($file['path']);
    }
});
```

```rust [Laravel Rust]
use laravel_ffmpeg::parallel_hls::{ParallelExport, ParallelHlsResult};

// Read this ticket from the application's authorized conversion record.
# let ticket_json = String::new();
let ticket: ParallelExport = serde_json::from_str(&ticket_json)?;
if let Some(result @ ParallelHlsResult::Failed { .. }) = ticket.result().await? {
    result.delete_files().await?;
}
```

:::

Rust's `ParallelHlsFinished` event carries the ticket and terminal result. Failed and cancelled receipts list the files already written. Authorize deletion against the conversion record before calling `delete_files`.

## Retaining Queue Results {#retain-queue-results}

To keep a permanent record of a conversion, store the artifact inventory and any protected-playback descriptor with your application record. PHP's `QueuedExportCompleted` event provides both. In Rust, retrieve the receipt with the queued job ID.

::: code-group

```php [Laravel PHP]
use Illuminate\Support\Facades\Event;
use ProtoneMedia\LaravelFFMpeg\Events\QueuedExportCompleted;

Event::listen(QueuedExportCompleted::class, function ($event) {
    \App\Models\Conversion::where('export_id', $event->exportId)
        ->update([
            'files' => $event->files, // Disk, path, size, role, and owned for each artifact.
            'playback' => $event->playback, // A serializable protected-HLS inventory, or null.
        ]);
});
```

```rust [Laravel Rust]
use laravel_ffmpeg::{Ffmpeg, laravel::JobResult};

# let id: laravel::queue::JobId = todo!();
if let Some(JobResult::Completed { result, .. }) = Ffmpeg::result(id).await? {
    let files_json = serde_json::to_string(&result.artifacts)?;
    let playback_json = serde_json::to_string(&result.playback)?;
    // Store both values on the application's conversion record for this job ID.
}
```

:::

Rust persists the receipt on the configured results disk even with package events disabled. A completed receipt contains per-file records, the total byte count and an optional HLS playback descriptor. A parallel HLS ticket has its own `result` method.

Listeners should tolerate duplicate delivery. Keep the inventory for cleanup: a parallel export owns the files its workers created, while `mergeHls` borrows the sources. See [Application Integration Recipes](https://github.com/protonemedia/laravel-ffmpeg/blob/main/docs/integrations.md).

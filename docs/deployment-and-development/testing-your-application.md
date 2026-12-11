# Testing Your Application

Your feature tests may check which exports your application queues without running FFmpeg. Laravel PHP also replaces FFmpeg and FFprobe with a fake through the `FFMpeg::fake` method, which records every export your application saves. See [Testing Your Application](https://github.com/protonemedia/laravel-ffmpeg#testing-your-application) in the PHP package's README for its input descriptions, failures, and assertions.

Laravel Rust tests run the configured binaries, so the test environment needs FFmpeg and FFprobe 9.0 or later. See [Finding and Verifying the Executables](/installation#find-and-verify-the-executables).

## Testing Queued Exports {#testing-queued-exports}

To assert that your application queued an export, fake Laravel's queue before the code under test runs. The job is recorded but not run:

::: code-group

```php [Laravel PHP]
use Illuminate\Support\Facades\Queue;
use ProtoneMedia\LaravelFFMpeg\Support\FFMpeg;

Queue::fake();

FFMpeg::fake();

$this->post('/lessons/42/conversions');

FFMpeg::assertQueued('lessons/encoded.mp4');
```

```rust [Laravel Rust]
use laravel_ffmpeg::laravel::ExportJob;

let queue = laravel::queue::fake();

// Run the code that queues the export...

queue.assert_pushed_where::<ExportJob>(|job| {
    job.plan().output().path == "lessons/encoded.mp4"
});
```

:::

PHP records the export before dispatching it, so `assertQueued`, `assertQueuedTimes`, `assertNotQueued`, and `assertNothingQueued` accept a path pattern, an array of properties, or a closure. Its queued records also carry the `connection`, `queue`, and `parallel` properties.

A Rust `ExportJob` returns its `ExportPlan` from the `plan` method, whose `input` and `output` methods return the source and destination. `CompositionJob::plan` returns a `CompositionPlan` with its `inputs` and `outputs`. `ParallelHlsJob::export` returns the ticket, whose `master` method names the versioned master playlist. The queue fake decrypts each job as a worker would, so the test application needs its encryption key.

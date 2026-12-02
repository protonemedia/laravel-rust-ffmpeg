# PHP and Rust playback fixtures

With FFmpeg and FFprobe 9 on your PATH, PHP 8.4 or later, Composer, Python 3.9 or later and Rust 1.99 or later, run the replay from the Rust package root. The PHP checkout must contain the commit in `parity/php/revision`.

```sh
git clone https://github.com/protonemedia/laravel-ffmpeg.git ../laravel-php-ffmpeg
git -C ../laravel-php-ffmpeg switch --detach "$(cat parity/php/revision)"
composer install --working-dir=../laravel-php-ffmpeg
python3 -m unittest discover -s parity
python3 parity/run.py ../laravel-php-ffmpeg
```

The runner applies the companion PHP change in a temporary checkout. It runs that package’s regression test, then exercises both packages through their public APIs. The PHP checkout you supply provides the Git objects and Composer dependencies. You can point to a separate installed vendor directory with `--vendor`.

| Fixture | What the replay checks |
| --- | --- |
| Framepress color bars | The six-second 1080p WebM has a moving marker. At 0, 3 and 5.999 seconds, both JPEGs must match the decoded pixels of an independently encoded reference frame. At 7 seconds both packages must report a duration error. |
| Portrait, anamorphic and silent clips | Resize to 32 pixels high. Expect widths of 24, 96 and 64 respectively, square pixels, identical decoded video and the original audio samples wherever the source contains audio. |
| Signed HLS | Each Laravel app signs its own entry URL. An authorized client follows the master and variant to a 16-byte binary segment. The fixture specifies status, returned byte span and method for each request. Responses must match the expected bytes and headers, including ranged HEAD and 416 responses. |

## Differences captured here

At the pinned PHP revision, seeking to 5.999 seconds fails during encoding. The companion patch keeps the final picture available during its display interval. The PHP regression also checks this with a sparse two-frame video. Once the PHP package includes the fix, advance the pinned revision and remove the patch and its application step.

The duration error is a PHP `MediaException` with phase `probing` and category `duration`, and a Rust `Error::Invalid`. Each adapter verifies the native error before recording the shared result. For a 416 response both stacks return an empty body and `Content-Range: bytes */16`. PHP omits `Content-Length` in the in-process response and Rust sends `0`. Signed URLs are followed verbatim within the app that issued them.

The Framepress demo is a separate application. Its two handler changes are included in [the Framepress patch](framepress/inject-media-service.patch). Apply it once from the original application root with `git apply /path/to/laravel-rust-ffmpeg/parity/framepress/inject-media-service.patch`.

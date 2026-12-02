"""Run both Laravel applications against the same media and signed playback requests."""

import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

HERE = Path(__file__).resolve().parent
PHP_REVISION = (HERE / "php/revision").read_text().strip()


def run(*args, **kwargs):
    subprocess.run(args, check=True, **kwargs)


def output(*args):
    return subprocess.check_output(args)


def media_output(*args):
    return output("ffmpeg", "-nostdin", "-v", "error", *args)


def fixtures(work, cases):
    inputs = work / "inputs"
    shutil.copytree(HERE / "fixtures", inputs)
    for case in cases["exports"]:
        audio = ["-f", "lavfi", "-i", "sine=frequency=660:duration=1"] if case["audio"] else []
        media_output("-f", "lavfi", "-i", f"testsrc2=size={case['size']}:rate=8:duration=1",
                     *audio, "-vf", f"setsar={case['sar']}", "-c:v", "ffv1", "-threads", "1",
                     "-c:a", "pcm_s16le", inputs / (case["id"] + ".mkv"))


def require_equal(label, actual, expected):
    if actual != expected:
        # Media frames can span megabytes. Keep diagnostics readable for those comparisons.
        if isinstance(actual, bytes) and isinstance(expected, bytes):
            raise ValueError(f"{label}: different content ({len(actual)} and {len(expected)} bytes)")
        raise ValueError(f"{label}: got {actual!r}, expected {expected!r}")


def check_http(cases, results, segment, language):
    ids = [row["id"] for row in cases]
    require_equal("unique request IDs", len(set(ids)), len(ids))
    require_equal(f"{language} request IDs", [row["id"] for row in results], ids)
    for case, row in zip(cases, results):
        status = case["status"]
        start, end = case.get("slice", [0, 0])
        bounds = None
        if status == 206:
            bounds = f"bytes {start}-{end - 1}/{len(segment)}"
        if status == 416:
            bounds = f"bytes */{len(segment)}"
        # Symfony omits Content-Length on an empty 416. Laravel Rust sends an explicit zero.
        length = None if language == "php" and status == 416 else str(end - start)
        body = segment[start:end] if case["method"] == "GET" else b""
        require_equal(f"{language} {case['id']}", row, {
            "id": case["id"], "status": status, "type": "video/mp4", "range": bounds,
            "length": length, "accept": "bytes", "body": list(body),
        })


def streams(path):
    data = output("ffprobe", "-v", "error", "-show_streams", "-of", "json", path)
    return json.loads(data)["streams"]


def pixels(path):
    return media_output("-i", path, "-map", "0:v:0", "-pix_fmt", "rgb24", "-f", "rawvideo", "-")


def pcm(path):
    return media_output("-i", path, "-map", "0:a:0", "-f", "s16le", "-")


def compare(work, cases):
    inputs = work / "inputs"
    source = inputs / "color-bars.webm"
    artifacts = {"http.json"}
    for case in cases["posters"]:
        name = case["id"] + (".error" if "error" in case else ".jpg")
        artifacts.add(name)
        if "error" in case:
            for language in ("rust", "php"):
                require_equal(f"{language} {name}", (work / language / name).read_text(), case["error"])
            continue
        # Independently encode the reference image. For the last interval, keep the last
        # decoded picture of the clip instead of seeking to the timestamp under test.
        reference = work / name
        final = case["frame"] == "last"
        media_output(*(["-sseof", "-1"] if final else []), "-i", source,
                     *([] if final else ["-ss", str(case["at"]), "-frames:v", "1"]),
                     "-map", "0:V:0", "-vf", "scale=w=-1:h=ih:reset_sar=1",
                     "-q:v", "3", "-update", "1", reference)
        expected = pixels(reference)
        for language in ("rust", "php"):
            path = work / language / name
            track, = streams(path)
            require_equal(f"{language} {name} format", [track["codec_name"], track["width"], track["height"]],
                          ["mjpeg", 1920, 1080])
            require_equal(f"{language} {name} pixels", pixels(path), expected)

    for case in cases["exports"]:
        name = case["id"] + ".mkv"
        artifacts.add(name)
        # Scale the source to the expected display dimensions and keep its native pixel format.
        # This gives an independent lossless reference even if both builders drop the same frame.
        reference = work / name
        media_output("-i", inputs / name, "-map", "0:v:0", "-vf",
                     f"scale={case['width']}:{case['height']},setsar=1", "-c:v", "ffv1", reference)
        expected_pixels = pixels(reference)
        for language in ("rust", "php"):
            path = work / language / name
            tracks = streams(path)
            expected = ["ffv1", "pcm_s16le"] if case["audio"] else ["ffv1"]
            require_equal(f"{language} {name} streams", [s["codec_name"] for s in tracks], expected)
            video = tracks[0]
            require_equal(f"{language} {name} size", [video["width"], video["height"], video["sample_aspect_ratio"]],
                          [case["width"], case["height"], "1:1"])
            actual = pixels(path)
            require_equal(f"{language} {name} decoded size", len(actual), 8 * case["width"] * case["height"] * 3)
            require_equal(f"{language} {name} video", actual, expected_pixels)
            if case["audio"]:
                require_equal(f"{language} {name} audio", pcm(path), pcm(inputs / name))

    for language in ("rust", "php"):
        directory = work / language
        require_equal(f"{language} artifacts", sorted(p.name for p in directory.iterdir()), sorted(artifacts))
        check_http(cases["requests"], json.loads((directory / "http.json").read_text()),
                   (inputs / "part.m4s").read_bytes(), language)


def replay(work, checkout, vendor):
    php = work / "checkout"
    run("git", "clone", "--quiet", "--local", "--no-checkout", checkout, php)
    run("git", "-C", php, "checkout", "--quiet", "--detach", PHP_REVISION)
    run("git", "-C", php, "apply", HERE / "php/final-frame.patch")
    shutil.copytree(vendor / "orchestra/testbench-core/laravel", work / "skeleton",
                    ignore=shutil.ignore_patterns("vendor"), symlinks=True)
    (work / "skeleton/vendor").symlink_to(vendor, target_is_directory=True)
    for language in ("rust", "php"):
        (work / language).mkdir()
    cases = json.loads((HERE / "fixtures/cases.json").read_text())
    fixtures(work, cases)
    env = {**os.environ, "PARITY_WORK": str(work), "PARITY_PHP": str(php), "PARITY_VENDOR": str(vendor)}
    run("cargo", "test", "--locked", "--test", "parity_replay", "--", "--ignored", cwd=HERE.parent, env=env)
    phpunit = ["php", vendor / "bin/phpunit", "--no-configuration", "--cache-directory", work / "phpunit-cache",
               "--bootstrap", HERE / "php/bootstrap.php"]
    run(*phpunit, "--filter", "test_a_seek_during_the_final_frame_returns_that_frame",
        php / "tests/ExportTest.php", cwd=work, env={**env, "FFMPEG_9_FFPROBE": shutil.which("ffprobe")})
    run(*phpunit, HERE / "php/ReplayTest.php", cwd=work, env=env)
    compare(work, cases)
    print(f"Matched {len(cases['posters'])} poster cases, {len(cases['exports'])} encodes and {len(cases['requests'])} signed requests.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("php_checkout", type=Path)
    parser.add_argument("--vendor", type=Path, help="directory with the PHP development dependencies")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="laravel-ffmpeg-parity-") as directory:
        replay(Path(directory), args.php_checkout.resolve(), (args.vendor or args.php_checkout / "vendor").resolve())

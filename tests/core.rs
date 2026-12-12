use laravel_ffmpeg::{Config, Error, Ffmpeg, Workspace};
use std::fs;
use std::time::{Duration, Instant};
use tempfile::tempdir;

#[test]
fn inputs_keep_options_scoped_and_inspection_is_side_effect_free() {
    let ff = Ffmpeg::default();
    let missing = ff
        .open("missing-file.mp4")
        .with_input_options(["-probesize", "32768"])
        .unwrap();
    let args = missing.inspect_input_args(3).unwrap();
    assert_eq!(
        &args[args.len() - 4..],
        ["-probesize", "32768", "-i", "[input:3]"]
    );
    assert!(missing.input_args().is_err());
    assert!(
        ff.open("x")
            .with_input_options(["-i", "other-file"])
            .is_err()
    );
    assert!(ff.open_url("file:///private/example").is_err());
    assert!(
        ff.open_url("https://media.example/secret.m3u8?version=1")
            .is_err()
    );
    assert!(
        ff.open_url("https://user:pass@media.example/m.mp4")
            .is_err()
    );
    assert!(ff.open_url("https://media.example/v.mp4#x").is_err());
    let remote = ff
        .open_url("https://media.example/v.mp4?token=hidden")
        .unwrap();
    assert!(!format!("{remote:?}").contains("hidden"));
    let args = remote.input_args().unwrap();
    assert!(
        args.windows(2)
            .any(|p| p == ["-protocol_whitelist", "https,tls,tcp"])
    );
    assert!(
        remote
            .inspect_input_args(0)
            .unwrap()
            .iter()
            .all(|v| !v.contains("hidden"))
    );
    assert!(
        ff.open_rtsp(
            "rtsp://user:pw@camera.local/video",
            "udp",
            Duration::from_secs(2)
        )
        .is_ok()
    );
    assert!(ff.live_source("rtsp://user:pw@camera.local/video").is_err());
    assert!(
        ff.open_rtsp("rtsp://camera.local/video", "udp", Duration::ZERO)
            .is_err()
    );
}

#[test]
fn workspace_replacement_is_atomic_and_validation_preserves_existing_files() {
    let root = tempdir().unwrap();
    let ff = Ffmpeg::new(Config {
        temporary_files_root: root.path().into(),
        ..Config::default()
    });
    let workspace = Workspace::new(&ff).unwrap();
    let dir = workspace.path().to_owned();
    let dest = root.path().join("public/output");
    let staged = dir.join("output");
    fs::write(&staged, "first").unwrap();
    workspace.publish(&staged, &dest).unwrap();
    fs::write(&staged, "").unwrap();
    assert!(workspace.publish(&staged, &dest).is_err());
    assert!(workspace.publish(&dest, &dest).is_err());
    assert_eq!(fs::read(&dest).unwrap(), b"first");
    fs::write(&staged, "second").unwrap();
    workspace.publish(&staged, &dest).unwrap();
    assert_eq!(fs::read(&dest).unwrap(), b"second");
    drop(workspace);
    assert!(!dir.exists());
}

#[test]
fn image_sequences_and_concat_work_with_real_files_including_spaces_and_quotes() {
    let root = tempdir().unwrap();
    let ff = Ffmpeg::default();
    let image = root.path().join("a 'frame' %03d.png");
    let args = [
        "-f",
        "lavfi",
        "-i",
        "color=size=48x32:rate=5",
        "-frames:v",
        "5",
        "-threads",
        "1",
        image.to_str().unwrap(),
    ]
    .map(String::from);
    ff.run(&args).unwrap();
    let seq = ff.open_sequence(&image, 3, "5/1", 2).unwrap();
    assert_eq!(seq.probe().unwrap().video().unwrap().width(), Some(48));
    let video = root.path().join("clip 'one'.mp4");
    seq.export().video("mpeg4").save(&video).unwrap();
    let clip = ff.open(&video);
    let joined = clip.concat(std::slice::from_ref(&clip)).unwrap();
    let output = root.path().join("joined.mp4");
    joined.export().video("copy").save(&output).unwrap();
    assert!((ff.open(output).probe().unwrap().duration().unwrap() - 1.2).abs() < 0.1);
    assert!(ff.open_sequence(&image, 3, "5", 4).is_err());
    assert!(ff.open_sequence(&image, 1, "0/1", 1).is_err());
    assert!(
        ff.open_sequence(root.path().join("*.png"), 1, "5", 1)
            .is_err()
    );
}

#[cfg(unix)]
mod process {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    fn executable(dir: &Path, name: &str, body: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    #[test]
    fn version_checks_and_mismatches_are_shared_by_both_tools() {
        let root = tempdir().unwrap();
        let config = Config {
            ffmpeg: executable(
                root.path(),
                "ffmpeg",
                "echo 'ffmpeg version n9.1-1 custom build'",
            ),
            ffprobe: executable(
                root.path(),
                "ffprobe",
                "echo 'ffprobe version 9.0.2 custom build'",
            ),
            ..Config::default()
        };
        let ff = Ffmpeg::new(config.clone());
        assert!(matches!(ff.run_probe(&[]), Err(Error::Version(_))));
        executable(
            root.path(),
            "ffprobe",
            "echo 'ffprobe version 9.1-2 custom build'",
        );
        assert!(Ffmpeg::new(config).versions().is_ok());
    }

    #[test]
    fn timeout_and_cancellation_stop_a_process_and_its_descendants() {
        let root = tempdir().unwrap();
        let config = Config {
            ffmpeg: executable(root.path(), "encoder", "sleep 10 & wait"),
            verify_version: false,
            timeout: Some(Duration::from_secs(5)),
            idle_timeout: Some(Duration::from_millis(100)),
            ..Config::default()
        };
        let start = Instant::now();
        assert!(matches!(
            Ffmpeg::new(config.clone()).run(&[]),
            Err(Error::Timeout("idle"))
        ));
        let ff = Ffmpeg::new(config.clone()).cancel_when(|| true);
        assert!(matches!(ff.run(&[]), Err(Error::Cancelled)));
        assert!(matches!(
            Ffmpeg::new(config).run_monitored(&[], || Err(Error::Cancelled)),
            Err(Error::Cancelled)
        ));
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn byte_limits_diagnostics_and_progress_are_independent() {
        let root = tempdir().unwrap();
        let config = Config {
            ffmpeg: executable(
                root.path(),
                "encoder",
                "printf 'abc'; printf 'frame=8\\nout_time_us=1250000\\nspeed=2x\\nprogress=end\\n' >&2",
            ),
            verify_version: false,
            max_output_bytes: 3,
            ..Config::default()
        };
        let seen = Arc::new(Mutex::new(Vec::new()));
        let collector = seen.clone();
        let ff = Ffmpeg::new(config.clone())
            .on_progress(move |p| collector.lock().unwrap().push(p.clone()));
        assert_eq!(ff.run(&[]).unwrap().stdout, b"abc");
        let p = seen.lock().unwrap().last().unwrap().clone();
        assert_eq!(p.time, Duration::from_millis(1250));
        assert_eq!(p.frame, Some(8));
        assert!(p.finished);
        assert!(matches!(
            Ffmpeg::new(Config {
                max_output_bytes: 2,
                ..config.clone()
            })
            .run(&[]),
            Err(Error::OutputLimit(2))
        ));
        executable(
            root.path(),
            "encoder",
            "echo 'https://example.com/v?token=sensitive and sensitive' >&2; exit 3",
        );
        let redacted = Ffmpeg::new(Config {
            redact_credentials: true,
            ..config
        })
        .run(&["https://example.com/v?token=sensitive".into()])
        .unwrap_err()
        .to_string();
        assert!(!redacted.contains("sensitive"), "{redacted}");
    }
}

#[test]
fn process_reports_are_scoped_to_the_recorded_operation() {
    let ff = Ffmpeg::default();
    let (result, runs) = ff.record(|ff| ff.ffmpeg_info(&["-version".into()]));
    assert!(result.is_ok());
    assert!(runs.iter().all(|r| r.exit_code == Some(0)));
    assert_eq!(runs.last().unwrap().command.last().unwrap(), "-version");
    let (_, none) = ff.record(|_| Ok(()));
    assert!(none.is_empty());
}

#[test]
fn jpeg_sequence_checks_geometry_before_encoding() {
    let dir = tempdir().unwrap();
    let ff = Ffmpeg::default();
    let make = |n, size: &str| {
        let target = dir.path().join(format!("frame{n}.jpg"));
        ff.run(
            &[
                "-f",
                "lavfi",
                "-i",
                &format!("color=size={size}"),
                "-frames:v",
                "1",
                "-threads",
                "1",
                target.to_str().unwrap(),
            ]
            .map(String::from),
        )
        .unwrap();
    };
    make(1, "32x16");
    make(2, "16x32");
    let pattern = dir.path().join("frame%d.jpg");
    assert!(ff.open_sequence(&pattern, 1, "1", 1).is_ok());
    assert!(ff.open_sequence(&pattern, 2, "1", 1).is_err());
    fs::write(dir.path().join("frame2.jpg"), b"invalid").unwrap();
    assert!(ff.open_sequence(&pattern, 2, "1", 1).is_err());
}

#[test]
fn idle_monitoring_and_large_scoped_filters_work_without_progress_callbacks() {
    let dir = tempdir().unwrap();
    let ff = Ffmpeg::new(Config {
        idle_timeout: Some(Duration::from_secs(3)),
        temporary_files_root: dir.path().to_owned(),
        ..Config::default()
    });
    // A long but valid filter chain. Spaces are FFmpeg filtergraph whitespace.
    let expression = format!("{}volume=0.5", " ".repeat(200_000));
    let args = [
        "-f",
        "lavfi",
        "-i",
        "sine=duration=0.1",
        "-filter:a:0",
        &expression,
        "-f",
        "null",
        "-",
    ]
    .map(String::from);
    let output = ff.run(&args).unwrap();
    assert!(output.stderr.contains("progress=end"));
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn camera_timeout_also_bounds_the_encoder_when_the_camera_keeps_sending_data() {
    let ff = Ffmpeg::new(Config {
        timeout: Some(Duration::from_secs(30)),
        ..Config::default()
    });
    let camera = ff
        .open_rtsp("rtsp://camera.local/live", "tcp", Duration::from_secs(3))
        .unwrap();
    assert_eq!(camera.engine.config.timeout, Some(Duration::from_secs(3)));
    let ff = Ffmpeg::new(Config {
        timeout: Some(Duration::from_secs(1)),
        ..Config::default()
    });
    let camera = ff
        .open_rtsp("rtsp://camera.local/live", "tcp", Duration::from_secs(3))
        .unwrap();
    assert_eq!(camera.engine.config.timeout, Some(Duration::from_secs(1)));
}

#[test]
fn standalone_probe_options_survive_valueless_input_switches() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("input");
    fs::write(&path, "fixture").unwrap();
    let ff = Ffmpeg::new(Config {
        restrict_options: false,
        ..Config::default()
    });
    let media = ff
        .open(path)
        .with_input_options(["-re", "-probesize", "32768", "-ignore_loop", "1"])
        .unwrap();
    let args = media.probe_args().unwrap();
    assert!(args.windows(2).any(|p| p == ["-probesize", "32768"]));
    assert!(!args.iter().any(|a| a == "-re" || a == "-ignore_loop"));
    for input in [
        "http:media.example/test",
        "http:///media.example/test",
        "https://@media.example/test",
    ] {
        assert!(ff.open_url(input).is_err());
    }
}

#[test]
fn hardware_decoding_adds_validated_input_options() {
    use laravel_ffmpeg::HardwareDecoding;
    let ff = Ffmpeg::default();
    let media = ff
        .open("missing-file.mp4")
        .hardware_decoding(HardwareDecoding::new("vaapi"))
        .unwrap()
        .hardware_decoding(
            HardwareDecoding::new("cuda")
                .device("0")
                .output_format("cuda"),
        )
        .unwrap();
    let args = media.inspect_input_args(0).unwrap();
    assert_eq!(
        &args[args.len() - 8..],
        [
            "-hwaccel",
            "cuda",
            "-hwaccel_device",
            "0",
            "-hwaccel_output_format",
            "cuda",
            "-i",
            "[input:0]"
        ]
    );
    assert_eq!(args.iter().filter(|a| *a == "-hwaccel").count(), 1);
    assert!(
        ff.open("x")
            .hardware_decoding(HardwareDecoding::new("bogus"))
            .is_err()
    );
    assert!(
        ff.open("x")
            .hardware_decoding(HardwareDecoding::new("cuda").device("0;rm"))
            .is_err()
    );
}

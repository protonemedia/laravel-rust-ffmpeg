use laravel_rust_ffmpeg::{Error, Ffmpeg, Progress, ProgressPhase, Result};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

fn fixture(root: &Path) -> Result<std::path::PathBuf> {
    let path = root.join("input.mp4");
    let mut args = [
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=128x72:rate=25",
        "-t",
        "2",
        "-c:v",
        "libx264",
    ]
    .map(String::from)
    .to_vec();
    args.push(path.to_str().unwrap().into());
    Ffmpeg::default().run(&args)?;
    Ok(path)
}

#[test]
fn two_pass_reports_phases_clipped_estimates_and_monotonic_media_time() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let input = fixture(dir.path())?;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let events = seen.clone();
    let ff = Ffmpeg::default().on_progress(move |event| events.lock().unwrap().push(event.clone()));
    let output = dir.path().join("clip.mp4");
    ff.open(input)
        .export()
        .video("libx264")
        .video_bitrate("180k")
        .without_audio()
        .clip(0.5, Some(0.8))
        .two_pass()
        .save(&output)?;
    let records = seen.lock().unwrap();
    let mut phases = records.iter().map(|p| p.phase).collect::<Vec<_>>();
    phases.dedup();
    assert_eq!(
        phases,
        [
            ProgressPhase::Staging,
            ProgressPhase::Probing,
            ProgressPhase::Encoding,
            ProgressPhase::Validation,
            ProgressPhase::Publication
        ]
    );
    for pass in 1..=2 {
        let runs: Vec<_> = records
            .iter()
            .filter(|p| p.is_encoding() && p.pass == pass)
            .collect();
        assert!(runs.len() >= 2, "{runs:?}");
        assert!(runs.iter().all(|p| p.total_passes == 2));
        assert!(runs[0].elapsed_seconds.is_none() && !runs[0].finished);
        assert!(runs.windows(2).all(|s| s[1].time >= s[0].time));
        let end = runs.last().unwrap();
        let elapsed = end.elapsed_seconds.unwrap();
        assert!(elapsed > 0.);
        let expected = (100. * elapsed / 0.8).min(100.);
        assert!((end.percentage.unwrap() - expected).abs() < 0.01);
        assert!(end.finished);
        if let Some(rate) = end.speed {
            assert!(
                (end.remaining_seconds.unwrap() - (0.8 - elapsed).max(0.) / rate).abs() < 0.001
            );
        }
    }
    assert!(output.is_file());
    Ok(())
}

#[test]
fn first_pass_callback_can_cancel_before_pass_two_and_publication() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let input = fixture(dir.path())?;
    let output = dir.path().join("existing.mp4");
    std::fs::write(&output, "previous")?;
    let stop = Arc::new(AtomicBool::new(false));
    let requested = stop.clone();
    let seen = Arc::new(Mutex::new(Vec::<Progress>::new()));
    let events = seen.clone();
    let ff = Ffmpeg::default()
        .cancel_when(move || stop.load(Ordering::SeqCst))
        .on_progress(move |event| {
            events.lock().unwrap().push(event.clone());
            if event.is_encoding() && event.pass == 1 && event.finished {
                requested.store(true, Ordering::SeqCst);
            }
        });
    let outcome = ff
        .open(input)
        .export()
        .video("libx264")
        .video_bitrate("180k")
        .without_audio()
        .two_pass()
        .save(&output);
    assert!(matches!(outcome, Err(Error::Cancelled)));
    let events = seen.lock().unwrap();
    assert!(
        !events
            .iter()
            .any(|e| e.pass == 2 || e.phase == ProgressPhase::Publication)
    );
    assert_eq!(std::fs::read(&output)?, b"previous");
    Ok(())
}

#[test]
fn duration_probes_only_run_for_local_inputs_with_an_observer() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let input = fixture(dir.path())?.canonicalize()?;
    for (engine, expected) in [
        (Ffmpeg::default(), 0),
        (Ffmpeg::default().on_progress(|_| ()), 1),
    ] {
        let (result, processes) = engine.record(|ff| {
            ff.open(&input)
                .export()
                .without_audio()
                .save(dir.path().join(format!("observed-{expected}.mp4")))
        });
        result?;
        let source_probes = processes
            .iter()
            .filter(|p| {
                p.command.iter().any(|v| v == "-show_format")
                    && p.command.iter().any(|v| Path::new(v) == input)
            })
            .count();
        assert_eq!(source_probes, expected);
    }
    Ok(())
}

#[test]
fn adaptive_hls_reports_each_variant_and_encoding_pass() -> Result<()> {
    use laravel_rust_ffmpeg::streaming::HlsVariant;

    let dir = tempfile::tempdir()?;
    let input = fixture(dir.path())?;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let events = seen.clone();
    Ffmpeg::default()
        .on_progress(move |p| events.lock().unwrap().push(p.clone()))
        .open(&input)
        .hls(0.5)
        .clip(0.2, 1.0)
        .variant(HlsVariant::new("low", 100_000).resize(64, 36))
        .variant(HlsVariant::new("high", 200_000))
        .two_pass()
        .save(dir.path().join("master.m3u8"))?;
    let records = seen.lock().unwrap();
    let ends = records.iter().filter(|p| p.finished).collect::<Vec<_>>();
    assert_eq!(ends.len(), 4);
    for (i, end) in ends.iter().enumerate() {
        assert_eq!(
            (end.phase, end.pass, end.total_passes),
            (ProgressPhase::Encoding, i + 1, 4)
        );
        let expected = (end.elapsed_seconds.unwrap() * 100.).min(100.);
        assert!((end.percentage.unwrap() - expected).abs() < 0.01);
    }
    assert_eq!(records.last().unwrap().phase, ProgressPhase::Publication);
    Ok(())
}

#[cfg(unix)]
mod records {
    use super::*;
    use laravel_rust_ffmpeg::Config;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    fn script(dir: &Path, lines: &str) -> Result<Ffmpeg> {
        let file = dir.join("encoder");
        std::fs::write(&file, format!("#!/bin/sh\n{lines}\n"))?;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o700))?;
        Ok(Ffmpeg::new(Config {
            ffmpeg: file,
            verify_version: false,
            ..Default::default()
        }))
    }

    #[test]
    fn observed_rtsp_export_does_not_open_the_camera_to_estimate_duration() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let probe = dir.path().join("probe");
        std::fs::write(
            &probe,
            r#"#!/bin/sh
for arg do
    case "$arg" in -show_format) exit 99;; esac
done
echo '{"streams":[{"index":0,"codec_type":"video"}]}'
"#,
        )?;
        std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o700))?;
        let cancelled = Arc::new(AtomicBool::new(false));
        let stop = cancelled.clone();
        let engine = Ffmpeg::new(Config {
            ffprobe: probe,
            verify_version: false,
            ..Config::default()
        })
        .cancel_when(move || stop.load(Ordering::SeqCst))
        .on_progress(move |p| {
            if p.is_encoding() {
                cancelled.store(true, Ordering::SeqCst);
            }
        });
        let (outcome, processes) = engine.record(|ff| {
            ff.open_rtsp(
                "rtsp://camera.invalid/sample",
                "tcp",
                Duration::from_secs(5),
            )?
            .export()
            .map_video(0, 0, false)
            .save(dir.path().join("camera.mp4"))
        });
        assert!(matches!(outcome, Err(Error::Cancelled)), "{outcome:?}");
        assert_eq!(processes.len(), 1);
        assert!(
            processes[0]
                .command
                .iter()
                .any(|arg| arg == "-select_streams")
        );
        Ok(())
    }

    #[test]
    fn unknown_duration_regressing_times_and_invalid_numbers() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let ff = script(
            dir.path(),
            r#"printf 'out_time_us=2000000\nspeed=NaNx\nfps=nan\nprogress=continue\n' >&2
sleep 0.14
printf 'out_time_us=1000000\nspeed=2x\nprogress=continue\n' >&2
sleep 0.14
printf 'out_time_us=N/A\nspeed=0x\nprogress=end' >&2"#,
        )?;
        let seen = Arc::new(Mutex::new(Vec::<Progress>::new()));
        let events = seen.clone();
        ff.on_progress(move |p| events.lock().unwrap().push(p.clone()))
            .run(&[])?;
        let events = seen.lock().unwrap();
        let reports = &events[1..];
        assert_eq!(reports.len(), 3);
        assert_eq!(reports[0].elapsed_seconds, Some(2.));
        assert!(reports[0].fps.is_none() && reports[0].speed.is_none());
        assert_eq!(reports[1].elapsed_seconds, Some(2.));
        assert_eq!(reports[1].speed, Some(2.));
        assert!(
            reports[2].finished
                && reports[2].speed.is_none()
                && reports[2].elapsed_seconds.is_none()
        );
        assert!(reports.iter().all(|p| p.time == Duration::from_secs(2)
            && p.percentage.is_none()
            && p.remaining_seconds.is_none()));
        Ok(())
    }

    #[test]
    fn rejects_oversized_progress_values_and_unknown_end_markers() -> Result<()> {
        let dir = tempfile::tempdir()?;
        for bad in [
            "printf 'progress=maybe\\n' >&2",
            "printf 'speed=%09000d\\nprogress=end\\n' 0 >&2",
        ] {
            let ff = script(dir.path(), bad)?.on_progress(|_| ());
            assert!(matches!(
                ff.run(&[]),
                Err(Error::Progress {
                    phase: ProgressPhase::Encoding,
                    ..
                })
            ));
        }
        Ok(())
    }
}

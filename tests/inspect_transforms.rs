use laravel_rust_ffmpeg::transforms::{Fit, FrameSampling, TransformInspection};
use laravel_rust_ffmpeg::{Config, Error, Ffmpeg, ProcessSummary, Progress, ProgressPhase, Result};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn value<'a>(args: &'a [String], option: &str) -> &'a str {
    &args[args.iter().position(|v| v == option).unwrap() + 1]
}

#[test]
fn inspection_of_every_builder_needs_no_files_binaries_or_callbacks() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let ff = Ffmpeg::new(Config {
        temporary_files_root: dir.path().join("no staging directory"),
        ffmpeg: dir.path().join("no executable"),
        ffprobe: dir.path().join("no probe"),
        ..Config::default()
    })
    .on_progress(|_| panic!("inspection reported progress"))
    .on_process(|_| panic!("inspection executed a process"));
    let source = ff.open(dir.path().join("missing private primary"));
    let added = ff.open(dir.path().join("missing private music"));
    let url = ff.open_url("https://example.invalid/video.mp4?token=private-value")?;
    let frame = url.frame(0.25).inspect_for("output.png")?;
    assert_eq!(value(&frame.passes[0].args, "-c:v"), "png");
    assert_eq!(value(&frame.passes[0].args, "-i"), "[input:0]");
    assert!(!format!("{frame:?}").contains("private-value"));

    let frames = source
        .frames(FrameSampling::Count(5))
        .clip(1.0, Some(2.0))
        .inspect()?;
    let a = &frames.passes[0].args;
    assert!(value(a, "-vf").contains("fps=fps=5/[duration]:start_time=1"));
    assert_eq!(value(a, "-frames:v"), "5");
    assert_eq!(value(a, "-ss"), "1");
    let board = source
        .storyboard(0.5)
        .grid(2, 1)
        .clip(1.0, Some(2.0))
        .vtt("cues.vtt")
        .sheet_url(|_, _| panic!("inspection invoked sheet_url"))
        .inspect()?;
    let a = &board.passes[0].args;
    assert!(
        value(a, "-vf")
            .contains("trim=start=1:duration=2,setpts=PTS-STARTPTS,fps=fps=1/0.5:start_time=0")
    );
    assert_eq!(value(a, "-frames:v"), "[sheets]");
    let gif = source.gif(32, 12.0).loops(2).inspect()?;
    assert_eq!(gif.passes.len(), 3);
    assert_eq!(value(&gif.passes[2].args, "-loop"), "2");
    let still = source.still(2.0, 24).inspect()?;
    assert_eq!(value(&still.passes[0].args, "-framerate"), "24");
    let speed = source
        .speed(4.0)
        .map_audio(1)
        .map_video(0)
        .two_pass("250k")
        .inspect()?;
    assert_eq!(
        value(&speed.passes[1].args, "-af"),
        "asetpts=PTS-STARTPTS+STARTPTS/4,atempo=2,atempo=2"
    );
    assert_eq!(value(&speed.passes[0].args, "-passlogfile"), "[passlog]");
    let mix = source
        .background_music(&added)
        .at(0.25)
        .original_volume(0.5)
        .added_volume(0.25)
        .volume(0.75)
        .audio_filter("anull")
        .inspect_for("mixed.wav")?;
    assert_eq!(value(&mix.passes[0].args, "-i"), "[input:1]");
    let graph = value(&mix.passes[1].args, "-filter_complex");
    assert!(graph.contains("volume=0.25,adelay=12000S:all=1"));
    assert!(graph.ends_with("[mix]volume=0.75,anull[out]"));
    assert_eq!(value(&mix.passes[1].args, "-t"), "[source-duration]");
    let concat = source
        .concat_transcoded(std::slice::from_ref(&added))
        .conform_video(32, 32, 12, Fit::Cover)
        .conform_audio(16000, 1, Some(0))
        .inspect()?;
    assert!(
        value(&concat.passes[0].args, "-filter_complex")
            .contains("[1:a:0]pan=mono|c0=c0,aresample=16000")
    );
    let wave = source
        .waveform(32, 16)
        .audio_filter("anull")
        .clip(1.0, Some(2.0))
        .video_filter("hflip")
        .inspect()?;
    assert!(value(&wave.passes[0].args, "-filter_complex").contains(
        "anull,atrim=start=1:duration=2,asetpts=PTS-STARTPTS,showwavespic=s=32x16:colors=blue,hflip"
    ));
    let peaks = source
        .waveform_peaks(256)
        .mono(true)
        .clip(0.1, None)
        .inspect()?;
    assert_eq!(value(&peaks.passes[0].args, "-ar"), "[sample-rate]");
    assert!(value(&peaks.passes[0].args, "-af").contains("[channel-weights]"));
    let loudness = source
        .normalize_loudness()
        .clip(0.2, Some(1.0))
        .audio_filter("volume=0.5")
        .inspect()?;
    assert_eq!(
        loudness.passes.iter().map(|p| p.phase).collect::<Vec<_>>(),
        [
            ProgressPhase::Analysis,
            ProgressPhase::Analysis,
            ProgressPhase::Encoding
        ]
    );
    assert!(
        value(&loudness.passes[0].args, "-af")
            .starts_with("atrim=start=0.2:duration=1,asetpts=PTS-STARTPTS,volume=0.5,aresample=")
    );
    assert!(value(&loudness.passes[2].args, "-af").contains("measured_I=[measured_I]"));
    for plan in [
        frames, board, gif, still, speed, mix, concat, wave, loudness,
    ] {
        assert_eq!(
            plan.passes.last().unwrap().args.last().unwrap(),
            "[output:0]"
        );
        assert!(!format!("{plan:?}").contains("missing private"));
    }
    assert_eq!(dir.path().read_dir()?.count(), 0);
    Ok(())
}

#[test]
fn invalid_static_settings_fail_during_inspection() -> Result<()> {
    let ff = Ffmpeg::default();
    let media = ff.open("missing");
    assert!(media.frame(-1.0).inspect().is_err());
    assert!(media.frame(0.0).inspect_for("out.mp4").is_err());
    assert!(media.frames(FrameSampling::Every(0.0)).inspect().is_err());
    assert!(
        media
            .frames(FrameSampling::Count(1))
            .inspect_for("unnumbered.jpg")
            .is_err()
    );
    assert!(media.storyboard(0.0001).inspect().is_err());
    assert!(media.storyboard(1.0).vtt("cues.txt").inspect().is_err());
    assert!(media.gif(0, 12.0).inspect().is_err());
    assert!(media.speed(0.0).inspect().is_err());
    assert!(
        media
            .speed(1.0)
            .map_audio(0)
            .without_video()
            .inspect()
            .is_err()
    );
    assert!(
        media
            .speed(1.0)
            .without_video()
            .two_pass("200k")
            .inspect()
            .is_err()
    );
    assert!(media.still(1.0, 0).inspect().is_err());
    assert!(
        media
            .mix_audio(&media)
            .added_volume(f64::NAN)
            .inspect()
            .is_err()
    );
    assert!(media.concat_transcoded(&[]).inspect().is_err());
    assert!(
        media
            .waveform(1, 1)
            .colors(["red|broken"])
            .inspect()
            .is_err()
    );
    assert!(media.waveform_peaks(0).inspect().is_err());
    assert!(media.normalize_loudness().sample_rate(1).inspect().is_err());
    let camera = ff.open_rtsp(
        "rtsp://camera.invalid/capture",
        "tcp",
        Duration::from_secs(2),
    )?;
    assert!(camera.frame(1.0).inspect().is_err());
    assert_eq!(
        value(
            &camera.frame(0.0).inspect()?.passes[0].args,
            "-rtsp_transport"
        ),
        "tcp"
    );
    Ok(())
}

fn make_fixture(ff: &Ffmpeg, dir: &Path) -> Result<PathBuf> {
    let file = dir.join("source.mkv");
    let mut args = Vec::from(
        [
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=64x48:r=12:d=1.5",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=450:sample_rate=48000:duration=1.5",
            "-c:v",
            "ffv1",
            "-c:a",
            "pcm_s16le",
        ]
        .map(String::from),
    );
    args.push(file.to_str().unwrap().into());
    ff.run(&args)?;
    Ok(file)
}

// Compare each argument after the common engine prefix. File placeholders must bind
// to the same actual path everywhere they appear, including across spool passes.
fn assert_commands(plan: &TransformInspection, log: &[ProcessSummary], inputs: &[&Path]) {
    let runs = log
        .iter()
        .filter(|s| s.command.iter().any(|a| a == "-xerror"))
        .collect::<Vec<_>>();
    assert_eq!(plan.passes.len(), runs.len());
    let mut files: BTreeMap<String, String> = inputs
        .iter()
        .enumerate()
        .map(|(i, f)| {
            (
                format!("[input:{i}]"),
                f.canonicalize().unwrap().to_str().unwrap().to_owned(),
            )
        })
        .collect();
    for (pass, run) in plan.passes.iter().zip(runs) {
        let start = run
            .command
            .iter()
            .position(|arg| arg == &pass.args[0])
            .unwrap();
        let actual = &run.command[start..];
        assert_eq!(actual.len(), pass.args.len(), "{actual:?}");
        for (want, got) in pass.args.iter().zip(actual) {
            if matches!(
                want.as_str(),
                "[input:0]"
                    | "[input:1]"
                    | "[output:0]"
                    | "[decoded-pcm]"
                    | "[palette]"
                    | "[gif-frames]"
                    | "[prepared-audio]"
                    | "[loop-audio]"
                    | "[passlog]"
            ) {
                assert_eq!(
                    files.entry(want.clone()).or_insert_with(|| got.clone()),
                    got
                );
            } else {
                assert_eq!(want, got);
            }
        }
    }
}

#[test]
fn analyzed_sequences_mixes_and_pcm_match_executed_arguments() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let ff = Ffmpeg::default();
    let input = make_fixture(&ff, dir.path())?;
    for board in [false, true] {
        let dest = dir.path().join("pictures-%02d.jpg");
        let (plan, log) = ff.record(|ff| {
            let m = ff.open(&input);
            if board {
                let b = m
                    .storyboard(0.25)
                    .clip(0.25, Some(0.75))
                    .grid(2, 1)
                    .quality(4);
                let p = b.analyze_for(&dest)?;
                b.save(&dest)?;
                Ok(p)
            } else {
                let b = m
                    .frames(FrameSampling::Count(3))
                    .clip(0.25, Some(0.75))
                    .quality(4);
                let p = b.analyze_for(&dest)?;
                b.save(&dest)?;
                Ok(p)
            }
        });
        assert_commands(&plan?, &log, &[&input]);
    }
    let dest = dir.path().join("mix.wav");
    let (plan, log) = ff.record(|ff| {
        let m = ff.open(&input);
        let b = m
            .background_music(&m)
            .at(2.0)
            .original_volume(0.5)
            .volume(0.25)
            .audio_filter("anull")
            .audio_codec("pcm_s16le");
        let p = b.analyze_for(&dest)?;
        assert!(value(&p.passes[1].args, "-filter_complex").contains("adelay=72000S"));
        b.save(&dest)?;
        Ok(p)
    });
    assert_commands(&plan?, &log, &[&input, &input]);
    let (plan, log) = ff.record(|ff| {
        let m = ff.open(&input);
        let b = m.waveform_peaks(256).mono(true).clip(0.1, Some(0.2));
        let p = b.analyze_for("unused.json")?;
        b.get()?;
        Ok(p)
    });
    assert_commands(&plan?, &log, &[&input]);
    let (plan, log) = ff.record(|ff| {
        let m = ff.open(&input);
        let b = m.gif(32, 8.0).clip(0.25, Some(0.5));
        let p = b.inspect()?;
        b.save(dir.path().join("out.gif"))?;
        Ok(p)
    });
    assert_commands(&plan?, &log, &[&input]);
    Ok(())
}

fn assert_progress(events: &[Progress], phases: &[ProgressPhase]) {
    let pass_events = events.iter().filter(|p| p.finished).collect::<Vec<_>>();
    assert_eq!(pass_events.len(), phases.len());
    for (i, p) in pass_events.into_iter().enumerate() {
        assert_eq!(
            (p.phase, p.pass, p.total_passes),
            (phases[i], i + 1, phases.len())
        );
    }
    let stages = events.iter().map(|e| e.phase).collect::<Vec<_>>();
    assert_eq!(stages[0], ProgressPhase::Staging);
    assert!(stages.contains(&ProgressPhase::Probing));
    assert!(stages.contains(&ProgressPhase::Validation));
    assert_eq!(stages.last(), Some(&ProgressPhase::Publication));
}

#[test]
fn loudness_speed_and_concat_report_each_pass_and_publish_after_validation() -> Result<()> {
    use ProgressPhase::{Analysis, Encoding};
    let dir = tempfile::tempdir()?;
    let input = make_fixture(&Ffmpeg::default(), dir.path())?;
    let events = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&events);
    let ff = Ffmpeg::default().on_progress(move |p| log.lock().unwrap().push(p.clone()));
    let m = ff.open(&input);
    let (result, record) = ff.record(|ff| {
        let media = ff.open(&input);
        let b = media
            .normalize_loudness()
            .clip(0.25, Some(1.0))
            .audio_codec("pcm_s16le");
        let p = b.inspect()?;
        Ok((p, b.save(dir.path().join("normalized.wav"))?))
    });
    let (mut plan, result) = result?;
    let stats = result.measurement;
    let final_args = &mut plan.passes[2].args;
    let norm = final_args
        .iter_mut()
        .find(|arg| arg.starts_with("loudnorm="))
        .unwrap();
    for (name, num) in [
        ("[measured_I]", stats.input_integrated),
        ("[measured_TP]", stats.input_true_peak),
        ("[measured_LRA]", stats.input_range),
        ("[measured_thresh]", stats.input_threshold),
        ("[offset]", stats.target_offset),
    ] {
        *norm = norm.replace(name, &num.unwrap().to_string());
    }
    assert_commands(&plan, &record, &[&input]);
    assert_progress(&events.lock().unwrap(), &[Analysis, Analysis, Encoding]);
    events.lock().unwrap().clear();

    let speed = m.speed(2.0).two_pass("200k").audio_codec("aac");
    let p = speed.analyze_for("out.mp4")?;
    events.lock().unwrap().clear();
    let (result, record) = ff.record(|ff| {
        ff.open(&input)
            .speed(2.0)
            .two_pass("200k")
            .audio_codec("aac")
            .save(dir.path().join("out.mp4"))
    });
    result?;
    assert_commands(&p, &record, &[&input]);
    assert_progress(&events.lock().unwrap(), &[Encoding, Encoding]);
    assert!(
        events
            .lock()
            .unwrap()
            .iter()
            .any(|e| e.percentage.is_some())
    );
    events.lock().unwrap().clear();

    let following = [m.clone()];
    let b = m
        .concat_transcoded(&following)
        .conform_video(64, 48, 12, Fit::Contain)
        .without_audio()
        .two_pass("200k");
    b.save(dir.path().join("concat.mp4"))?;
    assert_progress(&events.lock().unwrap(), &[Encoding, Encoding]);
    Ok(())
}

#[test]
fn cancellation_at_publication_preserves_destination() -> Result<()> {
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = tempfile::tempdir()?;
    let input = make_fixture(&Ffmpeg::default(), dir.path())?;
    let cancelled = Arc::new(AtomicBool::new(false));
    let flag = cancelled.clone();
    let ff = Ffmpeg::default()
        .on_progress(move |p| {
            if p.phase == ProgressPhase::Publication {
                flag.store(true, Ordering::SeqCst);
            }
        })
        .cancel_when(move || cancelled.load(Ordering::SeqCst));
    let dest = dir.path().join("frame.png");
    fs::write(&dest, b"existing")?;
    assert!(matches!(
        ff.open(input).frame(0.0).save(&dest),
        Err(Error::Cancelled)
    ));
    assert_eq!(fs::read(dest)?, b"existing");
    Ok(())
}

#[cfg(unix)]
#[test]
fn live_sources_are_opened_only_by_the_transform_pass() -> Result<()> {
    // Both configured executables only exit. Their recorded argv distinguishes an
    // unexpected source probe from the intended encode without opening a network connection.
    let dir = tempfile::tempdir()?;
    let ff = Ffmpeg::new(Config {
        ffmpeg: "/usr/bin/false".into(),
        ffprobe: "/usr/bin/false".into(),
        verify_version: false,
        temporary_files_root: dir.path().into(),
        ..Config::default()
    })
    .on_progress(|_| ());
    for operation in ["frames", "frame", "gif", "loudness"] {
        let (result, log) = ff.record(|ff| {
            let m = ff.live_source("https://example.invalid/test.mkv")?;
            match operation {
                "frames" => m
                    .frames(FrameSampling::Every(0.5))
                    .save(dir.path().join("out-%d.png"))?,
                "frame" => m.frame(0.25).save(dir.path().join("one.png"))?,
                "gif" => m
                    .gif(32, 12.0)
                    .clip(0.1, Some(0.25))
                    .save(dir.path().join("out.gif"))?,
                _ => {
                    m.normalize_loudness()
                        .save(dir.path().join("out.wav"))?
                        .export
                }
            };
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(log.len(), 1, "{operation}");
        assert!(
            log[0].command.iter().any(|arg| arg == "-xerror"),
            "{operation}"
        );
    }
    Ok(())
}

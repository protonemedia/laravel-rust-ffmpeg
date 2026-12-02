use laravel_ffmpeg::transforms::{Fit, FrameSampling};
use laravel_ffmpeg::{Ffmpeg, Media, Result};
use std::fs;
use std::path::Path;

fn fixture(dir: &Path) -> Result<Media> {
    let ff = Ffmpeg::default();
    let dest = dir.join("video.mkv");
    let args = [
        "-f",
        "lavfi",
        "-i",
        "testsrc2=s=64x48:r=12:d=1.5",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=450:sample_rate=48000:duration=1.5",
        "-map",
        "0:v",
        "-map",
        "1:a",
        "-c:v",
        "ffv1",
        "-c:a",
        "pcm_s16le",
        dest.to_str().unwrap(),
    ]
    .map(str::to_string);
    ff.run(&args)?;
    Ok(ff.open(dest))
}

#[test]
fn jpeg_quality_applies_to_downloads_and_saved_posters() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let video = fixture(dir.path())?;
    let high = video.frame(0.0).quality(2).get()?;
    let compact = video.frame(0.0).quality(28).get()?;
    assert!(high.starts_with(&[0xff, 0xd8]));
    assert!(high.len() > compact.len());
    let path = dir.path().join("poster.jpg");
    video.frame(0.0).quality(28).save(&path)?;
    assert_eq!(fs::read(path)?, compact);
    for invalid in [0, 32] {
        assert!(video.frame(0.0).quality(invalid).inspect().is_err());
    }
    assert!(
        video
            .frame(0.0)
            .quality(3)
            .inspect_for("poster.png")
            .is_err()
    );
    Ok(())
}

#[test]
fn scale_down_preserves_smaller_sources_and_display_aspect_ratio() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let video = fixture(dir.path())?;
    for (bounds, expected) in [((128, 128), (64, 48)), ((32, 30), (32, 24))] {
        let path = dir.path().join(format!("{}.mp4", bounds.0));
        video
            .export()
            .scale_down(bounds.0, bounds.1)
            .video("libx264")
            .save(&path)?;
        let probe = video.engine.open(path).probe()?;
        let stream = probe.video().unwrap();
        assert_eq!(stream.width().zip(stream.height()), Some(expected));
    }
    let anamorphic = dir.path().join("wide.mkv");
    video
        .export()
        .video_filter("setsar=2/1")
        .video("ffv1")
        .save(&anamorphic)?;
    let wide = video.engine.open(anamorphic);
    let output = dir.path().join("small.mp4");
    wide.export()
        .scale_down(96, 60)
        .video("libx264")
        .save(&output)?;
    let probe = video.engine.open(output).probe()?;
    let stream = probe.video().unwrap();
    assert_eq!(stream.width().zip(stream.height()), Some((96, 36)));
    assert_eq!(
        stream.get("sample_aspect_ratio").and_then(|v| v.as_str()),
        Some("1:1")
    );

    let poster = dir.path().join("poster.png");
    video.frame(0.0).scale_down(48, 48).save(&poster)?;
    let probe = video.engine.open(poster).probe()?;
    let stream = probe.video().unwrap();
    assert_eq!(stream.width().zip(stream.height()), Some((48, 36)));
    assert!(video.frame(0.0).scale_down(0, 100).inspect().is_err());
    assert!(video.export().scale_down(100, 99).inspect().is_err());
    Ok(())
}

#[test]
fn captures_the_final_frame_until_the_end_of_its_display_interval() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let video = fixture(dir.path())?;
    // The final frame of the 12 fps clip starts at 17/12 s and remains visible until 1.5 s.
    let last = video.frame(17.0 / 12.0).get()?;
    assert_eq!(video.frame(1.499).get()?, last);
    assert!(matches!(
        video.frame(1.5).get(),
        Err(laravel_ffmpeg::Error::Invalid(_))
    ));
    Ok(())
}

#[test]
fn frames_storyboard_gif_still_and_waveform() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path();
    let video = fixture(path)?;
    assert!(video.frame(0.5).get()?.starts_with(&[0xff, 0xd8]));
    let frame = path.join("first.png");
    video.frame(0.0).resize(32, 24).save(&frame)?;
    assert_eq!(
        video.engine.open(&frame).probe()?.video().unwrap().width(),
        Some(32)
    );
    let frames = video
        .frames(FrameSampling::Count(4))
        .clip(0.25, Some(0.5))
        .save(path.join("frame-%03d.jpg"))?;
    assert_eq!(frames.files().len(), 4);
    let png = path.join("thumb sheets/sprite-%02d.png");
    let vtt = path.join("cues/output.vtt");
    let sheets = video
        .storyboard(0.4)
        .grid(2, 1)
        .spacing(1, 2)
        .resize(16, 12)
        .vtt(&vtt)
        .save(&png)?;
    assert_eq!(sheets.files().len(), 3);
    let text = fs::read_to_string(vtt)?;
    assert!(text.contains(
        "00:00:00.400 --> 00:00:00.800\n../thumb%20sheets/sprite-01.png#xywh=19,1,16,12"
    ));
    assert!(text.contains("00:00:01.200 --> 00:00:01.500"));
    let gif = path.join("preview.gif");
    video
        .gif(31, 8.0)
        .loops(2)
        .clip(0.3, Some(0.5))
        .save(&gif)?;
    assert_eq!(
        video.engine.open(gif).probe()?.video().unwrap().width(),
        Some(31)
    );
    let still = path.join("still.mp4");
    video.engine.open(frame).still(0.5, 12).save(&still)?;
    assert!((video.engine.open(still).probe()?.duration().unwrap() - 0.5).abs() < 0.1);
    let waveform = path.join("wave.png");
    video
        .waveform(100, 50)
        .colors(["red", "blue"])
        .save(&waveform)?;
    assert_eq!(
        video
            .engine
            .open(waveform)
            .probe()?
            .video()
            .unwrap()
            .width(),
        Some(100)
    );
    Ok(())
}

#[test]
fn speed_mix_and_transcoded_concat_preserve_timing() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path();
    let source = fixture(path)?;
    let retimed = path.join("double.mkv");
    source
        .speed(2.0)
        .video_codec("ffv1")
        .audio_codec("pcm_s16le")
        .save(&retimed)?;
    let p = source.engine.open(retimed).probe()?;
    assert!((p.duration().unwrap() - 0.75).abs() < 0.12);
    let mix = path.join("mixed.wav");
    source
        .background_music(&source)
        .at(0.3)
        .audio_codec("pcm_s16le")
        .save(&mix)?;
    let p = source.engine.open(mix).probe()?;
    assert_eq!(p.audio().unwrap().channels(), Some(2));
    assert!((p.duration().unwrap() - 1.5).abs() < 0.001);
    let cat = path.join("joined.mkv");
    source
        .concat_transcoded(std::slice::from_ref(&source))
        .conform_video(32, 32, 12.0, Fit::Contain)
        .conform_audio(16000, 1, None)
        .video_codec("ffv1")
        .audio_codec("pcm_s16le")
        .save(&cat)?;
    let p = source.engine.open(cat).probe()?;
    assert!((p.duration().unwrap() - 3.0).abs() < 0.01);
    assert_eq!(p.video().unwrap().height(), Some(32));
    assert_eq!(p.audio().unwrap().sample_rate(), Some(16000));
    Ok(())
}

#[test]
fn peaks_retain_signed_channel_extrema_and_bucket_boundaries() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path();
    let ff = Ffmpeg::default();
    let pcm = path.join("in.raw");
    let wav = path.join("test.wav");
    let samples: [i16; 12] = [100, -100, 200, -200, -300, 300, 120, 128, 1000, 0, -2000, 0];
    fs::write(
        &pcm,
        samples
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect::<Vec<_>>(),
    )?;
    ff.run(
        &[
            "-f",
            "s16le",
            "-ar",
            "8000",
            "-ac",
            "2",
            "-i",
            pcm.to_str().unwrap(),
            wav.to_str().unwrap(),
        ]
        .map(str::to_string),
    )?;
    let source = ff.open(wav);
    let json = path.join("peaks.json");
    let result = source.waveform_peaks(3).save(&json)?;
    assert_eq!(
        result.peaks.channels,
        vec![
            vec![[-300, 200], [-2000, 1000]],
            vec![[-200, 300], [0, 128]]
        ]
    );
    let data: serde_json::Value = serde_json::from_slice(&fs::read(json)?)?;
    assert_eq!(data["encoding"], "signed-16-bit");
    assert_eq!(data["bucketFrames"], serde_json::json!([3, 3]));
    let mono = source.waveform_peaks(3).mono(true).buckets(4).get()?;
    assert_eq!(mono.bucket_frames, vec![2, 2, 1, 1]);
    assert_eq!(
        mono.channels[0],
        vec![[0, 0], [0, 124], [500, 500], [-1000, -1000]]
    );
    Ok(())
}

#[test]
fn two_pass_loudness_reports_and_volume_analysis() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let source = fixture(dir.path())?;
    let normalized = dir.path().join("normalized.wav");
    let result = source
        .normalize_loudness()
        .audio_codec("pcm_s16le")
        .sample_rate(24000)
        .save(&normalized)?;
    assert!(result.measurement.input_integrated.is_some());
    assert!(result.normalization.output_integrated.is_some());
    assert_eq!(
        source
            .engine
            .open(normalized)
            .probe()?
            .audio()
            .unwrap()
            .sample_rate(),
        Some(24000)
    );
    assert!(source.volume_detect(0)?.stderr.contains("mean_volume:"));
    Ok(())
}

#[test]
fn invalid_inputs_preserve_existing_destinations() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let source = fixture(dir.path())?;
    let destination = dir.path().join("old.jpg");
    fs::write(&destination, b"existing")?;
    assert!(source.frame(4.0).save(&destination).is_err());
    assert!(
        source
            .frames(FrameSampling::Every(0.1))
            .save(&destination)
            .is_err()
    );
    assert!(source.speed(f64::NAN).save(&destination).is_err());
    assert!(
        source
            .storyboard(0.25)
            .grid(1, 1)
            .vtt(dir.path().join("out.vtt"))
            .sheet_url(|_, _| Ok("invalid#fragment".into()))
            .save(dir.path().join("sheet-%d.png"))
            .is_err()
    );
    assert!(!dir.path().join("sheet-1.png").exists());
    assert_eq!(fs::read(destination)?, b"existing");
    Ok(())
}

#[test]
fn composition_refuses_to_replace_a_source() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let original = fixture(dir.path())?;
    let path = original.local_path().unwrap();
    let before = fs::read(path)?;
    assert!(original.mix_audio(&original).save(path).is_err());
    assert!(
        original
            .concat_transcoded(std::slice::from_ref(&original))
            .conform_video(32, 32, 12.0, Fit::Cover)
            .without_audio()
            .save(path)
            .is_err()
    );
    assert_eq!(fs::read(path)?, before);
    Ok(())
}

#[cfg(unix)]
#[test]
fn rtsp_frame_opens_one_camera_session_and_only_probes_the_capture() -> Result<()> {
    use laravel_ffmpeg::Config;
    use std::{os::unix::fs::PermissionsExt, time::Duration};
    let dir = tempfile::tempdir()?;
    // The local stand-in requires the camera arguments and uses a color source for its frame.
    let binary = dir.path().join("camera-ffmpeg");
    fs::write(
        &binary,
        r#"#!/bin/sh
set -eu
transport=; timeout=; source=; frame_count=; previous=
for arg do
    case "$previous" in
        -rtsp_transport) transport="$arg";;
        -timeout) timeout="$arg";;
        -i) source="$arg";;
        -frames:v) frame_count="$arg";;
    esac
    previous="$arg"
done
test "$transport" = tcp
test "$timeout" = 2000000
test "$source" = rtsp://camera.invalid/test
test "$frame_count" = 1
exec ffmpeg -hide_banner -loglevel error -nostdin -y -f lavfi -i color=size=32x32 -frames:v 1 -update 1 "$arg"
"#,
    )?;
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o700))?;
    let probe = dir.path().join("camera-ffprobe");
    fs::write(
        &probe,
        r#"#!/bin/sh
set -eu
for arg do
    case "$arg" in rtsp:*) exit 42;; esac
done
exec ffprobe "$@"
"#,
    )?;
    fs::set_permissions(&probe, fs::Permissions::from_mode(0o700))?;
    let engine = Ffmpeg::new(Config {
        ffmpeg: binary,
        ffprobe: probe,
        verify_version: false,
        ..Config::default()
    });
    let camera = engine.open_rtsp("rtsp://camera.invalid/test", "tcp", Duration::from_secs(2))?;
    let output = dir.path().join("capture.png");
    camera.frame(0.0).save(&output)?;
    assert!(fs::read(output)?.starts_with(b"\x89PNG"));
    assert!(camera.frame(1.0).get().is_err());
    Ok(())
}

#[test]
fn frame_sequence_publication_failure_reports_saved_frames() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let source = fixture(dir.path())?;
    let first = dir.path().join("frame-1.png");
    fs::create_dir(dir.path().join("frame-2.png"))?;
    let result = source
        .frames(FrameSampling::Count(3))
        .save(dir.path().join("frame-%d.png"));
    assert!(
        matches!(result, Err(laravel_ffmpeg::Error::Publication {published, ..}) if published == vec![first.clone()])
    );
    assert!(first.is_file());
    assert!(!dir.path().join("frame-3.png").exists());
    Ok(())
}

#[test]
fn short_clips_and_silence_retain_their_boundaries() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let source = fixture(dir.path())?;
    let vtt = dir.path().join("cues.vtt");
    source
        .storyboard(1.0)
        .clip(0.1, Some(0.1))
        .grid(2, 2)
        .vtt(&vtt)
        .save(dir.path().join("short-%d.jpg"))?;
    assert!(fs::read_to_string(vtt)?.contains("00:00:00.000 --> 00:00:00.100"));
    let silent = dir.path().join("silent.wav");
    source.engine.run(
        &[
            "-f",
            "lavfi",
            "-i",
            "anullsrc=r=16000:cl=mono",
            "-t",
            "1",
            "-c:a",
            "pcm_s16le",
            silent.to_str().unwrap(),
        ]
        .map(str::to_string),
    )?;
    let normalized = source
        .engine
        .open(silent)
        .normalize_loudness()
        .audio_codec("pcm_s16le")
        .save(dir.path().join("normalized.wav"))?;
    assert!(normalized.measurement.silent());
    assert!(normalized.normalization.silent());
    Ok(())
}

#[test]
fn normalization_reopens_only_the_prepared_snapshot() -> Result<()> {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    let dir = tempfile::tempdir()?;
    let original = dir.path().join("varying.wav");
    let ff = Ffmpeg::default();
    ff.run(
        &[
            "-f",
            "lavfi",
            "-i",
            "aevalsrc=(0.2+0.1*sin(2*PI*t/10))*sin(2*PI*1000*t):s=48000:d=30",
            "-c:a",
            "pcm_f64le",
            original.to_str().unwrap(),
        ]
        .map(str::to_string),
    )?;
    let replaced = Arc::new(AtomicBool::new(false));
    let path = original.clone();
    let seen = Arc::clone(&replaced);
    let engine = ff.clone().on_progress(move |progress| {
        if progress.finished && !seen.swap(true, Ordering::SeqCst) {
            fs::write(&path, "source replaced after preparation").unwrap();
        }
    });
    let dest = dir.path().join("linear.wav");
    let result = engine
        .open(&original)
        .normalize_loudness()
        .targets(-18., -2., 7.)
        .audio_codec("pcm_s24le")
        .save(&dest)?;
    assert!(replaced.load(Ordering::SeqCst));
    assert_eq!(fs::read(original)?, b"source replaced after preparation");
    assert_eq!(result.requested_mode, "linear");
    assert_eq!(result.actual_mode(), "linear");
    assert!(result.measurement.finite());
    let measure = ff
        .open(dest)
        .analyze_audio("loudnorm=print_format=json", 0)?
        .stderr;
    let (a, b) = (measure.rfind('{').unwrap(), measure.rfind('}').unwrap());
    let independent: serde_json::Value = serde_json::from_str(&measure[a..=b])?;
    assert!(
        (independent["input_i"]
            .as_str()
            .unwrap()
            .parse::<f64>()
            .unwrap()
            + 18.)
            .abs()
            < 0.4
    );
    Ok(())
}

#[test]
fn multichannel_peaks_preserve_layout_enforce_aggregate_cap_and_retain_empty_clips() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let ff = Ffmpeg::default();
    for (n, layout) in ["quad", "FL+FR+LFE+BC"].iter().enumerate() {
        let path = dir.path().join(format!("layout-{n}.wav"));
        ff.run(
            &[
                "-f",
                "lavfi",
                "-i",
                &format!("aevalsrc=0.1|0.2|0.3|0.4:c={layout}:s=8000:d=4"),
                "-c:a",
                "pcm_s16le",
                path.to_str().unwrap(),
            ]
            .map(str::to_string),
        )?;
        let media = ff.open(path);
        assert!(media.waveform_peaks(1).get().is_err());
        let peaks = media.waveform_peaks(1).buckets(1).get()?;
        assert_eq!(
            peaks.channels,
            vec![
                vec![[3277, 3277]],
                vec![[6554, 6554]],
                vec![[9830, 9830]],
                vec![[13107, 13107]]
            ]
        );
        assert_eq!(peaks.frames, 32000);
        let empty = media.waveform_peaks(256).clip(9., None).get()?;
        assert_eq!(empty.frames, 0);
        assert!(empty.channels.iter().all(Vec::is_empty));
    }
    Ok(())
}

#[test]
fn retiming_preserves_delayed_audio_source_frame_count_and_selection_order() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let ff = Ffmpeg::default();
    let source = dir.path().join("tracks.mkv");
    ff.run(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=64x48:r=25:d=2",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=350:sample_rate=48000:duration=2",
            "-itsoffset",
            "0.6",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=900:sample_rate=48000:duration=1.4",
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-map",
            "2:a",
            "-c:v",
            "libx264",
            "-c:a",
            "pcm_s16le",
            source.to_str().unwrap(),
        ]
        .map(str::to_string),
    )?;
    let dest = dir.path().join("retimed.mkv");
    ff.open(source)
        .speed(2.0)
        .map_audio(1)
        .map_video(0)
        .audio_codec("pcm_s16le")
        .video_codec("ffv1")
        .save(&dest)?;
    let p = ff.open(&dest).probe()?;
    assert_eq!(p.streams[0].codec_type(), Some("audio"));
    assert_eq!(p.streams[1].codec_type(), Some("video"));
    assert!(
        (p.audio()
            .unwrap()
            .get("start_time")
            .unwrap()
            .as_str()
            .unwrap()
            .parse::<f64>()
            .unwrap()
            - 0.3)
            .abs()
            < 0.025
    );
    let frames = ff
        .run_probe(
            &[
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "frame=best_effort_timestamp_time",
                "-of",
                "csv=p=0",
                dest.to_str().unwrap(),
            ]
            .map(str::to_string),
        )?
        .stdout;
    let text = String::from_utf8_lossy(&frames);
    let times = text
        .lines()
        .filter_map(|row| row.parse::<f64>().ok())
        .collect::<Vec<_>>();
    assert_eq!(times.len(), 50);
    assert!(times.windows(2).all(|p| p[1] > p[0]));
    assert!((times[49] - 0.98).abs() < 0.01);
    Ok(())
}

#[test]
fn specialized_geometry_uses_regular_export_order_and_validation() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let source = fixture(dir.path())?;
    let jpeg = dir.path().join("frame.jpg");
    source
        .frame(0.0)
        .resize(32, None)
        .crop(16, 24, Some(0), Some(0))
        .rotate(90)
        .save(&jpeg)?;
    let p = source.engine.open(&jpeg).probe()?;
    assert_eq!(
        (p.video().unwrap().width(), p.video().unwrap().height()),
        (Some(24), Some(16))
    );
    let out = dir.path().join("still.mp4");
    source
        .engine
        .open(&jpeg)
        .still(0.5, 12)
        .resize(None, 32)
        .save(&out)?;
    assert_eq!(
        source.engine.open(&out).probe()?.video().unwrap().height(),
        Some(32)
    );
    assert!(source.still(1.0, 12).save(out).is_err());
    assert!(source.frame(0.0).resize(None, None).get().is_err());
    Ok(())
}

#[test]
fn mixed_volume_is_applied_after_both_branches_and_delays_are_bounded() -> Result<()> {
    use laravel_ffmpeg::export::Track;
    let dir = tempfile::tempdir()?;
    let ff = Ffmpeg::default();
    let primary = dir.path().join("primary.wav");
    let other = dir.path().join("added.wav");
    for (path, d, value) in [(&primary, 1.0, "0.2|0.2"), (&other, 0.2, "0.4|0.4")] {
        ff.run(
            &[
                "-f",
                "lavfi",
                "-i",
                &format!("aevalsrc={value}:s=48000:d={d}"),
                "-c:a",
                "pcm_f64le",
                path.to_str().unwrap(),
            ]
            .map(str::to_string),
        )?;
    }
    let out = dir.path().join("result.wav");
    ff.open(primary)
        .mix_audio(&ff.open(other))
        .added_volume(0.5)
        .original_volume(0.5)
        .volume(0.5)
        .at(0.25)
        .repeat(true)
        .audio_settings(Track::default().codec("pcm_f64le"))
        .save(&out)?;
    let decoded = ff
        .run(
            &[
                "-i",
                out.to_str().unwrap(),
                "-f",
                "f64le",
                "-c:a",
                "pcm_f64le",
                "pipe:1",
            ]
            .map(str::to_string),
        )?
        .stdout;
    let frames = decoded.as_chunks::<16>().0;
    assert_eq!(frames.len(), 48000);
    for (frame, expected) in [(4000, 0.05), (12005, 0.15), (40000, 0.15)] {
        let v = f64::from_le_bytes(frames[frame][..8].try_into().unwrap());
        assert!((v - expected).abs() < 0.0001, "{frame} {v} {expected}");
    }
    Ok(())
}

#[test]
fn conformed_concat_preserves_delay_and_selects_the_requested_channel() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let ff = Ffmpeg::default();
    let path = dir.path().join("delayed.mkv");
    ff.run(
        &[
            "-f",
            "lavfi",
            "-i",
            "color=size=48x32:rate=20:duration=1",
            "-itsoffset",
            "0.25",
            "-f",
            "lavfi",
            "-i",
            "aevalsrc=0.1|0.3:c=stereo:s=16000:d=0.75",
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-c:v",
            "ffv1",
            "-c:a",
            "pcm_f64le",
            path.to_str().unwrap(),
        ]
        .map(str::to_string),
    )?;
    let src = ff.open(&path);
    let joined = dir.path().join("joined.mkv");
    src.concat_transcoded(std::slice::from_ref(&src))
        .conform_video(32, 32, "20/1", Fit::Cover)
        .conform_audio(16000, 1, Some(1))
        .audio_codec("pcm_f64le")
        .video_codec("ffv1")
        .save(&joined)?;
    let audio = ff
        .run(
            &[
                "-i",
                joined.to_str().unwrap(),
                "-map",
                "0:a:0",
                "-c:a",
                "pcm_f64le",
                "-f",
                "f64le",
                "pipe:1",
            ]
            .map(str::to_string),
        )?
        .stdout;
    let samples = audio.as_chunks::<8>().0;
    assert_eq!(samples.len(), 32000);
    for &(frame, expected) in &[(1000, 0.0), (8000, 0.3), (17000, 0.0), (20032, 0.3)] {
        assert!((f64::from_le_bytes(samples[frame]) - expected).abs() < 0.0001);
    }
    Ok(())
}

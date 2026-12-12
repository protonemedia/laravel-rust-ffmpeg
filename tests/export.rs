use laravel_ffmpeg::export::{Output, Seek, Track, Watermark, timecode};
use laravel_ffmpeg::{Ffmpeg, Media, Result};
use std::path::Path;

fn fixture(dir: &Path) -> Result<Media> {
    let ff = Ffmpeg::default();
    let dest = dir.join("source.mkv");
    ff.run(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=128x72:rate=12:duration=2",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=2",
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
        .map(str::to_owned),
    )?;
    Ok(ff.open(dest))
}

#[test]
fn resize_accepts_the_same_dimensions_as_frame_extraction() -> Result<()> {
    let source = Ffmpeg::default().open("clip.mov");
    let explicit = source.export().resize(640, 360).inspect()?;
    assert_eq!(
        explicit,
        source.export().resize(Some(640), Some(360)).inspect()?
    );
    assert_eq!(
        source.export().resize(640, None).inspect()?,
        source.export().width(640).inspect()?
    );
    assert_eq!(
        source.export().resize(None, 360).inspect()?,
        source.export().height(360).inspect()?
    );
    let frame = source.frame(1.0).resize(640, 360).inspect()?;
    let scale = explicit
        .iter()
        .find(|arg| arg.starts_with("scale="))
        .unwrap();
    assert!(frame.passes[0].args.iter().any(|arg| arg.contains(scale)));
    Ok(())
}

#[test]
fn inspect_validates_scopes_and_preserves_input_order() -> Result<()> {
    let ff = Ffmpeg::default();
    let m = ff
        .open("unreadable source.mp4")
        .with_input_options(["-probesize", "1024"])?;
    let args = m
        .export()
        .global_options(["-filter_threads", "2"])
        .input(ff.open("unreadable second.mp4"))
        .filter_complex("[0:v][1:v]hstack=inputs=2[wide]")
        .map("[wide]")
        .metadata_from(Some(1))
        .chapters_from(None)
        .video("libx264")
        .crf(20.)
        .output_options(["-movflags", "+faststart"])
        .inspect()?;
    assert!(args.windows(2).any(|p| p == ["-pix_fmt:v", "yuv420p"]));
    assert!(args.windows(2).any(|p| p == ["-map_metadata", "1"]));
    assert_ne!(args.iter().position(|v| v == "[input:0]"), None);
    assert!(!args.iter().any(|v| v.contains("unreadable")));
    for options in [
        vec!["-i", "file"],
        vec!["-shortest", "stray"],
        vec!["-x264-params", "stats=not-allowed"],
        vec!["-f", "segment"],
    ] {
        assert!(m.export().output_options(options).inspect().is_err());
    }
    assert!(m.export().video("copy").grayscale().inspect().is_err());
    assert!(m.export().map("7:v").inspect().is_err());
    assert!(
        m.export()
            .filter_complex("[0:v]null[a]")
            .map("[b]")
            .inspect()
            .is_err()
    );
    assert!(
        m.export()
            .clip_with_seek(1., None, Seek::Keyframe)
            .input(ff.open("b"))
            .inspect()
            .is_err()
    );
    assert!(m.export().video("libx264").two_pass().inspect().is_err());
    assert_eq!(timecode("01:00:00.123456")?, 3600.123456);
    assert!(timecode("1:99:00").is_err());
    Ok(())
}

#[test]
fn save_scopes_multi_output_settings_and_preserves_tracks() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let media = fixture(dir.path())?;
    let small = dir.path().join("small.mp4");
    let audio = dir.path().join("audio.mp3");
    let result = media
        .export()
        .output(&small, |o| {
            o.map_video(0, 0, false)
                .map_audio(0, 0, false)
                .video("libx264")
                .crf(23.)
                .audio("aac")
                .contain(80, 80, "blue")
                .clip(0.25, Some(0.75))
                .metadata("title", "Preview")
                .stream_metadata("a:0", "language", "nld")
        })
        .with_output(
            &audio,
            Output::default()
                .audio("libmp3lame")
                .audio_bitrate("64k")
                .volume(0.5),
        )
        .save_outputs()?;
    assert_eq!(result.files, vec![small.clone(), audio.clone()]);
    let meta = media.engine.open(small).probe()?;
    assert_eq!(
        meta.video().unwrap().get("width").and_then(|v| v.as_u64()),
        Some(80)
    );
    assert_eq!(
        meta.video().unwrap().get("height").and_then(|v| v.as_u64()),
        Some(80)
    );
    assert_eq!(meta.audio().unwrap().language(), Some("nld"));
    assert_eq!(meta.tag("title"), Some("Preview"));
    assert!((meta.duration().unwrap() - 0.75).abs() < 0.12);
    let meta = media.engine.open(audio).probe()?;
    assert!(meta.video().is_none());
    assert_eq!(meta.audio().unwrap().codec(), Some("mp3"));
    Ok(())
}

#[test]
fn graph_outputs_and_probed_streams_keep_order() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let media = fixture(dir.path())?;
    let meta = media.probe()?;
    let dest = dir.path().join("tracks.mkv");
    media
        .export()
        .filter_complex("[0:v]split=2[a][b]")
        .filter_complex("[b]scale=64:36[small]")
        .map("[a]")
        .map("[small]")
        .map_stream(meta.audio().unwrap(), None, false)
        .video("libx264")
        .audio("copy")
        .video_stream(0, Track::default().crf(19.))
        .video_stream(1, Track::default().crf(28.))
        .save(&dest)?;
    let probe = media.engine.open(dest).probe()?;
    assert_eq!(probe.streams.len(), 3);
    assert_eq!(
        probe.streams[1].get("width").and_then(|v| v.as_u64()),
        Some(64)
    );
    let absent = dir.path().join("missing.mkv");
    assert!(media.export().map("0:s?").save(&absent).is_err());
    assert!(!absent.exists());
    assert!(
        media
            .export()
            .video_stream(2, Track::default().crf(19.))
            .save(&absent)
            .is_err()
    );
    assert!(!absent.exists());
    Ok(())
}

#[test]
fn two_pass_watermark_and_cover_art_use_private_artifacts() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let media = fixture(dir.path())?;
    let mark_path = dir.path().join("logo.png");
    media.engine.run(
        &[
            "-f",
            "lavfi",
            "-i",
            "color=red:size=16x16",
            "-frames:v",
            "1",
            mark_path.to_str().unwrap(),
        ]
        .map(str::to_owned),
    )?;
    let out = dir.path().join("marked.mp4");
    media
        .export()
        .video("libx264")
        .video_bitrate("128k")
        .audio("aac")
        .two_pass()
        .watermark(
            media.engine.open(&mark_path),
            Watermark::default().top(1).left(1).opacity(0.5),
        )
        .save(&out)?;
    let attached = dir.path().join("attached.mp4");
    media
        .engine
        .open(out)
        .export()
        .cover_art(media.engine.open(&mark_path))
        .save(&attached)?;
    let meta = media.engine.open(attached).probe()?;
    assert!(
        meta.streams
            .iter()
            .any(|v| v.is_cover_art() && v.codec() == Some("png"))
    );
    assert!(
        !std::fs::read_dir(dir.path())?.any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains("pass-"))
    );
    Ok(())
}

#[test]
fn queue_recipe_round_trip_revalidates_scoped_settings() -> Result<()> {
    use laravel_ffmpeg::export::OutputRecipe;
    let build = || Ffmpeg::default().open("missing").export();
    let configure = |o: Output| {
        o.video("libx264")
            .video_bitrate("240k")
            .resize(Some(160), None)
            .chapters_from(None)
            .audio("aac")
    };
    let recipe = configure(Output::default()).into_recipe()?.two_pass()?;
    let encoded = serde_json::to_value(&recipe)?;
    assert_eq!(
        encoded,
        serde_json::to_value(OutputRecipe::new(configure)?.two_pass()?)?
    );
    let restored: OutputRecipe = serde_json::from_value(encoded.clone())?;
    let args = build().with_recipe(&restored).inspect()?;
    assert_eq!(args, build().with_recipe(&recipe).inspect()?);
    assert!(args.windows(2).any(|p| p == ["-map_chapters", "-1"]));
    assert!(args.windows(2).any(|p| p == ["-pass:v", "2"]));
    let mut invalid = encoded.clone();
    invalid["settings"]["options"] = serde_json::json!(["-i", "elsewhere.mp4"]);
    assert!(serde_json::from_value::<OutputRecipe>(invalid).is_err());
    let mut invalid = encoded;
    invalid["settings"]["clip"] = serde_json::json!([-1, null, "accurate"]);
    assert!(serde_json::from_value::<OutputRecipe>(invalid).is_err());
    assert!(OutputRecipe::new(|o| o.burn_subtitles("worker-local.srt")).is_err());
    assert!(OutputRecipe::new(|o| o.video_filter("movie=worker-local.mp4")).is_err());
    Ok(())
}

#[test]
fn export_cancellation_leaves_the_destination_intact() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let media = fixture(dir.path())?;
    let dest = dir.path().join("existing.mp4");
    std::fs::write(&dest, b"existing destination")?;
    let result = media.export().cancel_when(|| true).save(&dest);
    assert!(matches!(result, Err(laravel_ffmpeg::Error::Cancelled)));
    assert_eq!(std::fs::read(dest)?, b"existing destination");
    Ok(())
}

#[test]
fn filter_resources_are_private_and_can_live_under_quoted_paths() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("temp 'files' [x], and:more");
    std::fs::create_dir(&root)?;
    let source = fixture(dir.path())?;
    let mut ff = source.engine;
    ff.config.temporary_files_root = root.clone();
    let media = ff.open(dir.path().join("source.mkv"));
    let lut = dir.path().join("odd [lut],.cube");
    std::fs::write(
        &lut,
        b"LUT_3D_SIZE 2\n0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n",
    )?;
    let target = dir.path().join("look.mkv");
    let export = media
        .export()
        .video("ffv1")
        .audio("copy")
        .resource("look", &lut)
        .video_filter("lut3d=file={{look}}");
    assert!(!export.inspect()?.iter().any(|a| a.contains("odd [lut]")));
    export.save(&target)?;
    assert_eq!(
        ff.open(target).probe()?.video().unwrap().codec(),
        Some("ffv1")
    );
    assert_eq!(std::fs::read_dir(root)?.count(), 0);
    assert!(media.export().resource("look", &lut).inspect().is_err());
    assert!(
        media
            .export()
            .text_resource("text", "hi")
            .video_filter("drawtext=textfile={{text}}")
            .inspect()
            .is_err()
    );
    Ok(())
}

#[test]
fn option_helpers_compile_to_validated_arguments() -> Result<()> {
    use laravel_ffmpeg::export::HardwareDevice;
    let m = Ffmpeg::default().open("clip.mov");
    let has = |args: &[String], pair: [&str; 2]| args.windows(2).any(|p| p == pair);
    let count = |args: &[String], flag: &str| args.iter().filter(|a| *a == flag).count();

    let args = m
        .export()
        .video("libx264")
        .pixel_format("yuv420p")
        .pixel_format("yuv420p10le")
        .keyframe_interval(24)
        .keyframe_interval(48)
        .audio("aac")
        .audio_channels(6)
        .audio_channels(2)
        .subtitle("webvtt")
        .subtitle("mov_text")
        .map("0:v:0")
        .map("0:a:0")
        .map("0:s?")
        .fast_start()
        .fast_start()
        .inspect()?;
    for pair in [
        ["-pix_fmt:v", "yuv420p10le"],
        ["-g:v", "48"],
        ["-keyint_min:v", "48"],
        ["-sc_threshold:v", "0"],
        ["-ac:a", "2"],
        ["-c:s", "mov_text"],
        ["-movflags", "+faststart"],
    ] {
        assert!(has(&args, pair), "{pair:?} in {args:?}");
    }
    for flag in ["-pix_fmt:v", "-g:v", "-ac:a", "-c:s", "-movflags"] {
        assert_eq!(count(&args, flag), 1, "{flag} in {args:?}");
    }
    assert!(!args.iter().any(|a| a == "yuv420p"));

    let tracks = m
        .export()
        .video("libx264")
        .video_stream(
            0,
            Track::default()
                .pixel_format("yuv422p")
                .keyframe_interval(12),
        )
        .inspect()?;
    for pair in [
        ["-pix_fmt:v:0", "yuv422p"],
        ["-g:v:0", "12"],
        ["-keyint_min:v:0", "12"],
        ["-sc_threshold:v:0", "0"],
    ] {
        assert!(has(&tracks, pair), "{pair:?} in {tracks:?}");
    }

    let devices = m
        .export()
        .hardware_device(HardwareDevice::new("vaapi", "base").path("/dev/dri/renderD129"))
        .hardware_device(HardwareDevice::new("vaapi", "base").path("/dev/dri/renderD128"))
        .hardware_device(
            HardwareDevice::new("qsv", "derived")
                .derived_from("base")
                .for_filters(),
        )
        .inspect()?;
    assert_eq!(
        devices[..6],
        [
            "-init_hw_device",
            "vaapi=base:/dev/dri/renderD128",
            "-init_hw_device",
            "qsv=derived@base",
            "-filter_hw_device",
            "derived",
        ]
    );

    assert!(m.export().keyframe_interval(0).inspect().is_err());
    assert!(
        m.export()
            .video_stream(0, Track::default().keyframe_interval(0))
            .inspect()
            .is_err()
    );
    assert!(m.export().subtitle("not a codec").inspect().is_err());
    assert!(m.export().pixel_format("yuv420p;rm").inspect().is_err());
    assert!(
        m.export()
            .fast_start()
            .inspect_for(Some(Path::new("movie.mkv")))
            .is_err()
    );
    for extension in ["mp4", "m4v", "m4a", "mov", "3gp"] {
        let path = format!("movie.{extension}");
        assert!(
            m.export()
                .fast_start()
                .inspect_for(Some(Path::new(&path)))
                .is_ok()
        );
    }
    assert!(
        m.export()
            .hardware_device(
                HardwareDevice::new("qsv", "derived")
                    .path("/dev/dri/renderD128")
                    .derived_from("base")
            )
            .inspect()
            .is_err()
    );
    assert!(
        m.export()
            .hardware_device(HardwareDevice::new("qsv", "derived").derived_from("missing"))
            .inspect()
            .is_err()
    );
    Ok(())
}

#[test]
fn option_helpers_shape_the_encoded_file() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let media = fixture(dir.path())?;
    let target = dir.path().join("out.mp4");
    media
        .export()
        .video("libx264")
        .pixel_format("yuv444p")
        .keyframe_interval(6)
        .audio("aac")
        .audio_channels(1)
        .fast_start()
        .save(&target)?;
    let probe = media.engine.open(&target).probe()?;
    let video = probe.video().unwrap();
    assert_eq!(
        video.get("pix_fmt").and_then(|v| v.as_str()),
        Some("yuv444p")
    );
    assert_eq!(
        probe
            .audio()
            .unwrap()
            .get("channels")
            .and_then(|v| v.as_u64()),
        Some(1)
    );
    let packets = std::process::Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries"])
        .args(["packet=flags", "-of", "csv=p=0"])
        .arg(&target)
        .output()?;
    let keyframes = String::from_utf8_lossy(&packets.stdout)
        .lines()
        .enumerate()
        .filter(|(_, flags)| flags.starts_with('K'))
        .map(|(i, _)| i)
        .collect::<Vec<_>>();
    assert_eq!(keyframes, [0, 6, 12, 18]);
    let bytes = std::fs::read(&target)?;
    let find = |tag: &[u8]| bytes.windows(4).position(|w| w == tag).unwrap();
    assert!(find(b"moov") < find(b"mdat"));
    Ok(())
}

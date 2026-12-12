use laravel_ffmpeg::streaming::{
    DashRepresentation, Encryption, HlsVariant, LiveStatus, PlaybackBody, Presentation, Rendition,
    ResourceKind, merge_hls,
};
use laravel_ffmpeg::{ArtifactRole, Ffmpeg, Media, Result};
use std::fs;
use std::io::Read;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

fn source(dir: &Path) -> Result<Media> {
    let ff = Ffmpeg::default();
    let output = dir.join("fixture.mp4");
    let mut args = vec![
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=128x72:rate=20",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=700:sample_rate=44100",
        "-t",
        "2",
        "-c:v",
        "libx264",
        "-c:a",
        "aac",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect::<Vec<_>>();
    args.push(output.to_str().unwrap().into());
    ff.run(&args)?;
    Ok(ff.open(output))
}

fn decode(path: &Path) {
    let exe = std::env::var_os("FFMPEG_BINARIES").unwrap_or_else(|| "ffmpeg".into());
    let mut command = Command::new(exe);
    command.args(["-nostdin", "-v", "error"]);
    if path.extension().is_some_and(|s| s == "m3u8") {
        command.args(["-allowed_extensions", "ALL"]);
    }
    let out = command
        .arg("-i")
        .arg(path)
        .args(["-t", "0.1", "-f", "null", "-"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn encrypted_variants_rotate_and_preserve_old_generations() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let media = source(dir.path())?;
    let entry = dir.path().join("master.m3u8");
    media
        .hls(0.5)
        .variant(HlsVariant::new("low", 120000).resize(64, 36))
        .variant(HlsVariant::new("high", 240000))
        .encrypt(Encryption::RotateEvery(2))
        .save(&entry)?;
    decode(&entry);
    let all = Presentation::open(&entry)?;
    let previous = fs::read_to_string(&entry)?;
    let selected = all.select_variants(&["low"])?;
    let rendered = selected.render(selected.entry(), |r| Ok(format!("/play/{}", r.id)))?;
    assert!(rendered.contains("low.m3u8") && !rendered.contains("high.m3u8"));
    assert_eq!(
        selected
            .files()
            .filter(|r| r.kind == ResourceKind::Key)
            .count(),
        2
    );
    assert!(selected.select_variants(&["high"]).is_err());
    let persisted = Presentation::from_inventory(dir.path(), &selected.inventory()?)?;
    assert_eq!(persisted.files().count(), selected.files().count());
    let key = selected
        .files()
        .find(|r| r.kind == ResourceKind::Key)
        .unwrap();
    assert_eq!(
        selected
            .serve(Some(&key.id), None, |_| false, |r| Ok(r.id.clone()))?
            .status,
        403
    );
    let mut partial = selected.serve(
        Some(&key.id),
        Some("bytes=3-5"),
        |_| true,
        |r| Ok(r.id.clone()),
    )?;
    assert_eq!(partial.status, 206);
    assert_eq!(partial.content_range.as_deref(), Some("bytes 3-5/16"));
    let PlaybackBody::Stream(ref mut stream) = partial.body else {
        panic!("expected streaming range")
    };
    let mut chunk = vec![];
    stream.read_to_end(&mut chunk)?;
    assert_eq!(chunk, fs::read(dir.path().join(&key.id))?[3..=5]);
    assert_eq!(
        selected
            .serve(
                Some(&key.id),
                Some("bytes=20-"),
                |_| true,
                |r| Ok(r.id.clone())
            )?
            .status,
        416
    );
    let previous_path = dir.path().join("previous.m3u8");
    fs::write(&previous_path, previous)?;
    media
        .hls(0.5)
        .variant(HlsVariant::new("low", 120000))
        .fmp4()
        .save(&entry)?;
    decode(&previous_path);
    decode(&entry);
    Ok(())
}

#[test]
fn encrypted_hls_rejects_clear_subtitles_before_publication() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let master = dir.path().join("master.m3u8");
    let keys = dir.path().join("private");
    fs::write(&master, "existing master")?;
    let media = Ffmpeg::default().open(dir.path().join("missing-source.mp4"));
    let export = media
        .hls(2.)
        .variant(HlsVariant::new("low", 120_000).subtitle_group("captions"))
        .rendition(Rendition::subtitles("captions", "English", "0:s:0"))
        .encrypt(Encryption::Random);
    for error in [
        export.inspect().err(),
        export.save(&master).err(),
        export
            .save_with_private_keys(&master, &keys, |_, _, _| unreachable!())
            .err(),
    ] {
        assert!(
            matches!(error, Some(laravel_ffmpeg::Error::Invalid(reason)) if reason.contains("alternate subtitles"))
        );
    }
    assert_eq!(fs::read_to_string(&master)?, "existing master");
    assert_eq!(dir.path().read_dir()?.count(), 1);
    Ok(())
}

#[test]
fn fragmented_renditions_and_composed_masters() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let media = source(dir.path())?;
    let subtitle = dir.path().join("en.srt");
    fs::write(&subtitle, "1\n00:00:00,000 --> 00:00:01,000\nCaption\n")?;
    let audio = Rendition::audio("audio", "English", "0:a:0")
        .language("en")
        .default_selection(true)
        .paths(laravel_ffmpeg::streaming::HlsPaths::default().playlist("audio/en.m3u8"));
    let a = dir.path().join("first.m3u8");
    let b = dir.path().join("second.m3u8");
    let result = media
        .hls(0.5)
        .add_input(media.engine.open(subtitle))
        .variant(
            HlsVariant::new("small", 100000)
                .height(36)
                .audio_group("audio")
                .subtitle_group("captions"),
        )
        .rendition(audio)
        .rendition(Rendition::subtitles("captions", "English", "1:s:0"))
        .fmp4()
        .save(&a)?;
    let audio_files = result.artifacts.audio_rendition("audio", "English")?;
    assert!(
        audio_files
            .playlist()
            .unwrap()
            .path
            .ends_with("audio/en.m3u8")
    );
    let master = fs::read_to_string(&a)?;
    let english = master
        .lines()
        .find(|line| line.starts_with("#EXT-X-MEDIA:TYPE=AUDIO"))
        .unwrap();
    assert!(english.contains("DEFAULT=YES") && english.contains("LANGUAGE=\"en\""));
    assert!(
        audio_files
            .files()
            .any(|f| f.role == ArtifactRole::Initialization)
    );
    let subtitles = result.artifacts.subtitle_rendition("captions", "English")?;
    assert_eq!(subtitles.segments().count(), 1);
    assert!(result.artifacts.variant("missing").is_err());
    media
        .hls(0.5)
        .variant(HlsVariant::new("large", 250000))
        .fmp4()
        .two_pass()
        .save(&b)?;
    let first = Presentation::open(&a)?;
    let second = Presentation::open(&b)?;
    let merged = dir.path().join("composed.m3u8");
    let combined = merge_hls(&[("a", &first), ("b", &second)], &merged)?;
    let master = fs::read_to_string(&merged)?;
    assert!(master.contains("GROUP-ID=\"a-audio\"") && master.contains("AUDIO=\"a-audio\""));
    decode(&merged);
    assert!(merge_hls(&[("a", &first), ("b", &second)], &merged).is_err());
    let receipt = combined.artifacts()?;
    assert!(receipt.variant("a-small")?.segments().count() > 0);
    assert_eq!(receipt.files().iter().filter(|f| f.owned).count(), 1);
    assert_eq!(receipt.files()[0].path, merged.canonicalize()?);
    let restored = Presentation::from_inventory(dir.path(), &combined.inventory()?)?;
    assert!(restored.artifacts()?.files().iter().all(|f| !f.owned));
    restored.artifacts()?.delete_owned()?;
    assert!(merged.exists());
    receipt.delete_owned()?;
    assert!(!merged.exists());
    decode(&a);
    decode(&b);
    Ok(())
}

#[test]
fn variant_builders_preserve_encoder_settings_and_stream_maps() -> Result<()> {
    let media = Ffmpeg::default().open("lesson.mkv");
    let variant = HlsVariant::new("720p", 2_500_000)
        .video("libx265")
        .crf(28.0)
        .preset("fast")
        .audio("aac")
        .video_map("0:v:1")
        .audio_map("0:a:2?");
    let restored: HlsVariant = serde_json::from_value(serde_json::to_value(&variant)?)?;
    let commands = media.hls(4.0).variant(restored).inspect()?;
    let command = &commands[0];
    for pair in [
        ["-c:v", "libx265"],
        ["-crf:v", "28"],
        ["-preset:v", "fast"],
        ["-c:a", "aac"],
        ["-map", "0:v:1"],
        ["-map", "0:a:2?"],
    ] {
        assert!(
            command.windows(2).any(|args| args == pair),
            "{pair:?} in {command:?}"
        );
    }
    Ok(())
}

#[test]
fn dash_rejects_a_keyframe_interval() -> Result<()> {
    let media = Ffmpeg::default().open("lesson.mkv");
    let mut picture = DashRepresentation::video("picture", "pictures", "0:v:0", 170000);
    assert!(
        media
            .dash(2.0)
            .representation(picture.clone())
            .inspect()
            .is_ok()
    );
    picture.settings = laravel_ffmpeg::export::Track::default().keyframe_interval(48);
    assert!(media.dash(2.0).representation(picture).inspect().is_err());
    Ok(())
}

#[test]
fn dash_and_hls_share_fragments() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let media = source(dir.path())?;
    let result = media
        .dash(0.5)
        .representation(DashRepresentation::video("picture", "pictures", "0:v:0", 170000).width(64))
        .representation(DashRepresentation::audio(
            "english", "sound", "0:a:0", 48000,
        ))
        .shared_hls(true)
        .save(dir.path().join("movie.mpd"))?;
    let exe = std::env::var_os("FFMPEG_BINARIES").unwrap_or_else(|| "ffmpeg".into());
    let demuxers = Command::new(exe).args(["-demuxers"]).output()?;
    if String::from_utf8_lossy(&demuxers.stdout)
        .lines()
        .any(|s| s.split_whitespace().nth(1) == Some("dash"))
    {
        decode(&result.manifest);
    }
    for (name, fragments) in &result.representations {
        let file = dir.path().join(format!("{name}.mp4"));
        let mut output = fs::File::create(&file)?;
        for part in fragments {
            std::io::copy(&mut fs::File::open(part)?, &mut output)?;
        }
        drop(output);
        decode(&file);
        if name == "picture" {
            let probe = media.engine.open(&file).probe()?;
            let video = probe.video().unwrap();
            assert_eq!(video.width().zip(video.height()), Some((64, 36)));
        }
    }
    let hls = result.hls_playlist.unwrap();
    decode(&hls);
    let inventory = Presentation::open(&hls)?;
    assert!(inventory.select_variants(&["picture"]).is_ok());
    for segment in inventory
        .files()
        .filter(|r| r.kind == ResourceKind::Segment)
    {
        let path = hls.parent().unwrap().join(segment.id);
        assert!(
            result
                .representations
                .values()
                .any(|paths| paths.contains(&path))
        );
    }
    Ok(())
}

#[test]
fn live_window_finishes_cancels_and_reconnects() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let media = source(dir.path())?;
    let live = media.live_hls(0.4, 2);
    let stop = live.stop_handle();
    let previous = std::sync::Mutex::new(Vec::<std::path::PathBuf>::new());
    let live = live
        .retry(1, Duration::ZERO, true)
        .on_publish(move |s| {
            assert!(s.segments.len() <= 2);
            let mut last = previous.lock().unwrap();
            assert!(last.iter().all(|path| path.exists()));
            *last = s.segments.clone();
            assert!(s.segments.iter().all(|p| p.exists()));
            if s.attempts == 2 {
                stop.stop();
            }
            Ok(())
        })
        .run(dir.path().join("live"))?;
    assert_eq!(live.status, LiveStatus::Cancelled);
    assert_eq!(live.attempts, 2);
    let text = fs::read_to_string(live.playlist)?;
    assert!(text.contains("#EXT-X-DISCONTINUITY\n") && !text.contains("#EXT-X-ENDLIST"));
    let finite = media.live_hls(0.4, 2).run(dir.path().join("finite"))?;
    assert_eq!(finite.status, LiveStatus::Completed);
    assert!(fs::read_to_string(&finite.playlist)?.contains("#EXT-X-ENDLIST"));
    assert!(
        media
            .live_hls(0.4, 2)
            .run(dir.path().join("finite"))
            .is_err()
    );
    Ok(())
}

#[test]
fn playback_accepts_crlf_playlists_and_rejects_embedded_carriage_returns() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let entry = dir.path().join("index.m3u8");
    fs::write(dir.path().join("one.ts"), [0u8; 16])?;
    fs::write(
        &entry,
        "#EXTM3U\r\n#EXTINF:1,\r\none.ts\r\n#EXT-X-ENDLIST\r\n",
    )?;
    let presentation = Presentation::open(&entry)?;
    let rendered = presentation.render(presentation.entry(), |r| Ok(format!("/media/{}", r.id)))?;
    assert!(rendered.lines().any(|line| line == "/media/one.ts"));
    fs::write(&entry, "#EXTM3U\n#EXTINF:1,\none\r.ts\n")?;
    assert!(Presentation::open(&entry).is_err());
    Ok(())
}

#[test]
fn unowned_or_conflicting_playlist_resources_are_rejected() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let entry = dir.path().join("index.m3u8");
    for reference in [
        "../secret",
        "%2e%2e/secret",
        "https://example.test/a",
        "a%2fb",
        "a%5cb",
    ] {
        fs::write(&entry, format!("#EXTM3U\n#EXTINF:1,\n{reference}\n"))?;
        assert!(Presentation::open(&entry).is_err());
    }
    fs::write(dir.path().join("one.ts"), [0u8; 16])?;
    fs::write(
        &entry,
        "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"one.ts\"\n#EXTINF:1,\none.ts\n",
    )?;
    assert!(Presentation::open(&entry).is_err());
    Ok(())
}

#[test]
fn nested_paths_graphs_hooks_and_signed_playback() -> Result<()> {
    use laravel_ffmpeg::streaming::{HlsPaths, HlsPlaylist};
    let dir = tempfile::tempdir()?;
    let media = source(dir.path())?;
    let mut lo = HlsVariant::new("low", 120000).resize(60, 40).paths(
        HlsPaths::default()
            .playlist("playlists/mobile/index.m3u8")
            .segments("segments/low-%03d.m4s")
            .init("start/low.mp4"),
    );
    lo.video_map = "[lo]".into();
    let mut hi = HlsVariant::new("high", 250000);
    hi.video_map = "[hi]".into();
    let export = media
        .hls(0.5)
        .filter_complex("[0:v]split[lo][hi]")
        .variant(lo)
        .variant(hi)
        .fmp4()
        .playlist_using(|text, _, _| Ok(text.replace("#EXTM3U\n", "#EXTM3U\n# owner comment\n")));
    assert_eq!(export.inspect()?.len(), 2);
    let output = dir.path().join("custom.m3u8");
    let published = export.save(&output)?;
    let low = published.artifacts.variant("low")?;
    assert!(
        low.segments()
            .all(|f| f.path.parent().unwrap().ends_with("segments") && f.owned)
    );
    assert!(
        low.files()
            .any(|f| f.path.ends_with("start/low.mp4") && f.role == ArtifactRole::Initialization)
    );
    assert!(
        published
            .artifacts
            .files()
            .iter()
            .all(|f| fs::metadata(&f.path).unwrap().len() == f.bytes)
    );
    let inventory = Presentation::open(&output)?;
    assert!(
        inventory
            .select_variants(&["low"])?
            .files()
            .any(|r| r.id.ends_with("segments/low-000.m4s"))
    );
    let playlists = HlsPlaylist::new(dir.path(), "custom.m3u8")?.all(|r| {
        Ok(format!(
            "https://example.test/{}?expires=123&signature=abc",
            r.target.as_deref().unwrap()
        ))
    })?;
    assert!(
        playlists
            .values()
            .all(|text| text.contains("# owner comment") && text.contains("signature=abc"))
    );
    decode(&output);
    let before = fs::read(&output)?;
    let invalid = media
        .hls(0.5)
        .variant(HlsVariant::new("new", 150000))
        .playlist_using(|text, _, _| Ok(format!("{text}#EXT-X-KEY:METHOD=AES-128,URI=\"oops\"\n")));
    assert!(invalid.save(&output).is_err());
    assert_eq!(before, fs::read(&output)?);
    let raw = HlsPlaylist::new(dir.path(), "custom.m3u8")?;
    assert!(raw.delete_all_files(|id| Ok(!id.ends_with("m4s"))).is_err());
    assert!(output.exists());
    raw.delete_all_files(|_| Ok(true))?;
    assert!(!output.exists());
    Ok(())
}

#[test]
fn shared_watermarks_apply_after_variant_geometry() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let media = source(dir.path())?;
    let image = dir.path().join("mark.png");
    let mut args = [
        "-f",
        "lavfi",
        "-i",
        "color=white:size=8x8",
        "-frames:v",
        "1",
        "-c:v",
        "png",
    ]
    .map(str::to_owned)
    .to_vec();
    args.push(image.to_str().unwrap().into());
    media.engine.run(&args)?;
    let output = dir.path().join("branded.m3u8");
    media
        .hls(0.5)
        .variant(HlsVariant::new("low", 120000).resize(64, 36))
        .variant(HlsVariant::new("high", 240000))
        .watermark(
            media.engine.open(image),
            laravel_ffmpeg::export::Watermark::default().left(0).top(0),
        )
        .save(&output)?;
    decode(&output);
    Ok(())
}

#[test]
fn raw_playlists_skip_external_reads_and_reject_invalid_uris() -> Result<()> {
    use laravel_ffmpeg::streaming::HlsPlaylist;
    let dir = tempfile::tempdir()?;
    fs::write(
        dir.path().join("index.m3u8"),
        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=2000\nhttps://cdn.test/other.m3u8?x=5\n",
    )?;
    let raw = HlsPlaylist::new(dir.path(), "index.m3u8")?;
    let contents = raw.all(|r| {
        assert!(r.target.is_none());
        Ok(r.original.into())
    })?;
    assert_eq!(contents.len(), 1);
    assert!(raw.delete_all_files(|_| Ok(true)).is_err());
    for invalid in [
        "https://",
        "javascript:x",
        "//elsewhere/x",
        "/play%zz",
        "/play\na",
        "/play#fragment",
    ] {
        assert!(raw.get(|_| Ok(invalid.into())).is_err());
    }
    Ok(())
}

#[test]
fn private_key_storage_has_its_own_namespace_and_rolls_back_bad_urls() -> Result<()> {
    use laravel_ffmpeg::streaming::HlsPlaylist;
    let dir = tempfile::tempdir()?;
    let media = source(dir.path())?;
    let public = dir.path().join("public");
    let private = dir.path().join("private");
    let target = public.join("master.m3u8");
    let export = media
        .hls(0.5)
        .variant(HlsVariant::new("low", 125000))
        .encrypt(Encryption::RotateEvery(2));
    assert!(
        export
            .save_with_private_keys(&target, &private, |_, _, _| Ok(
                "https://cdn.test/key".into()
            ))
            .is_err()
    );
    assert!(!target.exists());
    assert!(fs::read_dir(&private)?.next().is_none());
    let saved = export.save_with_private_keys(&target, &private, |key, variant, n| {
        assert!(key.starts_with(&private));
        Ok(format!("https://keys.test/{variant}/{n}?signature=test"))
    })?;
    assert_eq!(
        saved
            .files
            .iter()
            .filter(|p| p.starts_with(&private))
            .count(),
        2
    );
    let keys = saved.artifacts.keys().collect::<Vec<_>>();
    assert_eq!(keys.len(), 2);
    assert!(
        keys.iter()
            .all(|key| key.owned && key.bytes == 16 && key.path.starts_with(&private))
    );
    let low = saved.artifacts.variant("low")?;
    assert!(low.segments().count() > 0);
    assert!(low.files().all(|file| file.role != ArtifactRole::Key));
    let playlists = HlsPlaylist::new(&public, "master.m3u8")?.all(|r| {
        if r.kind == ResourceKind::Key {
            assert!(r.target.is_none());
        }
        Ok(r.original.into())
    })?;
    assert!(
        playlists
            .values()
            .any(|p| p.contains("https://keys.test/low/1"))
    );
    Ok(())
}

#[test]
fn live_window_survives_a_slow_publish_callback() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let live = source(dir.path())?
        .live_hls(0.4, 2)
        .on_publish(|s| {
            assert!(s.segments.len() <= 2);
            std::thread::sleep(Duration::from_millis(1300));
            Ok(())
        })
        .run(dir.path().join("live"))?;
    assert_eq!(live.status, LiveStatus::Completed);
    assert_eq!(live.segments.len(), 2);
    assert!(live.published_segments > 2);
    Ok(())
}

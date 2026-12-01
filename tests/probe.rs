use laravel_rust_ffmpeg::{Config, Ffmpeg, ProbeResult, Result};
use serde_json::{Value, json};

#[test]
fn metadata_keeps_raw_fields_and_separates_cover_art_from_motion_video() -> Result<()> {
    let source = json!({
        "format": {"duration": "12.375", "tags": {"com.example.title": "Lecture"}},
        "chapters": [{"start_time": "1.250"}],
        "streams": [
            {"index": 0, "codec_type": "video", "disposition": {"attached_pic": 1}},
            {"index": 3, "codec_type": "audio", "codec_name": "aac", "tags": {"language": "fra", "track.name": "Commentary"},
             "channels": 6, "sample_rate": "48000", "bit_rate": "192000"},
            {"index": 5, "codec_type": "video", "width": 854, "height": "480", "avg_frame_rate": "30000/1001"},
            {"index": 6, "codec_type": "audio", "disposition": {"default": "1"}},
            {"index": 8, "codec_type": "subtitle", "codec_name": "subrip", "disposition": {"forced": true}}
        ]
    });
    let meta = ProbeResult::from_metadata(source.clone())?;
    assert_eq!(serde_json::to_value(&meta)?, source);
    assert_eq!(meta.tag("com.example.title"), Some("Lecture"));
    assert_eq!(meta.duration(), Some(12.375));
    assert_eq!(meta.chapters().len(), 1);
    assert_eq!(
        meta.get("chapters.0.start_time").and_then(Value::as_str),
        Some("1.250")
    );
    assert_eq!(meta.streams.len(), 5);
    assert_eq!(meta.video_streams().len(), 1);
    assert_eq!(meta.cover_art()[0].index(), Some(0));
    let video = meta.video().unwrap();
    assert_eq!(video.index(), Some(5));
    assert_eq!((video.width(), video.height()), (Some(854), Some(480)));
    assert!((video.frame_rate().unwrap() - 29.97003).abs() < 0.00001);
    let audio = meta.audio().unwrap();
    assert_eq!(audio.codec_type(), Some("audio"));
    assert_eq!(audio.codec(), Some("aac"));
    assert_eq!(audio.tag("track.name"), Some("Commentary"));
    assert_eq!(audio.language(), Some("fra"));
    assert_eq!(audio.channels(), Some(6));
    assert_eq!(audio.sample_rate(), Some(48000));
    assert_eq!(audio.bitrate(), Some(192000));
    assert_eq!(meta.audio_streams().len(), 2);
    assert!(meta.audio_streams()[1].is_default());
    assert!(meta.subtitle().unwrap().is_forced());
    assert_eq!(meta.subtitle_streams().len(), 1);
    assert!(meta.bounds().is_none());
    Ok(())
}

#[test]
fn unknown_or_out_of_range_fields_remain_available_as_raw_json() -> Result<()> {
    for v in [
        Value::Null,
        json!("N/A"),
        json!(0),
        json!(-2),
        json!("1.5"),
        json!("1e3"),
        json!("9999999999999999999999999"),
        json!(true),
        json!([]),
    ] {
        let p = ProbeResult::from_metadata(json!({"format": {"duration": "NaN"}, "streams": [{
            "index": -1, "codec_type":"video", "disposition":{"attached_pic":"1"},
            "width":"1e999", "height":-1, "avg_frame_rate":"0/0", "channels":v, "sample_rate":v, "bit_rate":v
        }]}))?;
        let s = &p.streams[0];
        assert!(!p.has_video() && !p.has_audio());
        assert_eq!(s.get("bit_rate"), Some(&v));
        assert_eq!(
            (s.channels(), s.sample_rate(), s.bitrate()),
            (None, None, None)
        );
        assert_eq!(
            (s.index(), s.width(), s.height(), s.frame_rate()),
            (None, None, None, None)
        );
        assert!(p.duration().is_none());
    }
    for bad in [
        Value::Null,
        json!([]),
        json!({}),
        json!({"format": {}, "streams":[3]}),
        json!({"format": {}, "streams":null}),
        json!({"format": [], "streams":[]}),
    ] {
        assert!(ProbeResult::from_metadata(bad).is_err());
    }
    Ok(())
}

#[test]
fn real_metadata_packets_counts_and_keyframes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("spaced filename.mp4");
    let engine = Ffmpeg::default();
    let mut args = Vec::from(
        [
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=64x48:r=12:d=1",
            "-f",
            "lavfi",
            "-i",
            "sine=sample_rate=48000:duration=1",
            "-c:v",
            "mpeg4",
            "-g",
            "4",
            "-bf",
            "2",
            "-c:a",
            "aac",
            "-metadata",
            "title=Native probe",
        ]
        .map(String::from),
    );
    args.push(file.to_str().unwrap().into());
    engine.run(&args)?;
    let media = engine.open(&file);
    let snapshot = media.probe()?;
    let video = snapshot.video().unwrap();
    assert_eq!(video.source_identity(), Some(media.identity()));
    assert_eq!(video.width().zip(video.height()), Some((64, 48)));
    assert_eq!(video.frame_rate(), Some(12.0));
    assert_eq!(snapshot.tag("title"), Some("Native probe"));
    assert!((snapshot.duration().unwrap() - 1.0).abs() < 0.05);
    assert_eq!(snapshot.audio().unwrap().sample_rate(), Some(48000));
    assert_eq!(
        snapshot.get("format.filename").and_then(Value::as_str),
        file.to_str()
    );
    assert!(media.is_valid());

    let query = media.query().select_streams("v:0");
    let packets = query
        .clone()
        .packets()
        .read_packets(3)
        .entries([
            ("packet", &["pts_time", "flags"][..]),
            ("stream", &["index"][..]),
        ])
        .get()?;
    assert_eq!(packets.bounds().unwrap().interval, "0%+#3");
    assert_eq!(packets.packets().len(), 3);
    assert!(packets.get("packets.0.pts_time").unwrap().is_string());
    assert_eq!(packets.streams.len(), 1);
    assert!(packets.streams[0].codec().is_none());

    let frames = query
        .clone()
        .frames()
        .count_frames()
        .count_packets()
        .get()?;
    assert_eq!(frames.bounds().unwrap().interval, "0%+10");
    assert_eq!(frames.frames().len(), 12);
    assert_eq!(
        frames
            .get("streams.0.nb_read_frames")
            .and_then(Value::as_str),
        Some("12")
    );
    assert_eq!(
        frames
            .get("streams.0.nb_read_packets")
            .and_then(Value::as_str),
        Some("12")
    );
    let keys = query
        .keyframes()
        .read_interval(0.0, 1.0)
        .entries([("frame", ["pts_time", "key_frame"])])
        .get()?;
    assert!(!keys.frames().is_empty() && keys.frames().len() < frames.frames().len());
    assert!(keys.frames().iter().all(|f| f["key_frame"] == 1));
    Ok(())
}

#[test]
fn real_doctor_checks_both_executables_and_workspace() -> Result<()> {
    let root = tempfile::tempdir()?;
    let engine = Ffmpeg::new(Config {
        temporary_files_root: root.path().into(),
        ..Config::default()
    });
    let report = engine.doctor()?;
    assert_eq!(report.versions.ffmpeg, report.versions.ffprobe);
    assert!(report.has("encoders", "mpeg4"));
    report.require([
        ("muxers", ["mp4"]),
        ("filters", ["scale"]),
        ("input_protocols", ["file"]),
        ("ffprobe_input_protocols", ["file"]),
        ("bitstream_filters", ["aac_adtstoasc"]),
    ])?;
    assert!(report.temporary_root.writable);
    assert!(!report.hardware.device_usability_tested);
    assert_eq!(root.path().read_dir()?.count(), 0);
    Ok(())
}

#[cfg(unix)]
mod controlled {
    use super::*;
    use laravel_rust_ffmpeg::{Error, Media, probe::ProbeCache};
    use std::{
        fs,
        os::unix::fs::PermissionsExt,
        path::Path,
        time::{Duration, Instant},
    };

    // Each test owns both binaries and their responses. No shell is used by the crate.
    struct Fixture {
        root: tempfile::TempDir,
        engine: Ffmpeg,
    }

    impl Fixture {
        fn new() -> Result<Self> {
            let root = tempfile::tempdir()?;
            for tool in ["ffmpeg", "ffprobe"] {
                let script = root.path().join(tool);
                fs::write(
                    &script,
                    r#"#!/bin/sh
set -eu
dir=${0%/*}
tool=${0##*/}
if [ "$1" = -version ]; then cat "$dir/$tool.version"; exit; fi
printf '%s\n' "$@" >> "$dir/$tool.log"
if [ "$1" = -hide_banner ]; then cat "$dir/$tool.$2"; exit; fi
if [ -f "$dir/sleep" ]; then sleep 5; fi
if [ -f "$dir/fail" ]; then cat "$dir/fail" >&2; exit 1; fi
cat "$dir/reply"
"#,
                )?;
                fs::set_permissions(&script, fs::Permissions::from_mode(0o700))?;
                fs::write(
                    root.path().join(format!("{tool}.version")),
                    format!(
                        "{tool} version n9.0.2-1ubuntu1 Copyright\nconfiguration: /build/private"
                    ),
                )?;
            }
            let engine = Ffmpeg::new(Config {
                ffmpeg: root.path().join("ffmpeg"),
                ffprobe: root.path().join("ffprobe"),
                temporary_files_root: root.path().into(),
                verify_version: true,
                redact_credentials: true,
                ..Config::default()
            });
            fs::write(root.path().join("source file"), b"fixture")?;
            Ok(Self { root, engine })
        }
        fn path(&self) -> &Path {
            self.root.path()
        }
        fn media(&self) -> Media {
            self.engine.open(self.path().join("source file"))
        }
        fn write(&self, file: &str, data: impl AsRef<[u8]>) -> Result<()> {
            Ok(fs::write(self.path().join(file), data)?)
        }
    }

    #[test]
    fn query_validates_before_running_and_time_and_packet_limits_replace_each_other() -> Result<()>
    {
        let f = Fixture::new()?;
        let m = f.media();
        let q = m.query();
        for bad in [
            q.clone().select_streams("V:1000000"),
            q.clone().select_streams("v:0 -i other"),
            q.clone().read_interval(f64::NAN, 1.0),
            q.clone().read_interval(0.0, f64::INFINITY),
            q.clone().read_interval(-0.1, 1.0),
            q.clone().read_interval(0.0, 301.0),
            q.clone().read_packets(0),
            q.clone().read_packets(100001),
            q.clone().limits(0, 30.0),
            q.clone().limits(16_777_217, 30.0),
            q.clone().limits(1, f64::NAN),
            q.clone().entries([("program", ["id"])]),
            q.clone().entries([("packet", ["pts:stream=codec_name"])]),
            q.clone().entries(Vec::<(&str, [&str; 1])>::new()),
        ] {
            assert!(matches!(bad.get(), Err(Error::Invalid(_))));
        }
        assert!(!f.path().join("ffprobe.log").exists());
        f.write("reply", "{}")?;
        let p = q
            .clone()
            .read_interval(0.5, 1.5)
            .read_packets_from(7, 3.5)
            .get()?;
        let b = p.bounds().unwrap();
        assert_eq!(
            (b.duration, b.packets, b.interval.as_str()),
            (None, Some(7), "3.5%+#7")
        );
        let p = q
            .keyframes()
            .packets()
            .read_packets(7)
            .read_interval(0.000001, 0.000001)
            .entries([("format_tags", ["title"]), ("chapter", ["start_time"])])
            .limits(2, 1.0)
            .get()?;
        assert_eq!(p.bounds().unwrap().interval, "0.000001%+0.000001");
        let args = fs::read_to_string(f.path().join("ffprobe.log"))?;
        for flag in [
            "-show_packets",
            "-show_format",
            "-show_chapters",
            "format_tags=title:chapter=start_time",
        ] {
            assert!(args.lines().any(|arg| arg == flag));
        }
        assert!(!args.contains("-skip_frame"));
        Ok(())
    }

    #[test]
    fn probe_and_query_use_probe_options_and_redact_decoded_strings() -> Result<()> {
        let f = Fixture::new()?;
        f.write(
            "ffprobe.-protocols",
            "Input:
 https tls tcp
Output:
 file
",
        )?;
        let url = "https://example.invalid/video.mp4?token=private%2Dvalue&dl=1";
        // Only the local fake FFprobe receives this argument.
        let media = f.engine.open_url(url)?.with_input_options([
            "-probesize",
            "2048",
            "-hwaccel",
            "cuda",
        ])?;
        f.write(
            "reply",
            serde_json::to_vec(&json!({"format": {"filename":url,
            "tags":{"comment":"private-value", "purl":url, "encoded":"private%2Dvalue", "dl":"1"}},
            "streams":[{"tags":{"memo":"private-value"}}]}))?,
        )?;
        let snapshot = media.probe()?;
        assert_eq!(snapshot.get("format.filename").unwrap(), "[url]");
        let sections = media.probe_query().get()?;
        assert_eq!(sections.get("format.filename").unwrap(), "[input]");
        for result in [snapshot, sections] {
            assert_eq!(result.tag("comment"), Some("[redacted]"));
            assert_eq!(result.tag("encoded"), Some("[redacted]"));
            assert_eq!(result.tag("purl"), Some("[input]"));
            assert_eq!(result.tag("dl"), Some("1"));
            assert_eq!(result.streams[0].tag("memo"), Some("[redacted]"));
        }
        let args = fs::read_to_string(f.path().join("ffprobe.log"))?;
        for arg in [
            "-protocol_whitelist",
            "https,tls,tcp",
            "-tls_verify",
            "-probesize",
            "2048",
            url,
        ] {
            assert!(args.lines().any(|s| s == arg));
        }
        assert!(!args.contains("-hwaccel"));
        f.write("ffprobe.-protocols", "Input:\n https tcp\nOutput:\n file\n")?;
        assert!(matches!(media.probe(), Err(Error::Invalid(_))));
        Ok(())
    }

    #[test]
    fn malformed_failed_and_over_budget_queries_return_errors() -> Result<()> {
        let f = Fixture::new()?;
        let m = f.media();
        for body in [
            "non-json",
            "[]",
            r#"{"frames":null}"#,
            r#"{"packets":[1]}"#,
            r#"{"chapters":[[]]}"#,
        ] {
            f.write("reply", body)?;
            assert!(m.query().get().is_err());
        }
        f.write("reply", "{}")?;
        assert!(m.probe().is_err());
        assert!(!m.is_valid());
        f.write(
            "fail",
            f.path()
                .join("source file")
                .canonicalize()?
                .to_str()
                .unwrap(),
        )?;
        assert!(
            matches!(m.query().get(), Err(Error::Process{diagnostics,..}) if diagnostics == "[input]")
        );
        fs::remove_file(f.path().join("fail"))?;
        f.write("reply", vec![b'x'; 20000])?;
        assert!(matches!(
            m.query().limits(1024, 2.0).get(),
            Err(Error::OutputLimit(1024))
        ));
        let mut constrained = m.clone();
        constrained.engine.config.max_output_bytes = 16;
        assert!(matches!(
            constrained.query().get(),
            Err(Error::OutputLimit(16))
        ));

        f.write("sleep", "")?;
        assert!(matches!(
            m.query().limits(1024, 0.1).get(),
            Err(Error::Timeout(_))
        ));
        let engine = f
            .engine
            .clone()
            .with_deadline(Instant::now() + Duration::from_millis(50));
        assert!(matches!(
            engine.open(f.path().join("source file")).query().get(),
            Err(Error::Timeout(_))
        ));
        Ok(())
    }

    #[test]
    fn version_policy_applies_before_probe_query_and_doctor() -> Result<()> {
        let f = Fixture::new()?;
        f.write("ffprobe.version", "ffprobe version 8.0.2")?;
        assert!(matches!(f.media().probe(), Err(Error::Version(_))));
        assert!(matches!(f.media().query().get(), Err(Error::Version(_))));
        assert!(matches!(f.engine.doctor(), Err(Error::Version(_))));
        assert!(!f.path().join("ffprobe.log").exists());
        assert!(!f.path().join("ffmpeg.log").exists());
        Ok(())
    }

    #[test]
    fn versioned_cache_keys_include_source_and_expire() -> Result<()> {
        let f = Fixture::new()?;
        let media = f.media();
        let mut cache = ProbeCache::default();
        let ttl = Duration::from_secs(60);
        f.write(
            "reply",
            r#"{"format":{"duration":"1"},"streams":[{"codec_type":"audio"}]}"#,
        )?;
        assert_eq!(
            media.probe_cached(&mut cache, "v1", ttl)?.duration(),
            Some(1.0)
        );
        f.write("reply", r#"{"format":{"duration":"2"},"streams":[]}"#)?;
        assert_eq!(
            media.probe_cached(&mut cache, "v1", ttl)?.duration(),
            Some(1.0)
        );
        let other_path = f.path().join("another file");
        fs::write(&other_path, b"fixture")?;
        assert_eq!(
            f.engine
                .open(other_path)
                .probe_cached(&mut cache, "v1", ttl)?
                .duration(),
            Some(2.0)
        );
        assert_eq!(
            media
                .probe_cached(&mut cache, "v2", Duration::from_nanos(1))?
                .duration(),
            Some(2.0)
        );
        fs::remove_file(f.path().join("source file"))?;
        assert!(media.probe_cached(&mut cache, "v2", ttl).is_err());
        assert_eq!(
            media
                .probe_cached(&mut cache, "v1", ttl)?
                .audio()
                .unwrap()
                .source_identity(),
            Some(media.identity())
        );
        assert!(media.probe_cached(&mut cache, "", ttl).is_err());
        assert!(
            media
                .probe_cached(&mut cache, "v1", Duration::ZERO)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn doctor_parses_per_tool_lists_and_rejects_bad_reports() -> Result<()> {
        let f = Fixture::new()?;
        for (file, contents) in [
            (
                "ffmpeg.-encoders",
                "Encoders:\n A..... = Audio\n V....D mpeg4 MPEG-4\n A..... aac AAC\n A..... aac Duplicate",
            ),
            (
                "ffmpeg.-muxers",
                "Formats:\n .E. = Muxing supported\n E mov,mp4 QuickTime\n",
            ),
            (
                "ffmpeg.-filters",
                "Filters:\n TS scale V->V Scale\n ... null V->V Pass through",
            ),
            ("ffmpeg.-bsfs", "Bitstream filters:\nh264_mp4toannexb\n"),
            ("ffmpeg.-hwaccels", "Hardware acceleration methods:\n"),
            (
                "ffmpeg.-protocols",
                "Supported file protocols:\nInput:\n https file https\nOutput:\n file\n",
            ),
            ("ffprobe.-protocols", "Input:\n file pipe\nOutput:\n pipe\n"),
        ] {
            f.write(file, contents)?;
        }
        let report = f.engine.doctor()?;
        assert_eq!(report.versions().ffmpeg, "9.0.2");
        assert_eq!(report.available("encoders")?, &["aac", "mpeg4"]);
        assert_eq!(report.available("muxers")?, &["mov", "mp4"]);
        assert!(report.hardware_accelerators.is_empty());
        assert!(report.has("input_protocols", "https"));
        assert!(!report.has("ffprobe_input_protocols", "https"));
        let missing = report.missing([
            ("encoders", ["aac", "absent"]),
            ("filters", ["null", "scale"]),
        ])?;
        assert_eq!(missing.len(), 1);
        assert_eq!(missing["encoders"], ["absent"]);
        assert!(report.require([("filters", ["unknown"])]).is_err());
        assert!(report.missing([("typo", ["any"])]).is_err());
        assert!(report.require([("encoders", ["-x;bad"])]).is_err());
        assert_eq!(
            serde_json::to_value(&report)?["ffprobe_protocols"]["output"],
            json!(["pipe"])
        );
        let mut broken_root = f.engine.clone();
        broken_root.config.temporary_files_root = f.path().join("absent-private-root");
        let error = broken_root.doctor().unwrap_err().to_string();
        assert!(!error.contains("absent-private-root"));
        assert!(error.contains("temporary media root"));
        f.write("ffprobe.-protocols", "Input: file")?;
        assert!(f.engine.capabilities().is_err());
        f.write("ffmpeg.-encoders", "Encoders:\n V..... = Video")?;
        assert!(f.engine.doctor().is_err());
        Ok(())
    }
}

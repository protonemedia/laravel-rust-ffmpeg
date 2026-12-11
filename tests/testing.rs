#![cfg(feature = "laravel")]

use laravel::config::{Env, filesystems::LocalDisk};
use laravel::{Application, Result, storage};
use laravel_ffmpeg::export::OutputRecipe;
use laravel_ffmpeg::laravel::composition_recipe::{CompositionOutput, CompositionPlan};
use laravel_ffmpeg::laravel::{
    DiskPath, ExportOperation, ExportPlan, FfmpegServiceProvider, LaravelConfig, MediaService,
    VideoRendition,
};
use laravel_ffmpeg::parallel_hls::ParallelHls;
use laravel_ffmpeg::streaming::{HlsVariant, LiveStatus};
use laravel_ffmpeg::testing::{FailureKind, FailurePhase, FakeMedia};
use laravel_ffmpeg::{Error, Ffmpeg};
use std::path::Path;
use std::sync::{Arc, Mutex};

/// An application whose binaries don't exist, so any process the fake doesn't answer fails.
fn application(root: &Path) -> Application {
    let root = root.to_owned();
    Application::configure()
        .replace_env(Env::from_iter([
            ("APP_KEY", "12345678901234567890123456789012"),
            ("QUEUE_CONNECTION", "sync"),
            ("FFMPEG_RESULTS_DISK", "receipts"),
            ("FILESYSTEM_DISK", "uploads"),
            ("CACHE_STORE", "memory"),
            ("FFMPEG_BINARIES", "/nonexistent/ffmpeg"),
            ("FFPROBE_BINARIES", "/nonexistent/ffprobe"),
        ]))
        .with_providers(|providers| {
            providers.add(FfmpegServiceProvider);
        })
        .with_config(move |config, _| {
            config
                .section_mut::<LaravelConfig>()
                .engine
                .temporary_files_root = root.clone();
            for name in ["uploads", "videos", "receipts"] {
                config
                    .filesystems
                    .add_disk(name, LocalDisk::new(root.join(name)));
            }
        })
        .create()
}

fn location(disk: &str, path: &str) -> DiskPath {
    DiskPath::new(disk, path).unwrap()
}

async fn upload(path: &str, bytes: impl Into<Vec<u8>>) -> Result<()> {
    storage::disk("uploads")?.put(path, bytes.into()).await
}

async fn read(disk: &str, path: &str) -> Result<String> {
    Ok(String::from_utf8(
        storage::disk(disk)?.get(path).await?.to_vec(),
    )?)
}

#[tokio::test]
async fn encodes_probe_the_described_inputs_and_record_their_exports() -> Result<()> {
    let root = tempfile::tempdir()?;
    application(root.path())
        .scope(async || -> Result<()> {
            let ffmpeg = Ffmpeg::fake()
                .await
                .with(
                    "vertical-*.mov",
                    FakeMedia::video().size(1080, 1920).duration(4.5),
                )
                .with(
                    "https://cdn.example.com/*",
                    FakeMedia::video().frame_rate(25.),
                );
            upload("vertical-1.mov", "not a video").await?;
            upload("intro.mov", "not a video").await?;
            upload("podcast.mp3", "not audio").await?;

            let plan = Ffmpeg::from_disk("uploads", "vertical-1.mov")?
                .video("libx264")
                .audio("aac")
                .width(540)
                .to_disk("videos", "lessons/540.mp4")?;
            plan.run().await?;

            let encoded = Ffmpeg::open_disk("videos", "lessons/540.mp4")
                .await?
                .probe()?;
            let video = encoded.video().unwrap();
            assert_eq!(video.width().zip(video.height()), Some((540, 960)));
            assert_eq!(video.codec(), Some("h264"));
            assert_eq!(encoded.audio().and_then(|audio| audio.codec()), Some("aac"));
            assert_eq!(encoded.duration(), Some(4.5));

            // Inputs that no pattern describes probe as the default video, or by their extension.
            let intro = Ffmpeg::open_disk("uploads", "intro.mov").await?.probe()?;
            let video = intro.video().unwrap();
            assert_eq!(video.width().zip(video.height()), Some((1920, 1080)));
            assert_eq!(intro.duration(), Some(10.));
            let podcast = Ffmpeg::open_disk("uploads", "podcast.mp3").await?.probe()?;
            assert!(podcast.has_audio() && !podcast.has_video());
            let remote = laravel::resolve::<Ffmpeg>()
                .await?
                .open_url("https://cdn.example.com/intro.mp4")?
                .probe()?;
            assert_eq!(
                remote.video().unwrap().get("avg_frame_rate"),
                Some(&serde_json::json!("25/1"))
            );

            plan.queue().await?;
            ffmpeg.assert_saved("lessons/*.mp4");
            ffmpeg.assert_saved_times("lessons/540.mp4", 2);
            ffmpeg.assert_not_saved("lessons/1080.mp4");
            let saved = ffmpeg.saved();
            assert_eq!(saved[0].inputs, [location("uploads", "vertical-1.mov")]);
            assert_eq!(saved[0].output, location("videos", "lessons/540.mp4"));
            assert!(saved[0].plan.is_some());

            // An observer sees the start, middle and end of each encoding.
            let percentages = Arc::new(Mutex::new(Vec::new()));
            let staged = Ffmpeg::open_disk("uploads", "intro.mov").await?;
            let mut media = (*staged).clone();
            let seen = percentages.clone();
            media.engine = media.engine.on_progress(move |progress| {
                if let Some(percentage) = progress.percentage {
                    seen.lock()
                        .unwrap()
                        .push((percentage, progress.time.as_secs_f64()));
                }
            });
            media.export().save(root.path().join("local.mp4"))?;
            assert_eq!(
                *percentages.lock().unwrap(),
                [(0., 0.), (50., 5.), (100., 10.)]
            );
            Ok(())
        })
        .await
}

#[tokio::test]
async fn frames_and_hls_presentations_publish_readable_files() -> Result<()> {
    let root = tempfile::tempdir()?;
    application(root.path())
        .scope(async || -> Result<()> {
            let ffmpeg = Ffmpeg::fake().await;
            upload("intro.mov", "not a video").await?;
            let service = laravel::resolve::<MediaService>().await?;

            let frame = ExportPlan::for_operation(
                location("uploads", "intro.mov"),
                location("videos", "posters/intro.jpg"),
                ExportOperation::Frame {
                    at: 2.,
                    size: Some([320, 180]),
                },
            )?;
            service.export(&frame).await?;
            let poster = storage::disk("videos")?.get("posters/intro.jpg").await?;
            assert!(poster.starts_with(b"\xff\xd8"));
            let probe = Ffmpeg::open_disk("videos", "posters/intro.jpg")
                .await?
                .probe()?;
            let image = probe.video().unwrap();
            assert_eq!(image.width().zip(image.height()), Some((320, 180)));
            assert_eq!(image.codec(), Some("mjpeg"));

            let hls = ExportPlan::for_operation(
                location("uploads", "intro.mov"),
                location("videos", "hls/master.m3u8"),
                ExportOperation::Hls {
                    segment_seconds: 4.,
                    renditions: vec![
                        VideoRendition {
                            name: "low".into(),
                            bitrate: 800_000,
                            size: Some([640, 360]),
                        },
                        VideoRendition {
                            name: "high".into(),
                            bitrate: 3_000_000,
                            size: None,
                        },
                    ],
                    fmp4: false,
                },
            )?;
            let result = service.export(&hls).await?;
            let master = read("videos", "hls/master.m3u8").await?;
            assert!(master.contains("RESOLUTION=640x360"), "{master}");
            assert!(master.contains("RESOLUTION=1920x1080"), "{master}");
            assert!(
                master.contains("CODECS=\"avc1.64001f,mp4a.40.2\""),
                "{master}"
            );
            // Ten seconds in four-second segments.
            let variant = result
                .files()
                .iter()
                .find(|file| file.path.ends_with(".m3u8") && file.path != "hls/master.m3u8")
                .unwrap();
            let playlist = read("videos", &variant.path).await?;
            let durations = playlist
                .lines()
                .filter_map(|line| line.strip_prefix("#EXTINF:"))
                .collect::<Vec<_>>();
            assert_eq!(durations, ["4.000000,", "4.000000,", "2.000000,"]);
            assert!(result.playback.is_some());

            ffmpeg.assert_saved("posters/intro.jpg");
            ffmpeg.assert_saved("hls/master.m3u8");
            ffmpeg.assert_saved_times("hls/*.ts", 1);
            assert_eq!(
                result
                    .files()
                    .iter()
                    .filter(|file| file.path.ends_with(".ts"))
                    .count(),
                6
            );
            Ok(())
        })
        .await
}

#[tokio::test]
async fn analysis_compositions_and_parallel_hls_report_and_record() -> Result<()> {
    let root = tempfile::tempdir()?;
    application(root.path())
        .scope(async || -> Result<()> {
            let ffmpeg = Ffmpeg::fake()
                .await
                .with(
                    "podcast.wav",
                    FakeMedia::audio()
                        .duration(3.)
                        .sample_rate(8000)
                        .channels(2),
                )
                .fail_saving_times("wide/*.mp4", FailureKind::Exit, 1);
            for name in ["podcast.wav", "intro.mov", "outro.mov"] {
                upload(name, "not media").await?;
            }
            let service = laravel::resolve::<MediaService>().await?;
            let podcast = location("uploads", "podcast.wav");

            // Silence over the probed duration, sample rate and channels.
            let peaks = service
                .waveform_peaks(&podcast, &location("videos", "peaks.json"), 1000, |p| p)
                .await?
                .peaks;
            assert_eq!(
                (peaks.frames, peaks.bucket_count, peaks.input_channels),
                (24000, 24, 2)
            );
            assert_eq!(peaks.channels[1][23], [0, 0]);

            // Both loudnorm passes report the requested targets.
            let loudness = service
                .normalize_loudness(&podcast, &location("videos", "loud.m4a"), |loudness| {
                    loudness.targets(-16., -1.5, 11.)
                })
                .await?;
            assert_eq!(loudness.measurement.input_integrated, Some(-20.));
            assert_eq!(loudness.normalization.output_integrated, Some(-16.));
            assert_eq!(loudness.normalization.output_true_peak, Some(-1.5));
            assert_eq!(loudness.normalization.mode, "linear");
            let volume = Ffmpeg::open_disk("uploads", "podcast.wav")
                .await?
                .volume_detect(0)?;
            assert!(
                volume.stderr.contains("n_samples: 48000")
                    && volume.stderr.contains("mean_volume: -20.0 dB"),
                "{}",
                volume.stderr
            );

            let composition = CompositionPlan::new(location("uploads", "intro.mov"))
                .input(location("uploads", "outro.mov"))
                .filter_complex("[0:v][1:v]hstack=inputs=2[wide]")
                .output(
                    CompositionOutput::new(
                        location("videos", "wide/side-by-side.mp4"),
                        OutputRecipe::new(|output| output.video("libx264"))?,
                    )
                    .map("[wide]"),
                );
            assert!(composition.run().await.is_err());
            ffmpeg.assert_not_saved("wide/*");
            composition.run().await?;
            let wide = Ffmpeg::open_disk("videos", "wide/side-by-side.mp4")
                .await?
                .probe()?;
            assert_eq!(wide.video().unwrap().width(), Some(3840));

            let dispatched = ParallelHls::new(
                location("uploads", "intro.mov"),
                location("videos", "parallel/master.m3u8"),
                2.,
            )
            .variant(HlsVariant::new("low", 800_000))
            .dispatch()
            .await?;
            let master = dispatched.export.master();

            let saved = ffmpeg.saved();
            let find = |path: &str| saved.iter().find(|s| s.output.path == path).unwrap();
            let wide = find("wide/side-by-side.mp4");
            assert_eq!(
                wide.inputs,
                [
                    location("uploads", "intro.mov"),
                    location("uploads", "outro.mov")
                ]
            );
            assert!(wide.plan.is_none());
            let parallel = find(&master.path);
            assert!(parallel.inputs.is_empty());
            assert!(parallel.matches("parallel/*.ts"));
            // The parts encode under a private prefix, which the fake leaves out.
            ffmpeg.assert_not_saved("laravel-ffmpeg/*");
            ffmpeg.assert_saved_times("parallel/*", 1);

            // A live session reconnects from the next segment until its retries run out.
            let intro = Ffmpeg::open_disk("uploads", "intro.mov").await?;
            let live = intro
                .live_hls(2., 3)
                .retry(1, std::time::Duration::ZERO, true)
                .run(root.path().join("live"))?;
            assert_eq!(live.status, LiveStatus::Completed);
            assert_eq!((live.attempts, live.published_segments), (2, 10));
            assert_eq!(
                (live.first_sequence, live.last_sequence),
                (Some(7), Some(9))
            );
            let playlist = std::fs::read_to_string(&live.playlist)?;
            // The second attempt's discontinuity has slid out of the window.
            assert!(
                playlist.contains("#EXT-X-MEDIA-SEQUENCE:7\n#EXT-X-DISCONTINUITY-SEQUENCE:1\n"),
                "{playlist}"
            );
            Ok(())
        })
        .await
}

#[tokio::test]
async fn failing_inputs_and_destinations_fail_like_ffmpeg() -> Result<()> {
    let root = tempfile::tempdir()?;
    application(root.path())
        .scope(async || -> Result<()> {
            let ffmpeg = Ffmpeg::fake()
                .await
                .with("broken.mp4", FakeMedia::failure())
                .with(
                    "huge.mov",
                    FakeMedia::video().failing(FailurePhase::Encoding, FailureKind::Timeout),
                )
                .fail_saving_times("videos/retry.mp4", FailureKind::Signal, 1);
            for name in ["broken.mp4", "huge.mov", "intro.mov"] {
                upload(name, "not a video").await?;
            }
            let error = |result: Result<_>| match result.unwrap_err().downcast_ref::<Error>() {
                Some(Error::Process { code, .. }) => format!("exit {code:?}"),
                Some(Error::Timeout(limit)) => format!("{limit} timeout"),
                Some(Error::Interrupted { signal, .. }) => format!("signal {signal}"),
                other => panic!("unexpected error: {other:?}"),
            };

            let broken = Ffmpeg::open_disk("uploads", "broken.mp4").await?;
            assert!(!broken.is_valid());
            let encode = |input: &str, output: &str| {
                Ffmpeg::from_disk("uploads", input)
                    .and_then(|source| source.video("libx264").to_disk("videos", output))
                    .unwrap()
            };
            assert_eq!(
                error(encode("broken.mp4", "videos/broken.mp4").run().await),
                "exit Some(1)"
            );
            // An encoding failure probes successfully and fails the encoding.
            assert!(Ffmpeg::open_disk("uploads", "huge.mov").await?.is_valid());
            assert_eq!(
                error(encode("huge.mov", "videos/huge.mp4").run().await),
                "process timeout"
            );

            let retry = encode("intro.mov", "videos/retry.mp4");
            assert_eq!(error(retry.run().await), "signal 9");
            ffmpeg.assert_nothing_saved();
            retry.run().await?;
            ffmpeg.assert_saved_times("videos/retry.mp4", 1);
            Ok(())
        })
        .await
}

#[tokio::test]
async fn stray_media_capabilities_and_dropping_the_fake() -> Result<()> {
    let root = tempfile::tempdir()?;
    application(root.path())
        .scope(async || -> Result<()> {
            upload("unknown.mp4", "not a video").await?;
            upload("episode.mp3", FakeMedia::audio().duration(3600.).channels(1).bytes()).await?;
            {
                let _ffmpeg = Ffmpeg::fake()
                    .await
                    .prevent_stray_media()
                    .with_capabilities("encoders", &["h264_nvenc"])
                    .with_capabilities("hardware_accelerators", &["cuda"]);
                let error = Ffmpeg::open_disk("uploads", "unknown.mp4")
                    .await?
                    .probe()
                    .unwrap_err();
                assert_eq!(
                    error.to_string(),
                    "Attempted to read [unknown.mp4] on the [uploads] disk without a matching fake input"
                );
                // A file with the fake's bytes describes itself without a pattern.
                let episode = Ffmpeg::open_disk("uploads", "episode.mp3").await?.probe()?;
                assert_eq!(episode.duration(), Some(3600.));
                assert_eq!(
                    episode.audio().unwrap().get("channels"),
                    Some(&serde_json::json!(1))
                );

                let report = laravel::resolve::<MediaService>().await?.doctor().await?;
                assert!(report.encoders.iter().any(|name| name == "h264_nvenc"));
                assert!(report.encoders.iter().any(|name| name == "libx264"));
                assert_eq!(report.hardware_accelerators, ["cuda"]);
            }
            // Without the fake, the engine starts the configured binaries again.
            let error = Ffmpeg::open_disk("uploads", "episode.mp3")
                .await?
                .probe()
                .unwrap_err();
            assert!(matches!(error, Error::Io(_)), "{error}");
            Ok(())
        })
        .await
}

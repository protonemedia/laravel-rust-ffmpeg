#![cfg(feature = "laravel")]

use laravel::config::{Env, filesystems::LocalDisk};
use laravel::{Application, Result, queue, storage};
use laravel_rust_ffmpeg::Ffmpeg;
use laravel_rust_ffmpeg::laravel::{
    DiskPath, ExportJob, FfmpegServiceProvider, JobResult, LaravelConfig, MediaService,
};
use std::path::Path;

fn application(root: &Path, default_disk: &str) -> Application {
    let root = root.to_owned();
    Application::configure()
        .replace_env(Env::from_iter([
            ("APP_KEY", "12345678901234567890123456789012"),
            ("QUEUE_CONNECTION", "sync"),
            ("FFMPEG_RESULTS_DISK", "receipts"),
            ("FILESYSTEM_DISK", default_disk),
            ("CACHE_STORE", "memory"),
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

#[tokio::test]
async fn validates_paths_and_recipes_without_resolving_disks_or_opening_the_input() -> Result<()> {
    let root = tempfile::tempdir()?;
    let app = application(root.path(), "uploads");
    app.scope(async || -> Result<()> {
        let service = laravel::resolve::<MediaService>().await?;
        assert!(service.from_disk("uploads", "../other.mov").is_err());
        assert!(Ffmpeg::from_disk("uploads", "../other.mov").is_err());
        let source = || service.from_disk("worker-input", "lesson.mov");
        assert!(source()?.to("lesson.mov").is_err());
        assert!(service.from_default("../other.mov").is_err());
        assert!(
            source()?
                .encode(|o| o)
                .to_disk("videos", "../escaped.mp4")
                .is_err()
        );
        assert!(
            source()?
                .encode(|o| o)
                .to_disk("worker-input", "lesson.mov")
                .is_err()
        );
        assert!(
            source()?
                .encode(|o| o)
                .to_disk("videos", "index.m3u8")
                .is_err()
        );
        assert!(
            source()?
                .crf(20.0)
                .video_bitrate("2M")
                .to_disk("videos", "bad.mp4")
                .is_err()
        );
        assert!(
            source()?
                .crf(20.0)
                .encode(|out| out.video_bitrate("2M"))
                .to("bad.mp4")
                .is_err()
        );
        assert!(
            source()?
                .burn_subtitles("local.srt")
                .to("captioned.mp4")
                .is_err()
        );
        let jobs = queue::fake();
        let pending = source()?
            .encode(|out| out.video("libx264").audio("aac"))
            .to_disk("worker-output", "encoded/lesson.mp4")?
            .dispatch();
        let id = pending.on_queue("custom").await?;
        let pushed = jobs.pushed::<ExportJob>();
        assert_eq!(pushed.len(), 1);
        assert_eq!(pushed[0].id(), id);
        assert_eq!(pushed[0].queue(), "custom");
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_named_disk_plan_resolves_the_registered_service_only_when_run() -> Result<()> {
    let plan = Ffmpeg::from_disk("uploads", "lesson.mov")?
        .video("libx264")
        .to("encoded/lesson.mp4")?;
    let app = Application::configure().create();
    app.scope(async || -> Result<()> {
        let error = plan.run().await.unwrap_err();
        assert!(error.to_string().contains("MediaService"), "{error}");
        Ok(())
    })
    .await
}

#[tokio::test]
async fn the_same_plan_renders_from_storage_immediately_and_on_the_queue() -> Result<()> {
    let root = tempfile::tempdir()?;
    let fixture = root.path().join("source.mkv");
    Ffmpeg::default().run(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=64x48:r=8:d=0.5",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=330:duration=0.5",
            "-c:v",
            "ffv1",
            "-c:a",
            "pcm_s16le",
            fixture.to_str().unwrap(),
        ]
        .map(str::to_owned),
    )?;
    let app = application(root.path(), "uploads");
    app.scope(async || -> Result<()> {
        let plan = Ffmpeg::from_disk("uploads", "source.mkv")?
            .video("libx264")
            .crf(23.0)
            .audio("aac")
            .width(32)
            .to_disk("videos", "lessons/encoded.mp4")?;
        let input = storage::disk("uploads")?;
        assert!(!input.exists("source.mkv").await?);
        input.put("source.mkv", std::fs::read(&fixture)?).await?;
        let staged = Ffmpeg::open_default("source.mkv").await?;
        assert!(
            staged
                .path()
                .canonicalize()?
                .starts_with(root.path().canonicalize()?)
        );
        assert!(staged.is_valid());

        let destination = DiskPath::new("videos", "lessons/encoded.mp4")?;
        let direct = plan.run().await?;
        assert_eq!(direct.files(), std::slice::from_ref(&destination));
        let check_streams = async || -> Result<()> {
            let probe = Ffmpeg::open_disk(&destination.disk, &destination.path)
                .await?
                .probe()?;
            let video = probe.video().unwrap();
            assert_eq!(video.width().zip(video.height()), Some((32, 24)));
            assert_eq!(video.codec(), Some("h264"));
            assert_eq!(probe.audio().and_then(|stream| stream.codec()), Some("aac"));
            Ok(())
        };
        check_streams().await?;
        direct.delete().await?;

        let id = plan.queue().await?;
        let Some(JobResult::Completed { result, .. }) = Ffmpeg::result(id).await? else {
            panic!("expected a completed export receipt");
        };
        assert_eq!(result.files(), direct.files());
        check_streams().await?;
        Ok(())
    })
    .await
}

#[tokio::test]
async fn captures_the_default_disk_for_both_keys_before_a_worker_runs() -> Result<()> {
    let root = tempfile::tempdir()?;
    let app = application(root.path(), "uploads");
    let job = app
        .scope(async || -> Result<ExportJob> {
            Ok(Ffmpeg::from_default("tone.wav")?
                .audio("flac")
                .to("encoded/tone.flac")?
                .into_job())
        })
        .await?;
    let worker = application(root.path(), "videos");
    worker
        .scope(async || -> Result<()> {
            assert_eq!(laravel::config().filesystems.default, "videos");
            let source = root.path().join("tone.wav");
            Ffmpeg::default().run(
                &[
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=duration=0.1",
                    source.to_str().unwrap(),
                ]
                .map(str::to_owned),
            )?;
            let uploads = storage::disk("uploads")?;
            uploads.put("tone.wav", std::fs::read(source)?).await?;
            job.dispatch_sync().await?;
            assert!(uploads.exists("encoded/tone.flac").await?);
            assert!(!storage::disk("videos")?.exists("encoded/tone.flac").await?);
            Ok(())
        })
        .await
}

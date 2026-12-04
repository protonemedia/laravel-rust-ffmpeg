#![cfg(feature = "laravel")]
use ::laravel::config::{Env, filesystems::LocalDisk};
use ::laravel::{Application, Result, storage};
use laravel_ffmpeg::laravel::composition_recipe::{
    CompositionJob, CompositionOutput, CompositionPlan, Overlay, Resource, ResourceFilter,
};
use laravel_ffmpeg::laravel::{
    DiskPath, DiskPublicationError, ExportJob, FfmpegServiceProvider, JobResult, LaravelConfig,
    MediaService,
};
use laravel_ffmpeg::{
    Ffmpeg,
    export::{Output, OutputRecipe},
};
use std::path::Path;

fn app(root: &Path) -> Application {
    let root = root.to_path_buf();
    Application::configure()
        .replace_env(Env::from_iter([
            (
                "APP_KEY",
                "base64:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
            ),
            ("QUEUE_CONNECTION", "sync"),
            ("FFMPEG_RESULTS_DISK", "receipts"),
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
            for name in ["inputs", "media", "audio", "receipts"] {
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
fn fixture(path: &Path) -> Result<Vec<u8>> {
    Ffmpeg::default().run(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=60x40:r=12:d=1",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=300:duration=1",
            "-c:v",
            "ffv1",
            "-c:a",
            "pcm_s16le",
            "-metadata",
            "title=Lecture",
            path.to_str().unwrap(),
        ]
        .map(str::to_owned),
    )?;
    Ok(std::fs::read(path)?)
}

#[tokio::test]
async fn queue_encodes_two_inputs_and_writes_two_independent_disk_destinations() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let app = app(tmp.path());
    let first = fixture(&tmp.path().join("source.mkv"))?;
    app.scope(async || -> Result<()> {
        let input = storage::disk("inputs")?;
        input.put("recording.mkv", first.as_slice()).await?;
        input.put("other.mkv", first).await?;
        let video = location("media", "exports/same-name.mkv");
        let audio = location("audio", "exports/same-name.mkv");
        let p = CompositionPlan::new(location("inputs", "recording.mkv"))
            .input(location("inputs", "other.mkv"))
            .filter_complex("[0:v][1:v]hstack=inputs=2[wide]")
            .output(
                CompositionOutput::new(
                    video.clone(),
                    OutputRecipe::new(|o| o.video("ffv1").without_metadata(true))?,
                )
                .map("[wide]"),
            )
            .output(
                CompositionOutput::new(audio.clone(), OutputRecipe::new(|o| o.audio("pcm_s16le"))?)
                    .map("1:a:0"),
            );
        let frozen = serde_json::to_string(&CompositionJob::new(p.clone())?)?;
        assert!(!frozen.contains("recording.mkv"));
        let _: CompositionJob = serde_json::from_str(&frozen)?;
        let service = ::laravel::resolve::<MediaService>().await?;
        let id = p.queue().await?;
        let Some(JobResult::Completed { result, .. }) = service.result(id).await? else {
            panic!("missing queue receipt")
        };
        assert_eq!(result.output, video);
        assert_eq!(result.files, vec![video.clone(), audio.clone()]);
        let v = service.open(&video).await?.media;
        let a = service.open(&audio).await?.media;
        let (v, a) = ::laravel::task::spawn_blocking(move || {
            Ok::<_, laravel_ffmpeg::Error>((v.probe()?, a.probe()?))
        })
        .await??;
        assert_eq!(v.video().unwrap().width(), Some(120));
        assert_eq!(v.streams.len(), 1);
        assert_eq!(v.tag("title"), None);
        assert_eq!(a.tag("title"), Some("Lecture"));
        assert!(a.has_audio());
        assert!(!a.has_video());
        Ok(())
    })
    .await
}

#[tokio::test]
async fn queue_fakes_read_the_destinations_of_queued_plans() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    app(tmp.path())
        .scope(async || -> Result<()> {
            let queue = ::laravel::queue::fake();
            Ffmpeg::from_disk("inputs", "lesson.mkv")?
                .video("ffv1")
                .to_disk("media", "lessons/encoded.mkv")?
                .queue()
                .await?;
            CompositionPlan::new(location("inputs", "lesson.mkv"))
                .output(
                    CompositionOutput::new(
                        location("audio", "lessons/audio.wav"),
                        OutputRecipe::new(|o| o.audio("pcm_s16le"))?,
                    )
                    .map("0:a:0"),
                )
                .queue()
                .await?;
            queue.assert_pushed_where::<ExportJob>(|job| {
                job.plan().input() == &location("inputs", "lesson.mkv")
                    && job.plan().output() == &location("media", "lessons/encoded.mkv")
            });
            queue.assert_pushed_where::<CompositionJob>(|job| {
                job.plan().inputs() == [location("inputs", "lesson.mkv")]
                    && job.plan().outputs()[0].destination()
                        == &location("audio", "lessons/audio.wav")
            });
            Ok(())
        })
        .await
}

#[tokio::test]
async fn resource_staging_and_partial_disk_publication_report_owned_files() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let app = app(tmp.path());
    let first = fixture(&tmp.path().join("source.mkv"))?;
    app.scope(async || -> Result<()> {
        let source = location("inputs", "original.mkv");
        let lut = location("inputs", "color.cube");
        let input = storage::disk("inputs")?;
        input.put(&source.path, first).await?;
        input
            .put(
                &lut.path,
                b"LUT_3D_SIZE 2\n0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n"
                    .as_slice(),
            )
            .await?;
        let video = location("media", "output/lesson.mkv");
        let second = location("media", "blocked/audio.flac");
        storage::disk("media")?
            .put("blocked", b"existing object".as_slice())
            .await?;
        let plan = CompositionPlan::new(source.clone())
            .resource("look", Resource::File { path: lut })?
            .output(
                CompositionOutput::new(
                    video.clone(),
                    OutputRecipe::new(|o| o.video("ffv1").audio("copy"))?,
                )
                .filter(ResourceFilter::Lut3d {
                    name: "look".into(),
                }),
            )
            .output(CompositionOutput::new(
                second.clone(),
                OutputRecipe::new(|o| o.audio("flac"))?,
            ));
        let err = plan.run().await.unwrap_err();
        let err = err
            .downcast_ref::<DiskPublicationError>()
            .expect("disk publication error");
        assert_eq!(err.destination, second);
        assert_eq!(err.published, vec![video.clone()]);
        assert!(storage::disk("media")?.exists(&video.path).await?);
        let same_input = CompositionPlan::new(source.clone()).output(CompositionOutput::new(
            source,
            OutputRecipe::new(|o| o.video("ffv1"))?,
        ));
        assert!(same_input.validate().is_err());
        Ok(())
    })
    .await
}

#[test]
fn restores_validates_resource_paths_graphs_and_duplicate_outputs() -> Result<()> {
    let dst = location("media", "preview.mp4");
    let out = CompositionOutput::new(dst, OutputRecipe::new(|o| o.video("libx264"))?);
    let src = location("inputs", "lesson.mkv");
    let p = CompositionPlan::new(src.clone()).output(out.clone());
    let value = serde_json::to_value(&p)?;
    let _: CompositionPlan = serde_json::from_value(value.clone())?;
    let mut bad = value;
    bad["inputs"][0]["path"] = serde_json::json!("../private");
    assert!(serde_json::from_value::<CompositionPlan>(bad).is_err());
    assert!(
        p.clone()
            .filter_complex("movie=worker-local.mp4")
            .validate()
            .is_err()
    );
    assert!(p.clone().output(out).validate().is_err());
    assert!(
        p.watermark(Overlay::new(location("inputs", "logo.png")))
            .validate()
            .is_ok()
    );
    assert!(
        CompositionPlan::new(src)
            .cover_art(location("inputs", "art.jpg"))?
            .output(Output::default().to(location("media", "song.mp3"))?)
            .validate()
            .is_ok()
    );
    Ok(())
}

#[tokio::test]
async fn queued_resource_filters_preserve_their_order_before_and_after_the_recipe() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let bytes = fixture(&dir.path().join("source.mkv"))?;
    app(dir.path())
        .scope(async || -> Result<()> {
            let disk = storage::disk("inputs")?;
            disk.put("source.mkv", bytes).await?;
            let mut plan = CompositionPlan::new(location("inputs", "source.mkv"));
            for (name, rgb) in [("blue", "0 0 1"), ("red", "1 0 0")] {
                let path = location("inputs", &format!("{name}.cube"));
                disk.put(
                    &path.path,
                    format!("LUT_3D_SIZE 2\n{}", format!("{rgb}\n").repeat(8)),
                )
                .await?;
                plan = plan.resource(name, Resource::File { path })?;
            }
            let lut = |name: &str| ResourceFilter::Lut3d { name: name.into() };
            let output = |name: &str| {
                Output::default()
                    .video("ffv1")
                    .grayscale()
                    .without_audio()
                    .to_disk("media", name)
            };
            let legacy = output("after.mkv")?.filter(lut("red"));
            let saved = serde_json::to_value(&legacy)?;
            assert!(saved.get("before_filters").is_none());
            let restored: CompositionOutput = serde_json::from_value(saved)?;
            plan = plan
                .output(
                    output("before.mkv")?
                        .before_filters(lut("blue"))
                        .before_filters(lut("red")),
                )
                .output(restored);
            let service = laravel::resolve::<MediaService>().await?;
            let id = service.queue_composition(plan).await?;
            assert!(matches!(
                service.result(id).await?,
                Some(JobResult::Completed { .. })
            ));
            for (name, expected) in [("before.mkv", [76i16; 3]), ("after.mkv", [255, 0, 0])] {
                let staged = service.open(&location("media", name)).await?;
                let rgb = Ffmpeg::default()
                    .run(
                        &[
                            "-i",
                            staged.path().to_str().unwrap(),
                            "-map",
                            "0:v:0",
                            "-frames:v",
                            "1",
                            "-vf",
                            "scale=1:1,format=rgb24",
                            "-f",
                            "rawvideo",
                            "-",
                        ]
                        .map(str::to_owned),
                    )?
                    .stdout;
                assert_eq!(rgb.len(), 3);
                assert!(
                    rgb.iter()
                        .zip(expected)
                        .all(|(&x, y)| (i16::from(x) - y).abs() <= 3),
                    "{name}: {rgb:?}"
                );
            }
            Ok(())
        })
        .await
}

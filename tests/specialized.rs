#![cfg(feature = "laravel")]

use laravel::config::{Env, filesystems::LocalDisk};
use laravel::{Application, Result, storage};
use laravel_rust_ffmpeg::Ffmpeg;
use laravel_rust_ffmpeg::laravel::{
    DiskPath, DiskPublicationError, FfmpegServiceProvider, LaravelConfig, MediaService,
};
use std::fs;
use std::path::Path;
use std::time::Duration;

fn key(disk: &str, path: &str) -> DiskPath {
    DiskPath::new(disk, path).unwrap()
}

fn app(root: &Path) -> Result<Application> {
    let root = root.to_path_buf();
    fs::create_dir(root.join("work"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Count only renders. Fixture generation and FFprobe calls use the actual binaries.
        let wrapper = root.join("ffmpeg-tracked");
        fs::write(
            &wrapper,
            r#"#!/bin/sh
if [ "$1" != "-version" ]; then
    echo render >> "$(dirname "$0")/invocations"
fi
exec "${FFMPEG_BINARIES:-ffmpeg}" "$@"
"#,
        )?;
        fs::set_permissions(wrapper, fs::Permissions::from_mode(0o700))?;
    }
    Ok(Application::configure()
        .replace_env(Env::from_iter([("FFMPEG_RESULTS_DISK", "local")]))
        .with_providers(|providers| {
            providers.add(FfmpegServiceProvider);
        })
        .with_config(move |cfg, _| {
            let integration = cfg.section_mut::<LaravelConfig>();
            integration.engine.temporary_files_root = root.join("work");
            #[cfg(unix)]
            {
                integration.engine.ffmpeg = root.join("ffmpeg-tracked");
            }
            cfg.filesystems
                .add_disk("local", LocalDisk::new(root.join("local")));
        })
        .create())
}

fn fixture(root: &Path) -> Result<Vec<u8>> {
    let path = root.join("fixture.mkv");
    Ffmpeg::default().run(
        &[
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
            path.to_str().unwrap(),
        ]
        .map(str::to_owned),
    )?;
    Ok(fs::read(path)?)
}

#[tokio::test]
async fn publishes_results_and_returns_the_measurements_from_the_same_run() -> Result<()> {
    let root = tempfile::tempdir()?;
    let bytes = fixture(root.path())?;
    app(root.path())?
        .scope(async || -> Result<()> {
            let disk = storage::fake("s3")?;
            disk.put("original.mkv", bytes).await?;
            let media = laravel::resolve::<MediaService>().await?;
            let source = key("s3", "original.mkv");

            let output = key("s3", "data/lesson.json");
            let result = media
                .waveform_peaks(&source, &output, 256, |peaks| {
                    peaks.buckets(20).mono(true).clip(0.25, Some(0.75))
                })
                .await?;
            assert_eq!(result.export.output, output);
            assert_eq!(result.export.bytes, disk.size(&output.path).await?);
            assert_eq!(result.export.artifacts.files()[0].path, output);
            assert_eq!(result.peaks.frames, 36000);
            assert_eq!(result.peaks.bucket_count, 20);
            let object: serde_json::Value = serde_json::from_slice(&disk.get(&output.path).await?)?;
            assert_eq!(object, serde_json::to_value(&result.peaks)?);
            #[cfg(unix)]
            assert_eq!(
                fs::read_to_string(root.path().join("invocations"))?
                    .lines()
                    .count(),
                1
            );

            let output = key("s3", "audio/normalized.mka");
            let result = media
                .normalize_loudness(&source, &output, |loudness| {
                    loudness.targets(-18., -2., 7.).audio_codec("pcm_s24le")
                })
                .await?;
            assert_eq!(
                result.export.files.as_slice(),
                std::slice::from_ref(&output)
            );
            assert!(result.measurement.input_integrated.is_some());
            assert!(
                result
                    .normalization
                    .output_integrated
                    .is_some_and(|db| (db + 18.).abs() < 0.6)
            );
            assert_eq!(result.requested_mode, "linear");
            assert!(matches!(result.actual_mode(), "dynamic" | "linear"));
            assert_eq!(result.sample_rate, 48000);
            let staged = media.open(&output).await?;
            assert_eq!(
                staged.media.probe()?.audio().and_then(|s| s.codec()),
                Some("pcm_s24le")
            );
            #[cfg(unix)]
            assert_eq!(
                fs::read_to_string(root.path().join("invocations"))?
                    .lines()
                    .count(),
                4
            );
            drop(staged);
            assert!(fs::read_dir(root.path().join("work"))?.next().is_none());
            Ok(())
        })
        .await
}

#[tokio::test]
async fn publishes_sibling_sheets_before_their_cue_file_and_reports_partial_transfers() -> Result<()>
{
    let root = tempfile::tempdir()?;
    let bytes = fixture(root.path())?;
    app(root.path())?
        .scope(async || -> Result<()> {
            let input = storage::fake("s3")?;
            let images = storage::fake("public")?;
            input.put("source.mkv", bytes).await?;
            let service = laravel::resolve::<MediaService>().await?;
            let source = key("s3", "source.mkv");
            let cue = key("public", "cues/lesson.vtt");
            let pattern = key("public", "sheets/lesson-%02d.jpg");
            let result = service
                .storyboard(&source, &pattern, &cue, 0.25, |board| {
                    board.grid(2, 1).spacing(2, 1).resize(32, 24)
                })
                .await?;
            assert_eq!(result.output, cue);
            assert_eq!(
                result.files,
                [
                    key("public", "sheets/lesson-01.jpg"),
                    key("public", "sheets/lesson-02.jpg"),
                    key("public", "sheets/lesson-03.jpg"),
                    cue.clone()
                ]
            );
            for (file, artifact) in result.files.iter().zip(result.artifacts.files()) {
                assert_eq!(&artifact.path, file);
                assert_eq!(artifact.bytes, images.size(&file.path).await?);
            }
            assert_eq!(result.files.len(), result.artifacts.files().len());
            let text = String::from_utf8(images.get(&cue.path).await?.to_vec())?;
            assert!(text.contains("../sheets/lesson-01.jpg#xywh=2,2,32,24"));
            assert!(text.contains("../sheets/lesson-03.jpg#xywh="));
            let blocked = key("public", "old/lesson.vtt");
            images.make_directory(&blocked.path).await?;
            let pattern = key("public", "other/sheet-%d.jpg");
            let error = service
                .storyboard(&source, &pattern, &blocked, 0.5, |b| b.grid(1, 1))
                .await
                .unwrap_err();
            let partial = error.downcast_ref::<DiskPublicationError>().unwrap();
            assert_eq!(partial.destination, blocked);
            assert_eq!(
                partial.published,
                [
                    key("public", "other/sheet-1.jpg"),
                    key("public", "other/sheet-2.jpg"),
                    key("public", "other/sheet-3.jpg")
                ]
            );
            for file in &partial.published {
                images.assert_exists(&file.path).await;
            }
            Ok(())
        })
        .await
}

#[tokio::test]
async fn rejects_source_collisions_and_invalid_output_keys_before_any_publication() -> Result<()> {
    let root = tempfile::tempdir()?;
    let bytes = fixture(root.path())?;
    app(root.path())?
        .scope(async || -> Result<()> {
            let disk = storage::fake("s3")?;
            let service = laravel::resolve::<MediaService>().await?;
            // The second sheet would overwrite the source. FFprobe recognizes the input by its bytes.
            let source = key("s3", "sheets/2.jpg");
            disk.put(&source.path, bytes.clone()).await?;
            let cue = key("s3", "cues/lesson.vtt");
            let pattern = key("s3", "sheets/%d.jpg");
            let error = service
                .storyboard(&source, &pattern, &cue, 0.5, |b| b.grid(1, 1))
                .await
                .unwrap_err();
            assert!(error.to_string().contains("overwrite its input"), "{error}");
            assert_eq!(disk.get(&source.path).await?.as_ref(), &bytes);
            disk.assert_missing("sheets/1.jpg").await;
            disk.assert_missing(&cue.path).await;
            assert!(
                service
                    .storyboard(&source, &key("public", "%d.png"), &cue, 1., |b| b)
                    .await
                    .is_err()
            );
            assert!(
                service
                    .storyboard(&source, &key("s3", "no-placeholder.png"), &cue, 1., |b| b)
                    .await
                    .is_err()
            );
            assert!(
                service
                    .waveform_peaks(&source, &key("s3", "bad.wav"), 256, |p| p)
                    .await
                    .is_err()
            );
            assert!(
                service
                    .normalize_loudness(&source, &key("s3", "bundle.m3u8"), |n| n)
                    .await
                    .is_err()
            );
            assert!(fs::read_dir(root.path().join("work"))?.next().is_none());
            Ok(())
        })
        .await
}

#[tokio::test]
async fn dropping_a_specialized_export_releases_its_workspace_without_publishing() -> Result<()> {
    let root = tempfile::tempdir()?;
    let bytes = fixture(root.path())?;
    app(root.path())?
        .scope(async || -> Result<()> {
            let disk = storage::fake("s3")?;
            disk.put("source.mkv", bytes).await?;
            let (ready, receive) = tokio::sync::oneshot::channel();
            let (release, wait) = std::sync::mpsc::channel();
            let service = laravel::resolve::<MediaService>().await?;
            let worker = laravel::task::spawn(async move {
                service
                    .waveform_peaks(
                        &key("s3", "source.mkv"),
                        &key("s3", "peaks.json"),
                        256,
                        move |p| {
                            ready.send(()).unwrap();
                            wait.recv_timeout(Duration::from_secs(5)).unwrap();
                            p
                        },
                    )
                    .await
            });
            tokio::time::timeout(Duration::from_secs(5), receive).await??;
            worker.abort();
            assert!(worker.await.unwrap_err().is_cancelled());
            release.send(())?;
            tokio::time::timeout(Duration::from_secs(5), async {
                while fs::read_dir(root.path().join("work"))
                    .unwrap()
                    .next()
                    .is_some()
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await?;
            disk.assert_missing("peaks.json").await;
            Ok(())
        })
        .await
}

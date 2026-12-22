#![cfg(feature = "laravel")]

use laravel::Application;
use laravel::config::{Env, filesystems::LocalDisk};
use laravel::queue::Job;
use laravel::stream::TryStreamExt;
use laravel::testing::{MakesConsoleRequests, RunsJobs};
use laravel::time::ToSpan;
use laravel::{Result, db, event, storage};
use laravel_ffmpeg::export::OutputRecipe;
use laravel_ffmpeg::laravel::{
    DiskPath, DiskPublicationError, ExportEvent, ExportJob, ExportOperation, ExportPlan,
    ExportState, FfmpegServiceProvider, JobResult, LaravelConfig, MediaService, VideoRendition,
};
use laravel_ffmpeg::{ArtifactRole, ExportResult, Ffmpeg};
use serde_json::json;
use std::fs;
use std::path::Path;
use std::time::Duration;

fn application(root: &Path, events: bool) -> Application {
    let root = root.to_owned();
    Application::configure()
        .replace_env(Env::from_iter([
            ("APP_KEY", "12345678901234567890123456789012"),
            ("QUEUE_CONNECTION", "sync"),
            ("FFMPEG_QUEUE", "conversions"),
            ("FFMPEG_RESULTS_DISK", "receipts"),
        ]))
        .with_providers(|providers| {
            providers.add(FfmpegServiceProvider);
        })
        .with_config(move |config, _| {
            let integration = config.section_mut::<LaravelConfig>();
            integration.engine.temporary_files_root = root.clone();
            integration.enable_events = events;
            config
                .filesystems
                .add_disk("receipts", LocalDisk::new(root.join("receipts")));
        })
        .create()
}

fn location(disk: &str, key: &str) -> DiskPath {
    DiskPath::new(disk, key).unwrap()
}

fn sample(root: &Path) -> Result<Vec<u8>> {
    let path = root.join("fixture.mkv");
    let args = [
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
    .map(str::to_owned);
    Ffmpeg::default().run(&args)?;
    Ok(fs::read(path)?)
}

#[test]
fn restored_jobs_validate_paths_operations_and_portable_settings() -> Result<()> {
    for path in [
        "",
        "/tmp/input",
        "C:\\video.mkv",
        "../video",
        "a//b",
        "a/./b",
        "a/../b",
        "https://host/file",
        "pipe:0",
        "a/.laravel-storage-temp",
    ] {
        assert!(DiskPath::new("disk", path).is_err(), "{path:?}");
    }
    let input = location("s3", "incoming/video.mkv");
    let output = location("public", "encoded/video.mp4");
    let plan = ExportPlan::new(input.clone(), output.clone())?;
    let recipe = OutputRecipe::new(|output| {
        output
            .resize(Some(32), Some(24))
            .video("libx264")
            .audio("aac")
    })?;
    let frame = ExportPlan::for_operation(
        input.clone(),
        location("s3", "frame.jpg"),
        ExportOperation::Frame {
            at: 0.25,
            size: Some([10, 12]),
        },
    )?;
    serde_json::from_slice::<ExportPlan>(&serde_json::to_vec(&frame)?)?;
    let value = serde_json::to_value(plan.with_recipe(recipe)?)?;
    assert!(value["recipe"].is_object());
    serde_json::from_value::<ExportPlan>(value.clone())?;
    for (field, invalid) in [
        ("input", json!({"disk":"s3","path":"../movie"})),
        ("video_codec", json!("-option")),
        ("operation", json!({"type":"frame","at":-1.0})),
        ("recipe", json!({"options":["-i","pipe:0"]})),
    ] {
        let mut bad = value.clone();
        bad[field] = invalid;
        assert!(
            serde_json::from_value::<ExportPlan>(bad).is_err(),
            "{field}"
        );
    }
    let legacy = json!({"input":input,"output":output,"video_codec":"libx264","audio_codec":"aac"});
    serde_json::from_value::<ExportPlan>(legacy)?;
    assert!(ExportPlan::new(input.clone(), input.clone()).is_err());
    assert!(
        ExportPlan::for_operation(
            input,
            output,
            ExportOperation::Storyboard {
                interval: 0.0,
                grid: [1, 1],
                size: [64, 48],
            }
        )
        .is_err()
    );
    assert_eq!(ExportJob::options().tries, Some(1));
    assert_eq!(ExportJob::options().timeout.unwrap().as_secs(), 3630);
    assert_eq!(ExportJob::options().backoff[0].as_secs(), 0);
    Ok(())
}

#[tokio::test]
async fn provider_supports_framework_environment_overrides_and_doctor() -> Result<()> {
    let env = Env::from_iter([
        ("FFMPEG_BINARIES", "/tools/ffmpeg"),
        ("FFPROBE_BINARIES", "/tools/ffprobe"),
        ("FFMPEG_TIMEOUT", "21"),
        ("FFMPEG_ENABLE_EVENTS", "off"),
    ]);
    let config = LaravelConfig::from_env(&env);
    assert_eq!(config.engine.ffmpeg, Path::new("/tools/ffmpeg"));
    assert_eq!(config.engine.ffprobe, Path::new("/tools/ffprobe"));
    assert_eq!(config.engine.timeout, Some(Duration::from_secs(21)));
    assert!(!config.enable_events);

    let root = tempfile::tempdir()?;
    let app = application(root.path(), true);
    let engine = app.resolve::<Ffmpeg>().await;
    assert!(std::ptr::eq(&*engine, &*app.resolve::<Ffmpeg>().await));
    assert_eq!(engine.config.temporary_files_root, root.path());
    app.command("ffmpeg:doctor --json --encoder aac --protocol file")
        .await
        .assert_successful()
        .assert_output_contains("\"versions\"")
        .assert_output_contains("\"missing\"");
    app.command("ffmpeg:doctor --require-encoder unavailable_test_encoder")
        .await
        .assert_failed()
        .assert_error_output_contains("unavailable_test_encoder");
    Ok(())
}

#[tokio::test]
async fn fake_remote_input_survives_the_staging_handle_and_rejects_manifests() -> Result<()> {
    let root = tempfile::tempdir()?;
    let app = application(root.path(), true);
    app.scope(async || -> Result<()> {
        let remote = storage::fake("s3")?;
        let source = location("s3", "incoming/no extension");
        let body = vec![0x51; 9 * 1024 * 1024];
        remote.put(&source.path, body.as_slice()).await?;
        let service = laravel::resolve::<MediaService>().await?;
        let staged = service.open(&source).await?;
        let path = staged.path().to_owned();
        let media = staged.media.clone();
        drop(staged);
        assert_eq!(fs::read(&path)?, body);
        drop(media);
        assert!(!path.exists());
        for (name, content) in [
            ("incoming/file.M3U8", "ordinary bytes"),
            ("incoming/file.mpd", "ordinary bytes"),
            ("incoming/file.ffconcat", "ordinary bytes"),
            ("incoming/file.mp4", "#EXTM3U\n"),
            ("incoming/file.mkv", "ffconcat version 1.0\n"),
            ("no-extension", "<?xml version=\"1.0\"?>\n<MPD >"),
        ] {
            remote.put(name, content).await?;
            assert!(service.open(&location("s3", name)).await.is_err(), "{name}");
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn queue_runs_restored_recipes_reports_progress_and_persists_results_across_applications()
-> Result<()> {
    let root = tempfile::tempdir()?;
    let bytes = sample(root.path())?;
    let app = application(root.path(), true);
    let (id, result) = app
        .scope(async || -> Result<_> {
            let remote = storage::fake("s3")?;
            let public = storage::fake("public")?;
            let events = event::fake().only::<ExportEvent>();
            remote.put("input.mkv", bytes).await?;
            let output = location("public", "exports/small.mkv");
            let recipe = OutputRecipe::new(|output| {
                output
                    .resize(Some(32), Some(24))
                    .video("ffv1")
                    .audio("pcm_s16le")
            })?;
            let plan =
                ExportPlan::from_recipe(location("s3", "input.mkv"), output.clone(), recipe)?;
            let service = laravel::resolve::<MediaService>().await?;
            {
                let queue = laravel::queue::fake();
                let id = service.queue(plan.clone()).await?;
                let pushes = queue.pushed::<ExportJob>();
                assert_eq!(pushes.len(), 1);
                assert_eq!(pushes[0].id(), id);
                assert_eq!(pushes[0].queue(), "conversions");
                assert!(service.result(id).await?.is_none());
            }
            let id = plan.queue().await?;
            let receipt = service.result(id).await?.unwrap();
            let JobResult::Completed { attempt, result } = &receipt else {
                panic!("expected completion")
            };
            assert_eq!(*attempt, 1);
            assert_eq!(result.files, vec![output.clone()]);
            assert_eq!(result.bytes, public.size(&output.path).await?);
            let probe = service.open(&output).await?.media.probe()?;
            assert_eq!(probe.video().unwrap().width(), Some(32));
            assert_eq!(probe.video().unwrap().height(), Some(24));
            let states = events.dispatched::<ExportEvent>();
            assert!(matches!(
                states.first().unwrap().state,
                ExportState::Starting
            ));
            assert!(
                states
                    .iter()
                    .any(|e| matches!(e.state, ExportState::Progress(_)))
            );
            assert!(matches!(
                states.last().unwrap().state,
                ExportState::Completed(_)
            ));
            assert!(states.iter().all(|e| {
                e.attempt
                    .is_some_and(|run| run.job_id == id && run.number == 1)
            }));
            Ok((id, receipt))
        })
        .await?;
    let restarted = application(root.path(), false);
    restarted
        .scope(async || -> Result<()> {
            assert_eq!(
                laravel::resolve::<MediaService>().await?.result(id).await?,
                Some(result)
            );
            Ok(())
        })
        .await
}

#[tokio::test]
async fn frame_failure_keeps_previous_output_and_a_later_worker_attempt_can_finish() -> Result<()> {
    let root = tempfile::tempdir()?;
    let bytes = sample(root.path())?;
    let app = application(root.path(), true);
    app.scope(async || -> Result<()> {
        let output = storage::fake("s3")?;
        let input = storage::fake("local")?;
        let events = event::fake().only::<ExportEvent>();
        let plan = ExportPlan::for_operation(
            location("local", "source.mkv"),
            location("s3", "poster.png"),
            ExportOperation::Frame {
                at: 0.0,
                size: Some([24, 16]),
            },
        )?;
        output.put("poster.png", "old").await?;
        let job = ExportJob::new(plan);
        app.job(job.clone()).await.assert_failed();
        output.assert_contents("poster.png", "old").await;
        events.assert_dispatched_where::<ExportEvent>(|e| {
            matches!(e.state, ExportState::Failed { .. })
        });
        // A sync dispatch runs Laravel's terminal failure hook, unlike the single-attempt helper.
        let service = laravel::resolve::<MediaService>().await?;
        assert!(job.clone().dispatch_sync().await.is_err());
        let failed_event = events.dispatched::<ExportEvent>().pop().unwrap();
        let id = failed_event.attempt.unwrap().job_id;
        assert_eq!(
            service.result(id).await?,
            Some(JobResult::Failed {
                attempt: 1,
                output: location("s3", "poster.png"),
                published: vec![]
            })
        );
        input.put("source.mkv", bytes).await?;
        app.job(job).attempt(2).await.assert_succeeded();
        assert!(output.get("poster.png").await?.starts_with(b"\x89PNG"));
        events.assert_dispatched_where::<ExportEvent>(|e| {
            matches!(e.state, ExportState::Completed(_)) && e.attempt.unwrap().number == 2
        });
        Ok(())
    })
    .await
}

#[tokio::test]
async fn bundle_publication_validates_every_path_before_replacing_the_entry() -> Result<()> {
    let root = tempfile::tempdir()?;
    let app = application(root.path(), true);
    app.scope(async || -> Result<()> {
        let remote = storage::fake("s3")?;
        let service = laravel::resolve::<MediaService>().await?;
        let output = location("s3", "video/index.m3u8");
        remote.put(&output.path, "old").await?;
        let stage = tempfile::tempdir()?;
        let entry = stage.path().join("index.m3u8");
        let child = stage.path().join("child.ts");
        let outside = root.path().join("outside.ts");
        fs::write(&entry, "new")?;
        fs::write(&child, "segments")?;
        fs::write(&outside, "foreign")?;
        for paths in [
            vec![entry.clone(), child.clone(), outside],
            vec![child.clone()],
            vec![entry.clone(), entry.clone()],
        ] {
            assert!(
                service
                    .publish(&entry, &ExportResult::new(paths), &output)
                    .await
                    .is_err()
            );
            remote.assert_contents(&output.path, "old").await;
            remote.assert_missing("video/child.ts").await;
        }
        // A storage error on a child must precede the entry write even when the entry is listed first.
        fs::create_dir(stage.path().join("blocked"))?;
        let blocked = stage.path().join("blocked/child.ts");
        fs::write(&blocked, "blocked segment")?;
        remote.put("video/blocked", "occupied").await?;
        let inventory = ExportResult::new(vec![entry.clone(), blocked]);
        assert!(service.publish(&entry, &inventory, &output).await.is_err());
        remote.assert_contents(&output.path, "old").await;
        let result = service
            .publish(
                &entry,
                &ExportResult::new(vec![entry.clone(), child]),
                &output,
            )
            .await?;
        assert_eq!(result.bytes, 11);
        assert_eq!(
            result.files,
            vec![location("s3", "video/child.ts"), output.clone()]
        );
        remote.assert_contents(&output.path, "new").await;
        Ok(())
    })
    .await
}

#[tokio::test]
async fn generated_bundles_publish_playable_child_paths_with_events_disabled() -> Result<()> {
    let root = tempfile::tempdir()?;
    let bytes = sample(root.path())?;
    let app = application(root.path(), false);
    app.scope(async || -> Result<()> {
        let remote = storage::fake("s3")?;
        let events = event::fake().only::<ExportEvent>();
        remote.put("clip.mkv", bytes).await?;
        let service = laravel::resolve::<MediaService>().await?;
        let source = location("s3", "clip.mkv");
        let operations = [
            (
                "hls/master.m3u8",
                ExportOperation::Hls {
                    segment_seconds: 0.5,
                    renditions: vec![VideoRendition {
                        name: "low".into(),
                        bitrate: 250_000,
                        size: Some([32, 24]),
                    }],
                    fmp4: false,
                },
            ),
            (
                "dash/manifest.mpd",
                ExportOperation::Dash {
                    segment_seconds: 0.5,
                    renditions: vec![VideoRendition {
                        name: "low".into(),
                        bitrate: 250_000,
                        size: Some([32, 24]),
                    }],
                    audio_bitrate: Some(64000),
                },
            ),
            (
                "board/chapters.vtt",
                ExportOperation::Storyboard {
                    interval: 0.25,
                    grid: [2, 2],
                    size: [16, 12],
                },
            ),
        ];
        for (key, operation) in operations {
            let entry = location("s3", key);
            let plan = ExportPlan::for_operation(source.clone(), entry.clone(), operation)?;
            let id = service.queue(plan).await?;
            let Some(JobResult::Completed { result, .. }) = service.result(id).await? else {
                panic!("missing completed bundle")
            };
            assert!(result.files.len() > 1);
            assert_eq!(result.files.last(), Some(&entry));
            if key.ends_with(".m3u8") {
                let inventory = &result.artifacts;
                let variant = inventory.variant("low")?;
                assert!(variant.segments().count() > 0);
                assert!(
                    variant
                        .segments()
                        .all(|file| file.path.path.ends_with(".ts"))
                );
                assert_eq!(variant.playlist().unwrap().role, ArtifactRole::Playlist);
                assert!(inventory.variant("missing").is_err());
                assert_eq!(inventory.keys().count(), 0);
                assert_eq!(inventory.files().len(), result.files().len());
                let master = inventory
                    .files()
                    .iter()
                    .find(|f| f.role == ArtifactRole::MasterPlaylist)
                    .unwrap();
                assert_eq!(master.path, entry);
                let mut total_bytes = 0;
                for file in inventory.files() {
                    assert!(result.files().contains(&file.path));
                    assert!(file.owned);
                    assert_eq!(file.path.disk, "s3");
                    assert_eq!(file.bytes, file.path.size().await?);
                    total_bytes += file.bytes;
                }
                assert_eq!(total_bytes, result.bytes);
                let descriptor = result
                    .playback
                    .expect("HLS receipt must retain its playback inventory");
                assert_eq!(descriptor.master, entry);
                laravel_ffmpeg::playback::PlaybackInventory::from_disk(descriptor)?;
            } else {
                assert!(result.playback.is_none());
            }
            let folder = key.rsplit_once('/').unwrap().0;
            let body = remote.get(key).await?;
            let text = std::str::from_utf8(&body)?;
            if key.ends_with(".mpd") {
                // DASH uses templates. All initialization/media objects share the generated prefix.
                let first = &result.files[0].path;
                let asset_dir = first
                    .strip_prefix(&format!("{folder}/"))
                    .unwrap()
                    .split('/')
                    .next()
                    .unwrap();
                assert!(text.contains(&format!("{asset_dir}/")));
            } else {
                assert!(
                    result
                        .files
                        .iter()
                        .take(result.files.len() - 1)
                        .any(|file| text
                            .contains(file.path.strip_prefix(&format!("{folder}/")).unwrap()))
                );
            }
            for file in &result.files {
                remote.assert_exists(&file.path).await;
            }
        }
        events.assert_not_dispatched::<ExportEvent>();
        Ok(())
    })
    .await
}

#[tokio::test]
async fn dropping_a_worker_stops_its_running_ffmpeg_with_events_disabled() -> Result<()> {
    let root = tempfile::tempdir()?;
    let bytes = sample(root.path())?;
    let app = application(root.path(), false);
    app.scope(async || -> Result<()> {
        let remote = storage::fake("s3")?;
        remote.put("input.mkv", bytes).await?;
        let (started, ready) = tokio::sync::oneshot::channel();
        let (stopped, cancelled) = tokio::sync::oneshot::channel();
        let service = laravel::resolve::<MediaService>().await?;
        let worker = laravel::task::spawn(async move {
            service
                .execute(
                    &location("s3", "input.mkv"),
                    &location("s3", "output.mkv"),
                    move |media, _| {
                        let args = [
                            "-re",
                            "-stream_loop",
                            "-1",
                            "-i",
                            media.local_path().unwrap().to_str().unwrap(),
                            "-t",
                            "30",
                            "-f",
                            "null",
                            "-",
                        ]
                        .map(str::to_owned);
                        started.send(()).unwrap();
                        let result = media.engine.run(&args);
                        stopped
                            .send(matches!(result, Err(laravel_ffmpeg::Error::Cancelled)))
                            .unwrap();
                        result?;
                        Ok(ExportResult::new(Vec::new()))
                    },
                )
                .await
        });
        tokio::time::timeout(Duration::from_secs(5), ready).await??;
        tokio::time::sleep(Duration::from_millis(100)).await;
        worker.abort();
        assert!(worker.await.unwrap_err().is_cancelled());
        assert!(tokio::time::timeout(Duration::from_secs(5), cancelled).await??);
        remote.assert_missing("output.mkv").await;
        Ok(())
    })
    .await
}

#[tokio::test]
async fn gif_waveform_and_peak_recipes_execute_after_serialization() -> Result<()> {
    let root = tempfile::tempdir()?;
    let bytes = sample(root.path())?;
    let app = application(root.path(), false);
    app.scope(async || -> Result<()> {
        let disk = storage::fake("s3")?;
        disk.put("clip.mkv", bytes).await?;
        let source = location("s3", "clip.mkv");
        let service = laravel::resolve::<MediaService>().await?;
        for (name, operation, signature) in [
            (
                "preview.gif",
                ExportOperation::Gif {
                    width: 32,
                    fps: 4.0,
                },
                &b"GIF"[..],
            ),
            (
                "wave.png",
                ExportOperation::Waveform { size: [128, 32] },
                &b"\x89PNG"[..],
            ),
            (
                "peaks.json",
                ExportOperation::WaveformPeaks {
                    samples_per_bucket: 1024,
                },
                &b"{"[..],
            ),
        ] {
            let plan = ExportPlan::for_operation(source.clone(), location("s3", name), operation)?;
            let id = service.queue(plan).await?;
            assert!(matches!(
                service.result(id).await?,
                Some(JobResult::Completed { .. })
            ));
            assert!(disk.get(name).await?.starts_with(signature), "{name}");
        }
        Ok(())
    })
    .await
}

mod queue_tables {
    laravel::queue::tables!();
}

async fn queue_and_inspect_encrypted_exports() -> Result<laravel::queue::JobId> {
    storage::fake("s3")?;
    storage::fake("public")?;
    db::transaction(async |tx| queue_tables::migrate(tx).await).await?;
    let options = ExportJob::options();
    assert_eq!(options.tries, Some(4));
    assert_eq!(options.timeout.unwrap().as_secs(), 48);
    assert_eq!(
        options
            .backoff
            .iter()
            .map(|delay| delay.as_secs())
            .collect::<Vec<_>>(),
        [12, 24, 60]
    );
    let db = db::default_connection()?;
    let secret = "PRIVATE_PAYLOAD_SENTINEL";
    let plan = ExportPlan::from_recipe(
        location("s3", &format!("{secret}/input.mp4")),
        location("public", "movie.mp4"),
        OutputRecipe::new(|output| output.video("libx264").metadata("title", secret))?,
    )?;
    let job = ExportJob::new(plan.clone());
    let serialized = serde_json::to_value(&job)?;
    assert!(!serialized.to_string().contains(secret));
    let ciphertext = serialized["plan"].as_str().unwrap();
    let recovered: ExportPlan = laravel::crypt::decrypt(ciphertext)?;
    assert!(recovered.input().path.contains(secret));
    assert!(serde_json::from_value::<ExportJob>(json!({"plan":plan})).is_err());
    let mut malformed = serde_json::to_value(&plan)?;
    malformed["input"]["path"] = json!("../bad");
    let sealed = laravel::crypt::encrypt(malformed)?;
    assert!(serde_json::from_value::<ExportJob>(json!({"plan":sealed})).is_err());

    job.clone().dispatch().await?;
    laravel::resolve::<MediaService>()
        .await?
        .queue(plan.clone())
        .await?;
    let hls = ExportPlan::for_operation(
        plan.input().clone(),
        location("public", "adaptive/index.m3u8"),
        ExportOperation::Hls {
            segment_seconds: 0.5,
            renditions: vec![VideoRendition {
                name: "low".into(),
                bitrate: 250_000,
                size: Some([32, 24]),
            }],
            fmp4: false,
        },
    )?;
    laravel::queue::chain((job, ExportJob::new(hls)))
        .on_connection("database")
        .on_queue("encoding")
        .await?;
    let count = db
        .query("SELECT COUNT(*) FROM jobs WHERE queue = 'encoding'")
        .scalar::<i64>()
        .await?;
    assert_eq!(count, Some(3));
    let leaked = db.query("SELECT COUNT(*) FROM jobs WHERE payload LIKE '%PRIVATE_PAYLOAD_SENTINEL%' OR payload LIKE '%libx264%'").scalar::<i64>().await?;
    assert_eq!(leaked, Some(0));
    let raw = db
        .query("SELECT payload FROM jobs ORDER BY id DESC LIMIT 1")
        .scalar::<String>()
        .await?
        .unwrap();
    let raw: serde_json::Value = serde_json::from_str(&raw)?;
    let first = &raw["data"];
    assert!(first["plan"].is_string());
    serde_json::from_value::<ExportJob>(first.clone())?;
    let next = &raw["chain"]["jobs"][0]["data"];
    assert!(next["plan"].is_string());
    serde_json::from_value::<ExportJob>(next.clone())?;
    let frame = ExportPlan::for_operation(
        plan.input().clone(),
        location("public", "posters/frame.png"),
        ExportOperation::Frame {
            at: 0.25,
            size: Some([32, 24]),
        },
    )?;
    Ok(ExportJob::new(frame)
        .dispatch()
        .on_queue("retry")
        .await?
        .unwrap())
}

#[tokio::test]
async fn encrypted_jobs_use_the_worker_policy_and_keep_plans_out_of_sqlite_payloads() -> Result<()>
{
    use laravel::config::database::ConnectionConfig;
    let root = tempfile::tempdir()?;
    let database = format!(
        "sqlite://{}?mode=rwc",
        root.path().join("jobs.sqlite").display()
    );
    let storage_root = root.path().to_owned();
    let app = Application::configure()
        .replace_env(Env::from_iter([
            ("APP_KEY", "12345678901234567890123456789012"),
            ("FFMPEG_QUEUE_CONNECTION", "database"),
            ("FFMPEG_QUEUE", "encoding"),
            ("FFMPEG_QUEUE_TRIES", "4"),
            ("FFMPEG_QUEUE_BACKOFF", "12, 24, 60"),
            ("FFMPEG_TIMEOUT", "18"),
            ("QUEUE_CONNECTION", "sync"),
        ]))
        .with_providers(|providers| {
            providers.add(FfmpegServiceProvider);
        })
        .with_config(move |config, _| {
            config
                .filesystems
                .add_disk("local", LocalDisk::new(storage_root.join("receipts")));
            config.database.default = "primary".into();
            config
                .database
                .connections
                .insert("primary".into(), ConnectionConfig::new(database));
        })
        .create();
    let retry_id = app.scope(queue_and_inspect_encrypted_exports).await?;
    let run_worker = "queue:work database --queue=retry --max-jobs=1 --stop-when-empty --sleep=0";
    app.command(run_worker).await.assert_successful();
    let fixture = sample(root.path())?;
    app.scope(async || -> Result<()> {
        let db = db::default_connection()?;
        let attempts = db
            .query("SELECT attempts FROM jobs WHERE queue = 'retry'")
            .scalar::<i64>()
            .await?;
        assert_eq!(attempts, Some(1));
        assert!(
            laravel::resolve::<MediaService>()
                .await?
                .result(retry_id)
                .await?
                .is_none()
        );
        let available = db
            .query("SELECT available_at FROM jobs WHERE queue = 'retry'")
            .scalar::<laravel::time::Timestamp>()
            .await?
            .unwrap();
        let created = db
            .query("SELECT created_at FROM jobs WHERE queue = 'retry'")
            .scalar::<laravel::time::Timestamp>()
            .await?
            .unwrap();
        assert!(available.as_second() - created.as_second() >= 12);
        storage::disk("s3")?
            .put("PRIVATE_PAYLOAD_SENTINEL/input.mp4", fixture)
            .await?;
        db.query("UPDATE jobs SET available_at = created_at WHERE queue = 'retry'")
            .statement()
            .await?;
        Ok(())
    })
    .await?;
    app.command(run_worker).await.assert_successful();
    app.scope(async || -> Result<()> {
        assert!(matches!(
            laravel::resolve::<MediaService>()
                .await?
                .result(retry_id)
                .await?,
            Some(JobResult::Completed { attempt: 2, .. })
        ));
        Ok(())
    })
    .await?;
    app.command("queue:work database --queue=encoding --stop-when-empty --sleep=0")
        .await
        .assert_successful();
    app.scope(async || -> Result<()> {
        assert!(
            storage::disk("public")?
                .get("posters/frame.png")
                .await?
                .starts_with(b"\x89PNG")
        );
        assert!(
            storage::disk("public")?
                .get("adaptive/index.m3u8")
                .await?
                .starts_with(b"#EXTM3U")
        );
        Ok(())
    })
    .await?;
    let unlimited = Application::configure()
        .replace_env(Env::default())
        .with_providers(|p| {
            p.add(FfmpegServiceProvider);
        })
        .with_config(|config, _| {
            config.section_mut::<LaravelConfig>().engine.timeout = None;
        })
        .create();
    unlimited
        .scope(async || {
            assert_eq!(
                Duration::from(ExportJob::options().timeout.unwrap()),
                Duration::MAX
            );
        })
        .await;
    Ok(())
}

#[tokio::test]
async fn partial_publication_reports_the_written_children_in_events_and_terminal_receipts()
-> Result<()> {
    let root = tempfile::tempdir()?;
    let bytes = sample(root.path())?;
    application(root.path(), true)
        .scope(async || -> Result<()> {
            let disk = storage::fake("s3")?;
            let events = event::fake().only::<ExportEvent>();
            disk.put("clip.mkv", bytes).await?;
            // Children can be written beside this directory, but replacing the directory with a file fails.
            disk.make_directory("board/chapters.vtt").await?;
            let output = location("s3", "board/chapters.vtt");
            let plan = ExportPlan::for_operation(
                location("s3", "clip.mkv"),
                output.clone(),
                ExportOperation::Storyboard {
                    interval: 0.25,
                    grid: [2, 2],
                    size: [16, 12],
                },
            )?;
            let error = ExportJob::new(plan).dispatch_sync().await.unwrap_err();
            let partial = error
                .downcast_ref::<DiskPublicationError>()
                .expect("typed publication error");
            assert_eq!(partial.destination, output);
            assert!(!partial.published.is_empty());
            for child in &partial.published {
                disk.assert_exists(&child.path).await;
            }
            let failure = events.dispatched::<ExportEvent>().pop().unwrap();
            let ExportState::Failed { published, .. } = &failure.state else {
                panic!("expected failed event");
            };
            assert_eq!(*published, partial.published);
            let id = failure.attempt.unwrap().job_id;
            assert_eq!(
                laravel::resolve::<MediaService>().await?.result(id).await?,
                Some(JobResult::Failed {
                    attempt: 1,
                    output,
                    published: partial.published.clone(),
                })
            );
            Ok(())
        })
        .await
}

#[tokio::test]
async fn generated_file_helpers_resolve_the_registered_disk_and_delete_only_the_inventory()
-> Result<()> {
    let root = tempfile::tempdir()?;
    application(root.path(), false)
        .scope(async || -> Result<()> {
            let disk = storage::fake("s3")?;
            let folder = tempfile::tempdir()?;
            let entry = folder.path().join("index.m3u8");
            let segment = folder.path().join("segment.ts");
            fs::write(&entry, "manifest")?;
            fs::write(&segment, "segment")?;
            disk.put("archive/keep.ts", "unrelated").await?;
            let output = location("s3", "archive/index.m3u8");
            let result = laravel::resolve::<MediaService>()
                .await?
                .publish(
                    &entry,
                    &ExportResult::new(vec![entry.clone(), segment]),
                    &output,
                )
                .await?;
            assert_eq!(output.size().await?, 8);
            let read = output.read_stream().await?;
            assert_eq!(read.metadata.size, 8);
            assert_eq!(
                read.stream.try_collect::<Vec<_>>().await?.concat(),
                b"manifest"
            );
            assert!(output.url().await?.contains("archive/index.m3u8"));
            assert!(
                output
                    .temporary_url(5.minutes())
                    .await?
                    .contains("expires=")
            );
            assert_eq!(
                result.files(),
                &[location("s3", "archive/segment.ts"), output.clone()]
            );
            result.delete().await?;
            for file in result.files() {
                disk.assert_missing(&file.path).await;
            }
            disk.assert_contents("archive/keep.ts", "unrelated").await;
            Ok(())
        })
        .await
}

#[tokio::test]
async fn legacy_disk_receipts_list_and_delete_their_recorded_files() -> Result<()> {
    use laravel_ffmpeg::laravel::DiskExportResult;

    let root = tempfile::tempdir()?;
    application(root.path(), false)
        .scope(async || -> Result<()> {
            let disk = storage::fake("s3")?;
            let entry = location("s3", "legacy/master.m3u8");
            let segment = location("s3", "legacy/part.ts");
            disk.put(&entry.path, "master").await?;
            disk.put(&segment.path, "segment").await?;
            disk.put("legacy/unrelated.ts", "keep").await?;
            let restored: DiskExportResult = serde_json::from_value(json!({
                "output": entry,
                "bytes": 13,
                "files": [segment, entry]
            }))?;
            assert!(restored.artifacts.is_empty());
            assert_eq!(restored.files(), &[segment.clone(), entry.clone()]);
            restored.delete().await?;
            disk.assert_missing(&entry.path).await;
            disk.assert_missing(&segment.path).await;
            disk.assert_contents("legacy/unrelated.ts", "keep").await;
            Ok(())
        })
        .await
}

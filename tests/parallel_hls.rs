#![cfg(feature = "laravel")]

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::time::Duration;

use laravel::config::{Env, database::ConnectionConfig, filesystems::LocalDisk};
use laravel::queue::{self, Job, Queueable, job};
use laravel::stream::TryStreamExt;
use laravel::testing::MakesConsoleRequests;
use laravel::{Application, Result, db, event, storage};
use laravel_ffmpeg::laravel::{DiskPath, FfmpegServiceProvider, LaravelConfig};
use laravel_ffmpeg::parallel_hls::{
    EncodeHlsGroup, FinalizeParallelHls, ParallelExport, ParallelHls, ParallelHlsFinished,
    ParallelHlsJob, ParallelHlsResult,
};
use laravel_ffmpeg::playback::PlaybackInventory;
use laravel_ffmpeg::streaming::{HlsVariant, Presentation, Rendition};
use laravel_ffmpeg::{ArtifactRole, Ffmpeg};

mod queue_tables {
    laravel::queue::tables!();
}
mod cache_tables {
    laravel::cache::tables!();
}

fn application(root: &Path) -> Application {
    app_with_timeout(root, Some(Duration::from_secs(3600)))
}

fn app_with_timeout(root: &Path, timeout: Option<Duration>) -> Application {
    let dir = root.to_path_buf();
    Application::configure()
        .replace_env(Env::default())
        .with_providers(|providers| {
            providers.add(FfmpegServiceProvider);
        })
        .with_config(move |config, _| {
            config.app.key = Some("0123456789abcdef0123456789abcdef".into());
            let integration = config.section_mut::<LaravelConfig>();
            integration.engine.timeout = timeout;
            integration.queue_tries = 3;
            integration.queue_backoff = vec![Duration::ZERO];
            integration.engine.temporary_files_root = dir.clone();
            integration.results_disk = "receipts".into();
            integration.queue = Some("conversions".into());
            integration.queue_connection = Some("database".into());
            for disk in ["uploads", "keys", "receipts"] {
                config
                    .filesystems
                    .add_disk(disk, LocalDisk::new(dir.join(disk)));
            }
            config
                .filesystems
                .add_disk("media", LocalDisk::new(dir.join("media")).public());
            config
                .filesystems
                .add_disk("public-alias", LocalDisk::new(dir.join("media/hidden")));
            config.database.default = "primary".into();
            config.database.connections.insert(
                "primary".into(),
                ConnectionConfig::new(format!(
                    "sqlite://{}?mode=rwc",
                    dir.join("queue.sqlite").display()
                )),
            );
            config.cache.default = "database".into();
        })
        .create()
}

async fn setup(root: &Path) -> Result<Application> {
    let app = application(root);
    app.scope(async || {
        db::transaction(async |tx| {
            queue_tables::migrate(tx).await?;
            cache_tables::migrate(tx).await
        })
        .await
    })
    .await?;
    let key = root.join("uploads/lesson.mkv");
    fs::create_dir_all(key.parent().unwrap())?;
    Ffmpeg::default().run(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=96x64:r=12:d=1",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=450:sample_rate=48000:duration=1",
            "-c:v",
            "ffv1",
            "-c:a",
            "pcm_s16le",
            key.to_str().unwrap(),
        ]
        .map(str::to_owned),
    )?;
    Ok(app)
}

fn plan() -> ParallelHls {
    ParallelHls::new(
        DiskPath::new("uploads", "lesson.mkv").unwrap(),
        DiskPath::new("media", "lessons/master.m3u8").unwrap(),
        0.5,
    )
}

fn two_groups() -> ParallelHls {
    plan()
        .variant(HlsVariant::new("small", 90000).resize(48, 32))
        .variant(HlsVariant::new("large", 160000))
}

#[derive(Queueable)]
struct Downstream;

#[job]
impl Downstream {
    async fn handle(self) -> Result<()> {
        storage::disk("receipts")?.put("downstream", "ran").await
    }
}

async fn work(app: &Application, options: &str) {
    app.command(&format!(
        "queue:work database --queue=conversions --sleep=0 {options}"
    ))
    .await
    .assert_successful();
}

async fn duplicate_next(app: &Application) -> Result<()> {
    app.scope(async || {
        db::default_connection()?
            .query(
                "INSERT INTO jobs (queue, payload, attempts, available_at, created_at)
             SELECT queue, payload, 0, available_at, created_at FROM jobs ORDER BY id LIMIT 1",
            )
            .statement()
            .await?;
        Ok(())
    })
    .await
}

async fn outcome(app: &Application, export: &ParallelExport) -> Result<ParallelHlsResult> {
    app.scope(async || Ok(export.result().await?.expect("terminal export receipt")))
        .await
}

#[tokio::test]
async fn the_bus_groups_transitive_renditions_and_routes_independent_jobs() -> Result<()> {
    let dir = tempfile::tempdir()?;
    application(dir.path())
        .scope(async || {
            let fake = queue::fake();
            let workflow = plan()
                .variant(HlsVariant::new("first", 90000).audio_group("main"))
                .variant(HlsVariant::new("second", 140000).subtitle_group("captions"))
                .variant(
                    HlsVariant::new("bridge", 220000)
                        .audio_group("main")
                        .subtitle_group("captions"),
                )
                .variant(HlsVariant::new("separate", 250000).subtitle_group("main"))
                .rendition(Rendition::audio("main", "English", "0:a:0"))
                .rendition(Rendition::subtitles("captions", "English", "0:s:0"))
                .rendition(Rendition::subtitles("main", "French", "0:s:1"));
            let dispatched = workflow.dispatch().await?;
            let batches = fake.batches();
            assert_eq!(batches.len(), 1);
            let batch = &batches[0];
            assert_eq!(Some(batch.id()), dispatched.batch_id());
            assert_eq!(batch.jobs().len(), 2);
            assert_eq!(batch.connection(), Some("database"));
            assert_eq!(batch.queue(), Some("conversions"));
            let first = batch.jobs().get::<EncodeHlsGroup>(0).unwrap();
            assert_eq!(
                first
                    .variants()
                    .iter()
                    .map(|v| v.name.as_str())
                    .collect::<Vec<_>>(),
                ["first", "second", "bridge"]
            );
            assert_eq!(
                batch.jobs().get::<EncodeHlsGroup>(1).unwrap().variants()[0].name,
                "separate"
            );
            assert!(
                plan()
                    .variant(HlsVariant::new("v", 12000))
                    .rendition(Rendition::audio("unused", "English", "0:a"))
                    .pending()
                    .is_err()
            );
            assert!(
                plan()
                    .variant(HlsVariant::new("v", 12000).subtitle_group("unknown"))
                    .pending()
                    .is_err()
            );
            fake.assert_nothing_pushed();
            Ok(())
        })
        .await
}

#[tokio::test]
async fn separate_workers_encode_each_group_and_redelivery_reuses_its_committed_inventory()
-> Result<()> {
    let dir = tempfile::tempdir()?;
    let app = setup(dir.path()).await?;
    let export = app
        .scope(async || {
            let pending = two_groups().encrypt().pending()?;
            let export = pending.export().clone();
            queue::chain(pending.job())
                .then(Downstream)
                .on_connection("database")
                .on_queue("conversions")
                .await?;
            Ok::<_, laravel::Error>(export)
        })
        .await?;
    let other_worker = application(dir.path());
    work(&app, "--max-jobs=1 --stop-when-empty").await; // Start the chain's batch.
    duplicate_next(&app).await?;
    tokio::join!(
        Box::pin(work(&other_worker, "--max-jobs=1 --stop-when-empty")),
        Box::pin(work(&app, "--max-jobs=1 --stop-when-empty")),
    );
    assert!(!dir.path().join("media").join(export.master().path).exists());
    fs::remove_file(dir.path().join("uploads/lesson.mkv"))?;
    work(&other_worker, "--max-jobs=1 --stop-when-empty").await; // Duplicate first member, with its input already gone.
    assert!(!dir.path().join("receipts/downstream").exists());
    duplicate_next(&app).await?; // Redeliver the finalizer after it removed the private inventories.
    work(&app, "--stop-when-empty").await;

    let result = outcome(&other_worker, &export).await?;
    let ParallelHlsResult::Completed {
        ref master,
        ref files,
        ref playback,
    } = result
    else {
        panic!("{result:?}");
    };
    let root = dir.path().join("media/lessons");
    PlaybackInventory::from_disk(playback.clone())?;
    let physical = dir.path().join("media").join(&master.path);
    assert_eq!(&playback.master, master);
    assert_eq!(playback.locations.len(), 2);
    let master_text = fs::read_to_string(&physical)?;
    for v in ["small", "large"] {
        assert!(master_text.contains(&format!("STABLE-VARIANT-ID=\"{v}\"")));
    }
    for (logical, key) in &playback.locations {
        assert_eq!(key.disk, "receipts");
        assert!(files.contains(key));
        assert_eq!(
            fs::metadata(dir.path().join(&key.disk).join(&key.path))?.len(),
            16
        );
        assert!(!root.join(logical).exists());
    }
    assert_eq!(
        files.len(),
        files
            .iter()
            .map(|f| (&f.disk, &f.path))
            .collect::<BTreeSet<_>>()
            .len()
    );
    assert!(fs::read_to_string(&physical)?.contains("laravel-ffmpeg/queued/"));
    assert!(!root.join("master.m3u8").exists());
    assert!(
        !dir.path()
            .join(format!(
                "receipts/laravel-ffmpeg/queued/{}/inventories/0.json",
                export.id()
            ))
            .exists()
    );
    assert!(dir.path().join("receipts/downstream").exists());
    app.scope(async || {
        let count = db::default_connection()?
            .query("SELECT COUNT(*) FROM failed_jobs")
            .scalar::<i64>()
            .await?;
        assert_eq!(count, Some(0));
        result.delete_files().await?;
        result.delete_files().await?;
        assert_eq!(
            serde_json::to_value(export.result().await?.unwrap())?,
            serde_json::to_value(&result)?
        );
        export.forget_result().await?;
        assert!(export.result().await?.is_none());
        Ok::<_, laravel::Error>(())
    })
    .await?;
    assert!(!physical.exists());
    Ok(())
}

#[tokio::test]
async fn a_failed_variant_blocks_the_master_and_chain_and_reports_all_owned_files() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let app = setup(dir.path()).await?;
    let export = app
        .scope(async || {
            storage::disk("media")?
                .put("lessons/master.m3u8", "previous export")
                .await?;
            let mut bad = HlsVariant::new("broken", 120000);
            bad.video_codec = Some("no_such_hls_encoder".into());
            let pending = plan()
                .variant(HlsVariant::new("good", 90000))
                .variant(bad)
                .encrypt()
                .pending()?;
            let export = pending.export().clone();
            pending.chain().then(Downstream).await?;
            Ok::<_, laravel::Error>(export)
        })
        .await?;
    let events = app.scope(async || event::fake()).await;
    work(&app, "--stop-when-empty").await;
    let result = outcome(&app, &export).await?;
    assert!(matches!(result, ParallelHlsResult::Failed { .. }));
    events.assert_dispatched_where::<ParallelHlsFinished>(|e| {
        e.export.id() == export.id() && e.result.files() == result.files()
    });
    assert!(
        result
            .files()
            .iter()
            .any(|f| f.disk == "receipts" && f.path.ends_with(".key"))
    );
    assert!(
        result
            .files()
            .iter()
            .any(|f| f.disk == "receipts" && f.path.ends_with("/inventories/0.json"))
    );
    assert!(!dir.path().join("media").join(export.master().path).exists());
    assert!(!dir.path().join("receipts/downstream").exists());
    app.scope(async || result.delete_files().await).await?;
    for file in result.files() {
        assert!(!dir.path().join(&file.disk).join(&file.path).exists());
    }
    assert_eq!(
        fs::read(dir.path().join("media/lessons/master.m3u8"))?,
        b"previous export"
    );
    Ok(())
}

#[tokio::test]
async fn cancelling_a_native_batch_after_one_member_keeps_that_members_cleanup_inventory()
-> Result<()> {
    let dir = tempfile::tempdir()?;
    let app = setup(dir.path()).await?;
    let dispatched = app.scope(async || two_groups().dispatch().await).await?;
    work(&app, "--max-jobs=1 --stop-when-empty").await;
    app.scope(async || dispatched.cancel().await).await?;
    work(&app, "--stop-when-empty").await;
    let result = outcome(&app, &dispatched.export).await?;
    assert!(matches!(result, ParallelHlsResult::Cancelled { .. }));
    assert!(
        result
            .files()
            .iter()
            .any(|f| f.path.ends_with("small.m3u8"))
    );
    assert!(
        !result
            .files()
            .iter()
            .any(|f| f.path.ends_with("large.m3u8"))
    );
    assert!(
        !dir.path()
            .join("media")
            .join(dispatched.export.master().path)
            .exists()
    );
    app.scope(async || result.delete_files().await).await
}

#[tokio::test]
async fn each_parallel_job_resolves_the_worker_timeout_from_laravels_media_configuration() {
    let dir = tempfile::tempdir().unwrap();
    for (limit, expected) in [
        (
            Some(Duration::from_millis(125_500)),
            Duration::from_millis(155_500),
        ),
        (None, Duration::MAX),
    ] {
        app_with_timeout(dir.path(), limit)
            .scope(async || {
                for options in [
                    ParallelHlsJob::options(),
                    EncodeHlsGroup::options(),
                    FinalizeParallelHls::options(),
                ] {
                    assert_eq!(options.timeout.map(Duration::from), Some(expected));
                    assert_eq!(options.tries, Some(3));
                    assert_eq!(Duration::from(options.backoff[0]), Duration::ZERO);
                }
            })
            .await;
    }
}

#[tokio::test]
async fn private_key_artifacts_only_reach_the_private_named_disk() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let app = setup(dir.path()).await?;
    let export = app
        .scope(async || {
            let _media = storage::fake("media")?;
            let _keys = storage::fake("keys")?;
            assert!(two_groups().encrypt().key_disk("media").pending().is_err());
            assert!(
                two_groups()
                    .encrypt()
                    .key_disk("public-alias")
                    .pending()
                    .is_err()
            );
            Ok::<_, laravel::Error>(
                two_groups()
                    .encrypt()
                    .key_disk("keys")
                    .dispatch()
                    .await?
                    .export,
            )
        })
        .await?;
    work(&app, "--stop-when-empty").await;
    let result = outcome(&app, &export).await?;
    let inventory = result
        .artifacts()
        .expect("completed receipt retains its artifact metadata");
    let small = inventory.variant("small")?;
    let large = inventory.variant("large")?;
    assert!(small.playlist().is_some() && large.playlist().is_some());
    assert!(small.segments().count() > 0);
    assert!(large.segments().count() > 0);
    assert!(
        small
            .segments()
            .all(|s| large.segments().all(|l| l.path != s.path))
    );
    assert!(small.files().all(|f| f.role != ArtifactRole::Key));
    assert_eq!(inventory.keys().count(), 2);
    assert!(
        inventory
            .keys()
            .all(|k| k.path.disk == "keys" && k.bytes == 16 && k.owned)
    );
    assert_eq!(inventory.files().len(), result.files().len());
    app.scope(async || -> Result<()> {
        for file in inventory.files() {
            assert!(result.files().contains(&file.path));
            assert!(file.owned);
            assert_eq!(file.bytes, file.path.size().await?);
        }
        Ok(())
    })
    .await?;
    let ParallelHlsResult::Completed {
        playback, files, ..
    } = result
    else {
        panic!("expected successful encrypted export")
    };
    app.scope(async || {
        let public = storage::disk("media")?;
        let keys = storage::disk("keys")?;
        let public_paths: Vec<String> = public.all_files("").try_collect().await?;
        assert!(public_paths.iter().all(|p| !p.ends_with(".key")));
        assert_eq!(playback.locations.len(), 2);
        for (logical, key) in &playback.locations {
            assert_eq!(key.disk, "keys");
            assert!(files.contains(key));
            assert!(public.missing(&format!("lessons/{logical}")).await?);
            let bytes = keys.get(&key.path).await?;
            assert_eq!(bytes.len(), 16);
            for name in &public_paths {
                assert!(
                    !public
                        .get(name)
                        .await?
                        .windows(16)
                        .any(|chunk| chunk == bytes.as_ref())
                );
            }
        }
        PlaybackInventory::from_disk(playback)?;
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_failed_finalizer_can_resume_from_private_inventories_after_storage_is_repaired()
-> Result<()> {
    let dir = tempfile::tempdir()?;
    let app = setup(dir.path()).await?;
    let dispatched = app.scope(async || two_groups().dispatch().await).await?;
    work(&app, "--max-jobs=2 --stop-when-empty").await;
    let path = app
        .scope(async || {
            let files: Vec<String> = storage::disk("media")?
                .all_files("lessons")
                .try_collect()
                .await?;
            Ok::<_, laravel::Error>(
                files
                    .into_iter()
                    .find(|f| f.ends_with("/large.m3u8"))
                    .unwrap(),
            )
        })
        .await?;
    let path = dir.path().join("media").join(path);
    let playlist = fs::read(&path)?;
    fs::remove_file(&path)?;
    fs::remove_file(dir.path().join("uploads/lesson.mkv"))?;
    work(&app, "--stop-when-empty").await;
    let failed = outcome(&app, &dispatched.export).await?;
    assert!(matches!(failed, ParallelHlsResult::Failed { .. }));
    assert_eq!(
        failed
            .files()
            .iter()
            .filter(|p| p.path.contains("/inventories/"))
            .count(),
        2
    );
    assert!(
        !dir.path()
            .join("media")
            .join(dispatched.export.master().path)
            .exists()
    );
    fs::write(&path, playlist)?;
    app.command("queue:retry all").await.assert_successful();
    work(&app, "--stop-when-empty").await;
    let ParallelHlsResult::Completed { master, files, .. } =
        outcome(&app, &dispatched.export).await?
    else {
        panic!("expected finalizer retry to succeed")
    };
    let p = Presentation::open(dir.path().join("media").join(master.path))?;
    assert_eq!(
        p.select_variants(&["small", "large"])?.files().count(),
        files.len()
    );
    Ok(())
}

#[tokio::test]
async fn a_single_connected_group_uses_one_job_and_preserves_nested_playlist_uris() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let app = setup(dir.path()).await?;
    let dispatched = app
        .scope(async || {
            let mut v = HlsVariant::new("small", 90000).audio_group("main");
            v.paths.playlist = Some("small streams/video.m3u8".into());
            v.paths.segments = Some("chunks/small-%06d.ts".into());
            plan()
                .variant(v)
                .variant(HlsVariant::new("large", 140000).audio_group("main"))
                .rendition(Rendition::audio("main", "English", "0:a:0"))
                .dispatch()
                .await
        })
        .await?;
    assert!(dispatched.batch_id().is_none());
    work(&app, "--max-jobs=1 --stop-when-empty").await;
    let ParallelHlsResult::Completed { master, files, .. } =
        outcome(&app, &dispatched.export).await?
    else {
        panic!("expected single group success")
    };
    assert!(
        files
            .iter()
            .any(|f| f.path.ends_with("small streams/video.m3u8"))
    );
    let entry = dir.path().join("media").join(master.path);
    assert!(fs::read_to_string(&entry)?.contains("small%20streams/video.m3u8"));
    assert_eq!(
        Presentation::open(entry)?
            .select_variants(&["small", "large"])?
            .files()
            .count(),
        files.len()
    );
    Ok(())
}

#[tokio::test]
async fn the_queue_encrypts_coordinators_members_finalizers_and_failure_callbacks() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let app = setup(dir.path()).await?;
    fn open(field: &serde_json::Value) -> Result<serde_json::Value> {
        let encrypted = field.as_str().expect("single encrypted queue field");
        let value = laravel::crypt::decrypt(encrypted)?;
        assert!(laravel::crypt::decrypt::<serde_json::Value>(&format!("!{encrypted}")).is_err());
        Ok(value)
    }
    app.scope(async || {
        let pending = two_groups().pending()?;
        queue::chain(pending.job())
            .on_connection("database")
            .on_queue("conversions")
            .await?;
        let payload = db::default_connection()?
            .query("SELECT payload FROM jobs")
            .scalar::<String>()
            .await?
            .unwrap();
        assert!(!payload.contains("lesson.mkv"));
        assert!(!payload.contains("master.m3u8"));
        let payload: serde_json::Value = serde_json::from_str(&payload)?;
        assert_eq!(
            open(&payload["data"]["plan"])?["encoding"]["inputs"][0]["path"],
            "lesson.mkv"
        );
        Ok::<_, laravel::Error>(())
    })
    .await?;
    work(&app, "--max-jobs=1 --stop-when-empty").await;
    app.scope(async || {
        let db = db::default_connection()?;
        let member = db
            .query("SELECT payload FROM jobs ORDER BY id LIMIT 1")
            .scalar::<String>()
            .await?
            .unwrap();
        assert!(!member.contains("lesson.mkv"));
        assert!(!member.contains("libx264"));
        let member: serde_json::Value = serde_json::from_str(&member)?;
        assert_eq!(
            open(&member["data"]["plan"])?["group"]["variants"][0]["name"],
            "small"
        );
        let options = db
            .query("SELECT options FROM job_batches")
            .scalar::<String>()
            .await?
            .unwrap();
        assert!(!options.contains("master.m3u8"));
        let options: serde_json::Value = serde_json::from_str(&options)?;
        assert_eq!(
            options["finally"][0]["callback"],
            "laravel_rust_ffmpeg::parallel_hls::ParallelBatchFinished"
        );
        for data in [
            &options["finally"][0]["data"],
            &options["continuation"]["chain"]["jobs"][0]["data"],
        ] {
            assert_eq!(
                open(&data["export"])?["output"]["path"],
                "lessons/master.m3u8"
            );
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn redelivered_coordinators_elect_one_batch_to_publish_and_continue() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let app = setup(dir.path()).await?;
    let export = app
        .scope(async || {
            let pending = two_groups().pending()?;
            let export = pending.export().clone();
            queue::chain(pending.job())
                .then(Downstream)
                .on_connection("database")
                .on_queue("conversions")
                .await?;
            Ok::<_, laravel::Error>(export)
        })
        .await?;
    duplicate_next(&app).await?;
    work(&app, "--stop-when-empty").await;
    assert!(matches!(
        outcome(&app, &export).await?,
        ParallelHlsResult::Completed { .. }
    ));
    app.scope(async || {
        let db = db::default_connection()?;
        assert_eq!(
            db.query("SELECT COUNT(*) FROM job_batches")
                .scalar::<i64>()
                .await?,
            Some(2)
        );
        assert_eq!(
            db.query("SELECT COUNT(*) FROM job_batches WHERE cancelled_at IS NOT NULL")
                .scalar::<i64>()
                .await?,
            Some(1)
        );
        assert_eq!(
            db.query("SELECT COUNT(*) FROM failed_jobs")
                .scalar::<i64>()
                .await?,
            Some(0)
        );
        assert!(storage::disk("receipts")?.exists("downstream").await?);
        Ok(())
    })
    .await
}

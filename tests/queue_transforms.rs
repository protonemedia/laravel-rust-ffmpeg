#![cfg(feature = "laravel")]

use laravel::config::{Env, filesystems::LocalDisk};
use laravel::{Application, Result, storage};
use laravel_rust_ffmpeg::Ffmpeg;
use laravel_rust_ffmpeg::export::Track;
use laravel_rust_ffmpeg::laravel::transform_recipe::{LoudnessSettings, MixSettings};
use laravel_rust_ffmpeg::laravel::{
    DiskPath, ExportOperation, ExportPlan, FfmpegServiceProvider, JobResult, LaravelConfig,
    MediaService, TransformRecipe,
};
use serde_json::json;
use std::fs;

fn key(disk: &str, path: &str) -> DiskPath {
    DiskPath::new(disk, path).unwrap()
}

fn plan(
    input: DiskPath,
    output: DiskPath,
    recipe: TransformRecipe,
) -> laravel_rust_ffmpeg::Result<ExportPlan> {
    ExportPlan::for_operation(input, output, ExportOperation::Transform { recipe })
}

#[test]
fn restores_decimal_scalars_and_clip_tuples_directly_from_recipe_json() -> Result<()> {
    let json = br#"{"type":"loudness","settings":{"integrated":-18.250,"clip":[1.25e-1,2.50]}}"#;
    let TransformRecipe::Loudness { settings } = serde_json::from_slice(json)? else {
        unreachable!();
    };
    assert_eq!(settings.integrated, -18.25);
    assert_eq!(settings.clip, Some((0.125, Some(2.5))));

    let json = br#"{"type":"still","duration":5.000e-1,"frame_rate":12,"size":[32,48]}"#;
    let TransformRecipe::Still { duration, size, .. } = serde_json::from_slice(json)? else {
        unreachable!();
    };
    assert_eq!(duration, 0.5);
    assert_eq!(size, Some([32, 48]));
    Ok(())
}

#[test]
fn rejects_invalid_restored_transform_recipes_before_dispatch() -> Result<()> {
    let source = key("s3", "source.mkv");
    let output = key("public", "out.mp4");
    let valid = serde_json::to_value(plan(
        source.clone(),
        output.clone(),
        TransformRecipe::speed(2.0),
    )?)?;
    for recipe in [
        json!({"type":"still","duration":-1.0,"frame_rate":30}),
        json!({"type":"speed","factor":0.0}),
        json!({"type":"speed","factor":1.5,"two_pass":true}),
        json!({"type":"speed","factor":1.5,"without_audio":true,"without_video":true}),
        json!({"type":"speed","factor":1.5,"without_audio":true,"maps":[{"video":0}]}),
        json!({"type":"speed","factor":2,"video":{"params":{"c":"copy"},"filters":[]}}),
        json!({"type":"speed","factor":2,"video":{"params":{},"filters":["movie=/host/data.mp4"]}}),
        json!({"type":"loudness","settings":{"sample_rate":100}}),
        json!({"type":"loudness","settings":{"encoder":{"params":{"ac":"4"},"filters":[]}}}),
        json!({"type":"concat","following":[]}),
        json!({"type":"concat_transcoded","following":[source],"size":[3,4],"frame_rate":"30/1","fit":"contain"}),
        json!({"type":"audio_mix","audio":{"disk":"s3","path":"../other.wav"}}),
        json!({"type":"background_music","music":{"disk":"s3","path":"stream.m3u8"}}),
        json!({"type":"background_music","music":output}),
        json!({"type":"background_music","music":source,"settings":{"offset":-1.0}}),
    ] {
        let mut bad = valid.clone();
        bad["operation"]["recipe"] = recipe.clone();
        assert!(
            serde_json::from_slice::<ExportPlan>(&serde_json::to_vec(&bad)?).is_err(),
            "accepted {recipe}"
        );
    }
    assert!(
        plan(
            source,
            key("public", "image.png"),
            TransformRecipe::speed(2.0)
        )
        .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn restored_transforms_run_on_queue_workers_with_independent_named_disks() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().to_owned();
    let fixture = root.join("input.mkv");
    let ff = Ffmpeg::default();
    ff.run(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=64x48:r=12:d=1.5",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=321:sample_rate=48000:duration=1.5",
            "-c:v",
            "ffv1",
            "-c:a",
            "pcm_s16le",
            fixture.to_str().unwrap(),
        ]
        .map(str::to_string),
    )?;
    let image = ff.open(&fixture).frame(0.0).get()?;
    let bytes = fs::read(fixture)?;
    let app = Application::configure()
        .replace_env(Env::from_iter([
            ("APP_KEY", "12345678901234567890123456789012"),
            ("QUEUE_CONNECTION", "sync"),
            ("FFMPEG_RESULTS_DISK", "receipts"),
        ]))
        .with_providers(|providers| {
            providers.add(FfmpegServiceProvider);
        })
        .with_config(move |cfg, _| {
            cfg.section_mut::<LaravelConfig>()
                .engine
                .temporary_files_root = root.clone();
            for name in ["receipts", "incoming", "library", "published"] {
                cfg.filesystems
                    .add_disk(name, LocalDisk::new(root.join(name)));
            }
        })
        .create();
    app.scope(async || -> Result<()> {
        let incoming = storage::fake("incoming")?;
        let library = storage::fake("library")?;
        let destination = storage::fake("published")?;
        incoming.put("clip.mkv", &bytes[..]).await?;
        library.put("other.mkv", &bytes[..]).await?;
        library.put("still.jpg", image).await?;
        let service = laravel::resolve::<MediaService>().await?;
        let clip = key("incoming", "clip.mkv");
        let other = key("library", "other.mkv");
        let loudness = TransformRecipe::Loudness {
            settings: LoudnessSettings {
                clip: Some((0.25, Some(1.0))),
                encoder: Track::default().codec("pcm_s24le"),
                ..Default::default()
            },
        };
        let mix = TransformRecipe::AudioMix {
            audio: other.clone(),
            settings: MixSettings {
                added_volume: Some(0.5),
                without_video: true,
                audio: Track::default().codec("pcm_s16le").filter("volume=0.5"),
                ..Default::default()
            },
        };
        let speed = TransformRecipe::Speed {
            factor: 2.0,
            maps: vec![],
            without_video: false,
            without_audio: false,
            two_pass: true,
            video: Track::default().codec("libx264").bitrate("128k"),
            audio: Track::default(),
        };
        for (input, recipe, name, video, audio, duration) in [
            (
                key("library", "still.jpg"),
                TransformRecipe::still(0.5, 12),
                "still.mp4",
                true,
                false,
                0.5,
            ),
            (clip.clone(), speed, "speed.mp4", true, true, 0.75),
            (clip.clone(), loudness, "normalized.wav", false, true, 1.0),
            (
                clip.clone(),
                TransformRecipe::concat(vec![other.clone()]),
                "concat.mkv",
                true,
                true,
                3.0,
            ),
            (
                clip.clone(),
                TransformRecipe::concat_transcoded(vec![other.clone()], [32, 32], "12/1"),
                "conformed.mkv",
                true,
                true,
                3.0,
            ),
            (clip.clone(), mix, "mix.wav", false, true, 1.5),
            (
                clip.clone(),
                TransformRecipe::background_music(other.clone()),
                "music.mp4",
                true,
                true,
                1.5,
            ),
        ] {
            let target = key("published", name);
            let restored: ExportPlan = serde_json::from_slice(&serde_json::to_vec(&plan(
                input,
                target.clone(),
                recipe,
            )?)?)?;
            let id = service.queue(restored).await?;
            let receipt = service.result(id).await?.expect("durable queue result");
            let JobResult::Completed { result, .. } = receipt else {
                panic!("failed {name}: {receipt:?}");
            };
            assert_eq!(result.files, vec![target.clone()]);
            assert_eq!(result.bytes, destination.size(name).await?);
            let probe = service.open(&target).await?.media.probe()?;
            assert_eq!(probe.has_video(), video, "{name}");
            assert_eq!(probe.has_audio(), audio, "{name}");
            assert!(
                (probe.duration().unwrap() - duration).abs() < 0.15,
                "{name}: {:?}",
                probe.duration()
            );
        }
        assert_eq!(library.get("other.mkv").await?.as_ref(), &bytes[..]);
        Ok(())
    })
    .await
}

#![cfg(feature = "laravel")]
//! Runs each builder that publishes a layout of its own against FFmpeg, then against the fake
//! with the source's probed metadata, and checks that both publish the same files.

use laravel::{Application, Result};
use laravel_ffmpeg::laravel::{FfmpegServiceProvider, LaravelConfig};
use laravel_ffmpeg::streaming::{DashRepresentation, HlsVariant};
use laravel_ffmpeg::testing::FakeMedia;
use laravel_ffmpeg::transforms::FrameSampling;
use laravel_ffmpeg::{ExportResult, Ffmpeg, Media};
use std::path::Path;

type Save = fn(&Media, &Path) -> laravel_ffmpeg::Result<ExportResult>;

/// Every builder that publishes a layout of its own.
const BUILDERS: &[(&str, Save)] = &[
    ("export", |media, dir| {
        media.export().save(dir.join("out.mp4"))
    }),
    ("frame", |media, dir| {
        media.frame(1.).save(dir.join("poster.jpg"))
    }),
    ("frames", |media, dir| {
        media
            .frames(FrameSampling::Every(0.5))
            .save(dir.join("thumbs/%d.png"))
    }),
    ("storyboard", |media, dir| {
        media
            .storyboard(0.5)
            .grid(2, 2)
            .vtt(dir.join("storyboard.vtt"))
            .save(dir.join("sheets/%d.jpg"))
    }),
    ("gif", |media, dir| {
        media.gif(80, 10.).save(dir.join("preview.gif"))
    }),
    ("waveform", |media, dir| {
        media.waveform(200, 50).save(dir.join("waveform.png"))
    }),
    ("waveform peaks", |media, dir| {
        Ok(media
            .waveform_peaks(256)
            .save(dir.join("peaks.json"))?
            .export)
    }),
    ("loudness", |media, dir| {
        Ok(media
            .normalize_loudness()
            .save(dir.join("loud.m4a"))?
            .export)
    }),
    ("hls", |media, dir| {
        media
            .hls(0.7)
            .variant(HlsVariant::new("low", 120_000).resize(80, 48))
            .variant(HlsVariant::new("high", 300_000))
            .save(dir.join("hls/master.m3u8"))
    }),
    ("fragmented hls", |media, dir| {
        media
            .hls(0.7)
            .fmp4()
            .variant(HlsVariant::new("high", 300_000))
            .save(dir.join("fmp4/master.m3u8"))
    }),
    ("dash", |media, dir| {
        Ok(media
            .dash(0.7)
            .representation(DashRepresentation::video(
                "video", "video", "0:v:0", 300_000,
            ))
            .representation(DashRepresentation::audio("audio", "audio", "0:a:0", 64_000))
            .shared_hls(true)
            .save(dir.join("dash/manifest.mpd"))?
            .files)
    }),
];

fn application(root: &Path) -> Application {
    let root = root.to_owned();
    Application::configure()
        .with_providers(|providers| {
            providers.add(FfmpegServiceProvider);
        })
        .with_config(move |config, _| {
            config
                .section_mut::<LaravelConfig>()
                .engine
                .temporary_files_root = root;
        })
        .create()
}

/// The 2.3-second source with H.264 video and AAC audio.
fn source(root: &Path) -> laravel_ffmpeg::Result<std::path::PathBuf> {
    let path = root.join("source.mkv");
    Ffmpeg::default().run(
        &[
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x96:rate=20:duration=2.3",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=2.3",
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-c:v",
            "libx264",
            "-threads",
            "1",
            "-c:a",
            "aac",
            path.to_str().unwrap(),
        ]
        .map(str::to_owned),
    )?;
    Ok(path)
}

/// Each published file relative to `dir`, with its role when the result records one. A
/// presentation's media directory has a random name, so it reads as `media-*`.
fn files(dir: &Path, result: &ExportResult) -> Vec<String> {
    result
        .files
        .iter()
        .map(|path| {
            let name = path
                .strip_prefix(dir)
                .unwrap()
                .components()
                .map(|part| {
                    let part = part.as_os_str().to_string_lossy();
                    if part.starts_with("media-") {
                        "media-*".to_owned()
                    } else {
                        part.into_owned()
                    }
                })
                .collect::<Vec<_>>()
                .join("/");
            match result
                .artifacts
                .files()
                .iter()
                .find(|file| &file.path == path)
            {
                Some(file) => format!("{name} ({:?})", file.role),
                None => name,
            }
        })
        .collect()
}

#[tokio::test]
async fn the_fake_publishes_the_same_files_as_ffmpeg() -> Result<()> {
    let root = tempfile::tempdir()?;
    let source = source(root.path())?;
    application(root.path())
        .scope(async || -> Result<()> {
            let engine = laravel::resolve::<Ffmpeg>().await?;
            let mut published = Vec::new();
            for (name, save) in BUILDERS {
                let dir = root.path().join("ffmpeg").join(name);
                let result = save(&engine.open(&source), &dir)?;
                published.push(files(&dir, &result));
            }
            let metadata = engine.open(&source).probe()?.as_json().clone();
            let ffmpeg = Ffmpeg::fake()
                .await
                .prevent_stray_media()
                .with(source.to_str().unwrap(), FakeMedia::metadata(metadata));
            for ((name, save), real) in BUILDERS.iter().zip(published) {
                let dir = root.path().join("fake").join(name);
                let result = save(&engine.open(&source), &dir)?;
                assert_eq!(files(&dir, &result), real, "{name}");
            }
            drop(ffmpeg);
            Ok(())
        })
        .await
}

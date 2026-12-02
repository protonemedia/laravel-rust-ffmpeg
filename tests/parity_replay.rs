#![cfg(feature = "laravel")]

use std::{env, fs, path::PathBuf, sync::Arc, time::Duration};

use axum::body::{Body, to_bytes};
use http::{Method, Request};
use laravel::{Application, config::Env, config::filesystems::LocalDisk};
use laravel_ffmpeg::laravel::DiskPath;
use laravel_ffmpeg::playback::{self, DiskInventory, PlaybackInventory, PlaybackSource};
use laravel_ffmpeg::{Error, Ffmpeg, streaming::Presentation};
use serde::Deserialize;
use serde_json::json;
use tower::ServiceExt;

#[derive(Deserialize)]
struct Cases {
    posters: Vec<Poster>,
    exports: Vec<Export>,
    requests: Vec<HttpCase>,
}

#[derive(Deserialize)]
struct Poster {
    id: String,
    at: f64,
}

#[derive(Deserialize)]
struct Export {
    id: String,
    height: u32,
}

#[derive(Deserialize)]
struct HttpCase {
    id: String,
    method: String,
    range: Option<String>,
}

struct Lesson(Arc<PlaybackInventory>);

impl PlaybackSource for Lesson {
    async fn authorize(&self, request: &laravel::http::Request) -> laravel::Result<()> {
        laravel::abort_unless(
            request.header("authorization") == Some("Bearer viewer"),
            403,
        )
    }

    async fn resolve(&self, _: &laravel::http::Request) -> laravel::Result<Arc<PlaybackInventory>> {
        Ok(self.0.clone())
    }
}

async fn fetch(
    router: &axum::Router,
    method: Method,
    url: &str,
    range: Option<&str>,
) -> (http::response::Parts, Vec<u8>) {
    let url = url::Url::parse(url).unwrap();
    assert!(
        url.query_pairs()
            .any(|(key, value)| key == "signature" && !value.is_empty())
    );
    let mut request = Request::builder()
        .method(method)
        .uri(&url[url::Position::BeforePath..])
        .header("host", url.authority())
        .header("authorization", "Bearer viewer");
    if let Some(range) = range {
        request = request.header("range", range);
    }
    let response = router
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let (parts, body) = response.into_parts();
    (parts, to_bytes(body, 65536).await.unwrap().to_vec())
}

#[tokio::test]
#[ignore = "parity/run.py prepares the shared PHP and Rust fixtures"]
async fn replay() -> Result<(), Box<dyn std::error::Error>> {
    let root = PathBuf::from(env::var("PARITY_WORK")?);
    let inputs = root.join("inputs");
    let out = root.join("rust");
    let cases: Cases = serde_json::from_slice(&fs::read(inputs.join("cases.json"))?)?;
    let ffmpeg = Ffmpeg::default();
    let media = ffmpeg.open(inputs.join("color-bars.webm"));
    for case in cases.posters {
        match media.frame(case.at).quality(3).get() {
            Ok(jpeg) => fs::write(out.join(format!("{}.jpg", case.id)), jpeg)?,
            Err(Error::Invalid(message)) if message.contains("earlier than the media duration") => {
                fs::write(out.join(format!("{}.error", case.id)), "duration")?;
            }
            Err(error) => return Err(error.into()),
        }
    }
    for case in cases.exports {
        ffmpeg
            .open(inputs.join(format!("{}.mkv", case.id)))
            .export()
            .height(case.height)
            .video("ffv1")
            .audio("pcm_s16le")
            .save(out.join(format!("{}.mkv", case.id)))?;
    }

    let master = Presentation::open(inputs.join("master.m3u8"))?;
    let inventory =
        DiskInventory::new(DiskPath::new("media", "master.m3u8")?, &master.inventory()?)?;
    let source = Lesson(Arc::new(PlaybackInventory::from_disk(inventory)?));
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(move |config, _| {
            config.app.key = Some("parity-test-key".into());
            config.filesystems.add_disk("media", LocalDisk::new(inputs));
        })
        .with_services(move |services| {
            services.instance(source);
        })
        .with_routing(|routing, _| {
            routing.routes(|router| {
                playback::routes::<Lesson>(router, "/lesson");
            });
        })
        .create();
    let mut url = app
        .scope(async || playback::url::<Lesson>(&[], Duration::from_secs(300)))
        .await
        .expect("sign the master playlist");
    let router = app.into_router();
    for _ in 0..2 {
        let (response, body) = fetch(&router, Method::GET, &url, None).await;
        assert_eq!(response.status, 200);
        assert_eq!(
            response.headers["content-type"],
            "application/vnd.apple.mpegurl"
        );
        assert_eq!(response.headers["content-length"], body.len().to_string());
        let playlist = String::from_utf8(body)?;
        let links: Vec<_> = playlist
            .lines()
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .collect();
        assert_eq!(links.len(), 1);
        url = links[0].to_owned();
    }
    let mut results = Vec::new();
    for case in cases.requests {
        let (response, bytes) =
            fetch(&router, case.method.parse()?, &url, case.range.as_deref()).await;
        let header = |name| response.headers.get(name).map(|h| h.to_str().unwrap());
        results.push(json!({
            "id": case.id, "status": response.status.as_u16(), "type": header("content-type"),
            "range": header("content-range"), "length": header("content-length"),
            "accept": header("accept-ranges"), "body": bytes,
        }));
    }
    fs::write(out.join("http.json"), serde_json::to_vec(&results)?)?;
    Ok(())
}

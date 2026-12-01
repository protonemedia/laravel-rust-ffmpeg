#![cfg(feature = "laravel")]

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use ::laravel::config::{Env, filesystems::LocalDisk};
use ::laravel::http::{Method, Request};
use ::laravel::testing::{MakesHttpRequests, TestRequest, TestResponse};
use ::laravel::time::{Timestamp, ToSpan};
use ::laravel::{Application, Result, abort_unless};
use laravel_rust_ffmpeg::laravel::DiskPath;
use laravel_rust_ffmpeg::playback::{self, DiskInventory, PlaybackInventory, PlaybackSource};
use laravel_rust_ffmpeg::streaming::Presentation;
use tempfile::TempDir;
use url::Url;

const GRANT: &str = "watch + captions";
const KEY: &[u8; 16] = b"\0ab\ncd\ref\tgh\0ijk";
const PARAMETERS: &[(&str, &str)] = &[("lesson", "42"), ("grant", GRANT)];

#[derive(Default)]
struct Access {
    revoked: AtomicBool,
    checks: AtomicUsize,
    loads: AtomicUsize,
}

struct Lessons {
    inventory: Arc<PlaybackInventory>,
    access: Arc<Access>,
}

#[laravel::query]
struct PlaybackQuery {
    grant: Option<String>,
}

impl PlaybackSource for Lessons {
    async fn authorize(&self, request: &Request) -> Result<()> {
        self.access.checks.fetch_add(1, Ordering::SeqCst);
        abort_unless(
            request.header("authorization") == Some("Bearer viewer")
                && request.route("lesson") == Some("42")
                && request.query::<PlaybackQuery>().await?.grant.as_deref() == Some(GRANT)
                && !self.access.revoked.load(Ordering::SeqCst),
            403,
        )
    }

    async fn resolve(&self, _: &Request) -> Result<Arc<PlaybackInventory>> {
        self.access.loads.fetch_add(1, Ordering::SeqCst);
        Ok(self.inventory.clone())
    }
}

struct Fixture {
    app: Application,
    _dir: TempDir,
    assets: PathBuf,
    key: PathBuf,
    access: Arc<Access>,
    entry: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Store {
    Local,
    NamedDisk,
    SelectedDisk,
}

impl Fixture {
    async fn new(store: Store) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let master = dir.path().join("source-master.m3u8");
        let assets = dir.path().join("private");
        fs::create_dir(&assets).unwrap();
        fs::write(
            &master,
            concat!(
                "#EXTM3U\n",
                "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"Main\",URI=\"private/audio.m3u8\"\n",
                "#EXT-X-STREAM-INF:BANDWIDTH=500000,AUDIO=\"a\"\nprivate/variant.m3u8\n"
            ),
        )
        .unwrap();
        fs::write(
            assets.join("variant.m3u8"),
            concat!(
                "#EXTM3U\n",
                "#EXT-X-KEY:METHOD=AES-128,URI=\"private.key\"\n",
                "#EXT-X-MAP:URI=\"start.mp4\"\n",
                "#EXTINF:4,\nchunk.m4s\n#EXT-X-ENDLIST\n"
            ),
        )
        .unwrap();
        fs::write(
            assets.join("audio.m3u8"),
            "#EXTM3U\n#EXTINF:4,\nsound.aac\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        fs::write(assets.join("private.key"), KEY).unwrap();
        fs::write(assets.join("chunk.m4s"), "0123456789".repeat(18_000)).unwrap();
        fs::write(assets.join("start.mp4"), b"init").unwrap();
        fs::write(assets.join("sound.aac"), b"audio").unwrap();

        let media_disk = dir.path().join("media-disk");
        let key_disk = dir.path().join("key-disk");
        let (inventory, assets, key) = if store == Store::Local {
            let presentation = Presentation::open(&master).unwrap();
            (
                PlaybackInventory::new(presentation),
                assets.clone(),
                assets.join("private.key"),
            )
        } else {
            if store == Store::SelectedDisk {
                let mut all = fs::read_to_string(&master).unwrap();
                all.push_str("#EXT-X-STREAM-INF:BANDWIDTH=2000000\nprivate/premium.m3u8\n");
                fs::write(&master, all).unwrap();
                fs::write(
                    assets.join("premium.m3u8"),
                    "#EXTM3U\n#EXTINF:4,\npremium.ts\n",
                )
                .unwrap();
                fs::write(assets.join("premium.ts"), "premium").unwrap();
            }
            let presentation = Presentation::open(&master).unwrap();
            let master_object = DiskPath::new("media", "releases/one/renamed-master.m3u8").unwrap();
            let mut descriptor = if store == Store::SelectedDisk {
                let scoped = presentation.select_variants(&["variant"]).unwrap();
                DiskInventory::new(master_object, &scoped.inventory().unwrap()).unwrap()
            } else {
                let objects = presentation
                    .files()
                    .map(|r| {
                        let path = if r.id == presentation.entry() {
                            master_object.clone()
                        } else {
                            DiskPath::new("media", format!("releases/one/{}", r.id)).unwrap()
                        };
                        (r.id, (r.kind, path))
                    })
                    .collect();
                DiskInventory::from_files(presentation.entry(), objects).unwrap()
            };
            descriptor.locations.insert(
                "private/private.key".into(),
                DiskPath::new("keys", "secret-v1").unwrap(),
            );
            let saved = serde_json::to_string(&descriptor).unwrap();
            let version = media_disk.join("releases/one");
            fs::create_dir_all(&version).unwrap();
            fs::create_dir(&key_disk).unwrap();
            let key = key_disk.join("secret-v1");
            fs::rename(assets.join("private.key"), &key).unwrap();
            fs::rename(assets, version.join("private")).unwrap();
            fs::rename(master, version.join("renamed-master.m3u8")).unwrap();
            // The producer's original paths have disappeared before the HTTP app starts.
            (
                PlaybackInventory::from_disk(serde_json::from_str(&saved).unwrap()).unwrap(),
                version.join("private"),
                key,
            )
        };
        let access = Arc::new(Access::default());
        let source = Lessons {
            inventory: Arc::new(inventory),
            access: access.clone(),
        };
        let app = Application::configure()
            .replace_env(Env::default())
            .with_config(move |config, _| {
                config.app.key = Some("playback-test-signing-key".into());
                config.app.signed_url_ignore.push("tracking".into());
                config
                    .filesystems
                    .add_disk("media", LocalDisk::new(media_disk));
                config
                    .filesystems
                    .add_disk("keys", LocalDisk::new(key_disk));
            })
            .with_middleware(|middleware, _| {
                middleware.trust_hosts(["localhost", "different.test"]);
            })
            .with_services(move |services| {
                services.instance(source);
            })
            .with_routing(|routing, _| {
                routing.routes(|router| {
                    playback::routes::<Lessons>(router, "/lessons/{lesson}/hls/");
                });
            })
            .create();
        app.travel_to("2026-03-05T12:00:00Z".parse::<Timestamp>().unwrap());
        let entry = app
            .scope(async || playback::url::<Lessons>(PARAMETERS, Duration::from_secs(60)))
            .await
            .unwrap();
        Self {
            app,
            _dir: dir,
            assets,
            key,
            access,
            entry,
        }
    }

    fn request(&self, method: Method, url: &str) -> TestRequest {
        self.app.request(method, url).token("viewer")
    }

    async fn get(&self, url: &str) -> TestResponse {
        self.request(Method::GET, url).await
    }

    async fn children<const N: usize>(&self, url: &str) -> [String; N] {
        let response = self.get(url).await;
        response
            .assert_ok()
            .assert_header("content-type", "application/vnd.apple.mpegurl");
        assert_private(&response);
        let text = response.text();
        response.assert_header("content-length", &text.len().to_string());
        assert!(!text.contains("private/") && !text.contains("source-master"));
        text.lines()
            .filter_map(|line| {
                if let Some((_, rest)) = line.split_once("URI=\"") {
                    Some(rest.split_once('"').unwrap().0.to_owned())
                } else if line.starts_with('#') || line.is_empty() {
                    None
                } else {
                    Some(line.to_owned())
                }
            })
            .collect::<Vec<_>>()
            .try_into()
            .unwrap()
    }
}

fn assert_private(response: &TestResponse) {
    response
        .assert_header("cache-control", "private, no-store")
        .assert_header("x-content-type-options", "nosniff");
}

fn query(url: &str, name: &str) -> String {
    Url::parse(url)
        .unwrap()
        .query_pairs()
        .find(|(k, _)| k == name)
        .unwrap()
        .1
        .into_owned()
}

#[tokio::test]
async fn signs_the_entire_playlist_tree_with_the_original_deadline_and_grant() {
    for store in [Store::Local, Store::NamedDisk] {
        let f = Fixture::new(store).await;
        assert_eq!(
            Url::parse(&f.entry).unwrap().path(),
            "/lessons/42/hls/index.m3u8"
        );
        let deadline = query(&f.entry, "expires");
        f.app.travel(23.seconds());
        let [audio, variant] = f.children(&f.entry).await;
        f.app.travel(30.seconds());
        let [key, init, segment] = f.children(&variant).await;
        let [sound] = f.children(&audio).await;
        for (url, extension) in [
            (&variant, "m3u8"),
            (&audio, "m3u8"),
            (&key, "key"),
            (&init, "mp4"),
            (&segment, "m4s"),
            (&sound, "aac"),
        ] {
            let parsed = Url::parse(url).unwrap();
            let name = parsed.path().strip_prefix("/lessons/42/hls/").unwrap();
            let (id, ext) = name.split_once('.').unwrap();
            assert_eq!(ext, extension);
            assert!(id.len() == 64 && id.bytes().all(|c| c.is_ascii_hexdigit()));
            assert_eq!(query(url, "expires"), deadline);
            assert_eq!(query(url, "grant"), GRANT);
            f.get(url.split_once('?').unwrap().0)
                .await
                .assert_forbidden();
        }

        let response = f.get(&key).await;
        response
            .assert_ok()
            .assert_header("content-type", "application/octet-stream")
            .assert_header("content-length", "16")
            .assert_header_missing("accept-ranges");
        assert_private(&response);
        assert_eq!(response.text().as_bytes(), KEY);
        let response = f.get(&sound).await;
        response
            .assert_ok()
            .assert_header("content-type", "audio/aac");
        assert_eq!(response.text(), "audio");
        let response = f.get(&segment).await;
        response
            .assert_ok()
            .assert_header("content-type", "video/mp4")
            .assert_header("accept-ranges", "bytes");
        assert_eq!(response.text(), "0123456789".repeat(18_000));
        let response = f.get(&init).await;
        response.assert_ok();
        assert_eq!(response.text(), "init");

        f.app.travel(8.seconds());
        for url in [&f.entry, &variant, &audio, &key, &init, &segment, &sound] {
            let response = f.get(url).await;
            response.assert_forbidden();
            assert_private(&response);
        }
    }
}

#[tokio::test]
async fn reauthorizes_each_get_and_head_before_loading_any_inventory() {
    for store in [Store::Local, Store::NamedDisk] {
        let f = Fixture::new(store).await;
        let [audio, variant] = f.children(&f.entry).await;
        let [key, init, segment] = f.children(&variant).await;
        f.app.get(&key).await.assert_forbidden();
        f.access.revoked.store(true, Ordering::SeqCst);
        let checks = f.access.checks.load(Ordering::SeqCst);
        let loads = f.access.loads.load(Ordering::SeqCst);
        for url in [&f.entry, &audio, &variant, &key, &init, &segment] {
            for method in [Method::GET, Method::HEAD] {
                let response = f.request(method.clone(), url).await;
                if method == Method::HEAD {
                    assert!(response.text().is_empty());
                }
                response.assert_forbidden();
                assert_private(&response);
            }
        }
        assert_eq!(f.access.checks.load(Ordering::SeqCst), checks + 12);
        assert_eq!(f.access.loads.load(Ordering::SeqCst), loads);
    }
}

#[tokio::test]
async fn only_expiring_untampered_links_reach_the_policy() {
    for store in [Store::Local, Store::NamedDisk] {
        let f = Fixture::new(store).await;
        let unsigned = f.entry.split_once('?').unwrap().0;
        let (permanent, unknown) = f
            .app
            .scope(async || {
                for key in ["expires", "signature", "hlsResource", "tracking", "grant"] {
                    let mut parameters = PARAMETERS.to_vec();
                    parameters.push((key, "extra"));
                    assert!(playback::url::<Lessons>(&parameters, 1.minute()).is_err());
                }
                let mut params = PARAMETERS.to_vec();
                params.push(("hlsResource", "index.m3u8"));
                let permanent =
                    ::laravel::url::signed_route(playback::handle::<Lessons>, &params).unwrap();
                params.last_mut().unwrap().1 = "chunk.m4s";
                let unknown = ::laravel::url::temporary_signed_route(
                    playback::handle::<Lessons>,
                    1.minute(),
                    params,
                )
                .unwrap();
                (permanent, unknown)
            })
            .await;
        for url in [
            unsigned.to_owned(),
            permanent,
            f.entry.replace("/42/", "/43/"),
            f.entry.replace("watch", "change"),
            f.entry.replace("localhost", "different.test"),
            format!("{}&expires=9999999999", f.entry),
            format!("{}&tracking=injected", f.entry),
            f.entry.replace(&query(&f.entry, "expires"), "9999999999"),
            f.entry.replace("index.m3u8", "chunk.m4s"),
        ] {
            let response = f.get(&url).await;
            response.assert_forbidden();
            assert_private(&response);
        }
        assert_eq!(f.access.checks.load(Ordering::SeqCst), 0);
        let response = f.get(&unknown).await;
        response.assert_not_found();
        assert_private(&response);
        assert_eq!(f.access.checks.load(Ordering::SeqCst), 1);
        f.app.post(&f.entry).await.assert_status(405);
    }
}

#[tokio::test]
async fn handles_full_and_single_range_head_and_get_requests() {
    for store in [Store::Local, Store::NamedDisk] {
        let f = Fixture::new(store).await;
        let [_, variant] = f.children(&f.entry).await;
        let [key, init, segment] = f.children(&variant).await;
        for url in [&f.entry, &variant, &key, &init, &segment] {
            let get = f.get(url).await;
            let head = f.request(Method::HEAD, url).await;
            head.assert_ok();
            assert_private(&head);
            assert!(head.text().is_empty());
            for header in ["content-type", "content-length", "accept-ranges"] {
                assert_eq!(head.header(header), get.header(header));
            }
        }
        for (range, expected, bounds) in [
            ("bytes=4-7", "4567", "4-7"),
            ("bytes=-3", "789", "179997-179999"),
            ("bytes=179998-", "89", "179998-179999"),
            ("bytes=179998-500000", "89", "179998-179999"),
        ] {
            for method in [Method::GET, Method::HEAD] {
                let response = f
                    .request(method.clone(), &segment)
                    .header("Range", range)
                    .await;
                response
                    .assert_status(206)
                    .assert_header("content-range", &format!("bytes {bounds}/180000"))
                    .assert_header("content-length", &expected.len().to_string())
                    .assert_header("accept-ranges", "bytes");
                assert_private(&response);
                assert_eq!(
                    response.text(),
                    if method == Method::HEAD { "" } else { expected }
                );
            }
        }
        for range in [
            "bytes=180000-",
            "bytes=3-1",
            "bytes=0-1,4-5",
            "bytes=-0",
            "bogus",
        ] {
            let response = f
                .request(Method::GET, &segment)
                .header("range", range)
                .await;
            response
                .assert_status(416)
                .assert_header("content-range", "bytes */180000")
                .assert_header("content-length", "0")
                .assert_header("accept-ranges", "bytes");
            assert!(response.text().is_empty());
            assert_private(&response);
        }
        let response = f
            .request(Method::GET, &key)
            .header("range", "bytes=0-1")
            .await;
        response.assert_ok().assert_header_missing("content-range");
        assert_eq!(response.text().as_bytes(), KEY);
    }
}

#[tokio::test]
async fn fails_closed_when_files_disappear_keys_change_or_playlists_reference_unowned_files() {
    for store in [Store::Local, Store::NamedDisk] {
        let f = Fixture::new(store).await;
        let [_, variant] = f.children(&f.entry).await;
        let [key, _, segment] = f.children(&variant).await;
        let assets = &f.assets;
        fs::remove_file(assets.join("chunk.m4s")).unwrap();
        fs::write(&f.key, [0; 17]).unwrap();
        fs::write(assets.join("unlisted.ts"), "unlisted contents").unwrap();
        fs::write(
            assets.join("variant.m3u8"),
            "#EXTM3U\n#EXTINF:1,\nunlisted.ts\n",
        )
        .unwrap();
        for url in [&segment, &key, &variant] {
            for method in [Method::GET, Method::HEAD] {
                let response = f.request(method, url).await;
                response.assert_not_found();
                assert_private(&response);
                assert!(!response.text().contains("unlisted contents"));
            }
        }
    }
}

#[tokio::test]
async fn named_disk_playback_keeps_only_the_selected_variant_and_its_dependencies() {
    let f = Fixture::new(Store::SelectedDisk).await;
    assert!(f.assets.join("premium.m3u8").is_file());
    let [audio, variant] = f.children(&f.entry).await;
    let [key, init, segment] = f.children(&variant).await;
    let [sound] = f.children(&audio).await;
    for url in [&key, &init, &segment, &sound] {
        let response = f.get(url).await;
        response.assert_ok().assert_header_missing("location");
        assert_private(&response);
    }
    f.app.get("/keys/secret-v1").await.assert_not_found();
    f.app
        .get("/media/releases/one/private/chunk.m4s")
        .await
        .assert_not_found();
}

#[tokio::test]
async fn rejects_storage_locations_outside_the_persisted_inventory() {
    let f = Fixture::new(Store::Local).await;
    let master = f.assets.parent().unwrap().join("source-master.m3u8");
    let stored = Presentation::open(&master).unwrap().inventory().unwrap();
    let mut descriptor =
        DiskInventory::new(DiskPath::new("media", "v1/index.m3u8").unwrap(), &stored).unwrap();
    descriptor.locations.insert(
        "private/missing.key".into(),
        DiskPath::new("keys", "secret").unwrap(),
    );
    assert!(PlaybackInventory::from_disk(descriptor.clone()).is_err());
    let location = descriptor.locations.remove("private/missing.key").unwrap();
    descriptor.locations.insert(
        "private/private.key".into(),
        DiskPath {
            path: "../secret".into(),
            ..location
        },
    );
    assert!(PlaybackInventory::from_disk(descriptor).is_err());
}

#[tokio::test]
async fn child_urls_use_route_parameters_when_a_signed_query_has_the_same_name() {
    let f = Fixture::new(Store::NamedDisk).await;
    let entry = f
        .app
        .scope(async || {
            ::laravel::url::temporary_signed_route(
                playback::handle::<Lessons>,
                1.minute(),
                [
                    ("lesson", "42"),
                    ("hlsResource", "index.m3u8"),
                    ("grant", GRANT),
                    ("lesson", "other"),
                ],
            )
        })
        .await
        .unwrap();
    assert_eq!(query(&entry, "lesson"), "other");
    let [_, variant] = f.children(&entry).await;
    let url = Url::parse(&variant).unwrap();
    assert!(url.path().starts_with("/lessons/42/hls/"));
    assert!(url.query_pairs().all(|(k, _)| k != "lesson"));
    assert_eq!(query(&variant, "grant"), GRANT);
    f.get(&variant).await.assert_ok();
}

#[::laravel::model::model(route_key = "slug")]
struct Lesson {
    id: i64,
    slug: String,
    visible: bool,
    #[serde(skip)]
    hls_playback: Option<::laravel::db::Json<DiskInventory>>,
}

impl playback::PlaybackModel for Lesson {
    async fn authorize_playback(&self, request: &Request) -> Result<()> {
        ::laravel::resolve::<Access>()
            .await?
            .checks
            .fetch_add(1, Ordering::SeqCst);
        abort_unless(
            self.visible && request.header("authorization") == Some("Bearer viewer"),
            403,
        )
    }

    fn playback_inventory(&self) -> Option<&DiskInventory> {
        self.hls_playback.as_ref().map(|value| &value.0)
    }
}

#[tokio::test]
async fn model_playback_queries_once_and_rechecks_policy_for_each_signed_request() -> Result<()> {
    use ::laravel::config::database::ConnectionConfig;
    use ::laravel::db;
    let dir = tempfile::tempdir()?;
    fs::write(
        dir.path().join("master.m3u8"),
        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=500000\nvideo.m3u8\n",
    )?;
    fs::write(
        dir.path().join("video.m3u8"),
        "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"video.key\"\n#EXTINF:2,\npart.ts\n#EXT-X-ENDLIST\n",
    )?;
    fs::write(dir.path().join("video.key"), KEY)?;
    fs::write(dir.path().join("part.ts"), "0123456789")?;
    let master = Presentation::open(dir.path().join("master.m3u8"))?;
    let descriptor = serde_json::to_string(&DiskInventory::new(
        DiskPath::new("media", "master.m3u8")?,
        &master.inventory()?,
    )?)?;
    let root = dir.path().to_owned();
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(move |config, _| {
            config.app.key = Some("model-playback-test-signing-key".into());
            config.database.default = "primary".into();
            config.database.connections.insert(
                "primary".into(),
                ConnectionConfig::new(format!(
                    "sqlite://{}?mode=rwc",
                    root.join("library.sqlite").display(),
                )),
            );
            config.filesystems.add_disk("media", LocalDisk::new(&root));
        })
        .with_services(|services| {
            services.instance(Access::default());
        })
        .with_routing(|routing, _| {
            routing.routes(|router| {
                playback::routes::<Lesson>(router, "/lessons/{lesson}/hls");
            });
        })
        .create();
    let reads = Arc::new(AtomicUsize::new(0));
    let queries = reads.clone();
    let entry = app.scope(async || {
        db::query!("CREATE TABLE lessons (id INTEGER PRIMARY KEY, slug TEXT, visible INTEGER, hls_playback JSON)").statement().await?;
        db::query!("INSERT INTO lessons VALUES (1, 'geometry', 1, {descriptor})").insert().await?;
        db::listen(move |query| {
            let sql = query.sql.to_ascii_lowercase();
            if sql.starts_with("select") && sql.contains("lessons") {
                queries.fetch_add(1, Ordering::SeqCst);
            }
        });
        playback::url::<Lesson>(&[("lesson", "geometry")], Duration::from_secs(600))
    }).await?;
    let access = app.resolve::<Access>().await;

    let check = async |method: Method, url: &str, range: bool, code: u16| {
        let before = reads.load(Ordering::SeqCst);
        let checks = access.checks.load(Ordering::SeqCst);
        let mut request = app.request(method, url).token("viewer");
        if range {
            request = request.header("range", "bytes=2-4");
        }
        let response = request.await;
        response.assert_status(code);
        assert_private(&response);
        assert_eq!(reads.load(Ordering::SeqCst), before + 1);
        assert_eq!(access.checks.load(Ordering::SeqCst), checks + 1);
        response
    };
    let master = check(Method::GET, &entry, false, 200).await;
    let variant = master
        .text()
        .lines()
        .find(|line| line.starts_with("http"))
        .unwrap()
        .to_owned();
    let playlist = check(Method::GET, &variant, false, 200).await;
    let key = playlist
        .text()
        .split_once("URI=\"")
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap()
        .to_owned();
    let segment = playlist
        .text()
        .lines()
        .find(|line| line.starts_with("http"))
        .unwrap()
        .to_owned();
    for url in [&entry, &variant, &key, &segment] {
        check(Method::HEAD, url, false, 200).await;
    }
    assert_eq!(
        check(Method::GET, &key, false, 200).await.text().as_bytes(),
        KEY
    );
    check(Method::GET, &segment, true, 206)
        .await
        .assert_see("234");
    check(Method::HEAD, &segment, true, 206).await;

    app.scope(async || {
        db::query!("UPDATE lessons SET visible=0, hls_playback=NULL")
            .update()
            .await
    })
    .await?;
    for url in [&entry, &variant, &key, &segment] {
        check(Method::GET, url, false, 403).await;
        check(Method::HEAD, url, false, 403).await;
    }
    check(Method::GET, &segment, true, 403).await;
    check(Method::HEAD, &segment, true, 403).await;
    app.scope(async || db::query!("UPDATE lessons SET visible=1").update().await)
        .await?;
    check(Method::GET, &entry, false, 404).await;

    let before = reads.load(Ordering::SeqCst);
    app.get(format!("{entry}&tampered=1"))
        .await
        .assert_forbidden();
    assert_eq!(reads.load(Ordering::SeqCst), before);
    Ok(())
}

#![cfg(feature = "laravel")]

use laravel::{
    Application, Result,
    config::Env,
    http::{UploadedFile, client::Attachment},
    storage,
    testing::MakesHttpRequests,
    validation::Valid,
};
use laravel_rust_ffmpeg::{
    Ffmpeg,
    laravel::{DiskPath, FfmpegServiceProvider, MediaService},
};

fn image_fixture() -> Result<Vec<u8>> {
    Ok(Ffmpeg::default()
        .run(
            &[
                "-f",
                "lavfi",
                "-i",
                "color=size=48x32",
                "-frames:v",
                "1",
                "-c:v",
                "png",
                "-threads",
                "1",
                "-f",
                "image2pipe",
                "pipe:1",
            ]
            .map(String::from),
        )?
        .stdout)
}

#[tokio::test]
async fn stages_exact_range_of_images_from_a_named_disk() -> Result<()> {
    let png = image_fixture()?;
    let app = Application::configure()
        .replace_env(Env::default())
        .with_providers(|providers| {
            providers.add(FfmpegServiceProvider);
        })
        .create();
    app.scope(async || -> Result<()> {
        let disk = storage::fake("public")?;
        let local = storage::fake("local")?;
        for i in [3, 4, 5] {
            disk.put(&format!("lesson/shot-{i:04}.png"), png.as_slice())
                .await?;
        }
        let service = laravel::resolve::<MediaService>().await?;
        let pattern = DiskPath::new("public", "lesson/shot-%04d.png")?;
        let sequence = service.open_sequence(&pattern, 2, "5", 4).await?;
        let reopened = service.open_sequence(&pattern, 2, "5", 4).await?;
        assert_eq!(sequence.identity(), reopened.identity());
        let a = service
            .open(&DiskPath::new("public", "lesson/shot-0004.png")?)
            .await?;
        let b = service
            .open(&DiskPath::new("public", "lesson/shot-0004.png")?)
            .await?;
        assert_eq!(a.media.identity(), b.media.identity());
        assert_eq!(b.media.label(), "lesson/shot-0004.png");
        let metadata = sequence.probe()?;
        assert_eq!(metadata.video().unwrap().width(), Some(48));
        assert_eq!(metadata.duration(), Some(0.4));
        assert!(service.open_sequence(&pattern, 3, "5", 4).await.is_err());
        local.put("file.png", png.as_slice()).await?;
        assert!(service.open_default("file.png").await?.media.is_valid());
        Ok(())
    })
    .await
}

#[laravel::input]
#[validate(anyone)]
struct ImageForm {
    image: UploadedFile,
}

async fn inspect_upload(Valid(form): Valid<ImageForm>) -> Result<String> {
    let media = Ffmpeg::default().open_upload(&form.image)?;
    drop(form);
    let probe = laravel::task::spawn_blocking(move || media.probe()).await??;
    Ok(probe.video().unwrap().width().unwrap().to_string())
}

#[tokio::test]
async fn retains_a_multipart_upload_after_the_form_is_dropped() -> Result<()> {
    let app = Application::configure()
        .replace_env(Env::default())
        .with_routing(|routing, _| {
            routing.routes(|routes| {
                routes.post("/size", inspect_upload);
            });
        })
        .create();
    app.post("/size")
        .attach(
            "image",
            Attachment::from_data(image_fixture()?, "untrusted-name.png"),
        )
        .await
        .assert_ok()
        .assert_see("48");
    Ok(())
}

use crate::laravel::{DiskPath, MediaService, StagedMedia};
use crate::media::{Sequence, link_or_copy, path_text, reject_manifest_content};
use crate::{Ffmpeg, Media, Workspace};
use ::laravel::config::filesystems::LocalDisk;
use ::laravel::http::UploadedFile;
use ::laravel::{storage, task};
use std::path::Path;
use std::sync::Arc;

impl MediaService {
    /// Stages a file from the application's default filesystem disk.
    pub async fn open_default(&self, key: &str) -> ::laravel::Result<StagedMedia> {
        self.open(&DiskPath::on_default(key)?).await
    }

    /// Stage a file by disk name and key.
    pub async fn open_disk(
        &self,
        disk: impl Into<String>,
        path: impl Into<String>,
    ) -> ::laravel::Result<StagedMedia> {
        self.open(&DiskPath::new(disk, path)?).await
    }

    /// Stage only the requested numbered objects from the named disk.
    pub async fn open_sequence(
        &self,
        pattern: &DiskPath,
        count: usize,
        rate: impl ToString,
        start: usize,
    ) -> ::laravel::Result<Media> {
        DiskPath::new(&pattern.disk, &pattern.path)?;
        let sequence = Sequence::new(Path::new(&pattern.path), count, rate.to_string(), start)?;
        let engine = self.engine().clone();
        let workspace = Workspace::new(&engine)?;
        let source = storage::disk(&pattern.disk)?;
        let staged = storage::build(LocalDisk::new(workspace.path().canonicalize()?))?;
        for offset in 0..count {
            engine.check()?;
            source
                .copy_to_disk_as(
                    &staged,
                    &path_text(&sequence.source(offset))?,
                    &sequence.staged_name(offset),
                )
                .await?;
        }
        let media = task::spawn_blocking(move || sequence.finish(&engine, workspace)).await??;
        let identity = media.identity();
        Ok(media.with_origin(
            ("disk-sequence", &pattern.disk, identity),
            "[image sequence]",
        ))
    }
}

impl Ffmpeg {
    /// Stage a file from the current Laravel application's default disk.
    pub async fn open_default(path: &str) -> ::laravel::Result<StagedMedia> {
        ::laravel::resolve::<MediaService>()
            .await?
            .open_default(path)
            .await
    }

    /// Stage a file from a named Laravel disk for probing or processing.
    pub async fn open_disk(
        disk: impl Into<String>,
        path: impl Into<String>,
    ) -> ::laravel::Result<StagedMedia> {
        ::laravel::resolve::<MediaService>()
            .await?
            .open_disk(disk, path)
            .await
    }

    /// Retain the uploaded bytes for the lifetime of the media, independently of the HTTP request.
    pub fn open_upload(&self, upload: &UploadedFile) -> crate::Result<Media> {
        let workspace = Arc::new(Workspace::new(self)?);
        let path = workspace.path().join("upload");
        link_or_copy(upload.path(), &path)?;
        reject_manifest_content(&path)?;
        Ok(self
            .open(path)
            .retain_workspace(workspace)
            .with_origin(("upload", upload.path()), "[upload]"))
    }
}

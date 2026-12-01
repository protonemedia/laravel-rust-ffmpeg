use crate::laravel::{DiskPath, MediaService, StagedMedia};
use crate::media::{Sequence, link_or_copy, path_text, reject_manifest_content};
use crate::{Ffmpeg, Media, Workspace};
use ::laravel::config::filesystems::LocalDisk;
use ::laravel::http::UploadedFile;
use ::laravel::{storage, task};
use std::path::Path;
use std::sync::Arc;

impl MediaService {
    pub async fn open_default(&self, key: &str) -> ::laravel::Result<StagedMedia> {
        let disk = ::laravel::config().filesystems.default.clone();
        self.open(&DiskPath::new(disk, key)?).await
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

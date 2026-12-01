use crate::{Error, Ffmpeg, Result};
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

/// Private staging directory removed when the last owner drops it.
#[derive(Debug)]
pub struct Workspace {
    directory: tempfile::TempDir,
    engine: Ffmpeg,
}

impl Workspace {
    /// Creates a `laravel-ffmpeg-` directory under [`Config::temporary_files_root`], readable
    /// only by the owner on Unix. Fails with [`Error::Cancelled`] or [`Error::Timeout`] when the
    /// engine has already been stopped.
    ///
    /// [`Config::temporary_files_root`]: crate::Config::temporary_files_root
    pub fn new(engine: &Ffmpeg) -> Result<Self> {
        engine.check()?;
        let mut builder = tempfile::Builder::new();
        builder.prefix("laravel-ffmpeg-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        Ok(Self {
            directory: builder.tempdir_in(&engine.config.temporary_files_root)?,
            engine: engine.clone(),
        })
    }

    /// Returns the workspace directory.
    pub fn path(&self) -> &Path {
        self.directory.path()
    }

    /// Copy onto the target filesystem first. The destination becomes visible in one rename.
    pub fn publish(&self, staged: &Path, destination: &Path) -> Result<()> {
        self.engine.check()?;
        let metadata = staged.symlink_metadata()?;
        if !metadata.is_file()
            || metadata.len() == 0
            || !staged
                .canonicalize()?
                .starts_with(self.path().canonicalize()?)
        {
            return Err(Error::invalid(
                "Expected a non-empty artifact in the export workspace",
            ));
        }
        let parent = destination
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(parent)?;
        let mut temp = tempfile::NamedTempFile::new_in(parent)?;
        io::copy(&mut File::open(staged)?, temp.as_file_mut())?;
        temp.as_file().sync_all()?;
        self.engine.check()?;
        temp.persist(destination).map_err(|e| e.error)?;
        Ok(())
    }
}

/// The local files published by an export.
#[derive(Clone, Debug)]
pub struct ExportResult {
    /// Paths of the published files. A multi-output export lists them in output order, and a
    /// streaming export lists its entry manifest first.
    pub files: Vec<PathBuf>,
    /// Typed file metadata recorded by HLS exports.
    pub artifacts: crate::ArtifactInventory<PathBuf>,
}

impl ExportResult {
    /// Creates a result for these published files with an empty artifact inventory.
    pub fn new(files: Vec<PathBuf>) -> Self {
        Self {
            files,
            artifacts: Default::default(),
        }
    }

    /// Returns the first published file, such as the single output or a streaming entry manifest.
    pub fn file(&self) -> Option<&Path> {
        self.files.first().map(PathBuf::as_path)
    }

    /// Returns every published file.
    pub fn files(&self) -> &[PathBuf] {
        &self.files
    }

    /// Deletes the published files, ignoring those already removed. When the artifact
    /// inventory is not empty, deletes only its owned artifacts instead.
    pub fn delete(&self) -> Result<()> {
        if !self.artifacts.is_empty() {
            return self.artifacts.delete_owned();
        }
        for file in &self.files {
            match fs::remove_file(file) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                result => result?,
            }
        }
        Ok(())
    }
}

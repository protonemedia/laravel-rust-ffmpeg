//! Build a single encode from named storage locations before opening either disk.

use super::{DiskExportResult, DiskPath, ExportJob, ExportPlan, MediaService};
use crate::export::{Output, OutputRecipe};
use ::laravel::queue::JobId;

impl MediaService {
    /// Begin an export on the application's current default disk. Workers use this captured name.
    pub fn from_default(&self, path: impl Into<String>) -> crate::Result<DiskSource<'_>> {
        self.from_disk(::laravel::config().filesystems.default.clone(), path)
    }

    /// Begin an export from a named disk. The source may be uploaded after building the plan.
    pub fn from_disk(
        &self,
        disk: impl Into<String>,
        path: impl Into<String>,
    ) -> crate::Result<DiskSource<'_>> {
        Ok(DiskSource {
            service: self,
            input: DiskPath::new(disk, path)?,
        })
    }
}

/// A disk and key awaiting encoder settings.
#[derive(Debug)]
#[must_use]
pub struct DiskSource<'a> {
    service: &'a MediaService,
    input: DiskPath,
}

impl<'a> DiskSource<'a> {
    /// Capture the closure's settings as a portable recipe for immediate or queued use.
    pub fn encode(self, configure: impl FnOnce(Output) -> Output) -> DiskEncoding<'a> {
        DiskEncoding {
            source: self,
            recipe: OutputRecipe::new(configure),
        }
    }
}

/// Encoding settings awaiting a destination. Both [`Self::to`] and [`Self::to_disk`] validate the plan.
#[derive(Debug)]
#[must_use]
pub struct DiskEncoding<'a> {
    source: DiskSource<'a>,
    recipe: crate::Result<OutputRecipe>,
}

impl<'a> DiskEncoding<'a> {
    /// Publish under another key on the source disk.
    pub fn to(self, path: impl Into<String>) -> crate::Result<DiskExport<'a>> {
        let disk = self.source.input.disk.clone();
        self.to_disk(disk, path)
    }

    /// Validate the complete plan, including options specific to the destination extension.
    pub fn to_disk(
        self,
        disk: impl Into<String>,
        path: impl Into<String>,
    ) -> crate::Result<DiskExport<'a>> {
        let recipe = self.recipe?;
        let output = DiskPath::new(disk, path)?;
        Ok(DiskExport {
            service: self.source.service,
            plan: ExportPlan::from_recipe(self.source.input, output, recipe)?,
        })
    }
}

/// A validated single-output export. Processing starts with [`Self::run`] or on the queue worker.
#[derive(Debug)]
#[must_use]
pub struct DiskExport<'a> {
    service: &'a MediaService,
    plan: ExportPlan,
}

impl DiskExport<'_> {
    /// Stage the source, encode on a blocking worker, and publish to the named destination.
    pub async fn run(&self) -> ::laravel::Result<DiskExportResult> {
        self.service.export(&self.plan).await
    }

    /// Dispatch using the application's configured FFmpeg queue settings.
    pub async fn queue(self) -> ::laravel::Result<JobId> {
        self.service.queue(self.plan).await
    }

    /// Return the native Laravel job for custom placement, delays, chains or batches.
    pub fn into_job(self) -> ExportJob {
        ExportJob::new(self.plan)
    }
}

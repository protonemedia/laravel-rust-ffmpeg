//! Build a single encode from named storage locations before opening either disk.

use super::{DiskExportResult, DiskPath, ExportJob, ExportPlan, JobResult, MediaService, queued};
use crate::Ffmpeg;
use crate::export::{Output, OutputRecipe};
use ::laravel::queue::{JobId, PendingDispatch};

impl Ffmpeg {
    /// Begin an export on the current Laravel application's default disk.
    /// The plan captures the disk name now, including when a worker will run it later.
    pub fn from_default(path: impl Into<String>) -> crate::Result<DiskSource<'static>> {
        Ok(DiskSource::new(DiskPath::on_default(path)?, None))
    }

    /// Build an export from a named Laravel disk without opening the source.
    pub fn from_disk(
        disk: impl Into<String>,
        path: impl Into<String>,
    ) -> crate::Result<DiskSource<'static>> {
        Ok(DiskSource::new(DiskPath::new(disk, path)?, None))
    }

    /// Look up the receipt of a queued export in the application's results disk.
    pub async fn result(id: JobId) -> ::laravel::Result<Option<JobResult>> {
        ::laravel::resolve::<MediaService>().await?.result(id).await
    }
}

impl MediaService {
    /// Begin an export on the application's current default disk. Workers use this captured name.
    pub fn from_default(&self, path: impl Into<String>) -> crate::Result<DiskSource<'_>> {
        Ok(DiskSource::new(DiskPath::on_default(path)?, Some(self)))
    }

    /// Begin an export from a named disk. The source may be uploaded after building the plan.
    pub fn from_disk(
        &self,
        disk: impl Into<String>,
        path: impl Into<String>,
    ) -> crate::Result<DiskSource<'_>> {
        Ok(DiskSource::new(DiskPath::new(disk, path)?, Some(self)))
    }
}

/// A named input whose encoder settings can be chained before choosing a destination.
pub type DiskSource<'a> = Output<DiskInput<'a>>;

#[doc(hidden)]
#[derive(Debug)]
pub struct DiskInput<'a> {
    service: Option<&'a MediaService>,
    input: DiskPath,
}

impl<'a> DiskSource<'a> {
    fn new(input: DiskPath, service: Option<&'a MediaService>) -> Self {
        Output::with_state(DiskInput { input, service })
    }

    /// Apply a reusable configuration function to this output's current settings.
    pub fn encode(self, configure: impl FnOnce(Output) -> Output) -> DiskEncoding<'a> {
        let (source, output) = self.into_parts();
        DiskEncoding {
            source,
            recipe: configure(output).into_recipe(),
        }
    }

    /// Finish the plan on the input disk.
    pub fn to(self, path: impl Into<String>) -> crate::Result<DiskExport<'a>> {
        self.encode(std::convert::identity).to(path)
    }

    /// Finish the plan on the selected disk.
    pub fn to_disk(
        self,
        disk: impl Into<String>,
        path: impl Into<String>,
    ) -> crate::Result<DiskExport<'a>> {
        self.encode(std::convert::identity).to_disk(disk, path)
    }
}

/// Encoding settings awaiting a destination. Both [`Self::to`] and [`Self::to_disk`] validate the plan.
#[derive(Debug)]
#[must_use]
pub struct DiskEncoding<'a> {
    source: DiskInput<'a>,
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
    service: Option<&'a MediaService>,
    plan: ExportPlan,
}

impl DiskExport<'_> {
    /// Stage the source, encode on a blocking worker, and publish to the named destination.
    pub async fn run(&self) -> ::laravel::Result<DiskExportResult> {
        match self.service {
            Some(service) => service.export(&self.plan).await,
            None => self.plan.run().await,
        }
    }

    /// Dispatch using the application's configured FFmpeg queue settings.
    pub async fn queue(self) -> ::laravel::Result<JobId> {
        self.dispatch().await.map(queued)
    }

    /// Customize the connection, queue, or delay before awaiting dispatch. Awaiting returns
    /// `Some(JobId)`, because export jobs aren't unique.
    pub fn dispatch(self) -> PendingDispatch<ExportJob> {
        self.into_job().dispatch()
    }

    /// Return the native Laravel job for custom placement, delays, chains or batches.
    pub fn into_job(self) -> ExportJob {
        ExportJob::new(self.plan)
    }
}

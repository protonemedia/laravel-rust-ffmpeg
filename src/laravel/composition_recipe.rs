//! Durable multi-input and multi-output encoding on named Laravel disks.
//!
//! Inputs are numbered in declaration order. Each output specifies its destination disk,
//! stream maps, and encoding recipe. All outputs are validated before the first upload.
//!
//! ```no_run
//! use laravel_ffmpeg::export::Output;
//! use laravel_ffmpeg::{Ffmpeg, laravel::DiskPath};
//! use laravel_ffmpeg::laravel::composition_recipe::CompositionPlan;
//!
//! async fn publish() -> laravel::Result<()> {
//!     let movie = DiskPath::new("uploads", "lesson.mkv")?;
//!     let narration = DiskPath::new("uploads", "narration.wav")?;
//!     let rendered = DiskPath::new("video", "lesson.mp4")?;
//!     let podcast = DiskPath::new("audio", "lesson.m4a")?;
//!     let plan = CompositionPlan::new(movie).input(narration)
//!         .output(Output::default().video("libx264").audio("aac").to(rendered)?
//!             .map("0:v:0").map("1:a:0"))
//!         .output(Output::default().audio("aac").to(podcast)?.map("1:a:0"));
//!     let id = plan.queue().await?;
//!     let _receipt = Ffmpeg::result(id).await?;
//!     Ok(())
//! }
//! ```
use super::{
    DiskExportResult, DiskPath, DiskPublicationError, JobResult, MediaService, Sealed,
    current_config, export_job_options, queued, with_export_lock,
};
use crate::export::{Export, Output, OutputRecipe, Watermark};
use crate::{Error, Ffmpeg, Media, Workspace};
use ::laravel::queue::{self, Attempt, Job, JobId, JobOptions, PendingDispatch, Queueable};
use ::laravel::{Result, storage, task};
use laravel::config::filesystems::LocalDisk;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// One destination of a [`CompositionPlan`] with its encoding recipe, stream maps and filters.
/// Create it with [`Output::to`] or [`Output::to_disk`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompositionOutput {
    destination: DiskPath,
    recipe: OutputRecipe,
    #[serde(default)]
    maps: Vec<String>,
    #[serde(default)]
    metadata: SourceSelection,
    #[serde(default)]
    chapters: SourceSelection,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    before_filters: Vec<ResourceFilter>,
    #[serde(default)]
    filters: Vec<ResourceFilter>,
}

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SourceSelection {
    #[default]
    Recipe,
    Input(usize),
    Omit,
}
impl SourceSelection {
    fn override_source(self) -> Option<Option<usize>> {
        match self {
            Self::Recipe => None,
            Self::Input(n) => Some(Some(n)),
            Self::Omit => Some(None),
        }
    }
}

impl Output {
    /// Validate the settings and assign a named-disk destination for a composition.
    pub fn to(self, destination: DiskPath) -> crate::Result<CompositionOutput> {
        Ok(CompositionOutput::new(destination, self.into_recipe()?))
    }

    /// Assign a destination by disk name and key.
    pub fn to_disk(
        self,
        disk: impl Into<String>,
        path: impl Into<String>,
    ) -> crate::Result<CompositionOutput> {
        self.to(DiskPath::new(disk, path)?)
    }
}

impl CompositionOutput {
    /// Keep the recipe’s metadata and chapter settings unless a different input is selected.
    pub fn new(destination: DiskPath, recipe: OutputRecipe) -> Self {
        Self {
            destination,
            recipe,
            maps: vec![],
            metadata: SourceSelection::Recipe,
            chapters: SourceSelection::Recipe,
            before_filters: vec![],
            filters: vec![],
        }
    }
    /// Returns the location the output is published to.
    #[must_use]
    pub fn destination(&self) -> &DiskPath {
        &self.destination
    }
    /// Adds an FFmpeg stream map, such as `1:a:0` or a graph label like `[preview]`, after any
    /// maps in the recipe.
    #[must_use]
    pub fn map(mut self, spec: impl Into<String>) -> Self {
        self.maps.push(spec.into());
        self
    }
    /// Copies global metadata from the input with this zero-based index. `None` omits metadata.
    #[must_use]
    pub fn metadata_from(mut self, source: Option<usize>) -> Self {
        self.metadata = source.map_or(SourceSelection::Omit, SourceSelection::Input);
        self
    }
    /// Copies chapters from the input with this zero-based index. `None` omits chapters.
    #[must_use]
    pub fn chapters_from(mut self, source: Option<usize>) -> Self {
        self.chapters = source.map_or(SourceSelection::Omit, SourceSelection::Input);
        self
    }
    /// Apply a resource filter before the output recipe's filters, in registration order.
    #[must_use]
    pub fn before_filters(mut self, filter: ResourceFilter) -> Self {
        self.before_filters.push(filter);
        self
    }

    /// Apply a resource filter after the output recipe's filters, in registration order.
    #[must_use]
    pub fn filter(mut self, filter: ResourceFilter) -> Self {
        self.filters.push(filter);
        self
    }
}

/// A video filter that reads named [`Resource`]s of the plan. Resource names start with an
/// ASCII letter and contain only letters, digits and `_`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ResourceFilter {
    /// Applies a 3D lookup table with FFmpeg's `lut3d` filter.
    Lut3d {
        /// Name of the [`Resource::File`] holding the table, such as a `.cube` file.
        name: String,
    },
    /// Draws subtitles onto the video with FFmpeg's `subtitles` filter.
    BurnSubtitles {
        /// Name of the [`Resource::Subtitle`] to draw.
        name: String,
    },
    /// Draws text with FFmpeg's `drawtext` filter, without expanding `%{...}` sequences.
    DrawText {
        /// Name of the [`Resource::File`] holding the font.
        font: String,
        /// Name of the resource holding the text, usually a [`Resource::Text`].
        text: String,
        /// Font size passed to `fontsize`. Must be positive.
        size: u32,
        /// Horizontal offset in pixels from the frame's left edge.
        x: i32,
        /// Vertical offset in pixels from the frame's top edge.
        y: i32,
        /// Text color as a name, such as `white`, or as hex `#RRGGBB` or `0xRRGGBB` with an
        /// optional alpha byte.
        color: String,
    },
}
/// A file or text that [`ResourceFilter`]s reference by name. Register it with
/// [`CompositionPlan::resource`]. The worker stages it in its private workspace.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Resource {
    /// A disk file, such as a LUT or font.
    File {
        /// Location of the file.
        path: DiskPath,
    },
    /// A standalone subtitle file. Staging fails unless it contains only subtitle streams.
    Subtitle {
        /// Location of the subtitle file.
        path: DiskPath,
    },
    /// Inline text written to a file on the worker.
    Text {
        /// The text. It may not contain NUL.
        content: String,
    },
}
/// Placement of an [`Overlay`] on one axis.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Edge {
    /// Margin in pixels from the left or top edge.
    Near(u32),
    /// Centered on this axis.
    Center,
    /// Margin in pixels from the right or bottom edge.
    Far(u32),
}

/// A watermark image from a named disk, drawn over the primary input's video in every output.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Overlay {
    /// Location of a PNG or JPEG image, or a GIF.
    pub image: DiskPath,
    /// Horizontal placement. Defaults to the right edge with no margin.
    pub horizontal: Edge,
    /// Vertical placement. Defaults to the bottom edge with no margin.
    pub vertical: Edge,
    /// Scaled size as `(width, height)` in pixels. A `None` side keeps the aspect ratio, but at
    /// least one side must be set. `None` keeps the image size.
    pub size: Option<(Option<u32>, Option<u32>)>,
    /// Opacity from 0 (transparent) to 1 (opaque). Defaults to 1.
    pub opacity: f64,
    /// Repeats a GIF for the length of the video. Only GIF images may loop. Defaults to false.
    pub looping: bool,
}
impl Overlay {
    /// Places `image` in the bottom-right corner at full opacity, without scaling or looping.
    pub fn new(image: DiskPath) -> Self {
        Self {
            image,
            horizontal: Edge::Far(0),
            vertical: Edge::Far(0),
            size: None,
            opacity: 1.,
            looping: false,
        }
    }
    fn position(&self) -> Watermark {
        let center = Watermark::default().center();
        let mark = match self.horizontal {
            Edge::Near(x) => center.left(x),
            Edge::Far(x) => center.right(x),
            Edge::Center => center,
        };
        let mark = match self.vertical {
            Edge::Near(y) => mark.top(y),
            Edge::Far(y) => mark.bottom(y),
            Edge::Center => mark,
        };
        let mark = match self.size {
            Some((w, h)) => mark.size(w, h),
            None => mark,
        };
        mark.opacity(self.opacity).looping(self.looping)
    }
}

/// A serializable composition. Call validate before storing or dispatching it.
/// Disk locations are resolved when the worker runs.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(try_from = "PlanData")]
pub struct CompositionPlan(PlanData);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PlanData {
    inputs: Vec<DiskPath>,
    outputs: Vec<CompositionOutput>,
    #[serde(default)]
    graph: Vec<String>,
    #[serde(default)]
    resources: BTreeMap<String, Resource>,
    #[serde(default)]
    overlays: Vec<Overlay>,
    #[serde(default)]
    cover: Option<DiskPath>,
}

type Locations = BTreeMap<(String, String), Media>;
fn id(p: &DiskPath) -> (String, String) {
    (p.disk.clone(), p.path.clone())
}

impl CompositionPlan {
    /// Render and publish this composition with the current Laravel application's FFmpeg service.
    pub async fn run(&self) -> Result<DiskExportResult> {
        ::laravel::resolve::<MediaService>()
            .await?
            .compose(self)
            .await
    }

    /// Validate the complete composition and dispatch it to the configured queue.
    pub async fn queue(self) -> Result<JobId> {
        CompositionJob::new(self)?.dispatch().await.map(queued)
    }

    /// Starts a plan with `input` as input 0.
    pub fn new(input: DiskPath) -> Self {
        Self(PlanData {
            inputs: vec![input],
            outputs: vec![],
            graph: vec![],
            resources: BTreeMap::new(),
            overlays: vec![],
            cover: None,
        })
    }
    /// Adds an input. Inputs are numbered in the order added, starting at 0.
    #[must_use]
    pub fn input(mut self, input: DiskPath) -> Self {
        self.0.inputs.push(input);
        self
    }
    /// Adds an output. One FFmpeg run encodes every output, and all outputs must use the same
    /// pass count.
    #[must_use]
    pub fn output(mut self, output: CompositionOutput) -> Self {
        self.0.outputs.push(output);
        self
    }
    /// Returns the inputs, in the order they're numbered.
    #[must_use]
    pub fn inputs(&self) -> &[DiskPath] {
        &self.0.inputs
    }
    /// Returns the outputs, in the order they were added.
    #[must_use]
    pub fn outputs(&self) -> &[CompositionOutput] {
        &self.0.outputs
    }
    /// Appends a filter graph. Repeated calls are joined with `;`. Queued graphs may only use
    /// self-contained filters; attach files with [`ResourceFilter`]s instead.
    #[must_use]
    pub fn filter_complex(mut self, graph: impl Into<String>) -> Self {
        self.0.graph.push(graph.into());
        self
    }
    /// Registers a named resource for [`ResourceFilter`]s. Fails when the name is already
    /// registered. Validation also fails when no filter uses the resource.
    pub fn resource(mut self, name: impl Into<String>, resource: Resource) -> crate::Result<Self> {
        if self.0.resources.insert(name.into(), resource).is_some() {
            return Err(Error::invalid("Duplicate resource name"));
        }
        Ok(self)
    }
    /// Adds an image overlay. Overlays are drawn in the order added.
    #[must_use]
    pub fn watermark(mut self, overlay: Overlay) -> Self {
        self.0.overlays.push(overlay);
        self
    }
    /// Attaches a PNG or JPEG image as cover art. Fails when a cover is already attached.
    pub fn cover_art(mut self, image: DiskPath) -> crate::Result<Self> {
        if self.0.cover.replace(image).is_some() {
            return Err(Error::invalid("Only one cover image can be attached"));
        }
        Ok(self)
    }
    fn locations(&self) -> impl Iterator<Item = &DiskPath> {
        self.0
            .inputs
            .iter()
            .chain(self.0.overlays.iter().map(|o| &o.image))
            .chain(self.0.cover.iter())
            .chain(self.0.resources.values().filter_map(|r| match r {
                Resource::File { path } | Resource::Subtitle { path } => Some(path),
                Resource::Text { .. } => None,
            }))
    }
    fn destinations(&self, parent: &Path) -> Vec<PathBuf> {
        self.0
            .outputs
            .iter()
            .enumerate()
            .map(|(i, o)| {
                parent.join(format!(
                    "output-{i}.{}",
                    o.destination.extension().unwrap_or_default()
                ))
            })
            .collect()
    }
    /// Checks the plan without reading any file: locations, distinct destinations, output
    /// containers, pass counts, graphs and the FFmpeg arguments the plan would produce.
    pub fn validate(&self) -> crate::Result<()> {
        if self.0.inputs.is_empty() || self.0.outputs.is_empty() {
            return Err(Error::invalid(
                "A composition needs at least one source and one output",
            ));
        }
        let engine = Ffmpeg::default();
        let mut sources = Locations::new();
        for path in self.locations() {
            path.validate()?;
            crate::media::standalone_path(Path::new(&path.path))?;
            sources
                .entry(id(path))
                .or_insert_with(|| engine.open(&path.path));
        }
        let mut dests = BTreeSet::new();
        for output in &self.0.outputs {
            let path = &output.destination;
            path.validate()?;
            // Use the ordinary durable encoder's single-file muxer rules.
            super::ExportOperation::Encode.validate(path)?;
            if sources.contains_key(&id(path)) || !dests.insert(id(path)) {
                return Err(Error::invalid(
                    "Composition destinations must be distinct from all inputs and each other",
                ));
            }
            if output.recipe.uses_two_pass() != self.0.outputs[0].recipe.uses_two_pass() {
                return Err(Error::invalid("All outputs must use the same pass count"));
            }
        }
        for g in &self.0.graph {
            crate::export::validate_queue_graph(g)?;
        }
        self.build(&sources, &self.destinations(Path::new("")))?
            .inspect()?;
        Ok(())
    }
    fn build(&self, sources: &Locations, outputs: &[PathBuf]) -> crate::Result<Export> {
        let media = |p: &DiskPath| {
            sources
                .get(&id(p))
                .cloned()
                .ok_or_else(|| Error::invalid("Missing staged composition resource"))
        };
        let mut export = media(&self.0.inputs[0])?.export();
        for src in self.0.inputs.iter().skip(1) {
            export = export.input(media(src)?);
        }
        for (name, resource) in &self.0.resources {
            export = match resource {
                Resource::Text { content } => export.text_resource(name, content),
                Resource::File { path } | Resource::Subtitle { path } => {
                    let src = media(path)?;
                    let file = src
                        .local_path()
                        .ok_or_else(|| Error::invalid("Expected a locally staged filter file"))?;
                    if matches!(resource, Resource::File { .. }) {
                        export.resource(name, file)
                    } else {
                        export.subtitle_resource(name, file)
                    }
                }
            };
        }
        for mark in &self.0.overlays {
            export = export.watermark(media(&mark.image)?, mark.position());
        }
        if let Some(cover) = &self.0.cover {
            export = export.cover_art(media(cover)?);
        }
        for g in &self.0.graph {
            export = export.filter_complex(g);
        }
        if self.0.outputs[0].recipe.uses_two_pass() {
            export = export.two_pass();
        }
        for (output, staged) in self.0.outputs.iter().zip(outputs) {
            let before = output
                .before_filters
                .iter()
                .map(ResourceFilter::expression)
                .collect::<crate::Result<Vec<_>>>()?;
            let filters = output
                .filters
                .iter()
                .map(|f| f.expression())
                .collect::<crate::Result<Vec<_>>>()?;
            export = export.output(staged, |o: Output| {
                let mut out = output.recipe.apply_to(
                    o,
                    output.metadata.override_source(),
                    output.chapters.override_source(),
                    before,
                );
                for map in &output.maps {
                    out = out.map(map);
                }
                for filter in filters {
                    out = out.video_filter(filter);
                }
                out
            });
        }
        Ok(export)
    }
}
impl TryFrom<PlanData> for CompositionPlan {
    type Error = Error;
    fn try_from(data: PlanData) -> crate::Result<Self> {
        let plan = Self(data);
        plan.validate()?;
        Ok(plan)
    }
}
impl ResourceFilter {
    fn expression(&self) -> crate::Result<String> {
        let name = |s: &str| {
            if !s.starts_with(|c: char| c.is_ascii_alphabetic())
                || !s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                return Err(Error::invalid("Invalid filter resource name"));
            }
            Ok(format!("{{{{{s}}}}}"))
        };
        match self {
            Self::Lut3d { name: n } => Ok(format!("lut3d=file={}", name(n)?)),
            Self::BurnSubtitles { name: n } => Ok(format!("subtitles=filename={}", name(n)?)),
            Self::DrawText {
                font,
                text,
                size,
                x,
                y,
                color,
            } => {
                if *size == 0 || !crate::export::valid_color(color) {
                    return Err(Error::invalid("Invalid queued drawtext settings"));
                }
                Ok(format!(
                    "drawtext=fontfile={}:textfile={}:expansion=none:reload=0:fontsize={size}:x={x}:y={y}:fontcolor={color}",
                    name(font)?,
                    name(text)?
                ))
            }
        }
    }
}

impl MediaService {
    /// Stage each distinct disk object once, encode all outputs together and verify them before publishing.
    pub async fn compose(&self, plan: &CompositionPlan) -> Result<DiskExportResult> {
        plan.validate()?;
        let mut disks = BTreeMap::new();
        for output in &plan.0.outputs {
            let path = &output.destination;
            if path.disk == self.config.results_disk && path.path.starts_with("ffmpeg/jobs/") {
                return Err(
                    Error::invalid("Job receipt paths are reserved on the results disk").into(),
                );
            }
            if !disks.contains_key(&path.disk) {
                disks.insert(path.disk.clone(), path.resolve_disk()?);
            }
        }
        let mut sources = Locations::new();
        for path in plan.locations() {
            if let std::collections::btree_map::Entry::Vacant(slot) = sources.entry(id(path)) {
                slot.insert(self.open(path).await?.media);
            }
        }
        let plan = plan.clone();
        let destinations = plan
            .0
            .outputs
            .iter()
            .map(|output| output.destination.clone())
            .collect::<Vec<_>>();
        let fake = self.engine.fake.active();
        let failure = fake.as_ref().and_then(|fake| {
            destinations
                .iter()
                .find_map(|destination| fake.failure_for(&destination.path))
        });
        let mut inputs: Vec<DiskPath> = Vec::new();
        for input in plan.locations() {
            if !inputs.contains(input) {
                inputs.push(input.clone());
            }
        }
        let (stop, guard) = tokio::sync::watch::channel(());
        let (workspace, transfers, total) = task::spawn_blocking(move || -> crate::Result<_> {
            for media in sources.values_mut() {
                if let Some(failure) = &failure {
                    media.engine = media.engine.clone().failing(failure.clone());
                }
                let original = media.engine.clone();
                let stop = stop.clone();
                media.engine = media.engine.clone().cancel_when(move || {
                    stop.is_closed() || matches!(original.check(), Err(Error::Cancelled))
                });
            }
            let work = Workspace::new(&sources[&id(&plan.0.inputs[0])].engine)?;
            let paths = plan.destinations(work.path());
            let exported = plan.build(&sources, &paths)?.save_outputs()?;
            if paths != exported.files {
                return Err(Error::invalid("Unexpected composition inventory"));
            }
            let mut transfers = Vec::new();
            let mut total = 0u64;
            for (file, target) in paths.iter().zip(destinations) {
                let key = file
                    .strip_prefix(work.path())
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_owned();
                let bytes = file.metadata()?.len();
                total = total
                    .checked_add(bytes)
                    .ok_or_else(|| Error::invalid("Composition size exceeds supported range"))?;
                transfers.push((key, target, bytes));
            }
            Ok((work, transfers, total))
        })
        .await??;
        let local = storage::build(LocalDisk::new(workspace.path()))?;
        let mut published = Vec::new();
        let mut artifacts = crate::ArtifactInventory::default();
        for (key, dest, bytes) in transfers {
            if let Err(cause) = local
                .copy_to_disk_as(&disks[&dest.disk], &key, &dest.path)
                .await
            {
                return Err(DiskPublicationError::new(dest, published, cause).into());
            }
            artifacts
                .0
                .push(crate::Artifact::output(dest.clone(), bytes));
            published.push(dest);
        }
        drop(guard);
        let result = DiskExportResult {
            artifacts,
            output: published[0].clone(),
            files: published,
            bytes: total,
            playback: None,
        };
        if let Some(fake) = fake {
            fake.record(crate::testing::SavedExport {
                plan: None,
                inputs,
                output: result.output.clone(),
                result: result.clone(),
            });
        }
        Ok(result)
    }
    /// Validates the plan and dispatches it to the configured queue, like [`CompositionPlan::queue`].
    pub async fn queue_composition(&self, plan: CompositionPlan) -> Result<JobId> {
        plan.queue().await
    }
}

/// Runs a [`CompositionPlan`] on a worker and records its [`JobResult`] under the job ID.
#[derive(Clone, Debug, Queueable, Serialize, Deserialize)]
pub struct CompositionJob {
    plan: Sealed<CompositionPlan>,
}

impl CompositionJob {
    /// Validates the plan and wraps it in a job. The serialized payload holds the plan encrypted
    /// with the application key.
    pub fn new(plan: CompositionPlan) -> crate::Result<Self> {
        plan.validate()?;
        Ok(Self { plan: Sealed(plan) })
    }
    /// Prepares a dispatch on the configured queue connection and queue. The pending dispatch
    /// can override both. Awaiting it returns `Some(JobId)`, because composition jobs aren't
    /// unique.
    pub fn dispatch(self) -> PendingDispatch<Self> {
        let config = current_config();
        let mut pending = queue::dispatch(self);
        if let Some(q) = config.queue {
            pending = pending.on_queue(q);
        }
        if let Some(c) = config.queue_connection {
            pending = pending.on_connection(c);
        }
        pending
    }

    /// Returns the plan the job runs, such as to check its outputs in a queue fake assertion.
    #[must_use]
    pub fn plan(&self) -> &CompositionPlan {
        &self.plan.0
    }
}
impl Job for CompositionJob {
    const NAME: &'static str = "laravel-ffmpeg.compose.v1";
    fn options() -> JobOptions {
        export_job_options()
    }
    async fn handle(self, attempt: &Attempt) -> Result<()> {
        let service = ::laravel::resolve::<MediaService>().await?;
        with_export_lock(&format!("job:{}", attempt.id()), async {
            if matches!(
                service.result(attempt.id()).await?,
                Some(JobResult::Completed { .. })
            ) {
                return Ok(());
            }
            let result = service.compose(&self.plan.0).await?;
            service
                .record(
                    attempt.id(),
                    JobResult::Completed {
                        attempt: attempt.number(),
                        result,
                    },
                )
                .await
        })
        .await
    }
    async fn failed(self, error: &::laravel::Error, attempt: &Attempt) -> Result<()> {
        let service = ::laravel::resolve::<MediaService>().await?;
        with_export_lock(&format!("job:{}", attempt.id()), async {
            if matches!(
                service.result(attempt.id()).await?,
                Some(JobResult::Completed { .. })
            ) {
                return Ok(());
            }
            let output = self.plan.0.0.outputs[0].destination.clone();
            service
                .record(
                    attempt.id(),
                    JobResult::Failed {
                        attempt: attempt.number(),
                        output,
                        published: DiskPublicationError::published_from(error).to_vec(),
                    },
                )
                .await
        })
        .await
    }
}
crate::laravel::register_job!(CompositionJob);

//! Queue an adaptive VOD presentation on Laravel workers. Register FfmpegServiceProvider,
//! enable the application's database driver and migrate Laravel's queue batch tables.
//! Workers share the named input, output and private results disks. Use a shared Laravel
//! lock-capable cache store when workers run in different processes.
//!
//! Build a [`ParallelHls`] inside the application scope. Its [`PendingParallelHls`]
//! can dispatch immediately, supply a job to an existing chain, or start a native chain.
//! Keep the [`ParallelExport`] to retrieve completion or failure inventories. Configure the
//! same Laravel APP_KEY on dispatchers and workers so they can open encrypted job payloads.
//!
//! Encrypted presentations store key bytes on a separate private named disk, defaulting to
//! the results disk. Configure a private bucket policy or a private local root. The media
//! playlists refer to logical key IDs. Serve them through signed playback with
//! [`crate::playback::PlaybackInventory::from_disk`] and the completion receipt's descriptor.
//! The owned inventory contains the physical key locations for cleanup.
//!
//! ```no_run
//! # use laravel_ffmpeg::{laravel::DiskPath, parallel_hls::ParallelHls, streaming::HlsVariant};
//! # async fn example() -> laravel::Result<()> {
//! let queued = ParallelHls::new(DiskPath::new("uploads", "lesson.mp4")?,
//!     DiskPath::new("media", "lessons/master.m3u8")?, 4.0)
//!     .variant(HlsVariant::new("small", 800_000).resize(640, 360))
//!     .variant(HlsVariant::new("large", 2_400_000))
//!     .encrypt().key_disk("private-keys").on_queue("conversions").dispatch().await?;
//! let ticket = serde_json::to_string(&queued.export)?;
//! # Ok(()) }
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::Path;
use std::time::Duration;

use ::laravel::config::filesystems::{DiskConfig, LocalDisk};
use ::laravel::queue::{
    self, Attempt, Batch, BatchId, Job, JobOptions, PendingBatch, PendingChain, Queueable, callback,
};
use ::laravel::storage::{self, Disk};
use ::laravel::str::{Uuid, uuid7};
use ::laravel::stream::TryStreamExt;
use ::laravel::{Result, event, task};
use serde::{Deserialize, Serialize};

use crate::laravel::{
    DiskExportResult, DiskPath, LaravelConfig, MediaService, Sealed, export_job_options, queued,
    with_export_lock as locked,
};
use crate::playback::DiskInventory;
use crate::streaming::{
    Encryption, HlsExport, HlsVariant, Presentation, Rendition, ResourceKind, merge_hls_parts,
};
use crate::{Error, Workspace};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Encoding {
    inputs: Vec<DiskPath>,
    seconds: f64,
    fragmented: bool,
    two_pass: bool,
    encryption: Option<usize>, // 0 selects a fresh key per group, positive values rotate keys.
    clip: Option<(f64, f64)>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Group {
    variants: Vec<HlsVariant>,
    renditions: Vec<Rendition>,
}

/// Serializable variants use the same maps, encoders, filters and bitrates as direct HLS exports.
#[derive(Debug)]
pub struct ParallelHls {
    encoding: Encoding,
    output: DiskPath,
    tracks: Group,
    key_disk: Option<String>,
    connection: Option<String>,
    queue: Option<String>,
}

impl ParallelHls {
    /// Starts an export of `input` with segments of `segment_seconds`, from 0.1 to 3600. `output`
    /// names the `.m3u8` master; the finalizer publishes a versioned copy beside it.
    pub fn new(input: DiskPath, output: DiskPath, segment_seconds: f64) -> Self {
        Self {
            encoding: Encoding {
                inputs: vec![input],
                seconds: segment_seconds,
                fragmented: false,
                two_pass: false,
                encryption: None,
                clip: None,
            },
            output,
            tracks: Group::default(),
            key_disk: None,
            connection: None,
            queue: None,
        }
    }

    /// Adds a variant. Variants that share an audio or subtitle group are encoded in the same job.
    #[must_use]
    pub fn variant(mut self, variant: HlsVariant) -> Self {
        self.tracks.variants.push(variant);
        self
    }

    /// Adds an alternate audio or subtitle rendition. A variant must reference its group.
    #[must_use]
    pub fn rendition(mut self, rendition: Rendition) -> Self {
        self.tracks.renditions.push(rendition);
        self
    }

    /// Adds another input after the primary one. Every job stages all inputs.
    #[must_use]
    pub fn add_input(mut self, input: DiskPath) -> Self {
        self.encoding.inputs.push(input);
        self
    }

    /// Uses fragmented MP4 segments. Cannot be combined with encryption.
    #[must_use]
    pub fn fmp4(mut self) -> Self {
        self.encoding.fragmented = true;
        self
    }
    /// Encodes each group's variants in two passes.
    #[must_use]
    pub fn two_pass(mut self) -> Self {
        self.encoding.two_pass = true;
        self
    }
    /// Exports `duration` seconds starting at `start` seconds. Both must be finite, `start`
    /// nonnegative and `duration` positive.
    #[must_use]
    pub fn clip(mut self, start: f64, duration: f64) -> Self {
        self.encoding.clip = Some((start, duration));
        self
    }
    /// Encrypts segments with AES-128. Each job generates a random key and stores it on the key disk.
    #[must_use]
    pub fn encrypt(mut self) -> Self {
        self.encoding.encryption = Some(0);
        self
    }
    /// Store AES keys on a dedicated private Laravel disk. Defaults to the results disk.
    #[must_use]
    pub fn key_disk(mut self, disk: impl Into<String>) -> Self {
        self.key_disk = Some(disk.into());
        self
    }
    /// Encrypts segments with AES-128 and switches to a new random key every `segments` segments.
    #[must_use]
    pub fn rotate_keys(mut self, segments: std::num::NonZeroUsize) -> Self {
        self.encoding.encryption = Some(segments.get());
        self
    }
    /// Selects the queue connection. Defaults to [`LaravelConfig::queue_connection`].
    #[must_use]
    pub fn on_connection(mut self, connection: impl Into<String>) -> Self {
        self.connection = Some(connection.into());
        self
    }
    /// Selects the queue. Defaults to [`LaravelConfig::queue`].
    #[must_use]
    pub fn on_queue(mut self, queue: impl Into<String>) -> Self {
        self.queue = Some(queue.into());
        self
    }

    /// Validates the export in the application scope and groups the variants into jobs without
    /// dispatching them. Fails for a destination other than `.m3u8`, an invalid segment duration
    /// or clip, fMP4 with encryption, duplicate variants, unmatched rendition groups, or a key
    /// disk that could expose its keys.
    pub fn pending(self) -> Result<PendingParallelHls> {
        for location in self.encoding.inputs.iter().chain([&self.output]) {
            DiskPath::new(&location.disk, &location.path)?;
        }
        let output = Path::new(&self.output.path);
        if output.extension().and_then(|v| v.to_str()) != Some("m3u8")
            || !(0.1..=3600.).contains(&self.encoding.seconds)
            || (self.encoding.fragmented && self.encoding.encryption.is_some())
            || self
                .encoding
                .clip
                .is_some_and(|(s, d)| !s.is_finite() || s < 0. || !d.is_finite() || d <= 0.)
        {
            return Err(Error::invalid(
                "Invalid parallel HLS destination, segment duration, clip or encryption",
            )
            .into());
        }
        let groups = partition(self.tracks)?;
        let config = ::laravel::config::config();
        let config = config.section::<LaravelConfig>();
        let key_disk = if self.encoding.encryption.is_some() {
            let disk = self.key_disk.unwrap_or_else(|| config.results_disk.clone());
            validate_key_disk(&disk, &self.output.disk)?;
            Some(disk)
        } else {
            None
        };
        let export = ParallelExport {
            key_disk,
            id: uuid7(),
            output: self.output,
            results_disk: config.results_disk.clone(),
            groups: groups.len(),
        };
        Ok(PendingParallelHls {
            plan: ParallelPlan {
                export,
                groups,
                encoding: self.encoding,
            },
            connection: self.connection.or_else(|| config.queue_connection.clone()),
            queue: self.queue.or_else(|| config.queue.clone()),
        })
    }

    /// Validates the export with [`ParallelHls::pending`] and dispatches its chain.
    pub async fn dispatch(self) -> Result<DispatchedParallelHls> {
        self.pending()?.dispatch().await
    }
}

// A read-through disk can expose its fallback or promote its contents to its primary.
// Check the backing stores as well as their names before sending any key material.
fn validate_key_disk(keys: &str, media: &str) -> Result<()> {
    use ::laravel::config::filesystems::Filesystems;
    fn stores<'a>(config: &'a Filesystems, name: &'a str) -> Result<Vec<&'a DiskConfig>> {
        let mut pending = vec![name];
        let mut visited = BTreeSet::new();
        let mut stores = Vec::new();
        while let Some(name) = pending.pop() {
            if !visited.insert(name) {
                continue;
            }
            match config
                .disks
                .get(name)
                .ok_or_else(|| Error::invalid(format!("Unknown HLS disk {name}")))?
            {
                DiskConfig::ReadThrough(d) => {
                    pending.extend([d.primary.as_str(), d.fallback.as_str()])
                }
                disk => stores.push(disk),
            }
        }
        Ok(stores)
    }
    fn public(d: &DiskConfig) -> bool {
        match d {
            DiskConfig::Local(d) => d.public,
            DiskConfig::S3(d) => d.public_url.is_some(),
            DiskConfig::LaravelCloud(d) => d.public_url.is_some(),
            DiskConfig::ReadThrough(_) => false,
        }
    }
    // Different endpoint spellings can address the same bucket. A key disk needs its own bucket name.
    fn bucket(d: &DiskConfig) -> Option<&str> {
        match d {
            DiskConfig::S3(d) => Some(&d.bucket),
            DiskConfig::LaravelCloud(d) => Some(&d.bucket),
            _ => None,
        }
    }
    // A configured disk root may be created lazily on the first write.
    fn local_path(path: std::path::PathBuf) -> crate::Result<std::path::PathBuf> {
        let path = std::path::absolute(path)?;
        for ancestor in path.ancestors() {
            if let Ok(existing) = ancestor.canonicalize() {
                let mut normalized = existing;
                for c in path.strip_prefix(ancestor).unwrap().components() {
                    match c {
                        std::path::Component::Normal(n) => normalized.push(n),
                        std::path::Component::ParentDir => {
                            normalized.pop();
                        }
                        _ => (),
                    }
                }
                return Ok(normalized);
            }
        }
        Err(Error::invalid("Cannot resolve HLS storage root"))
    }

    let config = ::laravel::config::config();
    let mut exposed = stores(&config.filesystems, media)?;
    exposed.extend(config.filesystems.disks.values().filter(|d| public(d)));
    let invalid =
        || Error::invalid("HLS keys require a separate private disk outside public media storage");
    let stage = local_path(
        config
            .section::<LaravelConfig>()
            .engine
            .temporary_files_root
            .clone(),
    )?;
    if stage.starts_with(local_path(config.app.base_path.join("public"))?) {
        return Err(Error::invalid("HLS encoding needs private temporary storage").into());
    }
    for store in &exposed {
        if let DiskConfig::Local(d) = store
            && stage.starts_with(local_path(config.app.base_path.join(&d.root))?)
        {
            return Err(Error::invalid(
                "HLS encoding needs temporary storage outside the media disk",
            )
            .into());
        }
    }
    let keys = stores(&config.filesystems, keys)?;
    if keys.is_empty() {
        return Err(invalid().into());
    }
    for key in keys {
        if public(key) {
            return Err(invalid().into());
        }
        for other in &exposed {
            let overlaps = match (key, other) {
                (DiskConfig::Local(k), DiskConfig::Local(m)) => {
                    let k = local_path(config.app.base_path.join(&k.root))?;
                    let m = local_path(config.app.base_path.join(&m.root))?;
                    k.starts_with(&m) || m.starts_with(&k)
                }
                _ => bucket(key).is_some() && bucket(key) == bucket(other),
            };
            if overlaps {
                return Err(invalid().into());
            }
        }
        if let DiskConfig::Local(k) = key
            && local_path(config.app.base_path.join(&k.root))?
                .starts_with(local_path(config.app.base_path.join("public"))?)
        {
            return Err(invalid().into());
        }
    }
    Ok(())
}

fn references(v: &HlsVariant) -> impl Iterator<Item = (bool, &str)> {
    [
        (true, v.audio_group.as_deref()),
        (false, v.subtitle_group.as_deref()),
    ]
    .into_iter()
    .filter_map(|(audio, group)| group.map(|g| (audio, g)))
}

fn partition(tracks: Group) -> crate::Result<Vec<Group>> {
    if tracks.variants.is_empty() {
        return Err(Error::invalid("HLS needs at least one variant"));
    }
    let mut names = BTreeSet::new();
    let mut components: Vec<usize> = (0..tracks.variants.len()).collect();
    let mut members = BTreeMap::new();
    let renditions: BTreeSet<_> = tracks
        .renditions
        .iter()
        .map(|r| (r.is_audio(), r.group.as_str()))
        .collect();
    for (i, v) in tracks.variants.iter().enumerate() {
        if !names.insert(&v.name) {
            return Err(Error::invalid("Duplicate HLS variant"));
        }
        for group in references(v) {
            if !renditions.contains(&group) {
                return Err(Error::invalid("Unknown HLS rendition group"));
            }
            if let Some(&j) = members.get(&group) {
                let from = components[i].max(components[j]);
                let to = components[i].min(components[j]);
                if from != to {
                    for id in &mut components {
                        if *id == from {
                            *id = to;
                        }
                    }
                }
            } else {
                members.insert(group, i);
            }
        }
    }
    let mut groups = BTreeMap::<usize, Group>::new();
    for r in &tracks.renditions {
        let i = members
            .get(&(r.is_audio(), r.group.as_str()))
            .ok_or_else(|| Error::invalid("Unreferenced HLS rendition group"))?;
        groups
            .entry(components[*i])
            .or_default()
            .renditions
            .push(r.clone());
    }
    for (component, variant) in components.into_iter().zip(tracks.variants) {
        groups.entry(component).or_default().variants.push(variant);
    }
    Ok(groups.into_values().collect())
}

/// A durable locator. Persist this before queuing a larger chain containing the export.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ParallelExport {
    id: Uuid,
    #[serde(deserialize_with = "restore_master")]
    output: DiskPath,
    results_disk: String,
    key_disk: Option<String>,
    groups: usize,
}

fn restore_master<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<DiskPath, D::Error> {
    use serde::de::Error as _;
    let location = DiskPath::deserialize(deserializer)?;
    let location = DiskPath::new(location.disk, location.path).map_err(D::Error::custom)?;
    if Path::new(&location.path)
        .extension()
        .and_then(|v| v.to_str())
        != Some("m3u8")
    {
        return Err(D::Error::custom("Expected a master playlist destination"));
    }
    Ok(location)
}

impl ParallelExport {
    /// Returns the export's UUIDv7, which also versions the master playlist.
    pub fn id(&self) -> Uuid {
        self.id
    }

    /// Returns the versioned master the finalizer publishes, `<name>.<id>.m3u8` beside the
    /// requested destination.
    pub fn master(&self) -> DiskPath {
        let stem = self
            .output
            .path
            .strip_suffix(".m3u8")
            .expect("validated master");
        DiskPath {
            disk: self.output.disk.clone(),
            path: format!("{stem}.{}.m3u8", self.id),
        }
    }

    fn prefix(&self) -> String {
        format!("laravel-ffmpeg/queued/{}", self.id)
    }
    fn parent(&self) -> &str {
        self.output.path.rsplit_once('/').map_or("", |v| v.0)
    }
    fn key(&self, relative: &str) -> String {
        if self.parent().is_empty() {
            relative.to_owned()
        } else {
            format!("{}/{relative}", self.parent())
        }
    }
    fn parts(&self) -> String {
        format!("{}/parts", self.prefix())
    }
    fn part(&self, i: usize) -> String {
        format!("{}/{i}", self.parts())
    }
    fn inventory(&self, i: usize) -> String {
        format!("{}/inventories/{i}.json", self.prefix())
    }
    fn keys(&self) -> String {
        format!("{}/keys", self.prefix())
    }

    fn location(&self, index: usize, name: &str, kind: ResourceKind) -> Result<DiskPath> {
        DiskPath::new(&self.output.disk, name)?;
        Ok(if kind == ResourceKind::Key {
            let disk = self
                .key_disk
                .as_deref()
                .ok_or_else(|| Error::invalid("HLS key needs a private disk"))?;
            DiskPath::new(disk, format!("{}/{index}/{name}", self.keys()))?
        } else {
            DiskPath::new(
                &self.output.disk,
                self.key(&format!("{}/{name}", self.part(index))),
            )?
        })
    }

    fn receipt(&self) -> String {
        format!("{}/result.json", self.prefix())
    }
    fn private(&self) -> Result<Disk> {
        storage::disk(&self.results_disk)
    }
    fn destination(&self) -> Result<Disk> {
        storage::disk(&self.output.disk)
    }

    /// Reads the receipt from the results disk. Returns `None` until the export completes, fails
    /// or is cancelled.
    pub async fn result(&self) -> Result<Option<ParallelHlsResult>> {
        match self.private()?.json(&self.receipt()).await {
            Ok(result) => Ok(Some(result)),
            Err(e) if e.is::<storage::NotFound>() => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Remove the retained receipt and control records after artifact cleanup and queue retries finish.
    pub async fn forget_result(&self) -> Result<()> {
        if self.result().await?.is_none() {
            return Ok(());
        }
        let private = self.private()?;
        private.delete(&self.cancel_key()).await?;
        private.delete(&self.batch_key()).await?;
        private.delete(&self.receipt()).await
    }

    async fn record(&self, result: &ParallelHlsResult) -> Result<()> {
        self.private()?
            .put(&self.receipt(), serde_json::to_vec(result)?)
            .await
    }

    async fn notify(&self, result: ParallelHlsResult) {
        if ::laravel::config::config()
            .section::<LaravelConfig>()
            .enable_events
            && let Err(e) = event::dispatch(ParallelHlsFinished {
                export: self.clone(),
                result,
            })
            .await
        {
            ::laravel::report(e);
        }
    }

    async fn files_under(&self, disk: &str, prefix: String) -> Result<Vec<DiskPath>> {
        let keys: Vec<String> = storage::disk(disk)?
            .all_files(&prefix)
            .try_collect()
            .await?;
        Ok(keys
            .into_iter()
            .map(|path| DiskPath {
                disk: disk.into(),
                path,
            })
            .collect())
    }

    async fn fail(&self, cancelled: bool) -> Result<()> {
        let outcome = locked(&format!("{}:final", self.id), async {
            if matches!(
                self.result().await?,
                Some(ParallelHlsResult::Completed { .. })
            ) {
                return Ok(None);
            }
            let mut files = self
                .files_under(&self.output.disk, self.key(&self.parts()))
                .await?;
            files.extend(
                self.files_under(&self.results_disk, format!("{}/inventories", self.prefix()))
                    .await?,
            );
            if let Some(keys) = &self.key_disk {
                files.extend(self.files_under(keys, self.keys()).await?);
            }
            let master = self.master();
            if self.destination()?.exists(&master.path).await? {
                files.push(master);
            }
            files.sort_by(|a, b| (&a.disk, &a.path).cmp(&(&b.disk, &b.path)));
            let result = if cancelled {
                ParallelHlsResult::Cancelled { files }
            } else {
                ParallelHlsResult::Failed { files }
            };
            self.record(&result).await?;
            Ok(Some(result))
        })
        .await?;
        if let Some(result) = outcome {
            self.notify(result).await;
        }
        Ok(())
    }
}

/// All listed paths belong to this export, including encryption keys. The playback descriptor
/// maps logical key IDs to their private objects for signed playback.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ParallelHlsResult {
    /// Every group was encoded and the versioned master was published.
    Completed {
        /// The published versioned master playlist.
        master: DiskPath,
        /// Every file the export owns, including the master and keys on the key disk.
        files: Vec<DiskPath>,
        /// Descriptor to pass to [`PlaybackInventory::from_disk`](crate::playback::PlaybackInventory::from_disk).
        playback: DiskInventory,
    },
    /// A group job or the finalizer failed.
    Failed {
        /// Parts, keys, private part inventories and any master already written. They remain
        /// until deleted.
        files: Vec<DiskPath>,
    },
    /// The export was cancelled.
    Cancelled {
        /// Parts, keys, private part inventories and any master already written. They remain
        /// until deleted.
        files: Vec<DiskPath>,
    },
}

impl ParallelHlsResult {
    /// HLS roles, sizes and variant membership captured for a completed export.
    /// Older receipts and incomplete publications only have a path list.
    pub fn artifacts(&self) -> Option<&crate::ArtifactInventory<DiskPath>> {
        match self {
            Self::Completed { playback, .. } if !playback.artifacts.is_empty() => {
                Some(&playback.artifacts)
            }
            _ => None,
        }
    }

    /// Returns the files listed in the receipt.
    pub fn files(&self) -> &[DiskPath] {
        match self {
            Self::Completed { files, .. } | Self::Failed { files } | Self::Cancelled { files } => {
                files
            }
        }
    }
    /// Deletes every listed file in order and stops at the first storage error. Authorize the
    /// deletion against the application's record first.
    pub async fn delete_files(&self) -> Result<()> {
        for location in self.files() {
            storage::disk(&location.disk)?
                .delete(&location.path)
                .await?;
        }
        Ok(())
    }
}

/// Dispatched to Laravel listeners when a parallel HLS export completes, fails or is cancelled.
/// [`LaravelConfig::enable_events`] turns it off.
#[derive(Clone, Debug)]
pub struct ParallelHlsFinished {
    /// Ticket of the finished export.
    pub export: ParallelExport,
    /// The terminal receipt, also stored on the results disk.
    pub result: ParallelHlsResult,
}

/// A validated parallel HLS export, ready to dispatch or to place in a chain.
#[derive(Debug)]
pub struct PendingParallelHls {
    plan: ParallelPlan,
    connection: Option<String>,
    queue: Option<String>,
}

impl PendingParallelHls {
    /// Returns the ticket to persist for reading the result or cancelling the export.
    pub fn export(&self) -> &ParallelExport {
        &self.plan.export
    }

    /// A native job for insertion at any position in a Laravel chain. Its batch uses the
    /// connection and queue of the containing chain.
    pub fn job(self) -> ParallelHlsJob {
        ParallelHlsJob {
            plan: Sealed(self.plan),
        }
    }

    /// Builds a chain on the selected connection and queue: a batch of group jobs followed by
    /// the finalizer, or one job when all variants form a single group.
    pub fn chain(self) -> PendingChain {
        let mut chain = if self.plan.groups.len() == 1 {
            queue::chain(ParallelHlsJob {
                plan: Sealed(self.plan),
            })
        } else {
            let (batch, finalizer) = self
                .plan
                .batch(self.connection.as_deref(), self.queue.as_deref());
            queue::chain(batch).then(finalizer)
        };
        if let Some(c) = self.connection {
            chain = chain.on_connection(c);
        }
        if let Some(q) = self.queue {
            chain = chain.on_queue(q);
        }
        chain
    }

    /// Dispatches the [`PendingParallelHls::chain`] and returns the ticket with its first step.
    pub async fn dispatch(self) -> Result<DispatchedParallelHls> {
        let export = self.export().clone();
        let first = queued(self.chain().await?);
        Ok(DispatchedParallelHls { export, first })
    }
}

/// A dispatched parallel HLS export.
#[derive(Debug)]
pub struct DispatchedParallelHls {
    /// Ticket for reading the result or cancelling the export.
    pub export: ParallelExport,
    /// The job or batch that started the chain.
    pub first: queue::ChainDispatched,
}

impl DispatchedParallelHls {
    /// Returns the ID of the batch that encodes the groups. `None` when a single job encodes
    /// every variant.
    pub fn batch_id(&self) -> Option<BatchId> {
        match self.first {
            queue::ChainDispatched::Batch(id) => Some(id),
            _ => None,
        }
    }

    /// Cancel the native batch and interrupt encodes when workers next poll it.
    pub async fn cancel(&self) -> Result<()> {
        self.export.cancel_with_batch(self.batch_id()).await
    }
}

impl ParallelExport {
    /// For an export inserted in a larger chain, the marker also works before the batch starts.
    pub async fn cancel(&self) -> Result<()> {
        self.cancel_with_batch(None).await
    }

    async fn cancel_with_batch(&self, batch: Option<BatchId>) -> Result<()> {
        let cancel_batch = locked(&format!("{}:final", self.id), async {
            if matches!(
                self.result().await?,
                Some(ParallelHlsResult::Completed { .. })
            ) {
                return Ok(false);
            }
            self.private()?.put(&self.cancel_key(), "1").await?;
            Ok(true)
        })
        .await?;
        if cancel_batch && let Some(id) = batch {
            queue::cancel_batch(id).await?;
        }
        Ok(())
    }

    fn batch_key(&self) -> String {
        format!("{}/batch.json", self.prefix())
    }

    // Redelivery of a coordinator can enqueue another native batch. Exactly one batch owns
    // this export. The others cancel before encoding and never release their continuation.
    async fn owns_batch(&self, id: BatchId) -> Result<bool> {
        locked(&format!("{}:batch", self.id), async {
            let private = self.private()?;
            let key = self.batch_key();
            match private.json::<BatchId>(&key).await {
                Ok(owner) => Ok(id == owner),
                Err(e) if e.is::<storage::NotFound>() => {
                    private.put(&key, serde_json::to_vec(&id)?).await?;
                    Ok(true)
                }
                Err(e) => Err(e),
            }
        })
        .await
    }

    fn cancel_key(&self) -> String {
        format!("{}/cancelled", self.prefix())
    }

    async fn cancelled(&self, batch: Option<BatchId>) -> Result<bool> {
        if self.private()?.exists(&self.cancel_key()).await? {
            return Ok(true);
        }
        if let Some(batch) = batch {
            return Ok(require_batch(batch).await?.is_cancelled());
        }
        Ok(false)
    }
}

fn bounded<T>(
    service: &MediaService,
    operation: impl Future<Output = Result<T>>,
) -> impl Future<Output = Result<T>> {
    let timeout = service.engine().config.timeout;
    // Keep multi-stage storage and encoder futures off the queue worker's call stack.
    let operation = Box::pin(operation);
    async move {
        match timeout {
            Some(limit) => tokio::time::timeout(limit, operation)
                .await
                .map_err(|_| Error::Timeout("operation"))?,
            None => operation.await,
        }
    }
}

async fn require_batch(id: BatchId) -> Result<Batch> {
    queue::find_batch(id)
        .await?
        .ok_or_else(|| Error::invalid("Missing parallel HLS batch record").into())
}

/// Starts a parallel HLS export from a chain. With several groups, it places the group batch
/// and the finalizer next in its chain. Otherwise it encodes and finalizes in place.
#[derive(Debug, Queueable)]
pub struct ParallelHlsJob {
    plan: Sealed<ParallelPlan>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ParallelPlan {
    export: ParallelExport,
    groups: Vec<Group>,
    encoding: Encoding,
}

impl ParallelPlan {
    fn batch(
        self,
        connection: Option<&str>,
        queue: Option<&str>,
    ) -> (PendingBatch, FinalizeParallelHls) {
        let jobs = self
            .groups
            .into_iter()
            .enumerate()
            .map(|(index, group)| EncodeHlsGroup {
                plan: Sealed(GroupPlan {
                    export: self.export.clone(),
                    encoding: self.encoding.clone(),
                    group,
                    index,
                }),
            });
        let mut batch = queue::batch(jobs)
            .name(format!("FFmpeg {}", self.export.id))
            .finally(ParallelBatchFinished {
                export: Sealed(self.export.clone()),
            });
        if let Some(c) = connection {
            batch = batch.on_connection(c);
        }
        if let Some(q) = queue {
            batch = batch.on_queue(q);
        }
        (
            batch,
            FinalizeParallelHls {
                export: Sealed(self.export),
            },
        )
    }
}

impl ParallelHlsJob {
    /// Returns the export's locator, such as to check its master playlist in a queue fake
    /// assertion.
    #[must_use]
    pub fn export(&self) -> &ParallelExport {
        &self.plan.0.export
    }
}

crate::laravel::register_job!(ParallelHlsJob);

impl Job for ParallelHlsJob {
    const NAME: &'static str = "laravel-ffmpeg.parallel-hls.v1";

    fn options() -> JobOptions {
        export_job_options()
    }

    async fn handle(self, attempt: &Attempt) -> Result<()> {
        let service = ::laravel::resolve::<MediaService>().await?;
        bounded(&service, self.plan.0.start(attempt, &service)).await
    }
    async fn failed(self, error: &::laravel::Error, _attempt: &Attempt) -> Result<()> {
        self.plan
            .0
            .export
            .fail(matches!(
                error.downcast_ref::<Error>(),
                Some(Error::Cancelled)
            ))
            .await
    }
}

impl ParallelPlan {
    async fn start(mut self, attempt: &Attempt, service: &MediaService) -> Result<()> {
        if attempt.batch_id().is_some() {
            return Err(
                Error::invalid("Compose parallel HLS in a chain outside other batches").into(),
            );
        }
        // A connected set needs only one queued job and no batch repository.
        if self.groups.len() == 1 {
            let part = GroupPlan {
                index: 0,
                group: self.groups.remove(0),
                encoding: self.encoding,
                export: self.export.clone(),
            };
            part.encode(service, None).await?;
            return self.export.finalize(service).await;
        }
        let (batch, finalizer) = self.batch(Some(attempt.connection()), Some(attempt.queue()));
        attempt.prepend_to_chain(finalizer);
        attempt.prepend_to_chain(batch);
        Ok(())
    }
}

#[derive(Queueable)]
struct ParallelBatchFinished {
    export: Sealed<ParallelExport>,
}

// Laravel stores this name in the batch when it is dispatched.
#[callback(name = "laravel_rust_ffmpeg::parallel_hls::ParallelBatchFinished")]
impl ParallelBatchFinished {
    async fn finally(self, batch: &Batch) -> Result<()> {
        if (batch.is_cancelled() || batch.has_failures())
            && self.export.0.owns_batch(batch.id()).await?
        {
            self.export.0.fail(!batch.has_failures()).await?;
        }
        Ok(())
    }
}

/// Batch job that encodes one group of variants with their renditions and publishes its part.
#[derive(Debug, Queueable)]
pub struct EncodeHlsGroup {
    plan: Sealed<GroupPlan>,
}

#[derive(Serialize, Deserialize)]
struct GroupPlan {
    export: ParallelExport,
    encoding: Encoding,
    group: Group,
    index: usize,
}

impl EncodeHlsGroup {
    /// Returns the variants this job encodes.
    pub fn variants(&self) -> &[HlsVariant] {
        &self.plan.0.group.variants
    }
}

crate::laravel::register_job!(EncodeHlsGroup);

impl Job for EncodeHlsGroup {
    const NAME: &'static str = "laravel-ffmpeg.hls-group.v1";

    fn options() -> JobOptions {
        export_job_options()
    }

    async fn handle(self, attempt: &Attempt) -> Result<()> {
        let service = ::laravel::resolve::<MediaService>().await?;
        let batch = attempt
            .batch_id()
            .ok_or_else(|| Error::invalid("Parallel HLS group requires its batch"))?;
        if !self.plan.0.export.owns_batch(batch).await? {
            attempt.cancel_batch();
            return Ok(());
        }
        match bounded(&service, self.plan.0.encode(&service, Some(batch))).await {
            Err(e) if matches!(e.downcast_ref::<Error>(), Some(Error::Cancelled)) => {
                attempt.cancel_batch();
                Ok(())
            }
            result => result,
        }
    }
}

/// Chain job that merges the published parts into the versioned master, records the receipt
/// and removes the private part inventories.
#[derive(Debug, Queueable)]
pub struct FinalizeParallelHls {
    export: Sealed<ParallelExport>,
}

crate::laravel::register_job!(FinalizeParallelHls);

impl Job for FinalizeParallelHls {
    const NAME: &'static str = "laravel-ffmpeg.hls-finalize.v1";

    fn options() -> JobOptions {
        export_job_options()
    }

    async fn handle(self, _attempt: &Attempt) -> Result<()> {
        let service = ::laravel::resolve::<MediaService>().await?;
        bounded(&service, self.export.0.finalize(&service)).await
    }
    async fn failed(self, error: &::laravel::Error, _attempt: &Attempt) -> Result<()> {
        self.export
            .0
            .fail(matches!(
                error.downcast_ref::<Error>(),
                Some(Error::Cancelled)
            ))
            .await
    }
}

#[derive(Serialize, Deserialize)]
struct PartInventory {
    batch: Option<BatchId>,
    master: String,
    // Paths relative to this group's own directory. Each media file stays on its output disk.
    files: BTreeMap<String, ResourceKind>,
}

impl GroupPlan {
    async fn encode(self, service: &MediaService, batch: Option<BatchId>) -> Result<()> {
        locked(&format!("{}:part:{}", self.export.id, self.index), Box::pin(async {
            let export = &self.export;
            if matches!(
                export.result().await?,
                Some(ParallelHlsResult::Completed { .. })
            ) {
                return Ok(());
            }
            if export.cancelled(batch).await? {
                return Err(Error::Cancelled.into());
            }
            let private = export.private()?;
            let receipt = export.inventory(self.index);
            if private.exists(&receipt).await? {
                let prior: PartInventory = private.json(&receipt).await?;
                if prior.batch != batch {
                    return Err(Error::invalid("HLS part belongs to a different batch").into());
                }
                return Ok(());
            }

            let mut staged = Vec::new();
            for location in &self.encoding.inputs {
                staged.push(service.open(location).await?);
            }
            // The blocking task owns the staged downloads and workspace until FFmpeg exits,
            // even if its queue worker times out or its publication lock is lost.
            let (stop, _guard) = tokio::sync::watch::channel(());
            let encoding = self.encoding;
            let group = self.group;
            let failure = service
                .engine()
                .fake
                .active()
                .and_then(|fake| fake.failure_for(&export.output.path));
            let mut worker = task::spawn_blocking(move || -> crate::Result<_> {
                let mut media = staged[0].media.clone();
                if let Some(failure) = failure {
                    media.engine = media.engine.failing(failure);
                }
                media.engine = media.engine.clone().cancel_when(move || stop.is_closed());
                let workspace = Workspace::new(&media.engine)?;
                let root = workspace.path().canonicalize()?;
                let mut hls: HlsExport = media.hls(encoding.seconds);
                for input in &staged[1..] {
                    hls = hls.add_input(input.media.clone());
                }
                for v in group.variants {
                    hls = hls.variant(v);
                }
                for r in group.renditions {
                    hls = hls.rendition(r);
                }
                if encoding.fragmented {
                    hls = hls.fmp4();
                }
                if encoding.two_pass {
                    hls = hls.two_pass();
                }
                if let Some((s, d)) = encoding.clip {
                    hls = hls.clip(s, d);
                }
                if let Some(n) = encoding.encryption {
                    hls = hls.encrypt(if n == 0 {
                        Encryption::Random
                    } else {
                        Encryption::RotateEvery(n)
                    });
                }
                let master_path = root.join("master.m3u8");
                hls.save(&master_path)?;
                let presentation = Presentation::open(&master_path)?;
                let files = presentation
                    .files()
                    .filter(|r| r.id != presentation.entry())
                    .map(|r| (r.id, r.kind))
                    .collect();
                let master = std::fs::read_to_string(master_path)?;
                Ok((
                    workspace,
                    root,
                    PartInventory {
                        batch,
                        master,
                        files,
                    },
                ))
            });
            let (workspace, root, inventory) = loop {
                tokio::select! {
                    result = &mut worker => break result??,
                    () = tokio::time::sleep(Duration::from_secs(1)) => {
                        if export.cancelled(batch).await? { return Err(Error::Cancelled.into()); }
                    }
                }
            };
            let local = storage::build(LocalDisk::new(root))?;
            if let Some(disk) = &export.key_disk {
                validate_key_disk(disk, &export.output.disk)?;
            }
            let directory = export.key(&export.part(self.index));
            for (name, &kind) in &inventory.files {
                if export.cancelled(batch).await? {
                    return Err(Error::Cancelled.into());
                }
                let location = export.location(self.index, name, kind)?;
                local
                    .copy_to_disk_as(&storage::disk(&location.disk)?, name, &location.path)
                    .await?;
            }
            drop(workspace);
            // An input replaced between attempts can produce fewer segments on the next run.
            let mut disks = vec![(export.output.disk.as_str(), directory, false)];
            if let Some(keys) = &export.key_disk {
                disks.push((keys, format!("{}/{}", export.keys(), self.index), true));
            }
            for (disk, prefix, keys) in disks {
                let storage = storage::disk(disk)?;
                let mut published = storage.all_files(&prefix);
                let prefix = format!("{prefix}/");
                while let Some(path) = published.try_next().await? {
                    if !path
                        .strip_prefix(&prefix)
                        .and_then(|id| inventory.files.get(id))
                        .is_some_and(|k| (*k == ResourceKind::Key) == keys)
                    {
                        storage.delete(&path).await?;
                    }
                }
            }
            if export.cancelled(batch).await? {
                return Err(Error::Cancelled.into());
            }
            private.put(&receipt, serde_json::to_vec(&inventory)?).await
        }))
        .await
    }
}

impl ParallelExport {
    async fn succeeded(&self, batch: Option<BatchId>) -> Result<()> {
        if self.private()?.exists(&self.cancel_key()).await? {
            return Err(Error::Cancelled.into());
        }
        if let Some(id) = batch {
            let b = require_batch(id).await?;
            if b.is_cancelled() {
                return Err(Error::Cancelled.into());
            }
            if !b.is_finished()
                || b.has_failures()
                || b.pending_jobs() != 0
                || b.total_jobs() != self.groups as u64
                || b.name() != Some(&format!("FFmpeg {}", self.id))
            {
                return Err(Error::invalid("Parallel HLS batch has not succeeded").into());
            }
        } else if self.groups != 1 {
            return Err(Error::invalid("Parallel HLS requires a successful batch").into());
        }
        Ok(())
    }

    async fn finalize(&self, service: &MediaService) -> Result<()> {
        let result = locked(
            &format!("{}:finalizer", self.id),
            Box::pin(async {
                let mut composed = false;
                let mut result = if let Some(result @ ParallelHlsResult::Completed { .. }) =
                    self.result().await?
                {
                    result
                } else {
                    composed = true;
                    let (mut result, playlist, batch) = self.compose(service).await?;
                    if let ParallelHlsResult::Completed { files, .. } = &mut result {
                        for i in 0..self.groups {
                            files.push(DiskPath::new(&self.results_disk, self.inventory(i))?);
                        }
                    }
                    // Cancellation can interrupt composition until the short publication step.
                    locked(&format!("{}:final", self.id), async {
                        self.succeeded(batch).await?;
                        self.destination()?
                            .put(&self.master().path, playlist)
                            .await?;
                        self.record(&result).await
                    })
                    .await?;
                    result
                };
                let private = self.private()?;
                let mut removed = BTreeSet::new();
                for i in 0..self.groups {
                    let key = self.inventory(i);
                    match private.delete(&key).await {
                        Ok(()) => {
                            removed.insert(key);
                        }
                        Err(e) => ::laravel::report(e),
                    }
                }
                if let ParallelHlsResult::Completed { files, .. } = &mut result {
                    let before = files.len();
                    files.retain(|p| p.disk != self.results_disk || !removed.contains(&p.path));
                    if before != files.len() {
                        self.record(&result).await?;
                    }
                }
                if composed
                    && let Some(fake) = service.engine().fake.active()
                    && let ParallelHlsResult::Completed {
                        master,
                        files,
                        playback,
                    } = &result
                {
                    // The parts were encoded under a private prefix, so the fake records the
                    // merged master the application asked for.
                    fake.record(crate::testing::SavedExport {
                        plan: None,
                        inputs: Vec::new(),
                        output: master.clone(),
                        result: DiskExportResult {
                            artifacts: playback.artifacts.clone(),
                            output: master.clone(),
                            files: files.clone(),
                            bytes: playback.artifacts.files().iter().map(|f| f.bytes).sum(),
                            playback: Some(playback.clone()),
                        },
                    });
                }
                Ok(result)
            }),
        )
        .await?;
        self.notify(result).await;
        Ok(())
    }

    async fn compose(
        &self,
        service: &MediaService,
    ) -> Result<(ParallelHlsResult, Vec<u8>, Option<BatchId>)> {
        let private = self.private()?;
        let mut locations = BTreeMap::new();
        let mut inventories = Vec::with_capacity(self.groups);
        for i in 0..self.groups {
            inventories.push(private.json::<PartInventory>(&self.inventory(i)).await?);
        }
        let batch = inventories
            .first()
            .ok_or_else(|| Error::invalid("Missing HLS groups"))?
            .batch;
        if inventories.iter().any(|inv| inv.batch != batch) {
            return Err(Error::invalid("Mismatched HLS batches").into());
        }
        self.succeeded(batch).await?;
        let engine = service.engine().clone();
        let workspace = task::spawn_blocking(move || Workspace::new(&engine)).await??;
        let root = workspace.path().canonicalize()?;
        let local = storage::build(LocalDisk::new(&root))?;
        let mut paths = Vec::new();
        // merge_hls reads only playlists and checks the presence of their resources. Mirror
        // playlist bytes and file identities in the private workspace. Segments and keys never
        // travel back to the finalizer and never leave the disk to which their worker wrote them.
        for (i, inventory) in inventories.into_iter().enumerate() {
            let directory = self.part(i);
            let path = format!("{directory}/master.m3u8");
            local.put(&path, inventory.master).await?;
            for (name, kind) in inventory.files {
                DiskPath::new(&self.output.disk, &name)?;
                if !name.starts_with("media-") || !name.contains('/') {
                    return Err(Error::invalid("Invalid HLS inventory resource").into());
                }
                let relative = format!("{directory}/{name}");
                let file = self.location(i, &name, kind)?;
                let destination = storage::disk(&file.disk)?;
                let source = file.path.clone();
                if kind == ResourceKind::Key {
                    locations.insert(relative.clone(), file);
                }
                if kind == ResourceKind::Playlist {
                    destination
                        .copy_to_disk_as(&local, &source, &relative)
                        .await?;
                } else {
                    let size = destination.size(&source).await?;
                    let file = root.join(&relative);
                    tokio::fs::create_dir_all(file.parent().unwrap()).await?;
                    tokio::fs::File::create(file).await?.set_len(size).await?;
                }
            }
            paths.push((format!("part{i}"), root.join(path)));
        }
        let master = self.master();
        let filename = Path::new(&master.path)
            .file_name()
            .expect("validated master");
        let target = root.join(filename);
        let (playback, playlist, resources) = task::spawn_blocking(move || -> crate::Result<_> {
            let _guard = workspace;
            let inputs = paths
                .iter()
                .map(|(alias, path)| Ok((alias.as_str(), Presentation::open(path)?)))
                .collect::<crate::Result<Vec<_>>>()?;
            let presentation = if inputs.len() == 1 {
                let (_, part) = &inputs[0];
                let prefix = paths[0]
                    .1
                    .parent()
                    .unwrap()
                    .strip_prefix(&root)
                    .unwrap()
                    .to_str()
                    .unwrap();
                std::fs::write(
                    &target,
                    part.render(part.entry(), |r| {
                        crate::streaming::relative_url("master.m3u8", &format!("{prefix}/{}", r.id))
                    })?,
                )?;
                Presentation::open(&target)?
            } else {
                merge_hls_parts(
                    &inputs
                        .iter()
                        .map(|(name, p)| (*name, p))
                        .collect::<Vec<_>>(),
                    &target,
                )?
            };
            let resources = presentation.map_artifacts(|id, _| {
                Ok((id.to_string(), root.join(id).metadata()?.len(), true))
            })?;
            Ok((
                presentation.inventory()?,
                std::fs::read(&target)?,
                resources,
            ))
        })
        .await??;
        let mut playback = DiskInventory::new(master.clone(), &playback)?;
        playback.locations = locations;
        for file in resources.0 {
            let location = if file.role == crate::ArtifactRole::MasterPlaylist {
                master.clone()
            } else {
                playback
                    .locations
                    .get(&file.path)
                    .cloned()
                    .unwrap_or_else(|| DiskPath {
                        disk: master.disk.clone(),
                        path: self.key(&file.path),
                    })
            };
            playback.artifacts.0.push(file.with_path(location));
        }
        let files = playback
            .artifacts
            .files()
            .iter()
            .map(|file| file.path.clone())
            .collect();
        Ok((
            ParallelHlsResult::Completed {
                master,
                files,
                playback,
            },
            playlist,
            batch,
        ))
    }
}

//! Serve a private HLS presentation through a signed Laravel GET/HEAD route.
//!
//! Implement [`PlaybackModel`] to serve a route-bound model's stored disk inventory,
//! or register a [`PlaybackSource`] service for a custom policy and inventory lookup.
//! Authorization runs on every valid request before reading the presentation.
//! Keep the underlying files private and immutable for their lifetime.
//!
//! This example makes one presentation available to signed-in users.
//!
//! ```no_run
//! use std::{sync::Arc, time::Duration};
//! use laravel::{Application, Result, http::Request};
//! use laravel_ffmpeg::{playback::{self, PlaybackInventory, PlaybackSource}, streaming::Presentation};
//!
//! struct Library(Arc<PlaybackInventory>);
//!
//! impl PlaybackSource for Library {
//!     async fn authorize(&self, request: &Request) -> Result<()> {
//!         laravel::abort_unless(request.authenticated().await?, 403)
//!     }
//!
//!     async fn resolve(&self, _: &Request) -> Result<Arc<PlaybackInventory>> {
//!         Ok(self.0.clone())
//!     }
//! }
//!
//! # fn app() -> Result<Application> {
//! let inventory = PlaybackInventory::new(Presentation::open("private/master.m3u8")?);
//! let app = Application::configure()
//!     .with_services(move |services| { services.instance(Library(Arc::new(inventory))); })
//!     .with_routing(|routing, _| {
//!         routing.web(|router| { playback::routes::<Library>(router, "/library/hls"); });
//!     })
//!     .create();
//! # Ok(app) }
//!
//! // Call from an authorized application endpoint.
//! # fn entry_url() -> Result<String> {
//! playback::url::<Library>(&[], Duration::from_secs(600))
//! # }
//! ```

#![cfg(feature = "laravel")]

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use ::laravel::axum::{body::Body, extract::Request as HttpRequest};
use ::laravel::http::{IntoResponse, Method, Request, Response, header};
use ::laravel::routing::{Route, RouteModel, Router};
use ::laravel::storage;
use ::laravel::time::{Moment, Timestamp};
use ::laravel::{Result, abort};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use tokio_util::io::ReaderStream;

use crate::laravel::DiskPath;
use crate::streaming::{
    Inventory, MediaResource, PlaybackBody, Presentation, ResourceKind, byte_range, render_playlist,
};

const RESOURCE: &str = "hlsResource";
const ENTRY: &str = "index.m3u8";
const PRIVATE: &str = "private, no-store";

/// The application's policy and inventory lookup. Register the source in Laravel's container.
pub trait PlaybackSource: Send + Sync + 'static {
    /// Obtain the source for this request, after verifying the URL signature.
    /// Custom sources use their existing Laravel container registration by default.
    fn from_request(_: &Request) -> impl Future<Output = Result<Arc<Self>>> + Send
    where
        Self: Sized,
    {
        async { Ok(::laravel::resolve::<Self>().await?.into()) }
    }

    /// Grant access to this presentation or return a Laravel error, such as `abort(403)`.
    fn authorize(&self, request: &Request) -> impl Future<Output = Result<()>> + Send;

    /// Load the viewer's inventory, including any variant selection, from trusted storage.
    fn resolve(
        &self,
        request: &Request,
    ) -> impl Future<Output = Result<Arc<PlaybackInventory>>> + Send;
}

/// Serve the named-disk inventory on a route-bound record. Register `routes::<Lesson>`
/// and issue `url::<Lesson>` directly for a model implementing this trait.
///
/// Laravel binds the record once in each request, including scoped bindings and custom
/// route keys. The policy and inventory accessor receive that same record. A missing
/// record or unpublished inventory produces a 404. Denials from the policy propagate
/// before any playlist, segment or key is read.
pub trait PlaybackModel: RouteModel {
    /// Check the current viewer's policy on this record for every signed request.
    fn authorize_playback(&self, request: &Request) -> impl Future<Output = Result<()>> + Send;

    /// The private disk descriptor stored on this record, if publication has completed.
    fn playback_inventory(&self) -> Option<&DiskInventory>;
}

impl<M: PlaybackModel> PlaybackSource for M {
    async fn from_request(request: &Request) -> Result<Arc<Self>> {
        Ok(Arc::new(request.model::<M>(M::PARAMETER).await?))
    }

    async fn authorize(&self, request: &Request) -> Result<()> {
        self.authorize_playback(request).await
    }

    async fn resolve(&self, _: &Request) -> Result<Arc<PlaybackInventory>> {
        let descriptor = self.playback_inventory().ok_or_else(|| abort(404))?;
        Ok(Arc::new(PlaybackInventory::from_disk(descriptor.clone())?))
    }
}

/// Persist this descriptor alongside the model that owns the presentation. The default
/// locations are relative to the published master's directory. Map individual logical IDs
/// to other disk objects in `locations`, for example a key on a separate private disk.
///
/// Playlists are read from storage on request. For a selected presentation the inventory
/// carries the filtered master text. Publish each revision under immutable object keys, then
/// replace the descriptor on the model. The same descriptor can be loaded on any app server.
/// A completed parallel HLS export already includes this descriptor in its `playback` field.
/// For an S3 disk, enable the Laravel framework's `s3` feature in the application.
///
/// ```no_run
/// use laravel_ffmpeg::{laravel::DiskPath, playback::{DiskInventory, PlaybackInventory}};
///
/// # fn restore(master: DiskPath, presentation_json: &str) -> laravel_ffmpeg::Result<()> {
/// // When publishing a local export, retain its Presentation::inventory() JSON.
/// let mut descriptor = DiskInventory::new(master, presentation_json)?;
/// descriptor.locations.insert("keys/0.key".into(), DiskPath::new("keys", "lesson/v1/k0")?);
/// let stored = serde_json::to_string(&descriptor)?;
/// let playback = PlaybackInventory::from_disk(serde_json::from_str(&stored)?)?;
/// # Ok(()) }
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiskInventory {
    /// Location of the published master playlist. Other files default to the same disk,
    /// relative to its directory.
    pub master: DiskPath,
    presentation: Box<Inventory>,
    /// Disk objects for logical HLS IDs stored elsewhere, such as keys on a separate private disk.
    #[serde(default)]
    pub locations: BTreeMap<String, DiskPath>,
    /// Publication roles and ownership for the export that produced this descriptor.
    #[serde(default, skip_serializing_if = "crate::ArtifactInventory::is_empty")]
    pub artifacts: crate::ArtifactInventory<DiskPath>,
}

impl DiskInventory {
    /// Build directly from a persisted table of logical HLS IDs, roles, and named storage
    /// objects. The playlist URIs resolve within these logical IDs across disk boundaries.
    pub fn from_files(
        entry: impl Into<String>,
        files: BTreeMap<String, (ResourceKind, DiskPath)>,
    ) -> crate::Result<Self> {
        let entry = entry.into();
        let Some((ResourceKind::Playlist, master)) = files.get(&entry) else {
            return Err(crate::Error::invalid("Missing HLS entry playlist"));
        };
        let master = master.clone();
        let mut kinds = BTreeMap::new();
        let mut locations = BTreeMap::new();
        for (id, (kind, location)) in files {
            kinds.insert(id.clone(), kind);
            if id != entry {
                locations.insert(id, location);
            }
        }
        Ok(Self {
            master,
            presentation: Box::new(Inventory {
                entry,
                files: kinds,
                selected_master: None,
            }),
            locations,
            artifacts: Default::default(),
        })
    }

    /// Combine an export's named master object with the JSON from [`Presentation::inventory`].
    pub fn new(master: DiskPath, presentation_json: &str) -> crate::Result<Self> {
        Ok(Self {
            master,
            presentation: serde_json::from_str(presentation_json)?,
            locations: BTreeMap::new(),
            artifacts: Default::default(),
        })
    }
}

/// A presentation indexed by the opaque names used in its public URLs.
/// Reuse this index across requests for the same immutable inventory.
pub struct PlaybackInventory {
    backend: Backend,
    resources: HashMap<String, MediaResource>,
}

enum Backend {
    Local(Arc<Presentation>),
    Disk(Arc<DiskFiles>),
}

struct DiskFiles {
    inventory: Box<Inventory>,
    locations: BTreeMap<String, DiskPath>,
}

impl std::fmt::Debug for PlaybackInventory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut names: Vec<_> = self.resources.keys().collect();
        names.sort();
        f.debug_struct("PlaybackInventory")
            .field("resources", &names)
            .finish_non_exhaustive()
    }
}

impl PlaybackInventory {
    /// Indexes a presentation in a local directory. Requests read its files from the local filesystem.
    pub fn new(presentation: Presentation) -> Self {
        let resources = presentation
            .files()
            .map(|r| (resource_name(presentation.entry(), &r, None), r))
            .collect();
        Self {
            backend: Backend::Local(Arc::new(presentation)),
            resources,
        }
    }

    /// Restore a trusted named-disk inventory. Building the index performs no storage reads.
    pub fn from_disk(descriptor: DiskInventory) -> crate::Result<Self> {
        let DiskInventory {
            master,
            presentation,
            mut locations,
            artifacts: _,
        } = descriptor;
        let master = DiskPath::new(master.disk, master.path)?;
        if presentation.files.get(&presentation.entry) != Some(&ResourceKind::Playlist) {
            return Err(crate::Error::invalid("Missing HLS entry playlist"));
        }
        let prefix = master.path.rsplit_once('/').map_or("", |(dir, _)| dir);
        let mut objects = BTreeMap::new();
        let mut resources = HashMap::new();
        for (id, &kind) in &presentation.files {
            DiskPath::new(&master.disk, id)?;
            let location = if let Some(location) = locations.remove(id) {
                DiskPath::new(location.disk, location.path)?
            } else if id == &presentation.entry {
                master.clone()
            } else {
                DiskPath::new(
                    &master.disk,
                    if prefix.is_empty() {
                        id.clone()
                    } else {
                        format!("{prefix}/{id}")
                    },
                )?
            };
            let resource = MediaResource {
                id: id.clone(),
                kind,
            };
            resources.insert(
                resource_name(&presentation.entry, &resource, Some(&location)),
                resource,
            );
            objects.insert(id.clone(), location);
        }
        if !locations.is_empty() {
            return Err(crate::Error::invalid(
                "Location supplied for an unowned HLS resource",
            ));
        }
        Ok(Self {
            backend: Backend::Disk(Arc::new(DiskFiles {
                inventory: presentation,
                locations: objects,
            })),
            resources,
        })
    }
}

fn resource_name(entry: &str, resource: &MediaResource, location: Option<&DiskPath>) -> String {
    if resource.id == entry {
        return ENTRY.into();
    }
    let mut digest = Sha256::new();
    if let Some(location) = location {
        digest.update(location.disk.as_bytes());
        digest.update([0]);
        digest.update(location.path.as_bytes());
        digest.update([0]);
    }
    digest.update(resource.id.as_bytes());
    let mut name = String::with_capacity(70);
    for byte in digest.finalize() {
        write!(&mut name, "{byte:02x}").expect("writing to a String");
    }
    if let Some(ext) = Path::new(&resource.id)
        .extension()
        .and_then(|ext| ext.to_str())
        && !ext.is_empty()
        && ext.bytes().all(|c| c.is_ascii_alphanumeric())
    {
        name.push('.');
        name.push_str(&ext.to_ascii_lowercase());
    }
    name
}

/// Mount `{prefix}/{hlsResource}`. Extra path and domain parameters are available to the source.
/// Each route uses a distinct source type so Laravel can generate its URLs by handler identity.
pub fn routes<'a, P: PlaybackSource>(router: &'a mut Router, prefix: &str) -> &'a mut Route {
    router.get(
        &format!("{}/{{{RESOURCE}}}", prefix.trim_end_matches('/')),
        handle::<P>,
    )
}

/// Generate an entry URL in Laravel's application scope. Pass route parameters and any
/// signed query context as name/value pairs. Supply an absolute deadline or a duration.
pub fn url<P: PlaybackSource>(
    parameters: &[(&str, &str)],
    expires: impl Into<Moment>,
) -> Result<String> {
    let mut params = BTreeMap::new();
    for &(key, value) in parameters {
        if matches!(key, RESOURCE | "expires" | "signature")
            || params.insert(key.to_owned(), value.to_owned()).is_some()
        {
            return Err(::laravel::Error::msg(format!(
                "Reserved or duplicate playback URL parameter: {key}"
            )));
        }
    }
    let links = Links {
        params,
        expires: Timestamp::try_from(expires.into().time())?,
    };
    let url = links.url::<P>(ENTRY)?;
    let config = ::laravel::config();
    if !config.app.signed_url_ignore.is_empty()
        && let Some((_, query)) = url.split_once('?')
        && let Some((key, _)) = ::url::form_urlencoded::parse(query.as_bytes()).find(|(key, _)| {
            !matches!(key.as_ref(), "expires" | "signature")
                && config.app.signed_url_ignore.iter().any(|name| name == key)
        })
    {
        return Err(::laravel::Error::msg(format!(
            "Playback query parameter '{key}' is excluded from Laravel URL signatures"
        )));
    }
    Ok(url)
}

struct Links {
    params: BTreeMap<String, String>,
    expires: Timestamp,
}

impl Links {
    fn from_request(request: &Request) -> Option<Self> {
        if !request.has_valid_signature() {
            return None;
        }
        let config = ::laravel::config();
        let route = request.current_route()?;
        let mut params = BTreeMap::new();
        let mut expires = None;
        for (key, value) in ::url::form_urlencoded::parse(request.uri().query()?.as_bytes()) {
            match key.as_ref() {
                "signature" => continue,
                "expires" => {
                    if !value.bytes().all(|c| c.is_ascii_digit()) {
                        return None;
                    }
                    expires = Some(Timestamp::from_second(value.parse().ok()?).ok()?);
                }
                // The application can configure parameters excluded from Laravel's signature.
                // Never let one enter a playback policy or be signed into a child URL.
                key if config.app.signed_url_ignore.iter().any(|name| name == key) => return None,
                key if route.param(key).is_some() => continue,
                _ => {
                    if params
                        .insert(key.into_owned(), value.into_owned())
                        .is_some()
                    {
                        return None;
                    }
                }
            }
        }
        params.extend(
            route
                .params()
                .iter()
                .filter(|(key, _)| key != RESOURCE)
                .cloned(),
        );
        Some(Self {
            params,
            expires: expires?,
        })
    }

    // Keep a signing failure distinct from an invalid or unavailable playlist.
    fn rewrite<P: PlaybackSource, T>(
        &self,
        name: impl Fn(&MediaResource) -> String,
        render: impl FnOnce(&mut dyn FnMut(&MediaResource) -> crate::Result<String>) -> crate::Result<T>,
    ) -> Result<T> {
        let mut signing_error = None;
        render(&mut |child| {
            self.url::<P>(&name(child)).map_err(|error| {
                signing_error = Some(error);
                crate::Error::invalid("Could not sign an HLS resource URL")
            })
        })
        .map_err(|_| signing_error.unwrap_or_else(|| abort(404)))
    }

    fn url<P: PlaybackSource>(&self, resource: &str) -> Result<String> {
        let params: Vec<_> = self
            .params
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .chain([(RESOURCE, resource)])
            .collect();
        ::laravel::url::temporary_signed_route(handle::<P>, self.expires, params)
    }
}

/// Laravel handler for a route ending in `{hlsResource}`. [`routes`] registers it for GET and HEAD.
pub async fn handle<P: PlaybackSource>(request: HttpRequest) -> Result<Response> {
    // These methods need only the URL, headers and request extensions (session and identity).
    let request = Request::from_http(request);
    let response = serve::<P>(&request).await;
    response
        .map(|response| {
            response
                .with_header(header::CACHE_CONTROL, PRIVATE)
                .with_header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        })
        .map_err(|error| {
            error
                .with_header(header::CACHE_CONTROL, PRIVATE)
                .with_header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        })
}

async fn serve<P: PlaybackSource>(request: &Request) -> Result<Response> {
    let links = Links::from_request(request).ok_or_else(|| abort(403))?;
    let source = P::from_request(request).await?;
    source.authorize(request).await?;
    let inventory = source.resolve(request).await?;
    let name = request.route(RESOURCE).ok_or_else(|| abort(404))?;
    let resource = inventory
        .resources
        .get(name)
        .ok_or_else(|| abort(404))?
        .clone();
    let head = request.method() == Method::HEAD;
    let range = media_range(request, resource.kind);

    match &inventory.backend {
        Backend::Disk(files) => files.serve::<P>(links, resource, name, head, range).await,
        Backend::Local(presentation) => {
            let presentation = presentation.clone();
            let range = range.map(str::to_owned);
            ::laravel::task::spawn_blocking(move || {
                let served = links.rewrite::<P, _>(
                    |child| resource_name(presentation.entry(), child, None),
                    // The async policy has already granted access to this inventory.
                    |url| presentation.serve(Some(&resource.id), range.as_deref(), |_| true, url),
                )?;
                local_response(served, &resource, head)
            })
            .await?
        }
    }
}

fn local_response(
    served: crate::streaming::PlaybackResponse,
    resource: &MediaResource,
    head: bool,
) -> Result<Response> {
    let body = match served.body {
        PlaybackBody::Stream(mut reader) if resource.kind == ResourceKind::Key => {
            if served.content_length != 16 {
                return Err(abort(404));
            }
            let mut key = [0; 16];
            reader.read_exact(&mut key).map_err(|_| abort(404))?;
            if head {
                Body::empty()
            } else {
                Body::from(key.to_vec())
            }
        }
        _ if head => Body::empty(),
        PlaybackBody::Playlist(text) => Body::from(text),
        PlaybackBody::Empty => Body::empty(),
        PlaybackBody::Stream(reader) => {
            let limit = reader.limit();
            let file = tokio::fs::File::from_std(reader.into_inner());
            Body::from_stream(ReaderStream::with_capacity(file.take(limit), 64 * 1024))
        }
    };
    let mut response = Response::new(body)
        .with_status(served.status)
        .with_header(header::CONTENT_TYPE, content_type(resource))
        .with_header(header::CONTENT_LENGTH, served.content_length);
    if matches!(
        resource.kind,
        ResourceKind::Segment | ResourceKind::Initialization
    ) {
        response = response.with_header(header::ACCEPT_RANGES, "bytes");
    }
    if let Some(bounds) = served.content_range {
        response = response.with_header(header::CONTENT_RANGE, bounds);
    }
    Ok(response)
}

impl DiskFiles {
    async fn serve<P: PlaybackSource>(
        self: &Arc<Self>,
        links: Links,
        resource: MediaResource,
        name: &str,
        head: bool,
        range: Option<&str>,
    ) -> Result<Response> {
        let location = &self.locations[&resource.id];
        let disk = storage::disk(&location.disk)?;
        let mime = content_type(&resource);
        match resource.kind {
            ResourceKind::Playlist => {
                let bytes = if let Some(snapshot) = self.inventory.selected_master.as_ref()
                    && resource.id == self.inventory.entry
                {
                    storage::Bytes::copy_from_slice(snapshot.as_bytes())
                } else {
                    disk.get_with_limit(&location.path, 16 * 1024 * 1024)
                        .await
                        .map_err(storage_error)?
                };
                let files = self.clone();
                let text = ::laravel::task::spawn_blocking(move || {
                    let text = std::str::from_utf8(&bytes).map_err(|_| abort(404))?;
                    links.rewrite::<P, _>(
                        |child| {
                            resource_name(
                                &files.inventory.entry,
                                child,
                                Some(&files.locations[&child.id]),
                            )
                        },
                        |url| render_playlist(&resource.id, text, &files.inventory.files, url),
                    )
                })
                .await??;
                let length = text.len();
                Ok(Response::new(if head {
                    Body::empty()
                } else {
                    Body::from(text)
                })
                .with_header(header::CONTENT_TYPE, mime)
                .with_header(header::CONTENT_LENGTH, length))
            }
            ResourceKind::Key => {
                let body = if head {
                    if disk.size(&location.path).await.map_err(storage_error)? != 16 {
                        return Err(abort(404));
                    }
                    Body::empty()
                } else {
                    let bytes = disk
                        .get_with_limit(&location.path, 16)
                        .await
                        .map_err(storage_error)?;
                    if bytes.len() != 16 {
                        return Err(abort(404));
                    }
                    Body::from(bytes)
                };
                Ok(Response::new(body)
                    .with_header(header::CONTENT_TYPE, mime)
                    .with_header(header::CONTENT_LENGTH, 16))
            }
            _ => disk_media(disk, &location.path, name, mime, head, range).await,
        }
    }
}

fn media_range(request: &Request, kind: ResourceKind) -> Option<&str> {
    if matches!(kind, ResourceKind::Playlist | ResourceKind::Key)
        || request.headers().contains_key(header::IF_RANGE)
    {
        return None;
    }
    let mut values = request.headers().get_all(header::RANGE).iter();
    let first = values.next()?;
    // An empty string represents a malformed or repeated range and produces a 416.
    Some(if values.next().is_some() {
        ""
    } else {
        first.to_str().unwrap_or("")
    })
}

fn content_type(resource: &MediaResource) -> &'static str {
    match resource.kind {
        ResourceKind::Playlist => "application/vnd.apple.mpegurl",
        ResourceKind::Key => "application/octet-stream",
        _ => match Path::new(&resource.id)
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str()
        {
            "ts" => "video/mp2t",
            "mp4" | "m4s" => "video/mp4",
            "vtt" => "text/vtt",
            "aac" => "audio/aac",
            _ => "application/octet-stream",
        },
    }
}

fn storage_error(error: ::laravel::Error) -> ::laravel::Error {
    if error.is::<storage::NotFound>() || error.is::<storage::TooLarge>() {
        abort(404)
    } else {
        error
    }
}

async fn disk_media(
    disk: storage::Disk,
    path: &str,
    name: &str,
    mime: &'static str,
    head: bool,
    range: Option<&str>,
) -> Result<Response> {
    if head || range.is_some() {
        let size = disk.size(path).await.map_err(storage_error)?;
        let mut response = Response::new(Body::empty())
            .with_header(header::ACCEPT_RANGES, "bytes")
            .with_header(header::CONTENT_TYPE, mime);
        let length = if let Some(range) = range {
            let Some((start, end)) = byte_range(range, size) else {
                return Ok(response
                    .with_status(416)
                    .with_header(header::CONTENT_LENGTH, 0)
                    .with_header(header::CONTENT_RANGE, format!("bytes */{size}")));
            };
            response = response.with_status(206).with_header(
                header::CONTENT_RANGE,
                format!("bytes {start}-{}/{size}", end - 1),
            );
            end - start
        } else {
            size
        };
        if head {
            return Ok(response.with_header(header::CONTENT_LENGTH, length));
        }
    }
    // The framework streams directly from the disk and issues native range reads on S3.
    Ok(disk
        .response(path)?
        .name(name)
        .content_type(mime)
        .into_response())
}

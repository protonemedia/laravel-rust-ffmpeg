use super::{name_ok, read_playlist};
use crate::{Artifact, ArtifactInventory, ArtifactRole, Error, HlsGroup, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::{Component, Path, PathBuf};

/// Role of a file referenced from an HLS playlist.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum ResourceKind {
    /// A master or media playlist, referenced after `EXT-X-STREAM-INF` or by an
    /// `EXT-X-MEDIA` URI.
    Playlist,
    /// A media segment listed after `EXTINF`.
    Segment,
    /// An fMP4 initialization file from `EXT-X-MAP`.
    Initialization,
    /// An AES-128 key file from `EXT-X-KEY`.
    Key,
}

/// A file in a presentation's inventory.
#[derive(Clone, Debug)]
pub struct MediaResource {
    /// Path relative to the presentation root.
    pub id: String,
    /// Role of the file in the presentation.
    pub kind: ResourceKind,
}

/// Body of a [`PlaybackResponse`].
#[derive(Debug)]
pub enum PlaybackBody {
    /// A rendered playlist with rewritten resource URLs.
    Playlist(String),
    /// A file reader limited to the requested byte range.
    Stream(std::io::Take<File>),
    /// No body, for 403, 404 and 416 responses.
    Empty,
}

/// An HTTP response produced by [`Presentation::serve`].
#[derive(Debug)]
pub struct PlaybackResponse {
    /// HTTP status: 200, 206 for a byte range, 403 when authorization fails, 404 for a
    /// resource outside the inventory and 416 for an unsatisfiable range.
    pub status: u16,
    /// `application/vnd.apple.mpegurl` for playlists, or `video/mp2t`, `video/mp4`,
    /// `text/vtt` or `application/octet-stream` by file extension.
    pub content_type: &'static str,
    /// Always `private, no-store`.
    pub cache_control: &'static str,
    /// Body length in bytes.
    pub content_length: u64,
    /// `Content-Range` value for a 206 or 416 response, such as `bytes 0-99/1000` or `bytes */1000`.
    pub content_range: Option<String>,
    /// The response body.
    pub body: PlaybackBody,
}

impl PlaybackResponse {
    fn empty(status: u16) -> Self {
        Self {
            status,
            content_type: "application/octet-stream",
            cache_control: "private, no-store",
            content_length: 0,
            content_range: None,
            body: PlaybackBody::Empty,
        }
    }
}

/// The inventory of an HLS presentation: its entry playlist and every playlist, segment,
/// initialization file and key it reaches below one storage root. Reads and serves only
/// files in that inventory.
#[derive(Clone, Debug)]
pub struct Presentation {
    owns_entry: bool,
    root: PathBuf,
    entry: String,
    files: BTreeMap<String, ResourceKind>,
    selected_master: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Inventory {
    pub(crate) entry: String,
    pub(crate) files: BTreeMap<String, ResourceKind>,
    pub(crate) selected_master: Option<String>,
}

struct Reference {
    kind: ResourceKind,
    span: Range<usize>,
}

// Attribute values can contain commas in quoted strings (especially CODECS).
fn attributes(line: &str) -> Result<BTreeMap<&str, Range<usize>>> {
    let bad = || Error::invalid("Malformed HLS attribute list");
    let bytes = line.as_bytes();
    let mut at = line.find(':').ok_or_else(bad)? + 1;
    let mut attrs = BTreeMap::new();
    while at < bytes.len() {
        let start = at;
        while at < bytes.len()
            && (bytes[at].is_ascii_uppercase() || bytes[at].is_ascii_digit() || bytes[at] == b'-')
        {
            at += 1;
        }
        if at == start || bytes.get(at) != Some(&b'=') {
            return Err(bad());
        }
        let key = &line[start..at];
        at += 1;
        let start = at;
        if bytes.get(at) == Some(&b'"') {
            at += 1;
            while at < bytes.len() && bytes[at] != b'"' {
                at += 1;
            }
            if at == bytes.len() {
                return Err(bad());
            }
            at += 1;
        } else {
            while at < bytes.len() && bytes[at] != b',' {
                at += 1;
            }
        }
        if at == start || attrs.insert(key, start..at).is_some() {
            return Err(bad());
        }
        if at == bytes.len() {
            break;
        }
        if bytes[at] != b',' || at + 1 == bytes.len() {
            return Err(bad());
        }
        at += 1;
    }
    Ok(attrs)
}

fn attribute<'a>(line: &'a str, key: &str) -> Result<Option<&'a str>> {
    Ok(attributes(line)?
        .get(key)
        .map(|r| line[r.clone()].trim_matches('"')))
}

fn rewrite(
    text: &str,
    mut change: impl FnMut(ResourceKind, &str) -> Result<String>,
) -> Result<String> {
    if text.lines().next() != Some("#EXTM3U") {
        return Err(Error::invalid("Invalid HLS header"));
    }
    let mut output = String::new();
    let mut pending = None;
    for line in text.lines() {
        if line.chars().any(char::is_control) {
            return Err(Error::invalid("Invalid control character in HLS playlist"));
        }
        let mut reference = None;
        if line.starts_with("#EXT-X-STREAM-INF:") || line.starts_with("#EXTINF:") {
            if pending.is_some() {
                return Err(Error::invalid("Missing HLS resource URI"));
            }
            pending = Some(if line.starts_with("#EXTINF:") {
                ResourceKind::Segment
            } else {
                ResourceKind::Playlist
            });
        } else if line.starts_with("#EXT-X-KEY:")
            || line.starts_with("#EXT-X-MAP:")
            || line.starts_with("#EXT-X-MEDIA:")
        {
            let attrs = attributes(line)?;
            let kind = if line.starts_with("#EXT-X-KEY:") {
                ResourceKind::Key
            } else if line.starts_with("#EXT-X-MAP:") {
                ResourceKind::Initialization
            } else {
                ResourceKind::Playlist
            };
            let unencrypted = kind == ResourceKind::Key
                && attrs
                    .get("METHOD")
                    .is_some_and(|v| &line[v.clone()] == "NONE");
            if kind == ResourceKind::Key && !attrs.contains_key("METHOD") {
                return Err(Error::invalid("Missing HLS key method"));
            }
            match attrs.get("URI") {
                Some(range)
                    if !unencrypted
                        && line[range.clone()].starts_with('"')
                        && line[range.clone()].ends_with('"')
                        && range.len() > 2 =>
                {
                    reference = Some(Reference {
                        kind,
                        span: range.start + 1..range.end - 1,
                    })
                }
                None if unencrypted || kind == ResourceKind::Playlist => (),
                _ => return Err(Error::invalid("Invalid HLS resource URI")),
            }
        } else if !line.is_empty() && !line.starts_with('#') {
            let kind = pending
                .take()
                .ok_or_else(|| Error::invalid("Orphan HLS resource URI"))?;
            reference = Some(Reference {
                kind,
                span: 0..line.len(),
            });
        } else if line.starts_with("#EXT") && line.contains("URI=") {
            return Err(Error::invalid("Unsupported HLS resource directive"));
        }
        if let Some(reference) = reference {
            let raw = &line[reference.span.clone()];
            if !valid_uri_text(raw) {
                return Err(Error::invalid("Invalid original HLS URI"));
            }
            let value = change(reference.kind, raw)?;
            if !valid_uri_text(&value) {
                return Err(Error::invalid("Invalid rewritten HLS URI"));
            }
            output.push_str(&line[..reference.span.start]);
            output.push_str(&value);
            output.push_str(&line[reference.span.end..]);
        } else {
            output.push_str(line);
        }
        output.push('\n');
        if output.len() > 16 * 1024 * 1024 {
            return Err(Error::invalid("Oversized HLS playlist"));
        }
    }
    if pending.is_some() {
        return Err(Error::invalid("Missing HLS resource URI"));
    }
    Ok(output)
}

fn valid_uri_text(value: &str) -> bool {
    if value.is_empty()
        || value.starts_with("//")
        || value
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '"' | '\\' | '#'))
    {
        return false;
    }
    let bytes = value.as_bytes();
    if bytes.iter().enumerate().any(|(i, b)| {
        *b == b'%'
            && !bytes
                .get(i + 1..i + 3)
                .is_some_and(|s| s.iter().all(u8::is_ascii_hexdigit))
    }) {
        return false;
    }
    if value.split(['/', '?']).next().unwrap_or("").contains(':') {
        return url::Url::parse(value)
            .is_ok_and(|u| matches!(u.scheme(), "http" | "https") && u.host().is_some());
    }
    true
}

fn decoded_path(uri: &str) -> Result<PathBuf> {
    if !valid_uri_text(uri) || uri.starts_with('/') || uri.contains([':', '?', '#']) {
        return Err(Error::invalid("Expected a local HLS URI"));
    }
    let mut decoded = Vec::new();
    let mut bytes = uri.bytes();
    while let Some(c) = bytes.next() {
        if c == b'%' {
            let mut nibble = || {
                bytes
                    .next()
                    .and_then(|v| char::from(v).to_digit(16))
                    .ok_or_else(|| Error::invalid("Invalid HLS URI escape"))
            };
            let c = (nibble()? * 16 + nibble()?) as u8;
            if matches!(c, b'/' | b'\\') {
                return Err(Error::invalid("Encoded path separator in HLS URI"));
            }
            decoded.push(c);
        } else {
            decoded.push(c);
        }
    }
    let decoded =
        String::from_utf8(decoded).map_err(|_| Error::invalid("HLS references must be UTF-8"))?;
    if decoded
        .chars()
        .any(|c| c.is_control() || matches!(c, '\\' | ':'))
    {
        return Err(Error::invalid("Invalid HLS path"));
    }
    Ok(PathBuf::from(decoded))
}

fn uri(path: &Path) -> Result<String> {
    use std::fmt::Write as _;
    let path = path
        .to_str()
        .ok_or_else(|| Error::invalid("HLS paths must be UTF-8"))?;
    let mut out = String::new();
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'_' | b'.' | b'-' | b'~') {
            out.push(char::from(byte));
        } else {
            write!(out, "%{byte:02X}").unwrap();
        }
    }
    Ok(out)
}

fn resolve(source: &str, raw: &str) -> Result<String> {
    let mut path = Path::new(source)
        .parent()
        .unwrap_or(Path::new(""))
        .to_owned();
    for component in decoded_path(raw)?.components() {
        match component {
            Component::Normal(p) => path.push(p),
            Component::CurDir => (),
            Component::ParentDir if path.pop() => (),
            _ => return Err(Error::invalid("HLS reference escapes the presentation")),
        }
    }
    path.to_str()
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| Error::invalid("Invalid HLS reference"))
}

fn confined(root: &Path, id: &str) -> Result<PathBuf> {
    if Path::new(id)
        .components()
        .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(Error::invalid("Invalid inventory resource ID"));
    }
    let path = fs::canonicalize(root.join(id))?;
    if path != root.join(id) || !path.is_file() {
        return Err(Error::invalid("Resource escapes the presentation"));
    }
    Ok(path)
}

impl Presentation {
    /// Index a trusted local playlist and its reachable files. The entry's parent is the storage root.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let entry = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| Error::invalid("Missing playlist name"))?
            .to_owned();
        let root = fs::canonicalize(
            path.parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new(".")),
        )?;
        Self::scan(root, entry, None, None)
    }

    fn scan(
        root: PathBuf,
        entry: String,
        selected_master: Option<String>,
        allowed: Option<&BTreeMap<String, ResourceKind>>,
    ) -> Result<Self> {
        if allowed.is_some_and(|files| files.get(&entry) != Some(&ResourceKind::Playlist)) {
            return Err(Error::invalid("Unknown inventory entry"));
        }
        let mut files = BTreeMap::from([(entry.clone(), ResourceKind::Playlist)]);
        let mut pending = vec![entry.clone()];
        let mut total = 0;
        let mut count = 0;
        while let Some(id) = pending.pop() {
            count += 1;
            let path = confined(&root, &id)?;
            let input = if id == entry && selected_master.is_some() {
                selected_master.clone().unwrap()
            } else {
                read_playlist(&path)?
            };
            total += input.len();
            if count > 1024 || total > 16 * 1024 * 1024 {
                return Err(Error::invalid("HLS inventory limit exceeded"));
            }
            rewrite(&input, |kind, raw| {
                let id = resolve(&id, raw)?;
                if allowed.is_some_and(|files| files.get(&id) != Some(&kind)) {
                    return Err(Error::invalid("Playlist references an unowned resource"));
                }
                if let Some(previous) = files.insert(id.clone(), kind) {
                    if previous != kind {
                        return Err(Error::invalid("HLS resource has conflicting roles"));
                    }
                } else if kind == ResourceKind::Playlist {
                    pending.push(id);
                } else {
                    let meta = fs::metadata(confined(&root, &id)?)?;
                    if meta.len() == 0 || (kind == ResourceKind::Key && meta.len() != 16) {
                        return Err(Error::invalid("Invalid HLS artifact length"));
                    }
                }
                Ok(raw.to_owned())
            })?;
        }
        Ok(Self {
            owns_entry: false,
            root,
            entry,
            files,
            selected_master,
        })
    }

    /// Path of the entry playlist relative to the storage root.
    pub fn entry(&self) -> &str {
        &self.entry
    }

    /// Every file in the inventory, including the entry playlist, sorted by path.
    pub fn files(&self) -> impl Iterator<Item = MediaResource> + '_ {
        self.files.iter().map(|(id, kind)| MediaResource {
            id: id.clone(),
            kind: *kind,
        })
    }

    /// Reopened presentations borrow all files. A merged presentation owns its new master.
    pub fn artifacts(&self) -> Result<ArtifactInventory<PathBuf>> {
        self.map_artifacts(|id, _| {
            let path = confined(&self.root, id)?;
            let bytes = path.metadata()?.len();
            Ok((path, bytes, self.owns_entry && id == self.entry))
        })
    }

    pub(crate) fn map_artifacts<P>(
        &self,
        mut locate: impl FnMut(&str, ResourceKind) -> Result<(P, u64, bool)>,
    ) -> Result<ArtifactInventory<P>> {
        let mut membership: BTreeMap<String, Vec<HlsGroup>> = BTreeMap::new();
        let master = self.text(&self.entry)?;
        let mut variant = None;
        for line in master.lines() {
            let group_root = if line.starts_with("#EXT-X-STREAM-INF:") {
                variant = Some(line);
                None
            } else if line.starts_with("#EXT-X-MEDIA:") {
                match (
                    attribute(line, "TYPE")?,
                    attribute(line, "GROUP-ID")?,
                    attribute(line, "NAME")?,
                    attribute(line, "URI")?,
                ) {
                    (Some(kind @ ("AUDIO" | "SUBTITLES")), Some(group), Some(name), Some(uri)) => {
                        let group = group.to_owned();
                        let name = name.to_owned();
                        let track = if kind == "AUDIO" {
                            HlsGroup::Audio { group, name }
                        } else {
                            HlsGroup::Subtitles { group, name }
                        };
                        Some((resolve(&self.entry, uri)?, track))
                    }
                    _ => None,
                }
            } else if !line.is_empty()
                && !line.starts_with('#')
                && let Some(tag) = variant.take()
            {
                let id = resolve(&self.entry, line)?;
                let stem = Path::new(&id)
                    .file_stem()
                    .and_then(|v| v.to_str())
                    .unwrap_or("");
                let name = attribute(tag, "STABLE-VARIANT-ID")?
                    .unwrap_or(stem)
                    .to_owned();
                Some((id, HlsGroup::Variant(name)))
            } else {
                None
            };
            if let Some((id, group)) = group_root {
                let mut pending = vec![id];
                let mut visited = BTreeSet::new();
                while let Some(id) = pending.pop() {
                    if !visited.insert(id.clone()) {
                        continue;
                    }
                    membership
                        .entry(id.clone())
                        .or_default()
                        .push(group.clone());
                    let text = self.text(&id)?;
                    rewrite(&text, |kind, raw| {
                        let child = resolve(&id, raw)?;
                        if self.files.get(&child) != Some(&kind) {
                            return Err(Error::invalid("HLS inventory no longer matches playlist"));
                        }
                        if kind == ResourceKind::Playlist {
                            pending.push(child);
                        } else if kind != ResourceKind::Key && visited.insert(child.clone()) {
                            membership.entry(child).or_default().push(group.clone());
                        }
                        Ok(raw.into())
                    })?;
                }
            }
        }
        let mut artifacts = Vec::with_capacity(self.files.len());
        let entry = (&self.entry, &self.files[&self.entry]);
        for (id, &kind) in
            std::iter::once(entry).chain(self.files.iter().filter(|(id, _)| **id != self.entry))
        {
            let role = match kind {
                ResourceKind::Playlist
                    if id == &self.entry
                        && master.lines().any(|l| l.starts_with("#EXT-X-STREAM-INF:")) =>
                {
                    ArtifactRole::MasterPlaylist
                }
                ResourceKind::Playlist => ArtifactRole::Playlist,
                ResourceKind::Segment => ArtifactRole::Segment,
                ResourceKind::Initialization => ArtifactRole::Initialization,
                ResourceKind::Key => ArtifactRole::Key,
            };
            let (path, bytes, owned) = locate(id, kind)?;
            artifacts.push(Artifact {
                path,
                bytes,
                role,
                owned,
                groups: membership.remove(id).unwrap_or_default(),
            });
        }
        Ok(ArtifactInventory(artifacts))
    }

    /// Serializes the entry, the file list and any variant selection as JSON, which
    /// [`Presentation::from_inventory`] restores.
    pub fn inventory(&self) -> Result<String> {
        Ok(serde_json::to_string(&Inventory {
            entry: self.entry.clone(),
            files: self.files.clone(),
            selected_master: self.selected_master.clone(),
        })?)
    }

    /// Restore a trusted saved inventory. Its paths are checked again on every read.
    pub fn from_inventory(root: impl AsRef<Path>, data: &str) -> Result<Self> {
        let inv: Inventory = serde_json::from_str(data)?;
        let presentation = Self::scan(
            fs::canonicalize(root)?,
            inv.entry,
            inv.selected_master,
            Some(&inv.files),
        )?;
        if presentation.files != inv.files {
            return Err(Error::invalid(
                "Saved HLS inventory no longer matches the presentation",
            ));
        }
        Ok(presentation)
    }

    fn text(&self, id: &str) -> Result<String> {
        if self.files.get(id) != Some(&ResourceKind::Playlist) {
            return Err(Error::invalid("Unknown playlist"));
        }
        if id == self.entry
            && let Some(text) = &self.selected_master
        {
            return Ok(text.clone());
        }
        read_playlist(&confined(&self.root, id)?)
    }

    /// Renders the playlist `id`, replacing each referenced URI with the value `url` returns
    /// for that resource. Fails for an unknown playlist or a reference outside the inventory.
    pub fn render(
        &self,
        id: &str,
        url: impl FnMut(&MediaResource) -> Result<String>,
    ) -> Result<String> {
        render_playlist(id, &self.text(id)?, &self.files, url)
    }

    /// Keep the requested variant names (file stems), referenced rendition groups, and their reachable files.
    pub fn select_variants(&self, names: &[&str]) -> Result<Self> {
        let wanted: BTreeSet<_> = names.iter().copied().collect();
        if wanted.is_empty() || wanted.len() != names.len() {
            return Err(Error::invalid("Select distinct, nonempty HLS variants"));
        }
        let text = self.text(&self.entry)?;
        let mut found = BTreeSet::new();
        let mut groups = BTreeSet::new();
        let mut selected = Vec::new();
        let mut tag = None;
        for line in text.lines() {
            if line.starts_with("#EXT-X-STREAM-INF:") {
                tag = Some(line);
            } else if let Some(info) = tag
                && !line.is_empty()
                && !line.starts_with('#')
            {
                tag = None;
                let id = resolve(&self.entry, line)?;
                let stem = Path::new(&id)
                    .file_stem()
                    .and_then(|v| v.to_str())
                    .unwrap_or("");
                let name = attribute(info, "STABLE-VARIANT-ID")?.unwrap_or(stem);
                if wanted.contains(name) {
                    found.insert(name.to_owned());
                    for key in ["AUDIO", "SUBTITLES"] {
                        if let Some(group) = attribute(info, key)? {
                            groups.insert((key, group));
                        }
                    }
                    selected.push(info);
                    selected.push(line);
                }
            } else {
                selected.push(line);
            }
        }
        if found.len() != wanted.len() {
            return Err(Error::invalid("Unknown HLS variant"));
        }
        let mut filtered = String::new();
        for line in selected {
            if line.starts_with("#EXT-X-MEDIA:")
                && !groups.contains(&(
                    attribute(line, "TYPE")?.unwrap_or(""),
                    attribute(line, "GROUP-ID")?.unwrap_or(""),
                ))
            {
                continue;
            }
            filtered.push_str(line);
            filtered.push('\n');
        }
        Self::scan(
            self.root.clone(),
            self.entry.clone(),
            Some(filtered),
            Some(&self.files),
        )
    }

    /// Authorize every resource request, rewrite playlist links, and serve a single HTTP byte range.
    pub fn serve(
        &self,
        id: Option<&str>,
        range: Option<&str>,
        authorize: impl FnOnce(&MediaResource) -> bool,
        url: impl FnMut(&MediaResource) -> Result<String>,
    ) -> Result<PlaybackResponse> {
        let id = id.unwrap_or(&self.entry);
        let Some(&kind) = self.files.get(id) else {
            return Ok(PlaybackResponse::empty(404));
        };
        if !authorize(&MediaResource {
            id: id.into(),
            kind,
        }) {
            return Ok(PlaybackResponse::empty(403));
        }
        if kind == ResourceKind::Playlist {
            let text = self.render(id, url)?;
            return Ok(PlaybackResponse {
                status: 200,
                content_type: "application/vnd.apple.mpegurl",
                cache_control: "private, no-store",
                content_length: text.len() as u64,
                content_range: None,
                body: PlaybackBody::Playlist(text),
            });
        }
        let mut file = File::open(confined(&self.root, id)?)?;
        let size = file.metadata()?.len();
        let (start, end) = if let Some(header) = range {
            let Some(bounds) = byte_range(header, size) else {
                let mut response = PlaybackResponse::empty(416);
                response.content_range = Some(format!("bytes */{size}"));
                return Ok(response);
            };
            bounds
        } else {
            (0, size)
        };
        file.seek(SeekFrom::Start(start))?;
        let mime = match Path::new(id).extension().and_then(|e| e.to_str()) {
            Some("ts") => "video/mp2t",
            Some("vtt") => "text/vtt",
            Some("mp4" | "m4s") => "video/mp4",
            _ => "application/octet-stream",
        };
        Ok(PlaybackResponse {
            status: if range.is_some() { 206 } else { 200 },
            content_type: mime,
            cache_control: "private, no-store",
            content_range: range.map(|_| format!("bytes {start}-{}/{size}", end - 1)),
            content_length: end - start,
            body: PlaybackBody::Stream(file.take(end - start)),
        })
    }
}

pub(crate) fn render_playlist(
    id: &str,
    text: &str,
    files: &BTreeMap<String, ResourceKind>,
    mut url: impl FnMut(&MediaResource) -> Result<String>,
) -> Result<String> {
    if files.get(id) != Some(&ResourceKind::Playlist) {
        return Err(Error::invalid("Unknown playlist"));
    }
    rewrite(text, |kind, raw| {
        let target = resolve(id, raw)?;
        if files.get(&target) != Some(&kind) {
            return Err(Error::invalid("Playlist references an unowned resource"));
        }
        url(&MediaResource { id: target, kind })
    })
}

pub(crate) fn byte_range(text: &str, size: u64) -> Option<(u64, u64)> {
    let (a, b) = text.strip_prefix("bytes=")?.split_once('-')?;
    if size == 0 || !a.bytes().chain(b.bytes()).all(|v| v.is_ascii_digit()) {
        return None;
    }
    if a.is_empty() {
        let n = b.parse::<u64>().ok()?;
        return (n > 0).then_some((size.saturating_sub(n), size));
    }
    let start = a.parse::<u64>().ok()?;
    let end = if b.is_empty() {
        size
    } else {
        b.parse::<u64>().ok()?.saturating_add(1).min(size)
    };
    (start < end).then_some((start, end))
}

pub(super) fn prefix_uris(text: &str, prefix: &str) -> Result<String> {
    rewrite(text, |_, raw| Ok(format!("{prefix}/{raw}")))
}

/// Compose completed local presentations beneath a common directory. Only a new master is written.
pub fn merge_hls(
    inputs: &[(&str, &Presentation)],
    target: impl AsRef<Path>,
) -> Result<Presentation> {
    merge(inputs, target.as_ref(), true)
}

#[cfg(feature = "laravel")]
pub(crate) fn merge_hls_parts(
    inputs: &[(&str, &Presentation)],
    target: impl AsRef<Path>,
) -> Result<Presentation> {
    merge(inputs, target.as_ref(), false)
}

fn merge(
    inputs: &[(&str, &Presentation)],
    target: &Path,
    alias_variants: bool,
) -> Result<Presentation> {
    let parent = fs::canonicalize(
        target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new(".")),
    )?;
    if inputs.len() < 2 || target.exists() {
        return Err(Error::invalid(
            "Merge needs two presentations and a fresh destination",
        ));
    }
    let mut body = String::new();
    let mut version = 3;
    let mut aliases = BTreeSet::new();
    let mut stable_ids = BTreeSet::new();
    let mut paths = BTreeSet::new();
    let mut baseline: Option<(bool, Vec<f64>)> = None;
    for &(alias, p) in inputs {
        if !name_ok(alias) || !aliases.insert(alias) {
            return Err(Error::invalid(
                "Merge aliases must be distinct simple names",
            ));
        }
        let raw = p.text(p.entry())?;
        if !raw.contains("#EXT-X-STREAM-INF:") {
            return Err(Error::invalid("Merge input requires an adaptive master"));
        }
        for r in p.files() {
            let path = confined(&p.root, &r.id)?;
            if !paths.insert(path) {
                return Err(Error::invalid(
                    "Composed inputs have overlapping inventories",
                ));
            }
            if r.kind == ResourceKind::Playlist && r.id != p.entry {
                let text = p.text(&r.id)?;
                if !text.contains("#EXT-X-ENDLIST") || !text.contains("#EXT-X-PLAYLIST-TYPE:VOD") {
                    return Err(Error::invalid("Merge needs completed VOD playlists"));
                }
            }
        }
        let rewritten = p.render(p.entry(), |r| {
            let path = confined(&p.root, &r.id)?;
            uri(path.strip_prefix(&parent).map_err(|_| {
                Error::invalid("Merge inputs must be below the destination directory")
            })?)
        })?;
        let mut variant = false;
        for line in rewritten.lines() {
            if let Some(v) = line.strip_prefix("#EXT-X-VERSION:") {
                version = version.max(
                    v.parse()
                        .map_err(|_| Error::invalid("Invalid HLS version"))?,
                );
                continue;
            }
            if line == "#EXTM3U" || line.is_empty() {
                continue;
            }
            if line.starts_with("#EXT-X-STREAM-INF:") {
                variant = true;
            }
            if variant && !line.starts_with('#') {
                variant = false;
                let media = read_playlist(&parent.join(decoded_path(line)?))?;
                let mut ends = Vec::new();
                let mut end = 0.;
                for line in media.lines().filter_map(|s| s.strip_prefix("#EXTINF:")) {
                    let length = line
                        .split(',')
                        .next()
                        .unwrap_or("")
                        .parse::<f64>()
                        .map_err(|_| Error::invalid("Invalid HLS segment timeline"))?;
                    if !length.is_finite() || length <= 0. {
                        return Err(Error::invalid("Invalid HLS segment duration"));
                    }
                    end += length;
                    ends.push(end);
                }
                let fragmented = media.contains("#EXT-X-MAP:");
                if ends.is_empty() {
                    return Err(Error::invalid("Merge variant has no media"));
                }
                if let Some((fmp4, grid)) = &baseline {
                    if fragmented != *fmp4
                        || ends.len() != grid.len()
                        || ends.iter().zip(grid).any(|(a, b)| (a - b).abs() > 0.12)
                    {
                        return Err(Error::invalid("Merge variant grids differ"));
                    }
                } else {
                    baseline = Some((fragmented, ends));
                }
            }
            let mut line = line.to_owned();
            if line.starts_with("#EXT-X-MEDIA:") || line.starts_with("#EXT-X-STREAM-INF:") {
                for key in ["GROUP-ID", "AUDIO", "SUBTITLES"] {
                    if let Some(r) = attributes(&line)?.get(key) {
                        line.insert_str(r.start + 1, &format!("{alias}-"));
                    }
                }
            }
            if line.starts_with("#EXT-X-STREAM-INF:")
                && let Some(r) = attributes(&line)?.get("STABLE-VARIANT-ID")
            {
                if alias_variants {
                    line.insert_str(r.start + 1, &format!("{alias}-"));
                }
                if !stable_ids.insert(
                    attribute(&line, "STABLE-VARIANT-ID")?
                        .unwrap_or("")
                        .to_owned(),
                ) {
                    return Err(Error::invalid("Duplicate composed variant name"));
                }
            }
            body.push_str(&line);
            body.push('\n');
        }
    }
    let mut out = tempfile::NamedTempFile::new_in(&parent)?;
    write!(out, "#EXTM3U\n#EXT-X-VERSION:{version}\n{body}")?;
    out.flush()?;
    // Check resources again before the final visible write.
    Presentation::open(out.path())?;
    out.persist_noclobber(target).map_err(|e| e.error)?;
    let mut merged = Presentation::open(target)?;
    merged.owns_entry = true;
    Ok(merged)
}

pub(super) fn stream_attributes(list: &str) -> Result<Vec<String>> {
    let line = format!("#EXT-X-STREAM-INF:{list}");
    Ok(attributes(&line)?
        .into_iter()
        .filter(|(k, _)| !matches!(*k, "BANDWIDTH" | "AVERAGE-BANDWIDTH"))
        .map(|(key, r)| format!("{key}={}", &line[r]))
        .collect())
}

/// Original URI context provided to a raw HLS playlist resolver.
#[derive(Debug)]
pub struct PlaylistReference<'a> {
    /// Role of the referenced resource.
    pub kind: ResourceKind,
    /// Storage-relative path of the playlist containing the reference.
    pub source: &'a str,
    /// The URI exactly as written in the playlist.
    pub original: &'a str,
    /// Storage-relative target for a local URI; external references have no local target.
    pub target: Option<String>,
}

/// Reopen existing playlists without loading the media, keys, or externally hosted playlists.
#[derive(Debug)]
pub struct HlsPlaylist {
    root: PathBuf,
    entry: String,
}
impl HlsPlaylist {
    /// Points at the playlist `key`, a relative `.m3u8` path below the `root` directory.
    /// Nothing is read until rendering.
    pub fn new(root: impl AsRef<Path>, key: impl Into<String>) -> Result<Self> {
        let root = fs::canonicalize(root)?;
        let entry = key.into();
        if Path::new(&entry).extension().and_then(|v| v.to_str()) != Some("m3u8")
            || Path::new(&entry)
                .components()
                .any(|p| !matches!(p, Component::Normal(_)))
        {
            return Err(Error::invalid("Expected a storage-relative playlist key"));
        }
        Ok(Self { root, entry })
    }

    /// Renders the playlist given to [`HlsPlaylist::new`], replacing each URI with the value
    /// the resolver returns. Child playlists are not read.
    pub fn get(
        &self,
        mut resolver: impl FnMut(&PlaylistReference<'_>) -> Result<String>,
    ) -> Result<String> {
        self.walk(false, |r| resolver(r))
            .map(|mut all| all.remove(&self.entry).unwrap())
    }

    /// Renders the playlist given to [`HlsPlaylist::new`] and every local child playlist it
    /// reaches, keyed by storage-relative path. External playlists are not followed. Fails
    /// beyond 1,024 playlists or 16 MiB of input or output.
    pub fn all(
        &self,
        resolver: impl FnMut(&PlaylistReference<'_>) -> Result<String>,
    ) -> Result<BTreeMap<String, String>> {
        self.walk(true, resolver)
    }

    fn walk(
        &self,
        recurse: bool,
        mut resolver: impl FnMut(&PlaylistReference<'_>) -> Result<String>,
    ) -> Result<BTreeMap<String, String>> {
        let mut pending = vec![self.entry.clone()];
        let mut visited = BTreeSet::from([self.entry.clone()]);
        let mut all = BTreeMap::new();
        let mut input_bytes = 0;
        let mut output_bytes = 0;
        while let Some(source) = pending.pop() {
            let input = read_playlist(&confined(&self.root, &source)?)?;
            input_bytes += input.len();
            if input_bytes > 16 * 1024 * 1024 {
                return Err(Error::invalid("HLS collection exceeds its input limit"));
            }
            let out = rewrite(&input, |kind, original| {
                let path = original.split('?').next().unwrap_or("");
                let target = if path.starts_with('/') || url::Url::parse(original).is_ok() {
                    None
                } else {
                    Some(resolve(&source, path)?)
                };
                if recurse
                    && kind == ResourceKind::Playlist
                    && let Some(id) = &target
                    && visited.insert(id.clone())
                {
                    if visited.len() > 1024 {
                        return Err(Error::invalid("Too many nested playlists"));
                    }
                    pending.push(id.clone());
                }
                resolver(&PlaylistReference {
                    kind,
                    source: &source,
                    original,
                    target,
                })
            })?;
            output_bytes += out.len();
            if output_bytes > 16 * 1024 * 1024 {
                return Err(Error::invalid("HLS collection exceeds its output limit"));
            }
            all.insert(source, out);
        }
        Ok(all)
    }

    /// Approve the complete original inventory before removing any file.
    pub fn delete_all_files(&self, mut approve: impl FnMut(&str) -> Result<bool>) -> Result<()> {
        let mut paths = BTreeSet::from([self.entry.clone()]);
        self.all(|r| {
            let id = r.target.as_ref().ok_or_else(|| {
                Error::invalid("Cannot delete externally referenced HLS resources")
            })?;
            paths.insert(id.clone());
            Ok(r.original.to_owned())
        })?;
        let mut approved = Vec::new();
        for id in paths {
            if !approve(&id)? {
                return Err(Error::invalid("HLS deletion declined"));
            }
            approved.push(confined(&self.root, &id)?);
        }
        for file in approved {
            fs::remove_file(file)?;
        }
        Ok(())
    }
}

pub(crate) fn relative_url(source: &str, target: &str) -> Result<String> {
    let from = Path::new(source)
        .parent()
        .unwrap()
        .components()
        .collect::<Vec<_>>();
    let to = Path::new(target).components().collect::<Vec<_>>();
    let shared = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut relative = PathBuf::new();
    for _ in shared..from.len() {
        relative.push("..");
    }
    for c in &to[shared..] {
        relative.push(c.as_os_str());
    }
    uri(&relative)
}

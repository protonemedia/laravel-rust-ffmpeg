//! File metadata captured at publication. HLS grouping follows playlist references.
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// What a published file is used for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ArtifactRole {
    /// A published file without a more specific role, such as a single-file export output.
    Output,
    /// An HLS master playlist, the entry playlist that lists variants.
    MasterPlaylist,
    /// An HLS media playlist, or an entry playlist without variants.
    Playlist,
    /// A media segment listed after `#EXTINF`, such as a `.ts` or `.m4s` file.
    Segment,
    /// An initialization section referenced by `#EXT-X-MAP`, such as a fragmented MP4 init file.
    Initialization,
    /// An encryption key referenced by `#EXT-X-KEY`.
    Key,
}

/// An HLS variant or alternate rendition that a published file belongs to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HlsGroup {
    /// A variant stream, named by its `STABLE-VARIANT-ID` or its playlist's file stem.
    Variant(String),
    /// An alternate audio rendition.
    Audio {
        /// The rendition's `GROUP-ID`.
        group: String,
        /// The rendition's display `NAME`.
        name: String,
    },
    /// An alternate subtitle rendition.
    Subtitles {
        /// The rendition's `GROUP-ID`.
        group: String,
        /// The rendition's display `NAME`.
        name: String,
    },
}

/// Metadata for one published file, recorded at publication.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artifact<P> {
    /// Location of the file, such as a local path or a disk path.
    pub path: P,
    /// Size of the file in bytes.
    pub bytes: u64,
    /// What the file is used for.
    pub role: ArtifactRole,
    /// True when this publication created the file and may delete it. Borrowed files, such as
    /// the sources of a merged presentation, are false.
    pub owned: bool,
    /// Renditions and variants containing this file. Shared encryption keys belong to the root.
    pub groups: Vec<HlsGroup>,
}

impl<P> Artifact<P> {
    #[cfg(feature = "laravel")]
    pub(crate) fn output(path: P, bytes: u64) -> Self {
        Self {
            path,
            bytes,
            role: ArtifactRole::Output,
            owned: true,
            groups: Vec::new(),
        }
    }

    #[cfg(feature = "laravel")]
    pub(crate) fn with_path<Q>(self, path: Q) -> Artifact<Q> {
        Artifact {
            path,
            bytes: self.bytes,
            role: self.role,
            owned: self.owned,
            groups: self.groups,
        }
    }
}

/// The files of a published export or presentation, with their sizes, roles, ownership and
/// HLS groups.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ArtifactInventory<P>(pub(crate) Vec<Artifact<P>>);

impl<P> Default for ArtifactInventory<P> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<P> ArtifactInventory<P> {
    /// Returns every recorded file.
    pub fn files(&self) -> &[Artifact<P>] {
        &self.0
    }

    /// Returns `true` when no files were recorded, as for a local export that is not HLS.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Returns the encryption keys. Keys are shared by the presentation and belong to no group.
    pub fn keys(&self) -> impl Iterator<Item = &Artifact<P>> {
        self.0.iter().filter(|file| file.role == ArtifactRole::Key)
    }

    /// Returns the files of the variant with this name. Fails with [`Error::Invalid`] when no
    /// file belongs to it.
    pub fn variant(&self, name: &str) -> Result<HlsGroupFiles<'_, P>> {
        self.group(HlsGroup::Variant(name.into()))
    }

    /// Returns the files of the audio rendition with this group ID and display name. Fails with
    /// [`Error::Invalid`] when no file belongs to it.
    pub fn audio_rendition(&self, group: &str, name: &str) -> Result<HlsGroupFiles<'_, P>> {
        self.group(HlsGroup::Audio {
            group: group.into(),
            name: name.into(),
        })
    }

    /// Returns the files of the subtitle rendition with this group ID and display name. Fails
    /// with [`Error::Invalid`] when no file belongs to it.
    pub fn subtitle_rendition(&self, group: &str, name: &str) -> Result<HlsGroupFiles<'_, P>> {
        self.group(HlsGroup::Subtitles {
            group: group.into(),
            name: name.into(),
        })
    }

    fn group(&self, group: HlsGroup) -> Result<HlsGroupFiles<'_, P>> {
        if !self.0.iter().any(|file| file.groups.contains(&group)) {
            return Err(Error::invalid(format!("Unknown HLS group: {group:?}")));
        }
        Ok(HlsGroupFiles {
            inventory: self,
            group,
        })
    }
}

/// A view of a single encoded track. Shared keys remain accessible on the root inventory.
#[derive(Debug)]
pub struct HlsGroupFiles<'a, P> {
    inventory: &'a ArtifactInventory<P>,
    group: HlsGroup,
}

impl<'a, P> HlsGroupFiles<'a, P> {
    /// Returns the playlists, segments and initialization files of this group.
    pub fn files(&self) -> impl Iterator<Item = &'a Artifact<P>> + '_ {
        self.inventory
            .0
            .iter()
            .filter(|f| f.groups.contains(&self.group))
    }

    /// Returns this group's media segments.
    pub fn segments(&self) -> impl Iterator<Item = &'a Artifact<P>> + '_ {
        self.files().filter(|f| f.role == ArtifactRole::Segment)
    }

    /// Returns this group's first media playlist.
    pub fn playlist(&self) -> Option<&'a Artifact<P>> {
        self.files().find(|f| f.role == ArtifactRole::Playlist)
    }
}

impl ArtifactInventory<PathBuf> {
    /// Remove the files owned by this publication. Already removed files are allowed.
    pub fn delete_owned(&self) -> Result<()> {
        for file in self.files().iter().filter(|file| file.owned) {
            match std::fs::remove_file(&file.path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                result => result?,
            }
        }
        Ok(())
    }
}

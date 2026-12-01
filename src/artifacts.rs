//! File metadata captured at publication. HLS grouping follows playlist references.
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ArtifactRole {
    Output,
    MasterPlaylist,
    Playlist,
    Segment,
    Initialization,
    Key,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HlsGroup {
    Variant(String),
    Audio { group: String, name: String },
    Subtitles { group: String, name: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artifact<P> {
    pub path: P,
    pub bytes: u64,
    pub role: ArtifactRole,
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ArtifactInventory<P>(pub(crate) Vec<Artifact<P>>);

impl<P> Default for ArtifactInventory<P> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<P> ArtifactInventory<P> {
    pub fn files(&self) -> &[Artifact<P>] {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn keys(&self) -> impl Iterator<Item = &Artifact<P>> {
        self.0.iter().filter(|file| file.role == ArtifactRole::Key)
    }

    pub fn variant(&self, name: &str) -> Result<HlsGroupFiles<'_, P>> {
        self.group(HlsGroup::Variant(name.into()))
    }

    pub fn audio_rendition(&self, group: &str, name: &str) -> Result<HlsGroupFiles<'_, P>> {
        self.group(HlsGroup::Audio {
            group: group.into(),
            name: name.into(),
        })
    }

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
    pub fn files(&self) -> impl Iterator<Item = &'a Artifact<P>> + '_ {
        self.inventory
            .0
            .iter()
            .filter(|f| f.groups.contains(&self.group))
    }

    pub fn segments(&self) -> impl Iterator<Item = &'a Artifact<P>> + '_ {
        self.files().filter(|f| f.role == ArtifactRole::Segment)
    }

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

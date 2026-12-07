//! Removable media: a VM's CD/DVD drives, the ISO images the user may put in them, and
//! inserting or ejecting one. VCD takes ISOs from catalogs, vSphere from datastores or a content
//! library, Proxmox from `iso` storage content; to the UI they are all an [`IsoImage`].

use crate::error::Result;
use crate::ids::ObjectRef;
use crate::task::TaskHandle;

/// One virtual CD/DVD drive and what's in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CdDrive {
    /// The provider's id for the drive (VCD `deviceId`, e.g. `"3002"`; Proxmox `ide2`).
    pub id: String,
    /// Where it is attached, e.g. "IDE 1:0".
    pub slot: Option<String>,
    /// `None` when the drive is empty.
    pub inserted: Option<InsertedMedia>,
}

/// What a drive holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InsertedMedia {
    /// The image's name, e.g. "Win_Server_2022.ISO".
    pub name: String,
    /// The image, when the platform names it as an object the user can see.
    pub media: Option<ObjectRef>,
}

/// An ISO image the user may insert.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IsoImage {
    pub r#ref: ObjectRef,
    pub name: String,
    /// Where it lives: a VCD catalog, a datastore, a Proxmox storage.
    pub catalog: Option<String>,
    pub size_bytes: Option<u64>,
}

/// The message when the guest holds the drive shut (vSphere's "CD-ROM door is locked").
pub const DOOR_LOCKED: &str = "Locked by the guest. Eject it there, or shut down first.";

/// Reading and changing what's in a VM's CD/DVD drives.
#[async_trait::async_trait]
pub trait Media: Send + Sync {
    /// The VM's CD/DVD drives, in bus order. Empty when it has none.
    async fn drives(&self, vm: &ObjectRef) -> Result<Vec<CdDrive>>;
    /// The ISO images the user may insert into `vm`, sorted by name.
    async fn isos(&self, vm: &ObjectRef) -> Result<Vec<IsoImage>>;
    /// Puts `iso` in the drive, replacing what's there.
    async fn insert(&self, vm: &ObjectRef, drive: &str, iso: &IsoImage) -> Result<TaskHandle>;
    /// Empties the drive. A task that would wait on the guest (a locked door) ends instead
    /// of hanging, failed with [`DOOR_LOCKED`] or the platform's words.
    async fn eject(&self, vm: &ObjectRef, drive: &str) -> Result<TaskHandle>;
}

/// `isos` whose name or catalog contains every word of `query`, ignoring case, best first:
/// names starting with the query, then the rest, each in the order given.
pub fn search_isos<'a>(isos: &'a [IsoImage], query: &str) -> Vec<&'a IsoImage> {
    let q = query.trim().to_lowercase();
    let words: Vec<&str> = q.split_whitespace().collect();
    let mut hits: Vec<(bool, &IsoImage)> = isos
        .iter()
        .filter(|i| {
            let hay = format!("{} {}", i.name, i.catalog.as_deref().unwrap_or("")).to_lowercase();
            words.iter().all(|w| hay.contains(w))
        })
        .map(|i| (!q.is_empty() && i.name.to_lowercase().starts_with(&q), i))
        .collect();
    hits.sort_by_key(|(prefix, _)| !prefix);
    hits.into_iter().map(|(_, i)| i).collect()
}

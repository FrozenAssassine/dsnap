//! What the interface asks of the machine.
//!
//! The real backend answers from the engine. The demo backend answers with
//! invented disks and images, and starts simulated jobs that never reach the
//! engine. The interface cannot tell them apart except through `is_demo`,
//! which only the title bar reads.

use crate::job::{JobHandle, JobSpec};
use dsnap_core::extract::FileVolume;
use dsnap_core::mount;
use dsnap_core::partitions::{DiskLayout, PartitionId};
use dsnap_core::platform::disks::Disk;
use dsnap_core::platform::Place;
use dsnap_core::unmount::Mounted;
use std::path::{Path, PathBuf};

/// What an image says about itself, read when it is opened.
#[derive(Debug, Clone)]
pub struct ImageInfo {
    pub created_unix: u64,
    pub source_label: String,
    pub source_size: u64,
    pub stored_bytes: u64,
    pub encrypted: bool,
    pub differential: bool,
    pub computer: Option<String>,
    /// The disk inside, for a whole-disk image whose table can be read.
    pub layout: Option<DiskLayout>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InfoError {
    PasswordRequired,
    WrongPassword,
    Failed(String),
}

/// One line of the image list in a folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageEntry {
    pub path: PathBuf,
    pub created_unix: u64,
    pub source_label: String,
    pub source_size: u64,
    pub stored_bytes: u64,
    pub encrypted: bool,
    pub differential: bool,
    pub parts: u32,
}

/// Local date and time as the names of new images want them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stamp {
    /// `2026-12-23`
    pub date: String,
    /// `1432`
    pub time: String,
}

/// An image shown as a drive. Dropping it takes the drive away.
pub trait Drive: Send {
    /// Where it can be looked at; several places for a disk.
    fn places(&self) -> Vec<mount::Place>;
    /// Files that could not be read so far, and why.
    fn problems(&self) -> Vec<String>;
    fn is_alive(&self) -> bool;
}

/// Which image to open, and with what.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Opening {
    pub image: PathBuf,
    pub parent: Option<PathBuf>,
    pub password: Option<String>,
}

pub trait Backend: Send + Sync {
    /// True for the demo backend. Shown in the title bar.
    fn is_demo(&self) -> bool;
    fn disks(&self) -> Result<Vec<Disk>, String>;
    /// Where the file system holding `path` lies. Empty when unknown.
    fn place_of(&self, path: &Path) -> Place;
    /// Whether raw disks can be read without elevation prompts.
    fn can_read_disks(&self) -> bool;
    /// Restart with rights. Only ever called from a button.
    fn relaunch_elevated(&self) -> Result<(), String>;
    fn image_info(
        &self,
        path: &Path,
        password: Option<&str>,
        parent: Option<&Path>,
    ) -> Result<ImageInfo, InfoError>;
    fn find_parent(&self, path: &Path) -> Option<PathBuf>;
    fn images_in(&self, dir: &Path) -> Vec<ImageEntry>;
    /// Size of an existing file, `None` if there is none.
    fn file_len(&self, path: &Path) -> Option<u64>;
    fn start(&self, spec: JobSpec) -> JobHandle;
    /// The mounted file systems a backup of `source` cannot read through, so
    /// that they have to be unmounted first. Linux only.
    fn mounts_in_the_way(&self, source: &str, partitions: Option<&[PartitionId]>) -> Vec<Mounted>;
    fn open_folder(&self, dir: &Path);
    fn pick_image(&self, save: bool, name: &str) -> Option<PathBuf>;
    /// An image to look into: one of dsnap or of Drive Snapshot.
    fn pick_browsable(&self) -> Option<PathBuf>;
    fn pick_folder(&self, start: Option<&Path>) -> Option<PathBuf>;
    fn stamp(&self) -> Stamp;
    /// Whether images can be shown as drives; if not, what is missing.
    fn can_mount(&self) -> Result<(), String>;
    /// Whether all volumes are shown at once, so that nobody has to choose.
    fn mounts_all(&self, volumes: &[FileVolume]) -> bool;
    /// The volumes in an image whose files can be read.
    fn volumes(&self, what: &Opening) -> Result<Vec<FileVolume>, InfoError>;
    fn mount(&self, what: &Opening, partition: Option<u32>) -> Result<Box<dyn Drive>, String>;
}

//! Thin OS layer: raw device sizes, sector sizes, volume locking and the
//! list of drives the user can pick from.

pub mod disks;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::*;

/// One run of a volume on a physical disk, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskExtent {
    pub disk: u32,
    pub start: u64,
    pub len: u64,
}

/// Where the file system that holds a path lies, and what room it has.
#[derive(Debug, Clone, Default)]
pub struct Place {
    /// On which disks. Empty for a network share, and where it is not known.
    pub extents: Vec<DiskExtent>,
    /// Bytes this user may still write.
    pub free: Option<u64>,
    /// "NTFS", "FAT32", ... FAT32 takes no file above 4 GiB.
    pub filesystem: Option<String>,
}

impl Place {
    /// Is any of it on the disk with this id (`HD4`)?
    pub fn is_on_disk(&self, id: &str) -> bool {
        self.extents
            .iter()
            .any(|e| id.eq_ignore_ascii_case(&format!("HD{}", e.disk + 1)))
    }
}

/// A volume or disk the user can back up.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DriveInfo {
    /// What to pass on the command line, e.g. `C:` or `/dev/sda2`.
    pub id: String,
    /// Path actually opened for raw reads.
    pub raw_path: String,
    /// Volume label or model, when known.
    pub label: Option<String>,
    pub filesystem: Option<String>,
    pub size: u64,
    /// Bytes in use according to the file system, when known.
    pub used: Option<u64>,
    pub is_whole_disk: bool,
    /// True when this is the volume the OS is currently running from, which
    /// cannot be restored in place while it is running.
    pub is_system: bool,
}

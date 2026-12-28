//! Taking mounted file systems away for the time of a backup and putting them
//! back afterwards.
//!
//! Only Linux needs this: Windows reads a mounted volume through a shadow copy.
//! There, [`in_the_way`] is always empty.

#[cfg(not(target_os = "linux"))]
use crate::error::Result;
#[cfg(not(target_os = "linux"))]
use crate::partitions::PartitionId;
use std::path::{Path, PathBuf};

/// A mounted file system that a backup of its disk cannot read through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mounted {
    /// As the mount table names it: `/dev/sdc2`, `/dev/mapper/...`.
    pub device: String,
    /// Where it is mounted.
    pub at: String,
    /// The name of the file system, if it has one.
    pub label: Option<String>,
    pub fs_type: String,
    /// Options of this mount point (`rw,nosuid,relatime`).
    pub options: String,
    /// Options of the file system behind it.
    pub super_options: String,
    /// The directory of the file system that is mounted here, `/` for all of it.
    pub root: String,
    /// Owner of the mount point, which a FUSE driver takes from its options.
    pub uid: u32,
    pub gid: u32,
}

/// Why dsnap leaves a file system mounted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stays {
    /// The running system needs it.
    System,
    /// Only a directory of a file system that is mounted here.
    Bind,
}

impl Mounted {
    pub fn stays(&self) -> Option<Stays> {
        let system = ["/", "/usr", "/var", "/home", "/etc"].contains(&self.at.as_str())
            || Path::new(&self.at).starts_with("/boot");
        if system {
            Some(Stays::System)
        // A Btrfs subvolume names its directory too, and can be mounted again.
        } else if self.root != "/" && self.fs_type != "btrfs" {
            Some(Stays::Bind)
        } else {
            None
        }
    }

    /// `name (/dev/sdc2) on /media/me/name`
    pub fn describe(&self) -> String {
        match &self.label {
            Some(l) => format!("{l} ({}) on {}", self.device, self.at),
            None => format!("{} on {}", self.device, self.at),
        }
    }
}

/// The mounted file system among `mounted` that `path`, which need not exist
/// yet, lies on. What is to be read or written there is gone while it is away.
pub fn holding<'a>(mounted: &'a [Mounted], path: &Path) -> Option<&'a Mounted> {
    let mut there = if path.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        path.to_path_buf()
    };
    let real = loop {
        if let Ok(p) = there.canonicalize() {
            break p;
        }
        if !there.pop() || there.as_os_str().is_empty() {
            there = PathBuf::from(".");
        }
    };
    mounted.iter().find(|m| real.starts_with(&m.at))
}

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{in_the_way, take_away, Unmounted};

/// The mounted file systems that keep a backup of `source` from reading it,
/// with only `partitions` of a disk wanted.
#[cfg(not(target_os = "linux"))]
pub fn in_the_way(_source: &str, _partitions: Option<&[PartitionId]>) -> Result<Vec<Mounted>> {
    Ok(Vec::new())
}

/// File systems that are away. Nothing is ever away here.
#[cfg(not(target_os = "linux"))]
#[derive(Debug)]
pub struct Unmounted;

#[cfg(not(target_os = "linux"))]
impl Unmounted {
    pub fn mounts(&self) -> &[Mounted] {
        &[]
    }

    pub fn restore(&mut self) -> Vec<String> {
        Vec::new()
    }
}

#[cfg(not(target_os = "linux"))]
pub fn take_away(
    _source: &str,
    _partitions: Option<&[PartitionId]>,
    _agreed: Option<&[String]>,
    _needed: &[&Path],
) -> Result<Unmounted> {
    Ok(Unmounted)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mounted(at: &str) -> Mounted {
        Mounted {
            device: "/dev/sdx1".into(),
            at: at.into(),
            label: None,
            fs_type: "ext4".into(),
            options: "rw".into(),
            super_options: "rw".into(),
            root: "/".into(),
            uid: 0,
            gid: 0,
        }
    }

    #[test]
    fn what_the_system_runs_on_stays_mounted() {
        for at in ["/", "/home", "/boot", "/boot/efi", "/var"] {
            assert_eq!(mounted(at).stays(), Some(Stays::System), "{at}");
        }
        for at in ["/media/me/Data", "/mnt/x", "/home/me/disk", "/bootleg"] {
            assert_eq!(mounted(at).stays(), None, "{at}");
        }
        let mut part = mounted("/srv/share");
        part.root = "/share".into();
        assert_eq!(part.stays(), Some(Stays::Bind));
        part.fs_type = "btrfs".into();
        assert_eq!(part.stays(), None);
    }

    #[test]
    fn a_path_that_is_still_to_be_made_lies_where_its_folder_does() {
        let dir = tempfile::tempdir().expect("temp dir");
        let at = dir.path().canonicalize().expect("real path");
        let list = [mounted(&at.to_string_lossy())];
        assert!(holding(&list, &at.join("new").join("image.dsna")).is_some());
        assert!(holding(&list, at.parent().expect("parent")).is_none());
    }
}

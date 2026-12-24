use crate::error::{Error, IoPathExt, Result};
use std::fs::File;
use std::io::{Seek, SeekFrom};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

/// `BLKGETSIZE64` — size of a block device in bytes.
const BLKGETSIZE64: libc::c_ulong = 0x8008_1272;
/// `BLKSSZGET` — logical sector size.
const BLKSSZGET: libc::c_ulong = 0x1268;

/// Whether writing to the device `path` can only reach a virtual disk. Here
/// that means a loop device.
pub fn writes_only_to_virtual_disks(path: &Path) -> bool {
    path.to_string_lossy().starts_with("/dev/loop")
}

pub fn is_device_path(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|m| m.file_type().is_block_device() || m.file_type().is_char_device())
        .unwrap_or(false)
}

/// Size in bytes of whatever `f` refers to.
pub fn device_size(f: &File, path: &Path) -> Result<u64> {
    let meta = f.metadata().path_ctx(path)?;
    if meta.file_type().is_block_device() {
        let mut size: u64 = 0;
        // SAFETY: ioctl writes a u64 through the pointer for BLKGETSIZE64.
        let rc = unsafe { libc::ioctl(f.as_raw_fd(), BLKGETSIZE64, &mut size as *mut u64) };
        if rc == 0 && size > 0 {
            return Ok(size);
        }
        // Fall back to seeking to the end.
        let mut f2 = f.try_clone().path_ctx(path)?;
        let end = f2.seek(SeekFrom::End(0))?;
        if end > 0 {
            return Ok(end);
        }
        return Err(Error::other(format!(
            "cannot determine the size of {}",
            path.display()
        )));
    }
    Ok(meta.len())
}

pub fn sector_size(f: &File, path: &Path) -> u32 {
    let is_blk = f
        .metadata()
        .map(|m| m.file_type().is_block_device())
        .unwrap_or(false);
    if !is_blk {
        let _ = path;
        return 1;
    }
    let mut ss: libc::c_int = 0;
    // SAFETY: ioctl writes an int through the pointer for BLKSSZGET.
    let rc = unsafe { libc::ioctl(f.as_raw_fd(), BLKSSZGET, &mut ss as *mut libc::c_int) };
    if rc == 0 && ss > 0 {
        ss as u32
    } else {
        512
    }
}

/// Unix block devices have no such boundary: the device node is the whole
/// partition and reads run to its end.
pub fn allow_extended_dasd_io(_f: &File, _path: &Path) -> bool {
    true
}

/// The device number of the block device at `path`, symlinks followed. So
/// `/dev/vg/data`, `/dev/mapper/vg-data` and `/dev/dm-0` come out the same.
pub(crate) fn block_number(path: &Path) -> Option<u64> {
    let meta = std::fs::metadata(path).ok()?;
    meta.file_type().is_block_device().then(|| meta.rdev())
}

/// Where sysfs keeps what it knows about a block device.
pub(crate) fn sysfs_of(dev: u64) -> PathBuf {
    PathBuf::from(format!(
        "/sys/dev/block/{}:{}",
        libc::major(dev),
        libc::minor(dev)
    ))
}

/// Whether `path` is a whole disk: something that can carry a partition table,
/// as opposed to a partition or a device-mapper volume. Where the node does
/// not exist, the name has to do.
pub fn is_physical_drive(path: &Path) -> bool {
    if let Some(dev) = block_number(path) {
        let sys = sysfs_of(dev);
        if sys.exists() {
            return !sys.join("partition").exists() && !sys.join("dm").exists();
        }
    }
    named_like_a_disk(path)
}

/// `/dev/sda` and `/dev/nvme0n1` are whole disks, `/dev/sda1` and
/// `/dev/nvme0n1p1` are partitions on them.
fn named_like_a_disk(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let shown = path.to_string_lossy();
    if !shown.starts_with("/dev/") || shown.starts_with("/dev/mapper/") {
        return false;
    }
    let trailing: String = name
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if trailing.is_empty() {
        // sda, vda, hdb: no number at all, so a whole disk.
        return true;
    }
    let stem = &name[..name.len() - trailing.len()];
    // nvme0n1 / mmcblk0 are whole disks; their partitions carry a `p`
    // before the number, as in nvme0n1p1.
    !stem.ends_with('p') && (stem.ends_with('n') || stem.ends_with("mmcblk"))
}

/// A mounted block device.
struct Mount {
    dev: u64,
    source: String,
    at: String,
}

/// `/proc/mounts` writes blanks and backslashes as three octal digits.
fn unescape(field: &str) -> String {
    let b = field.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let code = (b[i] == b'\\')
            .then(|| field.get(i + 1..i + 4))
            .flatten()
            .and_then(|o| u8::from_str_radix(o, 8).ok());
        match code {
            Some(c) => {
                out.push(c);
                i += 4;
            }
            None => {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn block_mounts() -> Vec<Mount> {
    let Ok(mounts) = std::fs::read_to_string("/proc/mounts") else {
        return Vec::new();
    };
    mounts
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let source = unescape(it.next()?);
            let at = unescape(it.next()?);
            let dev = block_number(Path::new(&source))?;
            Some(Mount { dev, source, at })
        })
        .collect()
}

/// The devices that sit on `dev`: its partitions, and whatever is stacked on
/// it or on them (LVM volumes, RAID arrays, encrypted mappings).
fn devices_on(dev: u64) -> Vec<u64> {
    fn number(sys: &Path) -> Option<u64> {
        let text = std::fs::read_to_string(sys.join("dev")).ok()?;
        let (major, minor) = text.trim().split_once(':')?;
        Some(libc::makedev(major.parse().ok()?, minor.parse().ok()?))
    }
    let mut found = Vec::new();
    let mut todo = vec![dev];
    while let Some(d) = todo.pop() {
        let sys = sysfs_of(d);
        let partitions = std::fs::read_dir(&sys)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.join("partition").exists());
        let holders = std::fs::read_dir(sys.join("holders"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path());
        for next in partitions.chain(holders).filter_map(|p| number(&p)) {
            if !found.contains(&next) {
                found.push(next);
                todo.push(next);
            }
        }
    }
    found
}

/// Mounted volumes on top of `path`, not counting `path` itself: what is on
/// its partitions, or on an LVM volume kept on it.
pub fn mounted_above(path: &Path) -> Vec<String> {
    let Some(dev) = block_number(path) else {
        return Vec::new();
    };
    let above = devices_on(dev);
    let mut seen = Vec::new();
    block_mounts()
        .into_iter()
        .filter(|m| above.contains(&m.dev))
        .filter_map(|m| {
            (!seen.contains(&m.dev)).then(|| {
                seen.push(m.dev);
                format!("{} on {}", m.source, m.at)
            })
        })
        .collect()
}

/// Mount points whose device sits on the disk `path` names, for example
/// `/dev/sda1` and `/dev/sda2` when asked about `/dev/sda`.
pub fn mounted_volumes_on_disk(path: &Path) -> Vec<String> {
    if !is_physical_drive(path) {
        return Vec::new();
    }
    mounted_above(path)
}

pub fn disk_number_of_path(_path: &Path) -> Option<u32> {
    None
}

pub fn lock_volumes_on_disk(_n: u32) -> Result<(Vec<File>, Vec<String>)> {
    Ok((Vec::new(), Vec::new()))
}

/// `BLKRRPART` -- read the partition table again.
const BLKRRPART: libc::c_ulong = 0x125F;

pub fn update_disk_properties(f: &File) -> bool {
    // SAFETY: the ioctl takes no argument.
    unsafe { libc::ioctl(f.as_raw_fd(), BLKRRPART, 0) == 0 }
}

/// A mounted disk or partition is refused by the kernel already.
pub fn is_system_target(_path: &Path) -> bool {
    false
}

/// Where `path`, which need not exist yet, would be written.
pub fn place_of(path: &Path) -> super::Place {
    use std::os::unix::ffi::OsStrExt;
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    let Ok(name) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else {
        return super::Place::default();
    };
    // SAFETY: an all-zero statvfs is valid, and name is NUL-terminated.
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    let ok = unsafe { libc::statvfs(name.as_ptr(), &mut s) } == 0;
    super::Place {
        free: ok.then(|| (s.f_bavail as u64).saturating_mul(s.f_frsize as u64)),
        ..Default::default()
    }
}

/// Only Windows is known to go to sleep in the middle of the work.
#[derive(Default)]
pub struct Awake(());

impl Awake {
    pub fn new() -> Self {
        Awake(())
    }
}

pub fn remove_bitlocker_volumes(
    _disk: &File,
    _n: u32,
    _locks: &mut Vec<File>,
) -> Result<Vec<String>> {
    Ok(Vec::new())
}

pub fn flush_disks_of(_volume: &Path) -> Result<()> {
    Err(Error::other("the disk under it is not known"))
}

pub fn lock_volume_for_write(_f: &File, _path: &Path) -> Result<()> {
    Ok(())
}

pub fn unlock_volume(_f: &File) {}

/// True when `path` is currently mounted, which makes an in-place restore
/// unsafe and a direct read inconsistent.
pub fn is_mounted(path: &Path) -> bool {
    let Some(dev) = block_number(path) else {
        return false;
    };
    block_mounts().iter().any(|m| m.dev == dev) || btrfs_member(dev)
}

/// `/proc/mounts` names only one device of a Btrfs file system; the others
/// are listed in sysfs for as long as it is mounted.
fn btrfs_member(dev: u64) -> bool {
    let Some(name) = std::fs::canonicalize(sysfs_of(dev))
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_owned()))
    else {
        return false;
    };
    std::fs::read_dir("/sys/fs/btrfs")
        .into_iter()
        .flatten()
        .flatten()
        .any(|fs| fs.path().join("devices").join(&name).exists())
}

fn root_device() -> Option<String> {
    let mounts = std::fs::read_to_string("/proc/mounts").ok()?;
    for l in mounts.lines() {
        let mut it = l.split_whitespace();
        let dev = it.next()?;
        let mp = it.next()?;
        if mp == "/" && dev.starts_with("/dev/") {
            return Some(dev.to_string());
        }
    }
    None
}

/// Enumerate block devices from `/proc/partitions`.
pub fn list_drives() -> Result<Vec<super::DriveInfo>> {
    let root = root_device();
    let mut out = Vec::new();
    let Ok(parts) = std::fs::read_to_string("/proc/partitions") else {
        return Ok(out);
    };
    for line in parts.lines().skip(2) {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 4 {
            continue;
        }
        let name = f[3];
        // Skip loop/ram devices, they are rarely what a user wants to image.
        if name.starts_with("loop") || name.starts_with("ram") {
            continue;
        }
        let blocks: u64 = f[2].parse().unwrap_or(0);
        let dev = format!("/dev/{name}");
        let sys = format!("/sys/class/block/{name}");
        // A whole disk has no `partition` attribute.
        let is_whole_disk = !Path::new(&format!("{sys}/partition")).exists();
        out.push(super::DriveInfo {
            id: dev.clone(),
            raw_path: dev.clone(),
            label: std::fs::read_to_string(format!("{sys}/device/model"))
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            filesystem: None,
            size: blocks * 1024,
            used: None,
            is_whole_disk,
            is_system: root.as_deref() == Some(dev.as_str()),
        });
    }
    Ok(out)
}

/// On Unix there is no shadow-copy service; callers fall back to reading
/// the device directly.
pub fn snapshot_available() -> bool {
    false
}

/// Whether this process may read raw block devices.
pub fn can_read_raw_devices() -> bool {
    // SAFETY: geteuid takes no arguments and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

/// What to tell the user when it cannot.
pub const ELEVATION_HINT: &str = "run dsnap as root (try sudo)";

/// There is no desktop elevation prompt to use here.
pub fn relaunch_elevated() -> Result<()> {
    Err(Error::other("restart dsnap yourself with sudo".to_string()))
}

mod list_disks;
pub use list_disks::list_disks;

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn whole_disks_are_told_from_partitions() {
        for p in ["/dev/sda", "/dev/vdb", "/dev/nvme0n1", "/dev/mmcblk0"] {
            assert!(
                is_physical_drive(Path::new(p)),
                "{p} should be a whole disk"
            );
        }
        for p in [
            "/dev/sda1",
            "/dev/nvme0n1p1",
            "/dev/mmcblk0p2",
            "/tmp/image.img",
        ] {
            assert!(!is_physical_drive(Path::new(p)), "{p} should not be");
        }
    }

    #[test]
    fn a_device_mapper_name_is_not_a_disk() {
        for p in ["/dev/mapper/vg-data", "/dev/mapper/root", "/dev/dm-0"] {
            assert!(!named_like_a_disk(Path::new(p)), "{p}");
        }
    }

    #[test]
    fn blanks_in_a_mount_point_are_read_back() {
        assert_eq!(unescape(r"/mnt/My\040Disk\134x"), r"/mnt/My Disk\x");
        assert_eq!(unescape(r"/plain\04"), r"/plain\04");
    }
}

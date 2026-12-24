//! Filling [`Disk`] from sysfs. Works without root, except for the file
//! systems of partitions that are not mounted.

use super::*;
use crate::platform::disks::{Disk, DiskPartition, VolumeInfo};

fn text(p: PathBuf) -> Option<String> {
    std::fs::read_to_string(p)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn number(p: PathBuf) -> u64 {
    text(p).and_then(|s| s.parse().ok()).unwrap_or(0)
}

/// Bytes in use, asked at a mount point.
fn used_at(mount: &str) -> Option<u64> {
    let path = std::ffi::CString::new(mount).ok()?;
    // SAFETY: an all-zero statvfs is valid, and path is NUL-terminated.
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: as above; s outlives the call.
    if unsafe { libc::statvfs(path.as_ptr(), &mut s) } != 0 {
        return None;
    }
    #[allow(clippy::unnecessary_cast)] // the widths differ between targets
    Some((s.f_blocks as u64).saturating_sub(s.f_bfree as u64) * s.f_frsize as u64)
}

fn volume(dev: &str, mounts: &[Mount]) -> Option<VolumeInfo> {
    let id = block_number(Path::new(dev))?;
    let mounted_at: Vec<String> = mounts
        .iter()
        .filter(|m| m.dev == id)
        .map(|m| m.at.clone())
        .collect();
    let filesystem = crate::source::Source::open_path(Path::new(dev))
        .and_then(|mut s| crate::fsmap::detect(&mut s))
        .ok()
        .filter(|k| *k != crate::fsmap::FsKind::Unknown)
        .map(|k| k.name().to_string());
    if mounted_at.is_empty() && filesystem.is_none() {
        return None;
    }
    // What is stacked on it (LVM, encryption) may hold the running system.
    let above = devices_on(id);
    let is_system = mounts
        .iter()
        .any(|m| m.at == "/" && (m.dev == id || above.contains(&m.dev)));
    Some(VolumeInfo {
        id: dev.to_string(),
        used: mounted_at.first().and_then(|m| used_at(m)),
        mounted_at,
        label: None,
        filesystem,
        locked: false,
        is_system,
    })
}

/// Every disk with its partitions and what is mounted on them.
pub fn list_disks() -> Result<Vec<Disk>> {
    let mounts = block_mounts();
    let mut names: Vec<String> = std::fs::read_dir("/sys/block")
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| {
            !["loop", "ram", "dm-", "zram", "sr", "fd"]
                .iter()
                .any(|p| n.starts_with(p))
        })
        .collect();
    names.sort();
    let mut out = Vec::new();
    for name in names {
        let sys = PathBuf::from("/sys/block").join(&name);
        // Always counted in units of 512 bytes, whatever the disk has.
        let size = number(sys.join("size")) * 512;
        if size == 0 {
            continue;
        }
        let id = format!("/dev/{name}");
        let table = crate::source::Source::open_path(Path::new(&id))
            .and_then(|mut s| crate::fsmap::parttable::read(&mut s))
            .ok()
            .flatten();
        let mut partitions: Vec<DiskPartition> = std::fs::read_dir(&sys)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().join("partition").exists())
            .filter_map(|e| {
                let start = number(e.path().join("start")) * 512;
                let entry = table
                    .as_ref()
                    .and_then(|t| t.partitions.iter().find(|p| p.start == start));
                let len = number(e.path().join("size")) * 512;
                // The kernel shows an extended partition as one of a few
                // sectors; what is in it is listed itself.
                if len <= 1024 {
                    return None;
                }
                Some(DiskPartition {
                    start,
                    len,
                    logical: entry.is_some_and(|p| p.logical),
                    type_name: entry
                        .map(|p| crate::partitions::type_name(p.type_id))
                        .unwrap_or_default(),
                    name: String::new(),
                    volume: volume(
                        &format!("/dev/{}", e.file_name().to_string_lossy()),
                        &mounts,
                    ),
                })
            })
            .collect();
        partitions.sort_by_key(|p| p.start);
        if partitions.is_empty() {
            partitions.extend(volume(&id, &mounts).map(|v| DiskPartition {
                start: 0,
                len: size,
                logical: false,
                type_name: String::new(),
                name: String::new(),
                volume: Some(v),
            }));
        }
        let bus = std::fs::canonicalize(&sys).ok().and_then(|p| {
            let p = p.to_string_lossy().into_owned();
            [
                ("/usb", "USB"),
                ("/nvme", "NVMe"),
                ("/ata", "SATA"),
                ("/virtio", "virtual"),
            ]
            .iter()
            .find(|(part, _)| p.contains(part))
            .map(|(_, n)| n.to_string())
        });
        out.push(Disk {
            number: None,
            model: text(sys.join("device/model")),
            serial: text(sys.join("device/serial")),
            bus,
            size,
            sector_size: number(sys.join("queue/logical_block_size")) as u32,
            style: table.map(|t| t.style.name().to_string()),
            is_system: partitions
                .iter()
                .any(|p| p.volume.as_ref().is_some_and(|v| v.is_system)),
            partitions,
            id,
        });
    }
    Ok(out)
}

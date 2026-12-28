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

/// The name of the file system on device `dev`, as udev noted it. Asking there
/// needs no rights and also works for a volume that is not mounted.
pub(super) fn label_of(dev: u64) -> Option<String> {
    let note = format!("/run/udev/data/b{}:{}", libc::major(dev), libc::minor(dev));
    label_in(&std::fs::read_to_string(note).ok()?)
}

fn label_in(note: &str) -> Option<String> {
    let encoded = note
        .lines()
        .find_map(|l| l.strip_prefix("E:ID_FS_LABEL_ENC="))?;
    // `\x20` and the like stand for bytes that may not be in a file name.
    let mut bytes = Vec::new();
    let mut rest = encoded;
    while let Some(c) = rest.chars().next() {
        let escaped = rest
            .strip_prefix("\\x")
            .and_then(|r| Some((u8::from_str_radix(r.get(..2)?, 16).ok()?, r.get(2..)?)));
        match escaped {
            Some((byte, after)) => {
                bytes.push(byte);
                rest = after;
            }
            None => {
                bytes.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
                rest = &rest[c.len_utf8()..];
            }
        }
    }
    let label: String = String::from_utf8_lossy(&bytes)
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    Some(label.trim().to_string()).filter(|l| !l.is_empty())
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
        label: label_of(id),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_are_taken_from_what_udev_noted() {
        let note = |v: &str| format!("S:disk/x\nE:ID_FS_LABEL=_\nE:ID_FS_LABEL_ENC={v}\nE:X=1\n");
        let of = |v: &str| label_in(&note(v));
        assert_eq!(of("Archiv").as_deref(), Some("Archiv"));
        assert_eq!(of("Meine\\x20Daten").as_deref(), Some("Meine Daten"));
        assert_eq!(of("B\u{fc}ro\\x2f1").as_deref(), Some("B\u{fc}ro/1"));
        assert_eq!(of("a\\x").as_deref(), Some("a\\x"), "no escape");
        assert_eq!(of("\\x20"), None);
        assert_eq!(label_in("E:ID_FS_TYPE=ntfs\n"), None);
    }
}

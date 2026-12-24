//! Filling [`Disk`] on Windows. No access rights are asked for, so this works
//! without Administrator.

use super::*;
use crate::platform::disks::{parse_layout, Disk, DiskPartition, VolumeInfo};

// CTL_CODE(IOCTL_DISK_BASE 7, 0x14, METHOD_BUFFERED, FILE_ANY_ACCESS)
const IOCTL_DISK_GET_DRIVE_LAYOUT_EX: DWORD = 0x0007_0050;
// CTL_CODE(IOCTL_DISK_BASE 7, 0x28, METHOD_BUFFERED, FILE_ANY_ACCESS)
const IOCTL_DISK_GET_DRIVE_GEOMETRY_EX: DWORD = 0x0007_00A0;
const ERROR_INSUFFICIENT_BUFFER: DWORD = 122;

struct Device {
    model: Option<String>,
    serial: Option<String>,
    bus: Option<String>,
}

/// Model, serial number and bus, from a `STORAGE_DEVICE_DESCRIPTOR`.
fn device(f: &File) -> Device {
    let query = [0u8; 12];
    let mut out = [0u8; 2048];
    let n = ioctl(f, IOCTL_STORAGE_QUERY_PROPERTY, Some(&query), &mut out)
        .map_or(0, |(n, _)| n as usize);
    let b = &out[..n];
    let word = |at: usize| {
        b.get(at..at + 4)
            .map_or(0, |w| u32::from_le_bytes(w.try_into().unwrap()))
    };
    let text = |at: usize| {
        let from = word(at) as usize;
        let s = b.get(from..).filter(|_| from != 0)?;
        let s = &s[..s.iter().position(|&c| c == 0)?];
        Some(String::from_utf8_lossy(s).trim().to_string()).filter(|s| !s.is_empty())
    };
    let model = match (text(12), text(16)) {
        (Some(v), Some(p)) => Some(format!("{v} {p}")),
        (v, p) => p.or(v),
    };
    Device {
        model,
        serial: text(24),
        bus: (n >= 32).then(|| bus_name(word(28))),
    }
}

fn bus_name(n: u32) -> String {
    match n {
        1 => "SCSI",
        3 => "ATA",
        7 => "USB",
        8 => "RAID",
        9 => "iSCSI",
        10 => "SAS",
        11 => "SATA",
        12 => "SD",
        13 => "MMC",
        14 | 15 => "virtual",
        16 => "Storage Spaces",
        17 => "NVMe",
        _ => return format!("bus {n}"),
    }
    .to_string()
}

fn layout_of(f: &File) -> Vec<u8> {
    let mut out = vec![0u8; 48 + 144 * 128];
    loop {
        match ioctl(f, IOCTL_DISK_GET_DRIVE_LAYOUT_EX, None, &mut out) {
            Ok((n, _)) => {
                out.truncate(n as usize);
                return out;
            }
            Err(ERROR_INSUFFICIENT_BUFFER | ERROR_MORE_DATA) if out.len() < 1 << 20 => {
                out = vec![0u8; out.len() * 2];
            }
            Err(_) => return Vec::new(),
        }
    }
}

struct Volume {
    disk: u32,
    start: u64,
    info: VolumeInfo,
}

fn volumes() -> Vec<Volume> {
    let sys = system_drive();
    let mut out = Vec::new();
    for guid in volume_guid_paths() {
        let extents = volume_disk_extents(&guid);
        if extents.is_empty() {
            continue;
        }
        let mounted_at = volume_mount_points(&guid);
        let root = wide(&guid);
        let (mut name, mut fs) = ([0u16; 128], [0u16; 32]);
        // SAFETY: root is NUL-terminated; the buffers are valid for the sizes
        // passed, and the other outputs may be null.
        let known = unsafe {
            GetVolumeInformationW(
                root.as_ptr(),
                name.as_mut_ptr(),
                name.len() as DWORD,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                fs.as_mut_ptr(),
                fs.len() as DWORD,
            )
        } != 0;
        let locked = !known && query_file_system(&guid) == Err(FVE_E_LOCKED_VOLUME);
        let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
        // SAFETY: root is NUL-terminated; all out pointers are valid.
        let sized = known
            && unsafe { GetDiskFreeSpaceExW(root.as_ptr(), &mut avail, &mut total, &mut free) }
                != 0;
        let text = |b: &[u16]| Some(from_wide(b)).filter(|s| known && !s.is_empty());
        let info = VolumeInfo {
            id: friendly_volume_name(&guid, &mounted_at),
            label: text(&name),
            filesystem: text(&fs),
            used: sized.then(|| total.saturating_sub(free)),
            locked,
            is_system: sys.as_ref().is_some_and(|s| {
                mounted_at
                    .iter()
                    .any(|m| m.trim_end_matches('\\').eq_ignore_ascii_case(s))
            }),
            mounted_at,
        };
        // A spanned volume shows up on each of its partitions.
        out.extend(extents.iter().map(|e| Volume {
            disk: e.disk,
            start: e.start,
            info: info.clone(),
        }));
    }
    out
}

/// Every disk with its partitions and what is mounted on them.
pub fn list_disks() -> Result<Vec<Disk>> {
    let volumes = volumes();
    let mut out = Vec::new();
    for n in 0..64u32 {
        let Ok(f) = open_device_for_query(&format!(r"\\.\PhysicalDrive{n}")) else {
            continue;
        };
        // DISK_GEOMETRY_EX: DISK_GEOMETRY (24 bytes), i64 DiskSize, ...
        let mut g = [0u8; 256];
        if ioctl(&f, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, None, &mut g).is_err() {
            continue; // an empty card reader
        }
        let size = u64::from_le_bytes(g[24..32].try_into().unwrap());
        if size == 0 {
            continue;
        }
        let device = device(&f);
        let (style, entries) = parse_layout(&layout_of(&f)).unwrap_or_default();
        let here = |start: u64| {
            volumes
                .iter()
                .find(|v| v.disk == n && v.start == start)
                .map(|v| v.info.clone())
        };
        let mut partitions: Vec<DiskPartition> = entries
            .into_iter()
            .map(|e| DiskPartition {
                start: e.start,
                len: e.len,
                logical: e.logical,
                type_name: crate::partitions::type_name(e.type_id),
                name: e.name,
                volume: here(e.start),
            })
            .collect();
        // A volume right on the disk, as many USB sticks have it.
        if partitions.is_empty() {
            partitions.extend(here(0).map(|v| DiskPartition {
                start: 0,
                len: size,
                logical: false,
                type_name: String::new(),
                name: String::new(),
                volume: Some(v),
            }));
        }
        out.push(Disk {
            // HD1 is the first disk, matching the original tool.
            id: format!("HD{}", n + 1),
            number: Some(n),
            model: device.model,
            serial: device.serial,
            bus: device.bus,
            size,
            sector_size: u32::from_le_bytes(g[20..24].try_into().unwrap()),
            style: style.map(str::to_string),
            is_system: partitions
                .iter()
                .any(|p| p.volume.as_ref().is_some_and(|v| v.is_system)),
            partitions,
        });
    }
    Ok(out)
}

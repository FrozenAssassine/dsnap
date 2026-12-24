//! The disks of this machine with their partitions, as a disk manager draws
//! them. Everything here only asks; nothing is opened for writing.

/// A physical disk.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Disk {
    /// What `backup` and `restore` take: `HD4`, `/dev/sda`.
    pub id: String,
    /// The number the system's own tools show ("Disk 3" in Windows' Disk
    /// Management is `HD4` here).
    pub number: Option<u32>,
    pub model: Option<String>,
    /// Told by the enclosure for many USB disks, not by the disk in it.
    pub serial: Option<String>,
    /// "NVMe", "SATA", "USB", ...
    pub bus: Option<String>,
    pub size: u64,
    pub sector_size: u32,
    /// "GPT", "MBR", or `None` for a disk without a partition table.
    pub style: Option<String>,
    /// The running system is on it.
    pub is_system: bool,
    /// In the order they lie on the disk.
    pub partitions: Vec<DiskPartition>,
}

/// One partition of a [`Disk`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DiskPartition {
    /// Where it starts on the disk. With the disk, this is what identifies
    /// it: numbers differ from tool to tool.
    pub start: u64,
    pub len: u64,
    pub logical: bool,
    /// What the partition table calls it.
    pub type_name: String,
    /// The GPT partition name.
    pub name: String,
    /// What the system mounted there, if it knows a volume in it.
    pub volume: Option<VolumeInfo>,
}

/// A volume on a partition.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct VolumeInfo {
    /// `C:`, a folder, a volume GUID path, or `/dev/sda1`.
    pub id: String,
    /// Drive letters, folders, mount points.
    pub mounted_at: Vec<String>,
    pub label: Option<String>,
    pub filesystem: Option<String>,
    pub used: Option<u64>,
    /// Held locked by BitLocker.
    pub locked: bool,
    pub is_system: bool,
}

impl Disk {
    /// The stretches of the disk no partition covers, `(start, len)`, as far
    /// as they are at least `min` bytes long.
    pub fn gaps(&self, min: u64) -> Vec<(u64, u64)> {
        let mut out = Vec::new();
        let mut at = 0;
        for p in &self.partitions {
            if p.start > at && p.start - at >= min {
                out.push((at, p.start - at));
            }
            at = at.max(p.start.saturating_add(p.len));
        }
        if self.size > at && self.size - at >= min {
            out.push((at, self.size - at));
        }
        out
    }
}

/// One entry of what `IOCTL_DISK_GET_DRIVE_LAYOUT_EX` answers.
#[cfg(any(windows, test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LayoutEntry {
    pub start: u64,
    pub len: u64,
    pub type_id: crate::fsmap::parttable::TypeId,
    pub logical: bool,
    pub name: String,
}

/// Take a `DRIVE_LAYOUT_INFORMATION_EX` apart: the style, and the partitions
/// by position. Extended partitions are left out, as what is in them is
/// listed itself.
#[cfg(any(windows, test))]
pub(crate) fn parse_layout(b: &[u8]) -> Option<(Option<&'static str>, Vec<LayoutEntry>)> {
    use crate::fsmap::parttable::TypeId;
    const HEAD: usize = 48;
    const ENTRY: usize = 144;
    let u32_at = |at: usize| Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?));
    let u64_at = |at: usize| Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?));
    let style = u32_at(0)?;
    let count = u32_at(4)? as usize;
    let name = match style {
        0 => "MBR",
        1 => "GPT",
        _ => return Some((None, Vec::new())),
    };
    let mut out: Vec<LayoutEntry> = Vec::new();
    let mut extended: Vec<(u64, u64)> = Vec::new();
    for i in 0..count {
        let at = HEAD + i * ENTRY;
        let (start, len) = (u64_at(at + 8)?, u64_at(at + 16)?);
        let info = b.get(at + 32..at + ENTRY)?;
        if len == 0 {
            continue;
        }
        let mut entry = LayoutEntry {
            start,
            len,
            type_id: TypeId::Unknown,
            logical: false,
            name: String::new(),
        };
        if style == 0 {
            match info[0] {
                0 => continue,
                // Windows lists the one in the MBR and the links of the
                // chain alike.
                0x05 | 0x0F | 0x85 => {
                    extended.push((start, len));
                    continue;
                }
                t => entry.type_id = TypeId::Mbr(t),
            }
        } else {
            entry.type_id = TypeId::Gpt(info[..16].try_into().ok()?);
            let units: Vec<u16> = info[40..112]
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .take_while(|&u| u != 0)
                .collect();
            entry.name = String::from_utf16_lossy(&units)
                .chars()
                .filter(|c| !c.is_control())
                .collect();
        }
        out.push(entry);
    }
    for e in &mut out {
        e.logical = extended
            .iter()
            .any(|&(s, l)| e.start > s && e.start < s.saturating_add(l));
    }
    out.sort_by_key(|e| e.start);
    Some((Some(name), out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fsmap::parttable::TypeId;

    fn layout(style: u32, entries: &[(u64, u64, Vec<u8>)]) -> Vec<u8> {
        let mut b = vec![0u8; 48];
        b[..4].copy_from_slice(&style.to_le_bytes());
        b[4..8].copy_from_slice(&(entries.len() as u32).to_le_bytes());
        for (start, len, info) in entries {
            let mut e = vec![0u8; 144];
            e[8..16].copy_from_slice(&start.to_le_bytes());
            e[16..24].copy_from_slice(&len.to_le_bytes());
            e[32..32 + info.len()].copy_from_slice(info);
            b.extend(e);
        }
        b
    }

    #[test]
    fn an_mbr_layout_lists_logical_partitions_but_no_containers() {
        let b = layout(
            0,
            &[
                (1 << 20, 10 << 20, vec![7]),
                (20 << 20, 50 << 20, vec![0x0F]),
                (0, 0, vec![0]),
                (21 << 20, 10 << 20, vec![0x0B]),
                (40 << 20, 10 << 20, vec![0x05]),
            ],
        );
        let (style, parts) = parse_layout(&b).unwrap();
        assert_eq!(style, Some("MBR"));
        let seen: Vec<_> = parts
            .iter()
            .map(|p| (p.start, p.type_id, p.logical))
            .collect();
        assert_eq!(
            seen,
            [
                (1 << 20, TypeId::Mbr(7), false),
                (21 << 20, TypeId::Mbr(0x0B), true)
            ]
        );
    }

    #[test]
    fn a_gpt_layout_is_sorted_and_keeps_names() {
        let mut info = vec![9u8; 16];
        info.extend([0u8; 24]);
        info.extend("Daten\u{7}".encode_utf16().flat_map(u16::to_le_bytes));
        let b = layout(
            1,
            &[(9 << 20, 1 << 20, info), (1 << 20, 1 << 20, vec![1; 16])],
        );
        let (style, parts) = parse_layout(&b).unwrap();
        assert_eq!(style, Some("GPT"));
        assert_eq!(parts[0].start, 1 << 20);
        assert_eq!(parts[1].name, "Daten");
        assert_eq!(parts[1].type_id, TypeId::Gpt([9; 16]));
    }

    #[test]
    fn a_raw_disk_and_a_short_answer() {
        assert_eq!(parse_layout(&layout(2, &[])).unwrap(), (None, vec![]));
        let mut b = layout(1, &[(1, 1, vec![1; 16])]);
        b.truncate(100);
        assert!(parse_layout(&b).is_none());
        assert!(parse_layout(&[]).is_none());
    }

    #[test]
    fn gaps_are_found_between_and_behind() {
        let p = |start, len| DiskPartition {
            start,
            len,
            logical: false,
            type_name: String::new(),
            name: String::new(),
            volume: None,
        };
        let d = Disk {
            id: "HD1".into(),
            number: Some(0),
            model: None,
            serial: None,
            bus: None,
            size: 100,
            sector_size: 512,
            style: Some("GPT".into()),
            is_system: false,
            partitions: vec![p(10, 20), p(50, 40)],
        };
        assert_eq!(d.gaps(1), [(0, 10), (30, 20), (90, 10)]);
        assert_eq!(d.gaps(11), [(30, 20)]);
    }
}

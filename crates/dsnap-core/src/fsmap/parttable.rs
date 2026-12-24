//! Reading the partition table off a whole disk.
//!
//! A disk, unlike a volume, carries no file system of its own — only a
//! table saying where the volumes are. Without reading that table a
//! whole-disk backup has to fall back to reading every byte and hoping
//! most of it is zeros, which on a 223 GiB disk means 223 GiB of reading
//! for a disk that may hold 2 GiB of files. With it, each partition's own
//! file system can be asked which clusters matter, exactly as for a single
//! volume.
//!
//! Both layouts are handled:
//!
//! * **MBR** — four 16-byte entries at offset 446 of sector 0, plus
//!   extended partitions, whose logical volumes form a linked list of
//!   further partition sectors (EBRs). Every EBR, and the space between an
//!   EBR and its volume, is captured as metadata: they belong to no
//!   partition and would otherwise be skipped as free space.
//! * **GPT** — a header in LBA 1 naming an array of entries, with a second
//!   copy of both in the last sectors of the disk. A hybrid MBR beside it is
//!   noticed, and what only the MBR describes is kept too.
//!
//! The sector size is not always 512. GPT says where its header is, which
//! settles it; for MBR the device's own geometry is used when there is one,
//! and otherwise the size under which the table makes sense.
//!
//! **A table that cannot be trusted is not read at all** (`None`, so the
//! caller reads the whole disk): an entry that runs past the end of the disk,
//! partitions that overlap, an entry at LBA 0. Clipping such a table and
//! carrying on would silently drop whatever lay in the part that was cut.
//! A broken chain of logical partitions is handled more narrowly: the whole
//! extended partition is then read in full.

use super::{detect, FsKind, ReadAt, Window};
use crate::error::Result;

/// What a partition is, as far as the table says. Dynamic disks (LDM) have
/// to be recognised here, because their file systems cannot be trusted to
/// describe the whole partition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypeId {
    /// The table gave no type, or none that matters.
    Unknown,
    /// The MBR type byte.
    Mbr(u8),
    /// The GPT partition type GUID, as stored on disk.
    Gpt([u8; 16]),
    /// An extended partition whose chain of logical partitions could not be
    /// followed. It stands for everything inside it.
    BrokenContainer,
}

/// One partition found on a disk, in bytes from the start of the disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Partition {
    pub start: u64,
    pub len: u64,
    pub type_id: TypeId,
    /// A logical partition inside an extended one.
    pub logical: bool,
    /// The number Linux would give it: the GPT entry or the MBR slot counting
    /// from 1, logical partitions from 5. 0 for a metadata range.
    pub number: u32,
}

impl Partition {
    pub fn new(start: u64, len: u64) -> Self {
        Partition {
            start,
            len,
            type_id: TypeId::Unknown,
            logical: false,
            number: 0,
        }
    }

    /// A partition that holds a RAID member or an LVM physical volume, by its
    /// type. Such a partition is read in full whatever its first bytes look
    /// like; `detect` looks at the content as well, and either is enough.
    pub fn container_by_type(&self) -> Option<&'static str> {
        match self.type_id {
            TypeId::Mbr(TYPE_LINUX_RAID_AUTODETECT) => Some("Linux RAID member"),
            TypeId::Mbr(TYPE_LINUX_LVM) => Some("LVM physical volume"),
            TypeId::Gpt(g) if g == GUID_LINUX_RAID => Some("Linux RAID member"),
            TypeId::Gpt(g) if g == GUID_LINUX_LVM => Some("LVM physical volume"),
            _ => None,
        }
    }

    /// A Windows dynamic-disk (LDM) partition: the data area holds several
    /// volumes and a database, none of which the first volume's boot sector
    /// describes.
    pub fn is_ldm(&self) -> bool {
        match self.type_id {
            TypeId::Mbr(t) => t == TYPE_LDM,
            TypeId::Gpt(g) => g == GUID_LDM_METADATA || g == GUID_LDM_DATA,
            _ => false,
        }
    }
}

/// What a disk's partition table says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartitionTable {
    pub style: Style,
    pub partitions: Vec<Partition>,
    /// Byte ranges that belong to no partition but must still be captured:
    /// the table itself, its backup copy, every EBR, and anything before the
    /// first partition, where a boot loader may live.
    pub metadata: Vec<Partition>,
    /// Where the extended boot records of an MBR disk are.
    pub ebrs: Vec<u64>,
    pub sector_size: u64,
    /// A GPT disk whose MBR is not just the protective one.
    pub hybrid: bool,
}

impl PartitionTable {
    /// "MBR disk", "GPT disk" or "GPT disk (hybrid MBR)".
    pub fn label(&self) -> String {
        if self.hybrid {
            format!("{} disk (hybrid MBR)", self.style.name())
        } else {
            format!("{} disk", self.style.name())
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    Mbr,
    Gpt,
}

impl Style {
    pub fn name(self) -> &'static str {
        match self {
            Style::Mbr => "MBR",
            Style::Gpt => "GPT",
        }
    }
}

/// The size of what is parsed at the start of a sector.
const SECTOR: u64 = 512;
/// A protective MBR uses this type for its single entry.
const TYPE_GPT_PROTECTIVE: u8 = 0xEE;
const TYPE_EXTENDED: [u8; 3] = [0x05, 0x0F, 0x85];
/// Windows dynamic disk.
const TYPE_LDM: u8 = 0x42;
/// Linux RAID autodetect and Linux LVM.
const TYPE_LINUX_RAID_AUTODETECT: u8 = 0xFD;
const TYPE_LINUX_LVM: u8 = 0x8E;
/// "Linux RAID" (A19D880F-05FC-4D3B-A006-743F0F84911E) and "Linux LVM"
/// (E6D6D379-F507-44C2-A23C-238F2A3DF928), mixed-endian as stored.
const GUID_LINUX_RAID: [u8; 16] = [
    0x0F, 0x88, 0x9D, 0xA1, 0xFC, 0x05, 0x3B, 0x4D, 0xA0, 0x06, 0x74, 0x3F, 0x0F, 0x84, 0x91, 0x1E,
];
const GUID_LINUX_LVM: [u8; 16] = [
    0x79, 0xD3, 0xD6, 0xE6, 0x07, 0xF5, 0xC2, 0x44, 0xA2, 0x3C, 0x23, 0x8F, 0x2A, 0x3D, 0xF9, 0x28,
];
/// "LDM metadata partition" and "LDM data partition", mixed-endian as stored.
const GUID_LDM_METADATA: [u8; 16] = [
    0xAA, 0xC8, 0x08, 0x58, 0x8F, 0x7E, 0xE0, 0x42, 0x85, 0xD2, 0xE1, 0xE9, 0x04, 0x34, 0xCF, 0xB3,
];
const GUID_LDM_DATA: [u8; 16] = [
    0xA0, 0x60, 0x9B, 0xAF, 0x31, 0x14, 0x62, 0x4F, 0xBC, 0x68, 0x33, 0x11, 0x71, 0x4A, 0x69, 0xAD,
];
/// Partitions beyond this many are not plausible and suggest a bad read.
const MAX_PARTITIONS: usize = 128;
/// How much of the space between an EBR and its volume is kept at most.
const MAX_EBR_GAP: u64 = 16 << 20;

fn u16le(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(b[at..at + 2].try_into().unwrap())
}
fn u32le(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}
fn u64le(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

/// Sector sizes to try, the device's own first.
fn candidates(hint: Option<u32>) -> Vec<u64> {
    let mut c: Vec<u64> = hint.map(|h| h as u64).into_iter().collect();
    for s in [512u64, 4096] {
        if !c.contains(&s) {
            c.push(s);
        }
    }
    c
}

/// Do any two of these ranges overlap?
fn overlapping(parts: &[Partition]) -> bool {
    let mut v: Vec<(u64, u64)> = parts.iter().map(|p| (p.start, p.start + p.len)).collect();
    v.sort_unstable();
    v.windows(2).any(|w| w[1].0 < w[0].1)
}

/// Read the partition table, or `None` if this is not a partitioned disk,
/// or its table cannot be trusted.
///
/// Returning `None` is the normal answer for a single volume, which is why
/// it is not an error: the caller then treats the source as one file system.
pub fn read(src: &mut dyn ReadAt) -> Result<Option<PartitionTable>> {
    let disk_size = src.size();
    if disk_size < 2 * SECTOR {
        return Ok(None);
    }
    let mut mbr = [0u8; 512];
    src.read_at(0, &mut mbr)?;
    if u16le(&mbr, 510) != 0xAA55 {
        return Ok(None);
    }

    // A file system can also carry 0xAA55 at the end of its boot sector, so
    // a signature alone proves nothing. NTFS, exFAT, BitLocker, ReFS and FAT
    // all identify themselves there; if this sector does, it is a volume,
    // not a disk.
    if super::is_volume_boot_sector(&mbr) {
        return Ok(None);
    }
    // A real table has 0x00 or 0x80 in each entry's first byte. Anything
    // else is boot code or data that happens to end in 0xAA55.
    if (0..4).any(|i| !matches!(mbr[446 + i * 16], 0x00 | 0x80)) {
        return Ok(None);
    }

    let hint = src.sector_size();
    let protective = (0..4).any(|i| mbr[446 + i * 16 + 4] == TYPE_GPT_PROTECTIVE);
    if protective {
        for ss in candidates(hint) {
            if let Some(mut t) = read_gpt(src, disk_size, ss)? {
                t.hybrid = add_hybrid_extras(&mbr, ss, disk_size, &mut t.partitions);
                return Ok(Some(t));
            }
        }
    }
    read_mbr_any_sector_size(&mbr, src, disk_size, hint)
}

/// Is this a GPT header, and does its own checksum agree?
///
/// The CRC is over `header_size` bytes with the CRC field itself zeroed.
fn gpt_header_ok(head: &[u8; 512]) -> bool {
    if &head[0..8] != b"EFI PART" {
        return false;
    }
    let size = u32le(head, 12) as usize;
    if !(92..=512).contains(&size) {
        return false;
    }
    let want = u32le(head, 16);
    let mut copy = head[..size].to_vec();
    copy[16..20].fill(0);
    let mut h = crc32fast::Hasher::new();
    h.update(&copy);
    h.finalize() == want
}

/// The GPT header that is in force (primary, else backup) and its entry array,
/// both with their checksums verified, exactly as they are on the disk.
pub(crate) struct RawGpt {
    pub head: [u8; 512],
    pub entries: Vec<u8>,
}

pub(crate) fn read_raw_gpt(
    src: &mut dyn ReadAt,
    disk_size: u64,
    ss: u64,
) -> Result<Option<RawGpt>> {
    if disk_size < 4 * ss {
        return Ok(None);
    }
    // Try the primary header, then the backup one in the last sector. A
    // header whose CRC does not match, or which does not say it is at the
    // place it was found, is treated as absent: a half-written table must
    // not decide which parts of a disk are worth backing up.
    let last = disk_size / ss - 1;
    let mut head = [0u8; 512];
    src.read_at(ss, &mut head)?;
    if !(gpt_header_ok(&head) && u64le(&head, 24) == 1) {
        let mut alt = [0u8; 512];
        src.read_at(last * ss, &mut alt)?;
        if !(gpt_header_ok(&alt) && u64le(&alt, 24) == last) {
            return Ok(None);
        }
        head = alt;
    }

    let entries_lba = u64le(&head, 72);
    let entry_count = u32le(&head, 80) as usize;
    let entry_size = u32le(&head, 84) as usize;
    if entry_count == 0 || entry_count > 1024 || !(128..=4096).contains(&entry_size) {
        return Ok(None);
    }

    let table_bytes = entry_count * entry_size;
    let Some(entries_at) = entries_lba.checked_mul(ss) else {
        return Ok(None);
    };
    if entries_at.saturating_add(table_bytes as u64) > disk_size {
        return Ok(None);
    }
    let mut table = vec![0u8; table_bytes];
    src.read_at(entries_at, &mut table)?;
    let mut h = crc32fast::Hasher::new();
    h.update(&table);
    if h.finalize() != u32le(&head, 88) {
        return Ok(None);
    }
    Ok(Some(RawGpt {
        head,
        entries: table,
    }))
}

fn read_gpt(src: &mut dyn ReadAt, disk_size: u64, ss: u64) -> Result<Option<PartitionTable>> {
    let Some(RawGpt {
        head,
        entries: table,
    }) = read_raw_gpt(src, disk_size, ss)?
    else {
        return Ok(None);
    };
    let entries_at = u64le(&head, 72) * ss;
    let entry_count = u32le(&head, 80) as usize;
    let entry_size = u32le(&head, 84) as usize;
    let table_bytes = entry_count * entry_size;

    let mut partitions = Vec::new();
    for i in 0..entry_count {
        let e = &table[i * entry_size..i * entry_size + entry_size];
        // An all-zero type GUID marks an unused entry.
        if e[0..16].iter().all(|&b| b == 0) {
            continue;
        }
        let first = u64le(e, 32);
        let last_lba = u64le(e, 40);
        // An entry that makes no sense, or runs past the disk, means the
        // table is not to be believed -- clipping it would drop data.
        let (Some(start), Some(end)) = (
            first.checked_mul(ss),
            last_lba.checked_add(1).and_then(|n| n.checked_mul(ss)),
        ) else {
            return Ok(None);
        };
        if last_lba < first || start >= disk_size || end > disk_size {
            return Ok(None);
        }
        let mut guid = [0u8; 16];
        guid.copy_from_slice(&e[0..16]);
        partitions.push(Partition {
            start,
            len: end - start,
            type_id: TypeId::Gpt(guid),
            logical: false,
            number: i as u32 + 1,
        });
        if partitions.len() > MAX_PARTITIONS {
            return Ok(None);
        }
    }
    if overlapping(&partitions) {
        return Ok(None);
    }

    // Everything up to the first partition: protective MBR, the primary
    // header and entry array, and the alignment gap a boot loader may sit
    // in. A disk with no partitions still has its first 34 sectors.
    let first_start = partitions.iter().map(|p| p.start).min().unwrap_or(0);
    let mut metadata = vec![Partition::new(0, first_start.max(34 * ss).min(disk_size))];
    // The entry array wherever this header says it is — which, when the
    // backup header was the readable one, is at the end of the disk, not
    // the start. Deriving the head of the disk from it would cover the
    // whole disk and defeat the point of the map.
    if entries_at < disk_size {
        metadata.push(Partition::new(
            entries_at,
            (table_bytes as u64).min(disk_size - entries_at),
        ));
    }
    // The backup header and its entry array occupy the tail of the disk.
    let tail = (table_bytes as u64 + ss).min(disk_size);
    metadata.push(Partition::new(disk_size - tail, tail));
    Ok(Some(PartitionTable {
        style: Style::Gpt,
        partitions,
        metadata,
        ebrs: Vec::new(),
        sector_size: ss,
        hybrid: false,
    }))
}

/// A hybrid MBR repeats some GPT partitions as MBR entries, and may carry
/// others that only the MBR knows. The GPT is what is believed; whatever an
/// MBR entry covers that no GPT partition contains is added, so it is read
/// as well. Returns whether the MBR is a hybrid at all.
fn add_hybrid_extras(mbr: &[u8; 512], ss: u64, disk_size: u64, parts: &mut Vec<Partition>) -> bool {
    let mut hybrid = false;
    for i in 0..4 {
        let e = &mbr[446 + i * 16..446 + i * 16 + 16];
        let ty = e[4];
        let sectors = u32le(e, 12) as u64;
        if ty == 0 || ty == TYPE_GPT_PROTECTIVE || sectors == 0 {
            continue;
        }
        hybrid = true;
        let start = u32le(e, 8) as u64 * ss;
        if start >= disk_size {
            continue;
        }
        let len = (sectors * ss).min(disk_size - start);
        if !parts
            .iter()
            .any(|p| start >= p.start && start + len <= p.start + p.len)
        {
            let number = parts.iter().map(|p| p.number).max().unwrap_or(0) + 1;
            parts.push(Partition {
                start,
                len,
                type_id: TypeId::Mbr(ty),
                logical: false,
                number,
            });
        }
    }
    hybrid
}

/// Read an MBR table under the right sector size.
///
/// With the device's own geometry that is settled. Without it (an image
/// file) the table is tried under each candidate and judged by whether it
/// makes sense: entries inside the disk, no overlap, and file systems where
/// the entries say they are. If that does not single one out, nothing is
/// assumed and the whole disk gets read.
fn read_mbr_any_sector_size(
    mbr: &[u8; 512],
    src: &mut dyn ReadAt,
    disk_size: u64,
    hint: Option<u32>,
) -> Result<Option<PartitionTable>> {
    if let Some(h) = hint {
        return read_mbr(mbr, src, disk_size, h as u64);
    }
    let mut found: Vec<(PartitionTable, usize)> = Vec::new();
    for ss in candidates(None) {
        if let Some(t) = read_mbr(mbr, src, disk_size, ss)? {
            let mut score = 0;
            for p in &t.partitions {
                let mut w = Window::new(src, p.start, p.len);
                if detect(&mut w)? != FsKind::Unknown {
                    score += 1;
                }
            }
            found.push((t, score));
        }
    }
    found.sort_by_key(|(_, score)| std::cmp::Reverse(*score));
    match found.len() {
        0 => Ok(None),
        1 => Ok(Some(found.remove(0).0)),
        _ if found[0].1 > found[1].1 => Ok(Some(found.remove(0).0)),
        _ => Ok(None),
    }
}

fn read_mbr(
    mbr: &[u8; 512],
    src: &mut dyn ReadAt,
    disk_size: u64,
    ss: u64,
) -> Result<Option<PartitionTable>> {
    let mut partitions = Vec::new();
    let mut containers: Vec<Partition> = Vec::new();

    for i in 0..4 {
        let e = &mbr[446 + i * 16..446 + i * 16 + 16];
        let ty = e[4];
        let lba = u32le(e, 8) as u64;
        let sectors = u32le(e, 12) as u64;
        if ty == 0 || sectors == 0 {
            continue;
        }
        let (start, len) = (lba * ss, sectors * ss);
        // An entry at LBA 0 would swallow the table itself; one past the end
        // of the disk is clipped by nobody but us, and the clipped part is
        // exactly what would be lost.
        if lba == 0 || start >= disk_size || start + len > disk_size {
            return Ok(None);
        }
        let p = Partition {
            start,
            len,
            type_id: TypeId::Mbr(ty),
            logical: false,
            number: i as u32 + 1,
        };
        if TYPE_EXTENDED.contains(&ty) {
            containers.push(p);
        } else {
            partitions.push(p);
        }
    }
    if overlapping(&[partitions.clone(), containers.clone()].concat()) {
        return Ok(None);
    }

    // Logical partitions: each extended boot record points at the next,
    // relative to the start of the extended partition.
    let mut metadata = Vec::new();
    let mut ebrs = Vec::new();
    let mut next_logical = 5;
    for c in &containers {
        match walk_chain(src, c, disk_size, ss, &mut metadata, &mut ebrs)? {
            Some(mut logicals) => {
                for l in &mut logicals {
                    l.number = next_logical;
                    next_logical += 1;
                }
                partitions.extend(logicals);
            }
            // The chain cannot be followed: keep the whole container.
            None => partitions.push(Partition {
                type_id: TypeId::BrokenContainer,
                ..*c
            }),
        }
    }

    if partitions.is_empty() {
        return Ok(None);
    }

    let first_start = partitions.iter().map(|p| p.start).min().unwrap_or(ss);
    metadata.insert(0, Partition::new(0, first_start.max(ss).min(disk_size)));
    Ok(Some(PartitionTable {
        style: Style::Mbr,
        partitions,
        metadata,
        ebrs,
        sector_size: ss,
        hybrid: false,
    }))
}

/// Follow the EBR chain of one extended partition. The EBRs, and the space
/// between each and the volume it describes, go into `metadata`. `None` when
/// the chain is not sound (a loop, a missing signature, a link or a volume
/// outside the container, overlapping volumes).
fn walk_chain(
    src: &mut dyn ReadAt,
    container: &Partition,
    disk_size: u64,
    ss: u64,
    metadata: &mut Vec<Partition>,
    ebrs: &mut Vec<u64>,
) -> Result<Option<Vec<Partition>>> {
    let end = container.start + container.len;
    let mut logicals: Vec<Partition> = Vec::new();
    let mut seen: Vec<u64> = Vec::new();
    let mut at = container.start;
    let mut sound = true;

    loop {
        if at < container.start
            || at + ss > end
            || at + ss > disk_size
            || seen.contains(&at)
            || seen.len() >= MAX_PARTITIONS
        {
            sound = false;
            break;
        }
        seen.push(at);
        ebrs.push(at);
        let mut ebr = [0u8; 512];
        src.read_at(at, &mut ebr)?;
        if u16le(&ebr, 510) != 0xAA55 {
            // An empty container may be all zeros; anything else that is
            // not an EBR is a damaged chain.
            if !(seen.len() == 1 && ebr.iter().all(|&b| b == 0)) {
                sound = false;
            }
            metadata.push(Partition::new(at, ss));
            break;
        }

        let e = &ebr[446..462];
        let sectors = u32le(e, 12) as u64;
        let mut keep_to = at + ss;
        if e[4] != 0 && sectors != 0 {
            let start = at + u32le(e, 8) as u64 * ss;
            let len = sectors * ss;
            if start < at + ss || start + len > end {
                sound = false;
            } else {
                logicals.push(Partition {
                    start,
                    len,
                    type_id: TypeId::Mbr(e[4]),
                    logical: true,
                    number: 0,
                });
                keep_to = start.min(at + MAX_EBR_GAP);
            }
        }
        metadata.push(Partition::new(at, (keep_to - at).max(ss)));

        let next = &ebr[462..478];
        let next_lba = u32le(next, 8) as u64;
        if next[4] == 0 || next_lba == 0 {
            break;
        }
        at = container.start + next_lba * ss;
    }

    if !sound || overlapping(&logicals) {
        return Ok(None);
    }
    Ok(Some(logicals))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Buf(Vec<u8>, Option<u32>);
    impl ReadAt for Buf {
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()> {
            let at = offset as usize;
            let n = buf.len().min(self.0.len().saturating_sub(at));
            buf[..n].copy_from_slice(&self.0[at..at + n]);
            buf[n..].fill(0);
            Ok(())
        }
        fn size(&self) -> u64 {
            self.0.len() as u64
        }
        fn sector_size(&self) -> Option<u32> {
            self.1
        }
    }
    /// A buffer that says its sectors are 512 bytes, as a device would.
    fn dev(d: Vec<u8>) -> Buf {
        Buf(d, Some(512))
    }

    fn mbr_entry(buf: &mut [u8], slot: usize, ty: u8, lba: u32, sectors: u32) {
        let at = 446 + slot * 16;
        buf[at + 4] = ty;
        buf[at + 8..at + 12].copy_from_slice(&lba.to_le_bytes());
        buf[at + 12..at + 16].copy_from_slice(&sectors.to_le_bytes());
    }

    fn p(number: u32, start: u64, len: u64) -> Partition {
        Partition {
            start,
            len,
            type_id: TypeId::Mbr(0x07),
            logical: false,
            number,
        }
    }

    #[test]
    fn plain_mbr_with_two_partitions() {
        let mut d = vec![0u8; 16 * 1024 * 1024];
        d[510] = 0x55;
        d[511] = 0xAA;
        mbr_entry(&mut d, 0, 0x07, 2048, 4096);
        mbr_entry(&mut d, 1, 0x07, 8192, 4096);
        let t = read(&mut dev(d)).unwrap().expect("a table");
        assert_eq!(t.style, Style::Mbr);
        assert_eq!(
            t.partitions,
            vec![p(1, 2048 * 512, 4096 * 512), p(2, 8192 * 512, 4096 * 512)]
        );
        // Everything before the first partition is kept.
        assert_eq!(t.metadata[0], Partition::new(0, 2048 * 512));
    }

    #[test]
    fn extended_partitions_are_followed() {
        let mut d = vec![0u8; 64 * 1024 * 1024];
        d[510] = 0x55;
        d[511] = 0xAA;
        mbr_entry(&mut d, 0, 0x07, 2048, 2048);
        // Extended container at sector 8192.
        mbr_entry(&mut d, 1, 0x05, 8192, 40960);
        // First EBR: a logical partition 2048 sectors in, and a link to the
        // next EBR 10240 sectors into the container.
        let ebr1 = 8192 * 512;
        d[ebr1 + 510] = 0x55;
        d[ebr1 + 511] = 0xAA;
        mbr_entry(&mut d[ebr1..ebr1 + 512], 0, 0x07, 2048, 2048);
        mbr_entry(&mut d[ebr1..ebr1 + 512], 1, 0x05, 10240, 10240);
        // Second EBR.
        let ebr2 = (8192 + 10240) * 512;
        d[ebr2 + 510] = 0x55;
        d[ebr2 + 511] = 0xAA;
        mbr_entry(&mut d[ebr2..ebr2 + 512], 0, 0x07, 2048, 1024);

        let t = read(&mut dev(d)).unwrap().expect("a table");
        assert_eq!(t.partitions.len(), 3, "primary plus two logical");
        assert_eq!(t.partitions[1].start, (8192 + 2048) * 512);
        assert_eq!(t.partitions[2].start, (8192 + 10240 + 2048) * 512);
        assert!(t.partitions[1].logical && !t.partitions[0].logical);
        // Both EBRs, each with the gap up to its volume, are metadata.
        assert!(t
            .metadata
            .contains(&Partition::new(ebr1 as u64, 2048 * 512)));
        assert!(t
            .metadata
            .contains(&Partition::new(ebr2 as u64, 2048 * 512)));
    }

    /// A volume's own boot sector also ends in 0xAA55. It must not be read
    /// as a partition table, or a plain NTFS volume would be mistaken for a
    /// disk and its data skipped.
    #[test]
    fn an_ntfs_boot_sector_is_not_a_partition_table() {
        let mut d = vec![0u8; 1024 * 1024];
        d[3..11].copy_from_slice(b"NTFS    ");
        d[510] = 0x55;
        d[511] = 0xAA;
        mbr_entry(&mut d, 0, 0x07, 2048, 2048);
        assert!(read(&mut dev(d)).unwrap().is_none());
    }

    /// Likewise a BitLocker or ReFS volume, whose boot sector also ends in
    /// 0xAA55.
    #[test]
    fn bitlocker_and_refs_boot_sectors_are_not_partition_tables() {
        for tag in [&b"-FVE-FS-"[..], &b"ReFS\0\0\0\0"[..]] {
            let mut d = vec![0u8; 1024 * 1024];
            d[3..11].copy_from_slice(tag);
            d[510] = 0x55;
            d[511] = 0xAA;
            mbr_entry(&mut d, 0, 0x07, 2048, 2048);
            assert!(read(&mut dev(d)).unwrap().is_none());
        }
    }

    #[test]
    fn boot_flags_that_a_table_cannot_have_mean_it_is_not_one() {
        let mut d = vec![0u8; 1024 * 1024];
        d[510] = 0x55;
        d[511] = 0xAA;
        mbr_entry(&mut d, 0, 0x07, 2048, 2048);
        d[446] = 0x37; // neither 0x00 nor 0x80
        assert!(read(&mut dev(d)).unwrap().is_none());
    }

    #[test]
    fn no_signature_is_not_a_disk() {
        let d = vec![0u8; 1024 * 1024];
        assert!(read(&mut dev(d)).unwrap().is_none());
    }

    #[test]
    fn a_table_that_cannot_be_believed_is_not_used() {
        let base = || {
            let mut d = vec![0u8; 16 * 1024 * 1024];
            d[510] = 0x55;
            d[511] = 0xAA;
            d
        };
        // Runs past the end of the disk.
        let mut d = base();
        mbr_entry(&mut d, 0, 0x07, 2048, 1_000_000);
        assert!(read(&mut dev(d)).unwrap().is_none());
        // Two partitions overlap.
        let mut d = base();
        mbr_entry(&mut d, 0, 0x07, 2048, 4096);
        mbr_entry(&mut d, 1, 0x07, 4096, 4096);
        assert!(read(&mut dev(d)).unwrap().is_none());
        // An entry at LBA 0.
        let mut d = base();
        mbr_entry(&mut d, 0, 0x07, 0, 4096);
        assert!(read(&mut dev(d)).unwrap().is_none());
    }

    #[test]
    fn dynamic_disk_partitions_are_recognised() {
        let mut part = Partition::new(0, 1);
        part.type_id = TypeId::Mbr(0x42);
        assert!(part.is_ldm());
        part.type_id = TypeId::Gpt(GUID_LDM_DATA);
        assert!(part.is_ldm());
        part.type_id = TypeId::Gpt(GUID_LDM_METADATA);
        assert!(part.is_ldm());
        part.type_id = TypeId::Mbr(0x07);
        assert!(!part.is_ldm());
    }
}

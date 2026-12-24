//! Working out which parts of a volume actually hold data.
//!
//! This is the single most important reason the original tool is fast: a
//! 500 GB volume with 40 GB of files is read, compressed and stored as
//! roughly 40 GB of work, not 500. The file system already knows which
//! clusters are in use, so we ask it.
//!
//! Three sources of truth, in order of preference:
//!
//! 1. `FSCTL_GET_VOLUME_BITMAP` on a mounted Windows **NTFS** volume —
//!    authoritative and cheap. It is not used for FAT or exFAT: it counts
//!    data clusters only, and what lies before them (boot region, FAT,
//!    FAT12/16 root directory) would be lost.
//! 2. Parsing the file system directly off the raw bytes — works on Linux,
//!    and on image files, which is what the test-suite uses. NTFS `$Bitmap`,
//!    ext2/3/4 group bitmaps, the FAT12/16/32 allocation table and the
//!    exFAT allocation bitmap are implemented.
//! 3. Nothing — every block is read, and all-zero blocks are still skipped.

pub mod btrfs;
pub mod container;
pub mod crc32c;
pub mod exfat;
pub mod ext;
pub mod fat;
pub mod ntfs;
pub mod parttable;
pub mod swap;
pub mod xfs;

use crate::error::Result;
use crate::exclude::Ranges;
use crate::source::Source;

/// Random-access reading, so a file-system parser can work either on a
/// whole source or on one partition inside it.
pub trait ReadAt {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()>;
    fn size(&self) -> u64;

    /// The logical sector size, when the source really is a device that has
    /// one. `None` for an image file, whose sectors have to be worked out
    /// from what is in it.
    fn sector_size(&self) -> Option<u32> {
        None
    }

    /// Whether these bytes are really there. An image reads as zeros where
    /// it holds nothing, which must not be taken for contents.
    fn holds(&self, _offset: u64, _len: u64) -> bool {
        true
    }
}

impl ReadAt for Source {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()> {
        Source::read_at(self, offset, buf)
    }
    fn size(&self) -> u64 {
        Source::size(self)
    }
    fn sector_size(&self) -> Option<u32> {
        Source::is_device(self).then(|| Source::sector_size(self))
    }
}

/// A byte range of another source, presented as if it started at zero.
///
/// This is what lets the NTFS and ext readers run against a partition on a
/// disk without knowing anything about partitions.
pub struct Window<'a> {
    inner: &'a mut dyn ReadAt,
    start: u64,
    len: u64,
}

impl<'a> Window<'a> {
    pub fn new(inner: &'a mut dyn ReadAt, start: u64, len: u64) -> Self {
        Window { inner, start, len }
    }
}

impl ReadAt for Window<'_> {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()> {
        if offset >= self.len {
            buf.fill(0);
            return Ok(());
        }
        let avail = (self.len - offset).min(buf.len() as u64) as usize;
        self.inner.read_at(self.start + offset, &mut buf[..avail])?;
        // A read running past the end of the partition is zeros, never the
        // next partition's bytes.
        buf[avail..].fill(0);
        Ok(())
    }
    fn size(&self) -> u64 {
        self.len
    }
    fn sector_size(&self) -> Option<u32> {
        self.inner.sector_size()
    }
    fn holds(&self, offset: u64, len: u64) -> bool {
        self.inner.holds(self.start + offset, len)
    }
}

/// Which image blocks need reading.
#[derive(Debug, Clone)]
pub struct UsedMap {
    bits: Vec<u8>,
    block_count: u64,
    used_count: u64,
}

impl UsedMap {
    pub fn all_used(block_count: u64) -> Self {
        let bytes = (block_count as usize).div_ceil(8);
        let mut bits = vec![0xffu8; bytes];
        // Clear the padding bits in the final byte.
        let rem = block_count % 8;
        if rem != 0 {
            if let Some(last) = bits.last_mut() {
                *last = (1u8 << rem) - 1;
            }
        }
        UsedMap {
            bits,
            block_count,
            used_count: block_count,
        }
    }

    pub fn empty(block_count: u64) -> Self {
        UsedMap {
            bits: vec![0u8; (block_count as usize).div_ceil(8)],
            block_count,
            used_count: 0,
        }
    }

    pub fn block_count(&self) -> u64 {
        self.block_count
    }

    pub fn used_count(&self) -> u64 {
        self.used_count
    }

    pub fn is_used(&self, block: u64) -> bool {
        if block >= self.block_count {
            return false;
        }
        self.bits[(block / 8) as usize] & (1 << (block % 8)) != 0
    }

    pub fn set_used(&mut self, block: u64) {
        if block >= self.block_count {
            return;
        }
        let byte = &mut self.bits[(block / 8) as usize];
        let mask = 1u8 << (block % 8);
        if *byte & mask == 0 {
            *byte |= mask;
            self.used_count += 1;
        }
    }

    /// Mark every block overlapping the byte range `[start, start + len)`.
    pub fn set_range_used(&mut self, start: u64, len: u64, block_size: u64) {
        if len == 0 {
            return;
        }
        let first = start / block_size;
        let last = (start + len - 1) / block_size;
        for b in first..=last.min(self.block_count.saturating_sub(1)) {
            self.set_used(b);
        }
    }
}

/// Turn a cluster allocation bitmap into a block map.
///
/// `cluster_bits` has one bit per cluster, least-significant bit first,
/// exactly as both NTFS `$Bitmap` and `FSCTL_GET_VOLUME_BITMAP` present it.
pub fn from_cluster_bitmap(
    cluster_bits: &[u8],
    cluster_count: u64,
    cluster_size: u64,
    block_size: u64,
    source_size: u64,
) -> UsedMap {
    let block_count = source_size.div_ceil(block_size);
    let mut map = UsedMap::empty(block_count);

    if cluster_size >= block_size {
        // One cluster covers one or more whole blocks.
        for c in 0..cluster_count {
            if cluster_bits[(c / 8) as usize] & (1 << (c % 8)) != 0 {
                map.set_range_used(c * cluster_size, cluster_size, block_size);
            }
        }
    } else {
        // Many clusters per block: a block is needed if any of its clusters is.
        let per_block = block_size / cluster_size;
        for b in 0..block_count {
            let first = b * per_block;
            let last = ((b + 1) * per_block).min(cluster_count);
            let mut needed = false;
            let mut c = first;
            while c < last {
                // Fast path: skip eight clusters at a time on byte boundaries.
                if c % 8 == 0 && c + 8 <= last {
                    if cluster_bits[(c / 8) as usize] != 0 {
                        needed = true;
                        break;
                    }
                    c += 8;
                    continue;
                }
                if cluster_bits[(c / 8) as usize] & (1 << (c % 8)) != 0 {
                    needed = true;
                    break;
                }
                c += 1;
            }
            if needed {
                map.set_used(b);
            }
        }
    }

    // The file system's own boot area lives in cluster 0, but be explicit:
    // the first and last blocks are always read, so partition metadata and
    // any backup superblock at the tail are never lost.
    map.set_used(0);
    if block_count > 0 {
        map.set_used(block_count - 1);
    }
    map
}

/// Collects clusters that are in use into byte ranges and marks them in a
/// [`UsedMap`]. Cluster *i* (counted from the first data cluster) sits at
/// `base + i * cluster_size`, so the offset of the data area is honoured
/// exactly -- unlike [`from_cluster_bitmap`], which counts from byte 0.
///
/// Clusters should be fed in ascending order for the runs to merge; any
/// other order is still correct, just less compact.
pub(crate) struct ClusterRuns<'a> {
    map: &'a mut UsedMap,
    base: u64,
    cluster_size: u64,
    block_size: u64,
    /// First cluster index and length of the run being collected.
    open: Option<(u64, u64)>,
}

impl<'a> ClusterRuns<'a> {
    pub(crate) fn new(map: &'a mut UsedMap, base: u64, cluster_size: u64, block_size: u64) -> Self {
        ClusterRuns {
            map,
            base,
            cluster_size,
            block_size,
            open: None,
        }
    }

    pub(crate) fn mark(&mut self, index: u64) {
        self.mark_run(index, 1);
    }

    pub(crate) fn mark_run(&mut self, index: u64, count: u64) {
        match &mut self.open {
            Some((start, len)) if *start + *len == index => *len += count,
            _ => {
                self.flush();
                self.open = Some((index, count));
            }
        }
    }

    fn flush(&mut self) {
        if let Some((start, len)) = self.open.take() {
            self.map.set_range_used(
                self.base + start * self.cluster_size,
                len * self.cluster_size,
                self.block_size,
            );
        }
    }

    pub(crate) fn finish(mut self) {
        self.flush();
    }
}

/// What file system, if any, is on this source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsKind {
    Ntfs,
    Fat,
    ExFat,
    Ext,
    /// A RAID member, LVM physical volume or LUKS volume: it may carry a file
    /// system's signature without being one, and is always read in full.
    Container(container::Container),
    /// Linux swap: only the header page is worth keeping, unless it holds a
    /// hibernation image.
    Swap,
    /// Recognised by its signature but not (yet) understood: read in full.
    /// Each of these is replaced by a real reader once it has been checked
    /// against the file system's own tools.
    Xfs,
    Btrfs,
    F2fs,
    ReiserFs,
    Unknown,
}

impl FsKind {
    pub fn name(self) -> &'static str {
        match self {
            FsKind::Ntfs => "NTFS",
            FsKind::Fat => "FAT",
            FsKind::ExFat => "exFAT",
            FsKind::Ext => "ext2/3/4",
            FsKind::Container(c) => c.name(),
            FsKind::Swap => "Linux swap",
            FsKind::Xfs => "XFS",
            FsKind::Btrfs => "Btrfs",
            FsKind::F2fs => "F2FS",
            FsKind::ReiserFs => "ReiserFS",
            FsKind::Unknown => "unknown",
        }
    }
}

/// The file-system name a FAT formatter writes into its boot sector.
fn fat_label(boot: &[u8]) -> bool {
    boot.len() >= 0x57 && (&boot[0x36..0x39] == b"FAT" || &boot[0x52..0x57] == b"FAT32")
}

/// Does this sector belong to a file system rather than to a partition
/// table? Both end in `0x55 0xAA`, so the signature alone proves nothing, and
/// parsing a boot sector as an MBR invents partitions out of boot code --
/// after which only those get backed up and the real data is never read.
pub(crate) fn is_volume_boot_sector(boot: &[u8]) -> bool {
    boot.len() >= 512
        && (&boot[3..11] == b"NTFS    "
            || &boot[3..11] == b"EXFAT   "
            || container::is_bitlocker(boot)
            || &boot[3..7] == b"ReFS"
            || fat_label(boot)
            || fat::looks_like_fat(boot))
}

/// Sniff the file system from the first few kilobytes.
pub fn detect(src: &mut dyn ReadAt) -> Result<FsKind> {
    // Containers first: they can start with, or end behind, a file system's
    // signature, and mapping them by that loses the metadata of the container.
    if let Some(c) = container::detect(src)? {
        return Ok(FsKind::Container(c));
    }

    let mut boot = vec![0u8; 2048];
    src.read_at(0, &mut boot)?;

    if &boot[3..11] == b"NTFS    " {
        return Ok(FsKind::Ntfs);
    }
    if &boot[3..11] == b"EXFAT   " {
        return Ok(FsKind::ExFat);
    }
    // The label string a formatter writes is informational and sometimes
    // missing or wrong; a parameter block that adds up is the better proof.
    if fat_label(&boot) || fat::looks_like_fat(&boot) {
        return Ok(FsKind::Fat);
    }
    // ext superblock lives at byte 1024; magic 0xEF53 at offset 56 within it.
    if boot[1024 + 56] == 0x53 && boot[1024 + 57] == 0xEF {
        return Ok(FsKind::Ext);
    }
    if let Some(k) = detect_linux(src, &boot)? {
        return Ok(k);
    }
    Ok(FsKind::Unknown)
}

/// How many bytes a file system says it occupies, counted from the start of
/// its volume. `None` for what does not say, or says something that does not
/// fit in the volume.
///
/// This is the smallest a volume holding it may become. The clusters in use
/// are no measure for that: a file system cut off behind its last file does not
/// mount.
pub fn declared_size(src: &mut dyn ReadAt, kind: FsKind) -> Result<Option<u64>> {
    let le16 = |b: &[u8], at: usize| u16::from_le_bytes(b[at..at + 2].try_into().unwrap()) as u64;
    let le32 = |b: &[u8], at: usize| u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) as u64;
    let le64 = |b: &[u8], at: usize| u64::from_le_bytes(b[at..at + 8].try_into().unwrap());
    let size = match kind {
        FsKind::Ntfs => peek(src, 0, 512)?.and_then(|b| {
            // The backup boot sector sits behind the sectors the volume counts.
            le64(&b, 0x28).checked_add(1)?.checked_mul(le16(&b, 0x0B))
        }),
        FsKind::Fat => peek(src, 0, 512)?.and_then(|b| {
            let sectors = match le16(&b, 0x13) {
                0 => le32(&b, 0x20),
                n => n,
            };
            sectors.checked_mul(le16(&b, 0x0B))
        }),
        FsKind::ExFat => peek(src, 0, 512)?.and_then(|b| {
            let shift = b[0x6C] as u32;
            (9..=12)
                .contains(&shift)
                .then(|| le64(&b, 0x48).checked_mul(1 << shift))?
        }),
        FsKind::Ext => peek(src, 1024, 1024)?.and_then(|sb| {
            let shift = le32(&sb, 0x18);
            let mut blocks = le32(&sb, 0x04);
            // INCOMPAT_64BIT: the high half of the block count is in use.
            if le32(&sb, 0x60) & 0x80 != 0 {
                blocks |= le32(&sb, 0x150) << 32;
            }
            (shift <= 6).then(|| blocks.checked_mul(1024 << shift))?
        }),
        FsKind::Xfs => peek(src, 0, 512)?.and_then(|b| {
            let block = u32::from_be_bytes(b[4..8].try_into().unwrap()) as u64;
            u64::from_be_bytes(b[8..16].try_into().unwrap()).checked_mul(block)
        }),
        // `dev_item.total_bytes` of the superblock at 64 KiB.
        FsKind::Btrfs => peek(src, 0x1_0000 + 0xD1, 8)?.map(|b| le64(&b, 0)),
        _ => None,
    };
    Ok(size.filter(|&n| n > 0 && n <= src.size()))
}

/// `n` bytes at `offset`, or `None` when the source ends before.
fn peek(src: &mut dyn ReadAt, offset: u64, n: usize) -> Result<Option<Vec<u8>>> {
    match offset.checked_add(n as u64) {
        Some(end) if end <= src.size() => {
            let mut b = vec![0u8; n];
            src.read_at(offset, &mut b)?;
            Ok(Some(b))
        }
        _ => Ok(None),
    }
}

/// The Linux file systems other than ext, and swap.
fn detect_linux(src: &mut dyn ReadAt, boot: &[u8]) -> Result<Option<FsKind>> {
    if &boot[0..4] == b"XFSB" {
        return Ok(Some(FsKind::Xfs));
    }
    // F2FS: magic 0xF2F52010 at 0x400 of the first superblock copy.
    if boot[1024..1028] == [0x10, 0x20, 0xF5, 0xF2] {
        return Ok(Some(FsKind::F2fs));
    }
    // Btrfs: "_BHRfS_M" at 0x10040. ReiserFS: its magic at 0x10034.
    if let Some(b) = peek(src, 0x10034, 0x40 + 8 - 0x34)? {
        if &b[0x40 - 0x34..] == b"_BHRfS_M" {
            return Ok(Some(FsKind::Btrfs));
        }
        let m = &b[..10];
        if m.starts_with(b"ReIsEr2Fs") || m.starts_with(b"ReIsErFs") || m.starts_with(b"ReIsEr3Fs")
        {
            return Ok(Some(FsKind::ReiserFs));
        }
    }
    if swap::detect(src)?.is_some() {
        return Ok(Some(FsKind::Swap));
    }
    Ok(None)
}

/// Best available used-block map for `src`.
///
/// Returns `None` when the file system is not understood, in which case
/// the caller reads everything and relies on zero-block elimination.
pub fn used_map(src: &mut Source, block_size: u64) -> Result<Option<(UsedMap, String)>> {
    // A whole disk first: it carries a partition table rather than a file
    // system, and each partition's own file system is what knows which
    // clusters matter. Without this a 223 GiB disk holding 2 GiB of files
    // would still have to be read from end to end.
    if let Some(m) = whole_disk_map(src, block_size)? {
        return Ok(Some(m));
    }

    let kind = detect(src)?;

    // On Windows a mounted NTFS volume answers authoritatively. Only NTFS:
    // the ioctl reports a cluster *count*, and turning that into a cluster
    // *size* needs the file system's own geometry. On FAT and exFAT the
    // cluster count covers the data region only, not the reserved sectors
    // and FATs, so dividing the volume size by it is wrong — and wrong here
    // means skipping clusters that hold data.
    #[cfg(windows)]
    if src.is_device() && kind == FsKind::Ntfs {
        if let Some(m) = windows_volume_map(src, block_size)? {
            return Ok(Some((m, kind.name().to_string())));
        }
    }

    let parsed = parse_fs(kind, src, block_size)?;
    Ok(parsed.map(|m| (m, kind.name().to_string())))
}

/// Ask the file system itself which blocks are in use. `None` when it is
/// not understood, or when what it says cannot be trusted; the caller then
/// reads everything.
fn parse_fs(kind: FsKind, src: &mut dyn ReadAt, block_size: u64) -> Result<Option<UsedMap>> {
    match kind {
        FsKind::Ntfs => ntfs::used_map(src, block_size),
        FsKind::Ext => ext::used_map(src, block_size),
        FsKind::Fat => fat::used_map(src, block_size),
        FsKind::Swap => swap::used_map(src, block_size),
        FsKind::Xfs => xfs::used_map(src, block_size),
        FsKind::Btrfs => btrfs::used_map(src, block_size),
        FsKind::Container(_) | FsKind::F2fs | FsKind::ReiserFs => Ok(None),
        FsKind::ExFat => exfat::used_map(src, block_size),
        FsKind::Unknown => Ok(None),
    }
}

/// How to describe this source when no used-block map could be built.
pub fn describe(src: &mut dyn ReadAt) -> Result<String> {
    if let Some(t) = parttable::read(src)? {
        return Ok(format!(
            "{}, {} partition(s)",
            t.label(),
            t.partitions.len()
        ));
    }
    Ok(detect(src)?.name().to_string())
}

/// Used-block map for a partitioned disk.
///
/// Three kinds of region end up marked:
///
/// * the table itself and whatever sits before the first partition, plus
///   the backup table in the disk's last sectors;
/// * for each partition whose file system can be read, exactly the blocks
///   that file system says are in use;
/// * for each partition whose file system cannot be read, the whole
///   partition — being slow is acceptable, losing data is not.
///
/// Space belonging to no partition is left out, which is where the saving
/// comes from on a mostly empty disk.
pub fn whole_disk_map(src: &mut dyn ReadAt, block_size: u64) -> Result<Option<(UsedMap, String)>> {
    whole_disk_map_without(src, block_size, &Ranges::default())
}

/// The NTFS volumes on `src`, a volume or a disk, whose log holds changes
/// that are not in the file system yet: where they are, and how long.
pub fn unreplayed_ntfs(src: &mut dyn ReadAt) -> Result<Vec<(u64, u64)>> {
    let places = match parttable::read(src)? {
        None => vec![(0, src.size())],
        Some(t) => t.partitions.iter().map(|p| (p.start, p.len)).collect(),
    };
    let mut out = Vec::new();
    for (start, len) in places {
        let mut w = Window::new(src, start, len);
        if ntfs::needs_replay(&mut w).unwrap_or(false) {
            out.push((start, len));
        }
    }
    Ok(out)
}

/// [`whole_disk_map`], leaving out the partitions that lie in `omitted`.
pub fn whole_disk_map_without(
    src: &mut dyn ReadAt,
    block_size: u64,
    omitted: &Ranges,
) -> Result<Option<(UsedMap, String)>> {
    let Some(table) = parttable::read(src)? else {
        return Ok(None);
    };
    let disk_size = src.size();
    let block_count = disk_size.div_ceil(block_size);
    let mut map = UsedMap::empty(block_count);

    for m in &table.metadata {
        map.set_range_used(m.start, m.len, block_size);
    }

    let mut names: Vec<String> = Vec::new();
    for p in &table.partitions {
        if omitted.covers(p.start, p.len) {
            names.push("left out".to_string());
            continue;
        }
        // Two kinds of partition are never trusted to describe themselves,
        // and are read whole.
        //
        // A dynamic disk (LDM) holds several volumes and a database behind
        // one partition; the boot sector at its start belongs to the first
        // volume only, and mapping by that would drop the rest.
        //
        // An extended partition whose chain of logical partitions could not
        // be followed stands for whatever is inside it.
        let by_type = p.container_by_type().map(|n| format!("{n} (read in full)"));
        let whole = if p.is_ldm() {
            Some("LDM dynamic disk (read in full)".to_string())
        } else if by_type.is_some() {
            by_type
        } else if p.type_id == parttable::TypeId::BrokenContainer {
            Some("extended partition (read in full)".to_string())
        } else {
            None
        };
        if let Some(label) = whole {
            map.set_range_used(p.start, p.len, block_size);
            names.push(label);
            continue;
        }
        let mut w = Window::new(src, p.start, p.len);
        let kind = detect(&mut w)?;
        let part = parse_fs(kind, &mut w, block_size)?;
        match part {
            Some(pm) => {
                // The partition's map is relative to the partition. Shifting
                // it by the partition's start may straddle block boundaries
                // when the start is not block-aligned; set_range_used then
                // marks both blocks, which reads a little more rather than
                // too little.
                for b in 0..pm.block_count() {
                    if pm.is_used(b) {
                        map.set_range_used(p.start + b * block_size, block_size, block_size);
                    }
                }
                names.push(kind.name().to_string());
            }
            None => {
                map.set_range_used(p.start, p.len, block_size);
                // Say so when a file system was recognised but could not be
                // mapped: the partition is then read in full, and a report
                // that merely names it would look like a mapped one.
                names.push(if kind == FsKind::Unknown {
                    kind.name().to_string()
                } else {
                    format!("{} (read in full)", kind.name())
                });
            }
        }
    }

    // The first and last blocks of the disk always travel with it.
    map.set_used(0);
    if block_count > 0 {
        map.set_used(block_count - 1);
    }

    let desc = if names.is_empty() {
        format!("{}, no partitions", table.label())
    } else {
        format!(
            "{}, {} partition(s): {}",
            table.label(),
            names.len(),
            names.join(", ")
        )
    };
    Ok(Some((map, desc)))
}

/// NTFS only. The cluster size comes from the boot sector, never from
/// dividing the volume size by the cluster count.
#[cfg(windows)]
fn windows_volume_map(src: &mut Source, block_size: u64) -> Result<Option<UsedMap>> {
    let Ok(geo) = ntfs::read_geometry(src) else {
        return Ok(None);
    };
    let Ok((bits, clusters)) = crate::platform::volume_bitmap(src.file()) else {
        return Ok(None);
    };
    if clusters == 0 {
        return Ok(None);
    }
    // Sanity check against the boot sector: if the driver reports a wildly
    // different cluster count, fall through to parsing $Bitmap ourselves
    // rather than build a map we cannot justify.
    if clusters > geo.total_clusters.saturating_add(1) {
        return Ok(None);
    }
    let mut map = from_cluster_bitmap(&bits, clusters, geo.cluster_size, block_size, src.size());
    // What the driver did not speak of, and the backup boot sector.
    let known = clusters * geo.cluster_size;
    map.set_range_used(known, src.size().saturating_sub(known), block_size);
    Ok(Some(map))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_used_counts_exactly() {
        let m = UsedMap::all_used(10);
        assert_eq!(m.used_count(), 10);
        for i in 0..10 {
            assert!(m.is_used(i));
        }
        assert!(!m.is_used(10));
    }

    #[test]
    fn set_used_is_idempotent() {
        let mut m = UsedMap::empty(100);
        m.set_used(5);
        m.set_used(5);
        assert_eq!(m.used_count(), 1);
    }

    #[test]
    fn many_clusters_per_block() {
        // 4 KiB clusters, 64 KiB blocks -> 16 clusters per block.
        let cluster_size = 4096u64;
        let block_size = 65536u64;
        let clusters = 64u64;
        let mut bits = vec![0u8; 8];
        // Mark cluster 20, which falls in block 1.
        bits[20 / 8] |= 1 << (20 % 8);
        let m = from_cluster_bitmap(
            &bits,
            clusters,
            cluster_size,
            block_size,
            clusters * cluster_size,
        );
        assert!(m.is_used(1));
        assert!(m.is_used(0)); // always forced
        assert!(!m.is_used(2));
    }

    #[test]
    fn one_cluster_spans_blocks() {
        // 128 KiB clusters, 64 KiB blocks -> one cluster covers two blocks.
        let m = from_cluster_bitmap(&[0b0000_0010], 8, 131072, 65536, 8 * 131072);
        assert!(m.is_used(2));
        assert!(m.is_used(3));
        assert!(!m.is_used(4));
    }
}

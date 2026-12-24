//! Putting the disk of an image onto a disk of another size: where each
//! partition goes, and the partition table that says so.
//!
//! No file system is ever changed in size. A partition may be cut down to what
//! its file system declares, or be made larger than it; on a GPT disk it may
//! also be moved, because what refers to a GPT partition does so by GUID. MBR
//! partitions keep their start: boot configurations and drive letters refer to
//! them by their offset.

use crate::error::{Error, Result};
use crate::fsmap::parttable::{self, Partition, PartitionTable, Style, TypeId};
use crate::fsmap::{self, FsKind, ReadAt, Window};
use crate::partitions::look_into;

const MIB: u64 = 1 << 20;
const TYPE_EXTENDED: [u8; 3] = [0x05, 0x0F, 0x85];
const TYPE_GPT_PROTECTIVE: u8 = 0xEE;

/// A write to the target disk, at a byte offset.
pub(crate) type Write = (u64, Vec<u8>);

/// One entry of the partition table: where it is and where it is to go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Unit {
    /// GPT entry or MBR slot, counting from 1.
    pub number: u32,
    pub start: u64,
    pub len: u64,
    /// The least it may be cut to; `len` when it cannot be cut at all.
    pub need: u64,
    /// The MBR entry that holds the logical partitions.
    pub extended: bool,
    pub new_start: u64,
    pub new_len: u64,
}

impl Unit {
    fn new(number: u32, start: u64, len: u64, need: u64, extended: bool) -> Self {
        Unit {
            number,
            start,
            len,
            need,
            extended,
            new_start: start,
            new_len: len,
        }
    }
}

fn le16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(b[at..at + 2].try_into().unwrap())
}
fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}
fn le64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}
fn put32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}
fn put64(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

fn read(disk: &mut dyn ReadAt, at: u64, len: u64) -> Result<Vec<u8>> {
    let mut b = vec![0u8; len as usize];
    disk.read_at(at, &mut b)?;
    Ok(b)
}

/// What a partition must keep: its file system, in whole sectors.
fn need_of(disk: &mut dyn ReadAt, p: &Partition, ss: u64) -> Result<u64> {
    let (_, declared) = look_into(disk, p)?;
    Ok(declared.map_or(p.len, |n| n.div_ceil(ss).saturating_mul(ss).min(p.len)))
}

/// The entries of the table on `disk`, in the order they lie.
pub(crate) fn units(disk: &mut dyn ReadAt, table: &PartitionTable) -> Result<Vec<Unit>> {
    let ss = table.sector_size;
    let mut units = Vec::new();
    match table.style {
        Style::Gpt => {
            for p in &table.partitions {
                // What only a hybrid MBR describes has no GPT entry.
                if !matches!(p.type_id, TypeId::Gpt(_)) {
                    continue;
                }
                let need = need_of(disk, p, ss)?;
                units.push(Unit::new(p.number, p.start, p.len, need, false));
            }
        }
        Style::Mbr => {
            let mbr = read(disk, 0, 512)?;
            for slot in 0..4u32 {
                let e = &mbr[446 + slot as usize * 16..][..16];
                let (ty, lba, count) = (e[4], le32(e, 8) as u64, le32(e, 12) as u64);
                if ty == 0 || count == 0 {
                    continue;
                }
                let (start, len) = (lba * ss, count * ss);
                let extended = TYPE_EXTENDED.contains(&ty);
                let need = if extended {
                    // Up to the last thing inside it.
                    let inside = |at: u64| at >= start && at < start + len;
                    let logicals = table
                        .partitions
                        .iter()
                        .filter(|p| p.logical && inside(p.start))
                        .map(|p| p.start + p.len);
                    let records = table.ebrs.iter().filter(|&&e| inside(e)).map(|&e| e + ss);
                    logicals.chain(records).max().unwrap_or(start + ss) - start
                } else {
                    let mut p = Partition::new(start, len);
                    p.type_id = TypeId::Mbr(ty);
                    need_of(disk, &p, ss)?
                };
                units.push(Unit::new(slot + 1, start, len, need, extended));
            }
        }
    }
    units.sort_by_key(|u| u.start);
    Ok(units)
}

/// Where the room for partitions ends on a disk of `disk_size` bytes. On GPT
/// the backup table comes behind it.
pub(crate) fn usable_end(
    disk: &mut dyn ReadAt,
    table: &PartitionTable,
    disk_size: u64,
) -> Result<u64> {
    let ss = table.sector_size;
    let sectors = disk_size / ss;
    Ok(match table.style {
        Style::Gpt => {
            let size = disk.size();
            let raw = parttable::read_raw_gpt(disk, size, ss)?
                .ok_or_else(|| Error::other("the GPT of the image cannot be read"))?;
            let table_sectors = (raw.entries.len() as u64).div_ceil(ss);
            sectors.saturating_sub(1 + table_sectors) * ss
        }
        // An MBR counts sectors in 32 bits.
        Style::Mbr => sectors.min(1 << 32) * ss,
    })
}

fn alignment(start: u64, ss: u64) -> u64 {
    if start % MIB == 0 {
        MIB
    } else {
        ss
    }
}

/// Make every partition end before `end`, changing as little as possible:
/// first by cutting those that reach past it down to their file system, then,
/// if `movable`, by moving them towards the front.
pub(crate) fn fit(units: &mut [Unit], end: u64, ss: u64, movable: bool) -> Result<()> {
    // Moving a partition at its full length may squeeze out one in front of it
    // that moving it cut down would have left room for.
    arrange(units, end, ss, movable, false).or_else(|_| arrange(units, end, ss, movable, true))
}

fn arrange(units: &mut [Unit], end: u64, ss: u64, movable: bool, cut: bool) -> Result<()> {
    let mut planned = units.to_vec();
    let mut limit = end;
    for i in (0..planned.len()).rev() {
        let u = &mut planned[i];
        let too_small = || {
            Error::other(format!(
                "the partitions do not fit on the target: partition {} needs {} bytes, \
                 which there is no room for. File systems are not made smaller by \
                 dsnap{}; shrink the volume and back it up again, or use a larger disk",
                u.number,
                u.need,
                if movable {
                    ""
                } else {
                    ", and MBR partitions are not moved"
                }
            ))
        };
        let (start, len) = if u.start + u.len <= limit {
            (u.start, u.len)
        } else if u.start + u.need <= limit {
            (u.start, (limit - u.start) / ss * ss)
        } else if movable && i > 0 {
            let len = if cut { u.need } else { u.len };
            let align = alignment(u.start, ss);
            let start = limit.checked_sub(len).ok_or_else(too_small)? / align * align;
            (start, len)
        } else {
            return Err(too_small());
        };
        u.new_start = start;
        u.new_len = len;
        limit = start;
    }
    units.copy_from_slice(&planned);
    Ok(())
}

/// Give partition `number` all the room behind it. Partitions that lie behind
/// it are moved to the end of the disk, which only a movable table allows.
/// Returns whether it got any larger. Call after [`fit`].
pub(crate) fn grow(
    units: &mut [Unit],
    number: u32,
    end: u64,
    ss: u64,
    movable: bool,
) -> Result<bool> {
    units.sort_by_key(|u| u.new_start);
    let k = units
        .iter()
        .position(|u| u.number == number)
        .ok_or_else(|| {
            Error::other(format!(
                "partition {number} cannot be grown: the table has no such primary partition \
             (logical partitions are not grown)"
            ))
        })?;
    if units[k].extended {
        return Err(Error::other(format!(
            "partition {number} is the extended partition and is not grown"
        )));
    }
    if !movable && k + 1 != units.len() {
        return Err(Error::other(format!(
            "partition {number} cannot be grown: on an MBR disk only the last partition \
             can, because the others are not moved"
        )));
    }
    let mut limit = end;
    for u in units[k + 1..].iter_mut().rev() {
        let align = alignment(u.start, ss);
        let start = limit.saturating_sub(u.new_len) / align * align;
        u.new_start = u.new_start.max(start);
        limit = u.new_start;
    }
    let u = &mut units[k];
    let mut len = limit.saturating_sub(u.new_start) / ss * ss;
    if !movable {
        len = len.min(u32::MAX as u64 * ss);
    }
    let grown = len > u.new_len;
    u.new_len = u.new_len.max(len);
    Ok(grown)
}

/// The writes that put the table of `disk` onto a disk of `disk_size` bytes,
/// with the partitions where `units` has them. With `ebrs`, the extended boot
/// records are written too; a restore that copies the whole extended partition
/// does not need that.
pub(crate) fn table_writes(
    disk: &mut dyn ReadAt,
    table: &PartitionTable,
    units: &[Unit],
    disk_size: u64,
    ebrs: bool,
) -> Result<Vec<Write>> {
    match table.style {
        Style::Gpt => gpt_writes(disk, table, units, disk_size),
        Style::Mbr => mbr_writes(disk, table, units, ebrs),
    }
}

fn gpt_writes(
    disk: &mut dyn ReadAt,
    table: &PartitionTable,
    units: &[Unit],
    disk_size: u64,
) -> Result<Vec<Write>> {
    let ss = table.sector_size;
    let source_size = disk.size();
    let raw = parttable::read_raw_gpt(disk, source_size, ss)?
        .ok_or_else(|| Error::other("the GPT of the image cannot be read"))?;
    let entry_size = le32(&raw.head, 84) as usize;

    let mut entries = raw.entries.clone();
    for u in units {
        let at = (u.number - 1) as usize * entry_size;
        let e = &mut entries[at..at + entry_size];
        put64(e, 32, u.new_start / ss);
        put64(e, 40, (u.new_start + u.new_len) / ss - 1);
    }
    let entries_crc = crc32fast::hash(&entries);

    let table_sectors = (entries.len() as u64).div_ceil(ss);
    let last = disk_size / ss - 1;
    let first_usable = le64(&raw.head, 40);
    if 2 + table_sectors > first_usable || last < first_usable + table_sectors + 1 {
        return Err(Error::other(
            "the GPT of the image leaves no room for its own copies on this target",
        ));
    }
    let backup_entries = last - table_sectors;

    let header_size = le32(&raw.head, 12) as usize;
    let header = |my: u64, other: u64, entries_lba: u64| {
        let mut h = vec![0u8; ss as usize];
        h[..header_size].copy_from_slice(&raw.head[..header_size]);
        put64(&mut h, 24, my);
        put64(&mut h, 32, other);
        put64(&mut h, 48, backup_entries - 1);
        put64(&mut h, 72, entries_lba);
        put32(&mut h, 88, entries_crc);
        put32(&mut h, 16, 0);
        let crc = crc32fast::hash(&h[..header_size]);
        put32(&mut h, 16, crc);
        h
    };

    let mut mbr = read(disk, 0, ss)?;
    if !table.hybrid && disk_size != source_size {
        for slot in 0..4 {
            let at = 446 + slot * 16;
            if mbr[at + 4] == TYPE_GPT_PROTECTIVE {
                put32(&mut mbr, at + 12, last.min(u32::MAX as u64) as u32);
            }
        }
    }

    let primary = header(1, last, 2);
    let backup = header(last, 1, backup_entries);
    entries.resize((table_sectors * ss) as usize, 0);
    Ok(vec![
        (0, mbr),
        (ss, primary),
        (2 * ss, entries.clone()),
        (backup_entries * ss, entries),
        (last * ss, backup),
    ])
}

/// Cylinder, head and sector of `lba` the way an MBR entry holds them, with
/// the 255 heads and 63 sectors everybody assumes.
fn chs(lba: u64) -> [u8; 3] {
    let cylinder = lba / (255 * 63);
    if cylinder > 1023 {
        return [0xFE, 0xFF, 0xFF];
    }
    let head = (lba / 63) % 255;
    let sector = lba % 63 + 1;
    [
        head as u8,
        sector as u8 | ((cylinder >> 2) & 0xC0) as u8,
        cylinder as u8,
    ]
}

fn mbr_writes(
    disk: &mut dyn ReadAt,
    table: &PartitionTable,
    units: &[Unit],
    ebrs: bool,
) -> Result<Vec<Write>> {
    let ss = table.sector_size;
    let mut mbr = read(disk, 0, ss)?;
    for u in units {
        // MBR partitions are never moved, so only lengths can differ.
        if u.new_len == u.len {
            continue;
        }
        let at = 446 + (u.number - 1) as usize * 16;
        let sectors = u.new_len / ss;
        put32(&mut mbr, at + 12, sectors as u32);
        let end = chs(u.new_start / ss + sectors - 1);
        mbr[at + 5..at + 8].copy_from_slice(&end);
    }
    let mut writes = vec![(0, mbr)];
    if ebrs {
        for &at in &table.ebrs {
            writes.push((at, read(disk, at, ss)?));
        }
    }
    Ok(writes)
}

/// NTFS and FAT boot sectors record where on the disk their volume starts,
/// which booting from them relies on. The writes that correct this, the backup
/// copies included, for a partition that moved.
pub(crate) fn boot_sector_writes(disk: &mut dyn ReadAt, u: &Unit) -> Result<Vec<Write>> {
    if u.new_start == u.start {
        return Ok(Vec::new());
    }
    let mut w = Window::new(disk, u.start, u.len);
    let kind = fsmap::detect(&mut w)?;
    if !matches!(kind, FsKind::Ntfs | FsKind::Fat) {
        return Ok(Vec::new());
    }
    let boot = read(&mut w, 0, 512)?;
    let bps = le16(&boot, 0x0B) as u64;
    let hidden = le32(&boot, 0x1C) as u64;
    // Only a value that was right is made right again.
    if !matches!(bps, 512 | 1024 | 2048 | 4096) || hidden == 0 || hidden * bps != u.start {
        return Ok(Vec::new());
    }
    let Ok(new_hidden) = u32::try_from(u.new_start / bps) else {
        return Ok(Vec::new());
    };

    let mut copies = vec![0u64];
    match kind {
        FsKind::Ntfs => copies.extend(le64(&boot, 0x28).checked_mul(bps)),
        // Only FAT32 keeps a copy, where the field says.
        _ if le16(&boot, 0x16) == 0 => {
            let at = le16(&boot, 0x32) as u64;
            if at != 0 && at != 0xFFFF {
                copies.push(at * bps);
            }
        }
        _ => {}
    }

    let mut writes = Vec::new();
    for at in copies {
        if at + bps > u.new_len {
            continue;
        }
        let mut sector = read(&mut w, at, bps)?;
        if le32(&sector, 0x1C) as u64 == hidden && sector[..11] == boot[..11] {
            put32(&mut sector, 0x1C, new_hidden);
            writes.push((u.new_start + at, sector));
        }
    }
    Ok(writes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(number: u32, start_mib: u64, len_mib: u64, need_mib: u64) -> Unit {
        Unit::new(
            number,
            start_mib * MIB,
            len_mib * MIB,
            need_mib * MIB,
            false,
        )
    }

    fn places(units: &[Unit]) -> Vec<(u32, u64, u64)> {
        units
            .iter()
            .map(|u| (u.number, u.new_start / MIB, u.new_len / MIB))
            .collect()
    }

    /// A system volume shrunk before the backup, with the recovery partition
    /// left at the end of the disk.
    fn windows_disk() -> Vec<Unit> {
        vec![
            unit(1, 1, 100, 100),
            unit(2, 101, 16, 16),
            unit(3, 117, 2000, 2000),
            unit(4, 9000, 500, 500),
        ]
    }

    #[test]
    fn what_fits_is_left_alone() {
        let mut u = windows_disk();
        fit(&mut u, 9500 * MIB, 512, true).unwrap();
        assert_eq!(u, windows_disk());
    }

    #[test]
    fn a_partition_behind_the_end_is_moved_to_the_front() {
        let mut u = windows_disk();
        fit(&mut u, 4000 * MIB, 512, true).unwrap();
        assert_eq!(
            places(&u),
            [(1, 1, 100), (2, 101, 16), (3, 117, 2000), (4, 3500, 500)]
        );
    }

    #[test]
    fn without_moving_that_does_not_fit_and_nothing_is_changed() {
        let mut u = windows_disk();
        let err = fit(&mut u, 4000 * MIB, 512, false).unwrap_err();
        assert!(err.to_string().contains("partition 4"), "{err}");
        assert_eq!(u, windows_disk());
    }

    #[test]
    fn a_partition_is_cut_down_to_its_file_system_but_not_further() {
        let mut u = vec![unit(1, 1, 100, 100), unit(2, 101, 900, 300)];
        fit(&mut u, 500 * MIB, 512, false).unwrap();
        assert_eq!(places(&u), [(1, 1, 100), (2, 101, 399)]);

        let mut u = vec![unit(1, 1, 100, 100), unit(2, 101, 900, 300)];
        assert!(fit(&mut u, 400 * MIB, 512, false).is_err());
    }

    /// Kept at full length, the last partition would squeeze out the one in
    /// front of it.
    #[test]
    fn a_moved_partition_is_cut_down_when_that_is_what_makes_it_fit() {
        let mut u = vec![unit(1, 1, 100, 100), unit(2, 101, 900, 100)];
        u.push(unit(3, 2000, 800, 200));
        fit(&mut u, 401 * MIB, 512, true).unwrap();
        assert_eq!(places(&u), [(1, 1, 100), (2, 101, 100), (3, 201, 200)]);
    }

    #[test]
    fn the_first_partition_is_never_moved() {
        let mut u = vec![unit(1, 500, 100, 100)];
        assert!(fit(&mut u, 400 * MIB, 512, true).is_err());
    }

    #[test]
    fn growing_moves_what_lies_behind_to_the_end() {
        let mut u = windows_disk();
        assert!(grow(&mut u, 3, 20000 * MIB, 512, true).unwrap());
        assert_eq!(
            places(&u),
            [(1, 1, 100), (2, 101, 16), (3, 117, 19383), (4, 19500, 500)]
        );
    }

    #[test]
    fn growing_without_moving_is_for_the_last_partition_only() {
        let mut u = windows_disk();
        assert!(grow(&mut u, 3, 20000 * MIB, 512, false).is_err());
        assert!(grow(&mut u, 4, 20000 * MIB, 512, false).unwrap());
        assert_eq!(places(&u)[3], (4, 9000, 11000));
        assert!(grow(&mut u, 7, 20000 * MIB, 512, false).is_err());
        // No room, nothing happens.
        assert!(!grow(&mut u, 4, 20000 * MIB, 512, false).unwrap());
    }

    #[test]
    fn chs_values() {
        assert_eq!(chs(0), [0, 1, 0]);
        assert_eq!(chs(2048), [32, 33, 0]);
        assert_eq!(chs(1024 * 255 * 63), [0xFE, 0xFF, 0xFF]);
    }
}

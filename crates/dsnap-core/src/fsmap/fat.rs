//! Reading the FAT12/FAT16/FAT32 allocation table.
//!
//! Unlike NTFS and ext, the clusters of a FAT volume do not start at byte 0:
//! the boot sector, the reserved sectors, the FAT copies and (FAT12/16 only)
//! the fixed root directory come first, and cluster 2 -- the first one -- sits
//! right behind them. Numbering clusters from byte 0, as
//! [`super::from_cluster_bitmap`] does, would shift every block by that
//! offset and skip clusters that hold data. So this reader places each
//! cluster by its true byte offset and always keeps everything before the
//! data area.
//!
//! A cluster is in use when its FAT entry is non-zero. Bad-cluster markers
//! are treated as free: they hold no file data, and reading known-bad
//! sectors on real hardware can stall or fail.
//!
//! Anything implausible makes the reader answer `None`, and the caller then
//! reads the whole volume. Being slow is acceptable, losing data is not.

use super::{ClusterRuns, ReadAt, UsedMap};
use crate::error::Result;

fn u16le(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(b[at..at + 2].try_into().unwrap())
}
fn u32le(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

/// How much of the FAT is read at once. A multiple of 12, so that neither a
/// 16-bit nor a 32-bit entry straddles two reads.
const CHUNK: u64 = 12 * 1024 * 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FatType {
    Fat12,
    Fat16,
    Fat32,
}

impl FatType {
    pub fn name(self) -> &'static str {
        match self {
            FatType::Fat12 => "FAT12",
            FatType::Fat16 => "FAT16",
            FatType::Fat32 => "FAT32",
        }
    }
}

/// Geometry from the BIOS parameter block.
#[derive(Debug, Clone, Copy)]
pub struct FatGeometry {
    pub fat_type: FatType,
    pub bytes_per_sector: u64,
    pub cluster_size: u64,
    pub total_sectors: u64,
    /// Number of data clusters; cluster numbers run `2..cluster_count + 2`.
    pub cluster_count: u64,
    /// Byte offset of cluster 2.
    pub data_start: u64,
    /// Byte offset of the FAT that is in effect.
    pub fat_start: u64,
    /// Media descriptor; the first byte of the FAT repeats it.
    pub media: u8,
}

/// Parse and sanity-check a boot sector. `None` means "not a FAT volume I
/// can trust", which is also what keeps a stray `0xAA55` from being taken
/// for one.
///
/// The type comes from the cluster count, never from the label string the
/// formatter put at offset 0x36 or 0x52 -- that string is informational and
/// often wrong.
pub fn parse_bpb(boot: &[u8]) -> Option<FatGeometry> {
    if boot.len() < 512 || u16le(boot, 510) != 0xAA55 {
        return None;
    }
    // Every FAT boot sector starts with a jump over the parameter block.
    if boot[0] != 0xEB && boot[0] != 0xE9 {
        return None;
    }
    let bps = u16le(boot, 11) as u64;
    if !(512..=4096).contains(&bps) || !bps.is_power_of_two() {
        return None;
    }
    let spc = boot[13] as u64;
    if spc == 0 || !spc.is_power_of_two() {
        return None;
    }
    let reserved = u16le(boot, 14) as u64;
    let nfats = boot[16] as u64;
    let root_entries = u16le(boot, 17) as u64;
    let total16 = u16le(boot, 19) as u64;
    let media = boot[21];
    let fatsz16 = u16le(boot, 22) as u64;
    let total32 = u32le(boot, 32) as u64;
    let fatsz32 = u32le(boot, 36) as u64;
    if reserved == 0 || !(1..=2).contains(&nfats) || media < 0xF0 {
        return None;
    }
    let total_sectors = if total16 != 0 { total16 } else { total32 };
    let fat_sectors = if fatsz16 != 0 { fatsz16 } else { fatsz32 };
    if total_sectors == 0 || fat_sectors == 0 {
        return None;
    }

    let root_dir_sectors = (root_entries * 32).div_ceil(bps);
    let data_start_sector = reserved + nfats * fat_sectors + root_dir_sectors;
    if data_start_sector >= total_sectors {
        return None;
    }
    let cluster_count = (total_sectors - data_start_sector) / spc;
    if cluster_count == 0 || cluster_count > 0x0FFF_FFF5 {
        return None;
    }
    let fat_type = if cluster_count < 4085 {
        FatType::Fat12
    } else if cluster_count < 65525 {
        FatType::Fat16
    } else {
        FatType::Fat32
    };
    // The fixed root directory exists exactly on FAT12/16. A disagreement
    // between that and the cluster count means the sector is not what it
    // claims to be.
    if (fat_type == FatType::Fat32) != (root_entries == 0) {
        return None;
    }

    // The FAT has to be large enough for the clusters it describes.
    let entries = cluster_count + 2;
    let fat_bytes_needed = match fat_type {
        FatType::Fat12 => (entries * 3).div_ceil(2),
        FatType::Fat16 => entries * 2,
        FatType::Fat32 => entries * 4,
    };
    if fat_bytes_needed > fat_sectors * bps {
        return None;
    }

    // FAT32 can stop mirroring and name the one FAT that is current.
    let mut active = 0u64;
    if fat_type == FatType::Fat32 {
        let flags = u16le(boot, 40) as u64;
        if flags & 0x80 != 0 && (flags & 0x0F) < nfats {
            active = flags & 0x0F;
        }
    }

    Some(FatGeometry {
        fat_type,
        bytes_per_sector: bps,
        cluster_size: spc * bps,
        total_sectors,
        cluster_count,
        data_start: data_start_sector * bps,
        fat_start: (reserved + active * fat_sectors) * bps,
        media,
    })
}

/// Does this sector look like a FAT boot sector?
pub fn looks_like_fat(boot: &[u8]) -> bool {
    parse_bpb(boot).is_some()
}

pub fn read_geometry(src: &mut dyn ReadAt) -> Option<FatGeometry> {
    let mut boot = [0u8; 512];
    src.read_at(0, &mut boot).ok()?;
    parse_bpb(&boot)
}

/// The value of FAT12 entry `n` in a table that starts at byte 0 of `fat`.
fn fat12_entry(fat: &[u8], n: u64) -> u16 {
    let at = (n * 3 / 2) as usize;
    let pair = u16::from_le_bytes([fat[at], fat[at + 1]]);
    if n % 2 == 0 {
        pair & 0x0FFF
    } else {
        pair >> 4
    }
}

/// Build a used-block map from the allocation table.
pub fn used_map(src: &mut dyn ReadAt, block_size: u64) -> Result<Option<UsedMap>> {
    used_map_chunked(src, block_size, CHUNK)
}

/// As [`used_map`], reading the FAT `chunk` bytes at a time. Public only so
/// that tests can force many small reads; `chunk` must be a multiple of 4.
#[doc(hidden)]
pub fn used_map_chunked(
    src: &mut dyn ReadAt,
    block_size: u64,
    chunk: u64,
) -> Result<Option<UsedMap>> {
    assert!(
        chunk >= 4 && chunk % 4 == 0,
        "chunk must be a multiple of 4"
    );
    let mut boot = [0u8; 512];
    src.read_at(0, &mut boot)?;
    let Some(geo) = parse_bpb(&boot) else {
        return Ok(None);
    };
    if geo.total_sectors * geo.bytes_per_sector > src.size() {
        // The file system claims more space than the source holds.
        return Ok(None);
    }

    let block_count = src.size().div_ceil(block_size);
    let mut map = UsedMap::empty(block_count);
    // Boot sector, reserved sectors (FSInfo and the FAT32 backup boot sector
    // live there), every FAT copy and the FAT12/16 root directory.
    map.set_range_used(0, geo.data_start, block_size);

    let mut runs = ClusterRuns::new(&mut map, geo.data_start, geo.cluster_size, block_size);
    let entries = geo.cluster_count + 2;

    match geo.fat_type {
        FatType::Fat12 => {
            let mut fat = vec![0u8; (entries * 3).div_ceil(2) as usize + 1];
            src.read_at(geo.fat_start, &mut fat)?;
            if fat[0] != geo.media {
                return Ok(None);
            }
            for n in 2..entries {
                let v = fat12_entry(&fat, n);
                if v != 0 && v != 0x0FF7 {
                    runs.mark(n - 2);
                }
            }
        }
        FatType::Fat16 | FatType::Fat32 => {
            let width = if geo.fat_type == FatType::Fat16 { 2 } else { 4 };
            let mut first_entry = 0u64;
            let mut buf = vec![0u8; chunk as usize];
            while first_entry < entries {
                let count = (chunk / width).min(entries - first_entry);
                let bytes = &mut buf[..(count * width) as usize];
                src.read_at(geo.fat_start + first_entry * width, bytes)?;
                if first_entry == 0 && bytes[0] != geo.media {
                    return Ok(None);
                }
                for i in 0..count {
                    let n = first_entry + i;
                    if n < 2 {
                        continue;
                    }
                    let at = (i * width) as usize;
                    let used = if width == 2 {
                        let v = u16le(bytes, at);
                        v != 0 && v != 0xFFF7
                    } else {
                        // The top nibble of a FAT32 entry is reserved.
                        let v = u32le(bytes, at) & 0x0FFF_FFFF;
                        v != 0 && v != 0x0FFF_FFF7
                    };
                    if used {
                        runs.mark(n - 2);
                    }
                }
                first_entry += count;
            }
        }
    }
    runs.finish();

    map.set_used(0);
    if block_count > 0 {
        map.set_used(block_count - 1);
    }
    Ok(Some(map))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fat12_entries_are_packed_in_twelve_bits() {
        // Entries 0..3 = 0x123, 0x456, 0x789, 0xABC packed little-endian.
        let fat = [0x23, 0x61, 0x45, 0x89, 0xC7, 0xAB, 0x00];
        assert_eq!(fat12_entry(&fat, 0), 0x123);
        assert_eq!(fat12_entry(&fat, 1), 0x456);
        assert_eq!(fat12_entry(&fat, 2), 0x789);
        assert_eq!(fat12_entry(&fat, 3), 0xABC);
    }

    #[test]
    fn a_zeroed_sector_is_not_fat() {
        assert!(parse_bpb(&[0u8; 512]).is_none());
    }
}

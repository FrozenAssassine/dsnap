//! Reading the exFAT allocation bitmap.
//!
//! exFAT keeps a bitmap with one bit per cluster, and -- unlike FAT -- the
//! FAT is *not* the record of what is allocated: a file flagged `NoFatChain`
//! has no FAT entries at all. The bitmap is a file of its own, announced by
//! a directory entry of type `0x81` in the root directory, so the route is:
//! boot sector -> root directory (a FAT chain) -> bitmap entry -> bitmap.
//!
//! Bit *i* of the bitmap describes cluster *i + 2*, which sits at
//! `heap_start + i * cluster_size`.
//!
//! Always kept, whatever the bitmap says: everything before the end of the
//! FAT region. That covers the main boot region (sectors 0-11), its backup
//! (sectors 12-23), the FAT and the alignment padding around them.
//!
//! Anything implausible, and any volume flagged dirty, makes the reader
//! answer `None`, so the caller reads the whole volume. After an unclean
//! shutdown the bitmap can lag behind the directories, and trusting it would
//! drop clusters that hold data.

use super::{ClusterRuns, ReadAt, UsedMap};
use crate::error::Result;

fn u16le(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(b[at..at + 2].try_into().unwrap())
}
fn u32le(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}
fn u64le(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

const CHUNK: u64 = 1 << 20;
const VOLUME_DIRTY: u16 = 0x0002;
const ENTRY_ALLOCATION_BITMAP: u8 = 0x81;
const ENTRY_END_OF_DIRECTORY: u8 = 0x00;
/// The root directory would have to be absurdly large to exceed this.
const MAX_ROOT_BYTES: u64 = 256 << 20;

/// Geometry from the main boot sector.
#[derive(Debug, Clone, Copy)]
pub struct ExfatGeometry {
    pub bytes_per_sector: u64,
    pub cluster_size: u64,
    pub volume_bytes: u64,
    pub cluster_count: u64,
    pub fat_start: u64,
    /// End of the FAT region, in bytes.
    pub fat_end: u64,
    pub heap_start: u64,
    pub root_cluster: u64,
    pub dirty: bool,
}

/// Parse and sanity-check an exFAT boot sector.
pub fn parse_boot(boot: &[u8]) -> Option<ExfatGeometry> {
    if boot.len() < 512 || &boot[3..11] != b"EXFAT   " || u16le(boot, 510) != 0xAA55 {
        return None;
    }
    // The spec makes the BIOS-parameter-block area all zero.
    if boot[11..64].iter().any(|&b| b != 0) {
        return None;
    }
    let bps_shift = boot[108] as u32;
    let spc_shift = boot[109] as u32;
    if !(9..=12).contains(&bps_shift) || bps_shift + spc_shift > 25 {
        return None;
    }
    let bps = 1u64 << bps_shift;
    let spc = 1u64 << spc_shift;
    let volume_sectors = u64le(boot, 72);
    let fat_offset = u32le(boot, 80) as u64;
    let fat_length = u32le(boot, 84) as u64;
    let heap_offset = u32le(boot, 88) as u64;
    let cluster_count = u32le(boot, 92) as u64;
    let root_cluster = u32le(boot, 96) as u64;
    let flags = u16le(boot, 106);
    let nfats = boot[110] as u64;

    if !(1..=2).contains(&nfats) || fat_offset < 24 || fat_length == 0 || cluster_count == 0 {
        return None;
    }
    let fat_end_sector = fat_offset.checked_add(fat_length.checked_mul(nfats)?)?;
    if heap_offset < fat_end_sector {
        return None;
    }
    let heap_end = heap_offset.checked_add(cluster_count.checked_mul(spc)?)?;
    if heap_end > volume_sectors {
        return None;
    }
    if root_cluster < 2 || root_cluster >= cluster_count + 2 {
        return None;
    }
    // The FAT has to be able to describe every cluster.
    if (cluster_count + 2) * 4 > fat_length * bps {
        return None;
    }

    // TexFAT has two FATs; bit 0 of the flags names the one in effect.
    let active = if nfats == 2 { (flags & 1) as u64 } else { 0 };
    Some(ExfatGeometry {
        bytes_per_sector: bps,
        cluster_size: spc * bps,
        volume_bytes: volume_sectors.checked_mul(bps)?,
        cluster_count,
        fat_start: (fat_offset + active * fat_length) * bps,
        fat_end: fat_end_sector * bps,
        heap_start: heap_offset * bps,
        root_cluster,
        dirty: flags & VOLUME_DIRTY != 0,
    })
}

pub fn read_geometry(src: &mut dyn ReadAt) -> Option<ExfatGeometry> {
    let mut boot = [0u8; 512];
    src.read_at(0, &mut boot).ok()?;
    parse_boot(&boot)
}

/// Where one allocation bitmap lives.
#[derive(Debug, Clone, Copy)]
struct BitmapLoc {
    first_cluster: u64,
    length: u64,
}

/// Follow the root directory's FAT chain and collect its allocation-bitmap
/// entries. `None` means the chain or the directory is not trustworthy.
fn find_bitmaps(src: &mut dyn ReadAt, geo: &ExfatGeometry) -> Result<Option<Vec<BitmapLoc>>> {
    let mut found = Vec::new();
    let mut cluster = geo.root_cluster;
    let mut visited = 0u64;
    let mut root_bytes = 0u64;
    let mut buf = vec![0u8; geo.cluster_size as usize];

    loop {
        visited += 1;
        root_bytes += geo.cluster_size;
        if visited > geo.cluster_count || root_bytes > MAX_ROOT_BYTES {
            return Ok(None); // a loop, or nonsense
        }
        src.read_at(geo.heap_start + (cluster - 2) * geo.cluster_size, &mut buf)?;
        for e in buf.chunks_exact(32) {
            match e[0] {
                ENTRY_END_OF_DIRECTORY => return Ok(Some(found)),
                ENTRY_ALLOCATION_BITMAP => {
                    found.push(BitmapLoc {
                        first_cluster: u32le(e, 20) as u64,
                        length: u64le(e, 24),
                    });
                    if found.len() > 2 {
                        return Ok(None);
                    }
                }
                _ => {}
            }
        }

        let mut next = [0u8; 4];
        src.read_at(geo.fat_start + cluster * 4, &mut next)?;
        let next = u32::from_le_bytes(next) as u64;
        if next >= 0xFFFF_FFF8 {
            return Ok(Some(found)); // end of chain
        }
        if next < 2 || next >= geo.cluster_count + 2 {
            return Ok(None); // free, bad, or outside the heap
        }
        cluster = next;
    }
}

/// Build a used-block map from the allocation bitmap.
pub fn used_map(src: &mut dyn ReadAt, block_size: u64) -> Result<Option<UsedMap>> {
    used_map_chunked(src, block_size, CHUNK)
}

/// As [`used_map`], reading the bitmap `chunk` bytes at a time. Public only
/// so that tests can force many small reads.
#[doc(hidden)]
pub fn used_map_chunked(
    src: &mut dyn ReadAt,
    block_size: u64,
    chunk: u64,
) -> Result<Option<UsedMap>> {
    assert!(chunk >= 1, "chunk must not be empty");
    let mut boot = [0u8; 512];
    src.read_at(0, &mut boot)?;
    let Some(geo) = parse_boot(&boot) else {
        return Ok(None);
    };
    if geo.dirty || geo.volume_bytes > src.size() {
        return Ok(None);
    }
    let Some(bitmaps) = find_bitmaps(src, &geo)? else {
        return Ok(None);
    };
    if bitmaps.is_empty() {
        return Ok(None);
    }

    let bitmap_bytes = geo.cluster_count.div_ceil(8);
    for b in &bitmaps {
        let clusters = b.length.div_ceil(geo.cluster_size);
        if b.first_cluster < 2
            || b.length < bitmap_bytes
            || b.first_cluster + clusters > geo.cluster_count + 2
        {
            return Ok(None);
        }
    }

    let block_count = src.size().div_ceil(block_size);
    let mut map = UsedMap::empty(block_count);
    // Both boot regions, the FAT and the padding in between.
    map.set_range_used(0, geo.fat_end, block_size);

    let mut runs = ClusterRuns::new(&mut map, geo.heap_start, geo.cluster_size, block_size);
    let mut buf = vec![0u8; chunk as usize];
    // With TexFAT there are two bitmaps; a cluster counts as used if either
    // says so.
    for b in &bitmaps {
        let start = geo.heap_start + (b.first_cluster - 2) * geo.cluster_size;
        let mut done = 0u64;
        while done < bitmap_bytes {
            let n = chunk.min(bitmap_bytes - done) as usize;
            src.read_at(start + done, &mut buf[..n])?;
            for (k, &byte) in buf[..n].iter().enumerate() {
                if byte == 0 {
                    continue;
                }
                let first = (done + k as u64) * 8;
                if byte == 0xFF && first + 8 <= geo.cluster_count {
                    runs.mark_run(first, 8);
                    continue;
                }
                for bit in 0..8u64 {
                    if byte & (1 << bit) != 0 && first + bit < geo.cluster_count {
                        runs.mark(first + bit);
                    }
                }
            }
            done += n as u64;
        }
    }
    runs.finish();

    map.set_used(0);
    if block_count > 0 {
        map.set_used(block_count - 1);
    }
    Ok(Some(map))
}

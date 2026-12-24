//! Reading ext2/ext3/ext4 block bitmaps.
//!
//! Each block group has a bitmap with one bit per block. ext4 may also
//! flag a group as `BLOCK_UNINIT`, meaning its bitmap was never written
//! and every data block in it is free.
//!
//! **What is not understood is read in full, never guessed at.** The bits
//! mean "block in use" only for an ordinary layout. Three things change that
//! and are therefore refused:
//!
//! * `bigalloc` -- a bit stands for a cluster of several blocks;
//! * `meta_bg` -- the group descriptors are not in one run behind the
//!   superblock, so the table this reader fetches would be the wrong bytes;
//! * any incompatible feature this code does not know.
//!
//! A journal that still holds transactions is refused too: the on-disk
//! bitmaps may lag behind it, and a block allocated only in the journal
//! looks free until the journal is replayed. The replay happens on the
//! restored copy, so the data blocks must be in the image.

use super::{ClusterRuns, UsedMap};
use crate::error::{Error, Result};

const SUPERBLOCK_OFFSET: u64 = 1024;
const EXT_MAGIC: u16 = 0xEF53;
/// `INCOMPAT_64BIT`: group descriptors are 64 bytes and have `_hi` halves.
const INCOMPAT_64BIT: u32 = 0x0080;
/// `RO_COMPAT_GDT_CSUM` / `METADATA_CSUM` enable the uninit group flags.
const BG_BLOCK_UNINIT: u16 = 0x0002;
/// `RO_COMPAT_SPARSE_SUPER`: only some groups carry a superblock backup.
const RO_COMPAT_SPARSE_SUPER: u32 = 0x0001;
/// `uninit_bg` and `metadata_csum`: only with one of them does the kernel
/// keep up the flags of the group descriptors.
const RO_COMPAT_GROUP_FLAGS: u32 = 0x0010 | 0x0400;
/// `RO_COMPAT_BIGALLOC`: bitmap bits stand for clusters.
const RO_COMPAT_BIGALLOC: u32 = 0x0200;
/// `COMPAT_SPARSE_SUPER2`: superblock backups only in the groups the superblock names.
const COMPAT_SPARSE_SUPER2: u32 = 0x0200;
/// `COMPAT_HAS_JOURNAL`.
const COMPAT_HAS_JOURNAL: u32 = 0x0004;
/// `INCOMPAT_RECOVER`: the journal may hold transactions to replay.
const INCOMPAT_RECOVER: u32 = 0x0004;
/// `INCOMPAT_EXTENTS`: an inode's `i_block` may hold an extent tree.
const EXT4_EXTENTS_FL: u32 = 0x0008_0000;
/// Incompatible features that leave the bitmaps meaning what they always
/// meant: filetype, recover, extents, 64bit, mmp, flex_bg, ea_inode, dirdata,
/// csum_seed, largedir, inline_data, encrypt, casefold. Everything else --
/// compression, a journal device, meta_bg, and whatever is added later -- is
/// refused.
const INCOMPAT_UNDERSTOOD: u32 = 0x0002
    | 0x0004
    | 0x0040
    | 0x0080
    | 0x0100
    | 0x0200
    | 0x0400
    | 0x1000
    | 0x2000
    | 0x4000
    | 0x8000
    | 0x1_0000
    | 0x2_0000;
/// jbd2 magic, big-endian.
const JBD2_MAGIC: u32 = 0xC03B_3998;

fn u16le(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(b[at..at + 2].try_into().unwrap())
}
fn u32le(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

#[derive(Debug, Clone, Copy)]
pub struct ExtGeometry {
    pub block_size: u64,
    pub blocks_count: u64,
    pub blocks_per_group: u64,
    pub first_data_block: u64,
    pub desc_size: usize,
    pub group_count: u64,
    pub inodes_per_group: u64,
    pub inode_size: u64,
    pub reserved_gdt_blocks: u64,
    pub sparse_super: bool,
    pub group_flags: bool,
    /// With `sparse_super2` the only groups holding a superblock backup are
    /// the ones named in the superblock, not the 1, 3^n, 5^n, 7^n of old.
    pub backup_bgs: Option<[u64; 2]>,
    /// `s_feature_compat`, `s_feature_incompat` and `s_journal_inum`.
    pub compat: u32,
    pub incompat: u32,
    pub journal_inum: u64,
}

/// Whether a block group carries a backup superblock and GDT copy.
///
/// With `sparse_super` these live in group 0, group 1, and the groups whose
/// number is a power of 3, 5 or 7. Without it, in every group.
fn group_has_super(group: u64, sparse_super: bool) -> bool {
    if !sparse_super {
        return true;
    }
    if group <= 1 {
        return true;
    }
    if group % 2 == 0 {
        return false;
    }
    for base in [3u64, 5, 7] {
        let mut p = base;
        while p < group {
            p *= base;
        }
        if p == group {
            return true;
        }
    }
    false
}

impl ExtGeometry {
    /// Does this group carry a copy of the superblock and descriptor table?
    fn has_super(&self, group: u64) -> bool {
        match self.backup_bgs {
            // A zero entry means "unused"; group 0 always has the primary.
            Some(b) => group == 0 || b.iter().any(|&g| g != 0 && g == group),
            None => group_has_super(group, self.sparse_super),
        }
    }
}

pub fn read_geometry(src: &mut dyn super::ReadAt) -> Result<ExtGeometry> {
    let mut sb = vec![0u8; 1024];
    src.read_at(SUPERBLOCK_OFFSET, &mut sb)?;
    if u16le(&sb, 0x38) != EXT_MAGIC {
        return Err(Error::other("not an ext2/3/4 file system"));
    }

    let log_block_size = u32le(&sb, 0x18);
    if log_block_size > 6 {
        return Err(Error::other("ext superblock has a bogus block size"));
    }
    let block_size = 1024u64 << log_block_size;

    let compat = u32le(&sb, 0x5C);
    let feature_incompat = u32le(&sb, 0x60);
    let feature_ro_compat = u32le(&sb, 0x64);
    if feature_incompat & !INCOMPAT_UNDERSTOOD != 0 {
        return Err(Error::other(format!(
            "ext incompatible features {:#x} are not understood",
            feature_incompat & !INCOMPAT_UNDERSTOOD
        )));
    }
    if feature_ro_compat & RO_COMPAT_BIGALLOC != 0 {
        return Err(Error::other("ext bigalloc is not understood"));
    }
    // Without these the cluster size and the block size are the same, which
    // the bitmaps below rely on.
    if u32le(&sb, 0x1C) != log_block_size {
        return Err(Error::other("ext cluster size differs from block size"));
    }

    let blocks_lo = u32le(&sb, 0x04) as u64;
    let blocks_hi = u32le(&sb, 0x150) as u64;
    let is_64bit = feature_incompat & INCOMPAT_64BIT != 0;
    let blocks_count = if is_64bit {
        blocks_lo | (blocks_hi << 32)
    } else {
        blocks_lo
    };

    let blocks_per_group = u32le(&sb, 0x20) as u64;
    let first_data_block = u32le(&sb, 0x14) as u64;
    if blocks_per_group == 0 || blocks_count <= first_data_block {
        return Err(Error::other("ext superblock has bogus group geometry"));
    }

    let desc_size = if is_64bit {
        let d = u16le(&sb, 0xFE) as usize;
        if d >= 64 {
            d
        } else {
            64
        }
    } else {
        32
    };

    let group_count = (blocks_count - first_data_block).div_ceil(blocks_per_group);
    let inodes_per_group = u32le(&sb, 0x28) as u64;
    let inode_size = {
        let v = u16le(&sb, 0x58) as u64;
        if v >= 128 {
            v
        } else {
            128
        }
    };
    let reserved_gdt_blocks = u16le(&sb, 0xCE) as u64;
    let sparse_super = feature_ro_compat & RO_COMPAT_SPARSE_SUPER != 0;
    let backup_bgs = (compat & COMPAT_SPARSE_SUPER2 != 0)
        .then(|| [u32le(&sb, 0x24C) as u64, u32le(&sb, 0x250) as u64]);

    Ok(ExtGeometry {
        block_size,
        blocks_count,
        blocks_per_group,
        first_data_block,
        desc_size,
        group_count,
        inodes_per_group,
        inode_size,
        reserved_gdt_blocks,
        sparse_super,
        group_flags: feature_ro_compat & RO_COMPAT_GROUP_FLAGS != 0,
        backup_bgs,
        compat,
        incompat: feature_incompat,
        journal_inum: u32le(&sb, 0xE0) as u64,
    })
}

fn u32be(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(b[at..at + 4].try_into().unwrap())
}

/// The table's `_lo` and `_hi` halves of a 64-bit block number.
fn desc_block(geo: &ExtGeometry, d: &[u8], lo: usize, hi: usize) -> u64 {
    let h = if geo.desc_size >= 64 {
        u32le(d, hi) as u64
    } else {
        0
    };
    u32le(d, lo) as u64 | (h << 32)
}

/// Does the journal hold transactions that a mount would replay?
///
/// Answered `true` whenever it cannot be answered with certainty, since
/// `true` only costs a full read. A file system whose `needs_recovery` flag
/// is clear has nothing to replay. One that has it set but an empty journal
/// (the journal superblock's `s_start` is 0) is up to date as well: that is
/// what a mounted, idle ext4 looks like, and what a snapshot of one shows.
pub(crate) fn journal_needs_replay(
    src: &mut dyn super::ReadAt,
    geo: &ExtGeometry,
    gdt: &[u8],
) -> Result<bool> {
    if geo.incompat & INCOMPAT_RECOVER == 0 {
        return Ok(false);
    }
    if geo.compat & COMPAT_HAS_JOURNAL == 0 || geo.journal_inum == 0 {
        return Ok(true); // an external journal, or none that can be found
    }
    if geo.inodes_per_group == 0 {
        return Ok(true);
    }
    let group = (geo.journal_inum - 1) / geo.inodes_per_group;
    let index = (geo.journal_inum - 1) % geo.inodes_per_group;
    if group >= geo.group_count {
        return Ok(true);
    }
    let d = &gdt[group as usize * geo.desc_size..(group as usize + 1) * geo.desc_size];
    let table = desc_block(geo, d, 0x08, 0x28);
    if table == 0 || table >= geo.blocks_count {
        return Ok(true);
    }
    let mut inode = [0u8; 128];
    src.read_at(table * geo.block_size + index * geo.inode_size, &mut inode)?;
    // Where does the journal start? An extent tree or a block map.
    let first = if u32le(&inode, 0x20) & EXT4_EXTENTS_FL != 0 {
        let b = &inode[0x28..0x28 + 60];
        let depth = u16le(b, 6);
        if u16le(b, 0) != 0xF30A || depth != 0 || u16le(b, 2) == 0 {
            return Ok(true);
        }
        u32le(b, 20) as u64 | ((u16le(b, 18) as u64) << 32)
    } else {
        u32le(&inode, 0x28) as u64
    };
    if first == 0 || first >= geo.blocks_count {
        return Ok(true);
    }
    let mut jsb = [0u8; 64];
    src.read_at(first * geo.block_size, &mut jsb)?;
    // Blocktype 3 and 4 are the version 1 and 2 superblocks.
    if u32be(&jsb, 0) != JBD2_MAGIC || !matches!(u32be(&jsb, 4), 3 | 4) {
        return Ok(true);
    }
    Ok(u32be(&jsb, 0x1C) != 0)
}

/// The group descriptor table; `None` when it cannot be as large as claimed.
pub(crate) fn read_gdt(src: &mut dyn super::ReadAt, geo: &ExtGeometry) -> Result<Option<Vec<u8>>> {
    let bytes = match (geo.group_count as usize).checked_mul(geo.desc_size) {
        Some(n) if n as u64 <= 64 * 1024 * 1024 => n,
        _ => return Ok(None),
    };
    // The table starts in the block after the superblock. With 1 KiB blocks
    // the superblock is block 1 and first_data_block is 1; with larger blocks
    // it shares block 0 and first_data_block is 0. Either way the table
    // begins one block later.
    let mut gdt = vec![0u8; bytes];
    src.read_at((geo.first_data_block + 1) * geo.block_size, &mut gdt)?;
    Ok(Some(gdt))
}

/// Build a used-block map from the ext block bitmaps.
pub fn used_map(src: &mut dyn super::ReadAt, image_block_size: u64) -> Result<Option<UsedMap>> {
    let geo = match read_geometry(src) {
        Ok(g) => g,
        Err(_) => return Ok(None),
    };
    // A file system that claims more room than the partition holds cannot be
    // trusted to have stayed within it.
    match geo.blocks_count.checked_mul(geo.block_size) {
        Some(bytes) if bytes <= src.size() => {}
        _ => return Ok(None),
    }

    let gdt_block = geo.first_data_block + 1;
    let Some(gdt) = read_gdt(src, &geo)? else {
        return Ok(None);
    };
    let gdt_bytes = gdt.len();

    if journal_needs_replay(src, &geo, &gdt)? {
        return Ok(None);
    }

    let block_count = src.size().div_ceil(image_block_size);
    let mut map = UsedMap::empty(block_count);
    let mut runs = ClusterRuns::new(&mut map, 0, geo.block_size, image_block_size);

    // Always keep the boot block, the primary superblock and the descriptor
    // table.
    let head = gdt_block + (gdt_bytes as u64).div_ceil(geo.block_size) + 1;
    runs.mark_run(0, head.min(geo.blocks_count));

    let bitmap_bytes = (geo.blocks_per_group as usize).div_ceil(8);
    let mut group_bitmap = vec![0u8; bitmap_bytes];

    for g in 0..geo.group_count {
        let d = &gdt[g as usize * geo.desc_size..(g as usize + 1) * geo.desc_size];
        let flags = u16le(d, 0x12);
        let first_block_of_group = geo.first_data_block + g * geo.blocks_per_group;
        let blocks_in_group = geo
            .blocks_per_group
            .min(geo.blocks_count.saturating_sub(first_block_of_group));
        if blocks_in_group == 0 {
            continue;
        }

        if geo.group_flags && flags & BG_BLOCK_UNINIT != 0 {
            // The on-disk bitmap was never written; the kernel derives it.
            // No *file data* lives here, but the group's own metadata does:
            // the backup superblock and GDT copy, the two bitmap blocks and
            // the inode table. Treating those as free loses them on restore
            // -- the file system still mounts, but its backup superblocks
            // are gone, which is exactly what you need when things go wrong.
            mark_group_metadata(&geo, d, g, first_block_of_group, &mut runs);
            continue;
        }

        let bitmap_block = desc_block(&geo, d, 0x00, 0x20);
        if bitmap_block == 0 || bitmap_block >= geo.blocks_count {
            // Unreadable descriptor: be conservative and keep the group.
            runs.mark_run(first_block_of_group, blocks_in_group);
            continue;
        }
        src.read_at(bitmap_block * geo.block_size, &mut group_bitmap)?;
        // The bits past the end of the last group are padding.
        for (n, &byte) in group_bitmap.iter().enumerate() {
            let first_bit = n as u64 * 8;
            if byte == 0 || first_bit >= blocks_in_group {
                continue;
            }
            if byte == 0xFF && first_bit + 8 <= blocks_in_group {
                runs.mark_run(first_block_of_group + first_bit, 8);
                continue;
            }
            for bit in 0..8 {
                if byte & (1 << bit) != 0 && first_bit + bit < blocks_in_group {
                    runs.mark(first_block_of_group + first_bit + bit);
                }
            }
        }
    }
    runs.finish();

    // The first and last blocks of the source always travel with it.
    map.set_used(0);
    if block_count > 0 {
        map.set_used(block_count - 1);
    }
    Ok(Some(map))
}

/// Mark the blocks a group's own metadata occupies.
fn mark_group_metadata(
    geo: &ExtGeometry,
    desc: &[u8],
    group: u64,
    first_block_of_group: u64,
    runs: &mut ClusterRuns,
) {
    // Backup superblock plus the group descriptor table copy that follows it.
    if geo.has_super(group) {
        let gdt_blocks = (geo.group_count * geo.desc_size as u64).div_ceil(geo.block_size);
        let span = 1 + gdt_blocks + geo.reserved_gdt_blocks;
        runs.mark_run(first_block_of_group, span.min(geo.blocks_count));
    }

    // Block bitmap, inode bitmap, inode table. Out-of-range numbers from a
    // damaged descriptor are skipped; the group's data is free anyway.
    let mut mark = |first: u64, count: u64| {
        if first < geo.blocks_count {
            runs.mark_run(first, count.min(geo.blocks_count - first));
        }
    };
    mark(desc_block(geo, desc, 0x00, 0x20), 1);
    mark(desc_block(geo, desc, 0x04, 0x24), 1);
    let table_blocks = (geo.inodes_per_group * geo.inode_size).div_ceil(geo.block_size);
    mark(desc_block(geo, desc, 0x08, 0x28), table_blocks);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparse_super_groups() {
        // Without sparse_super every group has a backup.
        assert!(group_has_super(4, false));
        // With it: 0, 1, and the powers of 3, 5 and 7.
        for g in [0u64, 1, 3, 5, 7, 9, 25, 27, 49, 81, 125, 243] {
            assert!(group_has_super(g, true), "group {g} should have a super");
        }
        for g in [2u64, 4, 6, 8, 10, 11, 13, 26, 50] {
            assert!(!group_has_super(g, true), "group {g} should not");
        }
    }
}

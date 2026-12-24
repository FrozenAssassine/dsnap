//! Reading the free space of an XFS file system.
//!
//! XFS keeps no allocation bitmap. Each allocation group (AG) has two B+trees
//! of its *free* extents, one ordered by position (`bnobt`) and one by size
//! (`cntbt`). Everything not on the free list is in use: file data, metadata,
//! the internal log, the AG headers, the free-space trees themselves and the
//! AG free list (AGFL) that feeds them. So the map is the complement of the
//! free extents, group by group.
//!
//! Everything here is checked before it is believed, and a failed check means
//! the whole file system is read:
//!
//! * the superblock, the AGFs and every tree block carry CRC-32C on v5, which
//!   is verified; v4 has none, so only the structure can be checked;
//! * per AG, the free extents of the `bnobt` must be ascending, inside the AG
//!   and add up to `agf_freeblks`, and the `cntbt` must add up to the same;
//! * unknown incompatible features, `needsrepair`, an external log or realtime
//!   section, and a log that is not clean all refuse the shortcut.
//!
//! **The log.** A file system that was not unmounted cleanly has
//! transactions in its log that a mount replays. Data blocks allocated by
//! those transactions can still look free in the on-disk trees, so a map built
//! from them would skip data that matters. The log is clean when the newest
//! record in it is an unmount record, which is what `umount` leaves behind
//! and what `mkfs.xfs` writes into a new log. Anything else means a full
//! read, and that includes an LVM snapshot of a mounted XFS: on kernel 6.18
//! the freeze that goes with it left the log dirty. The log itself is
//! allocated space and is always copied.
//!
//! All offsets were taken from `xfs_db` output on real file systems made by
//! `mkfs.xfs`, not from memory; see `tests/linux_fs.rs`.

use super::crc32c::crc32c_with_hole;
use super::{ClusterRuns, ReadAt, UsedMap};
use crate::error::Result;

const SB_MAGIC: &[u8; 4] = b"XFSB";
const AGF_MAGIC: u32 = 0x5841_4746; // "XAGF"
const ABTB_MAGIC: u32 = 0x4142_5442; // "ABTB" free space by block, v4
const ABTC_MAGIC: u32 = 0x4142_5443; // "ABTC" by count, v4
const AB3B_MAGIC: u32 = 0x4142_3342; // "AB3B" v5
const AB3C_MAGIC: u32 = 0x4142_3343; // "AB3C" v5
const LOG_MAGIC: u32 = 0xFEED_BABE;

const SB_CRC_OFF: usize = 0xE0;
const AGF_CRC_OFF: usize = 0xD8;
const BTREE_CRC_OFF: usize = 52;
const V4_BTREE_HDR: usize = 16;
const V5_BTREE_HDR: usize = 56;

/// v4 `sb_versionnum` flag for the long obsolete shared-mount bit.
const V4_SHAREDBIT: u16 = 0x0200;
/// v5 incompat features that do not change how space is allocated: ftype,
/// sparse inodes, bigtime, large extent counts. Not `meta_uuid` (0x04, set by
/// `xfs_admin -U`): blocks then carry another UUID than the superblock's, which
/// is not handled, so such a file system is read in full.
const INCOMPAT_OK: u32 = 0x01 | 0x02 | 0x08 | 0x20;
/// v5 read-only compat features: finobt, rmapbt, reflink, inobtcount. The
/// blocks they use are allocated from the AG like any other.
const RO_COMPAT_OK: u32 = 0x01 | 0x02 | 0x04 | 0x08;

/// Largest log scanned in one read.
const LOG_CHUNK: u64 = 4 * 1024 * 1024;

fn be16(b: &[u8], at: usize) -> u16 {
    u16::from_be_bytes(b[at..at + 2].try_into().unwrap())
}
fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(b[at..at + 4].try_into().unwrap())
}
fn be64(b: &[u8], at: usize) -> u64 {
    u64::from_be_bytes(b[at..at + 8].try_into().unwrap())
}
fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

/// What the superblock says.
#[derive(Debug, Clone)]
pub struct XfsGeometry {
    pub v5: bool,
    pub block_size: u64,
    pub sector_size: u64,
    pub dblocks: u64,
    pub ag_blocks: u64,
    pub ag_count: u64,
    pub ag_blk_log: u32,
    pub log_start: u64,
    pub log_blocks: u64,
    pub uuid: [u8; 16],
}

impl XfsGeometry {
    /// Length of allocation group `ag` in blocks; the last one may be short.
    fn ag_len(&self, ag: u64) -> u64 {
        if ag + 1 == self.ag_count {
            self.dblocks - ag * self.ag_blocks
        } else {
            self.ag_blocks
        }
    }
}

/// Read and vet the superblock. `None` means "do not trust this", for any
/// reason, and the caller reads everything.
pub fn read_geometry(src: &mut dyn ReadAt) -> Result<Option<XfsGeometry>> {
    if src.size() < 512 {
        return Ok(None);
    }
    let mut head = vec![0u8; 512];
    src.read_at(0, &mut head)?;
    if &head[0..4] != SB_MAGIC {
        return Ok(None);
    }
    let sect = be16(&head, 0x66) as usize;
    if !(512..=32768).contains(&sect) || !sect.is_power_of_two() || sect as u64 > src.size() {
        return Ok(None);
    }
    let mut sb = vec![0u8; sect];
    src.read_at(0, &mut sb)?;

    let version = be16(&sb, 0x64);
    let v5 = match version & 0xF {
        4 => false,
        5 => true,
        _ => return Ok(None),
    };
    if !v5 && version & V4_SHAREDBIT != 0 {
        return Ok(None);
    }
    let block_size = be32(&sb, 0x04) as u64;
    if !(512..=65536).contains(&block_size) || !block_size.is_power_of_two() {
        return Ok(None);
    }
    if sect as u64 > block_size || 1u64 << sb[0x78] != block_size {
        return Ok(None);
    }
    let dblocks = be64(&sb, 0x08);
    let rblocks = be64(&sb, 0x10);
    let log_start = be64(&sb, 0x30);
    let ag_blocks = be32(&sb, 0x54) as u64;
    let ag_count = be32(&sb, 0x58) as u64;
    let log_blocks = be32(&sb, 0x60) as u64;
    let ag_blk_log = sb[0x7C] as u32;
    let in_progress = sb[0x7E];

    // A realtime section or an external log live outside what this reader
    // looks at; a half-made file system is not worth interpreting.
    if rblocks != 0 || log_start == 0 || log_blocks == 0 || in_progress != 0 {
        return Ok(None);
    }
    if ag_blocks == 0 || ag_count == 0 || dblocks == 0 {
        return Ok(None);
    }
    match dblocks.checked_mul(block_size) {
        Some(bytes) if bytes <= src.size() => {}
        _ => return Ok(None),
    }
    // All groups but the last are full, and the last holds the rest.
    match (ag_count - 1).checked_mul(ag_blocks) {
        Some(full) if full < dblocks && dblocks <= full + ag_blocks => {}
        _ => return Ok(None),
    }
    if ag_blk_log >= 32 || (1u64 << ag_blk_log) < ag_blocks {
        return Ok(None);
    }

    if v5 {
        let ro_compat = be32(&sb, 0xD4);
        let incompat = be32(&sb, 0xD8);
        let log_incompat = be32(&sb, 0xDC);
        if ro_compat & !RO_COMPAT_OK != 0 || incompat & !INCOMPAT_OK != 0 || log_incompat != 0 {
            return Ok(None);
        }
        if sect <= SB_CRC_OFF + 4 || crc32c_with_hole(&sb, SB_CRC_OFF) != le32(&sb, SB_CRC_OFF) {
            return Ok(None);
        }
    }

    let mut uuid = [0u8; 16];
    uuid.copy_from_slice(&sb[0x20..0x30]);
    Ok(Some(XfsGeometry {
        v5,
        block_size,
        sector_size: sect as u64,
        dblocks,
        ag_blocks,
        ag_count,
        ag_blk_log,
        log_start,
        log_blocks,
        uuid,
    }))
}

/// Where the internal log starts and how long it is, in blocks of the file
/// system, counted from its very beginning (`log_start` is an AG number and
/// an offset packed together).
fn log_extent(geo: &XfsGeometry) -> Option<(u64, u64)> {
    let ag = geo.log_start >> geo.ag_blk_log;
    let off = geo.log_start & ((1u64 << geo.ag_blk_log) - 1);
    if ag >= geo.ag_count || off >= geo.ag_len(ag) {
        return None;
    }
    let first = ag * geo.ag_blocks + off;
    let end = first.checked_add(geo.log_blocks)?;
    (end <= geo.dblocks).then_some((first, geo.log_blocks))
}

/// Is the log clean: is its newest record an unmount record?
///
/// A record header is a basic block (512 bytes) starting with the magic
/// `0xFEEDBABE`, whose `h_lsn` is the cycle and the basic block number the
/// record itself sits at. That second part separates real headers from data
/// that happens to contain the magic. The newest record is the one with the
/// highest LSN, which also holds after the log has wrapped around.
fn log_is_clean(src: &mut dyn ReadAt, geo: &XfsGeometry) -> Result<bool> {
    let Some((first, blocks)) = log_extent(geo) else {
        return Ok(false);
    };
    let log_bytes = blocks * geo.block_size;
    let base = first * geo.block_size;
    let mut newest: Option<(u64, u64)> = None; // (lsn, byte offset in log)
    let mut buf = vec![0u8; LOG_CHUNK.min(log_bytes) as usize];
    let mut done = 0u64;
    while done < log_bytes {
        let n = (log_bytes - done).min(buf.len() as u64) as usize;
        src.read_at(base + done, &mut buf[..n])?;
        for bb in (0..n).step_by(512) {
            if n - bb < 512 || be32(&buf, bb) != LOG_MAGIC {
                continue;
            }
            let lsn = be64(&buf, bb + 16);
            let at = done + bb as u64;
            if (lsn & 0xFFFF_FFFF) != at / 512 || (lsn >> 32) != be32(&buf, bb + 4) as u64 {
                continue;
            }
            if newest.map_or(true, |(best, _)| lsn > best) {
                newest = Some((lsn, at));
            }
        }
        done += n as u64;
    }
    let Some((_, at)) = newest else {
        return Ok(false);
    };
    // An unmount record is a single operation (`h_num_logops`), from client
    // XFS_LOG (0xAA) with flag XLOG_UNMOUNT_TRANS (0x20). The operation header
    // starts the next basic block, where the first word has been replaced by
    // the cycle number. Its length is not a test: mkfs.xfs writes 8, the
    // kernel's umount writes 0. Nor is `h_tail_lsn`, which after a real umount
    // points at the record before.
    if at + 1024 > log_bytes {
        return Ok(false);
    }
    let mut record = [0u8; 44];
    src.read_at(base + at, &mut record)?;
    let mut op = [0u8; 12];
    src.read_at(base + at + 512, &mut op)?;
    Ok(be32(&record, 40) == 1 && op[8] == 0xAA && op[9] & 0x20 != 0)
}

/// One of the two free-space trees of an AG.
#[derive(Clone, Copy)]
struct Tree {
    root: u64,
    levels: u32,
    by_block: bool,
}

struct BlockCtx<'a> {
    geo: &'a XfsGeometry,
    ag: u64,
    want_magic: u32,
    hdr: usize,
    /// Records an interior node can hold, which also places its pointers.
    max_recs: usize,
}

/// Read one tree block into `blk` and check everything that can be checked.
/// Returns its record count, or `None` if it is not what it should be.
fn load_block(
    src: &mut dyn ReadAt,
    c: &BlockCtx,
    blk: &mut [u8],
    agbno: u64,
    level: u32,
) -> Result<Option<usize>> {
    let geo = c.geo;
    if agbno == 0 || agbno >= geo.ag_len(c.ag) {
        return Ok(None);
    }
    let first = c.ag * geo.ag_blocks + agbno;
    src.read_at(first * geo.block_size, blk)?;
    if be32(blk, 0) != c.want_magic || be16(blk, 4) as u32 != level {
        return Ok(None);
    }
    let numrecs = be16(blk, 6) as usize;
    // A leaf record is 8 bytes; a node holds a key and a pointer, 12 bytes.
    let limit = if level == 0 {
        (blk.len() - c.hdr) / 8
    } else {
        c.max_recs
    };
    if numrecs > limit {
        return Ok(None);
    }
    if geo.v5
        && (be64(blk, 16) != first * (geo.block_size / 512)
            || blk[32..48] != geo.uuid
            || be32(blk, 48) as u64 != c.ag
            || crc32c_with_hole(blk, BTREE_CRC_OFF) != le32(blk, BTREE_CRC_OFF))
    {
        return Ok(None);
    }
    Ok(Some(numrecs))
}

/// Collect the leaf records of a free-space tree: `(start, count)` pairs.
/// `None` if any block fails its checks.
fn walk_tree(
    src: &mut dyn ReadAt,
    geo: &XfsGeometry,
    ag: u64,
    tree: Tree,
) -> Result<Option<Vec<(u64, u64)>>> {
    let ag_len = geo.ag_len(ag);
    let hdr = if geo.v5 { V5_BTREE_HDR } else { V4_BTREE_HDR };
    let want_magic = match (geo.v5, tree.by_block) {
        (false, true) => ABTB_MAGIC,
        (false, false) => ABTC_MAGIC,
        (true, true) => AB3B_MAGIC,
        (true, false) => AB3C_MAGIC,
    };
    if tree.levels == 0 || tree.levels > 8 || tree.root == 0 || tree.root >= ag_len {
        return Ok(None);
    }
    let max_recs = (geo.block_size as usize - hdr) / 12;
    let mut blk = vec![0u8; geo.block_size as usize];
    let ctx = BlockCtx {
        geo,
        ag,
        want_magic,
        hdr,
        max_recs,
    };

    // Down the left edge to the first leaf.
    let mut agbno = tree.root;
    let mut level = tree.levels - 1;
    loop {
        let Some(numrecs) = load_block(src, &ctx, &mut blk, agbno, level)? else {
            return Ok(None);
        };
        if level == 0 {
            break;
        }
        if numrecs == 0 {
            return Ok(None);
        }
        let ptr_at = hdr + max_recs * 8;
        agbno = be32(&blk, ptr_at) as u64;
        level -= 1;
    }

    // Along the leaves.
    let mut out = Vec::new();
    let mut hops = 0u64;
    loop {
        let numrecs = be16(&blk, 6) as usize;
        for i in 0..numrecs {
            let at = hdr + i * 8;
            out.push((be32(&blk, at) as u64, be32(&blk, at + 4) as u64));
        }
        let right = be32(&blk, 12);
        if right == u32::MAX {
            break;
        }
        hops += 1;
        if hops > ag_len {
            return Ok(None); // a loop in the sibling chain
        }
        let Some(_) = load_block(src, &ctx, &mut blk, right as u64, 0)? else {
            return Ok(None);
        };
    }
    Ok(Some(out))
}

/// Build a used-block map from the free-space trees.
pub fn used_map(src: &mut dyn ReadAt, image_block_size: u64) -> Result<Option<UsedMap>> {
    let Some(geo) = read_geometry(src)? else {
        return Ok(None);
    };
    if !log_is_clean(src, &geo)? {
        return Ok(None);
    }

    let block_count = src.size().div_ceil(image_block_size);
    let mut map = UsedMap::empty(block_count);
    let mut runs = ClusterRuns::new(&mut map, 0, geo.block_size, image_block_size);

    let mut agf = vec![0u8; geo.sector_size as usize];
    for ag in 0..geo.ag_count {
        let ag_len = geo.ag_len(ag);
        let ag_first = ag * geo.ag_blocks;
        src.read_at(ag_first * geo.block_size + geo.sector_size, &mut agf)?;
        if be32(&agf, 0) != AGF_MAGIC
            || be32(&agf, 4) != 1
            || be32(&agf, 8) as u64 != ag
            || be32(&agf, 12) as u64 != ag_len
        {
            return Ok(None);
        }
        if geo.v5
            && (agf[0x40..0x50] != geo.uuid
                || agf.len() <= AGF_CRC_OFF + 4
                || crc32c_with_hole(&agf, AGF_CRC_OFF) != le32(&agf, AGF_CRC_OFF))
        {
            return Ok(None);
        }
        let free_blocks = be32(&agf, 0x34) as u64;
        let bno = Tree {
            root: be32(&agf, 0x10) as u64,
            levels: be32(&agf, 0x1C),
            by_block: true,
        };
        let cnt = Tree {
            root: be32(&agf, 0x14) as u64,
            levels: be32(&agf, 0x20),
            by_block: false,
        };

        let Some(free) = walk_tree(src, &geo, ag, bno)? else {
            return Ok(None);
        };
        let Some(by_size) = walk_tree(src, &geo, ag, cnt)? else {
            return Ok(None);
        };

        // Ascending, inside the group, never touching the headers.
        let header_blocks = (4 * geo.sector_size).div_ceil(geo.block_size);
        let mut cursor = 0u64;
        let mut total = 0u64;
        for &(start, count) in &free {
            if count == 0
                || start < cursor
                || start < header_blocks
                || start.saturating_add(count) > ag_len
            {
                return Ok(None);
            }
            cursor = start + count;
            total += count;
        }
        let total_by_size: u64 = by_size.iter().map(|&(_, c)| c).sum();
        if total != free_blocks || total_by_size != free_blocks || by_size.len() != free.len() {
            return Ok(None);
        }

        // Used is what is not free.
        let mut at = 0u64;
        for &(start, count) in &free {
            if start > at {
                runs.mark_run(ag_first + at, start - at);
            }
            at = start + count;
        }
        if at < ag_len {
            runs.mark_run(ag_first + at, ag_len - at);
        }
    }
    runs.finish();

    map.set_used(0);
    if block_count > 0 {
        map.set_used(block_count - 1);
    }
    Ok(Some(map))
}

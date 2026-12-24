//! Reading what a Btrfs file system has allocated on its device.
//!
//! Btrfs hands out space in two steps: the device is cut into **chunks**, and
//! extents are allocated inside them. This reader works at chunk level on
//! purpose. Whatever lies outside every chunk has never been given to the file
//! system's extent allocator and holds nothing; whatever lies inside one is
//! copied whole, including its free space. That is coarser than following the
//! extent tree, and much harder to get wrong: fsync'd data and the log tree of
//! a file system that was not unmounted cleanly are inside chunks too, so no
//! question of a dirty state arises.
//!
//! The chunk tree lists the chunks; its own blocks live in the system chunks,
//! whose mapping the superblock carries in full. Everything is checked
//! (CRC-32C on the superblock and on every tree block), and in the end the
//! lengths of the stripes on this device must add up to exactly the number the
//! superblock gives for the space allocated to it. Any mismatch means the
//! whole device is read.
//!
//! Only a single-device file system with CRC-32C checksums and the `single` or
//! `DUP` profile is understood. A member of a multi-device file system is read
//! in full.

use super::crc32c::crc32c;
use super::{ReadAt, UsedMap};
use crate::error::Result;

const SUPER_AT: u64 = 0x1_0000;
const SUPER_LEN: usize = 4096;
const MAGIC: &[u8; 8] = b"_BHRfS_M";
/// Further copies of the superblock, always kept.
const SUPER_MIRRORS: [u64; 2] = [64 * 1024 * 1024, 256 * 1024 * 1024 * 1024];
/// The reserved area in front of the first chunk, which holds boot code and
/// the primary superblock.
const RESERVED_HEAD: u64 = 1024 * 1024;

const HEADER_LEN: usize = 101;
const KEY_LEN: usize = 17;
const CHUNK_ITEM_KEY: u8 = 228;
const FIRST_CHUNK_OBJECTID: u64 = 256;
const CHUNK_TREE_OBJECTID: u64 = 3;

/// Block group profile bits other than `single`.
const PROFILE_MASK: u64 = 0x8 | 0x10 | 0x20 | 0x40 | 0x80 | 0x100 | 0x200 | 0x400;
const PROFILE_DUP: u64 = 0x20;

/// Incompatible features that do not change where data lives on a single
/// device: mixed backrefs, default subvolume, mixed groups, LZO and ZSTD
/// compression, big metadata, extended irefs, skinny metadata, no holes,
/// metadata UUID. RAID5/6, zoned, extent-tree-v2 and whatever comes later are
/// refused.
const INCOMPAT_OK: u64 = 0x1 | 0x2 | 0x4 | 0x8 | 0x10 | 0x20 | 0x40 | 0x100 | 0x200 | 0x400;
const INCOMPAT_METADATA_UUID: u64 = 0x400;

fn le16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(b[at..at + 2].try_into().unwrap())
}
fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}
fn le64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

#[derive(Debug, Clone)]
struct Stripe {
    devid: u64,
    offset: u64,
}

#[derive(Debug, Clone)]
struct Chunk {
    logical: u64,
    length: u64,
    profile: u64,
    stripes: Vec<Stripe>,
}

/// A chunk item at the start of `b`, and how many bytes it takes.
fn parse_chunk(logical: u64, b: &[u8]) -> Option<(Chunk, usize)> {
    if b.len() < 48 {
        return None;
    }
    let length = le64(b, 0);
    let kind = le64(b, 24);
    let num = le16(b, 44) as usize;
    let size = 48 + num * 32;
    if num == 0 || num > 32 || b.len() < size || length == 0 {
        return None;
    }
    let stripes = (0..num)
        .map(|i| Stripe {
            devid: le64(b, 48 + i * 32),
            offset: le64(b, 48 + i * 32 + 8),
        })
        .collect();
    Some((
        Chunk {
            logical,
            length,
            profile: kind & PROFILE_MASK,
            stripes,
        },
        size,
    ))
}

struct Super {
    block: Vec<u8>,
    fsid: [u8; 16],
    node_size: usize,
    chunk_root: u64,
    chunk_root_level: u8,
    devid: u64,
    dev_bytes_used: u64,
    incompat: u64,
}

/// The primary superblock, checked. `None` means "do not trust this".
fn read_super(src: &mut dyn ReadAt) -> Result<Option<Super>> {
    if src.size() < SUPER_AT + SUPER_LEN as u64 {
        return Ok(None);
    }
    let mut b = vec![0u8; SUPER_LEN];
    src.read_at(SUPER_AT, &mut b)?;
    if &b[0x40..0x48] != MAGIC {
        return Ok(None);
    }
    if le16(&b, 0xC4) != 0 || crc32c(&b[32..]) != le32(&b, 0) || le64(&b, 0x30) != SUPER_AT {
        return Ok(None);
    }
    let flags = le64(&b, 0x38);
    let incompat = le64(&b, 0xBC);
    let total_bytes = le64(&b, 0x70);
    let num_devices = le64(&b, 0x88);
    let node_size = le32(&b, 0x94) as usize;
    let dev_total = le64(&b, 0xD1);
    // Flag bit 0 is "written"; seeding, metadump, a changing fsid and the error
    // flag are all reasons not to interpret anything.
    if flags & !1 != 0 || incompat & !INCOMPAT_OK != 0 || num_devices != 1 {
        return Ok(None);
    }
    if total_bytes > src.size() || dev_total > src.size() {
        return Ok(None);
    }
    if !(4096..=65536).contains(&node_size) || !node_size.is_power_of_two() {
        return Ok(None);
    }
    let mut fsid = [0u8; 16];
    fsid.copy_from_slice(&b[0x20..0x30]);
    Ok(Some(Super {
        fsid,
        node_size,
        chunk_root: le64(&b, 0x58),
        chunk_root_level: b[0xC7],
        devid: le64(&b, 0xC9),
        dev_bytes_used: le64(&b, 0xD9),
        incompat,
        block: b,
    }))
}

/// The system chunks the superblock lists, which is where the chunk tree is.
fn system_chunks(sb: &Super) -> Option<Vec<Chunk>> {
    let len = le32(&sb.block, 0xA0) as usize;
    let array = sb.block.get(0x32B..0x32B + len)?;
    let mut out = Vec::new();
    let mut at = 0;
    while at < array.len() {
        let key = array.get(at..at + KEY_LEN)?;
        if key[8] != CHUNK_ITEM_KEY {
            return None;
        }
        let (chunk, used) = parse_chunk(le64(key, 9), array.get(at + KEY_LEN..)?)?;
        out.push(chunk);
        at += KEY_LEN + used;
    }
    (!out.is_empty()).then_some(out)
}

/// Where a logical address of a tree block is on the device.
fn physical(system: &[Chunk], sb: &Super, logical: u64) -> Option<u64> {
    let c = system
        .iter()
        .find(|c| logical >= c.logical && logical + sb.node_size as u64 <= c.logical + c.length)?;
    if c.profile != 0 && c.profile != PROFILE_DUP {
        return None;
    }
    let stripe = c.stripes.iter().find(|s| s.devid == sb.devid)?;
    Some(stripe.offset + (logical - c.logical))
}

/// Walk the chunk tree and collect every chunk. `None` on any surprise.
fn chunk_tree(src: &mut dyn ReadAt, sb: &Super, system: &[Chunk]) -> Result<Option<Vec<Chunk>>> {
    let mut out = Vec::new();
    // (logical address, expected level)
    let mut todo = vec![(sb.chunk_root, sb.chunk_root_level)];
    let mut blk = vec![0u8; sb.node_size];
    let mut visited = 0u32;
    while let Some((logical, level)) = todo.pop() {
        visited += 1;
        if level > 7 || visited > 100_000 {
            return Ok(None);
        }
        let Some(at) = physical(system, sb, logical) else {
            return Ok(None);
        };
        if at.saturating_add(sb.node_size as u64) > src.size() {
            return Ok(None);
        }
        src.read_at(at, &mut blk)?;
        if crc32c(&blk[32..]) != le32(&blk, 0)
            || le64(&blk, 0x30) != logical
            || (sb.incompat & INCOMPAT_METADATA_UUID == 0 && blk[0x20..0x30] != sb.fsid)
            || le64(&blk, 0x58) != CHUNK_TREE_OBJECTID
            || blk[0x64] != level
        {
            return Ok(None);
        }
        let n = le32(&blk, 0x60) as usize;
        let each = if level == 0 { 25 } else { 33 };
        if n > (sb.node_size - HEADER_LEN) / each {
            return Ok(None);
        }
        for i in 0..n {
            let item = HEADER_LEN + i * each;
            if level > 0 {
                todo.push((le64(&blk, item + KEY_LEN), level - 1));
                continue;
            }
            let objectid = le64(&blk, item);
            let kind = blk[item + 8];
            if objectid != FIRST_CHUNK_OBJECTID || kind != CHUNK_ITEM_KEY {
                continue; // device items live here too
            }
            let offset = le32(&blk, item + KEY_LEN) as usize + HEADER_LEN;
            let size = le32(&blk, item + KEY_LEN + 4) as usize;
            let Some(data) = blk.get(offset..offset + size) else {
                return Ok(None);
            };
            match parse_chunk(le64(&blk, item + 9), data) {
                Some((c, used)) if used == size => out.push(c),
                _ => return Ok(None),
            }
        }
    }
    Ok(Some(out))
}

/// Build a used-block map from the chunks on this device.
pub fn used_map(src: &mut dyn ReadAt, image_block_size: u64) -> Result<Option<UsedMap>> {
    let Some(sb) = read_super(src)? else {
        return Ok(None);
    };
    let Some(system) = system_chunks(&sb) else {
        return Ok(None);
    };
    let Some(chunks) = chunk_tree(src, &sb, &system)? else {
        return Ok(None);
    };

    let size = src.size();
    let block_count = size.div_ceil(image_block_size);
    let mut map = UsedMap::empty(block_count);
    let mut on_device = 0u64;
    for c in &chunks {
        let want = match c.profile {
            0 => 1,
            PROFILE_DUP => 2,
            _ => return Ok(None),
        };
        if c.stripes.len() != want {
            return Ok(None);
        }
        for s in &c.stripes {
            if s.devid != sb.devid {
                return Ok(None);
            }
            match s.offset.checked_add(c.length) {
                Some(end) if end <= size => {}
                _ => return Ok(None),
            }
            on_device += c.length;
            map.set_range_used(s.offset, c.length, image_block_size);
        }
    }
    // The superblock's own count of what is allocated on this device: if the
    // chunk tree and it disagree, something was not understood.
    if chunks.is_empty() || on_device != sb.dev_bytes_used {
        return Ok(None);
    }

    map.set_range_used(0, RESERVED_HEAD.min(size), image_block_size);
    for m in SUPER_MIRRORS {
        if m.saturating_add(SUPER_LEN as u64) <= size {
            map.set_range_used(m, SUPER_LEN as u64, image_block_size);
        }
    }
    map.set_used(0);
    if block_count > 0 {
        map.set_used(block_count - 1);
    }
    Ok(Some(map))
}

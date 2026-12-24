//! Directories and file contents on ext2/3/4.

use super::MAX_DIR_BYTES;
use super::{num, push_extent, read_inside, Content, FileData, Files, Handle, Node, NodeKind};
use crate::error::{Error, Result};
use crate::fsmap::ext::{journal_needs_replay, read_gdt, read_geometry, ExtGeometry};
use crate::fsmap::ReadAt;

const ROOT_INODE: u64 = 2;
const ENCRYPTED: u64 = 0x800;
const EXTENTS: u64 = 0x8_0000;
const INLINE_DATA: u64 = 0x1000_0000;

pub(super) struct Ext {
    geo: ExtGeometry,
    gdt: Vec<u8>,
}

fn damaged(what: &str) -> Error {
    Error::other(format!("the ext file system is damaged: {what}"))
}

impl Ext {
    pub(super) fn open(src: &mut dyn ReadAt, warnings: &mut Vec<String>) -> Result<Self> {
        let geo = read_geometry(src)?;
        if geo.inodes_per_group == 0 {
            return Err(damaged("no inodes"));
        }
        let gdt = read_gdt(src, &geo)?.ok_or_else(|| damaged("the group table"))?;
        if journal_needs_replay(src, &geo, &gdt)? {
            warnings.push(
                "the file system was not cleanly unmounted: its journal holds changes that \
                 are not applied here, so the newest changes may be missing or incomplete"
                    .to_string(),
            );
        }
        Ok(Ext { geo, gdt })
    }

    fn inode(&self, src: &mut dyn ReadAt, n: u64) -> Result<Vec<u8>> {
        let g = &self.geo;
        let group = n.wrapping_sub(1) / g.inodes_per_group;
        if n == 0 || group >= g.group_count {
            return Err(damaged("an inode number"));
        }
        let d = &self.gdt[group as usize * g.desc_size..];
        let mut table = num(d, 8, 4)?;
        if g.desc_size >= 64 {
            table |= num(d, 0x28, 4)? << 32;
        }
        let at = table
            .checked_mul(g.block_size)
            .and_then(|t| t.checked_add((n - 1) % g.inodes_per_group * g.inode_size))
            .ok_or_else(|| damaged("an inode table"))?;
        let mut b = vec![0u8; g.inode_size as usize];
        read_inside(src, at, &mut b)?;
        Ok(b)
    }

    fn at(&self, block: u64) -> Result<u64> {
        if block >= self.geo.blocks_count {
            return Err(damaged("a block number"));
        }
        Ok(block * self.geo.block_size)
    }

    fn block(&self, src: &mut dyn ReadAt, block: u64) -> Result<Vec<u8>> {
        let mut b = vec![0u8; self.geo.block_size as usize];
        read_inside(src, self.at(block)?, &mut b)?;
        Ok(b)
    }

    /// The contents of an inode, whatever it is.
    fn contents(&self, src: &mut dyn ReadAt, inode: &[u8]) -> Result<FileData> {
        let flags = num(inode, 0x20, 4)?;
        if flags & ENCRYPTED != 0 {
            return Err(Error::other("encrypted (fscrypt); its key is not here"));
        }
        let size = num(inode, 4, 4)? | (num(inode, 0x6C, 4)? << 32);
        let map = &inode[0x28..0x28 + 60];
        let content = if flags & INLINE_DATA != 0 {
            let mut b = map.to_vec();
            b.extend(inline_rest(inode)?);
            if (b.len() as u64) < size {
                return Err(damaged("a file kept in its inode"));
            }
            Content::Inline(b)
        } else {
            let bs = self.geo.block_size;
            let mut runs = Runs {
                extents: Vec::new(),
                next: 0,
                end: size.div_ceil(bs),
                bs,
            };
            if flags & EXTENTS != 0 {
                self.extent_node(src, map, None, &mut runs)?;
            } else {
                for i in 0..12 {
                    self.pointer(src, num(map, i * 4, 4)?, 0, &mut runs)?;
                }
                for level in 1..=3 {
                    self.pointer(src, num(map, 44 + level * 4, 4)?, level, &mut runs)?;
                }
            }
            if runs.next < runs.end {
                let end = runs.end;
                runs.add(end - 1, 1, None, false)?;
            }
            Content::Extents(runs.extents)
        };
        Ok(FileData {
            size,
            valid: size,
            content,
        })
    }

    fn extent_node(
        &self,
        src: &mut dyn ReadAt,
        b: &[u8],
        expect_depth: Option<u64>,
        runs: &mut Runs,
    ) -> Result<()> {
        let entries = num(b, 2, 2)? as usize;
        let depth = num(b, 6, 2)?;
        if num(b, 0, 2)? != 0xF30A || depth > 5 || expect_depth.is_some_and(|d| d != depth) {
            return Err(damaged("an extent tree"));
        }
        for i in 0..entries {
            let e = 12 + i * 12;
            let first = num(b, e, 4)?;
            if depth == 0 {
                let len = num(b, e + 4, 2)?;
                let (len, unwritten) = if len > 32768 {
                    (len - 32768, true)
                } else {
                    (len, false)
                };
                let start = num(b, e + 8, 4)? | (num(b, e + 6, 2)? << 32);
                if start + len > self.geo.blocks_count {
                    return Err(damaged("an extent"));
                }
                runs.add(first, len, Some(start * self.geo.block_size), unwritten)?;
            } else {
                let child = num(b, e + 4, 4)? | (num(b, e + 8, 2)? << 32);
                let child = self.block(src, child)?;
                self.extent_node(src, &child, Some(depth - 1), runs)?;
            }
        }
        Ok(())
    }

    /// Follow an old-style block pointer, `level` tables above the data.
    fn pointer(
        &self,
        src: &mut dyn ReadAt,
        block: u64,
        level: usize,
        runs: &mut Runs,
    ) -> Result<()> {
        if runs.next >= runs.end {
            return Ok(());
        }
        let per_table = self.geo.block_size / 4;
        if block == 0 {
            let span = per_table.pow(level as u32).min(runs.end - runs.next);
            let next = runs.next;
            return runs.add(next, span, None, false);
        }
        if level == 0 {
            let at = self.at(block)?;
            let next = runs.next;
            return runs.add(next, 1, Some(at), false);
        }
        let table = self.block(src, block)?;
        for i in 0..per_table as usize {
            self.pointer(src, num(&table, i * 4, 4)?, level - 1, runs)?;
        }
        Ok(())
    }

    fn describe(&self, inode: &[u8]) -> Result<(NodeKind, u64, i64)> {
        let mode = num(inode, 0, 2)?;
        let kind = match mode >> 12 {
            4 => NodeKind::Dir,
            8 => NodeKind::File,
            10 => NodeKind::Link(String::new()),
            _ => NodeKind::Special,
        };
        let size = num(inode, 4, 4)? | (num(inode, 0x6C, 4)? << 32);
        Ok((kind, size, num(inode, 0x10, 4)? as u32 as i32 as i64))
    }

    fn number(node: &Node) -> u64 {
        match node.handle {
            Handle::Number(n) => n,
            _ => unreachable!("not a node of this volume"),
        }
    }
}

/// Collects a file's extents in order, filling gaps with holes.
struct Runs {
    extents: Vec<super::Extent>,
    /// The next block of the file.
    next: u64,
    /// Blocks the size asks for.
    end: u64,
    bs: u64,
}

impl Runs {
    fn add(&mut self, first: u64, len: u64, at: Option<u64>, unwritten: bool) -> Result<()> {
        if first < self.next {
            return Err(damaged("extents out of order"));
        }
        push_extent(
            &mut self.extents,
            None,
            (first - self.next) * self.bs,
            false,
        );
        push_extent(&mut self.extents, at, len * self.bs, unwritten);
        self.next = first + len;
        Ok(())
    }
}

/// The part of an inline file that did not fit in the block map: the extended
/// attribute `system.data` behind the inode's fixed fields.
fn inline_rest(inode: &[u8]) -> Result<Vec<u8>> {
    if inode.len() <= 128 + 4 {
        return Ok(Vec::new());
    }
    let head = 128 + num(inode, 128, 2)? as usize;
    if inode.len() < head + 4 || num(inode, head, 4)? != 0xEA02_0000 {
        return Ok(Vec::new());
    }
    let base = head + 4;
    let mut at = base;
    while at + 16 <= inode.len() && num(inode, at, 4)? != 0 {
        let name_len = inode[at] as usize;
        let name = inode.get(at + 16..at + 16 + name_len);
        if inode[at + 1] == 7 && name == Some(b"data") {
            let from = base + num(inode, at + 2, 2)? as usize;
            let len = num(inode, at + 8, 4)? as usize;
            return inode
                .get(from..from.saturating_add(len))
                .map(<[u8]>::to_vec)
                .ok_or_else(|| damaged("a file kept in its inode"));
        }
        at += (16 + name_len).next_multiple_of(4);
    }
    Ok(Vec::new())
}

/// The entries in one block of a directory.
fn dir_entries(b: &[u8], out: &mut Vec<(String, u64, u8)>) -> Result<()> {
    let mut at = 0usize;
    while at + 8 <= b.len() {
        let inode = num(b, at, 4)?;
        let len = match num(b, at + 4, 2)? as usize {
            0 | 0xFFFF => b.len() - at, // a block of 64 KiB
            n => n,
        };
        let name_len = b[at + 6] as usize;
        if len < 8 || at + len > b.len() {
            return Err(damaged("a directory entry"));
        }
        if inode != 0 {
            let name = b
                .get(at + 8..at + 8 + name_len)
                .ok_or_else(|| damaged("a directory entry"))?;
            let name = String::from_utf8_lossy(name).into_owned();
            if name != "." && name != ".." && !name.is_empty() {
                out.push((name, inode, b[at + 7]));
            }
        }
        at += len;
    }
    Ok(())
}

impl Files for Ext {
    fn root(&self) -> Handle {
        Handle::Number(ROOT_INODE)
    }

    fn list(&mut self, src: &mut dyn ReadAt, dir: &Node) -> Result<Vec<Node>> {
        let inode = self.inode(src, Self::number(dir))?;
        let data = self.contents(src, &inode)?;
        let mut found = Vec::new();
        if let Content::Inline(b) = &data.content {
            // The parent's number, then entries; the rest is a block of its own.
            dir_entries(&b[4..60], &mut found)?;
            dir_entries(
                &b[60..data.size.clamp(60, b.len() as u64) as usize],
                &mut found,
            )?;
        } else {
            let bytes = data.to_vec(src, MAX_DIR_BYTES)?;
            for block in bytes.chunks(self.geo.block_size as usize) {
                dir_entries(block, &mut found)?;
            }
        }
        let mut out = Vec::with_capacity(found.len());
        for (name, number, ty) in found {
            let mut node = Node {
                name,
                kind: match ty {
                    1 => NodeKind::File,
                    2 => NodeKind::Dir,
                    7 => NodeKind::Link(String::new()),
                    _ => NodeKind::Special,
                },
                size: 0,
                modified: None,
                internal: false,
                handle: Handle::Number(number),
            };
            if ty == 0 {
                // The directory does not record what its entries are.
                node.kind = self.describe(&self.inode(src, number)?)?.0;
            }
            out.push(node);
        }
        Ok(out)
    }

    fn data(&mut self, src: &mut dyn ReadAt, file: &Node) -> Result<FileData> {
        let inode = self.inode(src, Self::number(file))?;
        self.contents(src, &inode)
    }

    fn stat(&mut self, src: &mut dyn ReadAt, node: &Node) -> Result<Node> {
        let inode = self.inode(src, Self::number(node))?;
        let (mut kind, size, modified) = self.describe(&inode)?;
        if let NodeKind::Link(target) = &mut kind {
            // Short targets sit where the block map would be.
            let fast = size < 60 && num(&inode, 0x20, 4)? & (EXTENTS | INLINE_DATA) == 0;
            let bytes = if fast {
                inode[0x28..0x28 + size as usize].to_vec()
            } else {
                self.contents(src, &inode)?.to_vec(src, 1 << 16)?
            };
            *target = String::from_utf8_lossy(&bytes).into_owned();
        }
        Ok(Node {
            kind,
            size,
            modified: Some(modified),
            ..node.clone()
        })
    }

    fn links(&mut self, src: &mut dyn ReadAt, node: &Node) -> Result<u64> {
        num(&self.inode(src, Self::number(node))?, 0x1A, 2)
    }
}

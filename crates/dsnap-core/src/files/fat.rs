//! Directories and file contents on FAT12/16/32.

use super::{dos_time, num, push_extent, read_inside, Content, Extent, FileData, Files};
use super::{Handle, Node, NodeKind, MAX_DIR_BYTES};
use crate::error::{Error, Result};
use crate::fsmap::fat::{read_geometry, FatGeometry, FatType};
use crate::fsmap::ReadAt;

pub(super) struct Fat {
    geo: FatGeometry,
    table: Table,
    root: Handle,
}

/// The allocation table, read a piece at a time.
pub(super) struct Table {
    pub start: u64,
    pub fat_type: FatType,
    pub cluster_count: u64,
    pub cluster_size: u64,
    /// Offset of cluster 2.
    pub data_start: u64,
    pub exfat: bool,
    piece: Vec<u8>,
    piece_at: Option<u64>,
}

fn damaged(what: &str) -> Error {
    Error::other(format!("the FAT volume is damaged: {what}"))
}

impl Table {
    const PIECE: u64 = 1 << 16;

    pub fn new(
        start: u64,
        fat_type: FatType,
        cluster_count: u64,
        cluster_size: u64,
        data_start: u64,
        exfat: bool,
    ) -> Self {
        Table {
            start,
            fat_type,
            cluster_count,
            cluster_size,
            data_start,
            exfat,
            piece: Vec::new(),
            piece_at: None,
        }
    }

    fn byte(&mut self, src: &mut dyn ReadAt, at: u64) -> Result<u64> {
        let piece = at / Self::PIECE;
        if self.piece_at != Some(piece) {
            self.piece.resize(Self::PIECE as usize, 0);
            src.read_at(self.start + piece * Self::PIECE, &mut self.piece)?;
            self.piece_at = Some(piece);
        }
        Ok(self.piece[(at % Self::PIECE) as usize] as u64)
    }

    /// The cluster behind `n`, `None` at the end of the chain.
    fn next(&mut self, src: &mut dyn ReadAt, n: u64) -> Result<Option<u64>> {
        let (at, width) = match self.fat_type {
            FatType::Fat12 => (n * 3 / 2, 2),
            FatType::Fat16 => (n * 2, 2),
            FatType::Fat32 => (n * 4, 4),
        };
        let mut v = 0;
        for i in 0..width {
            v |= self.byte(src, at + i)? << (8 * i);
        }
        let (v, end) = match self.fat_type {
            FatType::Fat12 => (if n % 2 == 0 { v & 0xFFF } else { v >> 4 }, 0xFF8),
            FatType::Fat16 => (v, 0xFFF8),
            FatType::Fat32 if self.exfat => (v, 0xFFFF_FFF8),
            FatType::Fat32 => (v & 0x0FFF_FFFF, 0x0FFF_FFF8),
        };
        if v >= end {
            return Ok(None);
        }
        if self.offset(v).is_none() {
            return Err(damaged("a chain leads nowhere"));
        }
        Ok(Some(v))
    }

    pub fn offset(&self, cluster: u64) -> Option<u64> {
        (2..self.cluster_count + 2)
            .contains(&cluster)
            .then(|| self.data_start + (cluster - 2) * self.cluster_size)
    }

    /// Follow a chain. With `size` it has to be long enough and is followed
    /// no further; without, it is followed to its end.
    pub fn chain(
        &mut self,
        src: &mut dyn ReadAt,
        first: u64,
        size: Option<u64>,
    ) -> Result<Vec<Extent>> {
        let mut out = Vec::new();
        let mut total = 0u64;
        let mut at = (size != Some(0)).then_some(first);
        while let Some(n) = at {
            let off = self.offset(n).ok_or_else(|| damaged("a cluster number"))?;
            push_extent(&mut out, Some(off), self.cluster_size, false);
            total += self.cluster_size;
            if size.is_some_and(|s| total >= s) {
                return Ok(out);
            }
            if total / self.cluster_size > self.cluster_count
                || (size.is_none() && total > MAX_DIR_BYTES)
            {
                return Err(damaged("a chain without an end"));
            }
            at = self.next(src, n)?;
        }
        if size.is_some_and(|s| total < s) {
            return Err(damaged("a file is longer than its chain"));
        }
        Ok(out)
    }
}

impl Fat {
    pub(super) fn open(src: &mut dyn ReadAt) -> Result<Self> {
        let geo = read_geometry(src).ok_or_else(|| damaged("the boot sector"))?;
        let root = if geo.fat_type == FatType::Fat32 {
            let mut b = [0u8; 4];
            src.read_at(44, &mut b)?;
            Handle::Chain((u32::from_le_bytes(b) & 0x0FFF_FFFF) as u64)
        } else {
            Handle::FixedRoot
        };
        Ok(Fat {
            geo,
            table: Table::new(
                geo.fat_start,
                geo.fat_type,
                geo.cluster_count,
                geo.cluster_size,
                geo.data_start,
                false,
            ),
            root,
        })
    }

    fn dir_bytes(&mut self, src: &mut dyn ReadAt, dir: Handle) -> Result<Vec<u8>> {
        match dir {
            Handle::FixedRoot => {
                let mut b = [0u8; 2];
                src.read_at(17, &mut b)?;
                // It ends where the data begins, rounded to whole sectors.
                let bytes = u16::from_le_bytes(b) as u64 * 32;
                let room = bytes.next_multiple_of(self.geo.bytes_per_sector);
                let mut out = vec![0u8; bytes as usize];
                read_inside(src, self.geo.data_start - room, &mut out)?;
                Ok(out)
            }
            Handle::Chain(first) => {
                let extents = self.table.chain(src, first, None)?;
                let size = extents.iter().map(|x| x.len).sum();
                FileData {
                    size,
                    valid: size,
                    content: Content::Extents(extents),
                }
                .to_vec(src, MAX_DIR_BYTES)
            }
            _ => unreachable!("not a node of this volume"),
        }
    }
}

/// The checksum of a short name, which ties long-name entries to it.
fn checksum(short: &[u8]) -> u8 {
    short
        .iter()
        .fold(0u8, |s, &b| s.rotate_right(1).wrapping_add(b))
}

fn short_name(e: &[u8]) -> String {
    let part = |b: &[u8], lower: bool| -> String {
        let s: String = b
            .iter()
            .enumerate()
            // 0x05 stands for 0xE5, which would mean "deleted".
            .map(|(i, &c)| if i == 0 && c == 5 { 0xE5 } else { c })
            .map(|c| if c < 0x80 { c as char } else { '\u{FFFD}' })
            .collect();
        let s = s.trim_end_matches(' ');
        if lower {
            s.to_lowercase()
        } else {
            s.to_string()
        }
    };
    // Windows notes an all-lowercase name in two bits instead of a long name.
    let base = part(&e[..8], e[12] & 0x08 != 0);
    let ext = part(&e[8..11], e[12] & 0x10 != 0);
    if ext.is_empty() {
        base
    } else {
        format!("{base}.{ext}")
    }
}

impl Files for Fat {
    fn root(&self) -> Handle {
        self.root
    }

    fn list(&mut self, src: &mut dyn ReadAt, dir: &Node) -> Result<Vec<Node>> {
        let bytes = self.dir_bytes(src, dir.handle)?;
        let mut out = Vec::new();
        // The long name being collected: its units, the checksum, and the
        // number of the piece that must come next.
        let mut long: Option<(Vec<u16>, u8, u8)> = None;
        for e in bytes.chunks_exact(32) {
            if e[0] == 0 {
                break;
            }
            if e[0] == 0xE5 {
                long = None;
                continue;
            }
            if e[11] & 0x3F == 0x0F {
                let n = e[0] & 0x1F;
                let units: Vec<u16> = [1..11usize, 14..26, 28..32]
                    .into_iter()
                    .flat_map(|r| e[r].chunks_exact(2))
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect();
                long = match long.take() {
                    _ if e[0] & 0x40 != 0 && n > 0 => Some((units, e[13], n - 1)),
                    Some((mut all, sum, want)) if want == n && n > 0 && sum == e[13] => {
                        all.splice(0..0, units);
                        Some((all, sum, n - 1))
                    }
                    _ => None,
                };
                continue;
            }
            let named = long.take();
            if e[11] & 0x08 != 0 {
                continue; // the volume label
            }
            let name = match named {
                Some((units, sum, 0)) if sum == checksum(&e[..11]) => {
                    let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
                    String::from_utf16_lossy(&units[..end])
                }
                _ => short_name(e),
            };
            if name == "." || name == ".." {
                continue;
            }
            let mut first = num(e, 26, 2)?;
            if self.geo.fat_type == FatType::Fat32 {
                first |= (num(e, 20, 2)? & 0x0FFF) << 16;
            }
            let is_dir = e[11] & 0x10 != 0;
            out.push(Node {
                name,
                kind: if is_dir {
                    NodeKind::Dir
                } else {
                    NodeKind::File
                },
                size: num(e, 28, 4)?,
                modified: dos_time(num(e, 24, 2)?, num(e, 22, 2)?, None),
                internal: false,
                handle: Handle::Chain(first),
            });
        }
        Ok(out)
    }

    fn data(&mut self, src: &mut dyn ReadAt, file: &Node) -> Result<FileData> {
        let Handle::Chain(first) = file.handle else {
            unreachable!("not a node of this volume");
        };
        Ok(FileData {
            size: file.size,
            valid: file.size,
            content: Content::Extents(self.table.chain(src, first, Some(file.size))?),
        })
    }
}

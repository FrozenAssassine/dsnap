//! Directories and file contents on exFAT.

use super::fat::Table;
use super::MAX_DIR_BYTES;
use super::{dos_time, num, Content, Extent, FileData, Files, Handle, Node, NodeKind};
use crate::error::{Error, Result};
use crate::fsmap::exfat::read_geometry;
use crate::fsmap::fat::FatType;
use crate::fsmap::ReadAt;

pub(super) struct ExFat {
    table: Table,
    root: u64,
}

fn damaged(what: &str) -> Error {
    Error::other(format!("the exFAT volume is damaged: {what}"))
}

impl ExFat {
    pub(super) fn open(src: &mut dyn ReadAt) -> Result<Self> {
        let g = read_geometry(src).ok_or_else(|| damaged("the boot sector"))?;
        Ok(ExFat {
            table: Table::new(
                g.fat_start,
                FatType::Fat32,
                g.cluster_count,
                g.cluster_size,
                g.heap_start,
                true,
            ),
            root: g.root_cluster,
        })
    }

    /// `size` is `None` for the root directory, which has none recorded.
    fn extents(
        &mut self,
        src: &mut dyn ReadAt,
        first: u64,
        size: Option<u64>,
        contiguous: bool,
    ) -> Result<Vec<Extent>> {
        let Some(bytes) = size.filter(|_| contiguous) else {
            return self.table.chain(src, first, size);
        };
        if bytes == 0 {
            return Ok(Vec::new());
        }
        let clusters = bytes.div_ceil(self.table.cluster_size);
        let last = first.saturating_add(clusters - 1);
        match (self.table.offset(first), self.table.offset(last)) {
            (Some(at), Some(_)) => Ok(vec![Extent {
                at: Some(at),
                len: clusters * self.table.cluster_size,
                unwritten: false,
            }]),
            _ => Err(damaged("a file lies outside the volume")),
        }
    }
}

impl Files for ExFat {
    fn root(&self) -> Handle {
        Handle::Chain(self.root)
    }

    fn list(&mut self, src: &mut dyn ReadAt, dir: &Node) -> Result<Vec<Node>> {
        let extents = match dir.handle {
            Handle::Chain(first) => self.extents(src, first, None, false)?,
            Handle::Stream {
                first, contiguous, ..
            } => self.extents(src, first, Some(dir.size), contiguous)?,
            _ => unreachable!("not a node of this volume"),
        };
        let size = extents.iter().map(|x| x.len).sum();
        let bytes = FileData {
            size,
            valid: size,
            content: Content::Extents(extents),
        }
        .to_vec(src, MAX_DIR_BYTES)?;
        let entries: Vec<&[u8]> = bytes.chunks_exact(32).collect();

        let mut out = Vec::new();
        let mut i = 0;
        while i < entries.len() {
            let e = entries[i];
            i += 1;
            if e[0] == 0 {
                break;
            }
            if e[0] != 0x85 {
                continue;
            }
            // A file: this entry, one for its contents, then its name.
            let more = e[1] as usize;
            let set = entries
                .get(i..i + more)
                .ok_or_else(|| damaged("a directory entry"))?;
            let Some(stream) = set.first().filter(|s| s[0] == 0xC0) else {
                continue;
            };
            i += more;
            let units: Vec<u16> = set[1..]
                .iter()
                .filter(|s| s[0] == 0xC1)
                .flat_map(|s| s[2..].chunks_exact(2))
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .take(stream[3] as usize)
                .collect();
            let is_dir = num(e, 4, 2)? & 0x10 != 0;
            // Quarter hours in seven bits, valid when the eighth is set.
            let zone = (e[23] & 0x80 != 0).then(|| {
                let quarters = ((e[23] << 1) as i8 >> 1) as i32;
                time::UtcOffset::from_whole_seconds(quarters * 900).ok()
            });
            let stamp = num(e, 12, 4)?;
            out.push(Node {
                name: String::from_utf16_lossy(&units),
                kind: if is_dir {
                    NodeKind::Dir
                } else {
                    NodeKind::File
                },
                size: num(stream, 24, 8)?,
                modified: dos_time(stamp >> 16, stamp & 0xFFFF, zone.flatten()),
                internal: false,
                handle: Handle::Stream {
                    first: num(stream, 20, 4)?,
                    valid: num(stream, 8, 8)?,
                    contiguous: stream[1] & 2 != 0,
                },
            });
        }
        Ok(out)
    }

    fn data(&mut self, src: &mut dyn ReadAt, file: &Node) -> Result<FileData> {
        let Handle::Stream {
            first,
            valid,
            contiguous,
        } = file.handle
        else {
            unreachable!("not a node of this volume");
        };
        Ok(FileData {
            size: file.size,
            valid,
            content: Content::Extents(self.extents(src, first, Some(file.size), contiguous)?),
        })
    }
}

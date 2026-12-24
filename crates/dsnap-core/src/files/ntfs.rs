//! Directories and file contents on NTFS.

use super::MAX_DIR_BYTES;
use super::{num, push_extent, Content, Extent, FileData, Files, Handle, Node, NodeKind};
use crate::error::{Error, Result};
use crate::fsmap::ntfs::{apply_fixups, parse_runlist, read_geometry, NtfsGeometry, Run};
use crate::fsmap::ReadAt;
use std::collections::{BTreeSet, HashSet};

const STANDARD_INFORMATION: u64 = 0x10;
const ATTRIBUTE_LIST: u64 = 0x20;
const FILE_NAME: u64 = 0x30;
const DATA: u64 = 0x80;
const INDEX_ROOT: u64 = 0x90;
const INDEX_ALLOCATION: u64 = 0xA0;
const REPARSE_POINT: u64 = 0xC0;
const END: u64 = 0xFFFF_FFFF;

const ROOT_RECORD: u64 = 5;
/// Records below this are the file system's own.
const FIRST_USER_RECORD: u64 = 24;
const REF_MASK: u64 = 0xFFFF_FFFF_FFFF;

const TAG_MOUNT_POINT: u64 = 0xA000_0003;
const TAG_SYMLINK: u64 = 0xA000_000C;
const TAG_WOF: u64 = 0x8000_0017;
const TAG_DEDUP: u64 = 0x8000_0013;

/// A piece of an attribute, as one MFT record holds it.
struct Piece {
    ty: u64,
    name: Vec<u16>,
    flags: u64,
    body: Body,
}

enum Body {
    Resident(Vec<u8>),
    Runs {
        start_vcn: u64,
        runs: Vec<Run>,
        real: u64,
        valid: u64,
        unit_shift: u64,
    },
}

/// An attribute put together from all its pieces.
struct Attribute {
    flags: u64,
    body: Body,
}

pub(super) struct Ntfs {
    geo: NtfsGeometry,
    mft: FileData,
}

fn damaged(what: &str) -> Error {
    Error::other(format!("the NTFS volume is damaged: {what}"))
}

/// The attributes in one record whose fixups have been undone.
fn pieces(rec: &[u8]) -> Result<Vec<Piece>> {
    let limit = (num(rec, 0x18, 4)? as usize).min(rec.len());
    let rec = &rec[..limit];
    let mut at = num(rec, 0x14, 2)? as usize;
    let mut out = Vec::new();
    while at + 8 <= limit {
        let ty = num(rec, at, 4)?;
        if ty == END {
            break;
        }
        let len = num(rec, at + 4, 4)? as usize;
        if len < 24 || at + len > limit {
            return Err(damaged("an attribute runs past its record"));
        }
        let a = &rec[at..at + len];
        let name_len = a[9] as usize;
        let name_at = num(a, 10, 2)? as usize;
        let name = (0..name_len)
            .map(|i| Ok(num(a, name_at + 2 * i, 2)? as u16))
            .collect::<Result<Vec<_>>>()?;
        let body = if a[8] == 0 {
            let n = num(a, 0x10, 4)? as usize;
            let from = num(a, 0x14, 2)? as usize;
            let v = from.checked_add(n).and_then(|end| a.get(from..end));
            Body::Resident(v.ok_or_else(|| damaged("a resident attribute"))?.to_vec())
        } else {
            let start_vcn = num(a, 0x10, 8)?;
            let run_at = num(a, 0x20, 2)? as usize;
            let list = a.get(run_at..).ok_or_else(|| damaged("a run list"))?;
            // The sizes are only kept in the first piece.
            let (real, valid) = if start_vcn == 0 {
                (num(a, 0x30, 8)?, num(a, 0x38, 8)?)
            } else {
                (0, 0)
            };
            Body::Runs {
                start_vcn,
                runs: parse_runlist(list)?,
                real,
                valid,
                unit_shift: num(a, 0x22, 2)?,
            }
        };
        out.push(Piece {
            ty,
            name,
            flags: num(a, 12, 2)?,
            body,
        });
        at += len;
    }
    Ok(out)
}

/// Put the pieces of one attribute together.
fn assemble(all: &[Piece], ty: u64, name: &str) -> Result<Option<Attribute>> {
    let mut mine: Vec<&Piece> = all
        .iter()
        .filter(|p| p.ty == ty && p.name.iter().copied().eq(name.encode_utf16()))
        .collect();
    let Some(first) = mine.first() else {
        return Ok(None);
    };
    if let Body::Resident(b) = &first.body {
        return Ok(Some(Attribute {
            flags: first.flags,
            body: Body::Resident(b.clone()),
        }));
    }
    mine.sort_by_key(|p| match &p.body {
        Body::Runs { start_vcn, .. } => *start_vcn,
        Body::Resident(_) => 0,
    });
    let mut joined: Vec<Run> = Vec::new();
    let mut vcn = 0u64;
    let mut head = None;
    for p in &mine {
        let Body::Runs {
            start_vcn,
            runs,
            real,
            valid,
            unit_shift,
        } = &p.body
        else {
            return Err(damaged("an attribute is both resident and not"));
        };
        if *start_vcn != vcn {
            return Err(damaged("part of a file's extents is missing"));
        }
        if head.is_none() {
            head = Some((p.flags, *real, *valid, *unit_shift));
        }
        for r in runs {
            vcn = vcn
                .checked_add(r.clusters)
                .ok_or_else(|| damaged("a run list"))?;
        }
        joined.extend(runs);
    }
    let (flags, real, valid, unit_shift) = head.expect("there is a first piece");
    Ok(Some(Attribute {
        flags,
        body: Body::Runs {
            start_vcn: 0,
            runs: joined,
            real,
            valid,
            unit_shift,
        },
    }))
}

impl Ntfs {
    pub(super) fn open(src: &mut dyn ReadAt) -> Result<Self> {
        let geo = read_geometry(src)?;
        if geo.cluster_size == 0 || geo.cluster_size > 2 << 20 {
            return Err(damaged("the cluster size"));
        }
        let at = geo
            .mft_lcn
            .checked_mul(geo.cluster_size)
            .ok_or_else(|| damaged("the boot sector"))?;
        // Enough of the MFT to read its own first record; what that says is
        // then enough to read the records with the rest of it.
        let mut fs = Ntfs {
            geo,
            mft: FileData {
                size: geo.mft_record_size,
                valid: geo.mft_record_size,
                content: Content::Extents(vec![Extent {
                    at: Some(at),
                    len: geo.mft_record_size,
                    unwritten: false,
                }]),
            },
        };
        let own = pieces(&fs.record(src, 0)?)?;
        let first: Vec<Piece> = own
            .into_iter()
            .filter(|p| p.ty == DATA && p.name.is_empty())
            .collect();
        let part = assemble(&first, DATA, "")?.ok_or_else(|| damaged("$MFT has no data"))?;
        let part = fs.file_data(part)?;
        // Until the whole list is known, only what is mapped can be read.
        fs.mft = part;
        let all = fs.attributes(src, 0)?;
        let whole = assemble(&all, DATA, "")?.ok_or_else(|| damaged("$MFT has no data"))?;
        fs.mft = fs.file_data(whole)?;
        Ok(fs)
    }

    /// One MFT record, checked and with its fixups undone.
    fn record(&self, src: &mut dyn ReadAt, n: u64) -> Result<Vec<u8>> {
        let size = self.geo.mft_record_size;
        let from = n
            .checked_mul(size)
            .filter(|f| f.checked_add(size).is_some_and(|e| e <= self.mft.size))
            .ok_or_else(|| damaged("a reference behind the end of the MFT"))?;
        let mut rec = vec![0u8; size as usize];
        read_part(src, &self.mft, from, &mut rec)?;
        apply_fixups(&mut rec, b"FILE")?;
        Ok(rec)
    }

    /// All attributes of a file, from its base record and the others its
    /// attribute list names.
    fn attributes(&self, src: &mut dyn ReadAt, n: u64) -> Result<Vec<Piece>> {
        let rec = self.record(src, n)?;
        if num(&rec, 0x16, 2)? & 1 == 0 {
            return Err(damaged("a file record that is not in use"));
        }
        let mut all = pieces(&rec)?;
        let list = match assemble(&all, ATTRIBUTE_LIST, "")? {
            None => return Ok(all),
            Some(Attribute {
                body: Body::Resident(b),
                ..
            }) => b,
            Some(a) => self.file_data(a)?.to_vec(src, 1 << 20)?,
        };
        let mut others = BTreeSet::new();
        let mut at = 0usize;
        while at + 26 <= list.len() {
            let len = num(&list, at + 4, 2)? as usize;
            if len < 26 {
                break;
            }
            others.insert(num(&list, at + 16, 8)? & REF_MASK);
            at += len;
        }
        others.remove(&n);
        for other in others {
            let rec = self.record(src, other)?;
            if num(&rec, 0x20, 8)? & REF_MASK != n || num(&rec, 0x16, 2)? & 1 == 0 {
                return Err(damaged("an extension record belongs to another file"));
            }
            all.extend(pieces(&rec)?);
        }
        Ok(all)
    }

    fn file_data(&self, a: Attribute) -> Result<FileData> {
        let (runs, real, valid, unit_shift) = match a.body {
            Body::Resident(b) => {
                return Ok(FileData {
                    size: b.len() as u64,
                    valid: b.len() as u64,
                    content: Content::Inline(b),
                })
            }
            Body::Runs {
                runs,
                real,
                valid,
                unit_shift,
                ..
            } => (runs, real, valid, unit_shift),
        };
        let cs = self.geo.cluster_size;
        let mut extents = Vec::new();
        for r in runs {
            let len = r
                .clusters
                .checked_mul(cs)
                .ok_or_else(|| damaged("a run list"))?;
            let at = match r.lcn {
                None => None,
                Some(l) => Some(
                    u64::try_from(l)
                        .ok()
                        .and_then(|l| l.checked_mul(cs))
                        .ok_or_else(|| damaged("a run list"))?,
                ),
            };
            push_extent(&mut extents, at, len, false);
        }
        let content = if a.flags & 0x00FF != 0 {
            let unit = cs
                .checked_shl(unit_shift as u32)
                .filter(|u| a.flags & 0xFF == 1 && unit_shift > 0 && *u <= 4 << 20)
                .ok_or_else(|| Error::other("an unknown kind of NTFS compression"))?;
            Content::Lznt1 { extents, unit }
        } else {
            Content::Extents(extents)
        };
        Ok(FileData {
            size: real,
            valid,
            content,
        })
    }

    fn number(node: &Node) -> u64 {
        match node.handle {
            Handle::Number(n) => n,
            _ => unreachable!("not a node of this volume"),
        }
    }
}

/// Read a piece out of the middle of a file.
fn read_part(src: &mut dyn ReadAt, f: &FileData, from: u64, buf: &mut [u8]) -> Result<()> {
    let Content::Extents(extents) = &f.content else {
        return Err(damaged("a system file is stored in an unusual way"));
    };
    let mut start = 0u64;
    let mut done = 0usize;
    for x in extents {
        let end = start.saturating_add(x.len);
        let want = from + done as u64;
        if want < end {
            let within = want - start;
            let n = (x.len - within).min((buf.len() - done) as u64) as usize;
            match x.at {
                Some(at) => super::read_inside(src, at + within, &mut buf[done..done + n])?,
                None => buf[done..done + n].fill(0),
            }
            done += n;
            if done == buf.len() {
                return Ok(());
            }
        }
        start = end;
    }
    Err(damaged("a reference outside a system file"))
}

/// 100 ns steps since 1601 to seconds since 1970.
fn unix_time(t: u64) -> Option<i64> {
    (t != 0).then(|| (t / 10_000_000) as i64 - 11_644_473_600)
}

/// Collects the entries of one index node, and the nodes below it.
fn index_entries(node: &[u8], out: &mut Vec<Node>, below: &mut Vec<u64>) -> Result<()> {
    let mut at = num(node, 0, 4)? as usize;
    let end = (num(node, 4, 4)? as usize).min(node.len());
    while at + 16 <= end {
        let len = num(node, at + 8, 2)? as usize;
        let flags = num(node, at + 12, 2)?;
        if len < 16 || at + len > end {
            return Err(damaged("a directory entry"));
        }
        let e = &node[at..at + len];
        if flags & 1 != 0 {
            below.push(num(e, len - 8, 8)?);
        }
        if flags & 2 != 0 {
            return Ok(());
        }
        let record = num(e, 0, 8)? & REF_MASK;
        let key = &e[16..];
        let name_len = num(key, 64, 1)? as usize;
        let namespace = num(key, 65, 1)?;
        let units = (0..name_len)
            .map(|i| Ok(num(key, 66 + 2 * i, 2)? as u16))
            .collect::<Result<Vec<_>>>()?;
        let name = String::from_utf16_lossy(&units);
        // Namespace 2 is the short 8.3 name of a file that also has a long
        // one; the root lists itself as ".".
        if namespace != 2 && name != "." {
            let attributes = num(key, 56, 4)?;
            let tag = if attributes & 0x400 != 0 {
                num(key, 60, 4)?
            } else {
                0
            };
            out.push(Node {
                name,
                kind: if tag == TAG_SYMLINK || tag == TAG_MOUNT_POINT {
                    NodeKind::Link(String::new())
                } else if attributes & 0x1000_0000 != 0 {
                    NodeKind::Dir
                } else {
                    NodeKind::File
                },
                size: num(key, 48, 8)?,
                modified: unix_time(num(key, 16, 8)?),
                internal: record < FIRST_USER_RECORD,
                handle: Handle::Number(record),
            });
        }
        at += len;
    }
    Err(damaged("a directory without an end"))
}

/// Where a symbolic link or junction points.
fn link_target(b: &[u8]) -> Result<String> {
    // Offsets count from behind the four name fields, and a symbolic link
    // has another field of flags in front of the names.
    let names = if num(b, 0, 4)? == TAG_SYMLINK { 20 } else { 16 };
    let text = |off: usize, len: usize| -> Result<String> {
        let units = (0..num(b, len, 2)? as usize / 2)
            .map(|i| Ok(num(b, names + num(b, off, 2)? as usize + 2 * i, 2)? as u16))
            .collect::<Result<Vec<_>>>()?;
        Ok(String::from_utf16_lossy(&units))
    };
    let shown = text(12, 14)?;
    if shown.is_empty() {
        text(8, 10)
    } else {
        Ok(shown)
    }
}

impl Files for Ntfs {
    fn root(&self) -> Handle {
        Handle::Number(ROOT_RECORD)
    }

    fn list(&mut self, src: &mut dyn ReadAt, dir: &Node) -> Result<Vec<Node>> {
        let all = self.attributes(src, Self::number(dir))?;
        let Some(Attribute {
            body: Body::Resident(root),
            ..
        }) = assemble(&all, INDEX_ROOT, "$I30")?
        else {
            return Err(damaged("a directory without an index"));
        };
        let block = num(&root, 8, 4)?;
        let mut out = Vec::new();
        let mut below = Vec::new();
        let head = root.get(16..).ok_or_else(|| damaged("a directory index"))?;
        index_entries(head, &mut out, &mut below)?;
        if below.is_empty() {
            return Ok(out);
        }

        if !(512..=1 << 20).contains(&block) || !block.is_power_of_two() {
            return Err(damaged("the size of directory blocks"));
        }
        let a = assemble(&all, INDEX_ALLOCATION, "$I30")?
            .ok_or_else(|| damaged("a directory without its blocks"))?;
        let file = self.file_data(a)?;
        // Nodes are numbered in clusters, or in 512 bytes when a cluster
        // holds more than one of them.
        let step = if block >= self.geo.cluster_size {
            self.geo.cluster_size
        } else {
            512
        };
        let mut seen = HashSet::new();
        while let Some(vcn) = below.pop() {
            if !seen.insert(vcn) || seen.len() as u64 * block > MAX_DIR_BYTES {
                return Err(damaged("a directory that contains itself"));
            }
            let from = vcn
                .checked_mul(step)
                .ok_or_else(|| damaged("a directory block number"))?;
            let mut b = vec![0u8; block as usize];
            read_part(src, &file, from, &mut b)?;
            apply_fixups(&mut b, b"INDX")?;
            index_entries(&b[0x18..], &mut out, &mut below)?;
        }
        Ok(out)
    }

    fn data(&mut self, src: &mut dyn ReadAt, file: &Node) -> Result<FileData> {
        let all = self.attributes(src, Self::number(file))?;
        let a = assemble(&all, DATA, "")?.ok_or_else(|| damaged("a file without data"))?;
        if a.flags & 0x4000 != 0 {
            return Err(Error::other(
                "encrypted by Windows (EFS); only its owner's Windows account can read it",
            ));
        }
        let data = self.file_data(a)?;
        // Several Windows features leave a file with holes where the
        // contents should be and keep those elsewhere.
        if let Some(a) = assemble(&all, REPARSE_POINT, "")? {
            let r = match a.body {
                Body::Resident(r) => r,
                _ => self.file_data(a)?.to_vec(src, 16 << 10)?,
            };
            let holes = match &data.content {
                Content::Inline(_) => false,
                Content::Extents(e) | Content::Lznt1 { extents: e, .. } => {
                    data.size > 0 && (e.is_empty() || e.iter().any(|x| x.at.is_none()))
                }
            };
            match num(&r, 0, 4)? {
                TAG_WOF => {
                    return Err(Error::other(
                        "compressed by Windows (CompactOS), which cannot be unpacked here",
                    ))
                }
                TAG_DEDUP => {
                    return Err(Error::other(
                        "stored by Windows data deduplication, which cannot be read here",
                    ))
                }
                // OneDrive and other cloud folders.
                tag if tag & 0xFFFF_0FFF == 0x9000_001A => {
                    let info = match assemble(&all, STANDARD_INFORMATION, "")? {
                        Some(Attribute {
                            body: Body::Resident(b),
                            ..
                        }) => num(&b, 0x20, 4)?,
                        _ => 0,
                    };
                    // Offline, recall on open, recall on data access.
                    if holes || info & 0x0044_1000 != 0 {
                        return Err(Error::other(
                            "only in the cloud: its contents were not on this computer",
                        ));
                    }
                }
                tag if holes || data.size == 0 => {
                    return Err(Error::other(format!(
                        "a special file (reparse tag {tag:#010x}) whose contents are not \
                         stored in it"
                    )))
                }
                _ => {}
            }
        }
        Ok(data)
    }

    fn stat(&mut self, src: &mut dyn ReadAt, node: &Node) -> Result<Node> {
        let mut n = node.clone();
        let all = self.attributes(src, Self::number(node))?;
        // The directory should say that this is a link, but not every driver
        // keeps that up to date.
        if let Some(Attribute {
            body: Body::Resident(b),
            ..
        }) = assemble(&all, REPARSE_POINT, "")?
        {
            if matches!(num(&b, 0, 4)?, TAG_SYMLINK | TAG_MOUNT_POINT) {
                n.kind = NodeKind::Link(link_target(&b)?);
            }
        }
        if n.kind == NodeKind::File {
            if let Some(a) = assemble(&all, DATA, "")? {
                n.size = match a.body {
                    Body::Resident(b) => b.len() as u64,
                    Body::Runs { real, .. } => real,
                };
            }
        }
        if let Some(Attribute {
            body: Body::Resident(b),
            ..
        }) = assemble(&all, STANDARD_INFORMATION, "")?
        {
            n.modified = unix_time(num(&b, 8, 8)?).or(n.modified);
        }
        Ok(n)
    }

    /// Alternate data streams, other than the note that a file was downloaded.
    fn has_more(&mut self, src: &mut dyn ReadAt, node: &Node) -> Result<bool> {
        let zone: Vec<u16> = "Zone.Identifier".encode_utf16().collect();
        let all = self.attributes(src, Self::number(node))?;
        Ok(all
            .iter()
            .any(|p| p.ty == DATA && !p.name.is_empty() && p.name != zone))
    }

    fn links(&mut self, src: &mut dyn ReadAt, node: &Node) -> Result<u64> {
        let all = self.attributes(src, Self::number(node))?;
        let mut n = 0;
        for p in all.iter().filter(|p| p.ty == FILE_NAME) {
            if let Body::Resident(b) = &p.body {
                n += u64::from(num(b, 65, 1)? != 2);
            }
        }
        Ok(n)
    }
}

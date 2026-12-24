//! Finding files inside a volume without mounting it: directories, sizes and
//! where the contents lie.
//!
//! Everything works on a [`ReadAt`], so it serves an image, a partition in
//! one and a live volume alike. It only ever reads. What is not understood is
//! refused by name -- a file whose contents would come out as zeros must
//! never look like a file that was read.

mod exfat;
mod ext;
mod fat;
mod lznt1;
mod ntfs;

use crate::error::{Error, Result};
use crate::fsmap::{self, FsKind, ReadAt};

/// Longest directory taken in; anything larger is a damaged chain.
pub(crate) const MAX_DIR_BYTES: u64 = 1 << 30;

/// Little-endian number of `n` bytes at `at`, or an error when the structure
/// ends before it.
pub(crate) fn num(b: &[u8], at: usize, n: usize) -> Result<u64> {
    let end = at.checked_add(n).filter(|&e| e <= b.len());
    let Some(end) = end else {
        return Err(Error::other("a file system structure is cut short"));
    };
    Ok(b[at..end]
        .iter()
        .rev()
        .fold(0u64, |v, &x| (v << 8) | x as u64))
}

/// What a directory entry stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeKind {
    Dir,
    File,
    /// A symbolic link or junction, with where it points if that is known.
    Link(String),
    /// Devices, sockets and the like: nothing to extract.
    Special,
}

/// How a file system finds a node again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Handle {
    /// NTFS MFT record or ext inode.
    Number(u64),
    /// FAT: the first cluster.
    Chain(u64),
    /// The fixed root directory of FAT12/16.
    FixedRoot,
    /// exFAT.
    Stream {
        first: u64,
        valid: u64,
        contiguous: bool,
    },
}

/// A file or directory.
#[derive(Debug, Clone)]
pub struct Node {
    pub name: String,
    pub kind: NodeKind,
    /// As the directory gives it; [`Volume::stat`] asks the file itself.
    pub size: u64,
    /// Seconds since 1970, if known.
    pub modified: Option<i64>,
    /// Belongs to the file system rather than to the user (`$MFT` and so on).
    pub internal: bool,
    pub(crate) handle: Handle,
}

/// A run of bytes of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extent {
    /// Where on the volume it lies; `None` for a hole.
    pub at: Option<u64>,
    pub len: u64,
    /// Allocated but never written: reads as zeros whatever is there.
    pub unwritten: bool,
}

#[derive(Debug, Clone)]
pub enum Content {
    /// The bytes are kept in the file system's own records.
    Inline(Vec<u8>),
    Extents(Vec<Extent>),
    /// NTFS compression, in units of `unit` bytes.
    Lznt1 {
        extents: Vec<Extent>,
        unit: u64,
    },
}

/// The contents of a file.
#[derive(Debug, Clone)]
pub struct FileData {
    pub size: u64,
    /// Bytes behind this offset read as zeros.
    pub valid: u64,
    pub content: Content,
}

impl FileData {
    /// Everything on the volume that belongs to this file alone.
    pub fn allocated(&self) -> Vec<(u64, u64)> {
        match &self.content {
            Content::Inline(_) => Vec::new(),
            Content::Extents(e) | Content::Lznt1 { extents: e, .. } => {
                e.iter().filter_map(|x| Some((x.at?, x.len))).collect()
            }
        }
    }

    /// The parts of the volume that have to be read to get the contents.
    pub fn needed(&self) -> Vec<(u64, u64)> {
        let compressed = matches!(self.content, Content::Lznt1 { .. });
        let end = self.size.min(self.valid);
        let mut pos = 0u64;
        let mut out = Vec::new();
        if let Content::Extents(e) | Content::Lznt1 { extents: e, .. } = &self.content {
            for x in e {
                if pos >= end {
                    break;
                }
                if let (Some(at), false) = (x.at, x.unwritten) {
                    let len = if compressed {
                        x.len
                    } else {
                        x.len.min(end - pos)
                    };
                    out.push((at, len));
                }
                pos = pos.saturating_add(x.len);
            }
        }
        out
    }

    /// Hand the contents to `sink` as `(offset, bytes)`, leaving out what is
    /// known to be zeros.
    pub fn read(
        &self,
        src: &mut dyn ReadAt,
        sink: &mut dyn FnMut(u64, &[u8]) -> Result<()>,
    ) -> Result<()> {
        const STEP: u64 = 1 << 20;
        let end = self.size.min(self.valid);
        match &self.content {
            Content::Inline(b) => {
                let n = (b.len() as u64).min(end) as usize;
                sink(0, &b[..n])
            }
            Content::Extents(extents) => {
                let mut buf = Vec::new();
                let mut pos = 0u64;
                for x in extents {
                    if pos >= end {
                        break;
                    }
                    let len = x.len.min(end - pos);
                    if let (Some(at), false) = (x.at, x.unwritten) {
                        let mut done = 0;
                        while done < len {
                            let n = STEP.min(len - done);
                            buf.resize(n as usize, 0);
                            read_inside(src, at.saturating_add(done), &mut buf)?;
                            sink(pos + done, &buf)?;
                            done += n;
                        }
                    }
                    pos = pos.saturating_add(x.len);
                }
                if pos < end {
                    return Err(Error::other(
                        "the file is longer than the space the file system gives it",
                    ));
                }
                Ok(())
            }
            Content::Lznt1 { extents, unit } => lznt1::read(src, extents, *unit, end, sink),
        }
    }

    /// `len` bytes from `offset` on; fewer only at the end of the file.
    pub fn read_at(&self, src: &mut dyn ReadAt, offset: u64, len: usize) -> Result<Vec<u8>> {
        let to = self.size.min(offset.saturating_add(len as u64));
        let mut out = vec![0u8; to.saturating_sub(offset) as usize];
        // What is to be read, starting where a unit does.
        let (from, content) = match &self.content {
            Content::Inline(b) => (0, Content::Inline(b.clone())),
            Content::Extents(e) => (offset, Content::Extents(cut(e, offset, to))),
            Content::Lznt1 { extents, unit } => {
                let from = offset / unit * unit;
                let extents = cut(extents, from, to.div_ceil(*unit).saturating_mul(*unit));
                let unit = *unit;
                (from, Content::Lznt1 { extents, unit })
            }
        };
        let part = FileData {
            size: to.saturating_sub(from),
            valid: self.valid.min(to).saturating_sub(from),
            content,
        };
        if out.is_empty() {
            return Ok(out);
        }
        part.read(src, &mut |at, b| {
            let at = from + at;
            let (first, last) = (at.max(offset), (at + b.len() as u64).min(to));
            if first < last {
                out[(first - offset) as usize..(last - offset) as usize]
                    .copy_from_slice(&b[(first - at) as usize..(last - at) as usize]);
            }
            Ok(())
        })?;
        Ok(out)
    }

    /// The whole contents in memory; for directories and small files.
    pub fn to_vec(&self, src: &mut dyn ReadAt, limit: u64) -> Result<Vec<u8>> {
        if self.size > limit {
            return Err(Error::other(format!(
                "{} bytes are more than expected here",
                self.size
            )));
        }
        let mut out = vec![0u8; self.size as usize];
        self.read(src, &mut |at, b| {
            out[at as usize..at as usize + b.len()].copy_from_slice(b);
            Ok(())
        })?;
        Ok(out)
    }
}

/// The part of a file's extents that covers `from..to` of it.
fn cut(extents: &[Extent], from: u64, to: u64) -> Vec<Extent> {
    let mut out = Vec::new();
    let mut pos = 0u64;
    for x in extents {
        if pos >= to {
            break;
        }
        let end = pos.saturating_add(x.len);
        let (first, last) = (pos.max(from), end.min(to));
        if first < last {
            out.push(Extent {
                at: x.at.map(|a| a.saturating_add(first - pos)),
                len: last - first,
                unwritten: x.unwritten,
            });
        }
        pos = end;
    }
    out
}

/// Read, but not past the end of the volume: there a [`ReadAt`] gives zeros,
/// and those would pass for contents.
pub(crate) fn read_inside(src: &mut dyn ReadAt, at: u64, buf: &mut [u8]) -> Result<()> {
    match at.checked_add(buf.len() as u64) {
        Some(end) if end <= src.size() => {
            if !src.holds(at, buf.len() as u64) {
                return Err(Error::other(
                    "the image does not hold it: the file system called that space free, or \
                     it was left out",
                ));
            }
            src.read_at(at, buf)
        }
        _ => Err(Error::other(
            "the file system points behind the end of the volume",
        )),
    }
}

trait Files {
    fn root(&self) -> Handle;
    fn list(&mut self, src: &mut dyn ReadAt, dir: &Node) -> Result<Vec<Node>>;
    fn data(&mut self, src: &mut dyn ReadAt, file: &Node) -> Result<FileData>;
    /// Size, time and link target as the file itself has them.
    fn stat(&mut self, _src: &mut dyn ReadAt, node: &Node) -> Result<Node> {
        Ok(node.clone())
    }
    /// Number of names the file has.
    fn links(&mut self, _src: &mut dyn ReadAt, _node: &Node) -> Result<u64> {
        Ok(1)
    }
    /// Does it have contents besides the ones [`Files::data`] gives?
    fn has_more(&mut self, _src: &mut dyn ReadAt, _node: &Node) -> Result<bool> {
        Ok(false)
    }
}

/// An understood file system on a volume.
pub struct Volume {
    kind: FsKind,
    fs: Box<dyn Files>,
    /// What the user should know about reading it.
    pub warnings: Vec<String>,
}

impl Volume {
    /// Find out what is on `src`. Fails for anything whose files cannot be
    /// read here.
    pub fn open(src: &mut dyn ReadAt) -> Result<Self> {
        let kind = fsmap::detect(src)?;
        let mut warnings = Vec::new();
        let fs: Box<dyn Files> = match kind {
            FsKind::Ntfs => Box::new(ntfs::Ntfs::open(src)?),
            FsKind::Fat => Box::new(fat::Fat::open(src)?),
            FsKind::ExFat => Box::new(exfat::ExFat::open(src)?),
            FsKind::Ext => Box::new(ext::Ext::open(src, &mut warnings)?),
            other => {
                return Err(Error::other(format!(
                    "files can be read from NTFS, FAT, exFAT and ext2/3/4; this holds: {}",
                    other.name()
                )))
            }
        };
        Ok(Volume { kind, fs, warnings })
    }

    pub fn kind(&self) -> FsKind {
        self.kind
    }

    /// Names differing only in case are the same file.
    pub fn ignores_case(&self) -> bool {
        self.kind != FsKind::Ext
    }

    pub fn root(&self) -> Node {
        Node {
            name: String::new(),
            kind: NodeKind::Dir,
            size: 0,
            modified: None,
            internal: false,
            handle: self.fs.root(),
        }
    }

    /// The entries of a directory, without `.` and `..`, sorted by name.
    pub fn list(&mut self, src: &mut dyn ReadAt, dir: &Node) -> Result<Vec<Node>> {
        if dir.kind != NodeKind::Dir {
            return Err(Error::other(format!("{} is not a directory", dir.name)));
        }
        let mut v = self.fs.list(src, dir)?;
        v.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(v)
    }

    pub fn data(&mut self, src: &mut dyn ReadAt, file: &Node) -> Result<FileData> {
        if file.kind != NodeKind::File {
            return Err(Error::other(format!("{} is not a file", file.name)));
        }
        self.fs.data(src, file)
    }

    pub fn stat(&mut self, src: &mut dyn ReadAt, node: &Node) -> Result<Node> {
        self.fs.stat(src, node)
    }

    pub(crate) fn links(&mut self, src: &mut dyn ReadAt, node: &Node) -> Result<u64> {
        self.fs.links(src, node)
    }

    pub(crate) fn has_more(&mut self, src: &mut dyn ReadAt, node: &Node) -> Result<bool> {
        self.fs.has_more(src, node)
    }

    /// The parts of a path as the user wrote it. A leading drive letter is
    /// ignored, and `\` separates except on ext, where it may be in a name.
    pub fn split_path(&self, path: &str) -> Vec<String> {
        let ext = self.kind == FsKind::Ext;
        let b = path.as_bytes();
        let path = if !ext && b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic() {
            &path[2..]
        } else {
            path
        };
        path.split(|c| c == '/' || (c == '\\' && !ext))
            .filter(|p| !p.is_empty() && *p != ".")
            .map(str::to_string)
            .collect()
    }

    /// Find a node by its path from the root.
    pub fn lookup(&mut self, src: &mut dyn ReadAt, path: &str) -> Result<Node> {
        let mut at = self.root();
        let mut seen = String::new();
        for part in self.split_path(path) {
            if at.kind != NodeKind::Dir {
                return Err(Error::other(format!("{seen} is not a directory")));
            }
            let entries = self.list(src, &at)?;
            let exact = entries.iter().find(|n| n.name == part);
            let found = exact.or_else(|| {
                let want = part.to_lowercase();
                self.ignores_case()
                    .then(|| entries.iter().find(|n| n.name.to_lowercase() == want))?
            });
            seen.push('/');
            seen.push_str(&part);
            at = found
                .cloned()
                .ok_or_else(|| Error::other(format!("{seen} is not on this volume")))?;
        }
        Ok(at)
    }
}

/// Join `(offset, length)` pieces into extents, merging neighbours.
pub(crate) fn push_extent(v: &mut Vec<Extent>, at: Option<u64>, len: u64, unwritten: bool) {
    if len == 0 {
        return;
    }
    if let Some(last) = v.last_mut() {
        let joins = last.unwritten == unwritten
            && match (last.at, at) {
                (None, None) => true,
                (Some(a), Some(b)) => a.checked_add(last.len) == Some(b),
                _ => false,
            };
        if joins {
            last.len += len;
            return;
        }
    }
    v.push(Extent { at, len, unwritten });
}

/// A date and time without a zone, read as this computer's local time -- the
/// way FAT means it.
pub(crate) fn local_time(
    (year, month, day): (i32, u8, u8),
    (hour, minute, second): (u8, u8, u8),
    offset: Option<time::UtcOffset>,
) -> Option<i64> {
    let month = time::Month::try_from(month).ok()?;
    let date = time::Date::from_calendar_date(year, month, day).ok()?;
    let t = date.with_hms(hour, minute, second).ok()?;
    let offset = offset
        .or_else(|| time::UtcOffset::local_offset_at(t.assume_utc()).ok())
        .unwrap_or(time::UtcOffset::UTC);
    Some(t.assume_offset(offset).unix_timestamp())
}

/// The packed date and time of FAT and exFAT.
pub(crate) fn dos_time(date: u64, time: u64, offset: Option<time::UtcOffset>) -> Option<i64> {
    local_time(
        (
            1980 + (date >> 9) as i32,
            (date >> 5 & 15) as u8,
            (date & 31) as u8,
        ),
        (
            (time >> 11) as u8,
            (time >> 5 & 63) as u8,
            ((time & 31) * 2) as u8,
        ),
        offset,
    )
}

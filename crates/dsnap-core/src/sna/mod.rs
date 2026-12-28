//! The images of Drive Snapshot (`.sna`), to look into them. dsnap reads
//! them and nothing else: it does not write them, restore them or check them.
//!
//! An image is a row of chunks (tag, length, Adler-32, body), and one image
//! holds one volume. A header describes the volume, then come the data
//! blocks of up to 64 KiB (only what the file system used), then an index of
//! where each block lies, then an end mark. Every chunk near the end also
//! ends in its own length, so the index is found from the back.
//!
//! - A split image goes on in `.sn1` .. `.sn9`, `.s10` .. `.s99`, `.100`.
//! - A differential image holds the 4 KiB pages that changed since its full
//!   image, which is needed to read it.
//!
//! The format is not published. It was worked out by disassembling the
//! original program and checked against images that program made; none of
//! its code is here.
//!
//! What is not stored reads as zeros. Anything that does not add up -- a
//! checksum, a part, a block that is not where the index says -- is an
//! error, never zeros.

mod crypt;
mod unpack;

use crate::error::{Error, IoPathExt, Result};
use crate::fsmap::{self, ReadAt};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// The most one data block holds.
const BLOCK: u64 = 0x10000;
const PAGE: usize = 0x1000;
/// Chunk header: tag, length, checksum.
const HEAD: u64 = 12;
/// The largest body of a data block: 20 bytes about it and the block itself,
/// which never grows by more than this when it is compressed.
const MAX_DATA: u64 = 20 + 0x10028;
/// The largest body of a header chunk.
const MAX_HEADER: u64 = 1 << 24;
/// The largest volume, and more than the largest block index can cover.
const MAX_VOLUME: u64 = 1 << 44;
/// The largest block index.
const MAX_INDEX: u64 = 1 << 30;
/// An extent's place is the part in the upper 16 bits and the offset below.
const PART_SHIFT: u32 = 48;

/// Whether this file is one of Drive Snapshot's images, by what it begins
/// with: `SNTE` for the first part, `SNCO` for a later one.
pub fn is_sna(path: &Path) -> bool {
    let mut magic = [0; 4];
    File::open(path).is_ok_and(|mut f| f.read_exact(&mut magic).is_ok())
        && (&magic == b"SNTE" || &magic == b"SNCO")
}

fn damaged(what: impl std::fmt::Display) -> Error {
    Error::other(format!("the image is damaged: {what}"))
}

fn incomplete(path: &Path) -> Error {
    Error::other(format!(
        "{} does not end as a part of an image does: it is incomplete or damaged",
        path.display()
    ))
}

fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

fn le64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

/// A NUL-terminated string in the Windows code page, without control
/// characters: it ends up on a terminal.
fn text(b: &[u8]) -> String {
    b.iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as char)
        .filter(|c| !c.is_control())
        .collect()
}

/// One file of an image.
struct Part {
    path: PathBuf,
    file: File,
    len: u64,
}

impl Part {
    fn open(path: &Path) -> Result<Part> {
        let file = File::open(path).path_ctx(path)?;
        let len = file.metadata().path_ctx(path)?.len();
        Ok(Part {
            path: path.to_path_buf(),
            file,
            len,
        })
    }

    fn read(&mut self, at: u64, buf: &mut [u8]) -> Result<()> {
        let end = at.checked_add(buf.len() as u64);
        if !matches!(end, Some(end) if end <= self.len) {
            return Err(damaged(format!("{} is cut short", self.path.display())));
        }
        self.file.seek(SeekFrom::Start(at)).path_ctx(&self.path)?;
        self.file.read_exact(buf).path_ctx(&self.path)
    }

    /// Tag and body length of the chunk at `at`.
    fn head(&mut self, at: u64) -> Result<([u8; 4], u64)> {
        let mut h = [0; HEAD as usize];
        self.read(at, &mut h)?;
        Ok((h[..4].try_into().unwrap(), le32(&h, 4) as u64))
    }

    /// The chunk at `at`, its checksum checked.
    fn chunk(&mut self, at: u64, most: u64) -> Result<([u8; 4], Vec<u8>)> {
        let mut h = [0; HEAD as usize];
        self.read(at, &mut h)?;
        let tag: [u8; 4] = h[..4].try_into().unwrap();
        let len = le32(&h, 4) as u64;
        if len > most || len > self.len {
            return Err(damaged(format!("a chunk of {len} bytes at {at}")));
        }
        let mut body = vec![0; len as usize];
        self.read(at + HEAD, &mut body)?;
        if unpack::adler32(unpack::adler32(1, &h[..8]), &body) != le32(&h, 8) {
            return Err(damaged(format!(
                "wrong checksum at byte {at} of {}",
                self.path.display()
            )));
        }
        Ok((tag, body))
    }

    /// Where the chunk that ends at `end` begins, if it says so: such a chunk
    /// ends in the length of what is before that note, and `SNRE`.
    fn chunk_before(&mut self, end: u64) -> Result<Option<(u64, [u8; 4])>> {
        let mut note = [0; 8];
        let Some(at) = end.checked_sub(8) else {
            return Ok(None);
        };
        self.read(at, &mut note)?;
        if &note[4..] != b"SNRE" {
            return Ok(None);
        }
        let body = le32(&note, 0) as u64 + 8;
        let Some(start) = end.checked_sub(HEAD + body) else {
            return Ok(None);
        };
        let (tag, len) = self.head(start)?;
        Ok((len == body).then_some((start, tag)))
    }
}

/// The name of part `n` of the image whose first part is `first`.
fn part_path(first: &Path, n: usize) -> PathBuf {
    let ext = match n {
        0..=9 => format!("sn{n}"),
        10..=99 => format!("s{n}"),
        _ => format!("{n:03}"),
    };
    let lower = first.with_extension(&ext);
    let upper = first.with_extension(ext.to_uppercase());
    if !lower.exists() && upper.exists() {
        upper
    } else {
        lower
    }
}

/// What the chunks before the data say.
struct Head {
    sector: Option<u32>,
    volume: Vec<u8>,
    /// Of a differential image: which full image it builds on.
    basis: Option<Vec<u8>>,
    password: Option<Vec<u8>>,
    /// Where the data begins.
    data_at: u64,
}

impl Head {
    fn read(part: &mut Part) -> Result<Head> {
        let (mut at, mut sector, mut volume, mut basis, mut password) = (0, None, None, None, None);
        loop {
            let (tag, len) = part.head(at)?;
            match &tag {
                b"SNTE" | b"SDRI" | b"SNV0" | b"SNI0" | b"SNC2" => {
                    let body = part.chunk(at, MAX_HEADER)?.1;
                    match &tag {
                        b"SDRI" if body.len() >= 0x18 => {
                            let s = le32(&body, 0x14);
                            sector = matches!(s, 512 | 1024 | 2048 | 4096).then_some(s);
                        }
                        b"SNV0" if body.len() >= 0x97 => volume = Some(body),
                        b"SNI0" if body.len() >= 0x218 => basis = Some(body),
                        b"SNC2" => password = Some(body),
                        b"SNTE" => {}
                        _ => return Err(damaged("a header chunk is too short")),
                    }
                }
                b"SND0" | b"SNH0" | b"SNN0" | b"SNO0" | b"END_" | b"NEXT" if at > 0 => break,
                b"SNCR" => {
                    return Err(Error::other(
                        "this image is encrypted with a public key, which dsnap cannot read",
                    ))
                }
                b"SNCO" if at == 0 => {
                    return Err(Error::other(format!(
                        "{} is a later part of a split image; open the .sna file",
                        part.path.display()
                    )))
                }
                _ => {
                    return Err(Error::other(format!(
                        "this .sna holds something dsnap does not know ({}); it cannot be read",
                        text(&tag)
                    )))
                }
            }
            at += HEAD + len;
        }
        Ok(Head {
            sector,
            volume: volume.ok_or_else(|| damaged("nothing describes the volume"))?,
            basis,
            password,
            data_at: at,
        })
    }

    /// The head of the image at `path`, without opening the rest of it.
    fn of(path: &Path) -> Result<Head> {
        let mut part = Part::open(path)?;
        if part.head(0)?.0 != *b"SNTE" {
            return Err(Error::BadMagic);
        }
        Head::read(&mut part)
    }

    fn computer(&self) -> String {
        text(&self.volume[0x04..0x18])
    }

    fn drive(&self) -> String {
        text(&self.volume[0x8f..0x97])
    }

    fn volume_size(&self) -> u64 {
        le64(&self.volume, 0x47)
    }

    /// When the backup was made: year, month, weekday, day, hour, minute,
    /// second, millisecond, in the time of that computer.
    fn time(&self) -> &[u8] {
        &self.volume[0x4f..0x5f]
    }

    /// The data blocks of the volume the image stands for.
    fn blocks(&self) -> u64 {
        le32(&self.volume, 0x5f) as u64
    }

    /// Whether this is the full image `differential` was made against.
    fn is_basis_of(&self, differential: &Head) -> bool {
        let Some(basis) = &differential.basis else {
            return false;
        };
        self.basis.is_none()
            && self.time() == &basis[0x208..0x218]
            && self.computer() == differential.computer()
            && self.drive() == differential.drive()
            && self.volume_size() == differential.volume_size()
    }
}

/// The files of an image, in order.
fn parts(first: Part, head: &Head) -> Result<Vec<Part>> {
    let mut parts = vec![first];
    loop {
        let part = parts.last_mut().expect("at least the first");
        let end = part.len;
        match part.chunk_before(end)? {
            Some((_, tag)) if &tag == b"END_" => return Ok(parts),
            Some((_, tag)) if &tag == b"NEXT" => {}
            _ => return Err(incomplete(&part.path)),
        }
        let path = part_path(&parts[0].path, parts.len());
        if !path.exists() {
            return Err(Error::MissingPart(path));
        }
        let mut next = Part::open(&path)?;
        let (tag, body) = next.chunk(0, MAX_HEADER)?;
        let same = |at: std::ops::Range<usize>| body.get(at.clone()) == Some(&head.volume[at]);
        if &tag != b"SNCO" || !(same(0x04..0x18) && same(0x4f..0x5f) && same(0x8f..0x97)) {
            return Err(Error::other(format!(
                "{} is not a part of this image",
                path.display()
            )));
        }
        parts.push(next);
        if parts.len() >= 1 << 15 {
            return Err(damaged("too many parts"));
        }
    }
}

/// Where the blocks are: byte in the volume, and place in the files; in the
/// order of the volume.
type Extents = Vec<(u64, u64)>;

/// A number of the index: seven bits a byte, lowest first, while the top bit
/// is set; the last byte has six, and a sign.
fn number(b: &[u8], at: &mut usize) -> Result<i64> {
    let (mut value, mut shift) = (0u64, 0);
    loop {
        let byte = *b.get(*at).ok_or_else(|| damaged("the index ends early"))?;
        *at += 1;
        if byte & 0x80 == 0 {
            value |= ((byte & 0x3f) as u64) << shift;
            let value = value as i64;
            return Ok(if byte & 0x40 == 0 {
                value
            } else {
                value.wrapping_neg()
            });
        }
        value |= ((byte & 0x7f) as u64) << shift;
        shift += 7;
        if shift > 56 {
            return Err(damaged("a number of the index is too long"));
        }
    }
}

/// The index. The volume is covered by up to two ranges of bytes, each cut
/// into blocks from its own start; for each block there is the place of its
/// chunk (part in the top byte), or nothing.
fn parse_index(body: &[u8]) -> Result<Extents> {
    if body.len() < 0x38 {
        return Err(damaged("the index is too short"));
    }
    let (start1, end1) = (le64(body, 0), le64(body, 8));
    let (start2, end2) = (le64(body, 16), le64(body, 24));
    let in_first = le32(body, 0x20) as u64;
    let count = le32(body, 0x24) as u64;
    let body = &body[..body.len() - 8];
    let blocks = |from: u64, to: u64| to.checked_sub(from).map(|n| n.div_ceil(BLOCK));
    let (Some(first), Some(second)) = (blocks(start1, end1), blocks(start2, end2)) else {
        return Err(damaged("the index has a range that ends before it begins"));
    };
    if first != in_first
        || first.checked_add(second) != Some(count)
        || count > (body.len() - 0x30) as u64
        || (first > 0 && second > 0 && end1 > start2)
    {
        return Err(damaged("the index does not add up"));
    }
    let mut extents = Extents::new();
    let (mut at, mut last, mut sum) = (0x30, 0u64, 0u64);
    for i in 0..count {
        if body.get(at) == Some(&0) {
            at += 1;
            continue;
        }
        last = last.wrapping_add_signed(number(body, &mut at)?);
        sum = sum.wrapping_add(last);
        if last == 0 {
            continue;
        }
        let offset = if i < first {
            start1 + i * BLOCK
        } else {
            start2 + (i - first) * BLOCK
        };
        let (part, pos) = (last >> 56, last & ((1 << 56) - 1));
        if pos >= 1 << PART_SHIFT {
            return Err(damaged("the index points nowhere"));
        }
        extents.push((offset, part << PART_SHIFT | pos));
    }
    if sum != le64(body, 0x28) {
        return Err(damaged("the checksum of the index is wrong"));
    }
    Ok(extents)
}

/// The index at the end of the last part.
fn read_index(parts: &mut [Part]) -> Result<Extents> {
    let none = || damaged("there is no index of the blocks");
    let part = parts.last_mut().expect("at least one");
    let end = part.len;
    let (end, _) = part.chunk_before(end)?.ok_or_else(none)?;
    match part.chunk_before(end)? {
        Some((at, tag)) if &tag == b"SNO0" => parse_index(&part.chunk(at, MAX_INDEX)?.1),
        _ => Err(none()),
    }
}

/// Without a usable index, every chunk is visited. Returns the blocks and how
/// many a differential image says it left out as unchanged.
fn scan(parts: &mut [Part], data_at: u64) -> Result<(Extents, u64)> {
    let (mut extents, mut unchanged) = (Extents::new(), 0u64);
    let last = parts.len() - 1;
    for (n, part) in parts.iter_mut().enumerate() {
        let mut at = if n == 0 { data_at } else { 0 };
        loop {
            let (tag, len) = part.head(at)?;
            match &tag {
                b"SND0" | b"SNH0" => {
                    let mut offset = [0; 8];
                    part.read(at + HEAD, &mut offset)?;
                    extents.push((u64::from_le_bytes(offset), (n as u64) << PART_SHIFT | at));
                }
                b"SNN0" => {
                    let body = part.chunk(at, 4)?.1;
                    if body.len() != 4 {
                        return Err(damaged("a chunk is too short"));
                    }
                    unchanged += le32(&body, 0) as u64;
                }
                b"SNCO" | b"SNO0" => {}
                b"END_" if n == last => break,
                b"NEXT" if n < last => break,
                _ => return Err(damaged(format!("an unexpected chunk ({})", text(&tag)))),
            }
            at += HEAD + len;
        }
    }
    extents.sort_unstable();
    Ok((extents, unchanged))
}

/// The blocks of an image, checked against the count its header gives.
fn blocks_of(parts: &mut [Part], head: &Head) -> Result<Extents> {
    let full = head.basis.is_none();
    let right = |n: u64| {
        if full {
            n == head.blocks()
        } else {
            n <= head.blocks()
        }
    };
    let extents = match read_index(parts) {
        Ok(e) if right(e.len() as u64) => e,
        _ => {
            let (e, unchanged) = scan(parts, head.data_at)?;
            if e.len() as u64 + unchanged != head.blocks() {
                return Err(damaged(format!(
                    "{} blocks where there should be {}",
                    e.len() as u64 + unchanged,
                    head.blocks()
                )));
            }
            e
        }
    };
    if extents
        .windows(2)
        .any(|w| w[0].0.checked_add(BLOCK).is_none() || w[0].0 >= w[1].0)
    {
        return Err(damaged("blocks overlap"));
    }
    if extents.last().is_some_and(|l| l.0 > u64::MAX - BLOCK) {
        return Err(damaged("a block lies outside the volume"));
    }
    Ok(extents)
}

/// What an image says about itself.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Info {
    /// The same for the same image, different for every other.
    pub id: String,
    pub computer: String,
    /// What was backed up, e.g. `C:`, or `HD1:2` for a partition without a
    /// letter.
    pub source: String,
    /// Volume label.
    pub label: String,
    /// When, as that computer's clock had it.
    pub created: String,
    /// The same in seconds since 1970, read in this computer's time zone.
    pub created_unix: u64,
    /// Size of the volume in bytes.
    pub size: u64,
    pub sector_size: Option<u32>,
    pub encrypted: bool,
    /// Of a differential image: the full image it is read with.
    pub full: Option<PathBuf>,
    pub parts: Vec<PathBuf>,
    /// Bytes in all the parts.
    pub stored_bytes: u64,
    pub stored_blocks: u64,
}

/// An open `.sna` image: its volume, readable at any offset.
pub struct Sna {
    info: Info,
    files: Vec<Part>,
    extents: Extents,
    key: Option<crypt::Key>,
    full: Option<Box<Sna>>,
}

impl Sna {
    /// Open the image whose first part is `path`. A differential image finds
    /// its full image beside it, or takes `full`.
    pub fn open(path: &Path, full: Option<&Path>, password: Option<&str>) -> Result<Sna> {
        let mut first = Part::open(path)?;
        match &first.head(0)?.0 {
            b"SNTE" | b"SNCO" => {}
            _ => return Err(Error::BadMagic),
        }
        let head = Head::read(&mut first)?;
        let full = match &head.basis {
            None => None,
            Some(basis) => {
                let at = find_full(path, full, &head, basis)?;
                Some((Box::new(Sna::open(&at, None, password)?), at))
            }
        };
        let mut files = parts(first, &head)?;
        let key = match (&head.password, password) {
            (None, _) => None,
            (Some(_), None) => return Err(Error::PasswordRequired),
            (Some(record), Some(pw)) => Some(crypt::Key::open(record, pw)?),
        };
        let extents = blocks_of(&mut files, &head)?;
        if head.volume_size() > MAX_VOLUME {
            return Err(damaged("the volume is impossibly large"));
        }

        let mut id = blake3::Hasher::new();
        id.update(&head.volume);
        if let Some(basis) = &head.basis {
            id.update(basis);
        }
        let info = Info {
            id: id.finalize().to_hex()[..32].to_string(),
            computer: head.computer(),
            source: head.drive(),
            label: text(&head.volume[0x18..0x28]),
            created: clock(head.time()),
            created_unix: unix_time(head.time()),
            size: head.volume_size(),
            sector_size: head.sector,
            encrypted: key.is_some(),
            full: full.as_ref().map(|f| f.1.clone()),
            parts: files.iter().map(|f| f.path.clone()).collect(),
            stored_bytes: files.iter().map(|f| f.len).sum(),
            stored_blocks: extents.len() as u64,
        };
        let mut sna = Sna {
            info,
            files,
            extents,
            key,
            full: full.map(|f| f.0),
        };
        sna.measure()?;
        Ok(sna)
    }

    pub fn info(&self) -> &Info {
        &self.info
    }

    /// The header gives the size of the file system, which leaves out what
    /// lies behind it in the volume: the backup boot sector of NTFS. A volume
    /// has to be big enough for what the file system says of itself.
    fn measure(&mut self) -> Result<()> {
        let said = self.info.size;
        self.info.size = said + (1 << 20);
        let declared = fsmap::detect(self).and_then(|kind| fsmap::declared_size(self, kind));
        self.info.size = said.max(declared?.unwrap_or(0));
        Ok(())
    }

    /// Whether anything is stored for the bytes `[from, to)`.
    pub fn holds(&self, from: u64, to: u64) -> bool {
        let i = self.extents.partition_point(|&(at, _)| at + BLOCK <= from);
        self.extents.get(i).is_some_and(|&(at, _)| at < to)
            || self.full.as_ref().is_some_and(|f| f.holds(from, to))
    }

    /// The block stored at `place`, unpacked, and the pages of it a
    /// differential image means.
    fn block(&mut self, offset: u64, place: u64) -> Result<(Vec<u8>, u16)> {
        let at = place & ((1 << PART_SHIFT) - 1);
        let part = self
            .files
            .get_mut((place >> PART_SHIFT) as usize)
            .ok_or_else(|| damaged("the index names a part there is not"))?;
        let (tag, mut body) = part.chunk(at, MAX_DATA)?;
        let want = if self.full.is_some() {
            b"SNH0"
        } else {
            b"SND0"
        };
        if &tag != want || body.len() < 20 || le64(&body, 0) != offset {
            return Err(damaged(format!(
                "the block of byte {offset} is not where the index says"
            )));
        }
        let (size, stored, flags) = (le32(&body, 8), le32(&body, 12), le32(&body, 16));
        if size as u64 > BLOCK || stored as usize != body.len() - 20 {
            return Err(damaged(format!("the block of byte {offset}")));
        }
        const LZ: u32 = 1;
        const HUFFMAN: u32 = 2;
        const CHECKSUM: u32 = 4;
        const ENCRYPTED: u32 = 0x10;
        if flags & 0xffff & !(LZ | HUFFMAN | CHECKSUM | ENCRYPTED) != 0 {
            return Err(Error::other(format!(
                "this .sna stores blocks in a way dsnap does not know (flags {:#x})",
                flags & 0xffff
            )));
        }
        let mut data = body.split_off(20);
        if flags & ENCRYPTED != 0 {
            let key = self
                .key
                .as_ref()
                .ok_or_else(|| damaged("an encrypted block in an image without a password"))?;
            key.apply(offset, &mut data);
        }
        let check = if flags & CHECKSUM != 0 {
            let Some(n) = data.len().checked_sub(4) else {
                return Err(damaged(format!("the block of byte {offset}")));
            };
            let sum = le32(&data, n);
            data.truncate(n);
            Some(sum)
        } else {
            None
        };
        // Compressed data may be a little longer than what it stands for.
        if flags & HUFFMAN != 0 {
            data = unpack::huffman(&data, MAX_DATA as usize)?;
        }
        if flags & LZ != 0 {
            data = unpack::lz(&data, BLOCK as usize)?;
        }
        if data.len() != size as usize || check.is_some_and(|c| c != unpack::adler32(1, &data)) {
            return Err(damaged(format!(
                "the block of byte {offset} does not unpack to what it was"
            )));
        }
        Ok((data, (flags >> 16) as u16))
    }
}

/// Copy what `data`, lying at byte `at` of the volume, has of the bytes
/// wanted from `from` on.
fn overlay(buf: &mut [u8], from: u64, data: &[u8], at: u64) {
    let start = from.max(at);
    let end = from
        .saturating_add(buf.len() as u64)
        .min(at.saturating_add(data.len() as u64));
    if start < end {
        buf[(start - from) as usize..(end - from) as usize]
            .copy_from_slice(&data[(start - at) as usize..(end - at) as usize]);
    }
}

impl ReadAt for Sna {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()> {
        match &mut self.full {
            Some(full) => full.read_at(offset, buf)?,
            None => buf.fill(0),
        }
        let end = offset.saturating_add(buf.len() as u64);
        let mut i = self
            .extents
            .partition_point(|&(at, _)| at + BLOCK <= offset);
        while let Some(&(at, place)) = self.extents.get(i) {
            if at >= end {
                break;
            }
            let (data, pages) = self.block(at, place)?;
            if self.full.is_none() {
                overlay(buf, offset, &data, at);
            } else {
                for (n, page) in data.chunks(PAGE).enumerate() {
                    if pages & (1 << n) != 0 {
                        overlay(buf, offset, page, at + (n * PAGE) as u64);
                    }
                }
            }
            i += 1;
        }
        Ok(())
    }

    fn size(&self) -> u64 {
        self.info.size
    }

    fn sector_size(&self) -> Option<u32> {
        self.info.sector_size
    }
}

/// The full image a differential one builds on.
fn find_full(path: &Path, given: Option<&Path>, head: &Head, basis: &[u8]) -> Result<PathBuf> {
    let fits = |p: &Path| Head::of(p).is_ok_and(|h| h.is_basis_of(head));
    if let Some(given) = given {
        // Say what is wrong with the file, if something is.
        return if Head::of(given)?.is_basis_of(head) {
            Ok(given.to_path_buf())
        } else {
            Err(Error::other(format!(
                "{} is not the full image {} was made against",
                given.display(),
                path.display()
            )))
        };
    }
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    let name = text(&basis[0x104..0x208]);
    let name = name.rsplit(['\\', '/']).next().unwrap_or_default();
    let beside = (!name.is_empty()).then(|| dir.join(name));
    if let Some(p) = beside.filter(|p| fits(p)) {
        return Ok(p);
    }
    // Renamed: any image here that was made at that time will do.
    let mut others: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("sna")))
        .collect();
    others.sort();
    others.into_iter().find(|p| fits(p)).ok_or_else(|| {
        Error::other(format!(
            "this is a differential image; its full image ({name}) is not beside it -- \
             name it with --parent"
        ))
    })
}

/// Field `i` of a `SYSTEMTIME`.
fn field(t: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([t[2 * i], t[2 * i + 1]])
}

fn clock(t: &[u8]) -> String {
    let w = |i| field(t, i);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        w(0),
        w(1),
        w(3),
        w(4),
        w(5),
        w(6)
    )
}

/// A `SYSTEMTIME` of this time zone as seconds since 1970, or 0 if it is
/// none.
fn unix_time(t: &[u8]) -> u64 {
    let w = |i| field(t, i);
    let here = time::UtcOffset::current_local_offset().unwrap_or(time::UtcOffset::UTC);
    let date = time::Month::try_from(w(1) as u8)
        .ok()
        .and_then(|m| time::Date::from_calendar_date(w(0) as i32, m, w(3) as u8).ok());
    date.and_then(|d| d.with_hms(w(4) as u8, w(5) as u8, w(6) as u8).ok())
        .map_or(0, |d| d.assume_offset(here).unix_timestamp().max(0) as u64)
}

#[cfg(test)]
mod tests;

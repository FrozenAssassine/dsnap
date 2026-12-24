//! The disk inside an image, as another computer would see it if it were
//! plugged in: read-only, with an identity of its own.
//!
//! Windows refuses a second disk with the identity of one that is there
//! already, and the disk an image came from usually is. So the disk and its
//! partitions get other identifiers here, always the same for one image. A
//! single volume gets a partition table around it.

use crate::error::{Error, Result};
use crate::exclude::Ranges;
use crate::extract::file_volumes;
use crate::fsmap::parttable::{self, Style};
use crate::fsmap::ReadAt;
use crate::image::ImageReader;
use crate::partitions::{is_omitted, ImageView};

const MIB: u64 = 1 << 20;
const BASIC_DATA: [u8; 16] = [
    0xA2, 0xA0, 0xD0, 0xEB, 0xE5, 0xB9, 0x33, 0x44, 0x87, 0xC0, 0x68, 0xB6, 0xB7, 0x26, 0x99, 0xC7,
];

pub struct Disk<'a> {
    view: ImageView<'a>,
    /// Where the image begins on the disk; 0 unless a table was put around it.
    shift: u64,
    size: u64,
    sector: u32,
    /// What is shown instead of the image's own bytes.
    patches: Vec<(u64, Vec<u8>)>,
    /// What the image lacks, and why.
    missing: Vec<(Ranges, &'static str)>,
}

/// Something that cannot be had: where it begins, and why.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Lost {
    pub at: u64,
    pub why: String,
}

impl<'a> Disk<'a> {
    /// With `only`, the other partitions do not show. Fails if there is
    /// nothing on it a drive could show.
    pub fn new(img: &'a mut ImageReader, only: Option<u32>) -> Result<Self> {
        let volumes = file_volumes(img)?;
        if only.is_some() && !volumes.iter().any(|v| v.partition == only) {
            return Err(Error::other(
                "this partition is not in the image, or holds no files that can be read here",
            ));
        }
        if volumes.is_empty() {
            return Err(Error::other(
                "no partition in this image holds files that can be read here \
                 (NTFS, FAT, exFAT, ext2/3/4)",
            ));
        }
        let id = img.metadata().image_id.clone();
        let mut view = ImageView::new(img)?;
        let meta = view.image().metadata();
        let missing = vec![
            (
                Ranges::new(meta.excluded.clone()),
                "it was left out of the backup (--exclude)",
            ),
            (
                Ranges::new(meta.unreadable.clone()),
                "it was unreadable at backup time",
            ),
            (
                Ranges::new(meta.omitted.clone()),
                "this partition is not in the image",
            ),
        ];
        let table = parttable::read(&mut view)?;
        let (shift, size, sector, patches);
        match table {
            None => {
                sector = view
                    .sector_size()
                    .map_or_else(|| volume_sector(&mut view), Ok)?;
                let len = view.size().next_multiple_of(sector as u64);
                shift = MIB;
                size = (len + 2 * MIB).next_multiple_of(MIB);
                patches = around(len, size, sector as u64, &id);
            }
            Some(t) => {
                if t.partitions.iter().any(|p| p.is_ldm()) {
                    return Err(Error::other(
                        "Windows does not mount the image of a dynamic disk; use `dsnap extract`",
                    ));
                }
                let ss = t.sector_size;
                sector = ss as u32;
                shift = 0;
                size = view.size().next_multiple_of(ss);
                let gone: Vec<u32> = t
                    .partitions
                    .iter()
                    .filter(|p| is_omitted(view.image(), p) || only.is_some_and(|n| n != p.number))
                    .map(|p| p.number)
                    .collect();
                patches = match t.style {
                    Style::Mbr => vec![(0, new_mbr(&mut view, &gone, &id)?)],
                    Style::Gpt => new_gpt(&mut view, size, ss, &gone, &id)?,
                };
            }
        }
        Ok(Disk {
            view,
            shift,
            size,
            sector,
            patches,
            missing,
        })
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn sector(&self) -> u32 {
        self.sector
    }

    /// What a program must not take for data is an error.
    pub fn read(&mut self, offset: u64, buf: &mut [u8]) -> std::result::Result<(), Lost> {
        let end = offset + buf.len() as u64;
        let from = offset.max(self.shift);
        let to = end.min(self.shift + self.view.size());
        buf.fill(0);
        if from < to {
            for (r, why) in &self.missing {
                let (a, b) = (from - self.shift, to - self.shift);
                let hit = |(at, len): &&(u64, u64)| *at < b && a < at + len;
                if let Some((at, _)) = r.as_slice().iter().find(hit) {
                    return Err(Lost {
                        at: at + self.shift,
                        why: why.to_string(),
                    });
                }
            }
            let part = &mut buf[(from - offset) as usize..(to - offset) as usize];
            self.view
                .read_at(from - self.shift, part)
                .map_err(|e| Lost {
                    at: from / MIB * MIB,
                    why: e.to_string(),
                })?;
        }
        for (at, bytes) in &self.patches {
            let (a, b) = ((*at).max(offset), (at + bytes.len() as u64).min(end));
            if a < b {
                buf[(a - offset) as usize..(b - offset) as usize]
                    .copy_from_slice(&bytes[(a - at) as usize..(b - at) as usize]);
            }
        }
        Ok(())
    }

    /// Where on the disk, in words.
    pub fn place(&mut self, offset: u64) -> String {
        let at = offset.saturating_sub(self.shift);
        match parttable::read(&mut self.view) {
            Ok(Some(t)) => t
                .partitions
                .iter()
                .find(|p| (p.start..p.start + p.len).contains(&at))
                .map_or(format!("byte {at}"), |p| {
                    format!("partition {}, byte {}", p.number, at - p.start)
                }),
            _ => format!("byte {at}"),
        }
    }
}

/// The same for the same image, different for everything else.
pub fn derived(id: &str, what: &str) -> [u8; 16] {
    let h = blake3::derive_key(
        "dsnap mounted disk identity v1",
        format!("{id}/{what}").as_bytes(),
    );
    let mut g: [u8; 16] = h[..16].try_into().unwrap();
    // A random GUID by its version and variant.
    g[7] = g[7] & 0x0F | 0x40;
    g[8] = g[8] & 0x3F | 0x80;
    g
}

fn volume_sector(view: &mut ImageView) -> Result<u32> {
    let mut boot = [0u8; 512];
    view.read_at(0, &mut boot)?;
    let n = if &boot[3..11] == b"EXFAT   " {
        1u32.checked_shl(boot[108] as u32).unwrap_or(0)
    } else {
        u16::from_le_bytes([boot[11], boot[12]]) as u32
    };
    Ok(if n == 4096 { 4096 } else { 512 })
}

fn crc(b: &[u8]) -> u32 {
    let mut h = crc32fast::Hasher::new();
    h.update(b);
    h.finalize()
}

fn new_mbr(view: &mut ImageView, gone: &[u32], id: &str) -> Result<Vec<u8>> {
    let mut mbr = vec![0u8; 512];
    view.read_at(0, &mut mbr)?;
    mbr[440..444].copy_from_slice(&derived(id, "disk")[..4]);
    for n in gone.iter().filter(|n| (1..=4).contains(*n)) {
        let at = 446 + (*n as usize - 1) * 16;
        mbr[at..at + 16].fill(0);
    }
    Ok(mbr)
}

fn new_gpt(
    view: &mut ImageView,
    size: u64,
    ss: u64,
    gone: &[u32],
    id: &str,
) -> Result<Vec<(u64, Vec<u8>)>> {
    let disk = view.size();
    let raw = parttable::read_raw_gpt(view, disk, ss)?
        .ok_or_else(|| Error::other("the partition table cannot be read"))?;
    let entry = u32::from_le_bytes(raw.head[84..88].try_into().unwrap()) as usize;
    let mut entries = raw.entries;
    for (i, e) in entries.chunks_exact_mut(entry).enumerate() {
        if gone.contains(&(i as u32 + 1)) {
            e.fill(0);
        }
        if e[..16].iter().any(|&b| b != 0) {
            e[16..32].copy_from_slice(&derived(id, &format!("partition {}", i + 1)));
        }
    }
    let mut head = raw.head;
    head[56..72].copy_from_slice(&derived(id, "disk"));
    Ok(gpt(head, entries, size, ss))
}

/// Both copies of a table. `head` needs its identity, the usable range and
/// the entry sizes; the rest is filled in.
fn gpt(mut head: [u8; 512], entries: Vec<u8>, size: u64, ss: u64) -> Vec<(u64, Vec<u8>)> {
    let last = size / ss - 1;
    let long = (entries.len() as u64).div_ceil(ss);
    let mut make = |at: u64, other: u64, table: u64| {
        head[24..32].copy_from_slice(&at.to_le_bytes());
        head[32..40].copy_from_slice(&other.to_le_bytes());
        head[72..80].copy_from_slice(&table.to_le_bytes());
        head[88..92].copy_from_slice(&crc(&entries).to_le_bytes());
        head[16..20].fill(0);
        let n = u32::from_le_bytes(head[12..16].try_into().unwrap()) as usize;
        let sum = crc(&head[..n]);
        head[16..20].copy_from_slice(&sum.to_le_bytes());
        head.to_vec()
    };
    vec![
        (ss, make(1, last, 2)),
        (last * ss, make(last, 1, last - long)),
        (2 * ss, entries.clone()),
        ((last - long) * ss, entries),
    ]
}

/// A table with one partition of `len` bytes, one MiB into the disk.
fn around(len: u64, size: u64, ss: u64, id: &str) -> Vec<(u64, Vec<u8>)> {
    let mut mbr = vec![0u8; 512];
    mbr[446..462].copy_from_slice(&[
        0, 0, 2, 0, 0xEE, 0xFF, 0xFF, 0xFF, 1, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0xFF,
    ]);
    let all = u32::try_from(size / ss - 1).unwrap_or(u32::MAX);
    mbr[458..462].copy_from_slice(&all.to_le_bytes());
    mbr[510..].copy_from_slice(&[0x55, 0xAA]);

    let mut entries = vec![0u8; 128 * 128];
    entries[..16].copy_from_slice(&BASIC_DATA);
    entries[16..32].copy_from_slice(&derived(id, "partition 1"));
    entries[32..40].copy_from_slice(&(MIB / ss).to_le_bytes());
    entries[40..48].copy_from_slice(&((MIB + len) / ss - 1).to_le_bytes());

    let mut head = [0u8; 512];
    head[..8].copy_from_slice(b"EFI PART");
    head[8..12].copy_from_slice(&[0, 0, 1, 0]);
    head[12..16].copy_from_slice(&92u32.to_le_bytes());
    let long = (entries.len() as u64).div_ceil(ss);
    head[40..48].copy_from_slice(&(2 + long).to_le_bytes());
    head[48..56].copy_from_slice(&(size / ss - 2 - long).to_le_bytes());
    head[56..72].copy_from_slice(&derived(id, "disk"));
    head[80..84].copy_from_slice(&128u32.to_le_bytes());
    head[84..88].copy_from_slice(&128u32.to_le_bytes());

    let mut all = vec![(0, mbr)];
    all.extend(gpt(head, entries, size, ss));
    all
}

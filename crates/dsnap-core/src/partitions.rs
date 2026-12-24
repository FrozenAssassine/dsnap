//! Looking at the disk inside a whole-disk image: its partition table, what
//! each partition holds, and how much room its file system needs.
//!
//! [`ImageView`] presents an image as a [`ReadAt`], so the partition table and
//! file-system readers that serve a backup work on an image unchanged.

use crate::error::{Error, Result};
use crate::exclude::Ranges;
use crate::format::BlockKind;
use crate::fsmap::parttable::{self, Partition, PartitionTable, TypeId};
use crate::fsmap::{self, FsKind, ReadAt, Window};
use crate::image::ImageReader;
use std::collections::VecDeque;

/// Bytes of decoded blocks an [`ImageView`] keeps. The table and file-system
/// readers ask for many small pieces that lie close together.
const CACHE_BYTES: usize = 8 << 20;

/// The contents of an image, readable at any offset. Unstored blocks read as
/// zeros, and every block is checked against its hash.
pub struct ImageView<'a> {
    img: &'a mut ImageReader,
    cache: VecDeque<(u64, Vec<u8>)>,
    /// What the source would not give up.
    unreadable: Ranges,
    /// Partitions the image was made without.
    omitted: Ranges,
    /// Something unreadable has been read.
    touched_unreadable: bool,
}

impl<'a> ImageView<'a> {
    /// A differential image needs its parent attached.
    pub fn new(img: &'a mut ImageReader) -> Result<Self> {
        img.ensure_ready()?;
        let unreadable = Ranges::new(img.metadata().unreadable.clone());
        let omitted = Ranges::new(img.metadata().omitted.clone());
        Ok(ImageView {
            img,
            cache: VecDeque::new(),
            unreadable,
            omitted,
            touched_unreadable: false,
        })
    }

    /// Whether anything read since the last call was unreadable on the
    /// source, and so came out as zeros.
    pub(crate) fn take_touched_unreadable(&mut self) -> bool {
        std::mem::take(&mut self.touched_unreadable)
    }

    pub(crate) fn image(&self) -> &ImageReader {
        self.img
    }

    fn block(&mut self, i: u64) -> Result<&[u8]> {
        if let Some(at) = self.cache.iter().position(|(n, _)| *n == i) {
            let hit = self.cache.remove(at).expect("position is in range");
            self.cache.push_front(hit);
        } else {
            let keep = (CACHE_BYTES / self.img.metadata().block_size.max(1) as usize).max(2);
            let mut buf = if self.cache.len() >= keep {
                self.cache.pop_back().expect("not empty").1
            } else {
                Vec::new()
            };
            self.img.read_block_verified(i, &mut buf)?;
            self.cache.push_front((i, buf));
        }
        Ok(&self.cache[0].1)
    }
}

impl ReadAt for ImageView<'_> {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()> {
        let size = self.size();
        let bs = self.img.metadata().block_size as u64;
        self.touched_unreadable |= self.unreadable.overlaps(offset, buf.len() as u64);
        let mut done = 0usize;
        while done < buf.len() {
            let at = offset + done as u64;
            if at >= size {
                buf[done..].fill(0);
                break;
            }
            let block = self.block(at / bs)?;
            let from = (at % bs) as usize;
            let n = (buf.len() - done).min(block.len().saturating_sub(from));
            if n == 0 {
                return Err(Error::other("the image's block index is too short"));
            }
            buf[done..done + n].copy_from_slice(&block[from..from + n]);
            done += n;
        }
        Ok(())
    }

    fn size(&self) -> u64 {
        self.img.metadata().source_size
    }

    fn sector_size(&self) -> Option<u32> {
        self.img.metadata().sector_size
    }

    fn holds(&self, offset: u64, len: u64) -> bool {
        let bs = self.img.metadata().block_size as u64;
        let last = offset.saturating_add(len.max(1) - 1) / bs;
        !self.omitted.overlaps(offset, len.max(1))
            && (offset / bs..=last).all(|i| {
                self.img
                    .index()
                    .get(i as usize)
                    .is_some_and(|e| e.kind != BlockKind::Unallocated)
            })
    }
}

/// The partition table inside an image, or `None` for the image of a single
/// volume and for a table that cannot be trusted.
pub fn read_table(img: &mut ImageReader) -> Result<Option<PartitionTable>> {
    parttable::read(&mut ImageView::new(img)?)
}

/// Whether the image was made without this partition.
pub(crate) fn is_omitted(img: &ImageReader, p: &Partition) -> bool {
    Ranges::new(img.metadata().omitted.clone()).covers(p.start, p.len)
}

pub(crate) fn not_in_image(number: u32) -> Error {
    Error::other(format!(
        "partition {number} is not in this image: the backup was made without it"
    ))
}

/// How to name a partition of a disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartitionId {
    /// The number `dsnap` uses: the GPT entry, the MBR slot, or 5 and up for
    /// logical partitions.
    Number(u32),
    /// The byte it starts at.
    Start(u64),
}

/// What is left out of a disk when only the partitions in `wanted` are asked
/// for.
pub(crate) fn all_but(disk: &mut dyn ReadAt, wanted: &[PartitionId]) -> Result<Ranges> {
    let Some(table) = parttable::read(disk)? else {
        return Err(Error::other(
            "partitions can only be chosen from a whole disk with a partition table that \
             can be read",
        ));
    };
    if table
        .partitions
        .iter()
        .any(|p| p.is_ldm() || p.type_id == TypeId::BrokenContainer)
    {
        return Err(Error::other(
            "this disk cannot be taken apart (a dynamic disk, or a chain of logical \
             partitions that cannot be followed); back up all of it",
        ));
    }
    let is = |p: &Partition, id: &PartitionId| match id {
        PartitionId::Number(n) => p.number == *n,
        PartitionId::Start(at) => p.start == *at,
    };
    if wanted.is_empty() {
        return Err(Error::other("no partition was chosen"));
    }
    for id in wanted {
        if !table.partitions.iter().any(|p| is(p, id)) {
            let mut numbers: Vec<u32> = table.partitions.iter().map(|p| p.number).collect();
            numbers.sort_unstable();
            return Err(Error::other(format!(
                "the disk has no partition {}; it has {}",
                match id {
                    PartitionId::Number(n) => n.to_string(),
                    PartitionId::Start(at) => format!("at byte {at}"),
                },
                numbers
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
    }
    Ok(Ranges::new(
        table
            .partitions
            .iter()
            .filter(|p| !wanted.iter().any(|id| is(p, id)))
            .map(|p| (p.start, p.len))
            .collect(),
    ))
}

/// Why an image has no partitions to offer.
pub(crate) fn no_table(img: &ImageReader) -> Error {
    Error::other(format!(
        "this image has no readable partition table (it holds: {}). Only an image of a \
         whole disk has partitions to choose from; restore it as it is",
        img.metadata().filesystem.as_deref().unwrap_or("unknown")
    ))
}

/// One partition of the disk inside an image.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PartitionInfo {
    /// The number `restore --partition` takes.
    pub number: u32,
    pub start: u64,
    pub len: u64,
    pub logical: bool,
    /// What the partition table calls it.
    pub type_name: String,
    /// The GPT partition name; empty on MBR disks.
    pub name: String,
    /// The file system found in it.
    pub filesystem: String,
    /// Whether the image holds its contents. Without them only the table
    /// knows it.
    pub included: bool,
    /// Bytes of it the image captured; the rest was free.
    pub captured: u64,
    /// The size the file system declares for itself, if it is one that does.
    pub fs_size: Option<u64>,
}

/// The disk inside an image.
#[derive(Debug, Clone, serde::Serialize)]
pub struct DiskLayout {
    /// "MBR disk", "GPT disk" or "GPT disk (hybrid MBR)".
    pub style: String,
    pub sector_size: u64,
    pub size: u64,
    pub partitions: Vec<PartitionInfo>,
}

/// List the partitions of a whole-disk image, in the order they lie on it.
pub fn list(img: &mut ImageReader) -> Result<DiskLayout> {
    let Some(table) = read_table(img)? else {
        return Err(no_table(img));
    };
    let mut view = ImageView::new(img)?;
    let size = view.size();
    let names = gpt_names(&mut view, &table)?;

    let mut parts = table.partitions.clone();
    parts.sort_by_key(|p| p.start);
    let mut infos = Vec::with_capacity(parts.len());
    for p in &parts {
        let included = !is_omitted(view.image(), p);
        let (filesystem, fs_size) = if included {
            let (kind, fs_size) = look_into(&mut view, p)?;
            (kind.name().to_string(), fs_size)
        } else {
            (String::new(), None)
        };
        infos.push(PartitionInfo {
            number: p.number,
            start: p.start,
            len: p.len,
            logical: p.logical,
            type_name: type_name(p.type_id),
            name: names
                .iter()
                .find(|(n, _)| *n == p.number)
                .map(|(_, name)| name.clone())
                .unwrap_or_default(),
            filesystem,
            included,
            captured: 0,
            fs_size,
        });
    }
    for info in infos.iter_mut().filter(|i| i.included) {
        info.captured = captured(view.img, info.start, info.len);
    }
    Ok(DiskLayout {
        style: table.label(),
        sector_size: table.sector_size,
        size,
        partitions: infos,
    })
}

/// The file system in a partition and the size it declares. Partitions that are
/// never trusted to describe themselves (see `whole_disk_map`) declare none.
pub(crate) fn look_into(disk: &mut dyn ReadAt, p: &Partition) -> Result<(FsKind, Option<u64>)> {
    let mut w = Window::new(disk, p.start, p.len);
    let kind = fsmap::detect(&mut w)?;
    let opaque =
        p.is_ldm() || p.type_id == TypeId::BrokenContainer || p.container_by_type().is_some();
    let declared = if opaque {
        None
    } else {
        fsmap::declared_size(&mut w, kind)?
    };
    Ok((kind, declared))
}

/// Bytes of `[start, start + len)` that lie in blocks the backup read.
fn captured(img: &ImageReader, start: u64, len: u64) -> u64 {
    let bs = img.metadata().block_size as u64;
    if len == 0 || bs == 0 {
        return 0;
    }
    let mut total = 0;
    for i in start / bs..=(start + len - 1) / bs {
        let used = img
            .index()
            .get(i as usize)
            .is_some_and(|e| e.kind != BlockKind::Unallocated);
        if used {
            let lo = (i * bs).max(start);
            let hi = ((i + 1) * bs).min(start + len);
            total += hi - lo;
        }
    }
    total
}

/// The names of GPT entries, by partition number.
fn gpt_names(disk: &mut dyn ReadAt, table: &PartitionTable) -> Result<Vec<(u32, String)>> {
    if table.style != parttable::Style::Gpt {
        return Ok(Vec::new());
    }
    let size = disk.size();
    let Some(raw) = parttable::read_raw_gpt(disk, size, table.sector_size)? else {
        return Ok(Vec::new());
    };
    let entry_size = u32::from_le_bytes(raw.head[84..88].try_into().unwrap()) as usize;
    Ok(raw
        .entries
        .chunks_exact(entry_size)
        .enumerate()
        .filter(|(_, e)| e[..16].iter().any(|&b| b != 0))
        .map(|(i, e)| {
            let units: Vec<u16> = e[56..128]
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .take_while(|&u| u != 0)
                .collect();
            // Anybody can write a name into a table; keep control characters
            // out of the terminal.
            let name = String::from_utf16_lossy(&units)
                .chars()
                .filter(|c| !c.is_control())
                .collect();
            (i as u32 + 1, name)
        })
        .collect())
}

/// A GPT GUID as it is usually written; the first three groups are stored
/// little-endian.
fn guid_string(g: &[u8; 16]) -> String {
    format!(
        "{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{}",
        u32::from_le_bytes(g[0..4].try_into().unwrap()),
        u16::from_le_bytes(g[4..6].try_into().unwrap()),
        u16::from_le_bytes(g[6..8].try_into().unwrap()),
        g[8],
        g[9],
        g[10..]
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect::<String>()
    )
}

/// What the partition table says a partition is for.
pub(crate) fn type_name(t: TypeId) -> String {
    let name = match t {
        TypeId::Unknown => "unknown",
        TypeId::BrokenContainer => "extended (chain unreadable)",
        TypeId::Mbr(b) => match b {
            0x01 => "FAT12",
            0x04 | 0x06 | 0x0E => "FAT16",
            0x07 => "NTFS/exFAT",
            0x0B | 0x0C => "FAT32",
            0x27 => "Windows recovery",
            0x42 => "Windows dynamic (LDM)",
            0x82 => "Linux swap",
            0x83 => "Linux",
            0x8E => "Linux LVM",
            0xEE => "GPT protective",
            0xEF => "EFI system",
            0xFD => "Linux RAID",
            _ => return format!("type 0x{b:02X}"),
        },
        TypeId::Gpt(g) => match guid_string(&g).as_str() {
            "C12A7328-F81F-11D2-BA4B-00A0C93EC93B" => "EFI system",
            "E3C9E316-0B5C-4DB8-817D-F92DF00215AE" => "Microsoft reserved",
            "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7" => "Windows basic data",
            "DE94BBA4-06D1-4D40-A16A-BFD50179D6AC" => "Windows recovery",
            "5808C8AA-7E8F-42E0-85D2-E1E90434CFB3" => "LDM metadata",
            "AF9B60A0-1431-4F62-BC68-3311714A69AD" => "LDM data",
            "0FC63DAF-8483-4772-8E79-3D69D8477DE4" => "Linux filesystem",
            "0657FD6D-A4AB-43C4-84E5-0933C84B4F4F" => "Linux swap",
            "4F68BCE3-E8CD-4DB1-96E7-FBCAF984B709" => "Linux root (x86-64)",
            "933AC7E1-2EB4-4F13-B844-0E14E2AEF915" => "Linux home",
            "A19D880F-05FC-4D3B-A006-743F0F84911E" => "Linux RAID",
            "E6D6D379-F507-44C2-A23C-238F2A3DF928" => "Linux LVM",
            "21686148-6449-6E6F-744E-656564454649" => "BIOS boot",
            other => return other.to_string(),
        },
    };
    name.to_string()
}

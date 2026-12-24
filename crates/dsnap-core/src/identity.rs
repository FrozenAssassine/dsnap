//! Which disk or volume this is, by what is written on it.
//!
//! `HD4` is whatever Windows counts fourth today, and `E:` whatever was
//! plugged in last. The number a disk or file system was given when it was
//! made stays with it.

use crate::error::Result;
use crate::format::to_hex;
use crate::fsmap::parttable::{self, Style};
use crate::fsmap::ReadAt;
use crate::source::{resolve_source_path, Source};

/// The identity of what `source_id` names now; `None` if it carries none.
pub fn of(source_id: &str) -> Result<Option<String>> {
    read(&mut Source::open_path(&resolve_source_path(source_id))?)
}

pub fn read(src: &mut dyn ReadAt) -> Result<Option<String>> {
    if let Some(t) = parttable::read(src)? {
        return Ok(match t.style {
            Style::Gpt => id(src, "gpt", t.sector_size + 56, 16),
            Style::Mbr => id(src, "mbr", 440, 4),
        });
    }
    let mut boot = [0u8; 512];
    if src.size() < 4096 || src.read_at(0, &mut boot).is_err() {
        return Ok(None);
    }
    Ok(if &boot[3..11] == b"NTFS    " {
        id(src, "ntfs", 0x48, 8)
    } else if &boot[3..11] == b"EXFAT   " {
        id(src, "exfat", 0x64, 4)
    } else if &boot[82..87] == b"FAT32" {
        id(src, "fat", 0x43, 4)
    } else if &boot[54..57] == b"FAT" {
        id(src, "fat", 0x27, 4)
    } else if &boot[..4] == b"XFSB" {
        id(src, "xfs", 32, 16)
    } else if has(src, 1024 + 0x38, &[0x53, 0xEF]) {
        id(src, "ext", 1024 + 0x68, 16)
    } else if has(src, 0x10040, b"_BHRfS_M") {
        id(src, "btrfs", 0x10020, 16)
    } else {
        None
    })
}

fn has(src: &mut dyn ReadAt, at: u64, magic: &[u8]) -> bool {
    bytes(src, at, magic.len()).as_deref() == Some(magic)
}

/// `len` bytes at `at`, which need not lie on a sector boundary.
fn bytes(src: &mut dyn ReadAt, at: u64, len: usize) -> Option<Vec<u8>> {
    let start = at / 4096 * 4096;
    let mut page = vec![0u8; 4096];
    if start + 4096 > src.size() {
        return None;
    }
    src.read_at(start, &mut page).ok()?;
    let from = (at - start) as usize;
    page.get(from..from + len).map(<[u8]>::to_vec)
}

fn id(src: &mut dyn ReadAt, kind: &str, at: u64, len: usize) -> Option<String> {
    let b = bytes(src, at, len)?;
    // All zeros is a number nobody has given.
    b.iter()
        .any(|&x| x != 0)
        .then(|| format!("{kind}:{}", to_hex(&b)))
}

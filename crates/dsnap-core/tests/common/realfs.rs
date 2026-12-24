//! Real file systems, made by the platform's own mkfs tools (see
//! `dsnap-test/make-linux-fixtures.sh`) and stored gzip-compressed under
//! `tests/fixtures`. A reader checked only against images this crate built
//! itself can only prove it agrees with its author; these prove it agrees with
//! mke2fs, mkfs.xfs and the rest.
//!
//! The oracle is the same for every file system: back the image up reading
//! only what the reader says is used, restore it into a zeroed file, and
//! require the result to be byte-identical. A fresh file system holds only
//! zeros in its free space, so any skipped block that held data shows up.

#![allow(dead_code)]

use dsnap_core::backup::{backup, BackupOptions, Progress};
use dsnap_core::codec::Codec;
use dsnap_core::fsmap::{self, UsedMap};
use dsnap_core::restore::{restore, RestoreOptions};
use dsnap_core::source::Source;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Image block size the tests back up with.
pub const BS: u64 = 64 * 1024;

pub fn load(name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(format!("{name}.img.gz"));
    let f = std::fs::File::open(&path)
        .unwrap_or_else(|e| panic!("fixture {} missing: {e}", path.display()));
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(f)
        .read_to_end(&mut out)
        .unwrap_or_else(|e| panic!("fixture {name} is not valid gzip: {e}"));
    out
}

pub fn write(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, bytes).unwrap();
    p
}

/// What the file-system readers make of this image: the map and its report
/// line, or `None` when the whole thing would be read.
pub fn map_of(bytes: &[u8], dir: &Path) -> Option<(UsedMap, String)> {
    map_of_block(bytes, dir, BS)
}

pub fn map_of_block(bytes: &[u8], dir: &Path, block: u64) -> Option<(UsedMap, String)> {
    let p = write(dir, "map.img", bytes);
    let mut src = Source::open_path(&p).unwrap();
    fsmap::used_map(&mut src, block).unwrap()
}

/// Back up `bytes` using the used-block map, restore into a new zeroed file
/// and return what came out.
pub fn round_trip(bytes: &[u8], dir: &Path, block: u32) -> Vec<u8> {
    let p = write(dir, "src.img", bytes);
    let image = dir.join("x.dsna");
    let _ = std::fs::remove_file(&image);
    backup(
        p.to_str().unwrap(),
        &image,
        &BackupOptions {
            block_size: block,
            codec: Codec::Lz4,
            used_blocks_only: true,
            ..Default::default()
        },
        &mut |_: &Progress| true,
    )
    .unwrap();
    let out = dir.join("restored.img");
    let _ = std::fs::remove_file(&out);
    restore(
        &image,
        out.to_str().unwrap(),
        &RestoreOptions {
            verify_blocks: true,
            ..Default::default()
        },
        &mut |_: &Progress| true,
    )
    .unwrap();
    std::fs::read(out).unwrap()
}

/// The first byte at which two images differ, with the block it falls in.
pub fn first_difference(a: &[u8], b: &[u8]) -> Option<String> {
    if a.len() != b.len() {
        return Some(format!("length {} against {}", a.len(), b.len()));
    }
    a.iter().zip(b).position(|(x, y)| x != y).map(|i| {
        format!(
            "byte {i} (block {} of {} bytes) is {:#04x} in the original, {:#04x} after the restore",
            i as u64 / BS,
            BS,
            a[i],
            b[i]
        )
    })
}

/// Outcome of the oracle for one image.
pub struct Checked {
    /// The report line, `None` when the file system was read in full.
    pub desc: Option<String>,
    pub used: u64,
    pub total: u64,
}

/// Map `bytes`, back it up with that map, restore it, and require equality.
pub fn check(bytes: &[u8], what: &str) -> Checked {
    check_block(bytes, what, BS)
}

/// As [`check`] with another image block size. The smallest, 4 KiB, makes the
/// map as fine-grained as a file system block, so a bit run marked a little
/// short is no longer hidden inside a block that something else marks.
pub fn check_block(bytes: &[u8], what: &str, block: u64) -> Checked {
    let dir = tempfile::tempdir().unwrap();
    let map = map_of_block(bytes, dir.path(), block);
    let restored = round_trip(bytes, dir.path(), block as u32);
    if let Some(d) = first_difference(bytes, &restored) {
        panic!("{what}: the restored image differs: {d}");
    }
    match map {
        Some((m, desc)) => Checked {
            desc: Some(desc),
            used: m.used_count(),
            total: m.block_count(),
        },
        None => Checked {
            desc: None,
            used: 0,
            total: bytes.len() as u64 / block,
        },
    }
}

/// `check`, and the reader must have mapped it and left most of it out.
pub fn check_mapped(bytes: &[u8], what: &str, expect_desc: &str, max_used_percent: u64) -> Checked {
    let c = check(bytes, what);
    assert_eq!(c.desc.as_deref(), Some(expect_desc), "{what}");
    assert!(
        c.used * 100 <= c.total * max_used_percent,
        "{what}: {} of {} blocks read, expected at most {max_used_percent}%",
        c.used,
        c.total
    );
    c
}

/// The free ranges of a *used* file system, as its own tool listed them (see
/// `dsnap-test/make-free-lists.sh`): `(start byte, length)`.
pub fn free_ranges(name: &str) -> Vec<(u64, u64)> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(format!("{name}.free"));
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("free list {} missing: {e}", path.display()))
        .lines()
        .map(|l| {
            let mut it = l.split_whitespace().map(|v| v.parse::<u64>().unwrap());
            (it.next().unwrap(), it.next().unwrap())
        })
        .collect()
}

/// The oracle for a file system that has been used: deleted data lingers in
/// free space, and an image of the used blocks does not carry it. So every
/// byte outside the free ranges must be identical, and inside them a restored
/// byte may be the original or zero, nothing else.
pub fn check_used(name: &str, expect_desc: &str, block: u64, max_used_percent: u64) {
    let original = load(name);
    let dir = tempfile::tempdir().unwrap();
    let (map, desc) = map_of_block(&original, dir.path(), block).expect("should be mapped");
    assert_eq!(desc, expect_desc, "{name}");
    assert!(
        map.used_count() * 100 <= map.block_count() * max_used_percent,
        "{name}: {} of {} blocks read, expected at most {max_used_percent}%",
        map.used_count(),
        map.block_count()
    );
    let restored = round_trip(&original, dir.path(), block as u32);
    assert_eq!(restored.len(), original.len(), "{name}");

    let ranges = free_ranges(name);
    assert!(
        !ranges.is_empty(),
        "{name}: an empty free list proves nothing"
    );
    let mut free = vec![false; original.len()];
    for (start, len) in ranges {
        free[start as usize..(start + len) as usize].fill(true);
    }
    if let Some(i) =
        (0..original.len()).find(|&i| original[i] != restored[i] && !(free[i] && restored[i] == 0))
    {
        panic!(
            "{name}: byte {i} is {:#04x} in the original, {:#04x} after the restore, and the file system {}",
            original[i],
            restored[i],
            if free[i] { "calls it free" } else { "is using it" }
        );
    }
}

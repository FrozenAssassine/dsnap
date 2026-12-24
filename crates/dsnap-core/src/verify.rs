//! Checking that an image is intact, and that it matches a live volume.

use crate::backup::Progress;
use crate::error::{Error, Result};
use crate::exclude::Ranges;
use crate::image::{self, ImageReader};
use crate::source::Source;
use std::path::Path;

#[derive(Debug, Clone, Default)]
pub struct VerifyReport {
    pub blocks_checked: u64,
    pub bytes_checked: u64,
    /// Blocks whose contents did not match their recorded hash.
    pub bad_blocks: Vec<u64>,
    /// Blocks that could not be read at all.
    pub unreadable_blocks: Vec<u64>,
    /// Blocks that live in the parent image, which was not supplied, and
    /// so could not be checked here. Not damage.
    pub blocks_needing_parent: u64,
    /// Bytes the source would not give up when the backup was made. The
    /// image is intact; it never had them.
    pub lost_at_backup: u64,
}

impl VerifyReport {
    pub fn is_ok(&self) -> bool {
        self.bad_blocks.is_empty() && self.unreadable_blocks.is_empty()
    }
}

/// Read every block of an image and compare it with the hash stored at
/// backup time.
///
/// Verification does not stop at the first bad block: a damaged image is
/// much more useful when you know how much of it is still good.
/// Check an image against the hashes recorded when it was written.
///
/// A differential image whose parent is not supplied is still checked as
/// far as it can be: the blocks it stores itself are verified, and the
/// ones that live in the parent are counted in
/// [`VerifyReport::blocks_needing_parent`]. That is more useful than
/// refusing to look at the image at all.
pub fn verify(
    image_path: &Path,
    parent: Option<&Path>,
    password: Option<&str>,
    progress: &mut dyn FnMut(&Progress) -> bool,
) -> Result<VerifyReport> {
    let mut img = image::open_with_parent(image_path, parent, password)?;
    verify_reader(&mut img, progress)
}

pub fn verify_reader(
    img: &mut ImageReader,
    progress: &mut dyn FnMut(&Progress) -> bool,
) -> Result<VerifyReport> {
    let block_count = img.block_count();
    let mut report = VerifyReport {
        lost_at_backup: img.metadata().unreadable.iter().map(|r| r.1).sum(),
        ..Default::default()
    };
    let mut prog = Progress {
        blocks_total: block_count,
        ..Default::default()
    };
    let mut buf = Vec::new();
    for i in 0..block_count {
        // Without the parent, blocks that live there cannot be read; count
        // them rather than reporting them as damage.
        if img.kind_in_chain(i) == crate::format::BlockKind::Unchanged {
            report.blocks_needing_parent += 1;
            report.blocks_checked += 1;
            prog.blocks_done += 1;
            continue;
        }
        match img.read_block(i, &mut buf) {
            Ok(()) => {
                let expected = img.index()[i as usize].hash;
                if blake3::hash(&buf).as_bytes() != &expected {
                    report.bad_blocks.push(i);
                }
                report.bytes_checked += buf.len() as u64;
            }
            Err(_) => report.unreadable_blocks.push(i),
        }
        report.blocks_checked += 1;
        prog.blocks_done += 1;
        prog.bytes_read = report.bytes_checked;
        if (prog.blocks_done % 32 == 0 || prog.blocks_done == block_count) && !progress(&prog) {
            return Err(Error::Cancelled);
        }
    }
    progress(&prog);
    Ok(report)
}

#[derive(Debug, Clone, Default)]
pub struct CompareReport {
    /// Blocks whose contents were actually compared.
    pub blocks_compared: u64,
    pub differing_blocks: Vec<u64>,
    /// Blocks the file system called free, or that were left out or
    /// unreadable: the image does not hold them, so they cannot be compared.
    /// Not a difference.
    pub blocks_free: u64,
}

impl CompareReport {
    pub fn is_identical(&self) -> bool {
        self.differing_blocks.is_empty()
    }
}

/// Compare an image against a live source, block by block.
///
/// Only the blocks the backup actually captured are compared. Free space
/// is skipped on purpose: a used-clusters-only image stores zeros there,
/// while the live volume still holds whatever deleted files left behind,
/// so comparing it would report a difference on every real volume. The
/// skipped blocks are counted in [`CompareReport::blocks_free`].
pub fn compare_with_source(
    image_path: &Path,
    source_id: &str,
    parent: Option<&Path>,
    password: Option<&str>,
    progress: &mut dyn FnMut(&Progress) -> bool,
) -> Result<CompareReport> {
    let mut img = image::open_with_parent(image_path, parent, password)?;
    img.ensure_ready()?;
    let mut src = Source::open(source_id)?;

    if src.size() < img.metadata().source_size {
        return Err(Error::other(format!(
            "{} is {} bytes but the image holds {} bytes",
            source_id,
            src.size(),
            img.metadata().source_size
        )));
    }

    let bs = img.metadata().block_size as u64;
    let block_count = img.block_count();
    let mut report = CompareReport::default();
    let mut prog = Progress {
        blocks_total: block_count,
        ..Default::default()
    };
    // What the image never held is no difference.
    let meta = img.metadata();
    let absent =
        Ranges::new([&meta.excluded[..], &meta.unreadable[..], &meta.omitted[..]].concat());
    let mut from_image = Vec::new();
    let mut from_source = vec![0u8; bs as usize];

    for i in 0..block_count {
        let kind = img.index()[i as usize].kind;
        if kind == crate::format::BlockKind::Unallocated {
            report.blocks_free += 1;
            prog.blocks_done += 1;
            continue;
        }
        let len = img.block_len(i);
        img.read_block(i, &mut from_image)?;
        let live = &mut from_source[..len];
        if absent.covers(i * bs, len as u64) {
            report.blocks_free += 1;
            prog.blocks_done += 1;
            continue;
        }
        src.read_at(i * bs, live)?;
        absent.blank(i * bs, live);
        if from_image != live {
            report.differing_blocks.push(i);
        }
        report.blocks_compared += 1;
        prog.blocks_done += 1;
        if (prog.blocks_done % 32 == 0 || prog.blocks_done == block_count) && !progress(&prog) {
            return Err(Error::Cancelled);
        }
    }
    progress(&prog);
    Ok(report)
}

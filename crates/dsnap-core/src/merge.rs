//! Turning a differential image and what it builds on into one full image.

use crate::backup::Progress;
use crate::codec::Codec;
use crate::error::{Error, Result};
use crate::format::BlockKind;
use crate::hashfile::{self, HashFile};
use crate::image::{self, ImageReader};
use crate::verify;
use crate::writer::{same_file, ImageWriter};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default)]
pub struct MergeOptions {
    pub parent: Option<PathBuf>,
    /// Opens the images, and protects the new one if they were protected.
    pub password: Option<String>,
    /// `None` keeps that of the differential.
    pub codec: Option<Codec>,
    pub split_size: Option<u64>,
    pub write_hash_file: bool,
}

#[derive(Debug, Clone)]
pub struct MergeReport {
    pub parts: Vec<PathBuf>,
    /// The images it was made of, the differential first.
    pub inputs: Vec<PathBuf>,
    pub stored_bytes: u64,
    pub source_size: u64,
    pub blocks: u64,
}

/// Write everything `image` stands for into the new full image `out`, and
/// check that before calling it done. The images it is made of stay.
///
/// The new image keeps the id of the differential, whose contents it has: a
/// later differential taken against that one can be restored with this one.
/// What is zeros in the merged image because it could not be read or was left
/// out: for each block, what the image it comes from says about it.
pub type Places = Vec<(u64, u64)>;
#[doc(hidden)]
pub fn lost_in_chain(img: &ImageReader, bs: u64) -> (Places, Places) {
    let mut out = (Vec::new(), Vec::new());
    let mut level = Some(img);
    // Blocks no image above this one has.
    let mut open: Vec<bool> = vec![true; img.block_count() as usize];
    while let Some(i) = level {
        let m = i.metadata();
        for (list, into) in [(&m.unreadable, &mut out.0), (&m.excluded, &mut out.1)] {
            for &(at, len) in list {
                let end = at.saturating_add(len);
                for b in at / bs..end.div_ceil(bs).min(img.block_count()) {
                    let kind = i.index()[b as usize].kind;
                    if open[b as usize] && kind != BlockKind::Unchanged {
                        let from = at.max(b * bs);
                        into.push((from, end.min((b + 1) * bs) - from));
                    }
                }
            }
        }
        for (o, e) in open.iter_mut().zip(i.index()) {
            *o &= e.kind == BlockKind::Unchanged;
        }
        level = i.parent();
    }
    let tidy = |v| crate::exclude::Ranges::new(v).as_slice().to_vec();
    (tidy(out.0), tidy(out.1))
}

pub fn merge(
    image: &Path,
    out: &Path,
    opts: &MergeOptions,
    progress: &mut dyn FnMut(&Progress) -> bool,
) -> Result<MergeReport> {
    let mut img = image::open_with_parent(image, opts.parent.as_deref(), opts.password.as_deref())?;
    if !img.is_differential() {
        return Err(Error::other(format!(
            "{} is a full image already",
            image.display()
        )));
    }
    img.ensure_ready()?;
    let mut inputs = Vec::new();
    let mut encrypted = false;
    let mut next: Option<&ImageReader> = Some(&img);
    while let Some(i) = next {
        if i.part_paths().iter().any(|p| same_file(p, out)) {
            return Err(Error::other(format!(
                "{} is one of the images to be merged; give the result another name",
                out.display()
            )));
        }
        encrypted |= i.metadata().encryption.is_some();
        inputs.push(i.path().to_path_buf());
        next = i.parent();
    }

    // Images without a password open with any; that must not quietly decide
    // whether the result has one.
    let password = opts.password.as_deref().filter(|_| encrypted);
    let codec = opts.codec.unwrap_or(img.metadata().codec);
    let mut w = ImageWriter::create(out, opts.split_size, codec, password)?;
    let mut prog = Progress {
        blocks_total: img.block_count(),
        ..Default::default()
    };
    let mut buf = Vec::new();
    for i in 0..img.block_count() {
        let hash = img.index()[i as usize].hash;
        match img.kind_in_chain(i) {
            kind @ (BlockKind::Zero | BlockKind::Unallocated) => w.virtual_block(kind, hash),
            _ => {
                img.read_block_verified(i, &mut buf)?;
                w.block(&buf, hash)?;
                prog.blocks_read += 1;
                prog.bytes_read += buf.len() as u64;
            }
        }
        prog.blocks_done += 1;
        prog.bytes_stored = w.stored_bytes();
        if prog.blocks_done % 32 == 0 && !progress(&prog) {
            return Err(Error::Cancelled);
        }
    }

    let mut meta = img.metadata().clone();
    let bs = meta.block_size as u64;
    (meta.unreadable, meta.excluded) = lost_in_chain(&img, bs);
    meta.parent = None;
    meta.tool_version = crate::VERSION.to_string();
    meta.split_size = opts.split_size;
    let (parts, index) = w.finish(&mut meta, false)?;

    let checked = verify::verify(out, None, password, &mut |_| progress(&prog));
    let failure = match checked {
        Ok(r) if r.is_ok() => None,
        Ok(_) => Some(Error::other(
            "the merged image did not come out right and was removed; the images it was \
             made of are as they were",
        )),
        Err(e) => Some(e),
    };
    if let Some(e) = failure {
        for p in &parts {
            let _ = std::fs::remove_file(p);
        }
        return Err(e);
    }
    let sidecar = hashfile::sidecar_path(out);
    if opts.write_hash_file {
        HashFile::from_index(&meta, &index).write(&sidecar)?;
    }
    Ok(MergeReport {
        parts,
        inputs,
        stored_bytes: meta.stored_bytes,
        source_size: meta.source_size,
        blocks: meta.block_count,
    })
}

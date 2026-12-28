//! Opening and reading a `.dsna` image, and, to look into it, a `.sna` of
//! Drive Snapshot behind the same reader.

use crate::codec::Codec;
use crate::crypto::{self, ImageKey};
use crate::error::{Error, Result};
use crate::format::{self, BlockEntry, BlockKind, Metadata};
use crate::fsmap::ReadAt;
use crate::sna::{self, Sna};
use crate::split::SplitReader;
use std::path::{Path, PathBuf};

/// A readable image. For a differential image, [`ImageReader::attach_parent`]
/// must be called before any block is read.
pub struct ImageReader {
    store: Store,
    path: PathBuf,
    meta: Metadata,
    index: Vec<BlockEntry>,
    key: Option<ImageKey>,
    parent: Option<Box<ImageReader>>,
    scratch: Vec<u8>,
}

/// Where the blocks come from.
enum Store {
    Own(SplitReader),
    /// An image of Drive Snapshot, opened by [`open_to_browse`]. Its blocks
    /// carry checksums of their own rather than hashes in an index.
    Sna(Box<Sna>),
}

/// What is said when a `.sna` is given for anything but looking into it.
const BROWSE_ONLY: &str = "this is an image of Drive Snapshot (.sna): dsnap can mount it and \
     read files from it (mount, ls, extract, info), and nothing else";

impl ImageReader {
    /// Open an image, deriving the encryption key if a password is needed.
    pub fn open(path: &Path, password: Option<&str>) -> Result<Self> {
        if sna::is_sna(path) {
            return Err(Error::other(BROWSE_ONLY));
        }
        let mut reader = SplitReader::open(path)?;

        // The trailer is located twice: in the header, and in the footer,
        // which survives a damaged header. The first place that leads to a
        // trailer whose checksum is right will do.
        let total = reader.total_len();
        let fits = |&(o, l): &(u64, u64)| {
            o >= format::HEADER_LEN && l > 0 && o.checked_add(l).is_some_and(|end| end <= total)
        };
        let mut head = vec![0u8; format::HEADER_LEN.min(total) as usize];
        reader.read_exact_at(0, &mut head)?;
        let from_header = match format::decode_header(&head) {
            Ok(at) => Some(at),
            Err(Error::BadMagic) => None,
            Err(e) => return Err(e),
        };
        let from_footer = match total.checked_sub(format::FOOTER_LEN) {
            None => Err(Error::CorruptTrailer("image is too short".into())),
            Some(at) => {
                let mut foot = vec![0u8; format::FOOTER_LEN as usize];
                reader
                    .read_exact_at(at, &mut foot)
                    .and_then(|()| format::decode_footer(&foot))
            }
        };
        let no_image = from_header.is_none() && from_footer.is_err();
        let mut places: Vec<(u64, u64)> = from_header.into_iter().collect();
        let mut failure = match from_footer {
            Ok(at) => {
                places.push(at);
                Error::CorruptTrailer("trailer locator points outside the image".into())
            }
            Err(_) if no_image && total < format::FOOTER_LEN => Error::BadMagic,
            Err(e) => e,
        };
        let mut found = None;
        for (off, len) in places.into_iter().filter(fits) {
            let mut trailer = vec![0u8; len as usize];
            let read = reader
                .read_exact_at(off, &mut trailer)
                .and_then(|()| format::decode_trailer(&trailer));
            match read {
                Ok(t) => {
                    found = Some(t);
                    break;
                }
                Err(e) => failure = e,
            }
        }
        let (meta, index) = found.ok_or(failure)?;

        let key = match (&meta.encryption, password) {
            (None, _) => None,
            (Some(_), None) => return Err(Error::PasswordRequired),
            (Some(enc), Some(pw)) => {
                let salt: [u8; crypto::SALT_LEN] = enc
                    .salt
                    .as_slice()
                    .try_into()
                    .map_err(|_| Error::CorruptMetadata("bad salt length".into()))?;
                let prefix: [u8; crypto::NONCE_PREFIX_LEN] = enc
                    .nonce_prefix
                    .as_slice()
                    .try_into()
                    .map_err(|_| Error::CorruptMetadata("bad nonce prefix".into()))?;
                let k = ImageKey::derive(pw, &salt, prefix)?;
                crypto::verify_password(&k, &enc.check)?;
                Some(k)
            }
        };

        Ok(ImageReader {
            store: Store::Own(reader),
            path: path.to_path_buf(),
            meta,
            index,
            key,
            parent: None,
            scratch: Vec::new(),
        })
    }

    /// An image of Drive Snapshot as a reader: a volume in blocks of the
    /// usual size, those that hold nothing marked as free.
    fn from_sna(path: &Path, sna: Sna) -> Self {
        let info = sna.info();
        let block_size = format::DEFAULT_BLOCK_SIZE;
        let block_count = info.size.div_ceil(block_size as u64);
        let index = (0..block_count)
            .map(|i| {
                let from = i * block_size as u64;
                let kind = if sna.holds(from, from + block_size as u64) {
                    BlockKind::Present
                } else {
                    BlockKind::Unallocated
                };
                BlockEntry::virtual_block(kind, [0; 32])
            })
            .collect();
        let meta = Metadata {
            image_id: info.id.clone(),
            tool_version: "Drive Snapshot".into(),
            created_unix: info.created_unix,
            source_label: info.source.clone(),
            source_size: info.size,
            block_size,
            block_count,
            codec: Codec::Store,
            used_blocks_only: true,
            filesystem: None,
            computer_name: Some(info.computer.clone()),
            split_size: None,
            part_count: info.parts.len() as u32,
            parent: None,
            encryption: None,
            stored_blocks: info.stored_blocks,
            stored_bytes: info.stored_bytes,
            sector_size: info.sector_size,
            excluded: Vec::new(),
            exclude_patterns: Vec::new(),
            unreadable: Vec::new(),
            omitted: Vec::new(),
            source_identity: None,
        };
        ImageReader {
            store: Store::Sna(Box::new(sna)),
            path: path.to_path_buf(),
            meta,
            index,
            key: None,
            parent: None,
            scratch: Vec::new(),
        }
    }

    /// What a `.sna` says about itself; `None` for an image of dsnap.
    pub fn sna_info(&self) -> Option<&sna::Info> {
        match &self.store {
            Store::Own(_) => None,
            Store::Sna(s) => Some(s.info()),
        }
    }

    pub fn metadata(&self) -> &Metadata {
        &self.meta
    }

    #[doc(hidden)] // for tests
    pub fn metadata_mut(&mut self) -> &mut Metadata {
        &mut self.meta
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn index(&self) -> &[BlockEntry] {
        &self.index
    }

    pub fn part_paths(&self) -> Vec<PathBuf> {
        match &self.store {
            Store::Own(r) => r.part_paths(),
            Store::Sna(s) => s.info().parts.clone(),
        }
    }

    /// True when this image only stores what changed since a parent.
    pub fn is_differential(&self) -> bool {
        self.meta.parent.is_some()
    }

    /// True when the parent image is available, so every block can be read.
    pub fn has_parent(&self) -> bool {
        self.parent.is_some()
    }

    /// Attach the full image this differential was built against.
    pub fn attach_parent(&mut self, parent: ImageReader) -> Result<()> {
        let want = self
            .meta
            .parent
            .as_ref()
            .ok_or_else(|| Error::other("this image is not a differential image"))?;
        if parent.meta.image_id != want.image_id {
            return Err(Error::ParentMismatch {
                expected: want.image_id.clone(),
                found: parent.meta.image_id.clone(),
            });
        }
        if parent.meta.block_size != self.meta.block_size {
            return Err(Error::BlockSizeMismatch {
                a: self.meta.block_size,
                b: parent.meta.block_size,
            });
        }
        if parent.meta.source_size != self.meta.source_size {
            return Err(Error::other(format!(
                "the parent image is of {} bytes, this one of {}",
                parent.meta.source_size, self.meta.source_size
            )));
        }
        self.parent = Some(Box::new(parent));
        Ok(())
    }

    pub fn parent(&self) -> Option<&ImageReader> {
        self.parent.as_deref()
    }

    /// Error out early if a differential image has no parent attached, or
    /// that one lacks its own.
    pub fn ensure_ready(&self) -> Result<()> {
        match (&self.meta.parent, &self.parent) {
            (Some(p), None) => Err(Error::ParentMissing {
                parent: p.image_id.clone(),
            }),
            (_, Some(parent)) => parent.ensure_ready(),
            (None, None) => Ok(()),
        }
    }

    /// What block `i` is once the images this one builds on are taken into
    /// account: `Unchanged` only if the one that has it is not attached.
    pub fn kind_in_chain(&self, i: u64) -> BlockKind {
        match (self.index.get(i as usize).map(|e| e.kind), &self.parent) {
            (Some(BlockKind::Unchanged), Some(p)) => p.kind_in_chain(i),
            (Some(kind), _) => kind,
            (None, _) => BlockKind::Unallocated,
        }
    }

    pub fn block_count(&self) -> u64 {
        self.meta.block_count
    }

    /// Length in bytes of block `i`; the final block is usually short.
    pub fn block_len(&self, i: u64) -> usize {
        let bs = self.meta.block_size as u64;
        let start = i * bs;
        if start >= self.meta.source_size {
            return 0;
        }
        bs.min(self.meta.source_size - start) as usize
    }

    /// Read block `i` as plaintext into `out`.
    pub fn read_block(&mut self, i: u64, out: &mut Vec<u8>) -> Result<()> {
        let len = self.block_len(i);
        out.clear();
        out.resize(len, 0);
        if len == 0 {
            return Ok(());
        }
        let reader = match &mut self.store {
            Store::Own(r) => r,
            Store::Sna(s) => return s.read_at(i * self.meta.block_size as u64, out),
        };
        let entry = *self
            .index
            .get(i as usize)
            .ok_or_else(|| Error::other(format!("block {i} is outside the index")))?;

        match entry.kind {
            BlockKind::Zero | BlockKind::Unallocated => {
                // Already zero-filled.
                return Ok(());
            }
            BlockKind::Unchanged => {
                let parent = self.parent.as_mut().ok_or_else(|| Error::ParentMissing {
                    parent: self
                        .meta
                        .parent
                        .as_ref()
                        .map(|p| p.image_id.clone())
                        .unwrap_or_default(),
                })?;
                return parent.read_block(i, out);
            }
            BlockKind::Present => {}
        }

        self.scratch.clear();
        self.scratch.resize(entry.stored_len as usize, 0);
        reader.read_exact_at(entry.offset, &mut self.scratch)?;

        let plain_compressed = match &self.key {
            Some(k) => k.decrypt(i, &self.scratch)?,
            None => std::mem::take(&mut self.scratch),
        };

        let data = if entry.compressed {
            self.meta.codec.decompress(&plain_compressed, len)?
        } else {
            if plain_compressed.len() != len {
                return Err(Error::other(format!(
                    "block {i} holds {} bytes, expected {len}",
                    plain_compressed.len()
                )));
            }
            plain_compressed
        };

        out.clear();
        out.extend_from_slice(&data);
        Ok(())
    }

    /// Read a block and check it against the hash recorded at backup time.
    pub fn read_block_verified(&mut self, i: u64, out: &mut Vec<u8>) -> Result<()> {
        self.read_block(i, out)?;
        // A `.sna` checks each block it stores as it is read.
        if matches!(self.store, Store::Sna(_)) {
            return Ok(());
        }
        let expected = self.index[i as usize].hash;
        if blake3::hash(out).as_bytes() != &expected {
            return Err(Error::BlockChecksum { index: i });
        }
        Ok(())
    }

    pub fn codec(&self) -> Codec {
        self.meta.codec
    }
}

/// Open an image together with its parent, if `parent_path` is given.
///
/// When that is a differential image too, the ones it builds on are looked
/// for by their ids in the folders of the two.
///
/// A missing parent is **not** an error here: `verify` can still check the
/// blocks an image stores itself. Callers that must read every block --
/// restore, export, compare -- call [`ImageReader::ensure_ready`] and get
/// a clear error then.
pub fn open_with_parent(
    path: &Path,
    parent_path: Option<&Path>,
    password: Option<&str>,
) -> Result<ImageReader> {
    let mut img = ImageReader::open(path, password)?;
    let Some(parent_path) = parent_path.filter(|_| img.is_differential()) else {
        return Ok(img);
    };
    let mut chain = vec![ImageReader::open(parent_path, password)?];
    while let Some(want) = chain.last().and_then(|i| i.meta.parent.clone()) {
        let last = chain.last().map(|i| i.path.clone()).unwrap_or_default();
        // Ids are random, so a loop is no accident; it must not hang us.
        let looping = chain.iter().any(|i| i.meta.image_id == want.image_id);
        match find_image(&want.image_id, &[&last, path]).filter(|_| !looping) {
            Some(p) => chain.push(ImageReader::open(&p, password)?),
            None => break,
        }
    }
    let mut below: Option<ImageReader> = None;
    while let Some(mut i) = chain.pop() {
        if let Some(b) = below.take() {
            i.attach_parent(b)?;
        }
        below = Some(i);
    }
    img.attach_parent(below.expect("the chain has a first image"))?;
    Ok(img)
}

/// Open an image to look into it: one of dsnap, as [`open_with_parent`] does,
/// or one of Drive Snapshot. For a differential `.sna` the full image is
/// found by itself or is `parent_path`.
pub fn open_to_browse(
    path: &Path,
    parent_path: Option<&Path>,
    password: Option<&str>,
) -> Result<ImageReader> {
    if !sna::is_sna(path) {
        return open_with_parent(path, parent_path, password);
    }
    let sna = Sna::open(path, parent_path, password)?;
    Ok(ImageReader::from_sna(path, sna))
}

/// The files of the images `path` builds on, as far as they are found.
pub fn ancestors(path: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut at = path.to_path_buf();
    while let Some(p) = find_parent(&at) {
        if out.contains(&p) {
            break;
        }
        out.push(p.clone());
        at = p;
    }
    out
}

/// The image a differential was taken against, if it lies in the same folder.
/// `None` for a full image, too.
pub fn find_parent(path: &Path) -> Option<PathBuf> {
    // Whatever is wrong with the image is for `open` to say.
    let parent = read_metadata(path).ok()?.parent?;
    find_image(&parent.image_id, &[path])
}

/// Look for the image `id` in the folders these files lie in.
pub fn find_image(id: &str, beside: &[&Path]) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for p in beside {
        let dir = match p.parent() {
            Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
            _ => PathBuf::from("."),
        };
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs.iter().find_map(|d| {
        // A merged image has the id of the differential it was made from. Of
        // the two, the one that needs no parent is the better one.
        images_in(d)
            .into_iter()
            .filter(|(_, m)| m.image_id == id)
            .min_by_key(|(_, m)| m.parent.is_some())
            .map(|(p, _)| p)
    })
}

/// The images in a folder, with what they say about themselves. No password
/// is needed for that. What cannot be read is left out.
pub fn images_in(dir: &Path) -> Vec<(PathBuf, Metadata)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<(PathBuf, Metadata)> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("dsna"))
        })
        .filter_map(|p| {
            let m = read_metadata(&p).ok()?;
            Some((p, m))
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// What an image says about itself, without reading its index. The checksum
/// of the whole trailer is not checked, so this is for finding images, not
/// for trusting them.
fn read_metadata(path: &Path) -> Result<Metadata> {
    let mut r = SplitReader::open(path)?;
    let mut head = [0u8; 28];
    r.read_exact_at(0, &mut head)?;
    let (at, len) = format::decode_header(&head)?;
    let mut n = [0u8; 4];
    r.read_exact_at(at, &mut n)?;
    let n = u32::from_le_bytes(n) as u64;
    if n + 8 > len || len > r.total_len() {
        return Err(Error::CorruptTrailer("trailer truncated".into()));
    }
    let mut json = vec![0u8; n as usize];
    r.read_exact_at(at.saturating_add(8), &mut json)?;
    serde_json::from_slice(&json).map_err(|e| Error::CorruptMetadata(e.to_string()))
}

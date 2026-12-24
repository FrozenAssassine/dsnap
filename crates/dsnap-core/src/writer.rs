//! Writing an image file: header, blocks, index, footer.

use crate::codec::Codec;
use crate::crypto::{self, ImageKey};
use crate::error::{Error, Result};
use crate::format::{self, BlockEntry, BlockKind, EncryptionMeta, Metadata};
use crate::split::SplitWriter;
use rand::RngCore;
use std::path::{Path, PathBuf};

/// Takes the blocks of an image in order. Dropped before [`finish`], it takes
/// away what it has written.
///
/// [`finish`]: ImageWriter::finish
pub(crate) struct ImageWriter {
    w: SplitWriter,
    codec: Codec,
    key: Option<ImageKey>,
    encryption: Option<EncryptionMeta>,
    index: Vec<BlockEntry>,
    packed: Vec<u8>,
    stored_blocks: u64,
    stored_bytes: u64,
}

impl ImageWriter {
    pub fn create(
        out: &Path,
        split_size: Option<u64>,
        codec: Codec,
        password: Option<&str>,
    ) -> Result<Self> {
        let (key, encryption) = match password {
            None => (None, None),
            Some(pw) => {
                let mut salt = [0u8; crypto::SALT_LEN];
                let mut prefix = [0u8; crypto::NONCE_PREFIX_LEN];
                rand::thread_rng().fill_bytes(&mut salt);
                rand::thread_rng().fill_bytes(&mut prefix);
                let k = ImageKey::derive(pw, &salt, prefix)?;
                let check = crypto::password_check(&k)?;
                let meta = EncryptionMeta {
                    kdf: "argon2id-v19-m65536-t3-p1".into(),
                    salt: salt.to_vec(),
                    nonce_prefix: prefix.to_vec(),
                    check,
                };
                (Some(k), Some(meta))
            }
        };
        if let Some(dir) = out.parent() {
            if !dir.as_os_str().is_empty() && !dir.exists() {
                std::fs::create_dir_all(dir).map_err(|e| Error::Io {
                    path: dir.to_path_buf(),
                    source: e,
                })?;
            }
        }
        let mut w = SplitWriter::create(out, split_size)?;
        w.write_all(&format::encode_header(0, 0, format::FORMAT_VERSION))?;
        Ok(ImageWriter {
            w,
            codec,
            key,
            encryption,
            index: Vec::new(),
            packed: Vec::new(),
            stored_blocks: 0,
            stored_bytes: 0,
        })
    }

    /// A block nothing is stored for.
    pub fn virtual_block(&mut self, kind: BlockKind, hash: [u8; 32]) {
        self.index.push(BlockEntry::virtual_block(kind, hash));
    }

    /// Compress, encrypt and store a block.
    pub fn block(&mut self, plain: &[u8], hash: [u8; 32]) -> Result<()> {
        let compressed = self.codec.compress(plain, &mut self.packed)?;
        let sealed;
        let payload = match &self.key {
            Some(k) => {
                sealed = k.encrypt(self.index.len() as u64, &self.packed)?;
                &sealed
            }
            None => &self.packed,
        };
        let entry = BlockEntry {
            offset: self.w.position(),
            stored_len: payload.len() as u32,
            kind: BlockKind::Present,
            compressed,
            hash,
        };
        self.w.write_all(payload)?;
        self.stored_bytes += payload.len() as u64;
        self.stored_blocks += 1;
        self.index.push(entry);
        Ok(())
    }

    pub fn stored_bytes(&self) -> u64 {
        self.stored_bytes
    }

    /// Write the index and close the image. What this writer knows itself is
    /// filled into `meta`. `chained` says that the parent needs a parent.
    pub fn finish(
        mut self,
        meta: &mut Metadata,
        chained: bool,
    ) -> Result<(Vec<PathBuf>, Vec<BlockEntry>)> {
        meta.codec = self.codec;
        meta.encryption = self.encryption.take();
        meta.part_count = self.w.part_count();
        meta.stored_blocks = self.stored_blocks;
        meta.stored_bytes = self.stored_bytes;
        // Programs that know only version 1 must not get half way through
        // something they cannot finish.
        let version = if chained || !meta.omitted.is_empty() {
            2
        } else {
            1
        };
        let trailer = format::encode_trailer(meta, &self.index)?;
        let at = self.w.position();
        let len = trailer.len() as u64;
        self.w.write_all(&trailer)?;
        self.w.write_all(&format::encode_footer(at, len))?;
        // Now that the trailer position is known, patch it into the header too.
        self.w
            .write_at(0, &format::encode_header(at, len, version))?;
        Ok((self.w.finish()?, self.index))
    }
}

/// Whether both paths lead to the same existing file.
pub(crate) fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

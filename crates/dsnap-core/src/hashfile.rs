//! The `.dsh` sidecar: per-block hashes of a full backup.
//!
//! A differential backup needs to know what the previous full backup
//! contained. The hashes are already in the image's own trailer, but the
//! image may live somewhere slow or offline, so a small sidecar is written
//! next to it and can be used on its own.

use crate::error::{Error, IoPathExt, Result};
use crate::format::{BlockEntry, Metadata};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const MAGIC: &[u8; 8] = b"DSNAPHSH";
const VERSION: u32 = 1;

#[derive(Debug, Clone)]
pub struct HashFile {
    pub image_id: String,
    pub created_unix: u64,
    pub source_label: String,
    pub block_size: u32,
    pub source_size: u64,
    /// The image itself is a differential one.
    pub differential: bool,
    /// The image is encrypted, so what is taken against it should be, too.
    pub encrypted: bool,
    pub hashes: Vec<[u8; 32]>,
}

/// Conventional sidecar path for an image.
pub fn sidecar_path(image: &Path) -> PathBuf {
    let mut s = image.as_os_str().to_os_string();
    s.push(".dsh");
    PathBuf::from(s)
}

impl HashFile {
    pub fn from_index(meta: &Metadata, index: &[BlockEntry]) -> Self {
        HashFile {
            image_id: meta.image_id.clone(),
            created_unix: meta.created_unix,
            source_label: meta.source_label.clone(),
            block_size: meta.block_size,
            source_size: meta.source_size,
            differential: meta.parent.is_some(),
            encrypted: meta.encryption.is_some(),
            hashes: index.iter().map(|e| e.hash).collect(),
        }
    }

    pub fn write(&self, path: &Path) -> Result<()> {
        let head = serde_json::json!({
            "image_id": self.image_id,
            "created_unix": self.created_unix,
            "source_label": self.source_label,
            "block_size": self.block_size,
            "source_size": self.source_size,
            "block_count": self.hashes.len(),
            "differential": self.differential,
            "encrypted": self.encrypted,
        });
        let json = serde_json::to_vec(&head)
            .map_err(|e| Error::other(format!("cannot serialize hash file: {e}")))?;

        // Under another name until it is whole, like the image.
        let partial = crate::split::partial_path(path);
        let mut f = std::io::BufWriter::new(std::fs::File::create(&partial).path_ctx(&partial)?);
        f.write_all(MAGIC)?;
        f.write_all(&VERSION.to_le_bytes())?;
        f.write_all(&(json.len() as u32).to_le_bytes())?;
        f.write_all(&json)?;
        for h in &self.hashes {
            f.write_all(h)?;
        }
        f.flush()?;
        f.get_ref().sync_all()?;
        drop(f);
        std::fs::rename(&partial, path).path_ctx(path)?;
        Ok(())
    }

    pub fn read(path: &Path) -> Result<Self> {
        let mut f = std::fs::File::open(path).path_ctx(path)?;
        let mut head = [0u8; 16];
        f.read_exact(&mut head)?;
        if &head[0..8] != MAGIC {
            return Err(Error::other(format!(
                "{} is not a dsnap hash file",
                path.display()
            )));
        }
        let version = u32::from_le_bytes(head[8..12].try_into().unwrap());
        if version > VERSION {
            return Err(Error::UnsupportedVersion {
                found: version,
                supported: VERSION,
            });
        }
        let json_len = u32::from_le_bytes(head[12..16].try_into().unwrap()) as usize;
        let mut json = vec![0u8; json_len];
        f.read_exact(&mut json)?;
        let v: serde_json::Value =
            serde_json::from_slice(&json).map_err(|e| Error::CorruptMetadata(e.to_string()))?;

        let block_count = v["block_count"].as_u64().unwrap_or(0) as usize;
        let mut hashes = Vec::with_capacity(block_count);
        let mut buf = [0u8; 32];
        for _ in 0..block_count {
            f.read_exact(&mut buf)?;
            hashes.push(buf);
        }

        Ok(HashFile {
            image_id: v["image_id"].as_str().unwrap_or_default().to_string(),
            created_unix: v["created_unix"].as_u64().unwrap_or(0),
            source_label: v["source_label"].as_str().unwrap_or_default().to_string(),
            block_size: v["block_size"].as_u64().unwrap_or(0) as u32,
            source_size: v["source_size"].as_u64().unwrap_or(0),
            differential: v["differential"].as_bool().unwrap_or(false),
            encrypted: v["encrypted"].as_bool().unwrap_or(false),
            hashes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::BlockKind;

    #[test]
    fn roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("i.dsna.dsh");
        let index: Vec<BlockEntry> = (0..5u8)
            .map(|i| BlockEntry::virtual_block(BlockKind::Zero, [i; 32]))
            .collect();
        let hf = HashFile {
            image_id: "abc".into(),
            created_unix: 1700,
            source_label: "C:".into(),
            block_size: 4096,
            source_size: 20480,
            differential: true,
            encrypted: true,
            hashes: index.iter().map(|e| e.hash).collect(),
        };
        hf.write(&p).unwrap();

        let back = HashFile::read(&p).unwrap();
        assert_eq!(back.image_id, "abc");
        assert_eq!(back.block_size, 4096);
        assert_eq!(back.source_size, 20480);
        assert!(back.differential && back.encrypted);
        assert_eq!(back.hashes.len(), 5);
        assert_eq!(back.hashes[3], [3u8; 32]);
    }

    #[test]
    fn rejects_foreign_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x");
        std::fs::write(&p, b"not a hash file at all").unwrap();
        assert!(HashFile::read(&p).is_err());
    }
}

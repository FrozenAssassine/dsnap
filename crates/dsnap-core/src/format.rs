//! On-disk layout of a `.dsna` image.
//!
//! ```text
//! +---------------------------------------------------------------+
//! | 0      fixed header, HEADER_LEN bytes                          |
//! |          magic "DSNAPIMG", format version, trailer locator      |
//! +---------------------------------------------------------------+
//! | 4096   block data: compressed (then encrypted) chunks, in the   |
//! |        order they were written                                 |
//! +---------------------------------------------------------------+
//! |        trailer: metadata JSON + block index                    |
//! +---------------------------------------------------------------+
//! |        fixed 32-byte footer: magic "DSNAPEND" + trailer locator |
//! +---------------------------------------------------------------+
//! ```
//!
//! The trailer locator is written in two places on purpose: the header
//! makes opening an image a single seek, and the footer lets a truncated
//! or header-damaged image still be recovered.

use crate::codec::Codec;
use crate::error::{Error, Result};

pub const MAGIC: &[u8; 8] = b"DSNAPIMG";
pub const FOOTER_MAGIC: &[u8; 8] = b"DSNAPEND";
pub const HEADER_LEN: u64 = 4096;
pub const FOOTER_LEN: u64 = 32;
/// Version 1, and version 2 for what a program that knows only version 1 would
/// fail on half way or get wrong: a differential image against another
/// differential, and the image of a disk without some of its partitions.
pub const FORMAT_VERSION: u32 = 2;
pub const INDEX_ENTRY_LEN: usize = 48;

/// Default block size. Large enough that the index stays small on
/// multi-terabyte volumes, small enough to compress and diff well.
pub const DEFAULT_BLOCK_SIZE: u32 = 1024 * 1024;

/// What a block index entry refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum BlockKind {
    /// Chunk data is present in this image.
    Present = 0,
    /// The block is all zero bytes; no data is stored.
    Zero = 1,
    /// The block is outside the file system's used area and was not read;
    /// it restores as zeros.
    Unallocated = 2,
    /// Differential image: unchanged since the parent, read from there.
    Unchanged = 3,
}

impl BlockKind {
    pub fn from_u32(v: u32) -> Result<Self> {
        Ok(match v {
            0 => BlockKind::Present,
            1 => BlockKind::Zero,
            2 => BlockKind::Unallocated,
            3 => BlockKind::Unchanged,
            other => {
                return Err(Error::CorruptMetadata(format!(
                    "unknown block kind {other}"
                )))
            }
        })
    }

    /// True when no bytes are stored in the image for this block.
    pub fn is_virtual(self) -> bool {
        !matches!(self, BlockKind::Present)
    }
}

/// One entry of the block index: where a block lives and what it hashes to.
#[derive(Debug, Clone, Copy)]
pub struct BlockEntry {
    /// Offset in the logical image stream (across split parts).
    pub offset: u64,
    /// Length of the stored chunk, including the GCM tag when encrypted.
    pub stored_len: u32,
    pub kind: BlockKind,
    /// Whether this particular chunk was actually compressed. Blocks that
    /// did not shrink are stored verbatim even when the image has a codec.
    pub compressed: bool,
    /// BLAKE3 of the block's *plaintext, uncompressed* contents.
    pub hash: [u8; 32],
}

impl BlockEntry {
    pub fn virtual_block(kind: BlockKind, hash: [u8; 32]) -> Self {
        BlockEntry {
            offset: 0,
            stored_len: 0,
            kind,
            compressed: false,
            hash,
        }
    }

    fn flags(&self) -> u32 {
        (self.kind as u32) | if self.compressed { 1 << 8 } else { 0 }
    }

    pub fn write_to(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.offset.to_le_bytes());
        out.extend_from_slice(&self.stored_len.to_le_bytes());
        out.extend_from_slice(&self.flags().to_le_bytes());
        out.extend_from_slice(&self.hash);
    }

    pub fn read_from(buf: &[u8]) -> Result<Self> {
        if buf.len() < INDEX_ENTRY_LEN {
            return Err(Error::CorruptTrailer("index entry truncated".into()));
        }
        let offset = u64::from_le_bytes(buf[0..8].try_into().unwrap());
        let stored_len = u32::from_le_bytes(buf[8..12].try_into().unwrap());
        let flags = u32::from_le_bytes(buf[12..16].try_into().unwrap());
        let mut hash = [0u8; 32];
        hash.copy_from_slice(&buf[16..48]);
        Ok(BlockEntry {
            offset,
            stored_len,
            kind: BlockKind::from_u32(flags & 0xff)?,
            compressed: flags & (1 << 8) != 0,
            hash,
        })
    }
}

/// The parent an image was built against, for differential images.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ParentRef {
    pub image_id: String,
    pub created_unix: u64,
    pub source_label: String,
}

/// Everything about an image except the block index itself.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Metadata {
    /// Random identifier, so differentials can be tied to their parent.
    pub image_id: String,
    pub tool_version: String,
    pub created_unix: u64,
    /// Human-readable description of what was backed up, e.g. `C:` or
    /// `/dev/sda2`.
    pub source_label: String,
    /// Size of the source in bytes. A restore target must be at least this big.
    pub source_size: u64,
    pub block_size: u32,
    pub block_count: u64,
    pub codec: Codec,
    /// True when only the file system's used clusters were read.
    pub used_blocks_only: bool,
    /// Detected file system, if any, purely informational.
    pub filesystem: Option<String>,
    pub computer_name: Option<String>,
    /// Logical size of each split part; `None` for a single-file image.
    pub split_size: Option<u64>,
    pub part_count: u32,
    #[serde(default)]
    pub parent: Option<ParentRef>,
    #[serde(default)]
    pub encryption: Option<EncryptionMeta>,
    /// Number of blocks whose data is actually stored here.
    pub stored_blocks: u64,
    /// Total bytes written for block data.
    pub stored_bytes: u64,
    /// Logical sector size of the source, when it was a device. `None` for an
    /// image file and in images written before this was recorded.
    #[serde(default)]
    pub sector_size: Option<u32>,
    /// Byte ranges of the source left out on purpose (`--exclude`); they are
    /// zeros in the image.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded: Vec<(u64, u64)>,
    /// The patterns that did it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude_patterns: Vec<String>,
    /// Byte ranges the source would not give up (`--skip-bad-sectors`); they
    /// are zeros in the image.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unreadable: Vec<(u64, u64)>,
    /// Partitions of a whole disk that were not asked for, as byte ranges. The
    /// table still lists them, but the image knows nothing about their
    /// contents; they are not free space, and a restore leaves them alone.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub omitted: Vec<(u64, u64)>,
    /// What tells the source from another one under the same name; see
    /// [`crate::identity`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_identity: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct EncryptionMeta {
    pub kdf: String,
    #[serde(with = "hex_bytes")]
    pub salt: Vec<u8>,
    #[serde(with = "hex_bytes")]
    pub nonce_prefix: Vec<u8>,
    /// Encrypted known plaintext, used to reject a wrong password early.
    #[serde(with = "hex_bytes")]
    pub check: Vec<u8>,
}

mod hex_bytes {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&super::to_hex(v))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let s = String::deserialize(d)?;
        super::from_hex(&s).map_err(serde::de::Error::custom)
    }
}

pub fn to_hex(v: &[u8]) -> String {
    let mut s = String::with_capacity(v.len() * 2);
    for b in v {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

pub fn from_hex(s: &str) -> std::result::Result<Vec<u8>, String> {
    if s.len() % 2 != 0 {
        return Err("odd-length hex string".into());
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(|e| e.to_string()))
        .collect()
}

/// Build the fixed header block.
pub fn encode_header(trailer_offset: u64, trailer_len: u64, version: u32) -> Vec<u8> {
    let mut h = vec![0u8; HEADER_LEN as usize];
    h[0..8].copy_from_slice(MAGIC);
    h[8..12].copy_from_slice(&version.to_le_bytes());
    h[12..20].copy_from_slice(&trailer_offset.to_le_bytes());
    h[20..28].copy_from_slice(&trailer_len.to_le_bytes());
    // A short human-readable note, so `head -c 200` on an image is informative.
    let note = b"dsnap disk image -- see https://github.com/ for the format spec\n";
    h[64..64 + note.len()].copy_from_slice(note);
    h
}

/// Parse the fixed header, returning the trailer locator.
pub fn decode_header(h: &[u8]) -> Result<(u64, u64)> {
    if h.len() < 28 || &h[0..8] != MAGIC {
        return Err(Error::BadMagic);
    }
    let version = u32::from_le_bytes(h[8..12].try_into().unwrap());
    if version > FORMAT_VERSION {
        return Err(Error::UnsupportedVersion {
            found: version,
            supported: FORMAT_VERSION,
        });
    }
    let off = u64::from_le_bytes(h[12..20].try_into().unwrap());
    let len = u64::from_le_bytes(h[20..28].try_into().unwrap());
    Ok((off, len))
}

pub fn encode_footer(trailer_offset: u64, trailer_len: u64) -> Vec<u8> {
    let mut f = Vec::with_capacity(FOOTER_LEN as usize);
    f.extend_from_slice(FOOTER_MAGIC);
    f.extend_from_slice(&trailer_offset.to_le_bytes());
    f.extend_from_slice(&trailer_len.to_le_bytes());
    let crc = crc32fast::hash(&f);
    f.extend_from_slice(&crc.to_le_bytes());
    f.resize(FOOTER_LEN as usize, 0);
    f
}

pub fn decode_footer(f: &[u8]) -> Result<(u64, u64)> {
    if f.len() < 28 || &f[0..8] != FOOTER_MAGIC {
        return Err(Error::CorruptTrailer("footer magic missing".into()));
    }
    let crc = u32::from_le_bytes(f[24..28].try_into().unwrap());
    if crc32fast::hash(&f[0..24]) != crc {
        return Err(Error::CorruptTrailer("footer checksum mismatch".into()));
    }
    Ok((
        u64::from_le_bytes(f[8..16].try_into().unwrap()),
        u64::from_le_bytes(f[16..24].try_into().unwrap()),
    ))
}

/// Serialize metadata + index into the trailer byte string.
pub fn encode_trailer(meta: &Metadata, index: &[BlockEntry]) -> Result<Vec<u8>> {
    let json = serde_json::to_vec(meta)
        .map_err(|e| Error::other(format!("cannot serialize metadata: {e}")))?;
    let mut out = Vec::with_capacity(8 + json.len() + index.len() * INDEX_ENTRY_LEN + 4);
    out.extend_from_slice(&(json.len() as u32).to_le_bytes());
    out.extend_from_slice(&(index.len() as u32).to_le_bytes());
    out.extend_from_slice(&json);
    for e in index {
        e.write_to(&mut out);
    }
    let crc = crc32fast::hash(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    Ok(out)
}

/// Parse a trailer produced by [`encode_trailer`].
pub fn decode_trailer(buf: &[u8]) -> Result<(Metadata, Vec<BlockEntry>)> {
    if buf.len() < 12 {
        return Err(Error::CorruptTrailer("trailer too short".into()));
    }
    let body = &buf[..buf.len() - 4];
    let crc = u32::from_le_bytes(buf[buf.len() - 4..].try_into().unwrap());
    if crc32fast::hash(body) != crc {
        return Err(Error::CorruptTrailer("trailer checksum mismatch".into()));
    }
    let json_len = u32::from_le_bytes(body[0..4].try_into().unwrap()) as usize;
    let entries = u32::from_le_bytes(body[4..8].try_into().unwrap()) as usize;
    let json_end = 8 + json_len;
    if body.len() < json_end + entries * INDEX_ENTRY_LEN {
        return Err(Error::CorruptTrailer("trailer truncated".into()));
    }
    let meta: Metadata = serde_json::from_slice(&body[8..json_end])
        .map_err(|e| Error::CorruptMetadata(e.to_string()))?;
    let mut index = Vec::with_capacity(entries);
    for i in 0..entries {
        let at = json_end + i * INDEX_ENTRY_LEN;
        index.push(BlockEntry::read_from(&body[at..at + INDEX_ENTRY_LEN])?);
    }
    if meta.block_count != index.len() as u64 {
        return Err(Error::CorruptMetadata(format!(
            "metadata says {} blocks but the index has {}",
            meta.block_count,
            index.len()
        )));
    }
    Ok((meta, index))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_footer_roundtrip() {
        let h = encode_header(12345, 678, 1);
        assert_eq!(decode_header(&h).unwrap(), (12345, 678));
        let f = encode_footer(12345, 678);
        assert_eq!(decode_footer(&f).unwrap(), (12345, 678));
        assert_eq!(f.len() as u64, FOOTER_LEN);
    }

    #[test]
    fn corrupt_footer_is_detected() {
        let mut f = encode_footer(1, 2);
        f[10] ^= 0xff;
        assert!(decode_footer(&f).is_err());
    }

    #[test]
    fn bad_magic_is_detected() {
        let mut h = encode_header(0, 0, 1);
        h[0] = b'X';
        assert!(matches!(decode_header(&h), Err(Error::BadMagic)));
    }

    #[test]
    fn hex_roundtrip() {
        let v = vec![0u8, 1, 15, 16, 255];
        assert_eq!(from_hex(&to_hex(&v)).unwrap(), v);
    }
}

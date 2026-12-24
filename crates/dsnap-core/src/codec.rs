//! Block compression codecs. Without the feature `zstd` all of them are pure
//! Rust, so the crate cross-compiles without a C toolchain.

use crate::error::{Error, Result};
use std::io::Write;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Codec {
    /// No compression. Fastest; useful for already-compressed data or
    /// deduplicating backup targets.
    Store,
    /// LZ4 — very fast, modest ratio. The default.
    Lz4,
    /// Deflate level 6 — slower, better ratio.
    Deflate,
    /// Zstandard level 3 -- about as small as deflate and several times as
    /// fast.
    Zstd,
}

#[cfg(not(feature = "zstd"))]
fn no_zstd() -> Error {
    Error::other("this dsnap was built without zstd")
}

impl Codec {
    pub fn id(self) -> u32 {
        match self {
            Codec::Store => 0,
            Codec::Lz4 => 1,
            Codec::Deflate => 2,
            Codec::Zstd => 3,
        }
    }

    pub fn from_id(id: u32) -> Result<Self> {
        Ok(match id {
            0 => Codec::Store,
            1 => Codec::Lz4,
            2 => Codec::Deflate,
            3 => Codec::Zstd,
            other => return Err(Error::UnknownCodec(other)),
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Codec::Store => "store",
            Codec::Lz4 => "lz4",
            Codec::Deflate => "deflate",
            Codec::Zstd => "zstd",
        }
    }

    /// Compress `src` into `out` (which is cleared first).
    ///
    /// If compression does not actually shrink the block, the block is
    /// stored verbatim and `false` is returned, so the caller records
    /// [`Codec::Store`] for that block.
    pub fn compress(self, src: &[u8], out: &mut Vec<u8>) -> Result<bool> {
        out.clear();
        match self {
            Codec::Store => {
                out.extend_from_slice(src);
                return Ok(false);
            }
            Codec::Lz4 => {
                out.resize(lz4_flex::block::get_maximum_output_size(src.len()), 0);
                let n = lz4_flex::block::compress_into(src, out)
                    .map_err(|e| Error::other(format!("lz4 compress: {e}")))?;
                out.truncate(n);
            }
            Codec::Deflate => {
                let mut enc =
                    flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::new(6));
                enc.write_all(src)?;
                *out = enc.finish()?;
            }
            #[cfg(feature = "zstd")]
            Codec::Zstd => *out = zstd::bulk::compress(src, 3)?,
            #[cfg(not(feature = "zstd"))]
            Codec::Zstd => return Err(no_zstd()),
        }
        if out.len() >= src.len() {
            out.clear();
            out.extend_from_slice(src);
            Ok(false)
        } else {
            Ok(true)
        }
    }

    /// Decompress `src` into exactly `expect_len` bytes.
    pub fn decompress(self, src: &[u8], expect_len: usize) -> Result<Vec<u8>> {
        match self {
            Codec::Store => {
                if src.len() != expect_len {
                    return Err(Error::other(format!(
                        "stored block has {} bytes, expected {expect_len}",
                        src.len()
                    )));
                }
                Ok(src.to_vec())
            }
            Codec::Lz4 => {
                let mut out = vec![0u8; expect_len];
                let n = lz4_flex::block::decompress_into(src, &mut out)
                    .map_err(|e| Error::other(format!("lz4 decompress: {e}")))?;
                if n != expect_len {
                    return Err(Error::other(format!(
                        "lz4 block produced {n} bytes, expected {expect_len}"
                    )));
                }
                Ok(out)
            }
            Codec::Deflate => {
                use std::io::Read;
                let mut out = Vec::with_capacity(expect_len);
                flate2::read::DeflateDecoder::new(src).read_to_end(&mut out)?;
                if out.len() != expect_len {
                    return Err(Error::other(format!(
                        "deflate block produced {} bytes, expected {expect_len}",
                        out.len()
                    )));
                }
                Ok(out)
            }
            #[cfg(feature = "zstd")]
            Codec::Zstd => {
                let out = zstd::bulk::decompress(src, expect_len)?;
                if out.len() != expect_len {
                    return Err(Error::other(format!(
                        "zstd block produced {} bytes, expected {expect_len}",
                        out.len()
                    )));
                }
                Ok(out)
            }
            #[cfg(not(feature = "zstd"))]
            Codec::Zstd => Err(no_zstd()),
        }
    }
}

impl std::str::FromStr for Codec {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        Ok(match s.to_ascii_lowercase().as_str() {
            "store" | "none" => Codec::Store,
            "lz4" => Codec::Lz4,
            "deflate" | "zip" | "gzip" => Codec::Deflate,
            #[cfg(feature = "zstd")]
            "zstd" | "zst" => Codec::Zstd,
            other => return Err(Error::other(format!("unknown codec {other:?}"))),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_every_codec() {
        let data: Vec<u8> = (0..8192u32).map(|i| (i / 13) as u8).collect();
        for c in [
            Codec::Store,
            Codec::Lz4,
            Codec::Deflate,
            #[cfg(feature = "zstd")]
            Codec::Zstd,
        ] {
            let mut out = Vec::new();
            c.compress(&data, &mut out).unwrap();
            let used = if out.len() < data.len() {
                c
            } else {
                Codec::Store
            };
            let back = used.decompress(&out, data.len()).unwrap();
            assert_eq!(back, data, "codec {}", c.name());
        }
    }

    #[test]
    fn incompressible_falls_back_to_store() {
        // Pseudo-random, so lz4 cannot shrink it.
        let mut x = 0x12345678u32;
        let data: Vec<u8> = (0..4096)
            .map(|_| {
                x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                (x >> 24) as u8
            })
            .collect();
        let mut out = Vec::new();
        let shrank = Codec::Lz4.compress(&data, &mut out).unwrap();
        assert!(!shrank);
        assert_eq!(out, data);
    }
}

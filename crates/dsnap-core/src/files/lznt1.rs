//! NTFS file compression (LZNT1).
//!
//! A compressed file is divided into units of (normally) 16 clusters. A unit
//! with all its clusters allocated is stored as it is; one with none is
//! zeros; in between, the allocated clusters hold compressed data.

use super::{read_inside, Extent};
use crate::error::{Error, Result};
use crate::fsmap::ReadAt;

const CHUNK: usize = 4096;

fn bad() -> Error {
    Error::other("NTFS-compressed data is damaged")
}

/// Unpack one unit into `out`, whose rest is zero-filled.
pub(super) fn unpack(src: &[u8], out: &mut [u8]) -> Result<()> {
    out.fill(0);
    let mut i = 0usize;
    let mut chunk_at = 0usize;
    while i + 2 <= src.len() && chunk_at < out.len() {
        let head = u16::from_le_bytes([src[i], src[i + 1]]);
        if head == 0 {
            break;
        }
        i += 2;
        let len = (head & 0x0FFF) as usize + 1;
        let body = src.get(i..i + len).ok_or_else(bad)?;
        i += len;
        let room = CHUNK.min(out.len() - chunk_at);
        let chunk = &mut out[chunk_at..chunk_at + room];
        if head & 0x8000 == 0 {
            let n = len.min(room);
            chunk[..n].copy_from_slice(&body[..n]);
        } else {
            unpack_chunk(body, chunk)?;
        }
        chunk_at += CHUNK;
    }
    Ok(())
}

fn unpack_chunk(body: &[u8], out: &mut [u8]) -> Result<()> {
    let mut i = 0usize;
    let mut pos = 0usize;
    while i < body.len() {
        let flags = body[i];
        i += 1;
        for bit in 0..8 {
            if i >= body.len() {
                return Ok(());
            }
            if flags & (1 << bit) == 0 {
                *out.get_mut(pos).ok_or_else(bad)? = body[i];
                pos += 1;
                i += 1;
                continue;
            }
            let pair = body.get(i..i + 2).ok_or_else(bad)?;
            let token = u16::from_le_bytes([pair[0], pair[1]]) as usize;
            i += 2;
            if pos == 0 {
                return Err(bad());
            }
            // The further into the chunk, the more bits the distance takes.
            let mut length_bits = 12;
            while length_bits > 4 && (pos - 1) >> (16 - length_bits) != 0 {
                length_bits -= 1;
            }
            let length = (token & ((1 << length_bits) - 1)) + 3;
            let distance = (token >> length_bits) + 1;
            if distance > pos || pos + length > out.len() {
                return Err(bad());
            }
            for _ in 0..length {
                out[pos] = out[pos - distance];
                pos += 1;
            }
        }
    }
    Ok(())
}

pub(super) fn read(
    src: &mut dyn ReadAt,
    extents: &[Extent],
    unit: u64,
    end: u64,
    sink: &mut dyn FnMut(u64, &[u8]) -> Result<()>,
) -> Result<()> {
    let mut packed = Vec::new();
    let mut plain = vec![0u8; unit as usize];
    let mut it = extents.iter().copied();
    let mut cur: Option<Extent> = None;
    let mut pos = 0u64;
    while pos < end {
        // The pieces of this unit, in order.
        packed.clear();
        let mut left = unit;
        let mut hole = false;
        while left > 0 {
            let Some(x) = cur.take().or_else(|| it.next()) else {
                break;
            };
            let n = x.len.min(left);
            match x.at {
                Some(at) => {
                    if hole {
                        return Err(bad()); // data behind a hole in one unit
                    }
                    let from = packed.len();
                    packed.resize(from + n as usize, 0);
                    read_inside(src, at, &mut packed[from..])?;
                }
                None => hole = true,
            }
            if n < x.len {
                cur = Some(Extent {
                    at: x.at.map(|a| a + n),
                    len: x.len - n,
                    ..x
                });
            }
            left -= n;
        }
        let want = unit.min(end - pos) as usize;
        if packed.len() as u64 == unit {
            sink(pos, &packed[..want])?;
        } else if !packed.is_empty() {
            if left > 0 {
                return Err(bad()); // the unit goes on where nothing is known of
            }
            unpack(&packed, &mut plain)?;
            sink(pos, &plain[..want])?;
        } else if left == unit {
            return Err(Error::other(
                "the file is longer than the space the file system gives it",
            ));
        }
        pos += unit;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_documented_example_unpacks() {
        // The example of [MS-XCA] 3.2, "LZNT1".
        let packed: &[u8] = &[
            0x38, 0xb0, 0x88, 0x46, 0x23, 0x20, 0x00, 0x20, 0x47, 0x20, 0x41, 0x00, 0x10, 0xa2,
            0x47, 0x01, 0xa0, 0x45, 0x20, 0x44, 0x00, 0x08, 0x45, 0x01, 0x50, 0x79, 0x00, 0xc0,
            0x45, 0x20, 0x05, 0x24, 0x13, 0x88, 0x05, 0xb4, 0x02, 0x4a, 0x44, 0xef, 0x03, 0x58,
            0x02, 0x8c, 0x09, 0x16, 0x01, 0x48, 0x45, 0x00, 0xbe, 0x00, 0x9e, 0x00, 0x04, 0x01,
            0x18, 0x90, 0x00,
        ];
        let mut out = vec![0xAAu8; 4096];
        unpack(packed, &mut out).unwrap();
        let text = b"F# F# G A A G F# E D D E F# F# E E F# F# G A A G F# E D D E F# E D D E \
E F# D E F# G F# D E F# G F# E D E A F# F# G A A G F# E D D E F# E D D\0";
        assert_eq!(&out[..text.len()], &text[..]);
        assert!(out[text.len()..].iter().all(|&b| b == 0));
    }

    /// What Windows itself packs, unpacked here.
    #[cfg(windows)]
    #[test]
    fn what_windows_compresses_comes_back() {
        #[link(name = "ntdll")]
        extern "system" {
            fn RtlGetCompressionWorkSpaceSize(f: u16, a: *mut u32, b: *mut u32) -> i32;
            fn RtlCompressBuffer(
                f: u16,
                src: *const u8,
                src_len: u32,
                dst: *mut u8,
                dst_len: u32,
                chunk: u32,
                final_len: *mut u32,
                work: *mut u8,
            ) -> i32;
        }
        let mut x = 1u32;
        let plain: Vec<u8> = (0..65536u32)
            .map(|i| {
                x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                match i / 8192 {
                    0 => (i / 50) as u8,
                    1 => (x >> 24) as u8, // does not shrink: a plain chunk
                    2 => 0,
                    _ => b"the quick brown fox "[(x >> 28) as usize],
                }
            })
            .collect();
        let mut packed = vec![0u8; 80000];
        let mut n = 0u32;
        unsafe {
            let (mut a, mut b) = (0u32, 0u32);
            assert_eq!(RtlGetCompressionWorkSpaceSize(2, &mut a, &mut b), 0);
            let mut work = vec![0u8; a as usize];
            let status = RtlCompressBuffer(
                2,
                plain.as_ptr(),
                plain.len() as u32,
                packed.as_mut_ptr(),
                packed.len() as u32,
                4096,
                &mut n,
                work.as_mut_ptr(),
            );
            assert_eq!(status, 0);
        }
        packed.truncate(n as usize);
        assert!(packed.len() < plain.len());
        let mut out = vec![0u8; plain.len()];
        unpack(&packed, &mut out).unwrap();
        assert!(out == plain);
    }

    #[test]
    fn damaged_input_is_an_error_not_a_panic() {
        for seed in 0..2000u32 {
            let mut x = seed.wrapping_mul(2654435761).wrapping_add(1);
            let junk: Vec<u8> = (0..200)
                .map(|_| {
                    x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                    (x >> 24) as u8
                })
                .collect();
            let mut out = vec![0u8; 8192];
            let _ = unpack(&junk, &mut out);
        }
    }
}

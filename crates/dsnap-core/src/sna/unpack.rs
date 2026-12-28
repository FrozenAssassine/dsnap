//! The two compressors of a `.sna` image, and its checksum.
//!
//! Both decoders are fed bytes from a file: they never index past what they
//! were given and never produce more than the caller allows.

use crate::error::{Error, Result};

/// Adler-32 carried on from `state`; a fresh checksum starts at 1.
pub fn adler32(state: u32, data: &[u8]) -> u32 {
    const MOD: u32 = 65521;
    let (mut a, mut b) = (state & 0xffff, state >> 16);
    // 5552 is the most bytes the sums can take before they overflow.
    for chunk in data.chunks(5552) {
        for &byte in chunk {
            a += byte as u32;
            b += a;
        }
        a %= MOD;
        b %= MOD;
    }
    b << 16 | a
}

fn damaged(what: &str) -> Error {
    Error::other(format!("the image is damaged: {what}"))
}

/// The LZ stage. A control byte of zero is followed by eight literals;
/// otherwise its bits, from the top, say for eight items whether each is a
/// literal or a match (16 bits: distance in the low 12, length above, with
/// escapes for long ones). A match bit at the very end of the input ends the
/// stream.
pub fn lz(src: &[u8], limit: usize) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(limit);
    let mut at = 0;
    let next = |at: &mut usize| -> Result<u8> {
        let b = *src
            .get(*at)
            .ok_or_else(|| damaged("compressed data ends early"))?;
        *at += 1;
        Ok(b)
    };
    loop {
        let control = next(&mut at)?;
        if control == 0 {
            let run = src
                .get(at..at + 8)
                .ok_or_else(|| damaged("compressed data ends early"))?;
            out.extend_from_slice(run);
            at += 8;
        } else {
            for bit in (0..8).rev() {
                if control & (1 << bit) == 0 {
                    out.push(next(&mut at)?);
                    continue;
                }
                if at >= src.len() {
                    return Ok(out);
                }
                let v = u16::from_le_bytes([next(&mut at)?, next(&mut at)?]);
                let distance = (v & 0x0fff) as usize;
                let mut len = (v >> 12) as usize + 3;
                if len == 18 {
                    len = next(&mut at)? as usize;
                    if len == 255 {
                        len = u16::from_le_bytes([next(&mut at)?, next(&mut at)?]) as usize;
                    }
                }
                if distance == 0 || distance > out.len() || len > limit.saturating_sub(out.len()) {
                    return Err(damaged("compressed data makes no sense"));
                }
                // The source may overlap what is being written.
                let from = out.len() - distance;
                for i in from..from + len {
                    out.push(out[i]);
                }
            }
        }
        if out.len() > limit {
            return Err(damaged("compressed data is longer than the block"));
        }
    }
}

/// The Huffman stage: the output size, then the code lengths of the 256 byte
/// values (a bit per value says "same as the one before"), then the codes in
/// 16-bit words, most significant bit first.
pub fn huffman(src: &[u8], limit: usize) -> Result<Vec<u8>> {
    const MAX_LEN: u8 = 12;
    let short = || damaged("Huffman data ends early");
    let size = u32::from_le_bytes(src.get(..4).ok_or_else(short)?.try_into().unwrap()) as usize;
    if size > limit {
        return Err(damaged("Huffman data is longer than the block"));
    }
    let s = &src[4..];
    let same = s.get(..32).ok_or_else(short)?;

    let mut lengths = [0u8; 256];
    let (mut at, mut high, mut previous) = (32, true, 8u8);
    for (symbol, length) in lengths.iter_mut().enumerate() {
        if same[symbol >> 3] & (1 << (symbol & 7)) == 0 {
            let byte = *s.get(at).ok_or_else(short)?;
            previous = if high { byte >> 4 } else { byte & 15 };
            if !high {
                at += 1;
            }
            high = !high;
        }
        if previous > MAX_LEN {
            return Err(damaged("a Huffman code is too long"));
        }
        *length = previous;
    }
    if !high {
        at += 1;
    }

    // Codes are handed out from the longest down, left aligned in 16 bits.
    let mut table = vec![(0u8, 0u8); 1 << MAX_LEN];
    let mut code = 0u32;
    let mut first = true;
    for length in (1..=MAX_LEN).rev() {
        for (symbol, _) in lengths.iter().enumerate().filter(|(_, &l)| l == length) {
            if !first {
                code += 1 << (16 - length);
            }
            first = false;
            let aligned = code & !(0xffffu32 >> length) & 0xffff;
            let from = (aligned >> 4) as usize;
            let span = 1usize << (MAX_LEN - length);
            if code > 0xffff || from + span > table.len() {
                return Err(damaged("the Huffman codes overlap"));
            }
            table[from..from + span].fill((symbol as u8, length));
        }
    }

    let mut out = Vec::with_capacity(size);
    let (mut bits, mut have) = (0u64, 0u32);
    while out.len() < size {
        if have < 16 {
            // Past the end the words are zero.
            let word = s
                .get(at..at + 2)
                .map_or(0, |w| u16::from_le_bytes([w[0], w[1]]));
            at = at.saturating_add(2);
            bits = bits << 16 | word as u64;
            have += 16;
        }
        let (symbol, length) = table[(bits >> (have - MAX_LEN as u32)) as usize & 0xfff];
        if length == 0 {
            return Err(damaged("an unknown Huffman code"));
        }
        out.push(symbol);
        have -= length as u32;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum() {
        assert_eq!(adler32(1, b"Wikipedia"), 0x11E6_0398);
        // Carried on in pieces it is the same.
        assert_eq!(adler32(adler32(1, b"Wiki"), b"pedia"), 0x11E6_0398);
    }

    #[test]
    fn a_block_of_zeros() {
        // One literal, then one long match that overlaps itself, then the end.
        let out = lz(&[0x7f, 0x00, 0x01, 0xf0, 0xff, 0xff, 0xff], 0x10000).unwrap();
        assert_eq!(out, vec![0; 0x10000]);
    }

    #[test]
    fn literals_and_a_match() {
        let mut src = vec![0x00];
        src.extend_from_slice(b"abcdefgh");
        // Three of what was eight bytes back, then the end marker.
        src.extend_from_slice(&[0xc0, 0x08, 0x00]);
        assert_eq!(lz(&src, 64).unwrap(), b"abcdefghabc");
    }

    #[test]
    fn broken_lz_is_an_error() {
        // Cut off, a distance before the start, and more than fits.
        assert!(lz(&[], 64).is_err());
        assert!(lz(&[0x00, 1, 2], 64).is_err());
        assert!(lz(&[0x80, 0x05, 0x00], 64).is_err());
        assert!(lz(&[0x7f, 0x00, 0x01, 0xf0, 0xff, 0xff, 0xff], 100).is_err());
    }

    #[test]
    fn huffman_with_all_codes_of_length_eight() {
        // Every "same as before" bit set: 256 codes of 8 bits each, which are
        // handed out in ascending order, so a code is its own byte.
        let mut src = 4u32.to_le_bytes().to_vec();
        src.extend_from_slice(&[0xff; 32]);
        src.extend_from_slice(b"badc");
        assert_eq!(huffman(&src, 64).unwrap(), b"abcd");
    }

    #[test]
    fn broken_huffman_is_an_error() {
        assert!(huffman(&[1, 0], 64).is_err());
        assert!(huffman(&[1, 0, 0, 0, 0xff], 64).is_err());
        let mut long = 100u32.to_le_bytes().to_vec();
        long.extend_from_slice(&[0; 200]);
        assert!(huffman(&long, 64).is_err(), "longer than allowed");
        // A first length of 15.
        let mut bad = 1u32.to_le_bytes().to_vec();
        bad.extend_from_slice(&[0; 32]);
        bad.extend_from_slice(&[0xff; 130]);
        assert!(huffman(&bad, 64).is_err());
        // No symbol has a code at all.
        let mut none = 1u32.to_le_bytes().to_vec();
        none.extend_from_slice(&[0; 32]);
        none.extend_from_slice(&[0; 130]);
        assert!(huffman(&none, 64).is_err());
    }
}

//! CRC-32C (Castagnoli), as used by XFS v5, Btrfs and ext4's `metadata_csum`.
//!
//! This is *not* the CRC-32 of zip and Ethernet that `crc32fast` computes:
//! the polynomial differs (0x1EDC6F41, reflected 0x82F63B78), so one cannot
//! stand in for the other.

const POLY: u32 = 0x82F6_3B78;

const fn table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { (c >> 1) ^ POLY } else { c >> 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

static TABLE: [u32; 256] = table();

/// Continue a CRC. Start with `!0` and invert the result at the end, or use
/// [`crc32c`].
pub fn update(mut crc: u32, data: &[u8]) -> u32 {
    for &b in data {
        crc = TABLE[((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc
}

/// The usual CRC-32C of `data`.
pub fn crc32c(data: &[u8]) -> u32 {
    !update(!0, data)
}

/// CRC-32C of `data` with the four bytes at `crc_at` taken as zero: the way
/// XFS and ext4 checksum a structure that carries its own checksum.
pub fn crc32c_with_hole(data: &[u8], crc_at: usize) -> u32 {
    let mut c = update(!0, &data[..crc_at]);
    c = update(c, &[0; 4]);
    c = update(c, &data[crc_at + 4..]);
    !c
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_vectors() {
        // The standard check value for CRC-32C, and RFC 3720's 32 zero bytes
        // and 32 0xFF bytes.
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
        assert_eq!(crc32c(&[0u8; 32]), 0x8A91_36AA);
        assert_eq!(crc32c(&[0xFFu8; 32]), 0x62A8_AB43);
    }

    #[test]
    fn it_differs_from_the_zip_crc() {
        assert_ne!(crc32c(b"123456789"), crc32fast::hash(b"123456789"));
    }

    #[test]
    fn the_hole_is_treated_as_zero() {
        let mut d = vec![7u8; 64];
        d[20..24].copy_from_slice(&[1, 2, 3, 4]);
        let with = crc32c_with_hole(&d, 20);
        d[20..24].fill(0);
        assert_eq!(with, crc32c(&d));
    }
}

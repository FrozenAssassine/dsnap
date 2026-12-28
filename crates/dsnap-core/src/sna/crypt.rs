//! The password of a `.sna` image.
//!
//! The password record holds a salt and an iteration count for SHA-256, a
//! value that proves the password (4711 raised to the hash, modulo the
//! Mersenne prime 2^19937 - 1), a second number that gives the session key the
//! same way, and the key of the block data, itself scrambled with the session
//! key. The blocks are AES-256 in counter mode, the counter started from the
//! place of the block in the volume.

use crate::error::{Error, Result};
use aes_gcm::aes::cipher::{generic_array::GenericArray, BlockDecrypt, BlockEncrypt, KeyInit};
use aes_gcm::aes::Aes256;
use sha2::{Digest, Sha256};

/// Length of the body of the password record.
pub const RECORD_LEN: usize = 7972;
/// The number of 32-bit words a big number takes in the record.
const BIG_BYTES: usize = 625 * 4;
/// Far above what is used (a few million); a damaged record must not make us
/// hash for hours.
const MAX_ROUNDS: u64 = 100_000_000;

const BITS: usize = 19937;
const LIMBS: usize = BITS.div_ceil(64);
/// Bits of the last limb that belong to a number below 2^19937.
const TOP_MASK: u64 = (1 << (BITS % 64)) - 1;

/// A number modulo 2^19937 - 1.
#[derive(Clone, PartialEq, Eq)]
struct Residue(Vec<u64>);

impl Residue {
    fn small(v: u64) -> Self {
        let mut limbs = vec![0; LIMBS];
        limbs[0] = v;
        Residue(limbs)
    }

    fn from_le_bytes(bytes: &[u8]) -> Self {
        let mut all = vec![0u64; 2 * LIMBS];
        for (limb, chunk) in all.iter_mut().zip(bytes.chunks(8)) {
            let mut word = [0; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            *limb = u64::from_le_bytes(word);
        }
        Self::reduce(&all)
    }

    /// `v` is below 2^(2 * 19937). Since 2^19937 is 1 here, the upper half is
    /// simply added to the lower one.
    fn reduce(v: &[u64]) -> Self {
        let shift = BITS % 64;
        let mut r = v[..LIMBS].to_vec();
        r[LIMBS - 1] &= TOP_MASK;
        let mut carry = false;
        for (k, limb) in r.iter_mut().enumerate() {
            let at = LIMBS - 1 + k;
            let high = v[at] >> shift | v.get(at + 1).map_or(0, |&n| n << (64 - shift));
            let (a, c1) = limb.overflowing_add(high);
            let (b, c2) = a.overflowing_add(carry as u64);
            *limb = b;
            carry = c1 || c2;
        }
        // What went past bit 19937 comes round once more.
        let mut over = r[LIMBS - 1] >> shift;
        r[LIMBS - 1] &= TOP_MASK;
        for limb in r.iter_mut() {
            if over == 0 {
                break;
            }
            let (a, c) = limb.overflowing_add(over);
            *limb = a;
            over = c as u64;
        }
        // 2^19937 - 1 itself is zero.
        if r[LIMBS - 1] == TOP_MASK && r[..LIMBS - 1].iter().all(|&l| l == u64::MAX) {
            r.fill(0);
        }
        Residue(r)
    }

    fn mul(&self, other: &Residue) -> Residue {
        let mut product = vec![0u64; 2 * LIMBS];
        for (i, &a) in self.0.iter().enumerate() {
            let mut carry = 0u64;
            for (j, &b) in other.0.iter().enumerate() {
                let t = a as u128 * b as u128 + product[i + j] as u128 + carry as u128;
                product[i + j] = t as u64;
                carry = (t >> 64) as u64;
            }
            product[i + LIMBS] = carry;
        }
        Self::reduce(&product)
    }

    /// `self` to the power of a 256-bit number given little-endian.
    fn pow(&self, exponent: &[u8; 32]) -> Residue {
        let mut r = Residue::small(1);
        for i in (0..256).rev() {
            r = r.mul(&r);
            if exponent[i / 8] & (1 << (i % 8)) != 0 {
                r = r.mul(self);
            }
        }
        r
    }

    fn low_32_bytes(&self) -> [u8; 32] {
        let mut out = [0; 32];
        for (chunk, limb) in out.chunks_exact_mut(8).zip(&self.0) {
            chunk.copy_from_slice(&limb.to_le_bytes());
        }
        out
    }
}

/// The key the blocks of an image are encrypted with.
pub struct Key(Aes256);

impl Key {
    /// From the password record. A wrong password is [`Error::BadPassword`].
    pub fn open(record: &[u8], password: &str) -> Result<Key> {
        let unsupported = || Error::other("this kind of encryption of a .sna is not supported");
        if record.len() != RECORD_LEN || record[..4] != [0x20, 0x14, 0x01, 0x00] {
            return Err(unsupported());
        }
        let le32 = |at: usize| u32::from_le_bytes(record[at..at + 4].try_into().unwrap());
        let le64 = |at: usize| u64::from_le_bytes(record[at..at + 8].try_into().unwrap());
        let rounds = le64(0x18);
        let check_bits = le32(0x13c8) as usize;
        if rounds == 0 || rounds > MAX_ROUNDS || check_bits == 0 || check_bits > 256 {
            return Err(Error::other("the image is damaged: its password record"));
        }

        // The original takes the password in the Windows code page; try UTF-8
        // too, which differs only beyond ASCII.
        let mut spellings = vec![ansi(password)];
        if spellings[0].as_deref() != Some(password.as_bytes()) {
            spellings.push(Some(password.as_bytes().to_vec()));
        }
        for bytes in spellings.into_iter().flatten() {
            if let Some(key) = derive(record, rounds, check_bits, &bytes) {
                return Ok(key);
            }
        }
        Err(Error::BadPassword)
    }

    /// Decrypt, in place, what is stored for the block at byte `offset` of the
    /// volume. Counter mode: the same operation both ways.
    pub fn apply(&self, offset: u64, data: &mut [u8]) {
        let low = (offset as u32).to_le_bytes();
        let mut counter = [0u8; 16];
        for word in counter.chunks_exact_mut(4) {
            word.copy_from_slice(&low);
        }
        for chunk in data.chunks_mut(16) {
            // The last four bytes count, most significant first.
            let n = u32::from_be_bytes(counter[12..].try_into().unwrap()).wrapping_add(1);
            counter[12..].copy_from_slice(&n.to_be_bytes());
            let mut stream = GenericArray::from(counter);
            self.0.encrypt_block(&mut stream);
            for (d, s) in chunk.iter_mut().zip(stream) {
                *d ^= s;
            }
        }
    }
}

fn derive(record: &[u8], rounds: u64, check_bits: usize, password: &[u8]) -> Option<Key> {
    let hash = stretch(&record[0x08..0x18], password, rounds);
    let proof = Residue::small(4711).pow(&hash);
    if proof != Residue::from_le_bytes(&record[0x20..0x20 + BIG_BYTES]) {
        return None;
    }
    let base = Residue::from_le_bytes(&record[0x9e4..0x9e4 + BIG_BYTES]);
    let session = Aes256::new(&GenericArray::from(base.pow(&hash).low_32_bytes()));

    let check = &record[0x13a8..0x13c8];
    record[0x13d0..0x13d0 + 2 * 40]
        .chunks_exact(40)
        .find_map(|slot| {
            let turns = u64::from_le_bytes(slot[..8].try_into().unwrap());
            if turns > MAX_ROUNDS {
                return None;
            }
            let mut key: [u8; 32] = slot[8..].try_into().unwrap();
            let mut first = GenericArray::clone_from_slice(&key[..16]);
            for _ in 0..turns {
                session.decrypt_block(&mut first);
            }
            key[..16].copy_from_slice(&first);
            (0..check_bits)
                .all(|i| (key[i / 8] ^ check[i / 8]) & (1 << (i % 8)) == 0)
                .then(|| Key(Aes256::new(&GenericArray::from(key))))
        })
}

/// SHA-256 over the salt and password repeated `rounds` times.
fn stretch(salt: &[u8], password: &[u8], rounds: u64) -> [u8; 32] {
    const AT_ONCE: u64 = 1024;
    let unit = [salt, password].concat();
    let many = unit.repeat(AT_ONCE as usize);
    let mut hash = Sha256::new();
    for _ in 0..rounds / AT_ONCE {
        hash.update(&many);
    }
    hash.update(&many[..unit.len() * (rounds % AT_ONCE) as usize]);
    hash.finalize().into()
}

/// The password in Windows-1252, or `None` if it cannot be written in it.
fn ansi(password: &str) -> Option<Vec<u8>> {
    const HIGH: [char; 32] = [
        '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8d}', 'Ž',
        '\u{8f}', '\u{90}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\u{9d}',
        'ž', 'Ÿ',
    ];
    password
        .chars()
        .map(|c| match c as u32 {
            n @ (0..=0x7f | 0xa0..=0xff) => Some(n as u8),
            _ => HIGH.iter().position(|&h| h == c).map(|i| 0x80 + i as u8),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arithmetic_modulo_the_mersenne_prime() {
        let two = Residue::small(2);
        // 2^19937 is 1, so 2^19936 * 2 wraps round to it.
        let mut e = [0u8; 32];
        e[..2].copy_from_slice(&19936u16.to_le_bytes());
        let top = two.pow(&e);
        assert!(top.mul(&two) == Residue::small(1));
        // The modulus itself is zero.
        let mut all = vec![0xffu8; BITS / 8];
        all.push((1 << (BITS % 8)) - 1);
        assert!(Residue::from_le_bytes(&all) == Residue::small(0));
        // (-1)^2 = 1
        all[0] = 0xfe;
        let minus_one = Residue::from_le_bytes(&all);
        assert!(minus_one.mul(&minus_one) == Residue::small(1));
        // Fermat: 3^(p-1) = 1 is too slow here; 3^5 is not.
        let mut five = [0u8; 32];
        five[0] = 5;
        assert!(Residue::small(3).pow(&five) == Residue::small(243));
    }

    #[test]
    fn password_bytes_are_windows_1252() {
        assert_eq!(ansi("aä€").unwrap(), [b'a', 0xe4, 0x80]);
        assert_eq!(ansi("π"), None);
    }

    #[test]
    fn counter_mode_undoes_itself() {
        let key = Key(Aes256::new(&GenericArray::from([7; 32])));
        let mut data = (0..100u8).collect::<Vec<_>>();
        key.apply(0x1_0000, &mut data);
        assert_ne!(data[..16], (0..16u8).collect::<Vec<_>>()[..]);
        key.apply(0x1_0000, &mut data);
        assert_eq!(data, (0..100u8).collect::<Vec<_>>());
    }

    #[test]
    fn a_record_of_another_kind_is_refused() {
        assert!(matches!(
            Key::open(&[0; RECORD_LEN], "x"),
            Err(Error::Other(_))
        ));
        assert!(Key::open(&[], "x").is_err());
    }
}

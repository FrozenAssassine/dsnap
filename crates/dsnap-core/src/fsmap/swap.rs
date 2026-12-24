//! Linux swap space.
//!
//! A swap partition holds nothing worth keeping beyond its header page: what
//! the kernel paged out is meaningless after a restart, and `mkswap` writes
//! only the header. So only the head of the partition is read, which turns a
//! 16 GiB swap into a few kilobytes.
//!
//! The one exception is **hibernation**. A machine that suspended to disk has
//! its memory image in the swap area, and the signature in the header page
//! says so (`S1SUSPEND`, `S2SUSPEND`, and `ULSUSPEND` for uswsusp). Skipping
//! that image would restore a machine that cannot resume, so a hibernated
//! swap is read in full.

use super::{ReadAt, UsedMap};
use crate::error::Result;

/// Page sizes `mkswap` is run with: x86 and most arm64 use 4 KiB, some arm64,
/// ppc64 and loongarch kernels 16 KiB or 64 KiB.
const PAGE_SIZES: [u64; 4] = [4096, 8192, 16384, 65536];

/// What is kept at the start of a swap area.
const HEAD: u64 = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Swap {
    /// Ordinary swap: only the header matters.
    Plain,
    /// Holds a hibernation image: everything matters.
    Hibernated,
}

/// Is this a swap area, and if so what kind? The signature is the last ten
/// bytes of the first page, whatever the page size.
pub fn detect(src: &mut dyn ReadAt) -> Result<Option<Swap>> {
    for page in PAGE_SIZES {
        if page > src.size() {
            break;
        }
        let mut sig = [0u8; 10];
        src.read_at(page - 10, &mut sig)?;
        if &sig == b"SWAPSPACE2" || &sig == b"SWAP-SPACE" {
            return Ok(Some(Swap::Plain));
        }
        if sig.starts_with(b"S1SUSPEND")
            || sig.starts_with(b"S2SUSPEND")
            || sig.starts_with(b"ULSUSPEND")
        {
            return Ok(Some(Swap::Hibernated));
        }
    }
    Ok(None)
}

/// The blocks to read: the head of the area. `None` for a hibernation image.
pub fn used_map(src: &mut dyn ReadAt, block_size: u64) -> Result<Option<UsedMap>> {
    match detect(src)? {
        Some(Swap::Plain) => {
            let blocks = src.size().div_ceil(block_size);
            let mut map = UsedMap::empty(blocks);
            map.set_range_used(0, HEAD.min(src.size()), block_size);
            if blocks > 0 {
                map.set_used(blocks - 1);
            }
            Ok(Some(map))
        }
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Buf(Vec<u8>);
    impl ReadAt for Buf {
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()> {
            let at = offset as usize;
            let n = buf.len().min(self.0.len().saturating_sub(at));
            buf[..n].copy_from_slice(&self.0[at..at + n]);
            buf[n..].fill(0);
            Ok(())
        }
        fn size(&self) -> u64 {
            self.0.len() as u64
        }
    }

    fn swap(len: usize, page: usize, sig: &[u8]) -> Buf {
        let mut d = vec![0u8; len];
        d[page - 10..page - 10 + sig.len()].copy_from_slice(sig);
        Buf(d)
    }

    #[test]
    fn the_signature_is_found_for_every_page_size() {
        for page in PAGE_SIZES {
            assert_eq!(
                detect(&mut swap(1 << 20, page as usize, b"SWAPSPACE2")).unwrap(),
                Some(Swap::Plain),
                "page {page}"
            );
        }
        assert_eq!(
            detect(&mut swap(1 << 20, 4096, b"SWAP-SPACE")).unwrap(),
            Some(Swap::Plain)
        );
        assert_eq!(detect(&mut Buf(vec![0; 1 << 20])).unwrap(), None);
    }

    #[test]
    fn hibernation_signatures_are_told_apart() {
        for sig in [&b"S1SUSPEND\0"[..], b"S2SUSPEND\0", b"ULSUSPEND\0"] {
            assert_eq!(
                detect(&mut swap(1 << 20, 4096, sig)).unwrap(),
                Some(Swap::Hibernated)
            );
            assert!(used_map(&mut swap(1 << 20, 4096, sig), 4096)
                .unwrap()
                .is_none());
        }
    }

    #[test]
    fn a_source_smaller_than_a_page_is_not_swap() {
        assert_eq!(detect(&mut Buf(vec![0; 1000])).unwrap(), None);
    }
}

//! Recognising containers: Linux software RAID members, LVM physical volumes,
//! LUKS and BitLocker volumes.
//!
//! These matter because they can carry a *file system's* signature without
//! being that file system, and then mapping them by it loses data:
//!
//! * a RAID1 member made with md metadata 0.90 or 1.0 starts with the plain
//!   file system, and the md superblock sits near the **end** of the member,
//!   where no file-system bitmap looks;
//! * the first chunk of a RAID0/5 member holds a piece of the array's file
//!   system, whose bitmaps describe the whole array, not this member;
//! * an LVM or LUKS volume has metadata of its own, outside the file system;
//! * a BitLocker To Go volume looks like a small FAT32 volume from outside,
//!   and what that FAT marks as used is not known to cover the ciphertext.
//!
//! So these are checked **before** any file-system signature, and what is
//! found is read in full. A false positive only costs a full read.

use super::ReadAt;
use crate::error::Result;

/// `MD_SB_MAGIC`, little-endian on disk.
const MD_MAGIC: [u8; 4] = [0xFC, 0x4E, 0x2B, 0xA9];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    /// Linux md RAID member (any metadata version).
    MdRaid,
    /// LVM2 physical volume.
    Lvm,
    /// LUKS1 or LUKS2.
    Luks,
    /// BitLocker or BitLocker To Go, seen from underneath (encrypted).
    BitLocker,
}

impl Container {
    pub fn name(self) -> &'static str {
        match self {
            Container::MdRaid => "Linux RAID member",
            Container::Lvm => "LVM physical volume",
            Container::Luks => "LUKS volume",
            Container::BitLocker => "BitLocker volume",
        }
    }
}

/// The identifiers BitLocker writes into a volume header, as they lie on the
/// disk (GUIDs are mixed-endian there): the normal one and the one for "used
/// disk space only".
const BITLOCKER_GUIDS: [[u8; 16]; 2] = [
    // 4967d63b-2e29-4ad8-8399-f6a339e3d001
    [
        0x3B, 0xD6, 0x67, 0x49, 0x29, 0x2E, 0xD8, 0x4A, 0x83, 0x99, 0xF6, 0xA3, 0x39, 0xE3, 0xD0,
        0x01,
    ],
    // 92a84d3b-dd80-4d0e-9e4e-b1e3284eaed8
    [
        0x3B, 0x4D, 0xA8, 0x92, 0x80, 0xDD, 0x0E, 0x4D, 0x9E, 0x4E, 0xB1, 0xE3, 0x28, 0x4E, 0xAE,
        0xD8,
    ],
];

/// Whether this boot sector, as the disk holds it, is a BitLocker volume's.
///
/// A volume formatted by BitLocker says `-FVE-FS-` where a file system names
/// itself. A BitLocker To Go volume pretends to be FAT32 (`MSWIN4.1`) and only
/// its identifier, at offset 424, gives it away. (Layout as documented by the
/// libbde project.)
pub fn is_bitlocker(boot: &[u8]) -> bool {
    boot.get(3..11) == Some(b"-FVE-FS-".as_slice())
        || boot
            .get(424..440)
            .is_some_and(|at| BITLOCKER_GUIDS.iter().any(|g| at == g))
}

fn magic_at(src: &mut dyn ReadAt, offset: u64) -> Result<bool> {
    match offset.checked_add(4) {
        Some(end) if end <= src.size() => {}
        _ => return Ok(false),
    }
    let mut b = [0u8; 4];
    src.read_at(offset, &mut b)?;
    Ok(b == MD_MAGIC)
}

/// Where an md superblock of the old kinds lives, in bytes, for a device of
/// `size` bytes. Taken from mdadm: version 0.90 puts it 64 KiB before the end
/// of the device rounded down to 64 KiB; 1.0 puts it 8 KiB before the end,
/// rounded down to 4 KiB.
fn md_tail_offsets(size: u64) -> [Option<u64>; 2] {
    let sectors = size / 512;
    let v090 = (sectors & !127).checked_sub(128).map(|s| s * 512);
    let v100 = sectors.checked_sub(16).map(|s| (s & !7) * 512);
    [v090, v100]
}

/// Is this source a RAID member, an LVM physical volume or a LUKS volume?
pub fn detect(src: &mut dyn ReadAt) -> Result<Option<Container>> {
    let mut head = [0u8; 2048];
    src.read_at(0, &mut head)?;

    if is_bitlocker(&head) {
        return Ok(Some(Container::BitLocker));
    }
    if &head[0..6] == b"LUKS\xba\xbe" {
        return Ok(Some(Container::Luks));
    }
    // The LVM2 label is in one of the first four sectors.
    if (0..4).any(|s| &head[s * 512..s * 512 + 8] == b"LABELONE") {
        return Ok(Some(Container::Lvm));
    }
    // md 1.1 at the start, 1.2 four kilobytes in, 0.90 and 1.0 at the end.
    if head[0..4] == MD_MAGIC || magic_at(src, 4096)? {
        return Ok(Some(Container::MdRaid));
    }
    for off in md_tail_offsets(src.size()).into_iter().flatten() {
        if magic_at(src, off)? {
            return Ok(Some(Container::MdRaid));
        }
    }
    Ok(None)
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

    fn with(len: usize, at: usize, bytes: &[u8]) -> Buf {
        let mut d = vec![0u8; len];
        d[at..at + bytes.len()].copy_from_slice(bytes);
        Buf(d)
    }

    #[test]
    fn md_superblocks_are_found_where_mdadm_puts_them() {
        const MIB: usize = 1 << 20;
        // 1.1 and 1.2: at the start and at 4 KiB.
        for at in [0, 4096] {
            assert_eq!(
                detect(&mut with(MIB, at, &MD_MAGIC)).unwrap(),
                Some(Container::MdRaid),
                "offset {at}"
            );
        }
        // 1.0: (sectors - 16) & !7; 0.90: (sectors & !127) - 128.
        for len in [MIB, MIB + 512 * 5, 3 * MIB + 4096, 64 * MIB + 512 * 130] {
            let [v090, v100] = md_tail_offsets(len as u64);
            for off in [v090.unwrap(), v100.unwrap()] {
                assert_eq!(
                    detect(&mut with(len, off as usize, &MD_MAGIC)).unwrap(),
                    Some(Container::MdRaid),
                    "length {len}, offset {off}"
                );
            }
        }
        // And on a device that is not one.
        assert_eq!(detect(&mut Buf(vec![0u8; MIB])).unwrap(), None);
    }

    #[test]
    fn lvm_and_luks_labels() {
        for s in 0..4 {
            assert_eq!(
                detect(&mut with(1 << 20, s * 512, b"LABELONE")).unwrap(),
                Some(Container::Lvm),
                "sector {s}"
            );
        }
        assert_eq!(
            detect(&mut with(1 << 20, 0, b"LUKS\xba\xbe\x00\x02")).unwrap(),
            Some(Container::Luks)
        );
    }

    #[test]
    fn bitlocker_volume_headers_are_recognised() {
        assert_eq!(
            detect(&mut with(1 << 20, 3, b"-FVE-FS-")).unwrap(),
            Some(Container::BitLocker)
        );
        // To Go: only the identifier at 424 tells it from FAT32.
        for (i, guid) in BITLOCKER_GUIDS.iter().enumerate() {
            let mut b = with(1 << 20, 424, guid);
            b.0[3..11].copy_from_slice(b"MSWIN4.1");
            assert_eq!(
                detect(&mut b).unwrap(),
                Some(Container::BitLocker),
                "identifier {i}"
            );
        }
        // The same sector without it is left to the file-system readers.
        assert_eq!(detect(&mut with(1 << 20, 3, b"MSWIN4.1")).unwrap(), None);
        assert!(!is_bitlocker(&[0u8; 100]));
    }

    #[test]
    fn a_tiny_source_does_not_underflow() {
        assert_eq!(detect(&mut Buf(vec![0u8; 2048])).unwrap(), None);
    }
}

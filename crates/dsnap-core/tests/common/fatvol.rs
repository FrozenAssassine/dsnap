//! Hand-built FAT12/16/32 and exFAT volumes.
//!
//! Each builder takes the list of data clusters to mark as in use and gives
//! every one of them recognisable contents. Free clusters are filled with
//! `0xE5` rubbish, as a volume that once held other files would be, so a
//! reader that wrongly keeps a free cluster -- or drops a used one -- shows
//! up as a difference in the restored bytes.

#![allow(dead_code)]

use super::{put_u16, put_u32, put_u64};

pub const FREE_JUNK: u8 = 0xE5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Fat12,
    Fat16,
    Fat32,
}

#[derive(Debug, Clone, Copy)]
pub struct FatSpec {
    pub kind: Kind,
    pub bps: usize,
    pub spc: usize,
    pub reserved: usize,
    /// Ignored for FAT32, which has no fixed root directory.
    pub root_entries: usize,
    pub nfats: usize,
    /// Number of data clusters; numbers run `2..clusters + 2`.
    pub clusters: usize,
    /// Write the `FAT12 `/`FAT16 `/`FAT32 ` label string a formatter adds.
    pub label: bool,
}

pub struct FatVol {
    pub spec: FatSpec,
    pub bytes: Vec<u8>,
    pub fat_sectors: usize,
    /// Byte offset of cluster 2.
    pub data_start: usize,
}

impl FatVol {
    pub fn cluster_size(&self) -> usize {
        self.spec.bps * self.spec.spc
    }

    /// Where cluster `n` really lives.
    pub fn cluster_offset(&self, n: usize) -> usize {
        self.data_start + (n - 2) * self.cluster_size()
    }

    pub fn fat_offset(&self, copy: usize) -> usize {
        (self.spec.reserved + copy * self.fat_sectors) * self.spec.bps
    }

    /// Set entry `n` in one copy of the FAT.
    pub fn set_entry(&mut self, copy: usize, n: usize, v: u32) {
        let base = self.fat_offset(copy);
        match self.spec.kind {
            Kind::Fat12 => {
                let at = base + n * 3 / 2;
                let old = u16::from_le_bytes([self.bytes[at], self.bytes[at + 1]]);
                let new = if n % 2 == 0 {
                    (old & 0xF000) | (v as u16 & 0x0FFF)
                } else {
                    (old & 0x000F) | ((v as u16 & 0x0FFF) << 4)
                };
                self.bytes[at..at + 2].copy_from_slice(&new.to_le_bytes());
            }
            Kind::Fat16 => put_u16(&mut self.bytes, base + n * 2, v as u16),
            Kind::Fat32 => put_u32(&mut self.bytes, base + n * 4, v),
        }
    }

    pub fn end_of_chain(&self) -> u32 {
        match self.spec.kind {
            Kind::Fat12 => 0xFFF,
            Kind::Fat16 => 0xFFFF,
            Kind::Fat32 => 0x0FFF_FFFF,
        }
    }

    pub fn bad_cluster(&self) -> u32 {
        match self.spec.kind {
            Kind::Fat12 => 0xFF7,
            Kind::Fat16 => 0xFFF7,
            Kind::Fat32 => 0x0FFF_FFF7,
        }
    }

    /// Every byte range the file system must keep: everything before the
    /// data area, and each used cluster.
    pub fn necessary_ranges(&self, used: &[usize]) -> Vec<(usize, usize)> {
        let mut r = vec![(0, self.data_start)];
        for &n in used {
            r.push((self.cluster_offset(n), self.cluster_size()));
        }
        r
    }
}

pub fn pattern(n: usize, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| ((i * 7 + n * 13) % 251) as u8 | 1)
        .collect()
}

/// Build a FAT volume whose clusters `used` (cluster numbers) are allocated.
/// Both copies of the FAT carry the same entries.
pub fn build_fat(spec: FatSpec, used: &[usize]) -> FatVol {
    let entries = spec.clusters + 2;
    let fat_bytes = match spec.kind {
        Kind::Fat12 => (entries * 3).div_ceil(2),
        Kind::Fat16 => entries * 2,
        Kind::Fat32 => entries * 4,
    };
    let fat_sectors = fat_bytes.div_ceil(spec.bps);
    let root_entries = if spec.kind == Kind::Fat32 {
        0
    } else {
        spec.root_entries
    };
    let root_sectors = (root_entries * 32).div_ceil(spec.bps);
    let data_sectors = spec.clusters * spec.spc;
    let total_sectors = spec.reserved + spec.nfats * fat_sectors + root_sectors + data_sectors;

    let mut v = FatVol {
        spec,
        bytes: vec![0u8; total_sectors * spec.bps],
        fat_sectors,
        data_start: (spec.reserved + spec.nfats * fat_sectors + root_sectors) * spec.bps,
    };

    // --- boot sector ---
    {
        let b = &mut v.bytes;
        b[0..3].copy_from_slice(&[0xEB, 0x58, 0x90]);
        b[3..11].copy_from_slice(b"MSDOS5.0");
        put_u16(b, 11, spec.bps as u16);
        b[13] = spec.spc as u8;
        put_u16(b, 14, spec.reserved as u16);
        b[16] = spec.nfats as u8;
        put_u16(b, 17, root_entries as u16);
        if total_sectors < 0x10000 && spec.kind != Kind::Fat32 {
            put_u16(b, 19, total_sectors as u16);
        }
        b[21] = 0xF8;
        if spec.kind != Kind::Fat32 {
            put_u16(b, 22, fat_sectors as u16);
        }
        put_u32(
            b,
            32,
            if total_sectors < 0x10000 && spec.kind != Kind::Fat32 {
                0
            } else {
                total_sectors as u32
            },
        );
        if spec.kind == Kind::Fat32 {
            put_u32(b, 36, fat_sectors as u32);
            put_u32(b, 44, 2); // root directory cluster
            put_u16(b, 48, 1); // FSInfo sector
            put_u16(b, 50, 6); // backup boot sector
            if spec.label {
                b[0x52..0x5A].copy_from_slice(b"FAT32   ");
            }
        } else if spec.label {
            let s: &[u8; 8] = if spec.kind == Kind::Fat12 {
                b"FAT12   "
            } else {
                b"FAT16   "
            };
            b[0x36..0x3E].copy_from_slice(s);
        }
        put_u16(b, 510, 0xAA55);
    }

    // The sectors after the boot sector, up to the first FAT, are reserved
    // and may hold FSInfo and the backup boot sector; give them contents.
    for s in 1..spec.reserved {
        let at = s * spec.bps;
        let p = pattern(1000 + s, spec.bps);
        v.bytes[at + 8..at + spec.bps].copy_from_slice(&p[8..]);
    }
    if spec.kind == Kind::Fat32 && spec.reserved > 6 {
        let boot: Vec<u8> = v.bytes[0..spec.bps].to_vec();
        v.bytes[6 * spec.bps..7 * spec.bps].copy_from_slice(&boot);
    }
    // FAT12/16 root directory: not clusters, but data.
    let root_at = (spec.reserved + spec.nfats * fat_sectors) * spec.bps;
    for i in 0..root_sectors * spec.bps {
        v.bytes[root_at + i] = pattern(77, 1)[0].wrapping_add(i as u8) | 1;
    }

    // --- FAT copies ---
    for copy in 0..spec.nfats {
        v.set_entry(copy, 0, 0x0FFF_FF00 | 0xF8);
        v.set_entry(copy, 1, v.end_of_chain());
        for &n in used {
            let eoc = v.end_of_chain();
            v.set_entry(copy, n, eoc);
        }
    }

    // --- cluster contents ---
    let cs = v.cluster_size();
    for n in 2..entries {
        let at = v.cluster_offset(n);
        if used.contains(&n) {
            v.bytes[at..at + cs].copy_from_slice(&pattern(n, cs));
        } else {
            v.bytes[at..at + cs].fill(FREE_JUNK);
        }
    }
    v
}

// ---------------------------------------------------------------------
// exFAT
// ---------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub struct ExfatSpec {
    pub bps_shift: u32,
    pub spc_shift: u32,
    pub clusters: usize,
    pub dirty: bool,
    /// Spread the root directory over two clusters, with the allocation
    /// bitmap entry in the second.
    pub chained_root: bool,
}

pub struct ExfatVol {
    pub spec: ExfatSpec,
    pub bytes: Vec<u8>,
    pub bps: usize,
    pub cluster_size: usize,
    pub fat_offset: usize,
    pub fat_end: usize,
    pub heap_start: usize,
    pub bitmap_cluster: usize,
    pub upcase_cluster: usize,
    pub root_cluster: usize,
    pub root_cluster_2: usize,
}

impl ExfatVol {
    pub fn cluster_offset(&self, n: usize) -> usize {
        self.heap_start + (n - 2) * self.cluster_size
    }

    /// Clusters that hold the file system's own structures.
    pub fn system_clusters(&self) -> Vec<usize> {
        let mut c = vec![self.bitmap_cluster, self.upcase_cluster, self.root_cluster];
        if self.spec.chained_root {
            c.push(self.root_cluster_2);
        }
        c
    }

    pub fn necessary_ranges(&self, used: &[usize]) -> Vec<(usize, usize)> {
        let mut r = vec![(0, self.fat_end)];
        for &n in used.iter().chain(self.system_clusters().iter()) {
            r.push((self.cluster_offset(n), self.cluster_size));
        }
        r
    }
}

/// Build an exFAT volume whose data clusters `used` are allocated.
///
/// The files are flagged "no FAT chain", as large contiguous files are on a
/// real volume, so their FAT entries stay zero: only the allocation bitmap
/// records them. Data clusters must be 6 or higher.
pub fn build_exfat(spec: ExfatSpec, used: &[usize]) -> ExfatVol {
    let bps = 1usize << spec.bps_shift;
    let cluster_size = bps << spec.spc_shift;
    let spc = 1usize << spec.spc_shift;
    let fat_offset_sectors = 32usize;
    let fat_len_sectors = ((spec.clusters + 2) * 4).div_ceil(bps);
    let fat_end_sectors = fat_offset_sectors + fat_len_sectors;
    let heap_offset_sectors = fat_end_sectors.next_multiple_of(64) + 64;
    let total_sectors = heap_offset_sectors + spec.clusters * spc;

    let mut v = ExfatVol {
        spec,
        bytes: vec![0u8; total_sectors * bps],
        bps,
        cluster_size,
        fat_offset: fat_offset_sectors * bps,
        fat_end: fat_end_sectors * bps,
        heap_start: heap_offset_sectors * bps,
        bitmap_cluster: 2,
        upcase_cluster: 3,
        root_cluster: 4,
        root_cluster_2: 5,
    };
    for &n in used {
        assert!(
            n >= 6 && n < spec.clusters + 2,
            "data cluster {n} out of range"
        );
    }

    // --- main boot sector ---
    {
        let b = &mut v.bytes;
        b[0..3].copy_from_slice(&[0xEB, 0x76, 0x90]);
        b[3..11].copy_from_slice(b"EXFAT   ");
        put_u64(b, 64, 0); // partition offset
        put_u64(b, 72, total_sectors as u64);
        put_u32(b, 80, fat_offset_sectors as u32);
        put_u32(b, 84, fat_len_sectors as u32);
        put_u32(b, 88, heap_offset_sectors as u32);
        put_u32(b, 92, spec.clusters as u32);
        put_u32(b, 96, 4); // root directory cluster
        put_u32(b, 100, 0x1234_5678); // serial number
        put_u16(b, 104, 0x0100); // revision 1.00
        put_u16(b, 106, if spec.dirty { 0x0002 } else { 0 });
        b[108] = spec.bps_shift as u8;
        b[109] = spec.spc_shift as u8;
        b[110] = 1; // one FAT
        b[111] = 0x80;
        put_u16(b, 510, 0xAA55);
    }
    // Sectors 1-11 of the main boot region (extended boot sectors, OEM
    // parameters, checksum) get contents; sectors 12-23 are the backup.
    for s in 1..12 {
        let at = s * bps;
        v.bytes[at..at + bps].copy_from_slice(&pattern(2000 + s, bps));
    }
    let main: Vec<u8> = v.bytes[0..12 * bps].to_vec();
    v.bytes[12 * bps..24 * bps].copy_from_slice(&main);

    // --- FAT: only the root directory is chained ---
    {
        let base = v.fat_offset;
        put_u32(&mut v.bytes, base, 0xFFFF_FFF8);
        put_u32(&mut v.bytes, base + 4, 0xFFFF_FFFF);
        let (r1, r2) = (v.root_cluster, v.root_cluster_2);
        if spec.chained_root {
            put_u32(&mut v.bytes, base + r1 * 4, r2 as u32);
            put_u32(&mut v.bytes, base + r2 * 4, 0xFFFF_FFFF);
        } else {
            put_u32(&mut v.bytes, base + r1 * 4, 0xFFFF_FFFF);
        }
    }

    // --- cluster contents ---
    let cs = cluster_size;
    for n in 2..spec.clusters + 2 {
        let at = v.cluster_offset(n);
        if used.contains(&n) {
            v.bytes[at..at + cs].copy_from_slice(&pattern(n, cs));
        } else {
            v.bytes[at..at + cs].fill(FREE_JUNK);
        }
    }

    // --- allocation bitmap ---
    let bitmap_len = spec.clusters.div_ceil(8);
    assert!(bitmap_len <= cs, "the test bitmap must fit in one cluster");
    let at = v.cluster_offset(v.bitmap_cluster);
    v.bytes[at..at + cs].fill(0);
    let mut allocated: Vec<usize> = used.to_vec();
    allocated.extend(v.system_clusters());
    for n in allocated {
        let bit = n - 2;
        v.bytes[at + bit / 8] |= 1 << (bit % 8);
    }

    // --- up-case table (just recognisable bytes) ---
    let at = v.cluster_offset(v.upcase_cluster);
    v.bytes[at..at + cs].copy_from_slice(&pattern(3, cs));

    // --- root directory ---
    let bitmap_entry = |e: &mut [u8]| {
        e[0] = 0x81;
        e[1] = 0; // first bitmap
        put_u32(e, 20, 2);
        put_u64(e, 24, bitmap_len as u64);
    };
    let upcase_entry = |e: &mut [u8]| {
        e[0] = 0x82;
        put_u32(e, 20, 3);
        put_u64(e, 24, 5120);
    };
    let at1 = v.cluster_offset(v.root_cluster);
    v.bytes[at1..at1 + cs].fill(0);
    if spec.chained_root {
        // The first cluster is full of volume-label entries; the bitmap
        // entry only turns up in the second.
        for e in v.bytes[at1..at1 + cs].chunks_exact_mut(32) {
            e[0] = 0x83;
        }
        let at2 = v.cluster_offset(v.root_cluster_2);
        v.bytes[at2..at2 + cs].fill(0);
        bitmap_entry(&mut v.bytes[at2..at2 + 32]);
        upcase_entry(&mut v.bytes[at2 + 32..at2 + 64]);
    } else {
        bitmap_entry(&mut v.bytes[at1..at1 + 32]);
        upcase_entry(&mut v.bytes[at1 + 32..at1 + 64]);
    }
    v
}

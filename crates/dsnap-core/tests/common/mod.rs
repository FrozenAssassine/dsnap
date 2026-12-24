//! Hand-built images shared by the tests: a small NTFS volume and a GPT
//! disk holding two of them.

// Each test crate uses its own subset.
#![allow(dead_code)]

pub mod fatvol;
pub mod realfs;

use std::path::Path;

pub const SECTOR: usize = 512;
pub const SECTORS_PER_CLUSTER: usize = 8;
pub const CLUSTER: usize = SECTOR * SECTORS_PER_CLUSTER; // 4096
pub const TOTAL_CLUSTERS: usize = 256;
pub const VOLUME_BYTES: usize = TOTAL_CLUSTERS * CLUSTER; // 1 MiB
pub const MFT_LCN: usize = 4;
pub const MFT_RECORD_SIZE: usize = 1024;
pub const MFT_CLUSTERS: usize = 4;
pub const BITMAP_LCN: usize = 20;

/// Clusters this synthetic volume marks as in use.
pub const USED_CLUSTERS: &[usize] = &[0, 4, 5, 6, 7, 20, 100, 101];

pub fn put_u16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_le_bytes());
}
pub fn put_u32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}
pub fn put_u64(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

/// Build one MFT record whose single unnamed `$DATA` attribute is
/// non-resident and described by a one-extent run list.
pub fn mft_record(start_lcn: u64, clusters: u64, real_size: u64) -> Vec<u8> {
    let mut r = vec![0u8; MFT_RECORD_SIZE];
    r[0..4].copy_from_slice(b"FILE");
    let usa_off = 48u16;
    // One entry for the USN itself plus one per sector of the record.
    let usa_count = (MFT_RECORD_SIZE / SECTOR + 1) as u16;
    put_u16(&mut r, 0x04, usa_off);
    put_u16(&mut r, 0x06, usa_count);
    put_u16(&mut r, 0x14, 56); // first attribute offset
    put_u32(&mut r, 0x18, 200); // bytes in use
    put_u32(&mut r, 0x1C, MFT_RECORD_SIZE as u32);

    // The $DATA attribute.
    let at = 56usize;
    let run_off = 0x40u16;
    let attr_len = 0x48u32; // 64 header + run list, padded to 8
    put_u32(&mut r, at, 0x80); // type $DATA
    put_u32(&mut r, at + 4, attr_len);
    r[at + 8] = 1; // non-resident
    r[at + 9] = 0; // unnamed
    put_u64(&mut r, at + 0x10, 0); // start VCN
    put_u64(&mut r, at + 0x18, clusters - 1); // last VCN
    put_u16(&mut r, at + 0x20, run_off);
    put_u64(&mut r, at + 0x28, clusters * CLUSTER as u64); // allocated
    put_u64(&mut r, at + 0x30, real_size);
    put_u64(&mut r, at + 0x38, real_size); // initialized

    // Run list: one length byte, one offset byte.
    let rl = at + run_off as usize;
    assert!(clusters < 0x80 && start_lcn < 0x80);
    r[rl] = 0x11;
    r[rl + 1] = clusters as u8;
    r[rl + 2] = start_lcn as u8;
    r[rl + 3] = 0x00; // end of run list

    // End-of-attributes marker.
    put_u32(&mut r, at + attr_len as usize, 0xFFFF_FFFF);

    // Apply the update sequence: the real last two bytes of each sector are
    // parked in the array and replaced in place by the USN.
    let usn: u16 = 0xBEEF;
    put_u16(&mut r, usa_off as usize, usn);
    for i in 1..usa_count as usize {
        let end = i * SECTOR;
        let saved = [r[end - 2], r[end - 1]];
        r[usa_off as usize + i * 2] = saved[0];
        r[usa_off as usize + i * 2 + 1] = saved[1];
        put_u16(&mut r, end - 2, usn);
    }
    r
}

/// Assemble the whole synthetic NTFS volume.
pub fn build_ntfs_volume() -> Vec<u8> {
    let mut v = vec![0u8; VOLUME_BYTES];

    // --- boot sector ---
    v[0..3].copy_from_slice(&[0xEB, 0x52, 0x90]);
    v[3..11].copy_from_slice(b"NTFS    ");
    put_u16(&mut v, 0x0B, SECTOR as u16);
    v[0x0D] = SECTORS_PER_CLUSTER as u8;
    put_u64(&mut v, 0x28, (VOLUME_BYTES / SECTOR) as u64);
    put_u64(&mut v, 0x30, MFT_LCN as u64);
    put_u64(&mut v, 0x38, (TOTAL_CLUSTERS - 2) as u64); // $MFTMirr
    v[0x40] = (-10i8) as u8; // record size = 1 << 10

    // --- MFT record 0: $MFT itself ---
    let mft_base = MFT_LCN * CLUSTER;
    let rec0 = mft_record(
        MFT_LCN as u64,
        MFT_CLUSTERS as u64,
        (MFT_CLUSTERS * CLUSTER) as u64,
    );
    v[mft_base..mft_base + MFT_RECORD_SIZE].copy_from_slice(&rec0);

    // --- MFT record 6: $Bitmap ---
    let bitmap_bytes = TOTAL_CLUSTERS.div_ceil(8) as u64;
    let rec6 = mft_record(BITMAP_LCN as u64, 1, bitmap_bytes);
    let at = mft_base + 6 * MFT_RECORD_SIZE;
    v[at..at + MFT_RECORD_SIZE].copy_from_slice(&rec6);

    // --- the cluster bitmap itself ---
    let bm = BITMAP_LCN * CLUSTER;
    for &c in USED_CLUSTERS {
        v[bm + c / 8] |= 1 << (c % 8);
    }

    // Put recognisable data in the clusters we claim are used, so a
    // used-blocks-only backup has something to store.
    for &c in USED_CLUSTERS {
        if c == 0 || (MFT_LCN..MFT_LCN + MFT_CLUSTERS).contains(&c) || c == BITMAP_LCN {
            continue;
        }
        for (i, x) in v[c * CLUSTER..(c + 1) * CLUSTER].iter_mut().enumerate() {
            *x = ((i + c) % 251) as u8;
        }
    }
    v
}

pub fn write_volume(dir: &Path) -> std::path::PathBuf {
    let p = dir.join("ntfs.img");
    std::fs::write(&p, build_ntfs_volume()).unwrap();
    p
}

// ---------------------------------------------------------------------
// A whole disk, rather than a single volume.
// ---------------------------------------------------------------------

pub const DISK_BYTES: usize = 32 * 1024 * 1024;
pub const GPT_ENTRY_COUNT: usize = 128;
pub const GPT_ENTRY_SIZE: usize = 128;
pub const PART1_LBA: u64 = 2048; // 1 MiB in
pub const PART2_LBA: u64 = 8192; // 4 MiB in
pub const PART_SECTORS: u64 = 2048; // 1 MiB each

pub fn crc32(data: &[u8]) -> u32 {
    let mut h = crc32fast::Hasher::new();
    h.update(data);
    h.finalize()
}

/// The Microsoft basic-data type GUID, as stored on disk.
pub const GUID_BASIC_DATA: [u8; 16] = [
    0xA2, 0xA0, 0xD0, 0xEB, 0xE5, 0xB9, 0x33, 0x44, 0x87, 0xC0, 0x68, 0xB6, 0xB7, 0x26, 0x99, 0xC7,
];
/// "LDM data partition", the dynamic-disk type, as stored on disk.
pub const GUID_LDM_DATA: [u8; 16] = [
    0xA0, 0x60, 0x9B, 0xAF, 0x31, 0x14, 0x62, 0x4F, 0xBC, 0x68, 0x33, 0x11, 0x71, 0x4A, 0x69, 0xAD,
];

pub fn gpt_entry(out: &mut [u8], first_lba: u64, last_lba: u64) {
    gpt_entry_typed(out, first_lba, last_lba, GUID_BASIC_DATA);
}

pub fn gpt_entry_typed(out: &mut [u8], first_lba: u64, last_lba: u64, guid: [u8; 16]) {
    out[0..16].copy_from_slice(&guid);
    out[16..32].copy_from_slice(&[0x11; 16]); // unique GUID, any value
    put_u64(out, 32, first_lba);
    put_u64(out, 40, last_lba);
}

/// A GPT disk holding two copies of the synthetic NTFS volume, with the
/// space between and after them left unpartitioned.
pub fn build_gpt_disk() -> Vec<u8> {
    let vol = build_ntfs_volume();
    assert_eq!(vol.len(), PART_SECTORS as usize * SECTOR);
    build_gpt_disk_of(DISK_BYTES, &[(PART1_LBA, &vol), (PART2_LBA, &vol)])
}

/// A GPT disk of `disk_bytes` holding the given volumes, each at its LBA and
/// as long as the volume itself.
pub fn build_gpt_disk_of(disk_bytes: usize, parts: &[(u64, &[u8])]) -> Vec<u8> {
    let typed: Vec<(u64, &[u8], [u8; 16])> = parts
        .iter()
        .map(|&(l, v)| (l, v, GUID_BASIC_DATA))
        .collect();
    build_gpt_disk_typed(disk_bytes, &typed)
}

/// As [`build_gpt_disk_of`], with a type GUID for each partition.
pub fn build_gpt_disk_typed(disk_bytes: usize, parts: &[(u64, &[u8], [u8; 16])]) -> Vec<u8> {
    let mut d = vec![0u8; disk_bytes];
    let last_lba = (disk_bytes / SECTOR - 1) as u64;
    let table_bytes = GPT_ENTRY_COUNT * GPT_ENTRY_SIZE;
    let table_sectors = (table_bytes / SECTOR) as u64;

    // Protective MBR: one entry of type 0xEE covering the disk.
    put_u16(&mut d, 510, 0xAA55);
    d[446 + 4] = 0xEE;
    put_u32(&mut d, 446 + 8, 1);
    put_u32(&mut d, 446 + 12, last_lba as u32);

    // Entry array at LBA 2, and its backup just before the backup header.
    let mut table = vec![0u8; table_bytes];
    for (i, (lba, vol, guid)) in parts.iter().enumerate() {
        let sectors = vol.len().div_ceil(SECTOR) as u64;
        gpt_entry_typed(
            &mut table[i * GPT_ENTRY_SIZE..(i + 1) * GPT_ENTRY_SIZE],
            *lba,
            lba + sectors - 1,
            *guid,
        );
    }
    let table_crc = crc32(&table);
    let backup_table_lba = last_lba - table_sectors;
    d[2 * SECTOR..2 * SECTOR + table_bytes].copy_from_slice(&table);
    let at = backup_table_lba as usize * SECTOR;
    d[at..at + table_bytes].copy_from_slice(&table);

    let header = |my_lba: u64, other_lba: u64, entries_lba: u64| -> Vec<u8> {
        let mut h = vec![0u8; SECTOR];
        h[0..8].copy_from_slice(b"EFI PART");
        put_u32(&mut h, 8, 0x0001_0000); // revision 1.0
        put_u32(&mut h, 12, 92); // header size
        put_u64(&mut h, 24, my_lba);
        put_u64(&mut h, 32, other_lba);
        put_u64(&mut h, 40, 34);
        put_u64(&mut h, 48, backup_table_lba - 1);
        h[56..72].copy_from_slice(&[0x22; 16]); // disk GUID
        put_u64(&mut h, 72, entries_lba);
        put_u32(&mut h, 80, GPT_ENTRY_COUNT as u32);
        put_u32(&mut h, 84, GPT_ENTRY_SIZE as u32);
        put_u32(&mut h, 88, table_crc);
        let crc = crc32(&h[..92]);
        put_u32(&mut h, 16, crc);
        h
    };

    let primary = header(1, last_lba, 2);
    d[SECTOR..2 * SECTOR].copy_from_slice(&primary);
    let backup = header(last_lba, 1, backup_table_lba);
    let at = last_lba as usize * SECTOR;
    d[at..at + SECTOR].copy_from_slice(&backup);

    // Drop the volumes into their partitions.
    for (lba, vol, _) in parts {
        let at = *lba as usize * SECTOR;
        d[at..at + vol.len()].copy_from_slice(vol);
    }
    d
}

// ---------------------------------------------------------------------
// An MBR disk with an extended partition
// ---------------------------------------------------------------------

pub const MBR_PRIMARY_LBA: u64 = 2048; // 1 MiB in
pub const MBR_EXT_LBA: u64 = 8192; // 4 MiB in
pub const MBR_EXT_SECTORS: u64 = 32768; // 16 MiB
pub const MBR_EBR1_LBA: u64 = 8192; // the first EBR opens the container
pub const MBR_LOGICAL1_LBA: u64 = 10240;
pub const MBR_EBR2_LBA: u64 = 20480; // in what looks like free space
pub const MBR_LOGICAL2_LBA: u64 = 22528;
pub const MBR_GAP_MARK: u8 = 0xAB;

/// Write one partition entry into slot `slot` of the 4-entry table at 446.
pub fn mbr_entry(sector: &mut [u8], slot: usize, ty: u8, lba: u64, sectors: u64) {
    let at = 446 + slot * 16;
    sector[at] = if slot == 0 { 0x80 } else { 0 };
    sector[at + 4] = ty;
    put_u32(sector, at + 8, lba as u32);
    put_u32(sector, at + 12, sectors as u32);
}

/// A 32 MiB MBR disk: a primary NTFS volume, then an extended partition
/// holding two logical NTFS volumes. The second EBR sits in unpartitioned
/// space one mebibyte before its volume, and the sector behind it carries
/// a marker, as a boot loader's data would.
pub fn build_mbr_disk() -> Vec<u8> {
    let vol = build_ntfs_volume();
    let mut d = vec![0u8; DISK_BYTES];
    for (i, b) in d[..440].iter_mut().enumerate() {
        *b = (i % 251) as u8 | 1; // boot code
    }
    mbr_entry(&mut d[..512], 0, 0x07, MBR_PRIMARY_LBA, PART_SECTORS);
    mbr_entry(&mut d[..512], 1, 0x0F, MBR_EXT_LBA, MBR_EXT_SECTORS);
    put_u16(&mut d, 510, 0xAA55);

    let ebr1 = MBR_EBR1_LBA as usize * SECTOR;
    mbr_entry(
        &mut d[ebr1..ebr1 + 512],
        0,
        0x07,
        MBR_LOGICAL1_LBA - MBR_EBR1_LBA,
        PART_SECTORS,
    );
    mbr_entry(
        &mut d[ebr1..ebr1 + 512],
        1,
        0x05,
        MBR_EBR2_LBA - MBR_EXT_LBA,
        4096,
    );
    d[ebr1 + 510] = 0x55;
    d[ebr1 + 511] = 0xAA;

    let ebr2 = MBR_EBR2_LBA as usize * SECTOR;
    mbr_entry(
        &mut d[ebr2..ebr2 + 512],
        0,
        0x07,
        MBR_LOGICAL2_LBA - MBR_EBR2_LBA,
        PART_SECTORS,
    );
    d[ebr2 + 510] = 0x55;
    d[ebr2 + 511] = 0xAA;
    d[ebr2 + 512..ebr2 + 1024].fill(MBR_GAP_MARK);

    for lba in [MBR_PRIMARY_LBA, MBR_LOGICAL1_LBA, MBR_LOGICAL2_LBA] {
        let at = lba as usize * SECTOR;
        d[at..at + vol.len()].copy_from_slice(&vol);
    }
    d
}

//! MBR disks: boot code, extended partitions and their EBR chain, hybrid
//! tables, dynamic disks, 4 KiB sectors, and tables that cannot be trusted.
//!
//! The first group backs a disk up, restores it into a new zeroed file and
//! reads the partition table back from the result. Checking only what the
//! table reader returns would miss the sectors that were never stored.

mod common;

use common::*;
use dsnap_core::backup::{backup, BackupOptions, Progress};
use dsnap_core::codec::Codec;
use dsnap_core::fsmap::{self, parttable};
use dsnap_core::restore::{restore, RestoreOptions};
use dsnap_core::source::Source;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const BS: u64 = 64 * 1024;

fn write(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, bytes).unwrap();
    p
}

fn used_set(disk: &[u8], dir: &Path) -> (BTreeSet<u64>, String) {
    let p = write(dir, "d.img", disk);
    let mut src = Source::open_path(&p).unwrap();
    let (map, desc) = fsmap::used_map(&mut src, BS).unwrap().expect("a map");
    (
        (0..map.block_count()).filter(|&b| map.is_used(b)).collect(),
        desc,
    )
}

fn round_trip(disk: &[u8], dir: &Path, block: u32) -> Vec<u8> {
    let p = write(dir, "src.img", disk);
    let image = dir.join("d.dsna");
    backup(
        p.to_str().unwrap(),
        &image,
        &BackupOptions {
            block_size: block,
            codec: Codec::Lz4,
            used_blocks_only: true,
            ..Default::default()
        },
        &mut |_: &Progress| true,
    )
    .unwrap();
    let out = dir.join("restored.img");
    restore(
        &image,
        out.to_str().unwrap(),
        &RestoreOptions {
            verify_blocks: true,
            ..Default::default()
        },
        &mut |_: &Progress| true,
    )
    .unwrap();
    std::fs::read(out).unwrap()
}

fn table_of(bytes: &[u8], dir: &Path) -> Option<parttable::PartitionTable> {
    let p = write(dir, "t.img", bytes);
    parttable::read(&mut Source::open_path(&p).unwrap()).unwrap()
}

fn sector(d: &[u8], lba: u64) -> &[u8] {
    &d[lba as usize * SECTOR..][..SECTOR]
}

/// The defect this stage started with: every EBR after the first, and the
/// space between an EBR and its volume, belonged to no partition and was
/// never stored. A restored disk lost its logical partitions.
#[test]
fn the_ebr_chain_and_boot_code_survive_a_restore() {
    for block in [64 * 1024u32, 4096] {
        let dir = tempfile::tempdir().unwrap();
        let disk = build_mbr_disk();
        let restored = round_trip(&disk, dir.path(), block);

        assert_eq!(restored[..512], disk[..512], "MBR with its boot code");
        assert_eq!(sector(&restored, MBR_EBR1_LBA), sector(&disk, MBR_EBR1_LBA));
        assert_eq!(
            sector(&restored, MBR_EBR2_LBA),
            sector(&disk, MBR_EBR2_LBA),
            "block {block}"
        );
        assert_eq!(
            sector(&restored, MBR_EBR2_LBA + 1),
            [MBR_GAP_MARK; SECTOR],
            "what sits between an EBR and its volume"
        );
        // The chain reads back the same from the restored file.
        let want = table_of(&disk, dir.path()).unwrap();
        let got = table_of(&restored, dir.path()).unwrap();
        assert_eq!(got.partitions, want.partitions);
        assert_eq!(got.partitions.len(), 3);
    }
}

#[test]
fn only_what_matters_is_read_from_an_mbr_disk() {
    let dir = tempfile::tempdir().unwrap();
    let (used, desc) = used_set(&build_mbr_disk(), dir.path());
    assert_eq!(desc, "MBR disk, 3 partition(s): NTFS, NTFS, NTFS");

    let block = |lba: u64| lba * SECTOR as u64 / BS;
    let mut want: BTreeSet<u64> = (0..16).collect(); // the first MiB
    for lba in [MBR_PRIMARY_LBA, MBR_LOGICAL1_LBA, MBR_LOGICAL2_LBA] {
        let b = block(lba);
        want.extend([b, b + 1, b + 6, b + 15]);
    }
    // EBR1 .. logical 1, and EBR2 .. logical 2: a mebibyte each.
    want.extend(block(MBR_EBR1_LBA)..block(MBR_LOGICAL1_LBA));
    want.extend(block(MBR_EBR2_LBA)..block(MBR_LOGICAL2_LBA));
    want.insert(DISK_BYTES as u64 / BS - 1);
    assert_eq!(used, want);
}

// ---------------------------------------------------------------------
// Damaged and unusual chains
// ---------------------------------------------------------------------

fn container_range() -> (usize, usize) {
    (
        MBR_EXT_LBA as usize * SECTOR,
        MBR_EXT_SECTORS as usize * SECTOR,
    )
}

/// When the chain cannot be followed the logical partitions cannot be
/// found, so everything inside the extended partition is kept.
#[test]
fn a_chain_that_cannot_be_followed_keeps_the_whole_extended_partition() {
    type Damage = Box<dyn Fn(&mut Vec<u8>)>;
    let cases: Vec<(&str, Damage)> = vec![
        (
            "second EBR has no signature",
            Box::new(|d| d[MBR_EBR2_LBA as usize * SECTOR + 510] = 0),
        ),
        (
            "the chain loops",
            Box::new(|d| {
                let ebr2 = MBR_EBR2_LBA as usize * SECTOR;
                mbr_entry(
                    &mut d[ebr2..ebr2 + 512],
                    1,
                    0x05,
                    MBR_EBR2_LBA - MBR_EXT_LBA,
                    100,
                );
            }),
        ),
        (
            "a link leaves the container",
            Box::new(|d| {
                let ebr2 = MBR_EBR2_LBA as usize * SECTOR;
                mbr_entry(&mut d[ebr2..ebr2 + 512], 1, 0x05, 100_000, 100);
            }),
        ),
        (
            "a volume leaves the container",
            Box::new(|d| {
                let ebr2 = MBR_EBR2_LBA as usize * SECTOR;
                mbr_entry(
                    &mut d[ebr2..ebr2 + 512],
                    0,
                    0x07,
                    1_000_000 - MBR_EBR2_LBA,
                    2048,
                );
            }),
        ),
    ];
    for (what, damage) in cases {
        let dir = tempfile::tempdir().unwrap();
        let mut disk = build_mbr_disk();
        damage(&mut disk);
        // Data in the container that only a full read would keep.
        let (cstart, clen) = container_range();
        disk[cstart + clen - 4096..cstart + clen].fill(0x5C);

        let t = table_of(&disk, dir.path()).expect(what);
        assert!(
            t.partitions
                .iter()
                .any(|p| p.type_id == parttable::TypeId::BrokenContainer),
            "{what}: the container was not kept"
        );
        let (used, desc) = used_set(&disk, dir.path());
        assert_eq!(
            desc, "MBR disk, 2 partition(s): NTFS, extended partition (read in full)",
            "{what}"
        );
        for b in (cstart as u64 / BS)..((cstart + clen) as u64 / BS) {
            assert!(
                used.contains(&b),
                "{what}: block {b} of the container is not read"
            );
        }
        let restored = round_trip(&disk, dir.path(), 64 * 1024);
        assert_eq!(
            restored[cstart..cstart + clen],
            disk[cstart..cstart + clen],
            "{what}"
        );
    }
}

#[test]
fn an_empty_extended_partition_holds_nothing_to_keep() {
    let dir = tempfile::tempdir().unwrap();
    let mut disk = build_mbr_disk();
    let ebr1 = MBR_EBR1_LBA as usize * SECTOR;
    disk[ebr1..ebr1 + 512].fill(0);
    let t = table_of(&disk, dir.path()).unwrap();
    assert_eq!(t.partitions.len(), 1, "only the primary partition");
    let (used, _) = used_set(&disk, dir.path());
    assert!(!used.contains(&100), "an empty container was read");
}

/// Old 63-sector alignment: an EBR sits right behind the previous volume and
/// shares a block with it. Worked before by luck; keep it working.
#[test]
fn an_old_style_chain_with_63_sector_gaps_survives_too() {
    let mut d = vec![0u8; 16 * 1024 * 1024];
    mbr_entry(&mut d[..512], 0, 0x07, 63, 4096);
    mbr_entry(&mut d[..512], 1, 0x05, 16384, 8192);
    put_u16(&mut d, 510, 0xAA55);
    let ebr1 = 16384 * 512;
    mbr_entry(&mut d[ebr1..ebr1 + 512], 0, 0x07, 63, 2048);
    mbr_entry(&mut d[ebr1..ebr1 + 512], 1, 0x05, 63 + 2048, 2048 + 63);
    put_u16(&mut d, ebr1 + 510, 0xAA55);
    let ebr2 = (16384 + 63 + 2048) * 512;
    mbr_entry(&mut d[ebr2..ebr2 + 512], 0, 0x07, 63, 2048);
    put_u16(&mut d, ebr2 + 510, 0xAA55);
    for (i, b) in d[63 * 512..].iter_mut().enumerate().take(4096 * 512) {
        *b = (i % 253) as u8 | 1;
    }
    for lba in [16384 + 63, 16384 + 63 + 2048 + 63] {
        let at = lba * 512;
        d[at..at + 2048 * 512].fill(0x77);
    }
    for block in [4096u32, 64 * 1024] {
        let dir = tempfile::tempdir().unwrap();
        let restored = round_trip(&d, dir.path(), block);
        assert_eq!(
            restored[ebr2..ebr2 + 512],
            d[ebr2..ebr2 + 512],
            "block {block}"
        );
        assert_eq!(table_of(&restored, dir.path()).unwrap().partitions.len(), 3);
    }
}

// ---------------------------------------------------------------------
// Dynamic disks, hybrid tables, tables that cannot be believed
// ---------------------------------------------------------------------

#[test]
fn a_dynamic_mbr_disk_is_read_in_full() {
    let dir = tempfile::tempdir().unwrap();
    let vol = build_ntfs_volume();
    let mut disk = vec![0u8; DISK_BYTES];
    mbr_entry(&mut disk[..512], 0, 0x42, 2048, 32768); // 16 MiB of LDM
    put_u16(&mut disk, 510, 0xAA55);
    let start = 2048 * SECTOR;
    // The first volume's file system, as a boot sector at the start of the
    // partition would show it; a second volume and the LDM database behind.
    disk[start..start + vol.len()].copy_from_slice(&vol);
    disk[start + 8 * 1024 * 1024..][..4096].fill(0xCD);
    disk[start + 16 * 1024 * 1024 - 8192..][..4096].fill(0xDB);

    let (used, desc) = used_set(&disk, dir.path());
    assert_eq!(
        desc,
        "MBR disk, 1 partition(s): LDM dynamic disk (read in full)"
    );
    for b in (start as u64 / BS)..((start + 16 * 1024 * 1024) as u64 / BS) {
        assert!(
            used.contains(&b),
            "block {b} of the dynamic disk is not read"
        );
    }
    let restored = round_trip(&disk, dir.path(), 64 * 1024);
    assert_eq!(
        restored[start..start + 16 * 1024 * 1024],
        disk[start..start + 16 * 1024 * 1024]
    );
}

#[test]
fn a_dynamic_gpt_disk_is_read_in_full() {
    let dir = tempfile::tempdir().unwrap();
    let vol = build_ntfs_volume();
    // A partition three times the size of the volume at its start.
    let mut big = vec![0u8; 3 * vol.len()];
    big[..vol.len()].copy_from_slice(&vol);
    big[2 * vol.len()..][..4096].fill(0xDB);
    let disk = build_gpt_disk_typed(DISK_BYTES, &[(2048, &big, GUID_LDM_DATA)]);
    let (used, desc) = used_set(&disk, dir.path());
    assert_eq!(
        desc,
        "GPT disk, 1 partition(s): LDM dynamic disk (read in full)"
    );
    let first = 2048 * SECTOR as u64 / BS;
    for b in first..first + 3 * vol.len() as u64 / BS {
        assert!(
            used.contains(&b),
            "block {b} of the dynamic disk is not read"
        );
    }
}

#[test]
fn a_hybrid_mbr_is_noticed_and_what_only_it_describes_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let mut disk = build_gpt_disk();
    // Besides the protective entry: one that repeats the first GPT
    // partition, and one that no GPT partition covers.
    mbr_entry(&mut disk[..512], 1, 0x07, PART1_LBA, PART_SECTORS);
    mbr_entry(&mut disk[..512], 2, 0x0B, 20000, 1000);
    disk[20000 * SECTOR..][..1000 * SECTOR].fill(0x42);

    let t = table_of(&disk, dir.path()).unwrap();
    assert!(t.hybrid);
    assert_eq!(
        t.partitions.len(),
        3,
        "two from the GPT, one only the MBR knows"
    );
    let (used, desc) = used_set(&disk, dir.path());
    assert_eq!(
        desc,
        "GPT disk (hybrid MBR), 3 partition(s): NTFS, NTFS, unknown"
    );
    let b = 20000 * SECTOR as u64 / BS;
    assert!(
        used.contains(&b) && used.contains(&(b + 7)),
        "the MBR-only range is read"
    );

    // A protective MBR alone is not a hybrid.
    assert!(!table_of(&build_gpt_disk(), dir.path()).unwrap().hybrid);
}

#[test]
fn a_table_that_cannot_be_believed_means_the_whole_disk_is_read() {
    let dir = tempfile::tempdir().unwrap();
    let mut disk = vec![0u8; DISK_BYTES];
    mbr_entry(&mut disk[..512], 0, 0x07, 2048, 10_000_000); // far past the end
    put_u16(&mut disk, 510, 0xAA55);
    disk[20 * 1024 * 1024..][..4096].fill(0x99);
    assert!(table_of(&disk, dir.path()).is_none());

    let p = write(dir.path(), "src.img", &disk);
    let report = backup(
        p.to_str().unwrap(),
        &dir.path().join("x.dsna"),
        &BackupOptions {
            block_size: 4096,
            used_blocks_only: true,
            ..Default::default()
        },
        &mut |_: &Progress| true,
    )
    .unwrap();
    assert!(
        !report.used_blocks_only,
        "nothing was assumed about the disk"
    );
    let restored = round_trip(&disk, dir.path(), 4096);
    assert_eq!(restored, disk);
}

// ---------------------------------------------------------------------
// 4 KiB sectors
// ---------------------------------------------------------------------

fn build_gpt_4k(disk_bytes: usize) -> Vec<u8> {
    const SS: usize = 4096;
    let vol = build_ntfs_volume();
    let mut d = vec![0u8; disk_bytes];
    let last_lba = (disk_bytes / SS - 1) as u64;
    let table_bytes = GPT_ENTRY_COUNT * GPT_ENTRY_SIZE;
    let table_sectors = (table_bytes / SS) as u64;

    put_u16(&mut d, 510, 0xAA55);
    d[446 + 4] = 0xEE;
    put_u32(&mut d, 446 + 8, 1);
    put_u32(&mut d, 446 + 12, last_lba as u32);

    let first_lba = 256u64; // 1 MiB
    let mut table = vec![0u8; table_bytes];
    gpt_entry(
        &mut table[..GPT_ENTRY_SIZE],
        first_lba,
        first_lba + (vol.len() / SS) as u64 - 1,
    );
    let table_crc = crc32(&table);
    let backup_table_lba = last_lba - table_sectors;
    d[2 * SS..2 * SS + table_bytes].copy_from_slice(&table);
    d[backup_table_lba as usize * SS..][..table_bytes].copy_from_slice(&table);

    let header = |my_lba: u64, other_lba: u64, entries_lba: u64| -> Vec<u8> {
        let mut h = vec![0u8; 512];
        h[0..8].copy_from_slice(b"EFI PART");
        put_u32(&mut h, 8, 0x0001_0000);
        put_u32(&mut h, 12, 92);
        put_u64(&mut h, 24, my_lba);
        put_u64(&mut h, 32, other_lba);
        put_u64(&mut h, 40, 6);
        put_u64(&mut h, 48, backup_table_lba - 1);
        h[56..72].copy_from_slice(&[0x22; 16]);
        put_u64(&mut h, 72, entries_lba);
        put_u32(&mut h, 80, GPT_ENTRY_COUNT as u32);
        put_u32(&mut h, 84, GPT_ENTRY_SIZE as u32);
        put_u32(&mut h, 88, table_crc);
        let crc = crc32(&h[..92]);
        put_u32(&mut h, 16, crc);
        h
    };
    d[SS..SS + 512].copy_from_slice(&header(1, last_lba, 2));
    d[last_lba as usize * SS..][..512].copy_from_slice(&header(last_lba, 1, backup_table_lba));
    d[first_lba as usize * SS..][..vol.len()].copy_from_slice(&vol);
    d
}

#[test]
fn a_gpt_disk_with_4k_sectors_is_mapped_whole() {
    let dir = tempfile::tempdir().unwrap();
    let disk = build_gpt_4k(16 * 1024 * 1024);
    let (used, desc) = used_set(&disk, dir.path());
    assert_eq!(desc, "GPT disk, 1 partition(s): NTFS");
    let mut want: BTreeSet<u64> = (0..16).collect();
    want.extend([16, 17, 22, 31]);
    want.insert(16 * 1024 * 1024 / BS - 1);
    assert_eq!(used, want);
    assert_eq!(table_of(&disk, dir.path()).unwrap().sector_size, 4096);
    // And it restores.
    let restored = round_trip(&disk, dir.path(), 64 * 1024);
    assert_eq!(restored[..1024 * 1024], disk[..1024 * 1024]);
    assert_eq!(restored[disk.len() - 65536..], disk[disk.len() - 65536..]);
}

#[test]
fn an_mbr_disk_with_4k_sectors_is_told_from_a_512_one_by_its_file_systems() {
    let dir = tempfile::tempdir().unwrap();
    let vol = build_ntfs_volume();
    let mut d = vec![0u8; 16 * 1024 * 1024];
    // LBA 256 is 1 MiB with 4 KiB sectors, 128 KiB with 512-byte ones.
    mbr_entry(&mut d[..512], 0, 0x07, 256, (vol.len() / 4096) as u64);
    put_u16(&mut d, 510, 0xAA55);
    d[256 * 4096..][..vol.len()].copy_from_slice(&vol);
    let t = table_of(&d, dir.path()).expect("a table");
    assert_eq!(t.sector_size, 4096);
    assert_eq!(t.partitions[0].start, 1024 * 1024);
}

/// With nothing in the partitions to tell the sector sizes apart, nothing is
/// assumed.
#[test]
fn an_mbr_image_that_could_be_either_sector_size_is_not_guessed_at() {
    let dir = tempfile::tempdir().unwrap();
    let mut d = vec![0u8; 16 * 1024 * 1024];
    mbr_entry(&mut d[..512], 0, 0x83, 256, 256);
    put_u16(&mut d, 510, 0xAA55);
    assert!(table_of(&d, dir.path()).is_none());
}

// ---------------------------------------------------------------------
// What the notes claim, so that they are tested
// ---------------------------------------------------------------------

fn mib(n: usize) -> usize {
    n * 1024 * 1024
}

/// Windows writes one extended partition, but the table allows several, and
/// a disk made by other tools may have them.
#[test]
fn every_extended_partition_is_followed() {
    let dir = tempfile::tempdir().unwrap();
    let vol = build_ntfs_volume();
    let mut d = vec![0u8; mib(48)];
    mbr_entry(&mut d[..512], 0, 0x07, 2048, PART_SECTORS);
    mbr_entry(&mut d[..512], 1, 0x0F, 16384, 16384); // 8 .. 16 MiB
    mbr_entry(&mut d[..512], 2, 0x05, 32768, 16384); // 16 .. 24 MiB
    put_u16(&mut d, 510, 0xAA55);
    for ebr in [16384usize, 32768] {
        let at = ebr * SECTOR;
        mbr_entry(&mut d[at..at + 512], 0, 0x07, 2048, PART_SECTORS);
        put_u16(&mut d, at + 510, 0xAA55);
    }
    for lba in [2048usize, 16384 + 2048, 32768 + 2048] {
        d[lba * SECTOR..][..vol.len()].copy_from_slice(&vol);
    }
    let t = table_of(&d, dir.path()).expect("a table");
    assert_eq!(t.partitions.iter().filter(|p| p.logical).count(), 2);
    assert_eq!(t.partitions.len(), 3);
    for ebr in [16384u64, 32768] {
        assert!(
            t.metadata.iter().any(|m| m.start == ebr * SECTOR as u64),
            "EBR at {ebr} is not kept"
        );
    }
    // Both containers' EBRs survive a restore.
    let restored = round_trip(&d, dir.path(), 64 * 1024);
    for ebr in [16384usize, 32768] {
        assert_eq!(
            restored[ebr * SECTOR..][..SECTOR],
            d[ebr * SECTOR..][..SECTOR]
        );
    }
}

/// The space between an EBR and its volume is kept, but only up to 16 MiB:
/// a table that puts a volume far away must not make the whole gap count.
/// (A primary partition sits in front, so that "everything before the first
/// partition" does not already cover the gap.)
#[test]
fn the_gap_behind_an_ebr_is_kept_only_up_to_16_mib() {
    let dir = tempfile::tempdir().unwrap();
    let vol = build_ntfs_volume();
    let mut d = vec![0u8; mib(96)];
    mbr_entry(&mut d[..512], 0, 0x07, 2048, PART_SECTORS); // 1 .. 17 MiB
    mbr_entry(&mut d[..512], 1, 0x0F, 40960, 122_880); // 20 .. 80 MiB
    put_u16(&mut d, 510, 0xAA55);
    let ebr = 40960 * SECTOR;
    mbr_entry(&mut d[ebr..ebr + 512], 0, 0x07, 18 * 2048, PART_SECTORS); // 18 MiB behind
    put_u16(&mut d, ebr + 510, 0xAA55);
    d[ebr + mib(18)..][..vol.len()].copy_from_slice(&vol);
    d[ebr + mib(10)..][..4096].fill(0x6D); // inside the kept part
    d[ebr + mib(17)..][..4096].fill(0x6E); // beyond the cap

    let t = table_of(&d, dir.path()).expect("a table");
    assert!(
        t.metadata
            .contains(&parttable::Partition::new(ebr as u64, mib(16) as u64)),
        "{:?}",
        t.metadata
    );
    let restored = round_trip(&d, dir.path(), 4096);
    assert_eq!(
        restored[ebr + mib(10)..][..4096],
        [0x6D; 4096],
        "the kept gap"
    );
    assert_eq!(
        restored[ebr + mib(17)..][..4096],
        [0u8; 4096],
        "beyond the cap"
    );
}

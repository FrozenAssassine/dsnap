//! Tests the FAT12/16/32 and exFAT allocation readers against hand-built
//! volumes.
//!
//! The geometries are chosen so that the obvious mistakes land in a
//! different block than the right answer: a data area that does not start on
//! a block boundary, clusters that are smaller and larger than a block, and
//! FAT entries that are packed, masked or stale. Every expectation is
//! computed from the volume builder's own layout, never from the reader.

mod common;

use common::fatvol::*;
use common::*;
use dsnap_core::backup::{backup, BackupOptions, Progress};
use dsnap_core::codec::Codec;
use dsnap_core::fsmap::{self, parttable, FsKind, UsedMap};
use dsnap_core::restore::{restore, RestoreOptions};
use dsnap_core::source::Source;
use std::collections::BTreeSet;
use std::path::PathBuf;

const BS: usize = 4096;

fn write(dir: &tempfile::TempDir, name: &str, bytes: &[u8]) -> PathBuf {
    let p = dir.path().join(name);
    std::fs::write(&p, bytes).unwrap();
    p
}

fn map_of(dir: &tempfile::TempDir, bytes: &[u8]) -> Option<(UsedMap, String)> {
    let p = write(dir, "vol.img", bytes);
    let mut src = Source::open_path(&p).unwrap();
    fsmap::used_map(&mut src, BS as u64).unwrap()
}

fn used_set(map: &UsedMap) -> BTreeSet<u64> {
    (0..map.block_count()).filter(|&b| map.is_used(b)).collect()
}

/// The blocks that have to be read: those overlapping any range, plus the
/// first and last block of the volume, which always travel.
fn expected_blocks(ranges: &[(usize, usize)], volume_len: usize) -> BTreeSet<u64> {
    let mut s = BTreeSet::new();
    for &(start, len) in ranges {
        for b in start / BS..=(start + len - 1) / BS {
            s.insert(b as u64);
        }
    }
    s.insert(0);
    s.insert(volume_len.div_ceil(BS) as u64 - 1);
    s
}

fn fat16_spec(label: bool) -> FatSpec {
    FatSpec {
        kind: Kind::Fat16,
        bps: 512,
        spc: 4, // 2 KiB clusters: two to a block
        reserved: 1,
        root_entries: 512,
        nfats: 2,
        clusters: 5000,
        label,
    }
}

const FAT16_USED: &[usize] = &[2, 3, 4, 100, 101, 2500, 4999, 5001];

#[test]
fn fat16_clusters_are_placed_after_the_fixed_areas() {
    for label in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let v = build_fat(fat16_spec(label), FAT16_USED);
        // The whole point of the geometry: the data area starts mid-block.
        assert_ne!(v.data_start % BS, 0);

        let (map, name) = map_of(&dir, &v.bytes).expect("the FAT should have been read");
        assert_eq!(name, "FAT");
        let want = expected_blocks(&v.necessary_ranges(FAT16_USED), v.bytes.len());
        assert_eq!(used_set(&map), want, "label string present: {label}");

        // What a reader that counted clusters from byte 0 would have marked
        // for cluster 2500 is not what we mark.
        let naive = (2500 * v.cluster_size() / BS) as u64;
        let right = (v.cluster_offset(2500) / BS) as u64;
        assert_ne!(naive, right);
        assert!(!map.is_used(naive), "block {naive} read for no reason");
        assert!(map.is_used(right));

        // The fixed root directory sits between the FATs and the clusters.
        let root_last = (v.data_start - 1) / BS;
        assert!(map.is_used(root_last as u64), "root directory dropped");
        assert!(map.used_count() < map.block_count() / 10);
    }
}

#[test]
fn fat12_packed_entries_and_bad_clusters() {
    let spec = FatSpec {
        kind: Kind::Fat12,
        bps: 512,
        spc: 1,
        reserved: 1,
        root_entries: 224,
        nfats: 2,
        clusters: 1000,
        label: true,
    };
    // Odd and even entry numbers, including the very last cluster.
    let used = [2usize, 3, 5, 6, 999, 1000, 1001];
    let dir = tempfile::tempdir().unwrap();
    let mut v = build_fat(spec, &used);
    // A bad-cluster marker holds no data and must not be read.
    for copy in 0..2 {
        let bad = v.bad_cluster();
        v.set_entry(copy, 50, bad);
    }
    let (map, _) = map_of(&dir, &v.bytes).expect("FAT12 should have been read");
    let want = expected_blocks(&v.necessary_ranges(&used), v.bytes.len());
    assert_eq!(used_set(&map), want);
    let bad_block = (v.cluster_offset(50) / BS) as u64;
    assert!(!want.contains(&bad_block), "test geometry: block shared");
    assert!(!map.is_used(bad_block));
}

/// A BitLocker To Go volume is a readable FAT32 volume to anything that does
/// not know better, and its table covers only the little that is in clear.
#[test]
fn a_fat32_volume_with_a_bitlocker_identifier_is_read_in_full() {
    let spec = FatSpec {
        kind: Kind::Fat32,
        bps: 512,
        spc: 1,
        reserved: 32,
        root_entries: 0,
        nfats: 2,
        clusters: 65600,
        label: true,
    };
    let dir = tempfile::tempdir().unwrap();
    let mut v = build_fat(spec, &[2, 3]);
    assert!(map_of(&dir, &v.bytes).is_some(), "test volume not readable");

    v.bytes[3..11].copy_from_slice(b"MSWIN4.1");
    // 4967d63b-2e29-4ad8-8399-f6a339e3d001
    v.bytes[424..440].copy_from_slice(&[
        0x3B, 0xD6, 0x67, 0x49, 0x29, 0x2E, 0xD8, 0x4A, 0x83, 0x99, 0xF6, 0xA3, 0x39, 0xE3, 0xD0,
        0x01,
    ]);

    assert!(map_of(&dir, &v.bytes).is_none());
}

#[test]
fn fat32_masks_the_reserved_nibble_and_skips_bad_clusters() {
    let spec = FatSpec {
        kind: Kind::Fat32,
        bps: 512,
        spc: 1,
        reserved: 32,
        root_entries: 0,
        nfats: 2,
        clusters: 65600, // FAT32 needs at least 65525
        label: true,
    };
    let used = [2usize, 3, 100, 32000, 65601];
    let dir = tempfile::tempdir().unwrap();
    let mut v = build_fat(spec, &used);
    for copy in 0..2 {
        // Free, but with the reserved top nibble set.
        v.set_entry(copy, 500, 0xF000_0000);
        let bad = v.bad_cluster();
        v.set_entry(copy, 600, bad);
    }
    let (map, _) = map_of(&dir, &v.bytes).expect("FAT32 should have been read");
    let want = expected_blocks(&v.necessary_ranges(&used), v.bytes.len());
    assert_eq!(used_set(&map), want);
    for n in [500usize, 600] {
        let blk = (v.cluster_offset(n) / BS) as u64;
        assert!(!want.contains(&blk), "test geometry: block shared");
        assert!(!map.is_used(blk), "cluster {n} should be free");
    }
}

#[test]
fn fat32_follows_the_active_fat_when_mirroring_is_off() {
    let spec = FatSpec {
        kind: Kind::Fat32,
        bps: 512,
        spc: 1,
        reserved: 32,
        root_entries: 0,
        nfats: 2,
        clusters: 65600,
        label: true,
    };
    let used = [2usize, 3, 100];
    let dir = tempfile::tempdir().unwrap();
    let mut v = build_fat(spec, &used);
    // Mirroring off, FAT 1 active. FAT 0 is stale: it has forgotten cluster
    // 100 and remembers a cluster that FAT 1 knows nothing about.
    put_u16(&mut v.bytes, 40, 0x0081);
    v.set_entry(0, 100, 0);
    let eoc = v.end_of_chain();
    v.set_entry(0, 40000, eoc);

    let (map, _) = map_of(&dir, &v.bytes).expect("FAT32 should have been read");
    let want = expected_blocks(&v.necessary_ranges(&used), v.bytes.len());
    assert_eq!(used_set(&map), want);
}

#[test]
fn a_fat_boot_sector_is_not_a_partition_table() {
    // No label string, and bytes at 446 that parse as a partition entry. A
    // reader that took this for an MBR would back up the wrong place and
    // never look at the real clusters.
    let dir = tempfile::tempdir().unwrap();
    let mut v = build_fat(fat16_spec(false), FAT16_USED);
    v.bytes[446 + 4] = 0x07;
    put_u32(&mut v.bytes, 446 + 8, 2048);
    put_u32(&mut v.bytes, 446 + 12, 4096);
    let p = write(&dir, "vol.img", &v.bytes);
    let mut src = Source::open_path(&p).unwrap();
    assert!(parttable::read(&mut src).unwrap().is_none());
    assert_eq!(fsmap::detect(&mut src).unwrap(), FsKind::Fat);
    let (map, desc) = fsmap::used_map(&mut src, BS as u64).unwrap().unwrap();
    assert_eq!(desc, "FAT");
    let want = expected_blocks(&v.necessary_ranges(FAT16_USED), v.bytes.len());
    assert_eq!(used_set(&map), want);
}

#[test]
fn an_implausible_fat_is_read_in_full() {
    let dir = tempfile::tempdir().unwrap();
    let good = build_fat(fat16_spec(true), FAT16_USED);

    let mut cases: Vec<(&str, Vec<u8>)> = Vec::new();
    let mut v = good.bytes.clone();
    put_u16(&mut v, 11, 0x0300); // sector size not a power of two
    cases.push(("bogus sector size", v));
    let mut v = good.bytes.clone();
    v[13] = 3; // sectors per cluster not a power of two
    cases.push(("bogus cluster size", v));
    let mut v = good.bytes.clone();
    v[16] = 0; // no FATs
    cases.push(("no FATs", v));
    let mut v = good.bytes.clone();
    let at = good.fat_offset(0);
    v[at] = 0x00; // the FAT does not repeat the media byte
    cases.push(("media byte mismatch", v));
    let mut v = good.bytes.clone();
    v.truncate(v.len() / 2); // the file system claims more than there is
    cases.push(("truncated volume", v));

    for (what, bytes) in cases {
        // Still named by its label, but what it says is not trusted.
        let p = write(&dir, "c.img", &bytes);
        assert_eq!(
            fsmap::detect(&mut Source::open_path(&p).unwrap()).unwrap(),
            FsKind::Fat
        );
        assert!(map_of(&dir, &bytes).is_none(), "{what}: map was trusted");
    }

    // And a backup of such a volume reads everything, so nothing is lost.
    let mut bad = good.bytes.clone();
    put_u16(&mut bad, 11, 0x0300);
    let p = write(&dir, "bad.img", &bad);
    let image = dir.path().join("bad.dsna");
    let report = backup(
        p.to_str().unwrap(),
        &image,
        &BackupOptions {
            block_size: BS as u32,
            codec: Codec::Lz4,
            used_blocks_only: true,
            ..Default::default()
        },
        &mut |_: &Progress| true,
    )
    .unwrap();
    assert!(!report.used_blocks_only);
    let out = dir.path().join("bad.out");
    restore(
        &image,
        out.to_str().unwrap(),
        &RestoreOptions::default(),
        &mut |_: &Progress| true,
    )
    .unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), bad, "data was lost");
}

#[test]
fn a_partition_that_could_not_be_mapped_is_reported_as_read_in_full() {
    let dir = tempfile::tempdir().unwrap();
    let good = build_fat(fat16_spec(true), FAT16_USED);
    let mut bad = good.bytes.clone();
    put_u16(&mut bad, 11, 0x0300); // a boot sector that does not add up
    let disk = build_gpt_disk_of(32 * 1024 * 1024, &[(2048, &good.bytes), (30000, &bad)]);
    let p = write(&dir, "disk.img", &disk);
    let mut src = Source::open_path(&p).unwrap();
    let (map, desc) = fsmap::used_map(&mut src, BS as u64).unwrap().unwrap();
    assert_eq!(desc, "GPT disk, 2 partition(s): FAT, FAT (read in full)");
    // The untrusted partition is kept whole.
    let first = 30000 * 512 / BS;
    let last = (30000 * 512 + bad.len() - 1) / BS;
    for b in first..=last {
        assert!(map.is_used(b as u64), "block {b} of the unmapped partition");
    }
}

/// The FAT and the bitmap are read in chunks; the answer must not depend on
/// where the chunk boundaries fall. Production chunks are far larger than any
/// test volume, so the loop is forced to run many times here.
#[test]
fn the_answer_does_not_depend_on_the_read_chunk_size() {
    use dsnap_core::fsmap::{exfat, fat};
    let dir = tempfile::tempdir().unwrap();

    let f16 = build_fat(fat16_spec(true), FAT16_USED);
    let mut f32v = build_fat(
        FatSpec {
            kind: Kind::Fat32,
            bps: 512,
            spc: 1,
            reserved: 32,
            root_entries: 0,
            nfats: 2,
            clusters: 65600,
            label: true,
        },
        &[2, 3, 100, 32000, 65601],
    );
    for copy in 0..2 {
        f32v.set_entry(copy, 500, 0xF000_0000);
    }
    for (name, bytes) in [("fat16", &f16.bytes), ("fat32", &f32v.bytes)] {
        let p = write(&dir, "c.img", bytes);
        let mut src = Source::open_path(&p).unwrap();
        let whole = fat::used_map(&mut src, BS as u64).unwrap().unwrap();
        for chunk in [4u64, 8, 12, 4096, 1 << 16] {
            let m = fat::used_map_chunked(&mut src, BS as u64, chunk)
                .unwrap()
                .unwrap();
            assert_eq!(used_set(&m), used_set(&whole), "{name}, chunk {chunk}");
        }
    }

    let ex = build_exfat(exfat_spec(true), EXFAT_USED);
    let p = write(&dir, "c.img", &ex.bytes);
    let mut src = Source::open_path(&p).unwrap();
    let whole = exfat::used_map(&mut src, BS as u64).unwrap().unwrap();
    for chunk in [1u64, 2, 3, 7, 4096] {
        let m = exfat::used_map_chunked(&mut src, BS as u64, chunk)
            .unwrap()
            .unwrap();
        assert_eq!(used_set(&m), used_set(&whole), "exFAT, chunk {chunk}");
    }
}

fn options() -> BackupOptions {
    BackupOptions {
        block_size: BS as u32,
        codec: Codec::Lz4,
        used_blocks_only: true,
        ..Default::default()
    }
}

#[test]
fn a_fat16_backup_restores_everything_the_file_system_uses() {
    let dir = tempfile::tempdir().unwrap();
    let v = build_fat(fat16_spec(true), FAT16_USED);
    let p = write(&dir, "fat16.img", &v.bytes);
    let image = dir.path().join("fat16.dsna");
    let report = backup(
        p.to_str().unwrap(),
        &image,
        &options(),
        &mut |_: &Progress| true,
    )
    .unwrap();

    assert!(report.used_blocks_only, "free space was not skipped");
    assert_eq!(report.filesystem.as_deref(), Some("FAT"));
    assert!(report.progress.blocks_read < report.progress.blocks_total / 10);

    let out = dir.path().join("restored.img");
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
    let restored = std::fs::read(&out).unwrap();
    assert_eq!(restored.len(), v.bytes.len());
    for (start, len) in v.necessary_ranges(FAT16_USED) {
        assert!(
            restored[start..start + len] == v.bytes[start..start + len],
            "range {start}+{len} differs"
        );
    }
    // Free clusters were skipped, so the rubbish in them did not come back.
    assert_ne!(restored, v.bytes);
}

// ---------------------------------------------------------------------
// exFAT
// ---------------------------------------------------------------------

fn exfat_spec(chained_root: bool) -> ExfatSpec {
    ExfatSpec {
        bps_shift: 9,
        spc_shift: 3, // 4 KiB clusters, one per block
        clusters: 200,
        dirty: false,
        chained_root,
    }
}

const EXFAT_USED: &[usize] = &[6, 7, 50, 199, 201];

#[test]
fn exfat_reads_the_bitmap_not_the_fat() {
    for chained in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let v = build_exfat(exfat_spec(chained), EXFAT_USED);
        let (map, name) = map_of(&dir, &v.bytes).expect("the bitmap should have been read");
        assert_eq!(name, "exFAT");
        let want = expected_blocks(&v.necessary_ranges(EXFAT_USED), v.bytes.len());
        assert_eq!(used_set(&map), want, "chained root directory: {chained}");

        // Bit i is cluster i + 2. Forgetting the +2 lands two blocks off.
        let right = (v.cluster_offset(50) / BS) as u64;
        assert!(map.is_used(right));
        assert!(!map.is_used(right + 2) || want.contains(&(right + 2)));
        assert!(!map.is_used(right - 2) || want.contains(&(right - 2)));

        // The padding between the FAT and the heap is not read.
        assert!(map.used_count() < 20, "read {} blocks", map.used_count());
    }
}

#[test]
fn exfat_keeps_both_boot_regions_with_4k_sectors() {
    let dir = tempfile::tempdir().unwrap();
    let spec = ExfatSpec {
        bps_shift: 12,
        spc_shift: 0,
        clusters: 200,
        dirty: false,
        chained_root: true,
    };
    let v = build_exfat(spec, EXFAT_USED);
    let (map, _) = map_of(&dir, &v.bytes).expect("the bitmap should have been read");
    let want = expected_blocks(&v.necessary_ranges(EXFAT_USED), v.bytes.len());
    assert_eq!(used_set(&map), want);
    // Sectors 0-23 are the main and backup boot regions: 96 KiB.
    for b in 0..24u64 {
        assert!(map.is_used(b), "boot region block {b} dropped");
    }
}

#[test]
fn exfat_keeps_the_backup_boot_region() {
    let dir = tempfile::tempdir().unwrap();
    let v = build_exfat(exfat_spec(false), EXFAT_USED);
    let (map, _) = map_of(&dir, &v.bytes).unwrap();
    // Sectors 12-23 sit in bytes 6144..12288.
    for b in (12 * 512 / BS)..=(24 * 512 - 1) / BS {
        assert!(
            map.is_used(b as u64),
            "backup boot region block {b} dropped"
        );
    }
}

#[test]
fn exfat_that_cannot_be_trusted_is_read_in_full() {
    let dir = tempfile::tempdir().unwrap();
    let mut spec = exfat_spec(false);
    spec.dirty = true;
    let dirty = build_exfat(spec, EXFAT_USED);
    assert!(
        map_of(&dir, &dirty.bytes).is_none(),
        "a dirty volume was trusted"
    );

    // No allocation bitmap entry in the root directory.
    let mut v = build_exfat(exfat_spec(false), EXFAT_USED);
    let at = v.cluster_offset(v.root_cluster);
    v.bytes[at] = 0x00;
    assert!(map_of(&dir, &v.bytes).is_none());

    // A bitmap that is too short for the clusters it describes.
    let mut v = build_exfat(exfat_spec(false), EXFAT_USED);
    let at = v.cluster_offset(v.root_cluster);
    put_u64(&mut v.bytes, at + 24, 3);
    assert!(map_of(&dir, &v.bytes).is_none());

    // A root directory chain that loops.
    let mut v = build_exfat(exfat_spec(true), EXFAT_USED);
    let fat = v.fat_offset;
    put_u32(&mut v.bytes, fat + 5 * 4, 4);
    put_u32(&mut v.bytes, fat + 4 * 4, 5);
    // The second cluster has neither a bitmap entry nor an end marker.
    let at2 = v.cluster_offset(v.root_cluster_2);
    for e in v.bytes[at2..at2 + v.cluster_size].chunks_exact_mut(32) {
        e[0] = 0x83;
    }
    assert!(map_of(&dir, &v.bytes).is_none());
}

#[test]
fn an_exfat_backup_restores_the_boot_regions_and_every_cluster_in_use() {
    let dir = tempfile::tempdir().unwrap();
    let v = build_exfat(exfat_spec(true), EXFAT_USED);
    let p = write(&dir, "exfat.img", &v.bytes);
    let image = dir.path().join("exfat.dsna");
    let report = backup(
        p.to_str().unwrap(),
        &image,
        &options(),
        &mut |_: &Progress| true,
    )
    .unwrap();
    assert!(report.used_blocks_only);
    assert_eq!(report.filesystem.as_deref(), Some("exFAT"));

    let out = dir.path().join("restored.img");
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
    let restored = std::fs::read(&out).unwrap();
    for (start, len) in v.necessary_ranges(EXFAT_USED) {
        assert!(
            restored[start..start + len] == v.bytes[start..start + len],
            "range {start}+{len} differs"
        );
    }
    assert_eq!(
        restored[..12 * 512],
        restored[12 * 512..24 * 512],
        "the backup boot region no longer matches the main one"
    );
    assert_ne!(restored, v.bytes, "free clusters were not skipped");
}

// ---------------------------------------------------------------------
// Inside a partitioned disk
// ---------------------------------------------------------------------

#[test]
fn fat_and_exfat_partitions_are_mapped_inside_a_gpt_disk() {
    let dir = tempfile::tempdir().unwrap();
    let fat = build_fat(fat16_spec(true), FAT16_USED);
    let exfat = build_exfat(exfat_spec(true), EXFAT_USED);
    // The second partition starts mid-block.
    let fat_lba = 2048u64;
    let exfat_lba = 30001u64;
    let disk = build_gpt_disk_of(
        32 * 1024 * 1024,
        &[(fat_lba, &fat.bytes), (exfat_lba, &exfat.bytes)],
    );
    let p = write(&dir, "disk.img", &disk);
    let mut src = Source::open_path(&p).unwrap();
    let (map, desc) = fsmap::used_map(&mut src, BS as u64).unwrap().unwrap();
    assert_eq!(desc, "GPT disk, 2 partition(s): FAT, exFAT");

    // Nothing the file systems need may be missing, wherever the partition
    // happens to start.
    let mut needed = Vec::new();
    for (lba, ranges) in [
        (fat_lba, fat.necessary_ranges(FAT16_USED)),
        (exfat_lba, exfat.necessary_ranges(EXFAT_USED)),
    ] {
        for (start, len) in ranges {
            needed.push((lba as usize * 512 + start, len));
        }
    }
    for b in expected_blocks(&needed, disk.len()) {
        assert!(map.is_used(b), "block {b} is needed but would not be read");
    }
    // And the point of the exercise: most of the disk is not read. Of the
    // 8192 blocks, 256 are the first mebibyte (table and the gap before the
    // first partition) and the rest is a few dozen from the two volumes.
    assert!(map.used_count() < 320, "read {} blocks", map.used_count());

    // A backup of it restores those ranges.
    let image = dir.path().join("disk.dsna");
    backup(
        p.to_str().unwrap(),
        &image,
        &options(),
        &mut |_: &Progress| true,
    )
    .unwrap();
    let out = dir.path().join("restored.img");
    restore(
        &image,
        out.to_str().unwrap(),
        &RestoreOptions::default(),
        &mut |_: &Progress| true,
    )
    .unwrap();
    let restored = std::fs::read(&out).unwrap();
    for (start, len) in needed {
        assert!(restored[start..start + len] == disk[start..start + len]);
    }
}

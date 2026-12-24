//! Tests the NTFS `$Bitmap` reader against a hand-built NTFS volume.
//!
//! `mkntfs` is not available everywhere, and reading a real NTFS volume
//! needs administrator rights, so the volume is constructed here: a boot
//! sector, an MFT holding records 0 (`$MFT`) and 6 (`$Bitmap`) with proper
//! update-sequence fixups and data runs, and a cluster bitmap. That covers
//! every step the parser actually performs.

mod common;

use common::*;
use dsnap_core::backup::{backup, BackupOptions, Progress};
use dsnap_core::codec::Codec;
use dsnap_core::fsmap::{self, FsKind};
use dsnap_core::restore::{restore, RestoreOptions};
use dsnap_core::source::Source;

#[test]
fn detects_ntfs() {
    let dir = tempfile::tempdir().unwrap();
    let p = write_volume(dir.path());
    let mut src = Source::open_path(&p).unwrap();
    assert_eq!(fsmap::detect(&mut src).unwrap(), FsKind::Ntfs);
}

#[test]
fn reads_the_cluster_bitmap_and_maps_it_to_blocks() {
    let dir = tempfile::tempdir().unwrap();
    let p = write_volume(dir.path());
    let mut src = Source::open_path(&p).unwrap();

    let block_size = 64 * 1024u64; // 16 clusters per block
    let (map, kind) = fsmap::used_map(&mut src, block_size)
        .unwrap()
        .expect("the NTFS bitmap should have been read");
    assert_eq!(kind, "NTFS");

    // 1 MiB / 64 KiB = 16 blocks.
    assert_eq!(map.block_count(), 16);

    // Clusters 0 and 4-7 fall in block 0, cluster 20 in block 1,
    // clusters 100-101 in block 6. Block 15 is always kept.
    let expected: Vec<u64> = vec![0, 1, 6, 15];
    let got: Vec<u64> = (0..16).filter(|&b| map.is_used(b)).collect();
    assert_eq!(got, expected, "wrong set of used blocks");
}

#[test]
fn a_used_blocks_only_backup_skips_the_free_space() {
    let dir = tempfile::tempdir().unwrap();
    let p = write_volume(dir.path());
    let image = dir.path().join("ntfs.dsna");

    let opts = BackupOptions {
        block_size: 64 * 1024,
        codec: Codec::Lz4,
        used_blocks_only: true,
        ..Default::default()
    };
    let report = backup(p.to_str().unwrap(), &image, &opts, &mut |_: &Progress| true).unwrap();

    assert!(report.used_blocks_only, "free space was not skipped");
    assert_eq!(report.filesystem.as_deref(), Some("NTFS"));
    assert_eq!(report.progress.blocks_total, 16);
    assert_eq!(report.progress.blocks_read, 4);
    assert_eq!(report.progress.blocks_unallocated, 12);

    // The restored volume matches the original everywhere the file system
    // said data lived; free clusters come back as zeros, which is exactly
    // what they already were here.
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
    assert_eq!(
        std::fs::read(&out).unwrap(),
        std::fs::read(&p).unwrap(),
        "restored volume differs from the original"
    );
}

#[test]
fn a_restore_leaves_free_space_alone_unless_asked() {
    let dir = tempfile::tempdir().unwrap();
    let p = write_volume(dir.path());
    let image = dir.path().join("ntfs.dsna");
    let block = 64 * 1024usize;
    backup(
        p.to_str().unwrap(),
        &image,
        &BackupOptions {
            block_size: block as u32,
            codec: Codec::Lz4,
            used_blocks_only: true,
            ..Default::default()
        },
        &mut |_: &Progress| true,
    )
    .unwrap();
    let original = std::fs::read(&p).unwrap();
    let out = dir.path().join("restored.img");

    for write_free in [false, true] {
        std::fs::write(&out, vec![0xEE; original.len()]).unwrap();
        let report = restore(
            &image,
            out.to_str().unwrap(),
            &RestoreOptions {
                write_free,
                ..Default::default()
            },
            &mut |_: &Progress| true,
        )
        .unwrap();
        let restored = std::fs::read(&out).unwrap();

        if write_free {
            assert_eq!(report.blocks_skipped, 0);
            assert_eq!(restored, original);
            continue;
        }
        assert_eq!(report.blocks_skipped, 12);
        for (i, got) in restored.chunks(block).enumerate() {
            if [0, 1, 6, 15].contains(&i) {
                assert!(got == &original[i * block..][..block], "used block {i}");
            } else {
                assert!(got.iter().all(|&b| b == 0xEE), "free block {i} was written");
            }
        }
    }
}

#[test]
fn a_fragmented_mft_is_followed() {
    // Record 6 must be reachable even when $MFT's own data runs are not a
    // single extent. Here the MFT is described by two runs, and record 6
    // lives in the second one.
    let dir = tempfile::tempdir().unwrap();
    let mut v = build_ntfs_volume();

    // Rebuild record 0 with a two-extent run list: 1 cluster at LCN 4,
    // then 3 clusters at LCN 40. Record 6 lives at MFT byte offset 6144,
    // which is past the first extent and therefore only reachable by
    // following the run list.
    let mut r = mft_record(MFT_LCN as u64, 1, (MFT_CLUSTERS * CLUSTER) as u64);
    {
        let at = 56usize;
        let rl = at + 0x40;
        // 1 cluster at +4, then 3 clusters at +36 (absolute LCN 40).
        r[rl] = 0x11;
        r[rl + 1] = 1;
        r[rl + 2] = 4;
        r[rl + 3] = 0x11;
        r[rl + 4] = 3;
        r[rl + 5] = 36;
        r[rl + 6] = 0x00;
        put_u64(&mut r, at + 0x18, 3); // last VCN

        // Redo the fixups, since the bytes changed.
        let usa_off = 48usize;
        let usa_count = MFT_RECORD_SIZE / SECTOR + 1;
        let usn: u16 = 0xBEEF;
        put_u16(&mut r, usa_off, usn);
        for i in 1..usa_count {
            let end = i * SECTOR;
            // The record was built with the USN already parked; restore the
            // real bytes first so we do not save the USN as data.
            let real = [r[usa_off + i * 2], r[usa_off + i * 2 + 1]];
            r[end - 2] = real[0];
            r[end - 1] = real[1];
            let saved = [r[end - 2], r[end - 1]];
            r[usa_off + i * 2] = saved[0];
            r[usa_off + i * 2 + 1] = saved[1];
            put_u16(&mut r, end - 2, usn);
        }
    }
    let mft_base = MFT_LCN * CLUSTER;
    v[mft_base..mft_base + MFT_RECORD_SIZE].copy_from_slice(&r);

    // Record 6 sits at MFT byte offset 6144, i.e. 2048 bytes into the
    // second extent, which begins at cluster 40.
    let bitmap_bytes = TOTAL_CLUSTERS.div_ceil(8) as u64;
    let rec6 = mft_record(BITMAP_LCN as u64, 1, bitmap_bytes);
    let second_extent = 40 * CLUSTER;
    let within = 6 * MFT_RECORD_SIZE - CLUSTER; // offset inside extent 2
    v[second_extent + within..second_extent + within + MFT_RECORD_SIZE].copy_from_slice(&rec6);

    let p = dir.path().join("frag.img");
    std::fs::write(&p, &v).unwrap();

    let mut src = Source::open_path(&p).unwrap();
    let (map, _) = fsmap::used_map(&mut src, 64 * 1024)
        .unwrap()
        .expect("the bitmap should be reachable through a fragmented MFT");
    let got: Vec<u64> = (0..16).filter(|&b| map.is_used(b)).collect();
    assert_eq!(got, vec![0, 1, 6, 15]);
}

#[test]
fn compare_ignores_what_deleted_files_left_in_free_clusters() {
    // The situation on every volume that has ever had a file deleted: the
    // cluster is free, so the backup stores it as a zero/unallocated block,
    // but the volume still holds the old contents. `compare` must not call
    // that a difference, or it would raise a false alarm every time.
    let dir = tempfile::tempdir().unwrap();
    let p = write_volume(dir.path());
    let image = dir.path().join("ntfs.dsna");

    let opts = BackupOptions {
        block_size: 64 * 1024,
        codec: Codec::Lz4,
        used_blocks_only: true,
        ..Default::default()
    };
    backup(p.to_str().unwrap(), &image, &opts, &mut |_: &Progress| true).unwrap();

    // Write junk into cluster 200, which the bitmap marks free, after the
    // backup was taken. Block 12 (clusters 192-207) holds it.
    let mut v = std::fs::read(&p).unwrap();
    for (i, x) in v[200 * CLUSTER..201 * CLUSTER].iter_mut().enumerate() {
        *x = ((i * 7 + 3) % 256) as u8;
    }
    std::fs::write(&p, &v).unwrap();

    let report = dsnap_core::verify::compare_with_source(
        &image,
        p.to_str().unwrap(),
        None,
        None,
        &mut |_: &Progress| true,
    )
    .unwrap();

    assert!(
        report.is_identical(),
        "free-cluster junk was reported as a difference: {report:?}"
    );
    assert_eq!(report.blocks_compared, 4);
    assert_eq!(report.blocks_free, 12, "free blocks were not counted");

    // A change inside a block the backup actually captured must still be
    // caught, otherwise the test above would pass for the wrong reason.
    for (i, x) in v[100 * CLUSTER..101 * CLUSTER].iter_mut().enumerate() {
        *x = ((i * 11 + 5) % 256) as u8;
    }
    std::fs::write(&p, &v).unwrap();
    let report = dsnap_core::verify::compare_with_source(
        &image,
        p.to_str().unwrap(),
        None,
        None,
        &mut |_: &Progress| true,
    )
    .unwrap();
    assert!(!report.is_identical(), "a real change went unnoticed");
    assert_eq!(report.differing_blocks.len(), 1);
}

#[test]
fn a_gpt_disk_is_read_partition_by_partition() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("disk.img");
    std::fs::write(&p, build_gpt_disk()).unwrap();
    let mut src = Source::open_path(&p).unwrap();

    let block_size = 64 * 1024u64;
    let (map, desc) = fsmap::used_map(&mut src, block_size)
        .unwrap()
        .expect("the partition table should have been read");
    assert_eq!(desc, "GPT disk, 2 partition(s): NTFS, NTFS");

    let used: Vec<u64> = (0..map.block_count()).filter(|&b| map.is_used(b)).collect();

    // Blocks 0-15 are the first mebibyte: protective MBR, header, entry
    // array and the alignment gap. Then each partition contributes the same
    // four blocks the single-volume test checks (0, 1, 6, 15), shifted to
    // where the partition sits. Block 511 is the backup header.
    let mut expected: Vec<u64> = (0..16).collect();
    for base in [PART1_LBA, PART2_LBA] {
        let first = base * SECTOR as u64 / block_size;
        expected.extend([first, first + 1, first + 6, first + 15]);
    }
    expected.push(map.block_count() - 1);
    expected.sort_unstable();
    expected.dedup();
    assert_eq!(used, expected, "wrong set of used blocks on the disk");

    // The point of all this: the unpartitioned space is never read. The
    // disk is 512 blocks; only 25 of them matter.
    assert_eq!(map.used_count(), 25);
    assert_eq!(map.block_count(), 512);
}

#[test]
fn a_whole_disk_backup_skips_the_unpartitioned_space() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("disk.img");
    std::fs::write(&p, build_gpt_disk()).unwrap();
    let image = dir.path().join("disk.dsna");

    let opts = BackupOptions {
        block_size: 64 * 1024,
        codec: Codec::Lz4,
        used_blocks_only: true,
        ..Default::default()
    };
    let report = backup(p.to_str().unwrap(), &image, &opts, &mut |_: &Progress| true).unwrap();

    assert!(report.used_blocks_only);
    assert_eq!(
        report.filesystem.as_deref(),
        Some("GPT disk, 2 partition(s): NTFS, NTFS")
    );
    assert_eq!(report.progress.blocks_total, 512);
    assert_eq!(report.progress.blocks_read, 25, "read more than it had to");
    assert_eq!(report.progress.blocks_unallocated, 512 - 25);

    // And it still restores to the same bytes everywhere the disk had any.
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
    assert_eq!(
        std::fs::read(&out).unwrap(),
        std::fs::read(&p).unwrap(),
        "restored disk differs from the original"
    );
}

/// With the primary header damaged the backup copy at the end of the disk
/// has to carry the day, or the whole disk would be read blindly.
#[test]
fn a_damaged_primary_gpt_falls_back_to_the_backup() {
    let dir = tempfile::tempdir().unwrap();
    let mut d = build_gpt_disk();
    // Corrupt one byte of the primary header, leaving its signature intact
    // so only the CRC can catch it.
    d[SECTOR + 40] ^= 0xFF;
    let p = dir.path().join("disk.img");
    std::fs::write(&p, &d).unwrap();
    let mut src = Source::open_path(&p).unwrap();

    let (map, desc) = fsmap::used_map(&mut src, 64 * 1024)
        .unwrap()
        .expect("the backup header should have been used");
    assert_eq!(desc, "GPT disk, 2 partition(s): NTFS, NTFS");
    assert_eq!(map.used_count(), 25);
}

fn map_of(volume: &[u8]) -> Option<(fsmap::UsedMap, String)> {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("v.img");
    std::fs::write(&p, volume).unwrap();
    fsmap::used_map(&mut Source::open_path(&p).unwrap(), 65536).unwrap()
}

fn put_record(v: &mut [u8], n: usize, record: &[u8]) {
    let at = MFT_LCN * CLUSTER + n * MFT_RECORD_SIZE;
    v[at..at + MFT_RECORD_SIZE].copy_from_slice(record);
}

/// What is not known of the bitmap must not pass for free space.
#[test]
fn a_bitmap_that_is_not_all_there_is_not_used() {
    // Shorter than the volume needs.
    let needed = TOTAL_CLUSTERS.div_ceil(8) as u64;
    let mut v = build_ntfs_volume();
    assert!(map_of(&v).is_some());
    put_record(&mut v, 6, &mft_record(BITMAP_LCN as u64, 1, needed - 1));
    assert!(map_of(&v).is_none());

    // Its extents go on in another record: with a volume of 40000 clusters
    // the bitmap needs two clusters, and the base record knows of one.
    let clusters = 40_000usize;
    let mut v = build_ntfs_volume();
    v.resize(clusters * CLUSTER, 0);
    v[0x28..0x30].copy_from_slice(&((clusters * SECTORS_PER_CLUSTER) as u64).to_le_bytes());
    put_record(&mut v, 6, &mft_record(BITMAP_LCN as u64, 1, 5000));
    assert!(map_of(&v).is_none());
    put_record(&mut v, 6, &mft_record(BITMAP_LCN as u64, 2, 5000));
    assert!(map_of(&v).is_some());
}

/// After a crash the bitmap may lag behind; an idle volume is then read whole.
#[test]
fn a_volume_that_was_not_shut_down_cleanly_is_read_whole() {
    let dir = tempfile::tempdir().unwrap();
    const LOG: usize = 0x40;
    let restart = |lsn: u64, in_use: u16, flags: u16| {
        let mut p = vec![0u8; 4096];
        p[..4].copy_from_slice(b"RSTR");
        p[0x10..0x14].copy_from_slice(&4096u32.to_le_bytes());
        p[0x18..0x1A].copy_from_slice(&0x30u16.to_le_bytes());
        p[0x30..0x38].copy_from_slice(&lsn.to_le_bytes());
        p[0x3C..0x3E].copy_from_slice(&in_use.to_le_bytes());
        p[0x3E..0x40].copy_from_slice(&flags.to_le_bytes());
        p
    };
    let empty = vec![0xFF; 4096];
    for (pages, whole) in [
        ([empty.clone(), empty.clone()], false),
        ([restart(5, 0, 0), restart(4, 0, 2)], true),
        ([restart(5, 0, 0), restart(6, 0, 2)], false),
        ([restart(5, 0xFFFF, 0), restart(4, 0, 0)], false),
        ([empty, restart(4, 0, 0)], true),
    ] {
        let mut v = build_ntfs_volume();
        put_record(&mut v, 2, &mft_record(LOG as u64, 2, 8192));
        v[LOG * CLUSTER..(LOG + 2) * CLUSTER].copy_from_slice(&pages.concat());
        // Written, but the bitmap does not know yet.
        v[150 * CLUSTER..151 * CLUSTER].fill(0x77);
        for disk in [false, true] {
            let bytes = if disk {
                build_gpt_disk_of(4 << 20, &[(2048, &v)])
            } else {
                v.clone()
            };
            let p = dir.path().join("src.img");
            std::fs::write(&p, &bytes).unwrap();
            let image = dir.path().join("i.dsna");
            let opts = BackupOptions {
                block_size: 65536,
                ..Default::default()
            };
            let r = backup(p.to_str().unwrap(), &image, &opts, &mut |_: &Progress| true).unwrap();
            assert_eq!(
                r.warnings.iter().any(|w| w.contains("not shut down")),
                whole
            );
            let out = dir.path().join("out.img");
            let _ = std::fs::remove_file(&out);
            restore(
                &image,
                out.to_str().unwrap(),
                &RestoreOptions::default(),
                &mut |_: &Progress| true,
            )
            .unwrap();
            assert_eq!(std::fs::read(&out).unwrap() == bytes, whole);
        }
    }
}

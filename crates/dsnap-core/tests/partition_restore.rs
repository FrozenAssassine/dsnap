//! Restoring out of a whole-disk image: one partition, the table alone, and
//! the disk onto one of another size.
//!
//! Targets are files. Where a test cares about what a restore leaves alone,
//! the target is filled with a marker byte first.

mod common;

use common::*;
use dsnap_core::backup::{backup, BackupOptions, Progress};
use dsnap_core::fsmap::{parttable, ReadAt};
use dsnap_core::image::ImageReader;
use dsnap_core::partitions;
use dsnap_core::restore::{restore, RestoreOptions, RestoreReport, RestoreScope};
use dsnap_core::source::Source;
use std::path::{Path, PathBuf};

const MIB: usize = 1 << 20;
const MARK: u8 = 0x5A;
/// Where the volume keeps data of its own, and where its backup boot sector is.
const DATA_AT: usize = 100 * CLUSTER;
const BACKUP_AT: usize = VOLUME_BYTES;

/// The synthetic NTFS volume, told apart by `tag`, recording `hidden` as its
/// first sector, in a partition of `size` bytes.
fn volume(tag: u8, hidden: u64, size: usize) -> Vec<u8> {
    let mut v = build_ntfs_volume();
    put_u32(&mut v, 0x1C, hidden as u32);
    v[DATA_AT..DATA_AT + 2 * CLUSTER].fill(tag);
    v.resize(size, 0);
    if size > VOLUME_BYTES {
        let boot = v[..SECTOR].to_vec();
        v[BACKUP_AT..BACKUP_AT + SECTOR].copy_from_slice(&boot);
    }
    v
}

fn lba(mib: usize) -> u64 {
    (mib * MIB / SECTOR) as u64
}

/// A 32 MiB GPT disk: a system volume, a data volume in a partition four times
/// its size, and a volume near the end, as a recovery partition lies.
fn gpt_disk() -> Vec<u8> {
    let a = volume(0xA1, lba(1), MIB);
    let b = volume(0xB2, lba(4), 4 * MIB);
    let c = volume(0xC3, lba(24), 2 * MIB);
    build_gpt_disk_of(32 * MIB, &[(lba(1), &a), (lba(4), &b), (lba(24), &c)])
}

fn quiet(_: &Progress) -> bool {
    true
}

fn put(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, bytes).unwrap();
    p
}

/// Back `disk` up and return the image.
fn image_of(dir: &Path, disk: &[u8], block: u32) -> PathBuf {
    let src = put(dir, "source.img", disk);
    let image = dir.join("disk.dsna");
    backup(
        src.to_str().unwrap(),
        &image,
        &BackupOptions {
            block_size: block,
            ..Default::default()
        },
        &mut quiet,
    )
    .unwrap();
    image
}

fn options(scope: RestoreScope) -> RestoreOptions {
    RestoreOptions {
        verify_blocks: true,
        scope,
        ..Default::default()
    }
}

fn fit(grow: Option<u32>) -> RestoreOptions {
    RestoreOptions {
        fit: true,
        grow,
        ..options(RestoreScope::Image)
    }
}

fn run(image: &Path, target: &Path, opts: &RestoreOptions) -> dsnap_core::Result<RestoreReport> {
    restore(image, target.to_str().unwrap(), opts, &mut quiet)
}

/// The refusal, with the proof that the target was left as it was.
fn refused(image: &Path, target: &Path, opts: &RestoreOptions) -> String {
    let before = std::fs::read(target).ok();
    let err = run(image, target, opts).expect_err("this should have been refused");
    assert_eq!(std::fs::read(target).ok(), before, "the target was changed");
    err.to_string()
}

fn table(path: &Path) -> parttable::PartitionTable {
    parttable::read(&mut Source::open_path(path).unwrap())
        .unwrap()
        .expect("a partition table")
}

/// Start and length of each partition, in MiB where they are whole ones.
fn places(path: &Path) -> Vec<(u32, u64, u64)> {
    let mut v: Vec<_> = table(path)
        .partitions
        .iter()
        .map(|p| (p.number, p.start, p.len))
        .collect();
    v.sort_by_key(|&(_, start, _)| start);
    v
}

/// Equality of two large buffers, with a message a person can read.
fn same(got: &[u8], want: &[u8], what: &str) {
    assert_eq!(got.len(), want.len(), "length of {what}");
    let differ: Vec<usize> = (0..got.len()).filter(|&i| got[i] != want[i]).collect();
    if let Some(&first) = differ.first() {
        panic!(
            "{what}: {} bytes differ, from {first} to {}: got {:#x}, want {:#x}",
            differ.len(),
            differ.last().unwrap(),
            got[first],
            want[first]
        );
    }
}

/// The clusters the volume has in use arrived. (Free ones are not written.)
fn assert_used_clusters(got: &[u8], want: &[u8]) {
    for &c in USED_CLUSTERS {
        let range = c * CLUSTER..(c + 1) * CLUSTER;
        same(&got[range.clone()], &want[range], &format!("cluster {c}"));
    }
}

fn mib(n: usize) -> u64 {
    (n * MIB) as u64
}

/// The volume with `tag` sits at `at`: its data, and its boot sector with the
/// start it now has.
fn assert_volume(disk: &[u8], at: usize, tag: u8, hidden: u64) {
    assert_eq!(&disk[at + 3..at + 7], b"NTFS", "boot sector at {at}");
    assert!(
        disk[at + DATA_AT..at + DATA_AT + 2 * CLUSTER]
            .iter()
            .all(|&b| b == tag),
        "data of volume {tag:#x} at {at}"
    );
    assert_eq!(
        u32::from_le_bytes(disk[at + 0x1C..at + 0x20].try_into().unwrap()) as u64,
        hidden,
        "hidden sectors of volume {tag:#x}"
    );
}

// ---------------------------------------------------------------------
// Listing
// ---------------------------------------------------------------------

#[test]
fn the_partitions_of_an_image_are_listed() {
    let dir = tempfile::tempdir().unwrap();
    let image = image_of(dir.path(), &gpt_disk(), 64 * 1024);
    let disk = partitions::list(&mut ImageReader::open(&image, None).unwrap()).unwrap();
    assert_eq!(disk.style, "GPT disk");
    assert_eq!(disk.size, mib(32));
    assert_eq!(disk.sector_size, 512);
    let got: Vec<_> = disk
        .partitions
        .iter()
        .map(|p| (p.number, p.start, p.len, p.filesystem.as_str()))
        .collect();
    assert_eq!(
        got,
        [
            (1, mib(1), mib(1), "NTFS"),
            (2, mib(4), mib(4), "NTFS"),
            (3, mib(24), mib(2), "NTFS"),
        ]
    );
    assert_eq!(disk.partitions[0].type_name, "Windows basic data");
    // What the file system declares, backup boot sector included.
    assert_eq!(disk.partitions[1].fs_size, Some(mib(1) + 512));
    assert!(disk.partitions[1].captured > 0 && disk.partitions[1].captured < mib(4));
}

#[test]
fn logical_partitions_are_numbered_from_five() {
    let dir = tempfile::tempdir().unwrap();
    let image = image_of(dir.path(), &build_mbr_disk(), 64 * 1024);
    let disk = partitions::list(&mut ImageReader::open(&image, None).unwrap()).unwrap();
    let got: Vec<_> = disk
        .partitions
        .iter()
        .map(|p| (p.number, p.logical, p.start / SECTOR as u64))
        .collect();
    assert_eq!(
        got,
        [
            (1, false, MBR_PRIMARY_LBA),
            (5, true, MBR_LOGICAL1_LBA),
            (6, true, MBR_LOGICAL2_LBA),
        ]
    );
}

#[test]
fn an_image_of_a_single_volume_has_no_partitions() {
    let dir = tempfile::tempdir().unwrap();
    let image = image_of(dir.path(), &build_ntfs_volume(), 64 * 1024);
    let err = partitions::list(&mut ImageReader::open(&image, None).unwrap()).unwrap_err();
    assert!(
        err.to_string().contains("no readable partition table"),
        "{err}"
    );

    let target = dir.path().join("out.img");
    for opts in [
        options(RestoreScope::Partition(1)),
        options(RestoreScope::Table),
        fit(None),
    ] {
        let err = refused(&image, &target, &opts);
        assert!(err.contains("no readable partition table"), "{err}");
    }
    assert!(!target.exists());
}

// ---------------------------------------------------------------------
// One partition
// ---------------------------------------------------------------------

#[test]
fn one_partition_is_restored_on_its_own() {
    for block in [64 * 1024u32, 1024 * 1024] {
        let dir = tempfile::tempdir().unwrap();
        let disk = gpt_disk();
        let image = image_of(dir.path(), &disk, block);
        for (number, at, len) in [(1, 1, 1), (2, 4, 4), (3, 24, 2)] {
            // A new file: free space is not written, so anything already
            // there would stay.
            let target = dir.path().join(format!("part{number}.img"));
            let report = run(&image, &target, &options(RestoreScope::Partition(number))).unwrap();
            assert_eq!(report.source_size, mib(len));
            let got = std::fs::read(&target).unwrap();
            // A file is given the size of the partition.
            assert_eq!(got.len(), len * MIB);
            same(
                &got,
                &disk[at * MIB..(at + len) * MIB],
                &format!("partition {number}"),
            );
        }
    }
}

/// Like a whole image: a file that already holds something is given the size
/// of the partition, and what the file system has free is not written.
#[test]
fn an_existing_file_is_resized_and_its_free_space_left() {
    let dir = tempfile::tempdir().unwrap();
    let disk = gpt_disk();
    let image = image_of(dir.path(), &disk, 64 * 1024);
    for old in [MIB / 2, 9 * MIB] {
        let target = put(dir.path(), "part.img", &vec![MARK; old]);
        run(&image, &target, &options(RestoreScope::Partition(2))).unwrap();
        let got = std::fs::read(&target).unwrap();
        assert_eq!(got.len(), 4 * MIB);
        assert_used_clusters(&got, &disk[4 * MIB..]);
        // Both ends are written although nothing is in use there: that is
        // where an earlier file system leaves its copies.
        assert!(got[4 * MIB - 64 * 1024..].iter().all(|&b| b == 0));
        if old > 4 * MIB {
            assert_eq!(got[2 * MIB], MARK, "free space was written");
        }
    }
}

/// Partitions that start in the middle of a block, two of them in the same
/// one: each gets its own bytes and nothing of the neighbour.
#[test]
fn a_partition_need_not_lie_on_block_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let a = volume(0x11, 2111, MIB);
    let b = volume(0x22, 2111 + 2048, MIB);
    let disk = build_gpt_disk_of(8 * MIB, &[(2111, &a), (2111 + 2048, &b)]);
    let image = image_of(dir.path(), &disk, 1024 * 1024);
    for (number, want) in [(1, &a), (2, &b)] {
        let target = dir.path().join(format!("p{number}.img"));
        run(&image, &target, &options(RestoreScope::Partition(number))).unwrap();
        same(
            &std::fs::read(&target).unwrap(),
            want,
            &format!("partition {number}"),
        );
    }
}

#[test]
fn a_logical_partition_is_restored_on_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let disk = build_mbr_disk();
    let image = image_of(dir.path(), &disk, 64 * 1024);
    let target = dir.path().join("p6.img");
    run(&image, &target, &options(RestoreScope::Partition(6))).unwrap();
    let at = MBR_LOGICAL2_LBA as usize * SECTOR;
    same(
        &std::fs::read(target).unwrap(),
        &disk[at..at + VOLUME_BYTES],
        "partition 6",
    );
}

#[test]
fn a_partition_out_of_a_differential_encrypted_split_image() {
    let dir = tempfile::tempdir().unwrap();
    let mut disk = gpt_disk();
    let src = put(dir.path(), "source.img", &disk);
    let password = Some("pw".to_string());
    let full = dir.path().join("full.dsna");
    let opts = BackupOptions {
        block_size: 64 * 1024,
        password: password.clone(),
        ..Default::default()
    };
    backup(src.to_str().unwrap(), &full, &opts, &mut quiet).unwrap();

    let at = 4 * MIB + DATA_AT;
    disk[at..at + CLUSTER].fill(0xEE);
    std::fs::write(&src, &disk).unwrap();
    let diff = dir.path().join("diff.dsna");
    backup(
        src.to_str().unwrap(),
        &diff,
        &BackupOptions {
            parent: Some(dsnap_core::backup::ParentSource::Image(full.clone())),
            split_size: Some(1024 * 1024),
            ..opts
        },
        &mut quiet,
    )
    .unwrap();

    let target = dir.path().join("p2.img");
    let mut opts = options(RestoreScope::Partition(2));
    opts.password = password;
    assert!(refused(&diff, &target, &opts).contains("parent"));
    opts.parent = Some(full);
    run(&diff, &target, &opts).unwrap();
    same(
        &std::fs::read(target).unwrap(),
        &disk[4 * MIB..8 * MIB],
        "partition 2",
    );
}

#[test]
fn what_cannot_be_taken_out_is_refused_before_the_target_is_touched() {
    let dir = tempfile::tempdir().unwrap();
    let image = image_of(dir.path(), &gpt_disk(), 64 * 1024);
    let target = put(dir.path(), "t.img", &[MARK; 4096]);

    let err = refused(&image, &target, &options(RestoreScope::Partition(4)));
    assert!(
        err.contains("no partition 4") && err.contains("1, 2, 3"),
        "{err}"
    );

    // A whole disk is no place for one partition. Nothing is opened: there is
    // no such disk.
    #[cfg(windows)]
    let disks = [r"\\.\PhysicalDrive999", "HD1000"];
    #[cfg(unix)]
    let disks = ["/dev/sdzz"];
    for disk in disks {
        let err = run(
            &image,
            Path::new(disk),
            &options(RestoreScope::Partition(1)),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("is a whole disk"), "{err}");
    }

    // A dynamic disk's volumes do not follow its table.
    let vol = build_ntfs_volume();
    let ldm = build_gpt_disk_typed(8 * MIB, &[(lba(1), &vol, GUID_LDM_DATA)]);
    let dir = tempfile::tempdir().unwrap();
    let image = image_of(dir.path(), &ldm, 64 * 1024);
    let err = refused(&image, &target, &options(RestoreScope::Partition(1)));
    assert!(err.contains("dynamic disk"), "{err}");
    let err = refused(&image, &target, &fit(None));
    assert!(err.contains("dynamic disk"), "{err}");
}

#[test]
fn options_that_do_not_go_together_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let image = image_of(dir.path(), &gpt_disk(), 64 * 1024);
    let target = put(dir.path(), "t.img", &[MARK; 4096]);
    let opts = RestoreOptions {
        fit: true,
        ..options(RestoreScope::Partition(1))
    };
    assert!(refused(&image, &target, &opts).contains("whole disk"));
    let opts = RestoreOptions {
        grow: Some(1),
        ..options(RestoreScope::Image)
    };
    assert!(refused(&image, &target, &opts).contains("goes with fitting"));
}

// ---------------------------------------------------------------------
// The table alone
// ---------------------------------------------------------------------

/// The sectors of the table, and nothing else, differ from the marker.
fn assert_only_table(got: &[u8], want: &[u8], ranges: &[(usize, usize)]) {
    assert_eq!(got.len(), want.len());
    for sector in 0..got.len() / SECTOR {
        let at = sector * SECTOR;
        let s = &got[at..at + SECTOR];
        if ranges.iter().any(|&(a, n)| sector >= a && sector < a + n) {
            assert_eq!(s, &want[at..at + SECTOR], "table sector {sector}");
        } else {
            assert!(s.iter().all(|&b| b == MARK), "sector {sector} was written");
        }
    }
}

#[test]
fn a_gpt_is_written_back_without_the_contents() {
    let dir = tempfile::tempdir().unwrap();
    let disk = gpt_disk();
    let image = image_of(dir.path(), &disk, 64 * 1024);
    let target = put(dir.path(), "t.img", &vec![MARK; disk.len()]);
    run(&image, &target, &options(RestoreScope::Table)).unwrap();
    let sectors = disk.len() / SECTOR;
    assert_only_table(
        &std::fs::read(&target).unwrap(),
        &disk,
        &[(0, 34), (sectors - 33, 33)],
    );
}

#[test]
fn an_mbr_and_its_extended_boot_records_are_written_back() {
    let dir = tempfile::tempdir().unwrap();
    let disk = build_mbr_disk();
    let image = image_of(dir.path(), &disk, 64 * 1024);
    let target = put(dir.path(), "t.img", &vec![MARK; disk.len()]);
    run(&image, &target, &options(RestoreScope::Table)).unwrap();
    let got = std::fs::read(&target).unwrap();
    assert_only_table(
        &got,
        &disk,
        &[
            (0, 1),
            (MBR_EBR1_LBA as usize, 1),
            (MBR_EBR2_LBA as usize, 1),
        ],
    );
}

/// An MBR table written onto a disk that had a GPT must not leave the old one
/// to be found.
#[test]
fn an_old_gpt_does_not_survive_under_an_mbr() {
    let dir = tempfile::tempdir().unwrap();
    let disk = build_mbr_disk();
    let image = image_of(dir.path(), &disk, 64 * 1024);
    let target = put(dir.path(), "t.img", &gpt_disk());
    for opts in [options(RestoreScope::Table), fit(None)] {
        std::fs::write(&target, gpt_disk()).unwrap();
        run(&image, &target, &opts).unwrap();
        let got = std::fs::read(&target).unwrap();
        assert_ne!(&got[SECTOR..SECTOR + 8], b"EFI PART");
        assert_ne!(&got[got.len() - SECTOR..][..8], b"EFI PART");
    }
}

#[test]
fn a_table_is_adjusted_to_a_disk_of_another_size() {
    let dir = tempfile::tempdir().unwrap();
    let disk = gpt_disk();
    let image = image_of(dir.path(), &disk, 64 * 1024);
    for size in [27 * MIB, 64 * MIB] {
        let target = put(dir.path(), "t.img", &vec![MARK; size]);
        run(&image, &target, &options(RestoreScope::Table)).unwrap();
        assert_eq!(places(&target), places(&dir.path().join("source.img")));
        // The backup copy is at the new end: with the primary header gone the
        // table is still there.
        let mut got = std::fs::read(&target).unwrap();
        assert_eq!(got.len(), size);
        assert_eq!(&got[size - SECTOR..][..8], b"EFI PART");
        got[SECTOR..2 * SECTOR].fill(0);
        std::fs::write(&target, &got).unwrap();
        assert_eq!(places(&target).len(), 3);
    }

    let target = put(dir.path(), "t.img", &vec![MARK; 20 * MIB]);
    let err = refused(&image, &target, &options(RestoreScope::Table));
    assert!(err.contains("partition 3"), "{err}");
}

#[test]
fn a_table_goes_into_a_new_file_of_the_size_of_the_disk() {
    let dir = tempfile::tempdir().unwrap();
    let image = image_of(dir.path(), &gpt_disk(), 64 * 1024);
    let target = dir.path().join("new.img");
    run(&image, &target, &options(RestoreScope::Table)).unwrap();
    assert_eq!(std::fs::metadata(&target).unwrap().len(), mib(32));
    assert_eq!(places(&target).len(), 3);
}

/// Windows only: on Linux a device is recognised by what it is, not by its
/// name, and a test has no partition device of its own.
#[cfg(windows)]
#[test]
fn a_partition_table_does_not_go_onto_a_volume() {
    let dir = tempfile::tempdir().unwrap();
    let image = image_of(dir.path(), &gpt_disk(), 64 * 1024);
    let volume = r"\\.\Q:";
    for opts in [options(RestoreScope::Table), fit(None)] {
        let err = run(&image, Path::new(volume), &opts)
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a whole disk"), "{err}");
    }
}

// ---------------------------------------------------------------------
// Fitting
// ---------------------------------------------------------------------

/// The volume at the end of the disk moves forward; the others stay.
#[test]
fn a_disk_is_fitted_onto_a_smaller_one() {
    let dir = tempfile::tempdir().unwrap();
    let image = image_of(dir.path(), &gpt_disk(), 64 * 1024);
    let target = put(dir.path(), "t.img", &vec![MARK; 16 * MIB]);
    let report = run(&image, &target, &fit(None)).unwrap();

    assert_eq!(
        places(&target),
        [
            (1, mib(1), mib(1)),
            (2, mib(4), mib(4)),
            (3, mib(13), mib(2))
        ]
    );
    let got = std::fs::read(&target).unwrap();
    assert_eq!(got.len(), 16 * MIB);
    assert_volume(&got, MIB, 0xA1, lba(1));
    assert_volume(&got, 4 * MIB, 0xB2, lba(4));
    assert_volume(&got, 13 * MIB, 0xC3, lba(13));
    // The backup boot sector of the moved volume says the same.
    assert_eq!(
        got[13 * MIB..][..SECTOR],
        got[13 * MIB + BACKUP_AT..][..SECTOR]
    );
    // Space that belongs to no partition is left alone.
    assert!(got[2 * MIB..4 * MIB].iter().all(|&b| b == MARK));
    assert!(got[9 * MIB..13 * MIB].iter().all(|&b| b == MARK));
    assert!(
        report
            .changes
            .iter()
            .any(|c| c.contains("partition 3 moved")),
        "{:?}",
        report.changes
    );
}

/// Still smaller: the data partition is cut down to its file system.
#[test]
fn a_partition_larger_than_its_file_system_is_cut_to_fit() {
    let dir = tempfile::tempdir().unwrap();
    let image = image_of(dir.path(), &gpt_disk(), 64 * 1024);
    let target = put(dir.path(), "t.img", &vec![MARK; 8 * MIB]);
    let report = run(&image, &target, &fit(None)).unwrap();

    assert_eq!(
        places(&target),
        [
            (1, mib(1), mib(1)),
            (2, mib(4), mib(2)),
            (3, mib(6), mib(1) + 512),
        ]
    );
    let got = std::fs::read(&target).unwrap();
    assert_volume(&got, MIB, 0xA1, lba(1));
    assert_volume(&got, 4 * MIB, 0xB2, lba(4));
    assert_volume(&got, 6 * MIB, 0xC3, lba(6));
    // The end of the cut partition is written although nothing is in use
    // there: that is where an earlier file system leaves its copies.
    assert!(got[6 * MIB - 64 * 1024..6 * MIB].iter().all(|&b| b == 0));
    assert_eq!(got[5 * MIB + MIB / 2], MARK, "free space was written");
    // The backup boot sector still is the last sector of what is left.
    assert_eq!(
        got[6 * MIB..][..SECTOR],
        got[6 * MIB + BACKUP_AT..][..SECTOR]
    );
    assert!(
        report.changes.iter().any(|c| c.contains("partition 2 cut")),
        "{:?}",
        report.changes
    );
}

#[test]
fn a_disk_that_cannot_fit_is_not_touched() {
    let dir = tempfile::tempdir().unwrap();
    let image = image_of(dir.path(), &gpt_disk(), 64 * 1024);
    let target = put(dir.path(), "t.img", &vec![MARK; 4 * MIB]);
    let err = refused(&image, &target, &fit(None));
    assert!(err.contains("do not fit"), "{err}");
}

/// On a larger disk nothing needs to change but the place of the backup table.
#[test]
fn a_disk_is_fitted_onto_a_larger_one() {
    let dir = tempfile::tempdir().unwrap();
    let disk = gpt_disk();
    let image = image_of(dir.path(), &disk, 64 * 1024);
    let target = put(dir.path(), "t.img", &vec![MARK; 64 * MIB]);
    let report = run(&image, &target, &fit(None)).unwrap();
    assert!(report.changes.is_empty(), "{:?}", report.changes);
    assert_eq!(places(&target), places(&dir.path().join("source.img")));

    let mut got = std::fs::read(&target).unwrap();
    assert_eq!(&got[got.len() - SECTOR..][..8], b"EFI PART");
    // The protective MBR covers the new disk.
    assert_eq!(
        u32::from_le_bytes(got[446 + 12..446 + 16].try_into().unwrap()) as usize,
        64 * MIB / SECTOR - 1
    );
    assert_volume(&got, 24 * MIB, 0xC3, lba(24));
    got[SECTOR..2 * SECTOR].fill(0);
    std::fs::write(&target, &got).unwrap();
    assert_eq!(places(&target).len(), 3);
}

#[test]
fn a_partition_is_grown_and_what_lies_behind_it_moves_to_the_end() {
    let dir = tempfile::tempdir().unwrap();
    let image = image_of(dir.path(), &gpt_disk(), 64 * 1024);
    let target = put(dir.path(), "t.img", &vec![MARK; 64 * MIB]);
    let report = run(&image, &target, &fit(Some(2))).unwrap();
    assert_eq!(
        places(&target),
        [
            (1, mib(1), mib(1)),
            (2, mib(4), mib(57)),
            (3, mib(61), mib(2))
        ]
    );
    let got = std::fs::read(&target).unwrap();
    assert_volume(&got, 4 * MIB, 0xB2, lba(4));
    assert_volume(&got, 61 * MIB, 0xC3, lba(61));
    assert!(
        report
            .changes
            .iter()
            .any(|c| c.contains("partition 2 grown")),
        "{:?}",
        report.changes
    );

    // The last one only takes what is behind it.
    let target = put(dir.path(), "u.img", &vec![MARK; 64 * MIB]);
    run(&image, &target, &fit(Some(3))).unwrap();
    assert_eq!(places(&target)[2], (3, mib(24), mib(40) - 33 * 512));

    let err = refused(&image, &target, &fit(Some(9)));
    assert!(err.contains("partition 9 cannot be grown"), "{err}");
}

/// The extended partition reaches further than the last logical one; only that
/// free tail is cut, and nothing on an MBR disk moves.
#[test]
fn an_mbr_disk_is_fitted_without_moving_anything() {
    let dir = tempfile::tempdir().unwrap();
    let disk = build_mbr_disk();
    let image = image_of(dir.path(), &disk, 64 * 1024);
    let target = put(dir.path(), "t.img", &vec![MARK; 13 * MIB]);
    let report = run(&image, &target, &fit(None)).unwrap();

    let got = std::fs::read(&target).unwrap();
    assert_eq!(places(&target), places(&dir.path().join("source.img")));
    // The extended entry: still at its start, cut at the end of the disk.
    let entry = &got[446 + 16..446 + 32];
    let start = u32::from_le_bytes(entry[8..12].try_into().unwrap()) as u64;
    let count = u32::from_le_bytes(entry[12..16].try_into().unwrap()) as u64;
    assert_eq!(start, MBR_EXT_LBA);
    assert_eq!(start + count, lba(13));
    for at in [MBR_PRIMARY_LBA, MBR_LOGICAL1_LBA, MBR_LOGICAL2_LBA] {
        let at = at as usize * SECTOR;
        assert_used_clusters(&got[at..], &disk[at..]);
    }
    assert!(
        report.changes.iter().any(|c| c.contains("partition 2 cut")),
        "{:?}",
        report.changes
    );

    let target = put(dir.path(), "u.img", &vec![MARK; 11 * MIB]);
    let err = refused(&image, &target, &fit(None));
    assert!(err.contains("MBR partitions are not moved"), "{err}");

    // Growing: not a partition that others lie behind, not the container, not
    // a logical one.
    let target = put(dir.path(), "v.img", &vec![MARK; 64 * MIB]);
    for (n, why) in [
        (1, "only the last partition"),
        (2, "extended partition"),
        (5, "logical partitions are not grown"),
    ] {
        let err = refused(&image, &target, &fit(Some(n)));
        assert!(err.contains(why), "{n}: {err}");
    }
}

#[test]
fn the_last_primary_partition_of_an_mbr_disk_can_grow() {
    let dir = tempfile::tempdir().unwrap();
    let a = volume(0x44, lba(1), MIB);
    let b = volume(0x55, lba(4), MIB);
    let mut disk = vec![0u8; 8 * MIB];
    mbr_entry(&mut disk[..512], 0, 0x07, lba(1), lba(1));
    mbr_entry(&mut disk[..512], 1, 0x07, lba(4), lba(1));
    put_u16(&mut disk, 510, 0xAA55);
    disk[MIB..2 * MIB].copy_from_slice(&a);
    disk[4 * MIB..5 * MIB].copy_from_slice(&b);

    let image = image_of(dir.path(), &disk, 64 * 1024);
    let target = put(dir.path(), "t.img", &vec![MARK; 100 * MIB]);
    run(&image, &target, &fit(Some(2))).unwrap();
    assert_eq!(places(&target), [(1, mib(1), mib(1)), (2, mib(4), mib(96))]);
    let got = std::fs::read(&target).unwrap();
    assert_volume(&got, 4 * MIB, 0x55, lba(4));
    // The end in cylinders, heads and sectors: 100 MiB - 1 sector.
    assert_eq!(got[446 + 16 + 5..446 + 16 + 8], [190, 50, 12]);
}

#[test]
fn a_hybrid_mbr_is_not_rearranged() {
    let dir = tempfile::tempdir().unwrap();
    let vol = build_ntfs_volume();
    let mut disk = build_gpt_disk_of(8 * MIB, &[(lba(1), &vol)]);
    disk[446 + 16 + 4] = 0x07;
    put_u32(&mut disk, 446 + 16 + 8, lba(1) as u32);
    put_u32(&mut disk, 446 + 16 + 12, lba(1) as u32);
    let image = image_of(dir.path(), &disk, 64 * 1024);
    let target = put(dir.path(), "t.img", &vec![MARK; 16 * MIB]);
    assert!(refused(&image, &target, &fit(None)).contains("hybrid"));
    assert!(refused(&image, &target, &options(RestoreScope::Table)).contains("hybrid"));
    // Onto a disk of the same size the table goes back as it was.
    let same = put(dir.path(), "s.img", &vec![MARK; 8 * MIB]);
    run(&image, &same, &options(RestoreScope::Table)).unwrap();
    assert_eq!(
        std::fs::read(same).unwrap()[..34 * SECTOR],
        disk[..34 * SECTOR]
    );
}

// ---------------------------------------------------------------------
// 4 KiB sectors
// ---------------------------------------------------------------------

/// A GPT disk with 4096-byte sectors: one volume at 1 MiB, one near the end.
fn gpt_disk_4k() -> Vec<u8> {
    const SS: usize = 4096;
    let parts = [(1usize, 0x61u8), (12, 0x62)];
    let mut d = vec![0u8; 16 * MIB];
    let last = (d.len() / SS - 1) as u64;
    put_u16(&mut d, 510, 0xAA55);
    d[446 + 4] = 0xEE;
    put_u32(&mut d, 446 + 8, 1);
    put_u32(&mut d, 446 + 12, last as u32);

    let mut entries = vec![0u8; GPT_ENTRY_COUNT * GPT_ENTRY_SIZE];
    for (i, (at, tag)) in parts.iter().enumerate() {
        let first = (at * MIB / SS) as u64;
        gpt_entry(
            &mut entries[i * GPT_ENTRY_SIZE..][..GPT_ENTRY_SIZE],
            first,
            first + (MIB / SS) as u64 - 1,
        );
        let mut v = build_ntfs_volume();
        v[DATA_AT..DATA_AT + 2 * CLUSTER].fill(*tag);
        d[at * MIB..(at + 1) * MIB].copy_from_slice(&v);
    }
    let backup_at = last - (entries.len() / SS) as u64;
    d[2 * SS..][..entries.len()].copy_from_slice(&entries);
    d[backup_at as usize * SS..][..entries.len()].copy_from_slice(&entries);
    for (my, other, table_at) in [(1, last, 2), (last, 1, backup_at)] {
        let mut h = vec![0u8; 92];
        h[0..8].copy_from_slice(b"EFI PART");
        put_u32(&mut h, 8, 0x0001_0000);
        put_u32(&mut h, 12, 92);
        put_u64(&mut h, 24, my);
        put_u64(&mut h, 32, other);
        put_u64(&mut h, 40, 6);
        put_u64(&mut h, 48, backup_at - 1);
        put_u64(&mut h, 72, table_at);
        put_u32(&mut h, 80, GPT_ENTRY_COUNT as u32);
        put_u32(&mut h, 84, GPT_ENTRY_SIZE as u32);
        put_u32(&mut h, 88, crc32(&entries));
        let crc = crc32(&h);
        put_u32(&mut h, 16, crc);
        d[my as usize * SS..][..92].copy_from_slice(&h);
    }
    d
}

#[test]
fn a_disk_with_4k_sectors_is_taken_apart_and_fitted() {
    let dir = tempfile::tempdir().unwrap();
    let disk = gpt_disk_4k();
    let image = image_of(dir.path(), &disk, 64 * 1024);

    let part = dir.path().join("p2.img");
    run(&image, &part, &options(RestoreScope::Partition(2))).unwrap();
    same(
        &std::fs::read(part).unwrap(),
        &disk[12 * MIB..13 * MIB],
        "partition 2",
    );

    let target = put(dir.path(), "t.img", &vec![MARK; 8 * MIB]);
    run(&image, &target, &fit(None)).unwrap();
    assert_eq!(table(&target).sector_size, 4096);
    assert_eq!(places(&target), [(1, mib(1), mib(1)), (2, mib(6), mib(1))]);
    let mut got = std::fs::read(&target).unwrap();
    assert_used_clusters(&got[6 * MIB..], &disk[12 * MIB..]);
    got[4096..8192].fill(0);
    std::fs::write(&target, &got).unwrap();
    assert_eq!(places(&target).len(), 2);
}

/// The image view reads across block boundaries the way the disk does.
#[test]
fn the_view_of_an_image_reads_like_the_disk() {
    let dir = tempfile::tempdir().unwrap();
    let disk = gpt_disk();
    let image = image_of(dir.path(), &disk, 64 * 1024);
    let mut img = ImageReader::open(&image, None).unwrap();
    let mut view = partitions::ImageView::new(&mut img).unwrap();
    let mut buf = vec![0u8; 3 * 64 * 1024 + 100];
    for at in [0, MIB - 70, 4 * MIB + DATA_AT - 5, 32 * MIB - 1000] {
        buf.fill(MARK);
        view.read_at(at as u64, &mut buf).unwrap();
        let n = buf.len().min(disk.len() - at);
        assert_eq!(buf[..n], disk[at..at + n], "at {at}");
        assert!(buf[n..].iter().all(|&b| b == 0));
    }
}

/// The image, a part of it, or an image it builds on must not be the target.
#[test]
fn an_image_is_not_restored_onto_itself() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("disk.img");
    let mut bytes: Vec<u8> = (0..3u32 << 20)
        .map(|i| (i.wrapping_mul(2654435761) >> 24) as u8)
        .collect();
    std::fs::write(&src, &bytes).unwrap();
    let full = dir.path().join("full.dsna");
    let mut opts = BackupOptions {
        block_size: 65536,
        split_size: Some(1 << 20),
        codec: dsnap_core::codec::Codec::Store,
        write_hash_file: true,
        ..Default::default()
    };
    backup(src.to_str().unwrap(), &full, &opts, &mut |_: &Progress| {
        true
    })
    .unwrap();
    bytes[0] ^= 1;
    std::fs::write(&src, &bytes).unwrap();
    opts.parent = Some(dsnap_core::backup::ParentSource::Image(full.clone()));
    let diff = dir.path().join("diff.dsna");
    backup(src.to_str().unwrap(), &diff, &opts, &mut |_: &Progress| {
        true
    })
    .unwrap();
    for name in ["diff.dsna", "full.dsna", "full.dsna.002", "full.dsna.dsh"] {
        let target = dir.path().join(name);
        let before = std::fs::read(&target).unwrap();
        let o = RestoreOptions {
            parent: Some(full.clone()),
            ..Default::default()
        };
        let e = restore(&diff, target.to_str().unwrap(), &o, &mut |_| true)
            .unwrap_err()
            .to_string();
        assert!(e.contains("belongs to the image"), "{e}");
        assert!(std::fs::read(&target).unwrap() == before, "{name}");
    }
}

/// Once writing has begun, whatever ends it has to say what the target is.
#[test]
fn a_restore_that_breaks_off_says_what_is_left() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("disk.img");
    let bytes: Vec<u8> = (0..8u32 << 20)
        .map(|i| (i.wrapping_mul(2654435761) >> 24) as u8)
        .collect();
    std::fs::write(&src, &bytes).unwrap();
    let image = dir.path().join("i.dsna");
    let opts = BackupOptions {
        block_size: 65536,
        codec: dsnap_core::codec::Codec::Store,
        ..Default::default()
    };
    backup(src.to_str().unwrap(), &image, &opts, &mut |_: &Progress| {
        true
    })
    .unwrap();
    let target = dir.path().join("target.img");
    let run = |o: &RestoreOptions, stop: bool| {
        restore(&image, target.to_str().unwrap(), o, &mut |_| !stop)
    };
    let e = run(&RestoreOptions::default(), true)
        .unwrap_err()
        .to_string();
    assert!(e.contains("cancelled") && e.contains("INCOMPLETE"), "{e}");

    // A damaged block in the middle.
    let mut raw = std::fs::read(&image).unwrap();
    let at = raw.len() / 2;
    raw[at] ^= 0xFF;
    std::fs::write(&image, &raw).unwrap();
    let checked = RestoreOptions {
        verify_blocks: true,
        ..Default::default()
    };
    let e = run(&checked, false).unwrap_err().to_string();
    assert!(e.contains("INCOMPLETE"), "{e}");
    // Checked first, the target is not even made.
    std::fs::remove_file(&target).unwrap();
    let first = RestoreOptions {
        check_image: true,
        ..checked
    };
    let e = run(&first, false).unwrap_err().to_string();
    assert!(e.contains("nothing was written"), "{e}");
    assert!(!target.exists());

    raw[at] ^= 0xFF;
    std::fs::write(&image, &raw).unwrap();
    let both = RestoreOptions {
        check_target: true,
        ..first
    };
    let r = run(&both, false).unwrap();
    assert_eq!(r.bytes_written, bytes.len() as u64);
    assert!(std::fs::read(&target).unwrap() == bytes);
}

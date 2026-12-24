//! Images of a disk without some of its partitions.

mod common;

use common::*;
use dsnap_core::backup::{backup, BackupOptions, ParentSource, Progress};
use dsnap_core::extract::FileTree;
use dsnap_core::image::ImageReader;
use dsnap_core::merge::{merge, MergeOptions};
use dsnap_core::partitions::{self, PartitionId};
use dsnap_core::restore::{restore, RestoreOptions, RestoreReport, RestoreScope};
use dsnap_core::verify;
use std::path::{Path, PathBuf};

const MIB: usize = 1 << 20;
const MARK: u8 = 0x5A;
const DATA_AT: usize = 100 * CLUSTER;

fn quiet(_: &Progress) -> bool {
    true
}

fn volume(tag: u8, size: usize) -> Vec<u8> {
    let mut v = build_ntfs_volume();
    v[DATA_AT..DATA_AT + 2 * CLUSTER].fill(tag);
    v.resize(size, 0);
    v
}

fn lba(bytes: usize) -> u64 {
    (bytes / SECTOR) as u64
}

const A: usize = MIB;
/// Directly behind A and not on a boundary of the 64 KiB blocks used here, so
/// that the two share one.
const B: usize = 2 * MIB + 5 * SECTOR;
const C: usize = 5 * MIB;
const DISK: usize = 8 * MIB;

fn disk() -> Vec<u8> {
    let a = volume(0xA1, B - A);
    let mut b = volume(0xB2, 2 * MIB);
    // Something in the block shared with A.
    b[SECTOR..2 * SECTOR].fill(0xBB);
    let c = volume(0xC3, MIB);
    build_gpt_disk_of(DISK, &[(lba(A), &a), (lba(B), &b), (lba(C), &c)])
}

fn put(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, bytes).unwrap();
    p
}

fn only(numbers: &[u32]) -> BackupOptions {
    BackupOptions {
        block_size: 65536,
        partitions: Some(numbers.iter().map(|&n| PartitionId::Number(n)).collect()),
        ..Default::default()
    }
}

fn image(dir: &Path, name: &str, opts: &BackupOptions) -> PathBuf {
    let src = put(dir, "disk.img", &disk());
    let out = dir.join(name);
    backup(src.to_str().unwrap(), &out, opts, &mut quiet).unwrap();
    out
}

fn put_back(
    image: &Path,
    target: &Path,
    opts: RestoreOptions,
) -> dsnap_core::Result<RestoreReport> {
    let opts = RestoreOptions {
        verify_blocks: true,
        ..opts
    };
    restore(image, target.to_str().unwrap(), &opts, &mut quiet)
}

fn tag_at(disk: &[u8], volume: usize) -> u8 {
    disk[volume + DATA_AT]
}

#[test]
fn the_others_are_listed_but_not_held() {
    let dir = tempfile::tempdir().unwrap();
    for all_blocks in [false, true] {
        let mut opts = only(&[1, 3]);
        opts.used_blocks_only = !all_blocks;
        let img = image(dir.path(), "p.dsna", &opts);
        let mut r = ImageReader::open(&img, None).unwrap();
        assert_eq!(r.metadata().omitted, [(B as u64, 2 * MIB as u64)]);
        let list = partitions::list(&mut r).unwrap();
        let seen: Vec<_> = list
            .partitions
            .iter()
            .map(|p| (p.number, p.included, p.captured > 0))
            .collect();
        assert_eq!(seen, [(1, true, true), (2, false, false), (3, true, true)]);

        // Not one byte of it, not even in the block it shares with A.
        let mut buf = Vec::new();
        for i in 0..r.block_count() {
            r.read_block_verified(i, &mut buf).unwrap();
            let at = i as usize * 65536;
            for (k, &b) in buf.iter().enumerate() {
                if (B..B + 2 * MIB).contains(&(at + k)) {
                    assert_eq!(b, 0, "byte {} of partition 2 is in the image", at + k - B);
                }
            }
        }
    }
}

#[test]
fn a_restore_brings_the_layout_back_and_leaves_the_others_alone() {
    let dir = tempfile::tempdir().unwrap();
    let img = image(dir.path(), "p.dsna", &only(&[1, 3]));
    let before = disk();
    for write_free in [false, true] {
        let target = put(dir.path(), "target.img", &vec![MARK; DISK]);
        let report = put_back(
            &img,
            &target,
            RestoreOptions {
                write_free,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("without partition 2")),
            "{:?}",
            report.warnings
        );
        let after = std::fs::read(&target).unwrap();
        assert!(after[..34 * SECTOR] == before[..34 * SECTOR], "the table");
        assert!(
            after[DISK - 33 * SECTOR..] == before[DISK - 33 * SECTOR..],
            "its copy"
        );
        assert_eq!(tag_at(&after, A), 0xA1);
        assert_eq!(tag_at(&after, C), 0xC3);
        assert!(
            after[B..B + 2 * MIB].iter().all(|&b| b == MARK),
            "partition 2 was written to (write_free: {write_free})"
        );
        // The last sectors of A lie in the block it shares with B.
        assert!(after[B - 5 * SECTOR..B] == before[B - 5 * SECTOR..B]);
    }
}

#[test]
fn a_partition_that_is_not_there_cannot_be_taken_out() {
    let dir = tempfile::tempdir().unwrap();
    let img = image(dir.path(), "p.dsna", &only(&[1]));
    let target = dir.path().join("two.img");
    let opts = RestoreOptions {
        scope: RestoreScope::Partition(2),
        ..Default::default()
    };
    let e = put_back(&img, &target, opts).unwrap_err().to_string();
    assert!(e.contains("not in this image"), "{e}");
    assert!(!target.exists());

    let mut r = ImageReader::open(&img, None).unwrap();
    let e = FileTree::open(&mut r, Some(2)).err().unwrap().to_string();
    assert!(e.contains("not in this image"), "{e}");
}

#[test]
fn fitting_does_not_move_what_is_not_there() {
    let dir = tempfile::tempdir().unwrap();
    let img = image(dir.path(), "p.dsna", &only(&[1, 2]));
    let fit = || RestoreOptions {
        fit: true,
        ..Default::default()
    };
    // Larger: nothing has to move.
    let target = put(dir.path(), "larger.img", &vec![MARK; DISK + 4 * MIB]);
    put_back(&img, &target, fit()).unwrap();
    let after = std::fs::read(&target).unwrap();
    assert_eq!(tag_at(&after, B), 0xB2);
    assert!(after[C..C + MIB].iter().all(|&b| b == MARK));
    // Smaller, so that partition 3 would have to.
    let target = put(dir.path(), "smaller.img", &vec![MARK; C + MIB / 2]);
    let e = put_back(&img, &target, fit()).unwrap_err().to_string();
    assert!(e.contains("partition 3 is not in this image"), "{e}");
    assert!(std::fs::read(&target).unwrap().iter().all(|&b| b == MARK));
}

#[test]
fn a_differential_may_choose_other_partitions_than_its_parent() {
    let dir = tempfile::tempdir().unwrap();
    let full = image(dir.path(), "full.dsna", &only(&[1]));
    let mut opts = only(&[2, 3]);
    opts.parent = Some(ParentSource::Image(full.clone()));
    let diff = image(dir.path(), "diff.dsna", &opts);
    let merged = dir.path().join("merged.dsna");
    merge(&diff, &merged, &MergeOptions::default(), &mut quiet)
        .expect_err("the parent was not named");
    let named = MergeOptions {
        parent: Some(full.clone()),
        ..Default::default()
    };
    merge(&diff, &merged, &named, &mut quiet).unwrap();
    for (img, parent) in [(&diff, Some(full)), (&merged, None)] {
        let target = put(dir.path(), "target.img", &vec![MARK; DISK]);
        let opts = RestoreOptions {
            parent,
            ..Default::default()
        };
        put_back(img, &target, opts).unwrap();
        let after = std::fs::read(&target).unwrap();
        let before = disk();
        assert!(after[A..B].iter().all(|&b| b == MARK), "partition 1");
        assert!(after[B..B + 2 * SECTOR] == before[B..B + 2 * SECTOR]);
        assert_eq!(tag_at(&after, B), 0xB2);
        assert_eq!(tag_at(&after, C), 0xC3);
    }
}

#[test]
fn comparing_leaves_them_out() {
    let dir = tempfile::tempdir().unwrap();
    let img = image(dir.path(), "p.dsna", &only(&[1, 3]));
    let mut changed = disk();
    changed[B + SECTOR..B + 2 * SECTOR].fill(0x11);
    let live = put(dir.path(), "live.img", &changed);
    let same = |live: &Path| {
        verify::compare_with_source(&img, live.to_str().unwrap(), None, None, &mut quiet)
            .unwrap()
            .is_identical()
    };
    assert!(same(&live));
    changed[A + DATA_AT] ^= 1;
    let live = put(dir.path(), "live.img", &changed);
    assert!(!same(&live));
}

#[test]
fn a_program_that_does_not_know_about_this_refuses_the_image() {
    let dir = tempfile::tempdir().unwrap();
    let version = |p: &Path| std::fs::read(p).unwrap()[8];
    assert_eq!(version(&image(dir.path(), "part.dsna", &only(&[1]))), 2);
    let all = image(dir.path(), "all.dsna", &only(&[1, 2, 3]));
    assert_eq!(version(&all), 1, "nothing is missing from this one");
}

#[test]
fn a_choice_that_makes_no_sense_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let src = put(dir.path(), "disk.img", &disk());
    let vol = put(dir.path(), "vol.img", &volume(1, MIB));
    let out = dir.path().join("x.dsna");
    let mut starts = only(&[]);
    starts.partitions = Some(vec![PartitionId::Start(17)]);
    for (from, opts, why) in [
        (&src, only(&[]), "no partition was chosen"),
        (&src, only(&[1, 9]), "no partition 9; it has 1, 2, 3"),
        (&src, starts, "at byte 17"),
        (&vol, only(&[1]), "whole disk with a partition table"),
    ] {
        let e = backup(from.to_str().unwrap(), &out, &opts, &mut quiet)
            .unwrap_err()
            .to_string();
        assert!(e.contains(why), "{e}");
        assert!(!out.exists());
    }
}

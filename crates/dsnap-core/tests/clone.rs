//! Copying a disk without an image in between.

mod common;

use common::*;
use dsnap_core::backup::{clone_onto, BackupOptions, BackupReport, Progress};
use dsnap_core::fsmap::parttable;
use dsnap_core::source::Source;
use std::path::{Path, PathBuf};

const MARK: u8 = 0x5A;

fn opts() -> BackupOptions {
    BackupOptions {
        block_size: 65536,
        ..Default::default()
    }
}

fn put(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, bytes).unwrap();
    p
}

fn copy(from: &Path, to: &Path) -> dsnap_core::Result<BackupReport> {
    let (from, to) = (from.to_str().unwrap(), to.to_str().unwrap());
    clone_onto(from, to, false, &opts(), &mut |_: &Progress| true)
}

#[test]
fn a_volume_is_copied_and_its_free_space_left() {
    let dir = tempfile::tempdir().unwrap();
    let volume = build_ntfs_volume();
    let src = put(dir.path(), "v.img", &volume);
    let to = put(dir.path(), "to.img", &vec![MARK; volume.len()]);
    let r = copy(&src, &to).unwrap();
    assert_eq!(r.parts, std::slice::from_ref(&to));
    let got = std::fs::read(&to).unwrap();
    for &c in USED_CLUSTERS {
        let at = c * CLUSTER..(c + 1) * CLUSTER;
        assert!(got[at.clone()] == volume[at], "cluster {c}");
    }
    assert!(got[200 * CLUSTER..201 * CLUSTER].iter().all(|&b| b == MARK));
    assert!(r.stored_bytes < volume.len() as u64 / 2);
}

#[test]
fn a_disk_comes_out_with_a_table_that_is_whole() {
    let dir = tempfile::tempdir().unwrap();
    let disk = build_gpt_disk();
    let src = put(dir.path(), "disk.img", &disk);
    let to = dir.path().join("to.img");
    copy(&src, &to).unwrap();
    assert!(std::fs::read(&to).unwrap() == disk);
    let mut a = Source::open_path(&src).unwrap();
    let mut b = Source::open_path(&to).unwrap();
    assert_eq!(
        parttable::read(&mut a).unwrap().unwrap().partitions,
        parttable::read(&mut b).unwrap().unwrap().partitions
    );
}

#[test]
fn what_cannot_be_copied_is_refused_first() {
    let dir = tempfile::tempdir().unwrap();
    let src = put(dir.path(), "disk.img", &build_gpt_disk());
    let e = copy(&src, &src).unwrap_err().to_string();
    assert!(
        e.contains("is what is to be copied") || e.contains("what is to be"),
        "{e}"
    );
    assert!(std::fs::read(&src).unwrap() == build_gpt_disk());
    let to = dir.path().join("to.img");
    let o = BackupOptions {
        password: Some("x".into()),
        ..opts()
    };
    let (s, t) = (src.to_str().unwrap(), to.to_str().unwrap());
    assert!(clone_onto(s, t, false, &o, &mut |_: &Progress| true).is_err());
    assert!(!to.exists());
    let e = clone_onto(s, t, false, &opts(), &mut |_: &Progress| false)
        .unwrap_err()
        .to_string();
    assert!(e.contains("INCOMPLETE"), "{e}");
}

#[test]
fn on_a_larger_disk_the_second_table_goes_to_the_end() {
    let dir = tempfile::tempdir().unwrap();
    let disk = build_gpt_disk();
    let src = put(dir.path(), "disk.img", &disk);
    let big = disk.len() + (3 << 20);
    let to = put(dir.path(), "big.img", &vec![MARK; big]);
    copy(&src, &to).unwrap();
    let got = std::fs::read(&to).unwrap();
    assert_eq!(got.len(), big);
    assert_eq!(&got[big - SECTOR..][..8], b"EFI PART");
    // Wreck the first copy: the second has to do on its own.
    let mut wrecked = got.clone();
    wrecked[SECTOR..2 * SECTOR].fill(0);
    let p = put(dir.path(), "wrecked.img", &wrecked);
    let mut s = Source::open_path(&p).unwrap();
    assert_eq!(
        parttable::read(&mut s).unwrap().unwrap().partitions.len(),
        2
    );
    // The boot sector of the first partition.
    let at = parttable::read(&mut s).unwrap().unwrap().partitions[0].start as usize;
    assert!(disk[at..at + CLUSTER].iter().any(|&b| b != 0));
    assert!(got[at..at + CLUSTER] == disk[at..at + CLUSTER]);

    let small = put(dir.path(), "small.img", &vec![MARK; disk.len() - SECTOR]);
    let e = copy(&src, &small).unwrap_err().to_string();
    assert!(e.contains("--fit"), "{e}");
    assert!(std::fs::read(&small).unwrap().iter().all(|&b| b == MARK));
}

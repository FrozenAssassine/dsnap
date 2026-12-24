//! A whole-disk backup while volumes are mounted, against ordinary files.
//!
//! The disk is a file, a "shadow copy" is another file holding a volume, and
//! a stand-in [`DiskHost`] says which volume sits where. The two files are
//! made to differ, so that it shows which one the backup read.

mod common;

use common::*;
use dsnap_core::backup::{backup_with_host, BackupOptions, BackupReport, Progress, SnapshotMode};
use dsnap_core::codec::Codec;
use dsnap_core::livedisk::{DiskHost, Frozen, FrozenSet, Held, MountedVolume, Writers};
use dsnap_core::restore::{restore, RestoreOptions};
use dsnap_core::source::Source;
use dsnap_core::{Error, Result};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

const BLOCK: u32 = 64 * 1024;
const PART_BYTES: usize = PART_SECTORS as usize * SECTOR;
const PART1_AT: usize = PART1_LBA as usize * SECTOR;
const PART2_AT: usize = PART2_LBA as usize * SECTOR;

type Log = Rc<RefCell<Vec<String>>>;

/// Notes in the log that a copy was released.
struct Release(Log, String);
impl Drop for Release {
    fn drop(&mut self) {
        self.0.borrow_mut().push(format!("release {}", self.1));
    }
}

/// Notes in the log that a lock was let go.
struct Unhold(Log, String);
impl Drop for Unhold {
    fn drop(&mut self) {
        self.0.borrow_mut().push(format!("unhold {}", self.1));
    }
}

#[derive(Default)]
struct FakeHost {
    volumes: Vec<MountedVolume>,
    /// Volume name to the file that plays its shadow copy. A volume without
    /// one cannot be frozen.
    copies: Vec<(String, PathBuf)>,
    cannot_freeze_at_all: bool,
    log: Log,
    /// Behave like a system that can freeze a whole set at one moment.
    sets: bool,
    /// Volumes the system can never freeze.
    unfreezable: Vec<String>,
    /// The writers choice each set was asked with.
    asked_writers: Vec<Writers>,
    /// Volumes this system can lock (FAT and exFAT ones).
    holdable: Vec<String>,
    /// Volumes it should be able to lock but cannot (a file is open).
    hold_fails: Vec<String>,
    /// Volume name to the file that plays what is read through its lock, for
    /// a BitLocker volume.
    plaintext: Vec<(String, PathBuf)>,
    /// What `decrypts` answers yes for.
    decrypting: Vec<String>,
    /// Volumes BitLocker holds locked.
    sealed: Vec<String>,
    /// Volumes that are locked when first asked and unlocked afterwards.
    opens_midway: Vec<String>,
    /// The source is a single volume.
    not_a_disk: bool,
}

impl FakeHost {
    fn mount(&mut self, name: &str, at: usize, copy: Option<PathBuf>) {
        self.volumes.push(MountedVolume {
            name: name.into(),
            extent: Some((at as u64, PART_BYTES as u64)),
        });
        if let Some(copy) = copy {
            self.copies.push((name.into(), copy));
        }
    }

    fn log(&self) -> Vec<String> {
        self.log.borrow().clone()
    }
}

impl DiskHost for FakeHost {
    fn mounted_volumes(&mut self, _disk: &Path) -> Option<Vec<MountedVolume>> {
        (!self.not_a_disk).then(|| self.volumes.clone())
    }

    fn can_freeze(&self) -> bool {
        !self.cannot_freeze_at_all
    }

    fn unfreezable(&mut self, volumes: &[String]) -> Result<Vec<String>> {
        Ok(volumes
            .iter()
            .filter(|v| self.unfreezable.contains(v))
            .cloned()
            .collect())
    }

    fn is_locked(&mut self, volume: &str) -> bool {
        if let Some(i) = self.opens_midway.iter().position(|v| v == volume) {
            self.opens_midway.remove(i);
            return true;
        }
        self.sealed.iter().any(|v| v == volume)
    }

    fn decrypts(&mut self, volume: &str) -> bool {
        self.decrypting.iter().any(|v| v == volume)
    }

    fn hold(&mut self, volume: &str, encrypted: bool) -> Result<Option<Held>> {
        if self.hold_fails.iter().any(|v| v == volume) {
            return Err(Error::other(format!(
                "{volume} could not be locked: a program has a file open on it. Close those \
                 programs, or pass --no-vss to read it as it is"
            )));
        }
        if !self.holdable.iter().any(|v| v == volume) {
            return Ok(None);
        }
        self.log.borrow_mut().push(format!("hold {volume}"));
        let guard = Unhold(self.log.clone(), volume.into());
        Ok(Some(
            match self.plaintext.iter().find(|(n, _)| n == volume) {
                Some((_, path)) if encrypted => {
                    Held::Reader(Frozen::new(Source::open_path(path)?, "", guard))
                }
                _ => Held::Lock(Box::new(guard)),
            },
        ))
    }

    fn freeze_set(&mut self, volumes: &[String], writers: Writers) -> Result<FrozenSet> {
        self.asked_writers.push(writers);
        let mut copies = Vec::new();
        for v in volumes {
            copies.push(self.freeze(v)?);
        }
        Ok(FrozenSet {
            one_moment: self.sets || copies.len() <= 1,
            copies,
            set_id: self.sets.then(|| "{the-set}".to_string()),
            notes: Vec::new(),
        })
    }

    fn freeze(&mut self, volume: &str) -> Result<Frozen> {
        let Some((_, path)) = self.copies.iter().find(|(n, _)| n == volume) else {
            return Err(Error::other(format!("no shadow copy of {volume}")));
        };
        self.log.borrow_mut().push(format!("freeze {volume}"));
        Ok(Frozen::new(
            Source::open_path(path)?,
            format!("{{id-{volume}}}"),
            Release(self.log.clone(), volume.into()),
        ))
    }
}

struct Run {
    dir: tempfile::TempDir,
    disk: PathBuf,
}

impl Run {
    fn new(disk: Vec<u8>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("disk.img");
        std::fs::write(&path, disk).unwrap();
        Run { dir, disk: path }
    }

    fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let p = self.dir.path().join(name);
        std::fs::write(&p, bytes).unwrap();
        p
    }

    fn image(&self) -> PathBuf {
        self.dir.path().join("disk.dsna")
    }

    fn backup(&self, mode: SnapshotMode, host: &mut FakeHost) -> Result<BackupReport> {
        let opts = BackupOptions {
            block_size: BLOCK,
            codec: Codec::Lz4,
            snapshot: mode,
            ..Default::default()
        };
        backup_with_host(
            self.disk.to_str().unwrap(),
            &self.image(),
            &opts,
            &mut |_: &Progress| true,
            host,
        )
    }

    /// Restore into a new file, so that whatever was skipped reads as zeros.
    fn restored(&self) -> Vec<u8> {
        let out = self.dir.path().join("restored.img");
        restore(
            &self.image(),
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
}

/// The NTFS volume after "more work was done on it": clusters 100 and 101
/// were freed and cluster 200 was written. The disk underneath still has the old state.
fn newer_volume() -> Vec<u8> {
    let mut v = build_ntfs_volume();
    let bitmap = BITMAP_LCN * CLUSTER;
    for c in [100, 101] {
        v[bitmap + c / 8] &= !(1 << (c % 8));
    }
    v[bitmap + 200 / 8] |= 1 << (200 % 8);
    v[100 * CLUSTER..102 * CLUSTER].fill(0);
    for (i, x) in v[200 * CLUSTER..201 * CLUSTER].iter_mut().enumerate() {
        *x = ((i * 7 + 3) % 256) as u8;
    }
    v
}

#[test]
fn a_mounted_volume_is_read_from_its_shadow_copy_map_and_data_alike() {
    let disk = build_gpt_disk();
    let run = Run::new(disk.clone());
    let shadow = newer_volume();
    let mut host = FakeHost::default();
    host.mount("P:", PART1_AT, Some(run.file("p.shadow", &shadow)));

    let report = run.backup(SnapshotMode::Auto, &mut host).unwrap();

    assert!(report.used_snapshot);
    assert_eq!(report.snapshot_volumes, ["P:"]);
    assert_eq!(host.log(), ["freeze P:", "release P:"]);
    assert!(report.warnings.iter().any(|w| w.contains("{id-P:}")));
    // The second partition has no volume here and is reported as such.
    assert!(report
        .warnings
        .iter()
        .any(|w| w.contains("NTFS") && w.contains("no drive letter")));
    // Cluster 200 is in a block that only the shadow copy's bitmap asks for,
    // cluster 100's only the disk's. A map taken from the disk would get
    // the same count, but the restore below would then miss cluster 200.
    assert_eq!(report.progress.blocks_read, 25);

    let mut expected = disk;
    expected[PART1_AT..PART1_AT + PART_BYTES].copy_from_slice(&shadow);
    let restored = run.restored();
    assert_eq!(
        &restored[PART1_AT + 200 * CLUSTER..][..CLUSTER],
        &shadow[200 * CLUSTER..][..CLUSTER],
        "the new data is missing"
    );
    assert_eq!(restored, expected);
}

#[test]
fn every_mounted_volume_gets_its_own_copy() {
    let disk = build_gpt_disk();
    let run = Run::new(disk.clone());
    let shadow = newer_volume();
    let mut host = FakeHost::default();
    host.mount(
        "P:",
        PART1_AT,
        Some(run.file("p.shadow", &build_ntfs_volume())),
    );
    host.mount("Q:", PART2_AT, Some(run.file("q.shadow", &shadow)));

    let report = run.backup(SnapshotMode::Auto, &mut host).unwrap();

    assert_eq!(report.snapshot_volumes, ["P:", "Q:"]);
    assert!(report
        .warnings
        .iter()
        .any(|w| w.contains("one after another")));
    assert!(!report
        .warnings
        .iter()
        .any(|w| w.contains("no drive letter")));
    let log = host.log();
    assert_eq!(&log[..2], ["freeze P:", "freeze Q:"]);
    assert_eq!(log.len(), 4, "a copy was not released: {log:?}");

    let mut expected = disk;
    expected[PART2_AT..PART2_AT + PART_BYTES].copy_from_slice(&shadow);
    assert_eq!(run.restored(), expected);
}

/// NTFS keeps its backup boot sector in the last sector of the partition,
/// past the end of the file system, where a volume handle may not reach.
#[test]
fn the_tail_behind_the_file_system_comes_from_the_disk() {
    // A file system one cluster shorter than its partition.
    let mut volume = build_ntfs_volume();
    let sectors = (TOTAL_CLUSTERS - 1) * SECTORS_PER_CLUSTER + SECTORS_PER_CLUSTER - 1;
    put_u64(&mut volume, 0x28, sectors as u64);

    let mut disk = build_gpt_disk();
    disk[PART1_AT..PART1_AT + PART_BYTES].copy_from_slice(&volume);
    let tail = PART1_AT + PART_BYTES - SECTOR;
    disk[tail..tail + SECTOR].fill(0xB5);
    // The shadow copy reads zeros there, as a clipped handle would.
    let run = Run::new(disk.clone());
    let mut host = FakeHost::default();
    host.mount("P:", PART1_AT, Some(run.file("p.shadow", &volume)));

    run.backup(SnapshotMode::Auto, &mut host).unwrap();

    assert_eq!(run.restored()[tail..tail + SECTOR], [0xB5; SECTOR]);
}

#[test]
fn a_copy_shorter_than_its_partition_is_completed_from_the_disk() {
    // Not NTFS and not anything else known, so the whole partition is read.
    let mut disk = build_gpt_disk();
    disk[PART1_AT..PART1_AT + PART_BYTES].fill(0x11);
    let run = Run::new(disk.clone());
    let mut host = FakeHost::default();
    let short = vec![0x22; PART_BYTES - 4096];
    host.mount("P:", PART1_AT, Some(run.file("p.shadow", &short)));

    let report = run.backup(SnapshotMode::Auto, &mut host).unwrap();

    assert!(report.warnings.iter().any(|w| w.contains("difference")));
    let mut expected = disk;
    expected[PART1_AT..PART1_AT + short.len()].copy_from_slice(&short);
    assert_eq!(run.restored(), expected);
}

/// The disk holds ciphertext there, so the tail has to come from the copy.
#[test]
fn a_bitlocker_volume_is_taken_whole_from_its_copy() {
    let mut volume = build_ntfs_volume();
    let sectors = (TOTAL_CLUSTERS - 1) * SECTORS_PER_CLUSTER + SECTORS_PER_CLUSTER - 1;
    put_u64(&mut volume, 0x28, sectors as u64);
    volume[PART_BYTES - SECTOR..].fill(0xD1);

    let mut disk = build_gpt_disk();
    disk[PART1_AT..PART1_AT + PART_BYTES].fill(0xC7);
    disk[PART1_AT + 3..PART1_AT + 11].copy_from_slice(b"-FVE-FS-");
    let run = Run::new(disk);
    let mut host = FakeHost::default();
    host.mount("P:", PART1_AT, Some(run.file("p.shadow", &volume)));

    let report = run.backup(SnapshotMode::Auto, &mut host).unwrap();

    assert!(warns(&report, "contents decrypted"));
    assert!(!warns(&report, "holds it encrypted"));
    let tail = PART1_AT + PART_BYTES - SECTOR;
    assert_eq!(run.restored()[tail..tail + SECTOR], [0xD1; SECTOR]);
}

fn warns(report: &BackupReport, what: &str) -> bool {
    report.warnings.iter().any(|w| w.contains(what))
}

/// Make the partition at `at` look like a BitLocker volume on the disk.
fn seal(disk: &mut [u8], at: usize, fill: u8) {
    disk[at..at + PART_BYTES].fill(fill);
    disk[at + 3..at + 11].copy_from_slice(b"-FVE-FS-");
}

/// A locked volume is taken from the disk, encrypted, and the service is not
/// asked about it: it would call it supported and then fail.
#[test]
fn a_volume_bitlocker_holds_locked_is_taken_from_the_disk() {
    let mut disk = build_gpt_disk();
    seal(&mut disk, PART2_AT, 0xC7);
    let run = Run::new(disk.clone());
    let shadow = newer_volume();
    let mut host = FakeHost::default();
    host.mount("P:", PART1_AT, Some(run.file("p.shadow", &shadow)));
    host.mount("Q:", PART2_AT, None);
    host.sealed.push("Q:".into());

    let report = run.backup(SnapshotMode::Auto, &mut host).unwrap();

    assert_eq!(report.snapshot_volumes, ["P:"]);
    assert_eq!(report.sealed_volumes, ["Q:"]);
    assert!(report.locked_volumes.is_empty());
    assert!(report.used_snapshot);
    assert!(warns(&report, "Q: is locked by BitLocker"));
    assert!(warns(&report, "holds it encrypted"));
    assert!(!warns(&report, "no drive letter"), "{:?}", report.warnings);
    assert_eq!(host.log(), ["freeze P:", "release P:"]);
    let mut expected = disk;
    expected[PART1_AT..PART1_AT + PART_BYTES].copy_from_slice(&shadow);
    assert_eq!(run.restored(), expected);
}

#[test]
fn a_locked_bitlocker_volume_sits_beside_a_locked_fat_one() {
    let mut disk = build_gpt_disk();
    seal(&mut disk, PART1_AT, 0xC7);
    let run = Run::new(disk.clone());
    let mut host = FakeHost {
        unfreezable: vec!["Q:".into()],
        holdable: vec!["Q:".into()],
        sealed: vec!["P:".into()],
        ..Default::default()
    };
    host.mount("P:", PART1_AT, None);
    host.mount("Q:", PART2_AT, None);

    let report = run.backup(SnapshotMode::Auto, &mut host).unwrap();

    assert_eq!(report.sealed_volumes, ["P:"]);
    assert_eq!(report.locked_volumes, ["Q:"]);
    assert_eq!(host.log(), ["hold Q:", "unhold Q:"]);
    assert_eq!(run.restored(), disk);
}

#[test]
fn a_disk_with_only_locked_volumes_claims_no_shadow_copy() {
    let mut disk = build_gpt_disk();
    seal(&mut disk, PART1_AT, 0xC7);
    seal(&mut disk, PART2_AT, 0x3C);
    let run = Run::new(disk.clone());
    let mut host = FakeHost::default();
    host.mount("P:", PART1_AT, None);
    host.mount("Q:", PART2_AT, None);
    host.sealed = vec!["P:".into(), "Q:".into()];

    let report = run.backup(SnapshotMode::Auto, &mut host).unwrap();

    assert_eq!(report.sealed_volumes, ["P:", "Q:"]);
    assert!(report.snapshot_volumes.is_empty());
    assert!(!report.used_snapshot);
    assert!(host.log().is_empty(), "{:?}", host.log());
    assert!(host.asked_writers.is_empty());
    assert_eq!(run.restored(), disk);
}

#[test]
fn a_volume_unlocked_during_the_read_leaves_no_image() {
    let mut disk = build_gpt_disk();
    seal(&mut disk, PART2_AT, 0xC7);
    let run = Run::new(disk);
    let mut host = FakeHost::default();
    host.mount("Q:", PART2_AT, None);
    host.opens_midway.push("Q:".into());

    let err = run.backup(SnapshotMode::Auto, &mut host).unwrap_err();

    assert!(err.to_string().contains("was unlocked while"), "{err}");
    assert!(!run.image().exists(), "a partial image was left");
}

/// Both the disk and the system have to say BitLocker: ciphertext that
/// Windows does not report as locked is not waved through.
#[test]
fn a_bitlocker_volume_not_reported_locked_is_still_refused() {
    let mut disk = build_gpt_disk();
    seal(&mut disk, PART2_AT, 0xC7);
    let run = Run::new(disk);
    let mut host = FakeHost::default();
    host.mount("Q:", PART2_AT, None);
    host.unfreezable.push("Q:".into());

    let err = run.backup(SnapshotMode::Auto, &mut host).unwrap_err();

    assert!(err.to_string().contains("cannot take a copy"), "{err}");

    // And "locked" alone, without BitLocker on the disk, is not enough.
    let plain = Run::new(build_gpt_disk());
    let mut host = FakeHost::default();
    host.mount("Q:", PART2_AT, None);
    host.sealed.push("Q:".into());
    host.unfreezable.push("Q:".into());
    let err = plain.backup(SnapshotMode::Auto, &mut host).unwrap_err();
    assert!(err.to_string().contains("cannot take a copy"), "{err}");
}

#[test]
fn demanding_a_shadow_copy_does_not_accept_a_locked_bitlocker_volume() {
    let mut disk = build_gpt_disk();
    seal(&mut disk, PART2_AT, 0xC7);
    let run = Run::new(disk);
    let mut host = FakeHost::default();
    host.mount("Q:", PART2_AT, None);
    host.sealed.push("Q:".into());

    let err = run.backup(SnapshotMode::Require, &mut host).unwrap_err();

    assert!(err.to_string().contains("locked by BitLocker"), "{err}");
    assert!(!run.image().exists());
}

#[test]
fn a_single_locked_volume_is_refused_whatever_the_option() {
    let run = Run::new(build_ntfs_volume());
    for mode in [
        SnapshotMode::Auto,
        SnapshotMode::Never,
        SnapshotMode::Require,
    ] {
        let mut host = FakeHost {
            not_a_disk: true,
            sealed: vec![run.disk.to_str().unwrap().to_string()],
            ..Default::default()
        };

        let err = run.backup(mode, &mut host).unwrap_err();

        assert!(err.to_string().contains("locked by BitLocker"), "{err}");
        assert!(!run.image().exists());
    }
}

#[test]
fn without_shadow_copies_a_locked_volume_is_not_called_unflushed() {
    let mut disk = build_gpt_disk();
    seal(&mut disk, PART2_AT, 0xC7);
    let run = Run::new(disk);
    let mut host = FakeHost::default();
    host.mount("P:", PART1_AT, None);
    host.mount("Q:", PART2_AT, None);
    host.sealed.push("Q:".into());

    let report = run.backup(SnapshotMode::Never, &mut host).unwrap();

    assert!(
        warns(&report, "P: was still mounted"),
        "{:?}",
        report.warnings
    );
    assert!(warns(&report, "locked by BitLocker: Q:"));
    assert!(!warns(&report, "Q: were still mounted"));
    assert!(report.sealed_volumes.is_empty());
}

/// A boot sector of a BitLocker To Go volume, as the disk holds it.
fn to_go_boot(at: usize, disk: &mut [u8]) {
    disk[at + 3..at + 11].copy_from_slice(b"MSWIN4.1");
    disk[at + 424..at + 440].copy_from_slice(&[
        0x3B, 0xD6, 0x67, 0x49, 0x29, 0x2E, 0xD8, 0x4A, 0x83, 0x99, 0xF6, 0xA3, 0x39, 0xE3, 0xD0,
        0x01,
    ]);
}

/// An unlocked BitLocker FAT volume gets no shadow copy, and the disk under
/// it is ciphertext: it has to be read through the lock.
#[test]
fn a_locked_bitlocker_fat_volume_is_read_through_the_lock() {
    let mut disk = build_gpt_disk();
    disk[PART2_AT..PART2_AT + PART_BYTES].fill(0xC7);
    to_go_boot(PART2_AT, &mut disk);
    let run = Run::new(disk);
    let mut host = fat_q_host(&run, "Q:");
    let plain = vec![0x5A; PART_BYTES];
    host.plaintext
        .push(("Q:".to_string(), run.file("q.plain", &plain)));

    let report = run.backup(SnapshotMode::Auto, &mut host).unwrap();

    assert_eq!(report.locked_volumes, ["Q:"]);
    assert_eq!(run.restored()[PART2_AT..PART2_AT + PART_BYTES], plain[..]);
    assert!(warns(&report, "contents decrypted"));
    assert!(!warns(&report, "holds it encrypted"));
    assert!(
        !warns(&report, "read from the disk"),
        "{:?}",
        report.warnings
    );
    let log = host.log();
    assert_eq!(log[0], "hold Q:");
    assert!(log.contains(&"unhold Q:".to_string()), "{log:?}");
}

#[test]
fn a_bitlocker_volume_read_from_the_disk_is_called_encrypted() {
    let name = r"\\?\Volume{bbbbbbbb-0000-0000-0000-000000000000}\";
    let mut disk = build_gpt_disk();
    disk[PART2_AT..PART2_AT + PART_BYTES].fill(0xC7);
    disk[PART2_AT + 3..PART2_AT + 11].copy_from_slice(b"-FVE-FS-");
    let run = Run::new(disk.clone());
    let mut host = fat_q_host(&run, name);
    host.holdable.clear();

    let report = run.backup(SnapshotMode::Auto, &mut host).unwrap();

    assert!(warns(&report, "holds it encrypted"));
    assert!(!warns(&report, "contents decrypted"));
    assert_eq!(
        run.restored()[PART2_AT..PART2_AT + PART_BYTES],
        disk[PART2_AT..PART2_AT + PART_BYTES]
    );
}

#[test]
fn a_single_unlocked_bitlocker_volume_is_said_to_be_stored_decrypted() {
    for decrypting in [true, false] {
        let run = Run::new(build_gpt_disk());
        let mut host = FakeHost {
            not_a_disk: true,
            ..Default::default()
        };
        if decrypting {
            host.decrypting.push(run.disk.to_str().unwrap().to_string());
        }

        let report = run.backup(SnapshotMode::Auto, &mut host).unwrap();

        assert_eq!(warns(&report, "contents decrypted"), decrypting);
    }
}

#[test]
fn a_copy_shorter_than_its_file_system_stops_the_backup() {
    let run = Run::new(build_gpt_disk());
    let mut host = FakeHost::default();
    let half = build_ntfs_volume()[..PART_BYTES / 2].to_vec();
    host.mount("P:", PART1_AT, Some(run.file("p.shadow", &half)));

    let err = run.backup(SnapshotMode::Auto, &mut host).unwrap_err();

    assert!(err.to_string().contains("file system"), "{err}");
    assert!(!run.image().exists());
    assert_eq!(host.log(), ["freeze P:", "release P:"]);
}

#[test]
fn a_volume_that_cannot_be_frozen_stops_the_backup() {
    let run = Run::new(build_gpt_disk());
    let mut host = FakeHost::default();
    host.mount(
        "P:",
        PART1_AT,
        Some(run.file("p.shadow", &build_ntfs_volume())),
    );
    host.mount("Q:", PART2_AT, None);

    let err = run.backup(SnapshotMode::Auto, &mut host).unwrap_err();

    assert!(err.to_string().contains("Q:"), "{err}");
    assert!(!run.image().exists(), "an image was left behind");
    assert_eq!(host.log(), ["freeze P:", "release P:"]);
}

#[test]
fn a_volume_that_matches_no_partition_is_refused_before_anything_is_frozen() {
    let run = Run::new(build_gpt_disk());
    let mut host = FakeHost::default();
    host.mount(
        "P:",
        PART1_AT,
        Some(run.file("p.shadow", &build_ntfs_volume())),
    );
    host.mount("Q:", PART2_AT + SECTOR, None);

    assert!(run.backup(SnapshotMode::Auto, &mut host).is_err());
    assert!(host.log().is_empty());
    assert!(!run.image().exists());
}

#[test]
fn without_a_shadow_copy_service_a_mounted_disk_is_refused() {
    let run = Run::new(build_gpt_disk());
    let mut host = FakeHost {
        cannot_freeze_at_all: true,
        ..Default::default()
    };
    host.mount("P:", PART1_AT, None);

    let err = run.backup(SnapshotMode::Auto, &mut host).unwrap_err();
    assert!(err.to_string().contains("--no-vss"), "{err}");
}

#[test]
fn turning_shadow_copies_off_reads_the_disk_and_says_so() {
    let disk = build_gpt_disk();
    let run = Run::new(disk.clone());
    let mut host = FakeHost::default();
    host.mount("P:", PART1_AT, Some(run.file("p.shadow", &newer_volume())));

    let report = run.backup(SnapshotMode::Never, &mut host).unwrap();

    assert!(!report.used_snapshot);
    assert!(report.snapshot_volumes.is_empty());
    assert!(report.warnings.iter().any(|w| w.contains("still mounted")));
    assert!(host.log().is_empty());
    assert_eq!(run.restored(), disk);
}

#[test]
fn requiring_a_shadow_copy_of_an_idle_disk_is_refused() {
    let run = Run::new(build_gpt_disk());
    let mut host = FakeHost::default();
    assert!(run.backup(SnapshotMode::Require, &mut host).is_err());
    // With the default, such a disk is simply read.
    assert!(
        !run.backup(SnapshotMode::Auto, &mut host)
            .unwrap()
            .used_snapshot
    );
}

#[test]
fn stopping_the_backup_releases_the_copies() {
    let run = Run::new(build_gpt_disk());
    let mut host = FakeHost::default();
    host.mount(
        "P:",
        PART1_AT,
        Some(run.file("p.shadow", &build_ntfs_volume())),
    );

    let err = backup_with_host(
        run.disk.to_str().unwrap(),
        &run.image(),
        &BackupOptions {
            block_size: BLOCK,
            ..Default::default()
        },
        &mut |_: &Progress| false,
        &mut host,
    )
    .unwrap_err();

    assert!(matches!(err, Error::Cancelled), "{err}");
    assert_eq!(host.log(), ["freeze P:", "release P:"]);
    assert!(!run.image().exists());
}

// ---------------------------------------------------------------------
// An MBR disk with logical partitions
// ---------------------------------------------------------------------

/// A volume inside an extended partition is matched to its partition like
/// any other, and the EBRs around it -- which no volume handle can show --
/// come from the disk.
#[test]
fn a_logical_partition_is_read_from_its_copy_and_the_ebr_chain_from_the_disk() {
    let disk = build_mbr_disk();
    let run = Run::new(disk.clone());
    let shadow = newer_volume();
    let l1 = MBR_LOGICAL1_LBA as usize * SECTOR;
    let l2 = MBR_LOGICAL2_LBA as usize * SECTOR;
    let p1 = MBR_PRIMARY_LBA as usize * SECTOR;
    let mut host = FakeHost::default();
    host.mount("C:", p1, Some(run.file("c.shadow", &build_ntfs_volume())));
    host.mount("E:", l1, Some(run.file("e.shadow", &shadow)));
    host.mount("F:", l2, Some(run.file("f.shadow", &shadow)));

    let report = run.backup(SnapshotMode::Auto, &mut host).unwrap();

    assert_eq!(report.snapshot_volumes, ["C:", "E:", "F:"]);
    assert!(!report
        .warnings
        .iter()
        .any(|w| w.contains("no drive letter")));
    let log = host.log();
    assert_eq!(log.len(), 6, "a copy was not released: {log:?}");

    let mut expected = disk;
    for at in [l1, l2] {
        expected[at..at + PART_BYTES].copy_from_slice(&shadow);
    }
    let restored = run.restored();
    for lba in [MBR_EBR1_LBA, MBR_EBR2_LBA] {
        let at = lba as usize * SECTOR;
        assert_eq!(
            restored[at..at + SECTOR],
            expected[at..at + SECTOR],
            "EBR at {lba}"
        );
    }
    assert_eq!(restored, expected);
}

/// The same disk with a volume mounted that matches no partition of the
/// table, here one that starts a sector inside a logical partition.
#[test]
fn a_volume_inside_an_extended_partition_that_matches_nothing_is_refused() {
    let run = Run::new(build_mbr_disk());
    let mut host = FakeHost::default();
    let l1 = MBR_LOGICAL1_LBA as usize * SECTOR;
    host.mount(
        "E:",
        l1 + SECTOR,
        Some(run.file("e.shadow", &build_ntfs_volume())),
    );
    assert!(run.backup(SnapshotMode::Auto, &mut host).is_err());
    assert!(host.log().is_empty());
}

#[test]
fn a_set_taken_at_one_moment_is_said_to_be_one() {
    let disk = build_gpt_disk();
    let run = Run::new(disk);
    let mut host = FakeHost {
        sets: true,
        ..Default::default()
    };
    host.mount(
        "P:",
        PART1_AT,
        Some(run.file("p.shadow", &build_ntfs_volume())),
    );
    host.mount("Q:", PART2_AT, Some(run.file("q.shadow", &newer_volume())));

    let report = run.backup(SnapshotMode::Auto, &mut host).unwrap();

    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("P:, Q:") && w.contains("one set ({the-set})")),
        "{:?}",
        report.warnings
    );
    assert!(!report
        .warnings
        .iter()
        .any(|w| w.contains("one after another")));
    assert_eq!(host.asked_writers, [Writers::Auto]);
    assert_eq!(host.log().len(), 4, "a copy was not released");
}

#[test]
fn a_volume_nothing_can_write_to_and_no_copy_can_be_made_of_is_read_from_the_disk() {
    let disk = build_gpt_disk();
    let run = Run::new(disk.clone());
    let shadow = newer_volume();
    let name = r"\\?\Volume{aaaaaaaa-0000-0000-0000-000000000000}\";
    let mut host = FakeHost {
        unfreezable: vec![name.to_string()],
        ..Default::default()
    };
    host.mount("P:", PART1_AT, Some(run.file("p.shadow", &shadow)));
    host.mount(name, PART2_AT, None);

    let report = run.backup(SnapshotMode::Auto, &mut host).unwrap();

    assert_eq!(report.snapshot_volumes, ["P:"]);
    assert_eq!(host.log(), ["freeze P:", "release P:"]);
    assert!(report
        .warnings
        .iter()
        .any(|w| w.contains(name) && w.contains("read directly from the disk")));
    let mut expected = disk;
    expected[PART1_AT..PART1_AT + PART_BYTES].copy_from_slice(&shadow);
    assert_eq!(run.restored(), expected);
}

#[test]
fn a_mounted_volume_that_cannot_have_a_copy_stops_the_backup_before_any_is_taken() {
    let disk = build_gpt_disk();
    let run = Run::new(disk);
    let mut host = FakeHost {
        unfreezable: vec!["Q:".to_string()],
        ..Default::default()
    };
    host.mount(
        "P:",
        PART1_AT,
        Some(run.file("p.shadow", &build_ntfs_volume())),
    );
    host.mount("Q:", PART2_AT, None);

    let err = run
        .backup(SnapshotMode::Auto, &mut host)
        .unwrap_err()
        .to_string();

    assert!(
        err.contains("Q:") && err.contains("cannot take a copy"),
        "{err}"
    );
    assert!(err.contains("--no-vss"), "{err}");
    assert!(
        host.log().is_empty(),
        "nothing may be frozen: {:?}",
        host.log()
    );
    assert!(!run.image().exists());
}

/// P: is NTFS and gets a shadow copy; Q: is a FAT volume that is locked.
fn fat_q_host(run: &Run, q: &str) -> FakeHost {
    let mut host = FakeHost {
        unfreezable: vec![q.to_string()],
        holdable: vec![q.to_string()],
        ..Default::default()
    };
    host.mount("P:", PART1_AT, Some(run.file("p.shadow", &newer_volume())));
    host.mount(q, PART2_AT, None);
    host
}

#[test]
fn a_fat_volume_is_locked_for_the_whole_read_and_taken_from_the_disk() {
    let disk = build_gpt_disk();
    let run = Run::new(disk.clone());
    let mut host = fat_q_host(&run, "Q:");

    let report = run.backup(SnapshotMode::Auto, &mut host).unwrap();

    assert_eq!(report.snapshot_volumes, ["P:"]);
    assert_eq!(report.locked_volumes, ["Q:"]);
    // Locked before the copy is taken, and let go only after the reading is
    // over: after the copy is released, not before.
    assert_eq!(
        host.log(),
        ["hold Q:", "freeze P:", "release P:", "unhold Q:"]
    );
    assert!(report
        .warnings
        .iter()
        .any(|w| w.contains("Q:") && w.contains("locked and dismounted")));
    let mut expected = disk;
    expected[PART1_AT..PART1_AT + PART_BYTES].copy_from_slice(&newer_volume());
    assert_eq!(run.restored(), expected);
}

#[test]
fn a_volume_with_a_shadow_copy_is_never_locked() {
    let run = Run::new(build_gpt_disk());
    let mut host = fat_q_host(&run, "Q:");
    host.holdable.push("P:".to_string());

    run.backup(SnapshotMode::Auto, &mut host).unwrap();

    assert!(
        !host.log().iter().any(|l| l == "hold P:"),
        "{:?}",
        host.log()
    );
}

#[test]
fn a_lock_that_fails_stops_the_backup_and_lets_go_of_the_others() {
    let run = Run::new(build_gpt_disk());
    let mut host = FakeHost {
        unfreezable: vec!["P:".to_string(), "Q:".to_string()],
        holdable: vec!["P:".to_string()],
        hold_fails: vec!["Q:".to_string()],
        ..Default::default()
    };
    host.mount("P:", PART1_AT, None);
    host.mount("Q:", PART2_AT, None);

    let err = run
        .backup(SnapshotMode::Auto, &mut host)
        .unwrap_err()
        .to_string();

    assert!(err.contains("Q:") && err.contains("file open"), "{err}");
    assert!(err.contains("--no-vss") && err.contains("offline"), "{err}");
    assert_eq!(host.log(), ["hold P:", "unhold P:"]);
    assert!(!run.image().exists());
}

#[test]
fn a_fat_volume_nobody_can_reach_is_read_directly_when_it_cannot_be_locked() {
    let disk = build_gpt_disk();
    let run = Run::new(disk.clone());
    let name = r"\\?\Volume{bbbbbbbb-0000-0000-0000-000000000000}\";
    let mut host = fat_q_host(&run, name);
    host.holdable.clear();
    host.hold_fails.push(name.to_string());

    let report = run.backup(SnapshotMode::Auto, &mut host).unwrap();

    assert!(report.locked_volumes.is_empty());
    assert!(report
        .warnings
        .iter()
        .any(|w| w.contains("could not be locked") && w.contains("read directly")));
    assert_eq!(host.log(), ["freeze P:", "release P:"]);
}

#[test]
fn a_fat_volume_nobody_can_reach_is_locked_when_that_works() {
    let run = Run::new(build_gpt_disk());
    let name = r"\\?\Volume{bbbbbbbb-0000-0000-0000-000000000000}\";
    let mut host = fat_q_host(&run, name);

    let report = run.backup(SnapshotMode::Auto, &mut host).unwrap();

    assert_eq!(report.locked_volumes, [name]);
}

#[test]
fn turning_shadow_copies_off_locks_nothing() {
    let run = Run::new(build_gpt_disk());
    let mut host = fat_q_host(&run, "Q:");

    let report = run.backup(SnapshotMode::Never, &mut host).unwrap();

    assert!(report.locked_volumes.is_empty());
    assert!(host.log().is_empty(), "{:?}", host.log());
}

#[test]
fn demanding_a_shadow_copy_does_not_accept_a_lock_instead() {
    let run = Run::new(build_gpt_disk());
    let mut host = fat_q_host(&run, "Q:");

    let err = run
        .backup(SnapshotMode::Require, &mut host)
        .unwrap_err()
        .to_string();

    assert!(
        err.contains("Q:") && err.contains("cannot take a copy"),
        "{err}"
    );
    assert!(host.log().is_empty(), "{:?}", host.log());
}

#[test]
fn a_volume_that_cannot_be_frozen_and_is_not_lockable_is_still_refused() {
    // Locked BitLocker: the service refuses it, and it is not FAT.
    let run = Run::new(build_gpt_disk());
    let mut host = FakeHost {
        unfreezable: vec!["Q:".to_string()],
        ..Default::default()
    };
    host.mount(
        "P:",
        PART1_AT,
        Some(run.file("p.shadow", &build_ntfs_volume())),
    );
    host.mount("Q:", PART2_AT, None);

    let err = run
        .backup(SnapshotMode::Auto, &mut host)
        .unwrap_err()
        .to_string();

    assert!(
        err.contains("Q:") && err.contains("cannot take a copy"),
        "{err}"
    );
    assert!(host.log().is_empty());
}

/// Only the volumes that are asked for are copied or locked.
#[test]
fn a_volume_that_was_not_chosen_is_not_frozen() {
    let run = Run::new(build_gpt_disk());
    let mut host = FakeHost::default();
    host.mount(
        "P:",
        PART1_AT,
        Some(run.file("p.shadow", &build_ntfs_volume())),
    );
    // Neither a copy nor a lock can be had of this one.
    host.mount("Q:", PART2_AT, None);
    let opts = BackupOptions {
        block_size: BLOCK,
        partitions: Some(vec![dsnap_core::partitions::PartitionId::Start(
            PART1_AT as u64,
        )]),
        ..Default::default()
    };
    let report = backup_with_host(
        run.disk.to_str().unwrap(),
        &run.image(),
        &opts,
        &mut |_: &Progress| true,
        &mut host,
    )
    .unwrap();
    assert_eq!(report.snapshot_volumes, ["P:"]);
    let w = report.warnings.join("\n");
    assert!(!w.contains("read directly"), "it was not read at all: {w}");
    assert_eq!(host.log(), ["freeze P:", "release P:"]);
    let restored = run.restored();
    let want = build_gpt_disk();
    assert!(restored[..PART1_AT + 4 * CLUSTER] == want[..PART1_AT + 4 * CLUSTER]);
    assert!(restored[PART2_AT..PART2_AT + PART_BYTES]
        .iter()
        .all(|&b| b == 0));
}

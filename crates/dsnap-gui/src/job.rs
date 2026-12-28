//! Jobs: the writing and reading the engine does, run on a worker thread.
//!
//! [`run`] is the one place that calls the engine's backup, restore and
//! verify functions. It gets plain data, so the tests drive it with files,
//! and the demo backend never reaches it. The interface only sees
//! [`Update`]s coming in over a channel.

use dsnap_core::backup::{backup, BackupOptions, ParentSource, Progress};
use dsnap_core::error::Error as CoreError;
use dsnap_core::restore::{restore, RestoreOptions};
use dsnap_core::unmount;
use dsnap_core::verify::{self, VerifyReport};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::thread::JoinHandle;

/// What the worker is doing right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Backup,
    /// Checking the image that is about to be restored.
    CheckImage,
    /// Writing to the target. From here on a failure leaves it unusable.
    Restore,
    Verify,
    Compare,
}

/// One image of a backup queue, or the restore, as plain data.
#[derive(Debug, Clone)]
pub struct BackupStep {
    pub label: String,
    pub source: String,
    pub image: PathBuf,
    pub opts: BackupOptions,
    /// Bytes the step is expected to read, for speed and time left.
    pub bytes_total: u64,
    /// Checked after writing, with the parent when it is differential.
    pub verify_parent: Option<PathBuf>,
    /// Mount points the user agreed to have unmounted while this is read.
    pub unmount: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct RestoreStep {
    pub label: String,
    pub image: PathBuf,
    pub parent: Option<PathBuf>,
    pub password: Option<String>,
    pub target: String,
    pub opts: RestoreOptions,
    pub bytes_total: u64,
}

#[derive(Debug, Clone)]
pub enum JobSpec {
    /// Images of several disks, one after the other.
    Backup {
        steps: Vec<BackupStep>,
        verify_after: bool,
    },
    Restore(RestoreStep),
    Verify {
        label: String,
        image: PathBuf,
        parent: Option<PathBuf>,
        password: Option<String>,
        bytes_total: u64,
    },
    Compare {
        label: String,
        image: PathBuf,
        source: String,
        parent: Option<PathBuf>,
        password: Option<String>,
        bytes_total: u64,
    },
}

impl JobSpec {
    /// The kind of work, for the title of the progress panel.
    pub fn kind(&self) -> &'static str {
        match self {
            JobSpec::Backup { .. } => "backup",
            JobSpec::Restore(_) => "restore",
            JobSpec::Verify { .. } => "verify",
            JobSpec::Compare { .. } => "compare",
        }
    }
}

/// What a check of an image found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Check {
    /// Every block matches its checksum. `without_parent` blocks live in a
    /// parent that was not given, and were not looked at.
    Passed {
        blocks: u64,
        without_parent: u64,
        lost_at_backup: u64,
    },
    Damaged {
        bad: usize,
        unreadable: usize,
    },
    /// A comparison with the source: blocks that differ.
    Differs {
        blocks: usize,
    },
    Cancelled,
    Failed(String),
}

/// What a finished step produced.
#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    pub files: Vec<PathBuf>,
    pub bytes_stored: u64,
    pub source_size: u64,
    /// Things the engine wants the user to read, in its own words.
    pub warnings: Vec<String>,
    pub changes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// Finished. For a backup, `verify` says what the check after writing
    /// found; `None` when it was not asked for.
    Done {
        report: Report,
        verify: Option<Check>,
    },
    /// Stopped on purpose. The text says what state the target or image is in.
    Cancelled {
        note: String,
    },
    /// A restore that had started writing and did not finish.
    Incomplete {
        target: String,
        reason: String,
    },
    Failed(String),
    /// Not started, because an earlier step was stopped.
    Skipped,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    pub label: String,
    pub outcome: Outcome,
}

/// What the worker sends back, in order.
#[derive(Debug, Clone, PartialEq)]
pub enum Update {
    /// Step `index` of `total` has started in `phase`.
    Phase {
        index: usize,
        total: usize,
        phase: Phase,
        label: String,
    },
    Progress {
        done: u64,
        total: u64,
        bytes_total: u64,
    },
    Log(String),
    /// The last update. Always sent, even after a panic.
    Finished(Vec<Step>),
}

/// The interface's end of a running job.
pub struct JobHandle {
    rx: Receiver<Update>,
    cancel: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    finished: bool,
    label: String,
}

impl JobHandle {
    /// Everything the worker has sent since the last call. A worker that
    /// vanished without its last message is reported as failed, so the
    /// interface never waits for something that will not come.
    pub fn drain(&mut self, out: &mut Vec<Update>) {
        if self.finished {
            return;
        }
        loop {
            match self.rx.try_recv() {
                Ok(Update::Finished(steps)) => {
                    out.push(Update::Finished(steps));
                    self.finished = true;
                    break;
                }
                Ok(u) => out.push(u),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    out.push(Update::Finished(vec![Step {
                        label: self.label.clone(),
                        outcome: Outcome::Failed("the worker thread ended without a result".into()),
                    }]));
                    self.finished = true;
                    break;
                }
            }
        }
        if self.finished {
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    /// Ask the job to stop at its next block. Nothing is forced.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// Start `spec` on a worker thread.
pub fn spawn(spec: JobSpec) -> JobHandle {
    let (tx, rx) = channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = cancel.clone();
    let label = spec.kind().to_string();
    let thread = std::thread::Builder::new()
        .name("dsnap-job".into())
        .spawn(move || {
            let steps = run(spec, &tx, &worker_cancel);
            let _ = tx.send(Update::Finished(steps));
        })
        .ok();
    JobHandle {
        rx,
        cancel,
        thread,
        finished: false,
        label,
    }
}

/// A job whose updates come from the caller instead of the engine. The demo
/// backend uses it to animate a job without writing anything.
pub fn manual(label: &str) -> (Sender<Update>, Arc<AtomicBool>, JobHandle) {
    let (tx, rx) = channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let handle = JobHandle {
        rx,
        cancel: cancel.clone(),
        thread: None,
        finished: false,
        label: label.to_string(),
    };
    (tx, cancel, handle)
}

/// Run a job to its end. Each step is guarded: a panic inside the engine
/// becomes that step's failure, and the steps after it are skipped.
pub fn run(spec: JobSpec, tx: &Sender<Update>, cancel: &AtomicBool) -> Vec<Step> {
    match spec {
        JobSpec::Backup {
            steps,
            verify_after,
        } => {
            let total = steps.len();
            let mut out = Vec::with_capacity(total);
            let mut stop = false;
            for (index, step) in steps.into_iter().enumerate() {
                if stop || cancel.load(Ordering::Relaxed) {
                    out.push(Step {
                        label: step.label,
                        outcome: Outcome::Skipped,
                    });
                    stop = true;
                    continue;
                }
                let label = step.label.clone();
                let outcome =
                    guarded(|| backup_step(index, total, &step, verify_after, tx, cancel));
                stop = matches!(
                    outcome,
                    Outcome::Cancelled { .. } | Outcome::Incomplete { .. }
                );
                out.push(Step { label, outcome });
            }
            out
        }
        JobSpec::Restore(step) => {
            let label = step.label.clone();
            let outcome = guarded(|| restore_step(&step, tx, cancel));
            vec![Step { label, outcome }]
        }
        JobSpec::Verify {
            label,
            image,
            parent,
            password,
            bytes_total,
        } => {
            let outcome = guarded(|| {
                phase(tx, Phase::Verify, &label);
                let mut cb = reporter(tx, cancel, bytes_total);
                let r = verify::verify(&image, parent.as_deref(), password.as_deref(), &mut cb);
                let check = verify_check(r);
                Outcome::Done {
                    report: Report::empty(&image),
                    verify: Some(check),
                }
            });
            vec![Step { label, outcome }]
        }
        JobSpec::Compare {
            label,
            image,
            source,
            parent,
            password,
            bytes_total,
        } => {
            let outcome = guarded(|| {
                phase(tx, Phase::Compare, &label);
                let mut cb = reporter(tx, cancel, bytes_total);
                let r = verify::compare_with_source(
                    &image,
                    &source,
                    parent.as_deref(),
                    password.as_deref(),
                    &mut cb,
                );
                match r {
                    Ok(c) if c.is_identical() => Outcome::Done {
                        report: Report::empty(&image),
                        verify: Some(Check::Passed {
                            blocks: c.blocks_compared,
                            without_parent: 0,
                            lost_at_backup: 0,
                        }),
                    },
                    Ok(c) => Outcome::Done {
                        report: Report::empty(&image),
                        verify: Some(Check::Differs {
                            blocks: c.differing_blocks.len(),
                        }),
                    },
                    Err(CoreError::Cancelled) => Outcome::Cancelled {
                        note: "The comparison was stopped. Nothing was changed.".into(),
                    },
                    Err(e) => Outcome::Failed(e.to_string()),
                }
            });
            vec![Step { label, outcome }]
        }
    }
}

/// Turn a panic inside `f` into a failure.
fn guarded(f: impl FnOnce() -> Outcome) -> Outcome {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(o) => o,
        Err(p) => {
            let text = p
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| p.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".into());
            Outcome::Failed(format!("internal error: {text}"))
        }
    }
}

fn phase(tx: &Sender<Update>, phase: Phase, label: &str) {
    let _ = tx.send(Update::Phase {
        index: 0,
        total: 1,
        phase,
        label: label.to_string(),
    });
}

/// Progress from the engine, forwarded with the byte count the step expects.
/// Returning `false` is what stops the engine: it checks at every reporting
/// point and unwinds from there.
fn reporter<'a>(
    tx: &'a Sender<Update>,
    cancel: &'a AtomicBool,
    bytes_total: u64,
) -> impl FnMut(&Progress) -> bool + 'a {
    move |p: &Progress| {
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        let _ = tx.send(Update::Progress {
            done: p.blocks_done,
            total: p.blocks_total,
            bytes_total,
        });
        true
    }
}

fn backup_step(
    index: usize,
    total: usize,
    step: &BackupStep,
    verify_after: bool,
    tx: &Sender<Update>,
    cancel: &AtomicBool,
) -> Outcome {
    let _ = tx.send(Update::Phase {
        index,
        total,
        phase: Phase::Backup,
        label: step.label.clone(),
    });
    let _ = tx.send(Update::Log(format!(
        "Writing {} to {}",
        step.source,
        step.image.display()
    )));
    let mut away = None;
    if !step.unmount.is_empty() {
        let parent = match &step.opts.parent {
            Some(ParentSource::Image(p) | ParentSource::Hashes(p)) => Some(p.as_path()),
            None => None,
        };
        let needed: Vec<&Path> = std::iter::once(step.image.as_path())
            .chain(parent)
            .collect();
        match unmount::take_away(
            &step.source,
            step.opts.partitions.as_deref(),
            Some(&step.unmount),
            &needed,
        ) {
            Ok(taken) => {
                for m in taken.mounts() {
                    let _ = tx.send(Update::Log(format!("Unmounted {}", m.describe())));
                }
                away = Some(taken);
            }
            Err(e) => return Outcome::Failed(e.to_string()),
        }
    }
    let mut cb = reporter(tx, cancel, step.bytes_total);
    let written = backup(&step.source, &step.image, &step.opts, &mut cb);
    // Mounted again whatever came of it, and before the image is checked.
    let mut left = Vec::new();
    if let Some(a) = &mut away {
        let count = a.mounts().len();
        left = a.restore();
        if left.is_empty() && count > 0 {
            let _ = tx.send(Update::Log("Mounted again".into()));
        }
    }
    let r = match written {
        Ok(r) => r,
        Err(CoreError::Cancelled) => {
            let mut note = format!(
                "Stopped while writing {}. The partial image was removed.",
                step.image.display()
            );
            for problem in &left {
                note.push(' ');
                note.push_str(problem);
            }
            return Outcome::Cancelled { note };
        }
        Err(e) => {
            let mut why = e.to_string();
            for problem in &left {
                why.push('\n');
                why.push_str(problem);
            }
            return Outcome::Failed(why);
        }
    };
    let report = Report {
        files: r.parts.clone(),
        bytes_stored: r.stored_bytes,
        source_size: r.source_size,
        warnings: left.into_iter().chain(r.warnings.iter().cloned()).collect(),
        changes: r
            .snapshot_volumes
            .iter()
            .map(|v| format!("read from its own shadow copy: {v}"))
            .collect(),
    };
    if !verify_after {
        return Outcome::Done {
            report,
            verify: None,
        };
    }
    // The image is complete at this point. A cancel now leaves it written
    // but unchecked, and the result says so.
    let _ = tx.send(Update::Phase {
        index,
        total,
        phase: Phase::Verify,
        label: step.label.clone(),
    });
    let mut vcb = reporter(tx, cancel, step.bytes_total);
    let password = step.opts.password.clone();
    let check = verify_check(verify::verify(
        &step.image,
        step.verify_parent.as_deref(),
        password.as_deref(),
        &mut vcb,
    ));
    Outcome::Done {
        report,
        verify: Some(check),
    }
}

fn restore_step(step: &RestoreStep, tx: &Sender<Update>, cancel: &AtomicBool) -> Outcome {
    if step.opts.check_image {
        let _ = tx.send(Update::Phase {
            index: 0,
            total: 1,
            phase: Phase::CheckImage,
            label: step.label.clone(),
        });
        let mut cb = reporter(tx, cancel, step.bytes_total);
        match verify::verify(
            &step.image,
            step.parent.as_deref(),
            step.password.as_deref(),
            &mut cb,
        ) {
            Ok(r) if r.is_ok() => {}
            Ok(r) => {
                return Outcome::Failed(format!(
                "The image is damaged ({} bad block(s), {} unreadable). Nothing was written to {}.",
                r.bad_blocks.len(),
                r.unreadable_blocks.len(),
                step.target
            ))
            }
            Err(CoreError::Cancelled) => {
                return Outcome::Cancelled {
                    note: format!(
                        "The check was stopped. Nothing was written to {}.",
                        step.target
                    ),
                }
            }
            Err(e) => {
                return Outcome::Failed(format!("{e}. Nothing was written to {}.", step.target))
            }
        }
    }

    let _ = tx.send(Update::Phase {
        index: 0,
        total: 1,
        phase: Phase::Restore,
        label: step.label.clone(),
    });
    // The image was checked above, when asked for; the engine does not check
    // it a second time.
    // The password and the parent are the step's own fields; the options
    // carry the rest.
    let mut opts = step.opts.clone();
    opts.check_image = false;
    opts.password = step.password.clone();
    opts.parent = step.parent.clone();
    let mut cb = reporter(tx, cancel, step.bytes_total);
    match restore(&step.image, &step.target, &opts, &mut cb) {
        Ok(r) => Outcome::Done {
            report: Report {
                files: vec![r.target.clone()],
                bytes_stored: r.bytes_written,
                source_size: r.source_size,
                warnings: r.warnings,
                changes: r.changes,
            },
            verify: None,
        },
        Err(CoreError::TargetIncomplete { target, reason }) => Outcome::Incomplete {
            target: target.display().to_string(),
            reason,
        },
        Err(CoreError::Cancelled) => Outcome::Cancelled {
            note: format!("Stopped before anything was written to {}.", step.target),
        },
        Err(e) => Outcome::Failed(e.to_string()),
    }
}

fn verify_check(r: dsnap_core::Result<VerifyReport>) -> Check {
    match r {
        Ok(v) if v.is_ok() => Check::Passed {
            blocks: v.blocks_checked,
            without_parent: v.blocks_needing_parent,
            lost_at_backup: v.lost_at_backup,
        },
        Ok(v) => Check::Damaged {
            bad: v.bad_blocks.len(),
            unreadable: v.unreadable_blocks.len(),
        },
        Err(CoreError::Cancelled) => Check::Cancelled,
        Err(e) => Check::Failed(e.to_string()),
    }
}

impl Report {
    fn empty(image: &Path) -> Report {
        Report {
            files: vec![image.to_path_buf()],
            bytes_stored: 0,
            source_size: 0,
            warnings: Vec::new(),
            changes: Vec::new(),
        }
    }
}

/// End-to-end tests: real files as source and target, through the same code
/// the window uses. No disk is touched.
#[cfg(test)]
mod e2e {
    use super::*;
    use dsnap_core::backup::{BackupOptions, ParentSource};
    use dsnap_core::partitions::PartitionId;
    use dsnap_core::restore::{RestoreOptions, RestoreScope};
    use std::fs;
    use std::sync::Arc;
    use tempfile::tempdir;

    const SECTOR: usize = 512;
    const MIB: usize = 1024 * 1024;
    const GUID_BASIC: [u8; 16] = [
        0xA2, 0xA0, 0xD0, 0xEB, 0xE5, 0xB9, 0x33, 0x44, 0x87, 0xC0, 0x68, 0xB6, 0xB7, 0x26, 0x99,
        0xC7,
    ];

    /// A GPT disk of `size` bytes with each partition's data at its first LBA.
    fn gpt_disk(size: usize, parts: &[(u64, Vec<u8>)]) -> Vec<u8> {
        let mut d = vec![0u8; size];
        let last = (size / SECTOR - 1) as u64;
        d[446 + 4] = 0xEE;
        d[446 + 8..446 + 12].copy_from_slice(&1u32.to_le_bytes());
        d[446 + 12..446 + 16].copy_from_slice(&(last.min(u32::MAX as u64) as u32).to_le_bytes());
        d[510] = 0x55;
        d[511] = 0xAA;

        let mut table = vec![0u8; 128 * 128];
        for (i, (first, data)) in parts.iter().enumerate() {
            let e = &mut table[i * 128..(i + 1) * 128];
            e[0..16].copy_from_slice(&GUID_BASIC);
            e[16..32].copy_from_slice(&[0x11 + i as u8; 16]);
            let sectors = data.len().div_ceil(SECTOR) as u64;
            e[32..40].copy_from_slice(&first.to_le_bytes());
            e[40..48].copy_from_slice(&(first + sectors - 1).to_le_bytes());
            let at = *first as usize * SECTOR;
            d[at..at + data.len()].copy_from_slice(data);
        }
        let table_crc = crc32fast::hash(&table);
        let header = |my: u64, alt: u64, entries: u64| {
            let mut h = [0u8; 92];
            h[0..8].copy_from_slice(b"EFI PART");
            h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
            h[12..16].copy_from_slice(&92u32.to_le_bytes());
            h[24..32].copy_from_slice(&my.to_le_bytes());
            h[32..40].copy_from_slice(&alt.to_le_bytes());
            h[40..48].copy_from_slice(&34u64.to_le_bytes());
            h[48..56].copy_from_slice(&(last - 33).to_le_bytes());
            h[56..72].copy_from_slice(&[0x42; 16]);
            h[72..80].copy_from_slice(&entries.to_le_bytes());
            h[80..84].copy_from_slice(&128u32.to_le_bytes());
            h[84..88].copy_from_slice(&128u32.to_le_bytes());
            h[88..92].copy_from_slice(&table_crc.to_le_bytes());
            let crc = crc32fast::hash(&h);
            h[16..20].copy_from_slice(&crc.to_le_bytes());
            h
        };
        let primary = header(1, last, 2);
        let backup = header(last, 1, last - 32);
        d[SECTOR..SECTOR + 92].copy_from_slice(&primary);
        d[2 * SECTOR..2 * SECTOR + table.len()].copy_from_slice(&table);
        let back_table = (last - 32) as usize * SECTOR;
        d[back_table..back_table + table.len()].copy_from_slice(&table);
        let back_header = last as usize * SECTOR;
        d[back_header..back_header + 92].copy_from_slice(&backup);
        d
    }

    fn pattern(len: usize, seed: usize) -> Vec<u8> {
        (0..len)
            .map(|i| ((i * 31 + seed * 7 + i / 4096) % 251 + 1) as u8)
            .collect()
    }

    /// The disk used by most tests: two 1 MiB partitions, at 1 MiB and 4 MiB.
    fn sample_disk(seed: usize) -> Vec<u8> {
        gpt_disk(
            8 * MIB,
            &[(2048, pattern(MIB, seed)), (8192, pattern(MIB, seed + 1))],
        )
    }

    fn run_spec(spec: JobSpec) -> Vec<Step> {
        let (tx, _rx) = channel();
        let cancel = AtomicBool::new(false);
        run(spec, &tx, &cancel)
    }

    fn first(steps: Vec<Step>) -> Outcome {
        assert_eq!(steps.len(), 1, "one step expected");
        steps
            .into_iter()
            .next()
            .map(|s| s.outcome)
            .unwrap_or(Outcome::Skipped)
    }

    fn backup(src: &Path, image: &Path, opts: BackupOptions) -> Outcome {
        first(run_spec(JobSpec::Backup {
            steps: vec![BackupStep {
                label: "test".into(),
                source: src.to_string_lossy().into_owned(),
                image: image.to_path_buf(),
                opts,
                bytes_total: 0,
                verify_parent: None,
                unmount: Vec::new(),
            }],
            verify_after: true,
        }))
    }

    fn restore(
        image: &Path,
        target: &Path,
        parent: Option<&Path>,
        password: Option<&str>,
        opts: RestoreOptions,
    ) -> Outcome {
        first(run_spec(JobSpec::Restore(RestoreStep {
            label: "test".into(),
            image: image.to_path_buf(),
            parent: parent.map(Path::to_path_buf),
            password: password.map(str::to_string),
            target: target.to_string_lossy().into_owned(),
            opts,
            bytes_total: 0,
        })))
    }

    fn restore_opts(scope: RestoreScope) -> RestoreOptions {
        RestoreOptions {
            scope,
            verify_blocks: true,
            check_image: true,
            ..Default::default()
        }
    }

    fn expect_done(o: Outcome) -> Option<Check> {
        match o {
            Outcome::Done { verify, .. } => verify,
            Outcome::Failed(m) => panic!("failed: {m}"),
            Outcome::Incomplete { target, reason } => panic!("incomplete: {target}: {reason}"),
            Outcome::Cancelled { note } => panic!("cancelled: {note}"),
            Outcome::Skipped => panic!("skipped"),
        }
    }

    fn zeros_file(path: &Path, len: usize) {
        fs::write(path, vec![0u8; len]).unwrap();
    }

    #[test]
    fn subset_backup_then_restore_keeps_the_picked_partition() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("disk.bin");
        let image = dir.path().join("sub.dsna");
        let target = dir.path().join("target.bin");
        let disk = sample_disk(3);
        fs::write(&src, &disk).unwrap();
        zeros_file(&target, 8 * MIB);

        let opts = BackupOptions {
            partitions: Some(vec![PartitionId::Start(2048 * SECTOR as u64)]),
            ..Default::default()
        };
        expect_done(backup(&src, &image, opts));
        expect_done(restore(
            &image,
            &target,
            None,
            None,
            restore_opts(RestoreScope::Image),
        ));

        let out = fs::read(&target).unwrap();
        let p1 = 2048 * SECTOR;
        assert_eq!(
            &out[p1..p1 + MIB],
            &disk[p1..p1 + MIB],
            "picked partition restored"
        );
        let p2 = 8192 * SECTOR;
        assert!(
            out[p2..p2 + MIB].iter().all(|&b| b == 0),
            "partition not in the image stays as it was"
        );
    }

    #[test]
    fn full_backup_restores_byte_identical_and_compares_equal() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("disk.bin");
        let image = dir.path().join("full.dsna");
        let target = dir.path().join("target.bin");
        let disk = sample_disk(5);
        fs::write(&src, &disk).unwrap();
        zeros_file(&target, disk.len());

        expect_done(backup(&src, &image, BackupOptions::default()));
        expect_done(restore(
            &image,
            &target,
            None,
            None,
            restore_opts(RestoreScope::Image),
        ));
        assert_eq!(fs::read(&target).unwrap(), disk);

        let check = expect_done(first(run_spec(JobSpec::Compare {
            label: "test".into(),
            image: image.clone(),
            source: src.to_string_lossy().into_owned(),
            parent: None,
            password: None,
            bytes_total: 0,
        })));
        assert!(
            matches!(
                check,
                Some(Check::Passed {
                    without_parent: 0,
                    ..
                })
            ),
            "compare: {check:?}"
        );
    }

    #[test]
    fn encrypted_backup_needs_its_password() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("disk.bin");
        let image = dir.path().join("enc.dsna");
        let target = dir.path().join("target.bin");
        let disk = sample_disk(7);
        fs::write(&src, &disk).unwrap();
        zeros_file(&target, disk.len());

        let opts = BackupOptions {
            password: Some("geheim-42".into()),
            ..Default::default()
        };
        expect_done(backup(&src, &image, opts));
        expect_done(restore(
            &image,
            &target,
            None,
            Some("geheim-42"),
            restore_opts(RestoreScope::Image),
        ));
        assert_eq!(fs::read(&target).unwrap(), disk);
    }

    #[test]
    fn differential_restores_with_its_parent() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("disk.bin");
        let full = dir.path().join("full.dsna");
        let diff = dir.path().join("diff.dsna");
        let target = dir.path().join("target.bin");
        fs::write(&src, sample_disk(1)).unwrap();
        expect_done(backup(&src, &full, BackupOptions::default()));

        let changed = sample_disk(9);
        fs::write(&src, &changed).unwrap();
        let opts = BackupOptions {
            parent: Some(ParentSource::Image(full.clone())),
            ..Default::default()
        };
        expect_done(backup(&src, &diff, opts));
        zeros_file(&target, changed.len());
        expect_done(restore(
            &diff,
            &target,
            Some(&full),
            None,
            restore_opts(RestoreScope::Image),
        ));
        assert_eq!(fs::read(&target).unwrap(), changed);
    }

    #[test]
    fn fit_restores_into_a_larger_file() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("disk.bin");
        let image = dir.path().join("full.dsna");
        let target = dir.path().join("big.bin");
        fs::write(&src, sample_disk(2)).unwrap();
        expect_done(backup(&src, &image, BackupOptions::default()));
        zeros_file(&target, 16 * MIB);

        let mut opts = restore_opts(RestoreScope::Image);
        opts.fit = true;
        expect_done(restore(&image, &target, None, None, opts));
    }

    #[test]
    fn single_partition_restores_to_a_file() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("disk.bin");
        let image = dir.path().join("full.dsna");
        let target = dir.path().join("part.bin");
        let disk = sample_disk(4);
        fs::write(&src, &disk).unwrap();
        expect_done(backup(&src, &image, BackupOptions::default()));
        zeros_file(&target, MIB);

        expect_done(restore(
            &image,
            &target,
            None,
            None,
            restore_opts(RestoreScope::Partition(1)),
        ));
        assert_eq!(
            fs::read(&target).unwrap(),
            &disk[2048 * SECTOR..2048 * SECTOR + MIB]
        );
    }

    #[test]
    fn cancel_during_the_write_leaves_the_target_incomplete() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("disk.bin");
        let image = dir.path().join("full.dsna");
        let target = dir.path().join("target.bin");
        // Large enough that the write is still running when the cancel lands.
        let big = 136 * MIB;
        fs::write(&src, gpt_disk(big, &[(2048, vec![0x5A; 128 * MIB])])).unwrap();
        expect_done(backup(&src, &image, BackupOptions::default()));
        zeros_file(&target, big);

        let spec = JobSpec::Restore(RestoreStep {
            label: "test".into(),
            image: image.clone(),
            parent: None,
            password: None,
            target: target.to_string_lossy().into_owned(),
            opts: restore_opts(RestoreScope::Image),
            bytes_total: 0,
        });
        let (tx, rx) = channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let worker = std::thread::spawn(move || run(spec, &tx, &worker_cancel));

        // Cancel once the write itself has started: the first progress after
        // the restore phase begins.
        let mut writing = false;
        while let Ok(u) = rx.recv() {
            match u {
                Update::Phase {
                    phase: Phase::Restore,
                    ..
                } => writing = true,
                Update::Progress { .. } if writing => {
                    cancel.store(true, Ordering::Relaxed);
                    break;
                }
                _ => {}
            }
        }
        let steps = worker.join().expect("worker must not panic");
        match first(steps) {
            Outcome::Incomplete { .. } => {}
            other => panic!("expected an incomplete target, got {other:?}"),
        }
    }

    #[test]
    fn a_panic_in_a_step_is_reported_as_a_failure() {
        match guarded(|| panic!("boom")) {
            Outcome::Failed(msg) => assert!(msg.contains("boom"), "{msg}"),
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn a_vanished_worker_is_reported_not_waited_for() {
        let (tx, _cancel, mut handle) = manual("gone");
        drop(tx);
        let mut out = Vec::new();
        handle.drain(&mut out);
        match out.pop() {
            Some(Update::Finished(steps)) => match steps.into_iter().next().map(|s| s.outcome) {
                Some(Outcome::Failed(_)) => {}
                other => panic!("expected Failed, got {other:?}"),
            },
            _ => panic!("expected Finished"),
        }
    }
}

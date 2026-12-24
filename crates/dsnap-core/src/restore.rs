//! Writing an image back onto a volume, a disk or into a file: all of it, one
//! partition of a disk, or only the disk's partition table.

use crate::backup::Progress;
use crate::error::{Error, Result};
use crate::exclude::Ranges;
use crate::format::BlockKind;
use crate::fsmap::parttable::{Partition, PartitionTable, Style, TypeId};
use crate::fsmap::ReadAt;
use crate::image::{self, ImageReader};
use crate::layout::{self, Unit};
use crate::partitions::{self, ImageView};
use crate::platform;
use crate::platform::disks::Disk;
use crate::source::{resolve_source_path, Target};
use crate::writer::same_file;
use std::path::{Path, PathBuf};

/// What of the image is restored.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RestoreScope {
    /// Everything it holds.
    #[default]
    Image,
    /// One partition of a whole-disk image, by the number
    /// [`partitions::list`] gives it, onto a volume or into a file.
    Partition(u32),
    /// Only the partition table of a whole-disk image.
    Table,
}

#[derive(Debug, Clone, Default)]
pub struct RestoreOptions {
    pub password: Option<String>,
    /// The full image a differential was taken against.
    pub parent: Option<PathBuf>,
    /// Must be set for the restore to be allowed to touch a real device.
    pub allow_device: bool,
    /// Check each block against its recorded hash as it is written.
    pub verify_blocks: bool,
    /// Also write zeros over the areas that were free on the source.
    ///
    /// Off by default: a restore then writes what was in use, so its
    /// duration follows the amount of data rather than the size of the
    /// target. Whatever the target held in the skipped areas stays there.
    pub write_free: bool,
    pub scope: RestoreScope,
    /// Adapt the partition table of a whole-disk image to the size of the
    /// target disk. A file target that already exists keeps its size.
    pub fit: bool,
    /// With `fit`: the partition that gets all the room behind it.
    pub grow: Option<u32>,
    /// Read all of the image and check it before the target is touched.
    pub check_image: bool,
    /// Read the target back afterwards and compare it with the image.
    pub check_target: bool,
    /// The disk that was picked. Disk numbers change when disks come and go;
    /// if another one has that number by now, nothing is written.
    pub expected_disk: Option<DiskIdentity>,
}

/// What tells one disk from another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskIdentity {
    pub model: Option<String>,
    pub serial: Option<String>,
    pub size: u64,
}

impl From<&Disk> for DiskIdentity {
    fn from(d: &Disk) -> Self {
        DiskIdentity {
            model: d.model.clone(),
            serial: d.serial.clone(),
            size: d.size,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RestoreReport {
    pub target: PathBuf,
    pub bytes_written: u64,
    pub blocks_written: u64,
    pub blocks_skipped: u64,
    /// The size of what was restored.
    pub source_size: u64,
    /// How the partition layout was changed to suit the target.
    pub changes: Vec<String>,
    pub warnings: Vec<String>,
}

/// A run of bytes of the image and where on the target it goes.
struct Range {
    from: u64,
    len: u64,
    to: u64,
}

/// The parts of `r` the image knows about. What it was made without is neither
/// copied nor cleared, not even with `write_free`.
fn without(r: Range, omitted: &Ranges) -> Vec<Range> {
    let end = r.from + r.len;
    let mut out = Vec::new();
    let mut at = r.from;
    let mut push = |from: u64, until: u64| {
        if until > from {
            out.push(Range {
                from,
                len: until - from,
                to: r.to + (from - r.from),
            });
        }
    };
    for &(start, len) in omitted.as_slice() {
        if start >= end || start + len <= at {
            continue;
        }
        push(at, start);
        at = start + len;
    }
    push(at, end);
    out
}

const NOT_RESCANNED: &str = "the disk was written, but the system would not re-read its \
     partition table. The new layout becomes visible after a rescan (in Disk Management), \
     after reconnecting the disk, or after a restart.";

fn partly<T>(target: &Path, r: Result<T>) -> Result<T> {
    r.map_err(|e| match e {
        Error::TargetIncomplete { .. } => e,
        e => Error::TargetIncomplete {
            target: target.to_path_buf(),
            reason: match e {
                Error::Cancelled => "It was cancelled.".to_string(),
                e => e.to_string(),
            },
        },
    })
}

/// Two names of one volume: `D:` and `\\\\?\\Volume{...}`.
fn same_volume(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    if platform::is_device_path(a) && platform::is_device_path(b) {
        let of = |p: &Path| platform::volume_disk_extents(&p.to_string_lossy());
        let theirs = of(b);
        return of(a).iter().any(|e| theirs.contains(e));
    }
    let _ = (a, b);
    false
}

/// Whole disks go onto disks and volumes onto volumes. A file takes anything.
fn right_kind_of_target(target_id: &str, has_table: bool, from_a_disk: bool) -> Result<()> {
    let path = resolve_source_path(target_id);
    if !platform::is_device_path(&path) {
        return Ok(());
    }
    let is_drive = platform::is_physical_drive(&path);
    if has_table && !is_drive {
        return Err(Error::other(format!(
            "this is a whole disk with its partitions, and {target_id} is a single volume. \
             Choose a disk, or restore only one partition of an image (--partition)"
        )));
    }
    if !has_table && is_drive && !from_a_disk {
        return Err(Error::other(format!(
            "this is a single volume, and {target_id} is a whole disk: its partition table \
             and all its partitions would be lost, and Windows could not start from it. \
             Choose a volume; create one in Disk Management first if there is none"
        )));
    }
    not_into_locked_bitlocker(target_id)
}

/// What there is to say when only some partitions of a disk come back.
fn left_alone(img: &ImageReader, table: &PartitionTable) -> Option<String> {
    let mut numbers: Vec<u32> = table
        .partitions
        .iter()
        .filter(|p| partitions::is_omitted(img, p))
        .map(|p| p.number)
        .collect();
    if numbers.is_empty() {
        return None;
    }
    numbers.sort_unstable();
    Some(format!(
        "the image was made without partition {}. The partition table has it again, but \
         its contents were not restored: whatever the target held in that place is still \
         there",
        numbers
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

/// An opened target on its way to being written.
struct Job<'a> {
    img: ImageReader,
    target: Target,
    opts: &'a RestoreOptions,
    progress: &'a mut dyn FnMut(&Progress) -> bool,
    prog: Progress,
    report: RestoreReport,
}

impl<'a> Job<'a> {
    fn new(
        img: ImageReader,
        target: Target,
        source_size: u64,
        opts: &'a RestoreOptions,
        progress: &'a mut dyn FnMut(&Progress) -> bool,
    ) -> Self {
        let report = RestoreReport {
            target: target.path().to_path_buf(),
            bytes_written: 0,
            blocks_written: 0,
            blocks_skipped: 0,
            source_size,
            changes: Vec::new(),
            warnings: target.lock_notes().to_vec(),
        };
        Job {
            img,
            target,
            opts,
            progress,
            prog: Progress::default(),
            report,
        }
    }

    /// From here on the target is changed: whatever goes wrong now leaves it
    /// neither what it was nor what it should be, and has to say so.
    fn partly<T>(&self, r: Result<T>) -> Result<T> {
        partly(self.target.path(), r)
    }

    /// Write the ranges, block by block.
    fn copy(&mut self, ranges: &[Range]) -> Result<()> {
        let mut r = self.pass(ranges, false);
        if r.is_ok() && self.opts.check_target {
            r = self.target.sync().and_then(|()| self.pass(ranges, true));
        }
        if matches!(r, Err(Error::Cancelled)) {
            let _ = self.target.sync();
        }
        self.partly(r)
    }

    /// Go over the ranges once: write them, or `check` what is there.
    fn pass(&mut self, ranges: &[Range], check: bool) -> Result<()> {
        let bs = self.img.metadata().block_size as u64;
        let span = |r: &Range| r.from / bs..(r.from + r.len).div_ceil(bs);
        let total: u64 = ranges
            .iter()
            .filter(|r| r.len > 0)
            .map(|r| span(r).count() as u64)
            .sum();
        let passes = 1 + u64::from(self.opts.check_target);
        self.prog.blocks_total = total * passes;
        let total = total * passes;

        let mut there: Vec<u8> = Vec::new();
        let mut buf: Vec<u8> = Vec::new();
        for r in ranges.iter().filter(|r| r.len > 0) {
            let blocks = span(r);
            for i in blocks.clone() {
                // What of this block belongs to the range; a partition need
                // not start on a block boundary.
                let lo = (i * bs).max(r.from);
                let hi = (i * bs + self.img.block_len(i) as u64).min(r.from + r.len);
                if hi <= lo {
                    continue;
                }
                let kind = self.img.index()[i as usize].kind;

                // Only `Unallocated` may be skipped. A `Zero` block was in use
                // and happened to hold zeros: leaving it out would let old
                // target data show up inside the restored file system. Both
                // ends are always written, because that is where an earlier
                // layout leaves its signatures (a GPT's backup header, RAID
                // and ZFS labels).
                let at_an_end = i == blocks.start || i + 1 == blocks.end;
                if !kind_is_written(kind, self.opts.write_free, at_an_end) {
                    self.report.blocks_skipped += u64::from(!check);
                } else {
                    if self.opts.verify_blocks {
                        self.img.read_block_verified(i, &mut buf)?;
                    } else {
                        self.img.read_block(i, &mut buf)?;
                    }
                    let part = &buf[(lo - i * bs) as usize..(hi - i * bs) as usize];
                    let at = r.to + (lo - r.from);
                    if check {
                        // What Windows refused at the very end is reported.
                        let end = self.target.size() - self.target.tail_not_written();
                        let n = (part.len() as u64).min(end.saturating_sub(at)) as usize;
                        there.resize(n, 0);
                        self.target.read_at(at, &mut there)?;
                        if there != part[..n] {
                            return Err(Error::other(format!(
                                "the target does not hold what was written to it, at byte \
                                 {at}: the disk is faulty"
                            )));
                        }
                    } else {
                        self.target.write_at(at, part)?;
                    }
                }
                if !check && kind_is_written(kind, self.opts.write_free, at_an_end) {
                    self.report.blocks_written += 1;
                    self.report.bytes_written += hi - lo;
                    self.prog.bytes_stored = self.report.bytes_written;
                }

                self.prog.blocks_done += 1;
                if (self.prog.blocks_done % 32 == 0 || self.prog.blocks_done == total)
                    && !(self.progress)(&self.prog)
                {
                    return Err(Error::Cancelled);
                }
            }
        }
        Ok(())
    }

    /// Write bytes that do not come straight out of the image's blocks.
    fn write(&mut self, writes: &[layout::Write]) -> Result<()> {
        for (at, bytes) in writes {
            let r = self.target.write_at(*at, bytes);
            self.partly(r)?;
            self.report.bytes_written += bytes.len() as u64;
        }
        Ok(())
    }

    fn wipe_old_gpt(&mut self, ss: u64) -> Result<()> {
        wipe_old_gpt(&mut self.target, ss)
    }

    fn finish(mut self) -> Result<RestoreReport> {
        let tail = self.target.tail_not_written();
        if tail > 0 {
            self.report.warnings.push(format!(
                "the last {tail} bytes of {} were not written: Windows allows writes \
                 through a locked volume handle only inside the mounted file system's \
                 own extent. That tail holds NTFS's backup boot sector, and the copy \
                 already on the volume is kept. Everything the file system itself \
                 covers was restored.",
                self.target.path().display()
            ));
        }
        let whole_disk = self.target.is_whole_disk();
        let path = self.target.path().to_path_buf();
        let (rescanned, note) = self.target.finish().map_err(|e| Error::TargetIncomplete {
            target: path,
            reason: e.to_string(),
        })?;
        self.report.warnings.extend(note);
        if !rescanned && whole_disk {
            self.report.warnings.push(NOT_RESCANNED.to_string());
        }
        (self.progress)(&self.prog);
        Ok(self.report)
    }
}

/// A GPT that was on the target before would still be found under an MBR
/// written now: wipe its two headers if they are there.
fn wipe_old_gpt(target: &mut Target, ss: u64) -> Result<()> {
    let size = target.size();
    for at in [ss, (size / ss).saturating_sub(1) * ss] {
        if at + ss > size {
            continue;
        }
        let mut sector = vec![0u8; ss as usize];
        target.read_at(at, &mut sector)?;
        if &sector[..8] == b"EFI PART" {
            sector.fill(0);
            target.write_at(at, &sector)?;
        }
    }
    Ok(())
}

/// Writes a disk or volume onto another while it is being read.
pub(crate) struct CloneWriter {
    /// Taken by [`CloneWriter::complete`].
    target: Option<Target>,
    path: PathBuf,
    table: Option<PartitionTable>,
    block_size: u64,
    size: u64,
    /// Where the next block goes.
    at: u64,
    written: u64,
    warnings: Vec<String>,
}

impl CloneWriter {
    /// Every check comes first; then the target is opened and cleared.
    pub fn open(
        source: &mut dyn ReadAt,
        source_path: &Path,
        is_disk: bool,
        target_id: &str,
        allow_device: bool,
        block_size: u64,
    ) -> Result<Self> {
        let path = resolve_source_path(target_id);
        let on = |p: &Path| -> Vec<u32> {
            #[cfg(windows)]
            if platform::is_device_path(p) {
                return match platform::disk_number_of_path(p) {
                    Some(n) => vec![n],
                    None => platform::volume_disk_numbers(&p.to_string_lossy()),
                };
            }
            let _ = p;
            Vec::new()
        };
        let both_volumes = !is_disk && !platform::is_physical_drive(&path);
        if same_file(source_path, &path)
            || source_path == path
            || (both_volumes && same_volume(source_path, &path))
            || (!both_volumes && on(&path).iter().any(|n| on(source_path).contains(n)))
        {
            return Err(Error::other(format!(
                "{target_id} is, or lies on, what is to be copied"
            )));
        }
        let table = crate::fsmap::parttable::read(source)?;
        right_kind_of_target(target_id, table.is_some(), is_disk)?;
        let size = source.size();
        let mut target = Target::open_keeping_size(target_id, allow_device, size)?;
        if target.size() < size {
            return Err(Error::other(format!(
                "{target_id} has {} bytes and the source {size}. A copy needs as much room; \
                 onto something smaller goes an image, restored with --fit",
                target.size()
            )));
        }
        if target.is_device() && size % target.sector_size() as u64 != 0 {
            return Err(Error::other("the source does not end on a sector boundary"));
        }
        if let Some(t) = table.as_ref().filter(|_| target.is_whole_disk()) {
            same_sectors(&target, t)?;
        }
        let mut warnings = target.lock_notes().to_vec();
        warnings.extend(target.clear_the_way()?);
        Ok(CloneWriter {
            target: Some(target),
            path,
            table,
            block_size,
            size,
            at: 0,
            written: 0,
            warnings,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn written(&self) -> u64 {
        self.written
    }

    pub fn partly<T>(&self, r: Result<T>) -> Result<T> {
        partly(&self.path, r)
    }

    pub fn block(&mut self, buf: &[u8]) -> Result<()> {
        if let Some(t) = &mut self.target {
            t.write_at(self.at, buf)?;
        }
        self.at += buf.len() as u64;
        self.written += buf.len() as u64;
        Ok(())
    }

    pub fn virtual_block(&mut self, kind: BlockKind) -> Result<()> {
        let len = self.block_size.min(self.size - self.at);
        let at_an_end = self.at == 0 || self.at + len == self.size;
        if kind_is_written(kind, false, at_an_end) {
            return self.block(&vec![0u8; len as usize]);
        }
        self.at += len;
        Ok(())
    }

    /// All blocks are there: put the partition table right for a larger disk,
    /// flush, and let go. Returns what there is to say.
    pub fn complete(&mut self, source: &mut dyn ReadAt) -> Result<Vec<String>> {
        let Some(mut target) = self.target.take() else {
            return Ok(Vec::new());
        };
        let r = self.ending(&mut target, source);
        self.partly(r)?;
        let whole_disk = target.is_whole_disk();
        if target.tail_not_written() > 0 {
            self.warnings.push(format!(
                "Windows did not take the last {} bytes; the backup boot sector there is the \
                 one that was on the target",
                target.tail_not_written()
            ));
        }
        let (rescanned, note) = self.partly(target.finish())?;
        self.warnings.extend(note);
        if whole_disk {
            if !rescanned {
                self.warnings.push(NOT_RESCANNED.to_string());
            }
            self.warnings.push(
                "both disks now have the same identity. While both are connected Windows \
                 takes one of them offline; to start from the copy, disconnect the original \
                 first"
                    .to_string(),
            );
        }
        Ok(std::mem::take(&mut self.warnings))
    }

    fn ending(&mut self, target: &mut Target, source: &mut dyn ReadAt) -> Result<()> {
        let Some(table) = self.table.as_ref().filter(|_| target.size() > self.size) else {
            return Ok(());
        };
        if table.style == Style::Mbr {
            return wipe_old_gpt(target, table.sector_size);
        }
        if table.hybrid {
            self.warnings.push(
                "the backup of the partition table lies where the smaller disk ended; with a \
                 hybrid MBR it is not moved"
                    .to_string(),
            );
            return Ok(());
        }
        // Nothing moves but the second copy of the table.
        let units = layout::units(source, table)?;
        for (at, bytes) in layout::table_writes(source, table, &units, target.size(), false)? {
            target.write_at(at, &bytes)?;
        }
        Ok(())
    }
}

/// Only `Unallocated` may be skipped; see [`Job::pass`].
fn kind_is_written(kind: BlockKind, write_free: bool, at_an_end: bool) -> bool {
    kind != BlockKind::Unallocated || write_free || at_an_end
}

/// Refuse a target the restore would read from, or that is not the disk the
/// user picked.
fn check_target(img: &ImageReader, target_id: &str, opts: &RestoreOptions) -> Result<()> {
    let target = resolve_source_path(target_id);
    let mut level = Some(img);
    while let Some(i) = level {
        for part in i.part_paths() {
            let sidecar = crate::hashfile::sidecar_path(i.path());
            if same_file(&part, &target) || same_file(&sidecar, &target) {
                return Err(Error::other(format!(
                    "{} belongs to the image that is to be restored",
                    target.display()
                )));
            }
            if !platform::is_device_path(&target) {
                continue;
            }
            let holds = platform::place_of(&part).extents;
            let disk = platform::disk_number_of_path(&target);
            #[cfg(windows)]
            let mine = platform::volume_disk_extents(&target.to_string_lossy());
            #[cfg(not(windows))]
            let mine: Vec<platform::DiskExtent> = Vec::new();
            if holds
                .iter()
                .any(|e| disk == Some(e.disk) || (disk.is_none() && mine.contains(e)))
            {
                return Err(Error::other(format!(
                    "the image {} lies on {target_id} itself, which would be overwritten",
                    part.display()
                )));
            }
        }
        level = i.parent();
    }
    if let Some(want) = &opts.expected_disk {
        let now = platform::list_disks()?
            .iter()
            .find(|d| resolve_source_path(&d.id) == target)
            .map(DiskIdentity::from);
        if now.as_ref() != Some(want) {
            return Err(Error::other(format!(
                "{target_id} is not the disk any more that was chosen; the disks have \
                 changed since. Nothing was written. Look at the list again"
            )));
        }
    }
    Ok(())
}

/// BitLocker refuses every write into a volume it holds locked. Saying so
/// beforehand is clearer than failing at the first block. An unlocked one is
/// a target like any other: BitLocker encrypts what is written, and the
/// volume can still be locked and unlocked afterwards.
fn not_into_locked_bitlocker(target_id: &str) -> Result<()> {
    #[cfg(windows)]
    {
        let path = resolve_source_path(target_id);
        if !platform::is_physical_drive(&path)
            && platform::is_device_path(&path)
            && platform::bitlocker_locked(target_id)
        {
            return Err(Error::other(format!(
                "{target_id} is locked by BitLocker and cannot be written to. Unlock it first"
            )));
        }
    }
    #[cfg(not(windows))]
    let _ = target_id;
    Ok(())
}

/// Restore `image` onto `target_id`.
pub fn restore(
    image_path: &Path,
    target_id: &str,
    opts: &RestoreOptions,
    progress: &mut dyn FnMut(&Progress) -> bool,
) -> Result<RestoreReport> {
    let _awake = platform::Awake::new();
    let mut img =
        image::open_with_parent(image_path, opts.parent.as_deref(), opts.password.as_deref())?;
    img.ensure_ready()?;

    if opts.grow.is_some() && !opts.fit {
        return Err(Error::other(
            "growing a partition goes with fitting the disk",
        ));
    }
    if opts.fit && opts.scope != RestoreScope::Image {
        return Err(Error::other(
            "fitting applies to the restore of a whole disk, not to one partition or \
             to the table alone",
        ));
    }
    check_target(&img, target_id, opts)?;
    if opts.check_image {
        let mut prog = Progress {
            blocks_total: img.block_count(),
            ..Default::default()
        };
        let mut buf = Vec::new();
        for i in 0..img.block_count() {
            img.read_block_verified(i, &mut buf).map_err(|e| {
                Error::other(format!(
                    "{e}\nThe image was checked first; nothing was written to {target_id}"
                ))
            })?;
            prog.blocks_done += 1;
            if prog.blocks_done % 32 == 0 && !progress(&prog) {
                return Err(Error::Cancelled);
            }
        }
    }
    match opts.scope {
        RestoreScope::Image if opts.fit => fitted(img, target_id, opts, progress),
        RestoreScope::Image => whole(img, target_id, opts, progress),
        RestoreScope::Partition(n) => one_partition(img, n, target_id, opts, progress),
        RestoreScope::Table => table_only(img, target_id, opts, progress),
    }
}

/// Everything the image holds, byte for byte where it was.
fn whole(
    mut img: ImageReader,
    target_id: &str,
    opts: &RestoreOptions,
    progress: &mut dyn FnMut(&Progress) -> bool,
) -> Result<RestoreReport> {
    let source_size = img.metadata().source_size;
    let omitted = Ranges::new(img.metadata().omitted.clone());
    let not_restored = if omitted.as_slice().is_empty() {
        None
    } else {
        disk_or_file(target_id)?;
        {
            let table = table_of(&mut img)?;
            left_alone(&img, &table)
        }
    };

    let path = resolve_source_path(target_id);
    let table = partitions::read_table(&mut img)?;
    let is_drive = platform::is_physical_drive(&path);
    let label = &img.metadata().source_label;
    let numbered = label
        .strip_prefix("HD")
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    let from_a_disk = numbered || platform::is_physical_drive(&resolve_source_path(label));
    right_kind_of_target(target_id, table.is_some(), from_a_disk)?;
    // Only a disk has to agree with the image about its partition table.
    let old_style = table.as_ref().map(|t| (t.style, t.sector_size));
    let table = table.filter(|_| is_drive);

    let target = Target::open(target_id, opts.allow_device, source_size)?;
    if target.size() < source_size {
        if partitions::read_table(&mut img)?.is_some() {
            return Err(Error::other(format!(
                "target is too small: the image holds a disk of {source_size} bytes and \
                 the target has {}. Fitting the partitions (--fit) restores it onto a \
                 smaller disk if their file systems have room there",
                target.size()
            )));
        }
        return Err(Error::TargetTooSmall {
            needed: source_size,
            available: target.size(),
        });
    }
    let mut bigger_gpt = false;
    if let Some(t) = &table {
        same_sectors(&target, t)?;
        bigger_gpt = t.style == Style::Gpt && target.size() > source_size;
    }

    let mut job = Job::new(img, target, source_size, opts, progress);
    // Every check is behind us: from here on the target is changed.
    let gone = job.target.clear_the_way()?;
    job.report.warnings.extend(gone);
    job.report.warnings.extend(not_restored);
    let everything = Range {
        from: 0,
        len: source_size,
        to: 0,
    };
    job.copy(&without(everything, &omitted))?;
    // The end of a larger target is not in the image. A GPT that was there
    // before would have its backup copy in it.
    if let Some((Style::Mbr, ss)) = old_style {
        if job.target.size() >= source_size + ss {
            let r = job.wipe_old_gpt(ss);
            job.partly(r)?;
        }
    }
    if bigger_gpt {
        job.report.warnings.push(
            "this disk is larger than the one in the image: the backup copy of the GPT \
             lies where the old disk ended. Restoring with --fit puts it at the end."
                .to_string(),
        );
    }
    job.finish()
}

/// A disk's partition table counts in sectors of one size; on a disk with
/// another it means something else.
fn same_sectors(target: &Target, table: &PartitionTable) -> Result<()> {
    if target.is_device() && target.sector_size() as u64 != table.sector_size {
        return Err(Error::other(format!(
            "{} has sectors of {} bytes, the disk in the image had {}: its partition \
             table would be wrong there",
            target.path().display(),
            target.sector_size(),
            table.sector_size
        )));
    }
    Ok(())
}

/// Refuse a device that is not a whole disk where a partition table is to go.
fn disk_or_file(target_id: &str) -> Result<()> {
    let path = resolve_source_path(target_id);
    if platform::is_device_path(&path) && !platform::is_physical_drive(&path) {
        return Err(Error::other(format!(
            "{} is not a whole disk; a partition table belongs on a disk or into a file",
            path.display()
        )));
    }
    Ok(())
}

fn table_of(img: &mut ImageReader) -> Result<PartitionTable> {
    let Some(table) = partitions::read_table(img)? else {
        return Err(partitions::no_table(img));
    };
    Ok(table)
}

fn chain_is_broken(table: &PartitionTable) -> bool {
    table
        .partitions
        .iter()
        .any(|p| p.type_id == TypeId::BrokenContainer)
}

fn one_partition(
    mut img: ImageReader,
    number: u32,
    target_id: &str,
    opts: &RestoreOptions,
    progress: &mut dyn FnMut(&Progress) -> bool,
) -> Result<RestoreReport> {
    let table = table_of(&mut img)?;
    let Some(part) = table.partitions.iter().find(|p| p.number == number) else {
        let mut numbers: Vec<u32> = table.partitions.iter().map(|p| p.number).collect();
        numbers.sort_unstable();
        return Err(Error::other(format!(
            "the image has no partition {number}; it has {}",
            numbers
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        )));
    };
    let part: Partition = *part;
    if partitions::is_omitted(&img, &part) {
        return Err(partitions::not_in_image(number));
    }
    if part.type_id == TypeId::BrokenContainer {
        return Err(Error::other(
            "the chain of logical partitions in this extended partition cannot be \
             followed, so it cannot be taken apart; restore the whole disk",
        ));
    }
    if part.is_ldm() {
        return Err(Error::other(
            "this partition belongs to a Windows dynamic disk, whose volumes do not \
             follow the partition table; restore the whole disk",
        ));
    }

    let path = resolve_source_path(target_id);
    if platform::is_physical_drive(&path) {
        return Err(Error::other(format!(
            "{} is a whole disk. One partition is restored onto a volume or partition \
             of it, or into a file",
            path.display()
        )));
    }
    let is_device = platform::is_device_path(&path);

    let declared = {
        let mut view = ImageView::new(&mut img)?;
        partitions::look_into(&mut view, &part)?.1
    };
    not_into_locked_bitlocker(target_id)?;

    let target = Target::open(target_id, opts.allow_device, part.len)?;
    let ss = table.sector_size;
    if is_device {
        if target.sector_size() as u64 > ss {
            return Err(Error::other(format!(
                "{} has sectors of {} bytes, the disk in the image had {ss}: the volume \
                 would not work there",
                target.path().display(),
                target.sector_size()
            )));
        }
        let need = declared.map_or(part.len, |n| n.div_ceil(ss).saturating_mul(ss));
        if target.size() < need.min(part.len) {
            return Err(Error::TargetTooSmall {
                needed: need.min(part.len),
                available: target.size(),
            });
        }
    }
    let len = part.len.min(target.size() / ss * ss);

    let mut job = Job::new(img, target, len, opts, progress);
    if len < part.len {
        job.report.changes.push(format!(
            "the target is smaller than the partition ({len} of {} bytes); what it holds \
             fits, the rest of the partition was left out",
            part.len
        ));
    }
    let range = Range {
        from: part.start,
        len,
        to: 0,
    };
    job.copy(&[range])?;
    job.finish()
}

fn table_only(
    mut img: ImageReader,
    target_id: &str,
    opts: &RestoreOptions,
    progress: &mut dyn FnMut(&Progress) -> bool,
) -> Result<RestoreReport> {
    let source_size = img.metadata().source_size;
    let table = table_of(&mut img)?;
    if chain_is_broken(&table) {
        return Err(Error::other(
            "the chain of logical partitions in this image cannot be followed, so the \
             table cannot be written on its own; restore the whole disk",
        ));
    }
    disk_or_file(target_id)?;
    let units = layout::units(&mut ImageView::new(&mut img)?, &table)?;

    let target = Target::open_keeping_size(target_id, opts.allow_device, source_size)?;
    same_sectors(&target, &table)?;
    let size = target.size();
    if table.hybrid && size != source_size {
        return Err(Error::other(
            "a hybrid MBR is only written back to a disk of the same size",
        ));
    }
    let writes = {
        let mut view = ImageView::new(&mut img)?;
        let end = layout::usable_end(&mut view, &table, size)?;
        if let Some(u) = units.iter().find(|u| u.start + u.len > end) {
            return Err(Error::other(format!(
                "partition {} ends behind the room this target has, so the table does \
                 not fit it",
                u.number
            )));
        }
        layout::table_writes(&mut view, &table, &units, size, true)?
    };

    // Nothing is cleared out of the way first, unlike for a whole disk: what
    // is written here lies outside every volume, and the data is to stay.
    let mut job = Job::new(img, target, source_size, opts, progress);
    job.write(&writes)?;
    if table.style == Style::Mbr {
        let r = job.wipe_old_gpt(table.sector_size);
        job.partly(r)?;
    }
    job.finish()
}

/// The whole disk, with its partitions adapted to the size of the target.
fn fitted(
    mut img: ImageReader,
    target_id: &str,
    opts: &RestoreOptions,
    progress: &mut dyn FnMut(&Progress) -> bool,
) -> Result<RestoreReport> {
    let source_size = img.metadata().source_size;
    let table = table_of(&mut img)?;
    if chain_is_broken(&table) || table.partitions.iter().any(Partition::is_ldm) {
        return Err(Error::other(
            "the partition layout of this image cannot be changed (a dynamic disk, or a \
             chain of logical partitions that cannot be followed); restore it as it is",
        ));
    }
    if table.hybrid {
        return Err(Error::other(
            "the partition layout of a disk with a hybrid MBR is not changed; restore it \
             as it is",
        ));
    }
    disk_or_file(target_id)?;
    let mut units = layout::units(&mut ImageView::new(&mut img)?, &table)?;
    let Some(first) = units.first().map(|u| u.start) else {
        return Err(Error::other(
            "the disk in the image has no partitions to fit",
        ));
    };

    let target = Target::open_keeping_size(target_id, opts.allow_device, source_size)?;
    same_sectors(&target, &table)?;
    let size = target.size();
    let ss = table.sector_size;
    let movable = table.style == Style::Gpt;

    let omitted = Ranges::new(img.metadata().omitted.clone());
    let not_restored = left_alone(&img, &table);

    // Everything that can fail is worked out before anything is written.
    let (writes, grew) = {
        let mut view = ImageView::new(&mut img)?;
        let end = layout::usable_end(&mut view, &table, size)?;
        layout::fit(&mut units, end, ss, movable)?;
        let grew = match opts.grow {
            Some(n) => Some((n, layout::grow(&mut units, n, end, ss, movable)?)),
            None => None,
        };
        // The contents would stay behind.
        if let Some(u) = units.iter().find(|u| {
            (u.new_start, u.new_len) != (u.start, u.len) && omitted.covers(u.start, u.len)
        }) {
            return Err(Error::other(format!(
                "partition {} is not in this image, so it can be neither moved nor cut to \
                 suit this target; use a target at least as large as the disk was, or \
                 restore single partitions",
                u.number
            )));
        }
        let mut writes = Vec::new();
        for u in &units {
            writes.extend(layout::boot_sector_writes(&mut view, u)?);
        }
        writes.extend(layout::table_writes(
            &mut view, &table, &units, size, false,
        )?);
        (writes, grew)
    };

    let mut job = Job::new(img, target, source_size, opts, progress);
    let gone = job.target.clear_the_way()?;
    job.report.warnings.extend(gone);

    // The area in front of the first partition holds the boot code; the
    // table in it is written over afterwards.
    job.report.warnings.extend(not_restored);
    let mut ranges = vec![Range {
        from: 0,
        len: first,
        to: 0,
    }];
    ranges.extend(units.iter().map(|u| Range {
        from: u.start,
        len: u.len.min(u.new_len),
        to: u.new_start,
    }));
    let ranges: Vec<Range> = ranges
        .into_iter()
        .flat_map(|r| without(r, &omitted))
        .collect();
    job.copy(&ranges)?;
    job.write(&writes)?;
    if table.style == Style::Mbr {
        let r = job.wipe_old_gpt(ss);
        job.partly(r)?;
    }

    units.sort_by_key(|u| u.number);
    describe(&mut job.report, &units);
    if let Some((n, false)) = grew {
        job.report.warnings.push(format!(
            "partition {n} was not made larger: there is no free room behind it on this \
             target"
        ));
    }
    job.finish()
}

fn describe(report: &mut RestoreReport, units: &[Unit]) {
    let mut moved = false;
    for u in units {
        if u.new_start != u.start {
            moved = true;
            report.changes.push(format!(
                "partition {} moved from byte {} to byte {}",
                u.number, u.start, u.new_start
            ));
        }
        if u.new_len < u.len {
            report.changes.push(format!(
                "partition {} cut from {} to {} bytes; what it holds needs {}",
                u.number, u.len, u.new_len, u.need
            ));
        } else if u.new_len > u.len {
            report.changes.push(format!(
                "partition {} grown from {} to {} bytes; its file system has its old size \
                 until the system's tools extend it",
                u.number, u.len, u.new_len
            ));
        }
    }
    if moved {
        report.warnings.push(
            "partitions were moved. Their contents are as they were; should one of them \
             be needed for booting (Windows recovery, a BIOS boot loader), the boot \
             configuration may need repair"
                .to_string(),
        );
    }
}

/// Read every block out of an image and hand it to `sink`.
///
/// This is what an image-to-file export uses, and what makes it possible
/// to stream an image somewhere else without a device in sight.
pub fn export_to_writer(
    img: &mut ImageReader,
    w: &mut dyn std::io::Write,
    verify: bool,
) -> Result<u64> {
    img.ensure_ready()?;
    let mut buf = Vec::new();
    let mut total = 0u64;
    for i in 0..img.block_count() {
        if verify {
            img.read_block_verified(i, &mut buf)?;
        } else {
            img.read_block(i, &mut buf)?;
        }
        w.write_all(&buf)?;
        total += buf.len() as u64;
    }
    w.flush()?;
    Ok(total)
}

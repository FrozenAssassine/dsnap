//! Imaging a whole disk while its volumes are mounted.
//!
//! The disk underneath a mounted file system is stale: Windows buffers
//! writes, and whatever has not been flushed is not there. A shadow copy is
//! consistent, but it is taken of a *volume*, never of a disk. So the disk
//! is put together from both: every partition with a mounted volume is read
//! from a shadow copy of that volume, and everything else — the partition
//! table, the gaps, partitions without a volume — from the disk itself.
//!
//! [`Composite`] is that reader. The engine builds the used-block map *and*
//! reads the data through it, so the two can never come from different
//! places.
//!
//! What the system contributes (which volumes are mounted where, and how to
//! freeze one) is behind [`DiskHost`], so all of this runs against ordinary
//! files in tests.

use crate::error::{Error, Result};
use crate::fsmap::parttable::{self, Partition, PartitionTable};
use crate::fsmap::{self, FsKind, ReadAt, Window};
use crate::platform::{self, DiskExtent};
use crate::source::Source;
use std::any::Any;
use std::path::Path;

/// A mounted volume that lives, wholly or partly, on the disk being imaged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountedVolume {
    /// What the system calls it, e.g. `P:`.
    pub name: String,
    /// Where it sits on this disk, as `(start, len)` in bytes. `None` when
    /// it is not one single run on this disk alone.
    pub extent: Option<(u64, u64)>,
}

impl MountedVolume {
    /// Judge a volume by the extents the system reports for it. Returns
    /// `None` when no part of it is on disk `disk`.
    pub fn on_disk(name: &str, extents: &[DiskExtent], disk: u32) -> Option<Self> {
        if !extents.iter().any(|e| e.disk == disk) {
            return None;
        }
        Some(MountedVolume {
            name: name.to_string(),
            // Spanned, striped and mirrored volumes have several extents.
            extent: match extents {
                [only] => Some((only.start, only.len)),
                _ => None,
            },
        })
    }
}

/// A point-in-time view of one volume, held until this is dropped.
pub struct Frozen {
    // Field order matters: the handle on the copy has to be closed before
    // the guard releases the copy, and fields drop in declaration order.
    source: Box<dyn ReadAt>,
    _guard: Box<dyn Any>,
    id: String,
}

impl Frozen {
    /// `guard` is whatever releases the copy when dropped.
    pub fn new(mut source: Source, id: impl Into<String>, guard: impl Any) -> Self {
        // Zeros in place of data that could not be read must not happen
        // here, whatever the handle said about its I/O boundary.
        source.require_full_reads();
        Frozen::from_reader(source, id, guard)
    }

    /// The same from anything that can be read; it must fail rather than
    /// give zeros for what it cannot read.
    pub fn from_reader(
        source: impl ReadAt + 'static,
        id: impl Into<String>,
        guard: impl Any,
    ) -> Self {
        Frozen {
            source: Box::new(source),
            _guard: Box::new(guard),
            id: id.into(),
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }
}

impl ReadAt for Frozen {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.source.read_at(offset, buf)
    }
    fn size(&self) -> u64 {
        self.source.size()
    }
    fn sector_size(&self) -> Option<u32> {
        self.source.sector_size()
    }
}

/// How applications (VSS writers) take part in a shadow copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Writers {
    /// Ask every VSS writer to flush first; if one stands in the way, take
    /// the copy without writers and say so.
    #[default]
    Auto,
    /// Leave writers out: the copy is crash-consistent, as if the power had
    /// been cut at that moment.
    Off,
}

/// The copies of several volumes, taken together.
pub struct FrozenSet {
    /// In the order the volumes were asked for.
    pub copies: Vec<Frozen>,
    /// True when the system took them all at one moment. A host that can
    /// only freeze one volume at a time says false, and the image then
    /// shows slightly different moments for different volumes.
    pub one_moment: bool,
    /// The id of the set, when there is one.
    pub set_id: Option<String>,
    /// Things worth telling the user, such as applications that were left
    /// out of the snapshot.
    pub notes: Vec<String>,
}

/// Items paired with the round they succeeded in, or with their last error.
pub type Rounds<T> = Vec<(T, u32)>;

/// Attempt every item, in up to `rounds` rounds, until each has succeeded.
///
/// Returns those that did, with the round (counted from 1), and those that
/// never did, with their last error. Successes are not repeated, so an item
/// that can only succeed once another has (a volume that has a second one
/// mounted in one of its folders, say) gets its turn in a later round.
pub fn in_rounds<T>(
    items: Vec<T>,
    rounds: u32,
    mut attempt: impl FnMut(&T) -> std::result::Result<(), u32>,
    mut pause: impl FnMut(),
) -> (Rounds<T>, Rounds<T>) {
    let mut done = Vec::new();
    let mut left: Rounds<T> = items.into_iter().map(|i| (i, 0)).collect();
    for round in 1..=rounds {
        if left.is_empty() {
            break;
        }
        if round > 1 {
            pause();
        }
        let mut still = Vec::new();
        for (item, _) in left {
            match attempt(&item) {
                Ok(()) => done.push((item, round)),
                Err(e) => still.push((item, e)),
            }
        }
        left = still;
    }
    (done, left)
}

/// Whether `file_system` is FAT12/16/32 or exFAT, as Windows names them.
///
/// These are the volumes dsnap takes no shadow copy of. They are locked
/// instead: see [`DiskHost::hold`].
pub fn is_fat_family(file_system: &str) -> bool {
    ["FAT", "FAT32", "exFAT"]
        .iter()
        .any(|f| file_system.eq_ignore_ascii_case(f))
}

/// Whether a single mounted volume is locked instead of being given a shadow
/// copy: only a FAT or exFAT volume that is in use, and only when a shadow
/// copy was not demanded and not turned off.
pub fn locks_single_volume(
    is_disk: bool,
    is_mounted: bool,
    mode: crate::backup::SnapshotMode,
    file_system: Option<&str>,
) -> bool {
    !is_disk
        && is_mounted
        && mode == crate::backup::SnapshotMode::Auto
        && file_system.is_some_and(is_fat_family)
}

/// What stands in for a shadow copy of a volume that gets none.
pub enum Held {
    /// The volume is locked and its partition is read from the disk.
    Lock(Box<dyn Any>),
    /// The volume is locked and read through the lock, because what the disk
    /// holds underneath is ciphertext. Dropping the reader lets go.
    Reader(Frozen),
}

/// What the running system knows about a disk.
pub trait DiskHost {
    /// `None` when `disk` is not a whole disk. Otherwise the mounted volumes
    /// on it, which is empty for a disk that is offline or unused.
    fn mounted_volumes(&mut self, disk: &Path) -> Option<Vec<MountedVolume>>;

    /// Whether this system can take point-in-time copies of a volume.
    fn can_freeze(&self) -> bool;

    /// Take a point-in-time copy of a mounted volume.
    fn freeze(&mut self, volume: &str) -> Result<Frozen>;

    /// Which of these volumes can never be frozen on this system (FAT and
    /// exFAT volumes). Asking creates nothing. Locked BitLocker volumes are
    /// not among them: the shadow copy service calls them supported and only
    /// fails when the copy is made, so they are asked for with
    /// [`DiskHost::is_locked`].
    fn unfreezable(&mut self, _volumes: &[String]) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    /// Lock a mounted volume so nothing can write to it, for as long as what
    /// is returned lives, and make sure what its file system held in memory
    /// is on the disk. `encrypted` says that the disk holds ciphertext there
    /// (BitLocker), so the answer has to be a [`Held::Reader`].
    ///
    /// This is what stands in for a shadow copy of a FAT or exFAT volume:
    /// the disk underneath a locked volume does not change, so reading it
    /// from the disk is consistent. `Ok(None)` means this host does not do
    /// that for this volume (anything but FAT and exFAT, or no support at
    /// all). An error means it should have worked and did not, typically
    /// because a program has a file open on the volume.
    fn hold(&mut self, _volume: &str, _encrypted: bool) -> Result<Option<Held>> {
        Ok(None)
    }

    /// Whether the system holds this volume locked by BitLocker, so that
    /// nothing can read or write through it.
    fn is_locked(&mut self, _volume: &str) -> bool {
        false
    }

    /// Whether a single volume is BitLocker on the disk but read decrypted.
    fn decrypts(&mut self, _volume: &str) -> bool {
        false
    }

    /// Take point-in-time copies of all these volumes, at one moment if the
    /// system can. All or nothing: if one fails, none is kept.
    ///
    /// The default freezes them one after another, which is what a system
    /// without sets has to do; it says so in `one_moment`.
    fn freeze_set(&mut self, volumes: &[String], _writers: Writers) -> Result<FrozenSet> {
        let mut copies = Vec::with_capacity(volumes.len());
        for v in volumes {
            copies.push(self.freeze(v)?);
        }
        Ok(FrozenSet {
            one_moment: copies.len() <= 1,
            copies,
            set_id: None,
            notes: Vec::new(),
        })
    }
}

/// The machine `dsnap` is running on.
pub struct SystemHost;

impl DiskHost for SystemHost {
    #[cfg(windows)]
    fn mounted_volumes(&mut self, disk: &Path) -> Option<Vec<MountedVolume>> {
        let number = platform::disk_number_of_path(disk)?;
        Some(
            platform::volumes_on_disk(disk)
                .into_iter()
                .map(|v| {
                    // Asked by GUID path, which every volume has, so that
                    // a volume without a drive letter is found as well.
                    let extents = platform::volume_disk_extents(&v.guid_path);
                    MountedVolume::on_disk(&v.name, &extents, number).unwrap_or(MountedVolume {
                        name: v.name,
                        extent: None,
                    })
                })
                .collect(),
        )
    }

    #[cfg(unix)]
    fn mounted_volumes(&mut self, disk: &Path) -> Option<Vec<MountedVolume>> {
        platform::is_physical_drive(disk).then(|| {
            platform::mounted_extents_on_disk(disk)
                .into_iter()
                .map(|(name, extent)| MountedVolume { name, extent })
                .collect()
        })
    }

    fn can_freeze(&self) -> bool {
        cfg!(windows)
    }

    #[cfg(windows)]
    fn freeze(&mut self, volume: &str) -> Result<Frozen> {
        let (shadow, _) =
            crate::vss::create(volume, Writers::Auto).map_err(|e| Error::other(e.to_string()))?;
        // If opening fails, dropping `shadow` releases it again.
        let source = Source::open_path(Path::new(shadow.device_path()))?;
        let id = shadow.id().to_string();
        Ok(Frozen::new(source, id, shadow))
    }

    #[cfg(windows)]
    fn unfreezable(&mut self, volumes: &[String]) -> Result<Vec<String>> {
        let ok = crate::vss::supported(volumes).map_err(|e| Error::other(e.to_string()))?;
        Ok(volumes
            .iter()
            .zip(ok)
            .filter(|(_, ok)| !ok)
            .map(|(v, _)| v.clone())
            .collect())
    }

    #[cfg(windows)]
    fn is_locked(&mut self, volume: &str) -> bool {
        platform::bitlocker_locked(volume)
    }

    #[cfg(windows)]
    fn decrypts(&mut self, volume: &str) -> bool {
        platform::bitlocker_unlocked(volume)
    }

    #[cfg(windows)]
    fn hold(&mut self, volume: &str, encrypted: bool) -> Result<Option<Held>> {
        let Some(guid) = platform::volume_guid_path(volume) else {
            return Ok(None);
        };
        // Decided by the file system: a locked BitLocker volume has none to
        // report and must not be dismounted here.
        match platform::file_system_of(&guid) {
            Some(fs) if is_fat_family(&fs) => {
                let lock = platform::hold_volume(volume)?;
                Ok(Some(if encrypted {
                    // The same form of the path the lock was taken with.
                    let path = platform::query_path(&guid);
                    let source = Source::from_locked(lock, Path::new(&path))?;
                    Held::Reader(Frozen::new(source, "", ()))
                } else {
                    Held::Lock(Box::new(lock))
                }))
            }
            _ => Ok(None),
        }
    }

    #[cfg(windows)]
    fn freeze_set(&mut self, volumes: &[String], writers: Writers) -> Result<FrozenSet> {
        let set =
            crate::vss::create_set(volumes, writers).map_err(|e| Error::other(e.to_string()))?;
        let notes = set.writer_notes();
        let mut copies = Vec::with_capacity(volumes.len());
        for c in set.copies() {
            // If opening fails, dropping what was made releases the set.
            let source = Source::open_path(Path::new(c.device_path()))?;
            let id = c.id().to_string();
            copies.push(Frozen::new(source, id, c));
        }
        Ok(FrozenSet {
            one_moment: true,
            copies,
            set_id: Some(set.set_id().to_string()),
            notes,
        })
    }

    #[cfg(not(windows))]
    fn freeze(&mut self, volume: &str) -> Result<Frozen> {
        Err(Error::other(format!(
            "{volume}: this system has no shadow copy service"
        )))
    }
}

struct Overlay {
    start: u64,
    len: u64,
    reader: Box<dyn ReadAt>,
}

/// A source with some byte ranges replaced by other sources.
///
/// An overlay is addressed from its own start: byte 0 of its reader appears
/// at `start`.
pub struct Composite {
    base: Box<dyn ReadAt>,
    /// Sorted by start, never overlapping.
    overlays: Vec<Overlay>,
}

impl Composite {
    pub fn new(base: impl ReadAt + 'static) -> Self {
        Composite {
            base: Box::new(base),
            overlays: Vec::new(),
        }
    }

    /// Serve `[start, start + len)` from `reader` instead of the base.
    pub fn overlay(&mut self, start: u64, len: u64, reader: impl ReadAt + 'static) -> Result<()> {
        let end = start
            .checked_add(len)
            .filter(|&end| len > 0 && end <= self.base.size());
        let Some(end) = end else {
            return Err(Error::other(format!(
                "internal error: overlay at {start} (+{len}) is outside the disk"
            )));
        };
        if self
            .overlays
            .iter()
            .any(|o| start < o.start + o.len && o.start < end)
        {
            return Err(Error::other(format!(
                "the partition at {start} overlaps another one; the partition table is damaged"
            )));
        }
        let at = self.overlays.partition_point(|o| o.start < start);
        self.overlays.insert(
            at,
            Overlay {
                start,
                len,
                reader: Box::new(reader),
            },
        );
        Ok(())
    }
}

impl ReadAt for Composite {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()> {
        // An image block may straddle a partition edge, so one request can
        // be served by several sources in turn.
        let mut done = 0usize;
        while done < buf.len() {
            let at = offset + done as u64;
            let rest = (buf.len() - done) as u64;
            let next = self.overlays.iter_mut().find(|o| at < o.start + o.len);
            let n = match next {
                Some(o) if at >= o.start => {
                    let n = rest.min(o.start + o.len - at) as usize;
                    o.reader.read_at(at - o.start, &mut buf[done..done + n])?;
                    n
                }
                next => {
                    let n = next.map_or(rest, |o| rest.min(o.start - at)) as usize;
                    self.base.read_at(at, &mut buf[done..done + n])?;
                    n
                }
            };
            done += n;
        }
        Ok(())
    }

    fn size(&self) -> u64 {
        self.base.size()
    }
    fn sector_size(&self) -> Option<u32> {
        self.base.sector_size()
    }
}

/// A volume that is named by its GUID path has no drive letter and no
/// folder: nothing an application could write through.
fn is_unmounted_name(name: &str) -> bool {
    name.starts_with(r"\\?\Volume{")
}

/// Match each mounted volume to the partition it occupies.
///
/// Only an exact match will do. Overlaying a copy at a guessed place would
/// produce an image that looks fine and is not.
pub fn plan(table: &PartitionTable, volumes: &[MountedVolume]) -> Result<Vec<(String, Partition)>> {
    let mut out: Vec<(String, Partition)> = Vec::new();
    for v in volumes {
        let Some((start, len)) = v.extent else {
            return Err(Error::other(format!(
                "{} is not a single run on this disk (a spanned, striped or mirrored \
                 volume), which a whole-disk backup cannot put together",
                v.name
            )));
        };
        let Some(p) = table
            .partitions
            .iter()
            .find(|p| p.start == start && p.len == len)
        else {
            return Err(Error::other(format!(
                "{} is {len} bytes at offset {start}, but the partition table has no \
                 partition exactly there",
                v.name
            )));
        };
        if let Some((other, _)) = out.iter().find(|(_, q)| q == p) {
            return Err(Error::other(format!(
                "{} and {other} claim the same partition",
                v.name
            )));
        }
        out.push((v.name.clone(), *p));
    }
    Ok(out)
}

/// How much of a partition to take from the frozen copy of its volume,
/// counted from the partition's start. The rest comes from the disk.
///
/// A partition is usually a little longer than the file system on it, and
/// NTFS keeps its backup boot sector in that tail. A volume handle may clip
/// there; the disk never does, and nothing writes to the tail in normal
/// operation, so for NTFS the copy is used only up to the file system's own
/// end.
///
/// A copy that stops short of its own NTFS file system is an error: the
/// missing part would otherwise come from the stale disk.
///
/// BitLocker is the exception to all of this. The disk holds ciphertext and
/// the copy plaintext, so as much as possible has to come from the copy.
pub fn frozen_len(frozen: &mut dyn ReadAt, partition_len: u64, encrypted: bool) -> Result<u64> {
    let available = frozen.size().min(partition_len);
    let Ok(g) = fsmap::ntfs::read_geometry(frozen) else {
        return Ok(available);
    };
    let end = g.total_clusters.saturating_mul(g.cluster_size);
    if end.min(partition_len) > frozen.size() {
        return Err(Error::other(format!(
            "the shadow copy is {} bytes, but the file system on it needs {end}",
            frozen.size()
        )));
    }
    Ok(if encrypted || end == 0 {
        available
    } else {
        end.min(available)
    })
}

/// A disk put together from frozen volumes and the raw disk.
pub struct LiveDisk {
    pub reader: Composite,
    /// The volumes that were frozen.
    pub volumes: Vec<String>,
    /// The volumes that were locked instead (FAT, exFAT) and are read from
    /// the disk while the lock lasts.
    pub locked: Vec<String>,
    /// Volumes BitLocker holds locked, read from the disk as ciphertext. The
    /// image is only good if they are still locked after the last read.
    pub sealed: Vec<String>,
    pub warnings: Vec<String>,
    /// Keeps the locks. Last, so that the reader is gone before any lock is
    /// let go; whoever holds the `LiveDisk` must keep it for the whole read.
    pub holds: Vec<Box<dyn Any>>,
}

/// Freeze every mounted volume on `disk` and lay the copies over it.
///
/// Every volume is matched to its partition before the first copy is taken,
/// so a disk that cannot be handled is refused without side effects. If any
/// volume cannot be frozen the whole run fails and the copies made so far
/// are released: reading that one volume from the disk would silently lose
/// whatever Windows had not flushed yet.
pub fn assemble(
    mut disk: Source,
    volumes: &[MountedVolume],
    host: &mut dyn DiskHost,
    writers: Writers,
    allow_lock: bool,
    omitted: &crate::exclude::Ranges,
) -> Result<LiveDisk> {
    let shown = disk.path().display().to_string();
    let Some(table) = parttable::read(&mut disk)? else {
        return Err(Error::other(format!(
            "{shown} has mounted volumes but no partition table that can be read, \
             so they cannot be placed on the disk"
        )));
    };
    let planned = plan(&table, volumes)?;

    let mut warnings = Vec::new();
    // Told by the boot sector on the disk; the volume itself shows it unlocked.
    let mut encrypted = Vec::with_capacity(planned.len());
    for (_, p) in &planned {
        let mut boot = [0u8; 512];
        Window::new(&mut disk, p.start, p.len).read_at(0, &mut boot)?;
        encrypted.push(fsmap::container::is_bitlocker(&boot));
    }

    // A volume BitLocker holds locked cannot be written to, and nothing can
    // be read through it: the disk is the only place to take it from, and
    // what is there is complete and consistent, though encrypted. Both the
    // disk and Windows have to say so.
    let mut sealed = Vec::with_capacity(planned.len());
    for (i, (name, _)) in planned.iter().enumerate() {
        let is = encrypted[i] && host.is_locked(name);
        if is && !allow_lock && !is_unmounted_name(name) {
            return Err(Error::other(format!(
                "{name} is locked by BitLocker and gets no shadow copy, which was \
                 required. Unlock it, or leave --require-vss off to store it encrypted, \
                 as the disk holds it."
            )));
        }
        sealed.push(is);
    }

    // Volumes dsnap takes no shadow copy of. A FAT or exFAT volume is locked
    // for the duration instead (before any copy is taken, so a lock that
    // fails costs nothing), and then read from the disk, which cannot change
    // under a lock. One that cannot be locked and that no application can
    // reach (no drive letter, no folder) is read from the disk with a
    // warning; one that is mounted somewhere is refused, because reading it
    // straight from the disk would lose what is not flushed yet.
    let names: Vec<String> = planned
        .iter()
        .zip(&sealed)
        .filter(|(_, s)| !**s)
        .map(|((n, _), _)| n.clone())
        .collect();
    let unfreezable = if names.is_empty() {
        Vec::new()
    } else {
        host.unfreezable(&names)?
    };
    let mut direct: Vec<bool> = Vec::with_capacity(planned.len());
    let mut holds: Vec<Box<dyn Any>> = Vec::new();
    let mut locked: Vec<String> = Vec::new();
    // Volumes read through their lock instead of from the disk.
    let mut through_lock: Vec<Option<Frozen>> = planned.iter().map(|_| None).collect();
    for (i, (name, _)) in planned.iter().enumerate() {
        if sealed[i] {
            direct.push(true);
            continue;
        }
        if !unfreezable.contains(name) {
            direct.push(false);
            continue;
        }
        let unreachable = is_unmounted_name(name);
        if allow_lock {
            match host.hold(name, encrypted[i]) {
                Ok(Some(held)) => {
                    let from = match held {
                        Held::Lock(guard) => {
                            holds.push(guard);
                            " from the disk"
                        }
                        Held::Reader(reader) => {
                            through_lock[i] = Some(reader);
                            ""
                        }
                    };
                    locked.push(name.clone());
                    warnings.push(format!(
                        "{name} gets no shadow copy, so it was locked and dismounted while \
                         its blocks were read{from}. Programs could not use it \
                         meanwhile, and it shows the moment it was locked, not the moment \
                         of any shadow copy"
                    ));
                    direct.push(true);
                    continue;
                }
                Ok(None) => {}
                Err(e) if unreachable => {
                    warnings.push(format!(
                        "{name} could not be locked ({e}) and has no drive letter or \
                         folder, so it was read directly from the disk"
                    ));
                    direct.push(true);
                    continue;
                }
                Err(e) => {
                    return Err(Error::other(format!(
                        "{e}\nTake the disk offline first (diskpart: `select disk N`, \
                         `offline disk`), or pass --no-vss to read it as it is."
                    )));
                }
            }
        }
        if !unreachable {
            return Err(Error::other(format!(
                "{name} is mounted, but dsnap cannot take a copy of it (FAT and exFAT \
                 volumes get no shadow copy), so \
                 reading it straight from the disk would lose whatever has not been \
                 flushed yet. Take the disk offline first (diskpart: `select disk N`, \
                 `offline disk`), or pass --no-vss to read it as it is."
            )));
        }
        warnings.push(format!(
            "{name} has no drive letter or folder and gets no shadow copy, so it was \
             read directly from the disk"
        ));
        direct.push(true);
    }

    // All the copies are taken in one call, so a host that can do it takes
    // them at one moment; if one cannot be made, none is kept.
    let to_freeze: Vec<String> = planned
        .iter()
        .zip(&direct)
        .filter(|(_, d)| !**d)
        .map(|((n, _), _)| n.clone())
        .collect();
    let mut frozen_set = if to_freeze.is_empty() {
        FrozenSet {
            copies: Vec::new(),
            one_moment: true,
            set_id: None,
            notes: Vec::new(),
        }
    } else {
        host.freeze_set(&to_freeze, writers).map_err(|e| {
            Error::other(format!(
                "{e}\n{} mounted, so reading {} straight from the disk would lose whatever \
                 has not been flushed yet. Take the disk offline first (diskpart: `select \
                 disk N`, `offline disk`), or pass --no-vss to read it as it is.",
                if to_freeze.len() == 1 {
                    "It is"
                } else {
                    "They are"
                },
                if to_freeze.len() == 1 { "it" } else { "them" },
            ))
        })?
    };
    if frozen_set.copies.len() != to_freeze.len() {
        return Err(Error::other(format!(
            "internal error: {} shadow copies for {} volumes",
            frozen_set.copies.len(),
            to_freeze.len()
        )));
    }
    warnings.append(&mut frozen_set.notes);

    let mut reader = Composite::new(disk);
    let mut copies = frozen_set.copies.into_iter();
    for (i, (name, p)) in planned.iter().enumerate() {
        let (mut volume, what) = match through_lock[i].take() {
            Some(volume) => (volume, "the locked volume"),
            None if direct[i] => {
                if sealed[i] {
                    warnings.push(format!(
                        "{name} is locked by BitLocker and was read from the disk, so the \
                         image holds it encrypted, as the disk does. After a restore it \
                         needs its BitLocker password or recovery key."
                    ));
                } else if encrypted[i] {
                    warnings.push(format!(
                        "{name} is BitLocker-protected and was read from the disk, so the \
                         image holds it encrypted, as the disk does. After a restore it \
                         needs its BitLocker password or recovery key."
                    ));
                }
                continue;
            }
            None => {
                let copy = copies.next().expect("counted above");
                // Recorded so a copy left behind by a hard kill can be found.
                warnings.push(format!(
                    "shadow copy {} of {name} is in use for this backup",
                    copy.id()
                ));
                (copy, "the shadow copy")
            }
        };
        if encrypted[i] {
            warnings.push(format!(
                "{name} is BitLocker-protected. The image holds its contents decrypted, \
                 as a backup of the volume alone would, so protect the image itself \
                 (with a password)."
            ));
        }
        if volume.size() != p.len {
            warnings.push(format!(
                "{what} of {name} is {} bytes and its partition {}; the difference was \
                 read from the disk",
                volume.size(),
                p.len
            ));
        }
        let len = frozen_len(&mut volume, p.len, encrypted[i])?;
        reader.overlay(p.start, len, volume)?;
    }

    if to_freeze.len() > 1 {
        match (&frozen_set.set_id, frozen_set.one_moment) {
            (Some(id), true) => warnings.push(format!(
                "the shadow copies of {} were taken as one set ({id}) and show the same moment",
                to_freeze.join(", ")
            )),
            (_, true) => {}
            (_, false) => warnings.push(
                "the shadow copies were taken one after another, not as one set: each \
                 volume is consistent in itself, but they show slightly different moments"
                    .to_string(),
            ),
        }
    }
    for p in &table.partitions {
        // One that is left out is not read at all.
        if planned.iter().any(|(_, q)| q == p) || omitted.covers(p.start, p.len) {
            continue;
        }
        let kind = fsmap::detect(&mut Window::new(&mut reader, p.start, p.len))?;
        if kind != FsKind::Unknown {
            warnings.push(format!(
                "the {} partition at offset {} has no drive letter and was read \
                 directly from the disk",
                kind.name(),
                p.start
            ));
        }
    }

    let sealed: Vec<String> = planned
        .iter()
        .zip(&sealed)
        .filter(|(_, s)| **s)
        .map(|((name, _), _)| name.clone())
        .collect();

    Ok(LiveDisk {
        reader,
        sealed,
        volumes: planned
            .into_iter()
            .zip(direct)
            .filter(|(_, d)| !d)
            .map(|((name, _), _)| name)
            .collect(),
        locked,
        warnings,
        holds,
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_volume_that_needs_another_one_first_gets_a_later_round() {
        let mut a_done = false;
        let mut pauses = 0;
        let (done, left) = super::in_rounds(
            vec!["b", "a"],
            5,
            |v| {
                if *v == "a" {
                    a_done = true;
                } else if !a_done {
                    return Err(5);
                }
                Ok(())
            },
            || pauses += 1,
        );
        assert_eq!(done, vec![("a", 1), ("b", 2)]);
        assert!(left.is_empty());
        assert_eq!(pauses, 1);
    }

    #[test]
    fn a_volume_that_is_never_free_is_reported_after_the_last_round() {
        let mut tries = 0;
        let mut pauses = 0;
        let (done, left) = super::in_rounds(
            vec!["held", "free"],
            4,
            |v| {
                if *v == "free" {
                    return Ok(());
                }
                tries += 1;
                Err(tries)
            },
            || pauses += 1,
        );
        assert_eq!(done, vec![("free", 1)]);
        assert_eq!(left, vec![("held", 4)]);
        assert_eq!(pauses, 3);
    }

    use super::*;
    use crate::backup::SnapshotMode;
    use crate::fsmap::parttable::Style;

    #[test]
    fn only_fat_and_exfat_are_locked_instead_of_copied() {
        for fs in ["FAT", "FAT32", "exFAT", "EXFAT", "fat32"] {
            assert!(is_fat_family(fs), "{fs}");
        }
        for fs in ["NTFS", "ReFS", "UDF", "CDFS", "", "FAT64"] {
            assert!(!is_fat_family(fs), "{fs:?}");
        }
    }

    #[test]
    fn a_single_volume_is_locked_only_in_the_one_case() {
        use SnapshotMode::*;
        let fat = Some("FAT32");
        assert!(locks_single_volume(false, true, Auto, fat));
        assert!(!locks_single_volume(true, true, Auto, fat), "a disk");
        assert!(!locks_single_volume(false, false, Auto, fat), "not mounted");
        assert!(!locks_single_volume(false, true, Never, fat), "--no-vss");
        assert!(
            !locks_single_volume(false, true, Require, fat),
            "--require-vss"
        );
        assert!(!locks_single_volume(false, true, Auto, Some("NTFS")));
        assert!(
            !locks_single_volume(false, true, Auto, None),
            "BitLocker locked"
        );
    }

    /// A source holding one repeated byte.
    struct Fill(u8, u64);
    impl ReadAt for Fill {
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()> {
            assert!(
                offset + buf.len() as u64 <= self.1,
                "read outside the source"
            );
            buf.fill(self.0);
            Ok(())
        }
        fn size(&self) -> u64 {
            self.1
        }
    }

    #[test]
    fn a_read_across_overlay_edges_takes_each_part_from_its_source() {
        let mut c = Composite::new(Fill(0, 100));
        // Added out of order, and two of them touching.
        c.overlay(60, 10, Fill(3, 10)).unwrap();
        c.overlay(20, 10, Fill(1, 10)).unwrap();
        c.overlay(30, 10, Fill(2, 10)).unwrap();
        assert_eq!(c.size(), 100);

        let mut whole = [0xFFu8; 100];
        c.read_at(0, &mut whole).unwrap();
        let mut want = [0u8; 100];
        want[20..30].fill(1);
        want[30..40].fill(2);
        want[60..70].fill(3);
        assert_eq!(whole, want);

        // Starting and ending inside overlays.
        let mut part = [0xFFu8; 40];
        c.read_at(25, &mut part).unwrap();
        assert_eq!(part, want[25..65]);
    }

    #[test]
    fn overlays_may_not_overlap_or_leave_the_disk() {
        let mut c = Composite::new(Fill(0, 100));
        c.overlay(20, 10, Fill(1, 10)).unwrap();
        assert!(c.overlay(29, 5, Fill(2, 5)).is_err());
        assert!(c.overlay(15, 6, Fill(2, 6)).is_err());
        assert!(c.overlay(95, 10, Fill(2, 10)).is_err());
        assert!(c.overlay(u64::MAX, 2, Fill(2, 2)).is_err());
        assert!(c.overlay(50, 0, Fill(2, 0)).is_err());
        c.overlay(30, 5, Fill(2, 5)).unwrap();
    }

    fn table() -> PartitionTable {
        PartitionTable {
            style: Style::Gpt,
            partitions: vec![Partition::new(1000, 500), Partition::new(2000, 500)],
            metadata: Vec::new(),
            ebrs: Vec::new(),
            sector_size: 512,
            hybrid: false,
        }
    }

    fn vol(name: &str, extent: Option<(u64, u64)>) -> MountedVolume {
        MountedVolume {
            name: name.into(),
            extent,
        }
    }

    #[test]
    fn a_volume_is_matched_to_its_partition_exactly() {
        let got = plan(&table(), &[vol("Q:", Some((2000, 500)))]).unwrap();
        assert_eq!(got, vec![("Q:".to_string(), table().partitions[1])]);
        assert!(plan(&table(), &[]).unwrap().is_empty());
    }

    #[test]
    fn anything_but_an_exact_match_is_refused() {
        let t = table();
        for extent in [
            Some((1001, 500)),
            Some((1000, 499)),
            Some((1500, 500)),
            None,
        ] {
            assert!(plan(&t, &[vol("P:", extent)]).is_err(), "{extent:?}");
        }
        let twice = [vol("P:", Some((1000, 500))), vol("Q:", Some((1000, 500)))];
        assert!(plan(&t, &twice).is_err());
    }

    #[test]
    fn extents_decide_which_volumes_belong_to_the_disk() {
        let e = |disk, start| DiskExtent {
            disk,
            start,
            len: 500,
        };
        assert_eq!(MountedVolume::on_disk("P:", &[e(1, 1000)], 2), None);
        assert_eq!(MountedVolume::on_disk("P:", &[], 2), None);
        assert_eq!(
            MountedVolume::on_disk("P:", &[e(2, 1000)], 2),
            Some(vol("P:", Some((1000, 500))))
        );
        // Spanned over two disks, or two runs on one: listed, but unplaceable.
        for extents in [[e(2, 1000), e(3, 0)], [e(2, 1000), e(2, 2000)]] {
            assert_eq!(
                MountedVolume::on_disk("S:", &extents, 2),
                Some(vol("S:", None))
            );
        }
    }
}

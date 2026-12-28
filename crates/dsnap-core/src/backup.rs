//! Creating an image.

use crate::codec::Codec;
use crate::error::{Error, Result};
use crate::exclude::{self, Pattern, Ranges};
use crate::format::{self, BlockKind, Metadata, ParentRef, DEFAULT_BLOCK_SIZE};
use crate::fsmap::{self, ReadAt, UsedMap};
use crate::hashfile::{self, HashFile};
use crate::image::ImageReader;
use crate::livedisk::{self, Composite, DiskHost, SystemHost};
use crate::partitions::{self, PartitionId};
use crate::salvage::Salvage;
use crate::source::Source;
use crate::writer::{same_file, ImageWriter};
use rand::RngCore;
use std::path::{Path, PathBuf};

/// How to get a consistent view of a volume that is in use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SnapshotMode {
    /// Use a shadow copy when the source is a mounted volume, and refuse to
    /// continue if one cannot be made. This is the safe default: reading a
    /// live volume directly can produce a file system that never existed.
    #[default]
    Auto,
    /// Always require a shadow copy, even for a source that is not mounted.
    Require,
    /// Read the volume directly. Fast, and correct only if nothing writes
    /// to the volume while the backup runs.
    Never,
}

/// What the parent of a differential backup is read from.
#[derive(Debug, Clone)]
pub enum ParentSource {
    /// A previous image, full or itself differential; its trailer is read
    /// for the hashes.
    Image(PathBuf),
    /// A `.dsh` sidecar written beside a previous image.
    Hashes(PathBuf),
}

#[derive(Debug, Clone)]
pub struct BackupOptions {
    pub block_size: u32,
    pub codec: Codec,
    pub password: Option<String>,
    /// Maximum bytes per image part; `None` keeps one file.
    pub split_size: Option<u64>,
    /// Read only the clusters the file system reports as used.
    pub used_blocks_only: bool,
    pub parent: Option<ParentSource>,
    /// Overrides the label recorded in the image.
    pub label: Option<String>,
    /// Write the `.dsh` sidecar beside the image.
    pub write_hash_file: bool,
    /// How to handle a source that is mounted and in use.
    pub snapshot: SnapshotMode,
    /// Whether applications (VSS writers) are asked to flush before a
    /// shadow copy. Windows only.
    pub vss_writers: livedisk::Writers,
    /// Room for changes to the origin while an LVM snapshot lives; `None`
    /// takes a fifth of the origin. Linux only.
    pub snapshot_size: Option<u64>,
    /// Files to leave out; see [`crate::exclude::Pattern`].
    pub exclude: Vec<String>,
    /// Of a whole disk, only these partitions, with the partition table and
    /// what lies between partitions. `None` takes all of them.
    pub partitions: Option<Vec<PartitionId>>,
    /// How often a read that fails is tried again.
    pub retries: u32,
    /// Replace what stays unreadable by zeros and go on.
    pub skip_bad_sectors: bool,
}

impl Default for BackupOptions {
    fn default() -> Self {
        BackupOptions {
            block_size: DEFAULT_BLOCK_SIZE,
            codec: Codec::Lz4,
            password: None,
            split_size: None,
            used_blocks_only: true,
            parent: None,
            label: None,
            write_hash_file: true,
            snapshot: SnapshotMode::Auto,
            vss_writers: livedisk::Writers::Auto,
            snapshot_size: None,
            exclude: Vec::new(),
            partitions: None,
            retries: 2,
            skip_bad_sectors: false,
        }
    }
}

/// Live counters handed to the progress callback.
#[derive(Debug, Clone, Default)]
pub struct Progress {
    pub blocks_total: u64,
    pub blocks_done: u64,
    /// Blocks that actually had to be read from the source.
    pub blocks_read: u64,
    pub bytes_read: u64,
    pub bytes_stored: u64,
    pub blocks_zero: u64,
    pub blocks_unallocated: u64,
    pub blocks_unchanged: u64,
}

impl Progress {
    pub fn fraction(&self) -> f32 {
        if self.blocks_total == 0 {
            0.0
        } else {
            self.blocks_done as f32 / self.blocks_total as f32
        }
    }
}

#[derive(Debug, Clone)]
pub struct BackupReport {
    pub image_id: String,
    pub parts: Vec<PathBuf>,
    pub hash_file: Option<PathBuf>,
    pub source_size: u64,
    pub stored_bytes: u64,
    pub progress: Progress,
    pub filesystem: Option<String>,
    pub used_blocks_only: bool,
    /// Whether the image was taken from a frozen point-in-time copy.
    pub used_snapshot: bool,
    /// For a whole disk imaged while mounted: the volumes that were each
    /// read from their own shadow copy. Empty otherwise.
    pub snapshot_volumes: Vec<String>,
    /// Volumes that have no shadow copy (FAT, exFAT) and were locked and
    /// dismounted while they were read instead. For a whole disk these are
    /// in addition to `snapshot_volumes`; for a single volume it is that
    /// volume.
    pub locked_volumes: Vec<String>,
    /// Volumes of a whole disk that BitLocker held locked; the image holds
    /// them encrypted, as the disk does.
    pub sealed_volumes: Vec<String>,
    /// The source was a whole disk put together from its volumes.
    pub live_disk: bool,
    /// Files left out, and the bytes they take on the source.
    pub excluded_files: u64,
    pub excluded_bytes: u64,
    /// What could not be read: offset and length. Zeros in the image.
    pub unreadable: Vec<(u64, u64)>,
    /// The list of it beside the image.
    pub bad_sector_log: Option<PathBuf>,
    /// Things the user should know about this image. Not errors.
    pub warnings: Vec<String>,
}

impl BackupReport {
    /// Stored bytes as a fraction of the source size.
    pub fn ratio(&self) -> f64 {
        if self.source_size == 0 {
            0.0
        } else {
            self.stored_bytes as f64 / self.source_size as f64
        }
    }
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn random_id() -> String {
    let mut b = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut b);
    format::to_hex(&b)
}

fn is_all_zero(buf: &[u8]) -> bool {
    // Compare against a zeroed window in word-sized steps; the optimizer
    // turns this into vectorised loads.
    buf.iter().all(|&b| b == 0)
}

/// Previous-run hashes used to decide what a differential must store.
struct ParentInfo {
    image_id: String,
    created_unix: u64,
    source_label: String,
    block_size: u32,
    source_size: u64,
    /// It needs a parent itself.
    differential: bool,
    hashes: Vec<[u8; 32]>,
}

fn load_parent(p: &ParentSource, password: Option<&str>) -> Result<ParentInfo> {
    match p {
        ParentSource::Hashes(path) => {
            let hf = HashFile::read(path)?;
            if hf.encrypted && password.is_none() {
                return Err(Error::PasswordRequired);
            }
            // If the image is at hand, see that the password is its own: a
            // restore opens both with the same one.
            let image = path.with_extension("");
            if hashfile::sidecar_path(&image) == *path && image.exists() {
                // Any other error is no obstacle; the hashes are all there.
                if let Err(e @ (Error::PasswordRequired | Error::BadPassword)) =
                    ImageReader::open(&image, password)
                {
                    return Err(e);
                }
            }
            Ok(ParentInfo {
                image_id: hf.image_id,
                created_unix: hf.created_unix,
                source_label: hf.source_label,
                block_size: hf.block_size,
                source_size: hf.source_size,
                differential: hf.differential,
                hashes: hf.hashes,
            })
        }
        ParentSource::Image(path) => {
            let img = ImageReader::open(path, password)?;
            let m = img.metadata();
            Ok(ParentInfo {
                image_id: m.image_id.clone(),
                created_unix: m.created_unix,
                source_label: m.source_label.clone(),
                block_size: m.block_size,
                source_size: m.source_size,
                differential: m.parent.is_some(),
                hashes: img.index().iter().map(|e| e.hash).collect(),
            })
        }
    }
}

/// What the blocks are read from.
enum Input {
    /// A volume, a shadow copy of one, a disk or an image file.
    Plain(Source),
    /// A mounted disk, put together from shadow copies and the disk itself.
    Live(Composite),
}

impl Input {
    fn reader(&mut self) -> &mut dyn ReadAt {
        match self {
            Input::Plain(s) => s,
            Input::Live(c) => c,
        }
    }
}

/// Reading a snapshot that ran full fails with a bare I/O error; this is the
/// error that says what happened.
#[cfg(unix)]
fn snapshot_failure(snapshot: &mut Option<crate::lvm::Snapshot>) -> Option<Error> {
    snapshot.as_mut()?.check_valid().err()
}

/// The LVM snapshot a backup of `path` is to be read from, if it gets one.
#[cfg(unix)]
fn take_snapshot(
    source_id: &str,
    path: &Path,
    is_disk: bool,
    in_use: bool,
    opts: &BackupOptions,
    warnings: &mut Vec<String>,
) -> Result<Option<crate::lvm::Snapshot>> {
    if opts.snapshot == SnapshotMode::Never {
        return Ok(None);
    }
    let required = opts.snapshot == SnapshotMode::Require;
    let volume = crate::lvm::mapper_path(path).filter(|_| !is_disk);
    let Some(volume) = volume else {
        if required {
            return Err(Error::other(format!(
                "{source_id} is not an LVM logical volume, and on Linux only those can \
                 be given a snapshot"
            )));
        }
        return Ok(None);
    };
    if !in_use && !required {
        return Ok(None);
    }
    let request = crate::lvm::Request {
        device: &volume.to_string_lossy(),
        name: format!("dsnap_{:08x}", rand::thread_rng().next_u32()),
        size: opts.snapshot_size,
        loop_devices_only: crate::source::virtual_only(),
    };
    let (snapshot, notes) = crate::lvm::Snapshot::create(crate::lvm::SystemRunner, request)
        .map_err(|e| {
            Error::other(format!(
                "{source_id} is in use, and no snapshot of it could be taken: {e}\nPass \
                 --no-vss to read it while it changes."
            ))
        })?;
    warnings.extend(notes);
    Ok(Some(snapshot))
}

/// An image must not land on what it is made of: it would grow with every
/// block of itself. On the same disk but elsewhere it is worth a warning.
fn beside_the_source(
    source_id: &str,
    source: &Path,
    out: &Path,
    omitted: &Ranges,
) -> Result<Option<String>> {
    if !crate::platform::is_device_path(source) {
        return Ok(None);
    }
    let target = crate::platform::place_of(out).extents;
    let disk = crate::platform::disk_number_of_path(source);
    #[cfg(windows)]
    let mine = match disk {
        Some(_) => Vec::new(),
        None => crate::platform::volume_disk_extents(source_id),
    };
    #[cfg(not(windows))]
    let mine: Vec<crate::platform::DiskExtent> = Vec::new();
    let inside = target.iter().any(|t| match disk {
        Some(n) => t.disk == n && !omitted.covers(t.start, t.len),
        None => mine.contains(t),
    });
    if inside {
        return Err(Error::other(format!(
            "{} lies on {source_id}, which is to be read. The copy needs a place outside of \
             what it holds, best on another disk",
            out.display()
        )));
    }
    let same_disk = target
        .iter()
        .any(|t| disk == Some(t.disk) || mine.iter().any(|m| m.disk == t.disk));
    Ok(same_disk.then(|| {
        "the image is on the same disk as what it was made of. If that disk fails, both are \
         gone"
            .to_string()
    }))
}

/// Create the image, unless that would destroy what is about to be read.
fn open_image(out: &Path, source_path: &Path, opts: &BackupOptions) -> Result<ImageWriter> {
    let mut read_from = vec![("source", source_path)];
    let mut chain = Vec::new();
    if let Some(ParentSource::Image(p) | ParentSource::Hashes(p)) = &opts.parent {
        read_from.push(("previous backup", p));
        chain = crate::image::ancestors(p);
        if let ParentSource::Hashes(h) = &opts.parent.as_ref().expect("just seen") {
            let image = h.with_extension("");
            if hashfile::sidecar_path(&image) == *h {
                chain.extend(crate::image::ancestors(&image));
                chain.push(image);
            }
        }
    }
    read_from.extend(chain.iter().map(|p| ("base of this backup", p.as_path())));
    for (what, path) in read_from {
        if same_file(path, out) || same_file(path, &hashfile::sidecar_path(out)) {
            return Err(Error::other(format!(
                "{} is the {what} itself; give the image another name",
                out.display()
            )));
        }
    }
    ImageWriter::create(out, opts.split_size, opts.codec, opts.password.as_deref())
}

/// Back up `source_id` into the image at `out`.
///
/// `source_id` is a drive letter on Windows (`C:`), a device node on Linux
/// (`/dev/sda2`), or the path of an image file — the engine does not care
/// which, which is what makes it testable.
///
/// `progress` returns `false` to stop the run. A cancelled backup deletes
/// the partial image rather than leaving something that looks restorable.
pub fn backup(
    source_id: &str,
    out: &Path,
    opts: &BackupOptions,
    progress: &mut dyn FnMut(&Progress) -> bool,
) -> Result<BackupReport> {
    backup_with_host(source_id, out, opts, progress, &mut SystemHost)
}

/// [`backup`], with the system's knowledge about disks supplied by `host`.
pub fn backup_with_host(
    source_id: &str,
    out: &Path,
    opts: &BackupOptions,
    progress: &mut dyn FnMut(&Progress) -> bool,
    host: &mut dyn DiskHost,
) -> Result<BackupReport> {
    read_out(source_id, To::Image(out), opts, progress, host)
}

/// Copy a disk or volume straight onto another one, or into a raw image file.
/// It is read like for a backup: shadow copies, used space only.
///
/// The target has to be at least as large. `opts` is about reading; what it
/// says about images does not apply.
pub fn clone_onto(
    source_id: &str,
    target_id: &str,
    allow_device: bool,
    opts: &BackupOptions,
    progress: &mut dyn FnMut(&Progress) -> bool,
) -> Result<BackupReport> {
    clone_with_host(
        source_id,
        target_id,
        allow_device,
        opts,
        progress,
        &mut SystemHost,
    )
}

/// [`clone_onto`], with the system's knowledge about disks supplied by `host`.
pub fn clone_with_host(
    source_id: &str,
    target_id: &str,
    allow_device: bool,
    opts: &BackupOptions,
    progress: &mut dyn FnMut(&Progress) -> bool,
    host: &mut dyn DiskHost,
) -> Result<BackupReport> {
    if opts.parent.is_some() || opts.password.is_some() || opts.partitions.is_some() {
        return Err(Error::other(
            "a copy is neither differential nor encrypted, and always whole; make an image for \
             that",
        ));
    }
    let to = To::Target {
        id: target_id,
        allow_device,
    };
    read_out(source_id, to, opts, progress, host)
}

/// Where what is read goes.
enum To<'a> {
    Image(&'a Path),
    Target { id: &'a str, allow_device: bool },
}

/// Takes the blocks in order.
enum Sink {
    Image(Box<ImageWriter>),
    Target(Box<crate::restore::CloneWriter>),
}

impl Sink {
    fn virtual_block(&mut self, kind: BlockKind, hash: [u8; 32]) -> Result<()> {
        match self {
            Sink::Image(w) => {
                w.virtual_block(kind, hash);
                Ok(())
            }
            Sink::Target(t) => t.virtual_block(kind),
        }
    }

    fn block(&mut self, buf: &[u8], hash: [u8; 32]) -> Result<()> {
        match self {
            Sink::Image(w) => w.block(buf, hash),
            Sink::Target(t) => t.block(buf),
        }
    }

    fn stored_bytes(&self) -> u64 {
        match self {
            Sink::Image(w) => w.stored_bytes(),
            Sink::Target(t) => t.written(),
        }
    }

    /// An error from here on finds the target changed already.
    fn partly<T>(&self, r: Result<T>) -> Result<T> {
        match self {
            Sink::Image(_) => r,
            Sink::Target(t) => t.partly(r),
        }
    }
}

fn read_out(
    source_id: &str,
    to: To,
    opts: &BackupOptions,
    progress: &mut dyn FnMut(&Progress) -> bool,
    host: &mut dyn DiskHost,
) -> Result<BackupReport> {
    let _awake = crate::platform::Awake::new();
    let mut warnings: Vec<String> = Vec::new();
    let patterns = opts
        .exclude
        .iter()
        .map(|p| Pattern::parse(p, source_id))
        .collect::<Result<Vec<_>>>()?;
    let source_path = crate::source::resolve_source_path(source_id);
    let source_is_live =
        crate::platform::is_device_path(&source_path) && crate::platform::is_mounted(&source_path);

    // A whole disk is never "mounted" itself, but the file systems on its
    // partitions are, and Windows buffers writes to them. Reading the disk
    // underneath them yields whatever has been flushed so far -- which, on a
    // volume written to moments earlier, can be none of it. So each of those
    // partitions is read from a shadow copy of its volume instead.
    // Before anything is read from a device, the partition table included.
    let fresh = if crate::platform::is_device_path(&source_path) {
        crate::platform::drop_cached(&source_path)
    } else {
        Ok(())
    };
    let disk_volumes = host.mounted_volumes(&source_path);
    let is_disk = disk_volumes.is_some();
    // Asked now: after a lock and dismount there is no file system to tell
    // whether the volume is unlocked.
    if !is_disk && host.is_locked(source_id) {
        return Err(Error::other(format!(
            "{source_id} is locked by BitLocker, so its contents cannot be read. Unlock \
             it (manage-bde -unlock) and back it up again, or back up the whole disk, \
             which stores it encrypted."
        )));
    }
    if !is_disk && host.decrypts(source_id) {
        warnings.push(format!(
            "{source_id} is BitLocker-protected and unlocked. The image holds its \
             contents decrypted, so protect the image itself (with a password)."
        ));
    }
    let mut live_volumes = disk_volumes.unwrap_or_default();
    let omitted = match &opts.partitions {
        Some(wanted) => partitions::all_but(&mut Source::open_path(&source_path)?, wanted)?,
        None => Ranges::default(),
    };
    // A volume that is not wanted needs neither a copy nor a lock.
    let mounted = live_volumes.len();
    live_volumes.retain(|v| {
        !v.extent
            .is_some_and(|(start, len)| omitted.covers(start, len))
    });
    // What stays mounted beside what is read keeps the cache of the disk
    // alive: then it must have been dropped.
    if live_volumes.len() < mounted {
        fresh?;
    }
    let file = match &to {
        To::Image(out) => Some(out.to_path_buf()),
        To::Target { id, .. } => Some(crate::source::resolve_source_path(id))
            .filter(|p| !crate::platform::is_device_path(p)),
    };
    if let Some(out) = file {
        warnings.extend(beside_the_source(source_id, &source_path, &out, &omitted)?);
    }
    let assemble =
        !live_volumes.is_empty() && opts.snapshot != SnapshotMode::Never && host.can_freeze();
    if !live_volumes.is_empty() && !assemble {
        let mut names: Vec<&str> = live_volumes.iter().map(|v| v.name.as_str()).collect();
        names.dedup();
        if opts.snapshot == SnapshotMode::Never {
            // A locked volume has nothing waiting to be flushed.
            let (locked, open): (Vec<&str>, Vec<&str>) =
                names.iter().copied().partition(|n| host.is_locked(n));
            if !open.is_empty() {
                warnings.push(format!(
                    "{source_id} was read while {} still mounted. Anything not yet \
                     flushed to the disk is missing from this image.",
                    if open.len() == 1 {
                        format!("{} was", open[0])
                    } else {
                        format!("{} were", open.join(", "))
                    }
                ));
            }
            if !locked.is_empty() {
                warnings.push(format!(
                    "locked by BitLocker: {}. The image holds what is there encrypted, as \
                     the disk does; after a restore it needs its BitLocker password or \
                     recovery key.",
                    locked.join(", ")
                ));
            }
        } else {
            return Err(Error::other(format!(
                "{source_id} carries mounted file systems ({}), and there is no \
                 shadow copy service here to read them consistently. Unmount them \
                 first, or pass --no-vss to read the disk as it is and accept that \
                 unflushed writes will be missing.",
                names.join(", ")
            )));
        }
    }
    if is_disk
        && live_volumes.is_empty()
        && opts.snapshot == SnapshotMode::Require
        && host.can_freeze()
    {
        return Err(Error::other(format!(
            "{source_id} has no mounted volume to take a shadow copy of"
        )));
    }

    // Take a shadow copy of a volume that is in use, and hold it open for
    // the whole backup. Dropping it releases it, including on an error.
    #[cfg(windows)]
    let _shadow;
    // Both are only reassigned on Windows, where shadow copies exist.
    #[allow(unused_mut)]
    let mut read_path = source_path.clone();
    #[allow(unused_mut)]
    let mut used_snapshot = false;

    // A mounted FAT or exFAT volume gets no shadow copy from dsnap. Unless
    // a shadow copy was demanded, it is locked for the duration and read
    // through the handle that holds the lock.
    #[cfg(windows)]
    let lock_volume = livedisk::locks_single_volume(
        is_disk,
        source_is_live,
        opts.snapshot,
        source_is_live
            .then(|| crate::platform::file_system_of(source_id))
            .flatten()
            .as_deref(),
    );
    #[cfg(windows)]
    if !is_disk
        && !lock_volume
        && opts.snapshot != SnapshotMode::Never
        && (source_is_live || opts.snapshot == SnapshotMode::Require)
    {
        match crate::vss::create(source_id, opts.vss_writers) {
            Ok((sc, notes)) => {
                warnings.extend(notes);
                // Recorded so a shadow left behind by a hard kill can be
                // found and removed with `vssadmin delete shadows`.
                warnings.push(format!("shadow copy {} is in use for this backup", sc.id()));
                read_path = std::path::PathBuf::from(sc.device_path());
                used_snapshot = true;
                _shadow = Some(sc);
            }
            // Some volumes simply cannot be snapshotted -- removable media,
            // and anything the provider does not support. Reading those
            // directly is the only option there is, so do it and say so.
            Err(e) if e.volume_unsupported() && opts.snapshot == SnapshotMode::Auto => {
                warnings.push(format!(
                    "{source_id} cannot be snapshotted ({e}), so it was read directly. \
                     If anything wrote to it during the backup, the image may be \
                     inconsistent."
                ));
                _shadow = None;
            }
            Err(e) => {
                return Err(Error::other(format!(
                    "{e}\n{source_id} is in use, so backing it up directly could produce \
                     an inconsistent image. Turn the shadow copy option off to do it \
                     anyway (--no-vss on the command line), or back up a volume that \
                     is idle."
                )));
            }
        }
    } else {
        _shadow = None::<crate::vss::ShadowCopy>;
    }

    // On Linux an LVM snapshot is what a shadow copy is on Windows. Declared
    // ahead of the source, so that every handle on it is closed first.
    #[cfg(unix)]
    let mut snapshot = if is_disk && host.can_freeze() {
        // The host takes copies of a disk's volumes itself.
        None
    } else {
        take_snapshot(
            source_id,
            &source_path,
            is_disk,
            source_is_live,
            opts,
            &mut warnings,
        )?
    };
    #[cfg(unix)]
    if let Some(s) = &snapshot {
        read_path = PathBuf::from(s.device_path());
        used_snapshot = true;
    }

    // Windows has its own words for every other way of reading a volume in
    // use; elsewhere this is the only one.
    if source_is_live && !used_snapshot && (opts.snapshot == SnapshotMode::Never || cfg!(unix)) {
        warnings.push(format!(
            "{source_id} was read directly while it was in use. If anything wrote to it \
             during the backup, the image may be inconsistent."
        ));
    }
    #[cfg(unix)]
    if !is_disk && !used_snapshot {
        let above = crate::platform::mounted_above(&source_path);
        if !above.is_empty() {
            warnings.push(format!(
                "{source_id} holds file systems that are mounted ({}). They were read \
                 while they could change, so they may be inconsistent in the image.",
                above.join(", ")
            ));
        }
    }

    let mut locked_volumes: Vec<String> = Vec::new();
    #[cfg(windows)]
    let src = if lock_volume {
        let s = Source::open_locked(&read_path).map_err(|e| {
            Error::other(format!(
                "{source_id} gets no shadow copy, so it has to be locked while it is read: {e}"
            ))
        })?;
        locked_volumes.push(source_id.to_string());
        warnings.push(format!(
            "{source_id} gets no shadow copy, so it was locked and dismounted while it \
             was read. Programs could not use it meanwhile"
        ));
        s
    } else {
        Source::open_path(&read_path)?
    };
    #[cfg(not(windows))]
    let src = Source::open_path(&read_path)?;
    if src.is_device() && !src.extended_io() {
        warnings.push(format!(
            "{source_id}: the file system driver would not lift its I/O boundary, \
             so the tail of the partition past the file system's own extent reads \
             as zeros. That tail holds NTFS's backup boot sector; the image will \
             not contain it."
        ));
    }
    let source_size = src.size();
    let sector_size = ReadAt::sector_size(&src);
    // Declared after `_shadow`, so every handle is closed before the copy
    // behind it is released.
    let mut snapshot_volumes = Vec::new();
    // Locks taken for a whole disk; they have to outlast every read.
    let mut _holds: Vec<Box<dyn std::any::Any>> = Vec::new();
    let mut sealed_volumes = Vec::new();
    let mut input = if assemble {
        let live = livedisk::assemble(
            src,
            &live_volumes,
            host,
            opts.vss_writers,
            opts.snapshot == SnapshotMode::Auto,
            &omitted,
        )?;
        warnings.extend(live.warnings);
        snapshot_volumes = live.volumes;
        locked_volumes = live.locked;
        sealed_volumes = live.sealed;
        _holds = live.holds;
        used_snapshot = !snapshot_volumes.is_empty();
        Input::Live(live.reader)
    } else {
        Input::Plain(src)
    };
    let block_size = opts.block_size.max(4096) as u64;
    let block_count = source_size.div_ceil(block_size);
    let source_identity = crate::identity::read(input.reader()).unwrap_or(None);

    if block_count > u32::MAX as u64 {
        return Err(Error::other(
            "too many blocks; use a larger --block-size for a source this big",
        ));
    }

    // --- parent, for a differential run -------------------------------
    let parent = match &opts.parent {
        Some(p) => {
            let info = load_parent(p, opts.password.as_deref())?;
            if info.block_size as u64 != block_size {
                return Err(Error::BlockSizeMismatch {
                    a: block_size as u32,
                    b: info.block_size,
                });
            }
            if info.source_size != source_size {
                return Err(Error::SizeChanged {
                    source_size,
                    parent: info.source_size,
                });
            }
            Some(info)
        }
        None => None,
    };

    // --- which blocks need reading ------------------------------------
    // The map is read through the same object as the data, so for an
    // assembled disk each partition's bitmap is the one in its shadow copy.
    let mapped = match &mut input {
        _ if !opts.used_blocks_only => Ok(None),
        input if opts.partitions.is_some() => {
            fsmap::whole_disk_map_without(input.reader(), block_size, &omitted)
        }
        Input::Plain(src) => fsmap::used_map(src, block_size),
        Input::Live(disk) => fsmap::whole_disk_map(disk, block_size),
    };
    #[cfg(unix)]
    let mapped = mapped.map_err(|e| snapshot_failure(&mut snapshot).unwrap_or(e));
    let mut warnings_from_map = None;
    let mapped = match mapped {
        // The map itself lies on bad sectors: read everything instead.
        Err(e) if opts.skip_bad_sectors => {
            warnings_from_map = Some(format!(
                "which space is free could not be read ({e}), so all of it is backed up"
            ));
            None
        }
        other => other?,
    };
    warnings.extend(warnings_from_map);
    let (used, fs_name) = match mapped {
        Some((m, desc)) => (Some(m), Some(desc)),
        None => match fsmap::describe(input.reader()) {
            Ok(name) => (None, Some(name)),
            Err(_) if opts.skip_bad_sectors => (None, None),
            Err(e) => return Err(e),
        },
    };
    let mut used = used;
    // Nobody has replayed the log of a volume that is not in use, and its
    // bitmap may not know of the last things written.
    if let (Some(map), Input::Plain(src), false) = (&mut used, &mut input, used_snapshot) {
        if !source_is_live && live_volumes.is_empty() && locked_volumes.is_empty() {
            for (start, len) in fsmap::unreplayed_ntfs(src)? {
                if omitted.covers(start, len) {
                    continue;
                }
                map.set_range_used(start, len, block_size);
                warnings.push(format!(
                    "the NTFS volume at byte {start} was not shut down cleanly, so all of it \
                     is backed up, free space included"
                ));
            }
        }
    }
    let used_blocks_only = used.is_some();
    let used = used.unwrap_or_else(|| UsedMap::all_used(block_count));

    // --- what to leave out ---------------------------------------------
    let excluded = if patterns.is_empty() {
        exclude::Excluded::default()
    } else {
        // Read from the same frozen copy as the blocks, so places and
        // contents belong together.
        match exclude::find(input.reader(), &opts.exclude, &patterns, &omitted) {
            // On bad sectors, too: then rather too much than nothing.
            Err(e) if opts.skip_bad_sectors => exclude::Excluded {
                warnings: vec![format!("--exclude had no effect, everything is in: {e}")],
                ..Default::default()
            },
            other => other?,
        }
    };
    warnings.extend(excluded.warnings);
    let mut salvage = Salvage {
        retries: opts.retries,
        skip: opts.skip_bad_sectors,
        pause: std::time::Duration::from_millis(200),
        sector: sector_size.unwrap_or(512).max(512) as u64,
        bad: Vec::new(),
        recovered: 0,
    };

    // --- write ----------------------------------------------------------
    let mut w = match &to {
        To::Image(out) => Sink::Image(Box::new(open_image(out, &source_path, opts)?)),
        To::Target { id, allow_device } => {
            Sink::Target(Box::new(crate::restore::CloneWriter::open(
                input.reader(),
                &source_path,
                is_disk,
                id,
                *allow_device,
                block_size,
            )?))
        }
    };

    let mut prog = Progress {
        blocks_total: block_count,
        ..Default::default()
    };

    let mut raw = vec![0u8; block_size as usize];

    let ended = (|| {
        for i in 0..block_count {
            let len = block_size.min(source_size - i * block_size) as usize;
            let buf = &mut raw[..len];

            if !used.is_used(i) || omitted.covers(i * block_size, len as u64) {
                // Free space: never even read, which is the whole point.
                buf.fill(0);
                prog.blocks_unallocated += 1;
                w.virtual_block(BlockKind::Unallocated, *blake3::hash(buf).as_bytes())?;
            } else if excluded.ranges.covers(i * block_size, len as u64) {
                // Zero, not free: a restore then clears what the target held
                // there. An old hibernation file must not come back to life.
                buf.fill(0);
                prog.blocks_zero += 1;
                w.virtual_block(BlockKind::Zero, *blake3::hash(buf).as_bytes())?;
            } else {
                if let Err(e) = input.reader().read_at(i * block_size, buf) {
                    #[cfg(unix)]
                    if let Some(full) = snapshot_failure(&mut snapshot) {
                        return Err(full);
                    }
                    salvage.recover(e, input.reader(), i * block_size, buf, &mut || {
                        progress(&prog)
                    })?;
                }
                excluded.ranges.blank(i * block_size, buf);
                // The edge of a partition that was not asked for.
                omitted.blank(i * block_size, buf);
                prog.blocks_read += 1;
                prog.bytes_read += len as u64;
                let hash = *blake3::hash(buf).as_bytes();

                if is_all_zero(buf) {
                    prog.blocks_zero += 1;
                    w.virtual_block(BlockKind::Zero, hash)?;
                } else if parent
                    .as_ref()
                    .and_then(|p| p.hashes.get(i as usize))
                    .map(|h| *h == hash)
                    .unwrap_or(false)
                {
                    prog.blocks_unchanged += 1;
                    w.virtual_block(BlockKind::Unchanged, hash)?;
                } else {
                    w.block(buf, hash)?;
                    prog.bytes_stored = w.stored_bytes();
                }
            }

            prog.blocks_done += 1;
            // Report roughly every 32 blocks, and always at the end.
            if (prog.blocks_done % 32 == 0 || prog.blocks_done == block_count) && !progress(&prog) {
                return Err(Error::Cancelled);
            }
        }

        // A snapshot that ran full no longer shows the origin as it was.
        #[cfg(unix)]
        if let Some(Err(e)) = snapshot.as_mut().map(|s| s.check_valid()) {
            return Err(e);
        }

        // A locked volume was read from the disk on the understanding that
        // nothing could write to it. Unlocked meanwhile, that no longer holds.
        for name in &sealed_volumes {
            if !host.is_locked(name) {
                return Err(Error::other(format!(
                    "{name} was unlocked while it was being read, so what was read of it may \
                 not belong together. No image was written; run the backup again."
                )));
            }
        }

        Ok(())
    })();
    w.partly(ended)?;
    let mut report = BackupReport {
        image_id: String::new(),
        parts: Vec::new(),
        hash_file: None,
        source_size,
        stored_bytes: 0,
        progress: prog.clone(),
        filesystem: fs_name.clone(),
        used_blocks_only,
        used_snapshot,
        snapshot_volumes,
        locked_volumes,
        sealed_volumes,
        live_disk: assemble,
        excluded_files: excluded.files,
        excluded_bytes: excluded.ranges.total(),
        unreadable: salvage.bad.clone(),
        bad_sector_log: None,
        warnings,
    };
    // Everything has been read: let the snapshot go before anything else can
    // fail, and say so if it will not.
    let cloned = match &mut w {
        Sink::Image(_) => None,
        Sink::Target(t) => Some(t.complete(input.reader())?),
    };
    drop(input);
    #[cfg(unix)]
    if let Some(mut s) = snapshot.take() {
        if let Err(e) = s.remove() {
            report.warnings.push(e.to_string());
        }
    }
    let (w, out) = match (w, to) {
        (Sink::Image(w), To::Image(out)) => (w, out),
        (Sink::Target(t), _) => {
            report.parts = vec![t.path().to_path_buf()];
            report.stored_bytes = t.written();
            report.warnings.extend(cloned.unwrap_or_default());
            progress(&report.progress);
            return Ok(report);
        }
        (Sink::Image(_), To::Target { .. }) => unreachable!("an image goes into an image"),
    };

    let image_id = random_id();
    let created_unix = now_unix();
    let label = opts
        .label
        .clone()
        .unwrap_or_else(|| source_id.trim().to_string());

    let mut meta = Metadata {
        image_id: image_id.clone(),
        tool_version: crate::VERSION.to_string(),
        created_unix,
        source_label: label.clone(),
        source_size,
        block_size: block_size as u32,
        block_count,
        codec: opts.codec,
        used_blocks_only,
        filesystem: fs_name.clone(),
        computer_name: hostname::get()
            .ok()
            .map(|h| h.to_string_lossy().into_owned()),
        split_size: opts.split_size,
        part_count: 0,
        parent: parent.as_ref().map(|p| ParentRef {
            image_id: p.image_id.clone(),
            created_unix: p.created_unix,
            source_label: p.source_label.clone(),
        }),
        encryption: None,
        stored_blocks: 0,
        stored_bytes: 0,
        sector_size,
        excluded: excluded.ranges.as_slice().to_vec(),
        exclude_patterns: opts.exclude.clone(),
        unreadable: salvage.bad.clone(),
        omitted: omitted.as_slice().to_vec(),
        source_identity,
    };

    let chained = parent.as_ref().is_some_and(|p| p.differential);
    let (parts, index) = w.finish(&mut meta, chained)?;

    let hash_file = if opts.write_hash_file {
        let p = hashfile::sidecar_path(out);
        match HashFile::from_index(&meta, &index).write(&p) {
            Ok(()) => Some(p),
            Err(e) => {
                // The image is good without it.
                let _ = std::fs::remove_file(&p);
                report
                    .warnings
                    .push(format!("the hash sidecar could not be written: {e}"));
                None
            }
        }
    } else {
        // One of an earlier image of this name would no longer fit.
        let _ = std::fs::remove_file(hashfile::sidecar_path(out));
        None
    };

    let log = crate::salvage::log_path(out);
    let bad_sector_log = if salvage.bad.is_empty() {
        // One from an earlier image of this name would mislead.
        let _ = std::fs::remove_file(&log);
        None
    } else {
        report.warnings.push(format!(
            "{} bytes in {} place(s) could not be read and are zeros in the image; \
             they are listed in {}. The disk should be replaced.",
            salvage.bad_bytes(),
            salvage.bad.len(),
            log.display()
        ));
        crate::salvage::write_log(&log, source_id, salvage.sector, &salvage.bad)?;
        Some(log)
    };
    if salvage.recovered > 0 {
        report.warnings.push(format!(
            "{} read(s) failed at first and worked when repeated; the disk may be failing",
            salvage.recovered
        ));
    }

    progress(&prog);

    report.image_id = image_id;
    report.parts = parts;
    report.hash_file = hash_file;
    report.stored_bytes = prog.bytes_stored;
    report.bad_sector_log = bad_sector_log;
    Ok(report)
}

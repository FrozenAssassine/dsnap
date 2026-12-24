//! Reading from and writing to the thing being imaged: a raw volume, a
//! whole disk, or a plain file holding a disk image.
//!
//! Everything above this layer only sees [`Source`] and [`Target`], which
//! is what lets the whole engine be tested against ordinary files instead
//! of real hardware.

use crate::error::{Error, IoPathExt, Result};
use crate::platform;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// A readable block device or image file.
pub struct Source {
    file: File,
    path: PathBuf,
    size: u64,
    sector_size: u32,
    is_device: bool,
    /// Whether the file system driver agreed to stop clipping I/O at the
    /// end of its own extent. False means the tail of the partition
    /// cannot be reached on this device.
    extended_io: bool,
    /// Treat any short read as an error, whatever kind of handle this is.
    full_reads: bool,
    /// Scratch buffer for sector-aligned reads.
    bounce: Vec<u8>,
    /// Keeps a volume locked for as long as this source lives.
    #[allow(dead_code)]
    hold: Option<Box<dyn std::any::Any>>,
}

impl Source {
    /// Open `id` for reading. On Windows a drive letter such as `C:` is
    /// translated to its raw device path automatically.
    pub fn open(id: &str) -> Result<Self> {
        let path = resolve_source_path(id);
        Self::open_path(&path)
    }

    pub fn open_path(path: &Path) -> Result<Self> {
        let file = open_raw_read(path)?;
        Self::from_file(file, path)
    }

    /// Open a volume locked and dismounted, and read it through the handle
    /// that holds the lock: a second handle opened after the lock would be
    /// refused. Dropping the source unlocks.
    #[cfg(windows)]
    pub fn open_locked(path: &Path) -> Result<Self> {
        Self::from_locked(platform::lock_device(path)?, path)
    }

    /// Read a volume that is already locked, through the lock. `path` only
    /// names it in messages and tells that it is a device.
    #[cfg(windows)]
    pub(crate) fn from_locked(locked: platform::LockedVolume, path: &Path) -> Result<Self> {
        let file = locked.file().try_clone().map_err(|e| Error::Io {
            path: path.to_path_buf(),
            source: e,
        })?;
        let mut source = Self::from_file(file, path)?;
        // Asked again on the dismounted volume the answer would be "no".
        source.extended_io = locked.extended_io();
        source.hold = Some(Box::new(locked));
        Ok(source)
    }

    fn from_file(file: File, path: &Path) -> Result<Self> {
        // Before the first read: without this the file system driver
        // returns zero bytes past its own extent, and read_full would
        // quietly store zeros where the backup boot sector belongs.
        let extended_io = platform::allow_extended_dasd_io(&file, path);
        let size = platform::device_size(&file, path)?;
        let sector_size = platform::sector_size(&file, path);
        let is_device = platform::is_device_path(path);
        if size == 0 {
            return Err(Error::other(format!("{} is empty", path.display())));
        }
        Ok(Source {
            file,
            path: path.to_path_buf(),
            size,
            sector_size: sector_size.max(1),
            is_device,
            extended_io,
            full_reads: false,
            bounce: Vec::new(),
            hold: None,
        })
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn sector_size(&self) -> u32 {
        self.sector_size
    }

    pub fn is_device(&self) -> bool {
        self.is_device
    }

    /// False when the driver refused to stop clipping this handle, so the
    /// tail of the partition reads as zeros instead of its real contents.
    pub fn extended_io(&self) -> bool {
        self.extended_io
    }

    /// Fail rather than zero-fill when a read inside [`Source::size`] comes
    /// up short.
    pub(crate) fn require_full_reads(&mut self) {
        self.full_reads = true;
    }

    /// The underlying handle, needed on Windows to ask the file system
    /// driver for the cluster bitmap.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn file(&self) -> &File {
        &self.file
    }

    /// Read `buf.len()` bytes at `offset`, zero-filling anything past the end.
    ///
    /// Raw device handles on Windows only accept reads whose offset and
    /// length are sector multiples, so an unaligned request is widened to
    /// sector bounds and copied out of a bounce buffer.
    pub fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()> {
        if offset >= self.size {
            buf.fill(0);
            return Ok(());
        }
        let want = (buf.len() as u64).min(self.size - offset) as usize;
        let (head, tail) = buf.split_at_mut(want);
        tail.fill(0);

        let strict = self.full_reads || (self.is_device && self.extended_io);
        let ss = self.sector_size as u64;
        let aligned_start = offset / ss * ss;
        let lead = (offset - aligned_start) as usize;
        let aligned_len = {
            let end = offset + want as u64;
            let aligned_end = end.div_ceil(ss) * ss;
            // Never read past the device; its size is a sector multiple.
            (aligned_end.min(self.size.div_ceil(ss) * ss) - aligned_start) as usize
        };

        if lead == 0 && aligned_len == want {
            self.file.seek(SeekFrom::Start(offset))?;
            read_full(&mut self.file, head, &self.path, strict)?;
            return Ok(());
        }

        self.bounce.resize(aligned_len, 0);
        self.file.seek(SeekFrom::Start(aligned_start))?;
        read_full(&mut self.file, &mut self.bounce, &self.path, strict)?;
        head.copy_from_slice(&self.bounce[lead..lead + want]);
        Ok(())
    }
}

/// A writable restore destination.
pub struct Target {
    file: File,
    path: PathBuf,
    size: u64,
    sector_size: u32,
    is_device: bool,
    locked: bool,
    tail_not_written: u64,
    extended_io: bool,
    /// Locked handles to the volumes living on a whole-disk target. They
    /// are held for the life of the restore and released in `finish`.
    volume_locks: Vec<File>,
    /// What taking those locks had to say.
    lock_notes: Vec<String>,
    is_whole_disk: bool,
}

impl Target {
    /// Open a restore destination.
    ///
    /// Writing to a real device is deliberately awkward: `allow_device`
    /// must be set by the caller, which in turn only happens when the user
    /// has confirmed it explicitly.
    pub fn open(id: &str, allow_device: bool, expected_size: u64) -> Result<Self> {
        Self::open_sized(id, allow_device, expected_size, false)
    }

    /// Like [`Target::open`], but a file that already holds something keeps
    /// its size, as a disk would. Only an empty or new file gets
    /// `default_size`.
    pub fn open_keeping_size(id: &str, allow_device: bool, default_size: u64) -> Result<Self> {
        Self::open_sized(id, allow_device, default_size, true)
    }

    fn open_sized(id: &str, allow_device: bool, expected_size: u64, keep: bool) -> Result<Self> {
        let path = resolve_source_path(id);
        let is_device = platform::is_device_path(&path);

        check_write_target(&path)?;

        // A device that is not there must not become a file of its name.
        if !is_device && path.starts_with("/dev") && !path.exists() {
            let shm = path.starts_with("/dev/shm");
            if !shm {
                return Err(Error::other(format!(
                    "there is no device {}",
                    path.display()
                )));
            }
        }
        if is_device && platform::is_system_target(&path) {
            return Err(Error::other(format!(
                "{} holds the Windows that is running now, which cannot be replaced from \
                 within. Start the computer from the rescue medium to restore it",
                path.display()
            )));
        }

        if is_device && !allow_device {
            return Err(Error::other(format!(
                "{} is a real device. Restoring to it overwrites everything on it. \
                 Pass --yes-overwrite-device to confirm, or give a file path instead.",
                path.display()
            )));
        }

        let file = if is_device {
            open_device_for_write(&path)?
        } else {
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                // Deliberately not truncating: an existing file is reused
                // and then resized, which is what --skip-free relies on.
                .truncate(false)
                .open(&path)
                .path_ctx(&path)?
        };

        let mut size = platform::device_size(&file, &path)?;
        let sector_size = platform::sector_size(&file, &path).max(1);

        if !is_device && !(keep && size > 0) {
            // A plain file is grown to hold the image.
            file.set_len(expected_size).path_ctx(&path)?;
            size = expected_size;
        }

        let mut t = Target {
            file,
            path,
            size,
            sector_size,
            is_device,
            locked: false,
            tail_not_written: 0,
            extended_io: true,
            volume_locks: Vec::new(),
            lock_notes: Vec::new(),
            is_whole_disk: false,
        };

        if is_device {
            t.is_whole_disk = platform::is_physical_drive(&t.path);
            if t.is_whole_disk {
                // A disk handle is not a volume handle: FSCTL_LOCK_VOLUME
                // fails on it. What has to let go are the file systems
                // mounted on the disk's partitions, so lock those instead.
                if let Some(n) = platform::disk_number_of_path(&t.path) {
                    (t.volume_locks, t.lock_notes) = platform::lock_volumes_on_disk(n)?;
                }
            } else {
                if platform::is_mounted(&t.path) {
                    // Windows dismounts as part of locking; on Unix a mounted
                    // target would be corrupted by writing underneath it.
                    #[cfg(unix)]
                    return Err(Error::other(format!(
                        "{} is mounted. Unmount it before restoring to it.",
                        t.path.display()
                    )));
                }
                platform::lock_volume_for_write(&t.file, &t.path)?;
                t.locked = true;
                // After locking, so the driver honours it for this handle:
                // the tail past the file system's extent holds NTFS's backup
                // boot sector and is otherwise refused.
                t.extended_io = platform::allow_extended_dasd_io(&t.file, &t.path);
            }
        }
        Ok(t)
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn is_device(&self) -> bool {
        self.is_device
    }

    pub fn sector_size(&self) -> u32 {
        self.sector_size
    }

    /// Read what the target holds now. `offset` and the length must be sector
    /// multiples on a device, and lie inside the target.
    pub fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.file
            .seek(SeekFrom::Start(offset))
            .path_ctx(&self.path)?;
        self.file.read_exact(buf).path_ctx(&self.path)
    }

    pub fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<()> {
        if offset + buf.len() as u64 > self.size {
            return Err(Error::TargetTooSmall {
                needed: offset + buf.len() as u64,
                available: self.size,
            });
        }
        let ss = self.sector_size as u64;
        if self.is_device && (offset % ss != 0 || buf.len() as u64 % ss != 0) {
            return Err(Error::other(
                "internal error: unaligned write to a raw device",
            ));
        }
        self.file
            .seek(SeekFrom::Start(offset))
            .path_ctx(&self.path)?;
        // write_all reports only "failed to write whole buffer", which says
        // nothing about where. On a raw device the where is the whole
        // diagnosis, so write the loop out and name the offset.
        let mut done = 0usize;
        while done < buf.len() {
            match self.file.write(&buf[done..]) {
                Ok(0)
                    if self.is_device
                        && offset + done as u64 + (buf.len() - done) as u64 == self.size =>
                {
                    // Windows accepts writes through a locked volume handle
                    // only inside the mounted file system's own extent,
                    // which ends at total_clusters * cluster_size. The few
                    // bytes of partition beyond it — where NTFS keeps its
                    // backup boot sector — are refused. Reading them works,
                    // so this only ever shows up on restore. It is a
                    // property of Windows, not a failed restore, so record
                    // it and let the caller say so.
                    self.tail_not_written = (buf.len() - done) as u64;
                    return Ok(());
                }
                Ok(0) => {
                    return Err(Error::other(format!(
                        "{} refused a write of {} bytes at offset {} \
                         ({} of {} bytes of this block were accepted); \
                         the device is {} bytes, sector size {}",
                        self.path.display(),
                        buf.len() - done,
                        offset + done as u64,
                        done,
                        buf.len(),
                        self.size,
                        self.sector_size
                    )));
                }
                Ok(n) => done += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err::<(), _>(e).path_ctx(&self.path),
            }
        }
        Ok(())
    }

    /// Bring what was written so far onto the disk. Best effort on a device:
    /// [`Target::finish`] is what decides.
    pub fn sync(&mut self) -> Result<()> {
        match self.file.sync_all() {
            Err(e) if !self.is_device => Err(e).path_ctx(&self.path),
            _ => Ok(()),
        }
    }

    /// Get what would rewrite the data on its way out of a whole-disk
    /// target's way, and say what was done. Call it once every check has
    /// passed, right before the first write: it changes the disk.
    pub fn clear_the_way(&mut self) -> Result<Option<String>> {
        if !self.is_whole_disk {
            return Ok(None);
        }
        let Some(n) = platform::disk_number_of_path(&self.path) else {
            return Ok(None);
        };
        let gone = platform::remove_bitlocker_volumes(&self.file, n, &mut self.volume_locks)?;
        Ok((!gone.is_empty()).then(|| {
            format!(
                "the BitLocker volumes on the disk ({}) were removed before anything was \
                 written, so that Windows could not encrypt or refuse what goes there",
                gone.join(", ")
            )
        }))
    }

    /// Volumes on the target disk that were slow to let themselves be locked.
    pub fn lock_notes(&self) -> &[String] {
        &self.lock_notes
    }

    /// Bytes at the very end of the device that the system refused.
    pub fn tail_not_written(&self) -> u64 {
        self.tail_not_written
    }

    /// Whether this target is a whole disk rather than one volume.
    pub fn is_whole_disk(&self) -> bool {
        self.is_whole_disk
    }

    /// Flush and release. The flag is false only when a whole-disk target was
    /// written but Windows would not re-read its partition table, in which
    /// case the new layout stays invisible until a rescan or a replug. The
    /// text says what flushing had to work around.
    pub fn finish(mut self) -> Result<(bool, Option<String>)> {
        let mut note = None;
        self.file.flush().path_ctx(&self.path)?;
        if let Err(e) = self.file.sync_all() {
            // ERROR_NOT_READY: a dismounted volume may refuse the flush once
            // its boot sector has been replaced. The data is on its way to the
            // disk then, so flush that instead.
            let not_ready = cfg!(windows) && e.raw_os_error() == Some(21);
            if !(not_ready && self.is_device && !self.is_whole_disk) {
                return Err(Error::other(format!(
                    "{} could not be flushed after writing: {e}",
                    self.path.display()
                )));
            }
            platform::flush_disks_of(&self.path).map_err(|also| {
                Error::other(format!(
                    "{} could not be flushed after writing ({e}), nor could the disk \
                     under it ({also})",
                    self.path.display()
                ))
            })?;
            note = Some(format!(
                "{} would not be flushed ({e}); the disk under it was flushed instead",
                self.path.display()
            ));
        }
        let mut rescanned = true;
        if self.is_whole_disk {
            // A restored partition table stays invisible until the disk is
            // re-read. Do that while the volumes are still locked, so the
            // old file systems cannot be remounted from stale extents.
            rescanned = platform::update_disk_properties(&self.file);
            self.volume_locks.clear();
        }
        if self.locked {
            platform::unlock_volume(&self.file);
            self.locked = false;
        }
        Ok((rescanned, note))
    }
}

impl Drop for Target {
    fn drop(&mut self) {
        if self.locked {
            platform::unlock_volume(&self.file);
        }
    }
}

/// Map a user-supplied drive id or path to the path to open.
pub fn resolve_source_path(id: &str) -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(platform::raw_path_for(id))
    }
    #[cfg(not(windows))]
    {
        PathBuf::from(id)
    }
}

/// Open a block device for writing.
///
/// On Linux `O_EXCL` on a block device means "fail if it or any of its
/// partitions is mounted", which the kernel knows and a string comparison
/// against `/proc/mounts` does not.
#[cfg(unix)]
fn open_device_for_write(path: &Path) -> Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_EXCL)
        .open(path)
        .map_err(|e| {
            if e.raw_os_error() == Some(libc::EBUSY) {
                Error::other(format!(
                    "{} is in use -- it or one of its partitions is mounted. \
                     Unmount it before restoring to it.",
                    path.display()
                ))
            } else {
                Error::Io {
                    path: path.to_path_buf(),
                    source: e,
                }
            }
        })
}

#[cfg(not(unix))]
fn open_device_for_write(path: &Path) -> Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .path_ctx(path)
}

fn open_raw_read(path: &Path) -> Result<File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        OpenOptions::new()
            .read(true)
            .share_mode(platform::FILE_SHARE_READ_WRITE)
            .custom_flags(platform::FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
            .path_ctx(path)
    }
    #[cfg(not(windows))]
    {
        File::open(path).path_ctx(path)
    }
}

fn read_full(f: &mut File, buf: &mut [u8], path: &Path, strict: bool) -> Result<()> {
    let mut done = 0;
    while done < buf.len() {
        match f.read(&mut buf[done..]) {
            Ok(0) if strict => {
                return Err(Error::other(format!(
                    "{} returned no data for the last {} of {} bytes of a read; \
                     the file system driver is clipping this handle at the end \
                     of its own extent, so the tail of the partition — where \
                     NTFS keeps its backup boot sector — cannot be read. The \
                     image would hold zeros there instead of the real sector.",
                    path.display(),
                    buf.len() - done,
                    buf.len()
                )));
            }
            Ok(0) => {
                // Short read at the very end of a plain file: treat as zeros.
                buf[done..].fill(0);
                return Ok(());
            }
            Ok(n) => done += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => {
                return Err(Error::Io {
                    path: path.to_path_buf(),
                    source: e,
                })
            }
        }
    }
    Ok(())
}

/// Environment variable for test machines: with it set, nothing is written to
/// a device unless it is a virtual disk (a VHDX, a loop device).
pub const VIRTUAL_ONLY: &str = "DSNAP_VIRTUAL_ONLY";

/// Refuse a write target that [`VIRTUAL_ONLY`] rules out. Called before the
/// target is opened or anything on it is locked.
pub(crate) fn check_write_target(path: &Path) -> Result<()> {
    refuse_real_disks(path, virtual_only())
}

/// Whether [`VIRTUAL_ONLY`] is in force.
pub(crate) fn virtual_only() -> bool {
    std::env::var_os(VIRTUAL_ONLY).is_some_and(|v| !v.is_empty() && v != "0")
}

fn refuse_real_disks(path: &Path, on: bool) -> Result<()> {
    if !on {
        return Ok(());
    }
    // Windows takes forward slashes too, so `//./X:` is the same device.
    #[cfg(windows)]
    let path = std::path::PathBuf::from(path.to_string_lossy().replace('/', r"\"));
    #[cfg(windows)]
    let path = path.as_path();
    if !platform::is_device_path(path) || platform::writes_only_to_virtual_disks(path) {
        return Ok(());
    }
    Err(Error::other(format!(
        "{} is not a virtual disk, and {VIRTUAL_ONLY} is set: nothing is written to it",
        path.display()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_file(bytes: &[u8]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("disk.img");
        let mut f = File::create(&p).unwrap();
        f.write_all(bytes).unwrap();
        (dir, p)
    }

    #[test]
    fn real_disks_are_refused_only_when_asked_for() {
        #[cfg(windows)]
        let devices = [r"\\.\PhysicalDrive999", "//./PhysicalDrive999"];
        #[cfg(unix)]
        // Devices that are certainly there and certainly not loop devices.
        let devices = ["/dev/null", "/dev/zero"];
        for d in devices {
            let err = refuse_real_disks(Path::new(d), true).unwrap_err();
            assert!(err.to_string().contains("not a virtual disk"), "{err}");
            refuse_real_disks(Path::new(d), false).unwrap();
        }
        // A file is not a disk, switch or no switch.
        refuse_real_disks(Path::new("image.dsna"), true).unwrap();
    }

    #[test]
    fn reads_and_zero_fills_past_the_end() {
        let data: Vec<u8> = (0..1000u32).map(|i| i as u8).collect();
        let (_d, p) = make_file(&data);
        let mut s = Source::open_path(&p).unwrap();
        assert_eq!(s.size(), 1000);

        let mut buf = [0u8; 100];
        s.read_at(50, &mut buf).unwrap();
        assert_eq!(&buf[..], &data[50..150]);

        // Straddling the end: the tail must be zeros, not stale bytes.
        let mut buf = [0xAAu8; 100];
        s.read_at(950, &mut buf).unwrap();
        assert_eq!(&buf[..50], &data[950..1000]);
        assert!(buf[50..].iter().all(|&b| b == 0));

        // Entirely past the end.
        let mut buf = [0xAAu8; 10];
        s.read_at(5000, &mut buf).unwrap();
        assert!(buf.iter().all(|&b| b == 0));
    }

    #[test]
    fn target_refuses_to_overflow() {
        let (_d, p) = make_file(&[0u8; 10]);
        let mut t = Target::open(p.to_str().unwrap(), false, 100).unwrap();
        assert_eq!(t.size(), 100);
        assert!(t.write_at(90, &[1u8; 20]).is_err());
        t.write_at(90, &[1u8; 10]).unwrap();
        t.finish().unwrap();
    }
}

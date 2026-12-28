//! Windows raw-volume support.
//!
//! The Win32 entry points are declared here by hand rather than pulled in
//! from a binding crate: only a handful are needed, and this keeps the
//! dependency tree small and the build free of feature-flag guesswork.

// Win32 names are kept in their platform spelling so they can be
// checked against the SDK headers at a glance.
#![allow(non_snake_case, non_camel_case_types, clippy::upper_case_acronyms)]

use crate::error::{Error, IoPathExt, Result};
use crate::livedisk::in_rounds;
use std::fs::File;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;

type HANDLE = *mut core::ffi::c_void;
type BOOL = i32;
type DWORD = u32;

const ERROR_MORE_DATA: DWORD = 234;

// Control codes, built with the CTL_CODE macro from winioctl.h.
const IOCTL_DISK_GET_LENGTH_INFO: DWORD = 0x0007_405C;
const IOCTL_DISK_GET_DRIVE_GEOMETRY: DWORD = 0x0007_0000;
const FSCTL_LOCK_VOLUME: DWORD = 0x0009_0018;
const FSCTL_UNLOCK_VOLUME: DWORD = 0x0009_001C;
const FSCTL_DISMOUNT_VOLUME: DWORD = 0x0009_0020;
const FSCTL_GET_VOLUME_BITMAP: DWORD = 0x0009_006F;
// CTL_CODE(FILE_DEVICE_FILE_SYSTEM 9, 32, METHOD_NEITHER 3, FILE_ANY_ACCESS 0)
const FSCTL_ALLOW_EXTENDED_DASD_IO: DWORD = 0x0009_0083;
// CTL_CODE(IOCTL_VOLUME_BASE 0x56, 0, METHOD_BUFFERED, FILE_ANY_ACCESS)
const IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS: DWORD = 0x0056_0000;
// CTL_CODE(IOCTL_DISK_BASE 7, 80, METHOD_BUFFERED, FILE_ANY_ACCESS)
const IOCTL_DISK_UPDATE_PROPERTIES: DWORD = 0x0007_0140;

pub const FILE_FLAG_BACKUP_SEMANTICS: DWORD = 0x0200_0000;
pub const FILE_SHARE_READ_WRITE: DWORD = 0x0000_0003;

extern "system" {
    fn DeviceIoControl(
        hDevice: HANDLE,
        dwIoControlCode: DWORD,
        lpInBuffer: *const core::ffi::c_void,
        nInBufferSize: DWORD,
        lpOutBuffer: *mut core::ffi::c_void,
        nOutBufferSize: DWORD,
        lpBytesReturned: *mut DWORD,
        lpOverlapped: *mut core::ffi::c_void,
    ) -> BOOL;
    fn GetLogicalDrives() -> DWORD;
    fn GetCurrentProcess() -> HANDLE;
    fn OpenProcessToken(
        ProcessHandle: HANDLE,
        DesiredAccess: DWORD,
        TokenHandle: *mut HANDLE,
    ) -> BOOL;
    fn GetTokenInformation(
        TokenHandle: HANDLE,
        TokenInformationClass: DWORD,
        TokenInformation: *mut core::ffi::c_void,
        TokenInformationLength: DWORD,
        ReturnLength: *mut DWORD,
    ) -> BOOL;
    fn CloseHandle(hObject: HANDLE) -> BOOL;
    fn GetDriveTypeW(lpRootPathName: *const u16) -> DWORD;
    fn GetVolumeInformationW(
        lpRootPathName: *const u16,
        lpVolumeNameBuffer: *mut u16,
        nVolumeNameSize: DWORD,
        lpVolumeSerialNumber: *mut DWORD,
        lpMaximumComponentLength: *mut DWORD,
        lpFileSystemFlags: *mut DWORD,
        lpFileSystemNameBuffer: *mut u16,
        nFileSystemNameSize: DWORD,
    ) -> BOOL;
    fn GetDiskFreeSpaceExW(
        lpDirectoryName: *const u16,
        lpFreeBytesAvailableToCaller: *mut u64,
        lpTotalNumberOfBytes: *mut u64,
        lpTotalNumberOfFreeBytes: *mut u64,
    ) -> BOOL;
    fn GetDiskFreeSpaceW(
        lpRootPathName: *const u16,
        lpSectorsPerCluster: *mut DWORD,
        lpBytesPerSector: *mut DWORD,
        lpNumberOfFreeClusters: *mut DWORD,
        lpTotalNumberOfClusters: *mut DWORD,
    ) -> BOOL;
    fn GetWindowsDirectoryW(lpBuffer: *mut u16, uSize: DWORD) -> DWORD;
    fn FindFirstVolumeW(lpszVolumeName: *mut u16, cchBufferLength: DWORD) -> HANDLE;
    fn FindNextVolumeW(
        hFindVolume: HANDLE,
        lpszVolumeName: *mut u16,
        cchBufferLength: DWORD,
    ) -> BOOL;
    fn FindVolumeClose(hFindVolume: HANDLE) -> BOOL;
    fn GetVolumePathNameW(name: *const u16, out: *mut u16, len: DWORD) -> i32;
    fn SetThreadExecutionState(flags: DWORD) -> DWORD;
    fn GetVolumePathNamesForVolumeNameW(
        lpszVolumeName: *const u16,
        lpszVolumePathNames: *mut u16,
        cchBufferLength: DWORD,
        lpcchReturnLength: *mut DWORD,
    ) -> BOOL;
    fn GetVolumeNameForVolumeMountPointW(
        lpszVolumeMountPoint: *const u16,
        lpszVolumeName: *mut u16,
        cchBufferLength: DWORD,
    ) -> BOOL;
}

fn wide(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

fn ioctl(
    f: &File,
    code: DWORD,
    input: Option<&[u8]>,
    out: &mut [u8],
) -> std::result::Result<(DWORD, DWORD), DWORD> {
    let mut returned: DWORD = 0;
    let (in_ptr, in_len) = match input {
        Some(b) => (b.as_ptr() as *const core::ffi::c_void, b.len() as DWORD),
        None => (std::ptr::null(), 0),
    };
    // SAFETY: the handle comes from an open File; both buffers are valid for
    // the lengths passed, and the call is synchronous (no OVERLAPPED).
    let ok = unsafe {
        DeviceIoControl(
            f.as_raw_handle() as HANDLE,
            code,
            in_ptr,
            in_len,
            out.as_mut_ptr() as *mut core::ffi::c_void,
            out.len() as DWORD,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0) as DWORD;
    if ok != 0 {
        Ok((returned, 0))
    } else {
        Err(err)
    }
}

/// Raw device paths on Windows all go through the `\\.\` namespace.
pub fn is_device_path(path: &Path) -> bool {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        // The long form of an ordinary path is no device: `\\?\C:\x`,
        // `\\?\UNC\server\share\x`.
        let b = rest.as_bytes();
        let on_a_drive = b.len() > 3 && b[1] == b':' && b[2] == b'\\';
        return !on_a_drive && !rest.to_ascii_uppercase().starts_with(r"UNC\");
    }
    s.starts_with(r"\\.\")
}

/// Is `path` on a drive letter that stands for a network share?
pub fn is_mapped_drive(path: &str) -> bool {
    let b = path.as_bytes();
    if b.len() < 2 || b[1] != b':' {
        return false;
    }
    let root = wide(&format!("{}\\", &path[..2]));
    // SAFETY: root is NUL-terminated. 4 = DRIVE_REMOTE.
    unsafe { GetDriveTypeW(root.as_ptr()) == 4 }
}

/// Turn a user-facing drive id into the path to open for raw access.
///
/// `C:` becomes `\\.\C:`, `HD1`/`PhysicalDrive1` becomes
/// `\\.\PhysicalDrive1`. Anything else is passed through.
pub fn raw_path_for(id: &str) -> String {
    let slashes = id.trim().replace('/', r"\");
    // `//./` reaches a device as well as `\\.\` does, and must not pass for
    // the name of a file.
    let id = match slashes.starts_with(r"\\.\") || slashes.starts_with(r"\\?\") {
        true => slashes.as_str(),
        false => id,
    };
    let t = id.trim().trim_end_matches('\\');
    if t.len() == 2 && t.ends_with(':') && t.as_bytes()[0].is_ascii_alphabetic() {
        return format!(r"\\.\{}", t.to_uppercase());
    }
    if let Some(n) = t.strip_prefix("HD").or_else(|| t.strip_prefix("hd")) {
        if let Ok(n) = n.parse::<u32>() {
            // HD1 is the first disk, matching the original tool's numbering.
            // There is no HD0, and it must not quietly mean another disk.
            return match n.checked_sub(1) {
                Some(n) => format!(r"\\.\PhysicalDrive{n}"),
                None => r"\\.\HD0".to_string(),
            };
        }
    }
    if t.to_ascii_lowercase().starts_with("physicaldrive") {
        return format!(r"\\.\{t}");
    }
    t.to_string()
}

/// Whether `path` names a whole disk rather than one volume on it.
pub fn is_physical_drive(path: &Path) -> bool {
    path.to_string_lossy()
        .to_ascii_lowercase()
        .contains(r"\\.\physicaldrive")
}

/// Where a volume lives: which disks, and where on them.
///
/// A volume can span several disks (spanned and striped sets), in which
/// case every extent is returned. Empty when the volume cannot be asked.
pub fn volume_disk_extents(letter: &str) -> Vec<super::DiskExtent> {
    let Ok(f) = open_volume_for_query(letter) else {
        return Vec::new();
    };
    // VOLUME_DISK_EXTENTS: u32 count, u32 pad, then DISK_EXTENT
    // { u32 DiskNumber, u32 pad, i64 StartingOffset, i64 ExtentLength }.
    const ROOM: usize = 64;
    let mut out = [0u8; 8 + 24 * ROOM];
    // ERROR_MORE_DATA still fills what fits, which is enough to see that
    // the volume is spread out.
    match ioctl(&f, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, None, &mut out) {
        Ok(_) | Err(ERROR_MORE_DATA) => {}
        Err(_) => return Vec::new(),
    }
    let count = u32::from_le_bytes(out[0..4].try_into().unwrap()) as usize;
    (0..count.min(ROOM))
        .map(|i| {
            let at = 8 + i * 24;
            let word = |from: usize| u64::from_le_bytes(out[from..from + 8].try_into().unwrap());
            super::DiskExtent {
                disk: u32::from_le_bytes(out[at..at + 4].try_into().unwrap()),
                start: word(at + 8),
                len: word(at + 16),
            }
        })
        .collect()
}

const IOCTL_DISK_DELETE_DRIVE_LAYOUT: DWORD = 0x0007_C100;

/// Get the BitLocker volumes on disk `n` out of the way of a whole-disk write,
/// and name them. Does nothing when there are none.
///
/// A write through the disk handle that lands inside a volume goes through
/// that volume's BitLocker filter: a locked volume refuses it, and an unlocked
/// one encrypts what was meant to arrive as it is. Locking and dismounting the
/// volume does not change that. Only removing the volume does, so the
/// partition table is deleted here, ahead of being overwritten anyway.
///
/// `locks` holds the volume locks taken for the write; they are released once
/// the table is gone, or the volumes would stay.
pub fn remove_bitlocker_volumes(disk: &File, n: u32, locks: &mut Vec<File>) -> Result<Vec<String>> {
    let path = std::path::PathBuf::from(format!(r"\\.\PhysicalDrive{n}"));
    let mut reader = crate::source::Source::open_path(&path)?;
    let mut found = Vec::new();
    for v in volumes_on_disk_number(n) {
        for e in volume_disk_extents(&v.guid_path) {
            if e.disk != n {
                continue;
            }
            let mut boot = [0u8; 512];
            crate::fsmap::ReadAt::read_at(&mut reader, e.start, &mut boot)?;
            if !crate::fsmap::container::is_bitlocker(&boot) {
                continue;
            }
            if e.start == 0 {
                return Err(Error::other(format!(
                    "{} is BitLocker and covers the whole disk, which has no partition \
                     table; nothing was written. Restore onto the volume, or clear the \
                     disk first",
                    v.name
                )));
            }
            found.push(v.name.clone());
        }
    }
    if found.is_empty() {
        return Ok(found);
    }
    let names = found.join(", ");
    let mut out = [0u8; 0];
    ioctl(disk, IOCTL_DISK_DELETE_DRIVE_LAYOUT, None, &mut out).map_err(|e| {
        Error::other(format!(
            "the disk holds BitLocker volumes ({names}) and its partition table could \
             not be deleted to get them out of the way (Windows error {e}); nothing \
             was written"
        ))
    })?;
    update_disk_properties(disk);
    locks.clear();
    for _ in 0..LOCK_ATTEMPTS {
        if volumes_on_disk_number(n).is_empty() {
            return Ok(found);
        }
        lock_pause();
    }
    Err(Error::other(format!(
        "the partition table was deleted to get the BitLocker volumes ({names}) out of \
         the way, but Windows still shows volumes on the disk. Nothing else was \
         written, but the disk looks empty now; clear the disk in Disk Management and restore again"
    )))
}

/// Flush the disks a volume lies on, through disk handles.
pub fn flush_disks_of(volume: &Path) -> Result<()> {
    let disks = volume_disk_numbers(&volume_name(&volume.to_string_lossy()));
    if disks.is_empty() {
        return Err(Error::other("the disk under it is not known"));
    }
    for n in disks {
        let path = std::path::PathBuf::from(format!(r"\\.\PhysicalDrive{n}"));
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .and_then(|f| f.sync_all())
            .path_ctx(&path)?;
    }
    Ok(())
}

/// The disks a volume has a part on.
pub fn volume_disk_numbers(letter: &str) -> Vec<u32> {
    volume_disk_extents(letter).iter().map(|e| e.disk).collect()
}

fn open_volume_for_query(letter: &str) -> std::io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    // No access rights at all: enough for a query ioctl, and it does not
    // need Administrator the way a read handle does.
    std::fs::OpenOptions::new()
        .access_mode(0)
        .share_mode(FILE_SHARE_READ_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(query_path(letter))
}

/// The `\\.\` path for a volume given as a drive letter (`P:`) or as a
/// volume GUID path (`\\?\Volume{...}\`).
pub(crate) fn query_path(name: &str) -> String {
    let n = name.trim_end_matches('\\');
    match n.strip_prefix(r"\\?\") {
        Some(rest) => format!(r"\\.\{rest}"),
        None => format!(r"\\.\{n}"),
    }
}

/// The disk number in a `\\.\PhysicalDriveN` path.
pub fn disk_number_of_path(path: &Path) -> Option<u32> {
    let s = path.to_string_lossy().to_ascii_lowercase();
    let at = s.find("physicaldrive")? + "physicaldrive".len();
    s[at..].parse::<u32>().ok()
}

const IOCTL_STORAGE_QUERY_PROPERTY: DWORD = 0x002D_1400;

/// What Windows reports as the bus of a disk that is a file (VHD, VHDX).
const BUS_FILE_BACKED_VIRTUAL: u32 = 15;

/// The bus type of disk `n`. Asked without any access rights.
pub fn disk_bus_type(n: u32) -> Option<u32> {
    use std::os::windows::fs::OpenOptionsExt;
    let disk = std::fs::OpenOptions::new()
        .access_mode(0)
        .share_mode(FILE_SHARE_READ_WRITE)
        .open(format!(r"\\.\PhysicalDrive{n}"))
        .ok()?;
    // STORAGE_PROPERTY_QUERY { StorageDeviceProperty, PropertyStandardQuery }
    let query = [0u8; 12];
    let mut out = [0u8; 1024];
    let (returned, _) = ioctl(&disk, IOCTL_STORAGE_QUERY_PROPERTY, Some(&query), &mut out).ok()?;
    // STORAGE_DEVICE_DESCRIPTOR.BusType follows seven DWORD-sized fields.
    (returned >= 32).then(|| u32::from_le_bytes(out[28..32].try_into().unwrap()))
}

/// Whether writing to the device `path` can only reach virtual disks: the
/// disk itself, or every disk the volume has a part on. Anything that cannot
/// be asked counts as real.
pub fn writes_only_to_virtual_disks(path: &Path) -> bool {
    let disks = match disk_number_of_path(path) {
        Some(n) => vec![n],
        None => volume_disk_numbers(&volume_name(&path.to_string_lossy())),
    };
    let buses: Vec<Option<u32>> = disks.into_iter().map(disk_bus_type).collect();
    all_virtual(&buses)
}

fn all_virtual(buses: &[Option<u32>]) -> bool {
    !buses.is_empty() && buses.iter().all(|b| *b == Some(BUS_FILE_BACKED_VIRTUAL))
}

/// Lock and dismount every volume that lives on disk `n`.
///
/// Writing a whole-disk image means writing underneath those file systems,
/// so each one has to let go first. `FSCTL_LOCK_VOLUME` is a volume
/// operation and fails on a disk handle, which is why this cannot simply
/// be done on the target handle itself. The returned handles must be held
/// for as long as the write lasts; dropping one lets Windows remount.
///
/// Volumes without a drive letter (recovery partitions, the EFI system
/// partition when Windows mounted it) are included: they are file systems
/// under the write just the same.
///
/// The second list says which volumes could not be locked at the first go.
pub fn lock_volumes_on_disk(n: u32) -> Result<(Vec<File>, Vec<String>)> {
    use std::os::windows::fs::OpenOptionsExt;
    let mut opened = Vec::new();
    for v in volumes_on_disk_number(n) {
        let path = query_path(&v.guid_path);
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(FILE_SHARE_READ_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(&path)
            .map_err(|e| {
                Error::other(format!(
                    "{} lives on this disk but could not be opened ({e}); \
                     close anything using it, or take the disk offline first",
                    v.name
                ))
            })?;
        opened.push((v.name, f));
    }

    let mut failed_dismount = None;
    let (locked, refused) = in_rounds(
        opened,
        LOCK_ATTEMPTS,
        |(name, f)| {
            let mut out = [0u8; 0];
            ioctl(f, FSCTL_LOCK_VOLUME, None, &mut out)?;
            // At once: a volume mounted in a folder of another one has to be
            // gone before that other one can be locked.
            if let Err(e) = ioctl(f, FSCTL_DISMOUNT_VOLUME, None, &mut out) {
                failed_dismount = Some((name.clone(), e));
            }
            Ok(())
        },
        lock_pause,
    );
    if let Some((name, e)) = failed_dismount {
        return Err(Error::other(format!(
            "cannot dismount {name} (Windows error {e})"
        )));
    }
    if let Some(((name, _), e)) = refused.first() {
        return Err(Error::other(format!(
            "cannot lock {name} for writing (Windows error {e}) after {LOCK_ATTEMPTS} \
             attempts; close every program using it"
        )));
    }
    let notes = locked
        .iter()
        .filter(|(_, round)| *round > 1)
        .map(|((name, _), round)| format!("{name} could only be locked at attempt {round}"))
        .collect();
    Ok((locked.into_iter().map(|((_, f), _)| f).collect(), notes))
}

/// How often a lock is tried, and the pause between two tries: about ten
/// seconds in all, because a program that is just closing a file, or
/// Explorer and the virus scanner looking at a volume that just appeared,
/// need a moment.
const LOCK_ATTEMPTS: u32 = 20;

fn lock_pause() {
    std::thread::sleep(std::time::Duration::from_millis(500));
}

/// `FSCTL_LOCK_VOLUME`, repeated for a while. The error is the last one
/// Windows gave.
fn lock_with_retry(f: &File) -> std::result::Result<(), u32> {
    let (_, refused) = in_rounds(
        vec![f],
        LOCK_ATTEMPTS,
        |f| {
            let mut out = [0u8; 0];
            ioctl(f, FSCTL_LOCK_VOLUME, None, &mut out).map(|_| ())
        },
        lock_pause,
    );
    match refused.first() {
        Some((_, e)) => Err(*e),
        None => Ok(()),
    }
}

/// A volume held locked and dismounted. Dropping it unlocks, and Windows
/// mounts the file system again at its next access.
pub struct LockedVolume {
    file: File,
    extended_io: bool,
}

impl LockedVolume {
    /// Whether the file system driver agreed, while the volume was still
    /// mounted, to stop clipping reads at its own end.
    pub fn extended_io(&self) -> bool {
        self.extended_io
    }

    /// The handle the lock belongs to. Reading through it is always allowed.
    pub fn file(&self) -> &File {
        &self.file
    }
}

impl Drop for LockedVolume {
    fn drop(&mut self) {
        unlock_volume(&self.file);
    }
}

/// Flush a volume, lock it and dismount it, so that nothing can change it
/// while its blocks are read.
///
/// Dismounting only ever follows a successful lock: a dismount without one
/// would pull the file system out from under every program that has a file
/// open. The lock is retried for about ten seconds (see `LOCK_ATTEMPTS`).
pub fn lock_device(path: &Path) -> Result<LockedVolume> {
    use std::os::windows::fs::OpenOptionsExt;
    let shown = path.display();
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(FILE_SHARE_READ_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .map_err(|e| {
            Error::other(format!(
                "{shown} could not be opened for locking ({e}); is dsnap running as Administrator?"
            ))
        })?;
    // While the file system is still there to answer; the setting belongs to
    // the handle and survives the dismount below.
    let extended_io = allow_extended_dasd_io(&f, path);
    f.sync_all().map_err(|e| {
        Error::other(format!(
            "{shown} could not be flushed before it was locked ({e})"
        ))
    })?;
    lock_with_retry(&f).map_err(|e| {
        Error::other(format!(
            "{shown} could not be locked (Windows error {e}): something is using it, \
             probably a program with a file open. Close it, or pass --no-vss to read \
             it as it is"
        ))
    })?;
    // From here on, dropping `held` unlocks again.
    let held = LockedVolume {
        file: f,
        extended_io,
    };
    let mut out = [0u8; 0];
    ioctl(&held.file, FSCTL_DISMOUNT_VOLUME, None, &mut out).map_err(|e| {
        Error::other(format!(
            "{shown} could not be dismounted (Windows error {e})"
        ))
    })?;
    Ok(held)
}

/// [`lock_device`] for a volume named by drive letter, folder or GUID path.
/// The volume Windows runs from is refused.
pub fn hold_volume(name: &str) -> Result<LockedVolume> {
    let guid = volume_guid_path(name)
        .ok_or_else(|| Error::other(format!("{name} is not a volume Windows knows")))?;
    if let Some(sys) = system_drive() {
        let root = format!("{sys}\\");
        if volume_mount_points(&guid)
            .iter()
            .any(|m| m.eq_ignore_ascii_case(&root))
        {
            return Err(Error::other(format!(
                "{name} is the volume Windows runs from and cannot be locked"
            )));
        }
    }
    lock_device(Path::new(&query_path(&guid)))
}

/// A volume named the way the volume functions want it: `P:`, a folder or
/// `\\?\Volume{...}`, also when it arrives as a device path.
fn volume_name(volume: &str) -> String {
    match volume.strip_prefix(r"\\.\") {
        Some(rest) if rest.starts_with("Volume{") => format!(r"\\?\{rest}"),
        Some(rest) => rest.to_string(),
        None => volume.to_string(),
    }
}

/// What Windows answers about a volume BitLocker holds locked.
const FVE_E_LOCKED_VOLUME: u32 = 0x8031_0000;

/// Whether Windows says `volume` is locked by BitLocker. Any other failure to
/// read it is not taken for that.
pub fn bitlocker_locked(volume: &str) -> bool {
    query_file_system(&volume_name(volume)) == Err(FVE_E_LOCKED_VOLUME)
}

/// Whether `volume` is BitLocker on the disk and unlocked, so that what is
/// read from it, or from a copy of it, is the plaintext.
pub fn bitlocker_unlocked(volume: &str) -> bool {
    let Some(guid) = volume_guid_path(&volume_name(volume)) else {
        return false;
    };
    // A locked volume has no file system to report.
    if file_system_of(&guid).is_none() {
        return false;
    }
    let extents = volume_disk_extents(&guid);
    let [e] = extents.as_slice() else {
        return false;
    };
    let disk = std::path::PathBuf::from(format!(r"\\.\PhysicalDrive{}", e.disk));
    let Ok(mut disk) = crate::source::Source::open_path(&disk) else {
        return false;
    };
    let mut boot = [0u8; 512];
    crate::fsmap::ReadAt::read_at(&mut disk, e.start, &mut boot).is_ok()
        && crate::fsmap::container::is_bitlocker(&boot)
}

/// A volume that has a part on a disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeOnDisk {
    /// What to call it: a drive letter (`P:`) when it has one, otherwise
    /// the first folder it is mounted in, otherwise its GUID path.
    pub name: String,
    /// `\\?\Volume{...}\`, which every volume has.
    pub guid_path: String,
    /// Drive letters and folders the volume is mounted at. Empty when it is
    /// not mounted anywhere an application could reach it.
    pub mount_points: Vec<String>,
}

/// Every volume the system knows, by GUID path.
pub fn volume_guid_paths() -> Vec<String> {
    let mut out = Vec::new();
    let mut buf = [0u16; 262];
    // SAFETY: buf is valid for the length passed.
    let h = unsafe { FindFirstVolumeW(buf.as_mut_ptr(), buf.len() as DWORD) };
    if h as isize == -1 || h.is_null() {
        return out;
    }
    loop {
        out.push(from_wide(&buf));
        // SAFETY: h is the handle returned above; buf as before.
        if unsafe { FindNextVolumeW(h, buf.as_mut_ptr(), buf.len() as DWORD) } == 0 {
            break;
        }
    }
    // SAFETY: h came from FindFirstVolumeW and is closed once.
    unsafe { FindVolumeClose(h) };
    out
}

/// The drive letters and folders a volume is mounted at.
pub fn volume_mount_points(guid_path: &str) -> Vec<String> {
    let name = wide(guid_path);
    let mut len: DWORD = 0;
    let mut buf: Vec<u16> = vec![0; 512];
    for _ in 0..3 {
        // SAFETY: name is NUL-terminated; buf is valid for its length.
        let ok = unsafe {
            GetVolumePathNamesForVolumeNameW(
                name.as_ptr(),
                buf.as_mut_ptr(),
                buf.len() as DWORD,
                &mut len,
            )
        };
        if ok != 0 {
            return split_multi_sz(&buf);
        }
        if len as usize <= buf.len() {
            return Vec::new();
        }
        buf = vec![0; len as usize];
    }
    Vec::new()
}

/// Split a double-NUL-terminated list of strings.
pub(crate) fn split_multi_sz(buf: &[u16]) -> Vec<String> {
    buf.split(|&c| c == 0)
        .take_while(|s| !s.is_empty())
        .map(String::from_utf16_lossy)
        .collect()
}

/// The file system Windows sees on a volume (`NTFS`, `FAT32`, ...), given its
/// GUID path or drive letter. `None` when it cannot be read, as on a locked
/// BitLocker volume.
pub fn file_system_of(volume: &str) -> Option<String> {
    query_file_system(volume).ok().filter(|s| !s.is_empty())
}

/// The file system name, or the error code Windows gave instead.
fn query_file_system(volume: &str) -> std::result::Result<String, u32> {
    let root = wide(&format!("{}\\", volume.trim_end_matches('\\')));
    let mut fsname = [0u16; 32];
    // SAFETY: root is NUL-terminated; fsname is valid for the length passed,
    // and the other outputs may be null.
    let ok = unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            fsname.as_mut_ptr(),
            fsname.len() as DWORD,
        )
    };
    if ok != 0 {
        return Ok(from_wide(&fsname));
    }
    // HRESULT-shaped codes come back negative.
    Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(0) as u32)
}

/// The volume GUID path behind a drive letter (`P:`), a mounted folder, or
/// a GUID path itself.
pub fn volume_guid_path(name: &str) -> Option<String> {
    if name.starts_with(r"\\?\Volume{") {
        return Some(format!("{}\\", name.trim_end_matches('\\')));
    }
    let root = wide(&format!("{}\\", name.trim_end_matches('\\')));
    let mut buf = [0u16; 262];
    // SAFETY: root is NUL-terminated; buf is valid for the length passed.
    let ok = unsafe {
        GetVolumeNameForVolumeMountPointW(root.as_ptr(), buf.as_mut_ptr(), buf.len() as DWORD)
    };
    (ok != 0).then(|| from_wide(&buf))
}

/// The preferred name for a volume with these mount points.
pub(crate) fn friendly_volume_name(guid_path: &str, mount_points: &[String]) -> String {
    let letter = mount_points
        .iter()
        .find(|m| m.len() == 3 && m.as_bytes()[1] == b':' && m.ends_with('\\'));
    match letter.or_else(|| mount_points.first()) {
        Some(m) if m.len() == 3 => m.trim_end_matches('\\').to_string(),
        Some(m) => m.clone(),
        None => guid_path.to_string(),
    }
}

/// Every volume with a part on disk `n`, drive letter or not.
pub fn volumes_on_disk_number(n: u32) -> Vec<VolumeOnDisk> {
    volume_guid_paths()
        .into_iter()
        .filter(|g| volume_disk_numbers(g).contains(&n))
        .map(|g| {
            let mount_points = volume_mount_points(&g);
            VolumeOnDisk {
                name: friendly_volume_name(&g, &mount_points),
                guid_path: g,
                mount_points,
            }
        })
        .collect()
}

/// The volumes on the disk `path` names.
pub fn volumes_on_disk(path: &Path) -> Vec<VolumeOnDisk> {
    match disk_number_of_path(path) {
        Some(n) => volumes_on_disk_number(n),
        None => Vec::new(),
    }
}

/// Bring a disk online that Windows left offline, until the next restart.
/// Whether it is offline by policy or because of a clash is up to Windows.
pub(crate) fn bring_online(n: u32) -> Result<()> {
    const GET_ATTRIBUTES: DWORD = 0x0007_00F0;
    const SET_ATTRIBUTES: DWORD = 0x0007_C0F4;
    const OFFLINE: u64 = 1;
    let path = std::path::PathBuf::from(format!(r"\\.\PhysicalDrive{n}"));
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .path_ctx(&path)?;
    let offline = || {
        let mut now = [0u8; 16];
        ioctl(&f, GET_ATTRIBUTES, None, &mut now)
            .map(|_| u64::from_le_bytes(now[8..].try_into().unwrap()) & OFFLINE != 0)
    };
    let failed = |e: DWORD| {
        let e = std::io::Error::from_raw_os_error(e as i32);
        Error::other(format!("cannot bring the disk of the image online: {e}"))
    };
    if !offline().map_err(failed)? {
        return Ok(());
    }
    let mut set = [0u8; 40];
    set[0] = 40;
    set[16..24].copy_from_slice(&OFFLINE.to_le_bytes());
    // Against a clash Windows writes a new identity, which it cannot here.
    const WRITE_PROTECT: DWORD = 19;
    let clash = || {
        Error::other(
            "Windows keeps the disk of the image offline; is the same image mounted already?",
        )
    };
    match ioctl(&f, SET_ATTRIBUTES, Some(&set), &mut []) {
        Err(WRITE_PROTECT) => return Err(clash()),
        r => r.map_err(failed)?,
    };
    update_disk_properties(&f);
    if offline().map_err(failed)? {
        return Err(clash());
    }
    Ok(())
}

/// Whether a volume is one Windows shows as a drive: not the EFI partition,
/// a recovery partition and the like.
pub(crate) fn wants_letter(volume: &str) -> bool {
    const GET_PARTITION_INFO: DWORD = 0x0007_0048;
    const BASIC_DATA: [u8; 16] = [
        0xA2, 0xA0, 0xD0, 0xEB, 0xE5, 0xB9, 0x33, 0x44, 0x87, 0xC0, 0x68, 0xB6, 0xB7, 0x26, 0x99,
        0xC7,
    ];
    let Ok(f) = open_device_for_query(volume.trim_end_matches('\\')) else {
        return false;
    };
    let mut info = [0u8; 144];
    if ioctl(&f, GET_PARTITION_INFO, None, &mut info).is_err() {
        return false;
    }
    match info[0] {
        // MBR: the type byte.
        0 => matches!(info[32], 0x01 | 0x04 | 0x06 | 0x07 | 0x0B | 0x0C | 0x0E),
        _ => info[32..48] == BASIC_DATA,
    }
}

/// Make Windows let go of a volume, whoever still has files open on it.
pub(crate) fn dismount(volume: &Path) {
    let open = std::fs::OpenOptions::new().read(true).open(volume);
    if let Ok(f) = open {
        let _ = ioctl(&f, FSCTL_LOCK_VOLUME, None, &mut []);
        let _ = ioctl(&f, FSCTL_DISMOUNT_VOLUME, None, &mut []);
    }
}

/// Tell Windows to re-read a disk's partition table.
///
/// Without this a restored partition table stays invisible until the disk
/// is replugged or rescanned by hand.
pub fn update_disk_properties(f: &File) -> bool {
    let mut out = [0u8; 0];
    ioctl(f, IOCTL_DISK_UPDATE_PROPERTIES, None, &mut out).is_ok()
}

pub fn device_size(f: &File, path: &Path) -> Result<u64> {
    if !is_device_path(path) {
        // A regular file, including one we have just created and not yet
        // grown: its length is authoritative, zero included.
        let meta = f.metadata().path_ctx(path)?;
        return Ok(meta.len());
    }
    // Do not ask the handle for metadata first: on a volume handle such as
    // \\.\C: that call fails outright with ERROR_INVALID_PARAMETER, which
    // would sink every raw backup before the ioctl is even tried.
    let mut out = [0u8; 8];
    match ioctl(f, IOCTL_DISK_GET_LENGTH_INFO, None, &mut out) {
        Ok(_) => Ok(u64::from_le_bytes(out)),
        Err(e) => {
            // A handle that answers neither may still report a length, so
            // try it, but never let its failure mask the real error.
            match f.metadata().map(|m| m.len()) {
                Ok(n) if n > 0 => Ok(n),
                _ => Err(Error::other(format!(
                    "cannot determine the size of {} (Windows error {e})",
                    path.display()
                ))),
            }
        }
    }
}

pub fn sector_size(f: &File, path: &Path) -> u32 {
    if !is_device_path(path) {
        return 1;
    }
    // DISK_GEOMETRY: i64 Cylinders, u32 MediaType, u32 TracksPerCylinder,
    //                u32 SectorsPerTrack, u32 BytesPerSector
    let mut out = [0u8; 24];
    match ioctl(f, IOCTL_DISK_GET_DRIVE_GEOMETRY, None, &mut out) {
        Ok(_) => {
            let bps = u32::from_le_bytes(out[20..24].try_into().unwrap());
            if bps > 0 {
                bps
            } else {
                512
            }
        }
        Err(_) => 512,
    }
}

/// Stop the file system driver from clipping I/O at the end of its own
/// extent.
///
/// A partition is normally a little larger than the file system on it:
/// NTFS covers `total_clusters * cluster_size` and keeps its backup boot
/// sector in the tail beyond that. Without this the driver refuses both
/// reads and writes there — reads come back as zero bytes, so an image
/// would quietly store zeros in place of that sector. Returns whether the
/// boundary was lifted; some device types do not support it, and then the
/// tail genuinely cannot be reached.
pub fn allow_extended_dasd_io(f: &File, path: &Path) -> bool {
    if !is_device_path(path) {
        return true;
    }
    if is_physical_drive(path) {
        // A disk handle has no file system on it to clip the I/O, so there
        // is no boundary to lift and nothing to warn about. The ioctl is
        // still worth sending, but its failure means nothing here.
        let mut out = [0u8; 0];
        let _ = ioctl(f, FSCTL_ALLOW_EXTENDED_DASD_IO, None, &mut out);
        return true;
    }
    let mut out = [0u8; 0];
    ioctl(f, FSCTL_ALLOW_EXTENDED_DASD_IO, None, &mut out).is_ok()
}

/// Take exclusive control of a volume before writing to it, so the file
/// system driver cannot write stale cached data over the restore.
pub fn lock_volume_for_write(f: &File, path: &Path) -> Result<()> {
    if !is_device_path(path) {
        return Ok(());
    }
    let mut out = [0u8; 0];
    lock_with_retry(f).map_err(|e| {
        Error::other(format!(
            "cannot lock {} for writing (Windows error {e}); close every program using it",
            path.display()
        ))
    })?;
    ioctl(f, FSCTL_DISMOUNT_VOLUME, None, &mut out).map_err(|e| {
        Error::other(format!(
            "cannot dismount {} (Windows error {e})",
            path.display()
        ))
    })?;
    Ok(())
}

pub fn unlock_volume(f: &File) {
    let mut out = [0u8; 0];
    let _ = ioctl(f, FSCTL_UNLOCK_VOLUME, None, &mut out);
}

/// Only Linux keeps a cache for a disk apart from those of its volumes that
/// could hand out old contents.
pub fn drop_cached(_path: &Path) -> Result<()> {
    Ok(())
}

/// Windows has no `/proc/mounts`; a drive letter is by definition mounted.
pub fn is_mounted(path: &Path) -> bool {
    let s = path.to_string_lossy().to_uppercase();
    (s.starts_with(r"\\.\") && s.len() == 6 && s.ends_with(':'))
        || s.starts_with(r"\\?\VOLUME{")
        || s.starts_with(r"\\.\VOLUME{")
}

/// Does the running system need what `path`, a disk or a volume, holds?
pub fn is_system_target(path: &Path) -> bool {
    let Some(sys) = system_drive() else {
        return false;
    };
    match disk_number_of_path(path) {
        Some(n) => volume_disk_numbers(&sys).contains(&n),
        None => {
            let guid = volume_guid_path(&volume_name(&path.to_string_lossy()));
            guid.is_some() && guid == volume_guid_path(&sys)
        }
    }
}

/// Where `path`, which need not exist yet, would be written.
pub fn place_of(path: &Path) -> super::Place {
    let full = std::env::current_dir().map_or(path.to_path_buf(), |d| d.join(path));
    let name = wide(&full.to_string_lossy());
    let mut buf = [0u16; 1024];
    // SAFETY: name is NUL-terminated; buf is valid for the length passed.
    if unsafe { GetVolumePathNameW(name.as_ptr(), buf.as_mut_ptr(), buf.len() as DWORD) } == 0 {
        return super::Place::default();
    }
    let root = from_wide(&buf);
    let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
    let wide_root = wide(&root);
    // SAFETY: wide_root is NUL-terminated; all out pointers are valid.
    let ok = unsafe { GetDiskFreeSpaceExW(wide_root.as_ptr(), &mut avail, &mut total, &mut free) };
    super::Place {
        extents: volume_guid_path(&root)
            .map(|g| volume_disk_extents(&g))
            .unwrap_or_default(),
        free: (ok != 0).then_some(avail),
        filesystem: file_system_of(&root),
    }
}

/// Keeps the computer from going to sleep by itself while it is held. The
/// screen may still go dark.
pub struct Awake(());

impl Awake {
    pub fn new() -> Self {
        // ES_CONTINUOUS | ES_SYSTEM_REQUIRED
        // SAFETY: takes no pointers.
        unsafe { SetThreadExecutionState(0x8000_0001) };
        Awake(())
    }
}

impl Default for Awake {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Awake {
    fn drop(&mut self) {
        // SAFETY: takes no pointers.
        unsafe { SetThreadExecutionState(0x8000_0000) };
    }
}

/// Which drive letter Windows itself runs from.
fn system_drive() -> Option<String> {
    let mut buf = [0u16; 260];
    // SAFETY: buf is valid for the length passed.
    let n = unsafe { GetWindowsDirectoryW(buf.as_mut_ptr(), buf.len() as DWORD) };
    if n == 0 {
        return None;
    }
    let s = from_wide(&buf[..n as usize]);
    s.get(0..2).map(|s| s.to_uppercase())
}

/// Cluster size of a mounted volume, e.g. `C:`.
pub fn cluster_size(drive: &str) -> Option<u32> {
    let root = wide(&format!("{}\\", drive.trim_end_matches('\\')));
    let (mut spc, mut bps, mut free, mut total) = (0u32, 0u32, 0u32, 0u32);
    // SAFETY: root is NUL-terminated; all out pointers are valid.
    let ok = unsafe { GetDiskFreeSpaceW(root.as_ptr(), &mut spc, &mut bps, &mut free, &mut total) };
    if ok != 0 && spc > 0 && bps > 0 {
        Some(spc * bps)
    } else {
        None
    }
}

/// Read the NTFS/FAT cluster allocation bitmap of a mounted volume.
///
/// This is what makes a used-clusters-only backup possible: the file
/// system tells us exactly which clusters hold data, and everything else
/// is skipped instead of read and compressed.
///
/// Returns `(bitmap, cluster_count)` where bit `n` of `bitmap` (LSB first)
/// is set when cluster `n` is in use.
pub fn volume_bitmap(f: &File) -> Result<(Vec<u8>, u64)> {
    let mut bits: Vec<u8> = Vec::new();
    let mut total_clusters: u64 = 0;
    let mut next_lcn: i64 = 0;

    loop {
        let input = next_lcn.to_le_bytes();
        // VOLUME_BITMAP_BUFFER: i64 StartingLcn, i64 BitmapSize, u8 Buffer[]
        let mut out = vec![0u8; 16 + 1024 * 1024];
        let res = ioctl(f, FSCTL_GET_VOLUME_BITMAP, Some(&input), &mut out);
        let (returned, more) = match res {
            Ok((n, _)) => (n, false),
            // ERROR_MORE_DATA still fills the buffer; it just means there is
            // another chunk after this one.
            Err(ERROR_MORE_DATA) => (out.len() as DWORD, true),
            Err(e) => {
                return Err(Error::other(format!(
                    "the file system did not return a cluster bitmap (Windows error {e}); \
                     falling back to a full read"
                )))
            }
        };
        if returned < 16 {
            return Err(Error::other("cluster bitmap reply was too short"));
        }
        let starting_lcn = i64::from_le_bytes(out[0..8].try_into().unwrap());
        let bitmap_bits = i64::from_le_bytes(out[8..16].try_into().unwrap()).max(0) as u64;

        if starting_lcn != next_lcn {
            return Err(Error::other("cluster bitmap returned an unexpected range"));
        }
        if bits.is_empty() {
            // First reply reports the bits remaining from StartingLcn, which
            // for LCN 0 is the whole volume.
            total_clusters = bitmap_bits;
            bits.reserve((total_clusters as usize).div_ceil(8));
        }

        let payload = &out[16..returned as usize];
        // Only the bits actually described by this chunk are meaningful.
        let chunk_bits = bitmap_bits.min(payload.len() as u64 * 8);
        let chunk_bytes = (chunk_bits as usize).div_ceil(8);
        bits.extend_from_slice(&payload[..chunk_bytes.min(payload.len())]);

        next_lcn = starting_lcn + chunk_bits as i64;
        if !more || chunk_bits == 0 || next_lcn as u64 >= total_clusters {
            break;
        }
    }

    bits.resize((total_clusters as usize).div_ceil(8), 0);
    Ok((bits, total_clusters))
}

pub fn list_drives() -> Result<Vec<super::DriveInfo>> {
    let sys = system_drive();
    let mut out = Vec::new();
    // SAFETY: no arguments.
    let mask = unsafe { GetLogicalDrives() };
    for i in 0..26u32 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let letter = format!("{}:", (b'A' + i as u8) as char);
        let root = wide(&format!("{letter}\\"));
        // 3 = DRIVE_FIXED, 2 = DRIVE_REMOVABLE. Skip network and CD drives.
        // SAFETY: root is NUL-terminated.
        let dtype = unsafe { GetDriveTypeW(root.as_ptr()) };
        if dtype != 2 && dtype != 3 {
            continue;
        }
        let mut name = [0u16; 128];
        let mut fsname = [0u16; 32];
        // SAFETY: all buffers are valid for the sizes passed.
        let gvi = unsafe {
            GetVolumeInformationW(
                root.as_ptr(),
                name.as_mut_ptr(),
                name.len() as DWORD,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                fsname.as_mut_ptr(),
                fsname.len() as DWORD,
            )
        };
        let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
        // SAFETY: root is NUL-terminated; all out pointers are valid.
        let gdf = unsafe { GetDiskFreeSpaceExW(root.as_ptr(), &mut avail, &mut total, &mut free) };

        out.push(super::DriveInfo {
            id: letter.clone(),
            raw_path: format!(r"\\.\{letter}"),
            label: if gvi != 0 {
                Some(from_wide(&name)).filter(|s| !s.is_empty())
            } else {
                None
            },
            filesystem: if gvi != 0 {
                Some(from_wide(&fsname)).filter(|s| !s.is_empty())
            } else {
                None
            },
            size: if gdf != 0 { total } else { 0 },
            used: if gdf != 0 {
                Some(total.saturating_sub(free))
            } else {
                None
            },
            is_whole_disk: false,
            is_system: sys.as_deref() == Some(letter.as_str()),
        });
    }

    // Whole disks, so `dsnap list` can actually name them. Without this a
    // whole-disk backup could not be discovered, only guessed at.
    let system_disk: Vec<u32> = sys.as_deref().map(volume_disk_numbers).unwrap_or_default();
    for n in 0..32u32 {
        let path = format!(r"\\.\PhysicalDrive{n}");
        let Ok(f) = open_device_for_query(&path) else {
            continue;
        };
        // IOCTL_DISK_GET_LENGTH_INFO is exact but needs read access, which
        // means Administrator. Listing must work without it, so fall back
        // to the drive geometry, which is FILE_ANY_ACCESS. That rounds down
        // to whole cylinders, so it is a listing figure only — a backup
        // opens the disk for reading and takes the exact length.
        let mut len = [0u8; 8];
        let size = if ioctl(&f, IOCTL_DISK_GET_LENGTH_INFO, None, &mut len).is_ok() {
            u64::from_le_bytes(len)
        } else {
            // DISK_GEOMETRY: i64 Cylinders, u32 MediaType,
            //                u32 TracksPerCylinder, u32 SectorsPerTrack,
            //                u32 BytesPerSector
            let mut g = [0u8; 24];
            if ioctl(&f, IOCTL_DISK_GET_DRIVE_GEOMETRY, None, &mut g).is_err() {
                continue;
            }
            let cyl = i64::from_le_bytes(g[0..8].try_into().unwrap()).max(0) as u64;
            let tpc = u32::from_le_bytes(g[12..16].try_into().unwrap()) as u64;
            let spt = u32::from_le_bytes(g[16..20].try_into().unwrap()) as u64;
            let bps = u32::from_le_bytes(g[20..24].try_into().unwrap()) as u64;
            cyl * tpc * spt * bps
        };
        if size == 0 {
            continue;
        }
        let letters: Vec<String> = out
            .iter()
            .filter(|d| !d.is_whole_disk && volume_disk_numbers(&d.id).contains(&n))
            .map(|d| d.id.clone())
            .collect();
        out.push(super::DriveInfo {
            // HD1 is the first disk, matching the original tool.
            id: format!("HD{}", n + 1),
            raw_path: path,
            label: if letters.is_empty() {
                None
            } else {
                Some(letters.join(" "))
            },
            filesystem: None,
            size,
            used: None,
            is_whole_disk: true,
            is_system: system_disk.contains(&n),
        });
    }
    Ok(out)
}

fn open_device_for_query(path: &str) -> std::io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .access_mode(0)
        .share_mode(FILE_SHARE_READ_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
}

/// Whether this process may read raw volumes.
///
/// Rather than inspect the process token, this simply tries what we
/// actually need: opening a fixed volume for raw reading. That answers the
/// question the user cares about, and cannot disagree with reality.
pub fn can_read_raw_devices() -> bool {
    let Ok(drives) = list_drives() else {
        return false;
    };
    let Some(d) = drives.first() else {
        return false;
    };
    use std::os::windows::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(&d.raw_path)
        .is_ok()
}

/// Whether this process runs with an elevated token.
///
/// Unlike [`can_read_raw_devices`] this asks the token itself, because
/// some things — creating a shadow copy above all — need Administrator
/// even where raw reading happens to be permitted without it.
pub fn is_elevated() -> bool {
    const TOKEN_QUERY: DWORD = 0x0008;
    const TOKEN_ELEVATION: DWORD = 20;
    let mut token: HANDLE = core::ptr::null_mut();
    // SAFETY: a pseudo-handle for this process, and an out parameter we own.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return false;
    }
    let mut elevated: DWORD = 0;
    let mut len: DWORD = 0;
    // SAFETY: the buffer matches TOKEN_ELEVATION, a single DWORD.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TOKEN_ELEVATION,
            (&mut elevated as *mut DWORD).cast(),
            core::mem::size_of::<DWORD>() as DWORD,
            &mut len,
        )
    };
    // SAFETY: the handle came from OpenProcessToken above.
    unsafe { CloseHandle(token) };
    ok != 0 && elevated != 0
}

/// What to tell the user when it cannot.
pub const ELEVATION_HINT: &str = "run dsnap as Administrator";

/// Start this program again with elevated rights, via the UAC prompt.
///
/// Uses `Start-Process -Verb RunAs` rather than `ShellExecuteW`, which
/// keeps this free of extra FFI for a once-per-session action.
pub fn relaunch_elevated() -> Result<()> {
    let exe = std::env::current_exe()
        .map_err(|e| Error::other(format!("cannot find this program's path: {e}")))?;
    let path = exe.to_string_lossy().replace('\'', "''");
    let status = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &format!("Start-Process -FilePath '{path}' -Verb RunAs"),
        ])
        .status()
        .map_err(|e| Error::other(format!("cannot start an elevated copy: {e}")))?;
    if status.success() {
        Ok(())
    } else {
        Err(Error::other(
            "the elevated start was refused or cancelled".to_string(),
        ))
    }
}

mod list_disks;
pub use list_disks::list_disks;

/// Only Unix has directories that must be opened up for another user.
pub fn let_pass(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_disk_that_is_a_file_counts_as_virtual() {
        assert!(all_virtual(&[Some(15)]));
        assert!(all_virtual(&[Some(15), Some(15)]));
        assert!(!all_virtual(&[]), "nothing could be asked");
        assert!(!all_virtual(&[None]));
        // NVMe, SATA, USB, and the "virtual" bus of a hypervisor.
        for bus in [17, 11, 7, 14] {
            assert!(!all_virtual(&[Some(bus)]), "{bus}");
            assert!(!all_virtual(&[Some(15), Some(bus)]), "{bus}");
        }
        // Devices that are not there are refused, not waved through.
        assert!(!writes_only_to_virtual_disks(Path::new(
            r"\\.\PhysicalDrive999"
        )));
        assert!(!writes_only_to_virtual_disks(Path::new(
            r"\\.\Volume{00000000-0000-0000-0000-000000000000}"
        )));
    }

    #[test]
    fn only_a_locked_volume_is_called_locked() {
        assert_eq!(volume_name(r"\\.\P:"), "P:");
        assert_eq!(volume_name("P:"), "P:");
        assert_eq!(volume_name(r"\\.\Volume{abc}"), r"\\?\Volume{abc}");
        assert_eq!(volume_name(r"\\?\Volume{abc}\"), r"\\?\Volume{abc}\");
        // Readable, and not there at all: neither is "locked".
        assert!(!bitlocker_locked(r"\\.\C:"));
        assert!(!bitlocker_locked(
            r"\\?\Volume{00000000-0000-0000-0000-000000000000}\"
        ));
    }

    #[test]
    fn raw_paths() {
        assert_eq!(raw_path_for("C:"), r"\\.\C:");
        assert_eq!(raw_path_for("c:"), r"\\.\C:");
        assert_eq!(raw_path_for("c:\\"), r"\\.\C:");
        assert_eq!(raw_path_for("HD1"), r"\\.\PhysicalDrive0");
        assert_eq!(raw_path_for("HD2"), r"\\.\PhysicalDrive1");
        assert_eq!(raw_path_for("PhysicalDrive3"), r"\\.\PhysicalDrive3");
        assert_eq!(raw_path_for("D:\\backup\\x.dsna"), "D:\\backup\\x.dsna");
    }

    #[test]
    fn device_path_detection() {
        assert!(is_device_path(Path::new(r"\\.\C:")));
        assert!(!is_device_path(Path::new(r"C:\tmp\x.img")));
    }
}

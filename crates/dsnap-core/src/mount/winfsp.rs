//! Windows: WinFsp - Windows File System Proxy, Copyright (C) Bill
//! Zissimopoulos, <https://github.com/winfsp/winfsp>.
//!
//! Its DLL is loaded when an image is to be mounted, from where its installer
//! put it; `dsnap` runs without it. The declarations follow `winfsp.h` and
//! `fsctl.h` of version 2.1. The driver calls in on several threads; a
//! panic must not get out of a callback.

use super::{Browser, Entry, Paths, Report, ROOT};
use crate::error::{Error, Result};
use crate::files::NodeKind;
use crate::image::ImageReader;
use crate::platform;
use std::ffi::{c_void, OsStr, OsString};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};

/// What the user has to be told when it is not there.
const MISSING: &str = "mounting needs WinFsp (https://github.com/winfsp/winfsp), a free driver \
                       that is installed once: `winget install --id WinFsp.WinFsp --exact`";

type Status = i32;
const fn status(s: u32) -> Status {
    s as Status
}
const SUCCESS: Status = 0;
const BUFFER_OVERFLOW: Status = status(0x8000_0005);
const NOT_FOUND: Status = status(0xC000_0034);
const NOT_A_DIRECTORY: Status = status(0xC000_0103);
const IS_A_DIRECTORY: Status = status(0xC000_00BA);
const DATA_ERROR: Status = status(0xC000_009C);
const WRITE_PROTECTED: Status = status(0xC000_00A2);
const END_OF_FILE: Status = status(0xC000_0011);
const LINK_NOT_RESOLVED: Status = status(0xC000_0280);
const INTERNAL_ERROR: Status = status(0xC000_00E5);

const ATTR_READONLY: u32 = 0x1;
const ATTR_DIRECTORY: u32 = 0x10;
const FILE_DIRECTORY_FILE: u32 = 0x1;
const FILE_NON_DIRECTORY_FILE: u32 = 0x40;

/// `FSP_FILE_SYSTEM`; only its beginning is touched here.
#[repr(C)]
struct FileSystem {
    version: u16,
    user_context: *mut c_void,
}

#[repr(C)]
struct VolumeParams {
    version: u16,
    sector_size: u16,
    sectors_per_unit: u16,
    max_component: u16,
    created: u64,
    serial: u32,
    transact_timeout: u32,
    irp_timeout: u32,
    irp_capacity: u32,
    file_info_timeout: u32,
    flags: u32,
    prefix: [u16; 192],
    fs_name: [u16; 16],
    // Version 1; all zero, so `file_info_timeout` holds for everything.
    more_valid: u32,
    more: [u32; 7],
    reserved: [u64; 2],
}
const CASE_PRESERVED: u32 = 1 << 1;
const UNICODE: u32 = 1 << 2;
const PERSISTENT_ACLS: u32 = 1 << 3;
const READ_ONLY: u32 = 1 << 9;
const CLEANUP_WHEN_MODIFIED: u32 = 1 << 10;

#[repr(C)]
struct VolInfo {
    total: u64,
    free: u64,
    label_bytes: u16,
    label: [u16; 32],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct FileInfo {
    attributes: u32,
    reparse_tag: u32,
    allocation: u64,
    size: u64,
    created: u64,
    accessed: u64,
    written: u64,
    changed: u64,
    index: u64,
    links: u32,
    ea_size: u32,
}

/// `FSP_FSCTL_DIR_INFO` up to the name, which follows it.
#[repr(C)]
struct DirInfo {
    size: u16,
    info: FileInfo,
    padding: [u8; 24],
}

type Fs = *mut FileSystem;
type Ctx = *mut c_void;
type Name = *mut u16;
type Unused = Option<unsafe extern "C" fn() -> Status>;

/// `FSP_FILE_SYSTEM_INTERFACE`.
#[repr(C)]
struct Interface {
    volume_info: unsafe extern "C" fn(Fs, *mut VolInfo) -> Status,
    set_label: Unused,
    security_by_name: unsafe extern "C" fn(Fs, Name, *mut u32, Ctx, *mut usize) -> Status,
    #[allow(clippy::type_complexity)]
    create:
        unsafe extern "C" fn(Fs, Name, u32, u32, u32, Ctx, u64, *mut Ctx, *mut FileInfo) -> Status,
    open: unsafe extern "C" fn(Fs, Name, u32, u32, *mut Ctx, *mut FileInfo) -> Status,
    overwrite: unsafe extern "C" fn(Fs, Ctx, u32, u8, u64, *mut FileInfo) -> Status,
    cleanup: Unused,
    close: Unused,
    read: unsafe extern "C" fn(Fs, Ctx, *mut u8, u64, u32, *mut u32) -> Status,
    write: Unused,
    flush: Unused,
    file_info: unsafe extern "C" fn(Fs, Ctx, *mut FileInfo) -> Status,
    set_basic_info: Unused,
    set_size: Unused,
    can_delete: Unused,
    rename: Unused,
    security: unsafe extern "C" fn(Fs, Ctx, Ctx, *mut usize) -> Status,
    set_security: Unused,
    read_directory: unsafe extern "C" fn(Fs, Ctx, Name, Name, *mut u8, u32, *mut u32) -> Status,
    rest: [Unused; 45],
}

static INTERFACE: Interface = Interface {
    volume_info: get_volume_info,
    set_label: None,
    security_by_name: get_security_by_name,
    create,
    open,
    overwrite,
    cleanup: None,
    close: None,
    read,
    write: None,
    flush: None,
    file_info: get_file_info,
    set_basic_info: None,
    set_size: None,
    can_delete: None,
    rename: None,
    security: get_security,
    set_security: None,
    read_directory,
    rest: [None; 45],
};

/// What the callbacks work on.
struct Shared {
    files: Browser,
    paths: Paths,
    label: Vec<u16>,
    /// A self-relative security descriptor for every file.
    security: Vec<u8>,
}

impl Shared {
    fn info(&self, e: &Entry) -> FileInfo {
        let secs = e.modified.unwrap_or(self.files.info().created);
        let t = file_time(secs);
        let (attributes, size) = match e.kind {
            NodeKind::Dir => (ATTR_DIRECTORY, 0),
            NodeKind::File => (ATTR_READONLY, e.size),
            NodeKind::Link(_) | NodeKind::Special => (ATTR_READONLY, 0),
        };
        FileInfo {
            attributes,
            size,
            allocation: size.div_ceil(4096).saturating_mul(4096),
            created: t,
            accessed: t,
            written: t,
            changed: t,
            index: e.id,
            ..Default::default()
        }
    }
}

/// Seconds since 1970 to 100 ns since 1601.
fn file_time(secs: i64) -> u64 {
    let since = secs.saturating_add(11_644_473_600).max(0) as u64;
    since.saturating_mul(10_000_000).min(i64::MAX as u64)
}

fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain([0]).collect()
}

/// # Safety
/// `p` is null or points to a string that ends in a zero.
unsafe fn text(p: *const u16) -> Option<String> {
    if p.is_null() {
        return None;
    }
    let mut n = 0;
    while *p.add(n) != 0 {
        n += 1;
    }
    let units = std::slice::from_raw_parts(p, n);
    Some(OsString::from_wide(units).to_string_lossy().into_owned())
}

/// Run a callback's body on the shared state.
unsafe fn with(fs: Fs, f: impl FnOnce(&Shared) -> std::result::Result<(), Status>) -> Status {
    let shared = &*((*fs).user_context as *const Shared);
    match catch_unwind(AssertUnwindSafe(|| f(shared))) {
        Ok(Ok(())) => SUCCESS,
        Ok(Err(s)) => s,
        Err(_) => INTERNAL_ERROR,
    }
}

fn unreadable(_: Error) -> Status {
    DATA_ERROR
}

unsafe extern "C" fn get_volume_info(fs: Fs, out: *mut VolInfo) -> Status {
    with(fs, |s| {
        let out = &mut *out;
        out.total = s.files.info().size;
        out.free = 0;
        let n = s.label.len().min(out.label.len());
        out.label[..n].copy_from_slice(&s.label[..n]);
        out.label_bytes = (n * 2) as u16;
        Ok(())
    })
}

/// Hand out the security descriptor the way the driver asks for it: first
/// for its size, then for itself.
unsafe fn give_security(s: &Shared, to: Ctx, size: *mut usize) -> std::result::Result<(), Status> {
    if size.is_null() {
        return Ok(());
    }
    let room = std::mem::replace(&mut *size, s.security.len());
    if room < s.security.len() {
        return Err(BUFFER_OVERFLOW);
    }
    if !to.is_null() {
        std::ptr::copy_nonoverlapping(s.security.as_ptr(), to.cast(), s.security.len());
    }
    Ok(())
}

unsafe extern "C" fn get_security_by_name(
    fs: Fs,
    name: Name,
    attributes: *mut u32,
    to: Ctx,
    size: *mut usize,
) -> Status {
    with(fs, |s| {
        let path = text(name).ok_or(NOT_FOUND)?;
        let e = s
            .paths
            .find(&s.files, &path)
            .map_err(unreadable)?
            .ok_or(NOT_FOUND)?;
        if !attributes.is_null() {
            *attributes = s.info(&e).attributes;
        }
        give_security(s, to, size)
    })
}

unsafe extern "C" fn get_security(fs: Fs, _: Ctx, to: Ctx, size: *mut usize) -> Status {
    with(fs, |s| give_security(s, to, size))
}

/// WinFsp wants these two to be there, although a read-only volume never
/// gets so far.
unsafe extern "C" fn create(
    _: Fs,
    _: Name,
    _: u32,
    _: u32,
    _: u32,
    _: Ctx,
    _: u64,
    _: *mut Ctx,
    _: *mut FileInfo,
) -> Status {
    WRITE_PROTECTED
}

unsafe extern "C" fn overwrite(_: Fs, _: Ctx, _: u32, _: u8, _: u64, _: *mut FileInfo) -> Status {
    WRITE_PROTECTED
}

unsafe extern "C" fn open(
    fs: Fs,
    name: Name,
    options: u32,
    _access: u32,
    context: *mut Ctx,
    info: *mut FileInfo,
) -> Status {
    with(fs, |s| {
        let path = text(name).ok_or(NOT_FOUND)?;
        let e = s
            .paths
            .find(&s.files, &path)
            .map_err(unreadable)?
            .ok_or(NOT_FOUND)?;
        match e.kind {
            NodeKind::Dir if options & FILE_NON_DIRECTORY_FILE != 0 => return Err(IS_A_DIRECTORY),
            NodeKind::Dir => {}
            _ if options & FILE_DIRECTORY_FILE != 0 => return Err(NOT_A_DIRECTORY),
            NodeKind::File => {}
            // Followed, a junction to C:\ would show the files of the running
            // system as if they came from the backup.
            NodeKind::Link(_) | NodeKind::Special => return Err(LINK_NOT_RESOLVED),
        }
        // The id serves as the context: one per file, and nothing to free.
        *context = e.id as usize as Ctx;
        *info = s.info(&e);
        Ok(())
    })
}

unsafe extern "C" fn get_file_info(fs: Fs, context: Ctx, info: *mut FileInfo) -> Status {
    with(fs, |s| {
        let e = s
            .files
            .entry(context as usize as u64)
            .map_err(|_| NOT_FOUND)?;
        *info = s.info(&e);
        Ok(())
    })
}

unsafe extern "C" fn read(
    fs: Fs,
    context: Ctx,
    buffer: *mut u8,
    offset: u64,
    len: u32,
    done: *mut u32,
) -> Status {
    with(fs, |s| {
        *done = 0;
        let bytes = s
            .files
            .read(context as usize as u64, offset, len as usize)
            .map_err(unreadable)?;
        if bytes.is_empty() && len > 0 {
            return Err(END_OF_FILE);
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), buffer, bytes.len());
        *done = bytes.len() as u32;
        Ok(())
    })
}

unsafe extern "C" fn read_directory(
    fs: Fs,
    context: Ctx,
    _pattern: Name,
    marker: Name,
    buffer: *mut u8,
    len: u32,
    done: *mut u32,
) -> Status {
    with(fs, |s| {
        *done = 0;
        let out = std::slice::from_raw_parts_mut(buffer, len as usize);
        let id = context as usize as u64;
        let dir = s.files.entry(id).map_err(|_| NOT_FOUND)?;
        let mut all: Vec<(String, Entry)> = Vec::new();
        if id != ROOT {
            let up = s.files.entry(dir.parent).map_err(unreadable)?;
            all.push((".".into(), dir));
            all.push(("..".into(), up));
        }
        let entries = s.files.list(id).map_err(unreadable)?;
        all.extend(entries.into_iter().map(|e| (e.name.clone(), e)));
        // The call before this one ended with the entry named by the marker.
        let from = match text(marker) {
            Some(m) => all.iter().position(|(n, _)| *n == m).map_or(0, |i| i + 1),
            None => 0,
        };
        let mut at = 0usize;
        for (name, e) in &all[from..] {
            match put_entry(out, at, name, s.info(e)) {
                Some(next) => at = next,
                None => {
                    *done = at as u32;
                    return Ok(());
                }
            }
        }
        // An empty entry says that this was all.
        if at + 2 <= out.len() {
            out[at..at + 2].fill(0);
            at += 2;
        }
        *done = at as u32;
        Ok(())
    })
}

/// Add a directory entry at `at`; the place behind it, or `None` when it does
/// not fit. As `FspFileSystemAddDirInfo` does it.
fn put_entry(out: &mut [u8], at: usize, name: &str, info: FileInfo) -> Option<usize> {
    const HEAD: usize = std::mem::size_of::<DirInfo>();
    let name: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let size = HEAD + name.len();
    let next = at + size.next_multiple_of(8);
    let room = out.get_mut(at..next)?;
    room.fill(0);
    let head = DirInfo {
        size: size as u16,
        info,
        padding: [0; 24],
    };
    // SAFETY: `room` has at least HEAD bytes; it need not be aligned.
    unsafe { room.as_mut_ptr().cast::<DirInfo>().write_unaligned(head) };
    room[HEAD..size].copy_from_slice(&name);
    Some(next)
}

#[link(name = "advapi32")]
extern "system" {
    fn RegGetValueW(
        key: isize,
        sub: *const u16,
        value: *const u16,
        flags: u32,
        kind: *mut u32,
        data: *mut c_void,
        size: *mut u32,
    ) -> i32;
    fn OpenProcessToken(process: *mut c_void, access: u32, token: *mut *mut c_void) -> i32;
    fn GetTokenInformation(
        token: *mut c_void,
        class: u32,
        info: *mut c_void,
        len: u32,
        needed: *mut u32,
    ) -> i32;
    fn ConvertSidToStringSidW(sid: *const c_void, out: *mut *mut u16) -> i32;
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        text: *const u16,
        revision: u32,
        out: *mut *mut c_void,
        size: *mut u32,
    ) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn GetCurrentProcess() -> *mut c_void;
    fn CloseHandle(h: *mut c_void) -> i32;
    fn LocalFree(p: *mut c_void) -> *mut c_void;
    fn LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
    fn GetProcAddress(module: *mut c_void, name: *const u8) -> *const c_void;
}

/// The library, as its installer registered it.
fn dll() -> Option<PathBuf> {
    const LOCAL_MACHINE: isize = 0x8000_0002u32 as i32 as isize;
    const STRING_FROM_32_BIT_VIEW: u32 = 0x2 | 0x0002_0000;
    let mut buf = [0u16; 1024];
    let mut size = std::mem::size_of_val(&buf) as u32;
    // SAFETY: the buffer is as large as `size` says, and the result ends in
    // a zero.
    let r = unsafe {
        RegGetValueW(
            LOCAL_MACHINE,
            wide("SOFTWARE\\WinFsp").as_ptr(),
            wide("InstallDir").as_ptr(),
            STRING_FROM_32_BIT_VIEW,
            null_mut(),
            buf.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if r != 0 {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0)?;
    let name = if cfg!(target_arch = "aarch64") {
        "winfsp-a64.dll"
    } else if cfg!(target_arch = "x86") {
        "winfsp-x86.dll"
    } else {
        "winfsp-x64.dll"
    };
    let p = PathBuf::from(OsString::from_wide(&buf[..end]))
        .join("bin")
        .join(name);
    p.is_file().then_some(p)
}

/// Whether images can be mounted; if not, what is missing.
pub fn available() -> std::result::Result<(), &'static str> {
    dll().map(|_| ()).ok_or(MISSING)
}

type CreateFn = unsafe extern "C" fn(
    *const u16,
    *const VolumeParams,
    *const Interface,
    *mut *mut FileSystem,
) -> Status;
type SetPointFn = unsafe extern "C" fn(Fs, *const u16) -> Status;
type PointFn = unsafe extern "C" fn(Fs) -> *const u16;
type StartFn = unsafe extern "C" fn(Fs, u32) -> Status;
type EndFn = unsafe extern "C" fn(Fs);

struct Api {
    create: CreateFn,
    set_mount_point: SetPointFn,
    mount_point: PointFn,
    start: StartFn,
    stop: EndFn,
    delete: EndFn,
}

impl Api {
    fn load() -> Result<Api> {
        let path = dll().ok_or_else(|| Error::other(MISSING))?;
        // Its own folder and System32 only.
        const SEARCH: u32 = 0x100 | 0x800;
        // SAFETY: a full path to the library its installer registered, which
        // stays loaded. The types below are those of `winfsp.h`.
        unsafe {
            let module = LoadLibraryExW(wide(&path).as_ptr(), null_mut(), SEARCH);
            if module.is_null() {
                let e = std::io::Error::last_os_error();
                return Err(Error::other(format!("cannot load {}: {e}", path.display())));
            }
            let get = |name: &str| {
                let p = GetProcAddress(module, format!("{name}\0").as_ptr());
                if p.is_null() {
                    return Err(Error::other(format!(
                        "this WinFsp is too old: it has no {name}. Install the current one"
                    )));
                }
                Ok(p)
            };
            use std::mem::transmute;
            Ok(Api {
                create: transmute::<*const c_void, CreateFn>(get("FspFileSystemCreate")?),
                set_mount_point: transmute::<*const c_void, SetPointFn>(get(
                    "FspFileSystemSetMountPoint",
                )?),
                mount_point: transmute::<*const c_void, PointFn>(get("FspFileSystemMountPointF")?),
                start: transmute::<*const c_void, StartFn>(get("FspFileSystemStartDispatcher")?),
                stop: transmute::<*const c_void, EndFn>(get("FspFileSystemStopDispatcher")?),
                delete: transmute::<*const c_void, EndFn>(get("FspFileSystemDelete")?),
            })
        }
    }
}

/// Reading for this user, the administrators and the system; nobody else,
/// since the image may have been encrypted for a reason.
fn security() -> Result<Vec<u8>> {
    let last = || Error::Io2(std::io::Error::last_os_error());
    // SAFETY: buffers are as large as the calls are told, and what the
    // system allocated is copied before it is freed.
    unsafe {
        const QUERY: u32 = 8;
        const TOKEN_USER: u32 = 1;
        let mut token = null_mut();
        if OpenProcessToken(GetCurrentProcess(), QUERY, &mut token) == 0 {
            return Err(last());
        }
        let mut user = [0u64; 32];
        let mut n = 0;
        let ok = GetTokenInformation(
            token,
            TOKEN_USER,
            user.as_mut_ptr().cast(),
            std::mem::size_of_val(&user) as u32,
            &mut n,
        );
        let failed = (ok == 0).then(last);
        CloseHandle(token);
        if let Some(e) = failed {
            return Err(e);
        }
        // TOKEN_USER begins with a pointer to the SID.
        let sid = *user.as_ptr().cast::<*const c_void>();
        let mut p = null_mut();
        if ConvertSidToStringSidW(sid, &mut p) == 0 {
            return Err(last());
        }
        let sid = text(p).unwrap_or_default();
        LocalFree(p.cast());
        let sddl =
            format!("O:{sid}G:{sid}D:P(A;;0x1200a9;;;SY)(A;;0x1200a9;;;BA)(A;;0x1200a9;;;{sid})");
        let mut sd = null_mut();
        let mut size = 0;
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide(sddl).as_ptr(),
            1,
            &mut sd,
            &mut size,
        ) == 0
        {
            return Err(last());
        }
        let out = std::slice::from_raw_parts(sd.cast::<u8>(), size as usize).to_vec();
        LocalFree(sd);
        Ok(out)
    }
}

fn params(files: &Browser) -> VolumeParams {
    let info = files.info();
    let id = blake3::hash(info.image_id.as_bytes());
    let mut p = VolumeParams {
        version: std::mem::size_of::<VolumeParams>() as u16,
        sector_size: 4096,
        sectors_per_unit: 1,
        max_component: 255,
        created: file_time(info.created),
        serial: u32::from_le_bytes(id.as_bytes()[..4].try_into().expect("four bytes")),
        transact_timeout: 0,
        irp_timeout: 0,
        irp_capacity: 0,
        // Nothing ever changes.
        file_info_timeout: u32::MAX,
        flags: CASE_PRESERVED | UNICODE | PERSISTENT_ACLS | READ_ONLY | CLEANUP_WHEN_MODIFIED,
        prefix: [0; 192],
        fs_name: [0; 16],
        more_valid: 0,
        more: [0; 7],
        reserved: [0; 2],
    };
    for (to, c) in p.fs_name[..15].iter_mut().zip("dsnap".encode_utf16()) {
        *to = c;
    }
    p
}

fn shared(files: Browser, label: &str) -> Result<Box<Shared>> {
    Ok(Box::new(Shared {
        files,
        paths: Paths::default(),
        label: label.encode_utf16().take(32).collect(),
        security: security()?,
    }))
}

/// How WinFsp has to be told a mount point. A drive letter made by an
/// elevated process belongs to its logon session alone, and the Explorer
/// would not show it; through the mount manager it is there for everybody.
fn wanted_point(point: Option<&str>, elevated: bool) -> Result<Option<String>> {
    let free = || {
        ('D'..='Z')
            .rev()
            .find(|c| !Path::new(&format!("{c}:\\")).exists() && !in_use(*c))
            .ok_or_else(|| Error::other("no drive letter is free"))
    };
    let Some(p) = point else {
        return Ok(if elevated {
            Some(format!("\\\\.\\{}:", free()?))
        } else {
            None
        });
    };
    let letter = p.trim_end_matches('\\');
    let b = letter.as_bytes();
    if b.len() == 2 && b[1] == b':' && b[0].is_ascii_alphabetic() {
        let letter = letter.to_ascii_uppercase();
        if in_use(letter.as_bytes()[0] as char) {
            return Err(Error::other(format!("{letter} is in use already")));
        }
        return Ok(Some(if elevated {
            format!("\\\\.\\{letter}")
        } else {
            letter
        }));
    }
    let dir = Path::new(p);
    if dir.exists() {
        // WinFsp makes the folder itself and removes it afterwards.
        return Err(Error::other(format!(
            "{p} exists already. Give a free drive letter such as `X:`, or a folder that does \
             not exist yet"
        )));
    }
    let full = std::env::current_dir()?.join(dir);
    Ok(Some(full.display().to_string()))
}

fn in_use(letter: char) -> bool {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetLogicalDrives() -> u32;
    }
    // SAFETY: takes nothing and returns a bit mask.
    let mask = unsafe { GetLogicalDrives() };
    mask & (1 << (letter.to_ascii_uppercase() as u8 - b'A')) != 0
}

/// A mounted image; dropping it takes it away again.
pub struct Mounted {
    api: Api,
    fs: Fs,
    point: PathBuf,
    files: Browser,
    // Used by the callbacks until `fs` is gone.
    _shared: Box<Shared>,
}

// SAFETY: WinFsp's functions may be called from any thread, and `Shared` is
// used from several anyway.
unsafe impl Send for Mounted {}

impl Mounted {
    pub fn point(&self) -> &Path {
        &self.point
    }

    pub fn files(&self) -> &Browser {
        &self.files
    }

    pub fn is_alive(&self) -> bool {
        true
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        // SAFETY: `fs` was started and is not used afterwards.
        unsafe {
            (self.api.stop)(self.fs);
            (self.api.delete)(self.fs);
        }
    }
}

/// Show the files of an image as a drive. `point` is a drive letter (`X:`) or
/// a folder that does not exist yet; without it, a free letter is taken.
pub fn mount(
    img: ImageReader,
    partition: Option<u32>,
    point: Option<&Path>,
    report: Report,
) -> Result<Mounted> {
    let api = Api::load()?;
    let label = img
        .path()
        .file_stem()
        .map_or_else(|| "dsnap".into(), |s| s.to_string_lossy().into_owned());
    let elevated = platform::is_elevated();
    let wanted = wanted_point(point.map(|p| p.to_string_lossy()).as_deref(), elevated)?;
    let files = Browser::open(img, partition, report)?;
    let shared = shared(files.clone(), &label)?;

    let failed = |what: &str, s: Status| {
        Error::other(format!(
            "WinFsp could not {what} (status {:#010X})",
            s as u32
        ))
    };
    // SAFETY: `shared` outlives the file system, whose context it is.
    unsafe {
        let mut fs = null_mut();
        let s = (api.create)(
            wide("WinFsp.Disk").as_ptr(),
            &params(&files),
            &INTERFACE,
            &mut fs,
        );
        if s < 0 || fs.is_null() {
            return Err(failed("create a drive", s));
        }
        (*fs).user_context = (&*shared as *const Shared).cast_mut().cast();
        let name = wanted.as_deref().map(wide);
        let s = (api.set_mount_point)(fs, name.as_ref().map_or(null(), |n| n.as_ptr()));
        if s < 0 {
            (api.delete)(fs);
            let at = wanted.as_deref().unwrap_or("a free drive letter");
            return Err(failed(&format!("mount at {at}"), s));
        }
        let s = (api.start)(fs, 0);
        if s < 0 {
            (api.delete)(fs);
            return Err(failed("start the drive", s));
        }
        let point = text((api.mount_point)(fs)).unwrap_or_default();
        let point = point.strip_prefix("\\\\.\\").unwrap_or(&point);
        Ok(Mounted {
            api,
            fs,
            point: PathBuf::from(point),
            files,
            _shared: shared,
        })
    }
}

#[cfg(test)]
mod tests;

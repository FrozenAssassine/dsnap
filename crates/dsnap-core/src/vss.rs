//! Volume Shadow Copies on Windows.
//!
//! Imaging a volume that is being written to is the normal case — it is
//! usually the system volume — and reading it directly is not sound. The
//! cluster bitmap is read at the start and the data over the minutes or
//! hours that follow, so the image can contain a file system that never
//! existed at any single moment.
//!
//! The fix is the one Windows provides: ask the Volume Shadow Copy
//! Service for a frozen, point-in-time view of the volumes, image that, and
//! release it afterwards.
//!
//! This talks to the service the way a backup program is meant to: through
//! `IVssBackupComponents`, loaded from `VssApi.dll`. Three things follow
//! from that, and each was the point of doing it:
//!
//! * **One snapshot set.** Every volume of a disk is added to the same set,
//!   so they all show the same moment. The old route (WMI, one call per
//!   volume) could only take them one after another.
//! * **Writers take part.** SQL Server, Exchange, Active Directory and the
//!   rest are told to flush before the snapshot, so what is imaged is
//!   application-consistent and not merely crash-consistent. If a writer
//!   stands in the way, the snapshot is retried without writers and the
//!   caller is told.
//! * **Nothing is left behind on a normal end.** The context is
//!   `VSS_CTX_BACKUP`: the copies are not persistent, and only this
//!   process's own set is deleted. After a hard kill Windows removes them
//!   itself, but not at once (371 s in one measured run; not documented).
//!
//! `IVssBackupComponents` is a C++ interface that no binding crate wraps,
//! so its vtable is declared here by hand. The slot numbers below were not
//! counted by eye: they were read out of the compiled vtable of the
//! Windows SDK header (`dsnap-test/vss-probe`), and a test pins them.

#![cfg(windows)]
// Win32 and COM names are kept in their platform spelling so they can be
// checked against the SDK headers at a glance.
#![allow(non_snake_case, non_camel_case_types, clippy::upper_case_acronyms)]

use crate::error::{Error, Result};
pub use crate::livedisk::Writers;
use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------
// COM plumbing
// ---------------------------------------------------------------------

type HRESULT = i32;
type HMODULE = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
struct GUID {
    d1: u32,
    d2: u16,
    d3: u16,
    d4: [u8; 8],
}

const GUID_NULL: GUID = GUID {
    d1: 0,
    d2: 0,
    d3: 0,
    d4: [0; 8],
};

impl GUID {
    fn braced(&self) -> String {
        format!(
            "{{{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
            self.d1,
            self.d2,
            self.d3,
            self.d4[0],
            self.d4[1],
            self.d4[2],
            self.d4[3],
            self.d4[4],
            self.d4[5],
            self.d4[6],
            self.d4[7]
        )
    }
}

/// `VSS_SNAPSHOT_PROP` from `vss.h`. Offsets are checked against the
/// compiler's in a test.
#[repr(C)]
struct VssSnapshotProp {
    snapshot_id: GUID,
    snapshot_set_id: GUID,
    snapshots_count: i32,
    device_object: *mut u16,
    original_volume_name: *mut u16,
    originating_machine: *mut u16,
    service_machine: *mut u16,
    exposed_name: *mut u16,
    exposed_path: *mut u16,
    provider_id: GUID,
    snapshot_attributes: i32,
    creation_timestamp: i64,
    status: i32,
}

/// An interface pointer: the first word of the object is its vtable.
#[repr(C)]
struct Com {
    vtbl: *const *const c_void,
}

/// Vtable slots of `IVssBackupComponents`: three from `IUnknown`, then the
/// methods in header order.
mod slot {
    pub const RELEASE: usize = 2;
    pub const INITIALIZE_FOR_BACKUP: usize = 5;
    pub const SET_BACKUP_STATE: usize = 6;
    pub const GATHER_WRITER_METADATA: usize = 9;
    pub const PREPARE_FOR_BACKUP: usize = 14;
    pub const ABORT_BACKUP: usize = 15;
    pub const GATHER_WRITER_STATUS: usize = 16;
    pub const GET_WRITER_STATUS_COUNT: usize = 17;
    pub const FREE_WRITER_STATUS: usize = 18;
    pub const GET_WRITER_STATUS: usize = 19;
    pub const BACKUP_COMPLETE: usize = 27;
    pub const SET_CONTEXT: usize = 35;
    pub const START_SNAPSHOT_SET: usize = 36;
    pub const ADD_TO_SNAPSHOT_SET: usize = 37;
    pub const DO_SNAPSHOT_SET: usize = 38;
    pub const DELETE_SNAPSHOTS: usize = 39;
    pub const GET_SNAPSHOT_PROPERTIES: usize = 42;
    pub const IS_VOLUME_SUPPORTED: usize = 44;
    // IVssAsync
    pub const ASYNC_CANCEL: usize = 3;
    pub const ASYNC_WAIT: usize = 4;
    pub const ASYNC_QUERY_STATUS: usize = 5;
}

// Values from vss.h.
const VSS_CTX_BACKUP: i32 = 0;
/// Non-persistent and without writers.
const VSS_CTX_FILE_SHARE_BACKUP: i32 = 16;
const VSS_BT_COPY: i32 = 5;
const VSS_OBJECT_SNAPSHOT_SET: i32 = 2;
/// `VSS_WRITER_STATE` values from here on are the `FAILED_AT_...` ones.
const VSS_WS_FAILED_AT_IDENTIFY: i32 = 6;

// HRESULTs, from vsserror.h and winerror.h.
const S_OK: u32 = 0;
const VSS_S_ASYNC_PENDING: u32 = 0x0004_2309;
const VSS_S_ASYNC_FINISHED: u32 = 0x0004_230A;
const VSS_S_ASYNC_CANCELLED: u32 = 0x0004_230B;
const E_ACCESSDENIED: u32 = 0x8007_0005;
const REGDB_E_CLASSNOTREG: u32 = 0x8004_0154;
const VSS_E_VOLUME_NOT_SUPPORTED: u32 = 0x8004_230C;
const VSS_E_VOLUME_NOT_SUPPORTED_BY_PROVIDER: u32 = 0x8004_230E;

const COINIT_MULTITHREADED: u32 = 0;
const RPC_C_AUTHN_LEVEL_PKT_PRIVACY: u32 = 6;
const RPC_C_IMP_LEVEL_IMPERSONATE: u32 = 3;
const EOAC_NONE: u32 = 0;

const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x800;

#[link(name = "oleaut32")]
extern "system" {
    fn SysFreeString(s: *mut u16);
}

#[link(name = "ole32")]
extern "system" {
    fn CoInitializeEx(reserved: *mut c_void, flags: u32) -> HRESULT;
    fn CoUninitialize();
    fn CoInitializeSecurity(
        sec_desc: *mut c_void,
        auth_svc_count: i32,
        auth_svc: *mut c_void,
        reserved: *mut c_void,
        authn_level: u32,
        imp_level: u32,
        auth_list: *mut c_void,
        capabilities: u32,
        reserved3: *mut c_void,
    ) -> HRESULT;
}

#[link(name = "kernel32")]
extern "system" {
    fn LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> HMODULE;
    fn GetProcAddress(module: HMODULE, name: *const u8) -> *const c_void;
}

fn wide(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

unsafe fn wide_ptr_to_string(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut n = 0;
    while *p.add(n) != 0 {
        n += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(p, n))
}

/// Call method `slot` of the COM object `obj`.
///
/// The signature is written at each call site, which is where it has to be
/// compared with the header.
macro_rules! vcall {
    ($obj:expr, $slot:expr, fn($($t:ty),*) -> $r:ty, $($a:expr),*) => {{
        let obj: *mut Com = $obj;
        let f: extern "system" fn(*mut Com $(, $t)*) -> $r =
            std::mem::transmute(*(*obj).vtbl.add($slot));
        f(obj $(, $a)*)
    }};
}

type CreateFn = unsafe extern "system" fn(*mut *mut Com) -> HRESULT;
type FreePropsFn = unsafe extern "system" fn(*mut VssSnapshotProp);

struct VssApi {
    create: CreateFn,
    free_props: FreePropsFn,
}

fn vss_api() -> std::result::Result<&'static VssApi, CreateFailure> {
    static API: std::sync::OnceLock<std::result::Result<VssApi, String>> =
        std::sync::OnceLock::new();
    API.get_or_init(|| {
        // SAFETY: plain library loading and symbol lookup; the names are
        // NUL-terminated and the function types are those of vsbackup.h.
        unsafe {
            // From System32 only: dsnap runs elevated, and the plain search
            // order would take a VssApi.dll from the program's own folder.
            let m = LoadLibraryExW(
                wide("VssApi.dll").as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            );
            if m.is_null() {
                return Err("VssApi.dll is not available on this system".to_string());
            }
            let create = GetProcAddress(m, c"CreateVssBackupComponentsInternal".as_ptr().cast());
            let free = GetProcAddress(m, c"VssFreeSnapshotProperties".as_ptr().cast());
            if create.is_null() || free.is_null() {
                return Err("VssApi.dll does not have the shadow copy entry points".to_string());
            }
            Ok(VssApi {
                create: std::mem::transmute::<*const c_void, CreateFn>(create),
                free_props: std::mem::transmute::<*const c_void, FreePropsFn>(free),
            })
        }
    })
    .as_ref()
    .map_err(|m| CreateFailure::plain(m.clone()))
}

/// What `CoInitializeSecurity` said, the one time it was called.
static SECURITY_HR: std::sync::OnceLock<u32> = std::sync::OnceLock::new();

/// Initialise COM for the thread, and its security once per process.
struct ComScope;

impl ComScope {
    fn enter() -> std::result::Result<ComScope, CreateFailure> {
        // SAFETY: standard COM start-up on the calling thread.
        let hr = unsafe { CoInitializeEx(std::ptr::null_mut(), COINIT_MULTITHREADED) } as u32;
        if hr != S_OK && hr != 1 {
            return Err(CreateFailure::hr("start COM", hr));
        }
        // A requester has to do this before its first VSS call. If the
        // process already has (RPC_E_TOO_LATE), VSS may still work, so the
        // result is only kept for the text of a later error.
        SECURITY_HR.get_or_init(|| {
            // SAFETY: all-default arguments, as the VSS samples pass them.
            let hr = unsafe {
                CoInitializeSecurity(
                    std::ptr::null_mut(),
                    -1,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    RPC_C_AUTHN_LEVEL_PKT_PRIVACY,
                    RPC_C_IMP_LEVEL_IMPERSONATE,
                    std::ptr::null_mut(),
                    EOAC_NONE,
                    std::ptr::null_mut(),
                )
            };
            hr as u32
        });
        Ok(ComScope)
    }
}

impl Drop for ComScope {
    fn drop(&mut self) {
        // SAFETY: balances the CoInitializeEx in `enter`.
        unsafe { CoUninitialize() };
    }
}

/// Wait for an `IVssAsync` to finish, then release it.
///
/// `Wait` returning says nothing about success; `QueryStatus` does.
fn finish_async(p: *mut Com, limit: Duration) -> std::result::Result<(), u32> {
    if p.is_null() {
        return Err(0x8000_4003); // E_POINTER
    }
    let started = Instant::now();
    let result: std::result::Result<(), u32>;
    // SAFETY: `p` is a live IVssAsync; the signatures are those of vss.h.
    unsafe {
        loop {
            let _ = vcall!(p, slot::ASYNC_WAIT, fn(u32) -> HRESULT, 500);
            let mut status: HRESULT = 0;
            let mut reserved: i32 = 0;
            let hr = vcall!(
                p,
                slot::ASYNC_QUERY_STATUS,
                fn(*mut HRESULT, *mut i32) -> HRESULT,
                &mut status,
                &mut reserved
            ) as u32;
            if hr != S_OK {
                result = Err(hr);
                break;
            }
            match status as u32 {
                VSS_S_ASYNC_FINISHED => {
                    result = Ok(());
                    break;
                }
                VSS_S_ASYNC_PENDING => {
                    if started.elapsed() > limit {
                        let _ = vcall!(p, slot::ASYNC_CANCEL, fn() -> HRESULT,);
                        result = Err(VSS_S_ASYNC_PENDING);
                        break;
                    }
                }
                VSS_S_ASYNC_CANCELLED => {
                    result = Err(VSS_S_ASYNC_CANCELLED);
                    break;
                }
                other => {
                    result = Err(other);
                    break;
                }
            }
        }
        let _ = vcall!(p, slot::RELEASE, fn() -> u32,);
    }
    result
}

/// An `IVssBackupComponents`, released when dropped.
struct Components(*mut Com);

impl Components {
    fn new() -> std::result::Result<Components, CreateFailure> {
        let api = vss_api()?;
        let mut p: *mut Com = std::ptr::null_mut();
        // SAFETY: `create` is CreateVssBackupComponentsInternal.
        let hr = unsafe { (api.create)(&mut p) } as u32;
        if hr != S_OK || p.is_null() {
            return Err(CreateFailure::hr(
                "start the shadow copy service client",
                hr,
            ));
        }
        Ok(Components(p))
    }
}

impl Drop for Components {
    fn drop(&mut self) {
        // SAFETY: the pointer came from the factory and is released once.
        unsafe { vcall!(self.0, slot::RELEASE, fn() -> u32,) };
    }
}

/// How long a single asynchronous step may take before it is given up.
/// Writers freeze for seconds, and a provider may need minutes on a busy
/// volume, but not an hour.
const STEP_LIMIT: Duration = Duration::from_secs(30 * 60);

// ---------------------------------------------------------------------
// Failures
// ---------------------------------------------------------------------

/// Why a shadow copy could not be made.
#[derive(Debug, Clone)]
pub struct CreateFailure {
    /// The `HRESULT`, when the service produced one.
    pub code: Option<u32>,
    pub message: String,
    /// The volume the failure is about, when it is about one.
    pub volume: Option<String>,
}

impl CreateFailure {
    fn plain(message: String) -> Self {
        CreateFailure {
            code: None,
            message,
            volume: None,
        }
    }

    fn hr(stage: &str, hr: u32) -> Self {
        let security = match SECURITY_HR.get() {
            Some(&s) if s != S_OK => format!(" [COM security setup returned {s:#010X}]"),
            _ => String::new(),
        };
        CreateFailure {
            code: Some(hr),
            message: format!("could not {stage}: {}{security}", describe_hresult(hr)),
            volume: None,
        }
    }

    /// True when the volume simply cannot be snapshotted, which is the one
    /// case where reading it directly is a reasonable fallback.
    pub fn volume_unsupported(&self) -> bool {
        matches!(
            self.code,
            Some(VSS_E_VOLUME_NOT_SUPPORTED) | Some(VSS_E_VOLUME_NOT_SUPPORTED_BY_PROVIDER)
        )
    }

    /// True when a writer (an application taking part in the snapshot) is
    /// the reason, so a snapshot without writers has a chance.
    pub fn writer_trouble(&self) -> bool {
        matches!(
            self.code,
            Some(0x8004_2313)   // flush writes timeout
                | Some(0x8004_2314) // hold writes timeout
                | Some(0x8004_2315) // unexpected writer error
                | Some(0x8004_2318) // writer infrastructure
                | Some(0x8004_2319) // writer not responding
                | Some(0x8004_2328) // transaction freeze timeout
                | Some(0x8004_2329) // transaction thaw timeout
                | Some(0x8004_2336) // partial failure
                | Some(0x8004_23F0..=0x8004_23F4) // writer errors
        )
    }
}

impl std::fmt::Display for CreateFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// Say what an `HRESULT` from the shadow copy service means.
///
/// The names and numbers are those of `vsserror.h`; anything not listed is
/// reported as its number rather than guessed at.
pub fn describe_hresult(hr: u32) -> String {
    let text = match hr {
        E_ACCESSDENIED => format!(
            "access denied. Creating a shadow copy needs Administrator rights: {}, \
             or pass --no-vss to read the volume directly",
            crate::platform::ELEVATION_HINT
        ),
        REGDB_E_CLASSNOTREG => "the shadow copy service is not registered".into(),
        0x8007_000E => "out of memory".into(),
        0x8007_0057 => "invalid argument".into(),
        0x8004_2301 => "the shadow copy service is in the wrong state for this call".into(),
        0x8004_2302 => "unexpected error in the shadow copy service".into(),
        0x8004_2304 => "the shadow copy provider is not registered".into(),
        0x8004_2306 => "a shadow copy provider vetoed the operation".into(),
        0x8004_2308 => "the volume was not found".into(),
        VSS_E_VOLUME_NOT_SUPPORTED => {
            "the volume is not supported by the shadow copy service".into()
        }
        VSS_E_VOLUME_NOT_SUPPORTED_BY_PROVIDER => {
            "the volume is not supported by the shadow copy provider (FAT, exFAT, \
             and locked BitLocker volumes have none)"
                .into()
        }
        0x8004_230F => "the shadow copy provider failed".into(),
        0x8004_2312 => {
            "the maximum number of volumes in one shadow copy set has been reached".into()
        }
        0x8004_2313 | 0x8004_2314 => {
            "an application did not flush its writes in time (a VSS writer timed out)".into()
        }
        0x8004_2315 => "a VSS writer reported an unexpected error".into(),
        0x8004_2316 => "another shadow copy operation is already in progress".into(),
        0x8004_2317 => "the maximum number of shadow copies has been reached".into(),
        0x8004_2318 | 0x8004_2319 => "a VSS writer is not responding".into(),
        0x8004_231B => "the shadow copy context is not supported here".into(),
        0x8004_231D => "the volume is in use".into(),
        0x8004_231F => "there is not enough free space for the shadow copy storage".into(),
        0x8004_2328 | 0x8004_2329 => "the file system freeze or thaw timed out".into(),
        0x8004_232F => "the operation is not supported".into(),
        0x8004_2336 => "some VSS writers failed".into(),
        0x8004_23F0..=0x8004_23F4 => "a VSS writer failed the snapshot".into(),
        VSS_S_ASYNC_PENDING => "the operation did not finish in time".into(),
        VSS_S_ASYNC_CANCELLED => "the operation was cancelled".into(),
        other => format!("the shadow copy service returned {other:#010X}"),
    };
    format!("{text} (0x{hr:08X})")
}

// ---------------------------------------------------------------------
// The public handles
// ---------------------------------------------------------------------

/// One volume of a snapshot set.
#[derive(Debug, Clone)]
pub struct SetVolume {
    /// The volume as the caller named it.
    pub name: String,
    /// `\\?\Volume{...}\`
    pub guid_path: String,
    /// The `\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopyN` path to read.
    pub device: String,
    /// The id of this volume's snapshot, in braces.
    pub id: String,
}

enum Cmd {
    Release(Option<Sender<String>>),
}

/// The state shared by every [`ShadowCopy`] of a set. The last one to go
/// releases the set.
struct SetGuard {
    tx: Mutex<Option<Sender<Cmd>>>,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl SetGuard {
    fn release(&self, report: bool) -> Option<String> {
        let tx = self.tx.lock().ok()?.take()?;
        let (rtx, rrx) = mpsc::channel();
        let _ = tx.send(Cmd::Release(report.then_some(rtx)));
        if let Some(j) = self.join.lock().ok().and_then(|mut j| j.take()) {
            let _ = j.join();
        }
        rrx.try_recv().ok()
    }
}

impl Drop for SetGuard {
    fn drop(&mut self) {
        // Leaving shadow copies behind eats the user's disk space, so this
        // runs even when the backup failed or was cancelled. (And if the
        // process dies before it gets here, Windows deletes the copies
        // eventually, after minutes.)
        let _ = self.release(false);
    }
}

/// What the VSS writers reported after the snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WriterReport {
    pub total: u32,
    /// One line per writer that failed.
    pub failed: Vec<String>,
}

/// Whether a writer's state and result say it failed.
fn writer_failed(state: i32, result: i32) -> bool {
    state >= VSS_WS_FAILED_AT_IDENTIFY || result < 0
}

/// A set of shadow copies taken at one moment.
pub struct SnapshotSet {
    guard: Arc<SetGuard>,
    set_id: String,
    volumes: Vec<SetVolume>,
    /// Whether VSS writers took part.
    pub writers: bool,
    /// Why the writers were left out, when they were.
    pub writer_note: Option<String>,
    /// What the writers said, when they took part and could be asked.
    pub writer_report: Option<WriterReport>,
}

impl SnapshotSet {
    pub fn set_id(&self) -> &str {
        &self.set_id
    }

    /// What the user should be told about the applications' part in this.
    pub fn writer_notes(&self) -> Vec<String> {
        writer_notes(
            self.writer_note.as_deref(),
            self.writers,
            self.writer_report.as_ref(),
        )
    }

    pub fn volumes(&self) -> &[SetVolume] {
        &self.volumes
    }

    /// One handle per volume, in the order they were asked for. Each keeps
    /// the whole set alive; it is released when the last one is dropped.
    pub fn copies(&self) -> Vec<ShadowCopy> {
        self.volumes
            .iter()
            .map(|v| ShadowCopy {
                guard: self.guard.clone(),
                device: v.device.clone(),
                id: v.id.clone(),
                set_id: self.set_id.clone(),
            })
            .collect()
    }

    /// Release the set now, reporting what went wrong, if anything.
    pub fn release(self) -> Result<()> {
        match self.guard.release(true) {
            Some(msg) if !msg.is_empty() => Err(Error::other(msg)),
            _ => Ok(()),
        }
    }
}

/// A live shadow copy of one volume. Dropping the last copy of a set
/// releases the set.
pub struct ShadowCopy {
    guard: Arc<SetGuard>,
    id: String,
    set_id: String,
    /// The `\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopyN` path to read.
    device: String,
}

impl ShadowCopy {
    /// The raw path to image.
    pub fn device_path(&self) -> &str {
        &self.device
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    /// The id of the set this copy belongs to. Copies with the same one
    /// show the same moment.
    pub fn set_id(&self) -> &str {
        &self.set_id
    }

    /// Release the copy, reporting any failure. Only the last copy of a
    /// set has anything to release.
    pub fn release(self) -> Result<()> {
        if Arc::strong_count(&self.guard) > 1 {
            return Ok(());
        }
        match self.guard.release(true) {
            Some(msg) if !msg.is_empty() => Err(Error::other(msg)),
            _ => Ok(()),
        }
    }
}

fn writer_notes(
    fallback: Option<&str>,
    writers: bool,
    report: Option<&WriterReport>,
) -> Vec<String> {
    let mut out: Vec<String> = fallback.map(str::to_string).into_iter().collect();
    if !writers {
        out.push(
            "no application took part in the snapshot (VSS writers were off), so databases \
             and the like are as consistent as after a power cut, not more"
                .to_string(),
        );
        return out;
    }
    match report {
        None => out.push("the status of the VSS writers could not be read".to_string()),
        Some(r) => {
            out.push(format!(
                "{} VSS writers took part in the snapshot, {} reported a failure",
                r.total,
                r.failed.len()
            ));
            out.extend(r.failed.iter().map(|f| {
                format!("VSS writer {f}: that application's data may be inconsistent in this image")
            }));
        }
    }
    out
}

// ---------------------------------------------------------------------
// Asking the service
// ---------------------------------------------------------------------

/// Turn what the caller named (`P:`, a mounted folder, a GUID path) into
/// the GUID path the service wants.
fn guid_path_of(name: &str) -> std::result::Result<String, CreateFailure> {
    crate::platform::volume_guid_path(name).ok_or_else(|| CreateFailure {
        code: None,
        message: format!("{name} is not a volume that can have a shadow copy"),
        volume: Some(name.to_string()),
    })
}

/// What an answer of `IsVolumeSupported` means: supported, not supported, or
/// an error. Only the two "not supported" codes and a plain "no" count as
/// the latter; anything else (access denied, service trouble) must stop the
/// backup rather than let a volume be read straight from the disk.
fn classify_support(hr: u32, yes: bool) -> std::result::Result<bool, u32> {
    match hr {
        S_OK => Ok(yes),
        VSS_E_VOLUME_NOT_SUPPORTED | VSS_E_VOLUME_NOT_SUPPORTED_BY_PROVIDER => Ok(false),
        other => Err(other),
    }
}

/// Which of these volumes dsnap can take shadow copies of.
///
/// FAT and exFAT volumes are ruled out by their file system without asking
/// the service (see [`fat_refusal`]); locked BitLocker volumes and others the
/// service refuses. This does not need Administrator rights beyond what creating a
/// copy needs, and it creates nothing.
pub fn supported(volumes: &[String]) -> std::result::Result<Vec<bool>, CreateFailure> {
    let guids = volumes
        .iter()
        .map(|v| guid_path_of(v))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    // COM wants its own thread state; a short-lived thread keeps whatever
    // the caller's thread is doing out of it.
    std::thread::spawn(move || -> std::result::Result<Vec<bool>, CreateFailure> {
        let _com = ComScope::enter()?;
        let comp = Components::new()?;
        // SAFETY: `comp.0` is a live IVssBackupComponents; signatures from
        // vsbackup.h.
        unsafe {
            let hr = vcall!(
                comp.0,
                slot::INITIALIZE_FOR_BACKUP,
                fn(*const u16) -> HRESULT,
                std::ptr::null()
            ) as u32;
            if hr != S_OK {
                return Err(CreateFailure::hr("start a shadow copy session", hr));
            }
            let mut out = Vec::with_capacity(guids.len());
            for g in &guids {
                let fs = crate::platform::file_system_of(g);
                if fat_refusal(g, fs.as_deref()).is_some() {
                    out.push(false);
                    continue;
                }
                let name = wide(g);
                let mut yes: i32 = 0;
                let hr = vcall!(
                    comp.0,
                    slot::IS_VOLUME_SUPPORTED,
                    fn(GUID, *const u16, *mut i32) -> HRESULT,
                    GUID_NULL,
                    name.as_ptr(),
                    &mut yes
                ) as u32;
                out.push(classify_support(hr, yes != 0).map_err(|e| {
                    let mut f =
                        CreateFailure::hr(&format!("ask whether {g} can have a shadow copy"), e);
                    f.volume = Some(g.clone());
                    f
                })?);
            }
            Ok(out)
        }
    })
    .join()
    .map_err(|_| CreateFailure::plain("the shadow copy check panicked".into()))?
}

/// Create one shadow copy of one volume. The second value is what the user
/// should be told about the writers.
pub fn create(
    volume: &str,
    writers: Writers,
) -> std::result::Result<(ShadowCopy, Vec<String>), CreateFailure> {
    let set = create_set(&[volume.to_string()], writers)?;
    let notes = set.writer_notes();
    let mut copies = set.copies();
    // The copy keeps the set alive.
    Ok((copies.remove(0), notes))
}

/// Create shadow copies of all these volumes at one moment.
///
/// Every volume must be one the service supports (see [`supported`]); the
/// set is all or nothing.
pub fn create_set(
    volumes: &[String],
    writers: Writers,
) -> std::result::Result<SnapshotSet, CreateFailure> {
    if volumes.is_empty() {
        return Err(CreateFailure::plain(
            "no volume was named for the shadow copy".into(),
        ));
    }
    let guids = volumes
        .iter()
        .map(|v| guid_path_of(v))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let names = volumes.to_vec();
    for (name, guid) in names.iter().zip(&guids) {
        let fs = crate::platform::file_system_of(guid);
        if let Some(refused) = fat_refusal(name, fs.as_deref()) {
            return Err(refused);
        }
    }

    type Ready = std::result::Result<Taken, CreateFailure>;
    let (ready_tx, ready_rx) = mpsc::channel::<Ready>();
    let (cmd_tx, cmd_rx) = mpsc::channel::<Cmd>();

    let join = std::thread::Builder::new()
        .name("vss".into())
        .spawn(move || worker(guids, writers, ready_tx, cmd_rx))
        .map_err(|e| CreateFailure::plain(format!("cannot start the shadow copy thread: {e}")))?;
    let guard = Arc::new(SetGuard {
        tx: Mutex::new(Some(cmd_tx)),
        join: Mutex::new(Some(join)),
    });

    let taken = ready_rx
        .recv()
        .map_err(|_| CreateFailure::plain("the shadow copy thread ended unexpectedly".into()))??;

    let volumes = taken
        .volumes
        .into_iter()
        .zip(names)
        .map(|((guid_path, device, id), name)| SetVolume {
            name,
            guid_path,
            device,
            id,
        })
        .collect();
    Ok(SnapshotSet {
        guard,
        set_id: taken.set_id,
        volumes,
        writers: taken.writers,
        writer_note: taken.writer_note,
        writer_report: taken.writer_report,
    })
}

/// `(guid path, device path, snapshot id)` of one volume.
type Snap = (String, String, String);

struct Taken {
    set_id: String,
    /// In the order asked for.
    volumes: Vec<Snap>,
    writers: bool,
    writer_note: Option<String>,
    writer_report: Option<WriterReport>,
}

/// A snapshot set held open by its thread.
struct Session {
    comp: Components,
    set_id: GUID,
    writers: bool,
}

fn worker(
    guids: Vec<String>,
    mode: Writers,
    ready: Sender<std::result::Result<Taken, CreateFailure>>,
    cmd: Receiver<Cmd>,
) {
    let _com = match ComScope::enter() {
        Ok(c) => c,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };

    let mut note = None;
    let first = match mode {
        Writers::Auto => take(&guids, true),
        Writers::Off => take(&guids, false),
    };
    let result = match first {
        Err(e) if mode == Writers::Auto && e.writer_trouble() => {
            note = Some(format!(
                "an application's VSS writer stopped the snapshot ({e}); it was taken \
                 without writers, so applications were not asked to flush first"
            ));
            take(&guids, false)
        }
        other => other,
    };

    let (session, vols) = match result {
        Ok(x) => x,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let writers = session.writers;
    let set_id = session.set_id.braced();
    let report_of_writers = if writers {
        writer_status(&session.comp)
    } else {
        None
    };
    if ready
        .send(Ok(Taken {
            set_id,
            volumes: vols,
            writers,
            writer_note: note,
            writer_report: report_of_writers,
        }))
        .is_err()
    {
        end(session);
        return;
    }

    // Hold the set open until it is released (or the owner is gone).
    let report = match cmd.recv() {
        Ok(Cmd::Release(r)) => r,
        Err(_) => None,
    };
    let problem = end(session);
    if let (Some(r), Some(p)) = (report, problem) {
        let _ = r.send(p);
    }
}

/// The requester steps between `SetBackupState` and reading the results.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    GatherWriterMetadata,
    StartSet,
    AddVolumes,
    PrepareForBackup,
    DoSet,
}

/// Without writers the two steps that talk to them must be left out:
/// `PrepareForBackup` otherwise fails with `VSS_E_BAD_STATE` (0x80042301).
/// Microsoft's VShadow sample guards them the same way.
fn steps(with_writers: bool) -> &'static [Step] {
    use Step::*;
    if with_writers {
        &[
            GatherWriterMetadata,
            StartSet,
            AddVolumes,
            PrepareForBackup,
            DoSet,
        ]
    } else {
        &[StartSet, AddVolumes, DoSet]
    }
}

/// Why dsnap takes no shadow copy of this volume, if it is FAT or exFAT.
///
/// The system provider does accept such volumes (their storage area then has
/// to be on an NTFS volume), but in the only run so far every set containing a
/// FAT32 volume failed for lack of storage, and one such volume takes the
/// whole set of a disk down with it. An EFI system partition is FAT32.
///
/// The error carries no HRESULT on purpose: it is not
/// [`CreateFailure::volume_unsupported`], so a mounted volume is not quietly
/// read directly.
fn fat_refusal(volume: &str, file_system: Option<&str>) -> Option<CreateFailure> {
    let fs = file_system?;
    crate::livedisk::is_fat_family(fs).then(|| {
        CreateFailure::plain(format!(
            "could not take a shadow copy of {volume}: dsnap takes none of a {fs} volume"
        ))
    })
}

/// Run the whole requester sequence.
fn take(
    guids: &[String],
    with_writers: bool,
) -> std::result::Result<(Session, Vec<Snap>), CreateFailure> {
    let api = vss_api()?;
    let comp = Components::new()?;
    let ctx = if with_writers {
        VSS_CTX_BACKUP
    } else {
        VSS_CTX_FILE_SHARE_BACKUP
    };
    let mut set_id = GUID_NULL;
    let mut snaps: Vec<GUID> = Vec::with_capacity(guids.len());

    // SAFETY: `comp.0` is a live IVssBackupComponents and every signature
    // below is that of vsbackup.h; strings are NUL-terminated and outlive
    // their calls.
    unsafe {
        let step = |hr: HRESULT, what: &str| -> std::result::Result<(), CreateFailure> {
            let hr = hr as u32;
            if hr == S_OK {
                Ok(())
            } else {
                Err(CreateFailure::hr(what, hr))
            }
        };
        step(
            vcall!(
                comp.0,
                slot::INITIALIZE_FOR_BACKUP,
                fn(*const u16) -> HRESULT,
                std::ptr::null()
            ),
            "start a shadow copy session",
        )?;
        step(
            vcall!(comp.0, slot::SET_CONTEXT, fn(i32) -> HRESULT, ctx),
            "choose the shadow copy context",
        )?;
        // A copy backup: it does not mark files as backed up and does not
        // truncate database logs, so it leaves other backup software alone.
        step(
            vcall!(
                comp.0,
                slot::SET_BACKUP_STATE,
                fn(bool, bool, i32, bool) -> HRESULT,
                false,
                false,
                VSS_BT_COPY,
                false
            ),
            "set the backup state",
        )?;
        for &current in steps(with_writers) {
            match current {
                Step::GatherWriterMetadata => {
                    let mut a: *mut Com = std::ptr::null_mut();
                    step(
                        vcall!(
                            comp.0,
                            slot::GATHER_WRITER_METADATA,
                            fn(*mut *mut Com) -> HRESULT,
                            &mut a
                        ),
                        "ask the VSS writers about themselves",
                    )?;
                    finish_async(a, STEP_LIMIT).map_err(|hr| {
                        CreateFailure::hr("ask the VSS writers about themselves", hr)
                    })?;
                }
                Step::StartSet => step(
                    vcall!(
                        comp.0,
                        slot::START_SNAPSHOT_SET,
                        fn(*mut GUID) -> HRESULT,
                        &mut set_id
                    ),
                    "start a shadow copy set",
                )?,
                Step::AddVolumes => {
                    for g in guids {
                        let name = wide(g);
                        let mut id = GUID_NULL;
                        let hr = vcall!(
                            comp.0,
                            slot::ADD_TO_SNAPSHOT_SET,
                            fn(*const u16, GUID, *mut GUID) -> HRESULT,
                            name.as_ptr(),
                            GUID_NULL,
                            &mut id
                        ) as u32;
                        if hr != S_OK {
                            let mut f =
                                CreateFailure::hr(&format!("add {g} to the shadow copy set"), hr);
                            f.volume = Some(g.clone());
                            abort(&comp);
                            return Err(f);
                        }
                        snaps.push(id);
                    }
                }
                Step::PrepareForBackup => {
                    let mut a: *mut Com = std::ptr::null_mut();
                    let hr = vcall!(
                        comp.0,
                        slot::PREPARE_FOR_BACKUP,
                        fn(*mut *mut Com) -> HRESULT,
                        &mut a
                    );
                    let what = "prepare the applications for the snapshot";
                    let r = step(hr, what).and_then(|_| {
                        finish_async(a, STEP_LIMIT).map_err(|hr| CreateFailure::hr(what, hr))
                    });
                    if let Err(e) = r {
                        abort(&comp);
                        return Err(e);
                    }
                }
                Step::DoSet => {
                    let mut a: *mut Com = std::ptr::null_mut();
                    let hr = vcall!(
                        comp.0,
                        slot::DO_SNAPSHOT_SET,
                        fn(*mut *mut Com) -> HRESULT,
                        &mut a
                    );
                    let what = "take the shadow copies";
                    let r = step(hr, what).and_then(|_| {
                        finish_async(a, STEP_LIMIT).map_err(|hr| CreateFailure::hr(what, hr))
                    });
                    if let Err(e) = r {
                        abort(&comp);
                        return Err(e);
                    }
                }
            }
        }

        let mut out = Vec::with_capacity(snaps.len());
        for (g, id) in guids.iter().zip(&snaps) {
            let mut prop: VssSnapshotProp = std::mem::zeroed();
            let hr = vcall!(
                comp.0,
                slot::GET_SNAPSHOT_PROPERTIES,
                fn(GUID, *mut VssSnapshotProp) -> HRESULT,
                *id,
                &mut prop
            ) as u32;
            if hr != S_OK {
                abort(&comp);
                return Err(CreateFailure::hr("read the shadow copy's properties", hr));
            }
            let device = wide_ptr_to_string(prop.device_object);
            (api.free_props)(&mut prop);
            if device.is_empty() {
                abort(&comp);
                return Err(CreateFailure::plain(format!(
                    "the shadow copy of {g} has no device path"
                )));
            }
            out.push((g.clone(), normalize_device(&device), id.braced()));
        }

        Ok((
            Session {
                comp,
                set_id,
                writers: with_writers,
            },
            out,
        ))
    }
}

/// The device path must be opened through GLOBALROOT.
fn normalize_device(device: &str) -> String {
    if device.starts_with(r"\\?\") {
        device.to_string()
    } else {
        format!(
            r"\\?\GLOBALROOT{}",
            device.trim_start_matches(r"\\?\GLOBALROOT")
        )
    }
}

/// Ask every writer how the snapshot went. A failed writer does not stop
/// the backup, it is reported. `None` when the status cannot be read.
fn writer_status(comp: &Components) -> Option<WriterReport> {
    // SAFETY: live object; signatures from vsbackup.h. The BSTR of each
    // writer is ours to free.
    unsafe {
        let mut a: *mut Com = std::ptr::null_mut();
        let hr = vcall!(
            comp.0,
            slot::GATHER_WRITER_STATUS,
            fn(*mut *mut Com) -> HRESULT,
            &mut a
        );
        if hr as u32 != S_OK || finish_async(a, STEP_LIMIT).is_err() {
            return None;
        }
        let mut count: u32 = 0;
        let hr = vcall!(
            comp.0,
            slot::GET_WRITER_STATUS_COUNT,
            fn(*mut u32) -> HRESULT,
            &mut count
        );
        if hr as u32 != S_OK {
            return None;
        }
        let mut report = WriterReport {
            total: count,
            failed: Vec::new(),
        };
        for i in 0..count {
            let (mut instance, mut writer) = (GUID_NULL, GUID_NULL);
            let mut name: *mut u16 = std::ptr::null_mut();
            let mut state: i32 = 0;
            let mut result: HRESULT = 0;
            let hr = vcall!(
                comp.0,
                slot::GET_WRITER_STATUS,
                fn(u32, *mut GUID, *mut GUID, *mut *mut u16, *mut i32, *mut HRESULT) -> HRESULT,
                i,
                &mut instance,
                &mut writer,
                &mut name,
                &mut state,
                &mut result
            );
            if hr as u32 != S_OK {
                report
                    .failed
                    .push(format!("number {i} (its status could not be read)"));
                continue;
            }
            let text = wide_ptr_to_string(name);
            SysFreeString(name);
            if writer_failed(state, result) {
                report.failed.push(format!(
                    "\"{text}\" failed (state {state}, {})",
                    describe_hresult(result as u32)
                ));
            }
        }
        let _ = vcall!(comp.0, slot::FREE_WRITER_STATUS, fn() -> HRESULT,);
        Some(report)
    }
}

fn abort(comp: &Components) {
    // SAFETY: live object, signature from vsbackup.h.
    unsafe { vcall!(comp.0, slot::ABORT_BACKUP, fn() -> HRESULT,) };
}

/// Finish a session: tell the writers, delete the set, release the object.
/// Returns what went wrong, if anything.
fn end(session: Session) -> Option<String> {
    let comp = &session.comp;
    // SAFETY: live object; signatures from vsbackup.h.
    unsafe {
        if session.writers {
            // Best effort: it tells the writers the backup is over. With no
            // components selected there is nothing for it to record, and a
            // complaint here changes nothing.
            let mut a: *mut Com = std::ptr::null_mut();
            let hr = vcall!(
                comp.0,
                slot::BACKUP_COMPLETE,
                fn(*mut *mut Com) -> HRESULT,
                &mut a
            );
            if hr as u32 == S_OK {
                let _ = finish_async(a, Duration::from_secs(60));
            }
        }
        let mut deleted: i32 = 0;
        let mut left = GUID_NULL;
        let hr = vcall!(
            comp.0,
            slot::DELETE_SNAPSHOTS,
            fn(GUID, i32, i32, *mut i32, *mut GUID) -> HRESULT,
            session.set_id,
            VSS_OBJECT_SNAPSHOT_SET,
            1,
            &mut deleted,
            &mut left
        ) as u32;
        // The copies are not persistent: releasing the object below
        // deletes whatever this missed.
        if hr != S_OK && hr != 0x8004_2308 {
            return Some(format!(
                "the shadow copy set {} could not be deleted: {}",
                session.set_id.braced(),
                describe_hresult(hr)
            ));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_snapshot_properties_match_the_compilers_layout() {
        // Offsets and size printed by the SDK's own compiler for
        // VSS_SNAPSHOT_PROP (dsnap-test/vss-probe).
        assert_eq!(std::mem::size_of::<VssSnapshotProp>(), 128);
        let p = std::mem::MaybeUninit::<VssSnapshotProp>::uninit();
        let base = p.as_ptr() as usize;
        // SAFETY: only addresses are taken, nothing is read.
        let off = |field: usize| field - base;
        unsafe {
            let q = p.as_ptr();
            assert_eq!(off(std::ptr::addr_of!((*q).device_object) as usize), 40);
            assert_eq!(
                off(std::ptr::addr_of!((*q).original_volume_name) as usize),
                48
            );
            assert_eq!(off(std::ptr::addr_of!((*q).provider_id) as usize), 88);
            assert_eq!(
                off(std::ptr::addr_of!((*q).snapshot_attributes) as usize),
                104
            );
            assert_eq!(
                off(std::ptr::addr_of!((*q).creation_timestamp) as usize),
                112
            );
            assert_eq!(off(std::ptr::addr_of!((*q).status) as usize), 120);
        }
    }

    #[test]
    fn the_vtable_slots_are_those_the_compiler_reports() {
        // Read from the compiled vtable of vsbackup.h and vss.h by
        // dsnap-test/vss-probe, not counted by hand.
        assert_eq!(slot::INITIALIZE_FOR_BACKUP, 5);
        assert_eq!(slot::SET_BACKUP_STATE, 6);
        assert_eq!(slot::GATHER_WRITER_METADATA, 9);
        assert_eq!(slot::PREPARE_FOR_BACKUP, 14);
        assert_eq!(slot::ABORT_BACKUP, 15);
        assert_eq!(slot::GATHER_WRITER_STATUS, 16);
        assert_eq!(slot::GET_WRITER_STATUS_COUNT, 17);
        assert_eq!(slot::FREE_WRITER_STATUS, 18);
        assert_eq!(slot::GET_WRITER_STATUS, 19);
        assert_eq!(slot::BACKUP_COMPLETE, 27);
        assert_eq!(slot::SET_CONTEXT, 35);
        assert_eq!(slot::START_SNAPSHOT_SET, 36);
        assert_eq!(slot::ADD_TO_SNAPSHOT_SET, 37);
        assert_eq!(slot::DO_SNAPSHOT_SET, 38);
        assert_eq!(slot::DELETE_SNAPSHOTS, 39);
        assert_eq!(slot::GET_SNAPSHOT_PROPERTIES, 42);
        assert_eq!(slot::IS_VOLUME_SUPPORTED, 44);
        assert_eq!(slot::ASYNC_CANCEL, 3);
        assert_eq!(slot::ASYNC_WAIT, 4);
        assert_eq!(slot::ASYNC_QUERY_STATUS, 5);
        assert_eq!(slot::RELEASE, 2);
        // And the enum values the probe printed.
        assert_eq!(VSS_CTX_BACKUP, 0);
        assert_eq!(VSS_CTX_FILE_SHARE_BACKUP, 16);
        assert_eq!(VSS_BT_COPY, 5);
        assert_eq!(VSS_OBJECT_SNAPSHOT_SET, 2);
    }

    #[test]
    fn guids_print_the_way_windows_prints_them() {
        let g = GUID {
            d1: 0x92B4_81C7,
            d2: 0x22CC,
            d3: 0x4F4B,
            d4: [0x9F, 0x6D, 0xAB, 0xCD, 0x12, 0x34, 0x56, 0x78],
        };
        assert_eq!(g.braced(), "{92B481C7-22CC-4F4B-9F6D-ABCD12345678}");
        assert_eq!(GUID_NULL.braced(), "{00000000-0000-0000-0000-000000000000}");
    }

    #[test]
    fn the_device_path_goes_through_globalroot() {
        assert_eq!(
            normalize_device(r"\Device\HarddiskVolumeShadowCopy3"),
            r"\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy3"
        );
        assert_eq!(
            normalize_device(r"\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy3"),
            r"\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy3"
        );
    }

    #[test]
    fn errors_are_named_and_unknown_ones_are_not_guessed() {
        assert!(describe_hresult(E_ACCESSDENIED).contains("Administrator"));
        assert!(describe_hresult(0x8004_2316).contains("already in progress"));
        assert!(describe_hresult(0x8004_231F).contains("free space"));
        assert!(describe_hresult(VSS_E_VOLUME_NOT_SUPPORTED_BY_PROVIDER).contains("FAT"));
        let unknown = describe_hresult(0x8004_9999);
        assert!(unknown.contains("0x80049999"));
        assert!(!unknown.contains("writer"));
    }

    #[test]
    fn only_an_unsupported_volume_allows_a_fallback() {
        let f = |c: u32| CreateFailure {
            code: Some(c),
            message: String::new(),
            volume: None,
        };
        assert!(f(VSS_E_VOLUME_NOT_SUPPORTED).volume_unsupported());
        assert!(f(VSS_E_VOLUME_NOT_SUPPORTED_BY_PROVIDER).volume_unsupported());
        // Access denied, "in use" and "out of space" must NOT fall back to
        // a direct read.
        assert!(!f(E_ACCESSDENIED).volume_unsupported());
        assert!(!f(0x8004_231D).volume_unsupported());
        assert!(!f(0x8004_231F).volume_unsupported());
        assert!(!CreateFailure::plain(String::new()).volume_unsupported());
    }

    #[test]
    fn without_writers_nothing_that_talks_to_them_is_called() {
        use Step::*;
        assert_eq!(
            steps(true),
            [
                GatherWriterMetadata,
                StartSet,
                AddVolumes,
                PrepareForBackup,
                DoSet
            ]
        );
        assert_eq!(steps(false), [StartSet, AddVolumes, DoSet]);
    }

    #[test]
    fn fat_volumes_get_no_shadow_copy_and_are_not_read_quietly() {
        for fs in ["FAT", "FAT32", "exFAT", "EXFAT"] {
            let e = fat_refusal("F:", Some(fs)).unwrap_or_else(|| panic!("{fs} accepted"));
            assert!(e.to_string().contains("F:"), "{e}");
            // Either of these would turn the refusal into another try.
            assert!(!e.volume_unsupported() && !e.writer_trouble());
        }
        for fs in [Some("NTFS"), Some("ReFS"), Some("RAW"), Some(""), None] {
            assert!(fat_refusal("F:", fs).is_none(), "{fs:?} refused");
        }
    }

    #[test]
    fn only_a_clear_no_counts_as_unsupported() {
        assert_eq!(classify_support(S_OK, true), Ok(true));
        assert_eq!(classify_support(S_OK, false), Ok(false));
        assert_eq!(
            classify_support(VSS_E_VOLUME_NOT_SUPPORTED, true),
            Ok(false)
        );
        assert_eq!(
            classify_support(VSS_E_VOLUME_NOT_SUPPORTED_BY_PROVIDER, false),
            Ok(false)
        );
        // Trouble is an error, never "read it from the disk".
        for hr in [E_ACCESSDENIED, 0x8004_2302, 0x8004_2308, 0x8004_2316] {
            assert_eq!(classify_support(hr, false), Err(hr), "{hr:#x}");
        }
    }

    #[test]
    fn a_failed_writer_is_told_from_a_working_one() {
        // VSS_WS_STABLE, VSS_WS_WAITING_FOR_BACKUP_COMPLETE, S_OK
        assert!(!writer_failed(1, 0));
        assert!(!writer_failed(5, 0));
        assert!(writer_failed(VSS_WS_FAILED_AT_IDENTIFY, 0));
        assert!(writer_failed(10, 0));
        assert!(writer_failed(1, 0x8004_23F2u32 as i32));
    }

    #[test]
    fn the_writer_notes_say_what_happened() {
        let all_well = WriterReport {
            total: 12,
            failed: Vec::new(),
        };
        assert_eq!(
            writer_notes(None, true, Some(&all_well)),
            ["12 VSS writers took part in the snapshot, 0 reported a failure"]
        );
        let one_bad = WriterReport {
            total: 2,
            failed: vec!["\"SqlServerWriter\" failed".into()],
        };
        let n = writer_notes(None, true, Some(&one_bad));
        assert!(n[0].contains("1 reported a failure"));
        assert!(n[1].contains("SqlServerWriter") && n[1].contains("inconsistent"));
        let off = writer_notes(Some("fell back"), false, None);
        assert_eq!(off[0], "fell back");
        assert!(off[1].contains("no application took part"));
        assert!(writer_notes(None, true, None)[0].contains("could not be read"));
    }

    #[test]
    fn only_writer_trouble_retries_without_writers() {
        let f = |c: u32| CreateFailure {
            code: Some(c),
            message: String::new(),
            volume: None,
        };
        for c in [
            0x8004_2313,
            0x8004_2314,
            0x8004_2315,
            0x8004_2319,
            0x8004_23F2,
        ] {
            assert!(f(c).writer_trouble(), "{c:#x}");
        }
        // Nothing a snapshot without writers would fix.
        for c in [
            E_ACCESSDENIED,
            0x8004_231F,
            0x8004_2316,
            VSS_E_VOLUME_NOT_SUPPORTED,
        ] {
            assert!(!f(c).writer_trouble(), "{c:#x}");
        }
        assert!(!CreateFailure::plain(String::new()).writer_trouble());
    }

    #[test]
    fn a_name_that_is_no_volume_is_refused_before_the_service_is_asked() {
        let e = guid_path_of(r"Q:\no\such\place").unwrap_err();
        assert!(e.to_string().contains("not a volume"));
        assert_eq!(e.volume.as_deref(), Some(r"Q:\no\such\place"));
    }
}

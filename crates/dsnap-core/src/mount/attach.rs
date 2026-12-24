//! Mounting with what every Windows brings along: its iSCSI initiator, which
//! is given the image as a disk served by this very process.
//!
//! Logging in and out needs administrator rights. Nothing of it is made
//! persistent; it is gone after a restart whatever happens.

use super::iscsi::{Target, NAME_PREFIX, USER};
use super::{Place, Report};
use crate::error::{Error, Result};
use crate::image::ImageReader;
use crate::platform;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::mpsc;
use std::time::{Duration, Instant};

type Status = u32;

#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct UniqueId {
    adapter: u64,
    specific: u64,
}

#[repr(C)]
struct Portal {
    symbolic: [u16; 256],
    address: [u16; 256],
    socket: u16,
}

#[repr(C)]
struct PortalGroup {
    count: u32,
    portals: [Portal; 1],
}

#[repr(C)]
struct LoginOptions {
    version: u32,
    specified: u32,
    flags: u32,
    auth: u32,
    header_digest: u32,
    data_digest: u32,
    connections: u32,
    wait: u32,
    retain: u32,
    user_len: u32,
    password_len: u32,
    user: *const u8,
    password: *const u8,
}

#[repr(C)]
#[derive(Clone)]
struct Device {
    initiator: [u16; 256],
    target: [u16; 224],
    address: [u8; 8],
    interface_type: [u32; 4],
    interface: [u16; 260],
    legacy: [u16; 260],
    device_type: u32,
    number: u32,
    partition: u32,
    instance: u32,
}

#[repr(C)]
struct SessionInfo {
    id: UniqueId,
    initiator_name: *const u16,
    target_node_name: *const u16,
    target_name: *const u16,
    isid: [u8; 6],
    tsid: [u8; 2],
    connections: u32,
    first: *const c_void,
}

const ANY_PORT: u32 = u32::MAX;
const USER_NAME: u32 = 0x20;
const PASSWORD: u32 = 0x40;
const AUTH_TYPE: u32 = 0x80;
const CHAP: u32 = 1;
const BUSY: [Status; 2] = [0xEFFF_001F, 0xEFFF_0040];
const TOO_SMALL: Status = 122;

#[link(name = "advapi32")]
extern "system" {
    fn OpenSCManagerW(machine: *const u16, database: *const u16, access: u32) -> *mut c_void;
    fn OpenServiceW(manager: *mut c_void, name: *const u16, access: u32) -> *mut c_void;
    fn StartServiceW(service: *mut c_void, n: u32, args: *const *const u16) -> i32;
    fn QueryServiceStatus(service: *mut c_void, status: *mut [u32; 7]) -> i32;
    fn CloseServiceHandle(h: *mut c_void) -> i32;
}

extern "system" {
    fn LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
    fn GetProcAddress(module: *mut c_void, name: *const u8) -> *const c_void;
    fn SetVolumeMountPointW(point: *const u16, volume: *const u16) -> i32;
    fn DeleteVolumeMountPointW(point: *const u16) -> i32;
    fn GetLogicalDrives() -> u32;
}

type AddTarget = unsafe extern "system" fn(
    *const u16,
    *const u16,
    u32,
    u8,
    *const c_void,
    *const LoginOptions,
    *const PortalGroup,
) -> Status;
type RemoveTarget = unsafe extern "system" fn(*const u16) -> Status;
type Login = unsafe extern "system" fn(
    *const u16,
    u8,
    *const u16,
    u32,
    *const Portal,
    u64,
    *const c_void,
    *const LoginOptions,
    u32,
    *const u8,
    u8,
    *mut UniqueId,
    *mut UniqueId,
) -> Status;
type Logout = unsafe extern "system" fn(*const UniqueId) -> Status;
type Devices = unsafe extern "system" fn(*const UniqueId, *mut u32, *mut Device) -> Status;
type Sessions = unsafe extern "system" fn(*mut u32, *mut u32, *mut u64) -> Status;

struct Initiator {
    add: AddTarget,
    remove: RemoveTarget,
    login: Login,
    logout: Logout,
    devices: Devices,
    sessions: Sessions,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn text(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    // SAFETY: the initiator's strings end in a zero.
    unsafe {
        let n = (0..1024).find(|&i| *p.add(i) == 0).unwrap_or(1024);
        String::from_utf16_lossy(std::slice::from_raw_parts(p, n))
    }
}

fn last(what: &str) -> Error {
    Error::other(format!("{what}: {}", std::io::Error::last_os_error()))
}

impl Initiator {
    fn load() -> Result<Self> {
        const SYSTEM32: u32 = 0x800;
        // SAFETY: a library of Windows itself, which stays loaded; the types
        // are those of `iscsidsc.h`.
        unsafe {
            let m = LoadLibraryExW(wide("iscsidsc.dll").as_ptr(), null_mut(), SYSTEM32);
            if m.is_null() {
                return Err(last("this Windows has no iSCSI initiator"));
            }
            let get = |name: &str| {
                let p = GetProcAddress(m, format!("{name}\0").as_ptr());
                if p.is_null() {
                    return Err(Error::other(format!("iscsidsc.dll has no {name}")));
                }
                Ok(p)
            };
            use std::mem::transmute;
            Ok(Initiator {
                add: transmute::<*const c_void, AddTarget>(get("AddIScsiStaticTargetW")?),
                remove: transmute::<*const c_void, RemoveTarget>(get("RemoveIScsiStaticTargetW")?),
                login: transmute::<*const c_void, Login>(get("LoginIScsiTargetW")?),
                logout: transmute::<*const c_void, Logout>(get("LogoutIScsiTarget")?),
                devices: transmute::<*const c_void, Devices>(get("GetDevicesForIScsiSessionW")?),
                sessions: transmute::<*const c_void, Sessions>(get("GetIScsiSessionListW")?),
            })
        }
    }

    fn disk_number(&self, session: &UniqueId) -> Option<u32> {
        // SAFETY: plain numbers and characters, for which zero is valid, and
        // room for as many as the count says.
        unsafe {
            let mut all: Vec<Device> = vec![std::mem::zeroed(); 8];
            let mut n = all.len() as u32;
            if (self.devices)(session, &mut n, all.as_mut_ptr()) != 0 {
                return None;
            }
            const DISK: u32 = 7;
            all[..(n as usize).min(8)]
                .iter()
                .find(|d| d.device_type == DISK && d.number != u32::MAX)
                .map(|d| d.number)
        }
    }

    /// Sessions of ours whose program is gone, as after a crash: Windows would
    /// go on waiting for the disk to come back.
    fn clean_up(&self) {
        let mut buf = vec![0u64; 512];
        let mut count = 0;
        let mut r = TOO_SMALL;
        for _ in 0..3 {
            let mut size = (buf.len() * 8) as u32;
            // SAFETY: the buffer is as large as `size` says.
            r = unsafe { (self.sessions)(&mut size, &mut count, buf.as_mut_ptr()) };
            if r != TOO_SMALL {
                break;
            }
            buf = vec![0; size as usize / 8 + 512];
        }
        if r != 0 {
            return;
        }
        // SAFETY: the buffer begins with that many of these, whose strings
        // lie in it too.
        let all = unsafe {
            std::slice::from_raw_parts(buf.as_ptr().cast::<SessionInfo>(), count as usize)
        };
        for s in all {
            let name = text(s.target_name);
            let port = name
                .strip_prefix(NAME_PREFIX)
                .and_then(|n| n.split('-').next()?.parse().ok());
            if port.is_some_and(|p| !served(p)) {
                // SAFETY: the name ends in a zero.
                unsafe {
                    (self.logout)(&s.id);
                    (self.remove)(wide(&name).as_ptr());
                }
            }
        }
    }
}

/// An address this computer has only for itself, for as long as this lives.
/// It is one that is set aside for examples, so nobody can miss it, and it is
/// never written down: a restart ends it too.
struct Address(AddressRow);

/// `MIB_UNICASTIPADDRESS_ROW`.
#[repr(C, align(8))]
struct AddressRow([u8; 80]);

#[link(name = "iphlpapi")]
extern "system" {
    fn InitializeUnicastIpAddressEntry(row: *mut AddressRow);
    fn CreateUnicastIpAddressEntry(row: *const AddressRow) -> u32;
    fn DeleteUnicastIpAddressEntry(row: *const AddressRow) -> u32;
}

impl Address {
    fn add() -> Option<Address> {
        const IPV4: u8 = 2;
        const LOOPBACK: u8 = 1;
        let mut row = AddressRow([0; 80]);
        // SAFETY: the row is as large and as aligned as in `netioapi.h`.
        unsafe { InitializeUnicastIpAddressEntry(&mut row) };
        row.0[0] = IPV4;
        row.0[4..8].copy_from_slice(&[192, 0, 2, 77]);
        row.0[40] = LOOPBACK;
        row.0[60] = 32; // the prefix: this address alone
        const PREFERRED: u8 = 4;
        row.0[64] = PREFERRED;
        // SAFETY: as above.
        (unsafe { CreateUnicastIpAddressEntry(&row) } == 0).then_some(Address(row))
    }
}

impl Drop for Address {
    fn drop(&mut self) {
        // SAFETY: the row that was created.
        unsafe { DeleteUnicastIpAddressEntry(&self.0) };
    }
}

/// Whether somebody still offers a disk there.
fn served(port: u16) -> bool {
    let at = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port));
    std::net::TcpStream::connect_timeout(&at, Duration::from_millis(500)).is_ok()
}

/// The service behind the initiator is there on every Windows but usually
/// not running.
fn start_service() -> Result<()> {
    const CONNECT: u32 = 1;
    const QUERY_AND_START: u32 = 0x14;
    const RUNNING: u32 = 4;
    const DISABLED: i32 = 1058;
    struct Handle(*mut c_void);
    impl Drop for Handle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: from the service manager, closed once.
                unsafe { CloseServiceHandle(self.0) };
            }
        }
    }
    let what = "cannot start the Windows service \"Microsoft iSCSI Initiator\"";
    // SAFETY: names end in a zero, handles are checked and then closed.
    unsafe {
        let manager = Handle(OpenSCManagerW(null(), null(), CONNECT));
        if manager.0.is_null() {
            return Err(last(what));
        }
        let service = Handle(OpenServiceW(
            manager.0,
            wide("MSiSCSI").as_ptr(),
            QUERY_AND_START,
        ));
        if service.0.is_null() {
            return Err(last(what));
        }
        let state = || {
            let mut s = [0u32; 7];
            (QueryServiceStatus(service.0, &mut s) != 0).then_some(s[1])
        };
        if state() == Some(RUNNING) {
            return Ok(());
        }
        if StartServiceW(service.0, 0, null()) == 0 {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() == Some(DISABLED) {
                return Err(Error::other(format!("{what}: it is disabled")));
            }
            const ALREADY: i32 = 1056;
            if e.raw_os_error() != Some(ALREADY) {
                return Err(Error::other(format!("{what}: {e}")));
            }
        }
        wait(Duration::from_secs(20), || {
            (state() == Some(RUNNING)).then_some(())
        })
        .ok_or_else(|| Error::other(format!("{what}: it does not come up")))
    }
}

fn wait<T>(most: Duration, mut done: impl FnMut() -> Option<T>) -> Option<T> {
    let end = Instant::now() + most;
    loop {
        if let Some(t) = done() {
            return Some(t);
        }
        if Instant::now() >= end {
            return None;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn portal(socket: u16) -> Portal {
    let mut p = Portal {
        symbolic: [0; 256],
        address: [0; 256],
        socket,
    };
    for (i, c) in "127.0.0.1".encode_utf16().enumerate() {
        p.address[i] = c;
        p.symbolic[i] = c;
    }
    p
}

fn refused(what: &str, r: Status) -> Error {
    Error::other(format!(
        "Windows does not take the image as a disk ({what}: 0x{r:08X})"
    ))
}

/// An image as a disk in this Windows. Dropping it takes the disk away.
pub struct Attached {
    initiator: Initiator,
    session: Option<UniqueId>,
    target: Target,
    disk: Option<u32>,
    address: Option<Address>,
    /// Volumes with the letters they have.
    volumes: Vec<(String, Place)>,
}

/// `letter` is for the first volume with files, or the only one.
pub fn attach(
    img: ImageReader,
    only: Option<u32>,
    letter: Option<char>,
    report: Report,
) -> Result<Attached> {
    if !platform::is_elevated() {
        return Err(Error::other(
            "mounting needs administrator rights: run dsnap as Administrator",
        ));
    }
    start_service()?;
    let initiator = Initiator::load()?;
    initiator.clean_up();
    if let Some(l) = letter {
        if !free_letters().contains(&l) {
            return Err(Error::other(format!("{l}: is taken")));
        }
    }
    let target = Target::start(img, only, report)?;
    let mut a = Attached {
        initiator,
        session: None,
        target,
        disk: None,
        address: None,
        volumes: Vec::new(),
    };
    a.login()?;
    let session = a.session.expect("just logged in");
    let n = wait(Duration::from_secs(30), || {
        a.initiator.disk_number(&session)
    })
    .ok_or_else(|| Error::other("Windows does not show the disk of the image"))?;
    a.disk = Some(n);
    platform::bring_online(n)?;
    a.find_volumes(n, letter)?;
    Ok(a)
}

fn free_letters() -> Vec<char> {
    // SAFETY: no arguments.
    let used = unsafe { GetLogicalDrives() };
    // From D on; A and B are for floppies.
    ('D'..='Z')
        .filter(|c| used & (1 << (*c as u32 - 'A' as u32)) == 0)
        .collect()
}

impl Attached {
    /// The drives, in the order they lie on the disk.
    pub fn places(&self) -> Vec<Place> {
        self.volumes.iter().map(|(_, p)| p.clone()).collect()
    }

    /// The Windows disk number.
    pub fn disk(&self) -> Option<u32> {
        self.disk
    }

    pub fn is_alive(&self) -> bool {
        self.session
            .is_some_and(|s| self.initiator.disk_number(&s).is_some())
    }

    fn login(&mut self) -> Result<()> {
        let name = wide(&self.target.name);
        let group = PortalGroup {
            count: 1,
            portals: [portal(self.target.port)],
        };
        // SAFETY: all pointers are to values that live until the call is over,
        // laid out as in `iscsidsc.h`; optional ones may be null.
        let r =
            unsafe { (self.initiator.add)(name.as_ptr(), null(), 0, 0, null(), null(), &group) };
        if r != 0 {
            return Err(refused("add target", r));
        }
        let r = self.log_in_or_give_up();
        match r {
            Ok(s) => self.session = Some(s),
            // SAFETY: the name ends in a zero.
            Err(_) => unsafe {
                (self.initiator.remove)(name.as_ptr());
            },
        }
        r.map(|_| ())
    }

    /// On a thread of its own: without any network connection, Windows waits
    /// for one without end, although nothing has to leave this computer.
    fn log_in_or_give_up(&mut self) -> Result<UniqueId> {
        let (name, port) = (wide(&self.target.name), self.target.port);
        let secret = self.target.secret.clone();
        let login = self.initiator.login;
        let (done, result) = mpsc::channel();
        std::thread::Builder::new()
            .name("dsnap login".into())
            .spawn(move || {
                let options = LoginOptions {
                    version: 0,
                    specified: USER_NAME | PASSWORD | AUTH_TYPE,
                    flags: 0,
                    auth: CHAP,
                    header_digest: 0,
                    data_digest: 0,
                    connections: 1,
                    wait: 0,
                    retain: 0,
                    user_len: USER.len() as u32,
                    password_len: secret.len() as u32,
                    user: USER.as_ptr(),
                    password: secret.as_ptr(),
                };
                let (mut session, mut connection) = (UniqueId::default(), UniqueId::default());
                // SAFETY: as for adding the target.
                let r = unsafe {
                    login(
                        name.as_ptr(),
                        0,
                        null(),
                        ANY_PORT,
                        &portal(port),
                        0,
                        null(),
                        &options,
                        0,
                        null(),
                        0,
                        &mut session,
                        &mut connection,
                    )
                };
                let _ = done.send((r, session));
            })?;
        let mut answer = result.recv_timeout(Duration::from_secs(3));
        if answer.is_err() {
            // It goes on by itself as soon as there is one.
            self.address = Address::add();
            answer = result.recv_timeout(Duration::from_secs(20));
        }
        match answer {
            Ok((0, session)) => Ok(session),
            Ok((r, _)) => Err(refused("log in", r)),
            Err(_) => Err(Error::other("Windows does not connect to the image")),
        }
    }

    fn find_volumes(&mut self, disk: u32, letter: Option<char>) -> Result<()> {
        // They come one by one; wait until no more do.
        let mut before = Vec::new();
        let mut since = Instant::now();
        let mut found = wait(Duration::from_secs(20), || {
            let now: Vec<String> = platform::volumes_on_disk_number(disk)
                .into_iter()
                .map(|v| v.guid_path)
                .collect();
            if now != before {
                before = now;
                since = Instant::now();
            }
            (!before.is_empty() && since.elapsed() > Duration::from_secs(1)).then(|| before.clone())
        })
        .ok_or_else(|| Error::other("Windows finds no volume on the disk of the image"))?;
        found.sort_by_key(|g| {
            platform::volume_disk_extents(g)
                .first()
                .map_or(u64::MAX, |e| e.start)
        });
        let mut wanted = letter;
        for volume in found {
            let Some(file_system) = platform::file_system_of(&volume) else {
                continue;
            };
            let points = platform::volume_mount_points(&volume);
            let auto = points.iter().find(|p| p.len() == 3).cloned();
            // Windows leaves the EFI partition and the like without one.
            let hidden = auto.is_none() && !platform::wants_letter(&volume);
            if hidden {
                continue;
            }
            let path = match (wanted.take(), auto) {
                (None, Some(p)) => p,
                (l, auto) => {
                    let l = l
                        .or_else(|| free_letters().first().copied())
                        .ok_or_else(|| Error::other("no drive letter is free"))?;
                    if let Some(old) = auto {
                        // SAFETY: a mount point as Windows named it.
                        unsafe { DeleteVolumeMountPointW(wide(&old).as_ptr()) };
                    }
                    let p = format!("{l}:\\");
                    // SAFETY: both names end in a backslash and a zero.
                    if unsafe { SetVolumeMountPointW(wide(&p).as_ptr(), wide(&volume).as_ptr()) }
                        == 0
                    {
                        return Err(last(&format!("cannot use {l}:")));
                    }
                    p
                }
            };
            self.volumes.push((
                volume,
                Place {
                    path: PathBuf::from(path),
                    file_system,
                },
            ));
        }
        if self.volumes.is_empty() {
            return Err(Error::other(
                "Windows cannot read any file system in this image",
            ));
        }
        Ok(())
    }

    fn detach(&mut self) {
        let Some(session) = self.session.take() else {
            return;
        };
        for (volume, place) in &self.volumes {
            // SAFETY: a mount point set or found when it was attached.
            unsafe { DeleteVolumeMountPointW(wide(&place.path.to_string_lossy()).as_ptr()) };
            platform::dismount(Path::new(volume.trim_end_matches('\\')));
        }
        let logout = || {
            // SAFETY: the session id came from the login.
            let r = unsafe { (self.initiator.logout)(&session) };
            (!BUSY.contains(&r)).then_some(r)
        };
        // Windows asks the programs that have a file open to let go. If one
        // does not, the disk goes all the same, as if somebody had pulled it
        // out; Windows keeps the empty session until the next `clean_up`.
        wait(Duration::from_secs(5), logout);
        self.target.stop();
        // SAFETY: the name ends in a zero.
        unsafe { (self.initiator.remove)(wide(&self.target.name).as_ptr()) };
    }
}

impl Drop for Attached {
    fn drop(&mut self) {
        self.detach();
    }
}

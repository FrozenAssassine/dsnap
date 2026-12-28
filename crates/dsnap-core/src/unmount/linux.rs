//! The Linux side: `umount`, and the way back.

use super::{holding, Mounted, Stays};
use crate::error::{Error, IoPathExt, Result};
use crate::exclude::Ranges;
use crate::partitions::{self, PartitionId};
use crate::platform;
use crate::source::{resolve_source_path, Source};
use std::fs::{File, OpenOptions};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// The mount table, with every mount point of every block device, in the order
/// they were mounted in.
fn table() -> Vec<(u64, Mounted)> {
    let text = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    text.lines().filter_map(line).collect()
}

/// `36 35 98:0 /root /mnt rw,noatime master:1 - ext3 /dev/sda1 rw,errors=continue`
fn line(text: &str) -> Option<(u64, Mounted)> {
    let (front, back) = text.split_once(" - ")?;
    let front: Vec<&str> = front.split(' ').collect();
    let back: Vec<&str> = back.split(' ').collect();
    let device = platform::unescape(back.get(1)?);
    let dev = platform::block_number(Path::new(&device))?;
    let at = platform::unescape(front.get(4)?);
    let owner = std::fs::metadata(&at).ok();
    let mounted = Mounted {
        device,
        label: platform::label_of(dev),
        fs_type: back.first()?.to_string(),
        options: front.get(5)?.to_string(),
        super_options: back.get(2)?.to_string(),
        root: platform::unescape(front.get(3)?),
        uid: owner.as_ref().map_or(0, |m| m.uid()),
        gid: owner.as_ref().map_or(0, |m| m.gid()),
        at,
    };
    Some((dev, mounted))
}

/// The mounted file systems that keep a backup of `source` from reading it,
/// with only `partitions` of a disk wanted. Those on partitions left out are
/// not among them, just as the backup does not mind them.
pub fn in_the_way(source: &str, partitions: Option<&[PartitionId]>) -> Result<Vec<Mounted>> {
    let path = resolve_source_path(source);
    let Some(dev) = platform::block_number(&path) else {
        return Ok(Vec::new());
    };
    let whole = platform::is_physical_drive(&path);
    let omitted = match partitions {
        Some(wanted) if whole => partitions::all_but(&mut Source::open_path(&path)?, wanted)?,
        _ => Ranges::default(),
    };
    let on = platform::devices_on(dev);
    let parts = platform::partitions_of(dev);
    Ok(table()
        .into_iter()
        .filter(|(number, m)| {
            let mut made_of = platform::btrfs_members(*number);
            made_of.push(*number);
            if !whole {
                return made_of.iter().any(|d| *d == dev || on.contains(d));
            }
            platform::pin(&[(m.at.clone(), made_of)], &on, &parts)
                .iter()
                .any(|(_, extent)| !extent.is_some_and(|(start, len)| omitted.covers(start, len)))
        })
        .map(|(_, m)| m)
        .collect())
}

/// File systems that are away. They come back with [`Unmounted::restore`], or
/// at the latest when this is dropped.
#[derive(Debug, Default)]
pub struct Unmounted {
    /// In the order they were taken away.
    gone: Vec<Mounted>,
    /// The devices, held so that nothing mounts them meanwhile.
    claims: Vec<File>,
}

impl Unmounted {
    pub fn mounts(&self) -> &[Mounted] {
        &self.gone
    }

    /// Mount everything again. What comes back is for the user to read: empty
    /// when all is where it was.
    pub fn restore(&mut self) -> Vec<String> {
        self.claims.clear();
        let mut problems = Vec::new();
        // The last one taken away was the first one mounted.
        while let Some(m) = self.gone.pop() {
            if let Err(e) = mount_again(&m) {
                problems.push(e);
            }
        }
        problems
    }
}

impl Drop for Unmounted {
    fn drop(&mut self) {
        for problem in self.restore() {
            eprintln!("dsnap: {problem}");
        }
    }
}

/// Unmount what is in the way of a backup of `source`: everything, or only
/// the mount points the user agreed to. Nothing is touched if the system needs
/// one of them, or if one holds a file in `needed` -- the image to be written,
/// say. Either all of them go, or none.
pub fn take_away(
    source: &str,
    partitions: Option<&[PartitionId]>,
    agreed: Option<&[String]>,
    needed: &[&Path],
) -> Result<Unmounted> {
    let mut list = in_the_way(source, partitions)?;
    if let Some(agreed) = agreed {
        list.retain(|m| agreed.contains(&m.at));
    }
    if let Some(m) = list.iter().find(|m| m.stays().is_some()) {
        let why = match m.stays() {
            Some(Stays::Bind) => "is a directory of a file system mounted elsewhere too",
            _ => "belongs to the running system",
        };
        return Err(Error::other(format!(
            "{} {why}, so dsnap does not unmount it",
            m.describe()
        )));
    }
    for path in needed {
        if let Some(m) = holding(&list, path) {
            return Err(Error::other(format!(
                "{} lies on {}, which has to be unmounted for the backup. Choose a place \
                 on another drive",
                path.display(),
                m.describe()
            )));
        }
    }
    let mut away = Unmounted::default();
    // What was mounted last can sit on what was mounted before.
    for m in list.iter().rev() {
        if let Err(e) = run("umount", &["--", &m.at]) {
            return Err(give_up(
                away,
                format!(
                    "{} cannot be unmounted: {e}. Close the programs and windows that use \
                     files there and try again",
                    m.describe()
                ),
            ));
        }
        away.gone.push(m.clone());
    }
    if !away.gone.is_empty() {
        let mut devices: Vec<&str> = list.iter().map(|m| m.device.as_str()).collect();
        devices.sort_unstable();
        devices.dedup();
        for device in devices {
            match claim(Path::new(device)) {
                Ok(f) => away.claims.push(f),
                Err(e) => {
                    return Err(give_up(
                        away,
                        format!("{device} is still in use after unmounting it: {e}"),
                    ))
                }
            }
        }
        // The disk keeps a cache of its own, which may be older than what the
        // file systems wrote.
        if let Err(e) = platform::drop_cached(&resolve_source_path(source)) {
            return Err(give_up(away, e.to_string()));
        }
    }
    Ok(away)
}

/// Mount again what is away and report why.
fn give_up(mut away: Unmounted, mut why: String) -> Error {
    for problem in away.restore() {
        why.push_str(". ");
        why.push_str(&problem);
    }
    Error::other(why)
}

/// Open a block device for this process alone. That fails while it is mounted
/// anywhere, and keeps it from being mounted.
fn claim(device: &Path) -> Result<File> {
    let mut tries = 0;
    loop {
        let opened = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_EXCL)
            .open(device);
        match opened {
            // udev looks at a device for a moment after it was unmounted.
            Err(_) if tries < 50 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(100));
            }
            other => return other.path_ctx(device),
        }
    }
}

/// Run a program; what it said on failure is the error.
fn run(program: &str, args: &[&str]) -> std::result::Result<String, String> {
    let out = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| format!("{program}: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let said = String::from_utf8_lossy(&out.stderr);
        let said = said.trim().trim_end_matches('.').to_string();
        Err(if said.is_empty() {
            format!("{program} failed")
        } else {
            said
        })
    }
}

/// Whether the file system of `m` is at its place.
fn is_back(m: &Mounted) -> bool {
    let number = platform::block_number(Path::new(&m.device));
    table()
        .iter()
        .any(|(dev, now)| Some(*dev) == number && now.at == m.at)
}

fn mount_again(m: &Mounted) -> std::result::Result<(), String> {
    if is_back(m) {
        return Ok(());
    }
    // As the system itself would do it, where it knows how: from fstab, or
    // through the service the desktop mounted it with. Then the file manager
    // can also unmount it again without asking for a password.
    let first = if in_fstab(&m.at) {
        Some(run("mount", &["--", &m.at]).map(drop))
    } else {
        desktop_user(&m.at).map(|user| by_udisks(m, &user))
    };
    if is_back(m) {
        return Ok(());
    }
    if let Some(Ok(())) = first {
        // It is mounted, only not where it was.
        let number = platform::block_number(Path::new(&m.device));
        if let Some((_, now)) = table().iter().find(|(dev, _)| Some(*dev) == number) {
            return Err(format!(
                "{} is mounted at {} now, not at {}",
                m.device, now.at, m.at
            ));
        }
    }
    let by_hand = plain(m);
    if is_back(m) {
        return Ok(());
    }
    let why = by_hand.err().unwrap_or_else(|| "no reason given".into());
    Err(format!(
        "{} could not be mounted again ({why}). Open it in the file manager, or unplug the \
         drive and plug it in again",
        m.describe()
    ))
}

fn in_fstab(at: &str) -> bool {
    std::fs::read_to_string("/etc/fstab")
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .any(|l| {
            l.split_whitespace()
                .nth(1)
                .is_some_and(|to| platform::unescape(to) == at)
        })
}

/// The user a desktop mounted this for: `/media/<user>/<name>`.
fn desktop_user(at: &str) -> Option<String> {
    let rest = at
        .strip_prefix("/media/")
        .or_else(|| at.strip_prefix("/run/media/"))?;
    let (user, name) = rest.split_once('/')?;
    if user.is_empty() || name.is_empty() || name.contains('/') {
        return None;
    }
    let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
    passwd
        .lines()
        .any(|l| l.split(':').next() == Some(user))
        .then(|| user.to_string())
}

const UDISKS: &str = "org.freedesktop.UDisks2";

/// Ask udisks to mount the device for `user`, as the file manager would.
fn by_udisks(m: &Mounted, user: &str) -> std::result::Result<(), String> {
    let version = run(
        "busctl",
        &[
            "--system",
            "get-property",
            UDISKS,
            "/org/freedesktop/UDisks2/Manager",
            "org.freedesktop.UDisks2.Manager",
            "Version",
        ],
    )?;
    // Older ones do not know `as-user` and would mount it for root.
    if !knows_as_user(&version) {
        return Err("udisks is too old to mount for another user".into());
    }
    let real = PathBuf::from(&m.device)
        .canonicalize()
        .map_err(|e| e.to_string())?;
    let name = real
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let object = format!("/org/freedesktop/UDisks2/block_devices/{}", bus_name(name));
    let read_only = m.options.split(',').any(|o| o == "ro");
    let mut args = vec![
        "--system",
        "call",
        UDISKS,
        &object,
        "org.freedesktop.UDisks2.Filesystem",
        "Mount",
        "a{sv}",
        if read_only { "2" } else { "1" },
        "as-user",
        "s",
        user,
    ];
    if read_only {
        args.extend(["options", "s", "ro"]);
    }
    run("busctl", &args).map(drop)
}

/// `s "2.10.1"` and later.
fn knows_as_user(answer: &str) -> bool {
    let mut numbers = answer
        .split('"')
        .nth(1)
        .unwrap_or_default()
        .split('.')
        .map(|n| n.parse::<u32>().unwrap_or(0));
    let major = numbers.next().unwrap_or(0);
    let minor = numbers.next().unwrap_or(0);
    (major, minor) >= (2, 10)
}

/// A device name as part of a D-Bus object path: `dm-0` is `dm_2d0`.
fn bus_name(name: &str) -> String {
    name.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() {
                (b as char).to_string()
            } else {
                format!("_{b:02x}")
            }
        })
        .collect()
}

/// `mount` with what the table said.
fn plain(m: &Mounted) -> std::result::Result<(), String> {
    std::fs::create_dir_all(&m.at).map_err(|e| e.to_string())?;
    let (fs_type, options) = arguments(m);
    let mut args = Vec::new();
    if let Some(t) = &fs_type {
        args.extend(["-t", t.as_str()]);
    }
    args.extend([
        "-o",
        options.as_str(),
        "--",
        m.device.as_str(),
        m.at.as_str(),
    ]);
    run("mount", &args).map(drop)
}

/// The type and the options to mount `m` with again.
fn arguments(m: &Mounted) -> (Option<String>, String) {
    let mut options: Vec<String> = m.options.split(',').map(str::to_string).collect();
    // A FUSE driver (NTFS, mostly) shows neither its name nor what it was
    // given; the owner of the mount point is what is left of that.
    if m.fs_type == "fuseblk" {
        options.push(format!("uid={}", m.uid));
        options.push(format!("gid={}", m.gid));
        return (None, options.join(","));
    }
    for o in m.super_options.split(',') {
        let taken = matches!(o, "" | "rw" | "ro" | "seclabel");
        if !taken && !options.iter().any(|have| have == o) {
            options.push(o.to_string());
        }
    }
    (Some(m.fs_type.clone()), options.join(","))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mounted(fs_type: &str, options: &str, super_options: &str) -> Mounted {
        Mounted {
            device: "/dev/sdx1".into(),
            at: "/media/me/Data".into(),
            label: None,
            fs_type: fs_type.into(),
            options: options.into(),
            super_options: super_options.into(),
            root: "/".into(),
            uid: 1000,
            gid: 1000,
        }
    }

    #[test]
    fn what_was_mounted_is_mounted_the_same_way() {
        let ext = mounted(
            "ext4",
            "rw,nosuid,relatime",
            "rw,errors=remount-ro,seclabel",
        );
        assert_eq!(
            arguments(&ext),
            (
                Some("ext4".into()),
                "rw,nosuid,relatime,errors=remount-ro".into()
            )
        );
        let ntfs = mounted(
            "fuseblk",
            "ro,nosuid,nodev",
            "rw,user_id=0,group_id=0,allow_other,blksize=4096",
        );
        assert_eq!(
            arguments(&ntfs),
            (None, "ro,nosuid,nodev,uid=1000,gid=1000".into())
        );
    }

    #[test]
    fn udisks_is_asked_only_where_it_can_mount_for_a_user() {
        assert!(knows_as_user("s \"2.10.1\"\n"));
        assert!(knows_as_user("s \"3.0\""));
        assert!(!knows_as_user("s \"2.9.4\""));
        assert!(!knows_as_user(""));
        assert_eq!(bus_name("sdc2"), "sdc2");
        assert_eq!(bus_name("dm-0"), "dm_2d0");
        assert_eq!(desktop_user("/mnt/root/x"), None);
    }
}

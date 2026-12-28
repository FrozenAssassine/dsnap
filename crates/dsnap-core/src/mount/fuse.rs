//! Linux: FUSE.

use super::{Browser, Entry, Report};
use crate::error::{Error, Result};
use crate::files::NodeKind;
use crate::image::ImageReader;
use fuser::{
    BackgroundSession, FileAttr, FileType, Filesystem, KernelConfig, MountOption, ReplyAttr,
    ReplyData, ReplyDirectory, ReplyEntry, ReplyOpen, ReplyStatfs, Request,
};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Nothing ever changes, so the kernel may remember it.
const TTL: Duration = Duration::from_secs(3600);
const BLOCK: u32 = 4096;

struct Fs {
    files: Browser,
    uid: u32,
    gid: u32,
}

fn time_of(secs: i64) -> SystemTime {
    let step = Duration::from_secs(secs.unsigned_abs());
    let t = if secs >= 0 {
        SystemTime::UNIX_EPOCH.checked_add(step)
    } else {
        SystemTime::UNIX_EPOCH.checked_sub(step)
    };
    t.unwrap_or(SystemTime::UNIX_EPOCH)
}

fn type_of(kind: &NodeKind) -> FileType {
    match kind {
        NodeKind::Dir => FileType::Directory,
        NodeKind::File => FileType::RegularFile,
        NodeKind::Link(_) => FileType::Symlink,
        // What device it was is not known; a socket cannot be opened either.
        NodeKind::Special => FileType::Socket,
    }
}

impl Fs {
    /// Where a link leads. A relative one from Windows is put the way it is
    /// written here, and so works; one with a drive letter leads nowhere.
    fn target(&self, to: &str) -> String {
        let windows = self.files.info().file_system == "NTFS";
        if windows && !to.starts_with('\\') && !to.contains(':') {
            to.replace('\\', "/")
        } else {
            to.to_string()
        }
    }

    fn attr(&self, e: &Entry) -> FileAttr {
        let t = time_of(e.modified.unwrap_or(self.files.info().created));
        let size = match &e.kind {
            NodeKind::File => e.size,
            NodeKind::Link(to) => self.target(to).len() as u64,
            _ => 0,
        };
        FileAttr {
            ino: e.id,
            size,
            blocks: size.div_ceil(512),
            atime: t,
            mtime: t,
            ctime: t,
            crtime: t,
            kind: type_of(&e.kind),
            // A copy takes these along: its owner can change it, and if root
            // made it, the user can still read it. The mount is read-only
            // whatever they say, and the folder it is in keeps others out.
            perm: match e.kind {
                _ if e.id == fuser::FUSE_ROOT_ID => 0o700,
                NodeKind::Dir => 0o755,
                NodeKind::Link(_) => 0o777,
                _ => 0o644,
            },
            nlink: 1,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: BLOCK,
            flags: 0,
        }
    }
}

impl Filesystem for Fs {
    fn init(
        &mut self,
        _req: &Request<'_>,
        _config: &mut KernelConfig,
    ) -> std::result::Result<(), i32> {
        Ok(())
    }

    fn lookup(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEntry) {
        let Some(name) = name.to_str() else {
            return reply.error(libc::ENOENT);
        };
        match self.files.child(parent, name) {
            Ok(Some(e)) => reply.entry(&TTL, &self.attr(&e), 0),
            Ok(None) => reply.error(libc::ENOENT),
            Err(_) => reply.error(libc::EIO),
        }
    }

    fn getattr(&mut self, _req: &Request<'_>, ino: u64, _fh: Option<u64>, reply: ReplyAttr) {
        match self.files.entry(ino) {
            Ok(e) => reply.attr(&TTL, &self.attr(&e)),
            Err(_) => reply.error(libc::ENOENT),
        }
    }

    fn readlink(&mut self, _req: &Request<'_>, ino: u64, reply: ReplyData) {
        match self.files.entry(ino).map(|e| e.kind) {
            Ok(NodeKind::Link(to)) => reply.data(self.target(&to).as_bytes()),
            _ => reply.error(libc::EINVAL),
        }
    }

    fn open(&mut self, _req: &Request<'_>, ino: u64, flags: i32, reply: ReplyOpen) {
        if flags & libc::O_ACCMODE != libc::O_RDONLY {
            return reply.error(libc::EROFS);
        }
        match self.files.check(ino) {
            Ok(()) => reply.opened(0, 0),
            Err(_) => reply.error(libc::EIO),
        }
    }

    fn read(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        size: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyData,
    ) {
        match self.files.read(ino, offset.max(0) as u64, size as usize) {
            Ok(b) => reply.data(&b),
            Err(_) => reply.error(libc::EIO),
        }
    }

    fn readdir(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        mut reply: ReplyDirectory,
    ) {
        let (dir, entries) = match (self.files.entry(ino), self.files.list(ino)) {
            (Ok(d), Ok(e)) => (d, e),
            _ => return reply.error(libc::EIO),
        };
        let dots = [(ino, "."), (dir.parent, "..")];
        let all = dots
            .iter()
            .map(|&(id, name)| (id, FileType::Directory, name))
            .chain(
                entries
                    .iter()
                    .map(|e| (e.id, type_of(&e.kind), e.name.as_str())),
            );
        for (i, (id, kind, name)) in all.enumerate().skip(offset.max(0) as usize) {
            if reply.add(id, i as i64 + 1, kind, name) {
                break;
            }
        }
        reply.ok();
    }

    fn statfs(&mut self, _req: &Request<'_>, _ino: u64, reply: ReplyStatfs) {
        let blocks = self.files.info().size / BLOCK as u64;
        reply.statfs(blocks, 0, 0, 0, 0, BLOCK, 255, BLOCK);
    }
}

/// A mounted image; dropping it takes it away again.
pub struct Mounted {
    session: BackgroundSession,
    point: PathBuf,
    files: Browser,
}

impl Mounted {
    pub fn point(&self) -> &Path {
        &self.point
    }

    pub fn files(&self) -> &Browser {
        &self.files
    }

    /// `false` once somebody else has unmounted it (`fusermount3 -u`).
    pub fn is_alive(&self) -> bool {
        !self.session.guard.is_finished()
    }
}

/// Who is behind a process that runs as root: the user who called `sudo` or
/// `pkexec`, with their group where it is told. `env` reads a variable.
fn behind(env: impl Fn(&str) -> Option<String>) -> Option<(u32, u32)> {
    let number = |name: &str| env(name)?.parse::<u32>().ok();
    let uid = number("SUDO_UID")
        .or_else(|| number("PKEXEC_UID"))
        .filter(|&u| u != 0)?;
    // The group gets no rights here, so any will do.
    Some((uid, number("SUDO_GID").unwrap_or(uid)))
}

/// Show the files of an image below `point`, an empty directory. Only the
/// user who mounts it can look in; under `sudo`, that is the user who typed
/// it, so that their file manager can read the files.
pub fn mount(
    img: ImageReader,
    partition: Option<u32>,
    point: Option<&Path>,
    report: Report,
) -> Result<Mounted> {
    let point = point.ok_or_else(|| {
        Error::other("say where: an empty directory, e.g. `dsnap mount IMAGE /mnt/backup`")
    })?;
    let mut inside = std::fs::read_dir(point).map_err(|e| Error::Io {
        path: point.to_path_buf(),
        source: e,
    })?;
    if inside.next().is_some() {
        return Err(Error::other(format!(
            "{} is not empty; what is in it would be hidden",
            point.display()
        )));
    }
    let point = point.canonicalize()?;
    let files = Browser::open(img, partition, report)?;
    // SAFETY: neither call can fail or touches memory.
    let (euid, egid) = unsafe { (libc::geteuid(), libc::getegid()) };
    let user = (euid == 0)
        .then(|| behind(|name| std::env::var(name).ok()))
        .flatten();
    let (uid, gid) = user.unwrap_or((euid, egid));
    let fs = Fs {
        files: files.clone(),
        uid,
        gid,
    };
    let mut options = vec![
        MountOption::RO,
        MountOption::NoSuid,
        MountOption::NoDev,
        MountOption::FSName("dsnap".into()),
        MountOption::Subtype("dsnap".into()),
    ];
    if user.is_some() {
        // Others may reach the files then, and the kernel decides by the
        // owner and the mode which of them that is.
        options.extend([MountOption::AllowOther, MountOption::DefaultPermissions]);
    }
    let session = fuser::spawn_mount2(fs, &point, &options).map_err(|e| {
        let hint = if !Path::new("/dev/fuse").exists() {
            ". There is no /dev/fuse: load the module with `modprobe fuse`"
        } else if e.kind() == std::io::ErrorKind::NotFound {
            ". Without root this needs `fusermount3`, from the package fuse3"
        } else {
            ""
        };
        Error::other(format!("cannot mount at {}: {e}{hint}", point.display()))
    })?;
    Ok(Mounted {
        session,
        point,
        files,
    })
}

#[cfg(test)]
mod tests {
    use super::behind;

    #[test]
    fn under_sudo_the_files_belong_to_who_typed_it() {
        let env = |set: &'static [(&str, &str)]| {
            move |name: &str| {
                set.iter()
                    .find(|(n, _)| *n == name)
                    .map(|(_, v)| v.to_string())
            }
        };
        let sudo = env(&[("SUDO_UID", "1000"), ("SUDO_GID", "1001")]);
        assert_eq!(behind(sudo), Some((1000, 1001)));
        assert_eq!(behind(env(&[("PKEXEC_UID", "1000")])), Some((1000, 1000)));
        assert_eq!(behind(env(&[("SUDO_UID", "0"), ("SUDO_GID", "0")])), None);
        assert_eq!(behind(env(&[])), None);
    }
}

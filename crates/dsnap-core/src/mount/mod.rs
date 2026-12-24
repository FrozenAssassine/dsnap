//! An image as a drive: read-only, with files read only when asked for.
//!
//! [`Browser`] answers what a file system driver asks. [`mount`] connects it
//! to one: FUSE on Linux, WinFsp on Windows.
//!
//! What the image does not hold is an error here, never zeros: a program that
//! copies a file out of a mounted image sees no report, only whether reading
//! worked. That goes for places that were unreadable at backup time too.

use crate::error::{Error, Result};
use crate::extract::{free_name, FileTree};
use crate::files::{FileData, Node, NodeKind};
use crate::image::ImageReader;
use std::collections::{HashMap, HashSet, VecDeque};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::mpsc::{channel, Sender};
use std::sync::Arc;

#[cfg(target_os = "linux")]
mod fuse;
#[cfg(target_os = "linux")]
pub use fuse::{mount, Mounted};
#[cfg(windows)]
mod attach;
#[cfg(windows)]
pub use attach::{attach, Attached};
pub mod disk;
pub mod iscsi;
#[cfg(windows)]
mod winfsp;
#[cfg(windows)]
pub use winfsp::{available, mount, Mounted};

/// Something that can be looked at now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    /// `X:\\` or a directory.
    pub path: std::path::PathBuf,
    pub file_system: String,
}

/// An image on show, by whichever way there is. Dropping it ends that.
pub enum Shown {
    /// The files of one volume, through FUSE or WinFsp.
    Files(Mounted),
    /// The whole disk, through what Windows brings along.
    #[cfg(windows)]
    Disk(Attached),
}

impl Shown {
    pub fn places(&self) -> Vec<Place> {
        match self {
            Shown::Files(m) => vec![Place {
                path: m.point().to_path_buf(),
                file_system: m.files().info().file_system.to_string(),
            }],
            #[cfg(windows)]
            Shown::Disk(d) => d.places(),
        }
    }

    pub fn warnings(&self) -> Vec<String> {
        match self {
            Shown::Files(m) => m.files().info().warnings.clone(),
            #[cfg(windows)]
            Shown::Disk(_) => Vec::new(),
        }
    }

    pub fn is_alive(&self) -> bool {
        match self {
            Shown::Files(m) => m.is_alive(),
            #[cfg(windows)]
            Shown::Disk(d) => d.is_alive(),
        }
    }
}

/// Whether there is a way to show an image from this process.
#[cfg(windows)]
pub fn ready() -> std::result::Result<(), &'static str> {
    if crate::platform::is_elevated() || available().is_ok() {
        return Ok(());
    }
    Err("showing an image as a drive needs administrator rights")
}

/// Show `partition` of an image, or all of them where that is possible.
/// `point` is a drive letter or a directory; without it, a free letter is
/// taken.
///
/// Windows does it by itself, for administrators. WinFsp, if somebody has it,
/// stands in where that does not reach: without those rights, for the Linux
/// file systems, and for a directory instead of a letter.
#[cfg(windows)]
pub fn show(
    mut img: ImageReader,
    partition: Option<u32>,
    point: Option<&std::path::Path>,
    report: Report,
) -> Result<Shown> {
    use crate::fsmap::FsKind;
    let letter = point.map(|p| {
        let s = p.to_string_lossy();
        let mut c = s.trim_end_matches('\\').chars();
        match (c.next(), c.next(), c.next()) {
            (Some(l), Some(':'), None) if l.is_ascii_alphabetic() => Some(l.to_ascii_uppercase()),
            _ => None,
        }
    });
    let native = crate::extract::file_volumes(&mut img)?.iter().any(|v| {
        v.file_system != FsKind::Ext.name() && partition.map_or(true, |n| v.partition == Some(n))
    });
    let why_not = if !native {
        "Windows cannot read the file systems in this image by itself"
    } else if letter == Some(None) {
        "only a drive letter (`X:`) can be given"
    } else if !crate::platform::is_elevated() {
        "mounting needs administrator rights: run dsnap as Administrator"
    } else {
        return attach(img, partition, letter.flatten(), report).map(Shown::Disk);
    };
    if available().is_err() {
        return Err(Error::other(format!(
            "{why_not}. With WinFsp installed it works too (`winget install --id \
             WinFsp.WinFsp --exact`), and `dsnap extract` takes files out without either"
        )));
    }
    mount(img, partition, point, report).map(Shown::Files)
}

#[cfg(target_os = "linux")]
pub fn ready() -> std::result::Result<(), &'static str> {
    Ok(())
}

/// Show `partition` of an image in the empty directory `point`.
#[cfg(target_os = "linux")]
pub fn show(
    img: ImageReader,
    partition: Option<u32>,
    point: Option<&std::path::Path>,
    report: Report,
) -> Result<Shown> {
    mount(img, partition, point, report).map(Shown::Files)
}

/// Files whose layout is kept at hand.
const OPEN_FILES: usize = 64;

pub const ROOT: u64 = 1;

/// Gets each problem met while reading: the file and what is wrong.
pub type Report = Box<dyn Fn(&str, &str) + Send>;

/// A file or directory as the drive shows it.
#[derive(Debug, Clone)]
pub struct Entry {
    pub id: u64,
    pub parent: u64,
    /// Safe to use here and unique in its directory.
    pub name: String,
    pub kind: NodeKind,
    pub size: u64,
    pub modified: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct VolumeInfo {
    pub file_system: &'static str,
    pub size: u64,
    /// When the backup was made, seconds since 1970.
    pub created: i64,
    pub image_id: String,
    pub warnings: Vec<String>,
}

struct Slot {
    node: Node,
    entry: Entry,
    children: Option<Arc<Vec<u64>>>,
    reported: bool,
}

/// Runs on the thread that owns the image.
struct Tree<'a> {
    files: FileTree<'a>,
    /// Entry `id` is at `id - 1`; they are kept for as long as the drive is.
    slots: Vec<Slot>,
    open: VecDeque<(u64, Arc<FileData>)>,
    report: Report,
}

impl Tree<'_> {
    fn slot(&mut self, id: u64) -> Result<&mut Slot> {
        (id as usize)
            .checked_sub(1)
            .and_then(|i| self.slots.get_mut(i))
            .ok_or_else(|| Error::other("no such file"))
    }

    fn path(&self, id: u64) -> String {
        let mut parts = Vec::new();
        let mut at = id;
        while at > ROOT {
            let e = &self.slots[at as usize - 1].entry;
            parts.push(e.name.as_str());
            at = e.parent;
        }
        parts.reverse();
        format!("/{}", parts.join("/"))
    }

    /// Tell the user, once for each file.
    fn complain(&mut self, id: u64, why: &str) {
        let path = self.path(id);
        if let Ok(s) = self.slot(id) {
            if !std::mem::replace(&mut s.reported, true) {
                (self.report)(&path, why);
            }
        }
    }

    fn children(&mut self, id: u64) -> Result<Arc<Vec<u64>>> {
        let slot = self.slot(id)?;
        if let Some(c) = &slot.children {
            return Ok(c.clone());
        }
        let dir = slot.node.clone();
        self.files.take_damage();
        let nodes = match self.files.list(&dir) {
            Ok(n) => n,
            Err(e) => {
                self.complain(id, &e.to_string());
                return Err(e);
            }
        };
        if self.files.take_damage() {
            self.complain(
                id,
                "part of this directory was unreadable at backup time; entries may be missing",
            );
        }
        let mut taken = HashSet::new();
        let mut ids = Vec::new();
        for node in nodes.into_iter().filter(|n| !n.internal) {
            // The file knows better than the directory what it is.
            let node = self.files.stat(&node).unwrap_or(node);
            let new = self.slots.len() as u64 + 1;
            self.slots.push(Slot {
                entry: Entry {
                    id: new,
                    parent: id,
                    name: free_name(&node.name, &mut taken),
                    kind: node.kind.clone(),
                    size: node.size,
                    modified: node.modified,
                },
                node,
                children: None,
                reported: false,
            });
            ids.push(new);
        }
        let ids = Arc::new(ids);
        self.slot(id)?.children = Some(ids.clone());
        Ok(ids)
    }

    fn data(&mut self, id: u64) -> Result<Arc<FileData>> {
        if let Some(i) = self.open.iter().position(|(n, _)| *n == id) {
            let hit = self.open.remove(i).expect("position is in range");
            let data = hit.1.clone();
            self.open.push_front(hit);
            return Ok(data);
        }
        let node = self.slot(id)?.node.clone();
        match self.files.contents(&node) {
            Ok(d) => {
                let d = Arc::new(d);
                self.open.truncate(OPEN_FILES - 1);
                self.open.push_front((id, d.clone()));
                Ok(d)
            }
            Err(e) => {
                self.complain(id, &e.to_string());
                Err(e)
            }
        }
    }

    fn read(&mut self, id: u64, offset: u64, len: usize) -> Result<Vec<u8>> {
        let data = self.data(id)?;
        let r = self.files.read_at(&data, offset, len);
        if let Err(e) = &r {
            self.complain(id, &e.to_string());
        }
        r
    }
}

type Job = Box<dyn FnOnce(&mut Tree) + Send>;

/// The files of an image, for any number of threads.
///
/// One thread owns the image and does the work, one request after another.
/// It ends with the last clone.
#[derive(Clone)]
pub struct Browser {
    jobs: Sender<Job>,
    info: Arc<VolumeInfo>,
}

impl Browser {
    /// `partition` as for [`FileTree::open`]. A differential image needs its
    /// parent attached.
    pub fn open(mut img: ImageReader, partition: Option<u32>, report: Report) -> Result<Self> {
        let (jobs, todo) = channel::<Job>();
        let (ready, opened) = channel();
        std::thread::Builder::new()
            .name("image".into())
            .spawn(move || {
                let created = img.metadata().created_unix as i64;
                let image_id = img.metadata().image_id.clone();
                let files = match FileTree::open(&mut img, partition) {
                    Ok(f) => f,
                    Err(e) => {
                        let _ = ready.send(Err(e));
                        return;
                    }
                };
                let info = VolumeInfo {
                    file_system: files.file_system(),
                    size: files.size(),
                    created,
                    image_id,
                    warnings: files.warnings().to_vec(),
                };
                let node = files.root();
                let mut tree = Tree {
                    slots: vec![Slot {
                        entry: Entry {
                            id: ROOT,
                            parent: ROOT,
                            name: String::new(),
                            kind: NodeKind::Dir,
                            size: 0,
                            modified: None,
                        },
                        node,
                        children: None,
                        reported: false,
                    }],
                    files,
                    open: VecDeque::new(),
                    report,
                };
                let _ = ready.send(Ok(info));
                for job in todo {
                    job(&mut tree);
                }
            })?;
        let info = opened
            .recv()
            .map_err(|_| Error::other("the image could not be opened"))??;
        Ok(Browser {
            jobs,
            info: Arc::new(info),
        })
    }

    pub fn info(&self) -> &VolumeInfo {
        &self.info
    }

    fn ask<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Tree) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let (tx, rx) = channel();
        let gone = || Error::other("the image is closed");
        self.jobs
            .send(Box::new(move |tree| {
                // A damaged volume must not take the whole drive down.
                let r = catch_unwind(AssertUnwindSafe(|| f(tree)))
                    .unwrap_or_else(|_| Err(Error::other("the file system is damaged here")));
                let _ = tx.send(r);
            }))
            .map_err(|_| gone())?;
        rx.recv().map_err(|_| gone())?
    }

    pub fn entry(&self, id: u64) -> Result<Entry> {
        self.ask(move |t| Ok(t.slot(id)?.entry.clone()))
    }

    /// The entries of a directory, always in the same order.
    pub fn list(&self, id: u64) -> Result<Vec<Entry>> {
        self.ask(move |t| {
            let ids = t.children(id)?;
            Ok(ids
                .iter()
                .map(|&c| t.slots[c as usize - 1].entry.clone())
                .collect())
        })
    }

    /// `None` when there is no such name.
    pub fn child(&self, dir: u64, name: &str) -> Result<Option<Entry>> {
        let name = name.to_string();
        self.ask(move |t| {
            let ids = t.children(dir)?;
            let of = |&&c: &&u64| t.slots[c as usize - 1].entry.name.as_str();
            let hit = ids.iter().find(|c| of(c) == name).or_else(|| {
                // Names here differ in more than case; see `free_name`.
                let low = name.to_lowercase();
                cfg!(windows)
                    .then(|| ids.iter().find(|c| of(c).to_lowercase() == low))
                    .flatten()
            });
            Ok(hit.map(|&c| t.slots[c as usize - 1].entry.clone()))
        })
    }

    /// Whether the contents can be had at all; found out before any of them
    /// are handed on.
    pub fn check(&self, id: u64) -> Result<()> {
        self.ask(move |t| t.data(id).map(|_| ()))
    }

    /// Up to `len` bytes; fewer only at the end of the file.
    pub fn read(&self, id: u64, offset: u64, len: usize) -> Result<Vec<u8>> {
        self.ask(move |t| t.read(id, offset, len))
    }
}

/// Paths found before, for a driver that asks by path.
#[derive(Default)]
pub struct Paths(std::sync::Mutex<HashMap<String, u64>>);

impl Paths {
    /// Look up a path whose parts are separated by `\`.
    pub fn find(&self, b: &Browser, path: &str) -> Result<Option<Entry>> {
        let mut at = b.entry(ROOT)?;
        let known = |k: &str| self.0.lock().ok().and_then(|m| m.get(k).copied());
        if let Some(id) = known(path) {
            return b.entry(id).map(Some);
        }
        for part in path.split('\\').filter(|p| !p.is_empty()) {
            if at.kind != NodeKind::Dir {
                return Ok(None);
            }
            match b.child(at.id, part)? {
                Some(e) => at = e,
                None => return Ok(None),
            }
        }
        if let Ok(mut m) = self.0.lock() {
            if m.len() > 10_000 {
                m.clear();
            }
            m.insert(path.to_string(), at.id);
        }
        Ok(Some(at))
    }
}

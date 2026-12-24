//! Taking files and directories out of an image, without mounting it.
//!
//! Nothing here may end in a file that merely looks right: whatever the image
//! does not hold -- space the file system called free, files left out of the
//! backup -- makes the file fail, and what was unreadable when the backup was
//! made is reported with the file it lies in.

use crate::error::{Error, Result};
use crate::exclude::Ranges;
use crate::files::{FileData, Node, NodeKind, Volume};
use crate::fsmap::parttable;
use crate::fsmap::{ReadAt, Window};
use crate::image::ImageReader;
use crate::partitions::{self, ImageView};
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Directories nested deeper than this are taken for damage.
const MAX_DEPTH: usize = 256;

#[derive(Debug, Clone, Default)]
pub struct ExtractOptions {
    /// Replace files that exist in the destination.
    pub overwrite: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ExtractReport {
    pub files: u64,
    pub dirs: u64,
    pub bytes: u64,
    /// Links are not created: path and target of each.
    pub links: Vec<(String, String)>,
    /// What could not be extracted, and why.
    pub failed: Vec<(String, String)>,
    /// Extracted, but holding places that could not be read at backup time.
    /// A directory, with `/` at its end, may lack entries.
    pub damaged: Vec<String>,
    /// Names this system does not allow, or that were taken: from and to.
    pub renamed: Vec<(String, String)>,
    pub warnings: Vec<String>,
}

impl ExtractReport {
    pub fn is_complete(&self) -> bool {
        self.failed.is_empty() && self.damaged.is_empty()
    }
}

/// Why a file is not what it was.
enum Loss {
    /// The image does not hold it.
    Absent(&'static str),
    /// Some of it was unreadable when the backup was made.
    Damaged,
}

/// A volume in an image whose files can be read here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileVolume {
    /// What [`FileTree::open`] wants for it; `None` for the image of a single
    /// volume.
    pub partition: Option<u32>,
    pub file_system: &'static str,
    pub size: u64,
}

/// All volumes [`FileTree::open`] can open in this image.
pub fn file_volumes(img: &mut ImageReader) -> Result<Vec<FileVolume>> {
    let mut view = ImageView::new(img)?;
    let Some(table) = parttable::read(&mut view)? else {
        let v = Volume::open(&mut view)?;
        return Ok(vec![FileVolume {
            partition: None,
            file_system: v.kind().name(),
            size: view.size(),
        }]);
    };
    let mut out = Vec::new();
    for p in &table.partitions {
        if p.is_ldm()
            || p.type_id == parttable::TypeId::BrokenContainer
            || partitions::is_omitted(view.image(), p)
        {
            continue;
        }
        if let Ok(v) = Volume::open(&mut Window::new(&mut view, p.start, p.len)) {
            out.push(FileVolume {
                partition: Some(p.number),
                file_system: v.kind().name(),
                size: p.len,
            });
        }
    }
    Ok(out)
}

/// The files on a volume inside an image.
pub struct FileTree<'a> {
    view: ImageView<'a>,
    /// Where in the image the volume lies.
    start: u64,
    len: u64,
    volume: Volume,
    excluded: Ranges,
    unreadable: Ranges,
}

impl<'a> FileTree<'a> {
    /// `partition` picks one from the image of a whole disk; it may be left
    /// out if only one of them holds files that can be read.
    pub fn open(img: &'a mut ImageReader, partition: Option<u32>) -> Result<Self> {
        let not_a_disk = partitions::no_table(img);
        let mut view = ImageView::new(img)?;
        let (start, len) = match (parttable::read(&mut view)?, partition) {
            (None, None) => (0, view.size()),
            (None, Some(_)) => return Err(not_a_disk),
            (Some(table), wanted) => {
                let mut usable = Vec::new();
                for p in &table.partitions {
                    if p.is_ldm() || p.type_id == parttable::TypeId::BrokenContainer {
                        continue;
                    }
                    if wanted.is_some_and(|n| n != p.number) {
                        continue;
                    }
                    if partitions::is_omitted(view.image(), p) {
                        if wanted.is_some() {
                            return Err(partitions::not_in_image(p.number));
                        }
                        continue;
                    }
                    let opened = Volume::open(&mut Window::new(&mut view, p.start, p.len));
                    match opened {
                        Ok(_) => usable.push(p),
                        Err(e) if wanted.is_some() => {
                            return Err(Error::other(format!("partition {}: {e}", p.number)))
                        }
                        Err(_) => {}
                    }
                }
                match usable[..] {
                    [p] => (p.start, p.len),
                    [] => {
                        return Err(Error::other(match wanted {
                            Some(n) => format!("the image has no usable partition {n}"),
                            None => "no partition in this image holds files that can be read \
                                     here (NTFS, FAT, exFAT, ext2/3/4)"
                                .to_string(),
                        }))
                    }
                    _ => {
                        let numbers: Vec<String> =
                            usable.iter().map(|p| p.number.to_string()).collect();
                        return Err(Error::other(format!(
                            "this is the image of a whole disk; say which partition is \
                             meant with --partition (files can be read from {})",
                            numbers.join(", ")
                        )));
                    }
                }
            }
        };
        let volume = Volume::open(&mut Window::new(&mut view, start, len))?;
        let meta = view.image().metadata();
        Ok(FileTree {
            excluded: Ranges::new(meta.excluded.clone()),
            unreadable: Ranges::new(meta.unreadable.clone()),
            view,
            start,
            len,
            volume,
        })
    }

    pub fn file_system(&self) -> &'static str {
        self.volume.kind().name()
    }

    pub fn warnings(&self) -> &[String] {
        &self.volume.warnings
    }

    pub fn lookup(&mut self, path: &str) -> Result<Node> {
        let mut w = Window::new(&mut self.view, self.start, self.len);
        self.volume.lookup(&mut w, path)
    }

    pub fn list(&mut self, dir: &Node) -> Result<Vec<Node>> {
        let mut w = Window::new(&mut self.view, self.start, self.len);
        self.volume.list(&mut w, dir)
    }

    /// Size, time and link target as the file itself has them; a directory
    /// may hold older ones.
    pub fn stat(&mut self, node: &Node) -> Result<Node> {
        let mut w = Window::new(&mut self.view, self.start, self.len);
        self.volume.stat(&mut w, node)
    }

    pub(crate) fn root(&self) -> Node {
        self.volume.root()
    }

    pub(crate) fn size(&self) -> u64 {
        self.len
    }

    /// Whether anything read since the last call was unreadable at backup
    /// time, and so came out as zeros.
    pub(crate) fn take_damage(&mut self) -> bool {
        self.view.take_touched_unreadable()
    }

    /// Where the contents of a file lie. Fails if the image lacks any of them.
    pub(crate) fn contents(&mut self, node: &Node) -> Result<FileData> {
        self.take_damage();
        let mut w = Window::new(&mut self.view, self.start, self.len);
        let data = self.volume.data(&mut w, node)?;
        if self.take_damage() {
            return Err(Error::other(
                "where it lies on the volume was unreadable at backup time",
            ));
        }
        match self.loss(&data.needed()) {
            Some(Loss::Absent(why)) => Err(Error::other(why)),
            // Other parts of the file may be fine; `read_at` tells.
            Some(Loss::Damaged) | None => Ok(data),
        }
    }

    /// A piece of a file; shorter only at its end. Fails where the source
    /// was unreadable at backup time.
    pub(crate) fn read_at(&mut self, data: &FileData, offset: u64, len: usize) -> Result<Vec<u8>> {
        self.take_damage();
        let mut w = Window::new(&mut self.view, self.start, self.len);
        let out = data.read_at(&mut w, offset, len)?;
        if self.take_damage() {
            return Err(Error::other(
                "this part of the file was unreadable at backup time",
            ));
        }
        Ok(out)
    }

    /// Whether everything in these ranges of the volume is in the image.
    fn loss(&self, needed: &[(u64, u64)]) -> Option<Loss> {
        let mut damaged = false;
        for &(at, len) in needed.iter().filter(|r| r.1 > 0) {
            let at = self.start.saturating_add(at);
            if self.excluded.overlaps(at, len) {
                return Some(Loss::Absent("it was left out of the backup (--exclude)"));
            }
            if !self.view.holds(at, len) {
                return Some(Loss::Absent(
                    "part of it is not in the image: the file system called that space free",
                ));
            }
            damaged |= self.unreadable.overlaps(at, len);
        }
        damaged.then_some(Loss::Damaged)
    }

    /// Extract `path` -- a file, or a directory with everything in it -- into
    /// the directory `dest`, which is created if need be. The root directory
    /// puts its entries there directly.
    ///
    /// A file that fails is reported and the rest goes on; only the
    /// destination failing ends the run. `progress` gets the path at hand and
    /// the bytes so far, and returns `false` to stop.
    pub fn extract(
        &mut self,
        path: &str,
        dest: &Path,
        opts: &ExtractOptions,
        progress: &mut dyn FnMut(&str, u64) -> bool,
    ) -> Result<ExtractReport> {
        let node = self.lookup(path)?;
        std::fs::create_dir_all(dest).map_err(|e| Error::Io {
            path: dest.to_path_buf(),
            source: e,
        })?;
        // Absolute, and on Windows in the form that knows no length limit.
        let dest = dest.canonicalize().map_err(|e| Error::Io {
            path: dest.to_path_buf(),
            source: e,
        })?;
        let mut run = Run {
            opts,
            progress,
            report: ExtractReport {
                warnings: self.volume.warnings.clone(),
                ..Default::default()
            },
            above: Vec::new(),
            streams: None,
        };
        if node.name.is_empty() {
            self.dir_contents(&node, "", &dest, &mut run)?;
        } else {
            let shown = format!("/{}", self.volume.split_path(path).join("/"));
            let mut taken = HashSet::new();
            self.one(&node, &shown, &dest, &mut taken, &mut run)?;
        }
        if let Some((first, n)) = run.streams {
            run.report.warnings.push(format!(
                "{n} file(s) have further NTFS data streams, which are not extracted, the \
                 first of them {first}"
            ));
        }
        Ok(run.report)
    }

    fn dir_contents(&mut self, dir: &Node, shown: &str, to: &Path, run: &mut Run) -> Result<()> {
        if run.above.len() >= MAX_DEPTH || run.above.contains(&dir.handle) {
            run.fail(
                shown,
                "the directory contains itself; the volume is damaged",
            );
            return Ok(());
        }
        self.view.take_touched_unreadable();
        let entries = match self.list(dir) {
            Ok(v) => v,
            Err(e) => {
                run.fail(shown, e);
                return Ok(());
            }
        };
        if self.view.take_touched_unreadable() {
            // Entries may be missing from it.
            run.report.damaged.push(format!("{shown}/"));
        }
        run.above.push(dir.handle);
        let mut taken = HashSet::new();
        for n in entries.iter().filter(|n| !n.internal) {
            self.one(n, &format!("{shown}/{}", n.name), to, &mut taken, run)?;
        }
        run.above.pop();
        Ok(())
    }

    fn one(
        &mut self,
        node: &Node,
        shown: &str,
        into: &Path,
        taken: &mut HashSet<String>,
        run: &mut Run,
    ) -> Result<()> {
        if !(run.progress)(shown, run.report.bytes) {
            return Err(Error::Cancelled);
        }
        let name = free_name(&node.name, taken);
        if name != node.name {
            run.report.renamed.push((shown.to_string(), name.clone()));
        }
        let to = into.join(&name);
        // The file knows better than the directory what it is and since when.
        let asked = self.stat(node);
        let node = asked.as_ref().unwrap_or(node);
        match &node.kind {
            NodeKind::Dir => {
                if let Err(e) = std::fs::create_dir(&to) {
                    let is_dir = std::fs::symlink_metadata(&to).is_ok_and(|m| m.is_dir());
                    if !is_dir {
                        run.fail(shown, e);
                        return Ok(());
                    }
                }
                run.report.dirs += 1;
                self.dir_contents(node, shown, &to, run)
            }
            NodeKind::File => self.file(node, shown, &to, run),
            NodeKind::Link(target) => {
                run.report.links.push((shown.to_string(), target.clone()));
                Ok(())
            }
            NodeKind::Special => {
                run.report
                    .links
                    .push((shown.to_string(), "a device or socket".into()));
                Ok(())
            }
        }
    }

    fn file(&mut self, node: &Node, shown: &str, to: &Path, run: &mut Run) -> Result<()> {
        let mut w = Window::new(&mut self.view, self.start, self.len);
        let data = match self.volume.data(&mut w, node) {
            Ok(d) => d,
            Err(e) => {
                run.fail(shown, e);
                return Ok(());
            }
        };
        let damaged = match self.loss(&data.needed()) {
            Some(Loss::Absent(why)) => {
                run.fail(shown, why);
                return Ok(());
            }
            Some(Loss::Damaged) => true,
            None => false,
        };

        if run.opts.overwrite {
            // Removed rather than opened: opening would follow a link.
            let _ = std::fs::remove_file(to);
        }
        let mut out = match OpenOptions::new().write(true).create_new(true).open(to) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                run.fail(shown, "it exists already in the destination (--overwrite)");
                return Ok(());
            }
            Err(e) => {
                run.fail(shown, e);
                return Ok(());
            }
        };

        let before = run.report.bytes;
        let mut write_error = None;
        let mut w = Window::new(&mut self.view, self.start, self.len);
        let read = data.read(&mut w, &mut |at, bytes| {
            if let Err(e) = put(&mut out, at, bytes) {
                write_error = Some(e);
                return Err(Error::other("writing failed"));
            }
            if !(run.progress)(shown, before + at + bytes.len() as u64) {
                return Err(Error::Cancelled);
            }
            Ok(())
        });
        // Holes and zeros at the end were not written.
        if read.is_ok() {
            write_error = out.set_len(data.size).err();
        }
        if let Some(e) = write_error {
            drop(out);
            let _ = std::fs::remove_file(to);
            return Err(Error::Io {
                path: to.to_path_buf(),
                source: e,
            });
        }
        if let Err(e) = read {
            drop(out);
            let _ = std::fs::remove_file(to);
            if matches!(e, Error::Cancelled) {
                return Err(e);
            }
            run.fail(shown, e);
            return Ok(());
        }
        set_time(&out, node.modified);
        let mut w = Window::new(&mut self.view, self.start, self.len);
        if self.volume.has_more(&mut w, node).unwrap_or(false) {
            run.streams.get_or_insert_with(|| (shown.to_string(), 0)).1 += 1;
        }
        run.report.files += 1;
        run.report.bytes += data.size;
        if damaged {
            run.report.damaged.push(shown.to_string());
        }
        Ok(())
    }
}

struct Run<'r> {
    opts: &'r ExtractOptions,
    progress: &'r mut dyn FnMut(&str, u64) -> bool,
    report: ExtractReport,
    /// The directories the current one lies in.
    above: Vec<crate::files::Handle>,
    /// Files with alternate data streams: the first, and how many.
    streams: Option<(String, u64)>,
}

impl Run<'_> {
    fn fail(&mut self, path: &str, why: impl std::fmt::Display) {
        let path = if path.is_empty() { "/" } else { path };
        self.report.failed.push((path.to_string(), why.to_string()));
    }
}

fn put(f: &mut File, at: u64, bytes: &[u8]) -> std::io::Result<()> {
    f.seek(SeekFrom::Start(at))?;
    f.write_all(bytes)
}

fn set_time(f: &File, modified: Option<i64>) {
    let Some(secs) = modified else { return };
    let step = Duration::from_secs(secs.unsigned_abs());
    let t = if secs >= 0 {
        SystemTime::UNIX_EPOCH.checked_add(step)
    } else {
        SystemTime::UNIX_EPOCH.checked_sub(step)
    };
    if let Some(t) = t {
        let _ = f.set_modified(t);
    }
}

/// A name from an image, made safe to create here: it can never leave the
/// destination, name a device or address an alternate data stream.
pub fn safe_name(name: &str) -> String {
    let forbidden = |c: char| {
        c == '/'
            || c == '\0'
            || (cfg!(windows)
                && (c < ' ' || matches!(c, '<' | '>' | ':' | '"' | '\\' | '|' | '?' | '*')))
    };
    let mut s: String = name
        .chars()
        .map(|c| if forbidden(c) { '_' } else { c })
        .collect();
    if s.is_empty() || s == "." || s == ".." {
        return "_".repeat(s.len().max(1));
    }
    if cfg!(windows) {
        if s.ends_with(['.', ' ']) {
            s.pop();
            s.push('_');
        }
        let stem = s.split('.').next().unwrap_or("").trim_end().to_uppercase();
        let numbered = (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.chars().count() == 4
            && stem.ends_with(|c: char| c.is_ascii_digit() || "¹²³".contains(c));
        if numbered
            || matches!(
                stem.as_str(),
                "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
            )
        {
            s.insert(0, '_');
        }
    }
    s
}

/// [`safe_name`], and different from every name already used in this
/// directory -- which on Windows includes names differing only in case.
pub(crate) fn free_name(name: &str, taken: &mut HashSet<String>) -> String {
    let base = safe_name(name);
    let key = |s: &str| {
        if cfg!(windows) {
            s.to_lowercase()
        } else {
            s.to_string()
        }
    };
    let mut out = base.clone();
    let mut n = 2;
    while !taken.insert(key(&out)) {
        let p = PathBuf::from(&base);
        let stem = p.file_stem().unwrap_or_default().to_string_lossy();
        out = match p.extension() {
            Some(e) => format!("{stem} ({n}).{}", e.to_string_lossy()),
            None => format!("{stem} ({n})"),
        };
        n += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_cannot_leave_the_destination() {
        assert_eq!(safe_name(".."), "__");
        assert_eq!(safe_name("."), "_");
        assert_eq!(safe_name(""), "_");
        assert_eq!(safe_name("a/../b"), "a_.._b");
        assert_eq!(safe_name("ordinary name.txt"), "ordinary name.txt");
        assert_eq!(safe_name("Grüße.txt"), "Grüße.txt");
    }

    #[cfg(windows)]
    #[test]
    fn names_windows_would_misread_are_changed() {
        assert_eq!(safe_name(r"..\..\x"), ".._.._x");
        assert_eq!(safe_name("file:stream"), "file_stream");
        assert_eq!(safe_name("NUL"), "_NUL");
        assert_eq!(safe_name("com1.txt"), "_com1.txt");
        assert_eq!(safe_name("com12.txt"), "com12.txt");
        assert_eq!(safe_name("trailing."), "trailing_");
    }

    #[test]
    fn a_taken_name_gets_a_number() {
        let mut taken = HashSet::new();
        assert_eq!(free_name("a.txt", &mut taken), "a.txt");
        assert_eq!(free_name("a.txt", &mut taken), "a (2).txt");
        let other = free_name("A.TXT", &mut taken);
        assert_eq!(other, if cfg!(windows) { "A (3).TXT" } else { "A.TXT" });
    }
}

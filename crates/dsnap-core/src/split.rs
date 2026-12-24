//! A single logical byte stream spread over one or more files.
//!
//! The original tool caps each image file (`-L`, default 1450 MB) so
//! images fit on FAT32 volumes and optical media. `dsnap` does the same:
//! the first part keeps the given name, further parts get a `.002`,
//! `.003`, ... suffix. Every part except the last is exactly `split_size`
//! bytes, which makes mapping a logical offset to a part pure arithmetic.

use crate::error::{Error, IoPathExt, Result};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Build the path of part `n` (1-based) given the base path.
pub fn part_path(base: &Path, n: u32) -> PathBuf {
    if n <= 1 {
        base.to_path_buf()
    } else {
        let mut s = base.as_os_str().to_os_string();
        s.push(format!(".{n:03}"));
        PathBuf::from(s)
    }
}

/// What an image is called until it is complete.
pub fn partial_path(base: &Path) -> PathBuf {
    let mut s = base.as_os_str().to_os_string();
    s.push(".partial");
    PathBuf::from(s)
}

/// The most parts a stream may have. The reader looks no further.
pub const MAX_PARTS: u32 = 9999;

/// Writes the logical stream, rolling over to a new file at `split_size`.
///
/// All of it goes to files of another name ([`partial_path`]). Only
/// [`SplitWriter::finish`] gives them the name asked for, so an image that
/// was there before stays whole until the new one is.
pub struct SplitWriter {
    /// The name asked for.
    wanted: PathBuf,
    /// The name written to.
    base: PathBuf,
    split_size: u64,
    /// Logical position of the next byte to be written.
    pos: u64,
    current_part: u32,
    file: File,
    parts: Vec<PathBuf>,
    finished: bool,
}

/// An image that was not finished is of no use, and must not lie around
/// looking like one: whatever ended the run, its parts go away again.
impl Drop for SplitWriter {
    fn drop(&mut self) {
        if !self.finished {
            for part in &self.parts {
                let _ = std::fs::remove_file(part);
            }
        }
    }
}

/// The smallest part size that makes sense. Anything below this is almost
/// certainly a unit mix-up, and would create a vast number of files.
pub const MIN_SPLIT_SIZE: u64 = 1024 * 1024;

/// Delete parts 2..n left over from an earlier run under the same name.
///
/// Without this, writing a smaller image over a larger one leaves the old
/// tail parts in place; the reader then finds them, sees a short part in
/// the middle, and refuses to open an image that is actually fine.
fn remove_stale_parts(base: &Path) -> Result<()> {
    let mut misses = 0;
    let mut n = 2u32;
    while n <= MAX_PARTS && misses < 16 {
        let p = part_path(base, n);
        if p.exists() {
            std::fs::remove_file(&p).path_ctx(&p)?;
            misses = 0;
        } else {
            misses += 1;
        }
        n += 1;
    }
    Ok(())
}

impl SplitWriter {
    /// `split_size` of `None` means a single unlimited file.
    pub fn create(base: &Path, split_size: Option<u64>) -> Result<Self> {
        crate::source::check_write_target(base)?;
        if let Some(n) = split_size {
            if n < MIN_SPLIT_SIZE {
                return Err(Error::other(format!(
                    "a part size of {n} bytes is too small; the minimum is {} bytes (1 MiB)",
                    MIN_SPLIT_SIZE
                )));
            }
        }
        let split_size = split_size.unwrap_or(u64::MAX);
        let wanted = base.to_path_buf();
        let base = &partial_path(base);
        // What a run that was killed left behind.
        remove_stale_parts(base)?;
        let p = part_path(base, 1);
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&p)
            .path_ctx(&p)?;
        Ok(SplitWriter {
            wanted,
            base: base.to_path_buf(),
            split_size,
            pos: 0,
            current_part: 1,
            file,
            parts: vec![p],
            finished: false,
        })
    }

    pub fn position(&self) -> u64 {
        self.pos
    }

    pub fn part_count(&self) -> u32 {
        self.current_part
    }

    fn roll_to(&mut self, part: u32) -> Result<()> {
        if part > MAX_PARTS {
            return Err(Error::other(format!(
                "the image would need more than {MAX_PARTS} parts; use a larger part size"
            )));
        }
        // Not written to again, so this is the last chance to hear of an error.
        self.file.sync_all()?;
        let p = part_path(&self.base, part);
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&p)
            .path_ctx(&p)?;
        self.file = file;
        self.current_part = part;
        if self.parts.len() < part as usize {
            self.parts.push(p);
        }
        Ok(())
    }

    /// Append `buf` to the logical stream, splitting across parts as needed.
    pub fn write_all(&mut self, mut buf: &[u8]) -> Result<()> {
        while !buf.is_empty() {
            let part = (self.pos / self.split_size) as u32 + 1;
            if part != self.current_part {
                self.roll_to(part)?;
            }
            let room = self.split_size - (self.pos % self.split_size);
            let n = room.min(buf.len() as u64) as usize;
            self.file.write_all(&buf[..n])?;
            self.pos += n as u64;
            buf = &buf[n..];
        }
        Ok(())
    }

    /// Overwrite bytes at an absolute logical offset. Used to patch the
    /// header's trailer locator once the trailer position is known.
    ///
    /// Only supports writes that stay inside a single part, which is all
    /// the header patch needs.
    pub fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<()> {
        let part = (offset / self.split_size) as u32 + 1;
        let within = offset % self.split_size;
        if within + buf.len() as u64 > self.split_size {
            return Err(Error::other("write_at would cross a part boundary"));
        }
        let p = part_path(&self.base, part);
        let mut f = OpenOptions::new().write(true).open(&p).path_ctx(&p)?;
        f.seek(SeekFrom::Start(within))?;
        f.write_all(buf)?;
        f.sync_all()?;
        Ok(())
    }

    pub fn finish(mut self) -> Result<Vec<PathBuf>> {
        self.file.flush()?;
        self.file.sync_all()?;
        // Complete from here on: whatever happens now, it is not thrown away.
        self.finished = true;
        let new = std::mem::take(&mut self.parts);
        // Windows does not rename a file somebody holds open for writing.
        drop(std::mem::replace(&mut self.file, File::open(&new[0])?));
        let base = self.base.clone();
        let wanted = self.wanted.clone();
        drop(self);
        put_in_place(&new, &wanted).map_err(|e| {
            Error::other(format!(
                "the image is complete, but could not be given its name, {}: {e}. It is \
                 called {} now; rename it by hand",
                wanted.display(),
                base.display()
            ))
        })
    }
}

/// Give the finished parts their names. Parts of an image that has them now
/// are moved aside first and deleted last; if anything goes wrong they get
/// their names back.
fn put_in_place(new: &[PathBuf], wanted: &Path) -> Result<Vec<PathBuf>> {
    let mut old = Vec::new();
    let mut misses = 0;
    for n in 1..=MAX_PARTS {
        let p = part_path(wanted, n);
        if p.exists() {
            old.push(p);
            misses = 0;
        } else {
            misses += 1;
            if misses == 16 {
                break;
            }
        }
    }
    let aside = |p: &Path| {
        let mut s = p.as_os_str().to_os_string();
        s.push(".old");
        PathBuf::from(s)
    };
    let mut steps: Vec<(PathBuf, PathBuf)> = Vec::new();
    // One file over one file is a single step that cannot be interrupted.
    if !(new.len() == 1 && old.len() <= 1) {
        steps.extend(old.iter().map(|p| (p.clone(), aside(p))));
    }
    let names: Vec<PathBuf> = (1..=new.len() as u32)
        .map(|n| part_path(wanted, n))
        .collect();
    steps.extend(new.iter().cloned().zip(names.iter().cloned()));
    for (i, (from, to)) in steps.iter().enumerate() {
        if let Err(e) = rename_patiently(from, to) {
            for (from, to) in steps[..i].iter().rev() {
                let _ = std::fs::rename(to, from);
            }
            return Err(Error::Io {
                path: from.clone(),
                source: e,
            });
        }
    }
    for p in &old {
        let _ = std::fs::remove_file(aside(p));
    }
    Ok(names)
}

/// A virus scanner likes to look at a file that has just been written, and
/// Windows does not rename it meanwhile.
fn rename_patiently(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut left = 20;
    loop {
        match std::fs::rename(from, to) {
            Err(e) if left > 0 && e.kind() == std::io::ErrorKind::PermissionDenied => {
                left -= 1;
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
            other => return other,
        }
    }
}

/// Reads a logical stream that may be spread over several parts.
pub struct SplitReader {
    parts: Vec<(PathBuf, u64)>,
    files: Vec<Option<File>>,
    split_size: u64,
    total_len: u64,
}

impl SplitReader {
    /// Open an image stream. Parts are discovered by probing `.002`, `.003`, ...
    /// until one is missing.
    pub fn open(base: &Path) -> Result<Self> {
        let first = part_path(base, 1);
        let first_len = std::fs::metadata(&first).path_ctx(&first)?.len();
        let mut parts = vec![(first, first_len)];
        let mut n = 2u32;
        loop {
            let p = part_path(base, n);
            match std::fs::metadata(&p) {
                Ok(m) => {
                    parts.push((p, m.len()));
                    n += 1;
                }
                Err(_) => break,
            }
            if n > MAX_PARTS {
                break;
            }
        }
        // Every part but the last has the same length, which is the split size.
        let split_size = if parts.len() > 1 {
            parts[0].1
        } else {
            u64::MAX
        };
        if split_size == 0 {
            return Err(Error::other("first image part is empty"));
        }
        // A part in the middle with the wrong length means a part is missing.
        for (i, (p, len)) in parts.iter().enumerate() {
            if i + 1 < parts.len() && *len != split_size {
                return Err(Error::other(format!(
                    "image part {} has {} bytes, expected {} -- a part is missing or truncated",
                    p.display(),
                    len,
                    split_size
                )));
            }
        }
        let total_len = parts.iter().map(|(_, l)| *l).sum();
        let files = (0..parts.len()).map(|_| None).collect();
        Ok(SplitReader {
            parts,
            files,
            split_size,
            total_len,
        })
    }

    pub fn total_len(&self) -> u64 {
        self.total_len
    }

    pub fn part_count(&self) -> u32 {
        self.parts.len() as u32
    }

    pub fn part_paths(&self) -> Vec<PathBuf> {
        self.parts.iter().map(|(p, _)| p.clone()).collect()
    }

    fn file(&mut self, idx: usize) -> Result<&mut File> {
        if self.files[idx].is_none() {
            let p = &self.parts[idx].0;
            self.files[idx] = Some(File::open(p).path_ctx(p)?);
        }
        Ok(self.files[idx].as_mut().unwrap())
    }

    /// Read exactly `buf.len()` bytes starting at logical `offset`.
    pub fn read_exact_at(&mut self, mut offset: u64, buf: &mut [u8]) -> Result<()> {
        if offset + buf.len() as u64 > self.total_len {
            return Err(Error::CorruptTrailer(format!(
                "read of {} bytes at {} runs past the end of the image ({} bytes)",
                buf.len(),
                offset,
                self.total_len
            )));
        }
        let mut written = 0usize;
        while written < buf.len() {
            let idx = (offset / self.split_size) as usize;
            let within = offset % self.split_size;
            let part_len = self.parts[idx].1;
            let room = part_len.saturating_sub(within);
            if room == 0 {
                return Err(Error::other("unexpected end of image part"));
            }
            let n = room.min((buf.len() - written) as u64) as usize;
            let f = self.file(idx)?;
            f.seek(SeekFrom::Start(within))?;
            f.read_exact(&mut buf[written..written + n])?;
            written += n;
            offset += n as u64;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn part_naming() {
        let b = Path::new("/x/img.dsna");
        assert_eq!(part_path(b, 1), PathBuf::from("/x/img.dsna"));
        assert_eq!(part_path(b, 2), PathBuf::from("/x/img.dsna.002"));
        assert_eq!(part_path(b, 12), PathBuf::from("/x/img.dsna.012"));
    }

    #[test]
    fn split_roundtrip_across_parts() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("img.dsna");
        let part = MIN_SPLIT_SIZE;
        let data: Vec<u8> = (0..(part as usize * 9 + 777))
            .map(|i| (i % 251) as u8)
            .collect();

        let mut w = SplitWriter::create(&base, Some(part)).unwrap();
        // Write in awkward chunk sizes so chunks straddle part boundaries.
        for c in data.chunks(33_333) {
            w.write_all(c).unwrap();
        }
        assert_eq!(w.position(), data.len() as u64);
        let parts = w.finish().unwrap();
        assert_eq!(parts.len(), 10);

        let mut r = SplitReader::open(&base).unwrap();
        assert_eq!(r.total_len(), data.len() as u64);
        let mut back = vec![0u8; data.len()];
        r.read_exact_at(0, &mut back).unwrap();
        assert_eq!(back, data);

        // Random-access reads that cross a part boundary.
        let at = part as usize - 300;
        let mut piece = vec![0u8; 700];
        r.read_exact_at(at as u64, &mut piece).unwrap();
        assert_eq!(piece, data[at..at + 700]);
    }

    #[test]
    fn an_absurd_part_size_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("img.dsna");
        // 1450 bytes instead of 1450 MiB would make millions of files.
        assert!(SplitWriter::create(&base, Some(1450)).is_err());
        assert!(SplitWriter::create(&base, Some(0)).is_err());
    }

    #[test]
    fn stale_parts_from_a_bigger_run_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("img.dsna");
        let part = MIN_SPLIT_SIZE;

        // First run: five parts.
        let mut w = SplitWriter::create(&base, Some(part)).unwrap();
        w.write_all(&vec![7u8; part as usize * 4 + 10]).unwrap();
        assert_eq!(w.finish().unwrap().len(), 5);
        assert!(part_path(&base, 5).exists());

        // Second run, same name, only two parts.
        let payload = vec![9u8; part as usize + 10];
        let mut w = SplitWriter::create(&base, Some(part)).unwrap();
        w.write_all(&payload).unwrap();
        assert_eq!(w.finish().unwrap().len(), 2);

        // The old tail must be gone, or the image cannot be opened.
        assert!(!part_path(&base, 3).exists());
        assert!(!part_path(&base, 5).exists());

        let mut r = SplitReader::open(&base).unwrap();
        assert_eq!(r.part_count(), 2);
        assert_eq!(r.total_len(), payload.len() as u64);
        let mut back = vec![0u8; payload.len()];
        r.read_exact_at(0, &mut back).unwrap();
        assert_eq!(back, payload);
    }

    #[test]
    fn write_at_patches_the_header() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("img.dsna");
        let mut w = SplitWriter::create(&base, Some(MIN_SPLIT_SIZE)).unwrap();
        w.write_all(&vec![0u8; 2000]).unwrap();
        w.write_at(4, b"ABCD").unwrap();
        w.finish().unwrap();

        let mut r = SplitReader::open(&base).unwrap();
        let mut b = [0u8; 4];
        r.read_exact_at(4, &mut b).unwrap();
        assert_eq!(&b, b"ABCD");
    }

    #[test]
    fn single_file_stream() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("one.dsna");
        let mut w = SplitWriter::create(&base, None).unwrap();
        w.write_all(b"hello world").unwrap();
        let parts = w.finish().unwrap();
        assert_eq!(parts.len(), 1);
        let mut r = SplitReader::open(&base).unwrap();
        assert_eq!(r.part_count(), 1);
        let mut b = vec![0u8; 11];
        r.read_exact_at(0, &mut b).unwrap();
        assert_eq!(&b, b"hello world");
    }
}

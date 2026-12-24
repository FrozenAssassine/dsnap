//! Getting what can be got from a disk with bad sectors.

use crate::error::{Error, Result};
use crate::fsmap::ReadAt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// More than this unreadable, and the disk is failing as a whole: hours of
/// retries do it harm, and the image would be worth little.
pub const MAX_BAD_BYTES: u64 = 256 << 20;

pub struct Salvage {
    /// How often a failed read is tried again.
    pub retries: u32,
    /// Go on past what stays unreadable, with zeros in its place.
    pub skip: bool,
    /// Wait before each retry.
    pub pause: Duration,
    /// Smallest piece that can be read on its own.
    pub sector: u64,
    /// What was given up on, merged and in order.
    pub bad: Vec<(u64, u64)>,
    /// Reads that failed first and then worked.
    pub recovered: u64,
}

/// Does this error say something about the place that was read? Anything
/// else -- no rights, no such device -- would repeat itself everywhere.
fn is_media_error(e: &Error) -> bool {
    let (Error::Io { source, .. } | Error::Io2(source)) = e else {
        return false;
    };
    let Some(code) = source.raw_os_error() else {
        return false;
    };
    if cfg!(windows) {
        // CRC, sector not found, read fault, general failure, semaphore
        // timeout, I/O device error, disk operation failed.
        matches!(code, 23 | 27 | 30 | 31 | 121 | 1117 | 1127)
    } else {
        // EIO, ENODATA, EILSEQ, ETIMEDOUT, EREMOTEIO, EBADMSG
        matches!(code, 5 | 61 | 74 | 84 | 110 | 121)
    }
}

impl Salvage {
    /// `src` failed to read `buf` at `at` with `first`: do what can be done.
    /// `go_on` is asked now and then whether to continue.
    pub fn recover(
        &mut self,
        first: Error,
        src: &mut dyn ReadAt,
        at: u64,
        buf: &mut [u8],
        go_on: &mut dyn FnMut() -> bool,
    ) -> Result<()> {
        if !is_media_error(&first) {
            return Err(first);
        }
        for _ in 0..self.retries {
            if !go_on() {
                return Err(Error::Cancelled);
            }
            std::thread::sleep(self.pause);
            if src.read_at(at, buf).is_ok() {
                self.recovered += 1;
                return Ok(());
            }
        }
        if !self.skip {
            return Err(Error::other(format!(
                "{first}\nThe {} bytes at offset {at} cannot be read; the disk is probably \
                 damaged. --skip-bad-sectors backs up everything else.",
                buf.len()
            )));
        }
        // A disk that has gone away fails everywhere, and must not become an
        // image full of zeros.
        let size = src.size();
        let mut probe = vec![0u8; self.sector as usize];
        // Around the place and not all over the disk: a shadow copy can be
        // gone while the rest of the disk, which is not read from it, is fine.
        let near = [4u64, 16, 64, 256].into_iter().flat_map(|mib| {
            let d = mib << 20;
            [at.checked_sub(d), at.checked_add(d)]
        });
        let whole = [0, size / 2, size.saturating_sub(self.sector)];
        let mut spots: Vec<u64> = near.flatten().filter(|s| s + self.sector <= size).collect();
        if spots.is_empty() {
            spots.extend(whole);
        }
        let alive = spots.iter().any(|s| {
            src.read_at(s / self.sector * self.sector, &mut probe)
                .is_ok()
        });
        if !alive {
            return Err(Error::other(format!(
                "{first}\nNothing near it can be read any more either. The disk, or the \
                 shadow copy it was read from, is gone"
            )));
        }
        self.halves(src, at, buf, go_on)
    }

    /// Read by halves down to single sectors, zeroing those that fail.
    fn halves(
        &mut self,
        src: &mut dyn ReadAt,
        at: u64,
        buf: &mut [u8],
        go_on: &mut dyn FnMut() -> bool,
    ) -> Result<()> {
        let len = buf.len() as u64;
        if len > self.sector {
            let half = len.div_ceil(self.sector) / 2 * self.sector;
            let (a, b) = buf.split_at_mut(half as usize);
            for (at, part) in [(at, a), (at + half, b)] {
                if !go_on() {
                    return Err(Error::Cancelled);
                }
                match src.read_at(at, part) {
                    Ok(()) => {}
                    Err(e) if is_media_error(&e) => self.halves(src, at, part, go_on)?,
                    Err(e) => return Err(e),
                }
            }
            return Ok(());
        }
        for _ in 0..self.retries.min(1) {
            std::thread::sleep(self.pause / 4);
            if src.read_at(at, buf).is_ok() {
                self.recovered += 1;
                return Ok(());
            }
        }
        buf.fill(0);
        match self.bad.last_mut() {
            Some(last) if last.0 + last.1 == at => last.1 += len,
            _ => self.bad.push((at, len)),
        }
        if self.bad_bytes() > MAX_BAD_BYTES {
            return Err(Error::other(format!(
                "more than {} MiB of the disk cannot be read. It is failing; copy it with a \
                 tool made for that (GNU ddrescue) and back up the copy.",
                MAX_BAD_BYTES >> 20
            )));
        }
        Ok(())
    }

    pub fn bad_bytes(&self) -> u64 {
        self.bad.iter().map(|b| b.1).sum()
    }
}

/// The log beside an image: `x.dsna.bad-sectors.txt`.
pub fn log_path(image: &Path) -> PathBuf {
    let mut s = image.as_os_str().to_os_string();
    s.push(".bad-sectors.txt");
    PathBuf::from(s)
}

pub fn write_log(path: &Path, source: &str, sector: u64, bad: &[(u64, u64)]) -> Result<()> {
    let mut s = format!(
        "Unreadable on {source}; zeros in the image.\nSectors are of {sector} bytes.\n\n\
         {:>16} {:>14} {:>16} {:>10}\n",
        "offset", "bytes", "first sector", "sectors"
    );
    for &(at, len) in bad {
        s.push_str(&format!(
            "{at:>16} {len:>14} {:>16} {:>10}\n",
            at / sector,
            len.div_ceil(sector)
        ));
    }
    std::fs::write(path, s).map_err(|e| Error::Io {
        path: path.to_path_buf(),
        source: e,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A disk whose sectors fail as told: `(sector, how many times)`.
    struct Faulty {
        data: Vec<u8>,
        bad: Vec<(u64, u32)>,
        gone: bool,
        code: i32,
    }

    const EIO: i32 = if cfg!(windows) { 23 } else { 5 };

    impl ReadAt for Faulty {
        fn read_at(&mut self, at: u64, buf: &mut [u8]) -> Result<()> {
            let end = at + buf.len() as u64;
            let mut fail = self.gone;
            for (s, left) in &mut self.bad {
                if *left > 0 && *s * 512 < end && at < (*s + 1) * 512 {
                    *left -= 1;
                    fail = true;
                }
            }
            if fail {
                return Err(std::io::Error::from_raw_os_error(self.code).into());
            }
            buf.copy_from_slice(&self.data[at as usize..end as usize]);
            Ok(())
        }
        fn size(&self) -> u64 {
            self.data.len() as u64
        }
    }

    fn disk(bad: &[(u64, u32)]) -> Faulty {
        Faulty {
            data: (0..256 * 512).map(|i| (i / 512 + 1) as u8).collect(),
            bad: bad.to_vec(),
            gone: false,
            code: EIO,
        }
    }

    fn run(d: &mut Faulty, retries: u32, skip: bool) -> (Result<()>, Salvage, Vec<u8>) {
        let mut s = Salvage {
            retries,
            skip,
            pause: Duration::ZERO,
            sector: 512,
            bad: Vec::new(),
            recovered: 0,
        };
        let mut buf = vec![0xEEu8; 64 * 512];
        let r = match d.read_at(64 * 512, &mut buf) {
            Ok(()) => Ok(()),
            Err(e) => s.recover(e, d, 64 * 512, &mut buf, &mut || true),
        };
        (r, s, buf)
    }

    #[test]
    fn a_passing_fault_is_retried_away() {
        let mut d = disk(&[(70, 2)]);
        let (r, s, buf) = run(&mut d, 2, false);
        r.unwrap();
        assert_eq!(s.recovered, 1);
        assert!(s.bad.is_empty());
        assert_eq!(buf, d.data[64 * 512..128 * 512]);
    }

    #[test]
    fn only_the_bad_sectors_are_lost() {
        let mut d = disk(&[(70, u32::MAX), (71, u32::MAX), (127, u32::MAX)]);
        let (r, s, buf) = run(&mut d, 1, true);
        r.unwrap();
        assert_eq!(s.bad, [(70 * 512, 1024), (127 * 512, 512)]);
        let mut want = d.data[64 * 512..128 * 512].to_vec();
        want[6 * 512..8 * 512].fill(0);
        want[63 * 512..].fill(0);
        assert!(buf == want);
    }

    #[test]
    fn without_permission_to_skip_it_is_an_error() {
        let (r, _, _) = run(&mut disk(&[(70, u32::MAX)]), 1, false);
        assert!(r.unwrap_err().to_string().contains("--skip-bad-sectors"));
    }

    #[test]
    fn a_disk_that_is_gone_is_not_a_disk_of_zeros() {
        let mut d = disk(&[]);
        d.gone = true;
        let (r, s, _) = run(&mut d, 1, true);
        assert!(r.is_err() && s.bad.is_empty());
        // Nor is any other error taken for a bad sector.
        let mut d = disk(&[(70, 1)]);
        d.code = if cfg!(windows) { 5 } else { 13 };
        let (r, _, _) = run(&mut d, 1, true);
        assert!(r.is_err());
    }
}

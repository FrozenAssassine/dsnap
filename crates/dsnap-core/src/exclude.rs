//! Leaving files out of a backup by name (`--exclude`).
//!
//! The image is one of blocks, so a file left out does not vanish from it:
//! its directory entry stays, with its size, and its contents become zeros.
//! That is what one wants for page files, caches and temporary files, and
//! `extract` refuses to pass such a file off as real.
//!
//! Only clusters belonging to nothing but the excluded files are touched.
//! The file system's own files and directories never are, and a file with
//! several names (hard links) only if the patterns match all of them.

use crate::error::{Error, Result};
use crate::files::{Handle, Node, NodeKind, Volume};
use crate::fsmap;
use crate::fsmap::parttable::{self, TypeId};
use crate::fsmap::{ReadAt, Window};
use std::collections::{HashMap, HashSet};

/// `**` in a pattern.
const ANY_DEPTH: &str = "**";
const MAX_PARTS: usize = 60;

/// A pattern, taken apart.
///
/// Without a separator it is a name to look for in every directory. With
/// one it is a path from the root of the volume. `*` and `?` stand for any
/// characters within a name, `**` for any number of directories. A pattern
/// matching a directory covers everything in it.
#[derive(Debug, Clone)]
pub struct Pattern {
    parts: Vec<String>,
}

impl Pattern {
    /// `source_id` is what is being backed up: a drive letter in front of
    /// the pattern has to be that one.
    pub fn parse(text: &str, source_id: &str) -> Result<Self> {
        let fail = |why: &str| Error::other(format!("--exclude {text}: {why}"));
        let b = text.as_bytes();
        let path = if b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic() {
            let drive = source_id.trim_end_matches(['\\', '/']);
            if !drive.eq_ignore_ascii_case(&text[..2]) {
                return Err(fail(
                    "the drive letter is not the one being backed up; paths start at the \
                     root of the volume",
                ));
            }
            &text[2..]
        } else {
            text
        };
        let separator = ['/', '\\'];
        let mut parts: Vec<String> = path
            .split(separator)
            .filter(|p| !p.is_empty() && *p != ".")
            .map(str::to_string)
            .collect();
        if parts.is_empty() {
            return Err(fail("that is the whole volume"));
        }
        if parts.iter().all(|p| p.chars().all(|c| c == '*')) {
            return Err(fail("that matches everything"));
        }
        if parts.len() >= MAX_PARTS {
            return Err(fail("too many directories"));
        }
        if !path.trim_end_matches(separator).contains(separator) {
            parts.insert(0, ANY_DEPTH.to_string());
        }
        Ok(Pattern { parts })
    }

    /// Bit `n` of a state: parts up to `n` are matched, part `n` is next.
    fn start(&self) -> u64 {
        self.skip_depth(1)
    }

    /// `**` may also stand for nothing.
    fn skip_depth(&self, mut state: u64) -> u64 {
        for (i, p) in self.parts.iter().enumerate() {
            if state & (1 << i) != 0 && p == ANY_DEPTH {
                state |= 1 << (i + 1);
            }
        }
        state
    }

    /// The state inside the entry `name`; zero if nothing below can match.
    fn step(&self, state: u64, name: &str, ignore_case: bool) -> u64 {
        let mut next = 0;
        for (i, p) in self.parts.iter().enumerate() {
            if state & (1 << i) == 0 {
                continue;
            }
            if p == ANY_DEPTH {
                next |= 1 << i;
            } else if matches(p, name, ignore_case) {
                next |= 1 << (i + 1);
            }
        }
        self.skip_depth(next)
    }

    fn is_match(&self, state: u64) -> bool {
        state & (1 << self.parts.len()) != 0
    }
}

/// `*` and `?` within one name.
fn matches(pattern: &str, name: &str, ignore_case: bool) -> bool {
    let fold = |s: &str| -> Vec<char> {
        if ignore_case {
            s.to_lowercase().chars().collect()
        } else {
            s.chars().collect()
        }
    };
    let (p, n) = (fold(pattern), fold(name));
    let (mut i, mut k) = (0, 0);
    // Where to go on when a `*` has to take one more character.
    let mut retry: Option<(usize, usize)> = None;
    while k < n.len() {
        if i < p.len() && p[i] == '*' {
            retry = Some((i + 1, k));
            i += 1;
        } else if i < p.len() && (p[i] == '?' || p[i] == n[k]) {
            i += 1;
            k += 1;
        } else if let Some((after, taken)) = retry {
            retry = Some((after, taken + 1));
            i = after;
            k = taken + 1;
        } else {
            return false;
        }
    }
    p[i..].iter().all(|&c| c == '*')
}

/// Sorted byte ranges that do not touch one another.
#[derive(Debug, Clone, Default)]
pub struct Ranges(Vec<(u64, u64)>);

impl Ranges {
    pub fn new(mut v: Vec<(u64, u64)>) -> Self {
        v.sort_unstable();
        let mut out: Vec<(u64, u64)> = Vec::new();
        for (at, len) in v.into_iter().filter(|r| r.1 > 0) {
            match out.last_mut() {
                Some(last) if at <= last.0 + last.1 => {
                    last.1 = last.1.max(at + len - last.0);
                }
                _ => out.push((at, len)),
            }
        }
        Ranges(out)
    }

    pub fn as_slice(&self) -> &[(u64, u64)] {
        &self.0
    }

    pub fn total(&self) -> u64 {
        self.0.iter().map(|r| r.1).sum()
    }

    fn from(&self, at: u64) -> impl Iterator<Item = &(u64, u64)> {
        let first = self.0.partition_point(|r| r.0 + r.1 <= at);
        self.0[first..].iter()
    }

    /// All of `at..at + len` lies in one range.
    pub fn covers(&self, at: u64, len: u64) -> bool {
        self.from(at)
            .next()
            .is_some_and(|r| r.0 <= at && at + len <= r.0 + r.1)
    }

    pub fn overlaps(&self, at: u64, len: u64) -> bool {
        self.from(at)
            .next()
            .is_some_and(|r| r.0 < at.saturating_add(len))
    }

    /// Zero whatever part of `buf`, which lies at `at`, is in a range.
    pub fn blank(&self, at: u64, buf: &mut [u8]) {
        let end = at + buf.len() as u64;
        for &(start, len) in self.from(at).take_while(|r| r.0 < end) {
            let from = start.max(at) - at;
            let to = (start + len).min(end) - at;
            buf[from as usize..to as usize].fill(0);
        }
    }
}

/// What the patterns came to.
#[derive(Debug, Default)]
pub struct Excluded {
    pub ranges: Ranges,
    pub files: u64,
    pub warnings: Vec<String>,
}

/// Find what `patterns` match on `src`, a volume or a whole disk without the
/// partitions in `omitted`.
pub fn find(
    src: &mut dyn ReadAt,
    texts: &[String],
    patterns: &[Pattern],
    omitted: &Ranges,
) -> Result<Excluded> {
    let mut walk = Walk {
        patterns,
        hit: vec![false; patterns.len()],
        ranges: Vec::new(),
        files: 0,
        problems: Vec::new(),
        small: 0,
    };
    let table = parttable::read(src)?;
    let volumes = match &table {
        None => vec![(0, src.size())],
        Some(t) => t
            .partitions
            .iter()
            .filter(|p| !p.is_ldm() && p.type_id != TypeId::BrokenContainer)
            .filter(|p| !omitted.covers(p.start, p.len))
            .map(|p| (p.start, p.len))
            .collect(),
    };
    let mut readable = 0;
    let mut why = String::new();
    for (start, len) in volumes {
        let mut w = Window::new(src, start, len);
        match Volume::open(&mut w) {
            Ok(mut v) => {
                readable += 1;
                walk.volume(&mut w, &mut v, start);
            }
            Err(e) => {
                if fsmap::detect(&mut w)? != fsmap::FsKind::Unknown {
                    walk.problems.push(format!(
                        "--exclude: the partition at byte {start} was not searched: {e}"
                    ));
                }
                why = e.to_string();
            }
        }
    }
    let mut out = Excluded {
        ranges: Ranges::new(walk.ranges),
        files: walk.files,
        warnings: Vec::new(),
    };
    if walk.small > 0 {
        out.warnings.push(format!(
            "--exclude: {} matching file(s) are so small that the file system keeps them in \
             its own records; those stay in the image",
            walk.small
        ));
    }
    if readable == 0 {
        out.warnings
            .push(format!("--exclude had no effect, everything is in: {why}"));
        return Ok(out);
    }
    for (text, _) in texts.iter().zip(&walk.hit).filter(|(_, hit)| !**hit) {
        out.warnings
            .push(format!("--exclude {text} matched no file"));
    }
    let more = walk.problems.len().saturating_sub(5);
    walk.problems.truncate(5);
    out.warnings.extend(walk.problems);
    if more > 0 {
        out.warnings
            .push(format!("--exclude: {more} more such cases"));
    }
    Ok(out)
}

struct Walk<'a> {
    patterns: &'a [Pattern],
    hit: Vec<bool>,
    ranges: Vec<(u64, u64)>,
    files: u64,
    problems: Vec<String>,
    /// Files whose contents lie in the file system's own records.
    small: u64,
}

impl Walk<'_> {
    fn volume(&mut self, src: &mut dyn ReadAt, vol: &mut Volume, start: u64) {
        let ignore_case = vol.ignores_case();
        let states: Vec<u64> = self.patterns.iter().map(Pattern::start).collect();
        // The directories still to look at, and whether they are excluded.
        let mut todo = vec![(vol.root(), String::new(), states, false)];
        let mut seen: HashSet<Handle> = HashSet::new();
        // Files with several names: how many of them were matched.
        let mut linked: HashMap<Handle, (Node, String, u64, u64)> = HashMap::new();
        while let Some((dir, path, states, inside)) = todo.pop() {
            if !seen.insert(dir.handle) {
                continue; // a loop: the volume is damaged
            }
            let entries = match vol.list(src, &dir) {
                Ok(v) => v,
                Err(e) => {
                    self.problems
                        .push(format!("--exclude: {path}/ was not searched: {e}"));
                    continue;
                }
            };
            for n in entries.into_iter().filter(|n| !n.internal) {
                let mut below = Vec::with_capacity(states.len());
                let mut matched = inside;
                for (i, p) in self.patterns.iter().enumerate() {
                    let s = p.step(states[i], &n.name, ignore_case);
                    if p.is_match(s) {
                        matched = true;
                        self.hit[i] = true;
                    }
                    below.push(s);
                }
                let full = format!("{path}/{}", n.name);
                match n.kind {
                    NodeKind::Dir if matched || below.iter().any(|&s| s != 0) => {
                        todo.push((n, full, below, matched));
                    }
                    NodeKind::File if matched => match vol.links(src, &n) {
                        Ok(l) if l > 1 => {
                            let e = linked.entry(n.handle).or_insert((n, full, 0, l));
                            e.2 += 1;
                        }
                        Ok(_) => self.file(src, vol, &n, &full, start),
                        Err(e) => self.kept(&full, &e.to_string()),
                    },
                    _ => {}
                }
            }
        }
        for (n, path, found, links) in linked.into_values() {
            if found >= links {
                self.file(src, vol, &n, &path, start);
            } else {
                self.kept(&path, "it has other names that no pattern matches");
            }
        }
    }

    fn kept(&mut self, path: &str, why: &str) {
        self.problems.push(format!(
            "--exclude: {path} is in the image all the same: {why}"
        ));
    }

    fn file(&mut self, src: &mut dyn ReadAt, vol: &mut Volume, n: &Node, path: &str, start: u64) {
        let size = src.size();
        let data = match vol.data(src, n) {
            Ok(d) => d,
            Err(e) => return self.kept(path, &e.to_string()),
        };
        let runs = data.allocated();
        if runs
            .iter()
            .any(|&(at, len)| at.checked_add(len).map_or(true, |end| end > size))
        {
            return self.kept(path, "its place on the volume makes no sense");
        }
        if matches!(&data.content, crate::files::Content::Inline(b) if !b.is_empty()) {
            self.small += 1;
            return;
        }
        self.files += 1;
        self.ranges
            .extend(runs.into_iter().map(|(at, len)| (start + at, len)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hits(pattern: &str, path: &str) -> bool {
        let p = Pattern::parse(pattern, "C:").unwrap();
        let mut s = p.start();
        for part in path.split('/') {
            s = p.step(s, part, true);
            if p.is_match(s) {
                return true;
            }
        }
        false
    }

    #[test]
    fn patterns_mean_what_the_help_says() {
        // A bare name matches at any depth, and a directory with contents.
        assert!(hits("pagefile.sys", "pagefile.sys"));
        assert!(hits("node_modules", "work/web/node_modules/x/y.js"));
        assert!(hits("*.TMP", "a/b/c.tmp"));
        assert!(!hits("*.tmp", "a/b/c.tmpl"));
        // With a separator it starts at the root.
        assert!(hits(r"\pagefile.sys", "pagefile.sys"));
        assert!(!hits(r"\pagefile.sys", "backup/pagefile.sys"));
        assert!(hits(
            r"C:\Users\*\AppData\Local\Temp",
            "users/me/appdata/local/temp/a"
        ));
        assert!(!hits(r"\Users\*\Temp", "users/me/deeper/temp/a"));
        assert!(hits(r"\Users\**\Temp", "users/me/deeper/temp/a"));
        assert!(hits(r"\Users\**\Temp", "users/temp"));
        assert!(!hits("cache/x", "home/cache/x"));
        assert!(hits("Temp/", "windows/temp/x"));
        assert!(hits("a?c", "abc"));
        assert!(!hits("a?c", "ac"));
        assert!(hits("*a*b*", "xxaxxbxx"));
        assert!(!hits("*a*b", "xxaxxbx"));
    }

    #[test]
    fn patterns_that_cannot_be_meant_are_refused() {
        for p in ["", "/", "*", "**", r"\*\*", r"D:\x"] {
            assert!(Pattern::parse(p, "C:").is_err(), "{p}");
        }
        assert!(Pattern::parse(r"D:\x", "/dev/sda1").is_err());
    }

    #[test]
    fn ranges_cover_and_blank() {
        let r = Ranges::new(vec![(30, 10), (0, 10), (10, 5), (100, 0)]);
        assert_eq!(r.as_slice(), [(0, 15), (30, 10)]);
        assert!(r.covers(0, 15) && r.covers(31, 9));
        assert!(!r.covers(0, 16) && !r.covers(15, 1) && !r.covers(29, 2));
        let mut b = [1u8; 30];
        r.blank(10, &mut b); // 10..40
        let want: Vec<u8> = (10..40).map(|i| u8::from((15..30).contains(&i))).collect();
        assert_eq!(b.to_vec(), want);
    }
}

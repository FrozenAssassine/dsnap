//! Images that belong together because the same job makes them again and
//! again: which one a differential is taken against, and which are old.

use crate::error::{Error, IoPathExt, Result};
use crate::format::Metadata;
use crate::writer::same_file;
use crate::{hashfile, image, salvage, split, vars};
use std::path::{Path, PathBuf};

/// The images one job has made: same folder, same name pattern, same source
/// -- by name and by what is written on it -- and same computer. Anything else in the folder is none of its business.
pub struct Series {
    /// Everything in the folder that is an image.
    all: Vec<(PathBuf, Metadata)>,
    /// Which of them the job made.
    ours: Vec<bool>,
}

impl Series {
    /// `template` is the image name with its placeholders, as the job has it.
    /// `identity` is that of the source now. Images of another one, or that
    /// do not say, are not part of it.
    pub fn find(template: &str, source: &str, label: &str, identity: &str) -> Result<Series> {
        let path = Path::new(template);
        let dir = match path.parent() {
            Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
            _ => PathBuf::from("."),
        };
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if vars::varies(&dir.to_string_lossy()) {
            return Err(Error::other(
                "the folder of the image changes with the date, so earlier images of this \
                 job are not found; use such placeholders in the file name only",
            ));
        }
        let dir = PathBuf::from(vars::expand(&dir.to_string_lossy(), source, false));
        let computer = hostname::get()
            .ok()
            .map(|h| h.to_string_lossy().into_owned());
        let all = image::images_in(&dir);
        let ours = all
            .iter()
            .map(|(p, m)| {
                let file = p.file_name().map(|n| n.to_string_lossy().into_owned());
                m.source_label == label
                    && m.source_identity.as_deref() == Some(identity)
                    && m.computer_name == computer
                    && file.is_some_and(|f| vars::could_be(&name, source, &f))
            })
            .collect();
        Ok(Series { all, ours })
    }

    /// What may go now that `image` has been made and checked, as
    /// [`Series::outdated`] has it. `Err` says why nothing may.
    pub fn outdated_after(
        &self,
        image: &Path,
        keep: u32,
    ) -> std::result::Result<Vec<PathBuf>, &'static str> {
        let new = (0..self.all.len())
            .find(|&i| self.ours[i] && (self.all[i].0 == image || same_file(&self.all[i].0, image)))
            .ok_or("another disk or volume was read than the one looked at first")?;
        // An older image may well have what this one lacks.
        if !self.all[new].1.unreadable.is_empty() {
            return Err("parts of the source could not be read; replace the disk soon");
        }
        // With the clock set back, the new image looks like an old one.
        let at = self.all[new].1.created_unix;
        if (0..self.all.len()).any(|i| self.ours[i] && self.all[i].1.created_unix > at) {
            return Err("by its date the new image is older than others here; is the clock right?");
        }
        // Nor may an image go that holds what the job no longer asks for.
        let new = &self.all[new].1;
        let ours: Vec<bool> = self
            .all
            .iter()
            .zip(&self.ours)
            .map(|((_, m), &ours)| {
                ours && m.omitted == new.omitted && m.exclude_patterns == new.exclude_patterns
            })
            .collect();
        Ok(self.outdated(&ours, keep))
    }

    /// The images `id` builds on, the nearest first, ending with the full one;
    /// `None` if one of them is not here.
    fn line_of<'a>(&'a self, mut m: &'a Metadata) -> Option<Vec<usize>> {
        let mut out = Vec::new();
        while let Some(parent) = &m.parent {
            let mut found: Vec<usize> = (0..self.all.len())
                .filter(|&i| self.all[i].1.image_id == parent.image_id)
                .collect();
            found.sort_by_key(|&i| self.all[i].1.parent.is_some());
            let i = *found.first()?;
            if out.contains(&i) {
                return None;
            }
            out.push(i);
            m = &self.all[i].1;
        }
        Some(out)
    }

    /// The full images of the job, the newest first.
    fn fulls(&self, ours: &[bool]) -> Vec<usize> {
        let mut v: Vec<usize> = (0..self.all.len())
            .filter(|&i| ours[i] && self.all[i].1.parent.is_none())
            .collect();
        v.sort_by_key(|&i| std::cmp::Reverse((self.all[i].1.created_unix, &self.all[i].0)));
        v
    }

    /// What the next image is to be taken against: the newest full one, until
    /// `every` images -- it and its differentials -- are there. Then `None`,
    /// for a full image.
    pub fn base(&self, every: u32) -> Option<&Path> {
        let full = *self.fulls(&self.ours).first()?;
        let id = &self.all[full].1.image_id;
        let with = self
            .all
            .iter()
            .filter(|(_, m)| m.parent.as_ref().is_some_and(|p| &p.image_id == id))
            .count();
        (with as u64 + 1 < u64::from(every)).then(|| self.all[full].0.as_path())
    }

    /// The images older than the newest `keep` full ones, each before the one
    /// it builds on. An image that anything else still needs is not among
    /// them, whoever made that.
    fn outdated(&self, ours: &[bool], keep: u32) -> Vec<PathBuf> {
        let fulls = self.fulls(ours);
        let old: Vec<usize> = fulls.into_iter().skip(keep.max(1) as usize).collect();
        // Everything that builds on an old full image, with its line down to it.
        let mut goes = vec![false; self.all.len()];
        let mut depth = vec![0usize; self.all.len()];
        for i in 0..self.all.len() {
            if !ours[i] {
                continue;
            }
            match self.line_of(&self.all[i].1) {
                Some(line) => {
                    depth[i] = line.len();
                    goes[i] = old.contains(line.last().unwrap_or(&i));
                }
                None => continue, // its base is not here: not for us to judge
            }
        }
        // What stays keeps all it needs.
        for i in 0..self.all.len() {
            if !goes[i] {
                for k in self.line_of(&self.all[i].1).unwrap_or_default() {
                    goes[k] = false;
                }
            }
        }
        // An image whose line is broken names at least its own parent.
        for i in 0..self.all.len() {
            if goes[i] {
                continue;
            }
            if let Some(p) = &self.all[i].1.parent {
                for k in 0..self.all.len() {
                    if self.all[k].1.image_id == p.image_id {
                        goes[k] = false;
                        for n in self.line_of(&self.all[k].1).unwrap_or_default() {
                            goes[n] = false;
                        }
                    }
                }
            }
        }
        let mut out: Vec<usize> = (0..self.all.len()).filter(|&i| goes[i]).collect();
        out.sort_by_key(|&i| std::cmp::Reverse(depth[i]));
        out.into_iter().map(|i| self.all[i].0.clone()).collect()
    }
}

/// Delete an image: its parts, the last one first, and what lies beside it.
pub fn delete(image: &Path) -> Result<()> {
    let mut parts = Vec::new();
    for n in 1..=split::MAX_PARTS {
        let p = split::part_path(image, n);
        if !p.exists() {
            break;
        }
        parts.push(p);
    }
    for p in [hashfile::sidecar_path(image), salvage::log_path(image)] {
        if p.exists() {
            std::fs::remove_file(&p).path_ctx(&p)?;
        }
    }
    for p in parts.iter().rev() {
        std::fs::remove_file(p).path_ctx(p)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(id: &str, at: u64, parent: Option<&str>) -> Metadata {
        serde_json::from_value(serde_json::json!({
            "image_id": id, "tool_version": "", "created_unix": at, "source_label": "C:",
            "source_size": 1, "block_size": 4096, "block_count": 1, "codec": "store",
            "used_blocks_only": true, "filesystem": null, "computer_name": null,
            "split_size": null, "part_count": 1, "stored_blocks": 0, "stored_bytes": 0,
            "parent": parent.map(|p| serde_json::json!(
                {"image_id": p, "created_unix": 0, "source_label": "C:"})),
        }))
        .unwrap()
    }

    /// `(id, parent, ours)`, in the order they were made.
    fn series(list: &[(&str, Option<&str>, bool)]) -> Series {
        Series {
            all: list
                .iter()
                .enumerate()
                .map(|(i, (id, p, _))| (PathBuf::from(id), meta(id, i as u64, *p)))
                .collect(),
            ours: list.iter().map(|l| l.2).collect(),
        }
    }

    fn gone(s: &Series, keep: u32) -> Vec<String> {
        s.outdated(&s.ours, keep)
            .iter()
            .map(|p| p.display().to_string())
            .collect()
    }

    #[test]
    fn old_sets_go_differentials_first() {
        let s = series(&[
            ("f1", None, true),
            ("d1", Some("f1"), true),
            ("e1", Some("d1"), true),
            ("f2", None, true),
            ("d2", Some("f2"), true),
            ("f3", None, true),
        ]);
        assert_eq!(gone(&s, 2), ["e1", "d1", "f1"]);
        assert_eq!(gone(&s, 1), ["e1", "d1", "d2", "f1", "f2"]);
        assert!(gone(&s, 3).is_empty());
        // Nothing would be a strange number of backups to keep.
        assert_eq!(gone(&s, 0), gone(&s, 1));
    }

    #[test]
    fn what_is_still_needed_stays() {
        // Somebody else's differential builds on the first set.
        let s = series(&[
            ("f1", None, true),
            ("d1", Some("f1"), true),
            ("mine", Some("d1"), false),
            ("e1", Some("f1"), true),
            ("f2", None, true),
        ]);
        assert_eq!(gone(&s, 1), ["e1"]);
        // A full image of somebody else is neither counted nor deleted.
        let s = series(&[("f1", None, true), ("x", None, false), ("f2", None, true)]);
        assert_eq!(gone(&s, 2), [""; 0]);
        assert_eq!(gone(&s, 1), ["f1"]);
        // A differential whose base is gone is left for the user to judge.
        let s = series(&[
            ("d0", Some("lost"), true),
            ("f1", None, true),
            ("f2", None, true),
        ]);
        assert_eq!(gone(&s, 1), ["f1"]);
    }

    #[test]
    fn a_doubtful_new_image_costs_no_old_one() {
        let new = Path::new("f2");
        let mut s = series(&[("f1", None, true), ("f2", None, true), ("x", None, false)]);
        assert_eq!(s.outdated_after(new, 1).unwrap(), [Path::new("f1")]);
        assert!(s.outdated_after(Path::new("x"), 1).is_err());
        s.all[1].1.unreadable = vec![(0, 512)];
        assert!(s
            .outdated_after(new, 1)
            .unwrap_err()
            .contains("not be read"));
        s.all[1].1.unreadable.clear();
        // The older one has a partition, or files, the new one was not to have.
        s.all[1].1.omitted = vec![(4096, 4096)];
        assert!(s.outdated_after(new, 1).unwrap().is_empty());
        s.all[0].1.omitted = vec![(4096, 4096)];
        assert_eq!(s.outdated_after(new, 1).unwrap().len(), 1);
        s.all[1].1.exclude_patterns = vec!["*.tmp".into()];
        assert!(s.outdated_after(new, 1).unwrap().is_empty());
        s.all[0].1.created_unix = 9;
        assert!(s.outdated_after(new, 1).unwrap_err().contains("clock"));
    }

    #[test]
    fn a_full_image_every_so_often() {
        let mut list = vec![("f1", None, true)];
        assert!(series(&[]).base(3).is_none());
        assert_eq!(series(&list).base(3), Some(Path::new("f1")));
        assert!(series(&list).base(1).is_none());
        list.push(("d1", Some("f1"), true));
        assert_eq!(series(&list).base(3), Some(Path::new("f1")));
        list.push(("d2", Some("f1"), true));
        assert!(series(&list).base(3).is_none());
        list.push(("f2", None, true));
        assert_eq!(series(&list).base(3), Some(Path::new("f2")));
    }
}

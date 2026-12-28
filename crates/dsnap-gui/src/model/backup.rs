//! Backing up: what is selected, the images it becomes, what they cost, and
//! what the user has to know before starting. No drawing and no disk access.

use crate::model::boxes::Slot;
use dsnap_core::backup::{BackupOptions, ParentSource, SnapshotMode};
use dsnap_core::codec::Codec;
use dsnap_core::partitions::PartitionId;
use dsnap_core::platform::disks::{Disk, DiskPartition};
use dsnap_core::platform::Place;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

/// A FAT32 volume cannot hold a file of 4 GiB or more, so an image is cut
/// into parts a little below that.
const FAT32_PART_MIB: u64 = 4000;

/// The files Windows keeps in the root of the system volume. They are large,
/// change all the time and come back on their own, so leaving them out is
/// the usual choice.
pub const PAGEFILE_EXCLUDES: [&str; 3] = ["\\pagefile.sys", "\\hiberfil.sys", "\\swapfile.sys"];

/// What is picked on one disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pick {
    /// The disk as a whole, its table and everything on it.
    Whole,
    /// Some partitions, by their start.
    Parts(BTreeSet<u64>),
}

/// The disks and partitions the user has clicked. Keyed by disk id.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Selection {
    picks: BTreeMap<String, Pick>,
}

impl Selection {
    pub fn pick(&self, disk_id: &str) -> Option<&Pick> {
        self.picks.get(disk_id)
    }

    pub fn disk_selected(&self, disk: &Disk) -> bool {
        matches!(self.picks.get(&disk.id), Some(Pick::Whole))
    }

    pub fn part_selected(&self, disk: &Disk, start: u64) -> bool {
        match self.picks.get(&disk.id) {
            Some(Pick::Whole) => true,
            Some(Pick::Parts(s)) => s.contains(&start),
            None => false,
        }
    }

    /// Clicking the disk card takes the whole disk, or lets go of it.
    pub fn toggle_disk(&mut self, disk: &Disk) {
        if self.disk_selected(disk) {
            self.picks.remove(&disk.id);
        } else {
            self.picks.insert(disk.id.clone(), Pick::Whole);
        }
    }

    /// Clicking a partition toggles it. Starting from a whole disk, the other
    /// partitions stay picked.
    pub fn toggle_part(&mut self, disk: &Disk, start: u64) {
        let mut set: BTreeSet<u64> = match self.picks.get(&disk.id) {
            Some(Pick::Whole) => disk.partitions.iter().map(|p| p.start).collect(),
            Some(Pick::Parts(s)) => s.clone(),
            None => BTreeSet::new(),
        };
        if !set.remove(&start) {
            set.insert(start);
        }
        if set.is_empty() {
            self.picks.remove(&disk.id);
        } else {
            self.picks.insert(disk.id.clone(), Pick::Parts(set));
        }
    }

    /// Add the partitions in `starts` to the disk's selection.
    pub fn add_parts(&mut self, disk: &Disk, starts: &[u64]) {
        for &s in starts {
            if !self.part_selected(disk, s) {
                self.toggle_part(disk, s);
            }
        }
    }

    /// After reading the disks again: keep the picks of disks that are still
    /// the same ones. `HD2` may stand for another device by now.
    pub fn keep_same(&mut self, old: &[Disk], new: &[Disk]) {
        self.picks.retain(|id, _| still_there(id, old, new));
    }

    /// Drop what refers to disks that are not there any more.
    pub fn retain_known(&mut self, disks: &[Disk]) {
        self.picks.retain(|id, _| disks.iter().any(|d| &d.id == id));
    }
}

/// Whether `id` names the same device, with the same partitions, in both lists.
pub fn still_there(id: &str, old: &[Disk], new: &[Disk]) -> bool {
    let find = |l: &[Disk]| l.iter().find(|d| d.id == id).cloned();
    let (Some(a), Some(b)) = (find(old), find(new)) else {
        return false;
    };
    let parts =
        |d: &Disk| -> Vec<(u64, u64)> { d.partitions.iter().map(|p| (p.start, p.len)).collect() };
    a.model == b.model && a.serial == b.serial && a.size == b.size && parts(&a) == parts(&b)
}

/// Whether a partition can be taken out of its disk's image on its own. Dynamic
/// disks and broken logical chains cannot; they are backed up whole.
pub fn cannot_subset(disk: &Disk) -> bool {
    disk.partitions
        .iter()
        .any(|p| p.type_name.contains("LDM") || p.type_name.contains("chain unreadable"))
}

/// Bytes the file system says are in use in a partition. A partition without
/// a readable file system counts in full, which is the honest upper bound.
pub fn used_of(p: &DiskPartition) -> u64 {
    p.volume.as_ref().and_then(|v| v.used).unwrap_or(p.len)
}

/// Partitions the Windows system needs with its volume: the EFI system
/// partition (without it the computer does not start from the disk alone)
/// and the recovery partition. Only those not picked yet are returned.
pub fn companions(disk: &Disk, picked: &[u64]) -> Vec<u64> {
    let system_picked = disk
        .partitions
        .iter()
        .any(|p| picked.contains(&p.start) && p.volume.as_ref().is_some_and(|v| v.is_system));
    if !system_picked {
        return Vec::new();
    }
    disk.partitions
        .iter()
        .filter(|p| !picked.contains(&p.start))
        .filter(|p| p.type_name == "EFI system" || p.type_name == "Windows recovery")
        .map(|p| p.start)
        .collect()
}

/// One image to write: one per selected disk, written one after the other.
#[derive(Debug, Clone, PartialEq)]
pub struct DiskJob {
    pub disk_id: String,
    /// `None` takes the whole disk: every partition, or a disk without a
    /// partition table.
    pub partitions: Option<Vec<PartitionId>>,
    /// Starts of the partitions in the image, in disk order.
    pub picked: Vec<u64>,
    pub has_table: bool,
    /// The image is of the whole disk though only some of it was clicked,
    /// because the disk cannot be taken apart (dynamic disks, broken chains).
    pub forced_whole: bool,
    /// Bytes in use in the image, as far as they are known.
    pub used: u64,
    pub source_size: u64,
    pub companions: Vec<u64>,
    pub file_name: String,
}

/// The jobs a selection stands for, in disk order. A selected disk whose
/// partitions have all gone away produces no job.
pub fn plan(sel: &Selection, disks: &[Disk]) -> Vec<DiskJob> {
    disks
        .iter()
        .filter(|d| sel.pick(&d.id).is_some())
        .filter_map(|d| {
            let has_table = !d.partitions.is_empty();
            let forced_whole = has_table && cannot_subset(d);
            let picked: Vec<u64> = if !has_table || forced_whole {
                d.partitions.iter().map(|p| p.start).collect()
            } else {
                d.partitions
                    .iter()
                    .filter(|p| sel.part_selected(d, p.start))
                    .map(|p| p.start)
                    .collect()
            };
            if has_table && picked.is_empty() {
                return None;
            }
            let all = !has_table || forced_whole || picked.len() == d.partitions.len();
            let partitions = if all {
                None
            } else {
                Some(picked.iter().map(|&s| PartitionId::Start(s)).collect())
            };
            let used = if has_table {
                d.partitions
                    .iter()
                    .filter(|p| picked.contains(&p.start))
                    .map(used_of)
                    .sum()
            } else {
                d.size
            };
            Some(DiskJob {
                disk_id: d.id.clone(),
                partitions,
                companions: companions(d, &picked),
                picked,
                has_table,
                forced_whole,
                used,
                source_size: d.size,
                file_name: String::new(),
            })
        })
        .collect()
}

/// A name for the image of `disk_id` taken at `date` and `time`: the disk and
/// the moment. Names `taken` says are in use are never proposed.
pub fn image_name(disk_id: &str, date: &str, time: &str, taken: &dyn Fn(&str) -> bool) -> String {
    let base: String = disk_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let stem = format!("{base}_{date}_{time}");
    let mut name = format!("{stem}.dsna");
    let mut n = 2;
    while taken(&name) {
        name = format!("{stem}_{n}.dsna");
        n += 1;
    }
    name
}

/// Give every job a name that is unique in the folder and within the plan.
pub fn assign_names(jobs: &mut [DiskJob], date: &str, time: &str, exists: &dyn Fn(&str) -> bool) {
    let mut given: Vec<String> = Vec::new();
    for job in jobs.iter_mut() {
        let name = image_name(&job.disk_id, date, time, &|n| {
            exists(n) || given.iter().any(|g| g == n)
        });
        given.push(name.clone());
        job.file_name = name;
    }
}

/// The file name for what was typed as the name of an image: `Fotos` gives
/// `Fotos.dsna`. `None` for what cannot name a file on every system an image
/// may be taken to.
pub fn typed_name(typed: &str) -> Option<String> {
    let typed = typed.trim();
    let cut = typed.len().saturating_sub(5);
    let stem = match typed.get(cut..) {
        Some(end) if end.eq_ignore_ascii_case(".dsna") => &typed[..cut],
        _ => typed,
    };
    let bad = |c: char| c.is_control() || "/\\:*?\"<>|".contains(c);
    if stem.chars().all(|c| c == '.') || stem.contains(bad) {
        return None;
    }
    // Names Windows keeps for devices, with any ending.
    let first = stem
        .split('.')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase();
    let numbered = first.len() == 4
        && (first.starts_with("COM") || first.starts_with("LPT"))
        && first.ends_with(|c: char| c.is_ascii_digit());
    if numbered || ["CON", "PRN", "AUX", "NUL"].contains(&first.as_str()) {
        return None;
    }
    Some(format!("{stem}.dsna"))
}

/// Give the jobs the names typed for their disks, and say what is wrong with
/// the names then. A disk with nothing typed keeps its proposed name. An image
/// that is there already is never written over.
pub fn apply_names(
    jobs: &mut [DiskJob],
    typed: &BTreeMap<String, String>,
    exists: &dyn Fn(&str) -> bool,
) -> Vec<Note> {
    let mut notes = Vec::new();
    for job in jobs.iter_mut() {
        let Some(text) = typed.get(&job.disk_id).filter(|t| !t.trim().is_empty()) else {
            continue;
        };
        match typed_name(text) {
            Some(name) => job.file_name = name,
            None => notes.push(Note::BadName {
                disk_id: job.disk_id.clone(),
            }),
        }
    }
    for (i, job) in jobs.iter().enumerate() {
        let name = &job.file_name;
        // Windows and its file systems do not tell `A` from `a`.
        let twice = jobs[..i]
            .iter()
            .any(|j| j.file_name.to_lowercase() == name.to_lowercase());
        if twice {
            notes.push(Note::NameTwice { name: name.clone() });
        } else if exists(name) {
            notes.push(Note::NameTaken { name: name.clone() });
        }
    }
    notes
}

/// The settings of the form that apply to every image.
#[derive(Debug, Clone, PartialEq)]
pub struct Options {
    pub codec: Codec,
    /// Password and its repetition, when encryption is on.
    pub password: Option<(String, String)>,
    /// Parts of this many MiB; `None` keeps one file.
    pub split_mib: Option<u64>,
    /// One pattern per line, as the core reads them.
    pub exclude: Vec<String>,
    pub differential: bool,
    /// The earlier full image for each disk, when differential.
    pub parents: BTreeMap<String, PathBuf>,
    pub verify_after: bool,
    pub skip_bad: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            codec: Codec::Lz4,
            password: None,
            split_mib: None,
            exclude: Vec::new(),
            differential: false,
            parents: BTreeMap::new(),
            verify_after: true,
            skip_bad: false,
        }
    }
}

/// Parts for an image on a FAT32 target: the user's size, but never one a
/// FAT32 volume refuses. Returns the size in bytes and whether it was forced.
pub fn effective_split(split_mib: Option<u64>, filesystem: Option<&str>) -> (Option<u64>, bool) {
    let fat32 = filesystem.is_some_and(|f| f.eq_ignore_ascii_case("FAT32"));
    match (split_mib, fat32) {
        (Some(m), true) => (Some(m.min(FAT32_PART_MIB) * 1024 * 1024), false),
        (None, true) => (Some(FAT32_PART_MIB * 1024 * 1024), true),
        (Some(m), false) => (Some(m * 1024 * 1024), false),
        (None, false) => (None, false),
    }
}

/// The options the core gets for one image.
pub fn backup_options(job: &DiskJob, opts: &Options, target_fs: Option<&str>) -> BackupOptions {
    let (split_size, _) = effective_split(opts.split_mib, target_fs);
    BackupOptions {
        codec: opts.codec,
        password: opts.password.as_ref().map(|(p, _)| p.clone()),
        split_size,
        parent: opts
            .parents
            .get(&job.disk_id)
            .filter(|_| opts.differential)
            .map(|p| ParentSource::Image(p.clone())),
        snapshot: SnapshotMode::Auto,
        exclude: opts.exclude.clone(),
        partitions: job.partitions.clone(),
        skip_bad_sectors: opts.skip_bad,
        ..Default::default()
    }
}

/// What the user must know before the run starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Note {
    NoSelection,
    NoFolder,
    /// The target lies inside a partition that is being backed up. Blocked.
    TargetInPicked {
        disk_id: String,
        start: u64,
    },
    PasswordEmpty,
    PasswordMismatch,
    /// What was typed for this disk cannot be a file name.
    BadName {
        disk_id: String,
    },
    /// Two images of this run would get this name.
    NameTwice {
        name: String,
    },
    /// The folder holds a file of this name already.
    NameTaken {
        name: String,
    },
    /// A differential image has no earlier image for this disk.
    ParentMissing {
        disk_id: String,
    },
    /// The target lies on a disk being backed up, but outside what is picked.
    TargetOnBackedUpDisk {
        disk_id: String,
    },
    /// The estimate is larger than what the target has free.
    NotEnoughSpace {
        need: u64,
        free: u64,
    },
    /// The target is FAT32: the image is cut into parts automatically.
    SplitForFat32,
    /// Dynamic disk or broken chain: the whole disk is taken.
    ForcedWhole {
        disk_id: String,
    },
    /// The system volume is picked without its boot or recovery partitions.
    CompanionsMissing {
        disk_id: String,
        count: usize,
    },
}

impl Note {
    pub fn blocks(&self) -> bool {
        matches!(
            self,
            Note::NoSelection
                | Note::NoFolder
                | Note::TargetInPicked { .. }
                | Note::PasswordEmpty
                | Note::PasswordMismatch
                | Note::BadName { .. }
                | Note::NameTwice { .. }
                | Note::NameTaken { .. }
                | Note::ParentMissing { .. }
        )
    }
}

/// Everything the start button depends on.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Check {
    pub notes: Vec<Note>,
}

impl Check {
    pub fn blocked(&self) -> bool {
        self.notes.iter().any(Note::blocks)
    }
}

/// Check a plan against the form and the target folder's place.
pub fn check(
    jobs: &[DiskJob],
    disks: &[Disk],
    opts: &Options,
    folder: Option<&str>,
    place: Option<&Place>,
) -> Check {
    let mut notes = Vec::new();
    if jobs.is_empty() {
        notes.push(Note::NoSelection);
    }
    if folder.map_or(true, |f| f.trim().is_empty()) {
        notes.push(Note::NoFolder);
    }
    if let Some((pw, again)) = &opts.password {
        if pw.is_empty() {
            notes.push(Note::PasswordEmpty);
        } else if pw != again {
            notes.push(Note::PasswordMismatch);
        }
    }
    for job in jobs {
        if opts.differential && !opts.parents.contains_key(&job.disk_id) {
            notes.push(Note::ParentMissing {
                disk_id: job.disk_id.clone(),
            });
        }
        if job.forced_whole {
            notes.push(Note::ForcedWhole {
                disk_id: job.disk_id.clone(),
            });
        }
        if !job.companions.is_empty() {
            notes.push(Note::CompanionsMissing {
                disk_id: job.disk_id.clone(),
                count: job.companions.len(),
            });
        }
    }

    if let Some(place) = place {
        for disk in disks.iter().filter(|d| place.is_on_disk(&d.id)) {
            let Some(job) = jobs.iter().find(|j| j.disk_id == disk.id) else {
                continue;
            };
            let inside = if !job.has_table {
                Some(0)
            } else {
                disk.partitions
                    .iter()
                    .filter(|p| job.picked.contains(&p.start))
                    .find(|p| overlaps(place, &disk.id, p))
                    .map(|p| p.start)
            };
            match inside {
                Some(start) => notes.push(Note::TargetInPicked {
                    disk_id: disk.id.clone(),
                    start,
                }),
                None => notes.push(Note::TargetOnBackedUpDisk {
                    disk_id: disk.id.clone(),
                }),
            }
        }
        let need: u64 = jobs.iter().map(|j| j.used).sum();
        if let Some(free) = place.free {
            if need > free {
                notes.push(Note::NotEnoughSpace { need, free });
            }
        }
        let (_, forced) = effective_split(opts.split_mib, place.filesystem.as_deref());
        if forced {
            notes.push(Note::SplitForFat32);
        }
    }
    Check { notes }
}

/// Whether the target's extents touch the partition on this disk.
fn overlaps(place: &Place, disk_id: &str, p: &DiskPartition) -> bool {
    place.extents.iter().any(|e| {
        disk_id.eq_ignore_ascii_case(&format!("HD{}", e.disk + 1))
            && e.start < p.start + p.len
            && p.start < e.start + e.len
    })
}

/// Partitions of a disk in the order they lie, with the gaps between them as
/// `Slot::Gap`. Gaps shorter than `min_gap` are alignment slack and are left out.
pub fn slots(disk: &Disk, min_gap: u64) -> Vec<Slot> {
    let mut out: Vec<(u64, Slot)> = disk
        .partitions
        .iter()
        .enumerate()
        .filter(|(_, p)| p.len > 0)
        .map(|(i, p)| (p.start, Slot::Part(i)))
        .collect();
    for (start, len) in disk.gaps(min_gap) {
        out.push((start, Slot::Gap { start, len }));
    }
    out.sort_by_key(|(s, _)| *s);
    out.into_iter().map(|(_, s)| s).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo;
    use dsnap_core::platform::DiskExtent;

    fn sel_with(disks: &[Disk], f: impl FnOnce(&mut Selection)) -> Selection {
        let mut s = Selection::default();
        f(&mut s);
        s.retain_known(disks);
        s
    }

    #[test]
    fn clicking_a_partition_of_a_whole_disk_keeps_the_others() {
        let disks = demo::sample_disks();
        let nvme = &disks[0];
        let mut sel = Selection::default();
        sel.toggle_disk(nvme);
        assert!(sel.disk_selected(nvme));
        let c_start = nvme.partitions[2].start;
        sel.toggle_part(nvme, c_start);
        assert!(!sel.part_selected(nvme, c_start));
        assert!(sel.part_selected(nvme, nvme.partitions[0].start));
        assert!(
            !sel.disk_selected(nvme),
            "a subset is no longer the whole disk"
        );
        sel.toggle_part(nvme, c_start);
        assert!(sel.part_selected(nvme, c_start));
    }

    #[test]
    fn deselecting_the_last_partition_drops_the_disk() {
        let disks = demo::sample_disks();
        let usb = &disks[1];
        let mut sel = Selection::default();
        sel.toggle_part(usb, usb.partitions[0].start);
        assert!(!sel.picks.is_empty());
        sel.toggle_part(usb, usb.partitions[0].start);
        assert!(sel.picks.is_empty());
    }

    #[test]
    fn all_partitions_picked_still_read_as_the_whole_disk_source() {
        let disks = demo::sample_disks();
        let nvme = &disks[0];
        let sel = sel_with(&disks, |s| {
            for p in &nvme.partitions {
                s.toggle_part(nvme, p.start);
            }
        });
        let jobs = plan(&sel, &disks);
        assert_eq!(jobs.len(), 1);
        assert_eq!(
            jobs[0].partitions, None,
            "everything picked is the whole disk"
        );
        assert_eq!(jobs[0].picked.len(), nvme.partitions.len());
    }

    #[test]
    fn a_subset_is_an_explicit_partition_list_with_the_table() {
        let disks = demo::sample_disks();
        let nvme = &disks[0];
        let c = nvme.partitions[2].start;
        let sel = sel_with(&disks, |s| s.toggle_part(nvme, c));
        let jobs = plan(&sel, &disks);
        assert_eq!(jobs[0].partitions, Some(vec![PartitionId::Start(c)]));
        assert!(jobs[0].has_table);
        assert_eq!(
            jobs[0].used,
            nvme.partitions[2].volume.as_ref().unwrap().used.unwrap()
        );
    }

    #[test]
    fn a_disk_without_a_table_is_taken_whole() {
        let disks = demo::sample_disks();
        let raw = disks.iter().find(|d| d.partitions.is_empty()).unwrap();
        let sel = sel_with(&disks, |s| s.toggle_disk(raw));
        let jobs = plan(&sel, &disks);
        assert_eq!(jobs[0].partitions, None);
        assert!(!jobs[0].has_table);
        assert_eq!(jobs[0].used, raw.size);
    }

    #[test]
    fn a_dynamic_disk_is_forced_whole() {
        let disks = demo::sample_disks();
        let ldm = disks.iter().find(|d| cannot_subset(d)).unwrap();
        let first = ldm.partitions[0].start;
        let sel = sel_with(&disks, |s| s.toggle_part(ldm, first));
        let jobs = plan(&sel, &disks);
        assert!(jobs[0].forced_whole);
        assert_eq!(jobs[0].partitions, None);
    }

    #[test]
    fn a_typed_name_becomes_a_file_name() {
        assert_eq!(typed_name(" Fotos ").as_deref(), Some("Fotos.dsna"));
        assert_eq!(
            typed_name("Büro 2026.DSNA").as_deref(),
            Some("Büro 2026.dsna")
        );
        assert_eq!(typed_name("v1.2").as_deref(), Some("v1.2.dsna"));
        assert_eq!(typed_name("comics").as_deref(), Some("comics.dsna"));
        for bad in [
            "a/b", "a\\b", "C:", "wo?", "..", ".dsna", "nul", "CON.x", "lpt1",
        ] {
            assert_eq!(typed_name(bad), None, "{bad}");
        }
    }

    #[test]
    fn typed_names_replace_proposals_and_overwrite_nothing() {
        let job = |disk: &str| DiskJob {
            disk_id: disk.into(),
            partitions: None,
            picked: Vec::new(),
            has_table: false,
            forced_whole: false,
            used: 0,
            source_size: 0,
            companions: Vec::new(),
            file_name: format!("{disk}_auto.dsna"),
        };
        let check = |typed: &[(&str, &str)]| {
            let mut jobs = vec![job("HD1"), job("HD2")];
            let typed = typed
                .iter()
                .map(|(d, t)| (d.to_string(), t.to_string()))
                .collect();
            let notes = apply_names(&mut jobs, &typed, &|n| n == "alt.dsna");
            let names: Vec<String> = jobs.into_iter().map(|j| j.file_name).collect();
            (names, notes)
        };
        let (names, notes) = check(&[("HD1", "Fotos"), ("HD2", "  ")]);
        assert_eq!(names, ["Fotos.dsna", "HD2_auto.dsna"]);
        assert!(notes.is_empty());
        let (_, notes) = check(&[("HD1", "x"), ("HD2", "X")]);
        assert_eq!(
            notes,
            [Note::NameTwice {
                name: "X.dsna".into()
            }]
        );
        let (_, notes) = check(&[("HD2", "alt")]);
        assert_eq!(
            notes,
            [Note::NameTaken {
                name: "alt.dsna".into()
            }]
        );
        let (names, notes) = check(&[("HD1", "a/b")]);
        assert_eq!(names[0], "HD1_auto.dsna");
        assert_eq!(
            notes,
            [Note::BadName {
                disk_id: "HD1".into()
            }]
        );
        assert!(notes[0].blocks());
    }

    #[test]
    fn unknown_used_space_counts_in_full() {
        let disks = demo::sample_disks();
        let bl = disks
            .iter()
            .flat_map(|d| &d.partitions)
            .find(|p| p.volume.as_ref().is_some_and(|v| v.locked));
        let bl = bl.expect("the demo has a locked volume");
        assert_eq!(used_of(bl), bl.len);
    }

    #[test]
    fn the_system_volume_asks_for_its_boot_and_recovery_partitions() {
        let disks = demo::sample_disks();
        let nvme = &disks[0];
        let c = nvme
            .partitions
            .iter()
            .find(|p| p.volume.as_ref().is_some_and(|v| v.is_system))
            .unwrap();
        let comp = companions(nvme, &[c.start]);
        let names: Vec<&str> = comp
            .iter()
            .map(|s| {
                nvme.partitions
                    .iter()
                    .find(|p| p.start == *s)
                    .unwrap()
                    .type_name
                    .as_str()
            })
            .collect();
        assert_eq!(names, ["EFI system", "Windows recovery"]);
        let all: Vec<u64> = nvme.partitions.iter().map(|p| p.start).collect();
        assert!(companions(nvme, &all).is_empty());
        assert!(companions(&disks[1], &[disks[1].partitions[0].start]).is_empty());
    }

    #[test]
    fn names_are_unique_in_the_folder_and_within_the_plan() {
        let existing = |n: &str| n == "HD4_2026-12-23_1432.dsna";
        assert_eq!(
            image_name("HD4", "2026-12-23", "1432", &existing),
            "HD4_2026-12-23_1432_2.dsna"
        );
        let mut jobs = vec![
            DiskJob {
                disk_id: "HD4".into(),
                partitions: None,
                picked: vec![],
                has_table: false,
                forced_whole: false,
                used: 0,
                source_size: 0,
                companions: vec![],
                file_name: String::new(),
            },
            DiskJob {
                disk_id: "HD4".into(),
                partitions: None,
                picked: vec![],
                has_table: false,
                forced_whole: false,
                used: 0,
                source_size: 0,
                companions: vec![],
                file_name: String::new(),
            },
        ];
        assert_eq!(jobs.len(), 2);
        assign_names(&mut jobs, "2026-12-23", "1432", &|_| false);
        assert_ne!(jobs[0].file_name, jobs[1].file_name);
        assert_eq!(jobs[0].file_name, "HD4_2026-12-23_1432.dsna");
    }

    #[test]
    fn a_fat32_target_forces_parts_below_four_gib() {
        assert_eq!(
            effective_split(None, Some("FAT32")),
            (Some(4000 << 20), true)
        );
        assert_eq!(
            effective_split(Some(9000), Some("FAT32")),
            (Some(4000 << 20), false)
        );
        assert_eq!(
            effective_split(Some(1000), Some("NTFS")),
            (Some(1000 << 20), false)
        );
        assert_eq!(effective_split(None, Some("exFAT")), (None, false));
    }

    #[test]
    fn the_target_on_a_picked_partition_is_blocked_and_free_space_is_checked() {
        let disks = demo::sample_disks();
        let nvme = &disks[0];
        let d_part = &nvme.partitions[4];
        let sel = sel_with(&disks, |s| s.toggle_part(nvme, d_part.start));
        let jobs = plan(&sel, &disks);
        let place = Place {
            extents: vec![DiskExtent {
                disk: 3,
                start: d_part.start + 4096,
                len: 1 << 20,
            }],
            free: Some(1 << 20),
            filesystem: Some("NTFS".into()),
        };
        let c = check(
            &jobs,
            &disks,
            &Options::default(),
            Some("D:\\Backup"),
            Some(&place),
        );
        assert!(c.notes.contains(&Note::TargetInPicked {
            disk_id: "HD4".into(),
            start: d_part.start
        }));
        assert!(c.blocked());
        assert!(c
            .notes
            .iter()
            .any(|n| matches!(n, Note::NotEnoughSpace { .. })));
    }

    #[test]
    fn a_target_on_an_unpicked_part_of_a_backed_up_disk_only_warns() {
        let disks = demo::sample_disks();
        let nvme = &disks[0];
        let sel = sel_with(&disks, |s| s.toggle_part(nvme, nvme.partitions[2].start));
        let jobs = plan(&sel, &disks);
        let place = Place {
            extents: vec![DiskExtent {
                disk: 3,
                start: nvme.partitions[4].start,
                len: 1 << 20,
            }],
            free: Some(u64::MAX),
            filesystem: Some("NTFS".into()),
        };
        let c = check(&jobs, &disks, &Options::default(), Some("D:"), Some(&place));
        assert!(!c.blocked());
        assert!(c.notes.contains(&Note::TargetOnBackedUpDisk {
            disk_id: "HD4".into()
        }));
    }

    #[test]
    fn differential_needs_a_parent_per_disk_and_the_password_must_match() {
        let disks = demo::sample_disks();
        let sel = sel_with(&disks, |s| s.toggle_disk(&disks[1]));
        let jobs = plan(&sel, &disks);
        let opts = Options {
            differential: true,
            password: Some(("a".into(), "b".into())),
            ..Default::default()
        };
        let c = check(&jobs, &disks, &opts, Some("E:"), None);
        assert!(c.notes.contains(&Note::PasswordMismatch));
        assert!(c.notes.contains(&Note::ParentMissing {
            disk_id: "HD2".into()
        }));
        let mut ok = opts.clone();
        ok.parents
            .insert("HD2".into(), PathBuf::from("E:\\old.dsna"));
        ok.password = Some(("a".into(), "a".into()));
        assert!(!check(&jobs, &disks, &ok, Some("E:"), None).blocked());
    }

    #[test]
    fn an_empty_selection_or_folder_blocks_the_start() {
        let c = check(&[], &[], &Options::default(), None, None);
        assert!(c.notes.contains(&Note::NoSelection));
        assert!(c.notes.contains(&Note::NoFolder));
    }

    #[test]
    fn slots_put_gaps_between_partitions_and_skip_slack() {
        // The MBR disk of the demo has free space behind its partitions.
        let disks = demo::sample_disks();
        let mbr = &disks[3];
        let s = slots(mbr, 8 << 20);
        assert!(matches!(s[0], Slot::Part(0)));
        assert!(s.iter().any(|x| matches!(x, Slot::Gap { .. })));
        assert_eq!(s.len(), mbr.partitions.len() + mbr.gaps(8 << 20).len());
    }
}

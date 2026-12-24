//! Restoring: what an image holds, where it may go, what a restore erases.
//! The facts come from the image and the disks; nothing here reads either.

use dsnap_core::partitions::{DiskLayout, PartitionInfo};
use dsnap_core::platform::disks::{Disk, DiskPartition};
use dsnap_core::platform::Place;
use dsnap_core::restore::{DiskIdentity, RestoreOptions, RestoreScope};
use std::path::{Path, PathBuf};

/// What the image says about itself, read once when it is opened.
#[derive(Debug, Clone)]
pub struct Facts {
    pub source_label: String,
    pub source_size: u64,
    pub encrypted: bool,
    pub differential: bool,
    /// The disk inside, for an image of a whole disk with a readable table.
    pub layout: Option<DiskLayout>,
}

impl Facts {
    /// What can be restored from this image, in the order the page offers it.
    pub fn scopes(&self) -> Vec<RestoreScope> {
        match &self.layout {
            None => vec![RestoreScope::Image],
            Some(l) => {
                let mut out = vec![RestoreScope::Image];
                out.extend(
                    l.partitions
                        .iter()
                        .filter(|p| p.included)
                        .map(|p| RestoreScope::Partition(p.number)),
                );
                out.push(RestoreScope::Table);
                out
            }
        }
    }
}

/// Where the restore should go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A whole disk, by its id (`HD4`).
    Disk(String),
    /// A volume on a disk, by where its partition starts.
    Partition { disk: String, start: u64 },
    /// A file. For tests, or a copy of the image as it would be on a disk.
    File(PathBuf),
}

/// Everything the user has chosen on the restore page.
#[derive(Debug, Clone, PartialEq)]
pub struct Choice {
    pub scope: RestoreScope,
    pub target: Option<Target>,
    pub password: Option<String>,
    pub parent: Option<PathBuf>,
    /// Adapt the partitions to a disk of another size.
    pub fit: bool,
    /// With `fit`: the partition that gets the room behind it.
    pub grow: Option<u32>,
    pub check_image: bool,
    pub check_target: bool,
}

impl Default for Choice {
    fn default() -> Self {
        Choice {
            scope: RestoreScope::Image,
            target: None,
            password: None,
            parent: None,
            fit: false,
            grow: None,
            check_image: true,
            check_target: false,
        }
    }
}

/// What the restore runs against: the disks as they are now and the places
/// the image files lie on.
pub struct World<'a> {
    pub disks: &'a [Disk],
    pub image_place: &'a Place,
    pub parent_place: Option<&'a Place>,
    /// The image file and its parent, so a file target cannot be one of them.
    pub image_paths: &'a [PathBuf],
    /// Size of the file if the target is one that exists already.
    pub file_len: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    NoTarget,
    ParentMissing,
    PasswordRequired,
    /// The scope needs a partition table in the image, which this one lacks.
    NoTableInImage,
    /// The image has no partition `n`, or it was made without it.
    NotInImage(u32),
    /// Whole disk or table onto a volume.
    NeedsDisk,
    /// One partition, or a volume image, onto a whole disk.
    NeedsVolume,
    /// `fit` and `grow` only make sense for a whole disk.
    FitNeedsWhole,
    GrowNeedsFit,
    TargetGone,
    SystemVolume,
    SystemDisk,
    /// A volume without an id to restore onto.
    NoVolumeId,
    BitLocker,
    /// The image or its parent lies on the target.
    HoldsImage,
    SameFile,
    TooSmall {
        need: u64,
        have: u64,
    },
    /// Even fitted, the partitions do not fit the disk (estimate).
    FitTooSmall {
        need: u64,
        have: u64,
    },
    SectorSize {
        image: u32,
        target: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Warning {
    /// Partitions the image was made without stay as they are on the target.
    OmittedKept { numbers: Vec<u32> },
    /// A file that exists is written over.
    FileExists,
    /// The estimate of what fitting needs is rough.
    FitIsEstimate,
    /// The target is larger than the disk in the image.
    LargerTarget,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    Blocked(Block),
    Warn(Warning),
}

/// Rough minimum size of a disk for `fit`: the first partition's start, each
/// partition's file system (or what the image holds of it), and the backup
/// copy of the GPT at the end. Partitions the image lacks keep their size.
pub fn fit_minimum(layout: &DiskLayout) -> u64 {
    const MIB: u64 = 1 << 20;
    let first = layout.partitions.iter().map(|p| p.start).min().unwrap_or(0);
    let body: u64 = layout
        .partitions
        .iter()
        .map(|p| {
            let need = if p.included {
                p.fs_size.unwrap_or(p.captured)
            } else {
                p.len
            };
            need.div_ceil(MIB) * MIB
        })
        .sum();
    first + body + MIB
}

fn overlaps(place: &Place, disk_id: &str, start: u64, len: u64) -> bool {
    place.extents.iter().any(|e| {
        disk_id.eq_ignore_ascii_case(&format!("HD{}", e.disk + 1))
            && e.start < start + len
            && start < e.start + e.len
    })
}

fn find_disk<'a>(w: &'a World, id: &str) -> Option<&'a Disk> {
    w.disks.iter().find(|d| d.id.eq_ignore_ascii_case(id))
}

fn find_partition(d: &Disk, start: u64) -> Option<&DiskPartition> {
    d.partitions.iter().find(|p| p.start == start)
}

/// The volume a partition target means, if the system knows one.
pub fn volume_of<'a>(w: &'a World, target: &Target) -> Option<(&'a Disk, &'a DiskPartition)> {
    match target {
        Target::Partition { disk, start } => {
            let d = find_disk(w, disk)?;
            Some((d, find_partition(d, *start)?))
        }
        _ => None,
    }
}

/// Everything that is wrong with the choice, blocking or only worth saying.
pub fn problems(f: &Facts, c: &Choice, w: &World) -> Vec<Problem> {
    let mut out = Vec::new();
    macro_rules! block {
        ($b:expr) => {
            out.push(Problem::Blocked($b))
        };
    }

    if f.differential && c.parent.is_none() {
        block!(Block::ParentMissing);
    }
    if f.encrypted && c.password.is_none() {
        block!(Block::PasswordRequired);
    }
    if c.fit && c.scope != RestoreScope::Image {
        block!(Block::FitNeedsWhole);
    }
    if c.grow.is_some() && !c.fit {
        block!(Block::GrowNeedsFit);
    }
    if let Some(g) = c.grow {
        if !f
            .layout
            .as_ref()
            .is_some_and(|l| l.partitions.iter().any(|p| p.number == g && p.included))
        {
            block!(Block::NotInImage(g));
        }
    }

    let Some(target) = &c.target else {
        block!(Block::NoTarget);
        return out;
    };

    // Which kinds of target a scope can be written to.
    match (&c.scope, f.layout.is_some()) {
        (RestoreScope::Partition(n), true) => {
            let included = f
                .layout
                .as_ref()
                .is_some_and(|l| l.partitions.iter().any(|p| p.number == *n && p.included));
            if !included {
                block!(Block::NotInImage(*n));
            }
            if matches!(target, Target::Disk(_)) {
                block!(Block::NeedsVolume);
            }
        }
        (RestoreScope::Table, true) => {
            if matches!(target, Target::Partition { .. }) {
                block!(Block::NeedsDisk);
            }
        }
        (RestoreScope::Image, true) => {
            if matches!(target, Target::Partition { .. }) {
                block!(Block::NeedsDisk);
            }
        }
        (RestoreScope::Image, false) => {
            if matches!(target, Target::Disk(_)) {
                block!(Block::NeedsVolume);
            }
        }
        _ => block!(Block::NoTableInImage),
    }

    let mut need_room: Option<u64> = None;
    let mut have_room: Option<u64> = None;
    match target {
        Target::Disk(id) => match find_disk(w, id) {
            None => block!(Block::TargetGone),
            Some(d) => {
                if d.is_system {
                    block!(Block::SystemDisk);
                }
                if w.image_place.is_on_disk(&d.id)
                    || w.parent_place.is_some_and(|p| p.is_on_disk(&d.id))
                {
                    block!(Block::HoldsImage);
                }
                if let Some(l) = &f.layout {
                    if l.sector_size != d.sector_size as u64 && !d.partitions.is_empty() {
                        block!(Block::SectorSize {
                            image: l.sector_size as u32,
                            target: d.sector_size,
                        });
                    }
                }
                have_room = Some(d.size);
                if c.scope == RestoreScope::Image {
                    need_room = Some(match (&f.layout, c.fit) {
                        (Some(l), true) => fit_minimum(l),
                        _ => f.source_size,
                    });
                }
                if f.layout.is_some()
                    && !c.fit
                    && c.scope == RestoreScope::Image
                    && d.size > f.source_size
                {
                    out.push(Problem::Warn(Warning::LargerTarget));
                }
            }
        },
        Target::Partition { disk, .. } => match volume_of(w, target) {
            None => {
                if find_disk(w, disk).is_none() {
                    block!(Block::TargetGone);
                } else {
                    block!(Block::NoVolumeId);
                }
            }
            Some((d, p)) => {
                let Some(v) = &p.volume else {
                    block!(Block::NoVolumeId);
                    return out;
                };
                if v.id.is_empty() {
                    block!(Block::NoVolumeId);
                }
                if v.is_system {
                    block!(Block::SystemVolume);
                }
                if v.locked {
                    block!(Block::BitLocker);
                }
                if w.image_place.is_on_disk(&d.id) && overlaps(w.image_place, &d.id, p.start, p.len)
                {
                    block!(Block::HoldsImage);
                }
                if let Some(pp) = w.parent_place {
                    if overlaps(pp, &d.id, p.start, p.len) {
                        block!(Block::HoldsImage);
                    }
                }
                have_room = Some(p.len);
                if let (RestoreScope::Partition(n), Some(l)) = (&c.scope, &f.layout) {
                    if let Some(part) = l.partitions.iter().find(|x| x.number == *n) {
                        need_room = Some(part_need(part));
                    }
                } else if c.scope == RestoreScope::Image {
                    need_room = Some(f.source_size);
                }
            }
        },
        Target::File(path) => {
            if w.image_paths.iter().any(|p| same_path(p, path)) {
                block!(Block::SameFile);
            }
            if let Some(len) = w.file_len {
                out.push(Problem::Warn(Warning::FileExists));
                have_room = Some(len);
            }
            if c.scope == RestoreScope::Image {
                need_room = Some(match (&f.layout, c.fit) {
                    (Some(l), true) => fit_minimum(l),
                    _ => f.source_size,
                });
            } else if let (RestoreScope::Partition(n), Some(l)) = (&c.scope, &f.layout) {
                if let Some(part) = l.partitions.iter().find(|x| x.number == *n) {
                    need_room = Some(part_need(part));
                }
            }
        }
    }

    if let (Some(need), Some(have)) = (need_room, have_room) {
        if have < need {
            if c.fit && c.scope == RestoreScope::Image {
                out.push(Problem::Blocked(Block::FitTooSmall { need, have }));
            } else {
                out.push(Problem::Blocked(Block::TooSmall { need, have }));
            }
        }
        if c.fit && c.scope == RestoreScope::Image && f.layout.is_some() {
            out.push(Problem::Warn(Warning::FitIsEstimate));
        }
    }

    if let Some(l) = &f.layout {
        let kept: Vec<u32> = l
            .partitions
            .iter()
            .filter(|p| !p.included)
            .map(|p| p.number)
            .collect();
        if !kept.is_empty() && matches!(c.scope, RestoreScope::Image | RestoreScope::Table) {
            out.push(Problem::Warn(Warning::OmittedKept { numbers: kept }));
        }
    }
    out
}

/// The room a partition needs: what its file system declares, else its size.
fn part_need(p: &PartitionInfo) -> u64 {
    p.fs_size.unwrap_or(p.len).min(p.len)
}

fn same_path(a: &Path, b: &Path) -> bool {
    a.to_string_lossy()
        .eq_ignore_ascii_case(&b.to_string_lossy())
}

/// Whether the problems stop the restore.
pub fn blocked(problems: &[Problem]) -> bool {
    problems.iter().any(|p| matches!(p, Problem::Blocked(_)))
}

/// The id the core takes for the target: a disk, a volume, or a file.
pub fn target_id(c: &Choice, w: &World) -> Option<String> {
    match c.target.as_ref()? {
        Target::Disk(id) => Some(id.clone()),
        Target::Partition { .. } => volume_of(w, c.target.as_ref()?)
            .and_then(|(_, p)| p.volume.as_ref())
            .map(|v| v.id.clone()),
        Target::File(p) => Some(p.to_string_lossy().into_owned()),
    }
}

/// What the restore must find on the disk the user picked. Only a whole disk
/// has one: a volume or a file is not told apart by its identity.
pub fn expected_disk(c: &Choice, w: &World) -> Option<DiskIdentity> {
    match c.target.as_ref()? {
        Target::Disk(id) => find_disk(w, id).map(DiskIdentity::from),
        _ => None,
    }
}

/// The options the core gets. `confirmed` is the dialog's yes: only then may
/// the restore write to a device.
pub fn options(c: &Choice, w: &World, confirmed: bool) -> RestoreOptions {
    let device = matches!(
        c.target,
        Some(Target::Disk(_)) | Some(Target::Partition { .. })
    );
    RestoreOptions {
        password: c.password.clone(),
        parent: c.parent.clone(),
        allow_device: confirmed && device,
        verify_blocks: true,
        write_free: false,
        scope: c.scope,
        fit: c.fit,
        grow: c.grow,
        check_image: c.check_image,
        check_target: c.check_target,
        expected_disk: expected_disk(c, w),
    }
}

/// What a restore onto a disk will overwrite, by name, for the confirmation.
pub fn erased_volumes(disk: &Disk) -> Vec<String> {
    disk.partitions
        .iter()
        .map(|p| match &p.volume {
            Some(v) => match &v.label {
                Some(l) if !l.is_empty() => format!("{} ({})", v.id, l),
                _ => v.id.clone(),
            },
            None => {
                if p.name.is_empty() {
                    p.type_name.clone()
                } else {
                    format!("{} ({})", p.type_name, p.name)
                }
            }
        })
        .collect()
}

/// The text the confirmation dialog wants typed: the disk id or volume id.
pub fn confirm_word(c: &Choice, w: &World) -> Option<String> {
    match c.target.as_ref()? {
        Target::Disk(id) => Some(id.clone()),
        Target::Partition { .. } => target_id(c, w),
        Target::File(_) => None,
    }
}

/// Whether the typed text names the target.
pub fn confirmed_by(typed: &str, word: &str) -> bool {
    !word.is_empty() && typed.trim().eq_ignore_ascii_case(word)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo;
    use dsnap_core::platform::DiskExtent;

    fn facts(layout: Option<DiskLayout>) -> Facts {
        Facts {
            source_label: "HD4".into(),
            source_size: 2000 << 30,
            encrypted: false,
            differential: false,
            layout,
        }
    }

    fn info(number: u32, start: u64, len: u64, included: bool, fs: Option<u64>) -> PartitionInfo {
        PartitionInfo {
            number,
            start,
            len,
            logical: false,
            type_name: "Windows basic data".into(),
            name: String::new(),
            filesystem: "NTFS".into(),
            included,
            captured: len / 2,
            fs_size: fs,
        }
    }

    fn layout() -> DiskLayout {
        DiskLayout {
            style: "GPT disk".into(),
            sector_size: 512,
            size: 64 << 20,
            partitions: vec![
                info(1, 1 << 20, 16 << 20, true, Some(10 << 20)),
                info(2, 20 << 20, 40 << 20, false, None),
            ],
        }
    }

    fn world<'a>(disks: &'a [Disk], place: &'a Place, paths: &'a [PathBuf]) -> World<'a> {
        World {
            disks,
            image_place: place,
            parent_place: None,
            image_paths: paths,
            file_len: None,
        }
    }

    #[test]
    fn scopes_follow_the_partitions_the_image_holds() {
        assert_eq!(facts(None).scopes(), vec![RestoreScope::Image]);
        let s = facts(Some(layout())).scopes();
        assert_eq!(
            s,
            vec![
                RestoreScope::Image,
                RestoreScope::Partition(1),
                RestoreScope::Table
            ]
        );
    }

    #[test]
    fn a_whole_disk_with_no_target_is_blocked_until_one_is_chosen() {
        let disks = demo::sample_disks();
        let place = Place::default();
        let paths = [];
        let w = world(&disks, &place, &paths);
        let p = problems(&facts(None), &Choice::default(), &w);
        assert!(blocked(&p));
        assert!(p.contains(&Problem::Blocked(Block::NoTarget)));
    }

    #[test]
    fn the_running_system_disk_cannot_be_chosen() {
        let disks = demo::sample_disks();
        let place = Place::default();
        let paths = [];
        let w = world(&disks, &place, &paths);
        let sys = disks.iter().find(|d| d.is_system).unwrap();
        let c = Choice {
            target: Some(Target::Disk(sys.id.clone())),
            ..Default::default()
        };
        let p = problems(&facts(Some(layout())), &c, &w);
        assert!(p.contains(&Problem::Blocked(Block::SystemDisk)));
    }

    #[test]
    fn a_disk_too_small_is_explained_and_fit_is_offered_as_an_estimate() {
        let disks = demo::sample_disks();
        let small = Disk {
            id: "HD9".into(),
            size: 16 << 20,
            ..disks[1].clone()
        };
        let mut all = disks.clone();
        all.push(small);
        let place = Place::default();
        let paths = [];
        let w = world(&all, &place, &paths);
        let c = Choice {
            target: Some(Target::Disk("HD9".into())),
            ..Default::default()
        };
        let p = problems(&facts(Some(layout())), &c, &w);
        assert!(p
            .iter()
            .any(|x| matches!(x, Problem::Blocked(Block::TooSmall { .. }))));
        let fitted = Choice {
            fit: true,
            ..c.clone()
        };
        let p = problems(&facts(Some(layout())), &fitted, &w);
        assert!(p
            .iter()
            .any(|x| matches!(x, Problem::Blocked(Block::FitTooSmall { .. }))));
        assert!(p.contains(&Problem::Warn(Warning::FitIsEstimate)));
    }

    #[test]
    fn a_volume_image_cannot_go_onto_a_whole_disk() {
        let disks = demo::sample_disks();
        let place = Place::default();
        let paths = [];
        let w = world(&disks, &place, &paths);
        let c = Choice {
            target: Some(Target::Disk("HD2".into())),
            ..Default::default()
        };
        let p = problems(&facts(None), &c, &w);
        assert!(p.contains(&Problem::Blocked(Block::NeedsVolume)));
    }

    #[test]
    fn a_target_holding_the_image_is_blocked() {
        let disks = demo::sample_disks();
        let place = Place {
            extents: vec![DiskExtent {
                disk: 1,
                start: 0,
                len: 1 << 20,
            }],
            free: None,
            filesystem: None,
        };
        let paths = [];
        let w = world(&disks, &place, &paths);
        let c = Choice {
            target: Some(Target::Disk("HD2".into())),
            ..Default::default()
        };
        let p = problems(&facts(Some(layout())), &c, &w);
        assert!(p.contains(&Problem::Blocked(Block::HoldsImage)));
    }

    #[test]
    fn omitted_partitions_are_said_to_stay_as_they_are() {
        let disks = demo::sample_disks();
        let place = Place::default();
        let paths = [];
        let w = world(&disks, &place, &paths);
        let c = Choice {
            target: Some(Target::File(PathBuf::from("X:\\out.img"))),
            ..Default::default()
        };
        let p = problems(&facts(Some(layout())), &c, &w);
        assert!(p.contains(&Problem::Warn(Warning::OmittedKept { numbers: vec![2] })));
    }

    #[test]
    fn fit_and_grow_need_a_whole_disk_and_an_included_partition() {
        let disks = demo::sample_disks();
        let place = Place::default();
        let paths = [];
        let w = world(&disks, &place, &paths);
        let f = facts(Some(layout()));
        let grow = Choice {
            target: Some(Target::File(PathBuf::from("out.img"))),
            grow: Some(1),
            ..Default::default()
        };
        assert!(problems(&f, &grow, &w).contains(&Problem::Blocked(Block::GrowNeedsFit)));
        let grow_missing = Choice {
            fit: true,
            grow: Some(2),
            ..grow.clone()
        };
        assert!(problems(&f, &grow_missing, &w).contains(&Problem::Blocked(Block::NotInImage(2))));
        let fit_part = Choice {
            scope: RestoreScope::Partition(1),
            fit: true,
            target: Some(Target::File(PathBuf::from("out.img"))),
            ..Default::default()
        };
        assert!(problems(&f, &fit_part, &w).contains(&Problem::Blocked(Block::FitNeedsWhole)));
    }

    #[test]
    fn encrypted_and_differential_images_need_their_secrets_first() {
        let disks = demo::sample_disks();
        let place = Place::default();
        let paths = [];
        let w = world(&disks, &place, &paths);
        let c = Choice {
            target: Some(Target::File(PathBuf::from("out.img"))),
            ..Default::default()
        };
        let mut f = facts(None);
        f.encrypted = true;
        f.differential = true;
        let p = problems(&f, &c, &w);
        assert!(p.contains(&Problem::Blocked(Block::ParentMissing)));
        assert!(p.contains(&Problem::Blocked(Block::PasswordRequired)));
    }

    #[test]
    fn the_image_itself_cannot_be_the_file_target() {
        let disks = demo::sample_disks();
        let place = Place::default();
        let paths = [PathBuf::from("D:\\bak\\a.dsna")];
        let w = world(&disks, &place, &paths);
        let c = Choice {
            target: Some(Target::File(PathBuf::from("d:\\BAK\\a.dsna"))),
            ..Default::default()
        };
        assert!(problems(&facts(None), &c, &w).contains(&Problem::Blocked(Block::SameFile)));
    }

    #[test]
    fn a_disk_target_asks_for_its_identity_and_only_a_confirmed_run_may_write_to_it() {
        let disks = demo::sample_disks();
        let place = Place::default();
        let paths = [];
        let w = world(&disks, &place, &paths);
        let c = Choice {
            target: Some(Target::Disk("HD2".into())),
            ..Default::default()
        };
        let before = options(&c, &w, false);
        assert!(!before.allow_device);
        assert_eq!(before.expected_disk.as_ref().unwrap().size, disks[1].size);
        assert!(options(&c, &w, true).allow_device);
        let file = Choice {
            target: Some(Target::File(PathBuf::from("out.img"))),
            ..Default::default()
        };
        assert!(!options(&file, &w, true).allow_device);
        assert!(options(&file, &w, true).expected_disk.is_none());
    }

    #[test]
    fn the_typed_word_must_name_the_target() {
        let disks = demo::sample_disks();
        let place = Place::default();
        let paths = [];
        let w = world(&disks, &place, &paths);
        let c = Choice {
            target: Some(Target::Disk("HD2".into())),
            ..Default::default()
        };
        let word = confirm_word(&c, &w).unwrap();
        assert!(confirmed_by(" hd2 ", &word));
        assert!(!confirmed_by("HD", &word));
        assert!(!confirmed_by("", &word));
    }

    #[test]
    fn fit_minimum_counts_each_partition_and_the_gpt_copy() {
        let l = layout();
        let m = fit_minimum(&l);
        assert_eq!(m, (1 << 20) + (10 << 20) + (40 << 20) + (1 << 20));
    }
}

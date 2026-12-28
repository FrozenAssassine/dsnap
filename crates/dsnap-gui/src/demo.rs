//! Invented disks and images for `--demo` and for the rendered scenes.
//!
//! The demo backend never reaches the engine: its jobs are simulated, and it
//! opens no dialogs and no files for writing. Nothing it reports is real.

use crate::backend::{Backend, Drive, ImageEntry, ImageInfo, InfoError, Opening, Stamp};
use crate::job::{self, JobHandle, JobSpec, Outcome, Report, Step, Update};
use dsnap_core::extract::FileVolume;
use dsnap_core::mount;
use dsnap_core::partitions::PartitionId;
use dsnap_core::partitions::{DiskLayout, PartitionInfo};
use dsnap_core::platform::disks::{Disk, DiskPartition, VolumeInfo};
use dsnap_core::platform::{DiskExtent, Place};
use dsnap_core::unmount::Mounted;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(test)]
thread_local! {
    /// Whether the demo claims administrator rights, for the pictures.
    pub static ELEVATED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Where the demo claims its sources are mounted, for the question about
    /// unmounting them. Nowhere when empty.
    pub static MOUNTED: std::cell::RefCell<Vec<&'static str>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;

fn part(
    start: u64,
    len: u64,
    type_name: &str,
    name: &str,
    volume: Option<VolumeInfo>,
) -> DiskPartition {
    DiskPartition {
        start,
        len,
        logical: false,
        type_name: type_name.into(),
        name: name.into(),
        volume,
    }
}

fn vol(
    id: &str,
    label: Option<&str>,
    fs: Option<&str>,
    used: Option<u64>,
    locked: bool,
    system: bool,
) -> VolumeInfo {
    VolumeInfo {
        id: id.into(),
        mounted_at: vec![format!("{id}\\")],
        label: label.map(Into::into),
        filesystem: fs.map(Into::into),
        used,
        locked,
        is_system: system,
    }
}

/// The disks of an ordinary PC and a few that test the edges: a plain USB
/// disk with a long label, a disk without a table, an MBR disk with logical
/// partitions and free space at its end, a BitLocker volume, and a dynamic disk.
pub fn sample_disks() -> Vec<Disk> {
    let nvme_size = 2_000_398_934_016u64;
    let mut at = MIB;
    let mut nvme_parts = vec![part(
        at,
        100 * MIB,
        "EFI system",
        "EFI-Systempartition",
        None,
    )];
    at += 100 * MIB;
    nvme_parts.push(part(
        at,
        16 * MIB,
        "Microsoft reserved",
        "Microsoft reserved partition",
        None,
    ));
    at += 16 * MIB;
    let c_len = 930 * GIB;
    nvme_parts.push(part(
        at,
        c_len,
        "Windows basic data",
        "Basisdaten",
        Some(vol(
            "C:",
            Some("Windows"),
            Some("NTFS"),
            Some(412 * GIB),
            false,
            true,
        )),
    ));
    at += c_len;
    nvme_parts.push(part(at, GIB, "Windows recovery", "Windows RE tools", None));
    at += GIB;
    nvme_parts.push(part(
        at,
        nvme_size - at - MIB,
        "Windows basic data",
        "Daten",
        Some(vol(
            "D:",
            Some("Daten"),
            Some("NTFS"),
            Some(655 * GIB),
            false,
            false,
        )),
    ));

    let nvme = Disk {
        id: "HD4".into(),
        number: Some(3),
        model: Some("Nordwind NVMe 2TB".into()),
        serial: Some("NW2201-77413".into()),
        bus: Some("NVMe".into()),
        size: nvme_size,
        sector_size: 512,
        style: Some("GPT".into()),
        is_system: true,
        partitions: nvme_parts,
    };

    let usb_size = 1_000_204_886_016u64;
    let usb = Disk {
        id: "HD2".into(),
        number: Some(1),
        model: Some("Kessel Portable 1TB".into()),
        serial: Some("KP-88130-04".into()),
        bus: Some("USB".into()),
        size: usb_size,
        sector_size: 512,
        style: Some("GPT".into()),
        is_system: false,
        partitions: vec![part(
            MIB,
            usb_size - 2 * MIB,
            "Windows basic data",
            "Archiv",
            Some(vol(
                "E:",
                Some("Projektarchiv 2019 – Kunden und Rechnungen"),
                Some("NTFS"),
                Some(310 * GIB),
                false,
                false,
            )),
        )],
    };

    let stick = Disk {
        id: "HD3".into(),
        number: Some(2),
        model: Some("Kingfisher USB 3.0".into()),
        serial: None,
        bus: Some("USB".into()),
        size: 64_023_257_088,
        sector_size: 512,
        style: None,
        is_system: false,
        partitions: Vec::new(),
    };

    let mbr = Disk {
        id: "HD5".into(),
        number: Some(4),
        model: Some("Altlast WD 500 GB".into()),
        serial: Some("WX41A9CD".into()),
        bus: Some("SATA".into()),
        size: 500_107_862_016,
        sector_size: 512,
        style: Some("MBR".into()),
        is_system: false,
        partitions: vec![
            part(
                MIB,
                200 * GIB,
                "NTFS/exFAT",
                "",
                Some(vol(
                    "F:",
                    Some("Alt-Windows"),
                    Some("NTFS"),
                    Some(120 * GIB),
                    false,
                    false,
                )),
            ),
            DiskPartition {
                logical: true,
                ..part(200 * GIB + 2 * MIB, 100 * GIB, "Linux", "", None)
            },
            DiskPartition {
                logical: true,
                ..part(
                    300 * GIB + 3 * MIB,
                    150 * GIB,
                    "FAT32",
                    "",
                    Some(vol(
                        "G:",
                        Some("Fotos"),
                        Some("FAT32"),
                        Some(40 * GIB),
                        false,
                        false,
                    )),
                )
            },
        ],
    };

    let locked = Disk {
        id: "HD6".into(),
        number: Some(5),
        model: Some("Quarzo SSD 1 TB".into()),
        serial: Some("QZ-7712".into()),
        bus: Some("SATA".into()),
        size: usb_size,
        sector_size: 512,
        style: Some("GPT".into()),
        is_system: false,
        partitions: vec![
            part(
                MIB,
                400 * GIB,
                "Windows basic data",
                "Tresor",
                Some(vol("H:", None, None, None, true, false)),
            ),
            part(
                401 * GIB + MIB,
                500 * GIB,
                "Windows basic data",
                "Fotos",
                Some(vol(
                    "I:",
                    Some("Fotos"),
                    Some("NTFS"),
                    Some(210 * GIB),
                    false,
                    false,
                )),
            ),
        ],
    };

    let ldm = Disk {
        id: "HD7".into(),
        number: Some(6),
        model: Some("Ersatzplatte 250 GB".into()),
        serial: Some("ER-250".into()),
        bus: Some("SATA".into()),
        size: 250_059_350_016,
        sector_size: 512,
        style: Some("MBR".into()),
        is_system: false,
        partitions: vec![part(
            MIB,
            250_059_350_016 - 2 * MIB,
            "Windows dynamic (LDM)",
            "",
            None,
        )],
    };

    vec![nvme, usb, stick, mbr, locked, ldm]
}

/// The disk inside an image of `HD4`: the EFI, MSR, C: and recovery partitions
/// are in it, D: is not.
pub fn sample_layout() -> DiskLayout {
    let mk = |number: u32,
              start: u64,
              len: u64,
              type_name: &str,
              name: &str,
              fs: &str,
              included: bool,
              captured: u64,
              fs_size: Option<u64>| PartitionInfo {
        number,
        start,
        len,
        logical: false,
        type_name: type_name.into(),
        name: name.into(),
        filesystem: if included { fs.into() } else { String::new() },
        included,
        captured,
        fs_size,
    };
    let nvme = sample_disks().remove(0);
    let p = &nvme.partitions;
    DiskLayout {
        style: "GPT disk".into(),
        sector_size: 512,
        size: nvme.size,
        partitions: vec![
            mk(
                1,
                p[0].start,
                p[0].len,
                "EFI system",
                "EFI-Systempartition",
                "FAT32",
                true,
                60 * MIB,
                Some(100 * MIB),
            ),
            mk(
                2,
                p[1].start,
                p[1].len,
                "Microsoft reserved",
                "Microsoft reserved partition",
                "",
                true,
                0,
                None,
            ),
            mk(
                3,
                p[2].start,
                p[2].len,
                "Windows basic data",
                "Basisdaten",
                "NTFS",
                true,
                412 * GIB,
                Some(930 * GIB),
            ),
            mk(
                4,
                p[3].start,
                p[3].len,
                "Windows recovery",
                "Windows RE tools",
                "NTFS",
                true,
                500 * MIB,
                Some(GIB),
            ),
            mk(
                5,
                p[4].start,
                p[4].len,
                "Windows basic data",
                "Daten",
                "NTFS",
                false,
                0,
                None,
            ),
        ],
    }
}

/// Images in the demo folder.
pub fn sample_images() -> Vec<ImageEntry> {
    vec![
        ImageEntry {
            path: PathBuf::from("D:\\Sicherung\\HD4_2026-12-20_0912.dsna"),
            created_unix: 1_797_757_920,
            source_label: "HD4".into(),
            source_size: 2_000_398_934_016,
            stored_bytes: 412 * GIB,
            encrypted: false,
            differential: false,
            parts: 1,
        },
        ImageEntry {
            path: PathBuf::from("D:\\Sicherung\\HD4_2026-12-22_1804.dsna"),
            created_unix: 1_797_958_240,
            source_label: "HD4".into(),
            source_size: 2_000_398_934_016,
            stored_bytes: 9 * GIB,
            encrypted: false,
            differential: true,
            parts: 1,
        },
        ImageEntry {
            path: PathBuf::from("D:\\Sicherung\\HD2_verschluesselt_2026-11-03.dsna"),
            created_unix: 1_793_690_200,
            source_label: "HD2".into(),
            source_size: 1_000_204_886_016,
            stored_bytes: 310 * GIB,
            encrypted: true,
            differential: false,
            parts: 3,
        },
        ImageEntry {
            path: PathBuf::from("D:\\Sicherung\\C_2026-12-05_2210.dsna"),
            created_unix: 1_796_508_600,
            source_label: "C:".into(),
            source_size: 930 * GIB,
            stored_bytes: 88 * GIB,
            encrypted: false,
            differential: false,
            parts: 1,
        },
    ]
}

/// The place a demo path lies on: `E:` is a disk being backed up, `D:` is a
/// partition of the system disk, `F:` a FAT32 stick with little room, and
/// anything else is an empty external drive.
pub fn demo_place(path: &Path) -> Place {
    let s = path.to_string_lossy().to_uppercase();
    let disks = sample_disks();
    let nvme = &disks[0];
    if s.starts_with("E:") {
        Place {
            extents: vec![DiskExtent {
                disk: 1,
                start: MIB,
                len: 1_000_000_000_000,
            }],
            free: Some(180 * GIB),
            filesystem: Some("NTFS".into()),
        }
    } else if s.starts_with("D:") {
        let d = nvme.partitions.last().expect("the system disk has D:");
        Place {
            extents: vec![DiskExtent {
                disk: 3,
                start: d.start,
                len: d.len,
            }],
            free: Some(300 * GIB),
            filesystem: Some("NTFS".into()),
        }
    } else if s.starts_with("F:") {
        Place {
            extents: Vec::new(),
            free: Some(3 * GIB),
            filesystem: Some("FAT32".into()),
        }
    } else {
        Place {
            extents: Vec::new(),
            free: Some(500 * GIB),
            filesystem: Some("NTFS".into()),
        }
    }
}

#[cfg(test)]
fn demo_mounted(at: &str) -> Mounted {
    let label = at.rsplit('/').next().filter(|n| !n.is_empty());
    Mounted {
        device: "/dev/sdb1".into(),
        at: at.into(),
        label: label.map(str::to_string),
        fs_type: "ext4".into(),
        options: "rw".into(),
        super_options: "rw".into(),
        root: "/".into(),
        uid: 0,
        gid: 0,
    }
}

/// A backend for `--demo` and the rendered pictures.
pub struct DemoBackend;

impl Backend for DemoBackend {
    fn is_demo(&self) -> bool {
        true
    }

    fn disks(&self) -> Result<Vec<Disk>, String> {
        Ok(sample_disks())
    }

    fn place_of(&self, path: &Path) -> Place {
        demo_place(path)
    }

    fn mounts_in_the_way(
        &self,
        _source: &str,
        _partitions: Option<&[PartitionId]>,
    ) -> Vec<Mounted> {
        #[cfg(test)]
        return MOUNTED.with_borrow(|at| at.iter().map(|at| demo_mounted(at)).collect());
        #[cfg(not(test))]
        Vec::new()
    }

    fn can_read_disks(&self) -> bool {
        #[cfg(test)]
        return ELEVATED.get();
        #[cfg(not(test))]
        false
    }

    fn relaunch_elevated(&self) -> Result<(), String> {
        Err("the demo does not restart with rights".into())
    }

    fn image_info(
        &self,
        path: &Path,
        password: Option<&str>,
        parent: Option<&Path>,
    ) -> Result<ImageInfo, InfoError> {
        let name = path.to_string_lossy().to_lowercase();
        let entry = sample_images()
            .into_iter()
            .find(|e| e.path == path)
            .ok_or_else(|| InfoError::Failed("not an image of the demo".into()))?;
        if entry.encrypted && password != Some("demo") {
            return Err(if password.is_some() {
                InfoError::WrongPassword
            } else {
                InfoError::PasswordRequired
            });
        }
        let layout = if name.contains("hd4") && (!entry.differential || parent.is_some()) {
            Some(sample_layout())
        } else {
            None
        };
        Ok(ImageInfo {
            created_unix: entry.created_unix,
            source_label: entry.source_label.clone(),
            source_size: entry.source_size,
            stored_bytes: entry.stored_bytes,
            encrypted: entry.encrypted,
            differential: entry.differential,
            computer: Some("PC-BUERO".into()),
            layout,
        })
    }

    fn find_parent(&self, path: &Path) -> Option<PathBuf> {
        path.to_string_lossy()
            .contains("1804")
            .then(|| PathBuf::from("D:\\Sicherung\\HD4_2026-12-20_0912.dsna"))
    }

    fn images_in(&self, _dir: &Path) -> Vec<ImageEntry> {
        sample_images()
    }

    fn file_len(&self, _path: &Path) -> Option<u64> {
        None
    }

    fn start(&self, spec: JobSpec) -> JobHandle {
        let (tx, cancel, handle) = job::manual(spec.kind());
        std::thread::spawn(move || {
            let ticks = 40u64;
            let labels: Vec<String> = match &spec {
                JobSpec::Backup { steps, .. } => steps.iter().map(|s| s.label.clone()).collect(),
                JobSpec::Restore(s) => vec![s.label.clone()],
                JobSpec::Verify { label, .. } | JobSpec::Compare { label, .. } => {
                    vec![label.clone()]
                }
            };
            let mut steps = Vec::new();
            for (i, label) in labels.iter().enumerate() {
                let _ = tx.send(Update::Phase {
                    index: i,
                    total: labels.len(),
                    phase: match spec {
                        JobSpec::Restore(_) => job::Phase::Restore,
                        JobSpec::Verify { .. } => job::Phase::Verify,
                        JobSpec::Compare { .. } => job::Phase::Compare,
                        JobSpec::Backup { .. } => job::Phase::Backup,
                    },
                    label: label.clone(),
                });
                for t in 0..=ticks {
                    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                        steps.push(Step {
                            label: label.clone(),
                            outcome: Outcome::Cancelled {
                                note: "Demo: stopped. Nothing was written.".into(),
                            },
                        });
                        let _ = tx.send(Update::Finished(steps));
                        return;
                    }
                    let _ = tx.send(Update::Progress {
                        done: t,
                        total: ticks,
                        bytes_total: 412 * GIB,
                    });
                    std::thread::sleep(Duration::from_millis(60));
                }
                steps.push(Step {
                    label: label.clone(),
                    outcome: Outcome::Done {
                        report: Report {
                            files: vec![PathBuf::from(format!("D:\\Sicherung\\{label}.dsna"))],
                            bytes_stored: 412 * GIB,
                            source_size: 2_000_398_934_016,
                            warnings: Vec::new(),
                            changes: Vec::new(),
                        },
                        verify: None,
                    },
                });
            }
            let _ = tx.send(Update::Finished(steps));
        });
        handle
    }

    fn open_folder(&self, _dir: &Path) {}

    fn pick_image(&self, _save: bool, _name: &str) -> Option<PathBuf> {
        None
    }

    fn pick_browsable(&self) -> Option<PathBuf> {
        None
    }

    fn pick_folder(&self, _start: Option<&Path>) -> Option<PathBuf> {
        None
    }

    fn stamp(&self) -> Stamp {
        Stamp {
            date: "2026-12-23".into(),
            time: "1432".into(),
        }
    }

    fn can_mount(&self) -> Result<(), String> {
        Ok(())
    }

    fn mounts_all(&self, _: &[FileVolume]) -> bool {
        true
    }

    fn volumes(&self, what: &Opening) -> Result<Vec<FileVolume>, InfoError> {
        if what.image.as_os_str().is_empty() {
            return Err(InfoError::Failed("no image".into()));
        }
        let volume = |n, file_system, size| FileVolume {
            partition: Some(n),
            file_system,
            size,
        };
        Ok(vec![
            volume(1, "FAT", 260 << 20),
            volume(3, "NTFS", 930 * GIB),
            volume(4, "NTFS", 931 * GIB),
        ])
    }

    fn mount(&self, _: &Opening, partition: Option<u32>) -> Result<Box<dyn Drive>, String> {
        Ok(Box::new(DemoDrive(partition)))
    }
}

struct DemoDrive(Option<u32>);

impl Drive for DemoDrive {
    fn places(&self) -> Vec<mount::Place> {
        let place = |path: &str| mount::Place {
            path: path.into(),
            file_system: "NTFS".into(),
        };
        match self.0 {
            Some(_) => vec![place("Y:\\")],
            None => vec![place("G:\\"), place("H:\\")],
        }
    }
    fn problems(&self) -> Vec<String> {
        match self.0 {
            None => {
                vec!["partition 4, byte 71303168: it was left out of the backup (--exclude)".into()]
            }
            _ => Vec::new(),
        }
    }
    fn is_alive(&self) -> bool {
        true
    }
}

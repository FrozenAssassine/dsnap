//! The real backend: the engine, the disks, the file dialogs.
//!
//! Nothing here writes to a disk by itself. Writes happen only in jobs that
//! the interface starts after its confirmation.

use crate::backend::{Backend, Drive, ImageEntry, ImageInfo, InfoError, Opening, Stamp};
use crate::job::{self, JobHandle, JobSpec};
use dsnap_core::error::Error as CoreError;
use dsnap_core::extract::{self, FileVolume};
use dsnap_core::image::{self, ImageReader};
use dsnap_core::mount;
use dsnap_core::partitions::{self, PartitionId};
use dsnap_core::platform::{self, disks::Disk, Place};
use dsnap_core::unmount::{self, Mounted};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub struct RealBackend;

fn info_error(e: CoreError) -> InfoError {
    match e {
        CoreError::PasswordRequired => InfoError::PasswordRequired,
        CoreError::BadPassword => InfoError::WrongPassword,
        e => InfoError::Failed(e.to_string()),
    }
}

fn opened(what: &Opening) -> Result<ImageReader, CoreError> {
    let parent = what
        .parent
        .clone()
        .or_else(|| image::find_parent(&what.image));
    image::open_to_browse(&what.image, parent.as_deref(), what.password.as_deref())
}

struct RealDrive {
    mounted: Option<mount::Shown>,
    problems: Arc<Mutex<Vec<String>>>,
    /// A directory made for it, removed with it.
    made: Option<PathBuf>,
}

impl Drive for RealDrive {
    fn places(&self) -> Vec<mount::Place> {
        self.mounted
            .as_ref()
            .map(|m| m.places())
            .unwrap_or_default()
    }
    fn problems(&self) -> Vec<String> {
        self.problems.lock().map(|p| p.clone()).unwrap_or_default()
    }
    fn is_alive(&self) -> bool {
        self.mounted.as_ref().is_some_and(|m| m.is_alive())
    }
}

impl Drop for RealDrive {
    fn drop(&mut self) {
        drop(self.mounted.take());
        if let Some(d) = &self.made {
            // Fails, as it should, if anything is still in it.
            let _ = std::fs::remove_dir(d);
            let _ = d.parent().map(std::fs::remove_dir);
        }
    }
}

/// Windows has drive letters; elsewhere a new directory is needed.
fn new_mount_point() -> std::io::Result<Option<PathBuf>> {
    if cfg!(windows) {
        return Ok(None);
    }
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map_or_else(std::env::temp_dir, PathBuf::from)
        .join(format!("dsnap-{}", std::process::id()));
    match std::fs::create_dir(&base) {
        Ok(()) => platform::let_pass(&base)?,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    for n in 1.. {
        let p = base.join(n.to_string());
        match std::fs::create_dir(&p) {
            Ok(()) => return Ok(Some(p)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    unreachable!("the numbers do not run out")
}

impl Backend for RealBackend {
    fn is_demo(&self) -> bool {
        false
    }

    fn disks(&self) -> Result<Vec<Disk>, String> {
        platform::list_disks().map_err(|e| e.to_string())
    }

    fn place_of(&self, path: &Path) -> Place {
        platform::place_of(path)
    }

    fn can_read_disks(&self) -> bool {
        platform::can_read_raw_devices()
    }

    fn relaunch_elevated(&self) -> Result<(), String> {
        platform::relaunch_elevated().map_err(|e| e.to_string())
    }

    fn image_info(
        &self,
        path: &Path,
        password: Option<&str>,
        parent: Option<&Path>,
    ) -> Result<ImageInfo, InfoError> {
        let mut img = image::open_with_parent(path, parent, password).map_err(info_error)?;
        let m = img.metadata().clone();
        // A differential image without its parent cannot be read at all, so
        // its disk layout waits until the parent is given.
        let layout = if img.is_differential() && !img.has_parent() {
            None
        } else {
            partitions::list(&mut img).ok()
        };
        Ok(ImageInfo {
            created_unix: m.created_unix,
            source_label: m.source_label.clone(),
            source_size: m.source_size,
            stored_bytes: m.stored_bytes,
            encrypted: m.encryption.is_some(),
            differential: m.parent.is_some(),
            computer: m.computer_name.clone(),
            layout,
        })
    }

    fn find_parent(&self, path: &Path) -> Option<PathBuf> {
        image::find_parent(path)
    }

    fn images_in(&self, dir: &Path) -> Vec<ImageEntry> {
        image::images_in(dir)
            .into_iter()
            .map(|(path, m)| ImageEntry {
                path,
                created_unix: m.created_unix,
                source_label: m.source_label.clone(),
                source_size: m.source_size,
                stored_bytes: m.stored_bytes,
                encrypted: m.encryption.is_some(),
                differential: m.parent.is_some(),
                parts: m.part_count,
            })
            .collect()
    }

    fn file_len(&self, path: &Path) -> Option<u64> {
        std::fs::metadata(path)
            .ok()
            .filter(|m| m.is_file())
            .map(|m| m.len())
    }

    fn start(&self, spec: JobSpec) -> JobHandle {
        job::spawn(spec)
    }

    fn mounts_in_the_way(&self, source: &str, partitions: Option<&[PartitionId]>) -> Vec<Mounted> {
        // What cannot be read now fails in the job, which says why.
        unmount::in_the_way(source, partitions).unwrap_or_default()
    }

    fn open_folder(&self, dir: &Path) {
        let program = if cfg!(windows) {
            "explorer"
        } else {
            "xdg-open"
        };
        let _ = std::process::Command::new(program).arg(dir).spawn();
    }

    fn pick_image(&self, save: bool, name: &str) -> Option<PathBuf> {
        let dialog = rfd::FileDialog::new().add_filter("dsnap image", &["dsna"]);
        if save {
            dialog.set_file_name(name).save_file()
        } else {
            dialog.pick_file()
        }
    }

    fn pick_browsable(&self) -> Option<PathBuf> {
        rfd::FileDialog::new()
            .add_filter("dsnap / Drive Snapshot image", &["dsna", "sna"])
            .pick_file()
    }

    fn pick_folder(&self, start: Option<&Path>) -> Option<PathBuf> {
        let mut dialog = rfd::FileDialog::new();
        if let Some(s) = start {
            dialog = dialog.set_directory(s);
        }
        dialog.pick_folder()
    }

    fn stamp(&self) -> Stamp {
        let t =
            time::OffsetDateTime::now_local().unwrap_or_else(|_| time::OffsetDateTime::now_utc());
        Stamp {
            date: format!("{:04}-{:02}-{:02}", t.year(), t.month() as u8, t.day()),
            time: format!("{:02}{:02}", t.hour(), t.minute()),
        }
    }

    fn can_mount(&self) -> Result<(), String> {
        mount::ready().map_err(str::to_string)
    }

    fn mounts_all(&self, volumes: &[FileVolume]) -> bool {
        #[cfg(windows)]
        let as_disk = platform::is_elevated();
        #[cfg(not(windows))]
        let as_disk = false;
        as_disk && volumes.iter().any(|v| !v.file_system.starts_with("ext"))
    }

    fn volumes(&self, what: &Opening) -> Result<Vec<FileVolume>, InfoError> {
        let mut img = opened(what).map_err(info_error)?;
        extract::file_volumes(&mut img).map_err(info_error)
    }

    fn mount(&self, what: &Opening, partition: Option<u32>) -> Result<Box<dyn Drive>, String> {
        let img = opened(what).map_err(|e| e.to_string())?;
        let problems = Arc::new(Mutex::new(Vec::new()));
        let to = problems.clone();
        let report = Box::new(move |file: &str, why: &str| {
            if let Ok(mut p) = to.lock() {
                p.push(format!("{file}: {why}"));
            }
        });
        let made = new_mount_point().map_err(|e| e.to_string())?;
        let mut drive = RealDrive {
            mounted: None,
            problems,
            made: made.clone(),
        };
        let m = mount::show(img, partition, made.as_deref(), report).map_err(|e| e.to_string())?;
        drive.mounted = Some(m);
        Ok(Box::new(drive))
    }
}

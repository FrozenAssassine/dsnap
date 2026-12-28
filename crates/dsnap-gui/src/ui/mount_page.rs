//! The drive page: the files of an image in the file manager, read-only.

use super::task::Task;
use super::widgets::{self, Tone};
use super::{Env, Intent};
use crate::backend::{Backend, Drive, InfoError, Opening};
use crate::fmt;
use crate::i18n::tr;
use dsnap_core::extract::FileVolume;
use eframe::egui::{self, Ui};
use std::path::PathBuf;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

type Volumes = Result<Vec<FileVolume>, InfoError>;
type Mounting = Result<Box<dyn Drive>, String>;

struct Shown {
    drive: Box<dyn Drive>,
    image: PathBuf,
    partition: Option<u32>,
}

#[derive(Default)]
pub struct MountPage {
    pub image_text: String,
    parent_text: String,
    password: String,
    show_pw: bool,
    looking: Option<(Opening, Task<Volumes>)>,
    /// What is in the image that was looked at last.
    found: Option<(Opening, Vec<FileVolume>)>,
    mounting: Option<(Opening, Option<u32>, Task<Mounting>)>,
    drives: Vec<Shown>,
    /// Being unmounted, which takes a moment if a file is open.
    leaving: Vec<JoinHandle<()>>,
    error: Option<String>,
}

impl Drop for MountPage {
    fn drop(&mut self) {
        for t in self.leaving.drain(..) {
            let _ = t.join();
        }
    }
}

impl MountPage {
    fn opening(&self) -> Opening {
        let path = |s: &str| (!s.trim().is_empty()).then(|| PathBuf::from(s.trim()));
        Opening {
            image: path(&self.image_text).unwrap_or_default(),
            parent: path(&self.parent_text),
            password: (!self.password.is_empty()).then(|| self.password.clone()),
        }
    }

    pub fn look(&mut self, backend: &Arc<dyn Backend>) {
        let (what, b) = (self.opening(), backend.clone());
        self.error = None;
        self.found = None;
        let w = what.clone();
        self.looking = Some((what, Task::spawn(move || b.volumes(&w))));
    }

    #[cfg(test)]
    pub fn choose(&mut self, volumes: Vec<FileVolume>) {
        self.found = Some((self.opening(), volumes));
    }

    fn mount(&mut self, backend: &Arc<dyn Backend>, what: Opening, partition: Option<u32>) {
        let (w, b) = (what.clone(), backend.clone());
        self.error = None;
        let task = Task::spawn(move || b.mount(&w, partition));
        self.mounting = Some((what, partition, task));
    }

    #[cfg(test)]
    pub fn is_idle(&self) -> bool {
        !self.waiting()
    }

    fn waiting(&self) -> bool {
        self.looking.is_some() || self.mounting.is_some() || !self.leaving.is_empty()
    }

    pub fn pump(&mut self, backend: &Arc<dyn Backend>) {
        if let Some(r) = self.looking.as_ref().and_then(|(_, t)| t.poll()) {
            let (what, _) = self.looking.take().expect("just seen");
            match r.unwrap_or_else(|e| Err(InfoError::Failed(e))) {
                // Nothing to choose from: go on by itself.
                Ok(v) if v.len() == 1 => self.mount(backend, what, v[0].partition),
                Ok(v) if backend.mounts_all(&v) => self.mount(backend, what, None),
                Ok(v) => self.found = Some((what, v)),
                Err(e) => {
                    self.error = Some(match e {
                        InfoError::PasswordRequired => tr(
                            "Das Abbild ist verschlüsselt. Geben Sie das Passwort ein.",
                            "The image is encrypted. Enter the password.",
                        )
                        .into(),
                        InfoError::WrongPassword => tr(
                            "Das Passwort ist falsch, oder das Abbild ist beschädigt.",
                            "The password is wrong, or the image is damaged.",
                        )
                        .into(),
                        InfoError::Failed(e) => e,
                    })
                }
            }
        }
        if let Some(r) = self.mounting.as_ref().and_then(|(_, _, t)| t.poll()) {
            let (what, partition, _) = self.mounting.take().expect("just seen");
            match r.unwrap_or_else(Err) {
                Ok(drive) => self.drives.push(Shown {
                    drive,
                    image: what.image,
                    partition,
                }),
                Err(e) => self.error = Some(e),
            }
        }
        self.drives.retain(|d| d.drive.is_alive());
        self.leaving.retain(|t| !t.is_finished());
    }

    pub fn ui(&mut self, ui: &mut Ui, env: &Env) -> Option<Intent> {
        let mut intent = None;
        let p = env.p;
        widgets::page_title(
            ui,
            &p,
            tr("Abbild als Laufwerk", "An image as a drive"),
            tr(
                "Zeigt die Dateien eines Abbilds im Dateimanager, zum Ansehen und Herauskopieren. Das Abbild wird nicht verändert.",
                "Shows the files of an image in the file manager, to look at and copy out. The image is not changed.",
            ),
            |_| {},
        );

        let ready = env.backend.can_mount();
        if ready.is_err()
            && widgets::needs_admin(
                ui,
                &p,
                tr(
                    "Damit Windows ein Abbild als Laufwerk zeigt, braucht dsnap Administratorrechte.",
                    "For Windows to show an image as a drive, dsnap needs administrator rights.",
                ),
            )
        {
            intent = Some(Intent::Relaunch);
        }
        if let Some(e) = env.elevate_error {
            widgets::notice_text(ui, &p, Tone::Error, e);
        }

        widgets::card(ui, &p, |ui| {
            widgets::image_form(
                ui,
                &p,
                env.backend,
                widgets::ImageForm {
                    image: &mut self.image_text,
                    parent: &mut self.parent_text,
                    password: &mut self.password,
                    show: &mut self.show_pw,
                    sna: true,
                },
            );
        });
        ui.add_space(8.0);

        // A choice made for another image or password no longer counts.
        let now = self.opening();
        if self.found.as_ref().is_some_and(|(w, _)| *w != now) {
            self.found = None;
        }
        let can = ready.is_ok() && !self.waiting() && !self.image_text.trim().is_empty();
        ui.horizontal(|ui| {
            if widgets::primary(ui, &p, tr("Einbinden", "Mount"), can) {
                self.look(env.backend);
            }
            if self.waiting() {
                ui.spinner();
            }
        });
        if let Some(e) = &self.error {
            ui.add_space(8.0);
            widgets::notice_text(ui, &p, Tone::Error, e);
        }

        let mut chosen = None;
        if let Some((_, volumes)) = &self.found {
            ui.add_space(8.0);
            widgets::card(ui, &p, |ui| {
                if volumes.is_empty() {
                    ui.label(tr(
                        "Keine Partition in diesem Abbild enthält Dateien, die hier gelesen werden können.",
                        "No partition in this image holds files that can be read here.",
                    ));
                } else {
                    ui.label(tr("Welche Partition?", "Which partition?"));
                }
                for v in volumes {
                    let title = format!(
                        "{} {}",
                        tr("Partition", "Partition"),
                        v.partition.map_or(String::new(), |n| n.to_string()),
                    );
                    let sub = format!("{} · {}", v.file_system, fmt::bytes(v.size));
                    if widgets::list_row(ui, &p, false, &title, &sub, &[]) && can {
                        chosen = Some(v.partition);
                    }
                }
            });
        }
        if let Some(partition) = chosen {
            self.mount(env.backend, now, partition);
        }

        self.drives_ui(ui, env);

        // The terms of WinFsp ask for this wherever it may be used.
        #[cfg(windows)]
        if dsnap_core::mount::available().is_ok() {
            ui.add_space(12.0);
            widgets::subtle(
                ui,
                &p,
                "WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos · https://github.com/winfsp/winfsp",
            );
        }
        if self.waiting() || !self.drives.is_empty() {
            ui.ctx().request_repaint_after(Duration::from_millis(300));
        }
        intent
    }

    fn drives_ui(&mut self, ui: &mut Ui, env: &Env) {
        if self.drives.is_empty() {
            return;
        }
        let p = env.p;
        widgets::section(ui, tr("Eingebunden", "Mounted"), |_| {});
        let mut gone = None;
        for (i, d) in self.drives.iter().enumerate() {
            widgets::card(ui, &p, |ui| {
                let name = d.image.file_name().unwrap_or_default().to_string_lossy();
                let part = d.partition.map_or(String::new(), |n| {
                    format!(" · {} {n}", tr("Partition", "partition"))
                });
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if widgets::secondary(ui, tr("Trennen", "Unmount")) {
                            gone = Some(i);
                        }
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            let text = super::bold(format!("{name}{part}"), 14.0);
                            ui.add(egui::Label::new(text).truncate());
                        });
                    });
                });
                for place in d.drive.places() {
                    ui.horizontal(|ui| {
                        let (r, _) =
                            ui.allocate_exact_size(egui::vec2(24.0, 24.0), egui::Sense::hover());
                        widgets::icon(ui.painter(), widgets::Icon::Drive, r.center(), p.accent);
                        let at = place.path.display().to_string();
                        ui.label(super::bold(at.trim_end_matches('\\'), 15.0));
                        ui.label(egui::RichText::new(&place.file_system).color(p.weak));
                        if widgets::secondary(ui, tr("Öffnen", "Open")) {
                            env.backend.open_folder(&place.path);
                        }
                    });
                }
                let problems = d.drive.problems();
                if !problems.is_empty() {
                    let shown = problems.len().min(5);
                    let mut text = format!(
                        "{} {}:\n{}",
                        problems.len(),
                        tr("nicht lesbar", "unreadable"),
                        problems[..shown].join("\n")
                    );
                    if problems.len() > shown {
                        text.push_str("\n…");
                    }
                    widgets::notice_text(ui, &p, Tone::Warn, &text);
                }
            });
            ui.add_space(4.0);
        }
        widgets::subtle(
            ui,
            &p,
            tr(
                "Beim Schließen des Fensters werden alle Laufwerke getrennt.",
                "Closing the window unmounts all drives.",
            ),
        );
        if let Some(i) = gone {
            let d = self.drives.remove(i);
            self.leaving.push(std::thread::spawn(move || drop(d)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo::DemoBackend;
    use crate::real::RealBackend;

    fn settle(page: &mut MountPage, b: &Arc<dyn Backend>) {
        for _ in 0..500 {
            page.pump(b);
            if !page.waiting() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("it does not end");
    }

    #[test]
    fn a_disk_shows_all_its_drives_at_once() {
        let b: Arc<dyn Backend> = Arc::new(DemoBackend);
        let mut page = MountPage::default();
        page.image_text = "disk.dsna".into();
        page.look(&b);
        settle(&mut page, &b);
        assert!(page.found.is_none(), "there is nothing to choose");
        assert_eq!(page.drives.len(), 1);
        assert_eq!(page.drives[0].drive.places().len(), 2);
    }

    /// For real where it can be done without special rights.
    #[test]
    fn a_volume_is_mounted_without_asking() {
        let b: Arc<dyn Backend> = Arc::new(RealBackend);
        // Elevated, this would add a disk to the Windows that runs the tests.
        if cfg!(windows) || !std::path::Path::new("/dev/fuse").exists() {
            eprintln!("NOT TESTED here");
            return;
        }
        let image = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../dsnap-core/tests/fixtures/files-ntfs.dsna");
        let mut page = MountPage::default();
        page.image_text = image.display().to_string();
        page.look(&b);
        settle(&mut page, &b);
        assert_eq!(page.error, None);
        let point = page.drives[0].drive.places()[0].path.clone();
        assert!(point.join("docs").is_dir());
        page.drives.clear();
        assert!(!point.join("docs").exists());
    }
}

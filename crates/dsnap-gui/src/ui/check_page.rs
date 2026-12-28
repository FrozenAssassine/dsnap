//! The check page: is an image intact, or does it still match its source?

use super::widgets;
use super::{Env, Intent};
use crate::i18n::tr;
use crate::job::JobSpec;
use dsnap_core::platform::disks::Disk;
use eframe::egui::{self, Ui};
use std::path::PathBuf;

#[derive(Default)]
pub struct CheckPage {
    pub image_text: String,
    parent_text: String,
    password: String,
    show_pw: bool,
    /// Compare with a disk instead of checking the image alone.
    compare: bool,
    source: Option<String>,
}

impl CheckPage {
    pub fn ui(&mut self, ui: &mut Ui, env: &Env) -> Option<Intent> {
        let p = env.p;
        let mut intent = None;
        widgets::page_title(
            ui,
            &p,
            tr("Abbild prüfen", "Check an image"),
            tr(
                "Stimmt jeder Block noch mit seiner Prüfsumme überein? Es wird nichts geschrieben.",
                "Does every block still match its checksum? Nothing is written.",
            ),
            |_| {},
        );

        widgets::card(ui, &p, |ui| {
            widgets::image_form(
                ui,
                &p,
                env.backend,
                widgets::ImageForm {
                    image: &mut self.image_text,
                    parent: &mut self.parent_text,
                    sna: false,
                    password: &mut self.password,
                    show: &mut self.show_pw,
                },
            );
        });
        ui.add_space(4.0);
        widgets::card(ui, &p, |ui| {
            if widgets::radio(
                ui,
                &p,
                !self.compare,
                tr("Nur das Abbild prüfen", "Check the image alone"),
            ) {
                self.compare = false;
            }
            ui.horizontal(|ui| {
                if widgets::radio(
                    ui,
                    &p,
                    self.compare,
                    tr(
                        "Auch mit dem Original vergleichen",
                        "Compare with the original too",
                    ),
                ) {
                    self.compare = true;
                }
                let label = match env
                    .disks
                    .iter()
                    .find(|d| Some(&d.id) == self.source.as_ref())
                {
                    Some(d) => disk_label(d),
                    None => tr("Festplatte wählen", "pick a disk").into(),
                };
                ui.add_enabled_ui(self.compare, |ui| {
                    egui::ComboBox::from_id_salt("check-source")
                        .width(280.0)
                        .selected_text(label)
                        .show_ui(ui, |ui| {
                            for d in env.disks {
                                let on = self.source.as_ref() == Some(&d.id);
                                if ui.selectable_label(on, disk_label(d)).clicked() {
                                    self.source = Some(d.id.clone());
                                }
                            }
                        });
                });
            });
        });
        if self.compare
            && !env.can_read
            && widgets::needs_admin(
                ui,
                &p,
                tr(
                    "Der Vergleich mit einer Festplatte braucht Administratorrechte.",
                    "Comparing with a disk needs administrator rights.",
                ),
            )
        {
            intent = Some(Intent::Relaunch);
        }
        if let Some(e) = env.elevate_error {
            widgets::notice_text(ui, &p, widgets::Tone::Error, e);
        }

        ui.add_space(8.0);
        let image = self.image_text.trim();
        let reason = if env.busy {
            Some(tr("Ein Vorgang läuft bereits.", "A job is already running.").to_string())
        } else if image.is_empty() {
            Some(tr("Wählen Sie ein Abbild.", "Choose an image.").to_string())
        } else if self.compare && self.source.is_none() {
            Some(
                tr(
                    "Wählen Sie die Festplatte für den Vergleich.",
                    "Pick the disk to compare with.",
                )
                .to_string(),
            )
        } else if self.compare && !env.can_read {
            Some(
                tr(
                    "Der Vergleich mit einer Festplatte braucht Administratorrechte.",
                    "Comparing with a disk needs administrator rights.",
                )
                .to_string(),
            )
        } else {
            None
        };
        ui.horizontal(|ui| {
            let label = if self.compare {
                tr("Vergleichen", "Compare")
            } else {
                tr("Prüfen", "Check")
            };
            if widgets::primary(ui, &p, label, reason.is_none()) {
                let image = PathBuf::from(image);
                let parent = (!self.parent_text.trim().is_empty())
                    .then(|| PathBuf::from(self.parent_text.trim()));
                let password = (!self.password.is_empty()).then(|| self.password.clone());
                let bytes_total = env.backend.file_len(&image).unwrap_or(0);
                let label = image
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                intent = Some(Intent::start(if self.compare {
                    JobSpec::Compare {
                        label,
                        image,
                        source: self.source.clone().unwrap_or_default(),
                        parent,
                        password,
                        bytes_total,
                    }
                } else {
                    JobSpec::Verify {
                        label,
                        image,
                        parent,
                        password,
                        bytes_total,
                    }
                }));
            }
            if let Some(r) = &reason {
                widgets::subtle(ui, &p, r);
            }
        });
        intent
    }

    /// The disks were read again: `HD2` may stand for another device by now.
    pub fn disks_changed(&mut self, old: &[Disk], new: &[Disk]) {
        self.source = self
            .source
            .take()
            .filter(|id| crate::model::backup::still_there(id, old, new));
    }

    pub fn pump(&mut self, _backend: &std::sync::Arc<dyn crate::backend::Backend>) {}
}

fn disk_label(d: &Disk) -> String {
    let name = super::backup_page::disk_name(d);
    format!("{} · {name}", super::backup_page::disk_title(d))
}

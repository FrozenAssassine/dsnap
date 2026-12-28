//! The restore page: choose an image, what of it to restore, where to put it,
//! and confirm in words what will be erased.

use super::backup_page::{
    disk_line, disk_name, disk_title, no_table_cell, part_cell, volume_title,
};
use super::disk_graph::{self, Card, Cell, Hit, Sort, State};
use super::widgets::{self, Tone};
use super::{theme, Env, Intent};
use crate::backend::{Backend, ImageEntry, ImageInfo, InfoError};
use crate::fmt;
use crate::i18n::tr;
use crate::job::{JobSpec, RestoreStep};
use crate::model::backup::slots;
use crate::model::boxes::Slot;
use crate::model::restore::{self, Block, Choice, Facts, Problem, Target, Warning, World};
use crate::ui::task::Task;
use dsnap_core::partitions::DiskLayout;
use dsnap_core::platform::disks::{Disk, DiskPartition};
use dsnap_core::platform::Place;
use dsnap_core::restore::RestoreScope;
use eframe::egui::{self, Ui};
use std::path::{Path, PathBuf};
use std::sync::Arc;

type InfoResult = Result<ImageInfo, InfoError>;

#[derive(Default)]
pub struct RestorePage {
    pub image_text: String,
    pub folder_text: String,
    images: Vec<ImageEntry>,
    images_for: Option<String>,
    password: String,
    show_pw: bool,
    parent_text: String,
    info: Option<InfoResult>,
    info_task: Option<Task<InfoResult>>,
    image_place: Option<Place>,
    parent_place: Option<Place>,
    pub choice: Choice,
    target_file_text: String,
    target_file_len: Option<u64>,
    pub confirm_open: bool,
    typed: String,
    options_open: bool,
    /// The image the info belongs to, so that a changed path asks again.
    info_path: Option<PathBuf>,
}

impl RestorePage {
    /// Take in the answer to an earlier request for the image's details.
    pub fn pump(&mut self, _backend: &Arc<dyn Backend>) {
        let Some(task) = self.info_task.as_ref() else {
            return;
        };
        if let Some(answer) = task.poll() {
            self.info_task = None;
            self.info = Some(answer.unwrap_or_else(|e| Err(InfoError::Failed(e))));
        }
    }

    /// Ask for the image's details on a thread. `password` is given only when
    /// the user typed one for an encrypted image.
    pub fn request_info(&mut self, backend: &Arc<dyn Backend>, password: Option<String>) {
        let path = PathBuf::from(self.image_text.trim());
        if path.as_os_str().is_empty() {
            return;
        }
        self.image_place = Some(backend.place_of(&path));
        let parent =
            (!self.parent_text.trim().is_empty()).then(|| PathBuf::from(self.parent_text.trim()));
        self.parent_place = parent.as_ref().map(|p| backend.place_of(p));
        self.info_path = Some(path.clone());
        self.info = None;
        let b = backend.clone();
        self.info_task = Some(Task::spawn(move || {
            b.image_info(&path, password.as_deref(), parent.as_deref())
        }));
    }

    /// Selecting an image in the list or by path: look at it, and find the
    /// parent next to it when it is differential.
    pub fn select_image(&mut self, backend: &Arc<dyn Backend>, path: &Path) {
        self.image_text = path.to_string_lossy().into_owned();
        self.parent_text.clear();
        self.password.clear();
        self.choice = Choice {
            target: None,
            ..Choice::default()
        };
        if let Some(p) = backend.find_parent(path) {
            self.parent_text = p.to_string_lossy().into_owned();
        }
        self.request_info(backend, None);
    }

    fn facts(&self) -> Option<Facts> {
        match self.info.as_ref()? {
            Ok(i) => Some(Facts {
                source_label: i.source_label.clone(),
                source_size: i.source_size,
                encrypted: i.encrypted,
                differential: i.differential,
                layout: i.layout.clone(),
            }),
            Err(_) => None,
        }
    }

    pub fn ui(&mut self, ui: &mut Ui, env: &Env) -> Option<Intent> {
        let p = env.p;
        let backend = env.backend.clone();
        let mut intent = None;
        widgets::page_title(
            ui,
            &p,
            tr(
                "Was soll wiederhergestellt werden?",
                "What should be restored?",
            ),
            tr(
                "Abbild wählen, dann das Ziel. Vor dem Schreiben bestätigen Sie noch einmal, was gelöscht wird.",
                "Choose an image, then the target. Before anything is written you confirm what will be erased.",
            ),
            |_| {},
        );

        self.image_section(ui, env, &backend);

        let facts = self.facts();
        if let Some(Err(e)) = &self.info {
            let msg = match e {
                InfoError::PasswordRequired => tr(
                    "Das Abbild ist verschlüsselt. Geben Sie das Passwort ein.",
                    "The image is encrypted. Enter its password.",
                )
                .to_string(),
                InfoError::WrongPassword => {
                    tr("Das Passwort passt nicht.", "The password does not match.").to_string()
                }
                InfoError::Failed(m) => format!(
                    "{} {m}",
                    tr(
                        "Das Abbild konnte nicht gelesen werden:",
                        "The image could not be read:"
                    )
                ),
            };
            widgets::notice_text(ui, &p, Tone::Error, &msg);
            ui.add_space(6.0);
        }
        if self.info_task.is_some() {
            widgets::subtle(
                ui,
                &p,
                tr("Das Abbild wird gelesen …", "Reading the image …"),
            );
        }

        if let Some(facts) = &facts {
            self.facts_section(ui, env, facts, &backend);
            if !facts.scopes().contains(&self.choice.scope) {
                self.choice.scope = RestoreScope::Image;
            }
            self.scope_section(ui, env, facts);
            intent = self.target_section(ui, env, facts, &backend);
            self.options_section(ui, env);
            let world_place = self.image_place.clone().unwrap_or_default();
            let parent_place = self.parent_place.clone();
            let image_paths: Vec<PathBuf> = [
                Some(PathBuf::from(self.image_text.trim())),
                self.parent_place
                    .as_ref()
                    .map(|_| PathBuf::from(self.parent_text.trim())),
            ]
            .into_iter()
            .flatten()
            .collect();
            let world = World {
                disks: env.disks,
                image_place: &world_place,
                parent_place: parent_place.as_ref(),
                image_paths: &image_paths,
                file_len: self.target_file_len,
            };
            let probs = restore::problems(facts, &self.choice, &world);
            self.problems(ui, env, &probs);
        }
        intent
    }

    /// The disks were read again. `HD2` may stand for another device by now,
    /// so a disk has to be picked anew before anything is written to it.
    pub fn disks_changed(&mut self) {
        if !matches!(self.choice.target, Some(Target::File(_))) {
            self.choice.target = None;
        }
        self.confirm_open = false;
        self.typed.clear();
    }

    /// The fixed bottom line of the page: the start button, or why it is not
    /// possible yet. The confirmation opens from here.
    pub fn footer(&mut self, ui: &mut Ui, env: &Env) -> Option<Intent> {
        let p = env.p;
        let backend = env.backend.clone();
        let mut intent = None;
        let Some(facts) = self.facts() else {
            widgets::subtle(
                ui,
                &p,
                tr("Wählen Sie zuerst ein Abbild.", "Choose an image first."),
            );
            return None;
        };
        let world_place = self.image_place.clone().unwrap_or_default();
        let parent_place = self.parent_place.clone();
        let image_paths: Vec<PathBuf> = [
            Some(PathBuf::from(self.image_text.trim())),
            self.parent_place
                .as_ref()
                .map(|_| PathBuf::from(self.parent_text.trim())),
        ]
        .into_iter()
        .flatten()
        .collect();
        let world = World {
            disks: env.disks,
            image_place: &world_place,
            parent_place: parent_place.as_ref(),
            image_paths: &image_paths,
            file_len: self.target_file_len,
        };
        let probs = restore::problems(&facts, &self.choice, &world);
        {
            let blocked = restore::blocked(&probs) || self.choice.target.is_none();
            let disk_needs_admin = matches!(
                self.choice.target,
                Some(Target::Disk(_)) | Some(Target::Partition { .. })
            );
            let reason = if env.busy {
                Some(tr("Ein Vorgang läuft bereits.", "A job is already running.").to_string())
            } else if disk_needs_admin && !env.can_read {
                Some(
                    tr(
                        "Ohne Administratorrechte nicht möglich.",
                        "Not possible without administrator rights.",
                    )
                    .to_string(),
                )
            } else if self.choice.target.is_none() {
                Some(tr("Wählen Sie ein Ziel.", "Choose a target.").to_string())
            } else if blocked {
                probs.iter().find_map(|p| match p {
                    Problem::Blocked(b) => Some(block_text(b)),
                    Problem::Warn(_) => None,
                })
            } else {
                None
            };
            let image = file_name(Path::new(self.image_text.trim()));
            let summary = match &self.choice.target {
                Some(t) => format!("{image} → {}", target_text(t, env.disks)),
                None => image,
            };
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if widgets::primary(
                        ui,
                        &p,
                        tr("Wiederherstellen …", "Restore …"),
                        reason.is_none(),
                    ) {
                        self.confirm_open = true;
                        self.typed.clear();
                    }
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 1.0;
                        ui.add(egui::Label::new(theme::bold(summary, 13.5)).truncate());
                        let below = reason.as_deref().unwrap_or(tr(
                            "Vor dem Schreiben wird noch einmal gefragt.",
                            "You are asked again before anything is written.",
                        ));
                        widgets::subtle_line(ui, &p, below);
                    });
                });
            });
            if self.confirm_open {
                intent = self.confirm(ui.ctx(), env, &facts, &backend);
            }
        }
        intent
    }

    fn image_section(&mut self, ui: &mut Ui, env: &Env, backend: &Arc<dyn Backend>) {
        let p = env.p;
        widgets::card(ui, &p, |ui| {
            if widgets::path_row(
                ui,
                &p,
                tr("Abbild", "Image"),
                &mut self.image_text,
                tr("Pfad zu einem .dsna-Abbild", "path to a .dsna image"),
                tr("Datei wählen …", "Choose file …"),
            ) {
                if let Some(f) = backend.pick_image(false, "") {
                    self.select_image(backend, &f);
                }
            }
            // A path that was typed has to be opened; a chosen one is already.
            let typed = PathBuf::from(self.image_text.trim());
            if !typed.as_os_str().is_empty() && self.info_path.as_ref() != Some(&typed) {
                widgets::form_row(ui, &p, "", |ui| {
                    if widgets::secondary(ui, tr("Dieses Abbild öffnen", "Open this image")) {
                        self.select_image(backend, &typed);
                    }
                });
            }
            if widgets::path_row(
                ui,
                &p,
                tr("oder aus Ordner", "or from folder"),
                &mut self.folder_text,
                tr(
                    "Ordner mit Abbildern: zeigt sie als Liste",
                    "folder with images: shows them as a list",
                ),
                tr("Ordner wählen …", "Choose folder …"),
            ) {
                let start = (!self.folder_text.trim().is_empty())
                    .then(|| PathBuf::from(self.folder_text.trim()));
                if let Some(d) = backend.pick_folder(start.as_deref()) {
                    self.folder_text = d.to_string_lossy().into_owned();
                }
            }
            if self.images_for.as_deref() != Some(self.folder_text.trim())
                && !self.folder_text.trim().is_empty()
            {
                self.images = backend.images_in(Path::new(self.folder_text.trim()));
                self.images_for = Some(self.folder_text.trim().to_string());
            }
            if !self.images.is_empty() {
                ui.add_space(4.0);
                let mut chosen = None;
                egui::ScrollArea::vertical()
                    .id_salt("images")
                    .max_height(190.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        for e in &self.images {
                            let mut flags = Vec::new();
                            if e.encrypted {
                                flags.push(tr("verschlüsselt", "encrypted"));
                            }
                            if e.differential {
                                flags.push(tr("differenziell", "differential"));
                            } else {
                                flags.push(tr("vollständig", "full"));
                            }
                            let line = format!(
                                "{} · {} · {}",
                                fmt::time(e.created_unix),
                                e.source_label,
                                fmt::bytes(e.source_size),
                            );
                            let selected = e.path.to_string_lossy() == self.image_text.trim();
                            if widgets::list_row(
                                ui,
                                &p,
                                selected,
                                &file_name(&e.path),
                                &line,
                                &flags,
                            ) {
                                chosen = Some(e.path.clone());
                            }
                        }
                    });
                if let Some(path) = chosen {
                    self.select_image(backend, &path);
                }
            }
        });
    }

    fn facts_section(&mut self, ui: &mut Ui, env: &Env, facts: &Facts, backend: &Arc<dyn Backend>) {
        let p = env.p;
        let info = match &self.info {
            Some(Ok(i)) => i.clone(),
            _ => return,
        };
        widgets::section(ui, tr("Inhalt des Abbilds", "What the image holds"), |_| {});
        let mut known = vec![
            facts.source_label.clone(),
            fmt::bytes(facts.source_size),
            format!(
                "{} {}",
                tr("erstellt", "created"),
                fmt::time(info.created_unix)
            ),
        ];
        if let Some(c) = &info.computer {
            known.push(format!("{} {c}", tr("Rechner", "computer")));
            known.push(format!(
                "{} {}",
                fmt::bytes(info.stored_bytes),
                tr("gespeichert", "stored")
            ));
        }
        widgets::subtle(ui, &p, &known.join(" · "));
        if facts.differential || facts.encrypted {
            widgets::card(ui, &p, |ui| {
                if facts.differential {
                    if widgets::path_row(
                        ui,
                        &p,
                        tr("Vorgänger", "Parent"),
                        &mut self.parent_text,
                        tr("das vollständige Abbild", "the full image"),
                        tr("Datei wählen …", "Choose file …"),
                    ) {
                        if let Some(f) = backend.pick_image(false, "") {
                            self.parent_text = f.to_string_lossy().into_owned();
                            self.request_info(backend, self.password_opt());
                        }
                    }
                    widgets::form_row(ui, &p, "", |ui| {
                        widgets::subtle(
                            ui,
                            &p,
                            tr(
                                "Dieses Abbild enthält nur Änderungen. Das vollständige, auf das es sich bezieht, wird ebenfalls gebraucht.",
                                "This image holds changes only. The full one it refers to is needed as well.",
                            ),
                        );
                    });
                }
                if facts.encrypted {
                    self.unlock_row(ui, env, backend);
                }
            });
        }
        if let Some(layout) = &facts.layout {
            let cells = image_cells(layout);
            let card = Card::plain(
                format!("{} {}", tr("Festplatte", "Disk"), facts.source_label),
                format!(
                    "{} · {} · {} B {}",
                    style_name(&layout.style),
                    fmt::bytes(layout.size),
                    layout.sector_size,
                    tr("Sektoren", "sectors")
                ),
            );
            let _ = disk_graph::row(ui, &p, &card, &cells);
            if cells.iter().any(|c| c.state == State::Absent) {
                widgets::subtle(
                    ui,
                    &p,
                    tr(
                        "Ausgegraute Partitionen wurden nicht gesichert; nur ihr Platz in der Tabelle ist bekannt.",
                        "Greyed partitions were not backed up; only their place in the table is known.",
                    ),
                );
            }
        } else {
            widgets::subtle(
                ui,
                &p,
                tr(
                    "Ein Abbild eines einzelnen Volumes: keine Festplattenstruktur darin. Es wird als Ganzes auf eine Partition oder in eine Datei geschrieben.",
                    "An image of a single volume: it holds no disk structure. It is written as a whole to a partition or into a file.",
                ),
            );
        }
    }

    fn unlock_row(&mut self, ui: &mut Ui, env: &Env, backend: &Arc<dyn Backend>) {
        widgets::password_row(ui, &env.p, &mut self.password, &mut self.show_pw, "");
        widgets::form_row(ui, &env.p, "", |ui| {
            if widgets::secondary(ui, tr("Entsperren", "Unlock")) {
                self.request_info(backend, self.password_opt());
            }
        });
    }

    fn password_opt(&self) -> Option<String> {
        (!self.password.is_empty()).then(|| self.password.clone())
    }

    fn scope_section(&mut self, ui: &mut Ui, env: &Env, facts: &Facts) {
        let p = env.p;
        // A volume image is always written as a whole: nothing to choose.
        let Some(layout) = &facts.layout else {
            return;
        };
        widgets::section(ui, tr("Was davon", "What of it"), |_| {});
        widgets::card(ui, &p, |ui| {
            let whole = self.choice.scope == RestoreScope::Image;
            if widgets::radio(
                ui,
                &p,
                whole,
                tr(
                    "Ganze Festplatte, mit Partitionstabelle und allen Partitionen",
                    "Whole disk, with its partition table and all partitions",
                ),
            ) {
                self.choice.scope = RestoreScope::Image;
            }
            if whole {
                ui.indent("fit", |ui| self.fit_section(ui, env, layout));
            }
            ui.horizontal(|ui| {
                let mut selected = match self.choice.scope {
                    RestoreScope::Partition(n) => Some(n),
                    _ => None,
                };
                if widgets::radio(
                    ui,
                    &p,
                    selected.is_some(),
                    tr("Nur eine Partition", "Only one partition"),
                ) {
                    selected = layout
                        .partitions
                        .iter()
                        .find(|x| x.included)
                        .map(|x| x.number);
                }
                egui::ComboBox::from_id_salt("partition-pick")
                    .width(260.0)
                    .selected_text(match selected {
                        Some(n) => part_label(layout.partitions.iter().find(|x| x.number == n)),
                        None => tr("wählen", "pick").into(),
                    })
                    .show_ui(ui, |ui| {
                        for part in layout.partitions.iter().filter(|x| x.included) {
                            let on = selected == Some(part.number);
                            if ui.selectable_label(on, part_label(Some(part))).clicked() {
                                selected = Some(part.number);
                            }
                        }
                    });
                if let Some(n) = selected {
                    self.choice.scope = RestoreScope::Partition(n);
                }
            });
            if widgets::radio(
                ui,
                &p,
                self.choice.scope == RestoreScope::Table,
                tr(
                    "Nur die Partitionstabelle, ohne den Inhalt der Partitionen zu ändern",
                    "Only the partition table, without changing what is in the partitions",
                ),
            ) {
                self.choice.scope = RestoreScope::Table;
            }
        });
        // Fitting belongs to the whole disk, and its tick is only seen there.
        if self.choice.scope != RestoreScope::Image {
            self.choice.fit = false;
            self.choice.grow = None;
        }
    }

    fn target_section(
        &mut self,
        ui: &mut Ui,
        env: &Env,
        facts: &Facts,
        backend: &Arc<dyn Backend>,
    ) -> Option<Intent> {
        let p = env.p;
        let mut intent = None;
        widgets::section(ui, tr("Wohin", "Where to"), |ui| {
            if super::reload_button(ui, env) {
                intent = Some(Intent::Reload);
            }
        });
        {
            let hint = match self.choice.scope {
                RestoreScope::Partition(_) => tr(
                    "Wählen Sie eine Partition (Volume), oder eine Datei.",
                    "Pick a partition (volume), or a file.",
                ),
                RestoreScope::Table => tr(
                    "Wählen Sie eine Festplatte, oder eine Datei.",
                    "Pick a disk, or a file.",
                ),
                RestoreScope::Image if facts.layout.is_none() => tr(
                    "Wählen Sie eine Partition (Volume), oder eine Datei.",
                    "Pick a partition (volume), or a file.",
                ),
                RestoreScope::Image => tr(
                    "Wählen Sie eine Festplatte, oder eine Datei.",
                    "Pick a disk, or a file.",
                ),
            };
            widgets::subtle(ui, &p, hint);
            if !env.can_read
                && widgets::needs_admin(
                    ui,
                    &p,
                    tr(
                        "Zum Schreiben auf eine Festplatte braucht dsnap Administratorrechte.",
                        "Writing to a disk needs administrator rights.",
                    ),
                )
            {
                intent = Some(Intent::Relaunch);
            }
            if let Some(e) = env.elevate_error {
                widgets::notice_text(ui, &p, Tone::Error, e);
            }

            let world_place = self.image_place.clone().unwrap_or_default();
            let parent_place = self.parent_place.clone();
            let image_paths = vec![PathBuf::from(self.image_text.trim())];
            let mut hits: Vec<(usize, Hit, Option<u64>)> = Vec::new();
            for (i, disk) in env.disks.iter().enumerate() {
                let world = World {
                    disks: env.disks,
                    image_place: &world_place,
                    parent_place: parent_place.as_ref(),
                    image_paths: &image_paths,
                    file_len: self.target_file_len,
                };
                let (card, cells, starts) = self.disk_candidates(facts, disk, &world);
                if let Some(hit) = disk_graph::row(ui, &p, &card, &cells) {
                    let start = match hit {
                        Hit::Cell(c) => starts[c],
                        Hit::Card => None,
                    };
                    hits.push((i, hit, start));
                }
            }
            for (i, hit, start) in hits {
                let disk = &env.disks[i];
                match (hit, start) {
                    (Hit::Card, _) => self.choice.target = Some(Target::Disk(disk.id.clone())),
                    (Hit::Cell(_), Some(s)) => {
                        self.choice.target = Some(Target::Partition {
                            disk: disk.id.clone(),
                            start: s,
                        })
                    }
                    _ => {}
                }
            }

            widgets::card(ui, &p, |ui| {
                if widgets::path_row(
                    ui,
                    &p,
                    tr("oder in Datei", "or to a file"),
                    &mut self.target_file_text,
                    tr("Pfad der neuen Datei", "path of the new file"),
                    tr("Datei wählen …", "Choose file …"),
                ) {
                    if let Some(f) = backend.pick_image(true, "wiederhergestellt.img") {
                        self.set_target_file(backend, &f);
                    }
                }
                let typed = PathBuf::from(self.target_file_text.trim());
                let chosen = matches!(&self.choice.target, Some(Target::File(f)) if *f == typed);
                if !typed.as_os_str().is_empty() && !chosen {
                    widgets::form_row(ui, &p, "", |ui| {
                        if widgets::secondary(
                            ui,
                            tr("In diese Datei schreiben", "Write to this file"),
                        ) {
                            self.set_target_file(backend, &typed);
                        }
                    });
                }
            });
            self.preview(ui, env, facts);
        }
        intent
    }

    fn set_target_file(&mut self, backend: &Arc<dyn Backend>, f: &Path) {
        self.target_file_text = f.to_string_lossy().into_owned();
        self.target_file_len = backend.file_len(f);
        self.choice.target = Some(Target::File(f.to_path_buf()));
    }

    /// The card and boxes of a disk as candidates for the target. What the
    /// scope cannot be written to is greyed out, with the reason on it.
    fn disk_candidates(
        &self,
        facts: &Facts,
        disk: &Disk,
        world: &World,
    ) -> (Card, Vec<Cell>, Vec<Option<u64>>) {
        let chosen = self.choice.target.as_ref();
        let block_for = |t: Target| candidate_block(facts, &self.choice, world, t);
        let disk_chosen = matches!(chosen, Some(Target::Disk(id)) if *id == disk.id);
        // When a partition is wanted, a whole disk is no wrong choice but none.
        let block = block_for(Target::Disk(disk.id.clone()));
        let wants_volume = matches!(block, Some(Block::NeedsVolume));
        let reason = block.filter(|_| !wants_volume).map(|b| block_text(&b));
        let mut line = disk_line(disk);
        if let Some(s) = &disk.serial {
            line = format!("{line} · S/N {s}");
        }
        let card = Card {
            title: disk_name(disk),
            badges: if disk.is_system {
                vec![tr("System", "System").into()]
            } else {
                Vec::new()
            },
            state: if disk_chosen {
                State::On
            } else if wants_volume {
                State::Plain
            } else if reason.is_some() {
                State::Disabled
            } else {
                State::Off
            },
            action: if disk_chosen {
                tr("Ziel", "Target")
            } else {
                tr("Als Ziel nehmen", "Use as target")
            },
            single: true,
            hover: vec![line.clone()],
            line,
            partly: false,
            reason,
        };
        if disk.partitions.is_empty() {
            let mut cell = no_table_cell(disk);
            if card.state == State::Disabled {
                cell.state = State::Disabled;
            }
            return (card, vec![cell], vec![None]);
        }
        let mut cells = Vec::new();
        let mut starts = Vec::new();
        for slot in slots(disk, disk_graph::GAP_MIN) {
            match slot {
                Slot::Part(i) => {
                    let part = &disk.partitions[i];
                    let block = block_for(Target::Partition {
                        disk: disk.id.clone(),
                        start: part.start,
                    });
                    let picked = matches!(chosen, Some(Target::Partition { disk: d, start }) if *d == disk.id && *start == part.start);
                    let wants_disk = matches!(block, Some(Block::NeedsDisk));
                    let reason = block.filter(|_| !wants_disk).map(|b| block_text(&b));
                    let mut cell = part_cell(part, picked);
                    cell.state = if picked {
                        State::On
                    } else if reason.is_some() || card.state == State::Disabled {
                        State::Disabled
                    } else if wants_disk {
                        State::Plain
                    } else {
                        State::Off
                    };
                    if let Some(r) = &reason {
                        cell.lines.insert(0, r.clone());
                    }
                    cell.reason = reason;
                    cells.push(cell);
                    starts.push(Some(part.start));
                }
                Slot::Gap { len, .. } => {
                    cells.push(Cell::gap(len));
                    starts.push(None);
                }
            }
        }
        (card, cells, starts)
    }

    /// Offered before a target is picked: without it a smaller disk cannot be.
    fn fit_section(&mut self, ui: &mut Ui, env: &Env, layout: &DiskLayout) {
        let p = env.p;
        widgets::checkbox(
            ui,
            &p,
            &mut self.choice.fit,
            tr(
                "An die Größe des Ziels anpassen (auch für kleinere Festplatten)",
                "Fit to the size of the target (for smaller disks too)",
            ),
        );
        if !self.choice.fit {
            self.choice.grow = None;
            return;
        }
        ui.horizontal(|ui| {
            ui.label(tr("Übrigen Platz bekommt:", "Room left over goes to:"));
            let label = match self.choice.grow {
                Some(n) => part_label(layout.partitions.iter().find(|x| x.number == n)),
                None => tr("keine Partition", "no partition").into(),
            };
            egui::ComboBox::from_id_salt("grow")
                .width(260.0)
                .selected_text(label)
                .show_ui(ui, |ui| {
                    ui.selectable_value(
                        &mut self.choice.grow,
                        None,
                        tr("keine Partition", "no partition"),
                    );
                    for part in layout.partitions.iter().filter(|x| x.included) {
                        ui.selectable_value(
                            &mut self.choice.grow,
                            Some(part.number),
                            part_label(Some(part)),
                        );
                    }
                });
        });
        widgets::subtle(
            ui,
            &p,
            &format!(
                "{} {}",
                tr(
                    "Der Mindestbedarf ist eine Schätzung, etwa:",
                    "The minimum needed is an estimate, about:"
                ),
                fmt::bytes(restore::fit_minimum(layout))
            ),
        );
    }

    /// Before and after, for a whole disk: what is there now, and what the
    /// image puts there.
    fn preview(&self, ui: &mut Ui, env: &Env, facts: &Facts) {
        let p = env.p;
        let (Some(Target::Disk(id)), Some(layout)) = (&self.choice.target, &facts.layout) else {
            return;
        };
        if !matches!(self.choice.scope, RestoreScope::Image | RestoreScope::Table) {
            return;
        }
        let Some(disk) = env.disks.iter().find(|d| &d.id == id) else {
            return;
        };
        widgets::section(ui, tr("Vorher und nachher", "Before and after"), |_| {});
        let before_cells: Vec<Cell> = if disk.partitions.is_empty() {
            vec![no_table_cell(disk)]
        } else {
            slots(disk, disk_graph::GAP_MIN)
                .into_iter()
                .map(|s| match s {
                    Slot::Part(i) => Cell {
                        state: State::Plain,
                        ..part_cell(&disk.partitions[i], false)
                    },
                    Slot::Gap { len, .. } => Cell::gap(len),
                })
                .collect()
        };
        let before = Card::plain(
            format!("{}: {}", tr("Vorher", "Before"), disk_name(disk)),
            tr("wird überschrieben", "is overwritten").into(),
        );
        disk_graph::row(ui, &p, &before, &before_cells);
        let after = Card::plain(
            tr("Nachher, etwa", "After, about").into(),
            tr(
                "laut Abbild; ausgegraute Partitionen bleiben, wie sie sind",
                "as in the image; greyed partitions stay as they are",
            )
            .into(),
        );
        disk_graph::row(ui, &p, &after, &image_cells(layout));
    }

    fn options_section(&mut self, ui: &mut Ui, env: &Env) {
        let p = env.p;
        ui.add_space(4.0);
        widgets::card(ui, &p, |ui| {
            let mut set = Vec::new();
            if self.choice.check_image {
                set.push(tr("Abbild wird vorher geprüft", "image is checked first"));
            }
            if self.choice.check_target {
                set.push(tr("Ziel wird verglichen", "target is compared"));
            }
            let title = tr("Optionen", "Options");
            widgets::fold(ui, &p, &mut self.options_open, title, &set.join(" · "));
            if !self.options_open {
                return;
            }
            ui.add_space(6.0);
            widgets::checkbox(
                ui,
                &p,
                &mut self.choice.check_image,
                tr(
                    "Abbild vor dem Schreiben vollständig prüfen (dauert länger; ist es beschädigt, bleibt das Ziel unangetastet)",
                    "Check the whole image before writing (takes longer; if it is damaged, the target stays untouched)",
                ),
            );
            widgets::checkbox(
                ui,
                &p,
                &mut self.choice.check_target,
                tr(
                    "Ziel nach dem Schreiben mit dem Abbild vergleichen (dauert doppelt so lange)",
                    "Compare the target with the image after writing (takes twice as long)",
                ),
            );
            widgets::subtle(
                ui,
                &p,
                tr(
                    "Jeder Block wird beim Schreiben gegen seine Prüfsumme geprüft.",
                    "Every block is checked against its checksum as it is written.",
                ),
            );
        });
    }

    fn problems(&self, ui: &mut Ui, env: &Env, probs: &[Problem]) {
        let p = env.p;
        for pr in probs {
            match pr {
                Problem::Blocked(Block::NoTarget) => {}
                Problem::Blocked(b) => widgets::notice_text(ui, &p, Tone::Error, &block_text(b)),
                Problem::Warn(w) => widgets::notice_text(ui, &p, Tone::Warn, &warning_text(w)),
            }
            ui.add_space(4.0);
        }
    }

    /// The confirmation: what is erased, from which image, and the word to type.
    fn confirm(
        &mut self,
        ctx: &egui::Context,
        env: &Env,
        facts: &Facts,
        backend: &Arc<dyn Backend>,
    ) -> Option<Intent> {
        let p = env.p;
        let mut result = None;
        let mut close = false;
        super::dim(ctx, &p);
        let world_place = self.image_place.clone().unwrap_or_default();
        let parent_place = self.parent_place.clone();
        let image_paths = vec![PathBuf::from(self.image_text.trim())];
        let world = World {
            disks: env.disks,
            image_place: &world_place,
            parent_place: parent_place.as_ref(),
            image_paths: &image_paths,
            file_len: self.target_file_len,
        };
        let word = restore::confirm_word(&self.choice, &world);
        let target_text = describe_erasure(&self.choice, env.disks, self.target_file_len);
        egui::Window::new("restore-confirm")
            .title_bar(false)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .fixed_size([520.0, 0.0])
            .frame(
                egui::Frame::none()
                    .fill(p.card)
                    .rounding(egui::Rounding::same(10.0))
                    .stroke(egui::Stroke::new(1.0_f32, p.border))
                    .inner_margin(egui::Margin::same(18.0)),
            )
            .show(ctx, |ui| {
                ui.label(theme::bold(tr("Wiederherstellen bestätigen", "Confirm the restore"), 16.0));
                ui.add_space(6.0);
                ui.add(egui::Label::new(target_text).wrap());
                ui.add_space(4.0);
                ui.add(
                    egui::Label::new(format!(
                        "{} {} ({}), {} {}.",
                        tr("Quelle:", "Source:"),
                        self.image_text.trim(),
                        facts.source_label,
                        tr("Umfang:", "Scope:"),
                        scope_text(&self.choice.scope)
                    ))
                    .wrap(),
                );
                if facts.layout.is_some() && matches!(self.choice.target, Some(Target::Disk(_))) {
                    ui.add_space(4.0);
                    widgets::notice_text(
                        ui,
                        &p,
                        Tone::Warn,
                        tr(
                            "Ist die Originalfestplatte noch angeschlossen, kann Windows eine der beiden offline schalten, weil beide dieselbe Signatur haben. Trennen Sie die Originalfestplatte vorher.",
                            "If the original disk is still connected, Windows may take one of the two offline, because they carry the same signature. Disconnect the original disk first.",
                        ),
                    );
                }
                ui.add_space(8.0);
                if let Some(w) = &word {
                    ui.horizontal(|ui| {
                        ui.label(format!("{} ", tr("Geben Sie zur Bestätigung", "To confirm, type")));
                        ui.label(theme::bold(w.clone(), 13.0));
                        ui.label(tr("ein:", "here:"));
                        ui.add(widgets::field(&mut self.typed).desired_width(160.0));
                    });
                }
                let confirmed = word.as_deref().map_or(true, |w| restore::confirmed_by(&self.typed, w));
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if widgets::primary(ui, &p, tr("Wiederherstellen", "Restore"), confirmed) {
                            let opts = restore::options(&self.choice, &world, true);
                            let target = restore::target_id(&self.choice, &world).unwrap_or_default();
                            let label = format!("{} → {}", self.image_text.trim(), target);
                            let image = PathBuf::from(self.image_text.trim());
                            result = Some(Intent::start(JobSpec::Restore(RestoreStep {
                                label,
                                image,
                                parent: (!self.parent_text.trim().is_empty()).then(|| PathBuf::from(self.parent_text.trim())),
                                password: self.password_opt(),
                                target,
                                opts,
                                bytes_total: facts.source_size,
                            })));
                            close = true;
                        }
                        if ui.button(tr("Abbrechen", "Cancel")).clicked() {
                            close = true;
                        }
                    });
                });
            });
        let _ = backend;
        if close {
            self.confirm_open = false;
            self.typed.clear();
        }
        result
    }
}

/// The boxes of an image's disk: every partition of the table, the space
/// between them, and whether the image holds each partition.
pub fn image_cells(layout: &DiskLayout) -> Vec<Cell> {
    let mut parts = layout.partitions.clone();
    parts.sort_by_key(|p| p.start);
    let mut out = Vec::new();
    let mut at = 0u64;
    for p in &parts {
        if p.start > at && p.start - at >= disk_graph::GAP_MIN {
            out.push(Cell::gap(p.start - at));
        }
        let title = if p.name.is_empty() {
            p.type_name.clone()
        } else {
            p.name.clone()
        };
        let size = fmt::bytes(p.len);
        let (lines, state) = if p.included {
            let fs = if p.filesystem.is_empty() {
                &p.type_name
            } else {
                &p.filesystem
            };
            (vec![format!("{fs} · {size}"), size], State::Plain)
        } else {
            let gone = tr("nicht im Abbild", "not in the image");
            (vec![format!("{gone} · {size}"), gone.into()], State::Absent)
        };
        let used = if p.included && p.len > 0 {
            Some((p.captured as f32 / p.len as f32).clamp(0.0, 1.0))
        } else {
            None
        };
        out.push(Cell {
            title: format!("{} {}", p.number, short_type(&title)),
            lines,
            used,
            locked: false,
            size: p.len,
            sort: Sort::of(&p.type_name),
            state,
            gap: false,
            reason: None,
            hover: vec![
                format!("{}: {title}", p.number),
                format!("{} {}", tr("Typ:", "Type:"), p.type_name),
                format!("{} {}", tr("Größe:", "Size:"), fmt::bytes(p.len)),
            ],
        });
        at = p.start + p.len;
    }
    out
}

/// The long names Windows gives its own partitions, short enough for a box.
fn short_type(name: &str) -> &str {
    let l = name.to_lowercase();
    if l.starts_with("efi") {
        "EFI"
    } else if l.starts_with("microsoft reserved") {
        "MSR"
    } else if l.starts_with("windows re") {
        "Recovery"
    } else {
        name
    }
}

fn file_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// A target in a few words, for the line beside the button.
fn target_text(t: &Target, disks: &[Disk]) -> String {
    let find = |id: &str| disks.iter().find(|d| d.id == id);
    match t {
        Target::Disk(id) => find(id).map_or(id.clone(), |d| {
            format!("{} ({})", disk_name(d), disk_title(d))
        }),
        Target::Partition { disk, start } => find(disk)
            .and_then(|d| d.partitions.iter().find(|p| p.start == *start))
            .map(part_title)
            .unwrap_or_default(),
        Target::File(f) => f.display().to_string(),
    }
}

fn part_label(p: Option<&dsnap_core::partitions::PartitionInfo>) -> String {
    match p {
        Some(p) => {
            let what = if p.name.is_empty() {
                p.type_name.clone()
            } else {
                p.name.clone()
            };
            format!("{}: {what} ({})", p.number, fmt::bytes(p.len))
        }
        None => "-".into(),
    }
}

fn part_title(p: &DiskPartition) -> String {
    match &p.volume {
        Some(v) => volume_title(v),
        None => p.type_name.clone(),
    }
}

fn scope_text(s: &RestoreScope) -> String {
    match s {
        RestoreScope::Image => tr("das ganze Abbild", "the whole image").into(),
        RestoreScope::Partition(n) => format!("{} {n}", tr("nur Partition", "only partition")),
        RestoreScope::Table => tr("nur die Partitionstabelle", "only the partition table").into(),
    }
}

/// What the confirmation says will be erased, by name.
fn describe_erasure(choice: &Choice, disks: &[Disk], file_len: Option<u64>) -> String {
    match choice.target.as_ref() {
        Some(Target::Disk(id)) => {
            let Some(d) = disks.iter().find(|d| &d.id == id) else {
                return id.clone();
            };
            let volumes = restore::erased_volumes(d);
            let list = if volumes.is_empty() {
                tr("keine Partitionen", "no partitions").to_string()
            } else {
                volumes.join(", ")
            };
            format!(
                "{} {id} ({}, {} {}, {} {}) {} {list}. {}",
                tr("Auf der Festplatte", "On the disk"),
                d.model.clone().unwrap_or_default(),
                tr("Seriennummer", "serial"),
                d.serial.clone().unwrap_or_else(|| "-".into()),
                tr("Größe", "size"),
                fmt::bytes(d.size),
                tr(
                    "werden alle Daten gelöscht. Dort liegen heute:",
                    "all data will be erased. Today it holds:"
                ),
                tr("Alles davon wird ersetzt.", "All of it is replaced."),
            )
        }
        Some(Target::Partition { disk, start }) => {
            let part = disks
                .iter()
                .find(|d| &d.id == disk)
                .and_then(|d| d.partitions.iter().find(|p| p.start == *start));
            match part.and_then(|p| p.volume.as_ref()) {
                Some(v) => format!(
                    "{} {} ({}). {}",
                    tr("Auf dem Volume", "On the volume"),
                    v.id,
                    v.label
                        .clone()
                        .unwrap_or_else(|| tr("ohne Namen", "unnamed").into()),
                    tr(
                        "Alle Daten darauf werden überschrieben.",
                        "All data on it is overwritten."
                    ),
                ),
                None => tr("Kein Volume erkannt.", "No volume recognised.").into(),
            }
        }
        Some(Target::File(f)) => format!(
            "{} {}{}.",
            tr("Die Datei", "The file"),
            f.display(),
            if file_len.is_some() {
                tr(
                    " existiert und wird überschrieben",
                    " exists and will be overwritten",
                )
            } else {
                tr(" wird neu angelegt", " will be created")
            }
        ),
        None => tr("Kein Ziel gewählt.", "No target chosen.").into(),
    }
}

/// What keeps `target` from being a target.
fn candidate_block(facts: &Facts, base: &Choice, world: &World, target: Target) -> Option<Block> {
    let trial = Choice {
        target: Some(target),
        ..base.clone()
    };
    restore::problems(facts, &trial, world)
        .into_iter()
        .find_map(|p| match p {
            Problem::Blocked(b) if b != Block::NoTarget => Some(b),
            _ => None,
        })
}

fn block_text(b: &Block) -> String {
    match b {
        Block::NoTarget => String::new(),
        Block::ParentMissing => tr(
            "Das vollständige Abbild, auf das sich dieses bezieht, fehlt. Geben Sie es unter „Vorgänger“ an.",
            "The full image this one refers to is missing. Give it under “Parent”.",
        )
        .into(),
        Block::PasswordRequired => tr("Das Abbild ist verschlüsselt: erst das Passwort eingeben.", "The image is encrypted: enter the password first.").into(),
        Block::NoTableInImage => tr("Dieses Abbild hat keine Partitionstabelle.", "This image has no partition table.").into(),
        Block::NotInImage(n) => format!("{} {n} {}", tr("Partition", "Partition"), tr("steckt nicht im Abbild.", "is not in the image.")),
        Block::NeedsDisk => tr("Dafür braucht es eine ganze Festplatte oder eine Datei.", "This needs a whole disk or a file.").into(),
        Block::NeedsVolume => tr("Dafür braucht es eine Partition (Volume), nicht eine ganze Festplatte.", "This needs a partition (volume), not a whole disk.").into(),
        Block::FitNeedsWhole => tr("„An die Größe anpassen“ gilt nur für die ganze Festplatte.", "“Fit to size” applies to the whole disk only.").into(),
        Block::GrowNeedsFit => tr("Vergrößern braucht „An die Größe anpassen“.", "Growing needs “Fit to size”.").into(),
        Block::TargetGone => tr("Diese Festplatte ist nicht mehr da. Liste neu laden.", "This disk is gone. Reload the list.").into(),
        Block::SystemVolume => tr("Das ist das laufende Windows-System. Es lässt sich nicht überschreiben.", "This is the running Windows system. It cannot be overwritten.").into(),
        Block::SystemDisk => tr("Auf dieser Festplatte läuft das System. Sie lässt sich nicht überschreiben.", "The system runs on this disk. It cannot be overwritten.").into(),
        Block::NoVolumeId => tr("Kein Volume erkannt: hier lässt sich nichts wiederherstellen.", "No volume recognised: nothing can be restored here.").into(),
        Block::BitLocker => tr("Die Partition ist mit BitLocker gesperrt.", "The partition is locked by BitLocker.").into(),
        Block::HoldsImage => tr("Hier liegt das Abbild selbst oder sein Vorgänger.", "The image itself or its parent lies here.").into(),
        Block::SameFile => tr("Das ist das Abbild selbst.", "That is the image itself.").into(),
        Block::TooSmall { need, have } => format!(
            "{} {}, {} {}. {}",
            tr("Zu klein: das Abbild braucht", "Too small: the image needs"),
            fmt::about(*need),
            tr("das Ziel hat", "the target has"),
            fmt::bytes(*have),
            tr("Mit „An die Größe anpassen“ passen sich die Partitionen an.", "With “Fit to size” the partitions adapt."),
        ),
        Block::FitTooSmall { need, have } => format!(
            "{} {} {}, {} {}.",
            tr("Auch angepasst zu klein:", "Too small even when fitted:"),
            tr("etwa", "about"),
            fmt::bytes(*need),
            tr("das Ziel hat", "the target has"),
            fmt::bytes(*have)
        ),
        Block::SectorSize { image, target } => format!(
            "{} {target} {} {image} {}.",
            tr("Sektorgröße passt nicht:", "Sector size does not match:"),
            tr("statt", "instead of"),
            tr("Byte", "bytes")
        ),
    }
}

fn warning_text(w: &Warning) -> String {
    match w {
        Warning::OmittedKept { numbers } => {
            let list: Vec<String> = numbers.iter().map(u32::to_string).collect();
            format!(
                "{} {}: {}",
                tr("Nicht im Abbild, sie bleiben auf dem Ziel, wie sie sind:", "Not in the image, they stay on the target as they are:"),
                tr("Partition", "partition"),
                list.join(", ")
            )
        }
        Warning::FileExists => tr("Die Datei existiert: sie wird überschrieben.", "The file exists: it will be overwritten.").into(),
        Warning::FitIsEstimate => tr(
            "Die Anpassung ist eine Schätzung. Passt es trotzdem nicht, bricht die Wiederherstellung vor dem Schreiben ab.",
            "Fitting is an estimate. If it still does not fit, the restore stops before writing.",
        )
        .into(),
        Warning::LargerTarget => tr(
            "Das Ziel ist größer als die Festplatte im Abbild. Der Platz dahinter bleibt frei.",
            "The target is larger than the disk in the image. The room behind is left free.",
        )
        .into(),
    }
}

/// The kind of partition table, for people: `GPT-Festplatte`, `MBR-Festplatte`.
fn style_name(style: &str) -> String {
    if style.starts_with("GPT") {
        tr("GPT-Festplatte", "GPT disk").into()
    } else if style.starts_with("MBR") {
        tr("MBR-Festplatte", "MBR disk").into()
    } else {
        style.to_string()
    }
}

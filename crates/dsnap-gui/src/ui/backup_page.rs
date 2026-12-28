//! The backup page: what to take, where to put it, how, and start.

use super::disk_graph::{self, Card, Cell, Hit, Sort, State};
use super::widgets::{self, Tone};
use super::{Env, Intent};
use crate::backend::Backend;
use crate::fmt;
use crate::i18n::tr;
use crate::job::{BackupStep, JobSpec};
use crate::model::backup::{
    apply_names, assign_names, backup_options, cannot_subset, check, plan, slots, Check, DiskJob,
    Note, Options, Selection, PAGEFILE_EXCLUDES,
};
use crate::model::boxes::Slot;
use dsnap_core::codec::Codec;
use dsnap_core::platform::disks::{Disk, DiskPartition, VolumeInfo};
use dsnap_core::platform::Place;
use eframe::egui::{self, Ui};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct BackupPage {
    pub selection: Selection,
    pub folder: String,
    /// The place of the folder, looked up when the folder changes.
    place: Option<(String, Place)>,
    /// File names for the jobs, made when the folder or the disks change, so
    /// that the file system is not asked about them on every frame.
    names: Option<Named>,
    /// What was typed as the name of each disk's image, by disk.
    pub own_names: BTreeMap<String, String>,
    pub codec: Option<Codec>,
    pub pw_on: bool,
    pub pw1: String,
    pub pw2: String,
    pub show_pw: bool,
    pub split_on: bool,
    pub split_mib: u64,
    pub exclude_text: String,
    pub differential: bool,
    parent_texts: BTreeMap<String, String>,
    pub verify_after: bool,
    pub skip_bad: bool,
    /// Whether the options start open (the window opens them only on demand).
    pub options_open: bool,
}

/// The file names of a plan, as long as nothing they depend on changes.
struct Named {
    made: Instant,
    key: String,
    /// The name proposed for each disk.
    proposed: Vec<(String, String)>,
    /// The name each image gets.
    used: Vec<(String, String)>,
    notes: Vec<Note>,
}

/// How long the answer that a name is taken holds.
const LOOK_AGAIN: Duration = Duration::from_secs(1);

impl Named {
    fn name_taken(&self) -> bool {
        self.notes
            .iter()
            .any(|n| matches!(n, Note::NameTaken { .. }))
    }
}

impl BackupPage {
    pub fn new() -> Self {
        BackupPage {
            codec: Some(Codec::Lz4),
            split_mib: 1450,
            verify_after: true,
            ..Default::default()
        }
    }

    fn codec(&self) -> Codec {
        self.codec.unwrap_or(Codec::Lz4)
    }

    /// The form as the model reads it.
    fn options(&self) -> Options {
        let parents = self
            .parent_texts
            .iter()
            .filter(|(_, t)| !t.trim().is_empty())
            .map(|(id, t)| (id.clone(), PathBuf::from(t.trim())))
            .collect();
        Options {
            codec: self.codec(),
            password: self.pw_on.then(|| (self.pw1.clone(), self.pw2.clone())),
            split_mib: self.split_on.then_some(self.split_mib),
            exclude: self
                .exclude_text
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_string)
                .collect(),
            differential: self.differential,
            parents,
            verify_after: self.verify_after,
            skip_bad: self.skip_bad,
        }
    }

    /// The place of the target folder, looked up again only when it changes.
    fn place(&mut self, backend: &Arc<dyn Backend>) -> Option<Place> {
        let folder = self.folder.trim().to_string();
        if folder.is_empty() {
            return None;
        }
        let stale = self.place.as_ref().map_or(true, |(f, _)| *f != folder);
        if stale {
            let p = backend.place_of(std::path::Path::new(&folder));
            self.place = Some((folder, p));
        }
        self.place.as_ref().map(|(_, p)| p.clone())
    }

    /// The jobs for the current selection, each with its file name.
    fn jobs(&mut self, env: &Env) -> Vec<DiskJob> {
        let mut jobs = plan(&self.selection, env.disks);
        // A running job is making files. Names kept from then would not know
        // of them, and the next start would write over an image just made.
        if env.busy {
            self.names = None;
            return jobs;
        }
        let key = format!(
            "{}|{}",
            self.folder.trim(),
            jobs.iter()
                .map(|j| {
                    let own = self.own_names.get(&j.disk_id).map_or("", |n| n.trim());
                    format!("{}={own}", j.disk_id)
                })
                .collect::<Vec<_>>()
                .join("|")
        );
        let stale = self.names.as_ref().map_or(true, |n| {
            // The file in the way may have been moved since.
            n.key != key || (n.name_taken() && n.made.elapsed() >= LOOK_AGAIN)
        });
        if stale {
            let stamp = env.backend.stamp();
            let folder = PathBuf::from(self.folder.trim());
            let backend = env.backend.clone();
            let exists = |n: &str| {
                let p = folder.join(n);
                backend.file_len(&p).is_some()
                    || backend.file_len(&folder.join(format!("{n}.001"))).is_some()
            };
            assign_names(&mut jobs, &stamp.date, &stamp.time, &exists);
            let by_disk = |jobs: &[DiskJob]| {
                jobs.iter()
                    .map(|j| (j.disk_id.clone(), j.file_name.clone()))
                    .collect()
            };
            let proposed = by_disk(&jobs);
            let notes = apply_names(&mut jobs, &self.own_names, &exists);
            self.names = Some(Named {
                made: Instant::now(),
                key,
                proposed,
                used: by_disk(&jobs),
                notes,
            });
        }
        if let Some(named) = &self.names {
            for j in &mut jobs {
                if let Some((_, n)) = named.used.iter().find(|(id, _)| *id == j.disk_id) {
                    j.file_name = n.clone();
                }
            }
        }
        jobs
    }

    /// Whether file names are being kept from one frame to the next.
    #[cfg(test)]
    pub fn keeps_names(&self) -> bool {
        self.names.is_some()
    }

    pub fn ui(&mut self, ui: &mut Ui, env: &Env) -> Option<Intent> {
        let p = env.p;
        let mut intent = None;
        widgets::page_title(
            ui,
            &p,
            tr("Was soll gesichert werden?", "What should be backed up?"),
            tr(
                "Klicken Sie einzelne Partitionen an, oder rechts die ganze Festplatte.",
                "Click single partitions, or the whole disk on the right.",
            ),
            |ui| {
                if super::reload_button(ui, env) {
                    intent = Some(Intent::Reload);
                }
            },
        );

        if let Some(e) = env.disk_error {
            widgets::notice_text(
                ui,
                &p,
                Tone::Error,
                &format!(
                    "{} {e}",
                    tr(
                        "Festplatten konnten nicht gelesen werden:",
                        "The disks could not be read:"
                    )
                ),
            );
        }
        if !env.can_read
            && widgets::needs_admin(
                ui,
                &p,
                tr(
                    "Zum Sichern braucht dsnap Administratorrechte.",
                    "Backing up needs administrator rights.",
                ),
            )
        {
            intent = Some(Intent::Relaunch);
        }
        if let Some(e) = env.elevate_error {
            widgets::notice_text(ui, &p, Tone::Error, e);
        }

        let mut hits: Vec<(usize, Hit, Option<u64>)> = Vec::new();
        if env.disks.is_empty() {
            widgets::subtle(ui, &p, tr("Keine Festplatten gefunden.", "No disks found."));
        }
        let jobs = self.jobs(env);
        for (i, disk) in env.disks.iter().enumerate() {
            let (card, cells, starts) = self.disk_view(disk);
            if let Some(hit) = disk_graph::row(ui, &p, &card, &cells) {
                hits.push((
                    i,
                    hit,
                    match hit {
                        Hit::Cell(c) => starts[c],
                        Hit::Card => None,
                    },
                ));
            }
            // What there is to say about a disk stands below that disk.
            if let Some(job) = jobs.iter().find(|j| j.disk_id == disk.id) {
                self.companion_offer(ui, env, disk, job);
            }
        }
        for (i, hit, start) in hits {
            let disk = &env.disks[i];
            match (hit, start) {
                (Hit::Cell(_), Some(s)) if !cannot_subset(disk) => {
                    self.selection.toggle_part(disk, s)
                }
                _ => self.selection.toggle_disk(disk),
            }
        }
        self.selection.retain_known(env.disks);

        ui.add_space(4.0);
        self.options_ui(ui, env);
        intent
    }

    /// The fixed bottom line of the page, outside the scrolling part: what is
    /// picked, where it goes, and the start button or why it is not possible.
    /// The target is here too, so that a long list of disks does not hide it.
    pub fn footer(&mut self, ui: &mut Ui, env: &Env) -> Option<Intent> {
        let p = env.p;
        let jobs = self.jobs(env);
        self.target(ui, env, &jobs);
        let opts = self.options();
        let place = self.place(env.backend);
        let fs = place.as_ref().and_then(|p| p.filesystem.clone());
        let mut checked = check(
            &jobs,
            env.disks,
            &opts,
            Some(self.folder.trim()).filter(|f| !f.is_empty()),
            place.as_ref(),
        );
        if let Some(named) = &self.names {
            checked.notes.extend(named.notes.iter().cloned());
            if named.name_taken() {
                ui.ctx().request_repaint_after(LOOK_AGAIN);
            }
        }

        let names: Vec<String> = jobs
            .iter()
            .map(|job| {
                let disk = env.disks.iter().find(|d| d.id == job.disk_id);
                let what = match (disk, &job.partitions) {
                    (Some(d), Some(_)) => d
                        .partitions
                        .iter()
                        .filter(|x| job.picked.contains(&x.start))
                        .map(short_name)
                        .collect::<Vec<_>>()
                        .join(", "),
                    _ => tr("ganze Festplatte", "whole disk").to_string(),
                };
                format!("{}: {what}", job.disk_id)
            })
            .collect();
        let used: u64 = jobs.iter().map(|j| j.used).sum();
        let summary = if jobs.is_empty() {
            tr("Nichts gewählt", "Nothing picked").to_string()
        } else {
            format!("{} · {}", names.join(" · "), fmt::about(used))
        };
        notes(ui, &p, &checked);
        ui.add_space(2.0);
        let mut intent = None;
        let blocked_reason = start_blocked(env, &jobs, &checked);
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let enabled = blocked_reason.is_none();
                if widgets::primary(ui, &p, tr("Sicherung starten", "Start backup"), enabled) {
                    let folder = PathBuf::from(self.folder.trim());
                    let steps: Vec<BackupStep> = jobs
                        .iter()
                        .map(|job| {
                            let disk = env.disks.iter().find(|d| d.id == job.disk_id);
                            let label = disk.map_or(job.disk_id.clone(), disk_title);
                            BackupStep {
                                label,
                                source: job.disk_id.clone(),
                                image: folder.join(&job.file_name),
                                opts: backup_options(job, &opts, fs.as_deref()),
                                bytes_total: job.used,
                                verify_parent: opts
                                    .parents
                                    .get(&job.disk_id)
                                    .filter(|_| opts.differential)
                                    .cloned(),
                                unmount: Vec::new(),
                            }
                        })
                        .collect();
                    intent = Some(Intent::start(JobSpec::Backup {
                        steps,
                        verify_after: opts.verify_after,
                    }));
                }
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    ui.add(egui::Label::new(super::theme::bold(summary, 13.5)).truncate());
                    let below = blocked_reason.as_deref().unwrap_or(tr(
                        "Gelesen wird nur belegter Platz.",
                        "Only space in use is read.",
                    ));
                    widgets::subtle_line(ui, &p, below);
                });
            });
        });
        intent
    }

    /// The card and the boxes of one disk, and for each box the start of the
    /// partition it stands for.
    fn disk_view(&self, disk: &Disk) -> (Card, Vec<Cell>, Vec<Option<u64>>) {
        let whole = self.selection.disk_selected(disk);
        let mut badges = Vec::new();
        if disk.is_system {
            badges.push(tr("System", "System").to_string());
        }
        if cannot_subset(disk) {
            badges.push(tr("nur als Ganzes", "only as a whole").to_string());
        }
        let card = Card {
            title: disk_name(disk),
            line: disk_line(disk),
            badges,
            state: if whole { State::On } else { State::Off },
            partly: self.selection.pick(&disk.id).is_some(),
            action: tr("Ganze Festplatte", "Whole disk"),
            single: false,
            reason: None,
            hover: vec![
                format!(
                    "{} {}",
                    tr("Seriennummer:", "Serial number:"),
                    disk.serial.clone().unwrap_or_else(|| "-".into())
                ),
                format!(
                    "{} {}",
                    tr("Partitionen:", "Partitions:"),
                    disk.partitions.len()
                ),
            ],
        };

        if disk.partitions.is_empty() {
            let mut cell = no_table_cell(disk);
            cell.state = if whole { State::On } else { State::Off };
            return (card, vec![cell], vec![None]);
        }

        let mut cells = Vec::new();
        let mut starts = Vec::new();
        for slot in slots(disk, disk_graph::GAP_MIN) {
            match slot {
                Slot::Part(i) => {
                    let part = &disk.partitions[i];
                    cells.push(part_cell(
                        part,
                        self.selection.part_selected(disk, part.start),
                    ));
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

    /// Windows was picked without what it needs to start.
    fn companion_offer(&mut self, ui: &mut Ui, env: &Env, disk: &Disk, job: &DiskJob) {
        if job.companions.is_empty() {
            return;
        }
        let names: Vec<&str> = job
            .companions
            .iter()
            .filter_map(|s| disk.partitions.iter().find(|p| p.start == *s))
            .map(|p| {
                if p.type_name == "EFI system" {
                    tr("EFI-Systempartition", "EFI system partition")
                } else {
                    tr("Wiederherstellungspartition", "recovery partition")
                }
            })
            .collect();
        let text = format!(
            "{} {} {}",
            tr(
                "Windows ist gewählt, aber ohne",
                "Windows is picked, but without the"
            ),
            names.join(tr(" und ", " and ")),
            tr(
                "startet der Rechner von dieser Festplatte allein nicht.",
                "the computer does not start from this disk alone.",
            )
        );
        let button = tr("Auch mitnehmen", "Take them too");
        if widgets::notice_action(ui, &env.p, Tone::Warn, &text, button) {
            self.selection.add_parts(disk, &job.companions);
        }
        ui.add_space(4.0);
    }

    fn target(&mut self, ui: &mut Ui, env: &Env, jobs: &[DiskJob]) {
        let p = env.p;
        if widgets::path_row(
            ui,
            &p,
            tr("Sichern nach", "Back up to"),
            &mut self.folder,
            tr("Ordner für die Abbilder", "folder for the images"),
            tr("Ordner wählen …", "Choose folder …"),
        ) {
            let start = (!self.folder.trim().is_empty()).then(|| PathBuf::from(self.folder.trim()));
            if let Some(dir) = env.backend.pick_folder(start.as_deref()) {
                self.folder = dir.to_string_lossy().into_owned();
            }
        }
        self.name_rows(ui, env, jobs);
        let Some(place) = self.place(env.backend) else {
            return;
        };
        let fs = place.filesystem.clone().unwrap_or_else(|| "-".into());
        let free = place.free.map_or("-".to_string(), fmt::bytes);
        let mut line = format!("{fs} · {} {}", free, tr("frei", "free"));
        let names: Vec<&str> = jobs.iter().map(|j| j.file_name.as_str()).collect();
        if !names.is_empty() {
            line = format!("{line} · {} {}", tr("wird zu", "becomes"), names.join(", "));
        }
        widgets::form_note(ui, &p, &line);
    }

    /// One field for the name of each image, under the folder they go to.
    fn name_rows(&mut self, ui: &mut Ui, env: &Env, jobs: &[DiskJob]) {
        if jobs.is_empty() {
            return;
        }
        let p = env.p;
        let proposed: Vec<String> = jobs
            .iter()
            .map(|job| {
                self.names
                    .as_ref()
                    .and_then(|n| n.proposed.iter().find(|(id, _)| *id == job.disk_id))
                    .map_or(String::new(), |(_, name)| name.clone())
            })
            .collect();
        // With many disks the rows scroll, so that the disks stay in view.
        egui::ScrollArea::vertical()
            .id_salt("image names")
            .max_height(112.0)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                for (job, proposed) in jobs.iter().zip(&proposed) {
                    let disk = job.disk_id.trim_start_matches("/dev/");
                    let label = format!("{} {disk}", tr("Name für", "Name for"));
                    let text = self.own_names.entry(job.disk_id.clone()).or_default();
                    widgets::form_row(ui, &p, &label, |ui| {
                        let w = ui.available_width();
                        ui.add(widgets::field(text).desired_width(w).hint_text(proposed));
                    });
                }
            });
    }

    /// What is set in the options, for the line that opens them.
    fn options_summary(&self) -> String {
        let mut out = Vec::new();
        let codec = self.codec();
        if let Some((_, label)) = codec_choices().into_iter().find(|(c, _)| *c == codec) {
            out.push(label);
        }
        if self.pw_on {
            out.push(tr("mit Passwort", "with a password"));
        }
        if self.split_on {
            out.push(tr("geteilt", "split"));
        }
        if !self.exclude_text.trim().is_empty() {
            out.push(tr("ohne einige Dateien", "some files left out"));
        }
        if self.differential {
            out.push(tr("nur Änderungen", "changes only"));
        }
        if self.verify_after {
            out.push(tr("wird geprüft", "checked afterwards"));
        }
        out.join(" · ")
    }

    fn options_ui(&mut self, ui: &mut Ui, env: &Env) {
        let p = env.p;
        widgets::card(ui, &p, |ui| {
            let summary = self.options_summary();
            let title = tr("Optionen", "Options");
            widgets::fold(ui, &p, &mut self.options_open, title, &summary);
            if self.options_open {
                ui.add_space(6.0);
                self.options_form(ui, env);
            }
        });
    }

    fn options_form(&mut self, ui: &mut Ui, env: &Env) {
        let p = env.p;
        widgets::form_row(ui, &p, tr("Komprimierung", "Compression"), |ui| {
            let mut codec = self.codec();
            let choices = codec_choices();
            let shown = choices
                .iter()
                .find(|(c, _)| *c == codec)
                .map_or("", |(_, label)| *label);
            egui::ComboBox::from_id_salt("codec")
                .selected_text(shown)
                .width(220.0)
                .show_ui(ui, |ui| {
                    for (c, label) in choices {
                        ui.selectable_value(&mut codec, c, label);
                    }
                });
            self.codec = Some(codec);
        });

        widgets::form_block(ui, &p, tr("Passwort", "Password"), |ui| {
            widgets::checkbox(
                ui,
                &p,
                &mut self.pw_on,
                tr("Mit Passwort verschlüsseln", "Encrypt with a password"),
            );
            if self.pw_on {
                ui.horizontal(|ui| {
                    for (text, hint) in [
                        (&mut self.pw1, tr("Passwort", "password")),
                        (&mut self.pw2, tr("wiederholen", "repeat")),
                    ] {
                        ui.add(
                            widgets::field(text)
                                .password(!self.show_pw)
                                .desired_width(180.0)
                                .hint_text(hint),
                        );
                    }
                    widgets::checkbox(ui, &p, &mut self.show_pw, tr("anzeigen", "show"));
                });
                widgets::subtle(
                    ui,
                    &p,
                    tr(
                        "Ohne Passwort lässt sich das Abbild nicht wiederherstellen. Es gibt keinen Weg zurück, wenn es verloren geht.",
                        "Without the password nothing in the image can be recovered. There is no way back if it is lost.",
                    ),
                );
            }
        });

        widgets::form_row(ui, &p, tr("Teilen", "Split"), |ui| {
            widgets::checkbox(
                ui,
                &p,
                &mut self.split_on,
                tr("In Stücke zu", "Into parts of"),
            );
            ui.add_enabled(
                self.split_on,
                egui::DragValue::new(&mut self.split_mib)
                    .range(1..=1_000_000)
                    .suffix(" MiB"),
            );
        });

        widgets::form_block(ui, &p, tr("Auslassen", "Leave out"), |ui| {
            ui.add(
                egui::TextEdit::multiline(&mut self.exclude_text)
                    .margin(egui::Margin::symmetric(8.0, 6.0))
                    .desired_width(ui.available_width())
                    .desired_rows(3)
                    .hint_text(tr(
                        "Dateien, ein Muster pro Zeile, zum Beispiel \\pagefile.sys",
                        "files, one pattern per line, for example \\pagefile.sys",
                    )),
            );
            if widgets::secondary(
                ui,
                tr(
                    "Auslagerungs- und Ruhezustandsdatei eintragen",
                    "Add the page file and hibernation file",
                ),
            ) {
                for pat in PAGEFILE_EXCLUDES {
                    if !self.exclude_text.lines().any(|l| l.trim() == pat) {
                        if !self.exclude_text.is_empty() && !self.exclude_text.ends_with('\n') {
                            self.exclude_text.push('\n');
                        }
                        self.exclude_text.push_str(pat);
                        self.exclude_text.push('\n');
                    }
                }
            }
        });

        widgets::form_block(ui, &p, tr("Änderungen", "Changes"), |ui| {
            widgets::checkbox(
                ui,
                &p,
                &mut self.differential,
                tr(
                    "Nur die Änderungen seit einem früheren vollständigen Abbild",
                    "Only the changes since an earlier full image",
                ),
            );
            if self.differential {
                for id in self.selection_ids(env) {
                    let text = self.parent_texts.entry(id.clone()).or_default();
                    if widgets::path_row(
                        ui,
                        &p,
                        &id,
                        text,
                        tr("früheres vollständiges .dsna", "earlier full .dsna"),
                        tr("Datei wählen …", "Choose file …"),
                    ) {
                        if let Some(f) = env.backend.pick_image(false, "") {
                            *text = f.to_string_lossy().into_owned();
                        }
                    }
                }
            }
        });

        widgets::form_block(ui, &p, tr("Sicherheit", "Safety"), |ui| {
            widgets::checkbox(
                ui,
                &p,
                &mut self.verify_after,
                tr(
                    "Abbild nach dem Schreiben prüfen",
                    "Check the image after writing it",
                ),
            );
            widgets::checkbox(
                ui,
                &p,
                &mut self.skip_bad,
                tr(
                    "Unlesbare Stellen überspringen (mit Nullen ersetzen)",
                    "Skip unreadable places (replace with zeros)",
                ),
            );
        });
    }

    /// The disks were read again: keep what still means the same disk.
    pub fn disks_changed(&mut self, old: &[Disk], new: &[Disk]) {
        self.selection.keep_same(old, new);
        self.own_names
            .retain(|id, _| crate::model::backup::still_there(id, old, new));
        self.parent_texts
            .retain(|id, _| crate::model::backup::still_there(id, old, new));
        self.names = None;
        self.place = None;
    }

    fn selection_ids(&self, env: &Env) -> Vec<String> {
        plan(&self.selection, env.disks)
            .into_iter()
            .map(|j| j.disk_id)
            .collect()
    }
}

/// What stands in the way or should be known before starting.
fn notes(ui: &mut Ui, p: &super::theme::Palette, checked: &Check) {
    for note in &checked.notes {
        let (tone, text) = match note {
                Note::TargetInPicked { disk_id, .. } => (
                    Tone::Error,
                    format!(
                        "{} {disk_id}. {}",
                        tr("Das Ziel liegt auf einer Partition, die gesichert wird:", "The target lies on a partition being backed up:"),
                        tr("Wählen Sie einen anderen Ordner.", "Choose another folder.")
                    ),
                ),
                Note::PasswordEmpty => (Tone::Error, tr("Geben Sie ein Passwort ein.", "Enter a password.").to_string()),
                Note::PasswordMismatch => (Tone::Error, tr("Die beiden Passwörter stimmen nicht überein.", "The two passwords do not match.").to_string()),
                Note::BadName { disk_id } => (
                    Tone::Error,
                    format!(
                        "{} {disk_id} {}",
                        tr("Der Name für", "The name for"),
                        tr("geht nicht als Dateiname (ohne / \\ : * ? \" < > |).", "cannot be a file name (without / \\ : * ? \" < > |)."),
                    ),
                ),
                Note::NameTwice { name } => (
                    Tone::Error,
                    format!(
                        "{name}: {}",
                        tr("Zwei Festplatten haben denselben Namen.", "Two disks have the same name."),
                    ),
                ),
                Note::NameTaken { name } => (
                    Tone::Error,
                    format!(
                        "{name} {}",
                        tr("gibt es in dem Ordner schon. Wählen Sie einen anderen Namen.", "is in the folder already. Choose another name."),
                    ),
                ),
                Note::ParentMissing { disk_id } => (
                    Tone::Error,
                    format!(
                        "{} {disk_id}.",
                        tr("Für die Änderungssicherung fehlt das frühere vollständige Abbild von", "The earlier full image is missing for the differential backup of")
                    ),
                ),
                Note::TargetOnBackedUpDisk { disk_id } => (
                    Tone::Warn,
                    format!(
                        "{} {disk_id}, {}",
                        tr("Das Ziel liegt auf der Festplatte", "The target lies on the disk"),
                        tr("die gesichert wird (außerhalb der gewählten Partitionen).", "that is backed up (outside the picked partitions)."),
                    ),
                ),
                Note::NotEnoughSpace { need, free } => (
                    Tone::Warn,
                    format!(
                        "{} {} {} {}. {}",
                        tr("Auf dem Ziel frei:", "Free on the target:"),
                        fmt::bytes(*free),
                        tr("· gebraucht werden", "· needed are"),
                        fmt::about(*need),
                        tr(
                            "Die Sicherung könnte mittendrin scheitern.",
                            "The backup could fail half way.",
                        ),
                    ),
                ),
                Note::SplitForFat32 => (
                    Tone::Info,
                    tr(
                        "Das Ziel ist FAT32, das keine Datei von 4 GiB oder mehr erlaubt. Das Abbild wird deshalb automatisch in Teile von 4000 MiB geteilt.",
                        "The target is FAT32, which does not hold files of 4 GiB or more. The image is therefore split into parts of 4000 MiB automatically.",
                    )
                    .to_string(),
                ),
                Note::ForcedWhole { disk_id } => (
                    Tone::Info,
                    format!(
                        "{disk_id} {}",
                        tr(
                            "ist eine dynamische Festplatte oder hat eine Kette logischer Partitionen, die sich nicht einzeln sichern lässt. Sie wird ganz gesichert.",
                            "is a dynamic disk or has a chain of logical partitions that cannot be taken apart. It is backed up whole.",
                        )
                    ),
                ),
                // Said beside the start button and below the disk.
                Note::NoSelection | Note::NoFolder | Note::CompanionsMissing { .. } => continue,
            };
        let color = tone.colors(p).0;
        ui.add(egui::Label::new(egui::RichText::new(text).size(12.5).color(color)).wrap());
    }
}

/// Why the start button is off, if it is.
fn start_blocked(env: &Env, jobs: &[DiskJob], checked: &Check) -> Option<String> {
    if env.busy {
        return Some(tr("Ein Vorgang läuft bereits.", "A job is already running.").into());
    }
    if jobs.is_empty() {
        return Some(
            tr(
                "Wählen Sie eine Partition oder eine Festplatte.",
                "Pick a partition or a disk.",
            )
            .into(),
        );
    }
    if !env.can_read {
        return Some(
            tr(
                "Ohne Administratorrechte nicht möglich.",
                "Not possible without administrator rights.",
            )
            .into(),
        );
    }
    if checked.notes.iter().any(|n| matches!(n, Note::NoFolder)) {
        return Some(tr("Wählen Sie einen Zielordner.", "Choose a target folder.").into());
    }
    if checked.blocked() {
        return Some(tr("Noch nicht bereit.", "Not ready yet.").into());
    }
    None
}

/// The compression choices, in the order they are offered. A codec is added
/// here and nowhere else.
fn codec_choices() -> Vec<(Codec, &'static str)> {
    vec![
        (Codec::Lz4, tr("lz4, schnell", "lz4, fast")),
        #[cfg(feature = "zstd")]
        (Codec::Zstd, tr("zstd, kleiner", "zstd, smaller")),
        (Codec::Deflate, tr("deflate, langsam", "deflate, slow")),
        (Codec::Store, tr("keine", "none")),
    ]
}

/// A partition's short name: its drive letter, or what it is.
fn short_name(p: &DiskPartition) -> String {
    match &p.volume {
        Some(v) => v.id.clone(),
        None => p.type_name.clone(),
    }
}

/// A disk's name for people: `Datenträger 3 · HD4`.
pub fn disk_title(d: &Disk) -> String {
    match d.number {
        Some(n) => format!("{} {n} · {}", tr("Datenträger", "Disk"), d.id),
        None => d.id.clone(),
    }
}

/// A volume by its place and its name: `/dev/sdb2 (Daten)`, `C: (Windows)`.
pub fn volume_title(v: &VolumeInfo) -> String {
    match v.label.as_deref().filter(|l| !l.is_empty()) {
        Some(l) => format!("{} ({l})", v.id),
        None => v.id.clone(),
    }
}

/// What the disk is sold as.
pub fn disk_name(d: &Disk) -> String {
    d.model
        .clone()
        .unwrap_or_else(|| tr("Unbekanntes Gerät", "Unknown device").into())
}

/// Everything else that tells one disk from another.
pub fn disk_line(d: &Disk) -> String {
    let style = d.style.as_deref();
    // The names of its drives are what people know a disk by. Windows shows
    // them with the drive letters; `/dev/sda` alone says nothing.
    let labels: Vec<&str> = d
        .partitions
        .iter()
        .filter_map(|p| p.volume.as_ref()?.label.as_deref())
        .filter(|l| !l.is_empty())
        .collect();
    let title = if labels.is_empty() || !d.id.starts_with("/dev/") {
        disk_title(d)
    } else {
        format!("{} ({})", disk_title(d), labels.join(", "))
    };
    [
        Some(title),
        Some(fmt::bytes(d.size)),
        d.bus.clone(),
        Some(style.unwrap_or(tr("ohne Tabelle", "no table")).to_string()),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ")
}

/// The one box of a disk without partitions.
pub fn no_table_cell(d: &Disk) -> Cell {
    Cell {
        title: tr("Ohne Partitionen", "No partitions").into(),
        lines: vec![fmt::bytes(d.size)],
        size: d.size,
        gap: false,
        hover: vec![tr(
            "Diese Festplatte hat keine Partitionstabelle.",
            "This disk has no partition table.",
        )
        .into()],
        ..Cell::gap(0)
    }
}

/// A partition's box: its drive letter or a short name for what it is, the
/// file system, the size, and how much of it is in use.
pub fn part_cell(part: &DiskPartition, picked: bool) -> Cell {
    let short = match part.type_name.as_str() {
        "EFI system" => "EFI".to_string(),
        "Microsoft reserved" => "MSR".to_string(),
        "Windows recovery" => "Recovery".to_string(),
        _ => part.type_name.clone(),
    };
    let size = fmt::bytes(part.len);
    let title = match &part.volume {
        Some(v) => volume_title(v),
        None => short,
    };
    let mut lines = Vec::new();
    if let Some(v) = &part.volume {
        let fs = match &v.filesystem {
            Some(f) => f.as_str(),
            None if v.locked => tr("gesperrt", "locked"),
            None => tr("unbekannt", "unknown"),
        };
        if let Some(u) = v.used {
            let (u, of) = (fmt::bytes(u), tr("von", "of"));
            lines.push(format!("{fs} · {u} {of} {size} {}", tr("belegt", "used")));
            lines.push(format!("{fs} · {u} {of} {size}"));
        }
        lines.push(format!("{fs} · {size}"));
    }
    lines.push(size);
    let used = part
        .volume
        .as_ref()
        .and_then(|v| v.used)
        .map(|u| (u as f32 / part.len.max(1) as f32).clamp(0.0, 1.0));
    let mut hover = vec![
        format!("{} {}", tr("Typ:", "Type:"), part.type_name),
        format!("{} {}", tr("Größe:", "Size:"), fmt::bytes(part.len)),
    ];
    if let Some(v) = &part.volume {
        hover.insert(0, title.clone());
        hover.push(format!(
            "{} {}",
            tr("Datenträgername:", "Volume label:"),
            v.label.clone().unwrap_or_else(|| "-".into())
        ));
        if let Some(u) = v.used {
            hover.push(format!(
                "{} {} {} {}",
                tr("Belegt:", "Used:"),
                fmt::bytes(u),
                tr("von", "of"),
                fmt::bytes(part.len)
            ));
        }
        if v.is_system {
            hover.push(tr("Windows-Systemvolume", "Windows system volume").into());
        }
    }
    if part.volume.as_ref().is_some_and(|v| v.locked) {
        hover.push(
            tr(
                "Mit BitLocker gesperrt: wird verschlüsselt gesichert.",
                "Locked by BitLocker: backed up encrypted.",
            )
            .into(),
        );
    }
    Cell {
        title,
        lines,
        used,
        locked: part.volume.as_ref().is_some_and(|v| v.locked),
        size: part.len,
        sort: Sort::of(&part.type_name),
        state: if picked { State::On } else { State::Off },
        gap: false,
        reason: None,
        hover,
    }
}

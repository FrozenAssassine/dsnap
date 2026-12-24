//! The progress panel of a running job and the page that shows its result.

use crate::backend::Backend;
use crate::fmt;
use crate::i18n::tr;
use crate::job::{Check, JobHandle, JobSpec, Outcome, Phase, Step, Update};
use crate::ui::theme::{bold, Palette};
use crate::ui::widgets::{notice, notice_text, primary, secondary, subtle, Tone};
use eframe::egui::{self, Ui};
use std::sync::Arc;
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Backup,
    Restore,
    Verify,
    Compare,
}

impl Kind {
    pub fn of(spec: &JobSpec) -> Kind {
        match spec {
            JobSpec::Backup { .. } => Kind::Backup,
            JobSpec::Restore(_) => Kind::Restore,
            JobSpec::Verify { .. } => Kind::Verify,
            JobSpec::Compare { .. } => Kind::Compare,
        }
    }

    fn title(self) -> &'static str {
        match self {
            Kind::Backup => tr("Sicherung läuft", "Backup running"),
            Kind::Restore => tr("Wiederherstellung läuft", "Restore running"),
            Kind::Verify => tr("Prüfung läuft", "Check running"),
            Kind::Compare => tr("Vergleich läuft", "Comparison running"),
        }
    }
}

fn phase_name(phase: Option<Phase>) -> &'static str {
    match phase {
        Some(Phase::Backup) => tr("Sichern", "Backing up"),
        Some(Phase::CheckImage) => tr("Prüfen des Abbilds", "Checking the image"),
        Some(Phase::Restore) => tr("Wiederherstellen", "Restoring"),
        Some(Phase::Verify) => tr("Prüfen", "Checking"),
        Some(Phase::Compare) => tr("Vergleichen mit der Quelle", "Comparing with the source"),
        None => tr("Vorbereiten", "Preparing"),
    }
}

/// A running job as the window shows it. `handle` is `None` for the rendered
/// pictures, which fill the same fields directly.
pub struct ActiveJob {
    pub kind: Kind,
    handle: Option<JobHandle>,
    pub phase: Option<Phase>,
    pub label: String,
    pub index: usize,
    pub total: usize,
    pub phase_started: Instant,
    pub done: u64,
    pub units: u64,
    pub bytes_total: u64,
    pub log: Vec<String>,
    pub steps: Vec<Step>,
    finished: bool,
    cancelled: bool,
}

impl ActiveJob {
    pub fn new(kind: Kind, handle: JobHandle) -> Self {
        ActiveJob {
            kind,
            handle: Some(handle),
            ..Self::blank(kind)
        }
    }

    /// A job for a picture: no worker behind it.
    #[cfg(test)]
    pub fn scene(
        kind: Kind,
        phase: Option<Phase>,
        done: u64,
        units: u64,
        bytes_total: u64,
    ) -> Self {
        ActiveJob {
            phase,
            done,
            units,
            bytes_total,
            phase_started: Instant::now() - std::time::Duration::from_secs(40),
            ..Self::blank(kind)
        }
    }

    fn blank(kind: Kind) -> Self {
        ActiveJob {
            kind,
            handle: None,
            phase: None,
            label: String::new(),
            index: 0,
            total: 1,
            phase_started: Instant::now(),
            done: 0,
            units: 0,
            bytes_total: 0,
            log: Vec::new(),
            steps: Vec::new(),
            finished: false,
            cancelled: false,
        }
    }

    /// A finished job for a picture of the result page.
    #[cfg(test)]
    pub fn finished_scene(kind: Kind, steps: Vec<Step>) -> Self {
        ActiveJob {
            steps,
            finished: true,
            ..Self::blank(kind)
        }
    }

    pub fn finished(&self) -> bool {
        self.finished
    }

    pub fn writes(&self) -> bool {
        self.phase == Some(Phase::Restore)
    }

    /// Ask the worker to stop at its next block.
    pub fn cancel(&mut self) {
        self.cancelled = true;
        if let Some(h) = &self.handle {
            h.cancel();
        }
    }

    /// Take in what the worker has reported since the last frame.
    pub fn pump(&mut self) {
        let Some(h) = self.handle.as_mut() else {
            return;
        };
        let mut updates = Vec::new();
        h.drain(&mut updates);
        for u in updates {
            self.apply(u);
        }
    }

    fn apply(&mut self, u: Update) {
        match u {
            Update::Phase {
                index,
                total,
                phase,
                label,
            } => {
                // Every phase starts its own count: the speed and the time left
                // are only meaningful within one.
                self.phase = Some(phase);
                self.index = index;
                self.total = total;
                self.label = label;
                self.phase_started = Instant::now();
                self.done = 0;
                self.units = 0;
            }
            Update::Progress {
                done,
                total,
                bytes_total,
            } => {
                self.done = done;
                self.units = total;
                self.bytes_total = bytes_total;
            }
            Update::Log(l) => self.log.push(l),
            Update::Finished(steps) => {
                self.steps = steps;
                self.finished = true;
                self.handle = None;
            }
        }
    }

    pub fn fraction(&self) -> f32 {
        if self.units == 0 {
            0.0
        } else {
            (self.done as f32 / self.units as f32).clamp(0.0, 1.0)
        }
    }

    /// Bytes read so far, estimated from the share of blocks done.
    pub fn bytes_done(&self) -> u64 {
        (self.fraction() as f64 * self.bytes_total as f64) as u64
    }

    /// Bytes per second within the current phase, once there is a measure.
    pub fn speed(&self) -> Option<f64> {
        let secs = self.phase_started.elapsed().as_secs_f64();
        let bytes = self.bytes_done();
        (secs >= 1.0 && bytes > 0).then(|| bytes as f64 / secs)
    }

    pub fn eta(&self) -> Option<u64> {
        let speed = self.speed()?;
        let left = self.bytes_total.saturating_sub(self.bytes_done());
        Some((left as f64 / speed).round() as u64)
    }
}

/// The panel while a job runs. Returns `true` when Stop was pressed.
pub fn progress(ui: &mut Ui, p: &Palette, job: &ActiveJob) -> bool {
    let mut stop = false;
    ui.horizontal(|ui| {
        ui.label(bold(job.kind.title(), 14.0));
        let step = if job.total > 1 {
            format!(
                "· {} {} {} · {}",
                job.index + 1,
                tr("von", "of"),
                job.total,
                job.label
            )
        } else if job.label.is_empty() {
            String::new()
        } else {
            format!("· {}", job.label)
        };
        if !step.is_empty() {
            ui.label(egui::RichText::new(step).color(p.weak));
        }
        ui.label(egui::RichText::new(format!("· {}", phase_name(job.phase))).strong());
    });
    ui.add_space(4.0);
    let size = egui::vec2(ui.available_width(), 8.0);
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::hover());
    let mut full = rect;
    full.set_width(rect.width() * job.fraction());
    ui.painter()
        .rect_filled(rect, egui::Rounding::same(4.0), p.border);
    ui.painter()
        .rect_filled(full, egui::Rounding::same(4.0), p.accent);
    resp.widget_info(|| {
        let mut info = egui::WidgetInfo::new(egui::WidgetType::ProgressIndicator);
        info.value = Some((job.fraction() * 100.0) as f64);
        info
    });
    ui.horizontal(|ui| {
        ui.label(bold(format!("{:.0} %", job.fraction() * 100.0), 13.5));
        let mut line = format!(
            "{} {} {}",
            fmt::bytes(job.bytes_done()),
            tr("von", "of"),
            fmt::bytes(job.bytes_total)
        );
        if let Some(s) = job.speed() {
            line.push_str(&format!(" · {}/s", fmt::bytes(s as u64)));
        }
        if let Some(e) = job.eta() {
            line.push_str(&format!(
                " · {} {}",
                tr("noch etwa", "about"),
                fmt::duration(e)
            ));
        }
        ui.label(egui::RichText::new(line).color(p.weak).size(12.5));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if job.cancelled {
                ui.label(egui::RichText::new(tr("Wird abgebrochen …", "Stopping …")).color(p.weak));
            } else if secondary(ui, tr("Abbrechen", "Stop")) {
                stop = true;
            }
        });
    });
    stop
}

pub struct ResultAction {
    /// Leave the result page.
    pub clear: bool,
}

/// The page of a finished job.
pub fn result(
    ui: &mut Ui,
    p: &Palette,
    job: &ActiveJob,
    backend: &Arc<dyn Backend>,
) -> ResultAction {
    let mut out = ResultAction { clear: false };
    let incomplete = job.steps.iter().find_map(|s| match &s.outcome {
        Outcome::Incomplete { target, reason } => Some((target.clone(), reason.clone())),
        _ => None,
    });
    let failed = job
        .steps
        .iter()
        .any(|s| matches!(s.outcome, Outcome::Failed(_)) || damaged(&s.outcome));
    let cancelled = job
        .steps
        .iter()
        .any(|s| matches!(s.outcome, Outcome::Cancelled { .. }));

    ui.horizontal(|ui| {
        ui.label(bold(
            match job.kind {
                Kind::Backup => tr("Sicherung", "Backup"),
                Kind::Restore => tr("Wiederherstellung", "Restore"),
                Kind::Verify => tr("Prüfung", "Check"),
                Kind::Compare => tr("Vergleich", "Comparison"),
            },
            20.0,
        ));
    });
    ui.add_space(6.0);

    if let Some((target, reason)) = incomplete {
        notice(ui, p, Tone::Error, |ui| {
            ui.label(bold(tr("Ziel unvollständig", "Target incomplete"), 15.0));
            ui.add(
                egui::Label::new(format!(
                    "{}\n{}",
                    tr(
                        "Ein Teil von dem Ziel wurde schon überschrieben. Es ist nicht brauchbar, bis es erneut wiederhergestellt wurde.",
                        "Part of the target was already overwritten. It cannot be used until it has been restored again.",
                    ),
                    target
                ))
                .wrap(),
            );
            ui.add(egui::Label::new(egui::RichText::new(reason).size(12.0)).wrap());
        });
    } else if failed {
        notice_text(
            ui,
            p,
            Tone::Error,
            tr("Nicht erfolgreich.", "Not successful."),
        );
    } else if cancelled {
        notice_text(ui, p, Tone::Warn, tr("Abgebrochen.", "Stopped."));
    } else {
        notice_text(
            ui,
            p,
            Tone::Ok,
            tr("Erfolgreich abgeschlossen.", "Finished successfully."),
        );
    }
    ui.add_space(8.0);

    for step in &job.steps {
        notice_card(ui, p, step, backend);
        ui.add_space(6.0);
    }

    let warnings: Vec<String> = job
        .steps
        .iter()
        .filter_map(|s| match &s.outcome {
            Outcome::Done { report, .. } => Some(
                report
                    .warnings
                    .iter()
                    .chain(report.changes.iter())
                    .cloned()
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        })
        .flatten()
        .collect();
    if !warnings.is_empty() {
        ui.add_space(6.0);
        subtle(
            ui,
            p,
            tr(
                "Hinweise des Programms (in dessen Wortlaut)",
                "Notes from the program (verbatim)",
            ),
        );
        for w in &warnings {
            ui.add(egui::Label::new(egui::RichText::new(format!("• {w}")).size(12.5)).wrap());
        }
    }

    ui.add_space(12.0);
    ui.horizontal(|ui| {
        if primary(ui, p, tr("Fertig", "Done"), true) {
            out.clear = true;
        }
    });
    out
}

fn damaged(o: &Outcome) -> bool {
    match o {
        Outcome::Done {
            verify: Some(c), ..
        } => matches!(
            c,
            Check::Damaged { .. } | Check::Differs { .. } | Check::Failed(_)
        ),
        _ => false,
    }
}

/// One step's card: what was written where, and what the check found.
fn notice_card(ui: &mut Ui, p: &Palette, step: &Step, backend: &Arc<dyn Backend>) {
    crate::ui::widgets::card(ui, p, |ui| {
        ui.label(bold(step.label.clone(), 14.0));
        match &step.outcome {
            Outcome::Done { report, verify } => {
                let files: Vec<String> = report
                    .files
                    .iter()
                    .map(|f| f.display().to_string())
                    .collect();
                if !files.is_empty() {
                    ui.label(egui::RichText::new(files.join("\n")).monospace().size(12.0));
                }
                if report.bytes_stored > 0 {
                    ui.label(
                        egui::RichText::new(format!(
                            "{} {}",
                            tr("Geschrieben:", "Written:"),
                            fmt::bytes(report.bytes_stored)
                        ))
                        .color(p.weak)
                        .size(12.5),
                    );
                }
                match verify {
                    None => {}
                    Some(c) => check_line(ui, p, c),
                }
                if let Some(first) = report.files.first() {
                    if secondary(ui, tr("Ordner öffnen", "Open folder")) {
                        if let Some(dir) = first.parent() {
                            backend.open_folder(dir);
                        }
                    }
                }
            }
            Outcome::Cancelled { note } => notice_text(ui, p, Tone::Warn, note),
            Outcome::Incomplete { .. } => {}
            Outcome::Failed(msg) => notice_text(ui, p, Tone::Error, msg),
            Outcome::Skipped => subtle(ui, p, tr("Nicht gestartet.", "Not started.")),
        }
    });
}

/// What a check found, in words that say what was and was not looked at.
pub fn check_line(ui: &mut Ui, p: &Palette, c: &Check) {
    match c {
        Check::Passed {
            blocks,
            without_parent,
            lost_at_backup,
        } => {
            let de = crate::i18n::lang() == crate::i18n::Lang::De;
            if *without_parent > 0 {
                let checked = blocks - without_parent;
                let text = if de {
                    format!(
                        "Teilweise geprüft: {checked} von {blocks} Blöcken. {without_parent} Blöcke liegen im Vorgänger, der nicht angegeben wurde, und sind ungeprüft."
                    )
                } else {
                    format!(
                        "Only partly checked: {checked} of {blocks} blocks. {without_parent} blocks live in the parent that was not given and are not checked."
                    )
                };
                notice_text(ui, p, Tone::Warn, &text);
            } else {
                let text = if de {
                    format!("Geprüft: alle {blocks} Blöcke stimmen mit ihren Prüfsummen überein.")
                } else {
                    format!("Checked: all {blocks} blocks match their checksums.")
                };
                notice_text(ui, p, Tone::Ok, &text);
            }
            if *lost_at_backup > 0 {
                subtle(
                    ui,
                    p,
                    &format!(
                        "{} {lost_at_backup} {}",
                        tr(
                            "Bei der Sicherung nicht lesbar:",
                            "Unreadable when backed up:"
                        ),
                        tr("Blöcke (Nullen im Abbild)", "blocks (zeros in the image)")
                    ),
                );
            }
        }
        Check::Damaged { bad, unreadable } => notice_text(
            ui,
            p,
            Tone::Error,
            &format!(
                "{} {bad} {}, {unreadable} {}.",
                tr("Beschädigt:", "Damaged:"),
                tr("fehlerhafte Blöcke", "bad blocks"),
                tr("nicht lesbar", "unreadable")
            ),
        ),
        Check::Differs { blocks } => notice_text(
            ui,
            p,
            Tone::Error,
            &format!(
                "{blocks} {}",
                tr(
                    "Blöcke unterscheiden sich von der Quelle.",
                    "blocks differ from the source."
                )
            ),
        ),
        Check::Cancelled => notice_text(
            ui,
            p,
            Tone::Warn,
            tr(
                "Geschrieben, aber nicht geprüft: die Prüfung wurde abgebrochen.",
                "Written, but not checked: the check was stopped.",
            ),
        ),
        Check::Failed(msg) => notice_text(
            ui,
            p,
            Tone::Error,
            &format!("{} {msg}", tr("Prüfung fehlgeschlagen:", "Check failed:")),
        ),
    }
}

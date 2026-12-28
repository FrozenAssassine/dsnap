//! The window: navigation, the job panel, the questions that protect running
//! work, and the three pages. Everything in here runs on the interface thread
//! and never waits for the disks; slow things run in tasks.

pub mod backup_page;
pub mod check_page;
pub mod disk_graph;
pub mod job_view;
pub mod mount_page;
pub mod restore_page;
pub mod task;
pub mod theme;
pub mod widgets;

#[cfg(test)]
mod render;

use crate::backend::Backend;
use crate::job::{JobSpec, Phase};
use dsnap_core::backup::ParentSource;
use dsnap_core::platform::disks::Disk;
use dsnap_core::unmount::{self, Mounted, Stays};
use eframe::egui::{self, Rounding};
use job_view::{ActiveJob, Kind};
use std::sync::Arc;
use task::Task;
use theme::bold;
use theme::Palette;
use widgets::Icon;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Backup,
    Restore,
    Check,
    Mount,
}

/// What a page asks the window to do.
pub enum Intent {
    Start(Box<JobSpec>),
    /// Read the list of disks again.
    Reload,
    Relaunch,
}

impl Intent {
    fn start(spec: JobSpec) -> Self {
        Intent::Start(Box::new(spec))
    }
}

/// What the pages read each frame. Borrowed from the window, so nothing is
/// copied and nothing is looked up twice.
pub struct Env<'a> {
    pub p: Palette,
    pub backend: &'a Arc<dyn Backend>,
    pub disks: &'a [Disk],
    pub disk_error: Option<&'a str>,
    pub can_read: bool,
    /// A job is running: starting another one is not offered.
    pub busy: bool,
    /// The list of disks is being read.
    pub reloading: bool,
    /// Why restarting with rights failed, if it did.
    pub elevate_error: Option<&'a str>,
}

/// A question the window asks before it lets go of something.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialog {
    /// The window is being closed while a job runs.
    Close,
    /// Stop was pressed during a restore.
    StopRestore,
    /// A backup needs mounted drives to be unmounted.
    Unmount,
}

/// A backup that waits for the word to unmount what is in its way.
pub struct Waiting {
    spec: JobSpec,
    /// What is in the way of each step.
    mounted: Vec<Vec<Mounted>>,
}

impl Waiting {
    /// Every mount point that is to go, once each.
    fn all(&self) -> Vec<Mounted> {
        let mut all: Vec<Mounted> = Vec::new();
        for m in self.mounted.iter().flatten() {
            if !all.iter().any(|have| have.at == m.at) {
                all.push(m.clone());
            }
        }
        all
    }

    /// Why dsnap will not unmount them, if it will not.
    fn refusal(&self) -> Option<String> {
        let all = self.all();
        if let Some(m) = all.iter().find(|m| m.stays() == Some(Stays::System)) {
            return Some(format!(
                "{}\n{}",
                drive_line(m),
                crate::i18n::tr(
                    "gehört zum laufenden System und lässt sich nicht aushängen. Sichern Sie diese Festplatte von einem Live-USB-Stick aus.",
                    "belongs to the running system and cannot be unmounted. Back this disk up from a live USB stick.",
                )
            ));
        }
        if let Some(m) = all.iter().find(|m| m.stays() == Some(Stays::Bind)) {
            return Some(format!(
                "{}\n{}",
                drive_line(m),
                crate::i18n::tr(
                    "ist ein Ordner eines Dateisystems, das auch woanders eingehängt ist. Hängen Sie es selbst aus.",
                    "is a folder of a file system that is mounted elsewhere too. Unmount it yourself.",
                )
            ));
        }
        let JobSpec::Backup { steps, .. } = &self.spec else {
            return None;
        };
        for step in steps {
            let parent = match &step.opts.parent {
                Some(ParentSource::Image(p) | ParentSource::Hashes(p)) => Some(p),
                None => None,
            };
            for path in std::iter::once(&step.image).chain(parent) {
                if let Some(m) = unmount::holding(&all, path) {
                    return Some(format!(
                        "{}\n{}\n{}",
                        path.display(),
                        crate::i18n::tr(
                            "liegt auf diesem Laufwerk, das dafür ausgehängt werden müsste:",
                            "lies on this drive, which would have to be unmounted:",
                        ),
                        drive_line(m),
                    ));
                }
            }
        }
        None
    }

    /// The backup, with each step told what it may unmount.
    fn agreed(self) -> JobSpec {
        let mut spec = self.spec;
        if let JobSpec::Backup { steps, .. } = &mut spec {
            for (step, mounted) in steps.iter_mut().zip(self.mounted) {
                step.unmount = mounted.into_iter().map(|m| m.at).collect();
            }
        }
        spec
    }
}

pub struct App {
    pub backend: Arc<dyn Backend>,
    pub disks: Vec<Disk>,
    pub disk_error: Option<String>,
    pub page: Page,
    /// `None` follows the system.
    pub dark: Option<bool>,
    pub backup: backup_page::BackupPage,
    pub restore: restore_page::RestorePage,
    pub check: check_page::CheckPage,
    pub mount: mount_page::MountPage,
    pub job: Option<ActiveJob>,
    pub dialog: Option<Dialog>,
    /// Set while the question about unmounting is open.
    pub waiting: Option<Waiting>,
    /// The window is closing once the running job has stopped.
    pub closing: bool,
    /// Set when the user chose to stop; the close command follows the job.
    pub elevate_error: Option<String>,
    reload: Option<Task<Result<Vec<Disk>, String>>>,
}

impl App {
    pub fn new(backend: Arc<dyn Backend>) -> Self {
        let (disks, disk_error) = match backend.disks() {
            Ok(d) => (d, None),
            Err(e) => (Vec::new(), Some(e)),
        };
        App {
            backend,
            disks,
            disk_error,
            page: Page::Backup,
            dark: None,
            backup: backup_page::BackupPage::new(),
            restore: restore_page::RestorePage::default(),
            check: check_page::CheckPage::default(),
            mount: mount_page::MountPage::default(),
            job: None,
            dialog: None,
            waiting: None,
            closing: false,
            elevate_error: None,
            reload: None,
        }
    }

    /// Whether a job is running and not yet finished.
    pub fn running(&self) -> bool {
        self.job.as_ref().is_some_and(|j| !j.finished())
    }

    /// Start a job and show its progress.
    pub fn start(&mut self, spec: JobSpec) {
        let kind = Kind::of(&spec);
        let handle = self.backend.start(spec);
        self.job = Some(ActiveJob::new(kind, handle));
    }

    /// Start what a page asked for, after asking about mounted drives.
    fn start_or_ask(&mut self, spec: JobSpec) {
        if let JobSpec::Backup { steps, .. } = &spec {
            let mounted: Vec<Vec<Mounted>> = steps
                .iter()
                .map(|s| {
                    self.backend
                        .mounts_in_the_way(&s.source, s.opts.partitions.as_deref())
                })
                .collect();
            if mounted.iter().any(|m| !m.is_empty()) {
                self.waiting = Some(Waiting { spec, mounted });
                self.dialog = Some(Dialog::Unmount);
                return;
            }
        }
        self.start(spec);
    }

    /// One frame of the window.
    pub fn ui(&mut self, ctx: &egui::Context, system_dark: bool) {
        let p = Palette::of(self.dark.unwrap_or(system_dark));
        theme::apply(ctx, &p);
        self.pump();
        self.handle_close(ctx);

        let mut intent = None;
        let running = self.running();
        {
            let App {
                backend,
                disks,
                disk_error,
                page,
                backup,
                restore,
                check,
                mount,
                job,
                dialog,
                dark,
                elevate_error,
                reload,
                ..
            } = self;

            egui::TopBottomPanel::top("top")
                .frame(
                    egui::Frame::none()
                        .fill(p.card)
                        .stroke(egui::Stroke::new(1.0_f32, p.border))
                        .inner_margin(egui::Margin::symmetric(20.0, 0.0)),
                )
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.set_height(NAV_H);
                        name_and_version(ui, &p);
                        if backend.is_demo() {
                            widgets::badge(ui, &p, "DEMO");
                        }
                        ui.add_space(12.0);
                        ui.spacing_mut().item_spacing.x = 2.0;
                        for (pg, icon, de, en) in [
                            (Page::Backup, Icon::Backup, "Sichern", "Back up"),
                            (Page::Restore, Icon::Restore, "Wiederherstellen", "Restore"),
                            (Page::Check, Icon::Check, "Prüfen", "Check"),
                            (Page::Mount, Icon::Drive, "Als Laufwerk", "As a drive"),
                        ] {
                            if tab(ui, &p, icon, crate::i18n::tr(de, en), *page == pg) {
                                *page = pg;
                            }
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if mode_button(ui, &p) {
                                *dark = Some(!p.dark);
                            }
                        });
                    });
                });

            let job_running = job.as_ref().is_some_and(|j| !j.finished());
            if job_running {
                egui::TopBottomPanel::bottom("job")
                    .frame(
                        egui::Frame::none()
                            .fill(p.card)
                            .stroke(egui::Stroke::new(1.0_f32, p.border))
                            .inner_margin(egui::Margin::symmetric(20.0, 12.0)),
                    )
                    .show(ctx, |ui| {
                        if let Some(j) = job.as_mut() {
                            if job_view::progress(ui, &p, j) {
                                // Stopping a restore that writes needs a yes:
                                // the target is unusable afterwards.
                                if j.writes() {
                                    *dialog = Some(Dialog::StopRestore);
                                } else {
                                    j.cancel();
                                }
                            }
                        }
                    });
            }

            // The fixed line of the two pages with a start button; it stays
            // in view while the page above it scrolls. While a job runs, its
            // progress takes that place.
            let footer_page = matches!(*page, Page::Backup | Page::Restore);
            if footer_page && job.is_none() {
                egui::TopBottomPanel::bottom("footer")
                    .frame(
                        egui::Frame::none()
                            .fill(p.card)
                            .stroke(egui::Stroke::new(1.0_f32, p.border))
                            .inner_margin(egui::Margin::symmetric(20.0, 12.0)),
                    )
                    .show(ctx, |ui| {
                        let env = Env {
                            p,
                            backend,
                            disks,
                            disk_error: disk_error.as_deref(),
                            can_read: backend.can_read_disks(),
                            busy: running,
                            reloading: reload.is_some(),
                            elevate_error: elevate_error.as_deref(),
                        };
                        let found = match *page {
                            Page::Backup => backup.footer(ui, &env),
                            _ => restore.footer(ui, &env),
                        };
                        intent = found.or(intent.take());
                    });
            }

            egui::CentralPanel::default()
                .frame(
                    egui::Frame::none()
                        .fill(p.panel)
                        // The scroll bar takes the rest of the right margin.
                        .inner_margin(egui::Margin {
                            left: 20.0,
                            right: 6.0,
                            top: 16.0,
                            bottom: 0.0,
                        }),
                )
                .show(ctx, |ui| {
                    let env = Env {
                        p,
                        backend,
                        disks,
                        disk_error: disk_error.as_deref(),
                        can_read: backend.can_read_disks(),
                        busy: running,
                        reloading: reload.is_some(),
                        elevate_error: elevate_error.as_deref(),
                    };
                    // The same width with and without a scroll bar.
                    let width = ui.available_width() - theme::SCROLL_W;
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.set_max_width(width);
                            if let Some(j) = job.as_ref().filter(|j| j.finished()) {
                                if job_view::result(ui, &p, j, backend).clear {
                                    *job = None;
                                }
                                ui.add_space(END_SPACE);
                                return;
                            }
                            match *page {
                                Page::Backup => {
                                    intent = backup.ui(ui, &env).or(intent.take());
                                }
                                Page::Restore => {
                                    intent = restore.ui(ui, &env).or(intent.take());
                                }
                                Page::Check => {
                                    intent = check.ui(ui, &env).or(intent.take());
                                }
                                Page::Mount => intent = mount.ui(ui, &env).or(intent.take()),
                            }
                            ui.add_space(END_SPACE);
                        });
                });
        }

        if self.dialog.is_some() {
            self.dialog_ui(ctx);
        }
        if let Some(i) = intent {
            match i {
                Intent::Start(spec) => self.start_or_ask(*spec),
                Intent::Reload => {
                    if self.reload.is_none() && !self.running() {
                        let b = self.backend.clone();
                        self.reload = Some(Task::spawn(move || b.disks()));
                    }
                }
                Intent::Relaunch => {
                    if let Err(e) = self.backend.relaunch_elevated() {
                        self.elevate_error = Some(e);
                    } else {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
            }
        }
    }

    /// Show a new list of disks. A name like `HD2` may stand for another
    /// device than before, so nothing that was picked by name is carried over
    /// unless it is the same disk; a restore target never is.
    pub fn set_disks(&mut self, new: Vec<Disk>) {
        let old = std::mem::replace(&mut self.disks, new);
        self.disk_error = None;
        self.backup.disks_changed(&old, &self.disks);
        self.check.disks_changed(&old, &self.disks);
        self.restore.disks_changed();
    }

    /// Take in what the running job has reported.
    fn pump(&mut self) {
        if let Some(j) = self.job.as_mut() {
            j.pump();
        }
        if let Some(answer) = self.reload.as_ref().and_then(|t| t.poll()) {
            self.reload = None;
            match answer.and_then(|r| r) {
                Ok(d) => self.set_disks(d),
                Err(e) => {
                    self.set_disks(Vec::new());
                    self.disk_error = Some(e);
                }
            }
        }
        self.restore.pump(&self.backend);
        self.check.pump(&self.backend);
        self.mount.pump(&self.backend);
    }

    /// Closing the window while a job runs asks first. The window stays open
    /// until the job has stopped by itself or was stopped on purpose.
    fn handle_close(&mut self, ctx: &egui::Context) {
        let requested = ctx.input(|i| i.viewport().close_requested());
        if requested && self.running() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            if !self.closing {
                self.dialog = Some(Dialog::Close);
            }
        }
        if self.closing && !self.running() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if self.running() || self.reload.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
    }

    fn dialog_ui(&mut self, ctx: &egui::Context) {
        let Some(dialog) = self.dialog else { return };
        let p = Palette::of(self.dark.unwrap_or(ctx.style().visuals.dark_mode));
        let screen = ctx.screen_rect();
        egui::Area::new(egui::Id::new("dialog-dim"))
            .order(egui::Order::Middle)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                ui.painter().rect_filled(screen, Rounding::ZERO, p.dim);
                ui.allocate_rect(screen, egui::Sense::click_and_drag());
            });

        let (kind, phase) = self
            .job
            .as_ref()
            .map(|j| (j.kind, j.phase))
            .unwrap_or((Kind::Backup, None));
        let writes = matches!(phase, Some(Phase::Restore));
        let mut answer: Option<bool> = None;
        egui::Window::new("dialog")
            .title_bar(false)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .fixed_size([460.0, 0.0])
            .frame(
                egui::Frame::none()
                    .fill(p.card)
                    .rounding(Rounding::same(10.0))
                    .stroke(egui::Stroke::new(1.0_f32, p.border))
                    .inner_margin(egui::Margin::same(18.0)),
            )
            .show(ctx, |ui| {
                let (title, body, yes, no) = match dialog {
                    Dialog::Unmount => unmount_question(self.waiting.as_ref()),
                    Dialog::Close => (
                        crate::i18n::tr("Vorgang läuft", "A job is running"),
                        match kind {
                            Kind::Backup => crate::i18n::tr(
                                "Beim Schließen wird die Sicherung abgebrochen. Das unvollständige Abbild wird entfernt. Ein bereits geschriebenes, aber noch nicht geprüftes Abbild bleibt.",
                                "Closing stops the backup. The partial image is removed. An image that is already written but not yet checked stays.",
                            ),
                            Kind::Restore if writes => crate::i18n::tr(
                                "Die Wiederherstellung schreibt gerade auf das Ziel. Wird sie abgebrochen, ist das Ziel danach unbrauchbar und muss erneut wiederhergestellt werden.",
                                "The restore is writing to the target now. If it is stopped, the target is unusable afterwards and has to be restored again.",
                            ),
                            Kind::Restore => crate::i18n::tr(
                                "Die Prüfung des Abbilds läuft. Das Ziel ist noch unverändert; beim Abbruch bleibt es so.",
                                "The image is being checked. The target is still unchanged, and stays so if this is stopped.",
                            ),
                            _ => crate::i18n::tr(
                                "Der Vorgang wird abgebrochen. Nichts am Quellmedium wird verändert.",
                                "The job is stopped. The source is not changed.",
                            ),
                        }
                        .into(),
                        Some(crate::i18n::tr("Abbrechen und schließen", "Stop and close")),
                        crate::i18n::tr("Weiterarbeiten", "Keep working"),
                    ),
                    Dialog::StopRestore => (
                        crate::i18n::tr("Wiederherstellung abbrechen?", "Stop the restore?"),
                        if writes {
                            crate::i18n::tr(
                                "Das Ziel ist danach unbrauchbar und muss erneut wiederhergestellt werden.",
                                "The target is unusable afterwards and has to be restored again.",
                            )
                        } else {
                            crate::i18n::tr(
                                "Das Ziel bleibt unverändert.",
                                "The target stays unchanged.",
                            )
                        }
                        .into(),
                        Some(crate::i18n::tr("Abbrechen", "Stop")),
                        crate::i18n::tr("Weiter", "Continue"),
                    ),
                };
                ui.label(bold(title, 16.0));
                ui.add_space(6.0);
                ui.add(egui::Label::new(body).wrap());
                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if yes.is_some_and(|yes| widgets::primary(ui, &p, yes, true)) {
                            answer = Some(true);
                        }
                        if ui.button(no).clicked() {
                            answer = Some(false);
                        }
                    });
                });
            });
        if dialog == Dialog::Unmount {
            if let Some(yes) = answer {
                self.dialog = None;
                if let Some(waiting) = self.waiting.take().filter(|_| yes) {
                    let spec = waiting.agreed();
                    self.start(spec);
                }
            }
            return;
        }
        match answer {
            Some(true) => {
                if let Some(j) = self.job.as_mut() {
                    j.cancel();
                }
                self.dialog = None;
                if dialog == Dialog::Close {
                    self.closing = true;
                }
            }
            Some(false) => self.dialog = None,
            None => {}
        }
    }
}

/// A mounted drive for people: name, device and where it is.
fn drive_line(m: &Mounted) -> String {
    let at = crate::i18n::tr("unter", "at");
    match &m.label {
        Some(l) => format!("{l} ({}) {at} {}", m.device, m.at),
        None => format!("{} {at} {}", m.device, m.at),
    }
}

/// Title, text and buttons of the question about unmounting.
fn unmount_question(
    waiting: Option<&Waiting>,
) -> (&'static str, String, Option<&'static str>, &'static str) {
    use crate::i18n::tr;
    let title = tr("Eingehängte Laufwerke", "Mounted drives");
    if let Some(why) = waiting.and_then(Waiting::refusal) {
        return (title, why, None, tr("Schließen", "Close"));
    }
    let list: Vec<String> = waiting
        .map(Waiting::all)
        .unwrap_or_default()
        .iter()
        .map(|m| format!("•  {}", drive_line(m)))
        .collect();
    let body = format!(
        "{}\n\n{}\n\n{}",
        tr(
            "Zum Sichern müssen diese Laufwerke ausgehängt werden. Jetzt aushängen?",
            "These drives have to be unmounted to be backed up. Unmount them now?",
        ),
        list.join("\n"),
        tr(
            "Sobald das Abbild geschrieben ist, hängt dsnap sie wieder ein. Schließen Sie vorher Programme und Fenster, die Dateien darauf offen haben.",
            "dsnap mounts them again once the image is written. First close programs and windows that have files open there.",
        ),
    );
    (
        title,
        body,
        Some(tr("Aushängen und sichern", "Unmount and back up")),
        tr("Abbrechen", "Cancel"),
    )
}

/// Room below the last thing on a page, so that it does not end at the panel
/// under it.
const END_SPACE: f32 = 28.0;

/// Height of the line with the pages.
const NAV_H: f32 = 48.0;

/// The name of the program, with the version above it.
fn name_and_version(ui: &mut egui::Ui, p: &Palette) {
    let version = concat!("v", env!("CARGO_PKG_VERSION"));
    let font = egui::FontId::proportional(10.5);
    let small = ui.painter().layout_no_wrap(version.into(), font, p.weak);
    let name = ui
        .painter()
        .layout_no_wrap("dsnap".into(), theme::bold_font(18.0), p.text);
    let width = name.size().x.max(small.size().x);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(width, NAV_H), egui::Sense::hover());
    let both = format!("dsnap {version}");
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, true, &both));
    // The two lines sit closer than their boxes would.
    let tight = 3.0;
    let top = rect.center().y - (small.size().y + name.size().y - tight) / 2.0;
    let below = egui::pos2(rect.left(), top + small.size().y - tight);
    ui.painter()
        .galley(egui::pos2(rect.left(), top), small, p.weak);
    ui.painter().galley(below, name, p.text);
}

/// The name of a page in the top line; the current one is underlined.
fn tab(ui: &mut egui::Ui, p: &Palette, icon: Icon, text: &str, on: bool) -> bool {
    let font = if on {
        theme::bold_font(13.5)
    } else {
        egui::FontId::proportional(13.5)
    };
    let galley = ui.painter().layout_no_wrap(text.into(), font, p.text);
    let size = egui::vec2(galley.size().x + 44.0, NAV_H);
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
    let kind = egui::WidgetType::SelectableLabel;
    resp.widget_info(|| egui::WidgetInfo::selected(kind, true, on, text));
    let color = if on || resp.hovered() {
        p.accent
    } else {
        p.weak
    };
    let painter = ui.painter();
    let c = egui::pos2(rect.left() + 18.0, rect.center().y);
    widgets::icon(painter, icon, c, color);
    let at = egui::pos2(rect.left() + 34.0, rect.center().y - galley.size().y / 2.0);
    let ink = if on { p.accent } else { p.text };
    painter.galley_with_override_text_color(at, galley, ink);
    if on {
        let bar = egui::Rect::from_min_max(
            egui::pos2(rect.left() + 8.0, rect.bottom() - 3.0),
            egui::pos2(rect.right() - 8.0, rect.bottom()),
        );
        painter.rect_filled(bar, Rounding::same(1.5), p.accent);
    }
    if resp.has_focus() {
        widgets::focus_ring(painter, rect.shrink(6.0), p.accent);
    }
    resp.clicked()
}

/// Switches between light and dark.
fn mode_button(ui: &mut egui::Ui, p: &Palette) -> bool {
    let text = if p.dark {
        crate::i18n::tr("Helle Ansicht", "Light mode")
    } else {
        crate::i18n::tr("Dunkle Ansicht", "Dark mode")
    };
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(32.0, 32.0), egui::Sense::click());
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, text));
    if resp.hovered() {
        ui.painter()
            .rect_filled(rect, Rounding::same(6.0), p.accent_soft);
    }
    widgets::icon(ui.painter(), Icon::Mode, rect.center(), p.text);
    if resp.has_focus() {
        widgets::focus_ring(ui.painter(), rect.shrink(3.0), p.accent);
    }
    resp.on_hover_text(text).clicked()
}

/// Reads the disks again. Off while a job works on them.
pub fn reload_button(ui: &mut egui::Ui, env: &Env) -> bool {
    let text = if env.reloading {
        crate::i18n::tr("Wird gelesen …", "Reading …")
    } else {
        crate::i18n::tr("Neu einlesen", "Read again")
    };
    let button = egui::Button::new(text).min_size(egui::vec2(0.0, theme::CONTROL_H));
    ui.add_enabled(!env.busy && !env.reloading, button)
        .on_hover_text(crate::i18n::tr(
            "Liste der Festplatten neu einlesen, zum Beispiel nach dem Anstecken",
            "Read the list of disks again, for example after plugging one in",
        ))
        .clicked()
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let system_dark = ctx.style().visuals.dark_mode;
        self.ui(ctx, system_dark);
    }
}

/// Darkens the window behind a dialog and swallows clicks there.
pub fn dim(ctx: &egui::Context, p: &Palette) {
    let screen = ctx.screen_rect();
    egui::Area::new(egui::Id::new("dialog-dim"))
        .order(egui::Order::Middle)
        .fixed_pos(screen.min)
        .show(ctx, |ui| {
            ui.painter().rect_filled(screen, Rounding::ZERO, p.dim);
            ui.allocate_rect(screen, egui::Sense::click_and_drag());
        });
}

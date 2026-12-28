//! Small pieces shared by the pages: notices, badges, buttons, icons.

use crate::backend::Backend;
use crate::i18n::tr;
use crate::ui::theme::{self, bold, Palette, CONTROL_H};
use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, Rounding, Sense, Stroke, Ui};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Info,
    Warn,
    Error,
    Ok,
}

impl Tone {
    pub fn colors(self, p: &Palette) -> (Color32, Color32) {
        match self {
            Tone::Info => (p.accent, p.accent_soft),
            Tone::Warn => (p.warn, p.warn_bg),
            Tone::Error => (p.error, p.error_bg),
            Tone::Ok => (p.ok, p.ok_bg),
        }
    }
}

/// A box with a tinted background, for a warning or a result. The body is
/// drawn by `add`.
pub fn notice(ui: &mut Ui, p: &Palette, tone: Tone, add: impl FnOnce(&mut Ui)) {
    let (fg, bg) = tone.colors(p);
    egui::Frame::none()
        .fill(bg)
        .rounding(Rounding::same(8.0))
        .inner_margin(egui::Margin::symmetric(12.0, 8.0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.visuals_mut().override_text_color = Some(fg);
            add(ui);
        });
}

pub fn notice_text(ui: &mut Ui, p: &Palette, tone: Tone, text: &str) {
    notice(ui, p, tone, |ui| {
        ui.add(egui::Label::new(egui::RichText::new(text).size(13.0)).wrap());
    });
}

/// A notice with a button that does something about it, on its right.
pub fn notice_action(ui: &mut Ui, p: &Palette, tone: Tone, text: &str, button: &str) -> bool {
    let mut clicked = false;
    notice(ui, p, tone, |ui| {
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                clicked = secondary(ui, button);
                ui.add_space(8.0);
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.add(egui::Label::new(egui::RichText::new(text).size(13.0)).wrap());
                });
            });
        });
    });
    clicked
}

/// Says that rights are missing and offers to restart with them.
pub fn needs_admin(ui: &mut Ui, p: &Palette, text: &str) -> bool {
    let clicked = notice_action(
        ui,
        p,
        Tone::Warn,
        text,
        tr("Als Administrator neu starten", "Restart as administrator"),
    );
    ui.add_space(4.0);
    clicked
}

/// A card: white (or dark grey) box with a border and padding, as wide as the
/// page.
pub fn card(ui: &mut Ui, p: &Palette, add: impl FnOnce(&mut Ui)) {
    egui::Frame::none()
        .fill(p.card)
        .rounding(Rounding::same(CARD_ROUND))
        .stroke(Stroke::new(1.0_f32, p.border))
        .inner_margin(egui::Margin::same(14.0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui);
        });
}

/// Corner radius of cards.
pub const CARD_ROUND: f32 = 10.0;

/// The title of a page and one line on what it does. `side` draws on the right.
pub fn page_title(ui: &mut Ui, p: &Palette, title: &str, sub: &str, side: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        ui.label(bold(title, 20.0));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), side);
    });
    ui.add(egui::Label::new(egui::RichText::new(sub).size(13.0).color(p.weak)).wrap());
    ui.add_space(8.0);
}

/// The heading of a part of a page. `side` draws on the right.
pub fn section(ui: &mut Ui, text: &str, side: impl FnOnce(&mut Ui)) {
    ui.add_space(10.0);
    ui.horizontal(|ui| {
        ui.label(bold(text, 15.0));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), side);
    });
}

pub fn subtle(ui: &mut Ui, p: &Palette, text: &str) {
    ui.add(egui::Label::new(egui::RichText::new(text).size(12.0).color(p.weak)).wrap());
}

/// One line of small text, cut where the room ends; whole on hover.
pub fn subtle_line(ui: &mut Ui, p: &Palette, text: &str) {
    ui.add(egui::Label::new(egui::RichText::new(text).size(12.0).color(p.weak)).truncate());
}

pub fn badge(ui: &mut Ui, p: &Palette, text: &str) {
    let font = FontId::proportional(11.0);
    let galley = ui.painter().layout_no_wrap(text.into(), font, p.weak);
    let (rect, _) = ui.allocate_exact_size(galley.size() + egui::vec2(12.0, 4.0), Sense::hover());
    ui.painter().rect_filled(rect, Rounding::same(4.0), p.part);
    ui.painter()
        .galley(rect.center() - galley.size() / 2.0, galley, p.weak);
}

/// The button that starts something. Greyed out, not hidden, when it cannot.
pub fn primary(ui: &mut Ui, p: &Palette, text: &str, enabled: bool) -> bool {
    let (fg, bg) = if enabled {
        (p.on_accent, p.accent)
    } else {
        (p.disabled_text, p.disabled)
    };
    let button = egui::Button::new(bold(text, 14.0).color(fg))
        .fill(bg)
        .stroke(Stroke::NONE)
        .min_size(egui::vec2(120.0, 36.0));
    ui.add_enabled(enabled, button).clicked()
}

pub fn secondary(ui: &mut Ui, text: &str) -> bool {
    ui.add(egui::Button::new(text).min_size(egui::vec2(0.0, CONTROL_H)))
        .clicked()
}

/// A line to type into, as tall as the buttons beside it.
pub fn field(text: &mut String) -> egui::TextEdit<'_> {
    egui::TextEdit::singleline(text).margin(egui::Margin::symmetric(8.0, 6.0))
}

/// Width of the column of labels in forms.
const LABEL_W: f32 = 118.0;

/// One line of a form: the label in its column, then the rest.
pub fn form_row(ui: &mut Ui, p: &Palette, label: &str, add: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        label_column(ui, p, label);
        add(ui);
    });
}

/// Small text below a line of a form, under what it explains.
pub fn form_note(ui: &mut Ui, p: &Palette, text: &str) {
    ui.scope(|ui| {
        ui.spacing_mut().interact_size.y = 14.0;
        ui.horizontal(|ui| {
            ui.add_space(LABEL_W + ui.spacing().item_spacing.x);
            subtle_line(ui, p, text);
        });
    });
}

/// Several lines of a form that belong to one label.
pub fn form_block(ui: &mut Ui, p: &Palette, label: &str, add: impl FnOnce(&mut Ui)) {
    ui.horizontal_top(|ui| {
        label_column(ui, p, label);
        ui.vertical(add);
    });
}

fn label_column(ui: &mut Ui, p: &Palette, label: &str) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(LABEL_W, CONTROL_H), Sense::hover());
    let font = FontId::proportional(13.0);
    let text = elide(ui, label, &font, LABEL_W);
    ui.painter()
        .text(rect.left_center(), Align2::LEFT_CENTER, text, font, p.weak);
}

/// A path to type or to choose: field over the whole width, button on the
/// right. Returns whether the button was pressed.
pub fn path_row(
    ui: &mut Ui,
    p: &Palette,
    label: &str,
    text: &mut String,
    hint: &str,
    button: &str,
) -> bool {
    let mut clicked = false;
    form_row(ui, p, label, |ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            clicked = secondary(ui, button);
            let w = ui.available_width();
            ui.add(field(text).desired_width(w).hint_text(hint));
        });
    });
    clicked
}

/// A password, with a tick to show it.
pub fn password_row(ui: &mut Ui, p: &Palette, text: &mut String, show: &mut bool, hint: &str) {
    form_row(ui, p, tr("Passwort", "Password"), |ui| {
        ui.add(
            field(text)
                .password(!*show)
                .desired_width(220.0)
                .hint_text(hint),
        );
        checkbox(ui, p, show, tr("anzeigen", "show"));
    });
}

/// What it takes to open an image. Used where one is only read.
pub struct ImageForm<'a> {
    pub image: &'a mut String,
    pub parent: &'a mut String,
    pub password: &'a mut String,
    pub show: &'a mut bool,
    /// Images of Drive Snapshot can be given too: nothing is done with them
    /// but looking into them.
    pub sna: bool,
}

pub fn image_form(ui: &mut Ui, p: &Palette, backend: &Arc<dyn Backend>, f: ImageForm) {
    let browse = tr("Datei wählen …", "Choose file …");
    for (label, text, hint) in [
        (
            tr("Abbild", "Image"),
            f.image,
            if f.sna {
                tr(
                    "Pfad zu einem .dsna- oder .sna-Abbild",
                    "path to a .dsna or .sna image",
                )
            } else {
                tr("Pfad zu einem .dsna-Abbild", "path to a .dsna image")
            },
        ),
        (
            tr("Vorgänger", "Parent"),
            f.parent,
            tr(
                "nur bei differenziellen Abbildern",
                "only for differential images",
            ),
        ),
    ] {
        if path_row(ui, p, label, text, hint, browse) {
            let picked = if f.sna {
                backend.pick_browsable()
            } else {
                backend.pick_image(false, "")
            };
            if let Some(file) = picked {
                *text = file.to_string_lossy().into_owned();
            }
        }
    }
    password_row(
        ui,
        p,
        f.password,
        f.show,
        tr("nur bei verschlüsselten", "only for encrypted ones"),
    );
}

/// What a tick box or a round choice shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tick {
    Off,
    On,
    /// Some of what it stands for.
    Part,
}

/// Side length of a tick box.
pub const TICK: f32 = 16.0;

/// The box (or circle) alone, without text.
pub fn paint_tick(
    painter: &egui::Painter,
    p: &Palette,
    center: Pos2,
    tick: Tick,
    round: bool,
    hot: bool,
) {
    let rect = Rect::from_center_size(center, egui::vec2(TICK, TICK));
    let rounding = Rounding::same(if round { TICK / 2.0 } else { 4.0 });
    let line = if hot { p.accent } else { p.control };
    if tick == Tick::Off {
        painter.rect(
            rect.shrink(0.5),
            rounding,
            p.card,
            Stroke::new(1.0_f32, line),
        );
        return;
    }
    painter.rect_filled(rect, rounding, p.accent);
    if tick == Tick::Part {
        let half = egui::vec2(4.0, 0.0);
        let stroke = Stroke::new(2.0_f32, p.on_accent);
        painter.line_segment([center - half, center + half], stroke);
    } else if round {
        painter.circle_filled(center, 3.0, p.on_accent);
    } else {
        check_mark(painter, center, 11.0, p.on_accent);
    }
}

fn choice(ui: &mut Ui, p: &Palette, on: bool, round: bool, text: &str) -> egui::Response {
    let wrap = (ui.available_width() - TICK - 8.0).max(60.0);
    let font = FontId::proportional(13.0);
    let galley = ui.painter().layout(text.into(), font, p.text, wrap);
    let size = egui::vec2(
        TICK + 8.0 + galley.size().x,
        galley.size().y.max(20.0) + 4.0,
    );
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let kind = if round {
        egui::WidgetType::RadioButton
    } else {
        egui::WidgetType::Checkbox
    };
    resp.widget_info(|| egui::WidgetInfo::selected(kind, ui.is_enabled(), on, text));
    let center = Pos2::new(rect.left() + TICK / 2.0, rect.top() + 12.0);
    let tick = if on { Tick::On } else { Tick::Off };
    paint_tick(ui.painter(), p, center, tick, round, resp.hovered());
    let at = Pos2::new(
        rect.left() + TICK + 8.0,
        rect.center().y - galley.size().y / 2.0,
    );
    ui.painter().galley(at, galley, p.text);
    if resp.has_focus() {
        focus_ring(ui.painter(), rect, p.accent);
    }
    resp
}

pub fn checkbox(ui: &mut Ui, p: &Palette, on: &mut bool, text: &str) -> egui::Response {
    let resp = choice(ui, p, *on, false, text);
    if resp.clicked() {
        *on = !*on;
    }
    resp
}

/// One of several choices. Returns whether it was picked now.
pub fn radio(ui: &mut Ui, p: &Palette, on: bool, text: &str) -> bool {
    choice(ui, p, on, true, text).clicked()
}

/// A line in a list to choose from: a name, what is known about it, and tags
/// on the right.
pub fn list_row(
    ui: &mut Ui,
    p: &Palette,
    selected: bool,
    title: &str,
    sub: &str,
    tags: &[&str],
) -> bool {
    let size = egui::vec2(ui.available_width(), 44.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    resp.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, true, selected, title)
    });
    let painter = ui.painter();
    let fill = if selected {
        p.accent_soft
    } else if resp.hovered() {
        p.part
    } else {
        Color32::TRANSPARENT
    };
    painter.rect_filled(rect, Rounding::same(6.0), fill);
    let mid = Pos2::new(rect.left() + 10.0 + TICK / 2.0, rect.center().y);
    let tick = if selected { Tick::On } else { Tick::Off };
    paint_tick(painter, p, mid, tick, true, resp.hovered());

    let mut right = rect.right() - 10.0;
    for t in tags.iter().rev() {
        let font = FontId::proportional(11.0);
        let galley = painter.layout_no_wrap(t.to_string(), font, p.weak);
        let size = galley.size() + egui::vec2(12.0, 4.0);
        let r = Rect::from_min_size(
            Pos2::new(right - size.x, rect.center().y - size.y / 2.0),
            size,
        );
        painter.rect(
            r,
            Rounding::same(4.0),
            p.card,
            Stroke::new(1.0_f32, p.border),
        );
        painter.galley(r.center() - galley.size() / 2.0, galley, p.weak);
        right = r.left() - 6.0;
    }
    let left = rect.left() + 10.0 + TICK + 10.0;
    let room = (right - left - 6.0).max(0.0);
    let (f1, f2) = (theme::bold_font(13.0), FontId::proportional(12.0));
    let title = elide(ui, title, &f1, room);
    let sub = elide(ui, sub, &f2, room);
    painter.text(
        Pos2::new(left, rect.top() + 5.0),
        Align2::LEFT_TOP,
        title,
        f1,
        p.text,
    );
    painter.text(
        Pos2::new(left, rect.top() + 23.0),
        Align2::LEFT_TOP,
        sub,
        f2,
        p.weak,
    );
    if resp.has_focus() {
        focus_ring(painter, rect.shrink(3.0), p.accent);
    }
    resp.clicked()
}

/// The line that opens and closes a part of the page, with what is set in it
/// while it is closed.
pub fn fold(ui: &mut Ui, p: &Palette, open: &mut bool, title: &str, summary: &str) {
    let size = egui::vec2(ui.available_width(), CONTROL_H - 4.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    resp.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::CollapsingHeader, true, *open, title)
    });
    let c = Pos2::new(rect.left() + 6.0, rect.center().y);
    let stroke = Stroke::new(1.6_f32, if resp.hovered() { p.accent } else { p.weak });
    let tips = if *open {
        [(-4.0, -2.0), (0.0, 2.0), (4.0, -2.0)]
    } else {
        [(-2.0, -4.0), (2.0, 0.0), (-2.0, 4.0)]
    };
    let at = tips.map(|(x, y)| c + egui::vec2(x, y));
    ui.painter().line_segment([at[0], at[1]], stroke);
    ui.painter().line_segment([at[1], at[2]], stroke);
    let title_rect = ui.painter().text(
        Pos2::new(rect.left() + 20.0, rect.center().y),
        Align2::LEFT_CENTER,
        title,
        theme::bold_font(14.0),
        p.text,
    );
    if !*open {
        let font = FontId::proportional(12.0);
        let room = rect.right() - title_rect.right() - 16.0;
        let text = elide(ui, summary, &font, room);
        ui.painter().text(
            rect.right_center(),
            Align2::RIGHT_CENTER,
            text,
            font,
            p.weak,
        );
    }
    if resp.has_focus() {
        focus_ring(ui.painter(), rect, p.accent);
    }
    if resp.clicked() {
        *open = !*open;
    }
}

/// What the pages and buttons are marked with. Drawn with lines, because the
/// symbol fonts of Windows are missing on Linux and on the rescue medium.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    Backup,
    Restore,
    Check,
    Drive,
    Mode,
}

pub fn icon(painter: &egui::Painter, icon: Icon, c: Pos2, color: Color32) {
    let s = Stroke::new(1.6_f32, color);
    let line = |pts: &[(f32, f32)]| {
        for w in pts.windows(2) {
            painter.line_segment(
                [
                    c + egui::vec2(w[0].0, w[0].1),
                    c + egui::vec2(w[1].0, w[1].1),
                ],
                s,
            );
        }
    };
    let tray = [(-7.0, 2.0), (-7.0, 7.0), (7.0, 7.0), (7.0, 2.0)];
    match icon {
        Icon::Backup => {
            line(&tray);
            line(&[(0.0, -7.0), (0.0, 3.0)]);
            line(&[(-4.0, -1.0), (0.0, 3.0), (4.0, -1.0)]);
        }
        Icon::Restore => {
            line(&tray);
            line(&[(0.0, 3.0), (0.0, -7.0)]);
            line(&[(-4.0, -3.0), (0.0, -7.0), (4.0, -3.0)]);
        }
        Icon::Check => {
            painter.circle_stroke(c, 7.5, s);
            line(&[(-3.5, 0.2), (-1.0, 2.8), (3.6, -2.6)]);
        }
        Icon::Drive => {
            let r = Rect::from_center_size(c, egui::vec2(16.0, 10.0));
            painter.rect_stroke(r, Rounding::same(2.5), s);
            line(&[(-4.5, 1.5), (1.0, 1.5)]);
            painter.circle_filled(c + egui::vec2(4.5, 1.5), 1.2, color);
        }
        Icon::Mode => {
            painter.circle_stroke(c, 6.5, s);
            // The right half filled: light and dark.
            let half: Vec<Pos2> = (0..=16)
                .map(|i| {
                    let a = -std::f32::consts::FRAC_PI_2 + std::f32::consts::PI * i as f32 / 16.0;
                    c + egui::vec2(a.cos(), a.sin()) * 6.5
                })
                .collect();
            painter.add(egui::Shape::convex_polygon(half, color, Stroke::NONE));
        }
    }
}

/// A check mark drawn with lines, so that it does not depend on a font.
pub fn check_mark(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let s = size / 2.0;
    let stroke = Stroke::new((size / 7.0).max(1.5), color);
    painter.line_segment(
        [
            center + egui::vec2(-0.55 * s, 0.02 * s),
            center + egui::vec2(-0.12 * s, 0.45 * s),
        ],
        stroke,
    );
    painter.line_segment(
        [
            center + egui::vec2(-0.12 * s, 0.45 * s),
            center + egui::vec2(0.6 * s, -0.5 * s),
        ],
        stroke,
    );
}

/// A padlock: shackle above, body below. `center` is the middle of the lock.
pub fn lock_icon(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let body = Rect::from_center_size(
        center + egui::vec2(0.0, size * 0.18),
        egui::vec2(size * 0.8, size * 0.6),
    );
    painter.rect_filled(body, Rounding::same(1.5), color);
    let shackle = Rect::from_center_size(
        center + egui::vec2(0.0, -size * 0.12),
        egui::vec2(size * 0.5, size * 0.6),
    );
    painter.rect_stroke(
        shackle,
        Rounding::same(size * 0.25),
        Stroke::new(1.6_f32, color),
    );
}

/// Text cut to `max` points, with an ellipsis when it had to be cut.
pub fn elide(ui: &Ui, text: &str, font: &FontId, max: f32) -> String {
    let width = |s: &str| {
        ui.fonts(|f| {
            f.layout_no_wrap(s.to_string(), font.clone(), Color32::WHITE)
                .size()
                .x
        })
    };
    if width(text) <= max {
        return text.to_string();
    }
    let mut chars: Vec<char> = text.chars().collect();
    while !chars.is_empty() {
        chars.pop();
        let cand: String = chars.iter().collect::<String>() + "…";
        if width(&cand) <= max {
            return cand;
        }
    }
    String::new()
}

/// Keyboard activation of a focused widget: Space or Enter.
pub fn key_activated(ui: &Ui, has_focus: bool) -> bool {
    has_focus && ui.input(|i| i.key_pressed(egui::Key::Space) || i.key_pressed(egui::Key::Enter))
}

/// A focus ring around a widget, drawn by hand so that it is visible on
/// every background.
pub fn focus_ring(painter: &egui::Painter, rect: Rect, color: Color32) {
    painter.rect_stroke(
        rect.expand(3.0),
        Rounding::same(6.0),
        Stroke::new(2.0_f32, color),
    );
}

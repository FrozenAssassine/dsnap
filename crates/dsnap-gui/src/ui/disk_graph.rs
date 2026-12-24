//! A disk drawn as one card: its name on top, below it its partitions side by
//! side, as wide as they are large. Used by the backup page for the source and
//! by the restore page for the image and for the target.

use crate::i18n::tr;
use crate::model::boxes;
use crate::ui::theme::{bold_font, mix, Palette};
use crate::ui::widgets::{
    elide, focus_ring, key_activated, lock_icon, paint_tick, Tick, CARD_ROUND, TICK,
};
use eframe::egui::{
    self, Align2, Color32, FontId, Painter, Pos2, Rect, Response, Rounding, Sense, Stroke, Ui,
};

const PAD: f32 = 12.0;
/// The lines with the name of the disk.
const HEAD_H: f32 = 36.0;
/// The partitions.
const BOX_H: f32 = 66.0;
/// The coloured edge on top of a partition.
const EDGE_H: f32 = 5.0;
/// How full it is.
const BAR_H: f32 = 8.0;
/// Between the name and the partitions.
const HEAD_GAP: f32 = 16.0;
const BOX_GAP: f32 = 4.0;
/// No box is drawn narrower than this, even if its partition is tiny. The
/// EFI partition of a 2 TB disk is 0.005 % of the row.
const BOX_MIN: f32 = 92.0;
/// A box narrower than this has no room for a tick beside its name.
const TICK_ROOM: f32 = 70.0;
/// The unallocated space between partitions is drawn when it is at least this.
pub const GAP_MIN: u64 = 8 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Can be clicked, not picked.
    Off,
    /// Picked: a border, a tick and a tint, not only a colour.
    On,
    /// Only shown: there is nothing to click.
    Plain,
    /// Cannot be picked; `reason` says why.
    Disabled,
    /// Not in the image: only the table knows it.
    Absent,
}

/// What a partition is for. Each has its colour, so that they can be told
/// apart at a glance; the words are in the box as well.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sort {
    Files,
    /// Needed to start the computer: EFI, MSR, BIOS boot.
    Start,
    Recovery,
    Linux,
    Other,
}

impl Sort {
    /// From the type the partition table gives.
    pub fn of(type_name: &str) -> Self {
        let is = |start: &str| type_name.starts_with(start);
        if is("EFI") || is("Microsoft reserved") || is("BIOS boot") {
            Sort::Start
        } else if is("Windows recovery") {
            Sort::Recovery
        } else if is("Linux") {
            Sort::Linux
        } else if is("Windows") || is("NTFS") || is("FAT") || is("LDM") {
            Sort::Files
        } else {
            Sort::Other
        }
    }
}

/// One box. Gaps are boxes that cannot be clicked.
#[derive(Debug, Clone)]
pub struct Cell {
    pub title: String,
    /// The line below the title, from the most detailed to the shortest: the
    /// first that fits is shown.
    pub lines: Vec<String>,
    /// Share of the box that is in use, when known.
    pub used: Option<f32>,
    pub locked: bool,
    pub size: u64,
    pub state: State,
    pub gap: bool,
    pub sort: Sort,
    pub reason: Option<String>,
    pub hover: Vec<String>,
}

impl Cell {
    pub fn gap(len: u64) -> Self {
        let size = crate::fmt::bytes(len);
        Cell {
            title: tr("Frei", "Free").into(),
            hover: vec![format!("{} {size}", tr("Nicht belegt:", "Unallocated:"))],
            lines: vec![size],
            used: None,
            locked: false,
            size: len,
            state: State::Plain,
            gap: true,
            sort: Sort::Other,
            reason: None,
        }
    }
}

/// The head of a disk, and what a click on it does.
#[derive(Debug, Clone)]
pub struct Card {
    pub title: String,
    pub line: String,
    pub badges: Vec<String>,
    pub state: State,
    /// Some of the partitions are picked, not the disk.
    pub partly: bool,
    /// The words beside the tick on the right.
    pub action: &'static str,
    /// One disk of several, not any number of them: a round tick.
    pub single: bool,
    pub reason: Option<String>,
    pub hover: Vec<String>,
}

impl Card {
    /// A disk to look at.
    pub fn plain(title: String, line: String) -> Self {
        Card {
            title,
            line,
            badges: Vec::new(),
            state: State::Plain,
            partly: false,
            action: "",
            single: false,
            reason: None,
            hover: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    Card,
    Cell(usize),
}

fn can_click(state: State) -> bool {
    matches!(state, State::Off | State::On)
}

/// Draw one disk. Returns what was clicked or activated from the keyboard.
pub fn row(ui: &mut Ui, p: &Palette, card: &Card, cells: &[Cell]) -> Option<Hit> {
    let mut hit = None;
    let h = PAD + HEAD_H + HEAD_GAP + BOX_H + PAD;
    let (outer, frame) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), h), Sense::hover());
    let picked = card.state == State::On;
    let line = if picked { p.accent } else { p.border };
    ui.painter().rect(
        outer.shrink(0.5),
        Rounding::same(CARD_ROUND),
        p.card,
        Stroke::new(1.0_f32, line),
    );
    // The head stands on a light blue ground, so that one disk is easily told
    // from the next.
    let mut ground = outer.shrink(1.0);
    ground.set_height(PAD + HEAD_H + HEAD_GAP / 2.0 - 2.0);
    let top = Rounding {
        nw: CARD_ROUND - 1.0,
        ne: CARD_ROUND - 1.0,
        ..Rounding::ZERO
    };
    let tint = match card.state {
        State::Disabled => p.gap,
        State::On => mix(p.card, p.accent, 0.24),
        _ => mix(p.card, p.accent, 0.14),
    };
    ui.painter().rect_filled(ground, top, tint);
    let inner = outer.shrink(PAD);

    let head = Rect::from_min_size(inner.min, egui::vec2(inner.width(), HEAD_H));
    let resp = sensed(ui, head, frame.id.with("head"), card.state, &card.title);
    paint_head(ui, p, head, card, &resp);
    if can_click(card.state) && (resp.clicked() || key_activated(ui, resp.has_focus())) {
        hit = Some(Hit::Card);
    }
    explain(resp, p, &card.hover, card.reason.as_deref());

    let sizes: Vec<u64> = cells.iter().map(|c| c.size.max(1)).collect();
    let room = inner.width() - BOX_GAP * cells.len().saturating_sub(1) as f32;
    let mut x = inner.left();
    let top = head.bottom() + HEAD_GAP;
    for (i, w) in boxes::widths(&sizes, room, BOX_MIN).into_iter().enumerate() {
        let cell = &cells[i];
        let rect = Rect::from_min_size(Pos2::new(x, top), egui::vec2(w, BOX_H));
        x += w + BOX_GAP;
        let resp = sensed(ui, rect, frame.id.with(i), cell.state, &cell.title);
        paint_cell(ui, p, rect, cell, card.single, &resp);
        if can_click(cell.state) && (resp.clicked() || key_activated(ui, resp.has_focus())) {
            hit = Some(Hit::Cell(i));
        }
        explain(resp, p, &cell.hover, cell.reason.as_deref());
    }
    ui.add_space(4.0);
    hit
}

/// A part of the card that answers to the pointer; to the keyboard only if
/// there is something to pick.
fn sensed(ui: &Ui, rect: Rect, id: egui::Id, state: State, name: &str) -> Response {
    let on = can_click(state);
    let sense = if on { Sense::click() } else { Sense::hover() };
    let resp = ui.interact(rect, id, sense);
    if on {
        let kind = egui::WidgetType::Checkbox;
        resp.widget_info(|| egui::WidgetInfo::selected(kind, true, state == State::On, name));
        return resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    }
    resp
}

fn explain(resp: Response, p: &Palette, lines: &[String], reason: Option<&str>) {
    if lines.is_empty() && reason.is_none() {
        return;
    }
    resp.on_hover_ui(|ui| {
        for l in lines {
            ui.label(l);
        }
        if let Some(r) = reason {
            ui.colored_label(p.warn, r);
        }
    });
}

fn width(ui: &Ui, text: &str, font: &FontId) -> f32 {
    ui.painter()
        .layout_no_wrap(text.into(), font.clone(), Color32::WHITE)
        .size()
        .x
}

fn paint_head(ui: &Ui, p: &Palette, rect: Rect, card: &Card, resp: &Response) {
    let painter = ui.painter();
    let muted = card.state == State::Disabled;
    let hot = can_click(card.state) && resp.hovered();
    let (text, weak) = if muted {
        (p.disabled_text, p.disabled_text)
    } else {
        (p.text, p.weak)
    };

    let (tint, ground) = if muted {
        (weak, p.part)
    } else {
        (p.on_accent, p.accent)
    };
    let icon = Rect::from_min_size(rect.min, egui::vec2(HEAD_H, HEAD_H));
    painter.rect_filled(icon, Rounding::same(8.0), ground);
    drive(painter, icon.center(), tint);

    let mut right = rect.right();
    if can_click(card.state) {
        let font = FontId::proportional(13.0);
        let c = Pos2::new(right - TICK / 2.0, rect.center().y);
        let tick = match (card.state, card.partly) {
            (State::On, _) => Tick::On,
            (_, true) => Tick::Part,
            _ => Tick::Off,
        };
        paint_tick(painter, p, c, tick, card.single, hot);
        let color = if hot { p.accent } else { p.text };
        let at = Pos2::new(c.x - TICK / 2.0 - 8.0, rect.center().y);
        let r = painter.text(at, Align2::RIGHT_CENTER, card.action, font, color);
        right = r.left() - 12.0;
    }

    let left = icon.right() + 12.0;
    let badge_font = FontId::proportional(11.0);
    let badge_w: f32 = card
        .badges
        .iter()
        .map(|b| width(ui, b, &badge_font) + 18.0)
        .sum();
    let title_font = bold_font(14.0);
    let title = elide(
        ui,
        &card.title,
        &title_font,
        (right - left - badge_w).max(0.0),
    );
    let r = painter.text(
        Pos2::new(left, rect.top() - 1.0),
        Align2::LEFT_TOP,
        title,
        title_font,
        text,
    );
    let mut x = r.right() + 8.0;
    for b in &card.badges {
        let w = width(ui, b, &badge_font) + 12.0;
        let tag = Rect::from_center_size(
            Pos2::new(x + w / 2.0, r.center().y + 0.5),
            egui::vec2(w, 17.0),
        );
        painter.rect_filled(tag, Rounding::same(4.0), p.card);
        painter.text(
            tag.center(),
            Align2::CENTER_CENTER,
            b,
            badge_font.clone(),
            weak,
        );
        x += w + 6.0;
    }

    let font = FontId::proportional(12.0);
    let line = elide(ui, &card.line, &font, right - left);
    let said = painter.text(
        Pos2::new(left, rect.bottom()),
        Align2::LEFT_BOTTOM,
        line,
        font.clone(),
        weak,
    );
    if let Some(r) = &card.reason {
        let text = elide(ui, &format!(" · {r}"), &font, right - said.right());
        painter.text(said.right_top(), Align2::LEFT_TOP, text, font, p.warn);
    }
    if resp.has_focus() {
        focus_ring(painter, rect, p.accent);
    }
}

/// A drive seen from the front.
fn drive(painter: &Painter, c: Pos2, color: Color32) {
    let body = Rect::from_center_size(c, egui::vec2(20.0, 13.0));
    painter.rect_stroke(body, Rounding::same(3.0), Stroke::new(1.5_f32, color));
    let y = c.y + 2.5;
    painter.line_segment(
        [Pos2::new(c.x - 6.0, y), Pos2::new(c.x + 1.0, y)],
        Stroke::new(1.5_f32, color),
    );
    painter.circle_filled(Pos2::new(c.x + 5.5, y), 1.4, color);
}

fn paint_cell(ui: &Ui, p: &Palette, rect: Rect, cell: &Cell, single: bool, resp: &Response) {
    let painter = ui.painter();
    let clickable = can_click(cell.state);
    let hot = clickable && resp.hovered();
    let empty = cell.gap || cell.state == State::Absent;
    let muted = empty || cell.state == State::Disabled;
    let mut color = p.sorts[cell.sort as usize];
    if muted {
        color = mix(p.card, color, 0.35);
    }
    let ground = |share| mix(p.card, color, share);
    let more = if p.dark { 0.04 } else { 0.0 };
    let (fill, line, line_w) = match cell.state {
        State::On => (ground(0.28 + more), p.accent, 2.0_f32),
        _ if empty => (p.gap, p.border, 1.0),
        _ if hot => (ground(0.21 + more), p.accent, 1.0),
        _ => (ground(0.15 + more), ground(0.4), 1.0),
    };
    let rounding = Rounding::same(6.0);
    let body = rect.shrink(line_w / 2.0);
    painter.rect_filled(body, rounding, fill);
    if !empty {
        // The edge follows the round corners: the whole box in its colour,
        // seen through a strip on top.
        let strip = Rect::from_min_max(rect.min, Pos2::new(rect.right(), rect.top() + EDGE_H));
        painter
            .with_clip_rect(strip.intersect(painter.clip_rect()))
            .rect_filled(body, rounding, color);
    }
    painter.rect_stroke(body, rounding, Stroke::new(line_w, line));
    let (text, weak) = if muted {
        (p.disabled_text, p.disabled_text)
    } else {
        (p.text, mix(p.weak, p.text, 0.4))
    };

    let mut inner = rect.shrink2(egui::vec2(9.0, 8.0));
    inner.min.y += EDGE_H - 1.0;
    let mut right = inner.right();
    if clickable && rect.width() >= TICK_ROOM {
        let c = Pos2::new(right - TICK / 2.0 + 2.0, inner.top() + TICK / 2.0);
        let tick = if cell.state == State::On {
            Tick::On
        } else {
            Tick::Off
        };
        paint_tick(painter, p, c, tick, single, hot);
        right -= TICK + 2.0;
    }
    if cell.locked {
        lock_icon(
            painter,
            Pos2::new(right - 7.0, inner.top() + 8.0),
            12.0,
            weak,
        );
        right -= 18.0;
    }
    let font = bold_font(13.0);
    let title = elide(ui, &cell.title, &font, (right - inner.left()).max(0.0));
    painter.text(
        inner.left_top() - egui::vec2(0.0, 1.0),
        Align2::LEFT_TOP,
        title,
        font,
        text,
    );

    let font = FontId::proportional(11.5);
    let line = cell
        .lines
        .iter()
        .find(|l| width(ui, l, &font) <= inner.width())
        .cloned()
        .or_else(|| {
            cell.lines
                .last()
                .map(|l| elide(ui, l, &font, inner.width()))
        });
    if let Some(l) = line {
        painter.text(
            inner.left_top() + egui::vec2(0.0, 17.0),
            Align2::LEFT_TOP,
            l,
            font,
            weak,
        );
    }

    if let Some(used) = cell.used {
        let bar = Rect::from_min_max(Pos2::new(inner.left(), inner.bottom() - BAR_H), inner.max);
        let round = Rounding::same(BAR_H / 2.0);
        let track = if p.dark { p.panel } else { p.card };
        painter.rect(bar, round, track, Stroke::new(1.0_f32, ground(0.4)));
        let mut full = bar;
        full.set_width(bar.width() * used.clamp(0.0, 1.0));
        if full.width() >= 1.0 {
            painter.rect_filled(full, round, color);
        }
    }
    if resp.has_focus() {
        focus_ring(painter, rect.shrink(3.0), p.accent);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The names as `type_name` in the engine's `partitions.rs` gives them.
    #[test]
    fn every_kind_of_partition_has_its_colour() {
        for (name, sort) in [
            ("Windows basic data", Sort::Files),
            ("NTFS/exFAT", Sort::Files),
            ("FAT32", Sort::Files),
            ("Windows dynamic (LDM)", Sort::Files),
            ("LDM data", Sort::Files),
            ("EFI system", Sort::Start),
            ("Microsoft reserved", Sort::Start),
            ("BIOS boot", Sort::Start),
            ("Windows recovery", Sort::Recovery),
            ("Linux filesystem", Sort::Linux),
            ("unknown", Sort::Other),
        ] {
            assert_eq!(Sort::of(name), sort, "{name}");
        }
    }
}

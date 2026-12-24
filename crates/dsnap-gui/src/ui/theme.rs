//! Colours, fonts and spacing, for both light and dark mode.

use eframe::egui::{self, Color32, FontData, FontDefinitions, FontFamily, Rounding, Stroke};

/// Name of the bold face, if the system has Segoe UI; otherwise the default
/// font is used for it as well.
pub const BOLD: &str = "Bold";

/// The colours of one mode. Every text on a coloured background has a
/// contrast of at least 4.5:1 against it.
#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub dark: bool,
    pub panel: Color32,
    pub card: Color32,
    pub border: Color32,
    /// Outline of what can be typed into or ticked: stronger than a card's.
    pub control: Color32,
    pub text: Color32,
    pub weak: Color32,
    pub accent: Color32,
    pub accent_soft: Color32,
    pub on_accent: Color32,
    pub warn: Color32,
    pub warn_bg: Color32,
    pub error: Color32,
    pub error_bg: Color32,
    pub ok: Color32,
    pub ok_bg: Color32,
    pub part: Color32,
    /// What partitions are told apart by, see `disk_graph::Sort`: files,
    /// starting the computer, recovery, Linux, anything else.
    pub sorts: [Color32; 5],
    pub gap: Color32,
    pub disabled: Color32,
    pub disabled_text: Color32,
    pub dim: Color32,
}

impl Palette {
    pub fn light() -> Self {
        Palette {
            dark: false,
            panel: Color32::from_rgb(245, 246, 249),
            card: Color32::from_rgb(255, 255, 255),
            border: Color32::from_rgb(225, 229, 236),
            control: Color32::from_rgb(178, 187, 200),
            text: Color32::from_rgb(28, 33, 43),
            weak: Color32::from_rgb(91, 100, 114),
            accent: Color32::from_rgb(29, 92, 207),
            accent_soft: Color32::from_rgb(222, 233, 252),
            on_accent: Color32::WHITE,
            warn: Color32::from_rgb(133, 77, 14),
            warn_bg: Color32::from_rgb(254, 243, 199),
            error: Color32::from_rgb(153, 27, 27),
            error_bg: Color32::from_rgb(254, 226, 226),
            ok: Color32::from_rgb(21, 96, 52),
            ok_bg: Color32::from_rgb(220, 245, 229),
            part: Color32::from_rgb(243, 246, 250),
            sorts: [
                Color32::from_rgb(37, 108, 222),
                Color32::from_rgb(124, 84, 206),
                Color32::from_rgb(13, 138, 138),
                Color32::from_rgb(206, 98, 20),
                Color32::from_rgb(96, 112, 138),
            ],
            gap: Color32::from_rgb(250, 251, 252),
            disabled: Color32::from_rgb(236, 238, 242),
            disabled_text: Color32::from_rgb(118, 126, 138),
            dim: Color32::from_rgba_premultiplied(0, 0, 0, 90),
        }
    }

    pub fn dark() -> Self {
        Palette {
            dark: true,
            panel: Color32::from_rgb(23, 26, 32),
            card: Color32::from_rgb(33, 37, 45),
            border: Color32::from_rgb(52, 58, 70),
            control: Color32::from_rgb(92, 102, 120),
            text: Color32::from_rgb(232, 235, 241),
            weak: Color32::from_rgb(160, 169, 182),
            accent: Color32::from_rgb(110, 165, 255),
            accent_soft: Color32::from_rgb(35, 52, 80),
            on_accent: Color32::from_rgb(12, 18, 30),
            warn: Color32::from_rgb(250, 204, 120),
            warn_bg: Color32::from_rgb(64, 48, 18),
            error: Color32::from_rgb(255, 150, 150),
            error_bg: Color32::from_rgb(70, 30, 30),
            ok: Color32::from_rgb(134, 226, 170),
            ok_bg: Color32::from_rgb(22, 56, 38),
            part: Color32::from_rgb(42, 48, 59),
            sorts: [
                Color32::from_rgb(96, 158, 255),
                Color32::from_rgb(172, 140, 250),
                Color32::from_rgb(64, 196, 190),
                Color32::from_rgb(245, 150, 80),
                Color32::from_rgb(140, 154, 178),
            ],
            gap: Color32::from_rgb(28, 32, 39),
            disabled: Color32::from_rgb(32, 36, 43),
            disabled_text: Color32::from_rgb(132, 140, 154),
            dim: Color32::from_rgba_premultiplied(0, 0, 0, 140),
        }
    }

    pub fn of(dark: bool) -> Self {
        if dark {
            Self::dark()
        } else {
            Self::light()
        }
    }
}

/// `share` of `b` in `a`, both opaque.
pub fn mix(a: Color32, b: Color32, share: f32) -> Color32 {
    let one = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * share).round() as u8;
    Color32::from_rgb(one(a.r(), b.r()), one(a.g(), b.g()), one(a.b(), b.b()))
}

/// Segoe UI from the Windows fonts folder, when it is there. Egui's own
/// font is used for everything else, and for the bold face when it is not.
pub fn install_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let mut bold = Vec::new();
    if let Some(bytes) = read_font(&["segoeui.ttf"]) {
        fonts
            .font_data
            .insert("segoe".into(), FontData::from_owned(bytes));
        if let Some(p) = fonts.families.get_mut(&FontFamily::Proportional) {
            p.insert(0, "segoe".into());
        }
        bold.push("segoe".to_string());
    }
    if let Some(bytes) = read_font(&["seguisb.ttf", "segoeuib.ttf"]) {
        fonts
            .font_data
            .insert("segoe-bold".into(), FontData::from_owned(bytes));
        bold.insert(0, "segoe-bold".into());
    }
    if let Some(p) = fonts.families.get(&FontFamily::Proportional).cloned() {
        bold.extend(p);
    }
    fonts.families.insert(FontFamily::Name(BOLD.into()), bold);
    ctx.set_fonts(fonts);
}

fn read_font(names: &[&str]) -> Option<Vec<u8>> {
    let dir = std::env::var_os("WINDIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("C:\\Windows"))
        .join("Fonts");
    names.iter().find_map(|n| std::fs::read(dir.join(n)).ok())
}

/// Visuals and spacing for the mode. Called every frame, because the mode may
/// change while the window is open.
pub fn apply(ctx: &egui::Context, p: &Palette) {
    let mut visuals = if p.dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    visuals.panel_fill = p.panel;
    visuals.window_fill = p.card;
    visuals.extreme_bg_color = p.card;
    visuals.faint_bg_color = p.panel;
    visuals.window_stroke = Stroke::new(1.0_f32, p.border);
    visuals.window_rounding = Rounding::same(10.0);
    visuals.selection.bg_fill = p.accent_soft;
    visuals.selection.stroke = Stroke::new(1.0_f32, p.accent);
    visuals.hyperlink_color = p.accent;
    let w = &mut visuals.widgets;
    for (w, fill, line) in [
        (&mut w.noninteractive, p.panel, p.border),
        (&mut w.inactive, p.card, p.control),
        (&mut w.hovered, p.accent_soft, p.accent),
        (&mut w.active, p.accent_soft, p.accent),
        (&mut w.open, p.card, p.accent),
    ] {
        w.bg_fill = fill;
        w.weak_bg_fill = fill;
        w.bg_stroke = Stroke::new(1.0_f32, line);
        w.fg_stroke = Stroke::new(1.0_f32, p.text);
        w.rounding = Rounding::same(6.0);
        w.expansion = 0.0;
    }
    ctx.set_visuals(visuals);

    ctx.style_mut(|s| {
        s.spacing.item_spacing = egui::vec2(8.0, 6.0);
        s.spacing.button_padding = egui::vec2(12.0, 5.0);
        s.spacing.interact_size.y = CONTROL_H;
        s.spacing.indent = 16.0;
        // A thin bar beside the page, not over it.
        s.spacing.scroll = egui::style::ScrollStyle::floating();
        s.spacing.scroll.bar_width = 8.0;
        s.spacing.scroll.floating_width = 6.0;
        s.spacing.scroll.floating_allocated_width = SCROLL_W;
        s.spacing.scroll.dormant_handle_opacity = 0.35;
        s.animation_time = 0.0;
    });
}

/// Room kept free for the scroll bar of a page.
pub const SCROLL_W: f32 = 14.0;

/// Height of buttons, fields and lists to choose from.
pub const CONTROL_H: f32 = 30.0;

/// Text in the bold face.
pub fn bold(text: impl Into<String>, size: f32) -> egui::RichText {
    egui::RichText::new(text).font(bold_font(size))
}

pub fn bold_font(size: f32) -> egui::FontId {
    egui::FontId::new(size, FontFamily::Name(BOLD.into()))
}

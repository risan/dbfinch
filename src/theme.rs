//! Colors, fonts and spacing. One place so every screen looks the same.

use egui::{Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Stroke, TextStyle};

use crate::config::EnvTag;

pub const RADIUS: u8 = 6;
pub const ROW_HEIGHT: f32 = 22.0;
pub const STRIPE_HEIGHT: f32 = 3.0;
pub const UI_SIZE: f32 = 13.0;
pub const MONO_SIZE: f32 = 13.0;

pub const MONO_ITALIC: &str = "mono_italic";
pub const UI_MEDIUM: &str = "ui_medium";

/// The palette for one theme. Neutral grays plus one blue accent.
#[derive(Clone, Copy, Debug)]
pub struct Palette {
    pub dark: bool,
    pub bg: Color32,
    pub panel: Color32,
    pub surface: Color32,
    pub raised: Color32,
    pub border: Color32,
    pub border_strong: Color32,
    pub text: Color32,
    pub text_muted: Color32,
    pub text_faint: Color32,
    pub accent: Color32,
    pub accent_soft: Color32,
    pub hover: Color32,
    pub pressed: Color32,
    pub zebra: Color32,
    pub current_line: Color32,
    pub error: Color32,
    pub error_bg: Color32,
    pub changed_cell: Color32,
    pub deleted_row: Color32,
    pub added_row: Color32,
    pub syntax_keyword: Color32,
    pub syntax_string: Color32,
    pub syntax_number: Color32,
    pub syntax_comment: Color32,
    pub syntax_name: Color32,
    pub syntax_operator: Color32,
}

impl Palette {
    pub fn dark() -> Self {
        Self {
            dark: true,
            bg: Color32::from_rgb(0x1e, 0x1f, 0x22),
            panel: Color32::from_rgb(0x2b, 0x2d, 0x30),
            surface: Color32::from_rgb(0x1e, 0x1f, 0x22),
            raised: Color32::from_rgb(0x32, 0x34, 0x38),
            border: Color32::from_rgb(0x39, 0x3b, 0x40),
            border_strong: Color32::from_rgb(0x4e, 0x51, 0x57),
            text: Color32::from_rgb(0xdf, 0xe1, 0xe5),
            text_muted: Color32::from_rgb(0x9d, 0xa0, 0xa8),
            text_faint: Color32::from_rgb(0x6f, 0x73, 0x7a),
            accent: Color32::from_rgb(0x35, 0x74, 0xf0),
            accent_soft: Color32::from_rgba_unmultiplied(0x35, 0x74, 0xf0, 0x50),
            hover: Color32::from_rgb(0x39, 0x3b, 0x40),
            pressed: Color32::from_rgb(0x43, 0x45, 0x4a),
            zebra: Color32::from_rgba_unmultiplied(0xff, 0xff, 0xff, 0x05),
            current_line: Color32::from_rgba_unmultiplied(0xff, 0xff, 0xff, 0x08),
            error: Color32::from_rgb(0xf7, 0x5f, 0x5f),
            error_bg: Color32::from_rgb(0x40, 0x2a, 0x2b),
            changed_cell: Color32::from_rgba_unmultiplied(0x35, 0x74, 0xf0, 0x38),
            deleted_row: Color32::from_rgba_unmultiplied(0xf7, 0x5f, 0x5f, 0x24),
            added_row: Color32::from_rgba_unmultiplied(0x5f, 0xb8, 0x65, 0x24),
            syntax_keyword: Color32::from_rgb(0xcf, 0x8e, 0x6d),
            syntax_string: Color32::from_rgb(0x6a, 0xab, 0x73),
            syntax_number: Color32::from_rgb(0x2a, 0xac, 0xb8),
            syntax_comment: Color32::from_rgb(0x7a, 0x7e, 0x85),
            syntax_name: Color32::from_rgb(0xdf, 0xe1, 0xe5),
            syntax_operator: Color32::from_rgb(0xb3, 0xb6, 0xbd),
        }
    }

    pub fn light() -> Self {
        Self {
            dark: false,
            bg: Color32::from_rgb(0xff, 0xff, 0xff),
            panel: Color32::from_rgb(0xf7, 0xf8, 0xfa),
            surface: Color32::from_rgb(0xff, 0xff, 0xff),
            raised: Color32::from_rgb(0xff, 0xff, 0xff),
            border: Color32::from_rgb(0xe4, 0xe6, 0xeb),
            border_strong: Color32::from_rgb(0xc9, 0xcc, 0xd6),
            text: Color32::from_rgb(0x1f, 0x23, 0x28),
            text_muted: Color32::from_rgb(0x6c, 0x70, 0x7e),
            text_faint: Color32::from_rgb(0x9a, 0x9e, 0xab),
            accent: Color32::from_rgb(0x31, 0x5f, 0xbd),
            accent_soft: Color32::from_rgba_unmultiplied(0x31, 0x5f, 0xbd, 0x30),
            hover: Color32::from_rgb(0xeb, 0xec, 0xf0),
            pressed: Color32::from_rgb(0xdf, 0xe1, 0xe5),
            zebra: Color32::from_rgba_unmultiplied(0x00, 0x00, 0x00, 0x05),
            current_line: Color32::from_rgba_unmultiplied(0x00, 0x00, 0x00, 0x06),
            error: Color32::from_rgb(0xc9, 0x2a, 0x2a),
            error_bg: Color32::from_rgb(0xfd, 0xec, 0xec),
            changed_cell: Color32::from_rgba_unmultiplied(0x31, 0x5f, 0xbd, 0x26),
            deleted_row: Color32::from_rgba_unmultiplied(0xc9, 0x2a, 0x2a, 0x1c),
            added_row: Color32::from_rgba_unmultiplied(0x3c, 0x8c, 0x40, 0x1c),
            syntax_keyword: Color32::from_rgb(0x00, 0x33, 0xb3),
            syntax_string: Color32::from_rgb(0x06, 0x7d, 0x17),
            syntax_number: Color32::from_rgb(0x17, 0x50, 0xeb),
            syntax_comment: Color32::from_rgb(0x8c, 0x8c, 0x8c),
            syntax_name: Color32::from_rgb(0x1f, 0x23, 0x28),
            syntax_operator: Color32::from_rgb(0x4a, 0x4e, 0x57),
        }
    }

    pub fn for_dark(dark: bool) -> Self {
        if dark { Self::dark() } else { Self::light() }
    }

    pub fn env_color(&self, env: EnvTag) -> Color32 {
        match (env, self.dark) {
            (EnvTag::Local, true) => Color32::from_rgb(0x5f, 0xb8, 0x65),
            (EnvTag::Local, false) => Color32::from_rgb(0x3c, 0x9a, 0x45),
            (EnvTag::Staging, true) => Color32::from_rgb(0xe5, 0xa5, 0x3a),
            (EnvTag::Staging, false) => Color32::from_rgb(0xd0, 0x8a, 0x10),
            (EnvTag::Prod, true) => Color32::from_rgb(0xe5, 0x53, 0x53),
            (EnvTag::Prod, false) => Color32::from_rgb(0xd0, 0x34, 0x34),
            (EnvTag::Other, true) => Color32::from_rgb(0x8c, 0x8f, 0x96),
            (EnvTag::Other, false) => Color32::from_rgb(0x9a, 0x9e, 0xab),
        }
    }
}

pub fn install_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let mut add = |name: &str, bytes: &[u8]| {
        fonts
            .font_data
            .insert(name.to_owned(), FontData::from_owned(strip_private_use(bytes)).into());
    };
    add("inter", include_bytes!("../assets/fonts/Inter-Regular.ttf"));
    add("inter_medium", include_bytes!("../assets/fonts/Inter-Medium.ttf"));
    add("jbmono", include_bytes!("../assets/fonts/JetBrainsMono-Regular.ttf"));
    add(
        "jbmono_italic",
        include_bytes!("../assets/fonts/JetBrainsMono-Italic.ttf"),
    );

    egui_phosphor::add_to_fonts(&mut fonts, egui_phosphor::Variant::Regular);

    // Phosphor maps a-z to blank glyphs, so it must come after the text font;
    // the text fonts lost their private-use glyphs above, so icons still win.
    let fallbacks: Vec<String> = fonts.families[&FontFamily::Proportional]
        .iter()
        .filter(|name| *name != "phosphor")
        .cloned()
        .collect();
    let family = |first: &str| {
        let mut list = vec![first.to_owned(), "phosphor".to_owned()];
        list.extend(fallbacks.iter().cloned());
        list
    };

    fonts.families.insert(FontFamily::Proportional, family("inter"));
    fonts.families.insert(FontFamily::Monospace, family("jbmono"));
    fonts
        .families
        .insert(FontFamily::Name(UI_MEDIUM.into()), family("inter_medium"));
    fonts
        .families
        .insert(FontFamily::Name(MONO_ITALIC.into()), family("jbmono_italic"));

    ctx.set_fonts(fonts);
}

const PRIVATE_USE: std::ops::RangeInclusive<u32> = 0xE000..=0xF8FF;

/// Returns a copy of a TrueType font whose character map no longer maps the
/// private-use area, so another font (the icons) fills those code points.
/// Patches the `cmap` format 4 and 12 subtables in place; anything it cannot
/// read is left as it was.
pub fn strip_private_use(font: &[u8]) -> Vec<u8> {
    let mut data = font.to_vec();
    let _ = patch_cmap(&mut data);
    data
}

fn read_u16(data: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(data.get(at..at + 2)?.try_into().ok()?))
}

fn read_u32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

fn write_u16(data: &mut [u8], at: usize, value: u16) {
    data[at..at + 2].copy_from_slice(&value.to_be_bytes());
}

fn write_u32(data: &mut [u8], at: usize, value: u32) {
    data[at..at + 4].copy_from_slice(&value.to_be_bytes());
}

fn patch_cmap(data: &mut [u8]) -> Option<()> {
    let tables = read_u16(data, 4)? as usize;
    let cmap = (0..tables).find_map(|i| {
        let record = 12 + 16 * i;
        (data.get(record..record + 4)? == b"cmap").then(|| read_u32(data, record + 8))?
    })? as usize;

    let mut seen = Vec::new();

    for i in 0..read_u16(data, cmap + 2)? as usize {
        let subtable = cmap + read_u32(data, cmap + 4 + 8 * i + 4)? as usize;

        if seen.contains(&subtable) {
            continue;
        }

        seen.push(subtable);

        match read_u16(data, subtable)? {
            4 => patch_format4(data, subtable),
            12 => patch_format12(data, subtable),
            _ => None,
        };
    }

    Some(())
}

fn patch_format4(data: &mut [u8], at: usize) -> Option<()> {
    let seg_x2 = read_u16(data, at + 6)? as usize;
    let ends = at + 14;
    let starts = ends + seg_x2 + 2;
    let range_offsets = starts + 2 * seg_x2;
    let (first, last) = (*PRIVATE_USE.start(), *PRIVATE_USE.end());

    for i in 0..seg_x2 / 2 {
        let start = read_u16(data, starts + 2 * i)? as u32;
        let end = read_u16(data, ends + 2 * i)? as u32;

        if start > end || end < first || start > last {
            continue;
        }

        if start >= first && end <= last {
            // Empty the segment: start past end. Sorting by both stays valid.
            write_u16(data, starts + 2 * i, (end + 1) as u16);
        } else if start < first {
            write_u16(data, ends + 2 * i, (first - 1) as u16);
        } else {
            let skip = last + 1 - start;
            let offset = read_u16(data, range_offsets + 2 * i)?;

            if offset != 0 {
                // The glyph index array is addressed from the start code.
                write_u16(data, range_offsets + 2 * i, offset + 2 * skip as u16);
            }

            write_u16(data, starts + 2 * i, (last + 1) as u16);
        }
    }

    Some(())
}

fn patch_format12(data: &mut [u8], at: usize) -> Option<()> {
    let groups = read_u32(data, at + 12)? as usize;
    let (first, last) = (*PRIVATE_USE.start(), *PRIVATE_USE.end());

    for i in 0..groups {
        let group = at + 16 + 12 * i;
        let start = read_u32(data, group)?;
        let end = read_u32(data, group + 4)?;

        if start > end || end < first || start > last {
            continue;
        }

        if start >= first && end <= last {
            write_u32(data, group, end + 1);
        } else if start < first {
            write_u32(data, group + 4, first - 1);
        } else {
            let glyph = read_u32(data, group + 8)?;
            write_u32(data, group, last + 1);
            write_u32(data, group + 8, glyph + (last + 1 - start));
        }
    }

    Some(())
}

pub fn medium(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(UI_MEDIUM.into()))
}

pub fn mono() -> FontId {
    FontId::new(MONO_SIZE, FontFamily::Monospace)
}

pub fn mono_italic() -> FontId {
    FontId::new(MONO_SIZE, FontFamily::Name(MONO_ITALIC.into()))
}

pub fn apply(ctx: &egui::Context, palette: &Palette) {
    let theme = if palette.dark {
        egui::Theme::Dark
    } else {
        egui::Theme::Light
    };

    ctx.style_mut_of(theme, |style| {
        style.text_styles = [
            (TextStyle::Small, FontId::proportional(11.0)),
            (TextStyle::Body, FontId::proportional(UI_SIZE)),
            (TextStyle::Button, FontId::proportional(UI_SIZE)),
            (TextStyle::Heading, medium(17.0)),
            (TextStyle::Monospace, FontId::monospace(MONO_SIZE)),
        ]
        .into();

        let spacing = &mut style.spacing;
        spacing.item_spacing = egui::vec2(8.0, 6.0);
        spacing.button_padding = egui::vec2(8.0, 4.0);
        spacing.interact_size = egui::vec2(24.0, 24.0);
        spacing.menu_margin = egui::Margin::same(6);
        spacing.window_margin = egui::Margin::same(16);
        spacing.indent = 16.0;
        spacing.scroll.bar_width = 8.0;
        spacing.scroll.floating = true;
        spacing.combo_width = 160.0;
        spacing.text_edit_width = 240.0;

        style.interaction.tooltip_delay = 0.4;
        style.animation_time = 0.08;

        let visuals = &mut style.visuals;
        *visuals = if palette.dark {
            egui::Visuals::dark()
        } else {
            egui::Visuals::light()
        };
        apply_visuals(visuals, palette);
    });
}

fn apply_visuals(visuals: &mut egui::Visuals, palette: &Palette) {
    let radius = CornerRadius::same(RADIUS);
    visuals.panel_fill = palette.panel;
    visuals.window_fill = palette.raised;
    visuals.extreme_bg_color = palette.surface;
    visuals.faint_bg_color = palette.zebra;
    visuals.window_stroke = Stroke::new(1.0, palette.border);
    visuals.window_corner_radius = CornerRadius::same(8);
    visuals.menu_corner_radius = radius;
    visuals.hyperlink_color = palette.accent;
    visuals.weak_text_color = Some(palette.text_faint);
    visuals.error_fg_color = palette.error;
    visuals.warn_fg_color = palette.env_color(EnvTag::Staging);
    visuals.selection.bg_fill = palette.accent_soft;
    visuals.selection.stroke = Stroke::new(1.0, palette.accent);
    visuals.text_cursor.stroke = Stroke::new(2.0, palette.accent);
    visuals.slider_trailing_fill = true;
    visuals.window_shadow = egui::Shadow {
        offset: [0, 4],
        blur: 16,
        spread: 0,
        color: Color32::from_black_alpha(if palette.dark { 90 } else { 30 }),
    };
    visuals.popup_shadow = egui::Shadow {
        offset: [0, 2],
        blur: 10,
        spread: 0,
        color: Color32::from_black_alpha(if palette.dark { 80 } else { 24 }),
    };

    let widgets = &mut visuals.widgets;
    widgets.noninteractive.bg_fill = palette.panel;
    widgets.noninteractive.weak_bg_fill = palette.panel;
    widgets.noninteractive.bg_stroke = Stroke::new(1.0, palette.border);
    widgets.noninteractive.fg_stroke = Stroke::new(1.0, palette.text);
    widgets.noninteractive.corner_radius = radius;

    widgets.inactive.bg_fill = palette.surface;
    widgets.inactive.weak_bg_fill = Color32::TRANSPARENT;
    widgets.inactive.bg_stroke = Stroke::new(1.0, palette.border);
    widgets.inactive.fg_stroke = Stroke::new(1.0, palette.text);
    widgets.inactive.corner_radius = radius;
    widgets.inactive.expansion = 0.0;

    widgets.hovered.bg_fill = palette.hover;
    widgets.hovered.weak_bg_fill = palette.hover;
    widgets.hovered.bg_stroke = Stroke::new(1.0, palette.border_strong);
    widgets.hovered.fg_stroke = Stroke::new(1.0, palette.text);
    widgets.hovered.corner_radius = radius;
    widgets.hovered.expansion = 0.0;

    widgets.active.bg_fill = palette.pressed;
    widgets.active.weak_bg_fill = palette.pressed;
    widgets.active.bg_stroke = Stroke::new(1.0, palette.accent);
    widgets.active.fg_stroke = Stroke::new(1.0, palette.text);
    widgets.active.corner_radius = radius;
    widgets.active.expansion = 0.0;

    widgets.open.bg_fill = palette.hover;
    widgets.open.weak_bg_fill = palette.hover;
    widgets.open.bg_stroke = Stroke::new(1.0, palette.border_strong);
    widgets.open.fg_stroke = Stroke::new(1.0, palette.text);
    widgets.open.corner_radius = radius;
}

#[cfg(test)]
mod tests {
    use super::*;
    use skrifa::MetadataProvider;
    use skrifa::raw::TableProvider;

    fn check(bytes: &[u8]) {
        let patched = strip_private_use(bytes);
        let font = skrifa::FontRef::new(&patched).expect("font still parses");
        let charmap = font.charmap();
        let cmap = font.cmap().expect("cmap");

        for c in ['a', 'z', 'A', '0', 'é', '—', '…'] {
            assert_eq!(
                charmap.map(c),
                skrifa::FontRef::new(bytes).unwrap().charmap().map(c),
                "{c} kept"
            );
        }

        for code in [0xE000u32, 0xE0A0, 0xE100, 0xE4B6, 0xF000, 0xF6C3, 0xF8FF] {
            assert!(cmap.map_codepoint(code).is_none(), "{code:x} removed");
        }
    }

    #[test]
    fn strips_private_use_from_text_fonts() {
        check(include_bytes!("../assets/fonts/Inter-Regular.ttf"));
        check(include_bytes!("../assets/fonts/Inter-Medium.ttf"));
        check(include_bytes!("../assets/fonts/JetBrainsMono-Regular.ttf"));
        check(include_bytes!("../assets/fonts/JetBrainsMono-Italic.ttf"));
    }

    #[test]
    fn leaves_garbage_alone() {
        assert_eq!(strip_private_use(b"not a font"), b"not a font");
    }
}

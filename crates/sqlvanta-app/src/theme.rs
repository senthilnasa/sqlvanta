//! Colours, spacing and fonts.

use egui::{Color32, CornerRadius, FontFamily, FontId, Stroke, TextStyle, Visuals};
use sqlvanta_core::config::Theme;

pub const ACCENT: Color32 = Color32::from_rgb(0x3b, 0x82, 0xf6);
pub const SUCCESS: Color32 = Color32::from_rgb(0x22, 0xa0, 0x6b);
pub const WARNING: Color32 = Color32::from_rgb(0xe0, 0x9b, 0x1a);
pub const DANGER: Color32 = Color32::from_rgb(0xe0, 0x4f, 0x4f);

/// Coloured strip behind the query and result tabs.
pub fn strip(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgb(0x24, 0x43, 0x68)
    } else {
        Color32::from_rgb(0x35, 0x72, 0xb0)
    }
}

/// Background of the object browser.
pub fn tree_bg(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgb(0x18, 0x1c, 0x24)
    } else {
        Color32::from_rgb(0xe9, 0xf1, 0xfb)
    }
}

/// A background lightly tinted with a connection's colour.
pub fn tinted(bg: Color32, color: Option<[u8; 3]>) -> Color32 {
    match color {
        Some(c) => bg.lerp_to_gamma(rgb(c), 0.14),
        None => bg,
    }
}

/// Syntax colours for the SQL editor.
#[derive(Clone, Copy)]
pub struct SyntaxColors {
    pub keyword: Color32,
    pub string: Color32,
    pub number: Color32,
    pub comment: Color32,
    pub ident: Color32,
    pub function: Color32,
    pub text: Color32,
    pub operator: Color32,
}

pub fn syntax(dark: bool) -> SyntaxColors {
    if dark {
        SyntaxColors {
            keyword: Color32::from_rgb(0x7a, 0xa2, 0xf7),
            string: Color32::from_rgb(0x9e, 0xce, 0x6a),
            number: Color32::from_rgb(0xff, 0x9e, 0x64),
            comment: Color32::from_rgb(0x6b, 0x72, 0x80),
            ident: Color32::from_rgb(0xe0, 0xaf, 0x68),
            function: Color32::from_rgb(0xbb, 0x9a, 0xf7),
            text: Color32::from_rgb(0xd4, 0xd8, 0xe0),
            operator: Color32::from_rgb(0x89, 0xdd, 0xff),
        }
    } else {
        SyntaxColors {
            keyword: Color32::from_rgb(0x1d, 0x4e, 0xd8),
            string: Color32::from_rgb(0x15, 0x80, 0x3d),
            number: Color32::from_rgb(0xc2, 0x41, 0x0c),
            comment: Color32::from_rgb(0x6b, 0x72, 0x80),
            ident: Color32::from_rgb(0x92, 0x40, 0x0e),
            function: Color32::from_rgb(0x7e, 0x22, 0xce),
            text: Color32::from_rgb(0x1f, 0x29, 0x37),
            operator: Color32::from_rgb(0x03, 0x69, 0xa1),
        }
    }
}

pub fn is_dark(theme: Theme, ctx: &egui::Context) -> bool {
    match theme {
        Theme::Dark => true,
        Theme::Light => false,
        Theme::System => ctx.system_theme().map(|t| t == egui::Theme::Dark).unwrap_or(true),
    }
}

/// Apply the theme and font size to the context.
pub fn apply(ctx: &egui::Context, theme: Theme, font_size: f32) {
    let dark = is_dark(theme, ctx);
    let mut v = if dark { Visuals::dark() } else { Visuals::light() };
    if dark {
        v.panel_fill = Color32::from_rgb(0x1b, 0x1e, 0x24);
        v.window_fill = Color32::from_rgb(0x22, 0x26, 0x2e);
        v.extreme_bg_color = Color32::from_rgb(0x14, 0x16, 0x1b);
        v.faint_bg_color = Color32::from_rgb(0x20, 0x24, 0x2b);
    } else {
        v.panel_fill = Color32::from_rgb(0xf6, 0xf7, 0xf9);
        v.window_fill = Color32::WHITE;
        v.extreme_bg_color = Color32::WHITE;
        v.faint_bg_color = Color32::from_rgb(0xf0, 0xf2, 0xf5);
    }
    v.selection.bg_fill = ACCENT.gamma_multiply(if dark { 0.55 } else { 0.35 });
    v.selection.stroke = Stroke::new(1.0, ACCENT);
    v.hyperlink_color = ACCENT;
    v.window_corner_radius = CornerRadius::same(4);
    v.menu_corner_radius = CornerRadius::same(3);
    for w in [&mut v.widgets.inactive, &mut v.widgets.hovered, &mut v.widgets.active, &mut v.widgets.open, &mut v.widgets.noninteractive] {
        w.corner_radius = CornerRadius::same(3);
    }
    // Visible outlines, so fields, buttons and check boxes read as controls.
    let line = if dark { Color32::from_rgb(0x3d, 0x44, 0x50) } else { Color32::from_rgb(0xb4, 0xba, 0xc4) };
    v.widgets.inactive.bg_stroke = Stroke::new(1.0, line);
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, ACCENT);
    if !dark {
        v.widgets.inactive.weak_bg_fill = Color32::from_rgb(0xf4, 0xf5, 0xf7);
        v.widgets.inactive.bg_fill = Color32::WHITE;
        v.widgets.noninteractive.fg_stroke.color = Color32::from_rgb(0x26, 0x2b, 0x33);
        v.widgets.inactive.fg_stroke.color = Color32::from_rgb(0x26, 0x2b, 0x33);
    }
    ctx.set_visuals(v);
    ctx.all_styles_mut(|style| {
        style.spacing.item_spacing = egui::vec2(6.0, 3.0);
        style.spacing.button_padding = egui::vec2(8.0, 3.0);
        style.spacing.interact_size.y = 20.0;
        let fs = font_size;
        style.text_styles = [
            (TextStyle::Small, FontId::new(fs - 2.0, FontFamily::Proportional)),
            (TextStyle::Body, FontId::new(fs, FontFamily::Proportional)),
            (TextStyle::Button, FontId::new(fs, FontFamily::Proportional)),
            (TextStyle::Heading, FontId::new(fs + 5.0, FontFamily::Proportional)),
            (TextStyle::Monospace, FontId::new(fs, FontFamily::Monospace)),
        ]
        .into();
    });
}

/// Use the platform's UI and code fonts when present (Segoe UI and Cascadia
/// Mono on Windows, DejaVu/Noto on Linux, SF/Menlo on macOS), keeping egui's
/// bundled fonts and emoji/symbol fonts as fallbacks.
pub fn install_fonts(ctx: &egui::Context) {
    use egui::{FontData, FontDefinitions};
    use std::sync::Arc;
    const UI: &[&str] = &[
        "C:/Windows/Fonts/segoeui.ttf",
        "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
        "/usr/share/fonts/noto/NotoSans-Regular.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/TTF/DejaVuSans.ttf",
        "/System/Library/Fonts/SFNS.ttf",
        "/Library/Fonts/Arial Unicode.ttf",
    ];
    const MONO: &[&str] = &[
        "C:/Windows/Fonts/CascadiaMono.ttf",
        "C:/Windows/Fonts/consola.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
        "/usr/share/fonts/TTF/DejaVuSansMono.ttf",
        "/System/Library/Fonts/Menlo.ttc",
    ];
    const SYMBOLS: &[&str] = &["C:/Windows/Fonts/seguisym.ttf"];
    let load = |list: &[&str]| list.iter().find_map(|p| std::fs::read(p).ok());
    let mut fonts = FontDefinitions::default();
    if let Some(bytes) = load(UI) {
        fonts.font_data.insert("system-ui".into(), Arc::new(FontData::from_owned(bytes)));
        fonts.families.entry(FontFamily::Proportional).or_default().insert(0, "system-ui".into());
    }
    if let Some(bytes) = load(MONO) {
        fonts.font_data.insert("system-mono".into(), Arc::new(FontData::from_owned(bytes)));
        fonts.families.entry(FontFamily::Monospace).or_default().insert(0, "system-mono".into());
    }
    if let Some(bytes) = load(SYMBOLS) {
        fonts.font_data.insert("system-symbols".into(), Arc::new(FontData::from_owned(bytes)));
        for fam in [FontFamily::Proportional, FontFamily::Monospace] {
            fonts.families.entry(fam).or_default().push("system-symbols".into());
        }
    }
    ctx.set_fonts(fonts);
}

/// Frame for the menu bar, explorer and status bar: one step darker than the
/// work area so the chrome reads as separate from the content.
pub fn chrome_frame(ctx: &egui::Context) -> egui::Frame {
    let dark = ctx.global_style().visuals.dark_mode;
    let fill = if dark { Color32::from_rgb(0x16, 0x18, 0x1d) } else { Color32::from_rgb(0xec, 0xee, 0xf2) };
    egui::Frame::new()
        .fill(fill)
        .inner_margin(egui::Margin::symmetric(8, 4))
        .stroke(Stroke::new(1.0, if dark { Color32::from_rgb(0x2a, 0x2e, 0x36) } else { Color32::from_rgb(0xd6, 0xd9, 0xdf) }))
}

pub fn muted(ui: &egui::Ui) -> Color32 {
    ui.visuals().weak_text_color()
}

/// Colour swatches offered for connection tags.
pub const TAG_COLORS: [[u8; 3]; 8] = [
    [0xe0, 0x4f, 0x4f],
    [0xe0, 0x9b, 0x1a],
    [0x22, 0xa0, 0x6b],
    [0x3b, 0x82, 0xf6],
    [0x8b, 0x5c, 0xf6],
    [0xec, 0x48, 0x99],
    [0x14, 0xb8, 0xa6],
    [0x6b, 0x72, 0x80],
];

pub fn rgb(c: [u8; 3]) -> Color32 {
    Color32::from_rgb(c[0], c[1], c[2])
}

#[cfg(test)]
mod tests {
    /// Every non-ASCII character in the app's sources must be drawable with
    /// the bundled fonts alone (no system fonts), or it shows up as a box —
    /// on Linux and in Docker in particular.
    #[test]
    fn every_ui_glyph_is_in_the_bundled_fonts() {
        fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, out);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    out.push(p);
                }
            }
        }
        let mut files = Vec::new();
        walk(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut files);
        let mut chars = std::collections::BTreeMap::<char, String>::new();
        for f in &files {
            for (n, line) in std::fs::read_to_string(f).unwrap().lines().enumerate() {
                let code = line.split("//").next().unwrap_or("");
                for c in code.chars().filter(|c| !c.is_ascii()) {
                    chars.entry(c).or_insert_with(|| format!("{}:{}", f.file_name().unwrap().to_string_lossy(), n + 1));
                }
            }
        }
        let ctx = egui::Context::default();
        let mut out = ctx.run_ui(Default::default(), |_| {});
        out.textures_delta.clear();
        let missing: Vec<String> = ctx.fonts_mut(|f| {
            chars
                .iter()
                .filter(|(c, _)| !f.has_glyph(&egui::FontId::proportional(14.0), **c))
                .map(|(c, at)| format!("{c:?} U+{:04X} at {at}", *c as u32))
                .collect()
        });
        assert!(missing.is_empty(), "glyphs missing from bundled fonts:\n{}", missing.join("\n"));
    }
}

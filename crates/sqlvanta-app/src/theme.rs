//! Colours, spacing and fonts.

use crate::i18n::{mark, tr};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::RwLock;

use std::sync::OnceLock;

use egui::{Color32, CornerRadius, FontFamily, FontId, Stroke, TextStyle, Visuals};
use sqlvanta_core::config::{Fonts, Settings, Theme};

pub const ACCENT: Color32 = Color32::from_rgb(0x3b, 0x82, 0xf6);

/// Whether the dark theme is applied.
static DARK: AtomicBool = AtomicBool::new(false);

/// Colours of messages. They are used for text, so each theme has its own:
/// one that reads on white is too dim on black and the other way round.
pub fn success() -> Color32 {
    message(Color32::from_rgb(0x15, 0x78, 0x4b), Color32::from_rgb(0x3f, 0xc1, 0x88))
}

pub fn warning() -> Color32 {
    message(Color32::from_rgb(0x95, 0x58, 0x00), Color32::from_rgb(0xe8, 0xa9, 0x3a))
}

pub fn danger() -> Color32 {
    message(Color32::from_rgb(0xc4, 0x2b, 0x2b), Color32::from_rgb(0xf2, 0x78, 0x78))
}

fn message(light: Color32, dark: Color32) -> Color32 {
    if DARK.load(Ordering::Relaxed) {
        dark
    } else {
        light
    }
}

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

/// Part of the window with its own font.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Area {
    Editor,
    Grid,
    Tree,
    Messages,
}

impl Area {
    pub const ALL: [Area; 4] = [Area::Editor, Area::Grid, Area::Tree, Area::Messages];

    pub fn label(self) -> &'static str {
        match self {
            Area::Editor => tr("SQL editor"),
            Area::Grid => tr("Result and table grid"),
            Area::Tree => tr("Object browser"),
            Area::Messages => tr("Messages"),
        }
    }

    fn name(self) -> &'static str {
        ["sv-editor", "sv-grid", "sv-tree", "sv-messages"][self as usize]
    }

    fn generic(self) -> FontFamily {
        if self == Area::Tree {
            FontFamily::Proportional
        } else {
            FontFamily::Monospace
        }
    }
}

/// Preferences read by widgets that do not get the settings passed in.
struct Custom {
    sizes: [f32; 4],
    light: BTreeMap<String, [u8; 3]>,
    dark: BTreeMap<String, [u8; 3]>,
    tree: Option<[u8; 3]>,
}

static CUSTOM: RwLock<Custom> = RwLock::new(Custom { sizes: [0.0; 4], light: BTreeMap::new(), dark: BTreeMap::new(), tree: None });
/// Set once [`install_fonts`] has registered the area families.
static FAMILIES: AtomicBool = AtomicBool::new(false);
static EXECUTE_F5: AtomicBool = AtomicBool::new(false);

/// Make the preferences known to the widgets. Call when they change.
pub fn customize(s: &Settings) {
    let f = &s.fonts;
    *CUSTOM.write().unwrap() = Custom {
        sizes: [f.editor.size, f.grid.size, f.tree.size, f.messages.size],
        light: s.light_colors.clone(),
        dark: s.dark_colors.clone(),
        tree: s.tree_color,
    };
    EXECUTE_F5.store(s.execute_f5, Ordering::Relaxed);
}

/// Whether F5 executes (and F9 refreshes).
pub fn execute_f5() -> bool {
    EXECUTE_F5.load(Ordering::Relaxed)
}

/// Width to leave beside a text field for the button after it: `least`, or
/// more when a translation is longer.
pub fn button_room(ui: &egui::Ui, text: &str, least: f32) -> f32 {
    let font = egui::TextStyle::Button.resolve(ui.style());
    let text = ui.painter().layout_no_wrap(text.to_string(), font, egui::Color32::WHITE);
    let spacing = ui.spacing();
    (text.size().x + 2.0 * spacing.button_padding.x + 2.0 * spacing.item_spacing.x).max(least)
}

/// Font of an area; `general` is the size when the area has none of its own.
pub fn font(area: Area, general: f32) -> FontId {
    let own = CUSTOM.read().unwrap().sizes[area as usize];
    let family = if FAMILIES.load(Ordering::Relaxed) { FontFamily::Name(area.name().into()) } else { area.generic() };
    FontId::new(if own > 0.0 { own } else { general }, family)
}

/// Names of the colours that can be changed, with their labels.
pub const COLOR_NAMES: [(&str, &str); 9] = [
    ("background", mark("Editor background")),
    ("text", mark("Text")),
    ("keyword", mark("Keywords")),
    ("function", mark("Functions")),
    ("ident", mark("Quoted names")),
    ("string", mark("Strings")),
    ("number", mark("Numbers")),
    ("comment", mark("Comments")),
    ("operator", mark("Operators")),
];

fn chosen(dark: bool, name: &str) -> Option<Color32> {
    let c = CUSTOM.read().unwrap();
    if dark { &c.dark } else { &c.light }.get(name).copied().map(rgb)
}

/// Editor background chosen in the preferences.
pub fn editor_bg(dark: bool) -> Option<Color32> {
    chosen(dark, "background")
}

/// The theme's colour for `name`, without any preference.
pub fn default_color(dark: bool, name: &str) -> Color32 {
    let c = theme_syntax(dark);
    match name {
        "background" if dark => Color32::from_rgb(0x14, 0x16, 0x1b),
        "background" => Color32::WHITE,
        "keyword" => c.keyword,
        "function" => c.function,
        "ident" => c.ident,
        "string" => c.string,
        "number" => c.number,
        "comment" => c.comment,
        "operator" => c.operator,
        _ => c.text,
    }
}

/// Background of the object browser: the connection's colour (softened so
/// that text stays readable), else the preference, else the theme.
pub fn browser_bg(dark: bool, connection: Option<[u8; 3]>) -> Color32 {
    let base = tree_bg(dark);
    match (connection, CUSTOM.read().unwrap().tree) {
        (Some(c), _) => base.lerp_to_gamma(rgb(c), 0.22),
        (None, Some(c)) => rgb(c),
        (None, None) => base,
    }
}

pub fn syntax(dark: bool) -> SyntaxColors {
    let c = theme_syntax(dark);
    let pick = |name: &str, default: Color32| chosen(dark, name).unwrap_or(default);
    SyntaxColors {
        keyword: pick("keyword", c.keyword),
        string: pick("string", c.string),
        number: pick("number", c.number),
        comment: pick("comment", c.comment),
        ident: pick("ident", c.ident),
        function: pick("function", c.function),
        text: pick("text", c.text),
        operator: pick("operator", c.operator),
    }
}

fn theme_syntax(dark: bool) -> SyntaxColors {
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
    DARK.store(dark, Ordering::Relaxed);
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
    // Also the colour of selected text, so it must stand out from the fill.
    let selected = if dark { Color32::from_rgb(0xe6, 0xef, 0xff) } else { Color32::from_rgb(0x0f, 0x2f, 0x5c) };
    v.selection.stroke = Stroke::new(1.0, selected);
    v.hyperlink_color = if dark { Color32::from_rgb(0x7d, 0xae, 0xfb) } else { Color32::from_rgb(0x1f, 0x5f, 0xd0) };
    v.weak_text_color = Some(if dark { Color32::from_rgb(0x9f, 0xa8, 0xb7) } else { Color32::from_rgb(0x5a, 0x63, 0x70) });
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
    if dark {
        v.widgets.noninteractive.fg_stroke.color = Color32::from_rgb(0xc8, 0xce, 0xd8);
        v.widgets.inactive.fg_stroke.color = Color32::from_rgb(0xd4, 0xd9, 0xe2);
    }
    ctx.set_visuals(v);
    ctx.all_styles_mut(|style| {
        style.spacing.item_spacing = egui::vec2(6.0, 3.0);
        style.spacing.button_padding = egui::vec2(8.0, 3.0);
        style.spacing.interact_size.y = 20.0;
        lists(style);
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

/// Lists stop at their edge instead of being pulled away from it.
fn lists(style: &mut egui::Style) {
    style.spacing.scroll.kinetic.rubber_band = false;
}

/// Fonts of this computer offered in the preferences: name and file.
pub fn system_fonts() -> Vec<(&'static str, &'static str)> {
    const KNOWN: &[(&str, &str)] = &[
        ("Cascadia Mono", "C:/Windows/Fonts/CascadiaMono.ttf"),
        ("Consolas", "C:/Windows/Fonts/consola.ttf"),
        ("Courier New", "C:/Windows/Fonts/cour.ttf"),
        ("Lucida Console", "C:/Windows/Fonts/lucon.ttf"),
        ("Segoe UI", "C:/Windows/Fonts/segoeui.ttf"),
        ("Arial", "C:/Windows/Fonts/arial.ttf"),
        ("Tahoma", "C:/Windows/Fonts/tahoma.ttf"),
        ("Verdana", "C:/Windows/Fonts/verdana.ttf"),
        ("DejaVu Sans Mono", "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf"),
        ("DejaVu Sans Mono", "/usr/share/fonts/TTF/DejaVuSansMono.ttf"),
        ("Liberation Mono", "/usr/share/fonts/truetype/liberation/LiberationMono-Regular.ttf"),
        ("Noto Sans", "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf"),
        ("DejaVu Sans", "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"),
        ("Menlo", "/System/Library/Fonts/Menlo.ttc"),
        ("Monaco", "/System/Library/Fonts/Monaco.ttf"),
    ];
    KNOWN.iter().copied().filter(|f| std::path::Path::new(f.1).is_file()).collect()
}

/// Fonts of this computer for the scripts the interface fonts lack.
const DEVANAGARI: &[&str] = &[
    "C:/Windows/Fonts/Nirmala.ttc",
    "C:/Windows/Fonts/Nirmala.ttf",
    "/usr/share/fonts/truetype/noto/NotoSansDevanagari-Regular.ttf",
    "/usr/share/fonts/noto/NotoSansDevanagari-Regular.ttf",
    "/usr/share/fonts/google-noto/NotoSansDevanagari-Regular.ttf",
    "/System/Library/Fonts/Kohinoor.ttc",
];
const TAMIL: &[&str] = &[
    "C:/Windows/Fonts/Nirmala.ttc",
    "C:/Windows/Fonts/Nirmala.ttf",
    "/usr/share/fonts/truetype/noto/NotoSansTamil-Regular.ttf",
    "/usr/share/fonts/noto/NotoSansTamil-Regular.ttf",
    "/usr/share/fonts/google-noto/NotoSansTamil-Regular.ttf",
    "/System/Library/Fonts/Supplemental/Tamil Sangam MN.ttc",
];

pub fn has_devanagari() -> bool {
    static FOUND: OnceLock<bool> = OnceLock::new();
    *FOUND.get_or_init(|| DEVANAGARI.iter().any(|p| std::path::Path::new(p).is_file()))
}

pub fn has_tamil() -> bool {
    static FOUND: OnceLock<bool> = OnceLock::new();
    *FOUND.get_or_init(|| TAMIL.iter().any(|p| std::path::Path::new(p).is_file()))
}

/// Use the platform's UI and code fonts when present (Segoe UI and Cascadia
/// Mono on Windows, DejaVu/Noto on Linux, SF/Menlo on macOS), keeping egui's
/// bundled fonts and emoji/symbol fonts as fallbacks.
pub fn install_fonts(ctx: &egui::Context, areas: &Fonts) {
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
        let mut data = FontData::from_owned(bytes);
        // The Mac's font defaults to its drawing for large headings, whose
        // letters are too close together at the size of an interface.
        if cfg!(target_os = "macos") {
            data.tweak.coords = egui::epaint::text::VariationCoords::new([(b"opsz", 17.0)]);
        }
        fonts.font_data.insert("system-ui".into(), Arc::new(data));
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
    for (name, list) in [("system-devanagari", DEVANAGARI), ("system-tamil", TAMIL)] {
        // One font (Nirmala) may hold both scripts; loading it once is enough.
        let Some(path) = list.iter().find(|p| std::path::Path::new(p).is_file()) else { continue };
        if name == "system-tamil" && DEVANAGARI.contains(path) && has_devanagari() {
            continue;
        }
        if let Ok(bytes) = std::fs::read(path) {
            fonts.font_data.insert(name.into(), Arc::new(FontData::from_owned(bytes)));
            for fam in [FontFamily::Proportional, FontFamily::Monospace] {
                fonts.families.entry(fam).or_default().push(name.into());
            }
        }
    }
    for area in Area::ALL {
        let own = match area {
            Area::Editor => &areas.editor,
            Area::Grid => &areas.grid,
            Area::Tree => &areas.tree,
            Area::Messages => &areas.messages,
        };
        let mut list = fonts.families[&area.generic()].clone();
        if !own.file.is_empty() {
            // Only a file that parses: a broken one would stop the program.
            match std::fs::read(&own.file).ok().filter(|b| is_font(b)) {
                Some(bytes) => {
                    fonts.font_data.insert(area.name().into(), Arc::new(FontData::from_owned(bytes)));
                    list.insert(0, area.name().into());
                }
                None => tracing::warn!("cannot use the font file {}", own.file),
            }
        }
        fonts.families.insert(FontFamily::Name(area.name().into()), list);
    }
    ctx.set_fonts(fonts);
    FAMILIES.store(true, Ordering::Relaxed);
}

/// Whether `bytes` start like a TrueType or OpenType font or collection and
/// hold the tables text needs.
fn is_font(bytes: &[u8]) -> bool {
    let tag = bytes.get(..4);
    let known = [&[0, 1, 0, 0][..], b"OTTO", b"true", b"ttcf"];
    let listed = |t: &[u8]| bytes.windows(4).take(2048).any(|w| w == t);
    tag.is_some_and(|t| known.contains(&t)) && (tag == Some(b"ttcf") || (listed(b"cmap") && listed(b"head")))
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

/// "none" and the tag colours; the new choice when one is clicked.
pub fn color_swatches(ui: &mut egui::Ui, current: Option<[u8; 3]>) -> Option<Option<[u8; 3]>> {
    let mut picked = None;
    ui.horizontal(|ui| {
        if ui.selectable_label(current.is_none(), crate::i18n::tr("none")).clicked() {
            picked = Some(None);
        }
        for c in TAG_COLORS {
            let (rect, r) = ui.allocate_exact_size(egui::vec2(18.0, 18.0), egui::Sense::click());
            ui.painter().rect_filled(rect, 4.0, rgb(c));
            if current == Some(c) {
                let st = Stroke::new(2.0, ui.visuals().strong_text_color());
                ui.painter().rect_stroke(rect, 4.0, st, egui::StrokeKind::Outside);
            }
            r.widget_info(|| {
                egui::WidgetInfo::selected(egui::Role::Button, true, current == Some(c), tr!("Colour {c}", c = format!("{:?}", c)))
            });
            if r.clicked() {
                picked = Some(Some(c));
            }
        }
    });
    picked
}

pub fn rgb(c: [u8; 3]) -> Color32 {
    Color32::from_rgb(c[0], c[1], c[2])
}

#[cfg(test)]
mod tests {
    /// Every non-ASCII character in the app's sources must be drawable with
    /// the bundled fonts alone (no system fonts), or it shows up as a box —
    /// on Linux and in Docker in particular.
    #[test]
    fn only_real_font_files_are_loaded() {
        assert!(!super::is_font(b"not a font"));
        assert!(!super::is_font(b"OTTO but nothing else"));
        let bundled = egui::FontDefinitions::default();
        assert!(bundled.font_data.values().all(|f| super::is_font((*f.font).as_ref())));
    }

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

    /// Two fingers on a trackpad cannot pull a list away from its corner.
    #[test]
    fn lists_stay_at_their_corner() {
        use egui::{Event, MouseWheelSource, MouseWheelUnit, TouchPhase};
        let ctx = egui::Context::default();
        ctx.all_styles_mut(super::lists);
        let frame = |events: Vec<Event>| {
            let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(200.0, 200.0));
            let input = egui::RawInput { events, screen_rect: Some(rect), ..Default::default() };
            let mut offset = egui::Vec2::ZERO;
            let mut out = ctx.run_ui(input, |ui| {
                let area = egui::ScrollArea::both().show(ui, |ui| ui.allocate_space(egui::vec2(900.0, 900.0)));
                offset = area.state.unclamped_offset();
            });
            out.textures_delta.clear();
            offset
        };
        let swipe = |x, y, phase| {
            let (unit, source) = (MouseWheelUnit::Point, MouseWheelSource::Trackpad);
            Event::MouseWheel { unit, delta: egui::vec2(x, y), phase, source, modifiers: Default::default() }
        };
        frame(vec![Event::PointerMoved(egui::pos2(100.0, 100.0))]);
        frame(vec![swipe(0.0, 0.0, TouchPhase::Start)]);
        for _ in 0..5 {
            let at = frame(vec![swipe(40.0, 40.0, TouchPhase::Move)]);
            assert_eq!(at, egui::Vec2::ZERO, "pulled away from the corner");
        }
        for _ in 0..5 {
            frame(vec![swipe(-20.0, -20.0, TouchPhase::Move)]);
        }
        assert!(frame(vec![]).min_elem() > 0.0, "scrolling itself still works");
    }
}

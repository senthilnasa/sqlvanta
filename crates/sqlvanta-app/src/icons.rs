//! Icons drawn with the painter, so they look the same on every platform and
//! scale with the display.

use crate::theme;
use egui::{pos2, vec2, Color32, CornerRadius, Pos2, Rect, Response, Sense, Shape, Stroke, StrokeKind, Ui};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Icon {
    Plug,
    NewQuery,
    Run,
    RunAll,
    RunEdit,
    Stop,
    TxnStart,
    Commit,
    Rollback,
    Refresh,
    User,
    DbImport,
    DbExport,
    DbSync,
    Database,
    Server,
    Folder,
    Table,
    TableAdd,
    TableEdit,
    TableKey,
    View,
    Procedure,
    Function,
    Trigger,
    Event,
    Column,
    Key,
    Index,
    Format,
    Clock,
    Builder,
    Diagram,
    Chart,
    RowAdd,
    RowCopy,
    Save,
    Trash,
    Undo,
    Grid,
    Form,
    Text,
    Filter,
    Export,
    Copy,
    Info,
    Message,
    Search,
}

const BLUE: Color32 = Color32::from_rgb(0x2f, 0x7d, 0xd1);
const GREEN: Color32 = Color32::from_rgb(0x2a, 0x9d, 0x5c);
const RED: Color32 = Color32::from_rgb(0xd6, 0x48, 0x48);
const AMBER: Color32 = Color32::from_rgb(0xe0, 0x9b, 0x1a);
const VIOLET: Color32 = Color32::from_rgb(0x7c, 0x5c, 0xd6);

/// Draw `icon` centred in `rect`. `tint` replaces every colour (disabled
/// buttons, or white icons on the coloured strips).
pub fn paint(p: &egui::Painter, rect: Rect, icon: Icon, dark: bool, tint: Option<Color32>) {
    let s = rect.width().min(rect.height()) / 16.0;
    let o = rect.center() - vec2(8.0, 8.0) * s;
    let at = |x: f32, y: f32| -> Pos2 { pos2(o.x + x * s, o.y + y * s) };
    let c = |col: Color32| tint.unwrap_or(col);
    let ink = c(if dark { Color32::from_gray(0xb8) } else { Color32::from_gray(0x5a) });
    let w = (1.3 * s).max(1.0);
    let line = |a: Pos2, b: Pos2, col: Color32| {
        p.line_segment([a, b], Stroke::new(w, col));
    };
    let path = |pts: Vec<Pos2>, col: Color32| {
        p.add(Shape::line(pts, Stroke::new(w, col)));
    };
    let poly = |pts: Vec<Pos2>, col: Color32| {
        p.add(Shape::convex_polygon(pts, col, Stroke::NONE));
    };
    let frame = |x0: f32, y0: f32, x1: f32, y1: f32, col: Color32| {
        p.rect_stroke(Rect::from_min_max(at(x0, y0), at(x1, y1)), CornerRadius::same(1), Stroke::new(w, col), StrokeKind::Middle);
    };
    let fill = |x0: f32, y0: f32, x1: f32, y1: f32, col: Color32| {
        p.rect_filled(Rect::from_min_max(at(x0, y0), at(x1, y1)), CornerRadius::same(1), col);
    };
    let db = |x: f32, y: f32, ww: f32, h: f32, col: Color32| {
        // Three stacked discs.
        let dh = h / 3.0;
        for i in 0..3 {
            let r = Rect::from_min_max(at(x, y + i as f32 * dh), at(x + ww, y + (i as f32 + 0.78) * dh));
            p.rect_filled(r, CornerRadius::same((1.8 * s) as u8), col);
        }
    };
    let table = |x0: f32, y0: f32, x1: f32, y1: f32| {
        fill(x0, y0, x1, y0 + 3.0, c(BLUE));
        frame(x0, y0, x1, y1, ink);
        let my = (y0 + 3.0 + y1) / 2.0;
        line(at(x0, my), at(x1, my), ink);
        let mx = (x0 + x1) / 2.0;
        line(at(mx, y0 + 3.0), at(mx, y1), ink);
    };
    let plus = |x: f32, y: f32, col: Color32| {
        p.circle_filled(at(x, y), 3.6 * s, c(col));
        let k = if tint.is_some() { theme::strip(dark) } else { Color32::WHITE };
        line(at(x - 2.0, y), at(x + 2.0, y), k);
        line(at(x, y - 2.0), at(x, y + 2.0), k);
    };
    let play = |x: f32, y: f32, h: f32, col: Color32| {
        poly(vec![at(x, y - h), at(x + h * 1.5, y), at(x, y + h)], c(col));
    };
    let arc = |cx: f32, cy: f32, r: f32, a0: f32, a1: f32, col: Color32| {
        let pts = (0..=14)
            .map(|i| {
                let a = a0 + (a1 - a0) * i as f32 / 14.0;
                at(cx + r * a.cos(), cy + r * a.sin())
            })
            .collect();
        path(pts, c(col));
    };
    let arrow_down = |x: f32, y0: f32, y1: f32, col: Color32| {
        line(at(x, y0), at(x, y1 - 1.5), c(col));
        poly(vec![at(x - 2.6, y1 - 3.0), at(x + 2.6, y1 - 3.0), at(x, y1)], c(col));
    };
    let arrow_up = |x: f32, y0: f32, y1: f32, col: Color32| {
        line(at(x, y1), at(x, y0 + 1.5), c(col));
        poly(vec![at(x - 2.6, y0 + 3.0), at(x, y0), at(x + 2.6, y0 + 3.0)], c(col));
    };
    let key = |x: f32, y: f32| {
        p.circle_stroke(at(x, y), 2.4 * s, Stroke::new(w * 1.2, c(AMBER)));
        line(at(x + 2.0, y + 1.6), at(x + 7.0, y + 6.0), c(AMBER));
        line(at(x + 5.2, y + 4.4), at(x + 6.6, y + 3.0), c(AMBER));
    };
    match icon {
        Icon::Plug => {
            fill(5.0, 5.0, 11.0, 9.5, c(GREEN));
            line(at(6.3, 5.0), at(6.3, 1.5), c(GREEN));
            line(at(9.7, 5.0), at(9.7, 1.5), c(GREEN));
            path(vec![at(8.0, 9.5), at(8.0, 12.0), at(5.0, 14.5)], c(GREEN));
        }
        Icon::NewQuery => {
            frame(2.5, 1.5, 11.0, 13.5, ink);
            for y in [4.5, 7.0, 9.5] {
                line(at(4.5, y), at(9.0, y), c(BLUE));
            }
            plus(11.5, 11.5, GREEN);
        }
        Icon::Run => play(4.0, 8.0, 6.0, GREEN),
        Icon::RunAll => {
            play(1.5, 8.0, 5.0, GREEN);
            play(8.0, 8.0, 5.0, GREEN);
        }
        Icon::RunEdit => {
            play(1.5, 6.0, 4.8, GREEN);
            table(7.5, 7.5, 15.0, 14.5);
        }
        Icon::Stop => fill(3.0, 3.0, 13.0, 13.0, c(RED)),
        Icon::Refresh => {
            arc(8.0, 8.0, 5.2, -2.6, 0.3, GREEN);
            arc(8.0, 8.0, 5.2, 0.55, 3.4, GREEN);
            poly(vec![at(11.0, 7.0), at(15.6, 7.0), at(13.2, 10.4)], c(GREEN));
            poly(vec![at(0.4, 9.0), at(5.0, 9.0), at(2.8, 5.6)], c(GREEN));
        }
        Icon::User => {
            p.circle_filled(at(8.0, 5.0), 3.0 * s, c(RED));
            poly(vec![at(2.5, 14.0), at(4.0, 10.0), at(6.5, 9.0), at(9.5, 9.0), at(12.0, 10.0), at(13.5, 14.0)], c(RED));
        }
        Icon::Database => db(3.0, 2.0, 10.0, 12.5, ink),
        Icon::DbImport => {
            db(1.0, 1.5, 9.0, 12.0, c(BLUE));
            arrow_down(12.5, 4.0, 14.5, GREEN);
        }
        Icon::DbExport => {
            db(1.0, 1.5, 9.0, 12.0, c(BLUE));
            arrow_up(12.5, 4.0, 14.5, GREEN);
        }
        Icon::DbSync => {
            db(0.5, 1.0, 7.0, 9.0, c(BLUE));
            db(8.5, 6.0, 7.0, 9.0, c(GREEN));
        }
        Icon::Server => {
            fill(3.0, 1.5, 13.0, 14.5, c(BLUE));
            let k = if tint.is_some() { theme::strip(dark) } else { Color32::WHITE };
            for y in [4.5, 7.0] {
                line(at(5.0, y), at(11.0, y), k);
            }
            p.circle_filled(at(8.0, 11.5), 1.1 * s, k);
        }
        Icon::Folder => {
            fill(1.5, 3.0, 7.0, 6.0, c(AMBER));
            fill(1.5, 4.8, 14.5, 13.0, c(AMBER));
        }
        Icon::Table => table(1.5, 2.5, 14.5, 13.5),
        Icon::TableAdd => {
            table(1.0, 1.5, 12.0, 11.5);
            plus(11.8, 11.8, GREEN);
        }
        Icon::TableEdit => {
            table(1.0, 1.5, 12.0, 11.5);
            line(at(8.0, 14.0), at(14.5, 7.5), c(RED));
            line(at(9.0, 15.0), at(15.3, 8.6), c(RED));
        }
        Icon::TableKey => {
            table(1.0, 1.5, 11.0, 11.5);
            key(8.5, 8.0);
        }
        Icon::View => {
            p.circle_stroke(at(4.6, 8.5), 2.9 * s, Stroke::new(w, c(GREEN)));
            p.circle_stroke(at(11.4, 8.5), 2.9 * s, Stroke::new(w, c(GREEN)));
            line(at(7.3, 8.0), at(8.7, 8.0), c(GREEN));
        }
        Icon::Procedure => {
            p.circle_stroke(at(8.0, 8.0), 3.6 * s, Stroke::new(w * 1.6, c(VIOLET)));
            for i in 0..8 {
                let a = i as f32 * std::f32::consts::FRAC_PI_4;
                line(at(8.0 + 4.4 * a.cos(), 8.0 + 4.4 * a.sin()), at(8.0 + 6.6 * a.cos(), 8.0 + 6.6 * a.sin()), c(VIOLET));
            }
        }
        Icon::Function => {
            path(vec![at(8.0, 2.0), at(6.2, 2.4), at(5.4, 4.5), at(4.4, 12.0), at(3.2, 14.0), at(1.8, 13.6)], c(RED));
            line(at(3.0, 6.5), at(8.0, 6.5), c(RED));
            line(at(9.0, 9.0), at(14.0, 14.0), c(RED));
            line(at(14.0, 9.0), at(9.0, 14.0), c(RED));
        }
        Icon::Trigger => {
            poly(vec![at(9.5, 1.0), at(3.0, 9.0), at(7.5, 9.0)], c(AMBER));
            poly(vec![at(8.0, 7.0), at(13.0, 7.0), at(6.0, 15.0)], c(AMBER));
        }
        Icon::Event | Icon::Clock => {
            p.circle_stroke(at(8.0, 8.0), 6.0 * s, Stroke::new(w, c(if icon == Icon::Event { BLUE } else { RED })));
            path(vec![at(8.0, 4.0), at(8.0, 8.0), at(11.0, 9.5)], ink);
        }
        Icon::Column => {
            frame(4.5, 2.5, 11.5, 13.5, ink);
            line(at(4.5, 6.0), at(11.5, 6.0), ink);
            line(at(4.5, 9.7), at(11.5, 9.7), ink);
        }
        Icon::Key => key(4.5, 5.0),
        Icon::Index => {
            for (y, len) in [(4.0, 9.0), (8.0, 6.5), (12.0, 4.0)] {
                line(at(3.5, y), at(3.5 + len, y), c(VIOLET));
            }
        }
        Icon::Format => {
            for (y, x) in [(3.0, 2.0), (6.0, 5.0), (9.0, 5.0), (12.0, 2.0)] {
                line(at(x, y), at(x + 8.0, y), c(BLUE));
            }
        }
        Icon::Builder => {
            frame(1.5, 2.0, 7.0, 8.0, c(BLUE));
            frame(9.0, 8.0, 14.5, 14.0, c(GREEN));
            path(vec![at(7.0, 5.0), at(11.7, 5.0), at(11.7, 8.0)], ink);
        }
        Icon::Diagram => {
            frame(5.0, 1.5, 11.0, 5.5, c(BLUE));
            frame(1.0, 10.5, 7.0, 14.5, c(RED));
            frame(9.0, 10.5, 15.0, 14.5, c(AMBER));
            path(vec![at(4.0, 10.5), at(4.0, 8.0), at(12.0, 8.0), at(12.0, 10.5)], ink);
            line(at(8.0, 5.5), at(8.0, 8.0), ink);
        }
        Icon::Chart => {
            path(vec![at(2.0, 2.0), at(2.0, 14.0), at(14.5, 14.0)], ink);
            path(vec![at(4.0, 11.0), at(7.0, 6.5), at(9.5, 9.0), at(13.5, 3.5)], c(BLUE));
        }
        Icon::RowAdd => {
            frame(1.5, 3.0, 13.0, 7.0, ink);
            plus(11.0, 11.0, GREEN);
        }
        Icon::RowCopy | Icon::Copy => {
            frame(2.0, 2.0, 9.5, 10.0, ink);
            fill(6.0, 6.0, 13.5, 14.0, c(BLUE));
        }
        Icon::TxnStart => {
            frame(2.0, 2.0, 14.0, 14.0, ink);
            play(5.5, 8.0, 3.5, GREEN);
        }
        Icon::Commit => {
            frame(2.0, 2.0, 14.0, 14.0, ink);
            path(vec![at(4.5, 8.0), at(7.0, 11.0), at(11.5, 5.0)], c(GREEN));
        }
        Icon::Rollback => {
            frame(2.0, 2.0, 14.0, 14.0, ink);
            arc(8.0, 8.5, 3.2, -std::f32::consts::PI, std::f32::consts::FRAC_PI_2, RED);
            poly(vec![at(2.8, 7.8), at(6.8, 7.8), at(4.8, 10.8)], c(RED));
        }
        Icon::Save => {
            fill(2.0, 2.0, 14.0, 14.0, c(BLUE));
            let k = if tint.is_some() { theme::strip(dark) } else { Color32::WHITE };
            fill(5.0, 2.0, 11.0, 6.0, k);
            fill(4.5, 9.0, 11.5, 14.0, k);
        }
        Icon::Trash => {
            fill(3.5, 5.0, 12.5, 14.5, c(RED));
            line(at(2.0, 3.6), at(14.0, 3.6), c(RED));
            line(at(6.0, 2.0), at(10.0, 2.0), c(RED));
        }
        Icon::Undo => {
            arc(8.5, 9.0, 4.6, -2.4, 1.6, AMBER);
            poly(vec![at(1.8, 6.4), at(7.2, 7.8), at(5.6, 2.6)], c(AMBER));
        }
        Icon::Grid => {
            for (x, y) in [(2.0, 2.5), (8.7, 2.5), (2.0, 8.7), (8.7, 8.7)] {
                fill(x, y, x + 5.3, y + 4.8, c(BLUE));
            }
        }
        Icon::Form => {
            frame(1.5, 2.5, 14.5, 13.5, ink);
            for y in [6.0, 10.0] {
                line(at(3.5, y), at(5.5, y), c(BLUE));
                line(at(7.0, y), at(12.5, y), ink);
            }
        }
        Icon::Text => {
            frame(1.5, 2.5, 14.5, 13.5, ink);
            for (y, x) in [(5.5, 12.0), (8.0, 9.0), (10.5, 11.0)] {
                line(at(4.0, y), at(x, y), ink);
            }
        }
        Icon::Filter => poly(vec![at(1.5, 2.5), at(14.5, 2.5), at(9.5, 8.5), at(9.5, 14.0), at(6.5, 12.0), at(6.5, 8.5)], c(GREEN)),
        Icon::Export => {
            path(vec![at(4.0, 7.0), at(2.0, 7.0), at(2.0, 14.0), at(14.0, 14.0), at(14.0, 7.0), at(12.0, 7.0)], ink);
            arrow_up(8.0, 1.5, 10.5, GREEN);
        }
        Icon::Info => {
            p.circle_filled(at(8.0, 8.0), 6.4 * s, c(BLUE));
            let k = if tint.is_some() { theme::strip(dark) } else { Color32::WHITE };
            line(at(8.0, 7.0), at(8.0, 11.5), k);
            p.circle_filled(at(8.0, 4.6), 0.9 * s, k);
        }
        Icon::Message => {
            frame(1.5, 2.5, 14.5, 11.0, c(BLUE));
            path(vec![at(4.5, 11.0), at(4.5, 14.0), at(8.0, 11.0)], c(BLUE));
            line(at(4.0, 5.5), at(12.0, 5.5), ink);
            line(at(4.0, 8.0), at(9.5, 8.0), ink);
        }
        Icon::Search => {
            p.circle_stroke(at(6.5, 6.5), 4.2 * s, Stroke::new(w * 1.2, c(BLUE)));
            line(at(9.6, 9.6), at(14.0, 14.0), c(BLUE));
        }
    }
}

/// A flat icon button. `on` draws it pressed (toggle groups).
pub fn button(ui: &mut Ui, icon: Icon, size: f32, enabled: bool, on: bool, tip: &str) -> Response {
    let pad = 4.0;
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(vec2(size + pad * 2.0, size + pad * 2.0), sense);
    if ui.is_rect_visible(rect) {
        let v = ui.visuals();
        if on {
            ui.painter().rect(
                rect,
                3.0,
                v.selection.bg_fill.gamma_multiply(0.6),
                Stroke::new(1.0, crate::theme::ACCENT),
                StrokeKind::Inside,
            );
        } else if enabled && resp.hovered() {
            ui.painter().rect(rect, 3.0, v.widgets.hovered.weak_bg_fill, v.widgets.hovered.bg_stroke, StrokeKind::Inside);
        }
        let tint = (!enabled).then(|| v.weak_text_color().gamma_multiply(0.45));
        paint(ui.painter(), rect.shrink(pad), icon, v.dark_mode, tint);
    }
    let tip = keys(tip);
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, &tip));
    resp.on_hover_text(tip)
}

/// An icon as an inline, non-interactive widget.
pub fn show(ui: &mut Ui, icon: Icon, size: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    paint(ui.painter(), rect, icon, ui.visuals().dark_mode, None);
}

/// The space of a menu entry's icon, with the icon when there is one. It has a
/// size of its own, so the text starts at the same place in every font.
fn icon_atom<'a>(icon: Option<Icon>, enabled: bool) -> egui::Atom<'a> {
    egui::Atom::paint(vec2(18.0, 15.0), move |ui, args| {
        if let Some(i) = icon {
            let rect = Rect::from_min_size(args.rect.min, vec2(15.0, 15.0));
            let tint = (!enabled).then(|| ui.visuals().weak_text_color().gamma_multiply(0.5));
            paint(ui.painter(), rect, i, ui.visuals().dark_mode, tint);
        }
    })
}

/// Label of a submenu or plain button, in line with the entries that have icons.
pub fn indented<'a>(label: impl Into<String>) -> (egui::Atom<'a>, String) {
    (icon_atom(None, true), label.into())
}

/// Shortcuts as the keyboard of this computer names them: a Mac has Cmd and
/// Option where the others have Ctrl and Alt.
pub fn keys(text: &str) -> String {
    if cfg!(target_os = "macos") {
        mac_keys(text)
    } else {
        text.to_string()
    }
}

fn mac_keys(text: &str) -> String {
    // Cmd+Space opens Spotlight, so these two stay on Ctrl.
    text.replace("Ctrl+", "Cmd+")
        .replace("Alt+", "Option+")
        .replace("Cmd+Space", "Ctrl+Space")
        .replace("Cmd+Shift+Space", "Ctrl+Shift+Space")
}

/// A menu entry with an icon and its shortcut on the right.
pub fn menu_item(ui: &mut Ui, enabled: bool, icon: Option<Icon>, label: &str, shortcut: &str) -> bool {
    let atoms = (icon_atom(icon, enabled), label);
    let r = ui.add_enabled(enabled, egui::Button::new(atoms).shortcut_text(keys(shortcut)).min_size(vec2(230.0, 0.0)));
    if r.clicked() {
        ui.close();
        return true;
    }
    false
}

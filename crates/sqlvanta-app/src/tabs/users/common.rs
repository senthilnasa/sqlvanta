//! What both user manager screens draw the same way.

use crate::i18n::tr;
use egui::{Key, RichText, Sense};

use crate::icons::{self, Icon};
use crate::theme;

/// One line of the object tree.
pub struct Line<'a> {
    pub depth: usize,
    pub label: &'a str,
    /// Muted text after the label.
    pub note: &'a str,
    pub icon: Icon,
    /// `Some(open)` when the line can be expanded.
    pub open: Option<bool>,
    pub selected: bool,
    /// The object holds privileges.
    pub marked: bool,
}

#[derive(Default)]
pub struct Clicked {
    pub toggle: bool,
    pub select: bool,
}

pub fn row_height(ui: &egui::Ui) -> f32 {
    ui.text_style_height(&egui::TextStyle::Body) + 6.0
}

pub fn tree_line(ui: &mut egui::Ui, h: f32, line: Line) -> Clicked {
    let mut out = Clicked::default();
    ui.horizontal(|ui| {
        ui.set_height(h);
        ui.spacing_mut().item_spacing.x = 3.0;
        ui.add_space(line.depth as f32 * 16.0);
        match line.open {
            Some(open) => {
                let arrow = if open { "⏷" } else { "⏵" };
                out.toggle = ui.add_sized([14.0, h], egui::Button::new(arrow).frame(false)).clicked();
            }
            None => ui.add_space(17.0),
        }
        let (r, _) = ui.allocate_exact_size(egui::vec2(16.0, 16.0), Sense::hover());
        icons::paint(ui.painter(), r, line.icon, ui.visuals().dark_mode, None);
        let mut text = RichText::new(line.label);
        // Objects with privileges stand out.
        if line.marked {
            text = text.strong().color(theme::ACCENT);
        }
        let r = ui.selectable_label(line.selected, text);
        out.select = r.clicked();
        out.toggle |= r.double_clicked() && line.open.is_some();
        if !line.note.is_empty() {
            ui.label(RichText::new(line.note).color(theme::muted(ui)));
        }
    });
    out
}

/// The statements about to run. `Some(true)` = run them, `Some(false)` = cancel.
pub fn preview_modal(
    ctx: &egui::Context,
    id: egui::Id,
    title: &str,
    warnings: &[String],
    sql: &str,
    ok: &str,
    danger: bool,
) -> Option<bool> {
    let mut answer = None;
    egui::Modal::new(id).show(ctx, |ui| {
        ui.set_width(620.0);
        ui.heading(title);
        for w in warnings {
            ui.colored_label(theme::warning(), w);
        }
        ui.label(tr("The following SQL will be executed:"));
        egui::ScrollArea::vertical().max_height(300.0).show(ui, |ui| {
            ui.add(egui::TextEdit::multiline(&mut &*sql).font(egui::TextStyle::Monospace).desired_width(f32::INFINITY));
        });
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            let ok = if danger { RichText::new(ok).color(theme::danger()) } else { RichText::new(ok) };
            if ui.button(ok).clicked() {
                answer = Some(true);
            }
            if ui.button(tr("Cancel")).clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                answer = Some(false);
            }
        });
    });
    answer
}

//! SQL code editor: syntax highlighting, line numbers, current-statement
//! detection and an autocomplete popup.

use egui::text::{CCursor, CCursorRange};
use egui::{FontId, Key, Modifiers, RichText, TextEdit};

use crate::theme;

/// One completion candidate.
#[derive(Debug, Clone, PartialEq)]
pub struct CompletionItem {
    pub label: String,
    pub insert: String,
    pub detail: String,
    pub kind: &'static str,
}

/// Short glyph for a completion kind.
pub fn kind_icon(kind: &str) -> &'static str {
    match kind {
        "keyword" => "K",
        "database" => "D",
        "table" => "T",
        "view" => "V",
        "column" => "c",
        "function" => "ƒ",
        "snippet" => "✂",
        _ => "·",
    }
}

fn kind_color(kind: &str) -> egui::Color32 {
    match kind {
        "keyword" => theme::ACCENT,
        "database" | "table" | "view" => theme::SUCCESS,
        "column" => theme::WARNING,
        _ => egui::Color32::GRAY,
    }
}

/// Completions for the text before the cursor.
#[derive(Debug, Clone, Default)]
pub struct Completions {
    /// Byte offset where the replaced word starts.
    pub replace_start: usize,
    pub items: Vec<CompletionItem>,
}

#[derive(Default)]
pub struct EditorState {
    pub popup_open: bool,
    popup_selected: usize,
    completions: Completions,
    /// Cursor position (byte offset) after the last frame.
    pub cursor: usize,
    /// Selected byte range, if any.
    pub selection: Option<std::ops::Range<usize>>,
    /// Byte range to highlight as an error (from the last execution).
    pub error_range: Option<std::ops::Range<usize>>,
    pending_cursor: Option<usize>,
}

pub struct EditorOutput {
    pub response: egui::Response,
    pub changed: bool,
}

fn char_to_byte(s: &str, ci: usize) -> usize {
    s.char_indices().nth(ci).map(|(b, _)| b).unwrap_or(s.len())
}

fn byte_to_char(s: &str, bi: usize) -> usize {
    s[..bi.min(s.len())].chars().count()
}

impl EditorState {
    pub fn open_completions(&mut self, c: Completions) {
        self.popup_open = !c.items.is_empty();
        self.popup_selected = 0;
        self.completions = c;
    }

    pub fn close_completions(&mut self) {
        self.popup_open = false;
    }

    /// Move the cursor to a byte offset on the next frame.
    pub fn set_cursor(&mut self, byte: usize) {
        self.pending_cursor = Some(byte);
    }
}

/// Draw the editor. `complete` is called when the user presses
/// Ctrl+Space or types a `.` / letter after which completion is useful.
pub fn code_editor(
    ui: &mut egui::Ui,
    id: egui::Id,
    text: &mut String,
    state: &mut EditorState,
    font_size: f32,
    show_line_numbers: bool,
    dark: bool,
    complete: &mut dyn FnMut(&str, usize) -> Completions,
) -> EditorOutput {
    let colors = theme::syntax(dark);
    let font = FontId::monospace(font_size);

    // Keys for the popup must be consumed before the TextEdit sees them.
    let mut accept = false;
    if state.popup_open {
        let n = state.completions.items.len().max(1);
        ui.input_mut(|i| {
            if i.consume_key(Modifiers::NONE, Key::ArrowDown) {
                state.popup_selected = (state.popup_selected + 1) % n;
            }
            if i.consume_key(Modifiers::NONE, Key::ArrowUp) {
                state.popup_selected = (state.popup_selected + n - 1) % n;
            }
            if i.consume_key(Modifiers::NONE, Key::Enter) || i.consume_key(Modifiers::NONE, Key::Tab) {
                accept = true;
            }
            if i.consume_key(Modifiers::NONE, Key::Escape) {
                state.popup_open = false;
            }
        });
    }
    let ctrl_space = ui.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Space));

    if accept {
        if let Some(item) = state.completions.items.get(state.popup_selected).cloned() {
            let start = state.completions.replace_start.min(state.cursor).min(text.len());
            let end = state.cursor.min(text.len());
            text.replace_range(start..end, &item.insert);
            state.pending_cursor = Some(start + item.insert.len());
        }
        state.popup_open = false;
    }

    let mut layouter = |ui: &egui::Ui, buf: &dyn egui::TextBuffer, wrap_width: f32| {
        let mut job = crate::widgets::highlight::layout(buf.as_str(), font.clone(), &colors);
        job.wrap.max_width = wrap_width;
        ui.fonts_mut(|f| f.layout_job(job))
    };

    let mut changed = false;
    let rows = text.lines().count().max(1);
    let out = egui::ScrollArea::both()
        .id_salt(id.with("scroll"))
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.horizontal_top(|ui| {
                if show_line_numbers {
                    let mut nums = String::with_capacity(rows * 4);
                    for n in 1..=rows {
                        nums.push_str(&format!("{n}\n"));
                    }
                    ui.add(
                        egui::Label::new(
                            RichText::new(nums)
                                .font(FontId::monospace(font_size))
                                .color(theme::muted(ui)),
                        )
                        .selectable(false),
                    );
                }
                let te = TextEdit::multiline(text)
                    .id(id)
                    .code_editor()
                    .font(FontId::monospace(font_size))
                    .desired_width(f32::INFINITY)
                    .desired_rows(20)
                    .lock_focus(true)
                    .frame(egui::Frame::NONE)
                    .layouter(&mut layouter);
                te.show(ui)
            })
            .inner
        })
        .inner;

    changed |= out.response.response.changed();

    // Apply a requested cursor position.
    if let Some(b) = state.pending_cursor.take() {
        if let Some(mut st) = egui::TextEdit::load_state(ui.ctx(), id) {
            let c = CCursor::new(byte_to_char(text, b));
            st.cursor.set_char_range(Some(CCursorRange::one(c)));
            st.store(ui.ctx(), id);
            ui.ctx().memory_mut(|m| m.request_focus(id));
        }
    }

    if let Some(r) = out.cursor_range {
        let a = char_to_byte(text, r.primary.index.0);
        let b = char_to_byte(text, r.secondary.index.0);
        state.cursor = a;
        state.selection = if a != b { Some(a.min(b)..a.max(b)) } else { None };
    }

    // Auto-trigger completion after typing a dot or a few word characters.
    if out.response.changed() || ctrl_space {
        let before = &text[..state.cursor.min(text.len())];
        let last = before.chars().last();
        let word_len = before
            .chars()
            .rev()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .count();
        if ctrl_space || last == Some('.') || (word_len >= 2 && last.map(|c| c.is_alphanumeric() || c == '_').unwrap_or(false)) {
            let c = complete(text, state.cursor);
            state.open_completions(c);
        } else if !last.map(|c| c.is_alphanumeric() || c == '_').unwrap_or(false) {
            state.popup_open = false;
        }
    }

    // Popup under the cursor.
    if state.popup_open && out.response.has_focus() {
        let cursor_rect = out
            .cursor_range
            .map(|r| out.galley.pos_from_cursor(r.primary))
            .map(|r| r.translate(out.galley_pos.to_vec2()))
            .unwrap_or(out.response.rect);
        let mut clicked = None;
        egui::Area::new(id.with("completion"))
            .order(egui::Order::Foreground)
            .fixed_pos(cursor_rect.left_bottom() + egui::vec2(0.0, 2.0))
            .show(ui.ctx(), |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.set_min_width(260.0);
                    egui::ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
                        for (i, item) in state.completions.items.iter().enumerate().take(200) {
                            let sel = i == state.popup_selected;
                            let r = ui.horizontal(|ui| {
                                ui.label(RichText::new(kind_icon(item.kind)).color(kind_color(item.kind)));
                                let lab = ui.selectable_label(sel, RichText::new(&item.label).monospace());
                                if !item.detail.is_empty() {
                                    ui.label(RichText::new(&item.detail).small().color(theme::muted(ui)));
                                }
                                lab
                            });
                            if sel {
                                r.inner.scroll_to_me(None);
                            }
                            if r.inner.clicked() {
                                clicked = Some(i);
                            }
                        }
                    });
                });
            });
        if let Some(i) = clicked {
            if let Some(item) = state.completions.items.get(i).cloned() {
                let start = state.completions.replace_start.min(state.cursor).min(text.len());
                let end = state.cursor.min(text.len());
                text.replace_range(start..end, &item.insert);
                state.pending_cursor = Some(start + item.insert.len());
                changed = true;
            }
            state.popup_open = false;
        }
    }

    EditorOutput {
        response: out.response.response,
        changed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icons() {
        assert_eq!(kind_icon("table"), "T");
        assert_eq!(kind_icon("zzz"), "·");
    }
}

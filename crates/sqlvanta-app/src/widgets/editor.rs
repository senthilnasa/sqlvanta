//! SQL code editor: syntax highlighting, line numbers, current-statement
//! detection and an autocomplete popup.

use egui::text::{CCursor, CCursorRange};
use egui::{Key, Modifiers, RichText, TextEdit};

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
    pending_select: Option<std::ops::Range<usize>>,
    pub find: Option<FindBar>,
    pub goto: Option<String>,
    id: Option<egui::Id>,
}

/// Find / replace bar.
#[derive(Default, Clone)]
pub struct FindBar {
    pub needle: String,
    pub replacement: String,
    pub replace: bool,
    pub case: bool,
    pub focus: bool,
    pub message: String,
}

/// Next occurrence of `needle` at or after `from`, wrapping around.
pub fn find_next(text: &str, needle: &str, from: usize, case: bool) -> Option<std::ops::Range<usize>> {
    if needle.is_empty() {
        return None;
    }
    // ASCII lower-casing keeps byte offsets valid.
    let (t, n) = if case { (text.to_string(), needle.to_string()) } else { (text.to_ascii_lowercase(), needle.to_ascii_lowercase()) };
    let from = (from.min(t.len())..=t.len()).find(|i| t.is_char_boundary(*i)).unwrap_or(t.len());
    let i = t[from..].find(&n).map(|i| i + from).or_else(|| t.find(&n))?;
    Some(i..i + n.len())
}

/// Replace every occurrence; returns the new text and the count.
pub fn replace_all(text: &str, needle: &str, with: &str, case: bool) -> (String, usize) {
    let mut out = String::with_capacity(text.len());
    let (mut pos, mut count) = (0, 0);
    while let Some(r) = find_next(text, needle, pos, case) {
        if r.start < pos {
            break;
        }
        out.push_str(&text[pos..r.start]);
        out.push_str(with);
        pos = r.end;
        count += 1;
    }
    out.push_str(&text[pos..]);
    (out, count)
}

#[allow(dead_code)] // part of the widget API; callers read what they need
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

    /// Move the cursor to a byte offset on the next frame.
    pub fn set_cursor(&mut self, byte: usize) {
        self.pending_select = Some(byte..byte);
    }

    /// Select a byte range (and scroll to it) on the next frame.
    pub fn select(&mut self, r: std::ops::Range<usize>) {
        self.pending_select = Some(r);
    }

    /// Give the editor the keyboard focus.
    pub fn focus(&self, ctx: &egui::Context) {
        if let Some(id) = self.id {
            ctx.memory_mut(|m| m.request_focus(id));
        }
    }

    /// Widget id of the text field, once drawn.
    pub fn widget_id(&self) -> Option<egui::Id> {
        self.id
    }

    /// Line and column of the cursor, from 1.
    pub fn line_col(&self, text: &str) -> (usize, usize) {
        let before = text.get(..self.cursor.min(text.len())).unwrap_or(text);
        let line = before.matches('\n').count() + 1;
        let col = before.rsplit('\n').next().unwrap_or("").chars().count() + 1;
        (line, col)
    }

    /// Replace the selection (or the word range given) and move behind it.
    pub fn insert(&mut self, text: &mut String, s: &str) {
        let r = self.selection.take().unwrap_or(self.cursor..self.cursor);
        let r = r.start.min(text.len())..r.end.min(text.len());
        text.replace_range(r.clone(), s);
        self.cursor = r.start + s.len();
        self.set_cursor(self.cursor);
    }

    /// Rewrite the selected lines (or the cursor's line) with `f`.
    pub fn map_lines(&mut self, text: &mut String, f: impl Fn(&str) -> String) {
        let r = self.selection.clone().unwrap_or(self.cursor..self.cursor);
        let start = text[..r.start.min(text.len())].rfind('\n').map(|i| i + 1).unwrap_or(0);
        let end = text[r.end.min(text.len())..].find('\n').map(|i| i + r.end).unwrap_or(text.len());
        let new = text[start..end].split('\n').map(&f).collect::<Vec<_>>().join("\n");
        text.replace_range(start..end, &new);
        self.selection = Some(start..start + new.len());
        self.select(start..start + new.len());
    }

    /// Rewrite the selected text.
    pub fn map_selection(&mut self, text: &mut String, f: impl Fn(&str) -> String) {
        if let Some(r) = self.selection.clone().filter(|r| r.end <= text.len()) {
            let new = f(&text[r.clone()]);
            text.replace_range(r.clone(), &new);
            self.selection = Some(r.start..r.start + new.len());
            self.select(r.start..r.start + new.len());
        }
    }

    pub fn find_from_cursor(&mut self, text: &str) {
        let from = self.selection.as_ref().map(|s| s.end).unwrap_or(self.cursor);
        let Some(f) = &mut self.find else { return };
        match find_next(text, &f.needle, from, f.case) {
            Some(r) => {
                f.message.clear();
                self.selection = Some(r.clone());
                self.select(r);
            }
            None => f.message = "Not found".into(),
        }
    }

    /// Draw the find / replace and go-to-line bars, if open.
    pub fn bars(&mut self, ui: &mut egui::Ui, text: &mut String) {
        let esc = ui.input(|i| i.key_pressed(Key::Escape));
        let enter = ui.input(|i| i.key_pressed(Key::Enter));
        if let Some(mut f) = self.find.take() {
            let (mut close, mut next, mut one, mut all) = (false, false, false, false);
            ui.horizontal(|ui| {
                ui.label("Find");
                let r = ui.add(TextEdit::singleline(&mut f.needle).desired_width(180.0));
                if std::mem::take(&mut f.focus) {
                    r.request_focus();
                }
                next |= r.lost_focus() && enter;
                close |= r.lost_focus() && esc;
                if f.replace {
                    ui.label("Replace with");
                    ui.add(TextEdit::singleline(&mut f.replacement).desired_width(180.0));
                }
                ui.checkbox(&mut f.case, "Match case");
                next |= ui.button("Find next").on_hover_text("F3").clicked();
                if f.replace {
                    one = ui.button("Replace").clicked();
                    all = ui.button("Replace all").clicked();
                }
                close |= ui.button("Close").clicked();
                ui.label(RichText::new(&f.message).color(theme::muted(ui)));
            });
            if one {
                if let Some(r) = self
                    .selection
                    .clone()
                    .filter(|r| text.get(r.clone()).is_some_and(|s| if f.case { s == f.needle } else { s.eq_ignore_ascii_case(&f.needle) }))
                {
                    text.replace_range(r.clone(), &f.replacement);
                    self.cursor = r.start + f.replacement.len();
                    self.selection = None;
                }
                next = true;
            }
            if all {
                let (t, n) = replace_all(text, &f.needle, &f.replacement, f.case);
                *text = t;
                self.selection = None;
                f.message = format!("{n} replaced");
            }
            self.find = Some(f);
            if next {
                self.find_from_cursor(text);
            }
            if close {
                self.find = None;
                self.focus(ui.ctx());
            }
        }
        if let Some(mut g) = self.goto.take() {
            let mut done = esc;
            ui.horizontal(|ui| {
                ui.label("Go to line");
                let r = ui.add(TextEdit::singleline(&mut g).desired_width(70.0));
                if (r.lost_focus() && enter) || ui.button("Go").clicked() {
                    if let Ok(n) = g.trim().parse::<usize>() {
                        let b: usize = text.split_inclusive('\n').take(n.saturating_sub(1)).map(str::len).sum();
                        self.set_cursor(b);
                    }
                    done = true;
                } else if !r.has_focus() && g.is_empty() {
                    r.request_focus();
                }
                done |= ui.button("Close").clicked();
            });
            if !done {
                self.goto = Some(g);
            }
        }
    }
}

/// Draw the editor. `complete` is called when the user presses
/// Ctrl+Space or types a `.` / letter after which completion is useful.
#[allow(clippy::too_many_arguments)]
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
    if let Some(bg) = theme::editor_bg(dark) {
        ui.painter().rect_filled(ui.available_rect_before_wrap(), 0.0, bg);
    }
    let font = theme::font(theme::Area::Editor, font_size);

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
            state.set_cursor(start + item.insert.len());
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
                        egui::Label::new(RichText::new(nums).font(theme::font(theme::Area::Editor, font_size)).color(theme::muted(ui)))
                            .selectable(false),
                    );
                }
                let te = TextEdit::multiline(text)
                    .id(id)
                    .code_editor()
                    .font(theme::font(theme::Area::Editor, font_size))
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
    state.id = Some(id);
    if let Some(r) = state.pending_select.take() {
        if let Some(mut st) = egui::TextEdit::load_state(ui.ctx(), id) {
            let (a, b) = (CCursor::new(byte_to_char(text, r.start)), CCursor::new(byte_to_char(text, r.end)));
            st.cursor.set_char_range(Some(CCursorRange::two(a, b)));
            st.store(ui.ctx(), id);
            ui.ctx().memory_mut(|m| m.request_focus(id));
        }
    }

    if let Some(r) = out.cursor_range.filter(|_| out.response.has_focus()) {
        let a = char_to_byte(text, r.primary.index.0);
        let b = char_to_byte(text, r.secondary.index.0);
        state.cursor = a;
        state.selection = if a != b { Some(a.min(b)..a.max(b)) } else { None };
    }

    // Auto-trigger completion after typing a dot or a few word characters.
    if out.response.changed() || ctrl_space {
        let before = &text[..state.cursor.min(text.len())];
        let last = before.chars().last();
        let word_len = before.chars().rev().take_while(|c| c.is_alphanumeric() || *c == '_').count();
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
                state.set_cursor(start + item.insert.len());
                changed = true;
            }
            state.popup_open = false;
        }
    }

    EditorOutput { response: out.response.response, changed }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_and_replace() {
        let t = "é Foo foo";
        assert_eq!(find_next(t, "foo", 0, false), Some(3..6));
        assert_eq!(find_next(t, "foo", 0, true), Some(7..10));
        assert_eq!(find_next(t, "foo", 8, false), Some(3..6));
        assert_eq!(replace_all(t, "foo", "xfoo", false), ("é xfoo xfoo".into(), 2));
        assert_eq!(replace_all(t, "", "x", false).1, 0);
    }

    #[test]
    fn line_edits() {
        let mut t = "a\nb\nc".to_string();
        let mut e = EditorState { cursor: 2, ..Default::default() };
        e.map_lines(&mut t, |l| format!("-- {l}"));
        assert_eq!(t, "a\n-- b\nc");
        assert_eq!(EditorState { cursor: 3, ..Default::default() }.line_col("ab\ncd"), (2, 1));
    }

    #[test]
    fn icons() {
        assert_eq!(kind_icon("table"), "T");
        assert_eq!(kind_icon("zzz"), "·");
    }
}

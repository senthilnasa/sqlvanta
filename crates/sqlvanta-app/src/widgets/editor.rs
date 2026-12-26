//! SQL code editor: syntax highlighting, line numbers, current-statement
//! detection and an autocomplete popup.

use crate::i18n::tr;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::Arc;

use egui::text::{CCursor, CCursorRange};
use egui::{FontId, Key, Modifiers, RichText, TextEdit};
use regex::{Regex, RegexBuilder};
use sqlvanta_core::complete::{builtin_signature, call_at};
use sqlvanta_core::config::Settings;
use sqlvanta_core::sql::format::{format_sql_with, KeywordCase};

use crate::theme;
use crate::widgets::highlight::{self, Marks};

/// Editor preferences in effect.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EditorOptions {
    pub wrap: bool,
    pub tab_width: usize,
    pub spaces: bool,
    pub auto_indent: bool,
    pub autocomplete: bool,
}

impl Default for EditorOptions {
    fn default() -> Self {
        Self::from(&Settings::default())
    }
}

impl From<&Settings> for EditorOptions {
    fn from(s: &Settings) -> Self {
        Self {
            wrap: s.word_wrap,
            tab_width: s.tab_width.clamp(1, 8),
            spaces: s.spaces_for_tabs,
            auto_indent: s.auto_indent,
            autocomplete: s.autocomplete,
        }
    }
}

impl EditorOptions {
    /// Text of one indent step.
    fn unit(&self) -> String {
        if self.spaces {
            " ".repeat(self.tab_width)
        } else {
            "\t".to_string()
        }
    }
}

/// The editor, formatter, execution and profiler preferences. Returns true
/// when something changed.
pub fn editor_settings_ui(ui: &mut egui::Ui, s: &mut Settings) -> bool {
    let before = s.clone();
    ui.strong(tr("SQL editor"));
    ui.checkbox(&mut s.word_wrap, tr("Word wrap"));
    ui.checkbox(&mut s.show_line_numbers, tr("Line numbers"));
    ui.checkbox(&mut s.auto_indent, tr("Auto-indent new lines"));
    ui.checkbox(&mut s.autocomplete, tr("Autocomplete while typing (Ctrl+Space always works)"));
    ui.horizontal(|ui| {
        ui.label(tr("Tab width"));
        ui.add(egui::DragValue::new(&mut s.tab_width).range(1..=8));
        ui.checkbox(&mut s.spaces_for_tabs, tr("Insert spaces for tabs"));
    });
    ui.add_space(8.0);
    ui.strong(tr("Query execution"));
    ui.checkbox(&mut s.keep_editor_focus, tr("Keep focus on SQL editor after query execution"));
    ui.checkbox(&mut s.stop_on_error, tr("Halt execution of queries on error"));
    ui.checkbox(&mut s.query_profiler, tr("Query profiler: profile every single SELECT"));
    ui.add_space(8.0);
    ui.strong(tr("SQL formatter"));
    let f = &mut s.format;
    ui.horizontal(|ui| {
        ui.label(tr("Keywords"));
        for (v, l) in [(KeywordCase::Upper, "UPPER"), (KeywordCase::Lower, "lower"), (KeywordCase::Unchanged, tr("As typed"))] {
            ui.radio_value(&mut f.keyword_case, v, l);
        }
    });
    ui.horizontal(|ui| {
        ui.label(tr("Indent"));
        ui.add_enabled(!f.tabs, egui::DragValue::new(&mut f.indent).range(1..=8).suffix(tr(" spaces")));
        ui.checkbox(&mut f.tabs, tr("Use tabs"));
    });
    ui.horizontal(|ui| {
        ui.label(tr("Column and table lists"));
        ui.radio_value(&mut f.stacked, true, tr("Stacked"));
        ui.radio_value(&mut f.stacked, false, tr("Not stacked"));
    });
    ui.horizontal(|ui| {
        ui.label(tr("Line breaks between queries"));
        ui.add(egui::DragValue::new(&mut f.lines_between).range(1..=4));
    });
    ui.label(tr("Preview"));
    let sample = "select id, name, count(*) as total from users u join teams t on t.id = u.team_id where u.active = 1 and t.id > 2 group by id, name order by total desc; select 1;";
    let preview = format_sql_with(sample, f);
    egui::Frame::new().fill(ui.visuals().extreme_bg_color).inner_margin(6.0).show(ui, |ui| {
        let colors = theme::syntax(ui.visuals().dark_mode);
        let job = highlight::layout(&preview, FontId::monospace(s.font_size), &colors);
        egui::ScrollArea::vertical().id_salt("format-preview").max_height(220.0).show(ui, |ui| ui.label(job));
    });
    *s != before
}

/// One completion candidate.
#[derive(Default, Debug, Clone, PartialEq)]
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
        "database" | "table" | "view" => theme::success(),
        "column" => theme::warning(),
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
    pub opts: EditorOptions,
    /// Parameter list of stored routines, by lower-case name.
    pub routines: Arc<BTreeMap<String, String>>,
    /// Keywords and functions listed by Ctrl+J, with their kind.
    pub words: Arc<Vec<(&'static str, &'static str)>>,
    /// JSON and mongosh-like text: other colours, no SQL parameter hints.
    pub script: bool,
    hint_open: bool,
    /// First lines of the folded blocks.
    folded: BTreeSet<usize>,
    pub bookmarks: Bookmarks,
    lines: usize,
}

/// Start byte of the line holding `at`.
fn line_start(text: &str, at: usize) -> usize {
    text[..at.min(text.len())].rfind('\n').map_or(0, |i| i + 1)
}

/// Add or remove one indent step on the lines of `r`; returns the new range.
fn indent_lines(text: &mut String, r: Range<usize>, o: &EditorOptions, outdent: bool) -> Range<usize> {
    let start = line_start(text, r.start);
    // A selection ending at a line start does not include that line.
    let last = if r.end > r.start && text[..r.end].ends_with('\n') { r.end - 1 } else { r.end };
    let end = text[last..].find('\n').map_or(text.len(), |i| i + last);
    let unit = o.unit();
    let lines: Vec<String> = text[start..end]
        .split('\n')
        .map(|l| {
            if outdent {
                let spaces = l.len() - l.trim_start_matches(' ').len();
                let cut = if l.starts_with('\t') { 1 } else { spaces.min(o.tab_width) };
                l[cut..].to_string()
            } else if l.is_empty() {
                String::new()
            } else {
                format!("{unit}{l}")
            }
        })
        .collect();
    let new = lines.join("\n");
    text.replace_range(start..end, &new);
    start..start + new.len()
}

/// Text Tab inserts at `at`: a tab, or spaces up to the next tab stop.
fn tab_text(text: &str, at: usize, o: &EditorOptions) -> String {
    if !o.spaces {
        return "\t".into();
    }
    let col = text[line_start(text, at)..at].chars().count();
    " ".repeat(o.tab_width - col % o.tab_width)
}

/// What Enter inserts at `at`: a new line with the same indentation, one step
/// deeper after an opening bracket or BEGIN.
fn newline_text(text: &str, at: usize, o: &EditorOptions) -> String {
    let line = &text[line_start(text, at)..at];
    let indent: String = line.chars().take_while(|c| matches!(c, ' ' | '\t')).collect();
    let last = line.split_whitespace().last().unwrap_or("");
    let deeper = line.trim_end().ends_with(['(', '{', '[']) || last.eq_ignore_ascii_case("BEGIN");
    format!("\n{indent}{}", if deeper { o.unit() } else { String::new() })
}

/// Parameters of a signature, split at the top level commas.
fn params(list: &str) -> Vec<&str> {
    let (mut out, mut depth, mut from) = (Vec::new(), 0i32, 0);
    for (i, c) in list.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth == 0 => {
                out.push(list[from..i].trim());
                from = i + 1;
            }
            _ => {}
        }
    }
    out.push(list[from..].trim());
    out
}

/// Find / replace bar.
#[derive(Default, Clone)]
pub struct FindBar {
    pub needle: String,
    pub replacement: String,
    pub replace: bool,
    pub case: bool,
    /// Match whole words only.
    pub word: bool,
    /// The text to find is a regular expression.
    pub regex: bool,
    pub focus: bool,
    pub message: String,
}

impl FindBar {
    /// The search as an expression; the error says what is wrong with it.
    fn pattern(&self) -> Result<Regex, String> {
        let mut source = if self.regex { self.needle.clone() } else { regex::escape(&self.needle) };
        if self.word {
            source = format!(r"\b{{start-half}}(?:{source})\b{{end-half}}");
        }
        // `^` and `$` are the ends of a line.
        RegexBuilder::new(&source).case_insensitive(!self.case).multi_line(true).build().map_err(|e| {
            let e = e.to_string();
            tr!("Invalid expression: {tr}", tr = e.lines().last().unwrap_or_default().trim_start_matches(tr("error: ")))
        })
    }

    /// The match at or after `from`, or going `back` the last one before it;
    /// both wrap around.
    pub fn find(&self, text: &str, from: usize, back: bool) -> Result<Option<Range<usize>>, String> {
        if self.needle.is_empty() {
            return Ok(None);
        }
        let re = self.pattern()?;
        // An empty match cannot be shown.
        let mut all = re.find_iter(text).filter(|m| !m.is_empty()).map(|m| m.range());
        Ok(if back {
            let all: Vec<_> = all.collect();
            all.iter().rev().find(|r| r.start < from).or(all.last()).cloned()
        } else {
            let first = all.next();
            first.clone().filter(|r| r.start >= from).or_else(|| all.find(|r| r.start >= from)).or(first)
        })
    }

    /// The replacement for the matches inside `scope`: the new text, the range
    /// that took the place of `scope` and how many were replaced.
    pub fn replaced(&self, text: &str, scope: Range<usize>) -> Result<(String, Range<usize>, usize), String> {
        if self.needle.is_empty() {
            return Ok((text.to_string(), scope, 0));
        }
        let re = self.pattern()?;
        let (mut out, mut pos, mut count) = (String::with_capacity(text.len()), 0, 0);
        for c in re.captures_iter(text) {
            let m = c.get(0).map_or(0..0, |m| m.range());
            if m.start < scope.start || m.end > scope.end {
                continue;
            }
            out.push_str(&text[pos..m.start]);
            // `$1` stands for a group only in an expression.
            match self.regex {
                true => c.expand(&self.replacement, &mut out),
                false => out.push_str(&self.replacement),
            }
            pos = m.end;
            count += 1;
        }
        // Everything behind the scope is as it was.
        out.push_str(&text[pos..]);
        let end = out.len() - (text.len() - scope.end);
        Ok((out, scope.start..end, count))
    }
}

/// Marked lines of the editor, from 0, that move with the text.
#[derive(Default)]
pub struct Bookmarks {
    lines: BTreeSet<usize>,
    /// The text the line numbers belong to; kept only while there are marks.
    text: String,
}

impl Bookmarks {
    /// Move the marks to where their lines are in `text`.
    fn follow(&mut self, text: &str) {
        if self.lines.is_empty() || self.text == text {
            return;
        }
        let old: Vec<&str> = self.text.split('\n').collect();
        let new: Vec<&str> = text.split('\n').collect();
        let head = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
        let rest = old.len().min(new.len()) - head;
        let tail = old.iter().rev().zip(new.iter().rev()).take(rest).take_while(|(a, b)| a == b).count();
        let (old_end, new_end) = (old.len() - tail, new.len() - tail);
        self.lines = std::mem::take(&mut self.lines)
            .into_iter()
            .filter_map(|l| match l {
                l if l < head => Some(l),
                l if l >= old_end => Some(l - old_end + new_end),
                // In the changed lines: stay there, unless all are gone.
                l => (new_end > head).then(|| l.min(new_end - 1)),
            })
            .collect();
        self.text = text.to_string();
    }

    fn toggle(&mut self, text: &str, line: usize) {
        self.follow(text);
        if !self.lines.remove(&line) {
            self.lines.insert(line);
        }
        self.text = text.to_string();
    }

    /// The marked line after `line`, or `back` before it, wrapping around.
    fn next(&self, line: usize, back: bool) -> Option<usize> {
        let found = match back {
            true => self.lines.range(..line).next_back().or_else(|| self.lines.last()),
            false => self.lines.range(line + 1..).next().or_else(|| self.lines.first()),
        };
        found.copied()
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }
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
    /// For JSON and mongosh-like text.
    pub fn for_script() -> Self {
        Self { script: true, ..Default::default() }
    }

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

    /// Put `code` behind the selection or cursor on lines of its own, without
    /// replacing anything.
    pub fn insert_block(&mut self, text: &mut String, code: &str) {
        let at = self.selection.take().map_or(self.cursor, |s| s.end).min(text.len());
        let at = (0..=at).rev().find(|i| text.is_char_boundary(*i)).unwrap_or(0);
        self.cursor = at;
        let before = &text[..at];
        let lead = if before.is_empty() || before.ends_with('\n') { "" } else { "\n" };
        let tail = if text[at..].starts_with('\n') { "" } else { "\n" };
        self.insert(text, &format!("{lead}{code}{tail}"));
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
        self.find_and_select(text, false);
    }

    pub fn find_backwards(&mut self, text: &str) {
        self.find_and_select(text, true);
    }

    fn find_and_select(&mut self, text: &str, back: bool) {
        let cursor = self.cursor..self.cursor;
        let at = self.selection.clone().unwrap_or(cursor);
        let Some(f) = &mut self.find else { return };
        match f.find(text, if back { at.start } else { at.end }, back) {
            Ok(Some(r)) => {
                f.message.clear();
                self.selection = Some(r.clone());
                self.select(r);
            }
            Ok(None) => f.message = tr("Not found").into(),
            Err(e) => f.message = e,
        }
    }

    /// Mark or unmark the line of the cursor.
    pub fn toggle_bookmark(&mut self, text: &str) {
        let line = self.line_col(text).0 - 1;
        self.bookmarks.toggle(text, line);
    }

    /// Put the cursor on the next marked line, or `back` on the previous one.
    pub fn jump_to_bookmark(&mut self, text: &str, back: bool) {
        self.bookmarks.follow(text);
        if let Some(line) = self.bookmarks.next(self.line_col(text).0 - 1, back) {
            self.cursor = text.split_inclusive('\n').take(line).map(str::len).sum();
            self.selection = None;
            self.set_cursor(self.cursor);
        }
    }

    /// Put `new` in place of the text so that one Undo brings the old back.
    fn set_text(&mut self, ctx: &egui::Context, text: &mut String, new: String) {
        let state = self.id.and_then(|id| Some((id, egui::TextEdit::load_state(ctx, id)?)));
        if let Some((id, mut st)) = state {
            let at = |b: usize| CCursor::new(byte_to_char(text, b));
            let r = self.selection.clone().unwrap_or(self.cursor..self.cursor);
            let mut undoer = st.undoer();
            undoer.add_undo(&(CCursorRange::two(at(r.start), at(r.end)), text.clone()));
            st.set_undoer(undoer);
            st.store(ctx, id);
        }
        *text = new;
    }

    /// Tab, Shift+Tab and Enter, handled before the text field sees them.
    fn indent_keys(&mut self, ui: &mut egui::Ui, id: egui::Id, text: &mut String) {
        let o = self.opts;
        let back = ui.input_mut(|i| i.consume_key(Modifiers::SHIFT, Key::Tab));
        let tab = !back && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Tab));
        let enter = o.auto_indent && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter));
        if !(back || tab || enter) {
            return;
        }
        let at = self.cursor.min(text.len());
        let sel = self.selection.clone().filter(|r| r.end <= text.len());
        let multiline = sel.as_ref().is_some_and(|r| text[r.clone()].contains('\n'));
        let new = if back || tab && multiline {
            indent_lines(text, sel.clone().unwrap_or(at..at), &o, back)
        } else {
            let r = sel.clone().unwrap_or(at..at);
            let s = if enter { newline_text(text, r.start, &o) } else { tab_text(text, r.start, &o) };
            text.replace_range(r.clone(), &s);
            r.start + s.len()..r.start + s.len()
        };
        // Without a selection the cursor stays behind its text.
        let new = if back && sel.is_none() { new.end..new.end } else { new };
        self.cursor = new.end;
        self.selection = (new.start != new.end).then(|| new.clone());
        if let Some(mut st) = egui::TextEdit::load_state(ui.ctx(), id) {
            let c = CCursorRange::two(CCursor::new(byte_to_char(text, new.start)), CCursor::new(byte_to_char(text, new.end)));
            st.cursor.set_char_range(Some(c));
            st.store(ui.ctx(), id);
        }
    }

    /// The parameter list of the call around the cursor, current one marked.
    fn parameter_hint(&mut self, ui: &mut egui::Ui, id: egui::Id, text: &str, cursor: egui::Rect) {
        let Some((name, arg)) = call_at(text, self.cursor) else {
            self.hint_open = false;
            return;
        };
        let Some(list) = self.routines.get(&name.to_lowercase()).map(String::as_str).or_else(|| builtin_signature(&name)) else {
            return;
        };
        let all = params(list);
        let current = if all.last().is_some_and(|p| p.contains("...")) { arg.min(all.len() - 1) } else { arg };
        egui::Area::new(id.with("signature"))
            .order(egui::Order::Foreground)
            .pivot(egui::Align2::LEFT_BOTTOM)
            .fixed_pos(cursor.left_top() - egui::vec2(0.0, 3.0))
            .show(ui.ctx(), |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        ui.label(RichText::new(format!("{name}(")).monospace());
                        for (i, p) in all.iter().enumerate() {
                            if i > 0 {
                                ui.label(RichText::new(", ").monospace());
                            }
                            let t = RichText::new(*p).monospace();
                            ui.label(if i == current { t.strong().underline().color(theme::ACCENT) } else { t });
                        }
                        ui.label(RichText::new(")").monospace());
                    });
                });
            });
    }

    /// Draw the find / replace and go-to-line bars, if open.
    pub fn bars(&mut self, ui: &mut egui::Ui, text: &mut String) {
        let esc = ui.input(|i| i.key_pressed(Key::Escape));
        let enter = ui.input(|i| i.key_pressed(Key::Enter));
        if let Some(mut f) = self.find.take() {
            let (mut close, mut next, mut back, mut one, mut all, mut selected) = (false, false, false, false, false, false);
            let has_selection = self.selection.is_some();
            ui.horizontal_wrapped(|ui| {
                ui.label(tr("Find"));
                let r = ui.add(TextEdit::singleline(&mut f.needle).desired_width(180.0));
                if std::mem::take(&mut f.focus) {
                    r.request_focus();
                }
                next |= r.lost_focus() && enter;
                close |= r.lost_focus() && esc;
                if f.replace {
                    ui.label(tr("Replace with"));
                    ui.add(TextEdit::singleline(&mut f.replacement).desired_width(180.0));
                }
                ui.checkbox(&mut f.case, tr("Match case"));
                ui.checkbox(&mut f.word, tr("Whole word"));
                ui.checkbox(&mut f.regex, tr("Regular expression")).on_hover_text(tr("$1 in the replacement is the first group"));
                next |= ui.button(tr("Find next")).on_hover_text("F3").clicked();
                back = ui.button(tr("Find previous")).on_hover_text("Shift+F3").clicked();
                if f.replace {
                    one = ui.button(tr("Replace")).clicked();
                    all = ui.button(tr("Replace all")).clicked();
                    selected = ui.add_enabled(has_selection, egui::Button::new(tr("Replace in selection"))).clicked();
                }
                close |= ui.button(tr("Close")).clicked();
                ui.label(RichText::new(&f.message).color(theme::muted(ui)));
            });
            let scope = match (all, selected, one) {
                (true, ..) => Some(0..text.len()),
                (_, true, _) => self.selection.clone(),
                // Only a selection that is a match itself.
                (.., true) => self.selection.clone().filter(|s| f.find(text, s.start, false).ok().flatten().as_ref() == Some(s)),
                _ => None,
            };
            if let Some(scope) = scope.filter(|s| text.get(s.clone()).is_some()) {
                match f.replaced(text, scope) {
                    Ok((new, range, n)) => {
                        if n > 0 {
                            self.set_text(ui.ctx(), text, new);
                        }
                        self.cursor = range.end;
                        self.selection = (selected && !range.is_empty()).then_some(range);
                        if !one {
                            f.message = tr!("{n} replaced", n = n);
                        }
                    }
                    Err(e) => f.message = e,
                }
            }
            next |= one;
            self.find = Some(f);
            if next {
                self.find_from_cursor(text);
            }
            if back {
                self.find_backwards(text);
            }
            if close {
                self.find = None;
                self.focus(ui.ctx());
            }
        }
        if let Some(mut g) = self.goto.take() {
            let mut done = esc;
            ui.horizontal(|ui| {
                ui.label(tr("Go to line"));
                let r = ui.add(TextEdit::singleline(&mut g).desired_width(70.0));
                if (r.lost_focus() && enter) || ui.button(tr("Go")).clicked() {
                    if let Ok(n) = g.trim().parse::<usize>() {
                        let b: usize = text.split_inclusive('\n').take(n.saturating_sub(1)).map(str::len).sum();
                        self.set_cursor(b);
                    }
                    done = true;
                } else if !r.has_focus() && g.is_empty() {
                    r.request_focus();
                }
                done |= ui.button(tr("Close")).clicked();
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
        // The word is complete already: Enter starts a new line.
        let typed = text.get(state.completions.replace_start.min(state.cursor)..state.cursor).unwrap_or_default();
        let done = state.completions.items.get(state.popup_selected).is_some_and(|c| c.insert.eq_ignore_ascii_case(typed));
        ui.input_mut(|i| {
            if done && i.key_pressed(Key::Enter) {
                state.popup_open = false;
                return;
            }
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
    let sig_key = ui.input_mut(|i| {
        i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::Space) || i.consume_key(Modifiers::CTRL | Modifiers::SHIFT, Key::Space)
    });
    // On a Mac Cmd+Space belongs to Spotlight; Ctrl+Space works there.
    let ctrl_space = ui.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Space) || i.consume_key(Modifiers::CTRL, Key::Space));
    let focused = ui.memory(|m| m.has_focus(id));
    let list_words = focused && ui.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::J));

    if accept {
        if let Some(item) = state.completions.items.get(state.popup_selected).cloned() {
            let start = state.completions.replace_start.min(state.cursor).min(text.len());
            let end = state.cursor.min(text.len());
            text.replace_range(start..end, &item.insert);
            state.set_cursor(start + item.insert.len());
        }
        state.popup_open = false;
    } else if focused {
        state.indent_keys(ui, id, text);
    }

    // Folding.
    let regions = highlight::fold_regions(text);
    state.folded.retain(|l| regions.iter().any(|r| r.0 == *l));
    let starts: Vec<usize> = std::iter::once(0).chain(text.match_indices('\n').map(|(i, _)| i + 1)).collect();
    let hidden_of = |r: &(usize, usize)| starts[r.0 + 1]..starts[r.1];
    // Moving into a fold opens it.
    let cursor = state.pending_select.as_ref().map_or(state.cursor, |r| r.start);
    for r in &regions {
        if state.folded.contains(&r.0) && hidden_of(r).contains(&cursor) {
            state.folded.remove(&r.0);
        }
    }
    let mut hidden: Vec<Range<usize>> = Vec::new();
    for r in regions.iter().filter(|r| state.folded.contains(&r.0)) {
        let h = hidden_of(r);
        match hidden.last_mut() {
            Some(last) if h.start < last.end => last.end = last.end.max(h.end),
            _ => hidden.push(h),
        }
    }

    let space = ui.fonts_mut(|f| f.glyph_width(&font, ' '));
    let match_back = ui.visuals().selection.bg_fill.gamma_multiply(0.8);
    let brackets = focused.then(|| highlight::matching_bracket(text, state.cursor)).flatten().map(|p| (p, match_back));
    let script = state.script;
    let brackets = brackets.filter(|_| !script);
    let mut marks = Marks { brackets, hidden, tab_extra: (state.opts.tab_width as f32 - 4.0) * space, script };
    let wrap = state.opts.wrap;
    let typed_from = text.len();
    let mut layouter = |ui: &egui::Ui, buf: &dyn egui::TextBuffer, wrap_width: f32| {
        // Byte positions of the marks are stale once the text was edited.
        if buf.as_str().len() != typed_from {
            marks.brackets = None;
            marks.hidden.clear();
        }
        let mut job = highlight::layout_marked(buf.as_str(), font.clone(), &colors, &marks);
        job.wrap.max_width = if wrap { wrap_width } else { f32::INFINITY };
        ui.fonts_mut(|f| f.layout_job(job))
    };

    let mut changed = false;
    let rows = starts.len();
    let number_width = if show_line_numbers { (rows.to_string().len().max(2) as f32) * space } else { 0.0 };
    // A strip for the bookmarks, then the numbers and the fold markers.
    let gutter = number_width + 24.0;
    state.bookmarks.follow(text);
    let mut toggle = None;
    let out = egui::ScrollArea::both()
        .id_salt(id.with("scroll"))
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                let (gutter_rect, _) = ui.allocate_exact_size(egui::vec2(gutter, 0.0), egui::Sense::hover());
                let te = TextEdit::multiline(text)
                    .id(id)
                    .code_editor()
                    .font(theme::font(theme::Area::Editor, font_size))
                    .desired_width(f32::INFINITY)
                    .desired_rows(20)
                    .lock_focus(true)
                    .frame(egui::Frame::NONE)
                    .layouter(&mut layouter);
                let out = te.show(ui);
                // Line numbers and fold markers follow the drawn rows.
                let muted = theme::muted(ui);
                let (mut line, mut first) = (0, true);
                for row in &out.galley.rows {
                    let top = out.galley_pos.y + row.pos.y;
                    let height = row.row.size.y;
                    if first && height > 1.0 {
                        if state.bookmarks.lines.contains(&line) {
                            let at = egui::pos2(gutter_rect.left() + 4.0, top + height / 2.0);
                            ui.painter().circle_filled(at, 3.5, theme::ACCENT);
                        }
                        if show_line_numbers {
                            let at = egui::pos2(gutter_rect.left() + 8.0 + number_width, top);
                            ui.painter().text(at, egui::Align2::RIGHT_TOP, line + 1, font.clone(), muted);
                        }
                        if regions.iter().any(|r| r.0 == line) {
                            let folded = state.folded.contains(&line);
                            let cell = egui::Rect::from_min_size(
                                egui::pos2(gutter_rect.left() + number_width + 10.0, top),
                                egui::vec2(12.0, height),
                            );
                            let r = ui.interact(cell, id.with(("fold", line)), egui::Sense::click());
                            let c = cell.center();
                            let color = if r.hovered() { ui.visuals().strong_text_color() } else { muted };
                            let points = if folded {
                                vec![c + egui::vec2(-2.0, -4.0), c + egui::vec2(3.0, 0.0), c + egui::vec2(-2.0, 4.0)]
                            } else {
                                vec![c + egui::vec2(-4.0, -2.0), c + egui::vec2(4.0, -2.0), c + egui::vec2(0.0, 3.0)]
                            };
                            ui.painter().add(egui::Shape::convex_polygon(points, color, egui::Stroke::NONE));
                            if r.on_hover_text(if folded { tr("Unfold") } else { tr("Fold") }).clicked() {
                                toggle = Some(line);
                            }
                            if folded {
                                let at = egui::pos2(out.galley_pos.x + row.pos.x + row.row.size.x + 6.0, top);
                                ui.painter().text(at, egui::Align2::LEFT_TOP, "…", font.clone(), muted);
                            }
                        }
                    }
                    first = row.ends_with_newline;
                    line += usize::from(row.ends_with_newline);
                }
                out
            })
            .inner
        })
        .inner;
    if let Some(line) = toggle {
        if !state.folded.remove(&line) {
            state.folded.insert(line);
            // Keep the cursor out of the fold, or it opens again.
            if regions.iter().any(|r| r.0 == line && hidden_of(r).contains(&state.cursor)) {
                state.set_cursor(starts[line]);
            }
        }
        ui.ctx().request_repaint();
    }

    changed |= out.response.response.changed();

    // Apply a requested cursor position.
    state.id = Some(id);
    let requested = state.pending_select.take();
    if let Some(r) = requested.clone() {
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
    // What was asked for counts at once; the widget shows it next frame.
    if let Some(r) = requested {
        state.cursor = r.end;
        state.selection = (r.start != r.end).then_some(r);
        ui.ctx().request_repaint();
    }

    // Folded blocks below an edit move with their lines.
    let lines = text.matches('\n').count();
    if out.response.changed() && lines != state.lines {
        let at = text[..state.cursor.min(text.len())].matches('\n').count();
        let delta = lines as isize - state.lines as isize;
        state.folded = state
            .folded
            .iter()
            .map(|&l| if l > at.saturating_add_signed(-delta.max(0)) { l.saturating_add_signed(delta) } else { l })
            .collect();
    }
    state.lines = lines;

    // Parameter hints open on "(" or Ctrl+Shift+Space.
    if out.response.changed() && state.opts.autocomplete && text[..state.cursor.min(text.len())].ends_with('(') {
        state.hint_open = true;
    }
    state.hint_open |= sig_key;
    state.hint_open &= !state.script;
    if ui.input(|i| i.key_pressed(Key::Escape)) {
        state.hint_open = false;
    }

    if list_words {
        let before = &text[..state.cursor.min(text.len())];
        let start = before
            .rfind(|c: char| !(c.is_alphanumeric() || c == '_'))
            .map_or(0, |i| i + before[i..].chars().next().map_or(1, char::len_utf8));
        let prefix = before[start..].to_ascii_uppercase();
        let items = state
            .words
            .iter()
            .filter(|w| w.0.starts_with(&prefix))
            .map(|(w, kind)| CompletionItem { label: w.to_string(), insert: w.to_string(), detail: String::new(), kind })
            .collect();
        state.open_completions(Completions { replace_start: start, items });
    }

    // Auto-trigger completion after typing a dot or a few word characters.
    if (out.response.changed() && state.opts.autocomplete) || ctrl_space {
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

    let cursor_rect = out
        .cursor_range
        .map(|r| out.galley.pos_from_cursor(r.primary))
        .map(|r| r.translate(out.galley_pos.to_vec2()))
        .unwrap_or(out.response.rect);
    if state.hint_open && out.response.has_focus() {
        state.parameter_hint(ui, id, text, cursor_rect);
    }

    // Popup under the cursor.
    if state.popup_open && out.response.has_focus() {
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

    state.bookmarks.follow(text);
    EditorOutput { response: out.response.response, changed }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_and_replace() {
        let t = "é Foo foo food @a";
        let bar = |needle: &str| FindBar { needle: needle.into(), ..Default::default() };
        let at = |f: &FindBar, from, back| f.find(t, from, back).unwrap();
        assert_eq!(at(&bar("foo"), 0, false), Some(3..6));
        assert_eq!(at(&FindBar { case: true, ..bar("foo") }, 0, false), Some(7..10));
        assert_eq!(at(&bar("foo"), 12, false), Some(3..6), "wraps");
        assert_eq!(at(&bar("foo"), 11, true), Some(7..10));
        assert_eq!(at(&bar("foo"), 3, true), Some(11..14), "wraps backwards");
        assert_eq!(at(&FindBar { word: true, ..bar("foo") }, 8, false), Some(3..6));
        assert_eq!(at(&FindBar { word: true, ..bar("@a") }, 0, false), Some(16..18));
        assert_eq!(at(&bar("fo+d"), 0, false), None, "plain text");
        assert_eq!(at(&FindBar { regex: true, ..bar("fo+d") }, 0, false), Some(11..15));
        let message = FindBar { regex: true, ..bar("(") }.find(t, 0, false).unwrap_err();
        assert!(message.starts_with("Invalid expression: unclosed group"), "{message}");

        let all = 0..t.len();
        let replace = |f: FindBar, scope| f.replaced(t, scope).unwrap();
        assert_eq!(replace(FindBar { replacement: "$1".into(), ..bar("foo") }, all.clone()).0, "é $1 $1 $1d @a");
        let groups = FindBar { regex: true, replacement: "${2}$1".into(), ..bar("(f)(oo)") };
        assert_eq!(replace(groups, all.clone()).0, "é ooF oof oofd @a");
        let (new, range, n) = replace(FindBar { replacement: "x".into(), ..bar("foo") }, 7..15);
        assert_eq!((new.as_str(), &new[range], n), ("é Foo x xd @a", "x xd", 2));
        assert_eq!(replace(bar(""), all).2, 0);
    }

    #[test]
    fn bookmarks_move_with_their_lines() {
        let mut b = Bookmarks::default();
        b.toggle("a\nb\nc", 1);
        let mut follow = |text: &str| {
            b.follow(text);
            b.lines.iter().copied().collect::<Vec<_>>()
        };
        assert_eq!(follow("new\na\nb\nc"), [2], "a line inserted above");
        assert_eq!(follow("new\na\nb, typed\nc"), [2], "typing on the line");
        assert_eq!(follow("new\na\n\nb, typed\nc"), [3], "Enter before it");
        assert_eq!(follow("new\nb, typed\nc"), [1], "lines removed above");
        assert_eq!(follow("new\nc"), [0; 0], "the line removed");
        b.toggle("a\nb\nc", 0);
        b.toggle("a\nb\nc", 2);
        assert_eq!((b.next(0, false), b.next(2, false), b.next(0, true)), (Some(2), Some(0), Some(2)));
        b.toggle("a\nb\nc", 2);
        assert_eq!(b.next(1, false), Some(0));
    }

    #[test]
    fn line_edits() {
        let mut t = "a\nb\nc".to_string();
        let mut e = EditorState { cursor: 2, ..Default::default() };
        e.map_lines(&mut t, |l| format!("-- {l}"));
        assert_eq!(t, "a\n-- b\nc");
        assert_eq!(EditorState { cursor: 3, ..Default::default() }.line_col("ab\ncd"), (2, 1));
    }

    /// Drives the real widget: keys, cursor and folding.
    #[test]
    fn keys_in_the_widget() {
        let ctx = egui::Context::default();
        let id = egui::Id::unique("editor-under-test");
        let mut state = EditorState { opts: EditorOptions { spaces: true, tab_width: 2, ..Default::default() }, ..Default::default() };
        let mut text = "BEGIN".to_string();
        let frame = |text: &mut String, state: &mut EditorState, events: Vec<egui::Event>| {
            let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(600.0, 400.0));
            let input = egui::RawInput { events, screen_rect: Some(rect), ..Default::default() };
            let mut out = ctx.run_ui(input, |ui| {
                code_editor(ui, id, text, state, 14.0, true, false, &mut |_, _| Completions::default());
            });
            out.textures_delta.clear();
        };
        let key = |key, modifiers| vec![egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers }];
        let typed = |t: &str| vec![egui::Event::Text(t.into())];

        frame(&mut text, &mut state, vec![]);
        state.focus(&ctx);
        state.set_cursor(5);
        frame(&mut text, &mut state, vec![]);
        frame(&mut text, &mut state, key(Key::Enter, Modifiers::NONE));
        frame(&mut text, &mut state, typed("x"));
        assert_eq!(text, "BEGIN\n  x", "Enter indents and typing continues there");
        frame(&mut text, &mut state, key(Key::Tab, Modifiers::NONE));
        frame(&mut text, &mut state, typed("y"));
        assert_eq!(text, "BEGIN\n  x y", "Tab reaches the next stop");
        frame(&mut text, &mut state, key(Key::Tab, Modifiers::SHIFT));
        frame(&mut text, &mut state, typed("z"));
        assert_eq!(text, "BEGIN\nx yz", "Shift+Tab outdents and the cursor stays behind");

        state.select(0..text.len());
        frame(&mut text, &mut state, vec![]);
        frame(&mut text, &mut state, key(Key::Tab, Modifiers::NONE));
        assert_eq!(text, "  BEGIN\n  x yz", "Tab indents the selection");

        let item = |insert: &str| CompletionItem { insert: insert.into(), ..Default::default() };
        for (typed, expected) in [("team_id", "team_id\n"), ("team_", "team_id")] {
            text = typed.into();
            state.set_cursor(text.len());
            frame(&mut text, &mut state, vec![]);
            state.open_completions(Completions { replace_start: 0, items: vec![item("team_id")] });
            frame(&mut text, &mut state, key(Key::Enter, Modifiers::NONE));
            assert_eq!(text, expected, "Enter after {typed}");
        }

        text = "SELECT round(".into();
        state.set_cursor(text.len());
        frame(&mut text, &mut state, vec![]);
        frame(&mut text, &mut state, key(Key::Space, Modifiers::COMMAND | Modifiers::SHIFT));
        frame(&mut text, &mut state, vec![]);
        assert!(state.hint_open, "parameter hint is shown");

        text = "BEGIN\n a;\n b;\nEND".into();
        state.set_cursor(0);
        state.folded.insert(0);
        frame(&mut text, &mut state, vec![]);
        frame(&mut text, &mut state, vec![]);
        assert!(state.folded.contains(&0));
        state.set_cursor(8);
        frame(&mut text, &mut state, vec![]);
        assert!(state.folded.is_empty(), "moving into a fold opens it");
    }

    #[test]
    fn replacing_everything_is_one_undo_step() {
        let ctx = egui::Context::default();
        let id = egui::Id::unique("editor-undo");
        let mut state = EditorState::default();
        let mut text = "a a a".to_string();
        let frame = |text: &mut String, state: &mut EditorState, events: Vec<egui::Event>| {
            let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(600.0, 400.0));
            let input = egui::RawInput { events, screen_rect: Some(rect), ..Default::default() };
            let mut out = ctx.run_ui(input, |ui| {
                code_editor(ui, id, text, state, 14.0, true, false, &mut |_, _| Completions::default());
            });
            out.textures_delta.clear();
        };
        frame(&mut text, &mut state, vec![]);
        state.focus(&ctx);
        frame(&mut text, &mut state, vec![]);
        state.set_text(&ctx, &mut text, "b b b".into());
        frame(&mut text, &mut state, vec![]);
        let undo = egui::Event::Key { key: Key::Z, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::COMMAND };
        frame(&mut text, &mut state, vec![undo]);
        assert_eq!(text, "a a a");
    }

    #[test]
    fn indenting() {
        let o = EditorOptions { spaces: true, tab_width: 2, ..Default::default() };
        let mut t = "a\n  b\nc".to_string();
        assert_eq!(indent_lines(&mut t, 0..5, &o, false), 0..9);
        assert_eq!(t, "  a\n    b\nc");
        let all = 0..t.len();
        indent_lines(&mut t, all, &o, true);
        assert_eq!(t, "a\n  b\nc");
        assert_eq!(tab_text("abc", 3, &o), " ");
        assert_eq!(newline_text("  select (", 10, &o), "\n    ");
        assert_eq!(newline_text("\tbegin", 6, &o), "\n\t  ");
        assert_eq!(params("a, DECIMAL(10,2) b"), ["a", "DECIMAL(10,2) b"]);
    }

    #[test]
    fn icons() {
        assert_eq!(kind_icon("table"), "T");
        assert_eq!(kind_icon("zzz"), "·");
    }
}

//! The value viewer for BLOB and long text cells: text, JSON, image and hex,
//! with find, word wrap, load from file and save to file. OK writes the value
//! back into the pending edits.

use crate::i18n::tr;
use std::path::PathBuf;

use egui::text::{CCursor, CCursorRange, LayoutJob};
use egui::{Key, RichText};
use sqlvanta_core::db::Cell;

use super::prefs;
use crate::runtime::{self, Task};
use crate::theme;

/// Larger files are refused: the whole value is held in memory.
const MAX_FILE: u64 = 64 * 1024 * 1024;
/// Text beyond this is shown as hex only.
const MAX_TEXT: usize = 4 * 1024 * 1024;
const HEX_PAGE: usize = 4096;

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Text,
    Image,
    Hex,
}

pub struct Viewer {
    pub row: usize,
    pub col: usize,
    title: String,
    bytes: Vec<u8>,
    /// The bytes as text, when they are UTF-8.
    text: Option<String>,
    null: bool,
    dirty: bool,
    tab: Tab,
    editable: bool,
    nullable: bool,
    /// Binary column: written back as bytes.
    binary: bool,
    find: Option<String>,
    focus_find: bool,
    /// Character range to select and show.
    select: Option<(usize, usize)>,
    focus_text: bool,
    hex_page: usize,
    texture: Option<Result<egui::TextureHandle, String>>,
    status: String,
    confirm_close: bool,
    load: Task<Result<Vec<u8>, String>>,
    save: Task<Result<PathBuf, String>>,
}

#[derive(Debug, PartialEq)]
pub enum ViewerResult {
    Open,
    Close,
    Write(Cell),
}

/// What the bytes start like.
fn image_kind(b: &[u8]) -> Option<&'static str> {
    match b {
        [0x89, b'P', b'N', b'G', ..] => Some("PNG"),
        [0xFF, 0xD8, 0xFF, ..] => Some("JPEG"),
        [b'G', b'I', b'F', b'8', ..] => Some("GIF"),
        _ => None,
    }
}

/// UTF-8 text without the control bytes that mark binary data.
fn as_text(b: &[u8]) -> Option<String> {
    if b.len() > MAX_TEXT || b.contains(&0) {
        return None;
    }
    String::from_utf8(b.to_vec()).ok()
}

pub fn hex_dump(b: &[u8], offset: usize) -> String {
    let mut out = String::new();
    for (i, chunk) in b.chunks(16).enumerate() {
        let hex: Vec<String> = chunk.iter().map(|x| format!("{x:02X}")).collect();
        let asc: String = chunk.iter().map(|x| if (32..127).contains(x) { *x as char } else { '.' }).collect();
        out.push_str(&format!("{:08X}  {:<47}  {asc}\n", offset + i * 16, hex.join(" ")));
    }
    out
}

/// `(valid, message)` for the JSON button.
fn check_json(s: &str) -> Result<serde_json::Value, String> {
    serde_json::from_str(s).map_err(|e| tr!("Not valid JSON: {e}", e = e))
}

/// Character range of the next case-insensitive match after `from`, wrapping.
fn find_in(text: &str, needle: &str, from: usize) -> Option<(usize, usize)> {
    let lower = |c: char| c.to_lowercase().next().unwrap_or(c);
    let hay: Vec<char> = text.chars().map(lower).collect();
    let needle: Vec<char> = needle.chars().map(lower).collect();
    let n = needle.len();
    if n == 0 || n > hay.len() {
        return None;
    }
    let starts = hay.len() - n + 1;
    (0..starts).map(|i| (from + i) % starts).find(|&i| hay[i..i + n] == needle[..]).map(|i| (i, i + n))
}

pub struct Setup {
    pub title: String,
    pub editable: bool,
    pub nullable: bool,
    pub binary: bool,
    /// Typed on the cell to open the viewer.
    pub typed: String,
}

impl Viewer {
    pub fn new(row: usize, col: usize, value: Option<&Cell>, s: Setup) -> Self {
        let (bytes, mut null) = match value {
            Some(Cell::Bytes(b)) => (b.clone(), false),
            Some(Cell::Null) | None => (Vec::new(), true),
            Some(v) => (v.display().into_bytes(), false),
        };
        let mut v = Viewer {
            row,
            col,
            title: s.title,
            text: None,
            null,
            dirty: false,
            tab: Tab::Text,
            editable: s.editable,
            nullable: s.nullable,
            binary: s.binary,
            find: None,
            focus_find: false,
            select: None,
            focus_text: true,
            hex_page: 0,
            texture: None,
            status: String::new(),
            confirm_close: false,
            load: Task::idle(),
            save: Task::idle(),
            bytes: Vec::new(),
        };
        v.set_bytes(bytes);
        if v.editable && !s.typed.is_empty() {
            if let Some(t) = &mut v.text {
                t.push_str(&s.typed);
                v.bytes = t.clone().into_bytes();
                null = false;
                v.null = null;
                v.dirty = true;
                let end = t.chars().count();
                v.select = Some((end, end));
            }
        }
        if prefs::get(|p| p.format_json) {
            v.format_json();
        }
        v
    }

    fn set_bytes(&mut self, bytes: Vec<u8>) {
        self.text = as_text(&bytes);
        self.tab = match (image_kind(&bytes), &self.text) {
            (Some(_), _) => Tab::Image,
            (None, Some(_)) => Tab::Text,
            _ => Tab::Hex,
        };
        self.texture = None;
        self.hex_page = 0;
        self.bytes = bytes;
    }

    fn format_json(&mut self) {
        let Some(t) = &self.text else { return };
        if let Ok(p) = check_json(t).and_then(|j| serde_json::to_string_pretty(&j).map_err(|e| e.to_string())) {
            if t.trim_start().starts_with(['{', '[']) && p != *t {
                self.bytes = p.clone().into_bytes();
                self.text = Some(p);
            }
        }
    }

    /// Open the find bar (Ctrl+F) or go to the next match (F3).
    pub fn find(&mut self, next: bool) {
        self.tab = Tab::Text;
        if !next || self.find.is_none() {
            self.find.get_or_insert_with(String::new);
            self.focus_find = true;
        } else {
            self.find_next();
        }
    }

    fn find_next(&mut self) {
        let (Some(t), Some(needle)) = (&self.text, &self.find) else { return };
        let from = self.select.map(|s| s.0 + 1).unwrap_or(0);
        match find_in(t, needle, from) {
            Some(r) => {
                self.select = Some(r);
                self.focus_text = true;
                self.status.clear();
            }
            None => self.status = tr("Not found").into(),
        }
    }

    /// The value OK writes, if it can be stored in the column.
    fn value(&self) -> Result<Cell, &'static str> {
        if self.null {
            Ok(Cell::Null)
        } else if self.binary {
            Ok(Cell::Bytes(self.bytes.clone()))
        } else {
            String::from_utf8(self.bytes.clone()).map(Cell::Text).map_err(|_| tr("This is not text, so a text column cannot store it."))
        }
    }

    fn poll(&mut self) {
        if let Some(r) = self.load.take() {
            match r {
                Ok(b) => {
                    self.status = tr!("Loaded {count} bytes", count = b.len());
                    self.set_bytes(b);
                    self.null = false;
                    self.dirty = true;
                }
                Err(e) => self.status = e,
            }
        }
        if let Some(r) = self.save.take() {
            self.status = match r {
                Ok(p) => tr!("Saved to {path}", path = p.display()),
                Err(e) => e,
            };
        }
    }

    pub fn show(&mut self, ctx: &egui::Context) -> ViewerResult {
        self.poll();
        let mut open = true;
        let mut out = ViewerResult::Open;
        egui::Window::new(self.title.clone())
            .id(egui::Id::unique("value-viewer"))
            .default_width(620.0)
            .resizable([true, false])
            .collapsible(false)
            .default_pos(ctx.content_rect().center() - egui::vec2(310.0, ctx.content_rect().height() * 0.38))
            .open(&mut open)
            .show(ctx, |ui| self.ui(ui, &mut out));
        let esc = ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape));
        if !open || (esc && out == ViewerResult::Open) {
            if self.dirty {
                self.confirm_close = true;
            } else {
                out = ViewerResult::Close;
            }
        }
        if self.confirm_close {
            egui::Modal::new(egui::Id::unique("viewer-discard")).show(ctx, |ui| {
                ui.label(tr("The value was changed. Close without keeping the changes?"));
                ui.horizontal(|ui| {
                    if ui.button(tr("Discard changes")).clicked() {
                        out = ViewerResult::Close;
                    }
                    if ui.button(tr("Keep editing")).clicked() {
                        self.confirm_close = false;
                    }
                });
            });
        }
        out
    }

    fn ui(&mut self, ui: &mut egui::Ui, out: &mut ViewerResult) {
        let kind = image_kind(&self.bytes);
        ui.horizontal(|ui| {
            for (tab, label, on) in
                [(Tab::Text, tr("Text"), self.text.is_some()), (Tab::Image, tr("Image"), kind.is_some()), (Tab::Hex, tr("Hex"), true)]
            {
                if ui.add_enabled(on, egui::Button::selectable(self.tab == tab, label)).clicked() {
                    self.tab = tab;
                }
            }
            ui.separator();
            if ui.add_enabled(self.editable, egui::Button::new(tr("Load from file…"))).clicked() {
                if let Some(p) = rfd::FileDialog::new().pick_file() {
                    self.load = runtime::spawn(ui.ctx(), async move {
                        let size = tokio::fs::metadata(&p).await.map_err(|e| e.to_string())?.len();
                        if size > MAX_FILE {
                            return Err(tr("The file is larger than 64 MB.").to_string());
                        }
                        tokio::fs::read(&p).await.map_err(|e| e.to_string())
                    });
                }
            }
            if ui.add_enabled(!self.null, egui::Button::new(tr("Save to file…"))).clicked() {
                let ext = match kind {
                    Some("PNG") => "png",
                    Some("JPEG") => "jpg",
                    Some("GIF") => "gif",
                    _ if self.text.is_some() => "txt",
                    _ => "bin",
                };
                if let Some(p) = rfd::FileDialog::new().set_file_name(format!("value.{ext}")).save_file() {
                    let bytes = self.bytes.clone();
                    self.save =
                        runtime::spawn(ui.ctx(), async move { tokio::fs::write(&p, bytes).await.map(|_| p).map_err(|e| e.to_string()) });
                }
            }
            if ui.button(tr("Copy")).clicked() {
                let text = self.text.clone().unwrap_or_else(|| super::cells::hex_literal(&self.bytes));
                ui.ctx().copy_text(text);
            }
            if self.load.is_running() || self.save.is_running() {
                ui.spinner();
            }
        });
        if self.tab == Tab::Text {
            self.text_bar(ui);
        }
        // A window has no height of its own to fill: follow the screen.
        let height = (ui.ctx().content_rect().height() * 0.45).max(160.0);
        match self.tab {
            Tab::Text => self.text_tab(ui, height),
            Tab::Image => self.image_tab(ui, height),
            Tab::Hex => self.hex_tab(ui, height),
        }
        ui.separator();
        ui.horizontal(|ui| {
            if self.editable {
                if ui.add_enabled(self.dirty, egui::Button::new("OK")).on_hover_text(tr("Keep the value; Save writes it")).clicked() {
                    match self.value() {
                        Ok(v) => *out = ViewerResult::Write(v),
                        Err(e) => self.status = e.into(),
                    }
                }
                if self.nullable && ui.checkbox(&mut self.null, "NULL").changed() {
                    self.dirty = true;
                }
            }
            if ui.button(if self.editable { tr("Cancel") } else { tr("Close") }).clicked() {
                if self.dirty {
                    self.confirm_close = true;
                } else {
                    *out = ViewerResult::Close;
                }
            }
            let size = if self.null { "NULL".to_string() } else { tr!("{count} bytes", count = self.bytes.len()) };
            ui.label(RichText::new(format!("{size}  {}", self.status)).color(theme::muted(ui)));
        });
    }

    fn text_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let mut wrap = prefs::get(|p| p.wrap);
            if ui.checkbox(&mut wrap, tr("Word wrap")).changed() {
                prefs::update(|p| p.wrap = wrap);
            }
            if ui.button(tr("Format JSON")).clicked() {
                let before = self.bytes.clone();
                match self.text.as_deref().map(check_json) {
                    Some(Ok(_)) => self.format_json(),
                    Some(Err(e)) => self.status = e,
                    None => {}
                }
                self.dirty |= self.editable && before != self.bytes;
            }
            if ui.button(tr("Validate JSON")).clicked() {
                self.status = match self.text.as_deref().map(check_json) {
                    Some(Ok(_)) => tr("Valid JSON").into(),
                    Some(Err(e)) => e,
                    None => String::new(),
                };
            }
            let mut auto = prefs::get(|p| p.format_json);
            if ui.checkbox(&mut auto, tr("Format JSON on open")).changed() {
                prefs::update(|p| p.format_json = auto);
            }
            if ui.button(tr("Find")).on_hover_text(crate::icons::keys("Ctrl+F, then Enter or F3")).clicked() {
                self.find(false);
            }
        });
        if let Some(mut needle) = self.find.take() {
            let (mut next, mut close) = (false, false);
            ui.horizontal(|ui| {
                ui.label(tr("Find"));
                let r = ui.add(egui::TextEdit::singleline(&mut needle).desired_width(200.0));
                if std::mem::take(&mut self.focus_find) {
                    r.request_focus();
                }
                next |= r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                next |= ui.button(tr("Find next")).clicked();
                close = ui.button(tr("Close")).clicked();
            });
            self.find = (!close).then_some(needle);
            if next {
                self.find_next();
            }
        }
    }

    fn text_tab(&mut self, ui: &mut egui::Ui, height: f32) {
        let Some(text) = &mut self.text else {
            ui.label(tr("Not text. See the Hex tab."));
            return;
        };
        let wrap = prefs::get(|p| p.wrap);
        let id = egui::Id::unique("value-viewer-text");
        let select = self.select;
        let focus = std::mem::take(&mut self.focus_text);
        if let Some((a, b)) = select.filter(|_| focus) {
            let mut st = egui::TextEdit::load_state(ui.ctx(), id).unwrap_or_default();
            st.cursor.set_char_range(Some(CCursorRange::two(CCursor::new(a), CCursor::new(b))));
            st.store(ui.ctx(), id);
        }
        let changed = egui::ScrollArea::both().id_salt("value-text").max_height(height).auto_shrink([false, false]).show(ui, |ui| {
            let font = egui::TextStyle::Monospace.resolve(ui.style());
            let color = ui.visuals().text_color();
            let mut layouter = |ui: &egui::Ui, buf: &dyn egui::TextBuffer, width: f32| {
                let width = if wrap { width } else { f32::INFINITY };
                let job = LayoutJob::simple(buf.as_str().to_string(), font.clone(), color, width);
                ui.fonts_mut(|f| f.layout_job(job))
            };
            let out = egui::TextEdit::multiline(text)
                .id(id)
                .code_editor()
                .desired_width(f32::INFINITY)
                .desired_rows((height / 15.5) as usize)
                .interactive(self.editable || focus)
                .layouter(&mut layouter)
                .show(ui);
            if focus {
                out.response.request_focus();
                if let Some((a, _)) = select {
                    let at = out.galley.pos_from_cursor(CCursor::new(a)).translate(out.galley_pos.to_vec2());
                    ui.scroll_to_rect(at, Some(egui::Align::Center));
                }
            }
            out.response.changed()
        });
        if changed.inner && self.editable {
            self.bytes = text.clone().into_bytes();
            self.dirty = true;
            self.null = false;
        }
    }

    fn image_tab(&mut self, ui: &mut egui::Ui, height: f32) {
        let bytes = &self.bytes;
        let texture = self.texture.get_or_insert_with(|| {
            let img = image::load_from_memory(bytes).map_err(|e| e.to_string())?;
            let img = if img.width() > 2048 || img.height() > 2048 { img.thumbnail(2048, 2048) } else { img };
            let rgba = img.to_rgba8();
            let size = [rgba.width() as usize, rgba.height() as usize];
            let color = egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
            Ok(ui.ctx().load_texture("value-image", color, Default::default()))
        });
        match texture {
            Ok(t) => {
                egui::ScrollArea::both().id_salt("value-image").max_height(height).auto_shrink([false, false]).show(ui, |ui| {
                    let [w, h] = t.resolution();
                    ui.label(format!("{} {w} x {h}", image_kind(bytes).unwrap_or(tr("Image"))));
                    ui.add(egui::Image::new(&*t).max_size(egui::vec2(ui.available_width(), height - 24.0)));
                });
            }
            Err(e) => {
                ui.colored_label(theme::danger(), tr!("The image cannot be read: {e}", e = e));
            }
        }
    }

    fn hex_tab(&mut self, ui: &mut egui::Ui, height: f32) {
        let pages = self.bytes.len().div_ceil(HEX_PAGE).max(1);
        self.hex_page = self.hex_page.min(pages - 1);
        if pages > 1 {
            ui.horizontal(|ui| {
                if ui.add_enabled(self.hex_page > 0, egui::Button::new("◀")).clicked() {
                    self.hex_page -= 1;
                }
                ui.label(tr!("Page {hex_page} of {pages}", hex_page = self.hex_page + 1, pages = pages));
                if ui.add_enabled(self.hex_page + 1 < pages, egui::Button::new("▶")).clicked() {
                    self.hex_page += 1;
                }
            });
        }
        let start = self.hex_page * HEX_PAGE;
        let dump = hex_dump(&self.bytes[start..(start + HEX_PAGE).min(self.bytes.len())], start);
        egui::ScrollArea::both().id_salt("value-hex").max_height(height - 28.0).auto_shrink([false, false]).show(ui, |ui| {
            ui.add(egui::Label::new(RichText::new(dump).monospace()).wrap_mode(egui::TextWrapMode::Extend).selectable(true));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detection_and_find() {
        assert_eq!(image_kind(b"\x89PNG\r\n"), Some("PNG"));
        assert_eq!(image_kind(b"GIF89a"), Some("GIF"));
        assert_eq!(image_kind(b"text"), None);
        assert_eq!(as_text(b"a\x00b"), None);
        assert!(hex_dump(b"Hi\x00", 16).starts_with("00000010  48 69 00"));
        assert_eq!(find_in("Abc abc", "ABC", 1), Some((4, 7)));
        assert_eq!(find_in("Abc abc", "abc", 5), Some((0, 3)));
        assert_eq!(find_in("Abc", "x", 0), None);
    }

    #[test]
    fn writes_back_by_column_type() {
        let setup = |binary, typed: &str| Setup { title: String::new(), editable: true, nullable: true, binary, typed: typed.into() };
        let v = Viewer::new(0, 0, Some(&Cell::Bytes(vec![0, 1])), setup(true, ""));
        assert_eq!(v.value(), Ok(Cell::Bytes(vec![0, 1])));
        let v = Viewer::new(0, 0, Some(&Cell::Null), setup(false, "x"));
        assert_eq!(v.value(), Ok(Cell::Text("x".into())));
        let v = Viewer::new(0, 0, Some(&Cell::Bytes(vec![0xff])), setup(false, ""));
        assert!(v.value().is_err());
    }
}

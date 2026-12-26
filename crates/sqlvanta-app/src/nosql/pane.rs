//! A text editor with a file, as the MongoDB statement and Redis command tabs
//! use it: the editor commands of the menus work like in the SQL editor.

use std::path::PathBuf;

use sqlvanta_core::store::{Recent, SavedTab};

use crate::tabs::{AppCtx, Cmd};
use crate::widgets::editor::{self, Completions, EditorState};

#[derive(Default)]
pub struct ScriptPane {
    pub id: u64,
    pub title: String,
    pub text: String,
    pub editor: EditorState,
    file: Option<PathBuf>,
    saved: String,
    /// Put the cursor in the editor once it is drawn.
    focus: bool,
}

impl ScriptPane {
    pub fn new(title: String, text: String) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let editor = EditorState::for_script();
        Self { id, title, text, editor, file: None, saved: String::new(), focus: true }
    }

    pub fn restore(tab: SavedTab) -> Self {
        let mut p = Self::new(tab.title, tab.sql);
        p.saved = tab.file.as_ref().and_then(|f| std::fs::read_to_string(f).ok()).unwrap_or_default();
        p.file = tab.file;
        p
    }

    pub fn snapshot(&self, database: Option<String>) -> SavedTab {
        SavedTab { title: self.title.clone(), sql: self.text.clone(), file: self.file.clone(), database, ..Default::default() }
    }

    pub fn dirty(&self) -> bool {
        self.file.is_some() && self.text != self.saved
    }

    pub fn shown_title(&self) -> String {
        let name = self.file.as_ref().and_then(|f| f.file_name()).map(|n| n.to_string_lossy().into_owned());
        format!("{}{}", name.unwrap_or_else(|| self.title.clone()), if self.dirty() { " •" } else { "" })
    }

    /// The selected text, or all of it.
    pub fn selected(&self) -> Option<&str> {
        self.editor.selection.clone().and_then(|r| self.text.get(r)).filter(|s| !s.trim().is_empty())
    }

    fn save(&mut self, ctx: &mut AppCtx, choose: bool, extension: &str) {
        let path = match self.file.clone().filter(|_| !choose) {
            Some(p) => p,
            None => {
                let name = format!("{}.{extension}", self.title.to_lowercase().replace(' ', "-"));
                let Some(p) = crate::devshot::save_dialog(rfd::FileDialog::new(), &name) else { return };
                p
            }
        };
        match std::fs::write(&path, &self.text) {
            Ok(()) => {
                Recent::add(ctx.data_dir, false, &path);
                self.saved = self.text.clone();
                ctx.toasts.success(tr!("Saved {path}", path = path.display()));
                self.file = Some(path);
            }
            Err(e) => ctx.toasts.error(tr!("Cannot save {path}: {e}", path = path.display(), e = e)),
        }
    }

    fn open(&mut self, ctx: &mut AppCtx, insert: bool) {
        let Some(path) = crate::devshot::open_dialog(rfd::FileDialog::new()) else { return };
        match std::fs::read_to_string(&path) {
            Ok(t) if insert => self.editor.insert(&mut self.text, &t),
            Ok(t) => {
                self.saved = t.clone();
                self.text = t;
                self.file = Some(path);
            }
            Err(e) => ctx.toasts.error(tr!("Cannot read {path}: {e}", path = path.display(), e = e)),
        }
    }

    /// The editor commands; false for anything else.
    pub fn command(&mut self, cmd: &Cmd, ctx: &mut AppCtx, egui: &egui::Context, comment: &str, extension: &str) -> bool {
        let text = &mut self.text;
        match cmd {
            Cmd::Save => self.save(ctx, false, extension),
            Cmd::SaveAs => self.save(ctx, true, extension),
            Cmd::OpenHere => self.open(ctx, false),
            Cmd::InsertFile => self.open(ctx, true),
            Cmd::Upper => self.editor.map_selection(text, str::to_uppercase),
            Cmd::Lower => self.editor.map_selection(text, str::to_lowercase),
            Cmd::Comment => self.editor.map_lines(text, |l| format!("{comment} {l}")),
            Cmd::Uncomment => self.editor.map_lines(text, |l| {
                let rest = l.trim_start();
                match rest.strip_prefix(comment) {
                    Some(r) => format!("{}{}", &l[..l.len() - rest.len()], r.strip_prefix(' ').unwrap_or(r)),
                    None => l.to_string(),
                }
            }),
            Cmd::Find | Cmd::Replace => {
                let mut f = self.editor.find.take().unwrap_or_default();
                if let Some(s) = self.editor.selection.clone().and_then(|r| text.get(r)).filter(|s| !s.contains('\n')) {
                    f.needle = s.to_string();
                }
                f.replace = *cmd == Cmd::Replace;
                f.focus = true;
                self.editor.find = Some(f);
            }
            Cmd::FindNext => self.editor.find_from_cursor(text),
            Cmd::FindPrevious => self.editor.find_backwards(text),
            Cmd::Goto => self.editor.goto = Some(String::new()),
            Cmd::Insert(s) => self.editor.insert(text, s),
            Cmd::FocusEditor => self.editor.focus(egui),
            Cmd::Rename(t) => {
                self.title = t.clone();
            }
            _ => return false,
        }
        true
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx, complete: &mut dyn FnMut(&str, usize) -> Completions) {
        self.editor.opts = ctx.settings.into();
        self.editor.bars(ui, &mut self.text);
        let id = egui::Id::unique(("script", self.id));
        egui::Frame::new().fill(ui.visuals().extreme_bg_color).inner_margin(4.0).show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            let (size, lines) = (ctx.settings.font_size, ctx.settings.show_line_numbers);
            editor::code_editor(ui, id, &mut self.text, &mut self.editor, size, lines, ctx.dark, complete);
            if std::mem::take(&mut self.focus) {
                self.editor.focus(ui.ctx());
            }
        });
    }
}

//! Application paths and user settings.
//!
//! The data directory defaults to the platform's application data folder and
//! can be overridden with the `SQLVANTA_DATA_DIR` environment variable (used
//! by the Docker image, which mounts a volume there).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{Error, Result};

pub const ENV_DATA_DIR: &str = "SQLVANTA_DATA_DIR";

/// Resolve the directory holding profiles, the vault, history and settings.
pub fn data_dir() -> Result<PathBuf> {
    if let Ok(dir) = std::env::var(ENV_DATA_DIR) {
        if !dir.trim().is_empty() {
            return Ok(PathBuf::from(dir));
        }
    }
    directories::ProjectDirs::from("me", "senthilnasa", "SQLvanta")
        .map(|p| p.data_dir().to_path_buf())
        .ok_or_else(|| Error::Config("cannot determine the user data directory".into()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Theme {
    #[default]
    Dark,
    Light,
    System,
}

/// Font of one part of the window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AreaFont {
    /// Font file (`.ttf` / `.otf`); empty = the application's own.
    pub file: String,
    /// Size in points; 0 = the general size.
    pub size: f32,
}

impl AreaFont {
    pub fn size_or(&self, general: f32) -> f32 {
        if self.size > 0.0 {
            self.size
        } else {
            general
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Fonts {
    pub editor: AreaFont,
    pub grid: AreaFont,
    pub tree: AreaFont,
    pub messages: AreaFont,
}

/// The lower tab a new query tab shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum StartTab {
    #[default]
    Messages,
    TableData,
    Info,
    History,
}

/// User preferences, persisted as `settings.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub theme: Theme,
    /// Interface language (`en`, `es`, `de`, ...); empty = the system's.
    pub language: String,
    /// Editor and grid font size in points.
    pub font_size: f32,
    /// Maximum rows fetched for an ad-hoc query result. 0 = unlimited.
    pub result_row_limit: usize,
    /// Rows per page in the table data browser.
    pub page_size: usize,
    /// Ask before running DROP / TRUNCATE / unrestricted DELETE / UPDATE.
    pub confirm_destructive: bool,
    /// Statement timeout in seconds applied to query tabs (0 = none). Uses
    /// `max_execution_time` on MySQL and `max_statement_time` on MariaDB.
    pub query_timeout_secs: u64,
    /// Number of history entries to keep.
    pub history_limit: usize,
    /// Stop "Execute all" at the first failing statement.
    pub stop_on_error: bool,
    /// Auto-lock the vault after this many idle minutes (0 = never).
    pub auto_lock_minutes: u64,
    pub show_line_numbers: bool,
    /// Wrap long lines in the SQL editor.
    pub word_wrap: bool,
    /// Columns per indent step.
    pub tab_width: usize,
    /// Tab inserts spaces instead of a tab character.
    pub spaces_for_tabs: bool,
    /// New lines keep the indentation.
    pub auto_indent: bool,
    /// Suggest names while typing.
    /// Profile every single SELECT run from the editor.
    pub query_profiler: bool,
    /// Stay in the editor after a query, instead of going to the result.
    pub keep_editor_focus: bool,
    /// SQL formatter preferences.
    pub format: crate::sql::format::FormatStyle,
    /// Window layout the settings were saved with (see [`Settings::load`]).
    #[serde(default)]
    pub layout_version: u32,
    /// Quote every name in generated statements (else only where needed).
    pub backquotes: bool,
    /// Ask before closing a tab with unsaved query text.
    pub prompt_unsaved: bool,
    /// Double-click in the object browser types the name into the editor.
    pub dblclick_pastes_name: bool,
    /// F5 executes and F9 refreshes, instead of the other way round.
    pub execute_f5: bool,
    /// Result pane above the SQL editor.
    pub results_on_top: bool,
    pub autocomplete: bool,
    pub start_tab: StartTab,
    /// Reopen the connections and query tabs of the last run.
    pub restore_session: bool,
    /// Reload the Table Data tab each time it is opened.
    pub refresh_table_on_focus: bool,
    /// Show table data page by page.
    pub auto_paging: bool,
    /// Ask GitHub for a newer release at start and once a day. Stored under
    /// a new name: 2.0.0 wrote `check_updates = false` without being asked.
    #[serde(rename = "notify_updates")]
    pub check_updates: bool,
    /// A version the user does not want to hear about again.
    pub skipped_version: String,
    /// Signal when a task that ran for a while has finished.
    pub notify_finished: bool,
    /// Object browser background (RGB); `None` = the theme's.
    pub tree_color: Option<[u8; 3]>,
    pub fonts: Fonts,
    /// Syntax and editor background colours that replace the theme's, by name.
    pub light_colors: BTreeMap<String, [u8; 3]>,
    pub dark_colors: BTreeMap<String, [u8; 3]>,
    /// Folder of Oracle Instant Client; empty = the system's library path.
    pub oracle_client_dir: String,
    /// The optional AI assistant; off until set up.
    pub assistant: crate::assist::AssistConfig,
}

/// Current window layout.
pub const LAYOUT_VERSION: u32 = 2;

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: Theme::Light,
            language: String::new(),
            font_size: 13.0,
            result_row_limit: 5000,
            page_size: 200,
            confirm_destructive: true,
            query_timeout_secs: 0,
            history_limit: 1000,
            stop_on_error: true,
            auto_lock_minutes: 0,
            show_line_numbers: true,
            word_wrap: true,
            tab_width: 4,
            spaces_for_tabs: false,
            auto_indent: true,
            query_profiler: false,
            format: Default::default(),
            layout_version: LAYOUT_VERSION,
            backquotes: true,
            keep_editor_focus: true,
            prompt_unsaved: true,
            dblclick_pastes_name: false,
            execute_f5: false,
            results_on_top: false,
            autocomplete: true,
            start_tab: StartTab::Messages,
            restore_session: true,
            refresh_table_on_focus: false,
            auto_paging: true,
            check_updates: true,
            skipped_version: String::new(),
            notify_finished: true,
            tree_color: None,
            fonts: Fonts::default(),
            light_colors: BTreeMap::new(),
            dark_colors: BTreeMap::new(),
            oracle_client_dir: String::new(),
            assistant: Default::default(),
        }
    }
}

impl Settings {
    pub fn load(dir: &Path) -> Result<Self> {
        let path = dir.join("settings.toml");
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                let mut s: Self = toml::from_str(&text)?;
                // Layout 2 was designed around the light theme: switch once,
                // after that the user's choice stands.
                if s.layout_version < LAYOUT_VERSION {
                    s.theme = Theme::Light;
                    s.layout_version = LAYOUT_VERSION;
                }
                Ok(s)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn save(&self, dir: &Path) -> Result<()> {
        let text = toml::to_string_pretty(self)?;
        crate::store::write_atomic(&dir.join("settings.toml"), text.as_bytes())
    }

    /// Clamp values to sensible ranges after loading or editing.
    pub fn sanitize(&mut self) {
        self.font_size = self.font_size.clamp(8.0, 32.0);
        let f = &mut self.fonts;
        for a in [&mut f.editor, &mut f.grid, &mut f.tree, &mut f.messages] {
            if a.size > 0.0 {
                a.size = a.size.clamp(8.0, 32.0);
            }
        }
        self.page_size = self.page_size.clamp(10, 100_000);
        self.history_limit = self.history_limit.clamp(10, 100_000);
        self.tab_width = self.tab_width.clamp(1, 8);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Settings { theme: Theme::Light, page_size: 50, tree_color: Some([1, 2, 3]), ..Default::default() };
        s.fonts.editor = AreaFont { file: "x.ttf".into(), size: 15.0 };
        s.dark_colors.insert("keyword".into(), [9, 9, 9]);
        s.start_tab = StartTab::History;
        s.assistant.enabled = true;
        s.save(dir.path()).unwrap();
        assert_eq!(Settings::load(dir.path()).unwrap(), s);
    }

    #[test]
    fn missing_file_gives_defaults() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(Settings::load(dir.path()).unwrap(), Settings::default());
    }

    #[test]
    fn the_update_check_is_on_after_an_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("settings.toml"), "check_updates = false\n").unwrap();
        let mut s = Settings::load(dir.path()).unwrap();
        assert!(s.check_updates);
        s.check_updates = false;
        s.save(dir.path()).unwrap();
        assert!(!Settings::load(dir.path()).unwrap().check_updates);
    }

    #[test]
    fn partial_file_fills_defaults() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("settings.toml"), "theme = \"light\"\n").unwrap();
        let s = Settings::load(dir.path()).unwrap();
        assert_eq!(s.theme, Theme::Light);
        assert_eq!(s.page_size, Settings::default().page_size);
    }
}

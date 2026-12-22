//! Application paths and user settings.
//!
//! The data directory defaults to the platform's application data folder and
//! can be overridden with the `SQLVANTA_DATA_DIR` environment variable (used
//! by the Docker image, which mounts a volume there).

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

/// User preferences, persisted as `settings.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub theme: Theme,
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
    pub autocomplete: bool,
    /// Profile every single SELECT run from the editor.
    pub query_profiler: bool,
    /// Stay in the editor after a query, instead of going to the result.
    pub keep_editor_focus: bool,
    /// F5 executes the current query (F9 still works).
    pub execute_with_f5: bool,
    /// SQL formatter preferences.
    pub format: crate::sql::format::FormatStyle,
    /// Window layout the settings were saved with (see [`Settings::load`]).
    #[serde(default)]
    pub layout_version: u32,
}

/// Current window layout.
pub const LAYOUT_VERSION: u32 = 2;

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: Theme::Light,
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
            autocomplete: true,
            query_profiler: false,
            keep_editor_focus: true,
            execute_with_f5: false,
            format: Default::default(),
            layout_version: LAYOUT_VERSION,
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
        let s = Settings { theme: Theme::Light, page_size: 50, ..Default::default() };
        s.save(dir.path()).unwrap();
        assert_eq!(Settings::load(dir.path()).unwrap(), s);
    }

    #[test]
    fn missing_file_gives_defaults() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(Settings::load(dir.path()).unwrap(), Settings::default());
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

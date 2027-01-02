//! Adds `sqlvanta-cli mcp` to the AI apps on this computer, and takes it away
//! again. The apps use the person's own plan (Claude, ChatGPT, Copilot, …), so
//! no API key is involved. Everything else in their settings stays as it is.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::config::ENV_DATA_DIR;
use crate::msix::StorePackage;
use crate::store::write_atomic;
use crate::{Error, Result};

/// The name of the entry in the apps' settings.
const NAME: &str = "sqlvanta";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum App {
    ClaudeDesktop,
    ClaudeCode,
    /// The ChatGPT desktop app, the Codex CLI and its IDE extension share it.
    ChatGpt,
    Cursor,
    VsCode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    /// The app is not on this computer.
    Missing,
    Ready,
    Connected,
    /// Connected to a copy of SQLvanta elsewhere, or with other settings.
    Outdated,
    /// Its settings cannot be read; they are left alone.
    Unreadable(String),
}

/// What an app has to start.
#[derive(Debug, Clone)]
pub struct Server {
    pub cli: PathBuf,
    /// Set when this program uses a data folder of its own.
    pub data_dir: Option<String>,
}

impl Server {
    /// For the running program.
    pub fn current() -> Self {
        Self {
            cli: std::env::current_exe().map(|e| super::access::cli_path(&e)).unwrap_or_else(|_| "sqlvanta-cli".into()),
            data_dir: std::env::var(ENV_DATA_DIR).ok().filter(|v| !v.trim().is_empty()),
        }
    }

    fn json(&self, typed: bool) -> Value {
        let mut s = Map::new();
        if typed {
            s.insert("type".into(), "stdio".into());
        }
        s.insert("command".into(), self.cli.display().to_string().into());
        s.insert("args".into(), json!(["mcp"]));
        if let Some(d) = &self.data_dir {
            s.insert("env".into(), json!({ ENV_DATA_DIR: d }));
        }
        Value::Object(s)
    }

    fn matches(&self, entry: &Value) -> bool {
        let env = entry.get("env").and_then(|e| e.get(ENV_DATA_DIR)).and_then(Value::as_str);
        entry.get("command").and_then(Value::as_str) == Some(&*self.cli.display().to_string())
            && entry.get("args") == Some(&json!(["mcp"]))
            && env == self.data_dir.as_deref()
    }
}

/// The folders the apps are looked for in.
#[derive(Debug, Clone, Default)]
pub struct Places {
    pub home: PathBuf,
    /// Settings of desktop apps: `%APPDATA%`, `~/Library/Application Support` or `~/.config`.
    pub settings: PathBuf,
    /// `%LOCALAPPDATA%\Packages`, where Store packages keep theirs.
    pub packages: Option<PathBuf>,
    /// Where programs are looked for.
    pub path: Vec<PathBuf>,
    pub codex_home: Option<PathBuf>,
    pub claude_home: Option<PathBuf>,
    /// This program is a Store package: Windows keeps new files it makes in
    /// the settings folder to itself.
    pub store: bool,
}

impl Places {
    pub fn current() -> Option<Self> {
        // Tests of the app must not reach the real settings of other apps.
        #[cfg(debug_assertions)]
        if let Some(home) = std::env::var_os("SQLVANTA_DEV_HOME").map(PathBuf::from) {
            let path = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
            let (settings, claude_home) = (home.join("settings"), Some(home.clone()));
            return Some(Self { settings, claude_home, path, home, ..Self::default() });
        }
        let dirs = directories::BaseDirs::new()?;
        let home = dirs.home_dir().to_path_buf();
        let var = |name| std::env::var_os(name).filter(|v: &OsString| !v.is_empty()).map(PathBuf::from);
        let mut path: Vec<PathBuf> = var("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
        // A desktop app does not get the PATH of the person's terminal.
        path.extend([home.join(".local/bin"), home.join(".claude/local"), home.join(".npm-global/bin")]);
        if cfg!(windows) {
            path.push(dirs.config_dir().join("npm"));
        } else {
            path.extend(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from));
        }
        Some(Self {
            settings: dirs.config_dir().to_path_buf(),
            packages: cfg!(windows).then(|| dirs.data_local_dir().join("Packages")),
            path,
            codex_home: var("CODEX_HOME"),
            claude_home: var("CLAUDE_CONFIG_DIR"),
            store: StorePackage::current().is_some(),
            home,
        })
    }

    fn program(&self, name: &str) -> Option<PathBuf> {
        let names = if cfg!(windows) { vec![format!("{name}.exe"), format!("{name}.cmd")] } else { vec![name.to_string()] };
        // Never from a relative folder, which could be anywhere.
        self.path.iter().filter(|d| d.is_absolute()).flat_map(|d| names.iter().map(move |n| d.join(n))).find(|p| p.is_file())
    }

    fn package(&self, prefix: &str) -> Vec<PathBuf> {
        let Some(list) = self.packages.as_ref().and_then(|p| std::fs::read_dir(p).ok()) else { return Vec::new() };
        list.flatten().filter(|e| e.file_name().to_string_lossy().starts_with(prefix)).map(|e| e.path()).collect()
    }

    /// Settings files to change. A Claude from a package has its own folder.
    fn files(&self, app: App) -> Vec<PathBuf> {
        const DESKTOP: &str = "claude_desktop_config.json";
        match app {
            App::ClaudeDesktop => {
                let packaged = self.package("Claude_").into_iter().map(|p| p.join("LocalCache").join("Roaming").join("Claude"));
                packaged.chain([self.settings.join("Claude")]).filter(|d| d.is_dir()).map(|d| d.join(DESKTOP)).collect()
            }
            App::ClaudeCode => vec![self.claude_home.as_ref().unwrap_or(&self.home).join(".claude.json")],
            App::ChatGpt => vec![self.codex_home.clone().unwrap_or_else(|| self.home.join(".codex")).join("config.toml")],
            App::Cursor => vec![self.home.join(".cursor").join("mcp.json")],
            App::VsCode => vec![self.settings.join("Code").join("User").join("mcp.json")],
        }
    }

    fn found(&self, app: App) -> bool {
        let file = |app| self.files(app).first().and_then(|f| f.parent().map(Path::is_dir)).unwrap_or(false);
        match app {
            App::ClaudeCode => self.program("claude").is_some(),
            App::ChatGpt => {
                file(app)
                    || self.program("codex").is_some()
                    || !self.package("OpenAI.").is_empty()
                    || (cfg!(target_os = "macos") && Path::new("/Applications/ChatGPT.app").exists())
            }
            _ => file(app),
        }
    }
}

impl App {
    pub const ALL: [App; 5] = [App::ClaudeDesktop, App::ClaudeCode, App::ChatGpt, App::Cursor, App::VsCode];

    pub fn label(self) -> &'static str {
        match self {
            App::ClaudeDesktop => "Claude Desktop",
            App::ClaudeCode => "Claude Code",
            App::ChatGpt => "ChatGPT, Codex",
            App::Cursor => "Cursor",
            App::VsCode => "VS Code",
        }
    }

    /// For `sqlvanta-cli mcp connect`.
    pub fn from_name(name: &str) -> Option<App> {
        Some(match name.to_ascii_lowercase().as_str() {
            "claude-desktop" | "claude" => App::ClaudeDesktop,
            "claude-code" => App::ClaudeCode,
            "chatgpt" | "codex" => App::ChatGpt,
            "cursor" => App::Cursor,
            "vscode" | "code" => App::VsCode,
            _ => return None,
        })
    }

    /// Where to get it.
    pub fn url(self) -> &'static str {
        match self {
            App::ClaudeDesktop => "https://claude.com/download",
            App::ClaudeCode => "https://claude.com/claude-code",
            App::ChatGpt => "https://chatgpt.com/download",
            App::Cursor => "https://cursor.com/download",
            App::VsCode => "https://code.visualstudio.com/download",
        }
    }

    /// The key of the servers in its JSON settings.
    fn key(self) -> &'static str {
        if self == App::VsCode {
            "servers"
        } else {
            "mcpServers"
        }
    }

    pub fn state(self, places: &Places, server: &Server) -> State {
        if !places.found(self) {
            return State::Missing;
        }
        let mut states = places.files(self).into_iter().map(|f| match self.entry(&f) {
            Ok(None) => State::Ready,
            Ok(Some(e)) if server.matches(&e) => State::Connected,
            Ok(Some(_)) => State::Outdated,
            Err(e) => State::Unreadable(e.to_string()),
        });
        let first = states.next().unwrap_or(State::Ready);
        states.fold(first, |a, b| match (a, b) {
            (a, b) if a == b => a,
            (State::Unreadable(e), _) | (_, State::Unreadable(e)) => State::Unreadable(e),
            (State::Ready, _) | (_, State::Ready) => State::Ready,
            _ => State::Outdated,
        })
    }

    fn entry(self, file: &Path) -> Result<Option<Value>> {
        let text = read(file)?;
        if self == App::ChatGpt {
            let doc = toml_document(&text, file)?;
            let Some(item) = doc.get("mcp_servers").and_then(|s| s.get(NAME)) else { return Ok(None) };
            let text = |key: &str| item.get(key).and_then(|v| v.as_str()).map(str::to_string);
            let args: Vec<_> = item.get("args").and_then(|a| a.as_array()).into_iter().flatten().filter_map(|a| a.as_str()).collect();
            let env = item.get("env").and_then(|e| e.get(ENV_DATA_DIR)).and_then(|v| v.as_str());
            return Ok(Some(json!({ "command": text("command"), "args": args, "env": { ENV_DATA_DIR: env } })));
        }
        Ok(json_document(&text, file)?.get(self.key()).and_then(|s| s.get(NAME)).cloned())
    }

    /// Add SQLvanta, or renew its entry.
    pub fn connect(self, places: &Places, server: &Server) -> Result<()> {
        if self == App::ClaudeCode {
            let _ = claude_code(places, &["mcp", "remove", "--scope", "user", NAME]);
            // `--env` takes every word up to the next option.
            let variable = server.data_dir.as_ref().map(|d| format!("{ENV_DATA_DIR}={d}"));
            let cli = server.cli.display().to_string();
            let mut args = vec!["mcp", "add"];
            args.extend(variable.as_deref().map(|v| ["--env", v]).into_iter().flatten());
            args.extend(["--scope", "user", NAME, "--", &cli, "mcp"]);
            return claude_code(places, &args);
        }
        self.change(places, |text, file| {
            if self == App::ChatGpt {
                let mut doc = toml_document(text, file)?;
                let servers = doc.entry("mcp_servers").or_insert_with(|| {
                    let mut t = toml_edit::Table::new();
                    t.set_implicit(true);
                    t.into()
                });
                let servers = servers.as_table_like_mut().ok_or_else(|| unexpected(file))?;
                let mut t = toml_edit::Table::new();
                t["command"] = toml_edit::value(server.cli.display().to_string());
                t["args"] = toml_edit::value(toml_edit::Array::from_iter(["mcp"]));
                if let Some(d) = &server.data_dir {
                    t["env"] = toml_edit::value(toml_edit::InlineTable::from_iter([(ENV_DATA_DIR, d.as_str())]));
                }
                servers.insert(NAME, t.into());
                return Ok(Some(doc.to_string()));
            }
            let mut doc = json_document(text, file)?;
            let servers = doc.entry(self.key()).or_insert_with(|| json!({}));
            servers.as_object_mut().ok_or_else(|| unexpected(file))?.insert(NAME.into(), server.json(self == App::VsCode));
            Ok(Some(serde_json::to_string_pretty(&doc)? + "\n"))
        })
    }

    /// Take SQLvanta away from the app.
    pub fn disconnect(self, places: &Places) -> Result<()> {
        if self == App::ClaudeCode {
            return claude_code(places, &["mcp", "remove", "--scope", "user", NAME]);
        }
        self.change(places, |text, file| {
            if self == App::ChatGpt {
                let mut doc = toml_document(text, file)?;
                let servers = doc.get_mut("mcp_servers").and_then(|s| s.as_table_like_mut());
                return Ok(servers.and_then(|s| s.remove(NAME)).map(|_| doc.to_string()));
            }
            let mut doc = json_document(text, file)?;
            let servers = doc.get_mut(self.key()).and_then(Value::as_object_mut);
            match servers.and_then(|s| s.shift_remove(NAME)) {
                Some(_) => Ok(Some(serde_json::to_string_pretty(&doc)? + "\n")),
                None => Ok(None),
            }
        })
    }

    fn change(self, places: &Places, edit: impl Fn(&str, &Path) -> Result<Option<String>>) -> Result<()> {
        let files = places.files(self);
        if files.is_empty() {
            return Err(Error::invalid(format!("{} was not found on this computer", self.label())));
        }
        // All are read before the first is written.
        let mut changes = Vec::new();
        for file in files {
            let text = read(&file)?;
            if let Some(new) = edit(&text, &file)? {
                changes.push((file, text, new));
            }
        }
        for (file, old, new) in changes {
            write(&file, &old, &new, places.store && self != App::ChatGpt && self != App::Cursor)?;
        }
        Ok(())
    }
}

fn read(file: &Path) -> Result<String> {
    match std::fs::read_to_string(file) {
        Ok(text) => Ok(text.trim_start_matches('\u{feff}').to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(Error::invalid(format!("{}: {e}", file.display()))),
    }
}

fn write(file: &Path, old: &str, new: &str, in_place: bool) -> Result<()> {
    if !old.is_empty() {
        let mut backup = file.as_os_str().to_owned();
        backup.push(".before-sqlvanta");
        write_atomic(Path::new(&backup), old.as_bytes())?;
    }
    if in_place {
        // Only a change of a file that is there reaches the other app.
        if !file.exists() {
            return Err(Error::invalid(format!(
                "Windows does not let the Microsoft Store version of SQLvanta create {}. Create the file from the app itself \
                 (Claude: Settings, Developer, Edit Config; VS Code: the command \"MCP: Open User Configuration\") and connect again",
                file.display()
            )));
        }
        return Ok(std::fs::write(file, new)?);
    }
    // A link stays a link, for people who keep their settings elsewhere.
    let target = std::fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    write_atomic(&target, new.as_bytes())
}

fn json_document(text: &str, file: &Path) -> Result<Map<String, Value>> {
    if text.trim().is_empty() {
        return Ok(Map::new());
    }
    serde_json::from_str(text).map_err(|e| unreadable(file, e))
}

fn toml_document(text: &str, file: &Path) -> Result<toml_edit::DocumentMut> {
    text.parse().map_err(|e: toml_edit::TomlError| unreadable(file, e.message()))
}

fn unreadable(file: &Path, why: impl std::fmt::Display) -> Error {
    Error::invalid(format!("{} cannot be read, so it was not changed: {why}", file.display()))
}

fn unexpected(file: &Path) -> Error {
    unreadable(file, "the list of servers has another form than expected")
}

/// Claude Code writes its settings all the time, so only it may change them.
fn claude_code(places: &Places, args: &[&str]) -> Result<()> {
    let program = places.program("claude").ok_or_else(|| Error::invalid("Claude Code was not found on this computer"))?;
    let mut command = std::process::Command::new(program);
    command.args(args).current_dir(&places.home).stdin(std::process::Stdio::null());
    if let Some(d) = &places.claude_home {
        command.env("CLAUDE_CONFIG_DIR", d);
    }
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0000); // no console window
    let out = command.output()?;
    if out.status.success() {
        return Ok(());
    }
    let said = [out.stderr, out.stdout].map(|b| String::from_utf8_lossy(&b).trim().to_string());
    Err(Error::invalid(format!("Claude Code: {}", said.iter().find(|s| !s.is_empty()).map_or("failed", |s| s))))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn places(home: &Path) -> Places {
        let places = Places {
            home: home.join("home"),
            settings: home.join("settings"),
            packages: Some(home.join("Packages")),
            ..Default::default()
        };
        for d in [&places.home, &places.settings] {
            std::fs::create_dir_all(d).unwrap();
        }
        places
    }

    fn server() -> Server {
        Server { cli: r"C:\new folder\sqlvanta-cli.exe".into(), data_dir: None }
    }

    #[test]
    fn connects_and_disconnects_keeping_everything_else() {
        let dir = tempfile::tempdir().unwrap();
        let places = places(dir.path());
        let cases = [
            (App::ClaudeDesktop, r#"{"zeta":1,"mcpServers":{"other":{"command":"x"}},"alpha":{"b":[1,2]}}"#),
            (App::Cursor, r#"{"mcpServers":{}}"#),
            (App::VsCode, r#"{"inputs":[],"servers":{"other":{"url":"http://localhost"}}}"#),
            (App::ChatGpt, "# mine\nmodel = \"x\" # keep\n\n[mcp_servers.other]\ncommand = \"y\"\n\n[tui]\ntheme = 1\n"),
        ];
        for (app, before) in cases {
            std::fs::create_dir_all(places.settings.join("Claude")).unwrap();
            let file = places.files(app).remove(0);
            if app != App::ClaudeDesktop {
                assert_eq!(app.state(&places, &server()), State::Missing, "{app:?}");
            }
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            assert_eq!(app.state(&places, &server()), State::Ready);
            std::fs::write(&file, before).unwrap();
            app.connect(&places, &server()).unwrap();
            assert_eq!(app.state(&places, &server()), State::Connected, "{app:?}");
            let moved = Server { cli: "/elsewhere".into(), ..server() };
            assert_eq!(app.state(&places, &moved), State::Outdated);
            let own = Server { data_dir: Some(r"D:\da ta".into()), ..server() };
            assert_eq!(app.state(&places, &own), State::Outdated);
            app.connect(&places, &own).unwrap();
            assert_eq!(app.state(&places, &own), State::Connected);
            app.disconnect(&places).unwrap();
            assert_eq!(app.state(&places, &own), State::Ready);
            let after = std::fs::read_to_string(&file).unwrap();
            if app == App::ChatGpt {
                assert_eq!(after, before);
            } else {
                let parse = |t: &str| serde_json::from_str::<Map<String, Value>>(t).unwrap();
                let order = |m: &Map<String, Value>| m.keys().cloned().collect::<Vec<_>>();
                assert_eq!(parse(&after), parse(before));
                assert_eq!(order(&parse(&after)), order(&parse(before)), "{app:?}");
            }
        }
    }

    #[test]
    fn starts_settings_that_are_not_there_yet() {
        let dir = tempfile::tempdir().unwrap();
        let places = places(dir.path());
        App::ChatGpt.connect(&places, &server()).unwrap();
        let text = std::fs::read_to_string(places.home.join(".codex/config.toml")).unwrap();
        assert!(text.starts_with("[mcp_servers.sqlvanta]\n"), "{text}");
        assert!(App::ClaudeDesktop.connect(&places, &server()).is_err());
    }

    #[test]
    fn leaves_settings_it_cannot_read_alone() {
        let dir = tempfile::tempdir().unwrap();
        let places = places(dir.path());
        for (app, text) in
            [(App::Cursor, "{ // a comment\n}"), (App::VsCode, r#"{"servers":[]}"#), (App::ChatGpt, "model = "), (App::ClaudeDesktop, "[]")]
        {
            std::fs::create_dir_all(places.settings.join("Claude")).unwrap();
            let file = places.files(app).remove(0);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, text).unwrap();
            assert!(app.connect(&places, &server()).is_err(), "{app:?}");
            assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
        }
        assert!(matches!(App::Cursor.state(&places, &server()), State::Unreadable(_)));
    }

    #[test]
    fn a_packaged_claude_has_its_own_settings() {
        let dir = tempfile::tempdir().unwrap();
        let mut places = places(dir.path());
        let own = places.packages.clone().unwrap().join("Claude_abc/LocalCache/Roaming/Claude");
        std::fs::create_dir_all(&own).unwrap();
        std::fs::create_dir_all(places.settings.join("Claude")).unwrap();
        App::ClaudeDesktop.connect(&places, &server()).unwrap();
        for d in [&own, &places.settings.join("Claude")] {
            assert!(d.join("claude_desktop_config.json").exists());
        }
        // Only one of two: not connected.
        std::fs::remove_file(own.join("claude_desktop_config.json")).unwrap();
        assert_eq!(App::ClaudeDesktop.state(&places, &server()), State::Ready);
        // From the Store, files that are not there cannot be made.
        places.store = true;
        let error = App::ClaudeDesktop.connect(&places, &server()).unwrap_err().to_string();
        assert!(error.contains("Edit Config"), "{error}");
        std::fs::write(own.join("claude_desktop_config.json"), "{}").unwrap();
        App::ClaudeDesktop.connect(&places, &server()).unwrap();
        assert_eq!(App::ClaudeDesktop.state(&places, &server()), State::Connected);
    }
}

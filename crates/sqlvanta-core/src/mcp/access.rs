//! Which connections AI apps may use. Nothing is allowed until the person says
//! so, on the command line or in the preferences; the server only reads this.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::profile::{profiles_from_env, ConnectionProfile};
use crate::shared::{self, Attachments};
use crate::store::{write_atomic, ProfileStore};
use crate::{Error, Result};

const FILE: &str = "mcp.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Off,
    Read,
    Write,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Allowed {
    pub id: Uuid,
    /// The name at the time it was allowed, for when it is gone.
    pub name: String,
    #[serde(default)]
    pub write: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Access {
    #[serde(default)]
    pub connections: Vec<Allowed>,
}

impl Access {
    /// A file that cannot be read is an error: then nothing is allowed.
    pub fn load(data_dir: &Path) -> Result<Self> {
        match std::fs::read_to_string(data_dir.join(FILE)) {
            Ok(text) => Ok(serde_json::from_str(&text)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    fn save(&self, data_dir: &Path) -> Result<()> {
        write_atomic(&data_dir.join(FILE), &serde_json::to_vec_pretty(self)?)
    }

    pub fn level(&self, id: Uuid) -> Level {
        match self.connections.iter().find(|a| a.id == id) {
            None => Level::Off,
            Some(a) if a.write => Level::Write,
            Some(_) => Level::Read,
        }
    }
}

/// A connection that can be offered to AI apps.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub profile: ConnectionProfile,
    /// Where it comes from, when not saved here.
    pub origin: &'static str,
}

/// Environment, saved and accepted team connections, the first of a name
/// winning as everywhere else.
pub fn candidates(data_dir: &Path) -> Result<Vec<Candidate>> {
    let mut out: Vec<Candidate> = Vec::new();
    let mut add = |profile: ConnectionProfile, origin| {
        if !out.iter().any(|c| c.profile.name.eq_ignore_ascii_case(&profile.name)) {
            out.push(Candidate { profile, origin });
        }
    };
    for (p, _) in profiles_from_env() {
        add(p, "environment");
    }
    for p in ProfileStore::load(data_dir)?.profiles {
        add(p, "");
    }
    for a in &Attachments::load(data_dir)?.files {
        let Ok(file) = shared::read(&a.path) else { continue };
        for e in file.connections.iter().filter(|e| a.accepted(e)) {
            add(shared::compose(a.id, e, &a.personal(e)), "team");
        }
    }
    Ok(out)
}

/// The allowed connections that still exist, with whether they may be written to.
pub fn allowed(data_dir: &Path) -> Result<Vec<(Candidate, bool)>> {
    let access = Access::load(data_dir)?;
    Ok(candidates(data_dir)?
        .into_iter()
        .filter_map(|c| match access.level(c.profile.id) {
            Level::Off => None,
            // A read-only connection is never written to.
            level => {
                let write = level == Level::Write && !c.profile.read_only && c.profile.engine.is_sql();
                Some((c, write))
            }
        })
        .collect())
}

fn find(data_dir: &Path, name: &str) -> Result<Candidate> {
    let found = candidates(data_dir)?.into_iter().find(|c| c.profile.name.eq_ignore_ascii_case(name));
    found.ok_or_else(|| Error::invalid(format!("There is no saved connection called '{name}'")))
}

/// Give the connection `id` the level `level`.
pub fn set_level(data_dir: &Path, id: Uuid, name: &str, level: Level) -> Result<()> {
    let mut access = Access::load(data_dir)?;
    access.connections.retain(|a| a.id != id);
    if level != Level::Off {
        access.connections.push(Allowed { id, name: name.to_string(), write: level == Level::Write });
    }
    access.save(data_dir)
}

/// `mcp allow`: returns the connection, so the caller can say what happened.
pub fn allow(data_dir: &Path, name: &str, write: bool) -> Result<ConnectionProfile> {
    let p = find(data_dir, name)?.profile;
    if write && p.read_only {
        return Err(Error::invalid(format!("'{}' is a read-only connection, so AI apps cannot write to it", p.name)));
    }
    if write && !p.engine.is_sql() {
        return Err(Error::invalid(format!("AI apps can only read {} connections", p.engine.label())));
    }
    set_level(data_dir, p.id, &p.name, if write { Level::Write } else { Level::Read })?;
    Ok(p)
}

/// `mcp deny`: also works for a connection that no longer exists.
pub fn deny(data_dir: &Path, name: &str) -> Result<()> {
    let mut access = Access::load(data_dir)?;
    let id = find(data_dir, name).ok().map(|c| c.profile.id);
    let before = access.connections.len();
    access.connections.retain(|a| Some(a.id) != id && !a.name.eq_ignore_ascii_case(name));
    if access.connections.len() == before {
        return Err(Error::invalid(format!("'{name}' was not allowed")));
    }
    access.save(data_dir)
}

/// The command line tool that belongs to the program at `exe`.
pub fn cli_path(exe: &Path) -> PathBuf {
    let name = if cfg!(windows) { "sqlvanta-cli.exe" } else { "sqlvanta-cli" };
    // A Store package is reached by its alias, not by its folder.
    match crate::msix::StorePackage::current() {
        Some(package) => package.alias(name).unwrap_or_else(|| name.into()),
        None => Some(exe.with_file_name(name)).filter(|p| p.exists()).unwrap_or_else(|| name.into()),
    }
}

/// What to put into an AI app's configuration: title and text for each.
pub fn client_configs(cli: &Path, data_dir_variable: Option<&str>) -> Vec<(&'static str, String)> {
    let cli = cli.display().to_string();
    let env: serde_json::Map<String, serde_json::Value> =
        data_dir_variable.map(|d| (crate::config::ENV_DATA_DIR.to_string(), d.into())).into_iter().collect();
    let server = |extra: &[(&str, &str)]| {
        let mut s = serde_json::Map::new();
        for (k, v) in extra {
            s.insert(k.to_string(), (*v).into());
        }
        s.insert("command".into(), cli.clone().into());
        s.insert("args".into(), serde_json::json!(["mcp"]));
        if !env.is_empty() {
            s.insert("env".into(), env.clone().into());
        }
        serde_json::Value::Object(s)
    };
    let pretty = |v: serde_json::Value| serde_json::to_string_pretty(&v).unwrap_or_default();
    let flag = data_dir_variable.map(|d| format!(" --env {}=\"{d}\"", crate::config::ENV_DATA_DIR)).unwrap_or_default();
    // TOML takes the same escapes in strings as JSON.
    let quoted = |s: &str| serde_json::Value::from(s).to_string();
    let variables = data_dir_variable.map(|d| format!("env = {{ {} = {} }}\n", crate::config::ENV_DATA_DIR, quoted(d))).unwrap_or_default();
    vec![
        ("ChatGPT, Codex (config.toml)", format!("[mcp_servers.sqlvanta]\ncommand = {}\nargs = [\"mcp\"]\n{variables}", quoted(&cli))),
        ("Codex CLI", format!("codex mcp add sqlvanta{flag} -- \"{cli}\" mcp")),
        ("Claude Desktop, Cursor", pretty(serde_json::json!({ "mcpServers": { "sqlvanta": server(&[]) } }))),
        ("Claude Code", format!("claude mcp add{flag} sqlvanta -- \"{cli}\" mcp")),
        ("VS Code (mcp.json)", pretty(serde_json::json!({ "servers": { "sqlvanta": server(&[("type", "stdio")]) } }))),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::EngineKind;

    #[test]
    fn nothing_until_allowed_and_read_only_stays_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = ProfileStore::load(dir.path()).unwrap();
        for (name, read_only) in [("open", false), ("locked", true)] {
            let p = ConnectionProfile { id: Uuid::new_v4(), name: name.into(), read_only, ..Default::default() };
            store.profiles.push(p);
        }
        store.save().unwrap();
        assert!(allowed(dir.path()).unwrap().is_empty());
        allow(dir.path(), "OPEN", true).unwrap();
        assert!(allow(dir.path(), "locked", true).is_err());
        allow(dir.path(), "locked", false).unwrap();
        assert!(allow(dir.path(), "missing", false).is_err());
        let got: Vec<_> = allowed(dir.path()).unwrap().into_iter().map(|(c, w)| (c.profile.name, w)).collect();
        assert_eq!(got, [("open".to_string(), true), ("locked".to_string(), false)]);
        // A file that says "write" does not override the connection.
        let locked = store.profiles[1].id;
        set_level(dir.path(), locked, "locked", Level::Write).unwrap();
        assert!(!allowed(dir.path()).unwrap().iter().any(|(c, w)| c.profile.id == locked && *w));
        deny(dir.path(), "open").unwrap();
        assert!(deny(dir.path(), "open").is_err());
        assert_eq!(allowed(dir.path()).unwrap().len(), 1);
        std::fs::write(dir.path().join(FILE), "not json").unwrap();
        assert!(allowed(dir.path()).is_err());
        assert!(store.profiles.iter().all(|p| p.engine == EngineKind::MySql));
    }

    #[test]
    fn configurations_name_the_tool() {
        let configs = client_configs(Path::new("/opt/x/sqlvanta-cli"), None);
        assert!(configs.iter().all(|c| c.1.contains("sqlvanta-cli") && !c.1.contains("env")));
        let of = |configs: &[(&str, String)], app: &str| configs.iter().find(|c| c.0.starts_with(app)).unwrap().1.clone();
        let json: serde_json::Value = serde_json::from_str(&of(&configs, "Claude Desktop")).unwrap();
        assert_eq!(json["mcpServers"]["sqlvanta"]["args"][0], "mcp");
        let configs = client_configs(Path::new(r"C:\new folder\sqlvanta-cli.exe"), Some(r"D:\data"));
        for app in ["Claude Code", "Codex CLI"] {
            assert!(of(&configs, app).contains(r#"--env SQLVANTA_DATA_DIR="D:\data""#), "{app}");
        }
        let toml: toml::Table = of(&configs, "ChatGPT").parse().unwrap();
        let server = &toml["mcp_servers"]["sqlvanta"];
        assert_eq!(server["command"].as_str(), Some(r"C:\new folder\sqlvanta-cli.exe"));
        assert_eq!(server["env"]["SQLVANTA_DATA_DIR"].as_str(), Some(r"D:\data"));
    }
}

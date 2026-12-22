//! Moving connection details between computers: SQLvanta's own export file
//! and import of SQLyog's connection file.
//!
//! Passwords are only written when asked for, and then only inside a part
//! encrypted with a passphrase ([`Parcel`]).

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::profile::{ConnectionProfile, SslMode};
use crate::vault::{Cost, Parcel};
use crate::{Error, Result};

const FORMAT: &str = "sqlvanta-connections";

/// Secrets by the key the vault uses: `<profile id>` plus one of
/// [`ConnectionProfile::secret_suffixes`].
pub type Secrets = BTreeMap<String, Zeroizing<String>>;

#[derive(Debug, Serialize, Deserialize)]
struct ExportFile {
    format: String,
    version: u32,
    connections: Vec<ConnectionProfile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    passwords: Option<Parcel>,
}

/// Connections read from a file.
#[derive(Debug, Default)]
pub struct Incoming {
    pub connections: Vec<ConnectionProfile>,
    /// Encrypted passwords; open them with [`Incoming::unlock`].
    passwords: Option<Parcel>,
}

impl Incoming {
    pub fn has_passwords(&self) -> bool {
        self.passwords.is_some()
    }

    pub fn unlock(&self, passphrase: &str) -> Result<Secrets> {
        let Some(p) = &self.passwords else { return Ok(Secrets::new()) };
        let plain = p.open(passphrase)?;
        let map: BTreeMap<String, String> = serde_json::from_slice(&plain)?;
        Ok(map.into_iter().map(|(k, v)| (k, Zeroizing::new(v))).collect())
    }
}

/// Write `connections`; `passwords` = the secrets and the passphrase that
/// protects them.
pub fn export(path: &Path, connections: &[ConnectionProfile], passwords: Option<(&Secrets, &str)>, cost: Cost) -> Result<()> {
    let passwords = match passwords {
        Some((secrets, phrase)) => {
            let plain: BTreeMap<&str, &str> = secrets.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
            let plain = Zeroizing::new(serde_json::to_vec(&plain)?);
            Some(Parcel::seal(phrase, &plain, cost)?)
        }
        None => None,
    };
    let file = ExportFile { format: FORMAT.into(), version: 1, connections: connections.to_vec(), passwords };
    crate::store::write_atomic(path, &serde_json::to_vec_pretty(&file)?)?;
    crate::store::restrict_permissions(path);
    Ok(())
}

/// Read an export of SQLvanta, or SQLyog's `sqlyog.ini` / exported file.
pub fn read(path: &Path) -> Result<Incoming> {
    let text = decode(&std::fs::read(path)?);
    if text.trim_start().starts_with('{') {
        let f: ExportFile = serde_json::from_str(&text).map_err(|e| Error::invalid(format!("Not a connection export: {e}")))?;
        if f.format != FORMAT || f.version != 1 {
            return Err(Error::invalid("Not a connection export this version can read"));
        }
        return Ok(Incoming { connections: f.connections, passwords: f.passwords });
    }
    let connections = sqlyog(&text);
    if connections.is_empty() {
        return Err(Error::invalid("The file holds no connections (expected a SQLvanta export or a SQLyog .ini file)"));
    }
    Ok(Incoming { connections, passwords: None })
}

/// UTF-16 (with a byte order mark), UTF-8 or Latin-1.
fn decode(bytes: &[u8]) -> String {
    if let [0xff, 0xfe, rest @ ..] = bytes {
        let units: Vec<u16> = rest.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        return String::from_utf16_lossy(&units);
    }
    let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
    String::from_utf8(bytes.to_vec()).unwrap_or_else(|_| bytes.iter().map(|b| *b as char).collect())
}

/// The `[Connection n]` sections of SQLyog's file. Passwords are not read, nor
/// are SSH, SSL and HTTP tunnel settings.
fn sqlyog(text: &str) -> Vec<ConnectionProfile> {
    let mut sections: Vec<BTreeMap<String, String>> = Vec::new();
    let mut inside = false;
    for line in text.lines().map(str::trim) {
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            inside = name.to_ascii_lowercase().starts_with("connection ");
            if inside {
                sections.push(BTreeMap::new());
            }
        } else if let (true, Some((k, v)), Some(s)) = (inside, line.split_once('='), sections.last_mut()) {
            s.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    sections
        .into_iter()
        .filter_map(|s| {
            let get = |k: &str| s.get(k).cloned().unwrap_or_default();
            let on = |k: &str| get(k) == "1";
            let (name, host) = (get("name"), get("host"));
            if name.is_empty() || host.is_empty() {
                return None;
            }
            let number = |k: &str| get(k).parse::<u64>().unwrap_or(0);
            // A Windows COLORREF (0x00BBGGRR); white is the untouched default.
            let color = get("objectbrowserbkcolor").parse::<i64>().ok().filter(|c| (0..0x00ff_ffff).contains(c));
            Some(ConnectionProfile {
                name,
                host,
                port: get("port").parse().unwrap_or(3306),
                username: get("user"),
                database: get("database"),
                compress: on("compressedprotocol"),
                read_only: on("readonly"),
                idle_timeout_secs: if get("defaulttimeout") == "0" { number("waittimeoutvalue") } else { 0 },
                keepalive_secs: number("keep_alive"),
                sql_mode: (get("sqlmode_global") == "0").then(|| get("sqlmode_value")),
                init_sql: get("init_command"),
                color: color.map(|c| [c as u8, (c >> 8) as u8, (c >> 16) as u8]),
                ssl_mode: SslMode::Preferred,
                save_password: false,
                ..Default::default()
            })
        })
        .collect()
}

/// `name`, or `name_(n)` with the first `n` that `taken` does not hold.
pub fn free_name(name: &str, taken: &[&str]) -> String {
    let used = |n: &str| taken.iter().any(|t| t.eq_ignore_ascii_case(n));
    if !used(name) {
        return name.to_string();
    }
    (1..).map(|n| format!("{name}_({n})")).find(|n| !used(n)).expect("endless numbers")
}

/// Give incoming connections new ids and free names, and their secrets the new
/// keys. Returns them ready to store next to `existing`.
pub fn prepare(existing: &[ConnectionProfile], incoming: Vec<ConnectionProfile>, secrets: &Secrets) -> (Vec<ConnectionProfile>, Secrets) {
    let mut taken: Vec<String> = existing.iter().map(|p| p.name.clone()).collect();
    let mut moved = Secrets::new();
    let out = incoming
        .into_iter()
        .map(|mut p| {
            let old = p.id;
            p.id = Uuid::new_v4();
            p.ephemeral = false;
            p.name = free_name(&p.name, &taken.iter().map(String::as_str).collect::<Vec<_>>());
            taken.push(p.name.clone());
            for suffix in p.secret_suffixes() {
                if let Some(s) = secrets.get(&format!("{old}{suffix}")) {
                    moved.insert(format!("{}{suffix}", p.id), s.clone());
                    p.save_password = true;
                }
            }
            p
        })
        .collect();
    (out, moved)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHEAP: Cost = Cost { m_cost_kib: 256, t_cost: 1, p_cost: 1 };

    #[test]
    fn export_and_import_with_passwords() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.json");
        let p = ConnectionProfile { name: "Production".into(), ..Default::default() };
        let secrets: Secrets = [(p.id.to_string(), Zeroizing::new("hunter2-secret".to_string()))].into();

        export(&path, std::slice::from_ref(&p), None, CHEAP).unwrap();
        assert!(!read(&path).unwrap().has_passwords());

        export(&path, std::slice::from_ref(&p), Some((&secrets, "a long phrase")), CHEAP).unwrap();
        assert!(!std::fs::read_to_string(&path).unwrap().contains("hunter2"));
        let got = read(&path).unwrap();
        assert!(got.unlock("wrong phrase").is_err());
        let open = got.unlock("a long phrase").unwrap();
        let (list, moved) = prepare(std::slice::from_ref(&p), got.connections, &open);
        assert_eq!(list[0].name, "Production_(1)");
        assert_ne!(list[0].id, p.id);
        assert_eq!(moved[&list[0].id.to_string()].as_str(), "hunter2-secret");
    }

    #[test]
    fn names_get_the_next_free_number() {
        assert_eq!(free_name("a", &[]), "a");
        assert_eq!(free_name("a", &["A", "a_(1)"]), "a_(2)");
    }

    #[test]
    fn sqlyog_file() {
        let ini = "[SQLyog]\nHost=ignored\n[Connection 1]\nName=Shop\nHost=db.local\nUser=app\nPassword=xyz\nPort=3307\n\
                   Database=shop;logs\ncompressedprotocol=1\nreadonly=1\ndefaulttimeout=0\nwaittimeoutvalue=600\nkeep_alive=30\n\
                   sqlmode_global=0\nsqlmode_value=ANSI\nObjectbrowserBkcolor=255\n[Connection 2]\nName=\n";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sqlyog.ini");
        let utf16: Vec<u8> = [0xff, 0xfe].into_iter().chain(ini.encode_utf16().flat_map(u16::to_le_bytes)).collect();
        std::fs::write(&path, utf16).unwrap();
        let list = read(&path).unwrap().connections;
        assert_eq!(list.len(), 1);
        let p = &list[0];
        assert_eq!((p.name.as_str(), p.host.as_str(), p.port, p.username.as_str()), ("Shop", "db.local", 3307, "app"));
        assert_eq!(p.databases(), ["shop", "logs"]);
        assert!(p.compress && p.read_only && !p.save_password);
        assert_eq!((p.idle_timeout_secs, p.keepalive_secs), (600, 30));
        assert_eq!(p.sql_mode.as_deref(), Some("ANSI"));
        assert_eq!(p.color, Some([255, 0, 0]));
    }
}

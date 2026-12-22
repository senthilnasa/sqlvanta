//! Reading hosts from an OpenSSH client configuration (`~/.ssh/config`), to
//! fill the SSH page: `Host`, `HostName`, `User`, `Port`, `IdentityFile`,
//! `ProxyJump` and `Include`. `Match` blocks are not evaluated.

use std::path::{Path, PathBuf};

use crate::profile::{JumpHost, SshConfig};
use crate::{Error, Result};

#[derive(Debug, Default)]
struct Block {
    patterns: Vec<String>,
    options: Vec<(String, String)>,
}

/// A parsed configuration.
#[derive(Debug, Default)]
pub struct Config {
    blocks: Vec<Block>,
    home: PathBuf,
}

/// The usual place of the file.
pub fn default_path() -> Option<PathBuf> {
    directories::UserDirs::new().map(|d| d.home_dir().join(".ssh").join("config"))
}

/// `*` and `?` as OpenSSH matches them.
fn matches(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut i, mut j, mut star) = (0, 0, None);
    while j < t.len() {
        if i < p.len() && (p[i] == '?' || p[i] == t[j]) {
            (i, j) = (i + 1, j + 1);
        } else if i < p.len() && p[i] == '*' {
            star = Some((i, j));
            i += 1;
        } else if let Some((si, sj)) = star {
            (i, j) = (si + 1, sj + 1);
            star = Some((si, sj + 1));
        } else {
            return false;
        }
    }
    p[i..].iter().all(|c| *c == '*')
}

/// Words of a value; double quotes keep spaces.
fn words(value: &str) -> Vec<String> {
    let mut out = Vec::new();
    let (mut word, mut quoted, mut any) = (String::new(), false, false);
    for c in value.chars() {
        match c {
            '"' => (quoted, any) = (!quoted, true),
            '#' if !quoted && !any && word.is_empty() => break,
            c if c.is_whitespace() && !quoted => {
                if any || !word.is_empty() {
                    out.push(std::mem::take(&mut word));
                }
                any = false;
            }
            c => word.push(c),
        }
    }
    if any || !word.is_empty() {
        out.push(word);
    }
    out
}

impl Config {
    /// Read `path`; `~` in it and in its values means `home`.
    pub fn load(path: &Path, home: &Path) -> Result<Config> {
        let mut config = Config { blocks: vec![Block { patterns: vec!["*".into()], options: Vec::new() }], home: home.into() };
        config.read(path, 0)?;
        Ok(config)
    }

    fn expand_home(&self, path: &str) -> PathBuf {
        match path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
            Some(rest) => self.home.join(rest),
            None => PathBuf::from(path),
        }
    }

    fn read(&mut self, path: &Path, depth: usize) -> Result<()> {
        let text = std::fs::read_to_string(path).map_err(|e| Error::invalid(format!("Cannot read {}: {e}", path.display())))?;
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some(split) = line.find(|c: char| c.is_whitespace() || c == '=') else { continue };
            let key = line[..split].to_ascii_lowercase();
            let rest = line[split..].trim_start();
            let values = words(rest.strip_prefix('=').unwrap_or(rest).trim_start());
            let Some(first) = values.first().cloned() else { continue };
            match key.as_str() {
                "host" => self.blocks.push(Block { patterns: values, options: Vec::new() }),
                // Not evaluated: its options apply to nothing.
                "match" => self.blocks.push(Block::default()),
                "include" if depth < 4 => {
                    for v in &values {
                        for file in self.included(v) {
                            self.read(&file, depth + 1)?;
                        }
                    }
                }
                _ => {
                    if let Some(b) = self.blocks.last_mut() {
                        b.options.push((key, first));
                    }
                }
            }
        }
        Ok(())
    }

    /// Relative includes are under `~/.ssh`; the file name may hold wildcards.
    fn included(&self, value: &str) -> Vec<PathBuf> {
        let mut path = self.expand_home(value);
        if path.is_relative() {
            path = self.home.join(".ssh").join(path);
        }
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if !name.contains(['*', '?']) {
            return if path.is_file() { vec![path] } else { Vec::new() };
        }
        let dir = path.parent().unwrap_or(Path::new("."));
        let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| matches(&name, &e.file_name().to_string_lossy()))
            .map(|e| e.path())
            .filter(|p| p.is_file())
            .collect();
        found.sort();
        found
    }

    /// The host names that can be picked: those without wildcards.
    pub fn hosts(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for p in self.blocks.iter().flat_map(|b| &b.patterns) {
            if !p.contains(['*', '?', '!']) && !out.contains(p) {
                out.push(p.clone());
            }
        }
        out
    }

    /// The first value of `key` for `alias`, as OpenSSH takes it.
    fn get(&self, alias: &str, key: &str) -> Option<&str> {
        let applies = |b: &&Block| {
            let hit = b.patterns.iter().any(|p| !p.starts_with('!') && matches(p, alias));
            hit && !b.patterns.iter().any(|p| p.strip_prefix('!').is_some_and(|p| matches(p, alias)))
        };
        self.blocks.iter().filter(applies).flat_map(|b| &b.options).find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    /// One server: `alias` may carry its own user and port.
    fn hop(&self, spec: &str, local_user: &str) -> Result<(JumpHost, Option<String>)> {
        let spec = spec.strip_prefix("ssh://").unwrap_or(spec);
        let (user, rest) = match spec.rsplit_once('@') {
            Some((u, r)) => (Some(u), r),
            None => (None, spec),
        };
        let (alias, port) = match rest.strip_prefix('[').and_then(|r| r.split_once(']')) {
            Some((h, p)) => (h, p.strip_prefix(':')),
            None => match rest.split_once(':') {
                Some((h, p)) if !p.contains(':') => (h, Some(p)),
                _ => (rest, None),
            },
        };
        let port = match port.or_else(|| self.get(alias, "port")) {
            Some(p) => p.parse().map_err(|_| Error::invalid(format!("Invalid SSH port '{p}' for {alias}")))?,
            None => 22,
        };
        let host = self.get(alias, "hostname").map_or_else(|| alias.to_string(), |h| h.replace("%h", alias));
        let username = user.or_else(|| self.get(alias, "user")).unwrap_or(local_user).to_string();
        let key_path = self
            .get(alias, "identityfile")
            .filter(|f| !f.eq_ignore_ascii_case("none"))
            .map(|f| {
                let f = f.replace("%d", &self.home.to_string_lossy()).replace("%h", &host).replace("%r", &username);
                self.expand_home(&f).to_string_lossy().into_owned()
            })
            .unwrap_or_default();
        let jump = self.get(alias, "proxyjump").filter(|j| !j.eq_ignore_ascii_case("none")).map(str::to_string);
        Ok((JumpHost { host, port, username, key_path, ..Default::default() }, jump))
    }

    fn chain(&self, spec: &str, local_user: &str, seen: &mut Vec<String>) -> Result<Vec<JumpHost>> {
        if seen.iter().any(|s| s == spec) || seen.len() > 8 {
            return Err(Error::invalid(format!("ProxyJump of {spec} leads back to itself")));
        }
        seen.push(spec.to_string());
        let (hop, jump) = self.hop(spec, local_user)?;
        let mut out = Vec::new();
        if let Some(jump) = jump {
            // Only the first of a list can need a jump of its own.
            for (i, j) in jump.split(',').map(str::trim).enumerate() {
                if i == 0 {
                    out.extend(self.chain(j, local_user, seen)?);
                } else {
                    out.push(self.hop(j, local_user)?.0);
                }
            }
        }
        out.push(hop);
        Ok(out)
    }

    /// The SSH page for `alias`: the server, and the jump hosts before it.
    /// A key left out by the file means the agent or a password.
    pub fn resolve(&self, alias: &str, local_user: &str) -> Result<SshConfig> {
        let mut chain = self.chain(alias, local_user, &mut Vec::new())?;
        let last = chain.pop().ok_or_else(|| Error::invalid("No host"))?;
        Ok(SshConfig {
            enabled: true,
            host: last.host,
            port: last.port,
            username: last.username,
            key_path: last.key_path,
            use_agent: false,
            jumps: chain,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_jumps_and_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        std::fs::create_dir_all(home.join(".ssh/more")).unwrap();
        std::fs::write(home.join(".ssh/more/a.conf"), "Host extra\n  HostName 10.0.0.9\n").unwrap();
        let text = "# test\nInclude more/*.conf\nHost bastion\n  HostName bastion.example.com\n  Port 2222\n  User jump\n\
                    IdentityFile ~/.ssh/id_jump\n\nHost db\n  HostName=10.1.0.5\n  ProxyJump inner\n\n\
                    Host inner\n  HostName %h.lan\n  ProxyJump bastion\n\nHost *.lan !old.lan\n  User lan\n\n\
                    Host loop\n  ProxyJump loop\n\nHost *\n  User fallback\n  Port 22\n";
        let path = home.join(".ssh/config");
        std::fs::write(&path, text).unwrap();
        let c = Config::load(&path, home).unwrap();
        assert_eq!(c.hosts(), ["extra", "bastion", "db", "inner", "loop"]);
        let ssh = c.resolve("db", "me").unwrap();
        assert_eq!((ssh.host.as_str(), ssh.port, ssh.username.as_str()), ("10.1.0.5", 22, "fallback"));
        let hops: Vec<(&str, u16, &str)> = ssh.jumps.iter().map(|j| (j.host.as_str(), j.port, j.username.as_str())).collect();
        assert_eq!(hops, [("bastion.example.com", 2222, "jump"), ("inner.lan", 22, "fallback")]);
        assert!(ssh.jumps[0].key_path.ends_with("id_jump"));
        assert_eq!(c.resolve("extra", "me").unwrap().host, "10.0.0.9");
        assert_eq!(c.resolve("u@other:2200", "me").unwrap().port, 2200);
        assert!(c.resolve("loop", "me").is_err());
    }

    #[test]
    fn patterns() {
        assert!(matches("*.example.com", "a.example.com"));
        assert!(matches("h?st*", "hostname"));
        assert!(!matches("*.lan", "lan"));
    }
}

//! Turning a URL or a saved (or team) connection name into a profile with its
//! secrets, and connecting.

use std::collections::BTreeMap;
use std::io::{self, IsTerminal};
use std::path::Path;

use anyhow::{anyhow, Result};
use sqlvanta_core::auth::AuthKind;
use sqlvanta_core::cloud::azure;
use sqlvanta_core::config;
use sqlvanta_core::engine::Session;
use sqlvanta_core::profile::{profiles_from_env, ConnectionProfile, Secret};
use sqlvanta_core::shared::{self, Attachments};
use sqlvanta_core::store::ProfileStore;
use sqlvanta_core::tunnel::{set_host_key_asker, UnknownHostKey};
use sqlvanta_core::vault::{self, TeamKey, Vault};

/// What to do about an SSH server that is not in `known_hosts.json`: trust it
/// (`accept_new`) or ask on the terminal. Otherwise it is refused.
pub fn new_host_keys(accept_new: bool, may_ask: bool) {
    let describe = |k: &UnknownHostKey| format!("{}:{} ({} key {})", k.host, k.port, k.key_type, k.fingerprint);
    if accept_new {
        set_host_key_asker(move |key| {
            eprintln!("Trusting the new SSH server {}", describe(key));
            true
        });
    } else if may_ask && io::stdin().is_terminal() && io::stderr().is_terminal() {
        set_host_key_asker(move |key| {
            eprint!("The SSH server {} is not known yet. Trust it and connect? [y/N] ", describe(key));
            let mut answer = String::new();
            io::stdin().read_line(&mut answer).is_ok() && matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
        });
    }
}

/// A connection ready to be opened.
pub struct Target {
    pub profile: ConnectionProfile,
    pub password: Option<String>,
    /// The SSH server's password or key passphrase, or the HTTP tunnel's key.
    pub ssh: Option<String>,
}

impl Target {
    /// Ask for what only the person can do before connecting.
    pub async fn sign_in(&self) -> Result<()> {
        let p = &self.profile;
        if p.auth_kind() == AuthKind::EntraDevice && !azure::signed_in(p) {
            let code = azure::start_device_code(p).await?;
            eprintln!("Sign in: open {} and enter the code {}", code.verification_url, code.user_code);
            azure::finish_device_code(code).await?;
        }
        Ok(())
    }

    pub async fn connect(self) -> Result<Session> {
        self.sign_in().await?;
        Ok(Session::connect_with_ssh(self.profile, self.password.as_deref(), self.ssh.as_deref()).await?)
    }
}

fn open_vault(dir: &Path) -> Result<Option<Vault>> {
    if !vault::exists(dir) {
        return Ok(None);
    }
    let master = match std::env::var("SQLVANTA_MASTER_PASSWORD") {
        Ok(m) => m,
        Err(_) => rpassword::prompt_password("Master password: ")?,
    };
    Ok(Some(Vault::unlock(dir, &master)?))
}

/// Whether anything this connection needs could be in the vault.
fn wants_vault(p: &ConnectionProfile, have_password: bool) -> bool {
    let database = !have_password && p.needs_password() && p.save_password;
    let ssh = p.ssh.enabled && (!p.ssh.use_agent || p.ssh.jumps.iter().any(|j| !j.use_agent));
    let http = p.http_tunnel.enabled && std::env::var_os(sqlvanta_core::http_tunnel::KEY_ENV).is_none();
    database || ((ssh || http) && p.save_password)
}

/// Turn a URL or saved-connection name into a profile and its secrets.
pub fn resolve(target: &str) -> Result<Target> {
    let env_pw = std::env::var("SQLVANTA_PASSWORD").ok();
    if target.contains("://") {
        let (p, pw) = ConnectionProfile::from_url("cli", target)?;
        return Ok(finish(p, pw.or(env_pw), None));
    }
    for (p, pw) in profiles_from_env() {
        if p.name.eq_ignore_ascii_case(target) {
            return Ok(finish(p, pw.or(env_pw), None));
        }
    }
    let dir = config::data_dir()?;
    let store = ProfileStore::load(&dir)?;
    let saved = store.profiles.iter().find(|p| p.name.eq_ignore_ascii_case(target)).cloned();
    let attachments = Attachments::load(&dir)?;
    let team = match saved {
        Some(_) => None,
        None => attachments.find(target)?,
    };
    let mut profile = saved
        .or_else(|| team.as_ref().map(|t| t.2.clone()))
        .ok_or_else(|| anyhow!("no saved connection named {target:?} (and it is not a URL); see `sqlvanta-cli list`"))?;

    let shared_login = team.as_ref().is_some_and(|t| !t.1.secrets.is_empty());
    let mut password = env_pw;
    let mut ssh = None;
    if shared_login || wants_vault(&profile, password.is_some()) {
        let v = open_vault(&dir)?;
        let get = |key: String| v.as_ref().and_then(|v| v.get(&key).ok().flatten());
        // What the team file shares, under the person's own entries.
        let mut theirs = BTreeMap::new();
        if let Some((a, entry, _)) = team.as_ref().filter(|_| shared_login) {
            let file = shared::read(&a.path)?;
            let phrase = get(a.passphrase_key())
                .map(|p| p.to_string())
                .map_or_else(|| rpassword::prompt_password(format!("Team passphrase of {}: ", a.name)), Ok)?;
            if let Some(seal) = &file.team {
                theirs = shared::open_secrets(&TeamKey::unlock(&phrase, seal)?, entry)?;
            }
        }
        let id = profile.id;
        let secret = |suffix: &str| get(format!("{id}{suffix}")).or_else(|| theirs.get(suffix).cloned());
        password = password.or_else(|| secret("").map(|s| s.to_string()));
        // The environment's key goes before a saved one.
        if !profile.http_tunnel.enabled || std::env::var_os(sqlvanta_core::http_tunnel::KEY_ENV).is_none() {
            ssh = secret(profile.tunnel_suffix()).map(|s| s.to_string());
        }
        for j in &mut profile.ssh.jumps {
            if let Some(s) = secret(&format!(":ssh:{}", j.id)) {
                j.secret = Secret::new(s.as_str());
            }
        }
    }
    Ok(finish(profile, password, ssh))
}

fn finish(p: ConnectionProfile, pw: Option<String>, ssh: Option<String>) -> Target {
    let mut password = pw;
    if password.is_none() && p.needs_password() && io::stdin().is_terminal() {
        password = rpassword::prompt_password(format!("Password for {}: ", p.display_target())).ok();
    }
    Target { profile: p, password, ssh }
}

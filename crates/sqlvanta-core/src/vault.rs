//! Encrypted credential vault.
//!
//! Connection passwords are encrypted with XChaCha20-Poly1305 using a key
//! derived from the user's master password with Argon2id. The master
//! password itself is never stored; a small encrypted "verifier" record lets
//! the application tell a wrong password from a corrupted file.
//!
//! File format (`vault.json`):
//! ```json
//! { "version": 1,
//!   "kdf": { "salt": "<b64>", "m_cost": 65536, "t_cost": 3, "p_cost": 1 },
//!   "verifier": { "nonce": "<b64>", "data": "<b64>" },
//!   "entries": { "<profile-id>": { "nonce": "<b64>", "data": "<b64>" } } }
//! ```
//! Every entry is authenticated with its key name as associated data, so
//! entries cannot be swapped between profiles.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use argon2::{Algorithm, Argon2, Params, Version};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

use crate::{Error, Result};

const VERIFIER_PLAINTEXT: &[u8] = b"sqlvanta-vault-v1";
const VERIFIER_AAD: &[u8] = b"__verifier__";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct KdfParams {
    salt: String,
    m_cost: u32,
    t_cost: u32,
    p_cost: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Sealed {
    nonce: String,
    data: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct VaultFile {
    version: u32,
    kdf: KdfParams,
    verifier: Sealed,
    #[serde(default)]
    entries: BTreeMap<String, Sealed>,
}

/// How long to wait for another window to finish writing.
const LOCK_WAIT: Duration = Duration::from_secs(5);
/// A lock this old was left behind by a program that stopped.
const STALE_LOCK: Duration = Duration::from_secs(30);

/// Held while the vault file is read and rewritten, by every window and
/// process that uses it.
struct Lock(PathBuf);

impl Lock {
    fn take(vault: &Path) -> Result<Self> {
        let lock = vault.with_extension("json.lock");
        let started = Instant::now();
        loop {
            match std::fs::OpenOptions::new().write(true).create_new(true).open(&lock) {
                Ok(_) => return Ok(Self(lock)),
                // Windows reports a lock being deleted as "denied".
                Err(e) if started.elapsed() < LOCK_WAIT => {
                    let age = std::fs::metadata(&lock).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
                    match age {
                        Some(a) if a > STALE_LOCK => {
                            let _ = std::fs::remove_file(&lock);
                        }
                        None if !matches!(e.kind(), std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::PermissionDenied) => {
                            return Err(e.into())
                        }
                        _ => std::thread::sleep(Duration::from_millis(25)),
                    }
                }
                Err(e) => return Err(Error::Vault(format!("the vault is locked by another program ({}): {e}", lock.display()))),
            }
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn read_file(path: &Path) -> Result<VaultFile> {
    let text = std::fs::read_to_string(path)?;
    let file: VaultFile = serde_json::from_str(&text).map_err(|e| Error::Vault(format!("vault file is corrupted: {e}")))?;
    if file.version != 1 {
        return Err(Error::Vault(format!("unsupported vault version {}", file.version)));
    }
    Ok(file)
}

/// An unlocked vault. Dropping it wipes the key from memory.
pub struct Vault {
    path: PathBuf,
    key: Zeroizing<[u8; 32]>,
    file: VaultFile,
}

impl std::fmt::Debug for Vault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Vault").field("path", &self.path).field("entries", &self.file.entries.len()).finish_non_exhaustive()
    }
}

/// Argon2id cost parameters. Tests use cheaper ones.
#[derive(Debug, Clone, Copy)]
pub struct Cost {
    pub m_cost_kib: u32,
    pub t_cost: u32,
    pub p_cost: u32,
}

impl Default for Cost {
    fn default() -> Self {
        // OWASP recommended Argon2id baseline (64 MiB, 3 iterations).
        Cost { m_cost_kib: 64 * 1024, t_cost: 3, p_cost: 1 }
    }
}

/// Data encrypted with a passphrase of its own, for files that leave this
/// computer (exported connections).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Parcel {
    kdf: KdfParams,
    sealed: Sealed,
}

const PARCEL_AAD: &[u8] = b"__parcel__";

impl Parcel {
    pub fn seal(passphrase: &str, data: &[u8], cost: Cost) -> Result<Self> {
        if passphrase.chars().count() < 8 {
            return Err(Error::invalid("The passphrase must be at least 8 characters long"));
        }
        let mut salt = [0u8; 16];
        rand::rngs::OsRng.fill_bytes(&mut salt);
        let kdf = KdfParams { salt: B64.encode(salt), m_cost: cost.m_cost_kib, t_cost: cost.t_cost, p_cost: cost.p_cost };
        let key = derive_key(passphrase, &kdf)?;
        let sealed = seal(&key, PARCEL_AAD, data)?;
        Ok(Self { kdf, sealed })
    }

    pub fn open(&self, passphrase: &str) -> Result<Zeroizing<Vec<u8>>> {
        // The cost comes from the file: refuse one that would exhaust memory.
        if self.kdf.m_cost > 1024 * 1024 || self.kdf.t_cost > 16 || self.kdf.p_cost > 16 {
            return Err(Error::Vault("the file asks for unreasonable key derivation settings".into()));
        }
        let key = derive_key(passphrase, &self.kdf)?;
        open(&key, PARCEL_AAD, &self.sealed).map_err(|_| Error::Vault("wrong passphrase, or the file is damaged".into()))
    }
}

const TEAM_VERIFIER: &[u8] = b"sqlvanta-team-v1";

/// The part of a shared file that tells whether a team passphrase is right,
/// and how its key is derived.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamSeal {
    kdf: KdfParams,
    verifier: Sealed,
}

/// One secret of a shared file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TeamSecret {
    nonce: String,
    data: String,
}

/// The key of a team passphrase.
#[derive(Clone)]
pub struct TeamKey(Zeroizing<[u8; 32]>);

impl std::fmt::Debug for TeamKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TeamKey(***)")
    }
}

impl TeamKey {
    /// A new passphrase for a shared file.
    pub fn create(passphrase: &str, cost: Cost) -> Result<(Self, TeamSeal)> {
        if passphrase.chars().count() < 12 {
            return Err(Error::invalid("The team passphrase must be at least 12 characters long"));
        }
        let mut salt = [0u8; 16];
        rand::rngs::OsRng.fill_bytes(&mut salt);
        let kdf = KdfParams { salt: B64.encode(salt), m_cost: cost.m_cost_kib, t_cost: cost.t_cost, p_cost: cost.p_cost };
        let key = derive_key(passphrase, &kdf)?;
        let verifier = seal(&key, VERIFIER_AAD, TEAM_VERIFIER)?;
        Ok((Self(key), TeamSeal { kdf, verifier }))
    }

    pub fn unlock(passphrase: &str, team: &TeamSeal) -> Result<Self> {
        // The cost comes from the file: refuse one that would exhaust memory.
        if team.kdf.m_cost > 1024 * 1024 || team.kdf.t_cost > 16 || team.kdf.p_cost > 16 {
            return Err(Error::Vault("the file asks for unreasonable key derivation settings".into()));
        }
        let key = derive_key(passphrase, &team.kdf)?;
        match open(&key, VERIFIER_AAD, &team.verifier) {
            Ok(v) if v.as_slice() == TEAM_VERIFIER => Ok(Self(key)),
            _ => Err(Error::Vault("wrong team passphrase".into())),
        }
    }

    /// Whether this key belongs to `team` (the passphrase may have changed).
    pub fn fits(&self, team: &TeamSeal) -> bool {
        open(&self.0, VERIFIER_AAD, &team.verifier).is_ok_and(|v| v.as_slice() == TEAM_VERIFIER)
    }

    /// `name` is bound to the secret, so entries cannot be swapped.
    pub fn seal(&self, name: &str, secret: &str) -> Result<TeamSecret> {
        let s = seal(&self.0, name.as_bytes(), secret.as_bytes())?;
        Ok(TeamSecret { nonce: s.nonce, data: s.data })
    }

    pub fn open(&self, name: &str, secret: &TeamSecret) -> Result<Zeroizing<String>> {
        let sealed = Sealed { nonce: secret.nonce.clone(), data: secret.data.clone() };
        let bytes = open(&self.0, name.as_bytes(), &sealed).map_err(|_| Error::Vault("a shared password is damaged".into()))?;
        String::from_utf8(bytes.to_vec()).map(Zeroizing::new).map_err(|_| Error::Vault("a shared password is damaged".into()))
    }
}

pub fn vault_path(dir: &Path) -> PathBuf {
    dir.join("vault.json")
}

/// Whether a vault has been created in `dir`.
pub fn exists(dir: &Path) -> bool {
    vault_path(dir).exists()
}

fn derive_key(password: &str, kdf: &KdfParams) -> Result<Zeroizing<[u8; 32]>> {
    let salt = B64.decode(&kdf.salt).map_err(|e| Error::Vault(format!("bad salt: {e}")))?;
    let params = Params::new(kdf.m_cost, kdf.t_cost, kdf.p_cost, Some(32)).map_err(|e| Error::Vault(e.to_string()))?;
    let argon = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut key = Zeroizing::new([0u8; 32]);
    argon.hash_password_into(password.as_bytes(), &salt, key.as_mut()).map_err(|e| Error::Vault(e.to_string()))?;
    Ok(key)
}

fn seal(key: &[u8; 32], aad: &[u8], plaintext: &[u8]) -> Result<Sealed> {
    let cipher = XChaCha20Poly1305::new(key.into());
    let mut nonce = [0u8; 24];
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    let data = cipher
        .encrypt(XNonce::from_slice(&nonce), Payload { msg: plaintext, aad })
        .map_err(|_| Error::Vault("encryption failed".into()))?;
    Ok(Sealed { nonce: B64.encode(nonce), data: B64.encode(data) })
}

fn open(key: &[u8; 32], aad: &[u8], sealed: &Sealed) -> Result<Zeroizing<Vec<u8>>> {
    let cipher = XChaCha20Poly1305::new(key.into());
    let nonce = B64.decode(&sealed.nonce).map_err(|e| Error::Vault(format!("bad nonce: {e}")))?;
    if nonce.len() != 24 {
        return Err(Error::Vault("bad nonce length".into()));
    }
    let data = B64.decode(&sealed.data).map_err(|e| Error::Vault(format!("bad ciphertext: {e}")))?;
    cipher.decrypt(XNonce::from_slice(&nonce), Payload { msg: &data, aad }).map(Zeroizing::new).map_err(|_| Error::WrongMasterPassword)
}

impl Vault {
    /// Create a new, empty vault protected by `master`. Fails if one exists.
    pub fn create(dir: &Path, master: &str, cost: Cost) -> Result<Self> {
        if master.chars().count() < 8 {
            return Err(Error::invalid("The master password must be at least 8 characters long"));
        }
        let path = vault_path(dir);
        if path.exists() {
            return Err(Error::Vault("a vault already exists".into()));
        }
        crate::store::private_dir(dir)?;
        let _lock = Lock::take(&path)?;
        if path.exists() {
            return Err(Error::Vault("a vault already exists".into()));
        }
        let mut salt = [0u8; 16];
        rand::rngs::OsRng.fill_bytes(&mut salt);
        let kdf = KdfParams { salt: B64.encode(salt), m_cost: cost.m_cost_kib, t_cost: cost.t_cost, p_cost: cost.p_cost };
        let key = derive_key(master, &kdf)?;
        let verifier = seal(&key, VERIFIER_AAD, VERIFIER_PLAINTEXT)?;
        let vault = Vault { path, key, file: VaultFile { version: 1, kdf, verifier, entries: BTreeMap::new() } };
        vault.persist()?;
        Ok(vault)
    }

    /// Unlock an existing vault. Returns [`Error::WrongMasterPassword`] if the
    /// password does not match.
    pub fn unlock(dir: &Path, master: &str) -> Result<Self> {
        let path = vault_path(dir);
        let file = read_file(&path)?;
        let key = derive_key(master, &file.kdf)?;
        let plain = open(&key, VERIFIER_AAD, &file.verifier)?;
        if plain.as_slice() != VERIFIER_PLAINTEXT {
            return Err(Error::WrongMasterPassword);
        }
        Ok(Vault { path, key, file })
    }

    /// Permanently delete the vault (used when the master password is lost).
    /// All saved passwords are lost; profiles are kept.
    pub fn destroy(dir: &Path) -> Result<()> {
        let p = vault_path(dir);
        if p.exists() {
            std::fs::remove_file(p)?;
        }
        Ok(())
    }

    fn persist(&self) -> Result<()> {
        let json = serde_json::to_vec_pretty(&self.file)?;
        crate::store::write_atomic(&self.path, &json)?;
        crate::store::restrict_permissions(&self.path);
        Ok(())
    }

    /// The file as it is now, which another window may have changed. Refused
    /// when the master password is no longer the one this vault was opened with.
    fn current(&self) -> Result<VaultFile> {
        let file = read_file(&self.path)?;
        if file.kdf.salt != self.file.kdf.salt {
            return Err(Error::Vault(
                "the master password was changed in another window. Lock the vault here and unlock it with the new password".into(),
            ));
        }
        Ok(file)
    }

    /// Apply one change on top of what is on disk and write it.
    fn update(&mut self, change: impl FnOnce(&mut BTreeMap<String, Sealed>)) -> Result<()> {
        let _lock = Lock::take(&self.path)?;
        let mut file = self.current()?;
        change(&mut file.entries);
        let old = std::mem::replace(&mut self.file, file);
        self.persist().inspect_err(|_| self.file = old)
    }

    pub fn set(&mut self, name: &str, secret: &str) -> Result<()> {
        let sealed = seal(&self.key, name.as_bytes(), secret.as_bytes())?;
        self.update(|entries| {
            entries.insert(name.to_string(), sealed);
        })
    }

    pub fn get(&self, name: &str) -> Result<Option<Zeroizing<String>>> {
        self.read(&self.file, name)
    }

    /// [`Self::get`], as another window may have changed it in the meantime.
    pub fn get_latest(&self, name: &str) -> Result<Option<Zeroizing<String>>> {
        self.read(&self.current()?, name)
    }

    fn read(&self, file: &VaultFile, name: &str) -> Result<Option<Zeroizing<String>>> {
        match file.entries.get(name) {
            None => Ok(None),
            Some(s) => {
                let bytes = open(&self.key, name.as_bytes(), s).map_err(|_| Error::Vault(format!("entry '{name}' is corrupted")))?;
                let text = String::from_utf8(bytes.to_vec()).map_err(|_| Error::Vault("entry is not valid UTF-8".into()))?;
                Ok(Some(Zeroizing::new(text)))
            }
        }
    }

    pub fn remove(&mut self, name: &str) -> Result<()> {
        // Nothing to write when neither this window nor the file has it.
        if !self.file.entries.contains_key(name) && !self.current()?.entries.contains_key(name) {
            return Ok(());
        }
        self.update(|entries| {
            entries.remove(name);
        })
    }

    pub fn contains(&self, name: &str) -> bool {
        self.file.entries.contains_key(name)
    }

    /// Re-encrypt every entry under a new master password.
    pub fn change_master(&mut self, new_master: &str, cost: Cost) -> Result<()> {
        if new_master.chars().count() < 8 {
            return Err(Error::invalid("The master password must be at least 8 characters long"));
        }
        let _lock = Lock::take(&self.path)?;
        // Entries saved by another window are re-encrypted too.
        self.file = self.current()?;
        let mut plain: Vec<(String, Zeroizing<String>)> = Vec::new();
        for name in self.file.entries.keys() {
            if let Some(v) = self.get(name)? {
                plain.push((name.clone(), v));
            }
        }
        let mut salt = [0u8; 16];
        rand::rngs::OsRng.fill_bytes(&mut salt);
        let kdf = KdfParams { salt: B64.encode(salt), m_cost: cost.m_cost_kib, t_cost: cost.t_cost, p_cost: cost.p_cost };
        let key = derive_key(new_master, &kdf)?;
        let verifier = seal(&key, VERIFIER_AAD, VERIFIER_PLAINTEXT)?;
        let mut entries = BTreeMap::new();
        for (name, v) in &plain {
            entries.insert(name.clone(), seal(&key, name.as_bytes(), v.as_bytes())?);
        }
        let file = VaultFile { version: self.file.version, kdf, verifier, entries };
        let old = (std::mem::replace(&mut self.key, key), std::mem::replace(&mut self.file, file));
        // The old password stays when the file cannot be written.
        self.persist().inspect_err(|_| (self.key, self.file) = old)
    }
}

impl Drop for Vault {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHEAP: Cost = Cost { m_cost_kib: 256, t_cost: 1, p_cost: 1 };

    #[test]
    fn create_unlock_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let mut v = Vault::create(dir.path(), "correct horse", CHEAP).unwrap();
        v.set("p1", "s3cret!").unwrap();
        drop(v);
        let text = std::fs::read_to_string(vault_path(dir.path())).unwrap();
        assert!(!text.contains("s3cret"), "plaintext must not be on disk");
        let v = Vault::unlock(dir.path(), "correct horse").unwrap();
        assert_eq!(v.get("p1").unwrap().unwrap().as_str(), "s3cret!");
        assert!(v.get("missing").unwrap().is_none());
    }

    #[test]
    fn wrong_password() {
        let dir = tempfile::tempdir().unwrap();
        Vault::create(dir.path(), "correct horse", CHEAP).unwrap();
        assert!(matches!(Vault::unlock(dir.path(), "wrong password"), Err(Error::WrongMasterPassword)));
    }

    #[test]
    fn short_password_rejected() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Vault::create(dir.path(), "short", CHEAP).is_err());
    }

    #[test]
    fn entries_bound_to_names() {
        let dir = tempfile::tempdir().unwrap();
        let mut v = Vault::create(dir.path(), "correct horse", CHEAP).unwrap();
        v.set("a", "one").unwrap();
        v.set("b", "two").unwrap();
        // Swap the sealed blobs on disk; decryption must fail.
        let a = v.file.entries.get("a").unwrap().clone();
        let b = v.file.entries.get("b").unwrap().clone();
        v.file.entries.insert("a".into(), b);
        v.file.entries.insert("b".into(), a);
        assert!(v.get("a").is_err());
    }

    #[test]
    fn two_windows_do_not_undo_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = Vault::create(dir.path(), "first password", CHEAP).unwrap();
        let mut b = Vault::unlock(dir.path(), "first password").unwrap();
        a.set("a", "one").unwrap();
        b.set("b", "two").unwrap();
        let both = Vault::unlock(dir.path(), "first password").unwrap();
        assert!(both.contains("a") && both.contains("b"));

        a.change_master("second password", CHEAP).unwrap();
        for result in [b.set("c", "three"), b.remove("a"), b.change_master("third password", CHEAP)] {
            assert!(result.unwrap_err().to_string().contains("changed in another window"));
        }
        let v = Vault::unlock(dir.path(), "second password").unwrap();
        assert_eq!(v.get("a").unwrap().unwrap().as_str(), "one");
        assert_eq!(v.get("b").unwrap().unwrap().as_str(), "two");
        assert!(!v.contains("c"));
        assert!(!vault_path(dir.path()).with_extension("json.lock").exists());
    }

    #[test]
    fn change_master_password() {
        let dir = tempfile::tempdir().unwrap();
        let mut v = Vault::create(dir.path(), "first password", CHEAP).unwrap();
        v.set("x", "value").unwrap();
        v.change_master("second password", CHEAP).unwrap();
        drop(v);
        assert!(Vault::unlock(dir.path(), "first password").is_err());
        let v = Vault::unlock(dir.path(), "second password").unwrap();
        assert_eq!(v.get("x").unwrap().unwrap().as_str(), "value");
    }

    #[test]
    fn parcel_needs_its_passphrase() {
        let p = Parcel::seal("open sesame", b"secret", CHEAP).unwrap();
        assert!(!serde_json::to_string(&p).unwrap().contains("secret"));
        assert_eq!(p.open("open sesame").unwrap().as_slice(), b"secret");
        assert!(p.open("open sesamE").is_err());
        assert!(Parcel::seal("short", b"x", CHEAP).is_err());
    }

    #[test]
    fn remove_and_destroy() {
        let dir = tempfile::tempdir().unwrap();
        let mut v = Vault::create(dir.path(), "correct horse", CHEAP).unwrap();
        v.set("x", "value").unwrap();
        v.remove("x").unwrap();
        assert!(!v.contains("x"));
        Vault::destroy(dir.path()).unwrap();
        assert!(!exists(dir.path()));
    }
}

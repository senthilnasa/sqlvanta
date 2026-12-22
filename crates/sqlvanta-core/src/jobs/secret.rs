//! Secrets of unattended jobs in the operating system's credential store
//! (Windows Credential Manager, macOS Keychain, Secret Service). Nothing is
//! ever written to a job file or any other plain file.

use zeroize::Zeroizing;

use crate::{Error, Result};

const SERVICE: &str = "SQLvanta";

fn entry(key: &str) -> Result<keyring::Entry> {
    keyring::Entry::new(SERVICE, key).map_err(|e| Error::invalid(format!("Credential store: {e}")))
}

/// Run a credential store call off the async runtime (the Secret Service
/// client has its own).
fn outside_runtime<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T> {
    std::thread::spawn(f).join().map_err(|_| Error::invalid("Credential store call failed"))
}

/// Store `value` under `key`, replacing an older one.
pub fn set(key: &str, value: &str) -> Result<()> {
    let (key, value) = (key.to_string(), Zeroizing::new(value.to_string()));
    outside_runtime(move || entry(&key)?.set_password(&value).map_err(|e| Error::invalid(format!("Credential store: {e}"))))?
}

pub fn get(key: &str) -> Result<Option<Zeroizing<String>>> {
    let key = key.to_string();
    outside_runtime(move || match entry(&key)?.get_password() {
        Ok(v) => Ok(Some(Zeroizing::new(v))),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(Error::invalid(format!("Credential store: {e}"))),
    })?
}

pub fn delete(key: &str) -> Result<()> {
    let key = key.to_string();
    outside_runtime(move || match entry(&key)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(Error::invalid(format!("Credential store: {e}"))),
    })?
}

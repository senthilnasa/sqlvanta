//! Secrets of unattended jobs in the operating system's credential store
//! (Windows Credential Manager, macOS Keychain, Secret Service). Nothing is
//! ever written to a job file or any other plain file.

use zeroize::Zeroizing;

use crate::{Error, Result};

const SERVICE: &str = "SQLvanta";

#[cfg(any(windows, target_os = "macos"))]
mod store {
    use keyring::{Entry, Error, Result};

    pub fn set(service: &str, key: &str, value: &str) -> Result<()> {
        Entry::new(service, key)?.set_password(value)
    }

    pub fn get(service: &str, key: &str) -> Result<Option<String>> {
        match Entry::new(service, key)?.get_password() {
            Ok(v) => Ok(Some(v)),
            Err(Error::NoEntry) => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub fn delete(service: &str, key: &str) -> Result<()> {
        match Entry::new(service, key)?.delete_credential() {
            Ok(()) | Err(Error::NoEntry) => Ok(()),
            Err(e) => Err(e),
        }
    }
}

/// The Secret Service, with the attributes that the keyring crate (used up
/// to 2.3.0) gives its items: either version finds what the other stored.
#[cfg(all(unix, not(target_os = "macos")))]
mod store {
    use std::collections::HashMap;

    use dbus_secret_service::{EncryptionType, Error, Item, SecretService};

    type Result<T> = std::result::Result<T, Error>;

    const TEXT: &str = "text/plain";

    fn attributes<'a>(service: &'a str, key: &'a str) -> HashMap<&'a str, &'a str> {
        HashMap::from([("service", service), ("username", key), ("target", "default")])
    }

    /// The matching items, unlocked (which may ask the user).
    fn items<'a>(ss: &'a SecretService, service: &str, key: &str) -> Result<Vec<Item<'a>>> {
        let found = ss.search_items(attributes(service, key))?;
        for item in &found.locked {
            item.unlock()?;
        }
        Ok(found.unlocked.into_iter().chain(found.locked).collect())
    }

    pub fn set(service: &str, key: &str, value: &str) -> Result<()> {
        let ss = SecretService::connect(EncryptionType::Dh)?;
        let found = items(&ss, service, key)?;
        if !found.is_empty() {
            return found.iter().try_for_each(|i| i.set_secret(value.as_bytes(), TEXT));
        }
        let collection = ss.get_default_collection().or_else(|_| ss.create_collection("default", "default"))?;
        if collection.is_locked()? {
            collection.unlock()?;
        }
        let mut all = attributes(service, key);
        all.insert("application", "rust-keyring");
        collection.create_item(&format!("{key}@{service}"), all, value.as_bytes(), true, TEXT).map(drop)
    }

    pub fn get(service: &str, key: &str) -> Result<Option<String>> {
        let ss = SecretService::connect(EncryptionType::Dh)?;
        let found = items(&ss, service, key)?;
        let Some(item) = found.first() else { return Ok(None) };
        String::from_utf8(item.get_secret()?).map(Some).map_err(|_| Error::Parse)
    }

    pub fn delete(service: &str, key: &str) -> Result<()> {
        let ss = SecretService::connect(EncryptionType::Dh)?;
        let found = items(&ss, service, key)?;
        found.iter().try_for_each(Item::delete)
    }
}

/// Tell the Secret Service client where the user's session bus is when the
/// environment does not, as in a cron job: the D-Bus library looks only at
/// the environment. Call it first in `main`, before any thread starts.
pub fn find_session_bus() {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        const BUS: &str = "DBUS_SESSION_BUS_ADDRESS";
        if std::env::var_os(BUS).is_some_and(|v| !v.is_empty()) {
            return;
        }
        let Ok(me) = std::fs::metadata("/proc/self") else { return };
        let socket = format!("/run/user/{}/bus", me.uid());
        // Only the user's own socket.
        if std::fs::metadata(&socket).is_ok_and(|m| m.file_type().is_socket() && m.uid() == me.uid()) {
            std::env::set_var(BUS, format!("unix:path={socket}"));
        }
    }
}

/// Run a credential store call off the async runtime (the Secret Service
/// client blocks).
fn outside_runtime<T: Send + 'static, E: std::fmt::Display + Send + 'static>(
    f: impl FnOnce() -> std::result::Result<T, E> + Send + 'static,
) -> Result<T> {
    std::thread::spawn(f)
        .join()
        .map_err(|_| Error::invalid("Credential store call failed"))?
        .map_err(|e| Error::invalid(format!("Credential store: {e}")))
}

/// Store `value` under `key`, replacing an older one.
pub fn set(key: &str, value: &str) -> Result<()> {
    let (key, value) = (key.to_string(), Zeroizing::new(value.to_string()));
    outside_runtime(move || store::set(SERVICE, &key, &value))
}

pub fn get(key: &str) -> Result<Option<Zeroizing<String>>> {
    let key = key.to_string();
    outside_runtime(move || store::get(SERVICE, &key).map(|v| v.map(Zeroizing::new)))
}

pub fn delete(key: &str) -> Result<()> {
    let key = key.to_string();
    outside_runtime(move || store::delete(SERVICE, &key))
}

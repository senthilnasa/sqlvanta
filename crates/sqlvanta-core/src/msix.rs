//! Running from a Microsoft Store (MSIX) package. Windows then keeps new files
//! in the application data folder in a private folder of the package, and the
//! program folder has another name after every update.

use std::path::{Path, PathBuf};

/// The package this program runs from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorePackage {
    /// The name of its folders, for example `Name_1a2b3c4d5e6f7`.
    pub family: String,
}

impl StorePackage {
    /// `None` when the program was installed in another way.
    pub fn current() -> Option<&'static Self> {
        static CURRENT: std::sync::OnceLock<Option<StorePackage>> = std::sync::OnceLock::new();
        CURRENT.get_or_init(detect).as_ref()
    }

    /// Where a file of the application data folder really is, for programs
    /// outside the package. `path` itself if it was there before.
    pub fn outside(&self, path: &Path) -> PathBuf {
        let folder = |name| std::env::var_os(name).map(PathBuf::from);
        match (folder("LOCALAPPDATA"), folder("APPDATA")) {
            (Some(local), Some(roaming)) => self.outside_in(path, &local, &roaming),
            _ => path.to_path_buf(),
        }
    }

    fn outside_in(&self, path: &Path, local: &Path, roaming: &Path) -> PathBuf {
        let cache = local.join("Packages").join(&self.family).join("LocalCache");
        let private = match (path.strip_prefix(roaming), path.strip_prefix(local)) {
            (Ok(rest), _) => cache.join("Roaming").join(rest),
            (_, Ok(rest)) => cache.join("Local").join(rest),
            _ => return path.to_path_buf(),
        };
        if private.exists() {
            private
        } else {
            path.to_path_buf()
        }
    }

    /// The command that starts a program of this package. It stays the same
    /// after updates, and is short: Task Scheduler limits the length.
    pub fn alias(&self, program: &str) -> Option<PathBuf> {
        let local = PathBuf::from(std::env::var_os("LOCALAPPDATA")?);
        Some(local.join(r"Microsoft\WindowsApps").join(program))
    }
}

#[cfg(not(windows))]
fn detect() -> Option<StorePackage> {
    None
}

#[cfg(windows)]
fn detect() -> Option<StorePackage> {
    use windows_sys::Win32::Storage::Packaging::Appx::{GetCurrentPackageFamilyName, GetCurrentPackagePath};
    let folder = text(|len, buffer| unsafe { GetCurrentPackagePath(len, buffer) })?;
    // A program started by a packaged one can run under that one's name.
    let program = std::env::current_exe().ok()?.canonicalize().ok()?;
    if !program.starts_with(Path::new(&folder).canonicalize().ok()?) {
        return None;
    }
    Some(StorePackage { family: text(|len, buffer| unsafe { GetCurrentPackageFamilyName(len, buffer) })? })
}

/// The text of a Windows function that is first asked for the length.
#[cfg(windows)]
fn text(get: impl Fn(*mut u32, *mut u16) -> u32) -> Option<String> {
    use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS};
    let mut len = 0;
    if get(&mut len, std::ptr::null_mut()) != ERROR_INSUFFICIENT_BUFFER {
        return None;
    }
    let mut buffer = vec![0u16; len as usize];
    if get(&mut len, buffer.as_mut_ptr()) != ERROR_SUCCESS {
        return None;
    }
    let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    String::from_utf16(&buffer[..end]).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_private_copy_of_a_folder() {
        let home = tempfile::tempdir().unwrap();
        let (local, roaming) = (home.path().join("Local"), home.path().join("Roaming"));
        let package = StorePackage { family: "App_1".into() };
        let data = roaming.join("app").join("data");
        // Made by a normal installation: used where it is.
        assert_eq!(package.outside_in(&data, &local, &roaming), data);
        let private = local.join("Packages/App_1/LocalCache/Roaming/app/data");
        std::fs::create_dir_all(&private).unwrap();
        assert_eq!(package.outside_in(&data, &local, &roaming), private);
        let other = home.path().join("Documents");
        assert_eq!(package.outside_in(&other, &local, &roaming), other);
    }

    #[test]
    fn tests_do_not_run_from_a_package() {
        assert_eq!(StorePackage::current(), None);
    }
}

//! Running the vendor command line tools (`aws`, `az`, `gcloud`).

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Stdio;

use zeroize::Zeroizing;

use super::failed;
use crate::Result;

/// A folder searched before `PATH`.
const ENV_CLI_PATH: &str = "SQLVANTA_CLI_PATH";

/// Find a tool on the search path. The current folder is never searched.
pub fn find(name: &str) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os(ENV_CLI_PATH).map(PathBuf::from).into_iter().collect();
    dirs.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_else(OsString::new)));
    find_in(name, &dirs)
}

fn find_in(name: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    let endings: &[&str] = if cfg!(windows) { &[".exe", ".cmd", ".bat"] } else { &[""] };
    dirs.iter().filter(|d| d.is_absolute()).find_map(|d| endings.iter().map(|e| d.join(format!("{name}{e}"))).find(|p| p.is_file()))
}

/// Arguments come from connection settings, which may come from a shared file:
/// only plain names are passed on.
pub fn safe_arg(value: &str, what: &str) -> Result<()> {
    let ok = !value.starts_with('-') && value.chars().all(|c| c.is_ascii_alphanumeric() || "-_.@+=:/ ".contains(c));
    if ok {
        Ok(())
    } else {
        Err(failed(what, "it holds characters that are not allowed"))
    }
}

/// Run a tool and return what it printed. The output holds a token, so only
/// its error text is ever shown.
pub async fn output(name: &str, args: &[&str]) -> Result<Zeroizing<Vec<u8>>> {
    let program = find(name).ok_or_else(|| failed(&format!("`{name}` was not found"), "install it, or choose another sign-in method"))?;
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args).stdin(Stdio::null()).kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // no console window
    let out = cmd.output().await.map_err(|e| failed(&format!("cannot run `{name}`"), e))?;
    let stdout = Zeroizing::new(out.stdout);
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let lines: Vec<&str> = err.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
        let tail = lines[lines.len().saturating_sub(3)..].join(" ");
        return Err(failed(&format!("`{name}` failed"), if tail.is_empty() { out.status.to_string() } else { tail }));
    }
    Ok(stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_are_found_only_in_absolute_folders() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(if cfg!(windows) { "az.cmd" } else { "az" });
        std::fs::write(&file, "").unwrap();
        assert_eq!(find_in("az", &[dir.path().to_path_buf()]), Some(file));
        assert_eq!(find_in("az", &[PathBuf::from("."), PathBuf::new()]), None);
    }

    #[test]
    fn arguments_are_checked() {
        assert!(safe_arg("my-profile_1", "profile").is_ok());
        for bad in ["a&calc", "--debug", "a|b", "a\"b", "%PATH%"] {
            assert!(safe_arg(bad, "profile").is_err(), "{bad}");
        }
    }
}

//! SQLvanta desktop application.

#![cfg_attr(all(not(debug_assertions), target_os = "windows"), windows_subsystem = "windows")]

#[macro_use]
mod i18n;

mod app;
mod app_icon;
mod assets;
mod assistant_prefs;
mod chatgpt;
mod conn_auth;
mod conn_http;
mod conn_ssh;
mod connections;
#[allow(dead_code)]
mod core_texts;
mod devscript;
mod devshot;
mod explorer;
mod export;
mod help;
mod icons;
mod login;
mod maintenance;
mod mcp_prefs;
mod nosql;
mod objects;
mod plan_view;
mod prefs;
mod runtime;
mod session;
mod tabs;
mod team;
mod theme;
mod toast;
mod transfer;
mod widgets;

use std::path::{Path, PathBuf};

use tracing_subscriber::EnvFilter;

/// The command line: `-dir <folder>` (also `--dir`, `--data-dir`) names the
/// data folder; other arguments are files to open.
#[derive(Debug, Default, PartialEq)]
struct Args {
    dir: Option<PathBuf>,
    files: Vec<PathBuf>,
}

fn parse_args(args: impl Iterator<Item = String>) -> Args {
    let mut out = Args::default();
    let mut args = args;
    while let Some(a) = args.next() {
        if matches!(a.as_str(), "-dir" | "--dir" | "--data-dir") {
            out.dir = args.next().map(PathBuf::from);
        } else if let Some(d) = a.strip_prefix("--data-dir=") {
            out.dir = Some(d.into());
        } else if !a.starts_with('-') {
            out.files.push(a.into());
        }
    }
    out
}

/// A relative data folder is found next to the program, so that it works from
/// a removable drive.
fn set_data_dir(dir: PathBuf) {
    let base = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf));
    let dir = match base {
        Some(base) if dir.is_relative() => base.join(dir),
        _ => dir,
    };
    // Before any thread exists; everything that needs the folder reads this.
    std::env::set_var(sqlvanta_core::config::ENV_DATA_DIR, dir);
}

/// Without `RUST_LOG`. `tiberius` logs the error text of SQL Server, which can quote data.
const DEFAULT_LOG_FILTER: &str = "info,wgpu=warn,eframe=warn,egui_glow=warn,tiberius=off";

fn main() -> eframe::Result {
    sqlvanta_core::jobs::secret::find_session_bus();
    let args = parse_args(std::env::args().skip(1));
    if let Some(dir) = args.dir {
        set_data_dir(dir);
    }
    let files: Vec<PathBuf> = args.files.into_iter().map(|f| std::path::absolute(&f).unwrap_or(f)).collect();
    let data_dir = match sqlvanta_core::config::data_dir() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    let _ = sqlvanta_core::store::private_dir(&data_dir);

    // Log to stderr and to <data dir>/sqlvanta.log. Passwords are never
    // logged: only `user@host:port` targets appear in messages.
    let log_file = sqlvanta_core::store::open_private_append(&data_dir.join("sqlvanta.log")).ok();
    let filter = EnvFilter::try_from_env("RUST_LOG").unwrap_or_else(|_| EnvFilter::new(DEFAULT_LOG_FILTER));
    let builder = tracing_subscriber::fmt().with_env_filter(filter).with_target(false);
    match log_file {
        Some(f) => builder.with_writer(std::sync::Mutex::new(f)).with_ansi(false).init(),
        None => builder.init(),
    }
    tracing::info!("SQLvanta {} starting, data dir {}", env!("CARGO_PKG_VERSION"), data_dir.display());

    runtime::init();

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("SQLvanta")
            // Matches sqlvanta.desktop, so Linux desktops show the right icon.
            .with_app_id("sqlvanta")
            .with_inner_size([1360.0, 860.0])
            .with_min_inner_size([900.0, 560.0])
            // Changed with the mode of the system later. On macOS the icon of
            // the app bundle does that, unless one is set here.
            .with_icon(if cfg!(target_os = "macos") { None } else { assets::window_icon(false) }.unwrap_or_default()),
        ..Default::default()
    };
    eframe::run_native("SQLvanta", options, Box::new(move |cc| Ok(Box::new(app::SqlVantaApp::new(cc, data_dir, files)))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_line() {
        let a = parse_args(["-dir", "Files", "a.sql", "--unknown", "b.sql"].into_iter().map(String::from));
        assert_eq!(a, Args { dir: Some("Files".into()), files: vec!["a.sql".into(), "b.sql".into()] });
        assert_eq!(parse_args(["--data-dir=x".to_string()].into_iter()).dir, Some("x".into()));
    }

    #[test]
    fn server_error_text_stays_out_of_the_log() {
        let filter = EnvFilter::new(DEFAULT_LOG_FILTER).to_string();
        assert!(filter.contains("tiberius=off"), "{filter}");
    }
}

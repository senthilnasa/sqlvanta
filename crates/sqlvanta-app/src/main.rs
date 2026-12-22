//! SQLvanta desktop application.

#![cfg_attr(all(not(debug_assertions), target_os = "windows"), windows_subsystem = "windows")]

mod app;
mod assets;
mod connections;
mod devshot;
mod explorer;
mod export;
mod icons;
mod login;
mod objects;
mod plan_view;
mod runtime;
mod tabs;
mod theme;
mod toast;
mod widgets;

use tracing_subscriber::EnvFilter;

fn main() -> eframe::Result {
    let data_dir = match sqlvanta_core::config::data_dir() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    let _ = std::fs::create_dir_all(&data_dir);

    // Log to stderr and to <data dir>/sqlvanta.log. Passwords are never
    // logged: only `user@host:port` targets appear in messages.
    let log_file = std::fs::OpenOptions::new().create(true).append(true).open(data_dir.join("sqlvanta.log")).ok();
    let filter = EnvFilter::try_from_env("RUST_LOG").unwrap_or_else(|_| EnvFilter::new("info,wgpu=warn,eframe=warn,egui_glow=warn"));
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
            .with_inner_size([1360.0, 860.0])
            .with_min_inner_size([900.0, 560.0])
            .with_icon(assets::window_icon().unwrap_or_default()),
        ..Default::default()
    };
    eframe::run_native("SQLvanta", options, Box::new(move |cc| Ok(Box::new(app::SqlVantaApp::new(cc, data_dir)))))
}

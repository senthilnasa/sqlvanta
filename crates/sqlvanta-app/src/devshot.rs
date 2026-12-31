//! Headless-ish screenshots for development and startup tests.
//!
//! `SQLVANTA_SCREENSHOT=<file.png>` renders the UI, saves one frame as PNG
//! after `SQLVANTA_SCREENSHOT_DELAY` seconds (default 3) and exits. This and
//! the dev variables work in debug builds only: `SQLVANTA_DEV_UNLOCK` (master password for a throwaway data
//! directory), `SQLVANTA_DEV_CONNECT=1` (connect every environment profile)
//! and `SQLVANTA_DEV_OPEN=db.table` drive the app to a screen worth looking
//! at; `SQLVANTA_DEV_SCRIPT` (see `devscript`) then clicks through it. Release
//! builds ignore all of them.

use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

pub struct DevShot {
    path: PathBuf,
    start: Instant,
    delay: Duration,
    requested: bool,
}

impl DevShot {
    pub fn from_env() -> Option<Self> {
        // A release must not be made to save what is on its screen.
        if !cfg!(debug_assertions) {
            return None;
        }
        let path = std::env::var_os("SQLVANTA_SCREENSHOT")?;
        let delay = std::env::var("SQLVANTA_SCREENSHOT_DELAY").ok().and_then(|s| s.parse::<f32>().ok()).unwrap_or(3.0);
        Some(Self { path: path.into(), start: Instant::now(), delay: Duration::from_secs_f32(delay.max(0.2)), requested: false })
    }

    /// Call every frame. The PNG is written from egui's screenshot callback,
    /// then the window closes.
    pub fn frame(&mut self, ctx: &egui::Context) {
        ctx.request_repaint_after(Duration::from_millis(100));
        if self.requested || self.start.elapsed() < self.delay {
            return;
        }
        self.requested = true;
        let path = self.path.clone();
        let c = ctx.clone();
        ctx.request_screenshot(move |img| {
            let rgba: Vec<u8> = img.pixels().iter().flat_map(|p| p.to_array()).collect();
            match write_png(&path, img.resolution()[0] as u32, img.resolution()[1] as u32, &rgba) {
                Ok(()) => tracing::info!("screenshot saved to {}", path.display()),
                Err(e) => tracing::error!("screenshot failed: {e}"),
            }
            c.send_viewport_cmd(egui::ViewportCommand::Close);
            c.request_repaint();
        });
    }
}

pub fn dev_var(name: &str) -> Option<String> {
    if cfg!(debug_assertions) {
        std::env::var(name).ok().filter(|v| !v.is_empty())
    } else {
        None
    }
}

/// Take the first line off a list of file names.
fn next_line(list: &std::path::Path) -> Option<String> {
    let text = std::fs::read_to_string(list).ok()?;
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = lines.next()?.to_string();
    let rest: Vec<&str> = lines.collect();
    std::fs::write(list, rest.join("\n")).ok()?;
    Some(first)
}

/// A "save as" dialog. Scripted tries in debug builds cannot answer it: with
/// `SQLVANTA_DEV_EXPORT_DIR` set the file is the next name of `save.txt` in
/// that folder, else the suggested one.
pub fn save_dialog(dialog: rfd::FileDialog, name: &str) -> Option<std::path::PathBuf> {
    if let Some(dir) = dev_var("SQLVANTA_DEV_EXPORT_DIR") {
        let dir = std::path::PathBuf::from(dir);
        let name = next_line(&dir.join("save.txt")).unwrap_or_else(|| name.to_string());
        return Some(dir.join(name));
    }
    dialog.set_file_name(name).save_file()
}

/// An "open" dialog; scripted tries take the next name of `open.txt`.
pub fn open_dialog(dialog: rfd::FileDialog) -> Option<std::path::PathBuf> {
    if let Some(dir) = dev_var("SQLVANTA_DEV_EXPORT_DIR") {
        let dir = std::path::PathBuf::from(dir);
        return next_line(&dir.join("open.txt")).map(|n| dir.join(n));
    }
    dialog.pick_file()
}

/// An "open" dialog that takes several files; a scripted try gets one.
pub fn open_files_dialog(dialog: rfd::FileDialog) -> Option<Vec<std::path::PathBuf>> {
    if dev_var("SQLVANTA_DEV_EXPORT_DIR").is_some() {
        return open_dialog(dialog).map(|p| vec![p]);
    }
    dialog.pick_files()
}

/// Minimal PNG writer (8-bit RGBA, no filtering).
pub fn write_png(path: &std::path::Path, w: u32, h: u32, rgba: &[u8]) -> std::io::Result<()> {
    let mut raw = Vec::with_capacity((w as usize * 4 + 1) * h as usize);
    for row in rgba.chunks(w as usize * 4) {
        raw.push(0);
        raw.extend_from_slice(row);
    }
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    z.write_all(&raw)?;
    let idat = z.finish()?;
    let mut out = Vec::new();
    out.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &idat);
    chunk(&mut out, b"IEND", &[]);
    std::fs::write(path, out)
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc = 0xffff_ffffu32;
    for &b in kind.iter().chain(data) {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { 0xedb8_8320 ^ (crc >> 1) } else { crc >> 1 };
        }
    }
    out.extend_from_slice(&(!crc).to_be_bytes());
}

#[cfg(test)]
mod tests {
    #[test]
    fn png_signature_and_crc() {
        let dir = std::env::temp_dir().join(format!("sv_png_{}", std::process::id()));
        super::write_png(&dir, 2, 1, &[255, 0, 0, 255, 0, 255, 0, 255]).unwrap();
        let b = std::fs::read(&dir).unwrap();
        let _ = std::fs::remove_file(&dir);
        assert_eq!(&b[..8], b"\x89PNG\r\n\x1a\n");
        // CRC of an empty IEND chunk is fixed.
        assert_eq!(&b[b.len() - 4..], &[0xae, 0x42, 0x60, 0x82]);
    }
}

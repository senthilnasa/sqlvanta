//! Headless-ish screenshots for development and startup tests.
//!
//! `SQLVANTA_SCREENSHOT=<file.png>` renders the UI, saves one frame as PNG
//! after `SQLVANTA_SCREENSHOT_DELAY` seconds (default 3) and exits. In debug
//! builds only, `SQLVANTA_DEV_UNLOCK` (master password for a throwaway data
//! directory), `SQLVANTA_DEV_CONNECT=1` (connect every environment profile)
//! and `SQLVANTA_DEV_OPEN=db.table` drive the app to a screen worth looking
//! at. Release builds ignore the dev variables.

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
        let path = std::env::var_os("SQLVANTA_SCREENSHOT")?;
        let delay = std::env::var("SQLVANTA_SCREENSHOT_DELAY").ok().and_then(|s| s.parse::<f32>().ok()).unwrap_or(3.0);
        Some(Self { path: path.into(), start: Instant::now(), delay: Duration::from_secs_f32(delay.max(0.2)), requested: false })
    }

    /// Call every frame. Returns true once the file is written.
    pub fn frame(&mut self, ctx: &egui::Context) -> bool {
        ctx.request_repaint_after(Duration::from_millis(100));
        if !self.requested && self.start.elapsed() >= self.delay {
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
            self.requested = true;
        }
        let image = ctx.input(|i| {
            i.raw.events.iter().find_map(|e| match e {
                egui::Event::Screenshot { image, .. } => Some(image.clone()),
                _ => None,
            })
        });
        if let Some(img) = image {
            let rgba: Vec<u8> = img.pixels.iter().flat_map(|c| c.to_array()).collect();
            match write_png(&self.path, img.size[0] as u32, img.size[1] as u32, &rgba) {
                Ok(()) => tracing::info!("screenshot saved to {}", self.path.display()),
                Err(e) => tracing::error!("screenshot failed: {e}"),
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return true;
        }
        false
    }
}

pub fn dev_var(name: &str) -> Option<String> {
    if cfg!(debug_assertions) {
        std::env::var(name).ok().filter(|v| !v.is_empty())
    } else {
        None
    }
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

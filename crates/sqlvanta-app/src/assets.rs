//! Embedded images.

/// The SQLvanta logo for light backgrounds (256×256 PNG).
pub const ICON_PNG: &[u8] = include_bytes!("../assets/icon.png");
/// The same for dark backgrounds.
pub const ICON_DARK_PNG: &[u8] = include_bytes!("../assets/icon-dark.png");

fn icon_png(dark: bool) -> &'static [u8] {
    if dark {
        ICON_DARK_PNG
    } else {
        ICON_PNG
    }
}

/// Decode a PNG into (width, height, RGBA8 pixels).
pub fn decode_png(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    buf.truncate(info.buffer_size());
    let rgba = match info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::Rgb => buf.chunks(3).flat_map(|p| [p[0], p[1], p[2], 255]).collect(),
        png::ColorType::GrayscaleAlpha => buf.chunks(2).flat_map(|p| [p[0], p[0], p[0], p[1]]).collect(),
        png::ColorType::Grayscale => buf.iter().flat_map(|&g| [g, g, g, 255]).collect(),
        png::ColorType::Indexed => return None,
    };
    Some((info.width, info.height, rgba))
}

pub fn window_icon(dark: bool) -> Option<egui::IconData> {
    let (width, height, rgba) = decode_png(icon_png(dark))?;
    Some(egui::IconData { rgba, width, height })
}

/// The logo for a light or dark background as a texture, loaded once per context.
pub fn logo_texture(ctx: &egui::Context, dark: bool) -> Option<egui::TextureHandle> {
    texture(ctx, if dark { "sqlvanta-logo-dark" } else { "sqlvanta-logo" }, icon_png(dark))
}

/// A picture, uploaded once.
pub fn texture(ctx: &egui::Context, name: &'static str, png: &[u8]) -> Option<egui::TextureHandle> {
    let id = egui::Id::unique(("picture", name));
    if let Some(t) = ctx.data(|d| d.get_temp::<egui::TextureHandle>(id)) {
        return Some(t);
    }
    let (w, h, rgba) = decode_png(png)?;
    let image = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba);
    let tex = ctx.load_texture(name, image, egui::TextureOptions::LINEAR);
    ctx.data_mut(|d| d.insert_temp(id, tex.clone()));
    Some(tex)
}

#[cfg(test)]
mod tests {
    #[test]
    fn icon_decodes() {
        for dark in [false, true] {
            let (w, h, rgba) = super::decode_png(super::icon_png(dark)).expect("decodes");
            assert_eq!((w, h), (256, 256));
            assert_eq!(rgba.len(), 256 * 256 * 4);
        }
    }
}

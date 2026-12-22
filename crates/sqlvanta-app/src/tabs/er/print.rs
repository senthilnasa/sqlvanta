//! Printing: the diagram is cut into pages and written as an HTML file that
//! the browser prints (or saves as PDF).

use super::svg::{self, Scene};

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PageSetup {
    pub letter: bool,
    pub landscape: bool,
    pub one_page: bool,
    /// Percent, when not fitted to one page.
    pub scale: u32,
}

impl Default for PageSetup {
    fn default() -> Self {
        Self { letter: false, landscape: true, one_page: true, scale: 100 }
    }
}

const PX_PER_MM: f32 = 96.0 / 25.4;
const MARGIN_MM: f32 = 10.0;

impl PageSetup {
    /// Printable area of a page in CSS pixels.
    pub fn page(&self) -> [f32; 2] {
        let (mut w, mut h) = if self.letter { (215.9, 279.4) } else { (210.0, 297.0) };
        if self.landscape {
            std::mem::swap(&mut w, &mut h);
        }
        // A pixel of slack keeps the browser from adding empty pages.
        [(w - 2.0 * MARGIN_MM) * PX_PER_MM - 2.0, (h - 2.0 * MARGIN_MM) * PX_PER_MM - 2.0]
    }

    /// Scale factor and pages across and down for a drawing of `size`.
    pub fn layout(&self, size: [f32; 2]) -> (f32, usize, usize) {
        let page = self.page();
        let s = if self.one_page { (page[0] / size[0]).min(page[1] / size[1]).min(1.0) } else { self.scale.clamp(10, 400) as f32 / 100.0 };
        let count = |i: usize| ((size[i] * s / page[i]).ceil() as usize).max(1);
        (s, count(0), count(1))
    }
}

/// Width and height of a rendered diagram.
pub fn svg_size(doc: &str) -> [f32; 2] {
    let root = doc.find("<svg").map(|i| &doc[i..]).unwrap_or("");
    let attr = |name: &str| {
        let start = root.find(name).map(|i| i + name.len())?;
        root[start..].split('"').next()?.parse::<f32>().ok()
    };
    [attr(" width=\"").unwrap_or(800.0), attr(" height=\"").unwrap_or(600.0)]
}

pub fn html(scene: &Scene, setup: PageSetup, title: &str) -> String {
    let doc = svg::render(scene);
    let drawing = &doc[doc.find("<svg").unwrap_or(0)..];
    let (s, nx, ny) = setup.layout(svg_size(&doc));
    let [pw, ph] = setup.page();
    let paper = if setup.letter { "letter" } else { "A4" };
    let side = if setup.landscape { "landscape" } else { "portrait" };
    let mut out = format!(
        "<!DOCTYPE html>\n<html><head><meta charset=\"utf-8\"><title>{}</title><style>\n\
         @page {{ size: {paper} {side}; margin: {MARGIN_MM}mm; }}\n\
         body {{ margin: 0; }}\n\
         .page {{ width: {pw:.0}px; height: {ph:.0}px; overflow: hidden; break-after: page; }}\n\
         @media screen {{ body {{ background: #888; padding: 16px; }} .page {{ background: #fff; margin: 0 auto 16px; }} }}\n\
         .page > div {{ transform-origin: 0 0; }}\n\
         </style></head><body onload=\"window.print()\">\n",
        svg::esc(title)
    );
    for row in 0..ny {
        for col in 0..nx {
            let (x, y) = (col as f32 * pw, row as f32 * ph);
            out.push_str(&format!("<div class=\"page\"><div style=\"transform: translate(-{x:.0}px, -{y:.0}px) scale({s:.4})\">"));
            out.push_str(drawing);
            out.push_str("</div></div>\n");
        }
    }
    out.push_str("</body></html>\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages() {
        let fit = PageSetup::default();
        let (s, nx, ny) = fit.layout([4000.0, 1000.0]);
        assert!(s < 1.0 && nx == 1 && ny == 1);
        let real = PageSetup { one_page: false, ..fit };
        let (s, nx, ny) = real.layout([2500.0, 800.0]);
        assert_eq!((s, nx, ny), (1.0, 3, 2));
        assert_eq!(svg_size("<?xml?>\n<svg xmlns=\"x\" width=\"120\" height=\"80.5\" viewBox=\"0\">"), [120.0, 80.5]);
    }
}

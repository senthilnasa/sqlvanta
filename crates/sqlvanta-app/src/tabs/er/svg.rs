//! Hand-written SVG writer for the ER diagram.

use crate::i18n::tr;
use std::fmt::Write;

use super::model::{end_marks, EndStyle, Route, HEADER_H, ROW_H};

pub struct SceneRow {
    pub name: String,
    pub ty: Option<String>,
    pub pk: bool,
    pub fk: bool,
}

pub struct SceneNode {
    pub title: String,
    pub subtitle: String,
    pub color: [u8; 3],
    /// x, y, w, h in diagram coordinates.
    pub rect: [f32; 4],
    pub rows: Vec<SceneRow>,
}

pub struct SceneEdge {
    pub route: Route,
    pub dashed: bool,
    /// Whether each end is the "one" side.
    pub a_one: bool,
    pub b_one: bool,
}

pub struct SceneCluster {
    pub label: String,
    pub rect: [f32; 4],
    pub color: [u8; 3],
}

pub struct Scene {
    pub nodes: Vec<SceneNode>,
    pub edges: Vec<SceneEdge>,
    pub clusters: Vec<SceneCluster>,
    pub end_style: EndStyle,
    pub dark: bool,
}

/// Escape text for XML content and attribute values.
pub fn esc(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&apos;"),
            // Characters that are not allowed in XML 1.0.
            c if (c as u32) < 0x20 && !matches!(c, '\t' | '\n' | '\r') => {}
            c => o.push(c),
        }
    }
    o
}

fn hex(c: [u8; 3]) -> String {
    format!("#{:02x}{:02x}{:02x}", c[0], c[1], c[2])
}

fn f(v: f32) -> String {
    let s = format!("{v:.1}");
    s.strip_suffix(".0").map(str::to_string).unwrap_or(s)
}

const MARGIN: f32 = 30.0;
const FONT: &str = "Segoe UI, Helvetica, Arial, sans-serif";

/// Left, top, right and bottom of everything in the scene.
fn bounds(scene: &Scene) -> [f32; 4] {
    let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    let mut grow = |r: [f32; 4]| {
        x0 = x0.min(r[0]);
        y0 = y0.min(r[1]);
        x1 = x1.max(r[0] + r[2]);
        y1 = y1.max(r[1] + r[3]);
    };
    for n in &scene.nodes {
        grow(n.rect);
    }
    for c in &scene.clusters {
        grow(c.rect);
    }
    for e in &scene.edges {
        for p in e.route.flatten() {
            grow([p[0] - 12.0, p[1] - 12.0, 24.0, 24.0]);
        }
    }
    if x0 > x1 {
        return [0.0, 0.0, 200.0, 100.0];
    }
    [x0, y0, x1, y1]
}

/// What is added to diagram coordinates, so the document starts at (0, 0).
pub fn offset(scene: &Scene) -> [f32; 2] {
    let [x0, y0, ..] = bounds(scene);
    [MARGIN - x0, MARGIN - y0]
}

/// Largest side and largest area of a picture, in pixels.
const MAX_SIDE: f32 = 16_000.0;
const MAX_AREA: f32 = 80_000_000.0;

/// Draw a document as a PNG picture, at twice its size where that is possible.
pub fn picture(doc: &str) -> Result<Vec<u8>, String> {
    use resvg::{tiny_skia, usvg};
    let mut options = usvg::Options::default();
    let fonts = options.fontdb_mut();
    fonts.load_system_fonts();
    // For systems that have none of the fonts the document names.
    let own = egui::FontDefinitions::default();
    if let Some(f) = own.families.get(&egui::FontFamily::Proportional).and_then(|l| l.first()).and_then(|n| own.font_data.get(n)) {
        let first = fonts.len();
        fonts.load_font_data((*f.font).as_ref().to_vec());
        let name = fonts.faces().nth(first).and_then(|f| f.families.first()).map(|f| f.0.clone());
        if let Some(name) = name {
            fonts.set_sans_serif_family(name.clone());
            fonts.set_serif_family(name);
        }
    }
    let tree = usvg::Tree::from_str(doc, &options).map_err(|e| e.to_string())?;
    let (w, h) = (tree.size().width(), tree.size().height());
    let scale = 2f32.min(MAX_SIDE / w.max(h)).min((MAX_AREA / (w * h)).sqrt());
    let px = |v: f32| ((v * scale).ceil() as u32).max(1);
    let mut picture = tiny_skia::Pixmap::new(px(w), px(h)).ok_or(tr("the diagram is too large"))?;
    resvg::render(&tree, tiny_skia::Transform::from_scale(scale, scale), &mut picture.as_mut());
    // The background is opaque, so the pixels are plain RGBA.
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, picture.width(), picture.height());
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
    writer.write_image_data(picture.data()).map_err(|e| e.to_string())?;
    writer.finish().map_err(|e| e.to_string())?;
    Ok(out)
}

/// Render the scene as a standalone SVG document.
pub fn render(scene: &Scene) -> String {
    let [x0, y0, x1, y1] = bounds(scene);
    let (w, h) = (x1 - x0 + 2.0 * MARGIN, y1 - y0 + 2.0 * MARGIN);
    let (ox, oy) = (MARGIN - x0, MARGIN - y0);

    let (bg, body, border, text, muted, line, key) = if scene.dark {
        ("#161a22", "#1f2430", "#3a4256", "#d8dce6", "#8a93a6", "#8fa3c8", "#e0b84a")
    } else {
        ("#f7f8fa", "#ffffff", "#c5cad6", "#1f2937", "#6b7280", "#5b6b8c", "#b7791f")
    };

    let mut o = String::new();
    let _ = writeln!(o, r#"<?xml version="1.0" encoding="UTF-8"?>"#);
    let _ = writeln!(
        o,
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{}" height="{}" viewBox="0 0 {} {}" font-family="{}" font-size="12">"#,
        f(w),
        f(h),
        f(w),
        f(h),
        esc(FONT)
    );
    let _ = writeln!(o, r#"<rect width="{}" height="{}" fill="{bg}"/>"#, f(w), f(h));

    // Clusters.
    for c in &scene.clusters {
        let col = hex(c.color);
        let _ = writeln!(
            o,
            r#"<g class="cluster"><rect x="{}" y="{}" width="{}" height="{}" rx="10" fill="{col}" fill-opacity="0.08" stroke="{col}" stroke-opacity="0.55" stroke-dasharray="6 4"/><text x="{}" y="{}" font-size="13" font-weight="bold" fill="{col}">{}</text></g>"#,
            f(c.rect[0] + ox),
            f(c.rect[1] + oy),
            f(c.rect[2]),
            f(c.rect[3]),
            f(c.rect[0] + ox + 12.0),
            f(c.rect[1] + oy + 19.0),
            esc(&c.label)
        );
    }

    // Edges.
    for e in &scene.edges {
        let r = &e.route;
        let mut d = String::new();
        if r.bezier {
            let p = &r.pts;
            let _ = write!(
                d,
                "M {} {} C {} {}, {} {}, {} {}",
                f(p[0][0] + ox),
                f(p[0][1] + oy),
                f(p[1][0] + ox),
                f(p[1][1] + oy),
                f(p[2][0] + ox),
                f(p[2][1] + oy),
                f(p[3][0] + ox),
                f(p[3][1] + oy)
            );
        } else {
            for (i, p) in r.pts.iter().enumerate() {
                let _ = write!(d, "{} {} {} ", if i == 0 { "M" } else { "L" }, f(p[0] + ox), f(p[1] + oy));
            }
        }
        let dash = if e.dashed { r#" stroke-dasharray="6 4""# } else { "" };
        let _ = writeln!(o, r#"<path class="edge" d="{}" fill="none" stroke="{line}" stroke-width="1.5"{dash}/>"#, d.trim_end());
        if scene.end_style == EndStyle::Numbers {
            for (p, dir, one) in [(r.start(), r.a_dir, e.a_one), (r.end(), r.b_dir, e.b_one)] {
                let (x, y) = (f(p[0] + dir * 10.0 + ox), f(p[1] - 5.0 + oy));
                let mark = if one { "1" } else { "∞" };
                let _ = writeln!(o, r#"<text class="end" x="{x}" y="{y}" text-anchor="middle" font-size="13" fill="{line}">{mark}</text>"#);
            }
            continue;
        }
        let arrow = scene.end_style == EndStyle::Arrow;
        let mut marks = end_marks(r.start(), r.a_dir, !e.a_one, arrow);
        marks.extend(end_marks(r.end(), r.b_dir, !e.b_one, arrow));
        let mut md = String::new();
        for m in marks {
            let _ = write!(md, "M {} {} L {} {} ", f(m[0][0] + ox), f(m[0][1] + oy), f(m[1][0] + ox), f(m[1][1] + oy));
        }
        if !md.is_empty() {
            let _ = writeln!(o, r#"<path class="end" d="{}" fill="none" stroke="{line}" stroke-width="1.5"/>"#, md.trim_end());
        }
    }

    // Nodes.
    for n in &scene.nodes {
        let [x, y, nw, nh] = n.rect;
        let (x, y) = (x + ox, y + oy);
        let col = hex(n.color);
        let _ = writeln!(o, r#"<g class="table">"#);
        let _ =
            writeln!(o, r#"<rect x="{}" y="{}" width="{}" height="{}" rx="6" fill="{body}" stroke="{border}"/>"#, f(x), f(y), f(nw), f(nh));
        // Header with rounded top corners.
        let r = 6.0;
        let _ = writeln!(
            o,
            r#"<path d="M {x0} {y1} v -{h1} a {r} {r} 0 0 1 {r} -{r} h {wr} a {r} {r} 0 0 1 {r} {r} v {h1} z" fill="{col}"/>"#,
            x0 = f(x),
            y1 = f(y + HEADER_H),
            h1 = f(HEADER_H - r),
            wr = f(nw - 2.0 * r),
        );
        let _ = writeln!(
            o,
            r##"<text x="{}" y="{}" font-size="13" font-weight="bold" fill="#ffffff">{}</text>"##,
            f(x + 10.0),
            f(y + 17.0),
            esc(&n.title)
        );
        if !n.subtitle.is_empty() {
            let _ = writeln!(
                o,
                r##"<text x="{}" y="{}" font-size="10" fill="#ffffff" fill-opacity="0.8">{}</text>"##,
                f(x + 10.0),
                f(y + 31.0),
                esc(&n.subtitle)
            );
        }
        for (i, row) in n.rows.iter().enumerate() {
            let ry = y + HEADER_H + i as f32 * ROW_H;
            let base = ry + ROW_H * 0.5 + 4.0;
            if i > 0 {
                let _ = writeln!(
                    o,
                    r#"<line x1="{}" y1="{}" x2="{}" y2="{}" stroke="{border}" stroke-opacity="0.4"/>"#,
                    f(x + 1.0),
                    f(ry),
                    f(x + nw - 1.0),
                    f(ry)
                );
            }
            let badge = if row.pk {
                Some("PK")
            } else if row.fk {
                Some("FK")
            } else {
                None
            };
            if let Some(b) = badge {
                let _ = writeln!(o, r#"<text x="{}" y="{}" font-size="9" font-weight="bold" fill="{key}">{b}</text>"#, f(x + 8.0), f(base));
            }
            let weight = if row.pk { r#" font-weight="bold""# } else { "" };
            let _ = writeln!(o, r#"<text x="{}" y="{}" fill="{text}"{weight}>{}</text>"#, f(x + 30.0), f(base), esc(&row.name));
            if let Some(t) = &row.ty {
                let _ = writeln!(
                    o,
                    r#"<text x="{}" y="{}" font-size="11" text-anchor="end" fill="{muted}">{}</text>"#,
                    f(x + nw - 8.0),
                    f(base),
                    esc(t)
                );
            }
        }
        let _ = writeln!(o, "</g>");
    }
    let _ = writeln!(o, "</svg>");
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picture_shows_the_whole_document() {
        let head = r#"<svg xmlns="http://www.w3.org/2000/svg" width="{}" height="100" font-family="No Such Font, sans-serif">"#;
        let doc = |w: &str, t: &str| format!("{}<text x=\"5\" y=\"50\">{t}</text></svg>", head.replace("{}", w));
        let size = |b: &[u8]| [16, 20].map(|i| u32::from_be_bytes(b[i..i + 4].try_into().unwrap()));
        let a = picture(&doc("300", "customer")).unwrap();
        assert_eq!(size(&a), [600, 200]);
        assert_ne!(a, picture(&doc("300", "")).unwrap(), "text is missing");
        // Very large diagrams are made smaller instead of failing.
        assert_eq!(size(&picture(&doc("40000", "x")).unwrap())[0], 16_000);
    }
    use crate::tabs::er::model::{route, EdgeStyle};

    /// Minimal well-formedness check: balanced tags, quoted attributes.
    fn well_formed(xml: &str) -> Result<usize, String> {
        let b: Vec<char> = xml.chars().collect();
        let mut i = 0;
        let mut stack: Vec<String> = Vec::new();
        let mut elements = 0;
        while i < b.len() {
            if b[i] != '<' {
                if b[i] == '&' {
                    let rest: String = b[i..].iter().take(8).collect();
                    if !["&amp;", "&lt;", "&gt;", "&quot;", "&apos;"].iter().any(|e| rest.starts_with(e)) {
                        return Err(format!("bare ampersand near {rest}"));
                    }
                }
                i += 1;
                continue;
            }
            let end = (i..b.len()).find(|&k| b[k] == '>').ok_or("unterminated tag")?;
            let inner: String = b[i + 1..end].iter().collect();
            i = end + 1;
            if inner.starts_with('?') {
                continue;
            }
            if let Some(name) = inner.strip_prefix('/') {
                let top = stack.pop().ok_or("closing tag without opening")?;
                if top != name.trim() {
                    return Err(format!("mismatched </{name}> for <{top}>"));
                }
                continue;
            }
            elements += 1;
            let self_closing = inner.ends_with('/');
            let name: String = inner.chars().take_while(|c| !c.is_whitespace() && *c != '/').collect();
            // Attributes must be name="value" pairs.
            let attrs = inner[name.len()..].trim_end_matches('/');
            let mut rest = attrs.trim();
            while !rest.is_empty() {
                let eq = rest.find('=').ok_or_else(|| format!("attribute without value in <{name}>"))?;
                let after = rest[eq + 1..].trim_start();
                if !after.starts_with('"') {
                    return Err(format!("unquoted attribute in <{name}>"));
                }
                let close = after[1..].find('"').ok_or("unterminated attribute")?;
                if after[1..1 + close].contains('<') {
                    return Err("raw < in attribute".into());
                }
                rest = after[close + 2..].trim_start();
            }
            if !self_closing {
                stack.push(name);
            }
        }
        if stack.is_empty() {
            Ok(elements)
        } else {
            Err(format!("unclosed: {stack:?}"))
        }
    }

    fn sample(dark: bool, style: EdgeStyle) -> Scene {
        let a = SceneNode {
            title: "users".into(),
            subtitle: "local · shop".into(),
            color: [0x3b, 0x82, 0xf6],
            rect: [0.0, 0.0, 180.0, HEADER_H + 2.0 * ROW_H + 6.0],
            rows: vec![
                SceneRow { name: "id".into(), ty: Some("int".into()), pk: true, fk: false },
                SceneRow { name: "team_id".into(), ty: Some("int".into()), pk: false, fk: true },
            ],
        };
        let b = SceneNode {
            title: "teams <&> \"x\"".into(),
            subtitle: String::new(),
            color: [0x22, 0xa0, 0x6b],
            rect: [400.0, 20.0, 180.0, HEADER_H + ROW_H + 6.0],
            rows: vec![SceneRow { name: "id".into(), ty: None, pk: true, fk: false }],
        };
        let e = route(a.rect, 70.0, b.rect, 70.0, style);
        Scene {
            nodes: vec![a, b],
            edges: vec![
                SceneEdge { route: e.clone(), dashed: false, a_one: false, b_one: true },
                SceneEdge { route: e, dashed: true, a_one: false, b_one: true },
            ],
            clusters: vec![SceneCluster { label: "shop & co".into(), rect: [-24.0, -52.0, 640.0, 160.0], color: [0x3b, 0x82, 0xf6] }],
            end_style: EndStyle::CrowsFoot,
            dark,
        }
    }

    #[test]
    fn escapes() {
        assert_eq!(esc("a<b>&\"'"), "a&lt;b&gt;&amp;&quot;&apos;");
        assert_eq!(esc("ok\u{1}x"), "okx");
    }

    #[test]
    fn output_is_well_formed_for_both_styles() {
        for style in [EdgeStyle::Orthogonal, EdgeStyle::Bezier] {
            for dark in [true, false] {
                let svg = render(&sample(dark, style));
                let n = well_formed(&svg).unwrap_or_else(|e| panic!("{e}\n{svg}"));
                assert!(n > 10);
                assert!(svg.starts_with("<?xml"));
                assert!(svg.trim_end().ends_with("</svg>"));
            }
        }
    }

    #[test]
    fn contains_expected_content() {
        let svg = render(&sample(false, EdgeStyle::Orthogonal));
        assert!(svg.contains(">users<"));
        assert!(svg.contains("teams &lt;&amp;&gt; &quot;x&quot;"));
        assert!(!svg.contains("teams <&>"));
        assert!(svg.contains("shop &amp; co"));
        assert!(svg.contains("class=\"cluster\""));
        assert_eq!(svg.matches("class=\"table\"").count(), 2);
        assert_eq!(svg.matches("class=\"edge\"").count(), 2);
        assert!(svg.contains("stroke-dasharray=\"6 4\""));
        assert!(svg.contains("#3b82f6"));
        assert!(svg.contains(">PK<") && svg.contains(">FK<"));
        assert!(svg.contains(">int<"));
        let bez = render(&sample(false, EdgeStyle::Bezier));
        assert!(bez.contains(" C "));
    }

    #[test]
    fn empty_scene_is_valid() {
        let svg = render(&Scene { nodes: vec![], edges: vec![], clusters: vec![], end_style: EndStyle::Arrow, dark: true });
        assert!(well_formed(&svg).is_ok());
    }
}

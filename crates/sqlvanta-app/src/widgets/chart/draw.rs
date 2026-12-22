//! A scene on screen and as an SVG document.

use std::fmt::Write;

use egui::epaint::{Mesh, TextShape};
use egui::{pos2, vec2, Color32, CornerRadius, FontId, Painter, Pos2, Shape, Stroke};

use super::scene::{Prim, Scene};
use crate::tabs::er::svg::esc;

/// Corners of a marker of `shape`: series differ in shape as well as colour.
fn outline(at: Pos2, r: f32, shape: usize) -> Option<Vec<Pos2>> {
    let p = |dx: f32, dy: f32| at + vec2(dx, dy) * r;
    match shape % 4 {
        1 => Some(vec![p(-0.85, -0.85), p(0.85, -0.85), p(0.85, 0.85), p(-0.85, 0.85)]),
        2 => Some(vec![p(0.0, -1.2), p(1.1, 0.8), p(-1.1, 0.8)]),
        3 => Some(vec![p(0.0, -1.2), p(1.2, 0.0), p(0.0, 1.2), p(-1.2, 0.0)]),
        _ => None,
    }
}

/// Triangles filling the space between two edges; a crossing is split so that
/// the fill does not fold over.
fn band(top: &[Pos2], bottom: &[Pos2]) -> Vec<[Pos2; 3]> {
    let mut out = Vec::new();
    for (t, b) in top.windows(2).zip(bottom.windows(2)) {
        let (d0, d1) = (t[0].y - b[0].y, t[1].y - b[1].y);
        if d0 * d1 < 0.0 {
            let cross = t[0].lerp(t[1], d0 / (d0 - d1));
            out.push([t[0], cross, b[0]]);
            out.push([cross, t[1], b[1]]);
        } else {
            out.push([t[0], t[1], b[1]]);
            out.push([t[0], b[1], b[0]]);
        }
    }
    out
}

/// Points along an arc, about one every three pixels.
fn arc(center: Pos2, r: f32, from: f32, to: f32) -> Vec<Pos2> {
    let steps = (((to - from).abs() * r / 3.0) as usize).clamp(2, 360);
    (0..=steps)
        .map(|i| {
            let a = from + (to - from) * i as f32 / steps as f32;
            center + vec2(a.cos(), a.sin()) * r
        })
        .collect()
}

fn triangles(triangles: impl IntoIterator<Item = [Pos2; 3]>, color: Color32) -> Shape {
    let mut mesh = Mesh::default();
    for t in triangles {
        let n = mesh.vertices.len() as u32;
        t.into_iter().for_each(|p| mesh.colored_vertex(p, color));
        mesh.add_triangle(n, n + 1, n + 2);
    }
    Shape::mesh(mesh)
}

fn shapes(painter: &Painter, origin: Pos2, list: &[Prim]) {
    let at = |p: Pos2| origin + p.to_vec2();
    let all = |v: &[Pos2]| v.iter().map(|p| at(*p)).collect::<Vec<_>>();
    for prim in list {
        match prim {
            Prim::Rect { rect, fill, round } => {
                let r = |i: usize| round[i].min(rect.width() / 2.0).min(rect.height() / 2.0).round() as u8;
                let corners = CornerRadius { nw: r(0), ne: r(1), sw: r(2), se: r(3) };
                painter.rect_filled(rect.translate(origin.to_vec2()), corners, *fill);
            }
            Prim::Line { a, b, color, width } => {
                painter.line_segment([at(*a), at(*b)], Stroke::new(*width, *color));
            }
            Prim::Path { points, color, width } => {
                painter.add(Shape::line(all(points), Stroke::new(*width, *color)));
            }
            Prim::Band { top, bottom, color } => {
                painter.add(triangles(band(&all(top), &all(bottom)), *color));
            }
            Prim::Marker { at: p, r, shape, fill, ring } => match outline(at(*p), *r, *shape) {
                Some(points) => {
                    painter.add(Shape::convex_polygon(points, *fill, Stroke::new(1.0, *ring)));
                }
                None => {
                    painter.circle(at(*p), *r, *fill, Stroke::new(1.0, *ring));
                }
            },
            Prim::Wedge { center, inner, outer, from, to, color } => {
                let c = at(*center);
                let out = arc(c, *outer, *from, *to);
                let inn: Vec<Pos2> =
                    if *inner > 0.0 { out.iter().map(|p| c + (*p - c) * (inner / outer)).collect() } else { vec![c; out.len()] };
                painter
                    .add(triangles(out.windows(2).zip(inn.windows(2)).flat_map(|(o, i)| [[o[0], o[1], i[1]], [o[0], i[1], i[0]]]), *color));
                // A thin outline in the same colour smooths the curved edge.
                painter.add(Shape::line(out, Stroke::new(0.7, *color)));
            }
            Prim::Text { at: p, anchor, text, size, color, angle } => {
                let galley = painter.layout_no_wrap(text.clone(), FontId::proportional(*size), *color);
                let off = vec2(galley.size().x * anchor.0, galley.size().y * anchor.1);
                let (sin, cos) = angle.sin_cos();
                let turned = vec2(off.x * cos - off.y * sin, off.x * sin + off.y * cos);
                let mut shape = TextShape::new(at(*p) - turned, galley, *color);
                shape.angle = *angle;
                painter.add(shape);
            }
        }
    }
}

pub fn paint(painter: &Painter, origin: Pos2, scene: &Scene) {
    shapes(painter, origin, &scene.back);
    let plot = scene.plot.translate(origin.to_vec2()).expand(1.0);
    // Markers on the very edge of the plot stay whole.
    let clip = painter.with_clip_rect(plot.expand(4.0).intersect(painter.clip_rect()));
    shapes(&clip, origin, &scene.marks_layer);
    shapes(painter, origin, &scene.front);
}

fn color(c: Color32) -> (String, f32) {
    let [r, g, b, a] = c.to_srgba_unmultiplied();
    (format!("#{r:02x}{g:02x}{b:02x}"), a as f32 / 255.0)
}

fn fill(c: Color32) -> String {
    let (hex, a) = color(c);
    if a < 1.0 {
        format!("fill=\"{hex}\" fill-opacity=\"{a:.3}\"")
    } else {
        format!("fill=\"{hex}\"")
    }
}

fn stroke(c: Color32, width: f32) -> String {
    let (hex, a) = color(c);
    let opacity = if a < 1.0 { format!(" stroke-opacity=\"{a:.3}\"") } else { String::new() };
    format!("stroke=\"{hex}\" stroke-width=\"{width}\"{opacity}")
}

fn points(v: &[Pos2]) -> String {
    let mut s = String::with_capacity(v.len() * 12);
    for p in v {
        let _ = write!(s, "{:.1},{:.1} ", p.x, p.y);
    }
    s.pop();
    s
}

fn element(out: &mut String, prim: &Prim) {
    let _ = match prim {
        Prim::Rect { rect, fill: c, round } => {
            let [nw, ne, sw, se] = round.map(|r| r.min(rect.width() / 2.0).min(rect.height() / 2.0));
            let (x0, y0, x1, y1) = (rect.left(), rect.top(), rect.right(), rect.bottom());
            writeln!(
                out,
                "<path d=\"M{:.1},{y0:.1} H{:.1} Q{x1:.1},{y0:.1} {x1:.1},{:.1} V{:.1} Q{x1:.1},{y1:.1} {:.1},{y1:.1} H{:.1} \
                 Q{x0:.1},{y1:.1} {x0:.1},{:.1} V{:.1} Q{x0:.1},{y0:.1} {:.1},{y0:.1} Z\" {}/>",
                x0 + nw,
                x1 - ne,
                y0 + ne,
                y1 - se,
                x1 - se,
                x0 + sw,
                y1 - sw,
                y0 + nw,
                x0 + nw,
                fill(*c)
            )
        }
        Prim::Line { a, b, color: c, width } => {
            writeln!(out, "<line x1=\"{:.1}\" y1=\"{:.1}\" x2=\"{:.1}\" y2=\"{:.1}\" {}/>", a.x, a.y, b.x, b.y, stroke(*c, *width))
        }
        Prim::Path { points: p, color: c, width } => writeln!(
            out,
            "<polyline points=\"{}\" fill=\"none\" stroke-linejoin=\"round\" stroke-linecap=\"round\" {}/>",
            points(p),
            stroke(*c, *width)
        ),
        Prim::Band { top, bottom, color: c } => {
            let mut d = String::new();
            for t in band(top, bottom) {
                let _ = write!(d, "M{}Z", points(&t));
            }
            // One path, so that the triangles do not show seams.
            writeln!(out, "<path d=\"{d}\" {}/>", fill(*c))
        }
        Prim::Marker { at, r, shape, fill: f, ring } => match outline(*at, *r, *shape) {
            Some(p) => writeln!(out, "<polygon points=\"{}\" {} {}/>", points(&p), fill(*f), stroke(*ring, 1.0)),
            None => {
                writeln!(out, "<circle cx=\"{:.1}\" cy=\"{:.1}\" r=\"{r}\" {} {}/>", at.x, at.y, fill(*f), stroke(*ring, 1.0))
            }
        },
        Prim::Wedge { center, inner, outer, from, to, color: c } => {
            let mut p = arc(*center, *outer, *from, *to);
            if *inner > 0.0 {
                p.extend(arc(*center, *inner, *to, *from));
            } else {
                p.push(*center);
            }
            writeln!(out, "<polygon points=\"{}\" {}/>", points(&p), fill(*c))
        }
        Prim::Text { at, anchor, text, size, color: c, angle } => {
            let align = if anchor.0 < 0.25 {
                "start"
            } else if anchor.0 > 0.75 {
                "end"
            } else {
                "middle"
            };
            let p = pos2(at.x, at.y + size * (0.85 - 1.15 * anchor.1));
            let turn = if *angle == 0.0 {
                String::new()
            } else {
                format!(" transform=\"rotate({:.1} {:.1} {:.1})\"", angle.to_degrees(), at.x, at.y)
            };
            writeln!(
                out,
                "<text x=\"{:.1}\" y=\"{:.1}\" font-size=\"{size}\" text-anchor=\"{align}\" {}{turn}>{}</text>",
                p.x,
                p.y,
                fill(*c),
                esc(text)
            )
        }
    };
}

/// The scene as a standalone SVG document.
pub fn svg(scene: &Scene) -> String {
    let (w, h) = (scene.size.x.round(), scene.size.y.round());
    let clip = scene.plot.expand(5.0);
    let mut out = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{w}\" height=\"{h}\" \
         viewBox=\"0 0 {w} {h}\" font-family=\"Segoe UI, Helvetica, Arial, sans-serif\">\n\
         <clipPath id=\"plot\"><rect x=\"{:.1}\" y=\"{:.1}\" width=\"{:.1}\" height=\"{:.1}\"/></clipPath>\n",
        clip.left(),
        clip.top(),
        clip.width().max(0.0),
        clip.height().max(0.0)
    );
    scene.back.iter().for_each(|p| element(&mut out, p));
    out.push_str("<g clip-path=\"url(#plot)\">\n");
    scene.marks_layer.iter().for_each(|p| element(&mut out, p));
    out.push_str("</g>\n");
    scene.front.iter().for_each(|p| element(&mut out, p));
    out.push_str("</svg>\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::widgets::chart::scene::{Hover, Scene};
    use egui::Rect;

    #[test]
    fn svg_is_complete_and_escaped() {
        let p = pos2(10.0, 10.0);
        let c = Color32::from_rgb(1, 2, 3);
        let scene = Scene {
            size: vec2(100.0, 50.0),
            back: vec![Prim::Rect { rect: Rect::from_min_size(p, vec2(20.0, 20.0)), fill: c, round: [4.0, 4.0, 0.0, 0.0] }],
            marks_layer: vec![
                Prim::Wedge { center: p, inner: 0.0, outer: 5.0, from: 0.0, to: 1.0, color: c },
                Prim::Marker { at: p, r: 3.0, shape: 2, fill: c, ring: c },
                Prim::Band { top: vec![p, pos2(20.0, 30.0)], bottom: vec![pos2(10.0, 20.0), pos2(20.0, 20.0)], color: c },
            ],
            front: vec![Prim::Text { at: p, anchor: (1.0, 0.5), text: "a<b>&".into(), size: 11.0, color: c, angle: -0.5 }],
            plot: Rect::from_min_size(p, vec2(50.0, 30.0)),
            marks: Vec::new(),
            hover: Hover::Mark,
            legend: Vec::new(),
            domain: None,
        };
        let doc = svg(&scene);
        assert!(doc.contains("a&lt;b&gt;&amp;") && doc.contains("text-anchor=\"end\"") && doc.contains("rotate("));
        assert!(doc.contains("fill=\"#010203\"") && doc.trim_end().ends_with("</svg>"));
        assert_eq!(doc.matches('<').count(), doc.matches('>').count());
        // The band crosses its base line, so it is split there.
        assert_eq!(band(&[p, pos2(20.0, 30.0)], &[pos2(10.0, 20.0), pos2(20.0, 20.0)]).len(), 2);
    }
}

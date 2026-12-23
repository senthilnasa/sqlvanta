//! Geometry shared by the canvas painter and the SVG exporter: node sizes,
//! edge routing and the end markers of relations.

pub const ROW_H: f32 = 20.0;
pub const HEADER_H: f32 = 40.0;
pub const NODE_PAD_BOTTOM: f32 = 6.0;
/// Rough width of one character of the 12px UI font (used for sizing).
pub const CHAR_W: f32 = 6.6;
pub const STUB: f32 = 22.0;

pub fn text_w(s: &str) -> f32 {
    s.chars().count() as f32 * CHAR_W
}

/// Width and height of a table node.
pub fn node_size(title: &str, subtitle: &str, rows: &[(&str, &str)], show_types: bool) -> [f32; 2] {
    // The title shares its line with four icons.
    let mut w = (text_w(title) * 1.08 + 28.0 + 66.0).max(text_w(subtitle) * 0.85 + 28.0);
    for (name, ty) in rows {
        let mut rw = 34.0 + text_w(name) + 14.0;
        if show_types {
            rw += 18.0 + text_w(ty) * 0.92;
        }
        w = w.max(rw);
    }
    let w = w.clamp(150.0, 460.0);
    let h = HEADER_H + rows.len().max(1) as f32 * ROW_H + NODE_PAD_BOTTOM;
    [w, h]
}

/// Vertical centre of the `row`-th visible row of a node at `top`.
pub fn row_center_y(top: f32, row: usize) -> f32 {
    top + HEADER_H + (row as f32 + 0.5) * ROW_H
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EdgeStyle {
    #[default]
    Orthogonal,
    Bezier,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EndStyle {
    #[default]
    Numbers,
    CrowsFoot,
    Arrow,
}

/// Where an edge goes. For beziers `pts` holds the four control points,
/// otherwise the vertices of the polyline.
#[derive(Debug, Clone, PartialEq)]
pub struct Route {
    pub pts: Vec<[f32; 2]>,
    pub bezier: bool,
    /// Outward direction (+1 right, -1 left) at the first and last point.
    pub a_dir: f32,
    pub b_dir: f32,
}

impl Route {
    pub fn start(&self) -> [f32; 2] {
        self.pts[0]
    }
    pub fn end(&self) -> [f32; 2] {
        *self.pts.last().unwrap()
    }
    /// Polyline approximation (beziers are sampled).
    pub fn flatten(&self) -> Vec<[f32; 2]> {
        if !self.bezier {
            return self.pts.clone();
        }
        let p = &self.pts;
        (0..=24)
            .map(|i| {
                let t = i as f32 / 24.0;
                let u = 1.0 - t;
                let b = [u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t];
                [
                    b[0] * p[0][0] + b[1] * p[1][0] + b[2] * p[2][0] + b[3] * p[3][0],
                    b[0] * p[0][1] + b[1] * p[1][1] + b[2] * p[2][1] + b[3] * p[3][1],
                ]
            })
            .collect()
    }
}

/// Route a relation from the column row at height `ay` of node `a` to the row
/// at `by` of node `b`. Rects are `[x, y, w, h]`.
pub fn route(a: [f32; 4], ay: f32, b: [f32; 4], by: f32, style: EdgeStyle) -> Route {
    let a_right = a[0] + a[2];
    let b_right = b[0] + b[2];
    let same = a == b;
    let (ax, a_dir, bx, b_dir) = if same {
        (a_right, 1.0, a_right, 1.0)
    } else if a_right + 2.0 * STUB <= b[0] {
        (a_right, 1.0, b[0], -1.0)
    } else if b_right + 2.0 * STUB <= a[0] {
        (a[0], -1.0, b_right, 1.0)
    } else {
        // Overlapping horizontally: leave and enter on the right side.
        (a_right, 1.0, b_right, 1.0)
    };
    let p0 = [ax, ay];
    let p3 = [bx, by];
    if style == EdgeStyle::Bezier {
        let d = if a_dir == -b_dir { ((bx - ax).abs() / 2.0).clamp(40.0, 160.0) } else { 60.0 + (ay - by).abs() / 4.0 };
        return Route { pts: vec![p0, [ax + a_dir * d, ay], [bx + b_dir * d, by], p3], bezier: true, a_dir, b_dir };
    }
    let p1x = ax + a_dir * STUB;
    let p2x = bx + b_dir * STUB;
    let pts = if a_dir == -b_dir {
        // Bend in the free space before the table on the right, not half way,
        // where another table may be. Neighbouring lines bend apart.
        let apart = ((ay + by) * 0.37).rem_euclid(40.0);
        let mx = ax.max(bx) - (STUB + apart).min((bx - ax).abs() / 2.0);
        vec![p0, [mx, ay], [mx, by], p3]
    } else {
        let out = if a_dir > 0.0 { p1x.max(p2x) } else { p1x.min(p2x) };
        vec![p0, [out, ay], [out, by], p3]
    };
    Route { pts, bezier: false, a_dir, b_dir }
}

/// Line segments drawn at the end of an edge. `dir` is the outward direction.
/// `many` draws a crow's foot, otherwise a "one" bar (or an arrow head when
/// `arrow` is set).
pub fn end_marks(p: [f32; 2], dir: f32, many: bool, arrow: bool) -> Vec<[[f32; 2]; 2]> {
    if arrow {
        if many {
            return Vec::new();
        }
        let back = [p[0] + dir * 9.0, p[1]];
        return vec![[p, [back[0], back[1] - 5.0]], [p, [back[0], back[1] + 5.0]]];
    }
    if many {
        let apex = [p[0] + dir * 11.0, p[1]];
        vec![[apex, [p[0], p[1] - 6.0]], [apex, p], [apex, [p[0], p[1] + 6.0]]]
    } else {
        let x = p[0] + dir * 8.0;
        vec![[[x, p[1] - 5.0], [x, p[1] + 5.0]]]
    }
}

/// Distance from point to segment (for hit testing).
pub fn dist_to_segment(p: [f32; 2], a: [f32; 2], b: [f32; 2]) -> f32 {
    let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
    let l2 = dx * dx + dy * dy;
    let t = if l2 < 1e-6 { 0.0 } else { (((p[0] - a[0]) * dx + (p[1] - a[1]) * dy) / l2).clamp(0.0, 1.0) };
    let (cx, cy) = (a[0] + t * dx, a[1] + t * dy);
    ((p[0] - cx).powi(2) + (p[1] - cy).powi(2)).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_size_grows_with_content_and_rows() {
        let s1 = node_size("t", "", &[("id", "int")], true);
        let s2 = node_size("t", "", &[("id", "int"), ("a_much_longer_column_name_here", "varchar(255)")], true);
        assert!(s2[0] > s1[0]);
        assert!(s2[1] > s1[1]);
        let s3 = node_size("t", "", &[("a_much_longer_column_name_here", "varchar(255)")], false);
        let s4 = node_size("t", "", &[("a_much_longer_column_name_here", "varchar(255)")], true);
        assert!(s4[0] >= s3[0]);
    }

    #[test]
    fn route_facing_nodes_is_orthogonal() {
        let a = [0.0, 0.0, 150.0, 100.0];
        let b = [400.0, 50.0, 150.0, 100.0];
        let r = route(a, 60.0, b, 90.0, EdgeStyle::Orthogonal);
        assert_eq!(r.start(), [150.0, 60.0]);
        assert_eq!(r.end(), [400.0, 90.0]);
        assert_eq!((r.a_dir, r.b_dir), (1.0, -1.0));
        for w in r.pts.windows(2) {
            assert!(w[0][0] == w[1][0] || w[0][1] == w[1][1], "segments must be axis aligned");
        }
    }

    #[test]
    fn route_reversed_and_overlapping() {
        let a = [400.0, 0.0, 150.0, 100.0];
        let b = [0.0, 0.0, 150.0, 100.0];
        let r = route(a, 50.0, b, 50.0, EdgeStyle::Orthogonal);
        assert_eq!(r.start()[0], 400.0);
        assert_eq!(r.end()[0], 150.0);
        let c = [60.0, 200.0, 150.0, 100.0];
        let r = route(b, 50.0, c, 250.0, EdgeStyle::Orthogonal);
        assert_eq!((r.a_dir, r.b_dir), (1.0, 1.0));
        assert!(r.pts[1][0] > 150.0);
        let s = route(b, 30.0, b, 70.0, EdgeStyle::Orthogonal);
        assert_eq!(s.start()[0], 150.0);
        assert_eq!(s.end()[0], 150.0);
    }

    #[test]
    fn bezier_has_four_points_and_flattens() {
        let r = route([0.0, 0.0, 150.0, 100.0], 50.0, [400.0, 0.0, 150.0, 100.0], 50.0, EdgeStyle::Bezier);
        assert!(r.bezier);
        assert_eq!(r.pts.len(), 4);
        let f = r.flatten();
        assert_eq!(f.first().unwrap(), &r.start());
        assert!((f.last().unwrap()[0] - r.end()[0]).abs() < 1e-3);
    }

    #[test]
    fn marks() {
        assert_eq!(end_marks([0.0, 0.0], 1.0, true, false).len(), 3);
        assert_eq!(end_marks([0.0, 0.0], 1.0, false, false).len(), 1);
        assert_eq!(end_marks([0.0, 0.0], -1.0, false, true).len(), 2);
        assert!(end_marks([0.0, 0.0], -1.0, true, true).is_empty());
    }

    #[test]
    fn segment_distance() {
        assert!((dist_to_segment([5.0, 3.0], [0.0, 0.0], [10.0, 0.0]) - 3.0).abs() < 1e-5);
        assert!((dist_to_segment([-4.0, 3.0], [0.0, 0.0], [10.0, 0.0]) - 5.0).abs() < 1e-5);
    }
}

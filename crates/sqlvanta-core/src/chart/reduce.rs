//! Drawing fewer points than there are, without hiding peaks.

use std::collections::HashSet;

/// Points of a line, sorted by x, reduced to about `max`: the lowest and
/// highest of each bucket are kept, so spikes survive. A NaN value marks a
/// gap and is kept.
pub fn minmax(points: &[[f64; 2]], max: usize) -> Vec<[f64; 2]> {
    if points.len() <= max.max(4) {
        return points.to_vec();
    }
    let buckets = (max / 2).max(2);
    let inner = &points[1..points.len() - 1];
    let mut out = vec![points[0]];
    for b in 0..buckets {
        let (a, z) = (b * inner.len() / buckets, (b + 1) * inner.len() / buckets);
        let (mut lo, mut hi, mut gap): (Option<usize>, Option<usize>, Option<usize>) = (None, None, None);
        for i in a..z {
            let y = inner[i][1];
            if y.is_nan() {
                gap = Some(i);
                continue;
            }
            if lo.is_none_or(|l| y < inner[l][1]) {
                lo = Some(i);
            }
            if hi.is_none_or(|h| y > inner[h][1]) {
                hi = Some(i);
            }
        }
        let mut keep: Vec<usize> = [lo, hi, gap].into_iter().flatten().collect();
        keep.sort_unstable();
        keep.dedup();
        out.extend(keep.into_iter().map(|i| inner[i]));
    }
    out.push(points[points.len() - 1]);
    out
}

/// Indices of scattered points to draw: one per cell of a `w` × `h` grid over
/// the view. Points outside it are dropped.
pub fn thin(points: &[[f64; 2]], x: (f64, f64), y: (f64, f64), w: usize, h: usize) -> Vec<usize> {
    let (sx, sy) = (w as f64 / (x.1 - x.0), h as f64 / (y.1 - y.0));
    let mut used = HashSet::new();
    let mut out = Vec::new();
    for (i, p) in points.iter().enumerate() {
        if !(p[0] >= x.0 && p[0] <= x.1 && p[1] >= y.0 && p[1] <= y.1) {
            continue;
        }
        if used.insert((((p[0] - x.0) * sx) as u32, ((p[1] - y.0) * sy) as u32)) {
            out.push(i);
        }
    }
    out
}

/// The slice of x-sorted points that a view needs, with one point either side
/// so that lines run off the edges.
pub fn window(points: &[[f64; 2]], lo: f64, hi: f64) -> &[[f64; 2]] {
    let a = points.partition_point(|p| p[0] < lo).saturating_sub(1);
    let z = (points.partition_point(|p| p[0] <= hi) + 1).min(points.len());
    &points[a..z.max(a)]
}

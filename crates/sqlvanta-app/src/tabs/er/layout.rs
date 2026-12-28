//! Pure layout algorithms for the ER diagram: layered (Sugiyama-style), force
//! directed and grid, plus grouping of nodes into clusters.
//!
//! All functions are deterministic and work on plain numbers so they can be
//! unit tested without a UI.

use crate::i18n::tr;
use std::collections::{BTreeSet, HashMap};

/// Gap between layers (horizontal) and between nodes of one layer.
pub const GAP_X: f32 = 90.0;
pub const GAP_Y: f32 = 36.0;
/// Padding around the nodes of a cluster and height reserved for its label.
pub const CLUSTER_PAD: f32 = 24.0;
pub const CLUSTER_LABEL: f32 = 28.0;
const CLUSTER_GAP: f32 = 48.0;
/// Pull towards the middle in the force-directed layout.
const GRAVITY: f32 = 1.2;
/// Width to height a diagram aims for, close to that of a window.
const ASPECT: f32 = 1.6;
/// Layers up to this height are never divided.
const MIN_FOLD: f32 = 900.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LNode {
    pub w: f32,
    pub h: f32,
    /// Cluster the node belongs to.
    pub group: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Algo {
    #[default]
    Layered,
    Force,
    Grid,
}

impl Algo {
    pub const ALL: [Algo; 3] = [Algo::Layered, Algo::Force, Algo::Grid];
    pub fn label(self) -> &'static str {
        match self {
            Algo::Layered => tr("Layered"),
            Algo::Force => tr("Force-directed"),
            Algo::Grid => tr("Grid"),
        }
    }
}

/// Members, local positions and bounding size of one laid-out group.
type GroupLayout = (Vec<usize>, Vec<[f32; 2]>, [f32; 2]);

/// Lay out every node. `edges` are (from, to) node indices. When `clusters`
/// is true nodes are laid out per group and the groups are packed next to
/// each other with room for a cluster rectangle around each.
/// Returns the top-left position of every node.
pub fn layout(nodes: &[LNode], edges: &[(usize, usize)], algo: Algo, clusters: bool) -> Vec<[f32; 2]> {
    let n = nodes.len();
    if n == 0 {
        return Vec::new();
    }
    let group_of = |i: usize| if clusters { nodes[i].group } else { 0 };
    let mut groups: Vec<usize> = (0..n).map(group_of).collect();
    groups.sort_unstable();
    groups.dedup();

    let mut local: Vec<GroupLayout> = Vec::new();
    for g in &groups {
        let members: Vec<usize> = (0..n).filter(|&i| group_of(i) == *g).collect();
        let index: HashMap<usize, usize> = members.iter().enumerate().map(|(k, &i)| (i, k)).collect();
        let sizes: Vec<[f32; 2]> = members.iter().map(|&i| [nodes[i].w, nodes[i].h]).collect();
        let ledges: Vec<(usize, usize)> = edges.iter().filter_map(|&(a, b)| Some((*index.get(&a)?, *index.get(&b)?))).collect();
        let pos = layout_group(&sizes, &ledges, algo);
        let (mut w, mut h) = (0.0f32, 0.0f32);
        for (p, s) in pos.iter().zip(&sizes) {
            w = w.max(p[0] + s[0]);
            h = h.max(p[1] + s[1]);
        }
        local.push((members, pos, [w, h]));
    }

    let mut out = vec![[0.0f32; 2]; n];
    if !clusters {
        let (members, pos, _) = &local[0];
        for (m, p) in members.iter().zip(pos) {
            out[*m] = *p;
        }
        return out;
    }

    // Shelf packing of the cluster boxes.
    let boxes: Vec<[f32; 2]> = local.iter().map(|(_, _, s)| [s[0] + 2.0 * CLUSTER_PAD, s[1] + 2.0 * CLUSTER_PAD + CLUSTER_LABEL]).collect();
    let area: f32 = boxes.iter().map(|b| b[0] * b[1]).sum();
    let widest = boxes.iter().map(|b| b[0]).fold(0.0, f32::max);
    let target = (area.sqrt() * 1.5).max(widest);
    let (mut x, mut y, mut row_h) = (0.0f32, 0.0f32, 0.0f32);
    for ((members, pos, _), b) in local.iter().zip(&boxes) {
        if x > 0.0 && x + b[0] > target {
            x = 0.0;
            y += row_h + CLUSTER_GAP;
            row_h = 0.0;
        }
        for (m, p) in members.iter().zip(pos) {
            out[*m] = [x + CLUSTER_PAD + p[0], y + CLUSTER_PAD + CLUSTER_LABEL + p[1]];
        }
        x += b[0] + CLUSTER_GAP;
        row_h = row_h.max(b[1]);
    }
    out
}

/// Bounding rectangle `[x, y, w, h]` of every group, with padding and room
/// for the label. Returned in group order (ascending group id).
pub fn cluster_rects(nodes: &[LNode], pos: &[[f32; 2]]) -> Vec<(usize, [f32; 4])> {
    let groups: BTreeSet<usize> = nodes.iter().map(|n| n.group).collect();
    groups
        .into_iter()
        .map(|g| {
            let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
            for (n, p) in nodes.iter().zip(pos) {
                if n.group == g {
                    x0 = x0.min(p[0]);
                    y0 = y0.min(p[1]);
                    x1 = x1.max(p[0] + n.w);
                    y1 = y1.max(p[1] + n.h);
                }
            }
            (
                g,
                [
                    x0 - CLUSTER_PAD,
                    y0 - CLUSTER_PAD - CLUSTER_LABEL,
                    x1 - x0 + 2.0 * CLUSTER_PAD,
                    y1 - y0 + 2.0 * CLUSTER_PAD + CLUSTER_LABEL,
                ],
            )
        })
        .collect()
}

/// Layout of one group: connected nodes with the chosen algorithm, nodes
/// without any relation in a grid below them. Positions are normalised so the
/// top-left corner of the bounding box is the origin.
fn layout_group(sizes: &[[f32; 2]], edges: &[(usize, usize)], algo: Algo) -> Vec<[f32; 2]> {
    let n = sizes.len();
    if algo == Algo::Grid {
        return grid_place(sizes);
    }
    let mut edges: Vec<(usize, usize)> = edges.iter().copied().filter(|(a, b)| a != b).collect();
    edges.sort_unstable();
    edges.dedup();
    let mut connected = vec![false; n];
    for &(a, b) in &edges {
        connected[a] = true;
        connected[b] = true;
    }
    let conn_idx: Vec<usize> = (0..n).filter(|&i| connected[i]).collect();
    let iso_idx: Vec<usize> = (0..n).filter(|&i| !connected[i]).collect();
    let mut out = vec![[0.0f32; 2]; n];

    let mut bottom = 0.0f32;
    if !conn_idx.is_empty() {
        let remap: HashMap<usize, usize> = conn_idx.iter().enumerate().map(|(k, &i)| (i, k)).collect();
        let csizes: Vec<[f32; 2]> = conn_idx.iter().map(|&i| sizes[i]).collect();
        let cedges: Vec<(usize, usize)> = edges.iter().map(|(a, b)| (remap[a], remap[b])).collect();
        let mut pos = match algo {
            Algo::Force => force(&csizes, &cedges),
            _ => layered(&csizes, &cedges),
        };
        normalise(&csizes, &mut pos);
        for (k, &i) in conn_idx.iter().enumerate() {
            out[i] = pos[k];
            bottom = bottom.max(pos[k][1] + csizes[k][1]);
        }
    }
    if !iso_idx.is_empty() {
        let isizes: Vec<[f32; 2]> = iso_idx.iter().map(|&i| sizes[i]).collect();
        let width = conn_idx.iter().map(|&i| out[i][0] + sizes[i][0]).fold(0.0, f32::max);
        let pos = grid_within(&isizes, width);
        let dy = if conn_idx.is_empty() { 0.0 } else { bottom + GAP_Y * 2.0 };
        for (k, &i) in iso_idx.iter().enumerate() {
            out[i] = [pos[k][0], pos[k][1] + dy];
        }
    }
    out
}

fn normalise(sizes: &[[f32; 2]], pos: &mut [[f32; 2]]) {
    let _ = sizes;
    let min_x = pos.iter().map(|p| p[0]).fold(f32::MAX, f32::min);
    let min_y = pos.iter().map(|p| p[1]).fold(f32::MAX, f32::min);
    for p in pos {
        p[0] -= min_x;
        p[1] -= min_y;
    }
}

/// Rows and columns of aligned cells, about as wide as a window is.
pub fn grid_place(sizes: &[[f32; 2]]) -> Vec<[f32; 2]> {
    grid_within(sizes, 0.0)
}

/// Like [`grid_place`], but using all of `width` when that is wider.
fn grid_within(sizes: &[[f32; 2]], width: f32) -> Vec<[f32; 2]> {
    let n = sizes.len();
    if n == 0 {
        return Vec::new();
    }
    let area: f32 = sizes.iter().map(|s| (s[0] + GAP_X * 0.5) * (s[1] + GAP_Y)).sum();
    let widest = sizes.iter().map(|s| s[0]).fold(0.0, f32::max) + GAP_X * 0.5;
    let target = width.max((area * ASPECT).sqrt());
    let cols = ((target / widest).round() as usize).clamp(1, n);
    grid_columns(sizes, cols)
}

fn grid_columns(sizes: &[[f32; 2]], cols: usize) -> Vec<[f32; 2]> {
    let n = sizes.len();
    let rows = n.div_ceil(cols);
    let mut col_w = vec![0.0f32; cols];
    let mut row_h = vec![0.0f32; rows];
    for (i, s) in sizes.iter().enumerate() {
        col_w[i % cols] = col_w[i % cols].max(s[0]);
        row_h[i / cols] = row_h[i / cols].max(s[1]);
    }
    let mut xs = vec![0.0f32; cols];
    for c in 1..cols {
        xs[c] = xs[c - 1] + col_w[c - 1] + GAP_X * 0.5;
    }
    let mut ys = vec![0.0f32; rows];
    for r in 1..rows {
        ys[r] = ys[r - 1] + row_h[r - 1] + GAP_Y;
    }
    (0..n).map(|i| [xs[i % cols], ys[i / cols]]).collect()
}

// ---------------------------------------------------------------------------
// Layered layout
// ---------------------------------------------------------------------------

/// Reverse the edges that close a cycle (found by a depth-first search in
/// index order) and drop duplicates, so the result is a DAG.
pub fn remove_cycles(n: usize, edges: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    for &(a, b) in edges {
        if a != b {
            adj[a].push(b);
        }
    }
    for l in &mut adj {
        l.sort_unstable();
        l.dedup();
    }
    // 0 = unvisited, 1 = on stack, 2 = done
    let mut state = vec![0u8; n];
    let mut reversed: BTreeSet<(usize, usize)> = BTreeSet::new();
    for root in 0..n {
        if state[root] != 0 {
            continue;
        }
        let mut stack: Vec<(usize, usize)> = vec![(root, 0)];
        state[root] = 1;
        while let Some(top) = stack.last_mut() {
            let v = top.0;
            if top.1 < adj[v].len() {
                let w = adj[v][top.1];
                top.1 += 1;
                match state[w] {
                    0 => {
                        state[w] = 1;
                        stack.push((w, 0));
                    }
                    1 => {
                        reversed.insert((v, w));
                    }
                    _ => {}
                }
            } else {
                state[v] = 2;
                stack.pop();
            }
        }
    }
    let mut out: BTreeSet<(usize, usize)> = BTreeSet::new();
    for (a, l) in adj.iter().enumerate() {
        for &b in l {
            if reversed.contains(&(a, b)) {
                out.insert((b, a));
            } else {
                out.insert((a, b));
            }
        }
    }
    // A reversed edge may coincide with an existing opposite edge; keep the
    // result acyclic by dropping 2-cycles that could remain.
    out.into_iter().collect()
}

/// Longest-path layering of a DAG: every node is one layer after its latest
/// predecessor.
pub fn longest_path_layers(n: usize, dag: &[(usize, usize)]) -> Vec<usize> {
    let mut indeg = vec![0usize; n];
    let mut succ: Vec<Vec<usize>> = vec![Vec::new(); n];
    for &(a, b) in dag {
        succ[a].push(b);
        indeg[b] += 1;
    }
    let mut layer = vec![0usize; n];
    let mut ready: Vec<usize> = (0..n).filter(|&i| indeg[i] == 0).collect();
    let mut head = 0;
    while head < ready.len() {
        let v = ready[head];
        head += 1;
        for &w in &succ[v] {
            layer[w] = layer[w].max(layer[v] + 1);
            indeg[w] -= 1;
            if indeg[w] == 0 {
                ready.push(w);
            }
        }
    }
    layer
}

/// Sugiyama-style layered layout, layers left to right.
pub fn layered(sizes: &[[f32; 2]], edges: &[(usize, usize)]) -> Vec<[f32; 2]> {
    let n = sizes.len();
    let dag = remove_cycles(n, edges);
    // 2-cycles (a->b and b->a) are acyclic after reversal only if deduped.
    let dag = {
        let set: BTreeSet<(usize, usize)> = dag.iter().copied().collect();
        set.into_iter().collect::<Vec<_>>()
    };
    let layer = longest_path_layers(n, &dag);
    let nlayers = layer.iter().copied().max().unwrap_or(0) + 1;
    let mut layers: Vec<Vec<usize>> = vec![Vec::new(); nlayers];
    for v in 0..n {
        layers[layer[v]].push(v);
    }
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut succs: Vec<Vec<usize>> = vec![Vec::new(); n];
    for &(a, b) in &dag {
        succs[a].push(b);
        preds[b].push(a);
    }

    // Crossing reduction: barycentre sweeps down and up.
    let mut order = vec![0.0f32; n];
    let refresh = |layers: &Vec<Vec<usize>>, order: &mut Vec<f32>| {
        for l in layers {
            let d = (l.len().max(2) - 1) as f32;
            for (k, &v) in l.iter().enumerate() {
                order[v] = k as f32 / d;
            }
        }
    };
    refresh(&layers, &mut order);
    for _ in 0..8 {
        for down in [true, false] {
            let idx: Vec<usize> = if down { (1..nlayers).collect() } else { (0..nlayers.saturating_sub(1)).rev().collect() };
            for li in idx {
                let nb = if down { &preds } else { &succs };
                let mut keyed: Vec<(f32, usize, usize)> = layers[li]
                    .iter()
                    .enumerate()
                    .map(|(k, &v)| {
                        let bary =
                            if nb[v].is_empty() { order[v] } else { nb[v].iter().map(|&u| order[u]).sum::<f32>() / nb[v].len() as f32 };
                        (bary, k, v)
                    })
                    .collect();
                keyed.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal).then(a.1.cmp(&b.1)));
                layers[li] = keyed.into_iter().map(|(_, _, v)| v).collect();
                refresh(&layers, &mut order);
            }
        }
    }

    // A database with many tables in one layer would give a tall, thin
    // strip: divide such layers into columns next to each other.
    let area: f32 = sizes.iter().map(|s| (s[0] + GAP_X) * (s[1] + GAP_Y)).sum();
    let tallest = sizes.iter().map(|s| s[1]).fold(0.0, f32::max);
    let fold = (area / ASPECT).sqrt().max(tallest).max(MIN_FOLD);
    let layers: Vec<Vec<usize>> = layers.into_iter().flat_map(|l| divide(l, sizes, fold)).collect();
    let nlayers = layers.len();

    // Coordinates: x by layer, y stacked then relaxed towards neighbours.
    let mut pos = vec![[0.0f32; 2]; n];
    let mut x = 0.0f32;
    let mut heights = Vec::with_capacity(nlayers);
    for l in &layers {
        let w = l.iter().map(|&v| sizes[v][0]).fold(0.0, f32::max);
        let mut y = 0.0;
        for &v in l {
            pos[v] = [x, y];
            y += sizes[v][1] + GAP_Y;
        }
        heights.push((y - GAP_Y).max(0.0));
        x += w + GAP_X;
    }
    let max_h = heights.iter().copied().fold(0.0, f32::max);
    for (l, h) in layers.iter().zip(&heights) {
        let off = (max_h - h) / 2.0;
        for &v in l {
            pos[v][1] += off;
        }
    }
    let limit = max_h.max(fold);
    let center = |pos: &Vec<[f32; 2]>, v: usize| pos[v][1] + sizes[v][1] / 2.0;
    for _ in 0..6 {
        for down in [true, false] {
            let idx: Vec<usize> = if down { (0..nlayers).collect() } else { (0..nlayers).rev().collect() };
            for li in idx {
                let l = &layers[li];
                let desired: Vec<f32> = l
                    .iter()
                    .map(|&v| {
                        let nb: Vec<usize> = preds[v].iter().chain(succs[v].iter()).copied().collect();
                        if nb.is_empty() {
                            center(&pos, v)
                        } else {
                            nb.iter().map(|&u| center(&pos, u)).sum::<f32>() / nb.len() as f32
                        }
                    })
                    .collect();
                // desired top positions
                let mut want: Vec<f32> = l.iter().zip(&desired).map(|(&v, d)| d - sizes[v][1] / 2.0).collect();
                let place = |want: &mut Vec<f32>| {
                    let mut top = 0.0f32;
                    for (k, &v) in l.iter().enumerate() {
                        want[k] = want[k].max(top);
                        top = want[k] + sizes[v][1] + GAP_Y;
                    }
                    // Not past the bottom of the tallest column either.
                    let mut bottom = limit;
                    for (k, &v) in l.iter().enumerate().rev() {
                        want[k] = want[k].min(bottom - sizes[v][1]);
                        bottom = want[k] - GAP_Y;
                    }
                };
                place(&mut want);
                // Shift the block towards the desired centres, keep order.
                let shift: f32 =
                    l.iter().enumerate().map(|(k, &v)| desired[k] - (want[k] + sizes[v][1] / 2.0)).sum::<f32>() / l.len().max(1) as f32;
                for w in want.iter_mut() {
                    *w += shift;
                }
                place(&mut want);
                for (k, &v) in l.iter().enumerate() {
                    pos[v][1] = want[k];
                }
            }
        }
    }
    pos
}

/// Divide a layer higher than `max` into columns of about the same height.
fn divide(layer: Vec<usize>, sizes: &[[f32; 2]], max: f32) -> Vec<Vec<usize>> {
    let height = |l: &[usize]| l.iter().map(|&v| sizes[v][1] + GAP_Y).sum::<f32>();
    let total = height(&layer);
    let parts = (total / max).ceil().max(1.0);
    let mut out: Vec<Vec<usize>> = vec![Vec::new()];
    for v in layer {
        let last = out.last_mut().unwrap();
        if !last.is_empty() && height(last) + (sizes[v][1] + GAP_Y) / 2.0 > total / parts {
            out.push(vec![v]);
        } else {
            last.push(v);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Force-directed layout
// ---------------------------------------------------------------------------

/// Fruchterman-Reingold with a deterministic start on a circle, followed by
/// an overlap-removal pass.
pub fn force(sizes: &[[f32; 2]], edges: &[(usize, usize)]) -> Vec<[f32; 2]> {
    let n = sizes.len();
    if n == 0 {
        return Vec::new();
    }
    let avg_w = sizes.iter().map(|s| s[0]).sum::<f32>() / n as f32;
    let avg_h = sizes.iter().map(|s| s[1]).sum::<f32>() / n as f32;
    let k = ((avg_w + GAP_X) * (avg_h + GAP_Y)).sqrt();
    let radius = k * (n as f32).sqrt();
    let mut c: Vec<[f32; 2]> = (0..n)
        .map(|i| {
            let a = i as f32 / n as f32 * std::f32::consts::TAU;
            [radius * a.cos(), radius * a.sin()]
        })
        .collect();
    let iters = 300;
    let mut temp = radius * 0.2;
    for it in 0..iters {
        let mut disp = vec![[0.0f32; 2]; n];
        for i in 0..n {
            for j in (i + 1)..n {
                let mut dx = c[i][0] - c[j][0];
                let mut dy = c[i][1] - c[j][1];
                let mut d2 = dx * dx + dy * dy;
                if d2 < 1e-4 {
                    // Coincident: nudge deterministically.
                    dx = 0.01 * (i as f32 + 1.0);
                    dy = 0.01 * (j as f32 + 1.0);
                    d2 = dx * dx + dy * dy;
                }
                let d = d2.sqrt();
                let f = k * k / d;
                let (fx, fy) = (dx / d * f, dy / d * f);
                disp[i][0] += fx;
                disp[i][1] += fy;
                disp[j][0] -= fx;
                disp[j][1] -= fy;
            }
        }
        for &(a, b) in edges {
            if a == b {
                continue;
            }
            let dx = c[a][0] - c[b][0];
            let dy = c[a][1] - c[b][1];
            let d = (dx * dx + dy * dy).sqrt().max(1e-3);
            let f = d * d / k;
            let (fx, fy) = (dx / d * f, dy / d * f);
            disp[a][0] -= fx;
            disp[a][1] -= fy;
            disp[b][0] += fx;
            disp[b][1] += fy;
        }
        // Drawn to the middle, or parts without a relation between them would
        // push each other away without end.
        for i in 0..n {
            disp[i][0] -= c[i][0] * GRAVITY / ASPECT;
            disp[i][1] -= c[i][1] * GRAVITY;
            let d = (disp[i][0] * disp[i][0] + disp[i][1] * disp[i][1]).sqrt().max(1e-3);
            let m = d.min(temp);
            c[i][0] += disp[i][0] / d * m;
            c[i][1] += disp[i][1] / d * m;
        }
        temp = radius * 0.2 * (1.0 - (it + 1) as f32 / iters as f32).max(0.02);
    }
    let mut pos: Vec<[f32; 2]> = (0..n).map(|i| [c[i][0] - sizes[i][0] / 2.0, c[i][1] - sizes[i][1] / 2.0]).collect();
    separate_overlaps(sizes, &mut pos);
    pos
}

fn overlaps(a: ([f32; 2], [f32; 2]), b: ([f32; 2], [f32; 2]), gap: f32) -> bool {
    a.0[0] < b.0[0] + b.1[0] + gap && b.0[0] < a.0[0] + a.1[0] + gap && a.0[1] < b.0[1] + b.1[1] + gap && b.0[1] < a.0[1] + a.1[1] + gap
}

/// True when any two nodes overlap (used by tests and as a safety net).
pub fn has_overlap(sizes: &[[f32; 2]], pos: &[[f32; 2]]) -> bool {
    for i in 0..sizes.len() {
        for j in (i + 1)..sizes.len() {
            if overlaps((pos[i], sizes[i]), (pos[j], sizes[j]), 0.0) {
                return true;
            }
        }
    }
    false
}

/// Push overlapping rectangles apart along the axis of least penetration.
/// Falls back to a grid when the iteration does not converge.
pub fn separate_overlaps(sizes: &[[f32; 2]], pos: &mut Vec<[f32; 2]>) {
    let n = sizes.len();
    let gap = 24.0;
    for _ in 0..600 {
        let mut moved = false;
        for i in 0..n {
            for j in (i + 1)..n {
                if !overlaps((pos[i], sizes[i]), (pos[j], sizes[j]), gap) {
                    continue;
                }
                moved = true;
                let cx = (pos[i][0] + sizes[i][0] / 2.0) - (pos[j][0] + sizes[j][0] / 2.0);
                let cy = (pos[i][1] + sizes[i][1] / 2.0) - (pos[j][1] + sizes[j][1] / 2.0);
                let px = (sizes[i][0] + sizes[j][0]) / 2.0 + gap - cx.abs();
                let py = (sizes[i][1] + sizes[j][1]) / 2.0 + gap - cy.abs();
                if px < py {
                    let s = if cx >= 0.0 { 1.0 } else { -1.0 };
                    pos[i][0] += s * (px / 2.0 + 0.5);
                    pos[j][0] -= s * (px / 2.0 + 0.5);
                } else {
                    let s = if cy >= 0.0 { 1.0 } else { -1.0 };
                    pos[i][1] += s * (py / 2.0 + 0.5);
                    pos[j][1] -= s * (py / 2.0 + 0.5);
                }
            }
        }
        if !moved {
            return;
        }
    }
    if has_overlap(sizes, pos) {
        *pos = grid_place(sizes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nodes(n: usize) -> Vec<LNode> {
        (0..n).map(|i| LNode { w: 140.0 + (i % 3) as f32 * 30.0, h: 60.0 + (i % 4) as f32 * 25.0, group: 0 }).collect()
    }

    fn sizes(ns: &[LNode]) -> Vec<[f32; 2]> {
        ns.iter().map(|n| [n.w, n.h]).collect()
    }

    fn sample_edges() -> Vec<(usize, usize)> {
        vec![(0, 1), (0, 2), (1, 3), (2, 3), (3, 4), (5, 4), (6, 0), (4, 6)]
    }

    #[test]
    fn cycles_are_removed() {
        let dag = remove_cycles(3, &[(0, 1), (1, 2), (2, 0)]);
        let layers = longest_path_layers(3, &dag);
        // Every edge goes to a strictly later layer.
        for (a, b) in dag {
            assert!(layers[a] < layers[b]);
        }
    }

    #[test]
    fn two_cycle_and_self_loop() {
        let dag = remove_cycles(2, &[(0, 1), (1, 0), (0, 0)]);
        assert_eq!(dag, vec![(0, 1)]);
    }

    #[test]
    fn longest_path() {
        let l = longest_path_layers(4, &[(0, 1), (1, 2), (0, 2), (0, 3)]);
        assert_eq!(l, vec![0, 1, 2, 1]);
    }

    #[test]
    fn layered_chain_is_left_to_right() {
        let ns = nodes(4);
        let pos = layered(&sizes(&ns), &[(0, 1), (1, 2), (2, 3)]);
        for i in 0..3 {
            assert!(pos[i][0] + ns[i].w < pos[i + 1][0]);
        }
    }

    #[test]
    fn all_algorithms_do_not_overlap_and_are_deterministic() {
        let ns = nodes(12);
        let mut edges = sample_edges();
        edges.push((7, 8));
        edges.push((9, 7));
        for algo in Algo::ALL {
            for clusters in [false, true] {
                let a = layout(&ns, &edges, algo, clusters);
                let b = layout(&ns, &edges, algo, clusters);
                assert_eq!(a, b, "{algo:?} must be deterministic");
                assert!(!has_overlap(&sizes(&ns), &a), "{algo:?} overlaps (clusters {clusters})");
                assert!(a.iter().all(|p| p[0].is_finite() && p[1].is_finite()));
            }
        }
    }

    #[test]
    fn isolated_nodes_go_below_connected_ones() {
        let ns = nodes(6);
        let pos = layout(&ns, &[(0, 1), (1, 2)], Algo::Layered, false);
        let connected_bottom = (0..3).map(|i| pos[i][1] + ns[i].h).fold(0.0, f32::max);
        for p in &pos[3..] {
            assert!(p[1] >= connected_bottom);
        }
    }

    /// 55 tables, most of them pointing at a few, like a real database.
    #[test]
    fn large_diagrams_are_about_as_wide_as_a_window() {
        let ns: Vec<LNode> =
            (0..55).map(|i| LNode { w: 200.0 + (i % 5) as f32 * 40.0, h: 150.0 + (i % 7) as f32 * 60.0, group: 0 }).collect();
        let mut edges: Vec<(usize, usize)> = (8..44).map(|i| (i, i % 8)).collect();
        edges.extend((20..44).map(|i| (i, 8 + i % 9)));
        for algo in Algo::ALL {
            let pos = layout(&ns, &edges, algo, true);
            assert!(!has_overlap(&sizes(&ns), &pos), "{algo:?}");
            let w = pos.iter().zip(&ns).map(|(p, n)| p[0] + n.w).fold(0.0, f32::max);
            let h = pos.iter().zip(&ns).map(|(p, n)| p[1] + n.h).fold(0.0, f32::max);
            assert!((0.7..4.0).contains(&(w / h)), "{algo:?}: {w} x {h}");
            let tables: f32 = ns.iter().map(|n| n.w * n.h).sum();
            assert!(w * h < tables * 6.0, "{algo:?} spreads the tables over {w} x {h}");
        }
    }

    #[test]
    fn grid_is_aligned() {
        let ns = nodes(7);
        let pos = grid_place(&sizes(&ns));
        assert!(!has_overlap(&sizes(&ns), &pos));
        assert_eq!(pos[0], [0.0, 0.0]);
        assert_eq!(pos[0][1], pos[1][1]);
    }

    #[test]
    fn clusters_do_not_overlap() {
        let mut ns = nodes(9);
        for (i, n) in ns.iter_mut().enumerate() {
            n.group = i % 3;
        }
        let edges = vec![(0, 3), (3, 6), (1, 4), (2, 5), (0, 1)];
        let pos = layout(&ns, &edges, Algo::Layered, true);
        assert!(!has_overlap(&sizes(&ns), &pos));
        let rects = cluster_rects(&ns, &pos);
        assert_eq!(rects.len(), 3);
        for i in 0..rects.len() {
            for j in (i + 1)..rects.len() {
                let (a, b) = (rects[i].1, rects[j].1);
                let ov = a[0] < b[0] + b[2] && b[0] < a[0] + a[2] && a[1] < b[1] + b[3] && b[1] < a[1] + a[3];
                assert!(!ov, "clusters {i} and {j} overlap");
            }
        }
        // Every node lies inside its own cluster rectangle.
        for (n, p) in ns.iter().zip(&pos) {
            let r = rects.iter().find(|(g, _)| *g == n.group).unwrap().1;
            assert!(p[0] >= r[0] && p[1] >= r[1] && p[0] + n.w <= r[0] + r[2] && p[1] + n.h <= r[1] + r[3]);
        }
    }

    #[test]
    fn empty_and_single() {
        assert!(layout(&[], &[], Algo::Layered, true).is_empty());
        let one = layout(&nodes(1), &[], Algo::Force, false);
        assert_eq!(one.len(), 1);
    }

    #[test]
    fn separate_overlaps_resolves_stacked_nodes() {
        let sz = vec![[100.0, 50.0]; 5];
        let mut pos = vec![[0.0, 0.0]; 5];
        separate_overlaps(&sz, &mut pos);
        assert!(!has_overlap(&sz, &pos));
    }
}

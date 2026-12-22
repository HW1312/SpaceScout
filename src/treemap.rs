use crate::analysis::Category;
use crate::tree::{NONE, Tree};
use eframe::egui::{Color32, Rect, pos2, vec2};

#[derive(Clone, Copy, PartialEq)]
pub enum ColorMode {
    Type,
    Age,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    /// Directory drawn as a frame with its children inside.
    Frame,
    /// File, or a directory too small to subdivide.
    Leaf,
    /// Everything in `node` too small to draw individually.
    Rest,
}

pub struct Cell {
    pub rect: Rect,
    pub node: u32,
    pub kind: Kind,
    pub color: Color32,
}

const MAX_CELLS: usize = 60_000;
const MAX_DEPTH: u32 = 14;
/// Items below this many square pixels are merged into the "rest" cell.
const MIN_AREA: f64 = 4.0;

/// Cells come out in pre-order, so the last cell containing a point is the deepest one.
pub fn build(tree: &Tree, root: u32, rect: Rect, mode: ColorMode, now: i64) -> Vec<Cell> {
    let mut out = Vec::new();
    layout(tree, root, rect, 0, mode, now, &mut out);
    out
}

fn layout(tree: &Tree, node: u32, rect: Rect, depth: u32, mode: ColorMode, now: i64, out: &mut Vec<Cell>) {
    let total = tree.get(node).size;
    if total == 0 || rect.width() < 1.0 || rect.height() < 1.0 {
        return;
    }
    let px_per_byte = (rect.width() * rect.height()) as f64 / total as f64;

    let mut items: Vec<(f64, u32)> = Vec::new();
    let mut shown = 0u64;
    for c in tree.children(node) {
        let size = tree.get(c).size;
        if size as f64 * px_per_byte >= MIN_AREA {
            items.push((size as f64, c));
            shown += size;
        }
    }
    let rest = total.saturating_sub(shown);
    if rest as f64 * px_per_byte >= 1.0 {
        items.push((rest as f64, NONE));
    }
    items.sort_unstable_by(|a, b| b.0.total_cmp(&a.0));

    let sizes: Vec<f64> = items.iter().map(|i| i.0).collect();
    let rects = squarify(&sizes, rect);

    for (&(_, id), r) in items.iter().zip(rects) {
        if out.len() >= MAX_CELLS {
            return;
        }
        if id == NONE {
            out.push(Cell { rect: r, node, kind: Kind::Rest, color: Color32::from_gray(70) });
            continue;
        }
        let n = tree.get(id);
        if n.is_dir() {
            let pad = if r.width() > 14.0 && r.height() > 14.0 { 2.0 } else { 0.0 };
            let inner = r.shrink(pad);
            if depth < MAX_DEPTH && n.has_children() && inner.width() > 6.0 && inner.height() > 6.0 {
                out.push(Cell { rect: r, node: id, kind: Kind::Frame, color: frame_color(depth) });
                layout(tree, id, inner, depth + 1, mode, now, out);
            } else {
                let color = match mode {
                    ColorMode::Type => Color32::from_gray(90),
                    ColorMode::Age => age_color(n.modified, now),
                };
                out.push(Cell { rect: r, node: id, kind: Kind::Leaf, color });
            }
        } else {
            let color = match mode {
                ColorMode::Type => Category::of_name(&n.name).color(),
                ColorMode::Age => age_color(n.modified, now),
            };
            out.push(Cell { rect: r, node: id, kind: Kind::Leaf, color });
        }
    }
}

fn frame_color(depth: u32) -> Color32 {
    let g = 30 + (depth.min(8) * 6) as u8;
    Color32::from_gray(g)
}

/// Green for recently changed, through yellow, to red for untouched for years.
pub fn age_color(modified: i64, now: i64) -> Color32 {
    let days = ((now - modified) as f32 / 86_400.0).max(1.0);
    // log scale: 1 day -> 0, ~5 years -> 1
    let t = (days.ln() / (1825f32).ln()).clamp(0.0, 1.0);
    let (r, g) = if t < 0.5 {
        (60.0 + 380.0 * t, 190.0)
    } else {
        (250.0, 190.0 - 260.0 * (t - 0.5))
    };
    Color32::from_rgb(r.min(250.0) as u8, g.max(60.0) as u8, 70)
}

/// Squarified treemap (Bruls, Huizing, van Wijk). `sizes` should be sorted descending.
pub fn squarify(sizes: &[f64], rect: Rect) -> Vec<Rect> {
    let mut out = Vec::with_capacity(sizes.len());
    let total: f64 = sizes.iter().sum();
    if total <= 0.0 {
        return out;
    }
    let scale = (rect.width() * rect.height()) as f64 / total;
    let mut r = rect;
    let mut i = 0;
    while i < sizes.len() {
        let side = r.width().min(r.height()) as f64;
        let first = sizes[i] * scale;
        let mut row_sum = first;
        let mut worst = worst_ratio(first, first, row_sum, side);
        let mut j = i + 1;
        while j < sizes.len() {
            let s = sizes[j] * scale;
            let w = worst_ratio(first, s, row_sum + s, side);
            if w > worst {
                break;
            }
            worst = w;
            row_sum += s;
            j += 1;
        }

        let thickness = if side > 0.0 { (row_sum / side) as f32 } else { 0.0 };
        let mut offset = 0.0f32;
        for &s in &sizes[i..j] {
            let len = if thickness > 0.0 { (s * scale) as f32 / thickness } else { 0.0 };
            if r.width() >= r.height() {
                out.push(Rect::from_min_size(pos2(r.left(), r.top() + offset), vec2(thickness, len)));
            } else {
                out.push(Rect::from_min_size(pos2(r.left() + offset, r.top()), vec2(len, thickness)));
            }
            offset += len;
        }
        if r.width() >= r.height() {
            r.min.x += thickness;
        } else {
            r.min.y += thickness;
        }
        i = j;
    }
    out
}

fn worst_ratio(max: f64, min: f64, sum: f64, side: f64) -> f64 {
    let s2 = sum * sum;
    let w2 = side * side;
    f64::max(w2 * max / s2, s2 / (w2 * min))
}

//! A clip's masks drawn into one alpha picture, as large as its picture (at most
//! [`MAX_SIDE`] on the long side): each shape filled in its turned box, feathered, inverted,
//! faded and joined to the ones before (added, subtracted or intersected). The compositor
//! multiplies the picture's alpha by it.

use tiny_skia::{FillRule, Paint, PathBuilder, Pixmap, Transform as Tx};

use crate::sequence::{Mask, MaskMode, MaskShape};

/// The longest side a mask is drawn at (it's stretched over the picture; soft edges hide it).
pub const MAX_SIDE: u32 = 1024;

/// Masks drawn: one byte of coverage a pixel, row by row.
#[derive(Debug, Clone, PartialEq)]
pub struct MaskImage {
    pub alpha: Vec<u8>,
    pub size: (u32, u32),
    /// What it was drawn from (the same masks give the same number).
    pub id: u64,
}

/// The size masks on a `picture`-sized picture are drawn at.
pub fn size_for(picture: (u32, u32)) -> (u32, u32) {
    let (w, h) = (picture.0.max(1), picture.1.max(1));
    let k = (MAX_SIDE as f32 / w.max(h) as f32).min(1.0);
    (((w as f32 * k).round() as u32).max(1), ((h as f32 * k).round() as u32).max(1))
}

/// A number for `masks` on a `picture`-sized picture: the same for the same masks.
pub fn id_of(masks: &[Mask], picture: (u32, u32)) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    size_for(picture).hash(&mut h);
    serde_json::to_string(masks).unwrap_or_default().hash(&mut h);
    h.finish()
}

/// `masks` drawn for a `picture`-sized picture; `None` without masks.
pub fn draw(masks: &[Mask], picture: (u32, u32)) -> Option<MaskImage> {
    let first = masks.first()?;
    let (w, h) = size_for(picture);
    let n = (w * h) as usize;
    // a first mask that takes away starts from everything shown
    let mut out = vec![if first.mode == MaskMode::Subtract { 1.0f32 } else { 0.0 }; n];
    let short = w.min(h) as f32;
    for m in masks {
        let a = coverage(m, (w, h), short);
        for (o, v) in out.iter_mut().zip(a) {
            let v = if m.invert { 1.0 - v } else { v } * m.opacity.clamp(0.0, 1.0);
            *o = match m.mode {
                MaskMode::Add => o.max(v),
                MaskMode::Subtract => *o * (1.0 - v),
                MaskMode::Intersect => o.min(v),
            };
        }
    }
    Some(MaskImage {
        alpha: out.iter().map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8).collect(),
        size: (w, h),
        id: id_of(masks, picture),
    })
}

/// One mask's coverage (0..1 a pixel), feathered.
fn coverage(m: &Mask, (w, h): (u32, u32), short: f32) -> Vec<f32> {
    let n = (w * h) as usize;
    let Some(mut pixmap) = Pixmap::new(w, h) else { return vec![0.0; n] };
    let (bw, bh) = (m.w.abs() * w as f32, m.h.abs() * h as f32);
    let (cx, cy) = (m.x * w as f32, m.y * h as f32);
    let path = match &m.shape {
        MaskShape::Rectangle { radius } => {
            let r = radius.clamp(0.0, 0.5) * bw.min(bh);
            rounded_rect(bw, bh, r)
        }
        MaskShape::Ellipse => {
            tiny_skia::Rect::from_xywh(0.0, 0.0, bw.max(0.01), bh.max(0.01)).and_then(PathBuilder::from_oval)
        }
        MaskShape::Path { points } => smooth_path(points, bw, bh),
    };
    if let Some(path) = path {
        let mut paint = Paint::default();
        paint.set_color_rgba8(255, 255, 255, 255);
        paint.anti_alias = true;
        // the box's top left at the origin, turned around its centre, put where it is
        let tx = Tx::from_translate(-bw / 2.0, -bh / 2.0).post_rotate(m.rotation).post_translate(cx, cy);
        pixmap.fill_path(&path, &paint, FillRule::Winding, tx, None);
    }
    let mut a: Vec<f32> = pixmap.data().as_chunks::<4>().0.iter().map(|p| p[3] as f32 / 255.0).collect();
    let radius = (m.feather.max(0.0) * short / 2.0).round() as usize;
    if radius > 0 {
        // three box blurs: close to a Gaussian, its width the feather
        for _ in 0..3 {
            blur(&mut a, w as usize, h as usize, radius / 2 + 1);
        }
    }
    a
}

fn rounded_rect(w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    let (w, h) = (w.max(0.01), h.max(0.01));
    if r <= 0.0 {
        return tiny_skia::Rect::from_xywh(0.0, 0.0, w, h).map(PathBuilder::from_rect);
    }
    // a quarter circle's control points: 0.5523 of the radius
    let k = r * 0.552_284_8;
    let mut p = PathBuilder::new();
    p.move_to(r, 0.0);
    p.line_to(w - r, 0.0);
    p.cubic_to(w - r + k, 0.0, w, r - k, w, r);
    p.line_to(w, h - r);
    p.cubic_to(w, h - r + k, w - r + k, h, w - r, h);
    p.line_to(r, h);
    p.cubic_to(r - k, h, 0.0, h - r + k, 0.0, h - r);
    p.line_to(0.0, r);
    p.cubic_to(0.0, r - k, r - k, 0.0, r, 0.0);
    p.close();
    p.finish()
}

/// A closed path through `points` (fractions of a `w`×`h` box), smooth between them
/// (Catmull-Rom, as cubic curves).
fn smooth_path(points: &[(f32, f32)], w: f32, h: f32) -> Option<tiny_skia::Path> {
    if points.len() < 3 {
        return None;
    }
    let pt: Vec<(f32, f32)> = points.iter().map(|(x, y)| (x * w, y * h)).collect();
    let n = pt.len();
    let mut p = PathBuilder::new();
    p.move_to(pt[0].0, pt[0].1);
    for i in 0..n {
        let (p0, p1, p2, p3) = (pt[(i + n - 1) % n], pt[i], pt[(i + 1) % n], pt[(i + 2) % n]);
        let c1 = (p1.0 + (p2.0 - p0.0) / 6.0, p1.1 + (p2.1 - p0.1) / 6.0);
        let c2 = (p2.0 - (p3.0 - p1.0) / 6.0, p2.1 - (p3.1 - p1.1) / 6.0);
        p.cubic_to(c1.0, c1.1, c2.0, c2.1, p2.0, p2.1);
    }
    p.close();
    p.finish()
}

/// A box blur of radius `r`, across then down (edges held).
fn blur(a: &mut [f32], w: usize, h: usize, r: usize) {
    let mut line = Vec::new();
    let run = |get: &dyn Fn(usize) -> f32, len: usize, out: &mut Vec<f32>| {
        out.clear();
        let at = |i: isize| get(i.clamp(0, len as isize - 1) as usize);
        let mut sum: f32 = (-(r as isize)..=r as isize).map(at).sum();
        let n = (2 * r + 1) as f32;
        for i in 0..len as isize {
            out.push(sum / n);
            sum += at(i + r as isize + 1) - at(i - r as isize);
        }
    };
    for y in 0..h {
        let row: Vec<f32> = a[y * w..(y + 1) * w].to_vec();
        run(&|i| row[i], w, &mut line);
        a[y * w..(y + 1) * w].copy_from_slice(&line);
    }
    for x in 0..w {
        let col: Vec<f32> = (0..h).map(|y| a[y * w + x]).collect();
        run(&|i| col[i], h, &mut line);
        for (y, v) in line.iter().enumerate() {
            a[y * w + x] = *v;
        }
    }
}

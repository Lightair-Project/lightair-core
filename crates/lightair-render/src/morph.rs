//! A morph cut (lightair-docs/lightair/docs/plans/transitions.md): the frame before a jump cut
//! flowing into the frame after it, so a talking head's jump smooths. The motion between the
//! two is found once (a dense flow, block matching from coarse to fine), then each frame through
//! it warps both pictures part of the way along it and mixes them.

/// The two frames and the motion from the first to the second.
pub struct Morph {
    a: Vec<u8>,
    b: Vec<u8>,
    size: (u32, u32),
    /// The motion at each cell of a grid `CELL` pixels square (pixels, from `a` to `b`).
    flow: Vec<(f32, f32)>,
    grid: (usize, usize),
}

/// The size of the flow's cells, in the working pictures' pixels.
const CELL: usize = 8;

/// The width the two frames are worked at (narrower ones as they are).
pub const WIDTH: u32 = 960;

impl Morph {
    /// The motion from `a` to `b` (RGBA, `size`, the same for both), worked at [`WIDTH`] wide.
    pub fn study(a: &[u8], b: &[u8], size: (u32, u32)) -> Option<Morph> {
        let (w, h) = (size.0 as usize, size.1 as usize);
        if w < 16 || h < 16 || a.len() < w * h * 4 || b.len() < w * h * 4 {
            return None;
        }
        let k = (WIDTH as f32 / w as f32).min(1.0);
        let ws = (((w as f32 * k) as usize).max(16)) & !1;
        let hs = (((h as f32 * k) as usize).max(16)) & !1;
        let a = scaled(a, (w, h), (ws, hs));
        let b = scaled(b, (w, h), (ws, hs));
        let grid = (ws.div_ceil(CELL), hs.div_ceil(CELL));
        let flow = flow_of(&grey(&a, ws, hs), &grey(&b, ws, hs), (ws, hs), grid);
        Some(Morph { a, b, size: (ws as u32, hs as u32), flow, grid })
    }

    /// The size of its frames.
    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// The frame `k` of the way through (0: the first, 1: the second), RGBA.
    pub fn frame(&self, k: f32) -> Vec<u8> {
        let k = k.clamp(0.0, 1.0);
        let (w, h) = (self.size.0 as usize, self.size.1 as usize);
        let mut out = vec![255u8; w * h * 4];
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).min(8);
        let rows = h.div_ceil(threads);
        std::thread::scope(|s| {
            for (n, chunk) in out.chunks_mut(rows * w * 4).enumerate() {
                s.spawn(move || {
                    for (j, px) in chunk.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                        let (x, y) = ((j % w) as f32, (n * rows + j / w) as f32);
                        let (fx, fy) = self.flow_at(x, y);
                        // what's here now was `k` of the way along its path: back in the first,
                        // ahead in the second
                        let pa = sample(&self.a, w, h, x - k * fx, y - k * fy);
                        let pb = sample(&self.b, w, h, x + (1.0 - k) * fx, y + (1.0 - k) * fy);
                        for c in 0..3 {
                            px[c] = (pa[c] * (1.0 - k) + pb[c] * k).round().clamp(0.0, 255.0) as u8;
                        }
                    }
                });
            }
        });
        out
    }

    /// The motion at a pixel, between the cells' centres.
    fn flow_at(&self, x: f32, y: f32) -> (f32, f32) {
        let (gw, gh) = self.grid;
        let gx = (x / CELL as f32 - 0.5).clamp(0.0, (gw - 1) as f32);
        let gy = (y / CELL as f32 - 0.5).clamp(0.0, (gh - 1) as f32);
        let (x0, y0) = (gx as usize, gy as usize);
        let (x1, y1) = ((x0 + 1).min(gw - 1), (y0 + 1).min(gh - 1));
        let (tx, ty) = (gx - x0 as f32, gy - y0 as f32);
        let f = |x: usize, y: usize| self.flow[y * gw + x];
        let lerp = |a: (f32, f32), b: (f32, f32), t: f32| (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t);
        lerp(lerp(f(x0, y0), f(x1, y0), tx), lerp(f(x0, y1), f(x1, y1), tx), ty)
    }
}

/// RGBA scaled by area (box) to `to`.
fn scaled(px: &[u8], from: (usize, usize), to: (usize, usize)) -> Vec<u8> {
    if from == to {
        return px.to_vec();
    }
    let mut out = vec![255u8; to.0 * to.1 * 4];
    let (kx, ky) = (from.0 as f32 / to.0 as f32, from.1 as f32 / to.1 as f32);
    for y in 0..to.1 {
        let (sy0, sy1) =
            ((y as f32 * ky) as usize, (((y + 1) as f32 * ky) as usize).clamp((y as f32 * ky) as usize + 1, from.1));
        for x in 0..to.0 {
            let (sx0, sx1) = (
                (x as f32 * kx) as usize,
                (((x + 1) as f32 * kx) as usize).clamp((x as f32 * kx) as usize + 1, from.0),
            );
            let mut sum = [0u32; 3];
            for sy in sy0..sy1 {
                for sx in sx0..sx1 {
                    let i = (sy * from.0 + sx) * 4;
                    for c in 0..3 {
                        sum[c] += px[i + c] as u32;
                    }
                }
            }
            let n = ((sy1 - sy0) * (sx1 - sx0)).max(1) as u32;
            let o = (y * to.0 + x) * 4;
            for c in 0..3 {
                out[o + c] = (sum[c] / n) as u8;
            }
        }
    }
    out
}

fn grey(px: &[u8], w: usize, h: usize) -> Vec<f32> {
    (0..w * h).map(|i| 0.299 * px[i * 4] as f32 + 0.587 * px[i * 4 + 1] as f32 + 0.114 * px[i * 4 + 2] as f32).collect()
}

/// Half the size (each pixel the mean of four).
fn halved(g: &[f32], w: usize, h: usize) -> (Vec<f32>, usize, usize) {
    let (hw, hh) = ((w / 2).max(1), (h / 2).max(1));
    let mut out = vec![0.0; hw * hh];
    for y in 0..hh {
        for x in 0..hw {
            let at = |dx: usize, dy: usize| g[((y * 2 + dy).min(h - 1)) * w + (x * 2 + dx).min(w - 1)];
            out[y * hw + x] = (at(0, 0) + at(1, 0) + at(0, 1) + at(1, 1)) / 4.0;
        }
    }
    (out, hw, hh)
}

/// The motion from `a` to `b` (grey, `size`) at each cell of `grid`: block matching on a pyramid,
/// the coarsest level searched widely, each finer one around the coarser's answer, then smoothed.
fn flow_of(a: &[f32], b: &[f32], size: (usize, usize), grid: (usize, usize)) -> Vec<(f32, f32)> {
    const LEVELS: usize = 3;
    let mut pyramid = vec![(a.to_vec(), b.to_vec(), size.0, size.1)];
    for _ in 1..LEVELS {
        let (pa, pb, w, h) = pyramid.last().cloned().unwrap_or_default();
        let (ha, hw, hh) = halved(&pa, w, h);
        let (hb, _, _) = halved(&pb, w, h);
        pyramid.push((ha, hb, hw, hh));
    }
    let (gw, gh) = grid;
    let mut flow = vec![(0.0f32, 0.0f32); gw * gh];
    for level in (0..LEVELS).rev() {
        let (pa, pb, w, h) = &pyramid[level];
        let scale = (1 << level) as f32;
        // the block a cell is at this level (at least 4 pixels), and how far to look
        let block = (CELL >> level).max(4) as i32;
        let reach = if level == LEVELS - 1 { 8 } else { 2 };
        let mut next = flow.clone();
        for gy in 0..gh {
            for gx in 0..gw {
                let (cx, cy) =
                    (((gx * CELL + CELL / 2) as f32 / scale) as i32, ((gy * CELL + CELL / 2) as f32 / scale) as i32);
                let (gfx, gfy) = flow[gy * gw + gx];
                let (ox, oy) = ((gfx / scale).round() as i32, (gfy / scale).round() as i32);
                let mut best = (f32::MAX, ox, oy);
                for dy in -reach..=reach {
                    for dx in -reach..=reach {
                        let (mx, my) = (ox + dx, oy + dy);
                        let mut cost = 0.0;
                        for by in -block / 2..block / 2 {
                            for bx in -block / 2..block / 2 {
                                let (x, y) = ((cx + bx).clamp(0, *w as i32 - 1), (cy + by).clamp(0, *h as i32 - 1));
                                let (x2, y2) = ((x + mx).clamp(0, *w as i32 - 1), (y + my).clamp(0, *h as i32 - 1));
                                cost += (pa[y as usize * w + x as usize] - pb[y2 as usize * w + x2 as usize]).abs();
                            }
                        }
                        // still is likelier than moving, for a flat patch
                        cost += 2.0 * ((mx * mx + my * my) as f32).sqrt() * (block * block) as f32 / 16.0;
                        if cost < best.0 {
                            best = (cost, mx, my);
                        }
                    }
                }
                next[gy * gw + gx] = (best.1 as f32 * scale, best.2 as f32 * scale);
            }
        }
        flow = smoothed(&median(&next, gw, gh), gw, gh);
    }
    flow
}

/// Each cell the median of its 3×3 neighbours (a stray match dropped).
fn median(f: &[(f32, f32)], w: usize, h: usize) -> Vec<(f32, f32)> {
    let mut out = f.to_vec();
    for y in 0..h {
        for x in 0..w {
            let mut xs = Vec::with_capacity(9);
            let mut ys = Vec::with_capacity(9);
            for dy in -1i32..=1 {
                for dx in -1i32..=1 {
                    let (nx, ny) = (
                        (x as i32 + dx).clamp(0, w as i32 - 1) as usize,
                        (y as i32 + dy).clamp(0, h as i32 - 1) as usize,
                    );
                    xs.push(f[ny * w + nx].0);
                    ys.push(f[ny * w + nx].1);
                }
            }
            xs.sort_by(f32::total_cmp);
            ys.sort_by(f32::total_cmp);
            out[y * w + x] = (xs[4], ys[4]);
        }
    }
    out
}

/// Each cell mixed with its neighbours (a 3×3 box, twice), so the warp bends rather than tears.
fn smoothed(f: &[(f32, f32)], w: usize, h: usize) -> Vec<(f32, f32)> {
    let mut cur = f.to_vec();
    for _ in 0..2 {
        let mut out = cur.clone();
        for y in 0..h {
            for x in 0..w {
                let (mut sx, mut sy, mut n) = (0.0, 0.0, 0.0);
                for dy in -1i32..=1 {
                    for dx in -1i32..=1 {
                        let (nx, ny) = (x as i32 + dx, y as i32 + dy);
                        if nx >= 0 && ny >= 0 && (nx as usize) < w && (ny as usize) < h {
                            let v = cur[ny as usize * w + nx as usize];
                            sx += v.0;
                            sy += v.1;
                            n += 1.0;
                        }
                    }
                }
                out[y * w + x] = (sx / n, sy / n);
            }
        }
        cur = out;
    }
    cur
}

/// The colour at `(x, y)` between pixels (the edge held).
fn sample(px: &[u8], w: usize, h: usize, x: f32, y: f32) -> [f32; 3] {
    let x = x.clamp(0.0, (w - 1) as f32);
    let y = y.clamp(0.0, (h - 1) as f32);
    let (x0, y0) = (x as usize, y as usize);
    let (x1, y1) = ((x0 + 1).min(w - 1), (y0 + 1).min(h - 1));
    let (tx, ty) = (x - x0 as f32, y - y0 as f32);
    let p = |x: usize, y: usize, c: usize| px[(y * w + x) * 4 + c] as f32;
    let mut out = [0.0; 3];
    for (c, o) in out.iter_mut().enumerate() {
        let top = p(x0, y0, c) * (1.0 - tx) + p(x1, y0, c) * tx;
        let bottom = p(x0, y1, c) * (1.0 - tx) + p(x1, y1, c) * tx;
        *o = top * (1.0 - ty) + bottom * ty;
    }
    out
}

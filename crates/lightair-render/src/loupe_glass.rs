//! A loupe's glass (docs/plans/screen-studio-leftovers.md, the loupe): the magnified picture
//! under it bends in towards the rim as a thick lens does, with a touch of colour fringe there,
//! the rim shaded inside and lit along its top left; inside, a shade brighter than the frame.
//! Worked out on the lens's own small picture (a few hundred pixels a side), on the CPU.

/// The lens `size` (w, h) seen through glass, from `frame` (`window` pixels, RGBA, centred on
/// the lens: the frame drawn again through the loupe's camera). `corner` is the corner radius
/// as a share of the half width (1 for a circle); `circle` picks the round lens.
pub fn glass(frame: &[u8], window: (u32, u32), size: (u32, u32), corner: f32, circle: bool) -> Vec<u8> {
    let (fw, fh) = (window.0 as usize, window.1 as usize);
    let (w, h) = (size.0 as usize, size.1 as usize);
    let (hw, hh) = (w as f32 / 2.0, h as f32 / 2.0);
    let (fcx, fcy) = (fw as f32 / 2.0, fh as f32 / 2.0);
    // a rounded box's edge as one number: a superellipse (round enough for its corners)
    let power = if circle { 2.0 } else { (2.0 / corner.clamp(0.05, 1.0)).clamp(2.0, 12.0) };
    let mut out = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let (px, py) = (x as f32 + 0.5 - hw, y as f32 + 0.5 - hh);
            let (dx, dy) = (px / hw, py / hh);
            let r = (dx.abs().powf(power) + dy.abs().powf(power)).powf(1.0 / power);
            let i = (y * w + x) * 4;
            if r > 1.02 {
                continue;
            }
            // towards the rim the glass bends: it looks further out, so the edge's picture is
            // squeezed in (a lens's thick edge), each colour a little differently
            let t = ((r - 0.7) / 0.3).clamp(0.0, 1.0);
            let bend = 1.0 + 0.22 * t * t;
            let fringe = 0.016 * smooth(0.72, 1.0, r);
            let at = |k: f32| (fcx + px * k, fcy + py * k);
            let red = sample(frame, fw, fh, at(bend * (1.0 + fringe)))[0];
            let mid = sample(frame, fw, fh, at(bend));
            let blue = sample(frame, fw, fh, at(bend * (1.0 - fringe)))[2];
            let mut c = [red, mid[1], blue];
            // a shade brighter than the frame; the rim shaded inside
            let shade = 1.04 * (1.0 - 0.3 * smooth(0.86, 1.0, r));
            // lit along its top left
            let len = (dx * dx + dy * dy).sqrt().max(1e-4);
            let facing = ((-0.6 * dx - 0.8 * dy) / len).max(0.0);
            let light = facing.powi(6) * smooth(0.8, 0.97, r) * 0.45;
            for v in &mut c {
                let lit = (*v / 255.0 * shade).min(1.0);
                *v = (lit + (1.0 - lit) * light) * 255.0;
            }
            out[i] = c[0].round().clamp(0.0, 255.0) as u8;
            out[i + 1] = c[1].round().clamp(0.0, 255.0) as u8;
            out[i + 2] = c[2].round().clamp(0.0, 255.0) as u8;
            out[i + 3] = 255;
        }
    }
    out
}

fn smooth(a: f32, b: f32, x: f32) -> f32 {
    let t = ((x - a) / (b - a)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// `frame` at a point (bilinear; held at its edge).
fn sample(frame: &[u8], w: usize, h: usize, (x, y): (f32, f32)) -> [f32; 3] {
    let (x, y) = ((x - 0.5).clamp(0.0, (w - 1) as f32), (y - 0.5).clamp(0.0, (h - 1) as f32));
    let (x0, y0) = (x.floor() as usize, y.floor() as usize);
    let (x1, y1) = ((x0 + 1).min(w - 1), (y0 + 1).min(h - 1));
    let (tx, ty) = (x - x0 as f32, y - y0 as f32);
    let px = |x: usize, y: usize, c: usize| frame[(y * w + x) * 4 + c] as f32;
    let mut out = [0.0; 3];
    for (c, o) in out.iter_mut().enumerate() {
        let top = px(x0, y0, c) * (1.0 - tx) + px(x1, y0, c) * tx;
        let bottom = px(x0, y1, c) * (1.0 - tx) + px(x1, y1, c) * tx;
        *o = top * (1.0 - ty) + bottom * ty;
    }
    out
}

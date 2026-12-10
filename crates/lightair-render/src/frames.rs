//! Frames around a clip's picture (a phone, a laptop, a browser window…), drawn by Lightair's own
//! code from simple shapes with tiny-skia, at whatever size they're shown: no artwork.
//!
//! A frame is laid out in units where the screen's short side is 1 ([`layout`]); the renderer
//! fits the whole into the box the clip's picture would take, puts the picture in the screen
//! (covering it, its corners rounded), and draws the frame's body under it and its few parts that
//! sit over the screen (a phone's cut-out) above it ([`raster`]).

use tiny_skia::{Color, FillRule, Paint, Path, PathBuilder, Pixmap, Transform};

use crate::sequence::{Frame, FrameKind, FrameShadow, Gradient};

/// A frame laid out, in units (the screen's short side is 1), from the body's top left.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Layout {
    /// The frame's bounds (without its shadow).
    pub outer: (f32, f32),
    /// The screen: x, y, width, height.
    pub screen: (f32, f32, f32, f32),
    /// The screen's corner radius.
    pub screen_radius: f32,
    /// Room the shadow takes around the bounds, on every side.
    pub pad: f32,
    /// The browser's address bar (x, y, width, height), for its text.
    pub address: Option<(f32, f32, f32, f32)>,
}

/// Where a part is drawn: under the picture, or over it.
#[derive(Clone, Copy, PartialEq)]
enum Layer {
    Under,
    Over,
}

/// One shape of a frame: a rounded box (radii top left, top right, bottom right, bottom left),
/// its colour (0xRRGGBB) and opacity; whether it casts the shadow.
#[derive(Clone, Copy)]
struct Part {
    rect: (f32, f32, f32, f32),
    radii: [f32; 4],
    colour: u32,
    alpha: f32,
    layer: Layer,
    casts: bool,
    /// Only its outline, this wide.
    stroke: Option<f32>,
}

fn part(rect: (f32, f32, f32, f32), r: f32, colour: u32) -> Part {
    Part { rect, radii: [r; 4], colour, alpha: 1.0, layer: Layer::Under, casts: true, stroke: None }
}

/// `a` mixed toward `b` by `t`.
fn mix(a: u32, b: u32, t: f32) -> u32 {
    let ch = |c: u32, s: u32| ((c >> s) & 255) as f32;
    let m = |s: u32| (ch(a, s) + (ch(b, s) - ch(a, s)) * t).round().clamp(0.0, 255.0) as u32;
    (m(16) << 16) | (m(8) << 8) | m(0)
}

fn luma(c: u32) -> f32 {
    (0.2126 * ((c >> 16) & 255) as f32 + 0.7152 * ((c >> 8) & 255) as f32 + 0.0722 * (c & 255) as f32) / 255.0
}

/// The screen's shape for `kind`, for a picture of `aspect` (width / height): width, height
/// (the short side 1).
fn screen_size(kind: FrameKind, aspect: f32) -> (f32, f32) {
    let aspect = if aspect.is_finite() && aspect > 0.0 { aspect } else { 16.0 / 9.0 };
    let wide = aspect >= 1.0;
    let fixed = |long: f32| if wide { (long, 1.0) } else { (1.0, long) };
    match kind {
        FrameKind::Phone | FrameKind::PhonePlain => fixed(19.5 / 9.0),
        FrameKind::Tablet => fixed(4.0 / 3.0),
        FrameKind::Laptop => (1.6, 1.0),
        FrameKind::Monitor => (16.0 / 9.0, 1.0),
        FrameKind::Watch => (1.0, 1.2),
        FrameKind::Browser | FrameKind::Window => {
            if wide {
                (aspect.min(8.0), 1.0)
            } else {
                (1.0, (1.0 / aspect).min(8.0))
            }
        }
    }
}

/// The title bar's height of a window whose screen is `sw`×`sh`.
fn bar_height(kind: FrameKind, sw: f32, sh: f32) -> f32 {
    let t = (0.055 * sw.max(sh)).clamp(0.09, 0.16);
    if kind == FrameKind::Browser { t } else { t * 0.8 }
}

/// The frame's parts and its layout, for a picture of `aspect`.
fn build(frame: &Frame, aspect: f32) -> (Layout, Vec<Part>) {
    let (sw, sh) = screen_size(frame.kind, aspect);
    let c = frame.colour & 0xFF_FF_FF;
    let glass = 0x0B0B0C;
    let mut parts = Vec::new();
    let (outer, screen, screen_radius, mut address) = match frame.kind {
        FrameKind::Phone | FrameKind::PhonePlain | FrameKind::Tablet => {
            let phone = frame.kind != FrameKind::Tablet;
            let (b, rs) = if phone { (0.055, 0.13) } else { (0.06, 0.035) };
            // buttons stand out of the body's long sides
            let nub = 0.014;
            let portrait = sh > sw;
            let (mx, my) = if portrait { (nub, 0.0) } else { (0.0, nub) };
            let body = (mx, my, sw + 2.0 * b, sh + 2.0 * b);
            let outer = (body.2 + 2.0 * mx, body.3 + 2.0 * my);
            let edge = mix(c, if luma(c) > 0.5 { 0x000000 } else { 0xFFFFFF }, 0.18);
            if phone {
                let key = mix(c, 0x000000, 0.12);
                let long = if portrait { sh } else { sw };
                // two on one long side, one on the other
                for (side, at, len) in [(0, 0.20, 0.08), (0, 0.31, 0.14), (1, 0.27, 0.16)] {
                    let (a, l) = (b + at * long, len * long);
                    let rect = match (portrait, side) {
                        (true, 0) => (0.0, a, nub + 0.01, l),
                        (true, _) => (outer.0 - nub - 0.01, a, nub + 0.01, l),
                        (false, 0) => (a, 0.0, l, nub + 0.01),
                        (false, _) => (a, outer.1 - nub - 0.01, l, nub + 0.01),
                    };
                    parts.push(Part { casts: false, ..part(rect, 0.008, key) });
                }
            }
            parts.push(part(body, rs + b, c));
            parts.push(Part { stroke: Some(0.006), casts: false, ..part(body, rs + b, edge) });
            // the black glass around the screen
            let g = b * 0.62;
            parts.push(part((body.0 + b - g, body.1 + b - g, sw + 2.0 * g, sh + 2.0 * g), rs + g, glass));
            let screen = (body.0 + b, body.1 + b, sw, sh);
            if frame.kind == FrameKind::Phone {
                let (pw, ph, inset) = (0.30, 0.085, 0.035);
                let pill = if portrait {
                    (screen.0 + (sw - pw) / 2.0, screen.1 + inset, pw, ph)
                } else {
                    (screen.0 + inset, screen.1 + (sh - pw) / 2.0, ph, pw)
                };
                parts.push(Part { layer: Layer::Over, casts: false, ..part(pill, ph / 2.0, 0x000000) });
            }
            if frame.kind == FrameKind::Tablet {
                let r = 0.012;
                let (x, y) = if portrait {
                    (body.0 + body.2 / 2.0, body.1 + b / 2.0)
                } else {
                    (body.0 + b / 2.0, body.1 + body.3 / 2.0)
                };
                parts.push(Part {
                    casts: false,
                    ..part((x - r, y - r, 2.0 * r, 2.0 * r), r, mix(glass, 0x3A3A40, 0.6))
                });
            }
            (outer, screen, rs, None)
        }
        FrameKind::Laptop => {
            let (side, top, chin) = (0.035, 0.05, 0.07);
            let lid = (sw + 2.0 * side, sh + top + chin);
            let base_w = lid.0 * 1.12;
            let base_h = 0.045;
            let lx = (base_w - lid.0) / 2.0;
            let rim = 0.008;
            parts.push(Part { radii: [0.04, 0.04, 0.012, 0.012], ..part((lx, 0.0, lid.0, lid.1), 0.0, c) });
            parts.push(Part {
                radii: [0.034, 0.034, 0.008, 0.008],
                casts: false,
                ..part((lx + rim, rim, lid.0 - 2.0 * rim, lid.1 - rim), 0.0, glass)
            });
            let cam = 0.008;
            parts.push(Part {
                casts: false,
                ..part((lx + lid.0 / 2.0 - cam, top / 2.0 - cam, 2.0 * cam, 2.0 * cam), cam, 0x26262A)
            });
            // the base: lighter than the lid's back, a notch to open it by, a darker lower edge
            let base = mix(c, 0xFFFFFF, if luma(c) > 0.5 { 0.0 } else { 0.08 });
            parts.push(Part { radii: [0.004, 0.004, 0.03, 0.03], ..part((0.0, lid.1, base_w, base_h), 0.0, base) });
            parts.push(Part {
                radii: [0.0, 0.0, 0.03, 0.03],
                casts: false,
                alpha: 0.35,
                ..part((0.0, lid.1 + base_h * 0.6, base_w, base_h * 0.4), 0.0, 0x000000)
            });
            let notch = lid.0 * 0.18;
            parts.push(Part {
                radii: [0.0, 0.0, 0.01, 0.01],
                casts: false,
                ..part(((base_w - notch) / 2.0, lid.1, notch, base_h * 0.32), 0.0, mix(base, 0x000000, 0.25))
            });
            ((base_w, lid.1 + base_h), (lx + side, top, sw, sh), 0.006, None)
        }
        FrameKind::Monitor => {
            let (b, chin) = (0.025, 0.05);
            let panel = (sw + 2.0 * b, sh + b + chin);
            let (neck_w, neck_h, foot_w, foot_h) = (0.3, 0.17, 0.62, 0.03);
            let w = panel.0.max(foot_w);
            let px = (w - panel.0) / 2.0;
            let stand = mix(c, if luma(c) > 0.5 { 0x000000 } else { 0xFFFFFF }, 0.08);
            parts.push(part(
                ((w - neck_w) / 2.0, panel.1 - 0.03, neck_w, neck_h + 0.03),
                0.0,
                mix(stand, 0x000000, 0.1),
            ));
            parts.push(Part {
                radii: [0.01, 0.01, 0.015, 0.015],
                ..part(((w - foot_w) / 2.0, panel.1 + neck_h, foot_w, foot_h), 0.0, stand)
            });
            parts.push(part((px, 0.0, panel.0, panel.1), 0.018, c));
            let rim = 0.008;
            parts.push(Part {
                casts: false,
                ..part((px + rim, rim, panel.0 - 2.0 * rim, sh + 2.0 * (b - rim)), 0.012, glass)
            });
            ((w, panel.1 + neck_h + foot_h), (px + b, b, sw, sh), 0.004, None)
        }
        FrameKind::Watch => {
            let (b, rs) = (0.09, 0.24);
            let body = (sw + 2.0 * b, sh + 2.0 * b);
            let (band_w, band_h, crown_w) = (body.0 * 0.72, 0.24, 0.05);
            let outer = (body.0 + crown_w, body.1 + 2.0 * band_h);
            let band = mix(c, 0x000000, 0.35);
            parts.push(part(((body.0 - band_w) / 2.0, 0.0, band_w, band_h + 0.1), 0.06, band));
            parts.push(part(((body.0 - band_w) / 2.0, outer.1 - band_h - 0.1, band_w, band_h + 0.1), 0.06, band));
            parts.push(Part {
                casts: false,
                ..part((body.0 - 0.02, band_h + body.1 * 0.3, crown_w + 0.02, 0.17), 0.02, mix(c, 0xFFFFFF, 0.15))
            });
            parts.push(part((0.0, band_h, body.0, body.1), rs + b, c));
            let g = b * 0.55;
            parts.push(Part {
                casts: false,
                ..part((b - g, band_h + b - g, sw + 2.0 * g, sh + 2.0 * g), rs + g, glass)
            });
            (outer, (b, band_h + b, sw, sh), rs, None)
        }
        FrameKind::Browser | FrameKind::Window => {
            let t = bar_height(frame.kind, sw, sh);
            let (w, h) = (sw, sh + t);
            let r = 0.022;
            let (bar, line, field, dots) = if frame.dark {
                (0x2A2A2D, (0xFFFFFF, 0.12), 0x3A3A3E, [0xE8675C, 0xE9B44C, 0x58B865])
            } else {
                (0xE9E9EC, (0x000000, 0.16), 0xFFFFFF, [0xEF6A5E, 0xF2BE4F, 0x5CC46A])
            };
            parts.push(part((0.0, 0.0, w, h), r, bar));
            let dr = t * 0.12;
            for (i, d) in dots.into_iter().enumerate() {
                let x = t * 0.45 + i as f32 * t * 0.38;
                parts.push(Part { casts: false, ..part((x - dr, t / 2.0 - dr, 2.0 * dr, 2.0 * dr), dr, d) });
            }
            let mut address = None;
            if frame.kind == FrameKind::Browser {
                let (fw, fh) = ((w * 0.5).min(w - 3.0 * t), t * 0.56);
                let field_rect = ((w - fw) / 2.0, (t - fh) / 2.0, fw, fh);
                parts.push(Part { casts: false, ..part(field_rect, fh / 2.0, field) });
                address = Some(field_rect);
            }
            // a hairline around it, over everything (the picture's edges too)
            parts.push(Part {
                layer: Layer::Over,
                casts: false,
                stroke: Some(0.004),
                alpha: line.1,
                ..part((0.0, 0.0, w, h), r, line.0)
            });
            ((w, h), (0.0, t, sw, sh), 0.012, address)
        }
    };
    let pad = shadow(frame.shadow, outer).map_or(0.0, |(s, dy, _)| 3.0 * s + dy);
    if frame.kind != FrameKind::Browser {
        address = None;
    }
    (Layout { outer, screen, screen_radius, pad, address }, parts)
}

/// The shadow's softness (its blur's sigma), drop and opacity, in units.
fn shadow(s: FrameShadow, outer: (f32, f32)) -> Option<(f32, f32, f32)> {
    let m = outer.0.max(outer.1);
    match s {
        FrameShadow::Off => None,
        FrameShadow::Soft => Some((0.03 * m, 0.018 * m, 0.38)),
        FrameShadow::Strong => Some((0.05 * m, 0.035 * m, 0.6)),
    }
}

/// `frame` laid out around a picture of `aspect` (width / height).
pub fn layout(frame: &Frame, aspect: f32) -> Layout {
    build(frame, aspect).0
}

fn rounded(x: f32, y: f32, w: f32, h: f32, r: [f32; 4]) -> Option<Path> {
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let lim = (w / 2.0).min(h / 2.0);
    let [tl, tr, br, bl] = r.map(|v| v.clamp(0.0, lim));
    // a circle's quarter as a cubic (κ)
    let k = 0.552_284_8;
    let mut p = PathBuilder::new();
    p.move_to(x + tl, y);
    p.line_to(x + w - tr, y);
    p.cubic_to(x + w - tr + tr * k, y, x + w, y + tr - tr * k, x + w, y + tr);
    p.line_to(x + w, y + h - br);
    p.cubic_to(x + w, y + h - br + br * k, x + w - br + br * k, y + h, x + w - br, y + h);
    p.line_to(x + bl, y + h);
    p.cubic_to(x + bl - bl * k, y + h, x, y + h - bl + bl * k, x, y + h - bl);
    p.line_to(x, y + tl);
    p.cubic_to(x, y + tl - tl * k, x + tl - tl * k, y, x + tl, y);
    p.close();
    p.finish()
}

fn paint(colour: u32, alpha: f32) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color(Color::from_rgba8(
        (colour >> 16) as u8,
        (colour >> 8) as u8,
        colour as u8,
        (alpha.clamp(0.0, 1.0) * 255.0) as u8,
    ));
    p.anti_alias = true;
    p
}

fn draw_parts(pm: &mut Pixmap, parts: &[Part], layer: Layer, k: f32, off: f32) {
    let t = Transform::from_row(k, 0.0, 0.0, k, off * k, off * k);
    for p in parts.iter().filter(|p| p.layer == layer) {
        let (x, y, w, h) = p.rect;
        match p.stroke {
            None => {
                if let Some(path) = rounded(x, y, w, h, p.radii) {
                    pm.fill_path(&path, &paint(p.colour, p.alpha), FillRule::Winding, t, None);
                }
            }
            Some(sw) => {
                let i = sw / 2.0;
                if let Some(path) = rounded(x + i, y + i, w - sw, h - sw, p.radii.map(|r| (r - i).max(0.0))) {
                    let stroke = tiny_skia::Stroke { width: sw, ..Default::default() };
                    pm.stroke_path(&path, &paint(p.colour, p.alpha), &stroke, t, None);
                }
            }
        }
    }
}

/// A frame drawn: premultiplied RGBA of what's under the picture (with the shadow) and what's
/// over it, each `size` pixels, at `k` pixels a unit; the bounds and shadow included (the
/// layout's `outer` plus `pad` on every side).
pub struct Drawn {
    pub under: Vec<u8>,
    pub over: Option<Vec<u8>>,
    pub size: (u32, u32),
}

/// `frame` around a picture of `aspect`, drawn at `k` pixels a unit (see [`Drawn`]).
pub fn raster(frame: &Frame, aspect: f32, k: f32) -> Option<Drawn> {
    let (l, parts) = build(frame, aspect);
    let k = k.max(1.0);
    let size = (
        (((l.outer.0 + 2.0 * l.pad) * k).ceil() as u32).max(1),
        (((l.outer.1 + 2.0 * l.pad) * k).ceil() as u32).max(1),
    );
    if size.0 > 8192 || size.1 > 8192 {
        return None;
    }
    let mut under = Pixmap::new(size.0, size.1)?;
    if let Some((sigma, dy, alpha)) = shadow(frame.shadow, l.outer) {
        cast_shadow(&mut under, &parts, &l, k, sigma, dy, alpha);
    }
    draw_parts(&mut under, &parts, Layer::Under, k, l.pad);
    let over = parts.iter().any(|p| p.layer == Layer::Over).then(|| {
        let mut over = Pixmap::new(size.0, size.1)?;
        draw_parts(&mut over, &parts, Layer::Over, k, l.pad);
        Some(over.take())
    });
    Some(Drawn { under: under.take(), over: over.flatten(), size })
}

/// The shapes that cast the shadow, drawn small, blurred, dropped by `dy` and laid in `pm` as
/// black of `alpha` (before the frame is drawn over it).
fn cast_shadow(pm: &mut Pixmap, parts: &[Part], l: &Layout, k: f32, sigma: f32, dy: f32, alpha: f32) {
    // a quarter of the size is plenty for something this soft
    const S: f32 = 4.0;
    let (w, h) = (pm.width(), pm.height());
    let (sw, sh) = ((w as f32 / S).ceil() as u32 + 1, (h as f32 / S).ceil() as u32 + 1);
    let Some(mut small) = Pixmap::new(sw, sh) else { return };
    let casting: Vec<Part> = parts
        .iter()
        .filter(|p| p.casts && p.layer == Layer::Under)
        .map(|p| Part { colour: 0, alpha: 1.0, stroke: None, ..*p })
        .collect();
    draw_parts(&mut small, &casting, Layer::Under, k / S, l.pad);
    let mut a: Vec<f32> = small.data().as_chunks::<4>().0.iter().map(|p| p[3] as f32 / 255.0).collect();
    // three box blurs ≈ a gaussian of sigma
    let r = ((sigma * k / S) * 0.9).round().max(1.0) as usize;
    for _ in 0..3 {
        box_blur(&mut a, sw as usize, sh as usize, r);
    }
    let shift = dy * k;
    let data = pm.data_mut();
    for y in 0..h {
        let fy = ((y as f32 - shift) / S).clamp(0.0, (sh - 1) as f32);
        let (y0, ty) = (fy.floor() as usize, fy.fract());
        let y1 = (y0 + 1).min(sh as usize - 1);
        for x in 0..w {
            let fx = (x as f32 / S).min((sw - 1) as f32);
            let (x0, tx) = (fx.floor() as usize, fx.fract());
            let x1 = (x0 + 1).min(sw as usize - 1);
            let at = |xx: usize, yy: usize| a[yy * sw as usize + xx];
            let v = (at(x0, y0) * (1.0 - tx) + at(x1, y0) * tx) * (1.0 - ty)
                + (at(x0, y1) * (1.0 - tx) + at(x1, y1) * tx) * ty;
            let i = ((y * w + x) * 4) as usize;
            data[i + 3] = (v * alpha * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }
}

/// A box blur of radius `r` across and then down.
fn box_blur(a: &mut [f32], w: usize, h: usize, r: usize) {
    let mut tmp = vec![0.0f32; a.len()];
    let n = (2 * r + 1) as f32;
    for y in 0..h {
        let row = &a[y * w..(y + 1) * w];
        let mut sum: f32 = (0..=r).map(|i| row[i.min(w - 1)]).sum::<f32>() + row[0] * r as f32;
        for x in 0..w {
            tmp[y * w + x] = sum / n;
            let add = row[(x + r + 1).min(w - 1)];
            let sub = row[x.saturating_sub(r)];
            sum += add - sub;
        }
    }
    for x in 0..w {
        let mut sum: f32 = (0..=r).map(|i| tmp[i.min(h - 1) * w + x]).sum::<f32>() + tmp[x] * r as f32;
        for y in 0..h {
            a[y * w + x] = sum / n;
            let add = tmp[(y + r + 1).min(h - 1) * w + x];
            let sub = tmp[y.saturating_sub(r) * w + x];
            sum += add - sub;
        }
    }
}

/// A picture of `frame` around `sample` (a gradient standing in for a clip's picture), fitted
/// into `w`×`h` on see-through, as straight RGBA: the Looks panel's Frames cards.
pub fn preview(frame: &Frame, aspect: f32, sample: &Gradient, w: u32, h: u32) -> Option<Vec<u8>> {
    let l = layout(frame, aspect);
    let (tw, th) = (l.outer.0 + 2.0 * l.pad, l.outer.1 + 2.0 * l.pad);
    let k = (w as f32 * 0.86 / tw).min(h as f32 * 0.86 / th);
    let d = raster(frame, aspect, k.max(1.0))?;
    let mut out = Pixmap::new(w, h)?;
    let ox = ((w as f32 - d.size.0 as f32) / 2.0).round() as i32;
    let oy = ((h as f32 - d.size.1 as f32) / 2.0).round() as i32;
    let under = Pixmap::from_vec(d.under, tiny_skia::IntSize::from_wh(d.size.0, d.size.1)?)?;
    out.draw_pixmap(ox, oy, under.as_ref(), &tiny_skia::PixmapPaint::default(), Transform::identity(), None);
    // the sample in the screen, its corners rounded
    let (sx, sy, sw, sh) = l.screen;
    let (px, py) = (ox as f32 + (l.pad + sx) * k, oy as f32 + (l.pad + sy) * k);
    let (pw, ph) = ((sw * k).round().max(1.0) as u32, (sh * k).round().max(1.0) as u32);
    let mut pic = sample.raster(pw, ph);
    // (opaque, so straight is premultiplied)
    let pic = Pixmap::from_vec(std::mem::take(&mut pic), tiny_skia::IntSize::from_wh(pw, ph)?)?;
    let pattern = tiny_skia::Pattern::new(
        pic.as_ref(),
        tiny_skia::SpreadMode::Pad,
        tiny_skia::FilterQuality::Bilinear,
        1.0,
        Transform::from_translate(px, py),
    );
    let p = Paint { shader: pattern, anti_alias: true, ..Default::default() };
    if let Some(path) = rounded(px, py, pw as f32, ph as f32, [l.screen_radius * k; 4]) {
        out.fill_path(&path, &p, FillRule::Winding, Transform::identity(), None);
    }
    if let Some(over) = d.over {
        let over = Pixmap::from_vec(over, tiny_skia::IntSize::from_wh(d.size.0, d.size.1)?)?;
        out.draw_pixmap(ox, oy, over.as_ref(), &tiny_skia::PixmapPaint::default(), Transform::identity(), None);
    }
    // to straight RGBA
    let mut px = out.take();
    for c in px.as_chunks_mut::<4>().0 {
        let a = c[3] as f32 / 255.0;
        if a > 0.0 && a < 1.0 {
            for v in &mut c[..3] {
                *v = (*v as f32 / a).round().min(255.0) as u8;
            }
        }
    }
    Some(px)
}

/// The size a frame is drawn at for `want` pixels a unit: the next of four steps a doubling, so
/// a zoom or a scale animation draws it again only now and then.
pub fn step(want: f32) -> f32 {
    let s = 2f32.powf((want.max(1.0).log2() * 4.0).ceil() / 4.0);
    s.min(4096.0)
}

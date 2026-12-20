//! What a frame shows: blend modes reading what's under them, chroma and luma keys, masks,
//! colour grading, adjustment layers, a track's filter, a picture tilted in 3D. Drawn by the
//! sequence renderer (skipped without a GPU); masks are also drawn alone, on the CPU.

use lightair_render::grade::{Curves, Grade, Wheel};
use lightair_render::mask;
use lightair_render::sequence::{BlendMode, Clip, Filter, Keyer, Mask, MaskMode, MaskShape, Project, TrackKind};

use crate::{clip_on_new_track, medium, near, project, px, renderer};

const W: u32 = 320;

/// A project with `under` filling the frame and `over` on a track above it, edited by `edit`.
fn over(under: &str, over: &str, edit: impl FnOnce(&mut Clip)) -> Project {
    let mut p = project();
    let mut s = p.first_mut();
    let (a, b) = (medium(&mut s, under), medium(&mut s, over));
    clip_on_new_track(&mut s, TrackKind::Video, a, 0, |_| {});
    clip_on_new_track(&mut s, TrackKind::Video, b, 0, edit);
    p
}

/// The frame at 1 s.
fn frame(p: &Project) -> Option<Vec<u8>> {
    Some(renderer(p.first())?.frame(1_000))
}

#[test]
fn multiply_darkens_and_screen_lightens_what_is_under() {
    // mid-grey over orange
    let Some(multiply) = frame(&over("/m/ff8000.solid", "/m/808080.solid", |c| c.blend = BlendMode::Multiply)) else {
        return;
    };
    let screen = frame(&over("/m/ff8000.solid", "/m/808080.solid", |c| c.blend = BlendMode::Screen)).unwrap();
    let (m, s) = (px(&multiply, W, 160, 90), px(&screen, W, 160, 90));
    assert!(near(m, [128, 64, 0], 6), "multiplied: {m:?}");
    assert!(near(s, [255, 192, 128], 6), "screened: {s:?}");
}

#[test]
fn lighter_colour_keeps_whichever_whole_picture_is_brighter_where_lighten_mixes_channels() {
    // a dark red over a brighter green: each channel's brighter one would make an orange
    let Some(lighter) = frame(&over("/lc/009600.solid", "/lc/c80000.solid", |c| c.blend = BlendMode::LighterColour))
    else {
        return;
    };
    let lighten = frame(&over("/lc/009600.solid", "/lc/c80000.solid", |c| c.blend = BlendMode::Lighten)).unwrap();
    assert!(near(px(&lighter, W, 160, 90), [0, 150, 0], 6), "the green, whole: {:?}", px(&lighter, W, 160, 90));
    assert!(near(px(&lighten, W, 160, 90), [200, 150, 0], 6), "lighten mixes: {:?}", px(&lighten, W, 160, 90));
}

#[test]
fn a_green_screen_keys_out_to_what_is_under_it() {
    let Some(f) = frame(&over("/m/0000ff.solid", "/m/greenscreen.key", |c| c.key = Some(Keyer::green()))) else {
        return;
    };
    assert!(near(px(&f, W, 20, 20), [0, 0, 255], 8), "the green gone: {:?}", px(&f, W, 20, 20));
    assert!(near(px(&f, W, 160, 90), [255, 0, 0], 8), "the subject kept: {:?}", px(&f, W, 160, 90));
}

#[test]
fn a_luma_key_takes_the_black_away() {
    let Some(f) = frame(&over("/m/0000ff.solid", "/m/blackwhite.key", |c| c.key = Some(Keyer::luma()))) else {
        return;
    };
    assert!(near(px(&f, W, 60, 90), [0, 0, 255], 8), "black gone: {:?}", px(&f, W, 60, 90));
    assert!(near(px(&f, W, 260, 90), [255, 255, 255], 8), "white kept: {:?}", px(&f, W, 260, 90));
}

#[test]
fn an_ellipse_mask_shows_only_its_inside_and_inverted_only_its_outside() {
    let ellipse = |invert| move |c: &mut Clip| c.masks = vec![Mask { invert, ..Mask::new(MaskShape::Ellipse) }];
    let Some(f) = frame(&over("/m/0000ff.solid", "/m/ff0000.solid", ellipse(false))) else { return };
    assert!(near(px(&f, W, 160, 90), [255, 0, 0], 8) && near(px(&f, W, 10, 10), [0, 0, 255], 8));
    // just inside the box's corner, outside the ellipse
    assert!(near(px(&f, W, 84, 48), [0, 0, 255], 8), "{:?}", px(&f, W, 84, 48));
    let f = frame(&over("/m/0000ff.solid", "/m/ff0000.solid", ellipse(true))).unwrap();
    assert!(near(px(&f, W, 160, 90), [0, 0, 255], 8) && near(px(&f, W, 10, 10), [255, 0, 0], 8));
}

/// A rectangle mask over the band from `x0` to `x1` (fractions), the full height.
fn band(x0: f32, x1: f32, mode: MaskMode) -> Mask {
    Mask { x: (x0 + x1) / 2.0, w: x1 - x0, y: 0.5, h: 1.0, mode, ..Mask::new(MaskShape::Rectangle { radius: 0.0 }) }
}

/// The coverage across the middle row of masks drawn on a 300×100 picture, at a sixth, a half
/// and five sixths of the width.
fn thirds(masks: &[Mask]) -> [u8; 3] {
    let img = mask::draw(masks, (300, 100)).unwrap();
    let at = |x: u32| img.alpha[(50 * img.size.0 + x) as usize];
    [at(50), at(150), at(250)]
}

#[test]
fn masks_join_the_ones_before_them_in_order() {
    let (left, right) = ((0.0, 2.0 / 3.0), (1.0 / 3.0, 1.0));
    let both = |a: (f32, f32), b: (f32, f32), mode| thirds(&[band(a.0, a.1, MaskMode::Add), band(b.0, b.1, mode)]);
    assert_eq!(both(left, right, MaskMode::Add), [255, 255, 255]);
    assert_eq!(both(left, right, MaskMode::Intersect), [0, 255, 0]);
    assert_eq!(both(left, right, MaskMode::Subtract), [255, 0, 0]);
    // a first mask that takes away: from everything shown
    assert_eq!(thirds(&[band(right.0, right.1, MaskMode::Subtract)]), [255, 0, 0]);
}

#[test]
fn a_feathered_mask_fades_out_across_its_edge() {
    let row = |feather: f32| {
        let m = Mask { feather, ..band(0.25, 0.75, MaskMode::Add) };
        let img = mask::draw(&[m], (400, 100)).unwrap();
        (0..400).map(|x| img.alpha[(50 * 400 + x) as usize]).collect::<Vec<u8>>()
    };
    let (hard, soft) = (row(0.0), row(0.2));
    let between = |r: &[u8]| r.iter().filter(|a| **a > 10 && **a < 245).count();
    assert!(between(&hard) <= 4, "a hard edge: {} pixels between", between(&hard));
    assert!(between(&soft) >= 20, "a soft edge: {} pixels between", between(&soft));
    assert!(soft[200] == 255 && soft[0] == 0, "fully in at the middle, out at the side");
    assert!((soft[100] as i32 - 128).abs() < 30, "half way at the edge: {}", soft[100]);
    assert!(soft[60..=100].windows(2).all(|w| w[0] <= w[1]), "rising into the mask");
}

/// The three bands (black, mid-grey, white) graded by `grade`, read at each band's middle.
fn graded(grade: Grade) -> Option<[[i32; 3]; 3]> {
    let mut p = project();
    let mut s = p.first_mut();
    let m = medium(&mut s, "/m/bands.grade");
    clip_on_new_track(&mut s, TrackKind::Video, m, 0, |c| c.grade = Some(grade));
    let f = frame(&p)?;
    Some([px(&f, W, 53, 90), px(&f, W, 160, 90), px(&f, W, 267, 90)])
}

#[test]
fn a_curve_lifts_the_midtones_and_keeps_black_and_white() {
    let curves = Curves { master: vec![(0.5, 0.75)], ..Curves::default() };
    let Some([black, grey, white]) = graded(Grade { curves, ..Grade::default() }) else { return };
    assert!(near(black, [0, 0, 0], 3), "{black:?}");
    assert!(near(grey, [191, 191, 191], 6), "{grey:?}");
    assert!(near(white, [255, 255, 255], 3), "{white:?}");
}

#[test]
fn lift_raises_the_blacks_and_leaves_white_where_it_was() {
    let lift = Wheel { master: 0.2, ..Wheel::default() };
    let Some([black, grey, white]) = graded(Grade { lift, ..Grade::default() }) else { return };
    assert!(near(black, [51, 51, 51], 6), "{black:?}");
    assert!(grey[0] > 128 + 10, "the middle comes up a little: {grey:?}");
    assert!(near(white, [255, 255, 255], 3), "{white:?}");
}

#[test]
fn an_adjustment_layer_changes_what_is_under_it_and_not_what_is_above() {
    let mut p = project();
    let mut s = p.first_mut();
    let (red, blue) = (medium(&mut s, "/m/ff0000.solid"), medium(&mut s, "/m/0000ff.solid"));
    clip_on_new_track(&mut s, TrackKind::Video, red, 0, |_| {});
    let grey = s.place_adjustment(1_000, 2_000);
    s.clip_mut(grey).unwrap().filter = Filter { saturation: 0.0, ..Filter::default() };
    clip_on_new_track(&mut s, TrackKind::Video, blue, 0, |c| c.transform.scale = 0.3);
    let Some(mut r) = renderer(p.first()) else { return };
    let before = r.frame(500);
    assert!(near(px(&before, W, 20, 20), [255, 0, 0], 8), "before the layer: {:?}", px(&before, W, 20, 20));
    let during = r.frame(2_000);
    let [cr, cg, cb] = px(&during, W, 20, 20);
    assert!((cr - cg).abs() < 8 && (cg - cb).abs() < 8, "under it, grey: {:?}", [cr, cg, cb]);
    assert!(near(px(&during, W, 160, 90), [0, 0, 255], 8), "above it, as it is: {:?}", px(&during, W, 160, 90));
}

#[test]
fn a_tracks_filter_applies_to_every_clip_on_it_and_no_other() {
    let mut p = project();
    let mut s = p.first_mut();
    let (red, green, blue) =
        (medium(&mut s, "/m/ff0000.solid"), medium(&mut s, "/m/00ff00.solid"), medium(&mut s, "/m/0000ff.solid"));
    let first = clip_on_new_track(&mut s, TrackKind::Video, red, 0, |_| {});
    let t = s.find(first).unwrap().0;
    s.tracks[t].clips.push(Clip::new(green, 4_000, 4_000));
    s.tracks[t].filter = Filter { saturation: 0.0, ..Filter::default() };
    clip_on_new_track(&mut s, TrackKind::Video, blue, 0, |c| c.transform.scale = 0.3);
    let Some(mut r) = renderer(p.first()) else { return };
    for t in [1_000, 5_000] {
        let f = r.frame(t);
        let [cr, cg, cb] = px(&f, W, 20, 20);
        assert!((cr - cg).abs() < 8 && (cg - cb).abs() < 8, "at {t} ms its clip is grey: {:?}", [cr, cg, cb]);
        if t == 1_000 {
            assert!(near(px(&f, W, 160, 90), [0, 0, 255], 8), "the other track's clip: {:?}", px(&f, W, 160, 90));
        }
    }
}

#[test]
fn a_picture_tilted_back_at_the_bottom_is_narrower_there_than_at_the_top() {
    let red_width = |f: &[u8], y: u32| (0..W).filter(|&x| px(f, W, x, y)[0] > 128).count() as i32;
    let tilted = |tilt| {
        let mut p = project();
        let mut s = p.first_mut();
        let m = medium(&mut s, "/m/ff0000.solid");
        clip_on_new_track(&mut s, TrackKind::Video, m, 0, |c| {
            c.transform.scale = 0.6;
            c.tilt = (tilt, 0.0);
        });
        frame(&p)
    };
    let Some(flat) = tilted(0.0) else { return };
    assert_eq!(red_width(&flat, 70), red_width(&flat, 110), "flat: as wide at the top as at the bottom");
    let f = tilted(40.0).unwrap();
    let (top, bottom) = (red_width(&f, 70), red_width(&f, 110));
    assert!(top > bottom + 4, "tilted: {top} pixels wide near the top, {bottom} near the bottom");
}

/// Whether (x, y) is inside a polygon, and how far it is from its nearest edge.
fn inside(poly: &[(f32, f32)], (x, y): (f32, f32)) -> (bool, f32) {
    let mut odd = false;
    let mut nearest = f32::MAX;
    for i in 0..poly.len() {
        let (a, b) = (poly[i], poly[(i + 1) % poly.len()]);
        if (a.1 > y) != (b.1 > y) && x < a.0 + (y - a.1) / (b.1 - a.1) * (b.0 - a.0) {
            odd = !odd;
        }
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let k = (((x - a.0) * dx + (y - a.1) * dy) / (dx * dx + dy * dy).max(1e-6)).clamp(0.0, 1.0);
        nearest = nearest.min(((a.0 + dx * k - x).powi(2) + (a.1 + dy * k - y).powi(2)).sqrt());
    }
    (odd, nearest)
}

#[test]
fn a_tilted_pictures_outline_is_where_its_pixels_are_drawn() {
    let mut p = project();
    let mut s = p.first_mut();
    let m = medium(&mut s, "/m/ff0000.solid");
    let c = clip_on_new_track(&mut s, TrackKind::Video, m, 0, |c| {
        c.transform.scale = 0.6;
        c.transform.rotation = 15.0;
        c.transform.x = 20.0;
        c.tilt = (35.0, -25.0);
    });
    let Some(mut r) = renderer(p.first()) else { return };
    let f = r.frame(1_000);
    let outline = r.placed().iter().find(|pl| pl.clip == c).expect("placed").outline();
    assert!(outline.len() >= 4, "{outline:?}");
    // every pixel more than two pixels from the outline: red inside it, black outside
    let mut checked = 0;
    for y in 0..180 {
        for x in 0..W {
            let (is_in, d) = inside(&outline, (x as f32 + 0.5, y as f32 + 0.5));
            if d < 2.0 {
                continue;
            }
            let want = if is_in { [255, 0, 0] } else { [0, 0, 0] };
            assert!(near(px(&f, W, x, y), want, 40), "({x}, {y}) inside {is_in}: {:?}", px(&f, W, x, y));
            checked += is_in as usize;
        }
    }
    assert!(checked > 2_000, "the test needs a picture to look at: {checked} pixels inside");
}

//! Motion tracking: a textured region followed across a moving background, and a title made to
//! follow what was tracked.

use lightair_render::sequence::{Content, TextStyle, TrackKind};
use lightair_render::tracking::{TrackPoint, track};

use crate::backend::patch_centre;
use crate::{clip_on_new_track, medium, project};

#[test]
fn a_textured_patch_is_followed_across_a_moving_background() {
    let mut p = project();
    let mut s = p.first_mut();
    let m = medium(&mut s, "/m/patch.track");
    let media = s.media(m).unwrap().clone();
    // the patch, 40 pixels square, where it is at the start
    let (x, y) = patch_centre(0);
    let points = track(&media, (x, y, 40.0 / 320.0, 40.0 / 180.0), (0, 1_000), 40, |_| true).unwrap();
    assert!(points.len() >= 25, "a point every 40 ms: {}", points.len());
    for p in &points {
        let (tx, ty) = patch_centre(p.at_ms);
        let off = ((p.x - tx) * 320.0).abs().max(((p.y - ty) * 180.0).abs());
        assert!(off <= 1.5, "at {} ms: {off} pixels off", p.at_ms);
        assert!(p.confidence > 0.8, "at {} ms: confidence {}", p.at_ms, p.confidence);
    }
}

#[test]
fn a_title_made_to_follow_a_tracked_point_moves_as_it_does_on_the_canvas() {
    let mut p = project();
    let mut s = p.first_mut();
    let m = medium(&mut s, "/m/patch.track");
    // the tracked picture at half size, from 0.5 s on the timeline
    let tracked = clip_on_new_track(&mut s, TrackKind::Video, m, 500, |c| c.transform.scale = 0.5);
    let title = s.place_content(Content::Text(TextStyle::title("Look")), 0, 3_000);
    s.clip_mut(title).unwrap().transform.x = 10.0;
    // what was tracked: from a quarter of the picture's width to three quarters in a second
    let points: Vec<TrackPoint> = [(0, 0.25), (1_000, 0.75)]
        .into_iter()
        .map(|(at_ms, x)| TrackPoint { at_ms, x, y: 0.5, confidence: 1.0 })
        .collect();
    assert!(s.follow(title, tracked, &points));
    let x = |t| s.clip(title).unwrap().transform_at(t).x;
    assert!((x(500) - 10.0).abs() < 0.01, "where it was when tracking starts: {}", x(500));
    // half the picture's width (320 at half size: 160) on the canvas is 80
    assert!((x(1_500) - 90.0).abs() < 0.01, "moved as the point did: {}", x(1_500));
}

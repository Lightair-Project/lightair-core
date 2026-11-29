//! Motion tracking: a textured region followed across a moving background, and a title made to
//! follow what was tracked.

use lightair_render::sequence::{Content, TextStyle, TrackKind};
use lightair_render::tracking::{TrackPoint, track, track_each};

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

/// How far (pixels) a point is from where the patch really was then.
fn off(p: &TrackPoint) -> f32 {
    let (tx, ty) = patch_centre(p.at_ms);
    ((p.x - tx) * 320.0).abs().max(((p.y - ty) * 180.0).abs())
}

#[test]
fn tracking_backward_follows_the_patch_as_forward_does() {
    let mut p = project();
    let mut s = p.first_mut();
    let m = medium(&mut s, "/m/patch.track");
    let media = s.media(m).unwrap().clone();
    // from where the patch is at 1.5 s, back to the start (past the 30 frames read at once)
    let (x, y) = patch_centre(1_500);
    let points = track(&media, (x, y, 40.0 / 320.0, 40.0 / 180.0), (1_500, 0), 40, |_| true).unwrap();
    assert!(points.len() >= 37, "a point every 40 ms back to the start: {}", points.len());
    assert!(points.windows(2).all(|w| w[0].at_ms > w[1].at_ms), "latest first");
    assert_eq!((points[0].at_ms, points.last().unwrap().at_ms), (1_500, 0));
    for p in &points {
        assert!(off(p) <= 1.5, "at {} ms: {} pixels off", p.at_ms, off(p));
        assert!(p.confidence > 0.8, "at {} ms: confidence {}", p.at_ms, p.confidence);
    }
}

#[test]
fn each_point_is_handed_over_in_order_as_tracking_goes_and_it_stops_when_told() {
    let mut p = project();
    let mut s = p.first_mut();
    let m = medium(&mut s, "/m/patch.track");
    let media = s.media(m).unwrap().clone();
    let (x, y) = patch_centre(0);
    let mut seen: Vec<(u64, f32)> = Vec::new();
    let points = track_each(&media, (x, y, 40.0 / 320.0, 40.0 / 180.0), (0, 1_000), 40, |p, fraction| {
        seen.push((p.at_ms, fraction));
        seen.len() < 6
    })
    .unwrap();
    assert_eq!(seen.len(), 6, "nothing after it was told to stop");
    assert_eq!(points.iter().map(|p| p.at_ms).collect::<Vec<_>>(), seen.iter().map(|s| s.0).collect::<Vec<_>>());
    assert!(seen.windows(2).all(|w| w[0].0 < w[1].0 && w[0].1 < w[1].1), "in order, further each time: {seen:?}");
    assert!(seen.iter().all(|(_, f)| (0.0..=1.0).contains(f)), "{seen:?}");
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

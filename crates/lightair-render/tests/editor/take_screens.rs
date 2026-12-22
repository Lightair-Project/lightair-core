//! A raw take's screens and cameras as they were live: a zoom stays on its screen and moves only its
//! picture, what's hidden on it stays hidden, the person's own zooms survive a change of settings, and
//! a picture shown a little late never comes out from under a privacy cut.

use std::time::Duration;

use lightair_model::{Id, ScreenZoomPointer};
use lightair_render::covers;
use lightair_render::edit::{Focus, LiveZoom, Zoom};
use lightair_render::reframe::Reframe;
use lightair_render::screen_zoom::{remake, zooms_for};
use lightair_render::sequence::{Clip, Media, Project, TakeRole, TrackKind};
use lightair_render::take_screen;
use lightair_store::raw_timeline::{Place, Zooms};
use lightair_store::studio_take_scene::What;
use lightair_store::views::{Frame, Screen, WHOLE, Writer};
use serde_json::json;

use crate::raw_takes::{FULL, Take};
use crate::{clip_on_new_track, medium, near, project, px, renderer};

/// The part of the screen shown while it was zoomed in, from 1 to 3 s.
const CLOSER: (f32, f32, f32, f32) = (0.5, 0.25, 0.5, 0.5);

/// Adds an object of kind `kind` ("screen", "camera"): its object's id.
fn add(take: &mut Take, kind: &str, file: &str, place: Place) -> Id {
    let source = Id::new();
    let name = if kind == "screen" { "Screen" } else { "Camera" };
    take.entry(name, file, source, json!({"kind": kind}));
    take.object(name, source, What::Recorded { source }, place, &[(0, 4_000)]);
    take.timeline.objects.last().unwrap().id
}

/// Screen `object` zoomed in to [`CLOSER`] live, its look naming the cameras `shrink`.
fn zoomed(take: &mut Take, object: Id, shrink: &[Id]) {
    take.timeline.version = 1;
    let look = ScreenZoomPointer { zoom_scale: 2.0, shrink: shrink.to_vec(), ..Default::default() };
    let o = take.timeline.objects.iter_mut().find(|o| o.id == object).unwrap();
    o.screen = Some(Box::new(look));
    let mut w = Writer::create(&take.folder.join("views.bin")).unwrap();
    for (ms, view) in [(0, WHOLE), (1_000, CLOSER), (3_000, WHOLE)] {
        let frame = Frame { screens: vec![Screen { object, view, pointer: None }], ..Default::default() };
        w.frame(Duration::from_millis(ms), &frame).unwrap();
    }
    w.flush().unwrap();
}

/// The clip of object `object`.
fn clip_of(p: &Project, object: Id) -> &Clip {
    let clips = p.canvases[0].sequence.tracks.iter().flat_map(|t| &t.clips);
    clips.into_iter().find(|c| c.object == Some(object)).expect("the object's clip")
}

/// A zoom in short: from and to when, how far in, and where.
fn short(z: &Zoom) -> (u64, u64, f32, Focus) {
    (z.start_ms, z.end_ms, z.scale, z.focus)
}

const LEFT_TOP: Place = Place { w: 0.5, h: 0.5, ..FULL };

#[test]
fn a_screen_zoomed_live_opens_in_its_place_with_its_zoom_on_it_and_none_on_the_canvas() {
    let mut take = Take::new(4_000);
    let screen = add(&mut take, "screen", "ff0000.solid", LEFT_TOP);
    zoomed(&mut take, screen, &[]);
    let p = take.open();
    let c = clip_of(&p, screen);
    assert_eq!((c.transform.x, c.transform.y, c.transform.scale), (-80.0, -45.0, 0.5));
    let zooms: Vec<_> = c.zooms.iter().map(short).collect();
    assert_eq!(zooms, [(1_000, 3_000, 2.0, Focus::Point { x: 0.75, y: 0.5 })]);
    assert!(p.canvases[0].sequence.zooms.is_empty());
    // in, it fills no more of the canvas than its place
    let Some(mut r) = renderer(p.first()) else { return };
    let f = r.frame(2_000);
    assert!(near(px(&f, 320, 80, 45), [255, 0, 0], 6) && near(px(&f, 320, 240, 135), [0; 3], 3));
}

#[test]
fn a_screens_zoom_moved_to_the_canvas_is_in_as_long_and_as_far_on_the_same_spot_with_its_camera_put() {
    let mut take = Take::new(4_000);
    let screen = add(&mut take, "screen", "ff0000.solid", LEFT_TOP);
    let camera = add(&mut take, "camera", "0000ff.solid", Place { x: 0.7, y: 0.7, w: 0.3, h: 0.3, ..FULL });
    let other = add(&mut take, "camera", "00ff00.solid", Place { x: 0.7, y: 0.0, w: 0.3, h: 0.3, ..FULL });
    zoomed(&mut take, screen, &[camera]);
    let mut p = take.open_at(500);
    let clip = clip_of(&p, screen).id;
    assert_eq!(p.first_mut().zooms_to_canvas(clip, None), 1);
    let [z] = &p.canvases[0].sequence.zooms[..] else { panic!("one zoom") };
    // (the middle of what it showed: three quarters across a screen in the canvas's top left quarter)
    assert_eq!(short(z), (1_500, 3_500, 2.0, Focus::Point { x: 0.375, y: 0.25 }));
    assert_eq!(z.stay, [clip_of(&p, camera).media]);
    assert!(!z.stay.contains(&clip_of(&p, other).media));
    assert!(clip_of(&p, screen).zooms.is_empty(), "it doesn't zoom twice");
}

#[test]
fn a_quick_recordings_zooms_are_the_canvass_its_camera_staying_put_over_or_under_the_screen() {
    for over in [true, false] {
        let mut take = Take::new(4_000);
        let corner = Place { x: 0.7, y: 0.7, w: 0.3, h: 0.3, ..FULL };
        let under = (!over).then(|| add(&mut take, "camera", "0000ff.solid", corner));
        let screen = add(&mut take, "screen", "ff0000.solid", FULL);
        let camera = under.unwrap_or_else(|| add(&mut take, "camera", "0000ff.solid", corner));
        zoomed(&mut take, screen, &[camera]);
        take.timeline.zooms = Some(Zooms::Canvas);
        let p = take.open();
        let zooms = &p.canvases[0].sequence.zooms;
        assert_eq!(zooms.iter().map(|z| (z.start_ms, z.end_ms)).collect::<Vec<_>>(), [(1_000, 3_000)], "over: {over}");
        assert_eq!(zooms[0].stay, [clip_of(&p, camera).media], "over: {over}");
        assert!(clip_of(&p, screen).zooms.is_empty());
    }
}

#[test]
fn zooms_made_again_leave_the_persons_own_alone_and_dont_bring_back_deleted_ones() {
    let auto = |a: u64, b: u64| Zoom { auto: true, ..Zoom::new(a, b, 2.0, Focus::Pointer) };
    let mine = Zoom::new(1_500, 2_500, 1.4, Focus::Point { x: 0.2, y: 0.2 });
    let now = [auto(0, 1_000), mine.clone()];
    let new = vec![auto(0, 1_200), auto(1_600, 2_400), auto(3_100, 3_900), auto(5_000, 6_000)];
    let made = remake(&now, new, &[(3_000, 4_000)]);
    let stretches: Vec<_> = made.iter().map(|z| (z.start_ms, z.end_ms)).collect();
    assert_eq!(stretches, [(0, 1_200), (1_500, 2_500), (5_000, 6_000)]);
    assert_eq!(made[1], mine);
}

#[test]
fn a_screens_zooms_set_to_another_depth_keep_their_moments_and_set_back_are_as_live_again() {
    let live = ScreenZoomPointer { zoom: ScreenZoomPointer::ZOOM_CLICKS, zoom_scale: 2.0, ..Default::default() };
    let point = Focus::Point { x: 0.5, y: 0.5 };
    let recorded: Vec<Zoom> = [(500, 1_500), (2_000, 3_000)]
        .map(|(a, b)| Zoom::as_live(LiveZoom { start_ms: a, end_ms: b, to_ms: b + 300, scale: 2.0, focus: point }))
        .to_vec();
    let of = |look: &ScreenZoomPointer| zooms_for(Some(look), Some(&live), &recorded, None, 4_000);
    let closer = of(&ScreenZoomPointer { zoom_scale: 3.0, ..live.clone() });
    let told: Vec<_> = closer.iter().map(|z| (z.start_ms, z.end_ms, z.scale, z.as_live)).collect();
    assert_eq!(told, [(500, 1_500, 3.0, false), (2_000, 3_000, 3.0, false)]);
    assert_eq!(of(&live), recorded);
}

#[test]
fn an_area_hidden_on_a_screen_stays_on_what_it_hides_while_the_screen_is_zoomed() {
    let mut take = Take::new(4_000);
    // fine stripes all over; its right 30 % is hidden
    let screen = add(&mut take, "screen", "s.faces", FULL);
    zoomed(&mut take, screen, &[]);
    let mut p = take.open();
    let clip = clip_of(&p, screen).id;
    p.first_mut().clip_mut(clip).unwrap().hidden = vec![(0.7, 0.0, 0.3, 1.0)];
    let Some(mut r) = renderer(p.first()) else { return };
    // strong changes from one pixel to the next in 48 of them
    let stripes = |f: &[u8], x0: u32| {
        let at = |x: u32| px(f, 320, x, 5);
        (x0..x0 + 47).filter(|x| at(*x).iter().zip(at(x + 1)).any(|(a, b)| (a - b).abs() > 60)).count()
    };
    let whole = r.frame(500);
    assert!(stripes(&whole, 20) >= 20 && stripes(&whole, 250) <= 8, "all of it shown");
    // (its right half fills the frame: what's hidden begins 128 pixels across)
    let closer = r.frame(2_000);
    let (seen, near_edge, far) = (stripes(&closer, 40), stripes(&closer, 140), stripes(&closer, 250));
    assert!(seen >= 10 && near_edge <= 8 && far <= 8, "zoomed in: {seen}, {near_edge}, {far}");
}

#[test]
fn a_copy_that_follows_the_pointer_follows_only_the_largest_screen() {
    let mut take = Take::new(4_000);
    let main = add(&mut take, "screen", "ff0000.solid", Place { w: 0.7, h: 0.7, ..FULL });
    let small = add(&mut take, "screen", "00ff00.solid", Place { x: 0.7, y: 0.0, w: 0.3, h: 0.3, ..FULL });
    let camera = add(&mut take, "camera", "0000ff.solid", Place { x: 0.7, y: 0.7, w: 0.3, h: 0.3, ..FULL });
    let mut p = take.open();
    let from = p.canvases[0].id;
    let (copy, followed) = p.copy_canvas_following(from, (180, 320), Reframe::default(), None).unwrap();
    let clips: Vec<&Clip> = p.canvas(copy).unwrap().sequence.tracks.iter().flat_map(|t| &t.clips).collect();
    let follows = |o: Id| followed.contains(&clips.iter().find(|c| c.object == Some(o)).unwrap().id);
    assert_eq!([main, small, camera].map(follows), [true, false, false]);
}

// --------------------------------------------------------------- a picture shown later than its file has it

/// A camera whose file began 500 ms into the take, its pictures on air 120 ms late until 2 s of the take
/// and 30 ms late from there on: the take, and the camera's medium.
fn late_camera(cuts: serde_json::Value) -> (Take, Media) {
    let mut take = Take::new(4_000);
    let source = take.video("Cam", "cam.clock", &[(500, 4_000)], json!({"start_ms": 500}));
    let mut w = Writer::create(&take.folder.join("views.bin")).unwrap();
    for (ms, late) in [(0, 120_000), (2_000, 30_000)] {
        w.frame(Duration::from_millis(ms), &Frame { late: vec![(source, late)], ..Default::default() }).unwrap();
    }
    w.flush().unwrap();
    take.cuts(cuts);
    let p = take.open();
    let m = p.media.iter().find(|m| m.path.ends_with("cam.clock")).unwrap().clone();
    (take, m)
}

#[test]
fn how_late_a_picture_was_on_air_is_told_from_its_own_millisecond_of_the_take() {
    let (_take, m) = late_camera(json!([]));
    assert_eq!([0, 1_499, 1_500, 3_000].map(|ms| take_screen::late(&m, ms)), [120, 120, 30, 30]);
}

#[test]
fn a_picture_shown_late_never_comes_from_inside_a_privacy_cut_beside_it() {
    let (_take, m) = late_camera(json!([{"from_ms": 1_000, "to_ms": 1_100}]));
    // (the cut in the file's own time)
    let cut = 500..600;
    let shown: Vec<(u64, i64)> = (0..3_400)
        .filter(|ms| !covers::is_covered(&m, *ms))
        .map(|ms| (ms, ms as i64 - take_screen::late(&m, ms) as i64))
        .collect();
    assert!(shown.len() > 3_000, "the rest of it shows");
    let bare: Vec<_> = shown.iter().filter(|(_, from)| cut.contains(from)).collect();
    assert!(bare.is_empty(), "{bare:?}");
}

// ------------------------------------------------------------------------------------- old timelines

#[test]
fn a_zoom_of_the_canvas_leaves_the_camera_in_an_old_timeline_and_moves_it_in_a_new_one() {
    let mut p = project();
    let mut s = p.first_mut();
    let (red, blue) = (medium(&mut s, "/old/ff0000.solid"), medium(&mut s, "/old/0000ff.solid"));
    clip_on_new_track(&mut s, TrackKind::Video, red, 0, |_| {});
    // a camera 80 × 45 in the bottom right quarter
    clip_on_new_track(&mut s, TrackKind::Video, blue, 0, |c| {
        c.role = Some(TakeRole::Camera);
        (c.transform.x, c.transform.y, c.transform.scale) = (80.0, 45.0, 0.25);
    });
    s.zooms = vec![Zoom::new(0, 4_000, 2.0, Focus::Point { x: 0.25, y: 0.25 })];
    // as it was written before timelines said their version
    let mut doc = serde_json::to_value(&p).unwrap();
    doc["canvases"][0]["sequence"].as_object_mut().unwrap().remove("version").expect("a new one says it");
    let old: Project = serde_json::from_value(doc).unwrap();
    let Some(mut r) = renderer(old.first()) else { return };
    let camera = |f: &[u8]| (0..320 * 180u32).any(|i| near(px(f, 320, i % 320, i / 320), [0, 0, 255], 30));
    assert!(camera(&r.frame(3_000)), "it stays in its corner");
    assert!(!camera(&renderer(p.first()).unwrap().frame(3_000)), "it goes out of sight with the rest");
}

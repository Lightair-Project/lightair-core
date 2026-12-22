//! Face blur on clips: a take's files have the faces as they are, so a clip with it on shows none
//! of them. Until its faces are found the whole picture is hidden; an export finds them first or
//! stops, and says why. The faces are made-up pictures (`backend.rs`), found by the tests' own
//! finder.

use std::path::Path;

use lightair_model::Id;
use lightair_render::exporter::ExportSettings;
use lightair_render::face_blur::{self, KIND};
use lightair_render::sequence::{Clip, ClipEffect, Media, Part, Project};
use serde_json::{Value, json};

use crate::backend::FACE;
use crate::raw_takes::{Take, own_camera};
use crate::{project, renderer};

fn ready() {
    crate::backend::install();
    face_blur::set_finder(crate::backend::find_faces);
}

/// A medium of made-up faces, in a folder no other test's is in (the faces found are kept by file).
fn faces(name: &str) -> Media {
    ready();
    Media::from_file(&Path::new("/faces").join(Id::new().to_string()).join(format!("{name}.faces"))).unwrap()
}

/// A project of one clip of `m` with Face blur on.
fn blurred(m: &Media) -> (Project, Id) {
    let mut p = project();
    let mut s = p.first_mut();
    let id = s.add_media(m.clone());
    let clip = s.place(id, 0, None).unwrap();
    s.clip_mut(clip).unwrap().effects.push(ClipEffect::new(KIND, Default::default()));
    (p, clip)
}

/// How much fine detail shows between `x0` and `x1` on row `y`: strong changes from one pixel to the
/// next. The made-up pictures' stripes make one every other pixel; hidden, a few at most.
fn detail(f: &[u8], [x0, x1]: [u32; 2], y: u32) -> usize {
    let at = |x: u32| crate::px(f, 320, x, y);
    (x0..x1 - 1).filter(|x| at(*x).iter().zip(at(x + 1)).any(|(a, b)| (a - b).abs() > 60)).count()
}

/// The detail in the middle of the face, and in as wide a part of what's round it.
fn seen(f: &[u8]) -> (usize, usize) {
    let y = (FACE[1] + FACE[3]) / 2;
    (detail(f, [FACE[0] + 8, FACE[2] - 8], y), detail(f, [8, 56], y))
}

/// Stripes seen as they are in 48 pixels, and hidden.
const PLAIN: usize = 20;
const HIDDEN: usize = 8;

#[test]
fn a_clip_is_hidden_whole_until_its_faces_are_found_then_only_they_are() {
    let m = faces("talk");
    let (p, _) = blurred(&m);
    let Some(mut r) = renderer(p.first()) else { return };
    let (face, rest) = seen(&r.frame(500));
    assert!(face <= HIDDEN && rest <= HIDDEN, "nothing of it shows yet: {face}, {rest}");

    face_blur::study(&m, |_| true).unwrap();

    let mut r = renderer(p.first()).unwrap();
    let (face, rest) = seen(&r.frame(500));
    assert!(face <= HIDDEN, "the face stays hidden: {face}");
    assert!(rest >= PLAIN, "and what's round it shows: {rest}");
}

#[test]
fn a_face_lost_for_a_moment_stays_covered() {
    let m = faces("turns-away");
    face_blur::study(&m, |_| true).unwrap();
    let (p, _) = blurred(&m);
    let Some(mut r) = renderer(p.first()) else { return };
    // (turned away from 1000 to 1500 ms, where the finder doesn't know it)
    for t in [950, 1_050, 1_250, 1_450, 1_550] {
        let (face, rest) = seen(&r.frame(t));
        assert!(face <= HIDDEN && rest >= PLAIN, "at {t} ms: {face}, {rest}");
    }
}

#[test]
fn switching_it_off_shows_the_picture_as_recorded() {
    let m = faces("off");
    let (mut p, clip) = blurred(&m);
    p.first_mut().clip_mut(clip).unwrap().effects[0].on = false;
    let Some(mut r) = renderer(p.first()) else { return };
    let (face, rest) = seen(&r.frame(500));
    assert!(face >= PLAIN && rest >= PLAIN, "{face}, {rest}");
}

#[test]
fn it_hides_the_faces_of_a_whole_track_and_inside_a_compound_clip() {
    let m = faces("track");
    let (mut p, clip) = blurred(&m);
    face_blur::study(&m, |_| true).unwrap();
    // on the track instead of the clip
    {
        let s = p.first_mut();
        let t = s.find(clip).unwrap().0;
        s.seq.tracks[t].effects = std::mem::take(&mut s.seq.tracks[t].clips[0].effects);
    }
    let Some(mut r) = renderer(p.first()) else { return };
    let (face, rest) = seen(&r.frame(500));
    assert!(face <= HIDDEN && rest >= PLAIN, "on its track: {face}, {rest}");

    let (mut p, clip) = blurred(&m);
    let canvas = p.canvases[0].id;
    p.make_compound(canvas, &[clip], "Talk").unwrap();
    let (face, rest) = seen(&renderer(p.first()).unwrap().frame(500));
    assert!(face <= HIDDEN && rest >= PLAIN, "in a compound clip: {face}, {rest}");
}

#[test]
fn more_faces_than_can_each_be_hidden_hide_the_whole_picture() {
    let m = faces("crowd");
    face_blur::study(&m, |_| true).unwrap();
    let (p, _) = blurred(&m);
    let Some(mut r) = renderer(p.first()) else { return };
    let (face, rest) = seen(&r.frame(500));
    assert!(face <= HIDDEN && rest <= HIDDEN, "{face}, {rest}");
}

#[test]
fn a_still_of_a_file_never_shows_a_face() {
    if lightair_render::shared_gpu().is_err() {
        eprintln!("no GPU here; skipping");
        return;
    }
    let blur = ClipEffect::new(KIND, Default::default());
    let still = |m: &Media| {
        let px = lightair_render::media::frame_at(&m.path, 500, (320, 180)).unwrap();
        face_blur::still(&blur, m, 500, 60, &px, (320, 180))
    };
    let m = faces("still");
    // before the file is studied: hidden, or no still at all
    if let Some(f) = still(&m) {
        assert!(seen(&f).0 <= HIDDEN, "{:?}", seen(&f));
    }
    face_blur::study(&m, |_| true).unwrap();
    let (face, rest) = seen(&still(&m).expect("a still, its faces found"));
    assert!(face <= HIDDEN && rest >= PLAIN, "{face}, {rest}");
    assert!(still(&faces("unfindable")).is_none(), "none when they can't be looked for");
}

// ------------------------------------------------------------------------------------ exports

#[test]
fn an_export_finds_the_faces_it_needs_before_it_begins() {
    let (m, other) = (faces("export"), faces("not-blurred"));
    let (mut p, _) = blurred(&m);
    let mut s = p.first_mut();
    let id = s.add_media(other.clone());
    s.append(id).unwrap();
    face_blur::prepare(p.first(), || true).unwrap();
    assert!(face_blur::studied(&m));
    assert!(!face_blur::studied(&other), "a clip without Face blur waits for nothing");
}

#[test]
fn an_export_whose_faces_cant_be_found_stops_and_says_which_clip_and_makes_no_file() {
    for name in ["unfindable", "cutshort"] {
        let m = faces(name);
        let (p, _) = blurred(&m);
        let Some(mut r) = renderer(p.first()) else { return };
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out.mp4");
        let e = r.export_with(&out, &ExportSettings::default(), (0, 4_000), |_| true).unwrap_err().to_string();
        assert!(e.contains("Face blur"), "{name}: {e}");
        assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none(), "{name}: something was written");
        assert!(!face_blur::studied(&m), "{name}: half a study isn't kept");
    }
}

#[test]
fn stopping_while_the_faces_are_looked_for_keeps_the_picture_hidden() {
    let m = faces("stopped");
    let mut looks = 0;
    let stopped = face_blur::study(&m, |_| {
        looks += 1;
        looks < 5
    });
    assert!(stopped.is_err());
    assert!(!face_blur::studied(&m));
}

// ---------------------------------------------------------------------------------- raw takes

/// A clip's stretch and its Face blur there: on or off, how strong.
type Blurred = (u64, u64, Option<(bool, Value)>);

fn blur_of(c: &Clip) -> Blurred {
    let on = c.effects.iter().find(|e| e.kind == KIND);
    (c.start_ms, c.end_ms(), on.map(|e| (e.on, e.settings.get("strength").cloned().unwrap_or_default())))
}

/// The clips playing the file called `file`, in order.
fn clips(p: &Project, file: &str) -> Vec<Blurred> {
    let id = p.media.iter().find(|m| m.path.ends_with(file)).expect("the medium").id;
    let mut all: Vec<_> = p.canvases[0].sequence.tracks.iter().flat_map(|t| &t.clips).collect();
    all.retain(|c| c.media == id);
    all.sort_by_key(|c| c.start_ms);
    all.into_iter().map(blur_of).collect()
}

/// Face blur on from the start, off at 1 s, on again and weaker at 2.5 s.
fn changes() -> Value {
    json!([{"at_ms": 0, "on": true, "settings": {"strength": 0.8}},
           {"at_ms": 1_000, "on": false, "settings": {"strength": 0.8}},
           {"at_ms": 2_500, "on": true, "settings": {"strength": 0.3}}])
}

#[test]
fn a_takes_clip_is_cut_where_its_blur_was_switched_or_changed() {
    ready();
    let mut take = Take::new(4_000);
    take.video("Cam", "cam.faces", &[(500, 4_000)], json!({"start_ms": 500, "face_blur": changes()}));
    let p = take.open();
    assert_eq!(
        clips(&p, "cam.faces"),
        [
            (500, 1_000, Some((true, json!(0.8)))),
            (1_000, 2_500, Some((false, json!(0.8)))),
            (2_500, 4_000, Some((true, json!(0.3))))
        ]
    );
    let from: Vec<u64> = {
        let s = &p.canvases[0].sequence;
        let mut c: Vec<_> = s.tracks.iter().flat_map(|t| &t.clips).collect();
        c.sort_by_key(|c| c.start_ms);
        c.iter().map(|c| c.in_ms).collect()
    };
    assert_eq!(from, [0, 500, 2_000], "the same pictures as without the cuts");
}

#[test]
fn a_guests_own_recording_is_cut_where_their_blur_changed_live() {
    ready();
    let mut take = Take::new(4_000);
    take.video("Game", "ff0000.solid", &[(0, 4_000)], json!({}));
    take.doc["guests"] = json!([{"key": "src-maya", "name": "Maya", "face_blur": changes()}]);
    take.write();
    let mut parts = Media::studio_take_layout(&take.folder);
    // (their file began 200 ms after the take)
    parts.push(Part::of(own_camera(&take.folder, "src-maya", "maya.faces", 200)));
    let mut p = project();
    p.first_mut().add_parts(parts, Some(3_000), None, None);
    assert_eq!(
        clips(&p, "maya.faces"),
        [
            (3_200, 4_000, Some((true, json!(0.8)))),
            (4_000, 5_500, Some((false, json!(0.8)))),
            (5_500, 7_200, Some((true, json!(0.3))))
        ]
    );
}

#[test]
fn a_blur_the_take_kept_badly_counts_as_on() {
    ready();
    let mut take = Take::new(4_000);
    take.video("Cam", "cam.faces", &[(0, 4_000)], json!({"face_blur": [{"on": "yes"}]}));
    let p = take.open();
    assert_eq!(clips(&p, "cam.faces"), [(0, 4_000, Some((true, Value::Null)))]);
}

#[test]
fn a_takes_file_added_again_on_its_own_has_its_faces_hidden() {
    ready();
    let mut take = Take::new(4_000);
    // (off when the take ended: it was on)
    let mut blur = changes();
    blur.as_array_mut().unwrap().pop();
    take.video("Cam", "cam.faces", &[(0, 4_000)], json!({"face_blur": blur}));
    take.video("Game", "ff0000.solid", &[(0, 4_000)], json!({}));
    take.write();
    let mut p = project();
    let mut s = p.first_mut();
    for file in ["cam.faces", "ff0000.solid"] {
        let id = s.add_media(Media::from_file(&take.folder.join(file)).unwrap());
        s.append(id).unwrap();
    }
    assert_eq!(clips(&p, "cam.faces"), [(0, 4_000, Some((true, json!(0.8))))]);
    assert_eq!(clips(&p, "ff0000.solid"), [(4_000, 8_000, None)], "and one never blurred hasn't it");
    assert!(face_blur::in_take(&take.folder));
}

#[test]
fn a_still_of_a_shows_scene_never_shows_a_face() {
    // (what freezing a scene's frame makes: a picture of its own, with no Face blur to come after it)
    ready();
    let scene = |file: &str| {
        let mut take = Take::new(4_000);
        take.video("Cam", file, &[(0, 4_000)], json!({"face_blur": [{"at_ms": 0, "on": true, "settings": {}}]}));
        let on_air = Id::new();
        take.timeline.program = Some(on_air);
        take.timeline.objects[0].scene = on_air;
        let p = take.open();
        assert_eq!(p.compounds.len(), 1, "it opens as a scene");
        (take, p)
    };
    let still = |p: &Project| {
        let (f, size) = renderer(p.seq(p.compounds[0].id).unwrap())?.whole_still(500).expect("a picture");
        assert_eq!(size, (320, 180));
        Some(seen(&f))
    };
    let (_take, p) = scene("cam.faces");
    let Some((face, rest)) = still(&p) else { return };
    assert!(face <= HIDDEN && rest <= HIDDEN, "not looked for yet: {face}, {rest}");
    assert!(face_blur::prepare_at(p.seq(p.compounds[0].id).unwrap(), 500));
    let (face, rest) = still(&p).unwrap();
    assert!(face <= HIDDEN && rest >= PLAIN, "{face}, {rest}");
    let (_take, p) = scene("unfindable.faces");
    assert!(!face_blur::prepare_at(p.seq(p.compounds[0].id).unwrap(), 500), "it says when they can't be found");
    let (face, rest) = still(&p).unwrap();
    assert!(face <= HIDDEN && rest <= HIDDEN, "{face}, {rest}");
}

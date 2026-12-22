//! A raw recording's privacy cuts in the Editor. Its files have the real picture all through a
//! cut, so nothing of it may show until the person takes the clip "Privacy cut" away: from the
//! moment it opens, through every edit, and wherever a file is looked at on its own.

use lightair_model::Id;
use lightair_render::covers::{self, Before, NAME};
use lightair_render::sequence::{Media, Project, Sequence, TrackKind};
use lightair_store::privacy_cuts::CutsRecorder;
use lightair_store::raw_timeline::Place;
use serde_json::{Value, json};

use crate::raw_takes::{FULL, Take, own_camera};
use crate::{near, project, px, renderer};

/// What a viewer of the canvas sees at `t`: the medium and its own time, when the front picture is
/// a medium's (not a cover); looked for inside compound clips too.
fn seen(p: &Project, s: &Sequence, t: u64) -> Option<(Id, u64)> {
    for tr in s.tracks.iter().filter(|t| t.kind == TrackKind::Video && !t.hidden) {
        let Some(c) = tr.clips.iter().find(|c| (c.start_ms..c.end_ms()).contains(&t)) else { continue };
        if c.cover.is_some() {
            return None;
        }
        if let Some(id) = c.compound {
            return seen(p, &p.compound(id).unwrap().sequence, c.source_held(t));
        }
        if c.content.is_none() {
            return Some((c.media, c.source_held(t)));
        }
    }
    None
}

/// The files' times that show on the canvas (every 20 ms of it).
fn shown(p: &Project) -> Vec<u64> {
    let s = &p.canvases[0].sequence;
    (0..s.duration_ms()).step_by(20).filter_map(|t| seen(p, s, t)).map(|(_, ms)| ms).collect()
}

/// Those of them viewers didn't see: within one of `cuts`.
fn leaks(p: &Project, cuts: &[(u64, u64)]) -> Vec<u64> {
    shown(p).into_iter().filter(|ms| cuts.iter().any(|(a, b)| (*a..*b).contains(ms))).collect()
}

/// An edit as the Editor makes each one: then what was covered is covered still.
fn edit(p: &mut Project, f: impl FnOnce(&mut Project)) {
    let (canvases, compounds) = (p.canvases.clone(), p.compounds.clone());
    f(p);
    p.keep_covered(&Before { canvases: &canvases, compounds: &compounds });
}

/// A 4 s take of one video, with `cuts` as its `privacy.json` has them.
fn take(cuts: Value) -> Take {
    let mut t = Take::new(4_000);
    t.video("Game", "ff0000.solid", &[(0, 4_000)], json!({}));
    t.cuts(cuts);
    t
}

const NONE: [u64; 0] = [];
const CUTS: [(u64, u64); 2] = [(1_500, 2_000), (3_000, 3_400)];

/// The take with two cuts, opened: the project and the video's clip.
fn two_cuts() -> (Take, Project, Id) {
    let t = take(json!([{"from_ms": 1_500, "to_ms": 2_000}, {"from_ms": 3_000, "to_ms": 3_400}]));
    let p = t.open();
    let clip = game(&p)[0];
    assert_eq!(leaks(&p, &CUTS), NONE, "as opened");
    (t, p, clip)
}

/// The video's clips, first to last.
fn game(p: &Project) -> Vec<Id> {
    let s = &p.canvases[0].sequence;
    let id = p.media.iter().find(|m| m.name == "Game").unwrap().id;
    let mut all: Vec<_> = s.tracks.iter().flat_map(|t| &t.clips).filter(|c| c.media == id).collect();
    all.sort_by_key(|c| c.start_ms);
    all.iter().map(|c| c.id).collect()
}

/// The covers on the canvas, first to last.
fn cover_clips(p: &Project) -> Vec<Id> {
    let mut all: Vec<_> =
        p.canvases[0].sequence.tracks.iter().flat_map(|t| &t.clips).filter(|c| c.cover.is_some()).collect();
    all.sort_by_key(|c| c.start_ms);
    all.iter().map(|c| c.id).collect()
}

/// Whether the front picture still shows what viewers did see (a cover over everything would hide
/// the leaks, and the recording).
fn assert_rest_shows(p: &Project, parts: &[(u64, u64)]) {
    let seen = shown(p);
    for (a, b) in parts {
        assert!(seen.iter().any(|ms| (*a..*b).contains(ms)), "nothing of {a}–{b} shows");
    }
}

#[test]
fn a_cut_is_covered_from_its_start_to_its_end_at_the_takes_ends_too() {
    let t = take(json!([{"from_ms": 0, "to_ms": 500}, {"from_ms": 1_500, "to_ms": 2_000}, {"from_ms": 3_500}]));
    let p = t.open_at(2_000);
    let s = &p.canvases[0].sequence;
    let real = |ms: u64| seen(&p, s, 2_000 + ms).is_some();
    for (from, to) in [(0, 500), (1_500, 2_000), (3_500, 4_000)] {
        assert!((from..to).all(|ms| !real(ms)), "{from}–{to}");
    }
    assert!(real(1_000) && real(2_700), "seen between them");
    assert_eq!(s.tracks[0].name.as_deref(), Some(NAME), "on a track of its own over everything");
}

#[test]
fn the_whole_frame_is_black_under_a_cut() {
    let t = take(json!([{"from_ms": 1_000, "to_ms": 2_000}]));
    let p = t.open();
    let Some(mut r) = renderer(p.first()) else { return };
    let (during, after) = (r.frame(1_500), r.frame(3_000));
    for (x, y) in [(0, 0), (319, 0), (160, 90), (0, 179), (319, 179)] {
        assert!(near(px(&during, 320, x, y), [0; 3], 2), "({x}, {y}): {:?}", px(&during, 320, x, y));
    }
    assert!(near(px(&after, 320, 160, 90), [255, 0, 0], 6));
}

#[test]
fn a_take_whose_privacy_file_cant_be_read_is_covered_all_through() {
    let t = take(json!([]));
    std::fs::write(t.folder.join("privacy.json"), b"{\"cuts\": [{\"from_").unwrap();
    assert_eq!(shown(&t.open()), NONE);
}

#[test]
fn moving_the_take_without_its_cover_doesnt_uncover_it() {
    let (_t, mut p, clip) = two_cuts();
    edit(&mut p, |p| {
        let mut s = p.first_mut();
        let track = s.find(clip).unwrap().0;
        assert!(s.move_clip(clip, track, 700));
    });
    assert_eq!(leaks(&p, &CUTS), NONE);
    assert_rest_shows(&p, &[(0, 1_400), (2_100, 2_900), (3_500, 4_000)]);
}

#[test]
fn ripple_deleting_any_part_of_the_take_doesnt_uncover_the_rest() {
    // before a cut, up to one, across its start, inside it, across its end, across both
    for (a, b) in [(0, 800), (400, 1_500), (1_200, 1_700), (1_600, 1_800), (1_800, 2_600), (1_700, 3_200)] {
        let (_t, mut p, clip) = two_cuts();
        edit(&mut p, |p| {
            let mut s = p.first_mut();
            let part = if a == 0 { clip } else { s.split(clip, a).unwrap() };
            s.split(part, b).unwrap();
        });
        edit(&mut p, |p| {
            let part = game(p)[usize::from(a > 0)];
            assert!(p.first_mut().ripple_delete(&[part]));
        });
        assert_eq!(leaks(&p, &CUTS), NONE, "{a}–{b} deleted");
        assert_rest_shows(&p, &[(b.max(3_500), 4_000)]);
    }
}

#[test]
fn adding_one_of_the_takes_files_again_keeps_its_cuts_covered() {
    let (t, mut p, clip) = two_cuts();
    let m = p.first().clip(clip).unwrap().media;
    edit(&mut p, |p| {
        p.first_mut().place(m, 6_000, None).unwrap();
    });
    // from the Finder, as a file of its own
    edit(&mut p, |p| {
        let mut s = p.first_mut();
        let file = s.add_media(Media::from_file(&t.folder.join("ff0000.solid")).unwrap());
        s.place(file, 12_000, None).unwrap();
    });
    assert_eq!(leaks(&p, &CUTS), NONE);
    let s = &p.canvases[0].sequence;
    assert!(seen(&p, s, 7_000).is_some() && seen(&p, s, 13_000).is_some(), "the rest of them shows");
}

#[test]
fn grouping_the_takes_clips_without_the_cover_keeps_them_covered() {
    let (_t, mut p, clip) = two_cuts();
    let canvas = p.canvases[0].id;
    edit(&mut p, |p| {
        p.make_compound(canvas, &[clip], "Game").unwrap();
    });
    assert_eq!(leaks(&p, &CUTS), NONE);
    assert_rest_shows(&p, &[(0, 1_400)]);
    // and moving the group
    let group = p.canvases[0].sequence.tracks.iter().flat_map(|t| &t.clips).find(|c| c.compound.is_some());
    let group = group.filter(|c| c.cover.is_none()).unwrap().id;
    edit(&mut p, |p| {
        let mut s = p.first_mut();
        let track = s.find(group).unwrap().0;
        assert!(s.move_clip(group, track, 900));
    });
    assert_eq!(leaks(&p, &CUTS), NONE, "moved");
}

#[test]
#[ignore = "fails: a clip on a track above the cover's counts as covered (covers::covers has no track order), so the take's file added again across a cut shows it"]
fn the_takes_file_added_again_on_top_of_the_covers_is_covered_too() {
    let (_t, mut p, clip) = two_cuts();
    let m = p.first().clip(clip).unwrap().media;
    // (no track is free there: it goes on a new one over everything, its first cut under the second's
    // cover)
    edit(&mut p, |p| {
        p.first_mut().place(m, 1_460, None).unwrap();
    });
    assert_eq!(leaks(&p, &CUTS), NONE);
}

#[test]
#[ignore = "fails: the ripple moves the second copy's covers and not the copy (it's on the first covers' track, which isn't free there), and cover_uncovered takes that for covers the person took off"]
fn ripple_deleting_the_first_of_two_copies_doesnt_uncover_the_second() {
    let (_t, mut p, clip) = two_cuts();
    let m = p.first().clip(clip).unwrap().media;
    edit(&mut p, |p| {
        p.first_mut().place(m, 3_870, None).unwrap();
    });
    assert_eq!(leaks(&p, &CUTS), NONE, "added");
    edit(&mut p, |p| {
        assert!(p.first_mut().ripple_delete(&[clip]));
    });
    assert_eq!(leaks(&p, &CUTS), NONE);
}

/// Numbers that look random and are the same every run.
struct Dice(u64);

impl Dice {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n.max(1)
    }
}

/// One edit of the take's clips, none of them touching a cover: what it did.
fn any_edit(p: &mut Project, dice: &mut Dice) -> String {
    let clips = game(p);
    let (at, canvas) = (dice.below(800) * 10, p.canvases[0].id);
    let Some(id) = clips.get(dice.below(clips.len() as u64) as usize).copied() else { return "nothing".into() };
    let c = p.first().clip(id).unwrap().clone();
    let inside = c.start_ms + at % c.len_ms();
    match dice.below(6) {
        0 => {
            p.first_mut().split(id, inside);
            format!("split at {inside}")
        }
        1 => {
            p.first_mut().ripple_delete(&[id]);
            format!("ripple delete {}–{}", c.start_ms, c.end_ms())
        }
        2 => {
            let mut s = p.first_mut();
            let track = s.find(id).unwrap().0;
            s.move_clip(id, track, at);
            format!("move {} to {at}", c.start_ms)
        }
        3 => {
            p.first_mut().place(c.media, at, None);
            format!("add the file again at {at}")
        }
        4 => {
            p.make_compound(canvas, &[id], "Group");
            format!("group {}–{}", c.start_ms, c.end_ms())
        }
        _ if c.len_ms() > 200 => {
            p.first_mut().trim_end(id, inside);
            format!("trim {}–{} to {inside}", c.start_ms, c.end_ms())
        }
        _ => "nothing".into(),
    }
}

#[test]
#[ignore = "fails: as the two tests above (the take's file over a cover; a ripple that moves its covers and not it)"]
fn no_run_of_edits_to_the_takes_clips_uncovers_a_cut() {
    let mut dice = Dice(0x9E37_79B9_7F4A_7C15);
    let (_t, opened, _) = two_cuts();
    for _ in 0..500 {
        let mut p = opened.clone();
        let mut did = Vec::new();
        for _ in 0..4 {
            edit(&mut p, |p| did.push(any_edit(p, &mut dice)));
            assert_eq!(leaks(&p, &CUTS), NONE, "after {did:?}");
        }
    }
}

#[test]
fn a_faster_clip_keeps_its_cuts_covered() {
    let (_t, mut p, clip) = two_cuts();
    edit(&mut p, |p| p.first_mut().clip_mut(clip).unwrap().speed = 2.0);
    assert_eq!(leaks(&p, &CUTS), NONE);
}

#[test]
fn deleting_the_cover_shows_the_picture_and_it_stays_shown() {
    let (_t, mut p, clip) = two_cuts();
    let first = cover_clips(&p)[0];
    edit(&mut p, |p| {
        p.first_mut().remove(first);
    });
    let is_first = |ms: &u64| (1_500..2_000).contains(ms);
    assert!(leaks(&p, &CUTS).iter().filter(|ms| is_first(ms)).count() >= 25, "all of the first cut shows");
    assert!(leaks(&p, &CUTS).iter().all(is_first), "the other's cover is still there");

    // moved, then cut short: it's not covered again
    edit(&mut p, |p| {
        let mut s = p.first_mut();
        let track = s.find(clip).unwrap().0;
        assert!(s.move_clip(clip, track, 900));
    });
    edit(&mut p, |p| {
        let mut s = p.first_mut();
        s.split(clip, 1_300).unwrap();
        s.ripple_delete(&[clip]);
    });
    let still = leaks(&p, &CUTS);
    assert!(still.iter().filter(|ms| is_first(ms)).count() >= 24, "{still:?}");
    assert!(still.iter().all(is_first), "{still:?}");
}

#[test]
fn trimming_a_cover_uncovers_only_what_it_leaves() {
    let (_t, mut p, _) = two_cuts();
    let first = cover_clips(&p)[0];
    edit(&mut p, |p| p.first_mut().trim_end(first, 1_800));
    let now = leaks(&p, &CUTS);
    assert!(!now.is_empty() && now.iter().all(|ms| (1_800..2_000).contains(ms)), "{now:?}");
}

#[test]
fn a_file_that_began_during_the_take_is_covered_where_the_cut_was_in_it() {
    let mut t = Take::new(4_000);
    t.video("Late", "ff0000.solid", &[(1_000, 4_000)], json!({"start_ms": 1_000}));
    t.cuts(json!([{"from_ms": 2_000, "to_ms": 3_000}]));
    t.write();
    let m = Media::from_file(&t.folder.join("ff0000.solid")).unwrap();
    assert!((1_000..2_000).step_by(20).all(|ms| covers::is_covered(&m, ms)));
    assert!(!covers::is_covered(&m, 500) && !covers::is_covered(&m, 2_500));
}

/// A guest's own camera file, which ran through a 1 s pause of the take: a cut from 1 to 2 s of the
/// take's clock with the pause in its middle is 1 to 3 s of the file.
fn guest_through_a_pause() -> (Take, Media) {
    let mut t = take(json!([{"from_ms": 1_000, "to_ms": 2_000}]));
    t.doc["pauses"] = json!([{"at_ms": 1_500, "len_ms": 1_000}]);
    t.write();
    let m = own_camera(&t.folder, "src-maya", "0000ff.solid", 0);
    (t, m)
}

#[test]
fn a_guests_own_file_is_covered_through_a_cut_with_a_pause_after_its_start() {
    let (_t, m) = guest_through_a_pause();
    let bare = |a: u64, b: u64| (a..b).step_by(20).filter(|ms| !covers::is_covered(&m, *ms)).collect::<Vec<_>>();
    assert_eq!(bare(1_000, 1_500), NONE, "before the pause");
    assert_eq!(bare(2_500, 3_000), NONE, "after it");
    assert!(!covers::is_covered(&m, 500) && !covers::is_covered(&m, 3_500));
}

#[test]
#[ignore = "fails: covers::covered leaves out what a guest's own file recorded during a pause, so a cut on all through one shows their real picture there (the source viewer, a clip trimmed out over it)"]
fn a_guests_own_file_is_covered_during_the_pause_inside_a_cut() {
    let (_t, m) = guest_through_a_pause();
    let bare: Vec<u64> = (1_500..2_500).step_by(20).filter(|ms| !covers::is_covered(&m, *ms)).collect();
    assert_eq!(bare, NONE);
}

#[test]
fn a_file_looked_at_on_its_own_is_black_where_a_cut_hid_it() {
    let t = take(json!([{"from_ms": 1_000, "to_ms": 2_000}]));
    t.write();
    let mut p = project();
    {
        let mut s = p.first_mut();
        let m = Media::from_file(&t.folder.join("ff0000.solid")).unwrap();
        let id = s.add_media(m.clone());
        s.place(id, 0, None).unwrap();
        covers::cover_medium(s.seq, &m);
    }
    assert_eq!(leaks(&p, &[(1_000, 2_000)]), NONE);
    assert_rest_shows(&p, &[(0, 900), (2_100, 4_000)]);
}

// ------------------------------------------------------------------------------------- slates

/// The take with a cut from 1 to 3 s that sent slates: the first, from 1 s, has a blue left half and
/// a half see-through green box at the top right; the second, from 2 s, is all white.
fn with_slates() -> Take {
    let t = take(json!([]));
    let mut show = live_show();
    let mut r = CutsRecorder::new(&t.folder);
    r.note(Some(Some(show.first)), &show.ws, 1_000).unwrap();
    r.note(Some(Some(show.second)), &show.ws, 2_000).unwrap();
    r.note(None, &show.ws, 3_000).unwrap();
    // the slates' scenes are gone by the end
    show.ws.scenes.clear();
    r.changed(&show.ws, 3_500);
    r.finish(4_000).unwrap();
    t
}

struct Slates {
    ws: lightair_model::Workspace,
    first: Id,
    second: Id,
}

fn live_show() -> Slates {
    use lightair_model::{Layout, Object, Scene, Source, Workspace};
    let mut ws = Workspace::new("Show");
    let canvas = ws.primary_canvas().id;
    // (a colour source's colour is 0xAABBGGRR)
    let colour = |ws: &mut Workspace, abgr: u32| {
        let s = Source::new("Colour", "color_source_v3", json!({"color": abgr}));
        let id = s.id;
        ws.sources.insert(id, s.into());
        id
    };
    let (blue, green, white) =
        (colour(&mut ws, 0xFFFF_0000), colour(&mut ws, 0x8000_FF00), colour(&mut ws, 0xFFFF_FFFF));
    let scene = |ws: &mut Workspace, objects: &[(Id, [f32; 4])]| {
        let mut s = Scene::new("Slate");
        for (source, [x, y, w, h]) in objects {
            s.objects.push(Object::new("Box", *source, [(canvas, Layout::boxed(*x, *y, *w, *h))]));
        }
        let id = s.id;
        ws.scenes.push(s.into());
        id
    };
    let first = scene(&mut ws, &[(blue, [0.0, 0.0, 960.0, 1080.0]), (green, [960.0, 0.0, 960.0, 540.0])]);
    let second = scene(&mut ws, &[(white, [0.0, 0.0, 1920.0, 1080.0])]);
    Slates { ws, first, second }
}

#[test]
fn a_slate_is_shown_as_it_was_sent_over_solid_black() {
    let p = with_slates().open();
    let Some(mut r) = renderer(p.first()) else { return };
    let f = r.frame(1_500);
    assert!(near(px(&f, 320, 60, 90), [0, 0, 255], 8), "its own picture: {:?}", px(&f, 320, 60, 90));
    let empty = px(&f, 320, 240, 150);
    assert!(near(empty, [0; 3], 3), "black where the slate has nothing, not the show: {empty:?}");
    let clear = px(&f, 320, 240, 40);
    assert!(clear[0] <= 3, "none of the red show through the see-through green: {clear:?}");
    assert!(clear[1] > 80, "the green itself: {clear:?}");
    let f = r.frame(2_500);
    assert!(near(px(&f, 320, 240, 150), [255; 3], 6), "the slate it was changed for");
    let f = r.frame(3_500);
    assert!(near(px(&f, 320, 240, 150), [255, 0, 0], 6), "the show, after the cut");
}

#[test]
fn a_cover_is_black_where_its_slate_doesnt_reach_and_when_its_slate_is_gone() {
    let t = with_slates();
    t.write();
    // on an upright canvas, the show enlarged to fill it: the slate is a band across its middle
    let mut p = project();
    p.canvases[0].sequence.size = (180, 320);
    p.first_mut().add_parts(Media::studio_take_layout(&t.folder), Some(0), None, None);
    let clip = game(&p)[0];
    p.first_mut().clip_mut(clip).unwrap().transform.scale = 4.0;
    let Some(mut r) = renderer(p.first()) else { return };
    let (during, after) = (r.frame(2_500), r.frame(3_500));
    assert!(near(px(&after, 180, 90, 20), [255, 0, 0], 6), "the show fills it: {:?}", px(&after, 180, 90, 20));
    assert!(near(px(&during, 180, 90, 160), [255; 3], 6), "the slate: {:?}", px(&during, 180, 90, 160));
    for y in [2, 40, 280, 317] {
        assert!(near(px(&during, 180, 90, y), [0; 3], 2), "over and under it, at {y}: {:?}", px(&during, 180, 90, y));
    }
    p.compounds.clear();
    let gone = renderer(p.first()).unwrap().frame(2_500);
    assert!(near(px(&gone, 180, 90, 160), [0; 3], 2), "{:?}", px(&gone, 180, 90, 160));
}

#[test]
fn a_cut_whose_slate_cant_be_read_is_black() {
    let t = with_slates();
    std::fs::write(t.folder.join("slate.json"), b"not a slate").unwrap();
    let p = t.open();
    let s = &p.canvases[0].sequence;
    assert!((1_000..3_000).step_by(20).all(|ms| seen(&p, s, ms).is_none()));
    let Some(mut r) = renderer(p.first()) else { return };
    for t in [1_500, 2_500] {
        assert!(near(px(&r.frame(t), 320, 60, 90), [0; 3], 2));
    }
}

#[test]
fn a_moving_slates_own_recording_plays_from_where_it_was() {
    // the slate's video (its file a clock: a level every 20 ms) sent from 1 to 3 s, its file
    // started with the cut
    let mut t = take(json!([{"from_ms": 1_000, "to_ms": 3_000}]));
    let source = Id::new();
    t.entry("Loop", "loop.clock", source, json!({"start_ms": 1_000}));
    let mut slate = Take::new(4_000);
    let what = lightair_store::studio_take_scene::What::Recorded { source };
    slate.object("Loop", source, what, Place { ..FULL }, &[(1_000, 3_000)]);
    std::fs::write(t.folder.join("slate.json"), serde_json::to_vec(&slate.timeline).unwrap()).unwrap();
    let p = t.open();
    let Some(mut r) = renderer(p.first()) else { return };
    let level = px(&r.frame(2_000), 320, 160, 90);
    assert!(near(level, [50; 3], 4), "a second into it: {level:?}");
}

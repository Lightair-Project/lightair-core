//! A raw recording as its scenes: a clip for each time one was on air, the take's sound whole under
//! them. They're drawn as the show was; what an edit does to a scene is done to its sound, its zooms and
//! its privacy cuts too; and a cut stays black through a switch between scenes.

use lightair_model::{Direction, Id, TransitionKind as Live, TransitionLook, TransitionSettings};
use lightair_render::covers::Before;
use lightair_render::edit::{Focus, Zoom};
use lightair_render::sequence::{Clip, Media, Project, SeqMut, Sequence, TrackKind, TransitionKind};
use lightair_store::raw_timeline::{Place, Switch};
use lightair_store::studio_take_scene::What;
use serde_json::{Value, json};

use crate::covers::{Dice, NONE, assert_rest_shows, leaks};
use crate::raw_takes::{FULL, Take};
use crate::{near, project, px, renderer};

/// A 4 s show: "Talking" (red, `talking` in it) until 2 s, then "Slides" (blue, `slides` in it), through
/// `kind` for `ms`; a sound all through.
struct Show {
    take: Take,
    talking: Id,
    slides: Id,
}

impl Show {
    fn new(kind: Live, ms: u32) -> Show {
        let mut take = Take::new(4_000);
        let (talking, slides) = (Id::new(), Id::new());
        take.doc["audio"] = json!(["0.5.dc"]);
        take.timeline.program = Some(talking);
        take.timeline.name = "Talking".into();
        let mut show = Show { take, talking, slides };
        show.switch(2_000, (talking, slides, "Slides"), kind, ms);
        let gone = 2_000 + u64::from(ms);
        show.video(talking, "Game", "ff0000.solid", FULL, &[(0, gone)]);
        show.video(slides, "Deck", "0000ff.solid", FULL, &[(2_000, 4_000)]);
        show
    }

    fn switch(&mut self, at_ms: u64, (from, to, name): (Id, Id, &str), kind: Live, ms: u32) {
        self.take.timeline.switches.push(Switch {
            at_ms,
            from: Some(from),
            to,
            name: name.into(),
            transition: TransitionSettings { kind, duration_ms: ms, direction: Direction::Left },
            stinger: None,
            over: None,
        });
    }

    /// A video of scene `scene`, over what's there: its source.
    fn video(&mut self, scene: Id, name: &str, file: &str, place: Place, shown: &[(u64, u64)]) -> Id {
        let source = Id::new();
        self.take.entry(name, file, source, json!({}));
        self.shows(scene, name, source, place, shown);
        source
    }

    /// An object of scene `scene` showing `source`.
    fn shows(&mut self, scene: Id, name: &str, source: Id, place: Place, shown: &[(u64, u64)]) {
        self.take.object(name, source, What::Recorded { source }, place, shown);
        self.take.timeline.objects.last_mut().unwrap().scene = scene;
    }

    fn cut(self, cuts: Value) -> Show {
        self.take.cuts(cuts);
        self
    }

    fn open(&self) -> Project {
        self.take.open()
    }
}

/// The scenes on the canvas, first to last.
fn scenes(p: &Project) -> Vec<&Clip> {
    let mut all: Vec<&Clip> =
        p.canvases[0].sequence.tracks.iter().flat_map(|t| &t.clips).filter(|c| c.is_scene()).collect();
    all.sort_by_key(|c| c.start_ms);
    all
}

fn sounds(p: &Project) -> Vec<&Clip> {
    let tracks = p.canvases[0].sequence.tracks.iter().filter(|t| t.kind == TrackKind::Audio);
    tracks.flat_map(|t| &t.clips).collect()
}

/// An edit as the Editor makes each one: what goes with the scenes follows.
fn edit(p: &mut Project, f: impl FnOnce(&mut SeqMut)) {
    let (canvases, compounds) = (p.canvases.clone(), p.compounds.clone());
    f(&mut p.first_mut());
    p.settle(&Before { canvases: &canvases, compounds: &compounds });
}

#[test]
fn a_show_opens_as_a_clip_for_each_scene_on_air_its_switch_between_them_and_its_sound_whole() {
    let p = Show::new(Live::Fade, 400).open();
    let told: Vec<_> = scenes(&p)
        .iter()
        .map(|c| (p.compound(c.compound.unwrap()).unwrap().name.as_str(), c.start_ms, c.end_ms()))
        .collect();
    assert_eq!(told, [("Talking", 0, 2_200), ("Slides", 2_200, 4_000)], "they meet halfway through the fade");
    let switch = scenes(&p)[1].transition.expect("the show's own switch");
    assert_eq!((switch.kind, switch.window(2_200)), (TransitionKind::Crossfade, (2_000, 2_400)));
    let heard: Vec<_> = sounds(&p).iter().map(|c| (c.start_ms, c.end_ms(), c.in_ms)).collect();
    assert_eq!(heard, [(0, 4_000, 0)]);
}

/// What's drawn at `t`, the front picture first: each one's file, the file's time, where it is and how
/// large and solid.
fn plan(media: &[Media], s: &Sequence, t: u64) -> Vec<(String, u64, [i32; 4])> {
    let tracks = s.tracks.iter().filter(|t| t.kind == TrackKind::Video && !t.hidden);
    let there = tracks.filter_map(|tr| tr.clips.iter().find(|c| (c.start_ms..c.end_ms()).contains(&t)));
    there
        .map(|c| {
            let m = media.iter().find(|m| m.id == c.media).unwrap();
            let tr = c.transform_at(t);
            let place = [tr.x, tr.y, tr.scale * 100.0, tr.opacity * 100.0].map(|v| v.round() as i32);
            (m.path.file_name().unwrap().to_string_lossy().into_owned(), c.source_held(t), place)
        })
        .collect()
}

#[test]
fn a_show_folded_into_scenes_draws_what_its_objects_on_tracks_of_their_own_do() {
    // Talking twice, a camera moved live in it, a logo over the whole show
    let mut show = Show::new(Live::Cut, 0);
    let (talking, slides) = (show.talking, show.slides);
    show.switch(3_000, (slides, talking, "Talking"), Live::Cut, 0);
    let objects = &mut show.take.timeline.objects;
    objects[0].shown.push(crate::raw_takes::stretch(3_000, 4_000, FULL));
    objects[1].shown[0].to_ms = 3_000;
    let corner = Place { x: 0.6, y: 0.6, w: 0.4, h: 0.4, ..FULL };
    show.video(talking, "Cam", "00ff00.solid", corner, &[(500, 2_000), (3_000, 4_000)]);
    let cam = &mut show.take.timeline.objects.last_mut().unwrap().shown[0];
    cam.places.push((1_200, Place { x: 0.0, ..corner }));
    show.video(Id::new(), "Logo", "ffffff.solid", Place { w: 0.1, h: 0.1, ..FULL }, &[(0, 4_000)]);

    let folded = show.open();
    assert_eq!(scenes(&folded).len(), 3);
    let drawn = folded.unfolded(folded.canvases[0].id).unwrap();
    // the same recording where there are no compounds to fold it into
    let mut flat = project();
    let Project { media, canvases, .. } = &mut flat;
    let parts = Media::studio_take_layout(&show.take.folder);
    SeqMut::new(media, &mut canvases[0].sequence).add_parts(parts, Some(0), None, None);
    for t in (25..4_000).step_by(50) {
        let (a, b) = (plan(&folded.media, &drawn, t), plan(&flat.media, &flat.canvases[0].sequence, t));
        assert!(!b.is_empty());
        assert_eq!(a, b, "at {t}");
    }
}

/// The recording's time a scene clip shows at `t`.
fn recorded_at(c: &Clip, t: u64) -> u64 {
    c.scene.as_ref().unwrap().from_ms + c.source_held(t)
}

/// Whether the sound under the scenes is the recording's of the moment they show, and there's none where
/// they aren't (every 10 ms, a moment at each clip's edges left out).
fn in_step(p: &Project) -> Result<(), String> {
    let (scenes, sounds) = (scenes(p), sounds(p));
    let edge = |t: u64| scenes.iter().chain(&sounds).any(|c| t.abs_diff(c.start_ms) < 6 || t.abs_diff(c.end_ms()) < 6);
    let on = |all: &[&Clip], t: u64| all.iter().find(|c| (c.start_ms..c.end_ms()).contains(&t)).copied().cloned();
    for t in (0..p.canvases[0].sequence.duration_ms()).step_by(10).filter(|t| !edge(*t)) {
        let (scene, sound) = (on(&scenes, t).map(|c| recorded_at(&c, t)), on(&sounds, t).map(|c| c.source_held(t)));
        let same = match (scene, sound) {
            (Some(a), Some(b)) => a.abs_diff(b) <= 4,
            (a, b) => a.is_none() && b.is_none(),
        };
        if !same {
            return Err(format!("at {t} the scenes show {scene:?} and the sound is of {sound:?}"));
        }
    }
    Ok(())
}

#[test]
fn a_shows_sound_and_the_canvass_zooms_go_where_an_edit_puts_its_scenes() {
    type Edit = fn(&mut SeqMut, [Id; 2]);
    let edits: [(&str, Edit); 7] = [
        ("cut out of the middle", |s, [talking, _]| {
            let part = s.split(talking, 600).unwrap();
            s.split(part, 1_300).unwrap();
            assert!(s.ripple_delete(&[part]));
        }),
        ("words cut from its sound", |s, _| {
            let sound = s.tracks.iter().find(|t| t.kind == TrackKind::Audio).unwrap().clips[0].id;
            assert_eq!(s.cut_scenes(sound, &[(300, 700), (1_000, 1_250)]), Some(650));
        }),
        ("trimmed at its end", |s, [talking, _]| s.trim_end(talking, 1_500)),
        ("trimmed at its start", |s, [_, slides]| s.trim_start(slides, 2_500)),
        ("moved on", |s, [_, slides]| {
            let track = s.find(slides).unwrap().0;
            assert!(s.move_clip(slides, track, 3_000));
        }),
        ("twice as fast", |s, [talking, _]| assert!(s.set_speed(talking, 2.0))),
        ("the scene before deleted", |s, [talking, _]| assert!(s.ripple_delete(&[talking]))),
    ];
    for (name, change) in edits {
        let mut p = Show::new(Live::Fade, 400).open();
        // (on the slides, from 2.8 s of the recording)
        p.first_mut().zooms = vec![Zoom::new(2_800, 3_400, 2.0, Focus::Point { x: 0.3, y: 0.3 })];
        in_step(&p).unwrap_or_else(|e| panic!("as opened: {e}"));
        let ids = [scenes(&p)[0].id, scenes(&p)[1].id];
        edit(&mut p, |s| change(s, ids));
        in_step(&p).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(!sounds(&p).is_empty(), "{name}");
        let [zoom] = &p.canvases[0].sequence.zooms[..] else { panic!("{name}: the zoom is gone") };
        let shown = scenes(&p).into_iter().find(|c| (c.start_ms..c.end_ms()).contains(&zoom.start_ms));
        let at = shown.map(|c| recorded_at(c, zoom.start_ms));
        assert!(at.is_some_and(|t| t.abs_diff(2_800) <= 2), "{name}: zooms in at {at:?} of the recording");
        assert_eq!(zoom.end_ms - zoom.start_ms, 600, "{name}");
    }
}

#[test]
fn the_halves_of_a_split_scene_are_edited_apart() {
    let mut p = Show::new(Live::Cut, 0).open();
    let talking = scenes(&p)[0].id;
    edit(&mut p, |s| {
        s.split(talking, 1_000).unwrap();
    });
    let inside = |p: &Project, i: usize| p.compound(scenes(p)[i].compound.unwrap()).unwrap().sequence.clone();
    let (left, right) = (scenes(&p)[0].compound.unwrap(), inside(&p, 1));
    p.seq_mut(left).unwrap().tracks[0].clips[0].transform.x = 50.0;
    assert_eq!(inside(&p, 0).tracks[0].clips[0].transform.x, 50.0);
    assert_eq!(inside(&p, 1), right, "the other half is as it was");
}

// ---------------------------------------------------------------------------------- privacy cuts

const CUTS: [(u64, u64); 2] = [(1_500, 1_800), (3_000, 3_400)];

fn two_cuts() -> Value {
    json!([{"from_ms": 1_500, "to_ms": 1_800}, {"from_ms": 3_000, "to_ms": 3_400}])
}

/// One edit of the scenes, or of a picture inside one, none of them touching a cover: what it did.
fn any_edit(p: &mut Project, dice: &mut Dice) -> String {
    let all: Vec<Clip> = scenes(p).into_iter().cloned().collect();
    let Some(scene) = all.get(dice.below(all.len() as u64) as usize) else { return "nothing".into() };
    let inside = p.compound(scene.compound.unwrap()).unwrap();
    let pictures = inside.sequence.tracks.iter().flat_map(|t| &t.clips).filter(|c| c.cover.is_none());
    let pictures: Vec<Clip> = pictures.cloned().collect();
    let picture = pictures.get(dice.below(2 * pictures.len() as u64 + 1) as usize);
    let (c, open) = picture.map_or((scene, p.canvases[0].id), |c| (c, inside.id));
    let (at, cut) = (dice.below(600) * 10, c.start_ms + dice.below(c.len_ms()));
    let which = dice.below(6);
    let (canvases, compounds) = (p.canvases.clone(), p.compounds.clone());
    let mut s = p.seq_mut(open).unwrap();
    match which {
        0 => drop(s.split(c.id, cut)),
        1 => drop(s.ripple_delete(&[c.id])),
        2 => {
            let track = s.find(c.id).unwrap().0;
            s.move_clip(c.id, track, at);
        }
        3 => s.trim_end(c.id, cut),
        4 => s.trim_start(c.id, cut),
        _ => drop(s.set_speed(c.id, 1.5)),
    }
    p.settle(&Before { canvases: &canvases, compounds: &compounds });
    let what = ["split", "ripple delete", "move", "trim the end of", "trim the start of", "speed up"];
    let of = if picture.is_some() { "a picture in " } else { "" };
    format!("{} {of}{}–{} ({cut}, {at})", what[which as usize], scene.start_ms, scene.end_ms())
}

#[test]
fn no_run_of_edits_to_a_shows_scenes_or_inside_them_uncovers_a_cut() {
    // (kept to the end: its folder says where the cuts are)
    let show = Show::new(Live::Fade, 400).cut(two_cuts());
    let opened = show.open();
    assert_eq!(leaks(&opened, &CUTS), NONE, "as opened");
    assert_rest_shows(&opened, &[(0, 1_400), (1_900, 2_900), (3_500, 4_000)]);
    let mut dice = Dice(0x2545_F491_4F6C_DD1D);
    for _ in 0..300 {
        let mut p = opened.clone();
        let mut did = Vec::new();
        for _ in 0..4 {
            did.push(any_edit(&mut p, &mut dice));
            assert_eq!(leaks(&p, &CUTS), NONE, "after {did:?}");
        }
    }
}

#[test]
fn an_overlay_of_the_show_isnt_seen_in_a_cut_either_also_after_an_edit() {
    let mut show = Show::new(Live::Cut, 0);
    // (a scene never switched to, over them all the whole time)
    show.video(Id::new(), "Chat", "ffffff.solid", FULL, &[(0, 4_000)]);
    let show = show.cut(two_cuts());
    let mut p = show.open();
    assert_eq!(leaks(&p, &CUTS), NONE, "as opened");
    assert_rest_shows(&p, &[(0, 1_400), (1_900, 2_900), (3_500, 4_000)]);
    let talking = scenes(&p)[0].id;
    edit(&mut p, |s| {
        let rest = s.split(talking, 700).unwrap();
        assert!(s.ripple_delete(&[talking]));
        assert!(s.clip(rest).is_some());
    });
    assert_eq!(leaks(&p, &CUTS), NONE, "the first 700 ms deleted");
}

#[test]
fn a_privacy_cut_is_black_all_through_a_switch_between_scenes() {
    let kinds = [Live::Fade, Live::Move, Live::Slide, Live::Wipe, Live::Look(TransitionLook::Iris)];
    for kind in kinds {
        let show = Show::new(kind, 600).cut(json!([{"from_ms": 1_900, "to_ms": 2_800}]));
        let p = show.open();
        let Some(mut r) = renderer(p.first()) else { return };
        for t in [1_950, 2_100, 2_299, 2_300, 2_450, 2_590, 2_700] {
            let f = r.frame(t);
            for (x, y) in [(5, 5), (80, 90), (160, 90), (240, 90), (315, 175)] {
                assert!(near(px(&f, 320, x, y), [0; 3], 2), "{kind:?} at {t} ({x}, {y}): {:?}", px(&f, 320, x, y));
            }
        }
        assert!(near(px(&r.frame(1_000), 320, 160, 90), [255, 0, 0], 6), "{kind:?}: the show before it");
    }
}

#[test]
fn a_move_between_scenes_glides_a_source_in_both_from_its_old_place_to_its_new_one() {
    let mut show = Show::new(Live::Move, 800);
    let (talking, slides) = (show.talking, show.slides);
    let left = Place { x: 0.0, y: 0.25, w: 0.3, h: 0.3, ..FULL };
    let cam = show.video(talking, "Cam", "00ff00.solid", left, &[(0, 2_800)]);
    show.shows(slides, "Cam", cam, Place { x: 0.7, ..left }, &[(2_000, 4_000)]);
    let p = show.open();
    let Some(mut r) = renderer(p.first()) else { return };
    let green = |f: &[u8], x: u32| near(px(f, 320, x, 72), [0, 255, 0], 30);
    let mut seen = |t: u64| {
        let f = r.frame(t);
        [48, 160, 272].map(|x| green(&f, x))
    };
    assert_eq!(seen(1_900), [true, false, false], "where Talking has it");
    assert_eq!(seen(2_400), [false, true, false], "halfway there, and only there");
    assert_eq!(seen(2_900), [false, false, true], "where Slides has it");
}

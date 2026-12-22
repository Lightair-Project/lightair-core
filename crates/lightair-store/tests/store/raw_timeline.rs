//! What a raw recording keeps of the show (`timeline.json`): every object of the scenes on air
//! with when it showed and where, the scene switches with their transitions, text edited live,
//! and nothing secret of a widget. Times are given, as the app gives the take's own clock.

use std::path::Path;
use std::sync::Arc;

use lightair_model::{Id, Layout, Object, Scene, Source, TransitionKind, TransitionSettings, Workspace};
use lightair_store::privacy_cuts::CutsRecorder;
use lightair_store::raw_timeline::{Handling, Place, TimedObject, Timeline, TimelineRecorder, handling};
use lightair_store::studio_take_scene::{StudioTakeScene, What};
use serde_json::{Value, json};

/// A show being changed as a person would, one 1920×1080 canvas.
pub struct Show {
    pub ws: Workspace,
    canvas: Id,
}

impl Show {
    pub fn new() -> Show {
        let ws = Workspace::new("Show");
        let canvas = ws.primary_canvas().id;
        assert_eq!((ws.primary_canvas().width, ws.primary_canvas().height), (1920, 1080));
        Show { ws, canvas }
    }

    pub fn source(&mut self, name: &str, kind: &str, settings: Value) -> Id {
        let s = Source::new(name, kind, settings);
        let id = s.id;
        self.ws.sources.insert(id, Arc::new(s));
        id
    }

    /// A scene of `objects`, bottom first: name, source, box (canvas pixels).
    pub fn scene(&mut self, name: &str, objects: &[(&str, Id, [f32; 4])]) -> Id {
        let mut s = Scene::new(name);
        for (name, source, [x, y, w, h]) in objects {
            s.objects.push(Object::new(*name, *source, [(self.canvas, Layout::boxed(*x, *y, *w, *h))]));
        }
        let id = s.id;
        self.ws.scenes.push(Arc::new(s));
        id
    }

    /// Changes where the object called `name` is, wherever it is.
    pub fn layout(&mut self, name: &str, f: impl FnOnce(&mut Layout)) {
        let canvas = self.canvas;
        let o = self.ws.scenes.iter_mut().flat_map(|s| Arc::make_mut(s).objects.iter_mut()).find(|o| o.name == name);
        f(o.expect("the object").layouts.get_mut(&canvas).unwrap());
    }

    pub fn set(&mut self, source: Id, key: &str, v: Value) {
        Arc::make_mut(self.ws.sources.get_mut(&source).unwrap()).settings[key] = v;
    }
}

const FULL: [f32; 4] = [0.0, 0.0, 1920.0, 1080.0];

fn object<'a>(t: &'a Timeline, name: &str) -> &'a TimedObject {
    t.objects.iter().find(|o| o.name == name).unwrap_or_else(|| panic!("no {name} in {:?}", names(t)))
}

fn names(t: &Timeline) -> Vec<&str> {
    t.objects.iter().map(|o| o.name.as_str()).collect()
}

/// When an object showed: (from, to).
fn shown(o: &TimedObject) -> Vec<(u64, u64)> {
    o.shown.iter().map(|s| (s.from_ms, s.to_ms)).collect()
}

/// A place in canvas pixels, rounded.
fn at(p: &Place) -> [i32; 4] {
    [p.x * 1920.0, p.y * 1080.0, p.w * 1920.0, p.h * 1080.0].map(|v| v.round() as i32)
}

fn text(s: &What) -> &str {
    match s {
        What::StyledText { settings } => settings["text"].as_str().unwrap(),
        other => panic!("not text: {other:?}"),
    }
}

#[test]
fn an_object_hidden_shown_again_and_moved_comes_back_at_its_times_and_places() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Show::new();
    let cam = s.source("Cam", "browser_source", json!({"url": "https://example.com"}));
    s.ws.program = Some(s.scene("Main", &[("Page", cam, [100.0, 50.0, 400.0, 300.0])]));
    let mut r = TimelineRecorder::start(&s.ws, dir.path());
    s.layout("Page", |l| l.visible = false);
    r.note(&s.ws, 2_000);
    s.layout("Page", |l| l.visible = true);
    r.note(&s.ws, 5_000);
    s.layout("Page", |l| (l.x, l.rotation) = (900.0, 15.0));
    r.note(&s.ws, 7_000);
    r.finish(9_000);

    let t = Timeline::read(dir.path()).expect("written into the take");
    assert_eq!((t.canvas, t.duration_ms), ((1920, 1080), 9_000));
    let o = object(&t, "Page");
    assert_eq!(shown(o), [(0, 2_000), (5_000, 9_000)]);
    let places: Vec<_> = o.shown[1].places.iter().map(|(ms, p)| (*ms, at(p), p.rotation)).collect();
    assert_eq!(places, [(5_000, [100, 50, 400, 300], 0.0), (7_000, [900, 50, 400, 300], 15.0)]);
}

#[test]
fn a_drag_is_kept_as_where_it_ended_not_every_step() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Show::new();
    let c = s.source("Red", "color_source_v3", json!({"color": 0xFF0000FFu32}));
    s.ws.program = Some(s.scene("Main", &[("Red", c, [0.0, 0.0, 200.0, 100.0])]));
    let mut r = TimelineRecorder::start(&s.ws, dir.path());
    for (ms, x) in [(1_000, 10.0), (1_010, 20.0), (1_020, 30.0), (1_030, 40.0)] {
        s.layout("Red", |l| l.x = x);
        r.note(&s.ws, ms);
    }
    let t = r.finish(2_000);
    let places: Vec<_> = object(&t, "Red").shown[0].places.iter().map(|(ms, p)| (*ms, at(p)[0])).collect();
    assert_eq!(places, [(0, 0), (1_000, 40)]);
}

#[test]
fn a_scene_switch_keeps_what_goes_through_the_transition_and_fades_in_what_comes() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Show::new();
    let (a, b) = (s.source("A", "ffmpeg_source", json!({})), s.source("B", "ffmpeg_source", json!({})));
    let logo = s.source("Logo", "color_source_v3", json!({}));
    let (one, two) = (s.scene("One", &[("A", a, FULL)]), s.scene("Two", &[("B", b, FULL)]));
    let over = s.scene("Overlay", &[("Logo", logo, [0.0, 0.0, 100.0, 100.0])]);
    s.ws.show.overlays = vec![over];
    s.ws.program = Some(one);
    s.ws.transition = TransitionSettings { kind: TransitionKind::Fade, duration_ms: 600, ..Default::default() };
    let mut r = TimelineRecorder::start(&s.ws, dir.path());
    s.ws.program = Some(two);
    r.note(&s.ws, 4_000);
    let t = r.finish(10_000);

    let (went, came) = (&object(&t, "A").shown[0], &object(&t, "B").shown[0]);
    assert_eq!((went.from_ms, went.to_ms, went.fade_out_ms), (0, 4_600, 600), "it stays through the transition");
    assert_eq!((came.from_ms, came.to_ms, came.fade_in_ms), (4_000, 10_000, 600));
    assert_eq!(shown(object(&t, "Logo")), [(0, 10_000)], "the show's overlay is on every scene");
    let w = &t.switches[0];
    assert_eq!((w.at_ms, w.from, w.to, w.name.as_str()), (4_000, Some(one), two, "Two"));
    assert_eq!((w.transition.kind, w.transition.duration_ms), (TransitionKind::Fade, 600));
}

#[test]
fn a_switch_with_a_cut_leaves_no_overlap() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Show::new();
    let (a, b) = (s.source("A", "ffmpeg_source", json!({})), s.source("B", "ffmpeg_source", json!({})));
    let (one, two) = (s.scene("One", &[("A", a, FULL)]), s.scene("Two", &[("B", b, FULL)]));
    s.ws.program = Some(one);
    s.ws.transition = TransitionSettings { kind: TransitionKind::Cut, duration_ms: 600, ..Default::default() };
    let mut r = TimelineRecorder::start(&s.ws, dir.path());
    s.ws.program = Some(two);
    r.note(&s.ws, 4_000);
    let t = r.finish(10_000);
    assert_eq!((shown(object(&t, "A")), shown(object(&t, "B"))), (vec![(0, 4_000)], vec![(4_000, 10_000)]));
}

#[test]
fn groups_are_taken_apart_with_each_picture_where_it_was_on_the_canvas() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Show::new();
    let c = s.source("Logo", "color_source_v3", json!({}));
    let canvas = s.canvas;
    let mut scene = Scene::new("Main");
    let group = Object::empty("Group", [(canvas, (500.0, 300.0))]);
    let mut logo = Object::new("Logo", c, [(canvas, Layout::boxed(-50.0, -25.0, 100.0, 50.0))]);
    logo.parent = Some(group.id);
    scene.objects = vec![group, logo];
    s.ws.program = Some(scene.id);
    s.ws.scenes.push(Arc::new(scene));

    let t = TimelineRecorder::start(&s.ws, dir.path()).finish(1_000);

    assert_eq!(names(&t), ["Logo"], "the group itself has no picture");
    assert_eq!(at(&object(&t, "Logo").shown[0].places[0].1), [450, 275, 100, 50]);
}

#[test]
fn text_edited_live_starts_a_stretch_with_its_new_words() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Show::new();
    let title = s.source("Title", "text_ft2_source_v2", json!({"text": "Hello"}));
    s.ws.program = Some(s.scene("Main", &[("Title", title, [0.0, 0.0, 500.0, 80.0])]));
    let mut r = TimelineRecorder::start(&s.ws, dir.path());
    s.set(title, "text", json!("Goodbye"));
    r.note(&s.ws, 3_000);
    let t = r.finish(5_000);
    let o = object(&t, "Title");
    let said: Vec<_> = o.shown.iter().map(|x| (x.from_ms, x.to_ms, text(x.what.as_ref().unwrap_or(&o.what)))).collect();
    assert_eq!(said, [(0, 3_000, "Hello"), (3_000, 5_000, "Goodbye")]);
}

#[test]
fn an_object_that_never_showed_is_still_listed() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Show::new();
    let c = s.source("Secret plan", "color_source_v3", json!({}));
    s.ws.program = Some(s.scene("Main", &[("Later", c, FULL)]));
    s.layout("Later", |l| l.visible = false);
    let t = TimelineRecorder::start(&s.ws, dir.path()).finish(1_000);
    assert_eq!(shown(object(&t, "Later")), []);
}

#[test]
fn a_picture_is_kept_in_the_take_after_its_own_file_is_gone() {
    let (dir, from) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let file = from.path().join("logo.png");
    std::fs::write(&file, b"the logo").unwrap();
    let mut s = Show::new();
    let logo = s.source("Logo", "image_source", json!({"file": file}));
    s.ws.program = Some(s.scene("Main", &[("Logo", logo, FULL)]));
    let t = TimelineRecorder::start(&s.ws, dir.path()).finish(1_000);
    std::fs::remove_file(&file).unwrap();
    let What::Image { file } = &object(&t, "Logo").what else { panic!("{:?}", t.objects) };
    assert_eq!(std::fs::read(dir.path().join(file)).unwrap(), b"the logo");
}

#[test]
fn whatever_moves_by_itself_is_recorded_and_only_sound_is_left_to_the_mixer() {
    let of = |kind: &str, settings: Value| handling(&Source::new("S", kind, settings));
    for kind in ["browser_source", "ffmpeg_source", "ndi_source", "a_kind_from_a_later_version"] {
        assert_eq!(of(kind, json!({})), Handling::Recorded, "{kind}");
    }
    assert_eq!(of("image_source", json!({"file": "/a/dance.GIF"})), Handling::Recorded, "an animated picture");
    assert_eq!(of("image_source", json!({"file": "/a/logo.png"})), Handling::Carried);
    assert_eq!(of("text_ft2_source_v2", json!({})), Handling::Carried);
    assert_eq!(of("lightair_soundboard", json!({})), Handling::Sound);
}

#[test]
fn a_widget_that_stops_being_kept_as_data_is_recorded_from_then_on() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Show::new();
    let chat = s.source("Chat", "browser_source", json!({"widget": {"id": "w1", "kind": "chat-box", "key": "k"}}));
    s.ws.program = Some(s.scene("Main", &[("Chat", chat, FULL)]));
    let mut r = TimelineRecorder::new(&s.ws, dir.path());
    r.kept_as_data(chat, format!("widgets/{chat}"), json!([]));
    r.note(&s.ws, 0);
    assert_eq!(r.recorded_showing(), [], "no picture of it is wanted while it's data");
    r.kept_as_picture(chat, "Chat".into(), "its code was changed during the take".into());
    r.note(&s.ws, 3_000);
    assert_eq!(r.recorded_showing().iter().map(|w| w.0).collect::<Vec<_>>(), [chat], "its picture is, from now");
    let t = r.finish(5_000);

    let o = object(&t, "Chat");
    let kept: Vec<_> = o.shown.iter().map(|x| (x.from_ms, x.to_ms, x.what.clone().unwrap_or(o.what.clone()))).collect();
    let (data, picture) =
        (What::Widget { source: chat, folder: format!("widgets/{chat}") }, What::Recorded { source: chat });
    assert_eq!(kept, [(0, 3_000, data), (3_000, 5_000, picture)]);
    assert_eq!(t.pictures.iter().map(|p| (p.0, p.1.as_str())).collect::<Vec<_>>(), [(chat, "Chat")], "and says so");
}

/// Everything written into the take, as text.
fn written(folder: &Path) -> String {
    let mut out = String::new();
    for e in std::fs::read_dir(folder).unwrap().flatten() {
        if e.path().is_dir() {
            out += &written(&e.path());
        } else {
            out += &String::from_utf8_lossy(&std::fs::read(e.path()).unwrap());
        }
    }
    out
}

/// A take with everything it keeps of a show whose sources hold secrets in every place they can: a
/// widget, a browser source, a stream and a text, on air and in a privacy cut's slate.
fn take_of_a_secretive_show() -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Show::new();
    let widget = s.source(
        "Donations",
        "browser_source",
        json!({"url": "lightair://widget/w1?key=SECRET-key", "width": 800,
               "css": "body { background: url(https://cdn.example.com/a.png?token=SECRET-widget-css) }",
               "widget": {"id": "w1", "kind": "custom", "key": "SECRET-key",
                          "fields": {"apiToken": "SECRET-field", "feed": "https://api.example.com/v1?token=SECRET-feed"},
                          "custom": {"html": "", "css": "", "js": "lightair.fetch(lightair.fields.feed)", "fields": ""}}}),
    );
    let page = |n: &str| {
        json!({"url": format!("https://user:SECRET-login-{n}@alerts.example.com/SECRET-path-{n}?t=SECRET-query-{n}"),
               "css": format!("@import 'https://fonts.example.com/SECRET-css-{n}.css'; .a {{ color: red }}"),
               "headers": [{"Authorization": format!("SECRET-header-{n}")}]})
    };
    let alerts = s.source("Alerts", "browser_source", page("air"));
    let slate = s.source("Slate page", "browser_source", page("slate"));
    let stream = json!({"input": "srt://relay.example.com:9000?passphrase=SECRET-srt", "is_local_file": false});
    let stream = s.source("Feed", "ffmpeg_source", stream);
    let words = json!({"text": "Hello", "feed_url": "https://words.example.com/SECRET-text"});
    let title = s.source("Title", "text_ft2_source_v2", words);
    s.ws.program = Some(s.scene(
        "Main",
        &[
            ("Donations", widget, FULL),
            ("https://alerts.example.com/SECRET-name", alerts, FULL),
            ("Feed", stream, FULL),
            ("Title", title, FULL),
        ],
    ));
    let back = s.scene("Back", &[("wss://slate.example.com/SECRET-slate-name", slate, FULL)]);

    let mut cuts = CutsRecorder::new(dir.path());
    let mut r = TimelineRecorder::new(&s.ws, dir.path());
    r.kept_as_data(widget, format!("widgets/{widget}"), Value::Null);
    r.note(&s.ws, 0);
    cuts.note(Some(Some(back)), &s.ws, 500).unwrap();
    r.finish(1_000);
    cuts.finish(1_000).unwrap();
    StudioTakeScene::of(&s.ws, dir.path()).unwrap().write(dir.path()).unwrap();
    let all = written(dir.path());
    (dir, all)
}

#[test]
fn nothing_secret_of_a_shows_sources_is_in_what_the_take_keeps_of_it() {
    let (dir, all) = take_of_a_secretive_show();
    for file in ["timeline.json", "slate.json", "scene.json"] {
        assert!(dir.path().join(file).is_file(), "{file} is written");
    }
    let found: Vec<&str> =
        all.match_indices("SECRET-").map(|(i, _)| all[i..].split(['"', '?', ' ']).next().unwrap()).collect();
    assert!(found.is_empty(), "{found:?}");
    // where each address goes is kept, and what the text says
    for kept in ["https://alerts.example.com", "https://fonts.example.com", "srt://relay.example.com:9000", "Hello"] {
        assert!(all.contains(kept), "{kept}");
    }
}

#[test]
fn a_scenes_name_keeps_nothing_secret_and_an_ordinary_one_is_as_written() {
    const ORDINARY: &str = "Q&A: Maya / Sam = 16:9";
    let dir = tempfile::tempdir().unwrap();
    let mut s = Show::new();
    let c = s.source("Red", "color_source_v3", json!({}));
    let names = ["Start", "https://example.com/SECRET-address", "Alerts token=SECRET-value", ORDINARY];
    let scenes = names.map(|n| s.scene(n, &[("Red", c, FULL)]));
    s.ws.program = Some(scenes[0]);
    let mut r = TimelineRecorder::start(&s.ws, dir.path());
    for (i, scene) in scenes.iter().enumerate().skip(1) {
        s.ws.program = Some(*scene);
        r.note(&s.ws, i as u64 * 500);
    }
    r.finish(3_000);
    let t = Timeline::read(dir.path()).unwrap();
    let kept: Vec<&str> = t.switches.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(kept, ["https://example.com", "Alerts token=", ORDINARY]);
    assert!(!written(dir.path()).contains("SECRET-"));
}

#[test]
fn a_take_that_stops_abruptly_keeps_its_show_as_last_saved() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Show::new();
    let (a, b) = (s.source("A", "ffmpeg_source", json!({})), s.source("B", "ffmpeg_source", json!({})));
    let (one, two) = (s.scene("One", &[("A", a, FULL)]), s.scene("Two", &[("B", b, FULL)]));
    s.ws.program = Some(one);
    s.ws.transition = TransitionSettings { kind: TransitionKind::Cut, ..Default::default() };
    let mut r = TimelineRecorder::start(&s.ws, dir.path());
    r.save(1_000).unwrap();
    s.ws.program = Some(two);
    r.note(&s.ws, 2_000);
    r.save(3_000).unwrap();
    // (no finish: Lightair ended here)
    drop(r);
    let t = Timeline::read(dir.path()).expect("what was saved");
    assert_eq!(t.duration_ms, 3_000);
    assert_eq!((shown(object(&t, "A")), shown(object(&t, "B"))), (vec![(0, 2_000)], vec![(2_000, 3_000)]));
}

#[test]
fn a_show_is_told_as_each_time_a_scene_was_on_air_with_its_transitions() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Show::new();
    let c = s.source("Red", "color_source_v3", json!({}));
    let [one, two, three] = ["One", "Two", "Three"].map(|n| s.scene(n, &[("Red", c, FULL)]));
    s.ws.program = Some(one);
    s.ws.transition = TransitionSettings { kind: TransitionKind::Fade, duration_ms: 600, ..Default::default() };
    let mut r = TimelineRecorder::start(&s.ws, dir.path());
    // Three for no time at all on the way to Two; back to One, and on again before that fade is over
    for (scene, ms) in [(three, 4_000), (two, 4_000), (one, 6_000), (three, 6_200)] {
        s.ws.program = Some(scene);
        r.note(&s.ws, ms);
    }
    let t = r.finish(10_000);
    let visits = t.visits(|_| None);
    let told: Vec<_> = visits
        .iter()
        .map(|v| (v.name.as_str(), v.from_ms, v.to_ms, v.switch.as_ref().map(|(_, took)| *took)))
        .collect();
    assert_eq!(
        told,
        [
            ("One", 0, 4_600, None),
            ("Two", 4_000, 6_200, Some(600)),
            ("One", 6_000, 6_800, Some(200)),
            ("Three", 6_200, 10_000, Some(600)),
        ],
        "each from when it came on until it was gone"
    );
}

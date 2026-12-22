//! A raw recording opened in the Editor as it went on air: each object on a track of its own at
//! its times and places, moves and transitions as they were, what was never shown kept hidden, a
//! guest's own recording where their object was. The takes are folders made here, their videos
//! made-up media (`backend.rs`).

use std::path::{Path, PathBuf};

use lightair_model::Id;
use lightair_render::guests::GuestOf;
use lightair_render::raw_layout;
use lightair_render::sequence::{Content, Media, MediaKind, Part, Project, Track, TrackKind};
use lightair_store::raw_guests::GuestKind;
use lightair_store::raw_timeline::{Look, Place, Stretch, TimedObject, Timeline};
use lightair_store::studio_take_scene::What;
use serde_json::{Value, json};

use crate::project;

/// A raw recording's folder being made: its canvas 1920×1080, its videos and its objects.
pub struct Take {
    _dir: tempfile::TempDir,
    pub folder: PathBuf,
    pub doc: Value,
    pub timeline: Timeline,
}

impl Take {
    pub fn new(duration_ms: u64) -> Take {
        crate::backend::install();
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("Raw 1.lightair-raw");
        std::fs::create_dir(&folder).unwrap();
        Take {
            _dir: dir,
            folder,
            doc: json!({"started_ms": 0, "duration_ms": duration_ms, "video": [], "guests": []}),
            timeline: Timeline {
                canvas: (1920, 1080),
                duration_ms,
                program: None,
                objects: Vec::new(),
                switches: Vec::new(),
                pictures: Vec::new(),
                ..Timeline::default()
            },
        }
    }

    /// A video in the take with an object across the frame that showed it at `shown` (from, to):
    /// its source. `more` goes in `take.json`'s entry.
    pub fn video(&mut self, name: &str, file: &str, shown: &[(u64, u64)], more: Value) -> Id {
        let source = Id::new();
        self.entry(name, file, source, more);
        self.object(name, source, What::Recorded { source }, FULL, shown);
        source
    }

    pub fn entry(&mut self, name: &str, file: &str, source: Id, more: Value) {
        let mut e = json!({"name": name, "file": file, "kind": "video", "input": source, "start_ms": 0});
        e.as_object_mut().unwrap().extend(more.as_object().cloned().unwrap_or_default());
        self.doc["video"].as_array_mut().unwrap().push(e);
    }

    pub fn object(&mut self, name: &str, source: Id, what: What, place: Place, shown: &[(u64, u64)]) {
        self.timeline.objects.push(TimedObject {
            link: None,
            id: Id::new(),
            name: name.into(),
            scene: Id::nil(),
            source,
            kind: String::new(),
            what,
            settings: Value::Null,
            effects: Value::Null,
            look: Look::default(),
            place,
            shown: shown.iter().map(|(a, b)| stretch(*a, *b, place)).collect(),
            screen: None,
            looks: Vec::new(),
            shrinks: None,
        });
    }

    pub fn cuts(&self, cuts: Value) {
        std::fs::write(self.folder.join("privacy.json"), json!({"cuts": cuts}).to_string()).unwrap();
    }

    pub fn write(&self) {
        std::fs::write(self.folder.join("take.json"), self.doc.to_string()).unwrap();
        self.timeline.write(&self.folder).unwrap();
    }

    /// The take opened in a project of its own, a 320×180 canvas.
    pub fn open(&self) -> Project {
        self.open_at(0)
    }

    pub fn open_at(&self, at: u64) -> Project {
        self.write();
        let mut p = project();
        p.first_mut().add_parts(Media::studio_take_layout(&self.folder), Some(at), None, None);
        p
    }
}

pub const FULL: Place = Place { x: 0.0, y: 0.0, w: 1.0, h: 1.0, rotation: 0.0, opacity: 1.0 };

pub fn stretch(from_ms: u64, to_ms: u64, place: Place) -> Stretch {
    Stretch { from_ms, to_ms, places: vec![(from_ms, place)], fade_in_ms: 0, fade_out_ms: 0, what: None }
}

fn track<'a>(p: &'a Project, name: &str) -> &'a Track {
    let all = &p.canvases[0].sequence.tracks;
    let names: Vec<_> = all.iter().map(|t| t.name.clone()).collect();
    all.iter().find(|t| t.name.as_deref() == Some(name)).unwrap_or_else(|| panic!("no track {name} in {names:?}"))
}

/// Its clips: (start, end, from where in the file).
fn clips(t: &Track) -> Vec<(u64, u64, u64)> {
    t.clips.iter().map(|c| (c.start_ms, c.end_ms(), c.in_ms)).collect()
}

/// The middle and size of a clip's picture at `t` on the 320×180 canvas (made-up videos fill it
/// at scale 1).
fn drawn(t: &Track, at: u64) -> [f32; 3] {
    let c = t.clips.iter().find(|c| (c.start_ms..c.end_ms()).contains(&at)).expect("a clip there");
    let tr = c.transform_at(at);
    [160.0 + tr.x, 90.0 + tr.y, tr.scale].map(|v| (v * 100.0).round() / 100.0)
}

#[test]
fn objects_open_on_tracks_of_their_own_at_their_times_and_places_from_where_their_files_were() {
    let mut take = Take::new(4_000);
    take.video("Game", "ff0000.solid", &[(0, 4_000)], json!({}));
    // a quarter of the frame at the bottom right, shown twice; its file began 500 ms in, with it
    let source = Id::new();
    let corner = Place { x: 0.5, y: 0.5, w: 0.5, h: 0.5, ..FULL };
    take.entry("Cam", "0000ff.solid", source, json!({"start_ms": 500}));
    take.object("Cam", source, What::Recorded { source }, corner, &[(500, 1_500), (2_500, 4_000)]);

    let p = take.open_at(1_000);

    assert_eq!(clips(track(&p, "Game")), [(1_000, 5_000, 0)]);
    let cam = track(&p, "Cam");
    assert_eq!(clips(cam), [(1_500, 2_500, 0), (3_500, 5_000, 2_000)], "each stretch plays its own part of the file");
    assert_eq!(drawn(cam, 2_000), [240.0, 135.0, 0.5]);
    let order: Vec<_> = p.canvases[0].sequence.tracks.iter().filter_map(|t| t.name.as_deref()).collect();
    assert_eq!(order, ["Cam", "Game"], "what was drawn over the rest is over it");
}

#[test]
fn an_object_moved_live_jumps_to_its_new_place_when_it_did() {
    let mut take = Take::new(4_000);
    take.video("Cam", "0000ff.solid", &[(1_000, 4_000)], json!({}));
    let left = Place { w: 0.5, h: 0.5, ..FULL };
    take.timeline.objects[0].shown[0].places = vec![(1_000, left), (3_000, Place { x: 0.5, ..left })];
    let p = take.open();
    let t = track(&p, "Cam");
    assert_eq!(drawn(t, 1_000), [80.0, 45.0, 0.5]);
    assert_eq!(drawn(t, 2_990), [80.0, 45.0, 0.5], "still there just before");
    assert_eq!(drawn(t, 3_000), [240.0, 45.0, 0.5]);
    assert_eq!(drawn(t, 3_900), [240.0, 45.0, 0.5]);
}

#[test]
fn a_scene_switchs_transition_is_a_fade_out_and_a_fade_in() {
    let mut take = Take::new(4_000);
    take.video("One", "ff0000.solid", &[(0, 2_400)], json!({}));
    take.video("Two", "0000ff.solid", &[(2_000, 4_000)], json!({}));
    take.timeline.objects[0].shown[0].fade_out_ms = 400;
    take.timeline.objects[1].shown[0].fade_in_ms = 400;
    let p = take.open();
    let opacity = |name: &str, at: u64| {
        let t = track(&p, name);
        t.clips[0].transform_at(at).opacity
    };
    assert_eq!((opacity("One", 1_900), opacity("One", 2_000)), (1.0, 1.0));
    assert!((opacity("One", 2_200) - 0.5).abs() < 0.02 && opacity("One", 2_399) < 0.02);
    assert!(opacity("Two", 2_000) < 0.02 && (opacity("Two", 2_200) - 0.5).abs() < 0.02);
    assert_eq!((opacity("Two", 2_400), opacity("Two", 3_900)), (1.0, 1.0));
}

#[test]
fn text_edited_live_is_text_again_with_its_words_of_each_time_and_what_never_showed_is_hidden() {
    let mut take = Take::new(4_000);
    let words = |t: &str| What::StyledText { settings: json!({"text": t, "font": {"face": "Inter", "size": 90}}) };
    let title = Place { h: 0.1, ..FULL };
    take.object("Title", Id::new(), words("Hello"), title, &[(0, 2_000), (2_000, 4_000)]);
    take.timeline.objects[0].shown[1].what = Some(words("Goodbye"));
    take.object("Spoiler", Id::new(), words("The end"), title, &[]);
    let p = take.open();

    let t = track(&p, "Title");
    let said: Vec<_> = t
        .clips
        .iter()
        .map(|c| match &c.content {
            Some(Content::Text(s)) => (c.start_ms, c.end_ms(), s.text.as_str(), s.size),
            other => panic!("not text: {other:?}"),
        })
        .collect();
    // (90 px on a canvas 1080 high is 15 on one 180 high)
    assert_eq!(said, [(0, 2_000, "Hello", 15.0), (2_000, 4_000, "Goodbye", 15.0)]);
    assert!(!t.hidden);
    let never = track(&p, "Spoiler");
    assert!(never.hidden, "never seen on air: not seen here");
    assert_eq!(clips(never).iter().map(|c| (c.0, c.1)).collect::<Vec<_>>(), [(0, 4_000)]);
}

#[test]
fn an_overlay_that_lost_its_place_in_the_shared_video_and_came_back_plays_from_both_its_files() {
    let mut take = Take::new(4_000);
    let source = Id::new();
    take.entry("Alerts", "aa0000.solid", source, json!({"start_ms": 0, "until_ms": 2_000}));
    take.entry("Alerts", "bb0000.solid", source, json!({"start_ms": 3_000}));
    take.object("Alerts", source, What::Recorded { source }, FULL, &[(0, 1_000), (3_000, 4_000)]);
    let p = take.open();
    let tracks: Vec<_> = p.canvases[0].sequence.tracks.iter().filter(|t| t.name.as_deref() == Some("Alerts")).collect();
    let mut played: Vec<_> = tracks
        .iter()
        .flat_map(|t| &t.clips)
        .map(|c| {
            let m = p.media.iter().find(|m| m.id == c.media).unwrap();
            (c.start_ms, c.end_ms(), c.in_ms, m.path.file_name().unwrap().to_str().unwrap())
        })
        .collect();
    played.sort();
    assert_eq!(played, [(0, 1_000, 0, "aa0000.solid"), (3_000, 4_000, 0, "bb0000.solid")]);
}

/// A widget's folder in the take, as `lightair_widgets::take` leaves it.
fn widget(take: &Take, folder: &str) {
    let dir = take.folder.join(folder);
    std::fs::create_dir_all(&dir).unwrap();
    let doc = json!({"format": "lightair-recorded-widget/1", "name": "Chat", "size": [400, 800], "fps": [60, 1],
                     "duration_ms": 4_000, "variables": [{"name": "size", "kind": "number", "default": 24}]});
    std::fs::write(dir.join("widget.json"), doc.to_string()).unwrap();
}

#[test]
fn a_widget_kept_as_data_until_midway_is_its_data_then_its_recorded_picture() {
    let mut take = Take::new(4_000);
    let source = Id::new();
    widget(&take, "widgets/w1");
    take.entry("Chat", "00ff00.solid", source, json!({"start_ms": 2_500}));
    let data = What::Widget { source, folder: "widgets/w1".into() };
    take.object("Chat", source, data, FULL, &[(0, 2_500), (2_500, 4_000)]);
    take.timeline.objects[0].shown[1].what = Some(What::Recorded { source });
    let p = take.open();
    let mut played: Vec<_> = p.canvases[0]
        .sequence
        .tracks
        .iter()
        .flat_map(|t| &t.clips)
        .map(|c| (c.start_ms, c.end_ms(), p.media.iter().find(|m| m.id == c.media).unwrap().kind))
        .collect();
    played.sort_by_key(|c| c.0);
    assert_eq!(played, [(0, 2_500, MediaKind::Composition), (2_500, 4_000, MediaKind::Video)]);
}

#[test]
fn why_a_widget_is_a_video_or_blank_or_missing_is_said_by_name() {
    let mut take = Take::new(4_000);
    let source = Id::new();
    take.entry("Page", "ffffff.solid", source, json!({"blank": true}));
    take.object("Goal", source, What::Widget { source, folder: "widgets/gone".into() }, FULL, &[(0, 4_000)]);
    take.timeline.pictures = vec![(source, "Ticker".into(), "it loads from the internet by itself".into())];
    take.write();
    let notes = raw_layout::widget_notes(&take.folder);
    for (name, why) in [("Ticker", "it loads from the internet by itself"), ("Page", "blank"), ("Goal", "missing")] {
        assert!(notes.iter().any(|n| n.contains(&format!("“{name}”")) && n.contains(why)), "{name}: {notes:?}");
    }
}

/// A guest with their own camera's recording in the take folder (still coming), a corner of the
/// frame on air: the take, their key.
fn with_guest() -> (Take, String) {
    let mut take = Take::new(4_000);
    take.video("Game", "ff0000.solid", &[(0, 4_000)], json!({}));
    let source = Id::new();
    let key = source.to_string();
    take.entry("Maya", "00ff00.solid", source, json!({"kind": "guest", "guest": key}));
    let corner = Place { x: 0.5, y: 0.0, w: 0.5, h: 0.5, ..FULL };
    take.object("Maya", source, What::Recorded { source }, corner, &[(0, 4_000)]);
    take.doc["guests"] = json!([{"key": key, "name": "Maya"}]);
    (take, key)
}

/// Guest `key`'s own camera file (made-up media in their folder), from `at_ms` on the take's clock.
pub fn own_camera(folder: &Path, key: &str, file: &str, at_ms: i64) -> Media {
    let mut m = Media::from_file(&folder.join("guests").join(key).join(file)).unwrap();
    m.set_guest(Some(&GuestOf {
        key: key.into(),
        name: "Maya".into(),
        colour: None,
        kind: GuestKind::Camera,
        at_ms: Some(at_ms),
        arriving: false,
        rec: "raw-0".into(),
        placed: None,
        voice: false,
        file: None,
        here_ms: None,
    }));
    m
}

#[test]
fn a_guests_own_recording_goes_where_their_object_was_and_their_picture_on_air_is_set_aside() {
    let (take, key) = with_guest();
    let rec = take.folder.join("guests").join(&key).join("raw-0");
    std::fs::create_dir_all(&rec).unwrap();
    let manifest = json!({"v": 1, "rec": "raw-0", "complete": false, "pieces": [],
        "tracks": [{"tag": 0, "kind": "camera", "container": "webm", "macStartedAt": 0, "whole": false}]});
    std::fs::write(rec.join("manifest.json"), manifest.to_string()).unwrap();
    take.write();
    let mut parts = Media::studio_take_layout(&take.folder);
    assert!(parts.iter().all(|p| p.name != "Maya"), "her picture as on air isn't placed beside her own");
    parts.push(Part::of(own_camera(&take.folder, &key, "808080.solid", 0)));
    let mut p = project();
    p.first_mut().add_parts(parts, Some(0), None, None);

    let maya = track(&p, "Maya");
    assert_eq!(maya.kind, TrackKind::Video);
    assert_eq!(drawn(maya, 1_000), [240.0, 45.0, 0.5], "where she was on air");
    let kept = p.media.iter().find(|m| m.path.ends_with("00ff00.solid")).expect("her picture as on air is kept");
    assert!(!p.canvases[0].sequence.tracks.iter().flat_map(|t| &t.clips).any(|c| c.media == kept.id), "not placed");
}

#[test]
fn a_guest_with_nothing_of_their_own_is_placed_as_on_air() {
    let (take, _) = with_guest();
    let p = take.open();
    assert_eq!(drawn(track(&p, "Maya"), 1_000), [240.0, 45.0, 0.5]);
}

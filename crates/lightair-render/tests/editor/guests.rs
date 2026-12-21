//! A raw recording's remote guests in the Editor: each guest's camera and voice on tracks of
//! their own, named and coloured for them, each at its own time; their sound as heard on the
//! call muted once their own voice is here; pauses lining their files up with the host's; a file
//! added by hand lined up by whose it is, else by when it was made, else at the start.

use std::path::Path;

use lightair_model::Id;
use lightair_render::guests::{GuestOf, guest_parts, place_added, stretches};
use lightair_render::sequence::{Media, Part, Project, TakeRole, TrackKind};
use lightair_store::raw_guests::{self, Added, GuestKind, Placed};

use crate::project;

const MAYA: u32 = 0x2F8A63;
const JO: u32 = 0x3A6FB0;

/// A guest's own file (made-up media) as the recording's guests give it.
fn guest_file(file: &str, key: &str, name: &str, colour: u32, kind: GuestKind, at_ms: i64, voice: bool) -> Part {
    let mut m = Media::from_file(Path::new(file)).unwrap();
    m.name = name.into();
    if kind.picture() && !voice {
        m.audio.clear();
    }
    m.set_guest(Some(&GuestOf {
        key: key.into(),
        name: name.into(),
        colour: Some(colour),
        kind,
        at_ms: Some(at_ms),
        arriving: false,
        rec: "raw-1766325600000".into(),
        placed: None,
        voice,
        file: None,
        here_ms: None,
    }));
    Part::of(m)
}

fn host_file(file: &str) -> Part {
    Part::of(Media::from_file(Path::new(file)).unwrap())
}

/// The host's camera and the guests: Maya's camera (silent) and her voice of its own, 1.5 s in;
/// Jo's camera with his microphone in it, 0.8 s in.
fn with_guests() -> Project {
    let mut p = project();
    let parts = vec![
        host_file("/m/0.5.cam"),
        guest_file("/m/808080.solid", "src-maya", "Maya Chen", MAYA, GuestKind::Camera, 1_500, false),
        guest_file("/m/0.3.dc", "src-maya", "Maya Chen", MAYA, GuestKind::Voice, 1_500, false),
        guest_file("/m/0.25.cam", "src-jo", "Jo Okafor", JO, GuestKind::Camera, 800, true),
    ];
    p.first_mut().add_parts(parts, Some(0), None, None);
    p
}

/// The tracks named for `name`: (kind, colour, each clip's start).
fn tracks_of(p: &Project, name: &str) -> Vec<(TrackKind, Option<u32>, Vec<u64>)> {
    p.first()
        .tracks
        .iter()
        .filter(|t| t.name.as_deref() == Some(name))
        .map(|t| (t.kind, t.colour, t.clips.iter().map(|c| c.start_ms).collect()))
        .collect()
}

#[test]
fn each_guest_gets_a_picture_track_and_a_voice_track_named_and_coloured_for_them_at_their_time() {
    let p = with_guests();
    assert_eq!(
        tracks_of(&p, "Maya Chen"),
        [(TrackKind::Video, Some(MAYA), vec![1_500]), (TrackKind::Audio, Some(MAYA), vec![1_500])]
    );
    // Jo's voice is his camera's own sound, taken apart onto a track of his
    assert_eq!(
        tracks_of(&p, "Jo Okafor"),
        [(TrackKind::Video, Some(JO), vec![800]), (TrackKind::Audio, Some(JO), vec![800])]
    );
}

#[test]
fn guests_pictures_are_cameras_of_the_take_under_the_hosts() {
    let p = with_guests();
    let s = p.first();
    let videos: Vec<_> = s.tracks.iter().filter(|t| t.kind == TrackKind::Video).collect();
    // the host's first, then the guests' (the layouts letter them B, C… after the host's)
    assert!(videos[0].name.is_none(), "{:?}", videos[0].name);
    for t in &videos[1..] {
        assert!(t.name.is_some(), "a guest's picture on an unnamed track");
        assert!(t.clips.iter().all(|c| c.role == Some(TakeRole::Camera)), "{:?}", t.name);
    }
    assert_eq!(videos.len(), 3);
}

/// A normal recording: its picture, and Maya's sound as heard on the call (its track file).
fn normal_with_maya(arriving: bool) -> (Project, Id) {
    let mut p = project();
    let mut call = Media::from_file(Path::new("/m/0.2.dc")).unwrap();
    call.set_call_of("src-maya");
    let call_media = call.id;
    let mut voice = guest_file("/m/0.3.dc", "src-maya", "Maya Chen", MAYA, GuestKind::Voice, 2_500, false);
    if let Some(m) = voice.media.as_mut() {
        let mut g = m.guest().unwrap();
        g.arriving = arriving;
        m.set_guest(Some(&g));
    }
    p.first_mut().add_parts(vec![host_file("/m/0.5.cam"), Part::of(call), voice], Some(0), None, None);
    (p, call_media)
}

fn call_muted(p: &Project, call: Id) -> bool {
    let s = p.first();
    let clips: Vec<_> = s.tracks.iter().flat_map(|t| &t.clips).filter(|c| c.media == call).collect();
    assert!(!clips.is_empty(), "the call's sound isn't placed");
    clips.iter().all(|c| c.muted)
}

#[test]
fn a_guests_sound_from_the_call_is_muted_once_their_own_voice_is_here() {
    let (p, call) = normal_with_maya(false);
    assert!(call_muted(&p, call));
    assert_eq!(tracks_of(&p, "Maya Chen"), [(TrackKind::Audio, Some(MAYA), vec![2_500])]);
}

#[test]
fn a_guests_sound_from_the_call_plays_while_their_own_voice_is_still_coming() {
    let (p, call) = normal_with_maya(true);
    assert!(!call_muted(&p, call));
}

#[test]
fn a_pause_cuts_a_guests_file_into_stretches_that_line_up_with_the_hosts() {
    // the host's files leave out a 5 s pause at 40 s; the guest's (1 s late) runs through it
    let s = stretches(1_000, 90_000, &[(40_000, 5_000)]);
    // (where on the host's clock, from where in the guest's file, how long)
    assert_eq!(s, [(1_000, 0, 39_000), (40_000, 44_000, 46_000)]);
}

#[test]
fn a_guest_who_started_before_the_recording_is_trimmed_to_it() {
    let s = stretches(-2_000, 10_000, &[]);
    assert_eq!(s, [(0, 2_000, 8_000)]);
}

#[test]
fn a_guests_file_still_coming_is_a_stand_in_from_their_start_to_the_recordings_end() {
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path();
    let started = 1_766_325_600_000i64;
    let write = |p: &Path, v: serde_json::Value| {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, v.to_string()).unwrap();
    };
    write(
        &f.join("take.json"),
        serde_json::json!({"started_ms": started, "duration_ms": 90_000, "pauses": [{"at_ms": 40_000, "len_ms": 5_000}],
                           "guests": [{"key": "src-maya", "name": "Maya Chen", "colour": MAYA}]}),
    );
    write(
        &f.join("guests/src-maya/raw-1766325600000/manifest.json"),
        serde_json::json!({"tracks": [{"tag": 0, "kind": "camera", "container": "webm", "macStartedAt": started + 1_500, "whole": false}],
                           "pieces": []}),
    );
    let parts = guest_parts(f);
    assert_eq!(parts.len(), 1);
    let m = parts[0].media.as_ref().unwrap();
    let g = m.guest().unwrap();
    assert!(m.arriving() && g.name == "Maya Chen" && g.colour == Some(MAYA) && g.at_ms == Some(1_500), "{g:?}");
    // she records until the recording stops, through its pause: 95 s on the clock, less her 1.5 s
    assert_eq!(m.duration_ms, 93_500);
}

// ---------------------------------------------------------------- Add a guest's file…

const STARTED: i64 = 1_766_325_600_000;

/// A raw recording of 90 s with Maya, whose camera started 2.5 s in (her file not here).
fn raw_with_maya() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path();
    let write = |p: &Path, v: serde_json::Value| {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, v.to_string()).unwrap();
    };
    write(
        &f.join("take.json"),
        serde_json::json!({"started_ms": STARTED, "duration_ms": 90_000,
                           "guests": [{"key": "src-maya", "name": "Maya Chen", "colour": MAYA}]}),
    );
    write(
        &f.join("guests/src-maya/raw-1766325600000/manifest.json"),
        serde_json::json!({"tracks": [{"tag": 0, "kind": "camera", "container": "webm", "macStartedAt": STARTED + 2_500, "whole": false}],
                           "pieces": []}),
    );
    dir
}

/// `bytes` copied in as Add a guest's file… does (`guests/added/<name>`), then lined up.
fn add(folder: &Path, name: &str, bytes: &[u8]) -> (Placed, Added) {
    let added = folder.join("guests/added");
    std::fs::create_dir_all(&added).unwrap();
    let file = added.join(name);
    std::fs::write(&file, bytes).unwrap();
    let placed = place_added(folder, &file);
    let kept: Added = serde_json::from_slice(&std::fs::read(raw_guests::sidecar(&file)).unwrap()).unwrap();
    (placed, kept)
}

#[test]
fn a_guests_own_file_goes_where_their_track_started() {
    let dir = raw_with_maya();
    let (placed, kept) = add(dir.path(), "Our show - Maya Chen - camera.webm", b"not read");
    assert_eq!(placed, Placed::ByGuest);
    assert_eq!((kept.guest.as_deref(), kept.at_ms), (Some("src-maya"), 2_500));
}

/// A WebM of a moment of sound, made at `created_ms` (its `DateUTC`).
fn webm_made_at(created_ms: i64) -> Vec<u8> {
    fn el(id: &[u8], body: &[u8]) -> Vec<u8> {
        let mut out = id.to_vec();
        out.push(0x01);
        out.extend_from_slice(&(body.len() as u64).to_be_bytes()[1..]);
        out.extend_from_slice(body);
        out
    }
    let since_2001_ns = (created_ms - 978_307_200_000) * 1_000_000;
    let ebml = el(&[0x1A, 0x45, 0xDF, 0xA3], &[el(&[0x42, 0x82], b"webm"), el(&[0x42, 0x87], &[4])].concat());
    let info = el(
        &[0x15, 0x49, 0xA9, 0x66],
        &[
            el(&[0x2A, 0xD7, 0xB1], &1_000_000u32.to_be_bytes()),
            el(&[0x44, 0x61], &since_2001_ns.to_be_bytes()),
            el(&[0x44, 0x89], &1_000f64.to_be_bytes()),
        ]
        .concat(),
    );
    let audio = el(&[0xE1], &[el(&[0xB5], &48_000f64.to_be_bytes()), el(&[0x9F], &[1])].concat());
    let entry = el(
        &[0xAE],
        &[el(&[0xD7], &[1]), el(&[0x73, 0xC5], &[1]), el(&[0x83], &[2]), el(&[0x86], b"A_PCM/INT/LIT"), audio].concat(),
    );
    let tracks = el(&[0x16, 0x54, 0xAE, 0x6B], &entry);
    let block = [&[0x81, 0, 0, 0x80][..], &[0; 96]].concat();
    let cluster = el(&[0x1F, 0x43, 0xB6, 0x75], &[el(&[0xE7], &[0]), el(&[0xA3], &block)].concat());
    [ebml, el(&[0x18, 0x53, 0x80, 0x67], &[info, tracks, cluster].concat())].concat()
}

#[test]
fn a_file_of_no_guest_goes_where_it_says_it_was_made() {
    let dir = raw_with_maya();
    let (placed, kept) = add(dir.path(), "IMG_0042.webm", &webm_made_at(STARTED + 4_000));
    assert_eq!(placed, Placed::ByFile);
    assert_eq!((kept.guest, kept.at_ms), (None, 4_000));
}

#[test]
fn a_file_that_says_nothing_of_when_goes_at_the_start() {
    let dir = raw_with_maya();
    let (placed, kept) = add(dir.path(), "recording.webm", b"not a file anything can read");
    assert_eq!((placed, kept.at_ms), (Placed::AtStart, 0));
}

#[test]
fn a_file_made_long_before_the_recording_isnt_lined_up_by_that() {
    // its clock was wrong, or it's another day's: at the start, to be slid into place
    let dir = raw_with_maya();
    let (placed, _) = add(dir.path(), "IMG_0043.webm", &webm_made_at(STARTED - 86_400_000));
    assert_eq!(placed, Placed::AtStart);
}

//! A raw recording's remote guests read from its folder, as lightair-guests leaves their files
//! there (`guests/<key>/<rec>/manifest.json`, the pieces, each track's file once whole).

use std::io::Read;
use std::path::{Path, PathBuf};

use lightair_store::raw_guests::{self, Added, GuestKind, Placed};
use serde_json::{Value, json};

const STARTED: i64 = 1_766_325_600_000;
const REC: &str = "raw-1766325600000";
const MAYA: &str = "src-maya";
const JO: &str = "src-jo";

fn write_json(path: &Path, v: &Value) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, v.to_string()).unwrap();
}

/// A raw recording of 90 s (and a 5 s pause) with two guests, as the take keeps them:
/// - Maya: her camera and lossless voice, started 1.5 s after the recording, still coming
///   (the camera's pieces 0 and 1 here, the voice's piece 0);
/// - Jo: his camera with his microphone in it, started 0.8 s after it, here.
fn raw() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path();
    write_json(
        &f.join("take.json"),
        &json!({"started_ms": STARTED, "duration_ms": 90_000,
                "pauses": [{"at_ms": 60_000, "len_ms": 2_000}, {"at_ms": 40_000, "len_ms": 5_000}],
                "guests": [{"key": MAYA, "name": "Maya Chen", "colour": 0x2F8A63},
                           {"key": JO, "name": "Jo Okafor", "colour": 0x3A6FB0}]}),
    );
    write_json(
        &f.join("guests").join(MAYA).join(REC).join("manifest.json"),
        &json!({"v": 1, "rec": REC, "complete": false,
                "tracks": [{"tag": 0, "kind": "camera", "container": "webm", "macStartedAt": STARTED + 1_500, "whole": false},
                           {"tag": 1, "kind": "audio", "container": "pcm", "macStartedAt": STARTED + 1_500,
                            "sampleRate": 48_000, "channels": 1, "bits": 24, "whole": false}],
                "pieces": [{"tag": 0, "n": 0, "size": 10, "ms": 1_000}, {"tag": 0, "n": 1, "size": 10, "ms": 1_000},
                           {"tag": 1, "n": 0, "size": 10, "ms": 2_000}]}),
    );
    let jo = f.join("guests").join(JO);
    write_json(
        &jo.join(REC).join("manifest.json"),
        &json!({"v": 1, "rec": REC, "complete": true,
                "tracks": [{"tag": 0, "kind": "camera", "container": "webm", "macStartedAt": STARTED + 800, "whole": true}],
                "pieces": []}),
    );
    std::fs::write(jo.join(format!("{REC}-0-camera.webm")), b"a whole file").unwrap();
    dir
}

fn guest<'a>(guests: &'a [raw_guests::RawGuest], key: &str) -> &'a raw_guests::RawGuest {
    guests.iter().find(|g| g.key == key).unwrap_or_else(|| panic!("no {key} in {guests:?}"))
}

#[test]
fn guests_come_in_the_order_the_take_kept_with_their_names_and_colours() {
    let dir = raw();
    let guests = raw_guests::read(dir.path());
    let who: Vec<(&str, &str, Option<u32>)> =
        guests.iter().map(|g| (g.key.as_str(), g.name.as_str(), g.colour)).collect();
    assert_eq!(who, [(MAYA, "Maya Chen", Some(0x2F8A63)), (JO, "Jo Okafor", Some(0x3A6FB0))]);
}

#[test]
fn each_guests_files_start_where_their_tracks_started_on_the_recordings_clock() {
    let dir = raw();
    let guests = raw_guests::read(dir.path());
    let maya = guest(&guests, MAYA);
    let camera = maya.pictures().next().unwrap();
    assert_eq!((camera.kind, camera.at_ms), (GuestKind::Camera, Some(1_500)));
    let voice = maya.voice().unwrap();
    assert_eq!((voice.kind, voice.at_ms), (GuestKind::Voice, Some(1_500)));
    assert_eq!(guest(&guests, JO).pictures().next().unwrap().at_ms, Some(800));
}

#[test]
fn a_file_still_coming_says_how_much_of_it_has_come() {
    let dir = raw();
    let guests = raw_guests::read(dir.path());
    let maya = guest(&guests, MAYA);
    assert!(maya.coming());
    let camera = maya.pictures().next().unwrap();
    assert!(!camera.here);
    assert_eq!(camera.received_ms, 2_000);
    assert!(camera.path.ends_with(format!("{REC}-0-camera.webm")), "{}", camera.path.display());
    let jo = guest(&guests, JO);
    assert!(!jo.coming() && jo.files[0].here && jo.files[0].arrived.is_some());
}

#[test]
fn a_guest_recorded_with_their_microphone_in_the_picture_has_it_as_their_voice() {
    let dir = raw();
    let guests = raw_guests::read(dir.path());
    let jo = guest(&guests, JO);
    let voice = jo.voice().unwrap();
    assert!(voice.kind == GuestKind::Camera && voice.has_voice, "{voice:?}");
    // Maya's voice is a file of its own: her camera's sound isn't her voice
    assert!(!guest(&guests, MAYA).pictures().any(|p| p.has_voice));
}

#[test]
fn a_file_added_by_hand_for_a_guest_takes_the_place_of_theirs_still_coming() {
    let dir = raw();
    let added = dir.path().join("guests").join("added");
    std::fs::create_dir_all(&added).unwrap();
    let file = added.join("Show - Maya Chen - camera.webm");
    std::fs::write(&file, b"sent another way").unwrap();
    let at = Added { guest: Some(MAYA.into()), kind: GuestKind::Camera, at_ms: 1_500, placed: Placed::ByGuest };
    raw_guests::write_added(&file, &at).unwrap();
    let guests = raw_guests::read(dir.path());
    let maya = guest(&guests, MAYA);
    let cameras: Vec<_> = maya.pictures().collect();
    assert_eq!(cameras.len(), 1, "{cameras:?}");
    assert!(cameras[0].here && cameras[0].path == file && cameras[0].added == Some(Placed::ByGuest));
    // her voice still to come stays hers
    assert!(maya.voice().is_some_and(|v| v.kind == GuestKind::Voice && !v.here));
}

#[test]
fn a_file_added_by_hand_that_isnt_a_guests_is_its_own_with_the_name_in_it() {
    let dir = raw();
    let added = dir.path().join("guests").join("added");
    std::fs::create_dir_all(&added).unwrap();
    std::fs::write(added.join("Show - Sam Lee - sound.wav"), b"x").unwrap();
    let guests = raw_guests::read(dir.path());
    let sam = guests.iter().find(|g| g.key == "added").unwrap();
    assert_eq!(sam.name, "Sam Lee");
    assert_eq!((sam.files[0].kind, sam.files[0].added), (GuestKind::Voice, Some(Placed::AtStart)));
}

#[test]
fn pauses_read_in_the_order_they_came() {
    let dir = raw();
    assert_eq!(raw_guests::pauses(dir.path()), [(40_000, 5_000), (60_000, 2_000)]);
}

#[test]
fn a_normal_recordings_guests_are_read_from_beside_its_file() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("Show 2026-12-21");
    let rec = "rec-1766325600000";
    raw_guests::write_meta(&folder, STARTED, 60_000, rec, &[(MAYA.into(), "Maya Chen".into(), 0x2F8A63)]).unwrap();
    write_json(
        &folder.join("guests").join(MAYA).join(rec).join("manifest.json"),
        &json!({"tracks": [{"tag": 0, "kind": "audio", "container": "pcm", "macStartedAt": STARTED + 2_500, "whole": false}],
                "pieces": []}),
    );
    let guests = raw_guests::read(&folder);
    let maya = guest(&guests, MAYA);
    assert_eq!(maya.name, "Maya Chen");
    assert_eq!(maya.voice().map(|v| v.at_ms), Some(Some(2_500)));
}

// ---------------------------------------------------------------- what has come, while it comes

/// Maya's camera's pieces as their files: `n` → its bytes.
fn put_piece(dir: &Path, tag: u8, n: u32, bytes: &[u8]) {
    let d = dir.join("guests").join(MAYA).join(REC);
    std::fs::write(d.join(format!("t{tag}-{n:06}.part")), bytes).unwrap();
}

fn set_pieces(dir: &Path, tag: u8, container: &str, sizes: &[(u32, usize)]) {
    let pieces: Vec<Value> =
        sizes.iter().map(|(n, size)| json!({"tag": tag, "n": n, "size": size, "ms": 1_000})).collect();
    write_json(
        &dir.join("guests").join(MAYA).join(REC).join("manifest.json"),
        &json!({"tracks": [{"tag": tag, "kind": if container == "pcm" { "audio" } else { "camera" }, "container": container,
                            "macStartedAt": STARTED + 1_500, "sampleRate": 48_000, "channels": 1, "bits": 16, "whole": false}],
                "pieces": pieces}),
    );
}

fn maya_file(dir: &Path) -> raw_guests::GuestFile {
    raw_guests::read(dir).into_iter().find(|g| g.key == MAYA).unwrap().files.into_iter().next().unwrap()
}

fn bytes(n: u8, len: usize) -> Vec<u8> {
    vec![n; len]
}

#[test]
fn what_has_come_from_the_first_piece_on_is_joined_to_play_and_grows_for_its_readers() {
    let dir = raw();
    let f = dir.path();
    // pieces 0, 1 and 3 here: 2 is missing, so only 0 and 1 can play
    set_pieces(f, 0, "webm", &[(0, 100), (1, 50), (3, 70)]);
    for (n, len) in [(0, 100), (1, 50), (3, 70)] {
        put_piece(f, 0, n, &bytes(n as u8 + 1, len));
    }
    let (first, held) = raw_guests::so_far(&maya_file(f)).unwrap();
    assert_eq!(held, 150);
    assert!(std::fs::read(&first).unwrap() == [bytes(1, 100), bytes(2, 50)].concat());
    // a player has it open; then piece 2 comes
    let mut reader = std::fs::File::open(&first).unwrap();
    let mut seen = vec![0u8; 150];
    reader.read_exact(&mut seen).unwrap();
    set_pieces(f, 0, "webm", &[(0, 100), (1, 50), (2, 30), (3, 70)]);
    put_piece(f, 0, 2, &bytes(3, 30));
    let (now, held) = raw_guests::so_far(&maya_file(f)).unwrap();
    assert_eq!(held, 250);
    assert_ne!(now, first, "it's named anew when it grows");
    let all = [bytes(1, 100), bytes(2, 50), bytes(3, 30), bytes(4, 70)].concat();
    assert!(std::fs::read(&now).unwrap() == all);
    // the player reads on from where it was into what came since
    let mut rest = Vec::new();
    reader.read_to_end(&mut rest).unwrap();
    assert!(rest == all[150..], "{} more bytes read", rest.len());
    // once the file itself is here, what was joined goes
    raw_guests::clear_so_far(&maya_file(f).path);
    let left: Vec<PathBuf> = std::fs::read_dir(f.join("guests").join(MAYA))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.to_string_lossy().contains(".sofar"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn nothing_plays_while_the_first_piece_hasnt_come() {
    let dir = raw();
    let f = dir.path();
    set_pieces(f, 0, "webm", &[(1, 50)]);
    put_piece(f, 0, 1, &bytes(2, 50));
    assert_eq!(raw_guests::so_far(&maya_file(f)), None);
}

#[test]
fn lossless_sound_that_has_come_plays_as_a_wav_of_that_length() {
    let dir = raw();
    let f = dir.path();
    set_pieces(f, 1, "pcm", &[(0, 960), (1, 480)]);
    put_piece(f, 1, 0, &bytes(9, 960));
    put_piece(f, 1, 1, &bytes(8, 480));
    let (path, held) = raw_guests::so_far(&maya_file(f)).unwrap();
    assert_eq!(held, 1_440);
    let wav = std::fs::read(&path).unwrap();
    assert_eq!(&wav[..4], b"RIFF");
    assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 48_000, "its rate");
    assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()), 1_440, "its data's length");
    assert!(wav[44..] == [bytes(9, 960), bytes(8, 480)].concat());
    assert_eq!(path.extension().unwrap(), "wav");
}

//! A raw recording's privacy cuts as its folder keeps them: when each was on, written as it
//! happens, and the slates sent meanwhile, as they were. What can't be read hides everything.

use lightair_store::privacy_cuts::{Cut, Cuts, CutsRecorder, FILE, slates};
use lightair_store::raw_timeline::{TimedObject, Timeline};
use lightair_store::studio_take_scene::What;
use serde_json::json;

use crate::raw_timeline::Show;

const BLACK: Option<Option<lightair_model::Id>> = Some(None);

fn cut(from_ms: u64, to_ms: impl Into<Option<u64>>) -> Cut {
    Cut { from_ms, to_ms: to_ms.into() }
}

#[test]
fn a_cut_is_on_disk_as_it_begins_and_runs_to_the_takes_end_until_it_ends() {
    let dir = tempfile::tempdir().unwrap();
    let ws = Show::new().ws;
    let mut r = CutsRecorder::new(dir.path());
    r.note(BLACK, &ws, 3_000).unwrap();
    // (the app stopping here leaves this)
    assert_eq!(Cuts::read(dir.path()).cuts, [cut(3_000, None)]);
    r.note(None, &ws, 5_000).unwrap();
    assert_eq!(Cuts::read(dir.path()).cuts, [cut(3_000, 5_000)]);
}

#[test]
fn a_cut_on_already_at_the_start_and_one_still_on_at_the_end_reach_both_ends() {
    let dir = tempfile::tempdir().unwrap();
    let ws = Show::new().ws;
    let mut r = CutsRecorder::new(dir.path());
    r.note(BLACK, &ws, 0).unwrap();
    r.note(None, &ws, 1_000).unwrap();
    r.note(BLACK, &ws, 8_000).unwrap();
    r.finish(10_000).unwrap();
    assert_eq!(Cuts::read(dir.path()).cuts, [cut(0, 1_000), cut(8_000, 10_000)]);
}

#[test]
fn a_privacy_file_that_cant_be_read_covers_the_whole_take_and_none_covers_nothing() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(Cuts::read(dir.path()).cuts, [], "a take with no cuts");
    for broken in ["", "{", "[]", r#"{"cuts": [{"from_ms": 10"#, r#"{"cuts": [{"from_ms": "soon"}]}"#, "{}"] {
        std::fs::write(dir.path().join(FILE), broken).unwrap();
        assert_eq!(Cuts::read(dir.path()).cuts, [cut(0, None)], "{broken:?}");
    }
}

/// A slate object's words over time: (from, to, text).
fn said(t: &Timeline) -> Vec<(u64, u64, String)> {
    let of = |o: &TimedObject| {
        let words = |w: &What| match w {
            What::StyledText { settings } => settings["text"].as_str().unwrap().to_string(),
            other => panic!("not text: {other:?}"),
        };
        o.shown.iter().map(|s| (s.from_ms, s.to_ms, words(s.what.as_ref().unwrap_or(&o.what)))).collect::<Vec<_>>()
    };
    let mut all: Vec<_> = t.objects.iter().flat_map(of).collect();
    all.sort();
    all
}

/// A show (its scene and an overlay) and two slates of text: the show, the first slate's source,
/// the slates.
fn show_with_slates() -> (Show, lightair_model::Id, [lightair_model::Id; 2]) {
    let mut s = Show::new();
    let full = [0.0, 0.0, 1920.0, 1080.0];
    let text = |s: &mut Show, words: &str| s.source(words, "text_ft2_source_v2", json!({"text": words}));
    let (live, over) = (text(&mut s, "The show"), text(&mut s, "Its overlay"));
    let (back, soon) = (text(&mut s, "Back soon"), text(&mut s, "Technical break"));
    s.ws.program = Some(s.scene("Live", &[("Live", live, full)]));
    s.ws.show.overlays = vec![s.scene("Over", &[("Over", over, full)])];
    let slates = [s.scene("Slate", &[("Back", back, full)]), s.scene("Break", &[("Break", soon, full)])];
    (s, back, slates)
}

#[test]
fn the_slates_sent_are_followed_from_one_to_the_next_with_nothing_of_the_show() {
    let dir = tempfile::tempdir().unwrap();
    let (s, _, [back, soon]) = show_with_slates();
    let mut r = CutsRecorder::new(dir.path());
    r.note(Some(Some(back)), &s.ws, 2_000).unwrap();
    r.note(Some(Some(soon)), &s.ws, 4_000).unwrap();
    r.note(BLACK, &s.ws, 6_000).unwrap();
    r.note(Some(Some(back)), &s.ws, 7_000).unwrap();
    r.note(None, &s.ws, 8_000).unwrap();
    r.finish(10_000).unwrap();

    assert_eq!(Cuts::read(dir.path()).cuts, [cut(2_000, 8_000)], "one cut, whatever it sent");
    let t = slates(dir.path()).expect("the slates sent");
    assert_eq!(
        said(&t),
        [
            (2_000, 4_000, "Back soon".to_string()),
            (4_000, 6_000, "Technical break".into()),
            (7_000, 8_000, "Back soon".into())
        ]
    );
}

#[test]
fn a_slate_edited_while_its_sent_is_followed_and_edits_after_the_cut_change_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (mut s, words, [back, _]) = show_with_slates();
    let mut r = CutsRecorder::new(dir.path());
    r.note(Some(Some(back)), &s.ws, 1_000).unwrap();
    s.set(words, "text", json!("Back in 5"));
    r.changed(&s.ws, 2_000);
    r.note(None, &s.ws, 3_000).unwrap();
    // later, the slate's words change, then its scene goes
    s.set(words, "text", json!("My address is"));
    r.changed(&s.ws, 4_000);
    s.ws.scenes.retain(|x| x.id != back);
    r.changed(&s.ws, 5_000);
    r.finish(6_000).unwrap();

    let t = slates(dir.path()).expect("the slate sent");
    assert_eq!(said(&t), [(1_000, 2_000, "Back soon".to_string()), (2_000, 3_000, "Back in 5".into())]);
}

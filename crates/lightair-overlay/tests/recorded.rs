//! A widget from a raw recording drawn again by the compositor's own code: each frame is the same
//! picture whatever order the frames are asked for in.

use std::collections::BTreeMap;
use std::sync::Arc;

use lightair_live::{ChatEvent, Kind, User};
use lightair_overlay::shown::Player;
use lightair_widgets::Instance;
use lightair_widgets::take::{Drawn, Entry, FEED, FILE, FORMAT, Pause, Recorded, Run};
use serde_json::{Value, json};

/// A `kind` widget's folder in a take of 12 s, paused for 5 s at 4 s, handed `feed`.
fn recorded(kind: &str, feed: &[(f64, Value)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let doc = Recorded {
        format: FORMAT.into(),
        name: kind.into(),
        widget: Instance::new(kind, None),
        drawn: Drawn::Native,
        size: (400, 200),
        zoom: 1.0,
        css: String::new(),
        fps: (60, 1),
        started_ms: 1_766_325_600_000,
        duration_ms: 12_000,
        pauses: vec![Pause { at_ms: 4_000, len_ms: 5_000 }],
        variables: Vec::new(),
        runs: vec![Run { from: 0.0, to: None, seed: 0, draws: false }],
        files: Default::default(),
        missing: Vec::new(),
        stopped: None,
        hash: String::new(),
    };
    std::fs::write(dir.path().join(FILE), serde_json::to_vec(&doc).unwrap()).unwrap();
    let load = json!({"type": "load", "fields": {}, "session": {}, "recents": [], "storage": {}, "data": {}});
    let all = std::iter::once((0.0, load)).chain(feed.iter().cloned());
    let lines: Vec<String> = all
        .enumerate()
        .map(|(n, (at, m))| serde_json::to_string(&Entry { n: n as u64 + 1, run: 0, at, m }).unwrap())
        .collect();
    std::fs::write(dir.path().join(FEED), lines.join("\n")).unwrap();
    dir
}

/// The frames every 500 ms, asked for in order; then checked against the same ones asked for
/// backwards and all over, of the same player.
fn frames(dir: &tempfile::TempDir) -> Vec<Arc<[u8]>> {
    let mut p = Player::open(dir.path(), &BTreeMap::new()).unwrap();
    let mut at = |i: usize| p.frame(i as f64 * 500.0).0;
    let in_order: Vec<_> = (0..24).map(&mut at).collect();
    for i in (0..24).rev().chain((0..24).map(|i| i * 7 % 24)) {
        assert!(at(i) == in_order[i], "the frame at {} ms is another picture", i * 500);
    }
    in_order
}

#[test]
fn a_counters_frames_are_the_same_in_any_order_and_change_when_it_did() {
    let count = |n: u32| json!({"type": "storage", "storage": {"value": n}});
    // at 2 s, during the pause, and a second after it
    let f = frames(&recorded("counter", &[(2_000.0, count(3)), (6_000.0, count(4)), (10_000.0, count(88))]));
    assert!(f[0] == f[3] && f[5] == f[7] && f[9] == f[10] && f[11] == f[23], "nothing changes between");
    assert!(f[3] != f[5], "at 2 s");
    assert!(f[7] != f[9], "after the pause: what came during it");
    assert!(f[10] != f[11], "at 5 s of the files");
}

#[test]
fn an_alert_shows_for_its_time_and_goes_in_any_order_of_frames() {
    let mut e = ChatEvent::new("twitch", "me", Kind::Follow);
    e.id = 1;
    e.user = Some(User {
        id: "u1".into(),
        login: "maya".into(),
        display_name: "Maya".into(),
        color: None,
        roles: Vec::new(),
        badges: Vec::new(),
    });
    let duration = json!({"type": "fields", "fields": {"duration": 2, "followEnabled": true}});
    let alert = json!({"type": "alert", "event": e});
    let f = frames(&recorded("alert-box", &[(100.0, duration), (1_000.0, alert)]));
    let empty = |i: usize| f[i].iter().all(|b| *b == 0);
    assert!(empty(1), "nothing before it");
    assert!(!empty(3) && !empty(5), "the alert, for its two seconds");
    assert!((7..24).all(empty), "and nothing after");
}

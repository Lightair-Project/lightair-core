//! Widgets kept as data in a raw recording: what's written of one (never a secret), which ones can
//! be, and its replay: the same at every moment whatever was looked at before, across the take's
//! pauses and the page being closed and opened by scene switches, with events left out or moved.
//! Pages are stood in for by WebSocket clients on the widget's own feed, as the bridge connects.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::time::{Duration, Instant};

use lightair_live::{ChatEvent, Hub, Kind};
use lightair_widgets::take::{self, Drawn, EDITS, Entry, FEED, FILE, FORMAT, Pause, Recorded, Replay, Run, State};
use lightair_widgets::take::{DECLARATION, Setup, declares, fold};
use lightair_widgets::{Custom, Instance, Widgets};
use serde_json::{Value, json};
use tungstenite::{Message, WebSocket, stream::MaybeTlsStream};

// ----------------------------------------------------------------------------------- recording

fn custom(html: &str, js: &str, fields: Value) -> Custom {
    Custom { html: html.into(), css: String::new(), js: js.into(), fields: fields.to_string(), folder: None }
}

/// The widget server with one widget in the show.
struct Show {
    w: Widgets,
    _store: tempfile::TempDir,
    take: tempfile::TempDir,
}

impl Show {
    fn new(i: &Instance) -> Show {
        let store = tempfile::tempdir().unwrap();
        let w = Widgets::start(Hub::new(), store.path().to_path_buf()).expect("the widget server starts");
        w.set_instances(vec![i.clone()]);
        Show { w, _store: store, take: tempfile::tempdir().unwrap() }
    }

    fn record(&self, i: &Instance, drawn: Drawn) -> Result<(), String> {
        self.record_with(i, drawn, "")
    }

    fn record_with(&self, i: &Instance, drawn: Drawn, css: &str) -> Result<(), String> {
        self.w.record(
            &i.id,
            &Setup {
                take: self.take.path().to_path_buf(),
                source: "src-1".into(),
                name: "Widget".into(),
                drawn,
                size: (400, 300),
                zoom: 1.0,
                css: css.into(),
                fps: (60, 1),
                started: Instant::now(),
                started_ms: 1_766_325_600_000,
            },
        )
    }

    /// Ends the recording and opens its replay.
    fn replay(&self, i: &Instance) -> Replay {
        self.w.finish_recording(&i.id, 60_000, Vec::new(), None).unwrap();
        Replay::open(&self.folder(), &BTreeMap::new()).unwrap()
    }

    fn folder(&self) -> std::path::PathBuf {
        self.take.path().join(take::FOLDER).join("src-1")
    }

    /// The page on air of `i` (Lightair's own), its first message read.
    fn page(&self, i: &Instance) -> WebSocket<MaybeTlsStream<TcpStream>> {
        let url = format!("ws://127.0.0.1:{}/w/{}/ws?key={}&own=1", self.w.port(), i.id, i.key);
        let (mut ws, _) = tungstenite::connect(url).expect("the widget's feed opens with its key");
        if let MaybeTlsStream::Plain(s) = ws.get_ref() {
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        }
        next(&mut ws, "load");
        ws
    }
}

/// The page's next message of `kind`.
fn next(ws: &mut WebSocket<MaybeTlsStream<TcpStream>>, kind: &str) -> Value {
    loop {
        if let Message::Text(t) = ws.read().expect("a message within 5 s") {
            let m: Value = serde_json::from_str(t.as_str()).unwrap();
            if m["type"] == kind {
                return m;
            }
        }
    }
}

/// Every file under `folder`, as text.
fn written(folder: &Path) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(folder).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(written(&p));
        } else {
            out.push((p.display().to_string(), String::from_utf8_lossy(&std::fs::read(&p).unwrap()).into_owned()));
        }
    }
    out
}

/// Answers one request on this machine with `body`; the port.
fn answering(body: &'static str) -> u16 {
    let l = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let Ok((mut s, _)) = l.accept() else { return };
        let mut buf = [0u8; 4096];
        let _ = s.read(&mut buf);
        let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    });
    port
}

#[test]
fn no_key_secret_setting_or_fetched_address_is_written_in_the_take() {
    const ANSWER: &str = "the answer the page was given, long enough to be a file of its own in the take's folder";
    let feed = format!("http://127.0.0.1:{}/v1/donations?token=FETCH-TOKEN-9", answering(ANSWER));
    let schema = json!({"feed": {"type": "text", "value": ""}, "apiToken": {"type": "text", "value": ""},
                        "client_secret": {"type": "text", "value": ""}, "title": {"type": "text", "value": ""}});
    let code = custom(
        &format!("{DECLARATION}<h1>{{{{title}}}}</h1><i data-t=\"{{{{apiToken}}}}\"></i>"),
        "lightair.fetch(lightair.fields.feed); var t = '{{apiToken}}', f = '{{feed}}', \
         w = 'https://user:CODE-LOGIN-5@example.com/', q = 'https://example.com/a?access_token=CODE-TOKEN-6';",
        schema,
    );
    let mut i = Instance::new("custom", Some(code));
    i.fields =
        json!({"feed": feed, "apiToken": "API-TOKEN-1", "client_secret": "CLIENT-SECRET-2", "title": "Top fans"});
    let show = Show::new(&i);
    let mut page = show.page(&i);
    let css = "body { background: url(https://cdn.example.com/a.png?token=CSS-TOKEN-7) }";
    show.record_with(&i, Drawn::Page, css).unwrap();
    page.send(Message::text(json!({"type": "fetch", "url": feed, "ref": 1}).to_string())).unwrap();
    assert_eq!(next(&mut page, "fetched")["body"], ANSWER);
    // the token changed during the take
    i.fields["apiToken"] = json!("API-TOKEN-3");
    show.w.set_instances(vec![i.clone()]);
    assert_eq!(next(&mut page, "fields")["fields"]["apiToken"], "API-TOKEN-3");
    show.w.finish_recording(&i.id, 10_000, Vec::new(), None).unwrap();

    let files = written(show.take.path());
    let has = |s: &str| files.iter().filter(|(_, t)| t.contains(s)).map(|(f, _)| f.as_str()).collect::<Vec<_>>();
    assert!(!has(ANSWER).is_empty() && !has("Top fans").is_empty(), "the take has what the widget showed");
    let written_out = ["CODE-LOGIN-5", "CODE-TOKEN-6", "CSS-TOKEN-7"];
    let given = [&i.key, "API-TOKEN-1", "CLIENT-SECRET-2", "API-TOKEN-3", "FETCH-TOKEN-9", "v1/donations"];
    for secret in given.into_iter().chain(written_out) {
        assert!(has(secret).is_empty(), "{secret} is in {:?}", has(secret));
    }
}

#[test]
fn a_take_starts_with_what_the_page_was_given_before_it_and_goes_on_with_what_came() {
    let i = Instance::new("custom", Some(custom(DECLARATION, "", json!({}))));
    let show = Show::new(&i);
    let mut page = show.page(&i);
    show.w.set_data("score", json!("before"));
    next(&mut page, "data");
    show.record(&i, Drawn::Page).unwrap();
    show.w.set_data("score", json!("during"));
    next(&mut page, "data");

    let r = show.replay(&i);

    let messages = r.payload(0)["messages"].clone();
    let (mut given, mut scores) = (Value::Null, Vec::new());
    for m in messages.as_array().unwrap() {
        fold(&mut given, &m[1]);
        scores.push(given["data"]["score"].clone());
    }
    scores.dedup();
    assert_eq!(scores, [Value::Null, json!("before"), json!("during")], "{messages}");
}

#[test]
fn a_picture_sent_whole_is_kept_once_and_shown_from_the_take() {
    use base64_png::PNG;
    let i = Instance::new("custom", Some(custom(DECLARATION, "", json!({}))));
    let show = Show::new(&i);
    show.record(&i, Drawn::Native).unwrap();
    show.w.set_data("song", json!({"title": "One", "artwork": PNG.0()}));
    show.w.set_data("song", json!({"title": "Two", "artwork": PNG.0()}));

    let r = show.replay(&i);

    let messages = r.payload(0)["messages"].clone();
    let art: Vec<String> = messages
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| Some(m[1]["value"]["artwork"].as_str()?.to_string()))
        .collect();
    assert_eq!(art.len(), 2, "{messages}");
    assert_eq!(art[0], art[1], "one file for the same picture");
    assert_eq!(std::fs::read(show.folder().join(&art[0])).expect("the file it's in"), PNG.1());
}

/// A picture as pages are handed them (a `data:` address) and its bytes.
mod base64_png {
    pub struct Png(pub fn() -> String, pub fn() -> Vec<u8>);
    pub const PNG: Png = Png(address, bytes);

    fn bytes() -> Vec<u8> {
        // (only its first bytes say what it is; the rest is any 3,000)
        let mut b = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0];
        b.extend((0..3_000u32).map(|i| (i * 7 % 251) as u8));
        b
    }

    fn address() -> String {
        const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let b = bytes();
        assert_eq!(b.len() % 3, 0, "no padding");
        let mut out = String::from("data:image/png;base64,");
        for c in b.chunks(3) {
            let n = (c[0] as u32) << 16 | (c[1] as u32) << 8 | c[2] as u32;
            out.extend([18, 12, 6, 0].map(|s| ABC[(n >> s & 63) as usize] as char));
        }
        out
    }
}

#[test]
fn a_widget_whose_code_loses_its_declaration_during_the_take_stops_being_data() {
    let mut i = Instance::new("custom", Some(custom(DECLARATION, "1", json!({}))));
    let show = Show::new(&i);
    show.record(&i, Drawn::Native).unwrap();
    assert_eq!(show.w.recording_failed(&i.id), None);
    i.fields = json!({"title": "a setting"});
    show.w.set_instances(vec![i.clone()]);
    assert_eq!(show.w.recording_failed(&i.id), None, "a setting changed: still data");
    i.custom = Some(custom("<p>", "fetch('https://example.com')", json!({})));
    show.w.set_instances(vec![i.clone()]);
    assert!(show.w.recording_failed(&i.id).is_some());
}

// ----------------------------------------------------------------------------- declaring it

#[test]
fn a_custom_widget_is_data_only_when_its_page_declares_it_has_no_network() {
    let kept = |html: &str| Instance::new("custom", Some(custom(html, "", json!({})))).kept_as_data();
    for html in [
        r#"<meta name="lightair-network" content="none">"#,
        r#"<div></div><META CONTENT='none' NAME='lightair-network' />"#,
        "<meta\n  name = lightair-network\n  content = none>",
        r#"<!-- a note --><meta name="lightair-network" content="none"><!-- another -->"#,
    ] {
        assert_eq!(kept(html), Ok(()), "{html}");
    }
    for html in [
        "<p>hi</p>",
        r#"<meta name="viewport" content="none">"#,
        r#"<meta name="lightair-network" content="all">"#,
        r#"<!-- <meta name="lightair-network" content="none"> -->"#,
        "<!--\nTake this out:\n<meta name=\"lightair-network\" content=\"none\">\n--><p>hi</p>",
        r#"<!-- never closed <meta name="lightair-network" content="none">"#,
    ] {
        assert!(kept(html).is_err(), "recorded as a video: {html}");
    }
}

#[test]
fn a_widget_that_isnt_declared_cant_be_recorded_as_data() {
    let i = Instance::new("custom", Some(custom("<p>", "", json!({}))));
    let show = Show::new(&i);
    assert!(show.record(&i, Drawn::Page).is_err());
    assert!(!show.folder().exists(), "nothing of it is written");
}

#[test]
fn built_in_widgets_are_data_and_stay_so_when_made_ones_own() {
    for b in lightair_widgets::catalog::BUILTIN {
        assert_eq!(Instance::new(b.kind, None).kept_as_data(), Ok(()), "{}", b.kind);
        let own = lightair_widgets::customize(b.kind).unwrap();
        assert_eq!(Instance::new(b.kind, Some(own)).kept_as_data(), Ok(()), "{} made one's own", b.kind);
    }
}

#[test]
fn a_manifest_declares_it_for_a_folder_and_a_package() {
    let folder = |manifest: Value, html: &str| {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("manifest.json"), manifest.to_string()).unwrap();
        std::fs::write(dir.path().join("index.html"), html).unwrap();
        lightair_widgets::import(dir.path()).unwrap()
    };
    // (a tag in a comment isn't one: the manifest still says so)
    let commented = format!("<!-- {DECLARATION} --><p>hi</p>");
    let c = folder(json!({"name": "Mine", "network": "none"}), &commented);
    assert!(declares(&c.html), "{}", c.html);
    assert!(c.html.contains("<p>hi</p>"), "its page is all there: {}", c.html);
    for other in [json!({"name": "Mine"}), json!({"network": "all"}), json!({"network": {"hosts": []}})] {
        assert!(!declares(&folder(other.clone(), "<p>hi</p>").html), "{other}");
    }
    // sent as a package, it's declared on the other side
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("Mine.lwidget");
    lightair_widgets::export(&c, "Mine", (400, 200), &path).unwrap();
    assert!(declares(&lightair_widgets::import(&path).unwrap().html));
}

// ------------------------------------------------------------------------------------- replay

/// A chat message (its number, its words).
fn message(id: u64, text: &str) -> ChatEvent {
    let mut e = ChatEvent::new("twitch", "me", Kind::Message);
    (e.id, e.ts_ms, e.text, e.native_id) = (id, id as i64, text.into(), Some(format!("n{id}")));
    e
}

fn follow(id: u64) -> ChatEvent {
    ChatEvent { kind: Kind::Follow, ..message(id, "") }
}

fn run(from: f64, to: impl Into<Option<f64>>) -> Run {
    Run { from, to: to.into(), seed: 7, draws: false }
}

/// A widget's folder in a take, made by hand: `feed` is (its run, its time in ms with pauses, the
/// message).
fn recorded(runs: Vec<Run>, pauses: Vec<Pause>, feed: &[(usize, f64, Value)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let doc = Recorded {
        format: FORMAT.into(),
        name: "Chat".into(),
        widget: Instance::new("chat-box", None),
        drawn: Drawn::Native,
        size: (400, 300),
        zoom: 1.0,
        css: String::new(),
        fps: (60, 1),
        started_ms: 0,
        duration_ms: 20_000,
        pauses,
        variables: Vec::new(),
        runs,
        files: Default::default(),
        missing: Vec::new(),
        stopped: None,
        hash: String::new(),
    };
    std::fs::write(dir.path().join(FILE), serde_json::to_vec(&doc).unwrap()).unwrap();
    let mut lines = String::new();
    for (n, (run, at, m)) in feed.iter().enumerate() {
        let e = Entry { n: n as u64 + 1, run: *run, at: *at, m: m.clone() };
        lines += &(serde_json::to_string(&e).unwrap() + "\n");
    }
    std::fs::write(dir.path().join(FEED), lines).unwrap();
    dir
}

fn open(dir: &tempfile::TempDir) -> Replay {
    Replay::open(dir.path(), &BTreeMap::new()).unwrap()
}

/// What the widget shows at `file_ms` of the take's files: everything it's drawn from.
fn shows(r: &Replay, state: &mut State, file_ms: u64) -> Value {
    r.advance(state, r.doc.wall(file_ms as f64));
    let chat: Vec<Value> = state.chat.iter().map(|e| json!([e.id, e.text, e.deleted])).collect();
    json!({"chat": chat, "session": state.session, "stored": state.stored, "fields": state.fields,
           "alert": state.alert.as_ref().map(|(e, at)| json!([e.id, at])),
           "samples": state.placeholder.as_ref().map(Vec::len)})
}

/// The numbers of the chat shown at `file_ms`.
fn ids(r: &Replay, file_ms: u64) -> Vec<u64> {
    let mut s = State::default();
    r.advance(&mut s, r.doc.wall(file_ms as f64));
    s.chat.iter().map(|e| e.id).collect()
}

/// A take with a 10 s pause at 3 s: chat before it, during it and after, an alert, a deletion, the
/// totals, storage and settings changed.
fn with_a_pause() -> tempfile::TempDir {
    let event = |e: ChatEvent| json!({"type": "event", "event": e});
    let gone = Kind::Deletion { native_id: Some("n2".into()), user_id: None };
    let load = json!({"type": "load", "fields": {"fontSize": 24}, "session": {}, "storage": {"n": 1},
                      "recents": [message(1, "before")], "data": {}, "placeholder": null});
    recorded(
        vec![run(0.0, None)],
        vec![Pause { at_ms: 3_000, len_ms: 10_000 }],
        &[
            (0, 0.0, load),
            (0, 1_000.0, event(message(2, "hello"))),
            (0, 2_000.0, event(follow(3))),
            (0, 2_100.0, json!({"type": "alert", "event": follow(3)})),
            (0, 8_000.0, event(message(4, "while paused"))),
            (0, 14_000.0, event(message(5, "after"))),
            (0, 14_500.0, json!({"type": "storage", "storage": {"n": 2}})),
            (0, 15_000.0, event(ChatEvent { kind: gone, native_id: None, ..message(6, "") })),
            (0, 16_000.0, json!({"type": "fields", "fields": {"fontSize": 40}})),
            (0, 17_000.0, json!({"type": "session", "session": {"counts": {"follow": 1}}})),
        ],
    )
}

#[test]
fn a_moment_shows_the_same_whatever_was_looked_at_before_it() {
    let dir = with_a_pause();
    let r = open(&dir);
    let times: Vec<u64> = (0..=40).map(|i| i * 200).collect();
    let mut state = State::default();
    let forwards: Vec<Value> = times.iter().map(|t| shows(&r, &mut state, *t)).collect();
    let mut different = forwards.clone();
    different.dedup();
    assert!(different.len() >= 9, "every message changes it: {}", different.len());
    // backwards, then all over, on one state
    for t in times.iter().rev().chain((0..41).map(|i| &times[i * 17 % 41])) {
        assert_eq!(shows(&r, &mut state, *t), forwards[*t as usize / 200], "at {t} ms");
    }
}

#[test]
fn what_came_during_a_pause_shows_as_soon_as_the_take_goes_on() {
    let dir = with_a_pause();
    let r = open(&dir);
    assert_eq!(ids(&r, 2_990), [1, 2, 3], "the last picture before the pause");
    assert_eq!(ids(&r, 3_000), [1, 2, 3, 4]);
    assert_eq!(ids(&r, 4_100), [1, 2, 3, 4, 5], "a second into the rest of it");
}

fn edited(dir: &tempfile::TempDir, events: Value) -> Replay {
    Replay::open(dir.path(), &BTreeMap::from([(EDITS.to_string(), events)])).unwrap()
}

#[test]
fn an_event_left_out_of_a_clip_is_gone_with_its_alert_and_the_take_keeps_it() {
    let dir = with_a_pause();
    let r = edited(&dir, json!({"1": null, "3": null}));
    assert_eq!(ids(&r, 2_500), [2], "one from before the take too");
    let mut s = State::default();
    assert_eq!(shows(&r, &mut s, 2_500)["alert"], Value::Null);
    assert_eq!(ids(&open(&dir), 2_500), [1, 2, 3]);
}

#[test]
fn an_event_moved_shows_at_its_new_time_with_its_alert_as_long_after_it() {
    let dir = with_a_pause();
    // the follow, from 2 s to 5 s of the take (past the pause)
    let r = edited(&dir, json!({"3": 5_000}));
    assert_eq!(ids(&r, 4_980), [1, 2, 4, 5]);
    assert!(ids(&r, 5_050).contains(&3));
    let alert = |ms: u64| shows(&r, &mut State::default(), ms)["alert"][0].clone();
    assert_eq!((alert(5_080), alert(5_150)), (Value::Null, json!(3)), "its alert came 100 ms after it");
    assert_eq!(ids(&r, 2_500), [1, 2], "and isn't where it was");
}

#[test]
fn a_page_closed_by_a_scene_switch_and_opened_again_is_two_replays_each_from_its_own_start() {
    let load = |recents: Value| json!({"type": "load", "fields": {}, "recents": recents, "data": {}});
    let event = |id: u64| json!({"type": "event", "event": message(id, "hi")});
    // (their messages may be written a little out of order)
    let dir = recorded(
        vec![run(-5_000.0, 4_000.0), run(6_000.0, None)],
        Vec::new(),
        &[
            (0, -5_000.0, load(json!([]))),
            (0, 1_000.0, event(1)),
            (1, 6_010.0, load(json!([message(1, "hi")]))),
            (0, 3_990.0, event(2)),
            (1, 7_000.0, event(3)),
        ],
    );
    let r = open(&dir);
    let at = |ms: f64| r.segment_at(ms);
    let (first, second) = (at(0.0).unwrap(), at(6_500.0).unwrap());
    assert_ne!(first, second);
    assert_eq!((at(3_999.0), at(5_000.0), at(100_000.0)), (Some(first), None, Some(second)));
    let given = |k: usize| {
        let p = r.payload(k);
        let all: Vec<(f64, Value)> = p["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| (m[0].as_f64().unwrap(), m[1]["event"]["id"].clone()))
            .collect();
        (p["start"].as_f64().unwrap(), all)
    };
    assert_eq!(given(first), (-5_000.0, vec![(-5_000.0, Value::Null), (1_000.0, json!(1)), (3_990.0, json!(2))]));
    assert_eq!(given(second), (6_000.0, vec![(6_010.0, Value::Null), (7_000.0, json!(3))]));
}

#[test]
fn a_long_busy_take_replayed_from_the_middle_has_what_the_page_held_by_then() {
    // twelve minutes of chat, ten messages a second, with the song and storage changing
    let mut feed = vec![(0, 0.0, json!({"type": "load", "fields": {}, "recents": [], "data": {}, "storage": {}}))];
    for i in 1..=7_200u64 {
        let m = match i % 50 {
            0 => json!({"type": "data", "key": "song", "value": i}),
            25 => json!({"type": "kept", "key": "best", "value": i}),
            _ => json!({"type": "event", "event": message(i, "hi")}),
        };
        feed.push((0, i as f64 * 100.0, m));
    }
    let dir = recorded(vec![run(0.0, None)], Vec::new(), &feed);
    let r = open(&dir);
    let last = r.segments().len() - 1;
    assert!(last > 0, "long enough to start again in the middle");
    // no moment without a replay
    assert!((0..7_200).all(|i| r.segment_at(i as f64 * 100.0).is_some()));
    let seg = &r.segments()[last];
    assert!(seg.start > 0.0 && seg.from > seg.start);

    let mut whole = Value::Null;
    feed.iter().filter(|(_, at, _)| *at <= seg.from).for_each(|(_, _, m)| fold(&mut whole, m));
    let mut from_the_middle = Value::Null;
    let p = r.payload(last);
    for m in p["messages"].as_array().unwrap().iter().filter(|m| m[0].as_f64().unwrap() <= seg.from) {
        fold(&mut from_the_middle, &m[1]);
    }
    let since = from_the_middle["since"].take();
    assert_eq!(since.as_f64(), Some(seg.start), "how long its page had been open");
    for held in ["recents", "data", "fields"] {
        assert_eq!(from_the_middle[held], whole[held], "{held}");
    }
}

#[test]
fn a_take_cut_short_in_the_middle_of_a_line_still_replays() {
    let dir = with_a_pause();
    let path = dir.path().join(FEED);
    let mut text = std::fs::read_to_string(&path).unwrap();
    text += r#"{"n": 11, "run": 0, "at": 18000, "m": {"type": "ev"#;
    std::fs::write(&path, text).unwrap();
    assert_eq!(ids(&open(&dir), 4_100), [1, 2, 3, 4, 5]);
}

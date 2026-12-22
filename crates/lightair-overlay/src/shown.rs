//! What a native widget shows from what its page would be given: chat and events, the session's
//! totals, its storage, the alert handed to it. Shared by the desktop's compositor (live) and the
//! Editor (a raw take's recorded widget, [`Player`]), so both draw the same picture.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use lightair_live::{ChatEvent, Kind};
use lightair_render::generate::Raster;
use lightair_widgets::Instance;
use lightair_widgets::session::Session;
use lightair_widgets::take::{Replay, State};
use serde_json::{Map, Value, json};

use crate::{alerts, widgets};

/// What a widget is given now.
pub struct Given<'a> {
    /// Chat and events so far, oldest first (deleted ones marked), of every platform.
    pub chat: &'a Arc<Vec<ChatEvent>>,
    /// Its totals (its platforms' only).
    pub session: &'a Session,
    /// What it stored.
    pub stored: &'a Map<String, Value>,
    /// The alert handed to it last, and how long ago (seconds).
    pub alert: Option<(&'a ChatEvent, f64)>,
    /// Its placeholder's samples while it's on, and the tests sent to it alone.
    pub placeholder: Option<&'a [ChatEvent]>,
    pub tested: &'a [ChatEvent],
    /// Now (ms since 1970).
    pub now_ms: i64,
}

/// A widget's picture now, as the native widgets draw it, with what its page would show.
pub struct Shown {
    instance: Instance,
    size: (u32, u32),
    chat: Option<Arc<Vec<ChatEvent>>>,
    alert: Option<alerts::Alert>,
    stored: Option<Map<String, Value>>,
    now_ms: i64,
}

/// What widget `i` is drawn from now: its settings with what its page would show filled in
/// (the native drawing counts some things its own way; the page's values are given instead).
pub fn prepare(i: &Instance, size: (u32, u32), given: &Given) -> Shown {
    let now_ms = given.now_ms;
    let values = widgets::values(i);
    let mut instance = i.clone();
    let mut set = |k: &str, v: Value| {
        if !instance.fields.is_object() {
            instance.fields = Value::Object(Map::new());
        }
        if let Value::Object(m) = &mut instance.fields {
            m.insert(k.into(), v);
        }
    };
    let mut chat = None;
    let mut alert = None;
    let mut stored = None;
    match i.kind.as_str() {
        "chat-box" | "event-list" => {
            chat = Some(if given.placeholder.is_none() && given.tested.is_empty() {
                given.chat.clone()
            } else {
                // the samples first (as if said before), kept on screen; the hub's events and
                // the tests sent to it alone, in the order they came
                let samples = given.placeholder.unwrap_or_default().iter();
                let mut all: Vec<ChatEvent> = samples.map(|e| ChatEvent { ts_ms: now_ms, ..e.clone() }).collect();
                let mut came: Vec<ChatEvent> = given.chat.iter().chain(given.tested).cloned().collect();
                came.sort_by_key(|e| e.ts_ms);
                all.extend(came);
                Arc::new(all)
            });
        }
        "goal" => {
            // the page's count: this session's totals, from "Already have"
            let session = given.session;
            let n = match text(&values, "counts") {
                "paid" => {
                    let currency = text(&values, "currency").to_uppercase();
                    session.totals.get(if currency.is_empty() { "USD" } else { &currency }).copied().unwrap_or(0.0)
                }
                "cheer" => session.totals.get("BITS").copied().unwrap_or(0.0),
                k => session.counts.get(k).copied().unwrap_or(0) as f64,
            };
            set("start", json!(num(&values, "start") + n));
        }
        "label" => {
            // the page's line, drawn as the label's "before there's one" text
            let mut line = label_line(&values, given.session);
            // its placeholder: a sample's name while there's none yet
            if let Some(samples) = given.placeholder
                && line == label_line(&values, &Session::default())
            {
                let mut sample = Session::default();
                for e in samples {
                    sample.add(&ChatEvent { test: false, ..e.clone() });
                }
                line = label_line(&values, &sample);
            }
            set("shows", json!(""));
            set("empty", json!(line));
        }
        "counter" => set("_value", given.stored.get("value").cloned().unwrap_or(json!(0))),
        "subathon" => stored = Some(given.stored.clone()),
        "alert-box" => {
            alert = alert_shown(&values, given);
            // the native box draws its title at 1.8 times the text size and the message at the
            // text size; the page draws the title at the text size
            set("fontSize", json!(num_or(&values, "fontSize", 44.0) / 1.8));
        }
        _ => {}
    }
    Shown { instance, size, chat, alert, stored, now_ms }
}

impl Shown {
    /// The picture: premultiplied RGBA and its size (a chat box's emotes from `emote`, where
    /// given).
    pub fn draw(&self, emote: Option<widgets::EmotePicture>) -> (Vec<u8>, (u32, u32)) {
        let values = widgets::values(&self.instance);
        let shown: Vec<ChatEvent> = match &self.chat {
            Some(chat) => {
                let hidden: Vec<String> = text(&values, "hideUsers")
                    .split(',')
                    .map(|u| u.trim().to_lowercase())
                    .filter(|u| !u.is_empty())
                    .collect();
                let hide_after = num(&values, "hideAfter");
                chat.iter()
                    .filter(|e| self.instance.hears(&e.platform))
                    .filter(|e| hide_after <= 0.0 || e.ts_ms >= self.now_ms - (hide_after * 1000.0) as i64)
                    .filter(|e| {
                        // the page hides by login, else by the name shown
                        let who = e.user.as_ref().map_or(String::new(), |u| {
                            if u.login.is_empty() { u.display_name.to_lowercase() } else { u.login.to_lowercase() }
                        });
                        !hidden.contains(&who)
                    })
                    .filter(|e| !matches!(e.kind, Kind::Deletion { .. }))
                    .cloned()
                    .collect()
            }
            None => Vec::new(),
        };
        let feed = widgets::Feed {
            chat: &shown,
            alert: self.alert.as_ref(),
            stored: self.stored.as_ref(),
            now_ms: self.now_ms,
        };
        widgets::draw_with(&self.instance, self.size, &feed, emote)
    }
}

/// What an alert box shows now: the alert on (its rules: the kinds it shows, their lines, the
/// least amounts), while it's on screen; else its placeholder's first sample it shows (held while
/// the placeholder is on); else nothing.
pub fn alert_shown(values: &Map<String, Value>, given: &Given) -> Option<alerts::Alert> {
    let settings = alert_settings(values);
    let seconds = num_or(values, "duration", 8.0).max(1.0);
    given
        .alert
        .filter(|(_, ago)| *ago < seconds)
        .and_then(|(e, _)| alerts::from_event(e, &settings))
        .or_else(|| given.placeholder?.iter().find_map(|e| alerts::from_event(e, &settings)))
}

/// An alert box's rules, from its settings.
fn alert_settings(values: &Map<String, Value>) -> alerts::Settings {
    let seconds = num_or(values, "duration", 8.0).max(1.0);
    let rule = |kind: &str| alerts::Rule {
        kind: kind.into(),
        enabled: values.get(&format!("{kind}Enabled")).and_then(Value::as_bool).unwrap_or(false),
        min_amount: num(values, &format!("{kind}Min")),
        text: values.get(&format!("{kind}Text")).and_then(Value::as_str).unwrap_or("{name}").to_string(),
        duration_ms: (seconds * 1000.0) as u32,
        speak: false,
        sound: None,
    };
    alerts::Settings { rules: ["follow", "sub", "paid", "cheer", "raid"].into_iter().map(rule).collect() }
}

/// A label's line as its page writes it.
fn label_line(values: &Map<String, Value>, session: &Session) -> String {
    let shows = match text(values, "shows") {
        "" => "follow",
        s => s,
    };
    let template = text(values, "template");
    if let Some(kind) = shows.strip_prefix("count-") {
        let template = if template.is_empty() { "{count}" } else { template };
        let count = session.counts.get(kind).copied().unwrap_or(0);
        return template
            .replacen("{count}", &count.to_string(), 1)
            .replacen("{name}", "", 1)
            .replacen("{amount}", "", 1);
    }
    let template = if template.is_empty() { "{name}" } else { template };
    let latest = if shows == "top" { session.top.as_ref() } else { session.latest.get(shows) };
    match latest {
        None => match text(values, "empty") {
            "" => template.replacen("{name}", "—", 1).replacen("{amount}", "", 1).replacen("{count}", "", 1),
            empty => empty.to_string(),
        },
        Some(v) => {
            let amount = match v["display"].as_str().filter(|d| !d.is_empty()) {
                Some(d) => d.to_string(),
                None => v["amount"].as_f64().map_or(String::new(), js_number),
            };
            template
                .replacen("{name}", v["name"].as_str().unwrap_or(""), 1)
                .replacen("{amount}", &amount, 1)
                .replacen("{count}", "", 1)
        }
    }
}

/// A number as a page's script writes it (no ".0" on whole numbers).
fn js_number(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 { format!("{}", n as i64) } else { format!("{n}") }
}

fn text<'a>(v: &'a Map<String, Value>, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

fn num_or(v: &Map<String, Value>, k: &str, d: f64) -> f64 {
    v.get(k).and_then(|x| x.as_f64().or_else(|| x.as_str().and_then(|s| s.parse().ok()))).unwrap_or(d)
}

fn num(v: &Map<String, Value>, k: &str) -> f64 {
    num_or(v, k, 0.0)
}

// --------------------------------------------------------------------- a raw take's recorded widget

/// A picture made, and what decided it.
type Made = (String, Arc<[u8]>, (u32, u32));

/// A widget recorded in a raw take as data and drawn natively on air, drawn again.
pub struct Player {
    replay: Replay,
    state: State,
    last: Option<Made>,
    emotes: std::collections::HashMap<(String, u32), Option<Raster>>,
}

impl Player {
    /// The widget recorded in `folder`, with a clip's values.
    pub fn open(folder: &Path, values: &BTreeMap<String, Value>) -> Result<Player, String> {
        let replay = Replay::open(folder, values)?;
        Ok(Player { replay, state: State::default(), last: None, emotes: Default::default() })
    }

    /// Its picture at `file_ms` on the take's clock: premultiplied RGBA and its size.
    pub fn frame(&mut self, file_ms: f64) -> (Arc<[u8]>, (u32, u32)) {
        let wall = self.replay.doc.wall(file_ms);
        self.replay.advance(&mut self.state, wall);
        let state = &self.state;
        let i = self.replay.instance(state);
        let values = widgets::values(&i);
        let started = self.replay.doc.started_ms;
        let now_ms = started + wall.round() as i64;
        let ago = state.alert.as_ref().map(|(_, at)| (wall - at) / 1000.0);
        // what time alone changes: a clock and messages that go, each second of the day's clock as
        // on air (the picture is of that moment, or of the last thing it was handed); an alert's end
        let by_second = i.kind == "subathon" || i.kind == "chat-box" && num(&values, "hideAfter") > 0.0;
        let now_ms = if by_second {
            (now_ms - now_ms.rem_euclid(1000)).max(started + state.last().round() as i64)
        } else {
            now_ms
        };
        let given = Given {
            chat: &state.chat,
            session: &state.session,
            stored: &state.stored,
            alert: state.alert.as_ref().map(|(e, at)| (e, (wall - at) / 1000.0)),
            placeholder: state.placeholder.as_deref(),
            tested: &[],
            now_ms,
        };
        let tick = match i.kind.as_str() {
            _ if by_second => now_ms,
            "alert-box" => ago.is_some_and(|a| a < num_or(&values, "duration", 8.0).max(1.0)) as i64,
            _ => 0,
        };
        let key = format!("{}|{tick}", state.step());
        if let Some((k, rgba, size)) = &self.last
            && *k == key
        {
            return (rgba.clone(), *size);
        }
        let shown = prepare(&i, self.replay.doc.size, &given);
        let (rgba, size) = if i.kind == "chat-box" {
            let emotes = std::cell::RefCell::new(&mut self.emotes);
            let replay = &self.replay;
            let picture = |url: &str, height: u32| {
                let key = (url.to_string(), height);
                if let Some(known) = emotes.borrow().get(&key) {
                    return known.clone();
                }
                let made = replay.saved(url).and_then(|p| std::fs::read(p).ok()).and_then(|b| emote(&b, height));
                emotes.borrow_mut().insert(key, made.clone());
                made
            };
            shown.draw(Some(&picture))
        } else {
            shown.draw(None)
        };
        let rgba: Arc<[u8]> = rgba.into();
        self.last = Some((key, rgba.clone(), size));
        (rgba, size)
    }
}

/// A picture file's first frame, `height` pixels high, as premultiplied RGBA.
pub fn emote(bytes: &[u8], height: u32) -> Option<Raster> {
    let img = image::load_from_memory(bytes).ok()?.to_rgba8();
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 || height == 0 {
        return None;
    }
    let width = ((w as f32 * height as f32 / h as f32).round() as u32).clamp(1, height * 4);
    let mut rgba = image::imageops::resize(&img, width, height, image::imageops::FilterType::Triangle).into_raw();
    for p in rgba.as_chunks_mut::<4>().0 {
        let a = p[3] as u32;
        for c in &mut p[..3] {
            *c = (*c as u32 * a / 255) as u8;
        }
    }
    Some(Raster { rgba, size: (width, height) })
}

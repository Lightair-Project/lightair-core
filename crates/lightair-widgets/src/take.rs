//! A widget in a raw take, kept as data instead of video: its page and settings, what it held
//! when the take began, and everything the bridge handed it, on the take's clock. The Editor runs
//! the same page again with the same messages at film time ([`Replay`]).
//!
//! Its folder in the take, `widgets/<source id>/`:
//! - `widget.json` ([`Recorded`]): what it is, its size, its settings as a composition's
//!   variables, the take's pauses, and each time its page was open ([`Run`]).
//! - `feed.jsonl`: one line a message ([`Entry`]), numbered, so an edit can name one. An event
//!   is left out or moved with [`EDITS`] among the clip's values; the take itself isn't changed.
//! - `files/`: the pictures and sounds its messages and settings name, once each; `replies/`: each
//!   different answer to `lightair.fetch`, once; `icons/`: the platform badges.
//! - `index.html` and the scripts it loads, as they were on air.
//!
//! Never written: the page's key, an address its page fetched (it may carry a token: only its
//! host and a fingerprint are kept), settings named as secrets.
//!
//! Which widgets: [`Instance::kept_as_data`]. Times are wall-clock milliseconds since the take
//! began (negative before it), pauses included, as the page's own clock ran; [`Recorded::wall`]
//! turns the take's files' clock into them.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lightair_live::{ChatEvent, Kind};
use lightair_model::secrets;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::session::Session;
use crate::{Instance, catalog, fields, page};

/// The widgets' folder in a take.
pub const FOLDER: &str = "widgets";
pub const FILE: &str = "widget.json";
pub const FEED: &str = "feed.jsonl";
pub const FORMAT: &str = "lightair-recorded-widget/1";

/// The clip value holding a clip's changes to the recorded events: event id → `null` (left out)
/// or its new time on the take's clock (ms).
pub const EDITS: &str = "lightair.events";

/// How long after a widget is handed something its picture is on air (painted, then composed into
/// the program): two frames at 60 a second, as measured beside the program's own pictures.
pub const ON_AIR_MS: f64 = 1000.0 / 30.0;

/// What draws the widget on air.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Drawn {
    /// Its page.
    Page,
    /// Lightair's compositor, from the same data (`lightair-overlay`).
    Native,
}

/// One time its page was open (or, drawn natively, the whole take).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Run {
    /// When its page started (its scripts' clock began).
    pub from: f64,
    /// When it closed (`None`: open at the end).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<f64>,
    /// What its random numbers were drawn from.
    #[serde(default)]
    pub seed: u32,
    /// It draws on every frame (its replay steps every frame too).
    #[serde(default)]
    pub draws: bool,
}

/// A pause of the take: where on its files' clock, and how long.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Pause {
    pub at_ms: u64,
    pub len_ms: u64,
}

/// `widget.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Recorded {
    pub format: String,
    pub name: String,
    /// The widget, without its key or secrets.
    pub widget: Instance,
    pub drawn: Drawn,
    /// Its picture's size (pixels), its page's zoom and the style sheet its object adds.
    pub size: (u32, u32),
    #[serde(default = "one")]
    pub zoom: f64,
    #[serde(default)]
    pub css: String,
    pub fps: (u32, u32),
    /// When the take began (ms since 1970).
    pub started_ms: i64,
    pub duration_ms: u64,
    #[serde(default)]
    pub pauses: Vec<Pause>,
    /// Its settings as a composition's variables (lightair-render's `Variable`, as JSON), each
    /// with its value on air as the default.
    pub variables: Vec<Value>,
    pub runs: Vec<Run>,
    /// Addresses in its messages and settings → their files here.
    #[serde(default)]
    pub files: BTreeMap<String, String>,
    /// Addresses that couldn't be saved (drawn as nothing).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing: Vec<String>,
    /// Why it stopped being kept as data during the take, and when (its picture was recorded from
    /// there).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped: Option<(f64, String)>,
    /// A fingerprint of all of it.
    #[serde(default)]
    pub hash: String,
}

fn one() -> f64 {
    1.0
}

impl Recorded {
    /// Reads `folder/widget.json` (`None`: not a recorded widget).
    pub fn read(folder: &Path) -> Option<Recorded> {
        let r: Recorded = serde_json::from_slice(&std::fs::read(folder.join(FILE)).ok()?).ok()?;
        (r.format == FORMAT).then_some(r)
    }

    /// The page's size in CSS pixels.
    pub fn view(&self) -> (u32, u32) {
        let z = self.zoom.clamp(0.25, 5.0);
        (((self.size.0 as f64 / z).round() as u32).max(1), ((self.size.1 as f64 / z).round() as u32).max(1))
    }

    /// A time on the take's files' clock (ms) as the wall clock's, for what was on air then: what
    /// had been handed to it [`ON_AIR_MS`] before.
    pub fn wall(&self, file_ms: f64) -> f64 {
        file_ms - ON_AIR_MS
            + self.pauses.iter().filter(|p| (p.at_ms as f64) <= file_ms).map(|p| p.len_ms as f64).sum::<f64>()
    }
}

/// A line of `feed.jsonl`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// Its number (stable: what a tool names it by).
    pub n: u64,
    /// The run it was handed to.
    pub run: usize,
    pub at: f64,
    /// The bridge's message as sent; also `{"type": "kept"}`, a value the page itself stored
    /// (it stores it again when replayed; a restart from the middle needs it).
    pub m: Value,
}

// ------------------------------------------------------------------------------------ the page

/// The tag a custom widget declares itself with: everything it shows reaches it through
/// Lightair's bridge, so its page is given no network (and it's kept as data in raw takes).
pub const DECLARATION: &str = r#"<meta name="lightair-network" content="none">"#;

/// Whether `html` has the declaration (quotes and spacing as HTML allows; not in a comment).
pub fn declares(html: &str) -> bool {
    let mut rest = html;
    let mut text = String::new();
    while let Some(i) = rest.find("<!--") {
        text.push_str(&rest[..i]);
        rest = rest[i..].find("-->").map_or("", |j| &rest[i + j + 3..]);
    }
    text.push_str(rest);
    let lower = text.to_ascii_lowercase();
    lower.split("<meta").skip(1).any(|t| {
        let tag: String =
            t[..t.find('>').unwrap_or(t.len())].chars().filter(|c| !matches!(c, '"' | '\'' | ' ')).collect();
        tag.contains("name=lightair-network") && tag.contains("content=none")
    })
}

impl Instance {
    /// Whether its page is held to the bridge: a custom widget that declares it
    /// ([`DECLARATION`]).
    pub fn held_to_bridge(&self) -> bool {
        self.custom.as_ref().is_some_and(|c| declares(&c.html))
    }

    /// Whether a raw take keeps it as data; why not, in plain words.
    pub fn kept_as_data(&self) -> Result<(), String> {
        if self.custom.is_none() && catalog::by_kind(&self.kind).is_some() || self.held_to_bridge() {
            return Ok(());
        }
        Err("it loads from the internet by itself".into())
    }
}

/// The page's security policy for a widget held to the bridge: nothing but this server.
pub(crate) fn policy(port: u16) -> String {
    format!(
        "default-src 'none'; script-src 'self' 'unsafe-inline' 'unsafe-eval' blob:; style-src 'self' 'unsafe-inline'; \
         img-src 'self' data: blob:; media-src 'self' data: blob:; font-src 'self' data:; \
         connect-src 'self' ws://127.0.0.1:{port} ws://localhost:{port} data: blob:; worker-src blob:; \
         frame-src 'none'; object-src 'none'; form-action 'none'; base-uri 'none'; webrtc 'block'"
    )
}

// --------------------------------------------------------------------------------- addresses

/// Extensions of pictures, videos and sounds a widget shows.
const MEDIA: [&str; 17] = [
    "png", "jpg", "jpeg", "gif", "webp", "apng", "avif", "svg", "mp4", "m4v", "webm", "mov", "mp3", "wav", "ogg",
    "oga", "m4a",
];

fn is_web(s: &str) -> bool {
    s.starts_with("https://") || s.starts_with("http://")
}

fn has_media_extension(s: &str) -> bool {
    let path = s.split(['?', '#']).next().unwrap_or(s);
    path.rsplit_once('.').is_some_and(|(_, e)| MEDIA.iter().any(|m| e.eq_ignore_ascii_case(m)))
}

/// Calls `f` on every string of `v` that names a picture, video or sound the page would load:
/// under a key that says so ("image", "artwork", "avatar"…), or an address or file with a media
/// extension. A link a viewer wrote isn't one, nor is anything in a message's text.
pub(crate) fn media_strings(v: &mut Value, f: &mut dyn FnMut(&mut String)) {
    fn walk(key: &str, v: &mut Value, f: &mut dyn FnMut(&mut String)) {
        match v {
            Value::Object(o) => {
                if o.get("type").and_then(Value::as_str) == Some("link") {
                    return;
                }
                for (k, v) in o.iter_mut() {
                    if !matches!(k.as_str(), "text" | "html" | "code") {
                        walk(k, v, f);
                    }
                }
            }
            Value::Array(a) => a.iter_mut().for_each(|v| walk(key, v, f)),
            Value::String(s) => {
                let named = matches!(
                    key,
                    "image" | "artwork" | "avatar" | "picture" | "icon" | "thumbnail" | "logo" | "photo" | "cover"
                );
                let file = Path::new(s.as_str()).is_absolute() && has_media_extension(s);
                if file || is_web(s) && (named || has_media_extension(s)) {
                    f(s);
                }
            }
            _ => {}
        }
    }
    walk("", v, f);
}

/// Calls `f` with every platform `v` names (their badges are shown beside messages).
fn platforms(v: &Value, f: &mut dyn FnMut(&str)) {
    match v {
        Value::Object(o) => {
            for (k, v) in o {
                match v {
                    Value::String(s) if k == "platform" => f(s),
                    _ => platforms(v, f),
                }
            }
        }
        Value::Array(a) => a.iter().for_each(|v| platforms(v, f)),
        _ => {}
    }
}

fn sha(bytes: &[u8]) -> String {
    let mut h = sha1_smol::Sha1::new();
    h.update(bytes);
    h.digest().to_string()
}

/// An address a page fetches, as the take keeps it: its host and a fingerprint (its path or query
/// may carry a token). The same address always gives the same one.
pub fn masked(url: &str) -> String {
    let (scheme, rest) = url.split_once("://").unwrap_or(("https", url));
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = host.rsplit('@').next().unwrap_or(host);
    format!("{scheme}://{host}/#{}", &sha(url.as_bytes())[..12])
}

/// What a take never holds taken out of settings: secrets emptied, addresses its page fetches
/// masked.
fn cleaned(values: &mut Map<String, Value>, fetches: bool) {
    for (k, v) in values.iter_mut() {
        let Some(s) = v.as_str() else { continue };
        if secrets::named(k) {
            *v = Value::String(String::new());
        } else if fetches && is_web(s) && !has_media_extension(s) {
            *v = Value::String(masked(s));
        }
    }
}

/// A page's code as the take keeps it: an address written out in it that holds a secret, or that the
/// page reads, masked as its answers are (so it finds them). One put together as the page runs isn't
/// seen here: only its parts are.
fn cleaned_code(code: &str) -> String {
    let read =
        |u: &str| code.contains(&format!("lightair.fetch('{u}'")) || code.contains(&format!("lightair.fetch(\"{u}\""));
    secrets::each_address(code, |u| (is_web(u) && (secrets::tells(u) || read(u))).then(|| masked(u)))
}

/// Whether the widget's page reads addresses through the bridge.
fn fetches(i: &Instance) -> bool {
    match &i.custom {
        Some(c) => c.js.contains("lightair.fetch") || c.html.contains("lightair.fetch"),
        None => catalog::page(&i.kind).is_some_and(|p| p.contains("lightair.fetch")),
    }
}

// ----------------------------------------------------------------------- a page's log, always

/// Messages kept for a page that's open, for a take that starts later; past either, the oldest
/// half is folded into what it began with.
const LOG_MESSAGES: usize = 5000;
const LOG_BYTES: usize = 8 << 20;

/// What a page was handed since it opened.
pub(crate) struct Log {
    /// Lightair's own page of it (not a browser's or another program's).
    pub ours: bool,
    /// When its scripts' clock began.
    pub started: Instant,
    /// What its first message (`load`) held, with what was folded in since.
    base: Value,
    /// When `base` stands for: `started`, or the last message folded in.
    base_at: Instant,
    messages: VecDeque<(Instant, Arc<str>)>,
    bytes: usize,
    pub seed: u32,
    pub draws: bool,
    /// The take it's recorded into, and its run there.
    pub take: Option<(Arc<Recording>, usize)>,
}

impl Log {
    pub fn new(ours: bool, load: &str) -> Log {
        let now = Instant::now();
        Log {
            ours,
            started: now,
            base: serde_json::from_str(load).unwrap_or_default(),
            base_at: now,
            messages: VecDeque::new(),
            bytes: 0,
            seed: 0,
            draws: false,
            take: None,
        }
    }

    /// The page's scripts ran `up_ms` before now, drawing random numbers from `seed`.
    pub fn hello(&mut self, seed: u32, up_ms: f64) {
        self.seed = seed;
        let up = Duration::from_secs_f64((up_ms / 1000.0).clamp(0.0, 600.0));
        if let Some(t) = Instant::now().checked_sub(up) {
            self.started = t.min(self.started);
        }
        if let Some((r, run)) = &self.take {
            let at = r.at(self.started);
            r.change_run(*run, |x| (x.from, x.seed) = (at, seed));
        }
    }

    /// The page draws on every frame.
    pub fn drawing(&mut self) {
        self.draws = true;
        if let Some((r, run)) = &self.take {
            r.change_run(*run, |x| x.draws = true);
        }
    }

    pub fn push(&mut self, text: &str) {
        if !self.ours {
            return;
        }
        let now = Instant::now();
        if let Some((r, run)) = &self.take {
            r.write(*run, r.at(now), text);
        }
        self.bytes += text.len();
        self.messages.push_back((now, text.into()));
        if self.messages.len() > LOG_MESSAGES || self.bytes > LOG_BYTES {
            let half = self.messages.len() / 2;
            for _ in 0..half.max(1) {
                let Some((at, m)) = self.messages.pop_front() else { break };
                self.bytes -= m.len();
                if let Ok(m) = serde_json::from_str::<Value>(&m) {
                    fold(&mut self.base, &m);
                }
                self.base_at = at;
            }
        }
    }

    /// Starts writing into `r`: what it began with and everything since, then what comes.
    pub fn record(&mut self, r: &Arc<Recording>) {
        let from = if self.base_at > self.started { self.base_at } else { self.started };
        let mut base = self.base.clone();
        if from > self.started {
            base["since"] = json!((from - self.started).as_secs_f64() * 1000.0);
        }
        let run = r.open_run(Run { from: r.at(from), to: None, seed: self.seed, draws: self.draws });
        // (a page's first message comes a moment after its scripts began)
        r.write_value(run, r.at(self.base_at), base);
        for (at, m) in &self.messages {
            r.write(run, r.at(*at), m);
        }
        self.take = Some((r.clone(), run));
    }

    /// The page closed.
    pub fn closed(&mut self) {
        if let Some((r, run)) = self.take.take() {
            let at = r.at(Instant::now());
            r.change_run(run, |x| x.to = Some(at));
        }
    }
}

/// `m`'s effect on a `load` message, as if the page had opened just after it: what the page keeps
/// (settings, totals, storage, live data, recent events); what only passes is dropped.
pub fn fold(load: &mut Value, m: &Value) {
    match m["type"].as_str().unwrap_or("") {
        "load" => *load = m.clone(),
        "fields" => load["fields"] = m["fields"].clone(),
        "session" => load["session"] = m["session"].clone(),
        "storage" => load["storage"] = m["storage"].clone(),
        "kept" => {
            if let Some(k) = m["key"].as_str() {
                load["storage"][k] = m["value"].clone();
            }
        }
        "data" => {
            if let Some(k) = m["key"].as_str() {
                load["data"][k] = m["value"].clone();
            }
        }
        "placeholder" => load["placeholder"] = if m["on"] == true { m["samples"].clone() } else { Value::Null },
        "event" => {
            let e = &m["event"];
            if let Some(recents) = load["recents"].as_array_mut() {
                if e["kind"]["type"] == "deletion" {
                    let (id, user) = (&e["kind"]["native_id"], &e["kind"]["user_id"]);
                    recents.retain(|r| {
                        let theirs = r["platform"] == e["platform"];
                        !(theirs
                            && (id.is_string() && r["native_id"] == *id
                                || user.is_string() && r["user"]["id"] == *user))
                    });
                } else {
                    recents.push(e.clone());
                    if recents.len() > 100 {
                        recents.remove(0);
                    }
                }
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------------- recording

/// How a widget is recorded ([`crate::Widgets::record`]).
#[derive(Debug, Clone)]
pub struct Setup {
    /// The take's folder.
    pub take: PathBuf,
    /// Its source's id (its folder's name).
    pub source: String,
    pub name: String,
    pub drawn: Drawn,
    pub size: (u32, u32),
    pub zoom: f64,
    pub css: String,
    pub fps: (u32, u32),
    /// The moment the take began, and the wall clock then.
    pub started: Instant,
    pub started_ms: i64,
}

/// Where a picture's or sound's bytes come from ([`crate::Widgets`]).
pub(crate) type Bytes = Arc<dyn Fn(&str) -> Option<Vec<u8>> + Send + Sync>;

/// A platform's badge (SVG), by its id.
pub(crate) type Icon = Box<dyn Fn(&str) -> Option<Vec<u8>> + Send + Sync>;

struct Out {
    feed: std::io::BufWriter<std::fs::File>,
    doc: Recorded,
    next: u64,
    /// Addresses asked for so far (the worker's, or done).
    asked: HashSet<String>,
    fetch: Option<crossbeam_channel::Sender<String>>,
    replies: HashSet<String>,
    icons: HashSet<String>,
    failed: Option<String>,
}

/// A widget being recorded into a take.
pub struct Recording {
    started: Instant,
    folder: PathBuf,
    fetches: bool,
    /// The live data its page reads (`None`: any of it).
    data: Option<&'static [&'static str]>,
    /// Its page reads events.
    events: bool,
    code: Option<crate::Custom>,
    icon: Icon,
    out: Mutex<Out>,
}

impl Recording {
    pub(crate) fn start(
        i: &Instance,
        values: Map<String, Value>,
        s: &Setup,
        bytes: Bytes,
        icon: Icon,
    ) -> Result<Arc<Recording>, String> {
        i.kept_as_data()?;
        let folder = s.take.join(FOLDER).join(&s.source);
        let failed = |e: std::io::Error| format!("its data can't be written ({e})");
        std::fs::create_dir_all(folder.join("files")).map_err(failed)?;
        let feed = std::fs::File::create(folder.join(FEED)).map_err(failed)?;
        let reads = fetches(i);
        let mut widget = i.clone();
        widget.key = String::new();
        widget.files = None;
        if let Value::Object(set) = &mut widget.fields {
            cleaned(set, reads);
        }
        if let Some(c) = &mut widget.custom {
            (c.html, c.css, c.js) = (cleaned_code(&c.html), cleaned_code(&c.css), cleaned_code(&c.js));
        }
        let mut now = values;
        cleaned(&mut now, reads);
        let (tx, rx) = crossbeam_channel::unbounded::<String>();
        let r = Arc::new(Recording {
            started: s.started,
            folder: folder.clone(),
            fetches: reads,
            data: if i.custom.is_none() { catalog::data_read(&i.kind) } else { None },
            events: i.custom.is_some() || catalog::events_read(&i.kind),
            code: i.custom.clone(),
            icon,
            out: Mutex::new(Out {
                feed: std::io::BufWriter::new(feed),
                doc: Recorded {
                    format: FORMAT.into(),
                    name: secrets::name(&s.name),
                    variables: variables(&fields::parse(i.schema()), &now),
                    widget: widget.clone(),
                    drawn: s.drawn,
                    size: s.size,
                    zoom: s.zoom,
                    css: cleaned_code(&s.css),
                    fps: s.fps,
                    started_ms: s.started_ms,
                    duration_ms: 0,
                    pauses: Vec::new(),
                    runs: Vec::new(),
                    files: BTreeMap::new(),
                    missing: Vec::new(),
                    stopped: None,
                    hash: String::new(),
                },
                next: 1,
                asked: HashSet::new(),
                fetch: Some(tx),
                replies: HashSet::new(),
                icons: HashSet::new(),
                failed: None,
            }),
        });
        r.write_page(&widget, i.files.as_deref()).map_err(failed)?;
        // its settings' own pictures and sounds, and the badges its words name
        let mut set = Value::Object(now);
        r.want_media(&mut set);
        for v in set.as_object().into_iter().flat_map(|o| o.values()).filter_map(Value::as_str) {
            v.split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| w.len() < 24).for_each(|w| r.want_icon(w));
        }
        r.write_doc(&r.out.lock().doc).map_err(failed)?;
        // the pictures and sounds, one after another, off the page's threads
        let weak = Arc::downgrade(&r);
        std::thread::Builder::new()
            .name("lightair-take-widget".into())
            .spawn(move || {
                for url in rx {
                    let got = bytes(&url);
                    let Some(r) = weak.upgrade() else { return };
                    r.keep_file(&url, got);
                }
            })
            .map_err(failed)?;
        Ok(r)
    }

    /// The custom widget's code it began with.
    pub(crate) fn code(&self) -> &Option<crate::Custom> {
        &self.code
    }

    fn at(&self, t: Instant) -> f64 {
        let ms = match t.checked_duration_since(self.started) {
            Some(d) => d.as_secs_f64() * 1000.0,
            None => -((self.started - t).as_secs_f64() * 1000.0),
        };
        (ms * 10.0).round() / 10.0
    }

    /// The page and its scripts as they are now, so a later Lightair draws it the same.
    fn write_page(&self, i: &Instance, own_files: Option<&str>) -> std::io::Result<()> {
        let put = |name: &str, text: &str| std::fs::write(self.folder.join(name), text);
        let html = page::build(i);
        put("lightair.js", page::BRIDGE)?;
        for (name, text) in [("se-shim.js", page::SE_SHIM), ("sl-shim.js", page::SL_SHIM)] {
            if html.contains(name) {
                put(name, text)?;
            }
        }
        // (a custom widget's is put together again from its code when a setting is changed)
        put("index.html", &html)?;
        // a package widget's own files
        if let Some(from) = own_files.map(Path::new) {
            copy_media(from, &self.folder.join("package"), &mut (64 << 20), 0);
        }
        Ok(())
    }

    fn open_run(&self, run: Run) -> usize {
        let mut out = self.out.lock();
        out.doc.runs.push(run);
        out.doc.runs.len() - 1
    }

    pub(crate) fn change_run(&self, run: usize, f: impl FnOnce(&mut Run)) {
        if let Some(r) = self.out.lock().doc.runs.get_mut(run) {
            f(r);
        }
    }

    pub(crate) fn write(&self, run: usize, at: f64, text: &str) {
        if let Ok(m) = serde_json::from_str(text) {
            self.write_value(run, at, m);
        }
    }

    /// A widget the compositor draws itself: a run for the whole take.
    pub(crate) fn begin(&self, load: Value, alert: Option<(Instant, ChatEvent)>) {
        let run = self.open_run(Run { from: 0.0, to: None, seed: 0, draws: false });
        self.write_value(run, 0.0, load);
        if let Some((at, e)) = alert {
            self.write_value(run, self.at(at), json!({"type": "alert", "event": e}));
        }
    }

    pub(crate) fn tap(&self, text: &str) {
        let (at, run) = (self.at(Instant::now()), self.out.lock().doc.runs.len());
        if run > 0 {
            self.write(run - 1, at, text);
        }
    }

    fn write_value(&self, run: usize, at: f64, mut m: Value) {
        match m["type"].as_str().unwrap_or("") {
            // (about the page itself)
            "reload" => return,
            // events its page never reads
            "event" if !self.events => return,
            // live data its page never reads (what's playing, keys pressed…) isn't kept
            "data" if self.data.is_some_and(|keys| !keys.iter().any(|k| m["key"] == *k)) => return,
            "load" => {
                if !self.events {
                    m["recents"] = json!([]);
                }
                if let Some(d) = m["data"].as_object_mut() {
                    d.retain(|k, _| self.data.is_none_or(|keys| keys.contains(&k.as_str())));
                }
                if let Some(f) = m["fields"].as_object_mut() {
                    cleaned(f, self.fetches);
                }
            }
            "fields" => {
                if let Some(f) = m["fields"].as_object_mut() {
                    cleaned(f, self.fetches);
                }
            }
            "fetched" => {
                if let Some(u) = m["url"].as_str() {
                    m["url"] = Value::String(masked(u));
                }
                // each different answer once
                if let Some(body) = m["body"].as_str().filter(|b| b.len() > 64) {
                    let name = sha(body.as_bytes());
                    let mut out = self.out.lock();
                    if out.replies.insert(name.clone()) {
                        let dir = self.folder.join("replies");
                        let _ = std::fs::create_dir_all(&dir);
                        if let Err(e) = std::fs::write(dir.join(format!("{name}.txt")), body) {
                            out.failed.get_or_insert(e.to_string());
                        }
                    }
                    drop(out);
                    m["body_file"] = Value::String(name);
                    m.as_object_mut().map(|o| o.remove("body"));
                }
            }
            _ => {}
        }
        platforms(&m, &mut |p| self.want_icon(p));
        self.want_media(&mut m);
        let mut out = self.out.lock();
        let entry = Entry { n: out.next, run, at, m };
        out.next += 1;
        let written = serde_json::to_vec(&entry).map_err(std::io::Error::other).and_then(|mut line| {
            line.push(b'\n');
            out.feed.write_all(&line)
        });
        if let Err(e) = written {
            out.failed.get_or_insert(e.to_string());
        }
    }

    /// Asks for each picture and sound `v` names; pictures sent whole (`data:`) go into files,
    /// each once.
    fn want_media(&self, v: &mut Value) {
        fn inline(v: &mut Value, f: &mut dyn FnMut(&mut String)) {
            match v {
                Value::Object(o) => o.values_mut().for_each(|v| inline(v, f)),
                Value::Array(a) => a.iter_mut().for_each(|v| inline(v, f)),
                Value::String(s) if s.starts_with("data:image/") && s.len() > 2048 => f(s),
                _ => {}
            }
        }
        inline(v, &mut |s| {
            use base64::Engine;
            let Some((_, body)) = s.split_once(";base64,") else { return };
            let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(body) else { return };
            let name = format!("https://inline.invalid/{}", sha(&bytes));
            if self.out.lock().asked.insert(name.clone()) {
                self.keep_file(&name, Some(bytes));
            }
            *s = name;
        });
        media_strings(v, &mut |s| {
            let mut out = self.out.lock();
            if out.asked.insert(s.clone())
                && let Some(tx) = &out.fetch
            {
                let _ = tx.send(s.clone());
            }
        });
    }

    fn want_icon(&self, platform: &str) {
        if platform.is_empty()
            || !platform.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            || !self.out.lock().icons.insert(platform.to_string())
        {
            return;
        }
        if let Some(svg) = (self.icon)(platform) {
            let dir = self.folder.join("icons");
            let _ = std::fs::create_dir_all(&dir);
            let _ = std::fs::write(dir.join(format!("{platform}.svg")), svg);
        }
    }

    /// The bytes behind `url`, or that there are none.
    fn keep_file(&self, url: &str, bytes: Option<Vec<u8>>) {
        let kept = bytes.filter(|b| !b.is_empty()).and_then(|b| {
            let ext = kind_of(&b).or_else(|| {
                let path = url.split(['?', '#']).next()?;
                let e = path.rsplit_once('.')?.1.to_ascii_lowercase();
                MEDIA.contains(&e.as_str()).then_some(e)
            })?;
            let moving = if moves(&b) { "-moving" } else { "" };
            let rel = format!("files/{}{moving}.{ext}", &sha(&b)[..20]);
            let path = self.folder.join(&rel);
            if !path.exists() {
                std::fs::write(&path, &b).ok()?;
            }
            Some(rel)
        });
        let mut out = self.out.lock();
        match kept {
            Some(rel) => {
                out.doc.files.insert(url.to_string(), rel);
            }
            None => out.doc.missing.push(url.to_string()),
        }
    }

    /// Why it can't be kept as data any more, once something went wrong.
    pub fn failed(&self) -> Option<String> {
        self.out.lock().failed.clone()
    }

    /// The take's end: `widget.json` written, then again once the last pictures have come (at
    /// most half a minute).
    pub(crate) fn finish(
        self: &Arc<Self>,
        duration_ms: u64,
        pauses: Vec<Pause>,
        stopped: Option<String>,
    ) -> Result<Recorded, String> {
        let end = self.at(Instant::now());
        let (doc, waiting) = {
            let mut out = self.out.lock();
            out.fetch = None;
            let flushed = out.feed.flush();
            if let Err(e) = flushed {
                out.failed.get_or_insert(e.to_string());
            }
            out.doc.duration_ms = duration_ms;
            out.doc.pauses = pauses;
            if let Some(why) = stopped {
                out.doc.stopped = Some((end, why));
            }
            let done = out.doc.files.len() + out.doc.missing.len();
            (out.doc.clone(), done < out.asked.len())
        };
        let written = self.seal(doc).map_err(|e| e.to_string())?;
        if waiting {
            let me = self.clone();
            let _ = std::thread::Builder::new().name("lightair-take-widget-end".into()).spawn(move || {
                for _ in 0..300 {
                    std::thread::sleep(Duration::from_millis(100));
                    let out = me.out.lock();
                    if out.doc.files.len() + out.doc.missing.len() >= out.asked.len() {
                        break;
                    }
                }
                let doc = {
                    let mut out = me.out.lock();
                    let left: Vec<String> = out
                        .asked
                        .iter()
                        .filter(|u| !out.doc.files.contains_key(*u) && !out.doc.missing.contains(u))
                        .cloned()
                        .collect();
                    out.doc.missing.extend(left);
                    out.doc.clone()
                };
                let _ = me.seal(doc);
            });
        }
        if let Some(e) = self.failed() {
            return Err(format!("its data couldn't all be written ({e})"));
        }
        Ok(written)
    }

    /// Writes `widget.json` with its fingerprint.
    fn seal(&self, mut doc: Recorded) -> std::io::Result<Recorded> {
        let mut h = sha1_smol::Sha1::new();
        doc.hash = String::new();
        h.update(&serde_json::to_vec(&doc).unwrap_or_default());
        for f in [FEED, "index.html", "lightair.js"] {
            h.update(&std::fs::read(self.folder.join(f)).unwrap_or_default());
        }
        doc.hash = h.digest().to_string();
        self.write_doc(&doc)?;
        Ok(doc)
    }

    fn write_doc(&self, doc: &Recorded) -> std::io::Result<()> {
        let tmp = self.folder.join(".widget.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(doc).map_err(std::io::Error::other)?)?;
        std::fs::rename(tmp, self.folder.join(FILE))
    }
}

/// A package's pictures, fonts, sounds and videos (at most `room` bytes of them).
fn copy_media(from: &Path, to: &Path, room: &mut u64, depth: u8) {
    if depth > 6 {
        return;
    }
    for e in std::fs::read_dir(from).into_iter().flatten().flatten() {
        let (path, name) = (e.path(), e.file_name());
        let Ok(kind) = e.file_type() else { continue };
        if name.to_string_lossy().starts_with('.') || kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            copy_media(&path, &to.join(&name), room, depth + 1);
        } else if crate::server::content_type(&path) != "application/octet-stream"
            && let Ok(len) = e.metadata().map(|m| m.len())
            && len <= *room
            && std::fs::create_dir_all(to).is_ok()
            && std::fs::copy(&path, to.join(&name)).is_ok()
        {
            *room -= len;
        }
    }
}

/// A file's kind from its first bytes.
pub(crate) fn kind_of(b: &[u8]) -> Option<String> {
    let k = match b {
        [0x89, b'P', b'N', b'G', ..] => "png",
        [0xFF, 0xD8, 0xFF, ..] => "jpg",
        [b'G', b'I', b'F', b'8', ..] => "gif",
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => "webp",
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'A', b'V', b'E', ..] => "wav",
        [_, _, _, _, b'f', b't', b'y', b'p', b'a', b'v', b'i', ..] => "avif",
        [0x1A, 0x45, 0xDF, 0xA3, ..] => "webm",
        [b'I', b'D', b'3', ..] => "mp3",
        [b'O', b'g', b'g', b'S', ..] => "ogg",
        _ => {
            let head = String::from_utf8_lossy(&b[..b.len().min(512)]).to_ascii_lowercase();
            return head.contains("<svg").then(|| "svg".into());
        }
    };
    Some(k.into())
}

/// Whether a picture moves by itself (an animated GIF, WebP, AVIF or PNG).
fn moves(b: &[u8]) -> bool {
    let has = |what: &[u8], within: usize| b[..b.len().min(within)].windows(what.len()).any(|w| w == what);
    match kind_of(b).as_deref() {
        // (two pictures: two graphic control blocks)
        Some("gif") => b.windows(4).filter(|w| w[..3] == [0x21, 0xF9, 0x04]).take(2).count() > 1,
        Some("webp") => has(b"ANIM", 256),
        Some("png") => has(b"acTL", 4096),
        Some("avif") => has(b"avis", 64),
        _ => false,
    }
}

/// A widget's settings as a composition's variables (its Inspector's order), each with its value
/// now as the default. Buttons, hidden settings and sounds (the mixer's recording has them) aren't
/// there.
fn variables(schema: &[fields::Field], now: &Map<String, Value>) -> Vec<Value> {
    schema
        .iter()
        .filter(|f| !secrets::named(&f.key))
        .filter_map(|f| {
            let kind = match f.kind.as_str() {
                "button" | "hidden" | "sound-input" => return None,
                "number" | "slider" => "number",
                "checkbox" => "toggle",
                "colorpicker" => "colour",
                "image-input" | "video-input" => "media",
                "dropdown" if !f.options.is_empty() => "choice",
                _ => "text",
            };
            let default = now.get(&f.key).cloned().unwrap_or(Value::Null);
            // (an address the page reads can't be changed: its answers are the take's)
            if default.as_str().is_some_and(|s| is_web(s) && s.contains("/#")) {
                return None;
            }
            let mut v = json!({ "name": f.key, "kind": kind, "default": default });
            if f.label != f.key {
                v["label"] = json!(f.label);
            }
            if kind == "choice" {
                v["choices"] = f.options.iter().map(|(k, _)| json!(k)).collect();
            }
            Some(v)
        })
        .collect()
}

// ------------------------------------------------------------------------------------- replay

/// Work (ms) a page may have to catch up on before its replay starts again nearer: every seek
/// back costs at most about this. Fixed by the recording, so every frame is always made from the
/// same start, in any order.
const CATCH_UP_MS: f64 = 1500.0;

/// A stretch of the take replayed from one start.
#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    pub run: usize,
    /// The frames it draws (wall ms).
    pub from: f64,
    pub to: f64,
    /// Where its page's clock begins.
    pub start: f64,
    /// What it opens with, when it isn't the run's own first message: everything before
    /// `entries` folded in.
    pub base: Option<Value>,
    /// Its messages in the feed.
    pub entries: std::ops::Range<usize>,
}

/// A recorded widget, to run again.
pub struct Replay {
    pub doc: Recorded,
    folder: PathBuf,
    /// The feed, in time order, as a clip's edits leave it.
    entries: Vec<Entry>,
    segments: Vec<Segment>,
    /// The settings a clip changed.
    set: Map<String, Value>,
}

impl Replay {
    /// The widget recorded in `folder`, with a clip's `values` (its changed settings and
    /// [`EDITS`]).
    pub fn open(folder: &Path, values: &BTreeMap<String, Value>) -> Result<Replay, String> {
        let doc = Recorded::read(folder).ok_or("the widget's recorded data can't be read")?;
        let text =
            std::fs::read_to_string(folder.join(FEED)).map_err(|e| format!("the widget's recorded events: {e}"))?;
        // (a take cut short may end in half a line)
        let mut entries: Vec<Entry> = text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
        if doc.runs.is_empty() || entries.is_empty() {
            return Err("nothing reached the widget during the take".into());
        }
        if let Some(edits) = values.get(EDITS).and_then(Value::as_object) {
            edit(&mut entries, edits, &doc);
        }
        entries.sort_by(|a, b| a.at.total_cmp(&b.at));
        let set: Map<String, Value> = doc
            .variables
            .iter()
            .filter_map(|v| {
                let name = v["name"].as_str()?;
                let given = values.get(name)?;
                (!same(given, &v["default"])).then(|| (name.to_string(), given.clone()))
            })
            .collect();
        let mut r = Replay { doc, folder: folder.to_path_buf(), entries, segments: Vec::new(), set };
        r.segments = r.plan();
        Ok(r)
    }

    pub fn segments(&self) -> &[Segment] {
        &self.segments
    }

    /// The segment that draws the frame at `wall` (`None`: its page wasn't open).
    pub fn segment_at(&self, wall: f64) -> Option<usize> {
        // (pages can overlap a moment while a scene is rebuilt: the newest shows)
        self.segments.iter().rposition(|s| wall >= s.from && wall < s.to)
    }

    fn plan(&self) -> Vec<Segment> {
        let mut out = Vec::new();
        for (run, r) in self.doc.runs.iter().enumerate() {
            let end = r.to.unwrap_or(f64::INFINITY);
            // (a feed's runs may overlap: each segment takes its own run's messages from its range)
            let mine: Vec<usize> = (0..self.entries.len()).filter(|i| self.entries[*i].run == run).collect();
            let (Some(first), Some(last)) = (mine.first().copied(), mine.last().copied()) else { continue };
            let per_ms = if r.draws { 0.0015 } else { 0.00015 };
            let lead = if r.draws { 20_000.0 } else { 130_000.0 };
            let mut seg = Segment { run, from: r.from, to: end, start: r.from, base: None, entries: first..last + 1 };
            let mut work = 0.0;
            let mut before = r.from;
            let mut load = Value::Null;
            let mut folded = 0;
            for (k, i) in mine.iter().enumerate() {
                let e = &self.entries[*i];
                work += (e.at - before).max(0.0) * per_ms + if e.m["type"] == "event" { 0.25 } else { 0.06 };
                before = e.at;
                if work < CATCH_UP_MS || e.at - lead <= seg.start + lead {
                    continue;
                }
                // start again here, from a while before
                let start = e.at - lead;
                while folded < k && self.entries[mine[folded]].at < start {
                    fold(&mut load, &self.entries[mine[folded]].m);
                    folded += 1;
                }
                let mut base = load.clone();
                let since = base["since"].as_f64().unwrap_or(0.0);
                base["since"] = json!(since + start - r.from);
                let next =
                    Segment { run, from: e.at, to: end, start, base: Some(base), entries: mine[folded]..last + 1 };
                seg.to = e.at;
                seg.entries.end = *i;
                out.push(std::mem::replace(&mut seg, next));
                work = lead * per_ms + (k - folded) as f64 * 0.25;
            }
            out.push(seg);
        }
        out.sort_by(|a, b| a.run.cmp(&b.run).then(a.from.total_cmp(&b.from)));
        out
    }

    /// A message as the page is handed it now: the clip's settings over the recorded ones, saved
    /// files in place of their addresses, fetched answers read back.
    fn message(&self, m: &Value) -> Value {
        let mut m = m.clone();
        if matches!(m["type"].as_str(), Some("load" | "fields"))
            && let Some(f) = m["fields"].as_object_mut()
        {
            f.extend(self.set.clone());
        }
        if let Some(name) = m["body_file"].as_str().filter(|n| n.chars().all(|c| c.is_ascii_hexdigit())) {
            m["body"] = Value::String(
                std::fs::read_to_string(self.folder.join("replies").join(format!("{name}.txt"))).unwrap_or_default(),
            );
        }
        self.localise(&mut m);
        m
    }

    /// Saved files in place of their addresses (nothing in place of one that wasn't saved).
    fn localise(&self, v: &mut Value) {
        let set: HashSet<&str> = self.set.values().filter_map(Value::as_str).collect();
        media_strings(v, &mut |s| {
            if !set.contains(s.as_str()) {
                *s = self.file_of(s);
            }
        });
    }

    fn file_of(&self, address: &str) -> String {
        const NOTHING: &str = "data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7";
        self.doc.files.get(address).cloned().unwrap_or_else(|| NOTHING.into())
    }

    /// The saved file behind an address in the feed.
    pub fn saved(&self, address: &str) -> Option<PathBuf> {
        self.doc.files.get(address).map(|rel| self.folder.join(rel))
    }

    /// What the page's runtime needs to run segment `k`: its clock's start, its random numbers'
    /// seed, and its messages (each with its time).
    pub fn payload(&self, k: usize) -> Value {
        let Some(s) = self.segments.get(k) else { return Value::Null };
        let run = &self.doc.runs[s.run];
        let mut messages: Vec<Value> = Vec::new();
        if let Some(b) = &s.base {
            messages.push(json!([s.start, self.message(b)]));
        }
        messages.extend(
            self.entries[s.entries.clone()]
                .iter()
                .filter(|e| e.run == s.run && e.m["type"] != "kept")
                .map(|e| json!([e.at, self.message(&e.m)])),
        );
        json!({
            "segment": k,
            "start": s.start,
            "epoch_ms": self.doc.started_ms,
            "seed": run.seed,
            "messages": messages,
        })
    }

    /// Where each segment is and the pauses, for the page that steps it.
    pub fn outline(&self) -> Value {
        json!({
            "segments": self.segments.iter().map(|s| json!([s.from, s.to.min(1e12), s.start])).collect::<Vec<_>>(),
            "pauses": self.doc.pauses,
            "on_air_ms": ON_AIR_MS,
        })
    }

    /// The page as on air, with the clip's settings (a custom widget's are written into its code).
    pub fn page(&self) -> String {
        let mut html = match &self.doc.widget.custom {
            Some(_) => {
                let mut i = self.doc.widget.clone();
                let mut now: Map<String, Value> = self
                    .doc
                    .variables
                    .iter()
                    .filter_map(|v| Some((v["name"].as_str()?.to_string(), v["default"].clone())))
                    .collect();
                if let Value::Object(f) = &i.fields {
                    let mut f = f.clone();
                    f.extend(now);
                    now = f;
                }
                now.extend(self.set.clone());
                let mut now = Value::Object(now);
                self.localise(&mut now);
                i.fields = now;
                page::build(&i)
            }
            None => std::fs::read_to_string(self.folder.join("index.html"))
                .unwrap_or_else(|_| page::build(&self.doc.widget)),
        };
        if !self.doc.css.trim().is_empty() {
            let css = format!("<style>{}</style></body>", self.doc.css.replace("</style", "<\\/style"));
            match html.rfind("</body>") {
                Some(i) => html.replace_range(i..i + "</body>".len(), &css),
                None => html.push_str(&css),
            }
        }
        html
    }

    /// The widget with the clip's settings (drawn natively).
    pub fn instance(&self, state: &State) -> Instance {
        let mut i = self.doc.widget.clone();
        let mut f = state.fields.clone();
        f.extend(self.set.clone());
        i.fields = Value::Object(f);
        i
    }

    /// Brings `state` to `wall` (forwards from where it is, or again from the start).
    pub fn advance(&self, state: &mut State, wall: f64) {
        if state.at.is_none_or(|at| wall < at) {
            *state = State::default();
        }
        while let Some(e) = self.entries.get(state.next).filter(|e| e.at <= wall) {
            state.take(&e.m, e.at);
            state.next += 1;
            state.last = e.at;
        }
        state.at = Some(wall);
    }
}

fn same(a: &Value, b: &Value) -> bool {
    match (a.as_f64(), b.as_f64()) {
        (Some(a), Some(b)) => (a - b).abs() < 1e-9,
        _ => a == b,
    }
}

/// What [`EDITS`] names an event by: its number, or (a test sent to one widget, which has none)
/// `t` and when it was made.
pub fn event_key(e: &Value) -> String {
    match e["id"].as_u64().filter(|i| *i > 0) {
        Some(i) => i.to_string(),
        None => format!("t{}", e["ts_ms"]),
    }
}

/// Leaves out or moves events: each `event`, its `alert` (which keeps its distance from it) and
/// its place among the recent ones.
fn edit(entries: &mut Vec<Entry>, edits: &Map<String, Value>, doc: &Recorded) {
    let came: HashMap<String, f64> =
        entries.iter().filter(|e| e.m["type"] == "event").map(|e| (event_key(&e.m["event"]), e.at)).collect();
    entries.retain_mut(|e| {
        if e.m["type"] == "load" {
            if let Some(r) = e.m["recents"].as_array_mut() {
                r.retain(|x| !edits.contains_key(&event_key(x)));
            }
            return true;
        }
        if !matches!(e.m["type"].as_str(), Some("event" | "alert")) {
            return true;
        }
        let which = event_key(&e.m["event"]);
        match edits.get(&which) {
            None => true,
            Some(to) => match to.as_f64() {
                Some(ms) => {
                    e.at = doc.wall(ms) + ON_AIR_MS + e.at - came.get(&which).copied().unwrap_or(e.at);
                    true
                }
                None => false,
            },
        }
    });
}

/// What a widget drawn natively shows at a moment of the take.
#[derive(Debug, Clone, Default)]
pub struct State {
    /// The next entry of the feed, the last one's time, and the time reached.
    next: usize,
    last: f64,
    at: Option<f64>,
    /// Chat and events so far (deleted ones marked), its totals, storage and settings.
    pub chat: Arc<Vec<ChatEvent>>,
    pub session: Session,
    pub stored: Map<String, Value>,
    pub fields: Map<String, Value>,
    /// The alert handed to it last, and when.
    pub alert: Option<(ChatEvent, f64)>,
    pub placeholder: Option<Vec<ChatEvent>>,
}

/// Events kept (as the compositor keeps them).
const KEPT: usize = 300;

impl State {
    fn take(&mut self, m: &Value, at: f64) {
        fn of<T: serde::de::DeserializeOwned>(v: &Value) -> Option<T> {
            serde_json::from_value(v.clone()).ok()
        }
        let map = |v: &Value| v.as_object().cloned().unwrap_or_default();
        match m["type"].as_str().unwrap_or("") {
            "load" => {
                self.chat = Arc::new(of(&m["recents"]).unwrap_or_default());
                self.session = of(&m["session"]).unwrap_or_default();
                self.stored = map(&m["storage"]);
                self.fields = map(&m["fields"]);
                self.placeholder = of(&m["placeholder"]);
            }
            "event" => {
                let Some(e) = of::<ChatEvent>(&m["event"]) else { return };
                let chat = Arc::make_mut(&mut self.chat);
                if let Kind::Deletion { native_id, user_id } = &e.kind {
                    for x in chat.iter_mut().filter(|x| x.platform == e.platform) {
                        let gone = native_id.is_some() && x.native_id == *native_id
                            || user_id.is_some() && x.user.as_ref().map(|u| &u.id) == user_id.as_ref();
                        x.deleted |= gone;
                    }
                }
                chat.push(e);
                if chat.len() > KEPT {
                    chat.remove(0);
                }
            }
            "session" => self.session = of(&m["session"]).unwrap_or_default(),
            "storage" => self.stored = map(&m["storage"]),
            "fields" => self.fields = map(&m["fields"]),
            "alert" => self.alert = of(&m["event"]).map(|e| (e, at)),
            "skip" => self.alert = None,
            "placeholder" => self.placeholder = if m["on"] == true { of(&m["samples"]) } else { None },
            _ => {}
        }
    }

    /// When it was last handed something (wall ms).
    pub fn last(&self) -> f64 {
        self.last
    }

    /// A number that changes with what's shown (not with time alone).
    pub fn step(&self) -> usize {
        self.next
    }
}

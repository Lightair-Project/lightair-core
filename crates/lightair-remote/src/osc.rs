//! OSC 1.0 over UDP (docs/remote-api.md, "OSC"): lighting desks, TouchOSC and show-control
//! software drive Lightair with `/lightair/…` messages, each answered by the same remote API
//! methods the other ways in use. Every address that sets a state also replies with it to whoever
//! sent a message, so a fader follows the mixer.
//!
//! It listens on 127.0.0.1 unless told another interface's address, and can be limited to a list
//! of senders (`Osc::start`): anyone it lets in can switch scenes and stop recordings.
//!
//! The codec is written from the OSC 1.0 specification: messages and bundles, with the argument
//! types `i f s T F N d h` (the others are skipped).

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::{Value, json};

use crate::{Call, Handler};

/// What OSC apps send to by default.
pub const DEFAULT_PORT: u16 = 8000;

/// Messages start with this.
pub const PREFIX: &str = "/lightair";

/// Who sent us something this recently gets replies.
const PEER_FOR: Duration = Duration::from_secs(600);

/// The addresses Lightair answers: (address, what it does), as Settings lists them.
pub const ADDRESSES: [(&str, &str); 14] = [
    ("/lightair/scene \"Name\"", "Switch to a scene (a number picks by position)"),
    ("/lightair/scene/next", "Switch to the next scene"),
    ("/lightair/scene/previous", "Switch to the previous scene"),
    ("/lightair/transition", "Take: put the staged scene on air"),
    ("/lightair/stream/start", "Go live"),
    ("/lightair/stream/stop", "End the stream"),
    ("/lightair/record/start", "Start recording"),
    ("/lightair/record/stop", "Stop recording"),
    ("/lightair/record/toggle", "Start or stop recording"),
    ("/lightair/clip", "Save a clip"),
    ("/lightair/source \"Name\" show|hide", "Show or hide a source in its scene"),
    ("/lightair/mixer/Track/volume f", "A track's volume, 0 to 1"),
    ("/lightair/mixer/Track/mute i", "Mute (1) or unmute (0) a track"),
    ("/lightair/mixer/master/volume f", "The master's volume, 0 to 1"),
];

/// The address list as text, for Copy list.
pub fn address_list() -> String {
    ADDRESSES.iter().map(|(a, d)| format!("{a}\t{d}")).collect::<Vec<_>>().join("\n")
}

#[derive(Debug, Clone, PartialEq)]
pub enum Arg {
    Int(i64),
    Float(f64),
    Str(String),
    Bool(bool),
    Nil,
}

impl Arg {
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Arg::Int(i) => Some(*i as f64),
            Arg::Float(f) => Some(*f),
            Arg::Bool(b) => Some(f64::from(u8::from(*b))),
            _ => None,
        }
    }
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Arg::Str(s) => Some(s),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    pub address: String,
    pub args: Vec<Arg>,
}

fn padded(n: usize) -> usize {
    (n + 3) & !3
}

fn string_at(b: &[u8], at: usize) -> Option<(String, usize)> {
    let rest = b.get(at..)?;
    let end = rest.iter().position(|c| *c == 0)?;
    let s = std::str::from_utf8(&rest[..end]).ok()?.to_owned();
    let next = at + padded(end + 1);
    (next <= b.len()).then_some((s, next))
}

fn take<const N: usize>(b: &[u8], at: usize) -> Option<[u8; N]> {
    b.get(at..at + N)?.try_into().ok()
}

fn message(b: &[u8]) -> Option<Message> {
    let (address, mut at) = string_at(b, 0)?;
    if !address.starts_with('/') {
        return None;
    }
    // an old sender may leave the type tags out: a message without arguments
    let Some((tags, next)) = (at < b.len()).then(|| string_at(b, at)).flatten() else {
        return Some(Message { address, args: vec![] });
    };
    at = next;
    let mut args = vec![];
    for t in tags.strip_prefix(',')?.chars() {
        match t {
            'i' => {
                args.push(Arg::Int(i32::from_be_bytes(take(b, at)?).into()));
                at += 4;
            }
            'f' => {
                args.push(Arg::Float(f32::from_be_bytes(take(b, at)?).into()));
                at += 4;
            }
            'h' => {
                args.push(Arg::Int(i64::from_be_bytes(take(b, at)?)));
                at += 8;
            }
            'd' => {
                args.push(Arg::Float(f64::from_be_bytes(take(b, at)?)));
                at += 8;
            }
            's' | 'S' => {
                let (s, next) = string_at(b, at)?;
                args.push(Arg::Str(s));
                at = next;
            }
            'T' => args.push(Arg::Bool(true)),
            'F' => args.push(Arg::Bool(false)),
            'N' | 'I' => args.push(Arg::Nil),
            // blobs, timetags, characters, colours, MIDI: skipped
            'b' => {
                let n = u32::from_be_bytes(take(b, at)?) as usize;
                at += 4 + padded(n);
            }
            't' => at += 8,
            'c' | 'r' | 'm' => at += 4,
            _ => return None,
        }
    }
    Some(Message { address, args })
}

/// The messages in a packet: one message, or a bundle's (nested bundles flattened, in order).
pub fn decode(b: &[u8]) -> Vec<Message> {
    let mut out = vec![];
    decode_into(b, &mut out, 0);
    out
}

fn decode_into(b: &[u8], out: &mut Vec<Message>, depth: u8) {
    if let Some(rest) = b.strip_prefix(b"#bundle\0") {
        if depth > 8 || rest.len() < 8 {
            return;
        }
        let mut at = 8; // the time tag
        while let Some(len) = take::<4>(rest, at) {
            let len = u32::from_be_bytes(len) as usize;
            at += 4;
            let Some(el) = rest.get(at..at + len) else { return };
            decode_into(el, out, depth + 1);
            at += len;
        }
    } else if let Some(m) = message(b) {
        out.push(m);
    }
}

fn push_str(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(s.as_bytes());
    out.push(0);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

pub fn encode(m: &Message) -> Vec<u8> {
    let mut out = vec![];
    push_str(&mut out, &m.address);
    let mut tags = String::from(",");
    let mut data = vec![];
    for a in &m.args {
        match a {
            Arg::Int(i) => {
                tags.push('i');
                data.extend_from_slice(&(*i as i32).to_be_bytes());
            }
            Arg::Float(f) => {
                tags.push('f');
                data.extend_from_slice(&(*f as f32).to_be_bytes());
            }
            Arg::Str(s) => {
                tags.push('s');
                push_str(&mut data, s);
            }
            Arg::Bool(b) => tags.push(if *b { 'T' } else { 'F' }),
            Arg::Nil => tags.push('N'),
        }
    }
    push_str(&mut out, &tags);
    out.extend(data);
    out
}

// ---- addresses to the remote API's methods ---------------------------------------------------

/// A track's name from an address part (`_` stands for a space, which addresses can't hold).
fn name_part(s: &str) -> String {
    s.replace('_', " ")
}

fn call(handler: &Handler, method: &str, params: Value) -> Result<Value, String> {
    handler(Call::new("OSC", method, params)).map_err(|e| e.message)
}

/// Fader 0 to 1 as dB (amplitude), and back.
fn to_db(v: f64) -> f64 {
    if v <= 0.0001 { -100.0 } else { (20.0 * v.log10()).clamp(-100.0, 0.0) }
}

fn from_db(db: f64) -> f64 {
    if db <= -100.0 { 0.0 } else { 10f64.powf(db / 20.0).clamp(0.0, 1.0) }
}

/// A button's press (a number above zero, `T`, or nothing); its release (0, `F`) does nothing.
fn pressed(args: &[Arg]) -> bool {
    args.first().and_then(Arg::as_f64).is_none_or(|v| v > 0.0)
}

/// Does what `m` asks. `Err` says why it couldn't (logged, not sent back).
pub fn run(m: &Message, handler: &Handler) -> Result<(), String> {
    let rest = m.address.strip_prefix(PREFIX).ok_or("not a /lightair address")?;
    let parts: Vec<&str> = rest.split('/').filter(|p| !p.is_empty()).collect();
    let a = &m.args;
    let unit = |method: &str| -> Result<(), String> {
        if pressed(a) { call(handler, method, json!({})).map(|_| ()) } else { Ok(()) }
    };
    match parts.as_slice() {
        ["scene"] => {
            let scene = match a.first() {
                Some(Arg::Str(s)) => json!(s),
                Some(n) if n.as_f64().is_some() => {
                    // by position, from 1
                    let state = call(handler, "state.get", json!({}))?;
                    let i = n.as_f64().unwrap_or(0.0) as usize;
                    let scenes = state["scenes"].as_array().cloned().unwrap_or_default();
                    scenes.get(i.wrapping_sub(1)).map(|s| s["id"].clone()).ok_or("no scene at that position")?
                }
                _ => return Err("/scene takes a scene's name".into()),
            };
            call(handler, "scene.switch", json!({"scene": scene})).map(|_| ())
        }
        ["scene", which @ ("next" | "previous")] => {
            if !pressed(a) {
                return Ok(());
            }
            let state = call(handler, "state.get", json!({}))?;
            let scenes = state["scenes"].as_array().cloned().unwrap_or_default();
            if scenes.is_empty() {
                return Err("no scenes".into());
            }
            let now = scenes.iter().position(|s| s["on_air"] == true).unwrap_or(0);
            let to = if *which == "next" { (now + 1) % scenes.len() } else { (now + scenes.len() - 1) % scenes.len() };
            call(handler, "scene.switch", json!({"scene": scenes[to]["id"]})).map(|_| ())
        }
        ["transition"] => unit("staging.take"),
        ["stream", "start"] => unit("stream.start"),
        ["stream", "stop"] => unit("stream.stop"),
        ["stream", "toggle"] => unit("stream.toggle"),
        ["record", "start"] => unit("record.start"),
        ["record", "stop"] => unit("record.stop"),
        ["record", "toggle"] => unit("record.toggle"),
        ["clip"] => unit("clip.save"),
        ["source"] => {
            let name = a.first().and_then(Arg::as_str).ok_or("/source takes a source's name, then show or hide")?;
            let visible = match a.get(1) {
                Some(Arg::Str(s)) if s.eq_ignore_ascii_case("show") => true,
                Some(Arg::Str(s)) if s.eq_ignore_ascii_case("hide") => false,
                Some(v) if v.as_f64().is_some() => v.as_f64().unwrap_or(0.0) > 0.0,
                _ => return Err("/source takes show or hide".into()),
            };
            call(handler, "object.update", json!({"object": name, "visible": visible})).map(|_| ())
        }
        ["mixer", track, "volume"] => {
            let v = a.first().and_then(Arg::as_f64).ok_or("volume takes a number from 0 to 1")?;
            let mut p = json!({"volume_db": to_db(v.clamp(0.0, 1.0))});
            set_track(&mut p, track);
            call(handler, "audio.set", p).map(|_| ())
        }
        ["mixer", track, "mute"] => {
            let v = a.first().and_then(Arg::as_f64).ok_or("mute takes 1 or 0")?;
            let mut p = json!({"muted": v > 0.0});
            set_track(&mut p, track);
            call(handler, "audio.set", p).map(|_| ())
        }
        _ => Err(format!("no address {}", m.address)),
    }
}

fn set_track(p: &mut Value, track: &str) {
    if track.eq_ignore_ascii_case("master") {
        p["master"] = json!(true);
    } else {
        p["track"] = json!(name_part(track));
    }
}

/// The messages that tell a sender about an event, if it's one that sets a state.
pub fn replies(name: &str, d: &Value) -> Vec<Message> {
    let m = |address: String, arg: Arg| Message { address: format!("{PREFIX}{address}"), args: vec![arg] };
    let word = |s: &str| s.replace(' ', "_");
    match name {
        "scene.program" => d["name"].as_str().map(|n| vec![m("/scene".into(), Arg::Str(n.into()))]).unwrap_or_default(),
        "record.state" => vec![m("/record/state".into(), Arg::Int(i64::from(d["active"] == true)))],
        "stream.state" => vec![m("/stream/state".into(), Arg::Int(i64::from(d["active"] == true)))],
        "audio.volume" => match (d["source_name"].as_str(), d["volume_db"].as_f64()) {
            (Some(n), Some(db)) => vec![m(format!("/mixer/{}/volume", word(n)), Arg::Float(from_db(db)))],
            _ => vec![],
        },
        "audio.mute" => match (d["source_name"].as_str(), d["muted"].as_bool()) {
            (Some(n), Some(x)) => vec![m(format!("/mixer/{}/mute", word(n)), Arg::Int(i64::from(x)))],
            _ => vec![],
        },
        _ => vec![],
    }
}

// ---- the server ------------------------------------------------------------------------------

struct Inner {
    socket: UdpSocket,
    stop: AtomicBool,
    /// Who may send (empty: whoever can reach the address it listens on).
    allow: Mutex<Vec<IpAddr>>,
    /// Packets thrown away because their sender isn't in `allow`.
    dropped: AtomicU64,
    peers: Mutex<Vec<(SocketAddr, Instant)>>,
}

/// The OSC server. Dropping it stops it and lets go of the port.
pub struct Osc {
    inner: Arc<Inner>,
    port: u16,
    bind: IpAddr,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Osc {
    /// Listens on UDP `port` at `bind` only (`127.0.0.1`: this computer; a network interface's
    /// address: that network), and throws away packets from anyone not in `allow` when it isn't
    /// empty. Replies go only to senders that were allowed.
    pub fn start(port: u16, bind: IpAddr, allow: Vec<IpAddr>, handler: Handler) -> io::Result<Osc> {
        let socket = UdpSocket::bind((bind, port))?;
        let port = socket.local_addr()?.port();
        let inner = Arc::new(Inner {
            socket,
            stop: AtomicBool::new(false),
            allow: Mutex::new(allow),
            dropped: AtomicU64::new(0),
            peers: Mutex::new(vec![]),
        });
        let i = inner.clone();
        let thread = std::thread::Builder::new().name("lightair-osc".into()).spawn(move || {
            let mut buf = vec![0u8; 65_536];
            while !i.stop.load(Ordering::Relaxed) {
                let Ok((n, from)) = i.socket.recv_from(&mut buf) else { continue };
                if i.stop.load(Ordering::Relaxed) {
                    break;
                }
                if n == 0 {
                    continue;
                }
                if !i.allowed(from.ip()) {
                    i.dropped.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                {
                    let mut peers = i.peers.lock();
                    peers.retain(|(p, t)| p != &from && t.elapsed() < PEER_FOR);
                    peers.push((from, Instant::now()));
                }
                for m in decode(&buf[..n]) {
                    if let Err(e) = run(&m, &handler) {
                        tracing::debug!(address = %m.address, %e, "OSC message not done");
                    }
                }
            }
        })?;
        tracing::info!(port, %bind, "OSC listening");
        Ok(Osc { inner, port, bind, thread: Some(thread) })
    }

    /// Changes who may send, at once.
    pub fn set_allow(&self, allow: Vec<IpAddr>) {
        let mut now = self.inner.allow.lock();
        if *now != allow {
            *now = allow;
            drop(now);
            let i = &self.inner;
            i.peers.lock().retain(|(p, _)| i.allowed(p.ip()));
        }
    }

    /// The address it listens on.
    pub fn bound(&self) -> IpAddr {
        self.bind
    }

    /// How many packets were thrown away because of who sent them.
    pub fn dropped(&self) -> u64 {
        self.inner.dropped.load(Ordering::Relaxed)
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Someone has sent a message lately (so events are worth working out).
    pub fn has_peers(&self) -> bool {
        self.inner.peers.lock().iter().any(|(_, t)| t.elapsed() < PEER_FOR)
    }

    /// Tells whoever has sent a message lately about an event that sets a state.
    pub fn emit(&self, name: &str, data: &Value) {
        let msgs = replies(name, data);
        if msgs.is_empty() {
            return;
        }
        let peers: Vec<SocketAddr> =
            self.inner.peers.lock().iter().filter(|(_, t)| t.elapsed() < PEER_FOR).map(|(p, _)| *p).collect();
        for m in msgs {
            let bytes = encode(&m);
            for p in &peers {
                let _ = self.inner.socket.send_to(&bytes, p);
            }
        }
    }
}

impl Inner {
    fn allowed(&self, ip: IpAddr) -> bool {
        let ip = match ip {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
            v4 => v4,
        };
        let allow = self.allow.lock();
        allow.is_empty() || allow.contains(&ip)
    }
}

/// Addresses written by a person, separated by commas, spaces or lines; what isn't an address is
/// left out. Words with no address among them (a half-typed one) allow nobody, never everybody.
pub fn parse_allow(text: &str) -> Vec<IpAddr> {
    let words = || text.split(|c: char| c == ',' || c == ';' || c.is_whitespace()).filter(|w| !w.is_empty());
    let list: Vec<IpAddr> = words().filter_map(|w| w.parse::<IpAddr>().ok()).collect();
    if list.is_empty() && words().next().is_some() { vec![IpAddr::V4(Ipv4Addr::UNSPECIFIED)] } else { list }
}

/// The address OSC listens on for a chosen interface address: this computer's own (`127.0.0.1`)
/// when nothing is chosen or the choice isn't an address.
pub fn bind_address(listen: &str) -> IpAddr {
    listen.trim().parse().unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST))
}

impl Drop for Osc {
    fn drop(&mut self) {
        self.inner.stop.store(true, Ordering::Relaxed);
        // wakes the receiving thread so it sees it's stopping
        let _ = self.inner.socket.send_to(&[0], (self.bind, self.port));
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

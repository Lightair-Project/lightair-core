//! The guest server: HTTPS on one TCP port, a thread per connection (a few at most per address).
//!
//! | Request | What it does |
//! |---|---|
//! | `GET /join/<link>` (`/page.css`, `/page.js`) | The joining page |
//! | `GET /join/<link>/info` | The show, the host, the name and quality the host set, the ICE servers |
//! | `POST /join/<link>/knock` `{"name", "session"?}` | Joins the lobby: a session secret back (`409`: someone else is on this link) |
//! | `GET /join/<link>/state` | The lobby: `waiting`, `admitted` or `declined` |
//! | `POST /join/<link>/offer` (SDP) | Once admitted: the WebRTC answer (`201`, SDP) |
//! | `GET /join/<link>/program` | Once connected: the program picture (JPEG; `204` while there's none) |
//! | `POST /join/<link>/leave` | Leaves |
//!
//! Every request after the knock carries the session in `X-Lightair-Session`. An unknown,
//! expired or revoked link, a wrong session or any other path gets a bare `404`. Addresses that
//! keep asking for links that don't exist are shut out for a while.

use std::collections::HashMap;
use std::io::{self, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::http::{self, Bad, Request};
use crate::{Guest, Inner, b64, peer, same, secret, unb64};

const PAGE: &str = include_str!("../page/join.html");
const CSS: &str = include_str!("../page/join.css");
const JS: &str = include_str!("../page/join.js");

/// The most connections at once, and from one address.
const MOST_CONNECTIONS: usize = 64;
const MOST_PER_ADDRESS: usize = 8;
/// A connection with nothing to say for this long is closed.
const IDLE: Duration = Duration::from_secs(15);
/// Requests from one address that don't carry a session (pages, knocks, wrong links), a minute.
const OPEN_PER_MINUTE: usize = 60;
/// Every request from one address, a second (the program picture and the lobby's questions).
const ANY_PER_SECOND: usize = 40;
/// Joins (knocks) a minute: from one address, and on one link.
const KNOCKS_PER_ADDRESS: usize = 6;
const KNOCKS_PER_LINK: usize = 12;
/// Wrong links from one address in ten minutes before it's shut out, and for how long.
const MISSES: usize = 20;
const SHUT_OUT: Duration = Duration::from_secs(15 * 60);
/// Refused joins on a link before it's locked, and for how long.
const REFUSALS: u32 = 20;
const LOCKED: Duration = Duration::from_secs(10 * 60);
/// Offers one session may make a minute (each reconnection is one).
const OFFERS_PER_MINUTE: usize = 10;
/// Addresses remembered at most.
const MOST_ADDRESSES: usize = 4096;

/// The server while it runs; dropping it stops it.
pub(crate) struct Running {
    pub port: u16,
    stop: Arc<AtomicBool>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[derive(Default)]
struct Address {
    any: Vec<Instant>,
    open: Vec<Instant>,
    knocks: Vec<Instant>,
    misses: Vec<Instant>,
    shut_until: Option<Instant>,
    connections: usize,
    seen: Option<Instant>,
}

/// What each address has asked lately.
#[derive(Default)]
pub(crate) struct Limits {
    addresses: HashMap<IpAddr, Address>,
}

/// Keeps the times within `window` and says whether there's room for one more under `most`
/// (adding it if so).
fn take(times: &mut Vec<Instant>, now: Instant, window: Duration, most: usize) -> bool {
    times.retain(|t| now.duration_since(*t) < window);
    if times.len() >= most {
        return false;
    }
    times.push(now);
    true
}

impl Limits {
    fn address(&mut self, ip: IpAddr, now: Instant) -> &mut Address {
        if self.addresses.len() >= MOST_ADDRESSES && !self.addresses.contains_key(&ip) {
            // forget the address heard from longest ago that isn't connected
            if let Some(old) =
                self.addresses.iter().filter(|(_, a)| a.connections == 0).min_by_key(|(_, a)| a.seen).map(|(ip, _)| *ip)
            {
                self.addresses.remove(&old);
            }
        }
        let a = self.addresses.entry(ip).or_default();
        a.seen = Some(now);
        a
    }

    fn shut_out(&mut self, ip: IpAddr, now: Instant) -> bool {
        self.address(ip, now).shut_until.is_some_and(|t| t > now)
    }

    fn connect(&mut self, ip: IpAddr, now: Instant) -> bool {
        let a = self.address(ip, now);
        if a.shut_until.is_some_and(|t| t > now) || a.connections >= MOST_PER_ADDRESS {
            return false;
        }
        a.connections += 1;
        true
    }

    fn disconnect(&mut self, ip: IpAddr) {
        if let Some(a) = self.addresses.get_mut(&ip) {
            a.connections = a.connections.saturating_sub(1);
        }
    }

    fn any(&mut self, ip: IpAddr, now: Instant) -> bool {
        take(&mut self.address(ip, now).any, now, Duration::from_secs(1), ANY_PER_SECOND)
    }

    fn open(&mut self, ip: IpAddr, now: Instant) -> bool {
        take(&mut self.address(ip, now).open, now, Duration::from_secs(60), OPEN_PER_MINUTE)
    }

    fn knock(&mut self, ip: IpAddr, now: Instant) -> bool {
        take(&mut self.address(ip, now).knocks, now, Duration::from_secs(60), KNOCKS_PER_ADDRESS)
    }

    fn miss(&mut self, ip: IpAddr, now: Instant) {
        let a = self.address(ip, now);
        if !take(&mut a.misses, now, Duration::from_secs(600), MISSES) {
            a.shut_until = Some(now + SHUT_OUT);
            a.misses.clear();
            tracing::info!(%ip, "guests: an address asking for links that don't exist is shut out");
        }
    }
}

pub(crate) fn start(inner: Arc<Inner>) -> io::Result<Running> {
    let wanted = if inner.config.port == 0 { crate::DEFAULT_PORT } else { inner.config.port };
    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, wanted))
        .or_else(|_| TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)))?;
    let port = listener.local_addr()?.port();
    listener.set_nonblocking(true)?;
    let identity = crate::tls::Identity::load_or_make(inner.config.identity_dir.as_deref(), &[crate::host_address()])
        .map_err(io::Error::other)?;
    let tls = identity.server_config().map_err(io::Error::other)?;
    let stop = Arc::new(AtomicBool::new(false));
    let s = stop.clone();
    let weak = Arc::downgrade(&inner);
    std::thread::Builder::new().name("lightair-guests-http".into()).spawn(move || accept(listener, tls, weak, s))?;
    tracing::info!(port, "guests: the guest server is listening (HTTPS)");
    Ok(Running { port, stop })
}

fn accept(listener: TcpListener, tls: Arc<rustls::ServerConfig>, inner: Weak<Inner>, stop: Arc<AtomicBool>) {
    let open = Arc::new(AtomicUsize::new(0));
    let mut last_housekeeping = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        let Some(strong) = inner.upgrade() else { return };
        if last_housekeeping.elapsed() > Duration::from_millis(500) {
            last_housekeeping = Instant::now();
            strong.housekeep();
        }
        match listener.accept() {
            Ok((stream, peer)) => {
                let now = Instant::now();
                if open.load(Ordering::Relaxed) >= MOST_CONNECTIONS || !strong.limits.lock().connect(peer.ip(), now) {
                    let _ = stream.shutdown(Shutdown::Both);
                    continue;
                }
                open.fetch_add(1, Ordering::Relaxed);
                let (tls, weak, count) = (tls.clone(), inner.clone(), open.clone());
                let spawned = std::thread::Builder::new().name("lightair-guests-conn".into()).spawn(move || {
                    if let Some(i) = weak.upgrade() {
                        serve(stream, peer, &tls, &i);
                        i.limits.lock().disconnect(peer.ip());
                    }
                    count.fetch_sub(1, Ordering::Relaxed);
                });
                if spawned.is_err() {
                    open.fetch_sub(1, Ordering::Relaxed);
                    strong.limits.lock().disconnect(peer.ip());
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                drop(strong);
                std::thread::sleep(Duration::from_millis(30));
            }
            Err(_) => {
                drop(strong);
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

type Tls = rustls::StreamOwned<rustls::ServerConnection, TcpStream>;

fn serve(tcp: TcpStream, peer: SocketAddr, tls: &Arc<rustls::ServerConfig>, inner: &Arc<Inner>) {
    let _ = tcp.set_nonblocking(false);
    let _ = tcp.set_nodelay(true);
    if tcp.set_read_timeout(Some(IDLE)).is_err() || tcp.set_write_timeout(Some(IDLE)).is_err() {
        return;
    }
    let Ok(socket) = tcp.try_clone() else { return };
    let Ok(conn) = rustls::ServerConnection::new(tls.clone()) else { return };
    let mut stream: Tls = rustls::StreamOwned::new(conn, tcp);
    for _ in 0..10_000 {
        let req = match http::read_request(&mut stream) {
            Ok(r) => r,
            Err(Bad::Closed) => return,
            Err(Bad::Refuse(status)) => {
                let _ = http::respond(&mut stream, status, "", b"", "", false);
                return;
            }
        };
        if crate::ws::wanted(&req) {
            // the guest's signalling socket (the guests protocol §3)
            match socket_invite(&req, peer.ip(), inner) {
                Some(key) => {
                    let timeout = |d: Option<Duration>| {
                        let _ = socket.set_read_timeout(d);
                    };
                    crate::ws::serve(&mut stream, &req, peer.ip(), inner, key, &timeout);
                }
                None => {
                    let _ = http::respond(&mut stream, 404, "", b"", "", false);
                }
            }
            break;
        }
        let keep = req.keep_alive();
        let answer = route(&req, peer.ip(), inner);
        let ok = http::respond(&mut stream, answer.status, answer.kind, &answer.body, &answer.extra, keep).is_ok();
        if !ok || !keep {
            break;
        }
    }
    let _ = stream.flush();
    stream.conn.send_close_notify();
    let _ = stream.flush();
}

/// The invite whose guest socket (`/join/<secret>/ws`) `req` asks for, under the same limits as
/// every request; `None` (a bare 404) for anything else.
fn socket_invite(req: &Request, ip: IpAddr, inner: &Arc<Inner>) -> Option<String> {
    let now = Instant::now();
    {
        let mut limits = inner.limits.lock();
        if limits.shut_out(ip, now) || !limits.any(ip, now) || !limits.open(ip, now) {
            return None;
        }
    }
    let path = req.path.split(['?', '#']).next().unwrap_or("");
    let token = path.strip_prefix("/join/").and_then(|p| p.strip_suffix("/ws")).and_then(unb64::<24>);
    let found = token.and_then(|token| {
        let state = inner.state.lock();
        let mut found = None;
        for inv in &state.invites {
            if same(&inv.token, &token) & (inv.expires > now) {
                found = Some(inv.key.clone());
            }
        }
        found
    });
    if found.is_none() {
        inner.limits.lock().miss(ip, now);
    }
    found
}

struct Answer {
    status: u16,
    kind: &'static str,
    body: Vec<u8>,
    extra: String,
}

impl Answer {
    fn bare(status: u16) -> Answer {
        Answer { status, kind: "", body: Vec::new(), extra: String::new() }
    }

    fn json(status: u16, v: Value) -> Answer {
        Answer { status, kind: "application/json", body: v.to_string().into_bytes(), extra: String::new() }
    }
}

/// One request answered.
fn route(req: &Request, ip: IpAddr, inner: &Arc<Inner>) -> Answer {
    let now = Instant::now();
    {
        let mut limits = inner.limits.lock();
        if limits.shut_out(ip, now) || !limits.any(ip, now) {
            return Answer::bare(429);
        }
    }
    let path = req.path.split(['?', '#']).next().unwrap_or("");
    let mut parts = path.strip_prefix("/join/").unwrap_or("").splitn(2, '/');
    let token = parts.next().unwrap_or("");
    let action = parts.next().unwrap_or("");
    let session_header = req.header("x-lightair-session");
    // what carries no session is limited harder (the page, joining, wrong links)
    if session_header.is_none() && !inner.limits.lock().open(ip, now) {
        return Answer::bare(429);
    }
    let Some(token) = unb64::<24>(token) else {
        inner.limits.lock().miss(ip, now);
        return Answer::bare(404);
    };
    let mut state = inner.state.lock();
    // every link compared, in constant time each
    let mut found = None;
    for (i, inv) in state.invites.iter().enumerate() {
        if same(&inv.token, &token) & (inv.expires > now) {
            found = Some(i);
        }
    }
    let Some(index) = found else {
        drop(state);
        inner.limits.lock().miss(ip, now);
        return Answer::bare(404);
    };
    let session = session_header.and_then(unb64::<16>);
    let (show, host) = (state.show.clone(), state.host.clone());
    let inv = &mut state.invites[index];
    let key = inv.key.clone();
    let ours = |g: &Guest| session.is_some_and(|s| same(&g.session, &s));
    match (req.method.as_str(), action) {
        // the page at `/join/<link>/`, so its files are found beside it
        ("GET", "") if !path.ends_with('/') => {
            Answer { status: 302, kind: "", body: Vec::new(), extra: format!("Location: {path}/\r\n") }
        }
        ("GET", "") => Answer {
            status: 200,
            kind: "text/html; charset=utf-8",
            body: PAGE.as_bytes().to_vec(),
            extra: http::page_policy(req.header("host"), inner.upload_origin().as_deref()),
        },
        ("GET", "page.css") => {
            Answer { status: 200, kind: "text/css; charset=utf-8", body: CSS.as_bytes().to_vec(), extra: String::new() }
        }
        ("GET", "page.js") => Answer {
            status: 200,
            kind: "text/javascript; charset=utf-8",
            body: JS.as_bytes().to_vec(),
            extra: String::new(),
        },
        ("GET", "info") => Answer::json(
            200,
            json!({
                "show": show,
                "host": host,
                "name": inv.settings.label,
                "height": inv.settings.camera.height(),
                "kbps": inv.settings.camera.kbps(),
                "music": inv.settings.microphone == crate::Microphone::Music,
                "ice": inner.config.ice,
            }),
        ),
        ("POST", "knock") => {
            if inv.locked_until.is_some_and(|t| t > now) {
                return Answer::bare(429);
            }
            let refuse = |inv: &mut crate::Invite, status: u16| {
                inv.refused += 1;
                if inv.refused >= REFUSALS {
                    inv.locked_until = Some(now + LOCKED);
                    inv.refused = 0;
                    tracing::info!("guests: a link was locked after repeated refused joins");
                }
                Answer::bare(status)
            };
            if !take(&mut inv.knocks, now, Duration::from_secs(60), KNOCKS_PER_LINK)
                || !inner.limits.lock().knock(ip, now)
            {
                return refuse(inv, 429);
            }
            let Ok(body) = serde_json::from_slice::<Value>(&req.body) else { return Answer::bare(400) };
            let Some(name) = body.get("name").and_then(Value::as_str).filter(|n| n.len() <= 400) else {
                return Answer::bare(400);
            };
            let name = crate::clean_name(name);
            let name = if name.is_empty() { "Guest".to_string() } else { name };
            let asked = body.get("session").and_then(Value::as_str).and_then(unb64::<16>);
            match &mut inv.guest {
                // the same page again (reloaded): its session goes on
                Some(g) if asked.is_some_and(|s| same(&g.session, &s)) => {
                    if g.declined {
                        return refuse(inv, 403);
                    }
                    g.name = name;
                    g.seen = now;
                    let s = b64(&g.session);
                    drop(state);
                    inner.sink.changed(&key);
                    Answer::json(200, json!({ "session": s }))
                }
                // someone else is on this link: one guest per link
                Some(g) if !g.declined && now.duration_since(g.seen) < Duration::from_secs(20) => refuse(inv, 409),
                _ => {
                    let session: [u8; 16] = secret();
                    inv.guest = Some(Guest {
                        session,
                        name,
                        admitted: false,
                        declined: false,
                        seen: now,
                        peer: None,
                        ever_connected: false,
                        offers: Vec::new(),
                        proto: None,
                    });
                    inv.left = false;
                    drop(state);
                    inner.sink.changed(&key);
                    Answer::json(200, json!({ "session": b64(&session) }))
                }
            }
        }
        ("GET", "state") => {
            let Some(g) = inv.guest.as_mut().filter(|g| ours(g)) else { return Answer::bare(404) };
            g.seen = now;
            let phase = if g.declined {
                "declined"
            } else if g.admitted {
                "admitted"
            } else {
                "waiting"
            };
            Answer::json(
                200,
                json!({
                    "phase": phase,
                    "show": show,
                    "host": host,
                    "height": inv.settings.camera.height(),
                    "kbps": inv.settings.camera.kbps(),
                    "music": inv.settings.microphone == crate::Microphone::Music,
                }),
            )
        }
        ("POST", "offer") => {
            let slot = inv.slot;
            let Some(g) = inv.guest.as_mut().filter(|g| ours(g)) else { return Answer::bare(404) };
            if !g.admitted || g.declined {
                return Answer::bare(403);
            }
            if !take(&mut g.offers, now, Duration::from_secs(60), OFFERS_PER_MINUTE) {
                return Answer::bare(429);
            }
            let kind = req.header("content-type").unwrap_or("");
            if !kind.starts_with("application/sdp") {
                return Answer::bare(415);
            }
            let Ok(offer) = String::from_utf8(req.body.clone()) else { return Answer::bare(400) };
            if !offer.starts_with("v=0") || offer.contains('\0') {
                return Answer::bare(400);
            }
            g.seen = now;
            // the old connection hangs up first
            g.peer = None;
            let port = state.server.as_ref().map_or(0, |s| s.port);
            drop(state);
            let weak = Arc::downgrade(inner);
            let k = key.clone();
            let ctx = peer::Context {
                key: key.clone(),
                sink: inner.sink.clone(),
                ice: inner.config.ice.iter().map(|u| peer::IceServer::stun(u)).collect(),
                relay_only: false,
                events: None,
                udp_port: if port == 0 { 0 } else { port.saturating_add(1 + slot as u16) },
                router: inner.router(),
                log: inner.route_log_file(),
                changed: Arc::new(move || {
                    if let Some(i) = weak.upgrade() {
                        mark_connected(&i, &k);
                        i.sink.changed(&k);
                    }
                }),
            };
            let made = inner.runtime().block_on(peer::answer(offer, ctx));
            match made {
                Ok((sdp, handle)) => {
                    let mut state = inner.state.lock();
                    let g = state
                        .invites
                        .iter_mut()
                        .find(|i| i.key == key)
                        .and_then(|i| i.guest.as_mut())
                        .filter(|g| ours(g) && g.admitted);
                    let Some(g) = g else { return Answer::bare(404) };
                    g.peer = Some(handle);
                    drop(state);
                    inner.sink.changed(&key);
                    Answer { status: 201, kind: "application/sdp", body: sdp.into_bytes(), extra: String::new() }
                }
                Err(e) => {
                    tracing::info!(%e, "guests: a guest's offer couldn't be answered");
                    Answer::bare(400)
                }
            }
        }
        ("GET", "program") => {
            let Some(g) = inv.guest.as_mut().filter(|g| ours(g)) else { return Answer::bare(404) };
            g.seen = now;
            let live = g.admitted && g.peer.as_ref().is_some_and(|p| p.state.connected.load(Ordering::Relaxed));
            drop(state);
            if !live {
                return Answer::bare(403);
            }
            inner.picture_wanted.store(inner.now_ms().max(1), Ordering::Relaxed);
            match inner.picture.lock().clone() {
                Some(jpeg) => Answer { status: 200, kind: "image/jpeg", body: jpeg.to_vec(), extra: String::new() },
                None => Answer::bare(204),
            }
        }
        ("POST", "leave") => {
            if !inv.guest.as_ref().is_some_and(ours) {
                return Answer::bare(404);
            }
            inv.guest = None;
            inv.left = true;
            drop(state);
            inner.sink.changed(&key);
            Answer::bare(204)
        }
        _ => {
            drop(state);
            inner.limits.lock().miss(ip, now);
            Answer::bare(404)
        }
    }
}

/// A guest whose connection came up has been connected (so a drop reads as reconnecting).
pub(crate) fn mark_connected(inner: &Inner, key: &str) {
    let mut state = inner.state.lock();
    if let Some(g) = state.invites.iter_mut().find(|i| i.key == key).and_then(|i| i.guest.as_mut())
        && g.peer.as_ref().is_some_and(|p| p.state.connected.load(Ordering::Relaxed))
    {
        g.ever_connected = true;
    }
}

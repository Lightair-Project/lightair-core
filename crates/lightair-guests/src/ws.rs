//! The same-network server's guest socket, `wss://<this computer>:<port>/join/<secret>/ws`
//! (§3 of the guests protocol): on this network the Mac is lightair.app's Durable Object itself,
//! so this speaks to the page exactly as the object does (welcome, waiting with a token, admitted,
//! declined, the call's setup, removed, ended) and hands the guest's messages to the host's logic
//! (`signal`) in §2.5's shape, with the connection's `gid`.

use std::io;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::protocol::{CloseFrame, Role, WebSocketConfig};
use tungstenite::{Message, WebSocket};

use crate::http::Request;
use crate::signal::{self, Via};
use crate::{Inner, b64, same, secret, unb64};

/// The most a guest's frame may be.
const MOST_FRAME: usize = 40 << 10;
/// Messages a second from the page, and the burst it may send at once.
const PER_SECOND: f64 = 20.0;
const BURST: f64 = 60.0;
/// Knocks a minute from one socket.
const KNOCKS: usize = 6;
/// Bad messages before the socket is closed.
const MOST_BAD: u32 = 5;
/// How often the socket looks for messages to send while the page is quiet.
const POLL: Duration = Duration::from_millis(40);

/// Whether `req` asks for the guest socket of a live invite, from this page's own origin.
pub(crate) fn wanted(req: &Request) -> bool {
    req.method == "GET"
        && req.header("upgrade").is_some_and(|u| u.eq_ignore_ascii_case("websocket"))
        && req.header("sec-websocket-key").is_some()
}

/// The page's origin must be this server's own (`https://` and the Host it asked for).
fn same_origin(req: &Request) -> bool {
    match (req.header("origin"), req.header("host")) {
        (Some(origin), Some(host)) => origin.strip_prefix("https://").is_some_and(|o| o.eq_ignore_ascii_case(host)),
        _ => false,
    }
}

/// Serves one guest socket on `stream` until it closes. `token` is the invite's secret from the
/// path (already checked live by the caller).
pub(crate) fn serve<S: io::Read + io::Write>(
    mut stream: S,
    req: &Request,
    _ip: IpAddr,
    inner: &Arc<Inner>,
    key: String,
    set_timeout: &dyn Fn(Option<Duration>),
) {
    if !same_origin(req) {
        let _ = crate::http::respond(&mut stream, 404, "", b"", "", false);
        return;
    }
    let Some(accept) = req.header("sec-websocket-key").map(|k| tungstenite::handshake::derive_accept_key(k.as_bytes()))
    else {
        return;
    };
    let head = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    if stream.write_all(head.as_bytes()).and_then(|_| stream.flush()).is_err() {
        return;
    }
    let config = WebSocketConfig::default().max_message_size(Some(MOST_FRAME)).max_frame_size(Some(MOST_FRAME));
    let mut ws = WebSocket::from_raw_socket(stream, Role::Server, Some(config));
    set_timeout(Some(POLL));
    let gid = b64(&secret::<12>());
    let (tx, rx) = std::sync::mpsc::channel::<Value>();
    let via: Via = Arc::new(move |v| {
        let _ = tx.send(v);
    });
    inner.local_gids.lock().push((key.clone(), gid.clone()));
    let welcome = {
        let state = inner.state.lock();
        let inv = state.invites.iter().find(|i| i.key == key);
        inv.map(|inv| {
            json!({
                "t": "welcome", "v": 1, "show": state.show, "host": state.host, "guest": inv.settings.label,
                "preset": inv.settings.preset.label(), "hostOnline": true, "relay": inner.relay_configured(),
                "stun": inner.config.ice, "uploadOrigin": inner.upload_origin(),
            })
        })
    };
    let mut session = Socket { inner: inner.clone(), key: key.clone(), gid: gid.clone(), via, knocks: Vec::new(), bad: 0 };
    if let Some(w) = welcome {
        let _ = ws.send(Message::text(w.to_string()));
        session.run(&mut ws, &rx);
    }
    // the guest's socket is gone
    inner.local_gids.lock().retain(|(k, g)| !(k == &key && g == &gid));
    let via = session.via.clone();
    signal::on_message(inner, &key, &via, &json!({"t": "guest-gone", "gid": gid, "reason": "closed"}));
}

struct Socket {
    inner: Arc<Inner>,
    key: String,
    gid: String,
    via: Via,
    knocks: Vec<Instant>,
    bad: u32,
}

impl Socket {
    fn run<S: io::Read + io::Write>(&mut self, ws: &mut WebSocket<S>, rx: &Receiver<Value>) {
        let mut allowance = BURST;
        let mut last = Instant::now();
        loop {
            // what the host's logic sends this guest
            loop {
                match rx.try_recv() {
                    Ok(v) => {
                        if let Some(close) = self.out(ws, v) {
                            let _ = ws.close(Some(CloseFrame { code: CloseCode::from(close), reason: "".into() }));
                            let _ = ws.flush();
                            return;
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return,
                }
            }
            // the invite went (revoked, expired) without a word: done
            if !self.inner.state.lock().invites.iter().any(|i| i.key == self.key) {
                let _ = ws.send(Message::text(json!({"t": "ended", "reason": "expired"}).to_string()));
                let _ = ws.close(Some(CloseFrame { code: CloseCode::from(4004), reason: "".into() }));
                let _ = ws.flush();
                return;
            }
            match ws.read() {
                Ok(Message::Text(text)) => {
                    let now = Instant::now();
                    allowance = (allowance + now.duration_since(last).as_secs_f64() * PER_SECOND).min(BURST);
                    last = now;
                    if allowance < 1.0 {
                        let _ = ws.send(Message::text(json!({"t": "error", "code": "rate", "retryInMs": 1000}).to_string()));
                        continue;
                    }
                    allowance -= 1.0;
                    match serde_json::from_str::<Value>(text.as_str()) {
                        Ok(v) if v["t"].is_string() => {
                            if let Some(close) = self.inbound(ws, &v) {
                                let _ = ws.close(Some(CloseFrame { code: CloseCode::from(close), reason: "".into() }));
                                let _ = ws.flush();
                                return;
                            }
                        }
                        _ => {
                            if self.bad_message(ws) {
                                return;
                            }
                        }
                    }
                }
                Ok(Message::Binary(_)) => {
                    let _ = ws.close(Some(CloseFrame { code: CloseCode::from(4008), reason: "".into() }));
                    let _ = ws.flush();
                    return;
                }
                Ok(Message::Close(_)) => return,
                Ok(_) => {}
                Err(tungstenite::Error::Io(e))
                    if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {}
                Err(tungstenite::Error::Capacity(_)) => {
                    let _ = ws.send(Message::text(json!({"t": "error", "code": "too-big"}).to_string()));
                }
                Err(_) => return,
            }
        }
    }

    /// A bad message counted; whether the socket is closed for too many.
    fn bad_message<S: io::Read + io::Write>(&mut self, ws: &mut WebSocket<S>) -> bool {
        self.bad += 1;
        let _ = ws.send(Message::text(json!({"t": "error", "code": "bad-message"}).to_string()));
        if self.bad >= MOST_BAD {
            let _ = ws.close(Some(CloseFrame { code: CloseCode::from(4008), reason: "".into() }));
            let _ = ws.flush();
            return true;
        }
        false
    }

    fn send<S: io::Read + io::Write>(&self, ws: &mut WebSocket<S>, v: Value) {
        let _ = ws.send(Message::text(v.to_string()));
    }

    /// A message from the host's logic (§2.6's shape), as the page gets it (§3.1). A close code
    /// when the socket closes after it.
    fn out<S: io::Read + io::Write>(&self, ws: &mut WebSocket<S>, mut v: Value) -> Option<u16> {
        if let Some(o) = v.as_object_mut() {
            o.remove("gid");
        }
        let t = v["t"].as_str().unwrap_or("").to_string();
        match t.as_str() {
            "admit" => {
                v["t"] = json!("admitted");
                self.send(ws, v);
                None
            }
            "decline" => {
                self.send(ws, json!({"t": "declined"}));
                Some(4403)
            }
            "remove" => {
                self.send(ws, json!({"t": "removed"}));
                Some(4410)
            }
            "revoke" => {
                self.send(ws, json!({"t": "ended", "reason": "revoked"}));
                Some(4004)
            }
            "_replaced" => Some(4009),
            "answer" | "offer" | "candidate" | "restart" | "put-urls" | "probe" | "error" => {
                self.send(ws, v);
                None
            }
            _ => None,
        }
    }

    /// A message from the page (§3.2). A close code when the socket closes after it.
    fn inbound<S: io::Read + io::Write>(&mut self, ws: &mut WebSocket<S>, v: &Value) -> Option<u16> {
        let t = v["t"].as_str().unwrap_or("");
        let mut forward = v.clone();
        forward["gid"] = json!(self.gid);
        match t {
            "ping" => {
                self.send(ws, json!({"t": "pong"}));
                None
            }
            "knock" => {
                let now = Instant::now();
                self.knocks.retain(|k| now.duration_since(*k) < Duration::from_secs(60));
                if self.knocks.len() >= KNOCKS {
                    self.send(ws, json!({"t": "error", "code": "rate", "re": "knock", "retryInMs": 10_000}));
                    return None;
                }
                self.knocks.push(now);
                self.knock(ws, v)
            }
            "cancel" => {
                forward["t"] = json!("knock-cancel");
                signal::on_message(&self.inner, &self.key, &self.via, &forward);
                None
            }
            "leave" => {
                forward["t"] = json!("guest-gone");
                forward["reason"] = json!("left");
                signal::on_message(&self.inner, &self.key, &self.via, &forward);
                Some(1000)
            }
            "offer" | "answer" | "candidate" | "probe-result" => {
                let ours = self.ours();
                let admitted = ours.is_some_and(|(admitted, _)| admitted);
                let probing = t != "probe-result" && v["pc"] == "probe";
                if !(admitted || (ours.is_some() && (probing || t == "probe-result"))) {
                    self.send(ws, json!({"t": "error", "code": "not-admitted", "re": t}));
                    return None;
                }
                signal::on_message(&self.inner, &self.key, &self.via, &forward);
                None
            }
            _ => {
                if self.bad_message(ws) {
                    return Some(4008);
                }
                None
            }
        }
    }

    /// Whether this socket's guest is the invite's (admitted or not), and their token.
    fn ours(&self) -> Option<(bool, [u8; 16])> {
        let state = self.inner.state.lock();
        let g = state.invites.iter().find(|i| i.key == self.key)?.guest.as_ref()?;
        g.proto.as_ref().filter(|s| s.gid == self.gid).map(|_| (g.admitted, g.session))
    }

    fn knock<S: io::Read + io::Write>(&mut self, ws: &mut WebSocket<S>, v: &Value) -> Option<u16> {
        let token = v["token"].as_str().and_then(unb64::<16>);
        // one guest per link: someone else knocking or admitted keeps it, unless this page shows
        // their token (a reload of theirs)
        let (other, resume) = {
            let state = self.inner.state.lock();
            let inv = state.invites.iter().find(|i| i.key == self.key)?;
            if inv.locked_until.is_some_and(|t| t > Instant::now()) {
                drop(state);
                self.send(ws, json!({"t": "error", "code": "locked"}));
                return None;
            }
            match inv.guest.as_ref() {
                Some(g) if g.proto.as_ref().is_some_and(|s| s.gid != self.gid) && !g.declined => {
                    let theirs = token.is_some_and(|t| same(&t, &g.session));
                    (Some((theirs, g.proto.as_ref().map(|s| s.via.clone()))), theirs && g.admitted)
                }
                Some(g) => (None, token.is_some_and(|t| same(&t, &g.session)) && g.admitted),
                None => (None, false),
            }
        };
        match other {
            Some((false, _)) => {
                self.send(ws, json!({"t": "error", "code": "in-use"}));
                return None;
            }
            // the reload replaces the old page's socket
            Some((true, Some(old))) => old(json!({"t": "_replaced"})),
            _ => {}
        }
        let token = if resume { token.unwrap_or_else(secret) } else { secret() };
        let mut knock = json!({
            "t": "knock", "gid": self.gid, "name": v["name"], "at": signal::now_ms(), "country": null,
            "device": v["device"], "purpose": if v["purpose"] == "upload" { "upload" } else { "join" },
            "resume": resume, "pending": v["pending"], "precheck": v["precheck"],
        });
        if knock["pending"].to_string().len() > 4096 {
            knock["pending"] = json!([]);
        }
        signal::on_message(&self.inner, &self.key, &self.via, &knock);
        // the page keeps the token to come back with
        {
            let mut state = self.inner.state.lock();
            if let Some(g) = state.invites.iter_mut().find(|i| i.key == self.key).and_then(|i| i.guest.as_mut())
                && g.proto.as_ref().is_some_and(|s| s.gid == self.gid)
            {
                g.session = token;
            }
        }
        self.send(ws, json!({"t": "waiting", "token": b64(&token)}));
        None
    }
}

//! The Mac's outward socket to lightair.app for one invite (§2 of the guests protocol):
//! `wss://lightair.app/guests/v1/host/<H>`, `H` the hash of the link's secret (lightair.app never
//! learns the secret itself). Opened outward, so no port is forwarded; kept open with reconnects
//! (1, 2, 4 … 30 s, jittered). On open the object challenges and the Mac signs with its own key
//! (`hostkey`), registering the invite's settings the first time. Then the guest's messages come
//! here and go to the host's logic (`signal`), and the logic's go back the same way.

use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tungstenite::protocol::WebSocketConfig;
use tungstenite::{Message, WebSocket};

use crate::fetch::{self, Conn, Url};
use crate::signal::{self, Via};
use crate::{Inner, b64};

/// The most a host socket frame may be.
const MOST_FRAME: usize = 64 << 10;
/// How long the object has to send its challenge, and the Mac to answer.
const AUTH_WITHIN: Duration = Duration::from_secs(10);
/// A keep-alive this often.
const PING: Duration = Duration::from_secs(25);
const POLL: Duration = Duration::from_millis(40);
const LONGEST_WAIT: Duration = Duration::from_secs(30);

/// An invite's id at lightair.app: base64url of SHA-256 of the secret as it is in the link.
pub(crate) fn invite_id(token: &[u8; 24]) -> String {
    b64(ring::digest::digest(&ring::digest::SHA256, b64(token).as_bytes()).as_ref())
}

/// What signs the challenge: the protocol's prefix, the invite's id and the nonce.
fn challenge_text(h: &str, nonce: &str) -> String {
    format!("lightair-guests/1 host\n{h}\n{nonce}")
}

/// The Mac's hold on one invite's socket; dropping it closes the socket.
pub(crate) struct HostSocket {
    stop: Arc<AtomicBool>,
    pub out: Sender<Value>,
    pub online: Arc<AtomicBool>,
}

impl Drop for HostSocket {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl HostSocket {
    /// The way the host's logic reaches this invite's guest.
    pub fn via(&self) -> Via {
        let out = std::sync::Mutex::new(self.out.clone());
        Arc::new(move |v| {
            if let Ok(o) = out.lock() {
                let _ = o.send(v);
            }
        })
    }
}

/// Opens (and keeps open) the socket for `key`'s invite.
pub(crate) fn start(inner: &Arc<Inner>, base: &str, key: &str, token: [u8; 24]) -> HostSocket {
    let stop = Arc::new(AtomicBool::new(false));
    let online = Arc::new(AtomicBool::new(false));
    let (tx, rx) = std::sync::mpsc::channel::<Value>();
    let (weak, key, base) = (Arc::downgrade(inner), key.to_string(), base.trim_end_matches('/').to_string());
    let (s, o) = (stop.clone(), online.clone());
    let hold = HostSocket { stop, out: tx, online };
    let via = hold.via();
    let spawned = std::thread::Builder::new()
        .name("lightair-guests-host".into())
        .spawn(move || keep_open(weak, &base, &key, token, rx, via, s, o));
    if spawned.is_err() {
        tracing::warn!("guests: couldn't open the socket to lightair.app");
    }
    hold
}

/// How a session with the object ended.
enum Ended {
    /// Reconnect after a wait.
    Again,
    /// The invite was revoked (or is gone here): stop.
    Done,
}

#[allow(clippy::too_many_arguments)]
fn keep_open(
    inner: Weak<Inner>,
    base: &str,
    key: &str,
    token: [u8; 24],
    rx: Receiver<Value>,
    via: Via,
    stop: Arc<AtomicBool>,
    online: Arc<AtomicBool>,
) {
    let h = invite_id(&token);
    let mut wait = Duration::from_secs(1);
    while !stop.load(Ordering::Relaxed) {
        let started = Instant::now();
        let ended = match session(&inner, base, key, &h, &rx, &via, &stop, &online) {
            Ok(e) => e,
            Err(e) => {
                tracing::info!(%e, "guests: lightair.app's socket");
                Ended::Again
            }
        };
        if online.swap(false, Ordering::Relaxed)
            && let Some(i) = inner.upgrade()
        {
            i.sink.changed(key);
        }
        if matches!(ended, Ended::Done) {
            return;
        }
        // a session that lasted a while starts the waits over
        if started.elapsed() > Duration::from_secs(60) {
            wait = Duration::from_secs(1);
        }
        let jitter = Duration::from_millis(u64::from(crate::secret::<1>()[0]) * wait.as_millis() as u64 / 512);
        let until = Instant::now() + wait + jitter;
        while Instant::now() < until && !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(200));
        }
        wait = (wait * 2).min(LONGEST_WAIT);
    }
}

type Socket = WebSocket<Conn>;

fn read_json(ws: &mut Socket) -> Result<Option<Value>, String> {
    match ws.read() {
        Ok(Message::Text(t)) => serde_json::from_str::<Value>(t.as_str()).map(Some).map_err(|e| e.to_string()),
        Ok(Message::Close(c)) => Err(format!("closed {}", c.map_or(0, |c| u16::from(c.code)))),
        Ok(Message::Binary(_)) => Err("a binary frame".into()),
        Ok(_) => Ok(None),
        Err(tungstenite::Error::Io(e)) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
            Ok(None)
        }
        Err(e) => Err(e.to_string()),
    }
}

fn send(ws: &mut Socket, v: &Value) -> Result<(), String> {
    let text = v.to_string();
    if text.len() > MOST_FRAME {
        return Ok(());
    }
    ws.send(Message::text(text)).map_err(|e| e.to_string())
}

#[allow(clippy::too_many_arguments)]
fn session(
    inner: &Weak<Inner>,
    base: &str,
    key: &str,
    h: &str,
    rx: &Receiver<Value>,
    via: &Via,
    stop: &AtomicBool,
    online: &AtomicBool,
) -> Result<Ended, String> {
    let url = format!("{base}/guests/v1/host/{h}");
    let u = Url::parse(&url)?;
    let (conn, socket): (Conn, TcpStream) = fetch::connect(&u)?;
    let request = tungstenite::http::Request::builder()
        .uri(&url)
        .header("Host", u.authority())
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", tungstenite::handshake::client::generate_key())
        .header("User-Agent", "Lightair")
        .body(())
        .map_err(|e| e.to_string())?;
    let config = WebSocketConfig::default().max_message_size(Some(MOST_FRAME)).max_frame_size(Some(MOST_FRAME));
    let (mut ws, _) =
        tungstenite::client::client_with_config(request, conn, Some(config)).map_err(|e| e.to_string())?;
    socket.set_read_timeout(Some(POLL)).map_err(|e| e.to_string())?;
    // the challenge, signed with this Mac's key
    let deadline = Instant::now() + AUTH_WITHIN;
    let nonce = loop {
        if Instant::now() > deadline || stop.load(Ordering::Relaxed) {
            return Err("no challenge".into());
        }
        if let Some(v) = read_json(&mut ws)?
            && v["t"] == "challenge"
        {
            break v["nonce"].as_str().filter(|n| n.len() <= 64).ok_or("a bad challenge")?.to_string();
        }
    };
    let (auth, invite) = {
        let Some(i) = inner.upgrade() else { return Ok(Ended::Done) };
        let Some(invite) = i.invite_message(key) else { return Ok(Ended::Done) };
        let host_key = i.host_key()?;
        let sig = host_key.sign(challenge_text(h, &nonce).as_bytes())?;
        (json!({"t": "auth", "v": 1, "key": host_key.public(), "sig": sig, "invite": invite}), invite)
    };
    let _ = invite;
    send(&mut ws, &auth)?;
    let deadline = Instant::now() + AUTH_WITHIN;
    let ready = loop {
        if Instant::now() > deadline {
            return Err("no answer to the key".into());
        }
        if let Some(v) = read_json(&mut ws)? {
            match v["t"].as_str() {
                Some("ready") => break v,
                Some("error") => return Err(format!("refused: {}", v["code"].as_str().unwrap_or(""))),
                _ => {}
            }
        }
    };
    online.store(true, Ordering::Relaxed);
    {
        let Some(i) = inner.upgrade() else { return Ok(Ended::Done) };
        tracing::info!(registered = ready["registered"] == true, "guests: lightair.app has this invite");
        i.sink.changed(key);
        // a guest already waiting (or let in before the socket dropped)
        let g = &ready["guest"];
        if let Some(gid) = g["gid"].as_str() {
            let ours = {
                let state = i.state.lock();
                state.invites.iter().find(|x| x.key == key).and_then(|x| x.guest.as_ref()).is_some_and(|x| {
                    x.admitted && x.proto.as_ref().is_some_and(|s| s.gid == gid)
                })
            };
            if !ours {
                let knock = json!({"t": "knock", "gid": gid, "name": g["name"], "at": g["at"], "purpose": "join",
                                   "resume": false, "device": {}});
                signal::on_message(&i, key, via, &knock);
            }
        }
    }
    let mut pinged = Instant::now();
    let mut ping_id = 0u64;
    loop {
        if stop.load(Ordering::Relaxed) {
            let _ = ws.close(None);
            let _ = ws.flush();
            return Ok(Ended::Done);
        }
        loop {
            match rx.try_recv() {
                Ok(v) => {
                    let revoking = v["t"] == "revoke";
                    send(&mut ws, &v)?;
                    if revoking {
                        // until the object says it's done, a few seconds at most
                        let until = Instant::now() + Duration::from_secs(5);
                        while Instant::now() < until {
                            if read_json(&mut ws)?.is_some_and(|r| r["t"] == "revoked") {
                                break;
                            }
                        }
                        let _ = ws.close(None);
                        let _ = ws.flush();
                        if let Some(i) = inner.upgrade() {
                            i.revoke_done(h);
                        }
                        return Ok(Ended::Done);
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Ok(Ended::Done),
            }
        }
        if pinged.elapsed() >= PING {
            ping_id += 1;
            send(&mut ws, &json!({"t": "ping", "id": ping_id}))?;
            pinged = Instant::now();
        }
        let Some(v) = read_json(&mut ws)? else { continue };
        let Some(i) = inner.upgrade() else { return Ok(Ended::Done) };
        match v["t"].as_str() {
            Some("pong" | "ready" | "challenge") => {}
            Some("revoked") => {
                i.revoke_done(h);
                return Ok(Ended::Done);
            }
            Some(_) => signal::on_message(&i, key, via, &v),
            None => {}
        }
    }
}

/// Revokes invites whose revoke couldn't reach lightair.app before (kept on disk by id), one
/// socket each; what still fails is kept for next time.
pub(crate) fn revoke_pending(inner: &Arc<Inner>, base: &str) {
    let pending = inner.pending_revokes();
    if pending.is_empty() {
        return;
    }
    let (weak, base) = (Arc::downgrade(inner), base.trim_end_matches('/').to_string());
    let _ = std::thread::Builder::new().name("lightair-guests-revoke".into()).spawn(move || {
        for h in pending {
            let Some(i) = weak.upgrade() else { return };
            if let Err(e) = revoke_one(&i, &base, &h) {
                tracing::info!(%e, "guests: a revoke is kept for later");
            }
        }
    });
}

fn revoke_one(inner: &Arc<Inner>, base: &str, h: &str) -> Result<(), String> {
    let url = format!("{base}/guests/v1/host/{h}");
    let u = Url::parse(&url)?;
    let (conn, socket) = fetch::connect(&u)?;
    let request = tungstenite::http::Request::builder()
        .uri(&url)
        .header("Host", u.authority())
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", tungstenite::handshake::client::generate_key())
        .body(())
        .map_err(|e| e.to_string())?;
    let (mut ws, _) = tungstenite::client::client(request, conn).map_err(|e| e.to_string())?;
    socket.set_read_timeout(Some(POLL)).map_err(|e| e.to_string())?;
    let deadline = Instant::now() + AUTH_WITHIN;
    let mut step = 0;
    while Instant::now() < deadline {
        let Some(v) = read_json(&mut ws)? else { continue };
        match (step, v["t"].as_str()) {
            (0, Some("challenge")) => {
                let nonce = v["nonce"].as_str().unwrap_or("");
                let k = inner.host_key()?;
                send(&mut ws, &json!({"t": "auth", "v": 1, "key": k.public(), "sig": k.sign(challenge_text(h, nonce).as_bytes())?}))?;
                step = 1;
            }
            (1, Some("ready")) => {
                send(&mut ws, &json!({"t": "revoke"}))?;
                step = 2;
            }
            (_, Some("revoked")) | (1, Some("error")) => {
                // revoked, or the object has nothing for it any more
                inner.revoke_done(h);
                return Ok(());
            }
            _ => {}
        }
    }
    Err("no answer".into())
}

#[cfg(test)]
#[path = "tests/hostsock.rs"]
mod tests;

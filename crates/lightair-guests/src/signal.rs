//! The host's end of the guests protocol (docs: `guests-signalling-protocol.md`): what the Mac
//! does with a guest's knock, offer, candidates and data-channel messages, and what it sends
//! them. The same logic serves both ways in: lightair.app's Durable Object (`hostsock`, §2) and
//! the same-network server's guest socket (`server`, acting as the object itself, §3). Messages
//! in and out are §2.5 and §2.6's shapes, each carrying the guest connection's `gid`; whoever
//! carries them (`Via`) passes them on.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::peer::{self, Event};
use crate::{Inner, Preset, clean_name};

/// Where a guest connection's messages go (§2.6's shape; the carrier adapts them).
pub(crate) type Via = Arc<dyn Fn(Value) + Send + Sync>;

/// Offers one connection may make a minute (each restart is one).
const OFFERS_PER_MINUTE: usize = 10;
/// Candidates held for a description still being made, and taken per side per epoch.
const MOST_CANDIDATES: usize = 100;
/// How often the page's clock is asked for.
pub(crate) const CLOCK_EVERY: Duration = Duration::from_secs(10);

/// Milliseconds since the Unix epoch, on this computer's clock.
pub(crate) fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// Echo cancellation on the guest's side, synced both ways (§6.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Echo {
    pub on: bool,
    /// Who set it last.
    pub by: EchoBy,
    pub seq: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EchoBy {
    Preset,
    Guest,
    Host,
}

impl EchoBy {
    fn label(self) -> &'static str {
        match self {
            EchoBy::Preset => "preset",
            EchoBy::Guest => "guest",
            EchoBy::Host => "host",
        }
    }
}

impl Echo {
    pub(crate) fn from_preset(preset: Preset) -> Echo {
        Echo { on: preset.echo_cancellation(), by: EchoBy::Preset, seq: 0 }
    }

    fn to_json(self) -> Value {
        json!({"on": self.on, "by": self.by.label(), "seq": self.seq})
    }

    /// A change the page sent: applied if it wins (a higher counter; a tie goes to the host).
    pub(crate) fn merge(&mut self, v: &Value) -> bool {
        let (Some(on), Some(seq)) = (v["on"].as_bool(), v["seq"].as_u64()) else { return false };
        let by = match v["by"].as_str() {
            Some("guest") => EchoBy::Guest,
            Some("host") => EchoBy::Host,
            _ => EchoBy::Preset,
        };
        let wins = seq > self.seq || (seq == self.seq && by == EchoBy::Host && self.by != EchoBy::Host);
        if wins {
            *self = Echo { on, by, seq };
        }
        wins
    }
}

/// What the guest's page told about itself and reports as it goes.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PageReport {
    /// `{browser, os, mobile}` as the page said.
    pub browser: String,
    pub os: String,
    pub mobile: bool,
    /// The page's `caps` and `devices`, as sent (JSON).
    pub caps: Value,
    pub devices: Value,
    /// Their microphone and camera as the guest has them.
    pub mic: Option<bool>,
    pub camera: Option<bool>,
    /// The last `stats` (every 2 s), as sent: cpu, battery, net, what they send, too loud.
    pub cpu: Option<String>,
    pub battery: Option<(f32, bool)>,
    pub network: Option<String>,
    pub too_loud: bool,
    pub hidden: bool,
    /// What they send, as their browser measures it.
    pub send_kbps: Option<u32>,
    pub available_kbps: Option<u32>,
    pub limited_by: Option<String>,
    /// Their recording's state (`rec-state`) and the upload's (`upload`), as sent.
    pub recording: Value,
    pub upload: Value,
    /// The lobby test's result (§4.4): connected, the route, how long it took.
    pub probe: Option<(bool, Option<String>, u32)>,
    /// The knock's `country` (two letters, from their address at lightair.app's edge).
    pub country: Option<String>,
    /// When they asked to join (epoch ms).
    pub knocked_at: u64,
    /// They left the show but their page stays to send the rest of their recording.
    pub left_show: bool,
}

/// The protocol's side of a guest connection.
pub(crate) struct Session {
    pub gid: String,
    pub via: Via,
    /// The offer being answered (candidates for it wait), and the connection's offer count.
    pub epoch: u64,
    pub answering: bool,
    pub held: Vec<(u64, Value)>,
    pub candidates_in: usize,
    pub offers: Vec<Instant>,
    pub page: PageReport,
    /// The page's clock: its offset from this computer's (page − Mac, ms) and the round trip it
    /// was measured with (the smallest wins).
    pub clock: Option<(i64, u64)>,
    /// The last few times asked: (id, this computer's time).
    pub clock_asked: Vec<(u64, u64)>,
    /// The ICE servers this call uses (STUN, and the relay's logins made at Admit), and Hide my
    /// address.
    pub ice: Vec<peer::IceServer>,
    pub hide: bool,
    /// `purpose:"upload"` with the last admitted guest's token: a page returning to send the rest.
    pub upload_only: bool,
}

impl Session {
    pub fn new(gid: String, via: Via) -> Session {
        Session {
            gid,
            via,
            epoch: 0,
            answering: false,
            held: Vec::new(),
            candidates_in: 0,
            offers: Vec::new(),
            page: PageReport::default(),
            clock: None,
            clock_asked: Vec::new(),
            ice: Vec::new(),
            hide: false,
            upload_only: false,
        }
    }

    pub fn send(&self, mut v: Value) {
        v["gid"] = json!(self.gid);
        (self.via)(v);
    }
}

/// A string field, at most `n` bytes.
fn text(v: &Value, field: &str, n: usize) -> Option<String> {
    v.get(field)?.as_str().filter(|s| s.len() <= n).map(str::to_string)
}

/// A guest's message (§2.5) for `key`'s invite, from `via`.
pub(crate) fn on_message(inner: &Arc<Inner>, key: &str, via: &Via, msg: &Value) {
    let Some(t) = msg["t"].as_str() else { return };
    let Some(gid) = text(msg, "gid", 32) else { return };
    match t {
        "knock" => knock(inner, key, &gid, via, msg),
        "knock-cancel" | "guest-gone" => gone(inner, key, &gid, t == "guest-gone" && msg["reason"] == "left"),
        "offer" => offer(inner, key, &gid, msg),
        "candidate" => candidate(inner, key, &gid, msg),
        "probe-result" => {
            let mut state = inner.state.lock();
            if let Some(s) = session_mut(&mut state, key, &gid) {
                s.page.probe = Some((
                    msg["ok"].as_bool().unwrap_or(false),
                    text(msg, "route", 8),
                    msg["ms"].as_u64().unwrap_or(0).min(60_000) as u32,
                ));
                drop(state);
                inner.sink.changed(key);
            }
        }
        // the page answers only offers the Mac makes, and the Mac asks for restarts instead
        "answer" | "guest-open" | "error" => {
            if t == "error" {
                tracing::info!(code = msg["code"].as_str().unwrap_or(""), "guests: an error from signalling");
            }
        }
        _ => tracing::debug!(t, "guests: an unknown message"),
    }
}

pub(crate) fn session_mut<'a>(state: &'a mut crate::State, key: &str, gid: &str) -> Option<&'a mut Session> {
    state
        .invites
        .iter_mut()
        .find(|i| i.key == key)?
        .guest
        .as_mut()?
        .proto
        .as_mut()
        .filter(|s| s.gid == gid)
}

fn knock(inner: &Arc<Inner>, key: &str, gid: &str, via: &Via, msg: &Value) {
    let name = clean_name(msg["name"].as_str().unwrap_or(""));
    let name = if name.is_empty() { "Guest".to_string() } else { name };
    let mut page = PageReport {
        browser: clean_name(msg["device"]["browser"].as_str().unwrap_or("")),
        os: clean_name(msg["device"]["os"].as_str().unwrap_or("")),
        mobile: msg["device"]["mobile"].as_bool().unwrap_or(false),
        ..PageReport::default()
    };
    page.knocked_at = msg["at"].as_u64().unwrap_or_else(now_ms);
    page.country =
        text(msg, "country", 2).filter(|c| c.len() == 2 && c.chars().all(|ch| ch.is_ascii_uppercase()));
    let upload_only = msg["purpose"] == "upload" && msg["resume"] == true;
    let mut state = inner.state.lock();
    let Some(inv) = state.invites.iter_mut().find(|i| i.key == key) else { return };
    // a reload of the admitted guest's page (resume) keeps their admission
    let was_admitted = inv.guest.as_ref().is_some_and(|g| g.admitted) && msg["resume"] == true;
    let mut session = Session::new(gid.to_string(), via.clone());
    session.page = page;
    session.upload_only = upload_only;
    inv.guest = Some(crate::Guest {
        session: crate::secret(),
        proto: Some(session),
        name,
        admitted: false,
        declined: false,
        seen: Instant::now(),
        peer: None,
        ever_connected: false,
        offers: Vec::new(),
    });
    inv.left = false;
    drop(state);
    inner.sink.changed(key);
    if was_admitted || upload_only {
        // the same browser (its token): let back in without asking the host again
        admit(inner, key);
    }
}

/// The guest went (left, closed, cancelled, replaced).
fn gone(inner: &Arc<Inner>, key: &str, gid: &str, left: bool) {
    let mut state = inner.state.lock();
    let Some(inv) = state.invites.iter_mut().find(|i| i.key == key) else { return };
    if inv.guest.as_ref().and_then(|g| g.proto.as_ref()).is_some_and(|s| s.gid == gid) {
        let admitted = inv.guest.as_ref().is_some_and(|g| g.admitted);
        inv.guest = None;
        inv.left = left || admitted;
        drop(state);
        inner.sink.changed(key);
    }
}

/// The ICE servers a guest gets with Admit (and the probe): STUN, and the host's relay's
/// logins made for this call.
fn ice_for_guest(inner: &Inner) -> Vec<peer::IceServer> {
    let mut out: Vec<peer::IceServer> = inner.config.ice.iter().map(|u| peer::IceServer::stun(u)).collect();
    out.extend(inner.relay_logins());
    out.truncate(8);
    out
}

/// Lets `key`'s knocking guest in (§2.6 `admit`). With the host's relay, its logins for this
/// call are made first (on a thread of their own: an HTTPS request).
pub(crate) fn admit(inner: &Arc<Inner>, key: &str) {
    if inner.relay_configured() {
        let (weak, key) = (Arc::downgrade(inner), key.to_string());
        let _ = std::thread::Builder::new().name("lightair-guests-admit".into()).spawn(move || {
            if let Some(inner) = weak.upgrade() {
                let ice = ice_for_guest(&inner);
                admit_with(&inner, &key, ice);
            }
        });
        return;
    }
    admit_with(inner, key, ice_for_guest(inner));
}

fn admit_with(inner: &Arc<Inner>, key: &str, ice: Vec<peer::IceServer>) {
    let mut state = inner.state.lock();
    let Some(inv) = state.invites.iter_mut().find(|i| i.key == key) else { return };
    let preset = inv.settings.preset;
    // Hide my address only with a relay to go through
    let hide = inv.settings.hide_address && ice.iter().any(|s| s.username.is_some());
    let echo = inv.echo;
    let Some(g) = inv.guest.as_mut() else { return };
    g.admitted = true;
    g.declined = false;
    let Some(s) = g.proto.as_mut() else { return };
    s.ice = ice.clone();
    s.hide = hide;
    s.send(json!({
        "t": "admit",
        "ice": ice.iter().map(peer::IceServer::to_json).collect::<Vec<_>>(),
        "policy": if hide { "relay" } else { "all" },
        "preset": preset.label(),
        "returnVideo": inner.config.return_video,
        "echo": echo.to_json(),
    }));
}

/// Turns `key`'s knocking guest away (§2.6 `decline`).
pub(crate) fn decline(inner: &Arc<Inner>, key: &str) {
    let state = inner.state.lock();
    if let Some(s) = state.invites.iter().find(|i| i.key == key).and_then(|i| i.guest.as_ref()?.proto.as_ref()) {
        s.send(json!({"t": "decline"}));
    }
}

/// Sends `key`'s guest out of the call (§2.6 `remove`); the link stays valid.
pub(crate) fn remove(inner: &Arc<Inner>, key: &str) {
    let mut state = inner.state.lock();
    let Some(inv) = state.invites.iter_mut().find(|i| i.key == key) else { return };
    if let Some(s) = inv.guest.as_ref().and_then(|g| g.proto.as_ref()) {
        s.send(json!({"t": "remove"}));
    }
    inv.guest = None;
    inv.left = true;
}

fn offer(inner: &Arc<Inner>, key: &str, gid: &str, msg: &Value) {
    let pc: &'static str = if msg["pc"] == "probe" { "probe" } else { "call" };
    let (Some(epoch), Some(sdp)) = (msg["epoch"].as_u64(), text(msg, "sdp", 32 << 10)) else { return };
    if !sdp.starts_with("v=0\r\n") || sdp.contains('\0') || !matches!(msg["pc"].as_str(), None | Some("call" | "probe")) {
        return;
    }
    let now = Instant::now();
    let mut state = inner.state.lock();
    let server_port = state.server.as_ref().map_or(0, |s| s.port);
    let Some(inv) = state.invites.iter_mut().find(|i| i.key == key) else { return };
    let slot = inv.slot;
    let Some(g) = inv.guest.as_mut() else { return };
    let admitted = g.admitted;
    let renegotiate = g.peer.is_some() && pc == "call";
    let Some(s) = g.proto.as_mut().filter(|s| s.gid == gid) else { return };
    let (ice, hide) = (s.ice.clone(), s.hide);
    if (!admitted && pc == "call") || epoch <= s.epoch && pc == "call" {
        return;
    }
    s.offers.retain(|t| now.duration_since(*t) < Duration::from_secs(60));
    if s.offers.len() >= OFFERS_PER_MINUTE {
        s.send(json!({"t": "error", "code": "rate", "re": "offer"}));
        return;
    }
    s.offers.push(now);
    s.epoch = epoch;
    s.answering = true;
    s.candidates_in = 0;
    s.held.retain(|(e, _)| *e >= epoch);
    drop(state);
    let inner2 = inner.clone();
    let (key, gid) = (key.to_string(), gid.to_string());
    if renegotiate {
        // a new offer on the same connection: an ICE restart, or a track added
        inner.runtime().spawn(async move {
            let made = {
                let handle = {
                    let state = inner2.state.lock();
                    state.invites.iter().find(|i| i.key == key).and_then(|i| Some(i.guest.as_ref()?.peer.as_ref()?.clone_ref()))
                };
                match handle {
                    Some(h) => h.renegotiate(sdp).await,
                    None => Err("gone".into()),
                }
            };
            answered(&inner2, &key, &gid, epoch, pc, made.map(|a| (a, None)));
        });
        return;
    }
    let events = events_for(inner, &key, &gid, epoch);
    let weak = Arc::downgrade(inner);
    let k = key.clone();
    let ctx = peer::Context {
        key: key.clone(),
        sink: inner.sink.clone(),
        ice: if ice.is_empty() { inner.config.ice.iter().map(|u| peer::IceServer::stun(u)).collect() } else { ice },
        relay_only: hide,
        // the same-network guest's forwarded slot only on that path; else a random port
        udp_port: if server_port != 0 && inner.same_network(&key, &gid) { server_port + 1 + slot as u16 } else { 0 },
        changed: Arc::new(move || {
            if let Some(i) = weak.upgrade() {
                crate::server::mark_connected(&i, &k);
                i.sink.changed(&k);
            }
        }),
        router: inner.router(),
        log: inner.route_log_file(),
        events: Some(events),
        // the program as video when the page asked for it (its offer says)
        program: inner.config.return_video.then(|| inner.program.clone()),
    };
    inner.runtime().spawn(async move {
        let made = peer::answer(sdp, ctx).await;
        answered(&inner2, &key, &gid, epoch, pc, made.map(|(a, h)| (a, Some(h))));
    });
}

/// The answer to an offer is made: sent, the connection kept, the candidates that waited added.
fn answered(
    inner: &Arc<Inner>,
    key: &str,
    gid: &str,
    epoch: u64,
    pc: &str,
    made: Result<(String, Option<peer::Handle>), String>,
) {
    let mut state = inner.state.lock();
    let Some(g) = state.invites.iter_mut().find(|i| i.key == key).and_then(|i| i.guest.as_mut()) else { return };
    let Some(s) = g.proto.as_mut().filter(|s| s.gid == gid && s.epoch == epoch) else { return };
    s.answering = false;
    let (sdp, handle) = match made {
        Ok(m) => m,
        Err(e) => {
            tracing::info!(%e, "guests: a guest's offer couldn't be answered");
            s.send(json!({"t": "error", "code": "bad-message", "re": "offer"}));
            return;
        }
    };
    s.send(json!({"t": "answer", "pc": pc, "epoch": epoch, "sdp": sdp}));
    let held: Vec<Value> = s.held.iter().filter(|(e, _)| *e == epoch).map(|(_, c)| c.clone()).collect();
    s.held.retain(|(e, _)| *e != epoch);
    if pc == "call"
        && let Some(h) = handle
    {
        g.peer = Some(h);
    }
    let peer = g.peer.as_ref().map(peer::Handle::clone_ref);
    drop(state);
    inner.sink.changed(key);
    if let Some(p) = peer {
        inner.runtime().spawn(async move {
            for c in held {
                let _ = p.add_candidate(&c).await;
            }
        });
    }
}

fn candidate(inner: &Arc<Inner>, key: &str, gid: &str, msg: &Value) {
    let Some(epoch) = msg["epoch"].as_u64() else { return };
    let c = &msg["c"];
    if c.is_null() {
        return; // end of candidates: nothing to do
    }
    let ok = c["candidate"].as_str().is_some_and(|s| s.starts_with("candidate:") && s.len() <= 1024)
        && c.get("sdpMid").is_none_or(|m| m.is_null() || m.as_str().is_some_and(|m| m.len() <= 32))
        && c.get("sdpMLineIndex").is_none_or(|m| m.is_null() || m.as_u64().is_some_and(|i| i < 64));
    if !ok || msg["pc"].as_str().unwrap_or("call") != "call" {
        return;
    }
    let mut state = inner.state.lock();
    let Some(g) = state.invites.iter_mut().find(|i| i.key == key).and_then(|i| i.guest.as_mut()) else { return };
    let Some(s) = g.proto.as_mut().filter(|s| s.gid == gid) else { return };
    if epoch < s.epoch || s.candidates_in >= MOST_CANDIDATES {
        return;
    }
    s.candidates_in += 1;
    if s.answering || epoch > s.epoch || g.peer.is_none() {
        if s.held.len() < MOST_CANDIDATES {
            s.held.push((epoch, c.clone()));
        }
        return;
    }
    let Some(p) = g.peer.as_ref().map(peer::Handle::clone_ref) else { return };
    drop(state);
    let c = c.clone();
    inner.runtime().spawn(async move {
        if let Err(e) = p.add_candidate(&c).await {
            tracing::debug!(%e, "guests: a guest's candidate wasn't taken");
        }
    });
}

/// What a guest's connection tells: its candidates go out, its data channels' messages are
/// handled here.
fn events_for(inner: &Arc<Inner>, key: &str, gid: &str, epoch: u64) -> peer::Events {
    let weak = Arc::downgrade(inner);
    let (key, gid) = (key.to_string(), gid.to_string());
    Arc::new(move |event| {
        let Some(inner) = weak.upgrade() else { return };
        match event {
            Event::Candidate(c) => {
                let state = inner.state.lock();
                let s = state.invites.iter().find(|i| i.key == key).and_then(|i| i.guest.as_ref()?.proto.as_ref());
                if let Some(s) = s.filter(|s| s.gid == gid) {
                    // candidates belong to the connection's current offer
                    s.send(json!({"t": "candidate", "pc": "call", "epoch": s.epoch.max(epoch), "c": c}));
                }
            }
            Event::ControlOpen => crate::channel::opened(&inner, &key, &gid),
            Event::Control(v) => crate::channel::on_control(&inner, &key, &gid, &v),
            Event::Upload(bytes) => crate::upload::on_bytes(&inner, &key, &gid, &bytes),
        }
    })
}

/// Asks every connected guest's page for an ICE restart (this computer's network changed).
pub(crate) fn restart_all(inner: &Inner) {
    let state = inner.state.lock();
    for inv in &state.invites {
        if let Some(g) = &inv.guest
            && g.admitted
            && g.peer.is_some()
            && let Some(s) = &g.proto
        {
            s.send(json!({"t": "restart"}));
        }
    }
}

/// Lets go of every guest connection (the invite was revoked or Lightair quits): the carrier
/// says so to the page.
pub(crate) fn revoked(inner: &Inner, key: &str) {
    let state = inner.state.lock();
    if let Some(s) = state.invites.iter().find(|i| i.key == key).and_then(|i| i.guest.as_ref()?.proto.as_ref()) {
        s.send(json!({"t": "revoke"}));
    }
}

impl Inner {
    /// Whether the connection `gid` came through the same-network server (its forwarded slot).
    pub(crate) fn same_network(&self, key: &str, gid: &str) -> bool {
        self.local_gids.lock().iter().any(|(k, g)| k == key && g == gid)
    }
}

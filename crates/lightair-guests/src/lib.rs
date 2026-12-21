//! Remote guests: someone opens a link in a browser, with nothing to install and no account,
//! and their camera and microphone reach Lightair, with the show's sound sent back to them.
//!
//! - **The link.** Each guest has an invite: a link carrying a 192-bit secret from the system's
//!   random source, valid for [`LINK_LIFETIME`] unless revoked first. An unknown, expired or
//!   revoked link gets a bare 404 and nothing else (no page, no show name). Links are compared
//!   in constant time.
//! - **The server.** HTTPS only (a self-signed certificate: `tls`), on one TCP port, started
//!   with the first invite and stopped when the last is gone. It serves the joining page and its
//!   signalling: a WHIP-like exchange of one SDP offer and one answer (`server`).
//! - **The lobby.** A guest who joins waits until the host admits them ([`Guests::admit`]).
//!   Until then they get no picture, no sound and no WebRTC connection at all.
//! - **Media.** WebRTC (DTLS-SRTP, never unencrypted): their H.264 pictures and Opus sound in,
//!   the sound the host chooses for them (a mix-minus: the show without their own voice) out
//!   (`peer`). A small picture of the program goes back over HTTPS ([`Guests::set_picture`]).
//! - **Limits.** Request sizes, requests and joins per address and per link, links locked after
//!   repeated refusals, at most [`MOST_GUESTS`] guests, names cleaned before anyone sees them.
//!
//! What comes in goes to the app's [`Sink`], by the key the app gave the invite (a source's id).

mod http;
mod net;
mod netcheck;
mod netwatch;
mod opus;
mod peer;
mod portmap;
mod server;
mod stun;
mod tls;
mod vp8;

pub use netcheck::{Nat, NetworkCheck};
pub use portmap::{Protocol, Router};
pub use vp8::Picture;

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use parking_lot::Mutex;

/// The TCP port the guest server tries first; the WebRTC connections use the UDP ports after it
/// (one per guest), so a router forwards `DEFAULT_PORT` (TCP) and the next [`MOST_GUESTS`] (UDP).
pub const DEFAULT_PORT: u16 = 4470;
/// The most guests at once.
pub const MOST_GUESTS: usize = 8;
/// How long a link works unless it's revoked first.
pub const LINK_LIFETIME: Duration = Duration::from_secs(24 * 3600);
/// Public STUN servers, for a guest outside this network to find the way in.
pub const STUN: &[&str] = &["stun:stun.cloudflare.com:3478", "stun:stun.l.google.com:19302"];
/// The longest name a guest can give.
pub const NAME_CHARS: usize = 40;

/// The most a guest's camera sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Camera {
    P480,
    #[default]
    P720,
    P1080,
}

impl Camera {
    pub fn height(self) -> u32 {
        match self {
            Camera::P480 => 480,
            Camera::P720 => 720,
            Camera::P1080 => 1080,
        }
    }

    /// How the setting is stored ("480p", "720p", "1080p").
    pub fn label(self) -> &'static str {
        match self {
            Camera::P480 => "480p",
            Camera::P720 => "720p",
            Camera::P1080 => "1080p",
        }
    }

    pub fn from_label(s: &str) -> Camera {
        match s {
            "480p" => Camera::P480,
            "1080p" => Camera::P1080,
            _ => Camera::P720,
        }
    }

    /// The most the guest's browser sends, in kbit/s.
    fn kbps(self) -> u32 {
        match self {
            Camera::P480 => 1_000,
            Camera::P720 => 2_500,
            Camera::P1080 => 4_500,
        }
    }
}

/// How the guest's microphone is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Microphone {
    /// Cleaned up and kept steady for talking (the browser's echo cancelling, noise suppression
    /// and level).
    #[default]
    Voice,
    /// As it is, for singing or an instrument.
    Music,
}

impl Microphone {
    pub fn label(self) -> &'static str {
        match self {
            Microphone::Voice => "voice",
            Microphone::Music => "music",
        }
    }

    pub fn from_label(s: &str) -> Microphone {
        if s == "music" { Microphone::Music } else { Microphone::Voice }
    }
}

/// What the host sets for an invite.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct InviteSettings {
    /// The guest's name as the host knows them (the joining page suggests it).
    pub label: String,
    pub camera: Camera,
    pub microphone: Microphone,
}

/// Where a guest is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// The link hasn't been opened and joined yet.
    Waiting,
    /// In the lobby: joined, waiting for the host to admit them.
    Knocking,
    /// Admitted; their connection is coming up.
    Joining,
    /// Connected: picture and sound coming.
    Live,
    /// Their connection dropped; their page is trying again.
    Reconnecting,
    /// They left (the link still works: they can join again).
    Left,
    /// The link was revoked or expired.
    Ended,
}

/// The way a guest's call goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum Route {
    /// Not connected yet.
    #[default]
    Unknown,
    /// Within this network (the guest's address is a private one).
    Local,
    /// Straight between the guest and this computer over the internet.
    Direct,
    /// Over the internet, with the router's port opened for it (NAT-PMP or PCP).
    Router,
    /// Through a TURN relay.
    Relayed,
}

impl Route {
    pub(crate) fn from_u8(v: u8) -> Route {
        match v {
            1 => Route::Local,
            2 => Route::Direct,
            3 => Route::Router,
            4 => Route::Relayed,
            _ => Route::Unknown,
        }
    }

    /// The route in a word ("direct", "router", "relayed", "local").
    pub fn label(self) -> &'static str {
        match self {
            Route::Unknown => "unknown",
            Route::Local => "local",
            Route::Direct => "direct",
            Route::Router => "router",
            Route::Relayed => "relayed",
        }
    }
}

/// An invite's state, for the app to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub phase: Phase,
    /// The name the guest gave (cleaned), once they joined.
    pub name: Option<String>,
    /// The connection's round trip, once measured.
    pub rtt_ms: Option<u32>,
    /// The way the call goes, once connected.
    pub route: Route,
    /// How long the link still works.
    pub expires_in: Duration,
}

/// Where a guest's media goes, by the invite's key. Called on the server's threads: keep it
/// quick and never block.
pub trait Sink: Send + Sync + 'static {
    /// One picture: an H.264 access unit in Annex B (parameter sets before each keyframe, as
    /// browsers send them), its time on the 90 kHz clock.
    fn video(&self, key: &str, annex_b: &[u8], pts_90k: u64);
    /// One picture already decoded (a guest whose browser sends VP8), its time on the 90 kHz
    /// clock. Called on the decoder's own thread.
    fn picture(&self, _key: &str, _picture: &Picture, _pts_90k: u64) {}
    /// Sound, interleaved.
    fn audio(&self, key: &str, samples: &[f32], channels: u32, rate: u32);
    /// The invite's [`Status`] may have changed.
    fn changed(&self, key: &str);
    /// The host's [`NetworkCheck`] changed (checked again, or the network changed).
    fn network(&self) {}
}

/// The guest server's settings.
#[derive(Debug, Clone)]
pub struct Config {
    /// The TCP port (0: [`DEFAULT_PORT`]); any free one if it's taken.
    pub port: u16,
    /// Where the HTTPS certificate is kept (`None`: a new one each start).
    pub identity_dir: Option<PathBuf>,
    /// ICE servers (STUN) for both sides.
    pub ice: Vec<String>,
    pub most_guests: usize,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            port: DEFAULT_PORT,
            identity_dir: None,
            ice: STUN.iter().map(|s| s.to_string()).collect(),
            most_guests: MOST_GUESTS,
        }
    }
}

/// A random secret, as it goes in a link (base64url, unpadded).
pub(crate) fn secret<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    if getrandom::fill(&mut b).is_err() {
        // no random source: nothing must work rather than something guessable
        panic!("the system's random source failed");
    }
    b
}

pub(crate) fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

pub(crate) fn unb64<const N: usize>(text: &str) -> Option<[u8; N]> {
    let v = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(text).ok()?;
    v.try_into().ok()
}

/// Equal, in time that doesn't depend on where they differ.
pub(crate) fn same(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut d = 0u8;
    for (x, y) in a.iter().zip(b) {
        d |= x ^ y;
    }
    std::hint::black_box(d) == 0
}

/// A name a guest gave, made safe to show: no control or direction-changing characters, spaces
/// collapsed, at most [`NAME_CHARS`] characters.
pub fn clean_name(name: &str) -> String {
    let kept: String = name
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|c| !c.is_control() && !matches!(c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}'))
        .collect();
    kept.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(NAME_CHARS).collect()
}

/// A guest who joined through an invite.
pub(crate) struct Guest {
    pub session: [u8; 16],
    pub name: String,
    pub admitted: bool,
    pub declined: bool,
    /// When their page last asked (a page that stops asking has gone).
    pub seen: Instant,
    pub peer: Option<peer::Handle>,
    pub ever_connected: bool,
    pub offers: Vec<Instant>,
}

pub(crate) struct Invite {
    pub key: String,
    pub token: [u8; 24],
    pub settings: InviteSettings,
    pub expires: Instant,
    /// The UDP port slot (0-based) this guest's connection uses.
    pub slot: usize,
    pub guest: Option<Guest>,
    /// They left through the page's Leave.
    pub left: bool,
    /// Joins refused (someone else on the link, too many tries), and when it was locked.
    pub refused: u32,
    pub knocks: Vec<Instant>,
    pub locked_until: Option<Instant>,
}

impl Invite {
    fn status(&self, now: Instant) -> Status {
        let expires_in = self.expires.saturating_duration_since(now);
        let Some(g) = &self.guest else {
            let phase = if self.left { Phase::Left } else { Phase::Waiting };
            return Status { phase, name: None, rtt_ms: None, route: Route::Unknown, expires_in };
        };
        let (connected, ended, rtt, route) = match &g.peer {
            Some(p) => (
                p.state.connected.load(Ordering::Relaxed),
                p.state.ended.load(Ordering::Relaxed),
                p.state.rtt_us.load(Ordering::Relaxed),
                Route::from_u8(p.state.route.load(Ordering::Relaxed)),
            ),
            None => (false, false, 0, Route::Unknown),
        };
        let phase = if g.declined {
            Phase::Waiting
        } else if !g.admitted {
            Phase::Knocking
        } else if connected {
            Phase::Live
        } else if g.ever_connected || ended {
            Phase::Reconnecting
        } else {
            Phase::Joining
        };
        let rtt_ms = (connected && rtt > 0).then(|| rtt.div_ceil(1000));
        let route = if connected { route } else { Route::Unknown };
        Status { phase, name: Some(g.name.clone()), rtt_ms, route, expires_in }
    }
}

pub(crate) struct State {
    pub invites: Vec<Invite>,
    /// Keys whose link ended (revoked or expired), for their status.
    pub ended: HashSet<String>,
    pub server: Option<server::Running>,
    pub show: String,
    pub host: String,
}

pub(crate) struct Inner {
    pub config: Config,
    pub sink: Arc<dyn Sink>,
    pub state: Mutex<State>,
    pub limits: Mutex<server::Limits>,
    runtime: OnceLock<tokio::runtime::Runtime>,
    pub picture: Mutex<Option<Arc<Vec<u8>>>>,
    /// When a guest last asked for the program picture (ms on `epoch`).
    pub picture_wanted: AtomicU64,
    pub epoch: Instant,
    /// The host's network check, its watcher (started on first use) and whether a check runs.
    pub network: Mutex<NetworkCheck>,
    /// The ports open on the router for guests' connections.
    pub ports: Arc<portmap::Mapper>,
    network_watched: AtomicBool,
    network_stop: Arc<AtomicBool>,
}

impl Inner {
    pub fn runtime(&self) -> &tokio::runtime::Runtime {
        self.runtime.get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("lightair-guests")
                .enable_all()
                .build()
                .expect("the guests' runtime")
        })
    }

    pub fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    /// Checks the network again (on a thread of its own; a check already running is let be).
    pub fn check_network(self: &Arc<Self>) {
        {
            let mut n = self.network.lock();
            if n.checking {
                return;
            }
            n.checking = true;
        }
        self.sink.network();
        let weak = Arc::downgrade(self);
        let spawned = std::thread::Builder::new().name("lightair-guests-netcheck".into()).spawn(move || {
            let Some(inner) = weak.upgrade() else { return };
            let ice = inner.config.ice.clone();
            drop(inner);
            // the router first (its public address tells carrier-grade NAT apart), then STUN
            let router = portmap::probe();
            let mut found = netcheck::run(&ice, router.and_then(|r| r.external));
            found.router = router;
            let Some(inner) = weak.upgrade() else { return };
            tracing::info!(
                nat = ?found.nat,
                ipv6 = found.ipv6.is_some(),
                router = found.router.map(|r| r.protocol.label()),
                "guests: the network was checked"
            );
            *inner.network.lock() = found;
            inner.sink.network();
        });
        if spawned.is_err() {
            self.network.lock().checking = false;
        }
    }

    /// Starts watching the network (once): checked now and whenever it changes.
    pub fn watch_network(self: &Arc<Self>) {
        if self.network_watched.swap(true, Ordering::Relaxed) {
            return;
        }
        self.check_network();
        let weak = Arc::downgrade(self);
        netwatch::watch(self.network_stop.clone(), move |_here| {
            if let Some(inner) = weak.upgrade() {
                inner.network_changed();
            }
        });
    }

    /// The network changed: the router's ports closed (it may be another router) and the
    /// network checked again.
    fn network_changed(self: &Arc<Self>) {
        self.ports.close_all();
        self.check_network();
    }

    /// The router to open guests' ports on, if the last check found one that answers.
    pub fn router(&self) -> Option<(Arc<portmap::Mapper>, Router)> {
        let router = self.network.lock().router?;
        Some((self.ports.clone(), router))
    }

    /// Ends what's out of date: expired links, lobby guests whose page went away, connections
    /// that ended without their page trying again. Stops the server once no link is left.
    pub fn housekeep(&self) {
        let now = Instant::now();
        let mut changed = Vec::new();
        let mut state = self.state.lock();
        let mut ended = Vec::new();
        state.invites.retain_mut(|inv| {
            if inv.expires <= now {
                ended.push(inv.key.clone());
                return false;
            }
            if let Some(g) = &inv.guest {
                let quiet = now.duration_since(g.seen);
                let peer_ended = g.peer.as_ref().is_some_and(|p| p.state.ended.load(Ordering::Relaxed));
                let peer_up = g.peer.as_ref().is_some_and(|p| p.state.connected.load(Ordering::Relaxed));
                // a page that stopped asking (closed, offline) and isn't connected has gone
                if quiet > Duration::from_secs(20) && (!peer_up || peer_ended) {
                    inv.guest = None;
                    inv.left = true;
                    changed.push(inv.key.clone());
                }
            }
            true
        });
        for k in &ended {
            state.ended.insert(k.clone());
        }
        if state.invites.is_empty() && state.server.is_some() {
            state.server = None;
            self.ports.close_all();
            tracing::info!("guests: no links left, the guest server stopped");
        }
        drop(state);
        for k in ended.iter().chain(&changed) {
            self.sink.changed(k);
        }
    }
}

/// The guest server and its invites. Dropping it stops everything.
pub struct Guests {
    inner: Arc<Inner>,
}

impl Guests {
    pub fn new(config: Config, sink: Arc<dyn Sink>) -> Guests {
        Guests {
            inner: Arc::new(Inner {
                config,
                sink,
                state: Mutex::new(State {
                    invites: Vec::new(),
                    ended: HashSet::new(),
                    server: None,
                    show: String::new(),
                    host: String::new(),
                }),
                limits: Mutex::new(server::Limits::default()),
                runtime: OnceLock::new(),
                picture: Mutex::new(None),
                picture_wanted: AtomicU64::new(0),
                epoch: Instant::now(),
                network: Mutex::new(NetworkCheck::default()),
                ports: Arc::new(portmap::Mapper::default()),
                network_watched: AtomicBool::new(false),
                network_stop: Arc::new(AtomicBool::new(false)),
            }),
        }
    }

    /// The show's name and the host's, for the joining page.
    pub fn set_show(&self, show: &str, host: &str) {
        let mut s = self.inner.state.lock();
        s.show = clean_name(show);
        s.host = clean_name(host);
    }

    /// A new link for `key` (any link it had stops working), starting the server if it isn't
    /// running. Fails when the most guests are invited, or the server can't start.
    pub fn invite(&self, key: &str, settings: InviteSettings) -> Result<(), String> {
        let mut state = self.inner.state.lock();
        let had = state.invites.iter().position(|i| i.key == key);
        let slot = match had {
            Some(i) => state.invites[i].slot,
            None => {
                if state.invites.len() >= self.inner.config.most_guests {
                    return Err(format!("At most {} guests at once.", self.inner.config.most_guests));
                }
                (0..self.inner.config.most_guests).find(|s| !state.invites.iter().any(|i| i.slot == *s)).unwrap_or(0)
            }
        };
        // the network checked (and the router asked) before the guest comes
        self.inner.watch_network();
        if state.server.is_none() {
            let running =
                server::start(self.inner.clone()).map_err(|e| format!("The guest server didn't start: {e}"))?;
            state.server = Some(running);
        }
        let invite = Invite {
            key: key.to_string(),
            token: secret(),
            settings: InviteSettings { label: clean_name(&settings.label), ..settings },
            expires: Instant::now() + LINK_LIFETIME,
            slot,
            guest: None,
            left: false,
            refused: 0,
            knocks: Vec::new(),
            locked_until: None,
        };
        match had {
            Some(i) => state.invites[i] = invite,
            None => state.invites.push(invite),
        }
        state.ended.remove(key);
        drop(state);
        self.inner.sink.changed(key);
        Ok(())
    }

    /// Changes an invite's name and quality (the guest's page follows).
    pub fn update(&self, key: &str, settings: InviteSettings) {
        let mut state = self.inner.state.lock();
        if let Some(inv) = state.invites.iter_mut().find(|i| i.key == key) {
            inv.settings = InviteSettings { label: clean_name(&settings.label), ..settings };
        }
    }

    /// The keys that have a working link.
    pub fn keys(&self) -> Vec<String> {
        self.inner.state.lock().invites.iter().map(|i| i.key.clone()).collect()
    }

    /// Whether `key` has a working link.
    pub fn invited(&self, key: &str) -> bool {
        self.inner.state.lock().invites.iter().any(|i| i.key == key)
    }

    /// The link for `key`, with this computer's address on its network.
    pub fn link(&self, key: &str) -> Option<String> {
        let state = self.inner.state.lock();
        let port = state.server.as_ref()?.port;
        let inv = state.invites.iter().find(|i| i.key == key)?;
        Some(format!("https://{}:{port}/join/{}", host_address(), b64(&inv.token)))
    }

    /// The server's TCP port while it runs.
    pub fn port(&self) -> Option<u16> {
        self.inner.state.lock().server.as_ref().map(|s| s.port)
    }

    /// Stops `key`'s link: it gets a bare 404 from now on, and a guest on it is let go.
    pub fn revoke(&self, key: &str) {
        let mut state = self.inner.state.lock();
        let before = state.invites.len();
        state.invites.retain(|i| i.key != key);
        if state.invites.len() != before {
            state.ended.insert(key.to_string());
        }
        if state.invites.is_empty() {
            state.server = None;
            self.inner.ports.close_all();
        }
        drop(state);
        self.inner.sink.changed(key);
    }

    /// Forgets `key` altogether (its source was removed).
    pub fn forget(&self, key: &str) {
        self.revoke(key);
        self.inner.state.lock().ended.remove(key);
    }

    /// Lets the guest waiting in `key`'s lobby in.
    pub fn admit(&self, key: &str) {
        let mut state = self.inner.state.lock();
        if let Some(g) = state.invites.iter_mut().find(|i| i.key == key).and_then(|i| i.guest.as_mut()) {
            g.admitted = true;
            g.declined = false;
        }
        drop(state);
        self.inner.sink.changed(key);
    }

    /// Turns the guest in `key`'s lobby away (their page says so; the link still works).
    pub fn decline(&self, key: &str) {
        let mut state = self.inner.state.lock();
        if let Some(inv) = state.invites.iter_mut().find(|i| i.key == key)
            && let Some(g) = inv.guest.as_mut()
        {
            g.declined = true;
            g.admitted = false;
            g.peer = None;
        }
        drop(state);
        self.inner.sink.changed(key);
    }

    pub fn status(&self, key: &str) -> Option<Status> {
        let state = self.inner.state.lock();
        if let Some(inv) = state.invites.iter().find(|i| i.key == key) {
            return Some(inv.status(Instant::now()));
        }
        state.ended.contains(key).then_some(Status {
            phase: Phase::Ended,
            name: None,
            rtt_ms: None,
            route: Route::Unknown,
            expires_in: Duration::ZERO,
        })
    }

    /// Sound for `key`'s guest to hear: interleaved stereo at 48 kHz. Nothing reaches a guest who
    /// isn't admitted and connected.
    pub fn send_audio(&self, key: &str, samples: &[f32]) {
        let state = self.inner.state.lock();
        if let Some(p) = state
            .invites
            .iter()
            .find(|i| i.key == key)
            .and_then(|i| i.guest.as_ref())
            .filter(|g| g.admitted)
            .and_then(|g| g.peer.as_ref())
            .filter(|p| p.state.connected.load(Ordering::Relaxed))
        {
            p.send_audio(samples.to_vec());
        }
    }

    /// Keys of the guests admitted and connected now.
    pub fn live(&self) -> Vec<String> {
        let state = self.inner.state.lock();
        let now = Instant::now();
        state.invites.iter().filter(|i| i.status(now).phase == Phase::Live).map(|i| i.key.clone()).collect()
    }

    /// The program picture admitted guests see (a JPEG).
    pub fn set_picture(&self, jpeg: Vec<u8>) {
        *self.inner.picture.lock() = Some(Arc::new(jpeg));
    }

    /// Whether a guest asked for the program picture in the last few seconds.
    pub fn wants_picture(&self) -> bool {
        let at = self.inner.picture_wanted.load(Ordering::Relaxed);
        at != 0 && self.inner.now_ms().saturating_sub(at) < 3_000
    }

    /// The host's network check: whether guests reach this computer directly. The first call
    /// starts it (a few seconds; [`NetworkCheck::checking`] meanwhile) and a watch on the
    /// network, so it's checked again whenever the network changes; [`Sink::network`] says when
    /// it changed.
    pub fn network(&self) -> NetworkCheck {
        self.inner.watch_network();
        self.inner.network.lock().clone()
    }

    /// Checks the network again now (Settings' Check again).
    pub fn recheck_network(&self) {
        self.inner.watch_network();
        self.inner.check_network();
    }

    /// Ends what's out of date (expired links, guests gone); the server also does this itself
    /// a few times a second.
    pub fn housekeep(&self) {
        self.inner.housekeep();
    }
}

impl Drop for Guests {
    fn drop(&mut self) {
        self.inner.network_stop.store(true, Ordering::Relaxed);
        self.inner.ports.close_all();
        let mut state = self.inner.state.lock();
        state.invites.clear();
        state.server = None;
    }
}

/// This computer's address on its network (the one its traffic leaves from), for links.
pub fn host_address() -> IpAddr {
    IpAddr::V4(net::ipv4_address().unwrap_or(Ipv4Addr::LOCALHOST))
}

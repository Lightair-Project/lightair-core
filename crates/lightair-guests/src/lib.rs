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
//!   (`peer`). The program goes back as video in two versions, Normal and Small, each encoded
//!   once by the app for the guests who take it and handed over ([`Guests::send_program`]); each
//!   guest's connection sends one, the one their link carries (`program`).
//! - **Limits.** Request sizes, requests and joins per address and per link, links locked after
//!   repeated refusals, at most [`MOST_GUESTS`] guests, names cleaned before anyone sees them.
//!
//! What comes in goes to the app's [`Sink`], by the key the app gave the invite (a source's id).

mod channel;
mod fetch;
mod hostkey;
mod hostsock;
mod http;
mod net;
mod netcheck;
mod netwatch;
mod opus;
mod peer;
mod portmap;
mod program;
mod server;
mod signal;
mod sps;
mod storage;
mod stun;
mod sync;
mod tls;
mod turn;
mod upload;
mod vp8;
mod ws;

pub use netcheck::{Nat, NetworkCheck};
pub use portmap::{Protocol, Router};
pub use peer::{CallStats, IceServer};
pub use hostkey::set_secret_store;
pub use signal::{Echo, EchoBy, PageReport};
pub use storage::Storage;
pub use turn::Relay;
pub use upload::{UploadMode, UploadView};
pub use vp8::Picture;
pub use program::ReturnQuality;

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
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
/// A reusable link's "until revoked" (as an `Instant`, a long way off).
const NO_END: Duration = Duration::from_secs(400 * 24 * 3600);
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

/// The invite's preset: what the guest's page sends live and records (the guests protocol §5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Preset {
    #[default]
    Podcast,
    Interview,
    Music,
    Screen,
    Voice,
    Max,
}

impl Preset {
    pub const ALL: [Preset; 6] =
        [Preset::Podcast, Preset::Interview, Preset::Music, Preset::Screen, Preset::Voice, Preset::Max];

    /// How it's named in the protocol and stored ("podcast", "interview", …).
    pub fn label(self) -> &'static str {
        match self {
            Preset::Podcast => "podcast",
            Preset::Interview => "interview",
            Preset::Music => "music",
            Preset::Screen => "screen",
            Preset::Voice => "voice",
            Preset::Max => "max",
        }
    }

    pub fn from_label(s: &str) -> Preset {
        Preset::ALL.into_iter().find(|p| p.label() == s).unwrap_or_default()
    }

    /// Echo cancellation at the start: on, but for Music and Max quality.
    pub fn echo_cancellation(self) -> bool {
        !matches!(self, Preset::Music | Preset::Max)
    }
}

/// What the host sets for an invite.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct InviteSettings {
    /// The guest's name as the host knows them (the joining page suggests it).
    pub label: String,
    pub camera: Camera,
    pub microphone: Microphone,
    pub preset: Preset,
    /// Hide my address: the call only through the host's relay (when one is set).
    pub hide_address: bool,
    /// A reusable per-person link: valid until revoked, not for [`LINK_LIFETIME`].
    pub reusable: bool,
}

/// The host's remote controls for a guest (each `None` leaves that as it is).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Controls {
    pub mic: Option<bool>,
    pub camera: Option<bool>,
    /// The live call's picture height (240–2160), rate (5–60) and bitrate (100–20000 kbit/s);
    /// never the guest's own recording.
    pub height: Option<u32>,
    pub fps: Option<u32>,
    pub max_kbps: Option<u32>,
    /// A camera or microphone of theirs, by the id their page reported.
    pub camera_id: Option<String>,
    pub mic_id: Option<String>,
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
    /// Sound, interleaved, with the moment its first frame is to be played: the picture captured
    /// with it is handed over to be shown then too (the guest's sender reports put both on one
    /// clock, a small delay absorbs the picture coming later). `None`
    /// until the guest's clock is known: as soon as it can.
    fn audio_at(&self, key: &str, samples: &[f32], channels: u32, rate: u32, _at: Option<Instant>) {
        self.audio(key, samples, channels, rate);
    }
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
    /// lightair.app's signalling (`wss://lightair.app`, [`LIGHTAIR_APP`]): invites register there
    /// and links point there. `None`: this network's server only (links to this computer).
    pub signalling: Option<String>,
    /// The program goes back to guests as video ([`Guests::send_program`]): admitted pages ask
    /// for it. Off where the app can't encode it.
    pub return_video: bool,
}

/// lightair.app's signalling. Not deployed yet: nothing uses it unless the app sets it.
pub const LIGHTAIR_APP: &str = "wss://lightair.app";

impl Default for Config {
    fn default() -> Config {
        Config {
            port: DEFAULT_PORT,
            identity_dir: None,
            ice: STUN.iter().map(|s| s.to_string()).collect(),
            most_guests: MOST_GUESTS,
            signalling: None,
            return_video: true,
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

pub(crate) fn unb64_vec(text: &str) -> Option<Vec<u8>> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(text).ok()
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
    /// The guests protocol's side of the connection (`None`: the same-network page's old
    /// exchange).
    pub proto: Option<signal::Session>,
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
    /// Echo cancellation on the guest's side, synced with their page.
    pub echo: signal::Echo,
    pub upload_mode: UploadMode,
    /// Whether the host has the guest on air (the page says so).
    pub on_air: bool,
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
    /// The program's pictures (both versions) for every guest's connection.
    pub program: Arc<program::Program>,
    /// The host's network check, its watcher (started on first use) and whether a check runs.
    pub network: Mutex<NetworkCheck>,
    /// The ports open on the router for guests' connections.
    pub ports: Arc<portmap::Mapper>,
    /// Guests' recordings arriving, and the Mac's download shared between them.
    pub uploads: Mutex<upload::Uploads>,
    /// The host's storage for guests' recordings, if set.
    pub storage: Mutex<Option<storage::Storage>>,
    /// Guest connections that came through the same-network server's socket: (key, gid).
    pub local_gids: Mutex<Vec<(String, String)>>,
    /// lightair.app's address for signalling (`wss://lightair.app`), if invites go through it,
    /// and each invite's socket there.
    pub signalling: Mutex<Option<String>>,
    pub hosted: Mutex<std::collections::HashMap<String, hostsock::HostSocket>>,
    host_key: Mutex<Option<Arc<hostkey::HostKey>>>,
    pending: Mutex<Option<Vec<String>>>,
    /// The host's relay, if set.
    pub relay: Mutex<Option<Relay>>,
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

    /// The network changed: the router's ports closed (it may be another router), the network
    /// checked again and every connected guest's page asked for an ICE restart (new candidates
    /// from this computer's addresses now; the router's port opened again as it answers).
    fn network_changed(self: &Arc<Self>) {
        self.ports.close_all();
        self.check_network();
        signal::restart_all(self);
    }

    /// TURN logins for one call from the host's relay, if one is set (an HTTPS request: never
    /// on the app's thread). None if the relay didn't answer: the call goes direct.
    pub fn relay_logins(&self) -> Vec<peer::IceServer> {
        let Some(relay) = self.relay.lock().clone() else { return Vec::new() };
        match relay.logins() {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!(%e, "guests: the relay gave no login for this call");
                Vec::new()
            }
        }
    }

    /// Whether the host has a relay set.
    pub fn relay_configured(&self) -> bool {
        self.relay.lock().is_some()
    }

    /// The host's storage's origin (`https://host`), when guests' recordings go there: the page
    /// may connect to it.
    pub fn upload_origin(&self) -> Option<String> {
        self.storage.lock().as_ref().and_then(Storage::origin)
    }

    /// This Mac's key for lightair.app (made on first use).
    pub fn host_key(&self) -> Result<Arc<hostkey::HostKey>, String> {
        let mut k = self.host_key.lock();
        if let Some(k) = k.as_ref() {
            return Ok(k.clone());
        }
        let made = Arc::new(hostkey::HostKey::load_or_make(self.config.identity_dir.as_deref())?);
        *k = Some(made.clone());
        Ok(made)
    }

    /// The invite's settings as lightair.app keeps them (§2.3).
    pub fn invite_message(&self, key: &str) -> Option<serde_json::Value> {
        let state = self.state.lock();
        let inv = state.invites.iter().find(|i| i.key == key)?;
        let expires_at = (!inv.settings.reusable).then(|| {
            signal::now_ms() + inv.expires.saturating_duration_since(Instant::now()).as_millis() as u64
        });
        let stun: Vec<&String> = self.config.ice.iter().filter(|u| u.starts_with("stun:") && u.len() <= 200).take(4).collect();
        Some(serde_json::json!({
            "t": "invite", "show": state.show.chars().take(80).collect::<String>(), "host": state.host,
            "guest": inv.settings.label, "preset": inv.settings.preset.label(), "expiresAt": expires_at,
            "uploadOrigin": self.upload_origin(), "relay": self.relay_configured(), "stun": stun,
        }))
    }

    /// The local log of guests' calls and the routes they took (never sent).
    pub fn route_log_file(&self) -> Option<PathBuf> {
        self.config.identity_dir.as_ref().map(|d| d.join("guests-routes.jsonl"))
    }

    fn revokes_file(&self) -> Option<PathBuf> {
        self.config.identity_dir.as_ref().map(|d| d.join("guests-pending-revokes.json"))
    }

    /// Invites (by id at lightair.app) whose revoke hasn't reached it yet.
    pub fn pending_revokes(&self) -> Vec<String> {
        let mut p = self.pending.lock();
        if p.is_none() {
            let kept = self
                .revokes_file()
                .and_then(|f| std::fs::read(f).ok())
                .and_then(|b| serde_json::from_slice::<Vec<String>>(&b).ok())
                .unwrap_or_default();
            *p = Some(kept);
        }
        p.clone().unwrap_or_default()
    }

    fn keep_pending(&self, list: &[String]) {
        if let Some(f) = self.revokes_file() {
            let _ = std::fs::create_dir_all(f.parent().unwrap_or(std::path::Path::new(".")));
            let _ = std::fs::write(f, serde_json::to_vec(list).unwrap_or_default());
        }
    }

    /// An invite to revoke at lightair.app (kept until it's done).
    pub fn add_pending_revoke(&self, h: String) {
        let mut list = self.pending_revokes();
        if !list.contains(&h) {
            list.push(h);
        }
        self.keep_pending(&list);
        *self.pending.lock() = Some(list);
    }

    /// lightair.app revoked the invite `h`.
    pub fn revoke_done(&self, h: &str) {
        let mut list = self.pending_revokes();
        list.retain(|x| x != h);
        self.keep_pending(&list);
        *self.pending.lock() = Some(list);
    }

    /// The router to open guests' ports on, if the last check found one that answers.
    pub fn router(&self) -> Option<(Arc<portmap::Mapper>, Router)> {
        let router = self.network.lock().router?;
        Some((self.ports.clone(), router))
    }

    /// Ends what's out of date: expired links, lobby guests whose page went away, connections
    /// that ended without their page trying again. Stops the server once no link is left.
    pub fn housekeep(self: &Arc<Self>) {
        let now = Instant::now();
        let mut changed = Vec::new();
        let mut state = self.state.lock();
        let mut ended = Vec::new();
        state.invites.retain_mut(|inv| {
            if inv.expires <= now {
                ended.push(inv.key.clone());
                return false;
            }
            if let Some(g) = &inv.guest
                && g.proto.is_none()
            {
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
        channel::tick(self);
        upload::share(self);
        storage::fetch_round(self);
    }
}

/// The guest server and its invites. Dropping it stops everything.
pub struct Guests {
    inner: Arc<Inner>,
}

impl Guests {
    pub fn new(config: Config, sink: Arc<dyn Sink>) -> Guests {
        let signalling = config.signalling.clone();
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
                program: Arc::default(),
                network: Mutex::new(NetworkCheck::default()),
                ports: Arc::new(portmap::Mapper::default()),
                uploads: Mutex::new(upload::Uploads::default()),
                storage: Mutex::new(None),
                local_gids: Mutex::new(Vec::new()),
                signalling: Mutex::new(signalling),
                hosted: Mutex::new(std::collections::HashMap::new()),
                host_key: Mutex::new(None),
                pending: Mutex::new(None),
                relay: Mutex::new(None),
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
        self.invite_with(key, settings, secret())
    }

    /// `key`'s reusable per-person link again (the secret the app kept from [`Guests::secret`]),
    /// so the same person is the same source every episode.
    pub fn reinvite(&self, key: &str, settings: InviteSettings, secret: &str) -> Result<(), String> {
        let token = unb64::<24>(secret).ok_or("That isn't a link's secret.")?;
        self.invite_with(key, InviteSettings { reusable: true, ..settings }, token)
    }

    /// `key`'s link's secret (for the app to keep a reusable link with its source, in the
    /// Keychain).
    pub fn secret(&self, key: &str) -> Option<String> {
        self.inner.state.lock().invites.iter().find(|i| i.key == key).map(|i| b64(&i.token))
    }

    fn invite_with(&self, key: &str, settings: InviteSettings, token: [u8; 24]) -> Result<(), String> {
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
        let echo = signal::Echo::from_preset(settings.preset);
        let lifetime = if settings.reusable { NO_END } else { LINK_LIFETIME };
        let old_token = had.map(|i| state.invites[i].token).filter(|t| *t != token);
        let invite = Invite {
            key: key.to_string(),
            token,
            settings: InviteSettings { label: clean_name(&settings.label), ..settings },
            expires: Instant::now() + lifetime,
            slot,
            guest: None,
            left: false,
            refused: 0,
            knocks: Vec::new(),
            locked_until: None,
            echo,
            upload_mode: UploadMode::Auto,
            on_air: false,
        };
        match had {
            Some(i) => state.invites[i] = invite,
            None => state.invites.push(invite),
        }
        state.ended.remove(key);
        drop(state);
        // lightair.app: the old link revoked there, the new one registered and hosted
        if let Some(old) = old_token {
            self.retire_hosted(key, &old);
        }
        self.host(key, token);
        self.inner.sink.changed(key);
        Ok(())
    }

    /// Opens `key`'s socket at lightair.app (when signalling goes through it).
    fn host(&self, key: &str, token: [u8; 24]) {
        let Some(base) = self.inner.signalling.lock().clone() else { return };
        let socket = hostsock::start(&self.inner, &base, key, token);
        self.inner.hosted.lock().insert(key.to_string(), socket);
    }

    /// Closes `key`'s socket at lightair.app and revokes the invite `token` there (kept on disk
    /// until lightair.app has it, if it can't be reached now).
    fn retire_hosted(&self, key: &str, token: &[u8; 24]) {
        let had = self.inner.hosted.lock().remove(key);
        let Some(base) = self.inner.signalling.lock().clone() else { return };
        if had.is_some() || self.inner.pending_revokes().is_empty() {
            self.inner.add_pending_revoke(hostsock::invite_id(token));
        }
        hostsock::revoke_pending(&self.inner, &base);
    }

    /// Sends invites through lightair.app's signalling (`wss://lightair.app`, or a stand-in), or
    /// only this network's server (`None`). Invites made before keep their links; new ones
    /// register there. Revokes that couldn't reach it before are sent now.
    pub fn set_signalling(&self, base: Option<&str>) -> Result<(), String> {
        if let Some(b) = base {
            fetch::Url::parse(b)?;
        }
        *self.inner.signalling.lock() = base.map(str::to_string);
        if let Some(b) = base {
            hostsock::revoke_pending(&self.inner, b);
        } else {
            self.inner.hosted.lock().clear();
        }
        Ok(())
    }

    /// Whether `key`'s invite is connected to lightair.app now (`None`: it doesn't go through it).
    pub fn online(&self, key: &str) -> Option<bool> {
        self.inner.hosted.lock().get(key).map(|h| h.online.load(Ordering::Relaxed))
    }

    /// The host's relay (Cloudflare Realtime TURN), or none. Its token stays on this computer;
    /// each call gets temporary logins made from it.
    pub fn set_relay(&self, relay: Option<Relay>) {
        *self.inner.relay.lock() = relay;
        self.refresh_invites();
    }

    /// Makes one call's worth of TURN logins with the relay as set (the Test button). Blocks for
    /// an HTTPS request: call it off the app's thread.
    pub fn test_relay(&self) -> Result<usize, String> {
        let relay = self.inner.relay.lock().clone().ok_or("No relay is set.")?;
        relay.logins().map(|l| l.len())
    }

    /// The host's storage for guests' recordings (Cloudflare R2), or none (they come to this
    /// computer over the call). Its keys stay on this computer.
    pub fn set_storage(&self, storage: Option<Storage>) {
        *self.inner.storage.lock() = storage;
        self.refresh_invites();
    }

    /// Tells lightair.app every hosted invite's settings again (the relay or storage changed).
    fn refresh_invites(&self) {
        let keys: Vec<String> = self.inner.hosted.lock().keys().cloned().collect();
        for key in keys {
            if let Some(m) = self.inner.invite_message(&key)
                && let Some(h) = self.inner.hosted.lock().get(&key)
            {
                let _ = h.out.send(m);
            }
        }
    }

    /// Changes an invite's name and quality (the guest's page follows; lightair.app keeps the
    /// new settings).
    pub fn update(&self, key: &str, settings: InviteSettings) {
        let mut state = self.inner.state.lock();
        if let Some(inv) = state.invites.iter_mut().find(|i| i.key == key) {
            let preset_changed = inv.settings.preset != settings.preset;
            inv.settings = InviteSettings { label: clean_name(&settings.label), ..settings };
            let preset = inv.settings.preset;
            drop(state);
            if preset_changed {
                channel::send(&self.inner, key, &serde_json::json!({"t": "preset", "preset": preset.label()}));
            }
            if let Some(m) = self.inner.invite_message(key)
                && let Some(h) = self.inner.hosted.lock().get(key)
            {
                let _ = h.out.send(m);
            }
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

    /// The link for `key`: on lightair.app when signalling goes through it, else with this
    /// computer's address on its network.
    pub fn link(&self, key: &str) -> Option<String> {
        let base = self.inner.signalling.lock().clone();
        match base {
            Some(b) => {
                let state = self.inner.state.lock();
                let inv = state.invites.iter().find(|i| i.key == key)?;
                let origin = b.replacen("wss://", "https://", 1).replacen("ws://", "http://", 1);
                Some(format!("{}/join/{}", origin.trim_end_matches('/'), b64(&inv.token)))
            }
            None => self.same_network_link(key),
        }
    }

    /// The link to `key` on this computer's network (the fallback with no account).
    pub fn same_network_link(&self, key: &str) -> Option<String> {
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
        signal::revoked(&self.inner, key);
        let token = self.inner.state.lock().invites.iter().find(|i| i.key == key).map(|i| i.token);
        if let Some(t) = token {
            self.retire_hosted(key, &t);
        }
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
        if self.is_v2(key) {
            signal::admit(&self.inner, key);
            self.inner.sink.changed(key);
            return;
        }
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
        if self.is_v2(key) {
            signal::decline(&self.inner, key);
        }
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

    fn is_v2(&self, key: &str) -> bool {
        let state = self.inner.state.lock();
        state.invites.iter().find(|i| i.key == key).and_then(|i| i.guest.as_ref()).is_some_and(|g| g.proto.is_some())
    }

    /// Sends `key`'s guest out of the call (their page says so); the link stays valid, so they
    /// can come back through it.
    pub fn remove(&self, key: &str) {
        signal::remove(&self.inner, key);
        self.inner.sink.changed(key);
    }

    /// Echo cancellation on `key`'s guest's side, and who set it last.
    pub fn echo(&self, key: &str) -> Option<Echo> {
        self.inner.state.lock().invites.iter().find(|i| i.key == key).map(|i| i.echo)
    }

    /// The host turns echo cancellation on `key`'s guest's side on or off (synced to their page;
    /// it says "Turned on by the host").
    pub fn set_echo(&self, key: &str, on: bool) {
        {
            let mut state = self.inner.state.lock();
            let Some(inv) = state.invites.iter_mut().find(|i| i.key == key) else { return };
            inv.echo = Echo { on, by: EchoBy::Host, seq: inv.echo.seq + 1 };
        }
        channel::send_echo(&self.inner, key);
        self.inner.sink.changed(key);
    }

    /// The host's remote controls for `key`'s guest (§6.3 `set`): whatever is `Some` is applied
    /// on their page at once. Whether they're connected to take it.
    pub fn control(&self, key: &str, c: &Controls) -> bool {
        let mut m = serde_json::json!({"t": "set"});
        if let Some(v) = c.mic {
            m["mic"] = v.into();
        }
        if let Some(v) = c.camera {
            m["camera"] = v.into();
        }
        if let Some(v) = c.height {
            m["height"] = v.clamp(240, 2160).into();
        }
        if let Some(v) = c.fps {
            m["fps"] = v.clamp(5, 60).into();
        }
        if let Some(v) = c.max_kbps {
            m["maxKbps"] = v.clamp(100, 20_000).into();
        }
        if let Some(v) = &c.camera_id {
            m["cameraId"] = v.chars().take(256).collect::<String>().into();
        }
        if let Some(v) = &c.mic_id {
            m["micId"] = v.chars().take(256).collect::<String>().into();
        }
        channel::send(&self.inner, key, &m)
    }

    /// The host talks to `key`'s guest alone (their page says so; the app mixes the talk into
    /// their return).
    pub fn talkback(&self, key: &str, on: bool) -> bool {
        channel::send(&self.inner, key, &serde_json::json!({"t": "talkback", "on": on}))
    }

    /// Whether `key`'s guest is on air (their page says "You're on air").
    pub fn set_on_air(&self, key: &str, on: bool) {
        {
            let mut state = self.inner.state.lock();
            let Some(inv) = state.invites.iter_mut().find(|i| i.key == key) else { return };
            if inv.on_air == on {
                return;
            }
            inv.on_air = on;
        }
        channel::send(&self.inner, key, &serde_json::json!({"t": "program", "onAir": on}));
    }

    /// When `key`'s guest's recording uploads (Auto, during or after the call).
    pub fn set_upload_mode(&self, key: &str, mode: UploadMode) {
        {
            let mut state = self.inner.state.lock();
            let Some(inv) = state.invites.iter_mut().find(|i| i.key == key) else { return };
            inv.upload_mode = mode;
        }
        let dest = self.inner.upload_dest();
        channel::send(&self.inner, key, &serde_json::json!({"t": "upload-policy", "mode": mode.label(), "dest": dest}));
    }

    /// A recording starts: every connected guest's page records its own camera and microphone
    /// (and guests who join later start too). Their pieces are written under `folder` (the
    /// recording's own folder: `guests/<key>/`), never anywhere a page names. `rec` is its id
    /// (1–32 letters, digits, `-` or `_`); `raw` for a raw recording.
    pub fn start_recording(&self, rec: &str, raw: bool, folder: &std::path::Path) -> Result<(), String> {
        self.inner.recording(rec, if raw { "raw" } else { "recording" }, folder, true)
    }

    /// A recording guests recorded for earlier (Lightair restarted): its pieces still coming are
    /// taken into `folder` again.
    pub fn expect_recording(&self, rec: &str, raw: bool, folder: &std::path::Path) -> Result<(), String> {
        self.inner.recording(rec, if raw { "raw" } else { "recording" }, folder, false)
    }

    /// The recording stops on every guest's page (their last pieces follow).
    pub fn stop_recording(&self, rec: &str) {
        self.inner.stop_recording(rec);
    }

    /// The show is over: guests' calls stop, their connections stay for the uploads.
    pub fn show_ended(&self) {
        for key in self.inner.connected_keys() {
            channel::send(&self.inner, &key, &serde_json::json!({"t": "show-ended"}));
        }
    }

    /// `key`'s guest's upload, for the host's view (sending, paused, after the show, here).
    pub fn upload(&self, key: &str) -> Option<UploadView> {
        self.inner.upload_view(key)
    }

    /// This Mac's download as guests' uploads share it: what they send now and what they may
    /// use together (kbit/s; the calls come first, so this grows while every call is clean and
    /// halves when one struggles). `None` before any upload.
    pub fn upload_budget(&self) -> Option<(u32, u32)> {
        self.inner.upload_budget()
    }

    /// What `key`'s guest's page reports: their device, CPU and battery, what they send, too
    /// loud, their recording's state.
    pub fn report(&self, key: &str) -> Option<PageReport> {
        let state = self.inner.state.lock();
        Some(state.invites.iter().find(|i| i.key == key)?.guest.as_ref()?.proto.as_ref()?.page.clone())
    }

    /// `key`'s guest's call as this computer measures it: what comes in, loss, the picture's
    /// size and rate, the round trip and the route.
    pub fn stats(&self, key: &str) -> Option<CallStats> {
        let state = self.inner.state.lock();
        let p = state.invites.iter().find(|i| i.key == key)?.guest.as_ref()?.peer.as_ref()?;
        p.state.connected.load(Ordering::Relaxed).then(|| *p.state.stats.lock())
    }

    /// How long `key`'s guest's picture and sound are held so they play together (what the
    /// picture needs to catch up with the sound; the sound they hear back waits as long).
    pub fn playout_delay(&self, key: &str) -> Option<Duration> {
        let state = self.inner.state.lock();
        let p = state.invites.iter().find(|i| i.key == key)?.guest.as_ref()?.peer.as_ref()?;
        let ms = p.state.playout_ms.load(Ordering::Relaxed);
        (ms > 0).then(|| Duration::from_millis(ms as u64))
    }

    /// The last `most` calls from the local log of routes, newest last (each a JSON object: `at`,
    /// `ended`, `guest`, `outcome` connected or failed, `why`, `connectMs`, `route` local, direct,
    /// router or relayed, `routerPort`, `relayOnly`, `rttMs`, `codec`). Kept on this computer only,
    /// so a host sees their own success rate.
    pub fn route_log(&self, most: usize) -> Vec<serde_json::Value> {
        let Some(text) = self.inner.route_log_file().and_then(|f| std::fs::read_to_string(f).ok()) else {
            return Vec::new();
        };
        let lines: Vec<&str> = text.lines().collect();
        lines[lines.len().saturating_sub(most)..].iter().filter_map(|l| serde_json::from_str(l).ok()).collect()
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

    /// Whether any guest takes version `q` of the program as video now (admitted, connected,
    /// their page asked for it, on that version or moving to it): the app encodes each version only
    /// then. [`Sink::changed`] says when this may have changed.
    pub fn program_wanted(&self, q: ReturnQuality) -> bool {
        let state = self.inner.state.lock();
        state.invites.iter().any(|i| {
            i.guest.as_ref().filter(|g| g.admitted).and_then(|g| g.peer.as_ref()).is_some_and(|p| p.takes_video(q))
        })
    }

    /// One picture of version `q` of the program for every guest who takes it: H.264 in Annex B
    /// (constrained baseline or main, no B-frames, SPS and PPS before each keyframe, within
    /// [`ReturnQuality::size`]), shown at `pts_ns` on the clock both versions share. Cut into
    /// packets once; each guest's connection sends it paced, or drops it when their link can't
    /// carry it.
    pub fn send_program(&self, q: ReturnQuality, annex_b: &[u8], keyframe: bool, pts_ns: i64) {
        let peers: Vec<peer::PeerRef> = {
            let state = self.inner.state.lock();
            state
                .invites
                .iter()
                .filter_map(|i| i.guest.as_ref().filter(|g| g.admitted)?.peer.as_ref())
                .filter(|p| p.takes_video(q))
                .map(|p| p.clone_ref())
                .collect()
        };
        if peers.is_empty() {
            return;
        }
        let Some(frame) = self.inner.program.feed(q).frame(q, annex_b, keyframe, pts_ns) else { return };
        for p in &peers {
            p.send_video(&frame);
        }
    }

    /// Whether a guest needs a keyframe of version `q` (they joined, their picture broke, or
    /// they're moving to it) since the last call: that encoder makes its next picture one.
    pub fn program_keyframe(&self, q: ReturnQuality) -> bool {
        self.inner.program.feed(q).take_keyframe()
    }

    /// The version of the program `key`'s guest is sent (for their Inspector).
    pub fn return_quality(&self, key: &str) -> Option<ReturnQuality> {
        let state = self.inner.state.lock();
        state.invites.iter().find(|i| i.key == key)?.guest.as_ref()?.peer.as_ref()?.return_quality()
    }

    /// For checks: what `key`'s guest's link is taken to carry at most (kbit/s; `None`: what
    /// their reports say), as if their network were that slow.
    pub fn limit_return(&self, key: &str, kbps: Option<u32>) {
        let state = self.inner.state.lock();
        if let Some(p) = state.invites.iter().find(|i| i.key == key).and_then(|i| i.guest.as_ref()?.peer.as_ref()) {
            p.state.video_cap.store(kbps.unwrap_or(0), Ordering::Relaxed);
        }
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
        self.inner.hosted.lock().clear();
        let mut state = self.inner.state.lock();
        state.invites.clear();
        state.server = None;
    }
}

/// This computer's address on its network (the one its traffic leaves from), for links.
pub fn host_address() -> IpAddr {
    IpAddr::V4(net::ipv4_address().unwrap_or(Ipv4Addr::LOCALHOST))
}

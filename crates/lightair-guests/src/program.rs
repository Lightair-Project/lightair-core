//! The program sent back to guests as video, in two versions: Normal (within 960×540, about
//! 1.2 Mbit/s) and Small (within 480×270, about 350 kbit/s). The host's app encodes each once for
//! every guest who takes it (H.264, low latency: no B-frames, a keyframe when asked) and hands its
//! pictures over ([`crate::Guests::send_program`]); they're cut into RTP payloads here once, and
//! each admitted guest whose page asked for the picture (a `recvonly` video section in their
//! offer) gets one version on their own connection. Small is encoded only while a guest takes it,
//! and neither while nobody does.
//!
//! Each connection follows its own network: it paces what it sends (a keyframe spread over a few
//! frames rather than one burst ahead of the return sound), keeps an estimate of what the guest's
//! link carries from their receiver reports (loss) and the round trip (a queue building up), and
//! spends no more than that: a picture that doesn't fit is dropped and the guest picks up again at
//! the next keyframe. When the estimate stays under what Normal needs (with a margin) for two
//! seconds the guest moves to Small; when it stays well over it for ten they move back to Normal,
//! and if the link struggles again right after, back to Small with a longer wait before the next
//! try. A move is one continuous stream to the browser (the same SSRC, its own sequence numbers,
//! one timeline): it happens at a keyframe of the version moved to, asked of its encoder, and the
//! guest's picture carries on in the old version until then. A guest whose decoder lost the
//! picture (PLI or FIR) gets a keyframe asked for, at most a few times a second for everyone.
//!
//! The return sound never waits behind the picture: it goes out on its own task as soon as it's
//! encoded, and the picture's packets are paced, so at most a few of them are ever queued before
//! a sound packet on the way out.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use parking_lot::Mutex;
use rtc::rtp::codec::h264::H264Payloader;
use rtc::rtp::packetizer::Payloader;
use rtc::statistics::report::RTCStatsReportEntry;
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::media_stream::track_local::static_rtp::TrackLocalStaticRTP;
use webrtc::rtp_transceiver::RtpSender;

use crate::peer::State;

/// The program's version a guest gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum ReturnQuality {
    /// Within 960×540, about 1.2 Mbit/s.
    #[default]
    Normal,
    /// Within 480×270, about 350 kbit/s: for a link that can't carry Normal.
    Small,
}

impl ReturnQuality {
    pub const ALL: [ReturnQuality; 2] = [ReturnQuality::Normal, ReturnQuality::Small];

    pub fn index(self) -> usize {
        self as usize
    }

    pub(crate) fn from_index(i: u8) -> Option<ReturnQuality> {
        ReturnQuality::ALL.get(i as usize).copied()
    }

    /// "Normal" or "Small".
    pub fn label(self) -> &'static str {
        match self {
            ReturnQuality::Normal => "Normal",
            ReturnQuality::Small => "Small",
        }
    }

    /// Its encoder's rate (kbit/s).
    pub fn kbps(self) -> u32 {
        match self {
            ReturnQuality::Normal => 1200,
            ReturnQuality::Small => 350,
        }
    }

    /// The box its pictures fit in: the long side and the short side.
    pub fn size(self) -> (u32, u32) {
        match self {
            ReturnQuality::Normal => (960, 540),
            ReturnQuality::Small => (480, 270),
        }
    }
}

/// The most a guest's estimate goes up to (kbit/s).
const MOST_KBPS: f64 = 2500.0;
/// What a connection assumes its guest's link carries until their reports say otherwise: enough
/// for Normal.
const START_KBPS: u32 = 1500;
/// Normal is kept while the estimate is over its rate times this, and gone back to once it's over
/// its rate times [`UP_MARGIN`] for the wait.
const DOWN_MARGIN: f64 = 1.15;
const UP_MARGIN: f64 = 1.3;
/// How long the estimate stays low before moving to Small.
const DOWN_AFTER: Duration = Duration::from_secs(2);
/// How long it stays high before trying Normal again: at first, and at most after failed tries.
const UP_AFTER: Duration = Duration::from_secs(10);
const UP_AFTER_MOST: Duration = Duration::from_secs(160);
/// A move up that has to move back down within this was a failed try (the wait doubles); a try
/// that held this long resets the wait.
const TRY_FAILED_WITHIN: Duration = Duration::from_secs(10);
const TRY_HELD: Duration = Duration::from_secs(60);
/// The least a guest's estimate goes down to.
const FLOOR_KBPS: u32 = 100;
/// The RTP payloads' size (as the sound's packetizer uses).
const MTU: usize = 1200;
/// Pictures waiting for one connection at most (about 200 ms); more and it starts again from a
/// keyframe.
pub(crate) const QUEUED: usize = 6;
/// The least time between two keyframes asked for (by every guest together).
const KEYFRAME_EVERY: Duration = Duration::from_millis(500);
/// How often a connection looks at its guest's reports.
const LOOK_EVERY: Duration = Duration::from_millis(500);
/// Pictures go out at this many times the guest's estimate (a keyframe spread over a few frames,
/// not a burst a short buffer on the way would drop, the return sound with it).
const PACE: f64 = 1.5;
/// What resending lost pictures' packets may use of a guest's link, and the oldest packet resent:
/// past that the picture it belongs to is stale (the guest asks for a keyframe instead).
const RESEND_SHARE: f64 = 0.25;
const RESEND_OLDEST: Duration = Duration::from_millis(250);
/// The share of a look's pictures' packets asked for again over which the link is taken as too
/// slow for what's sent (and, twice running, Normal is left at once).
const RESENDS_TOO_MANY: f64 = 0.10;
const RESENDS_SEVERE: f64 = 0.30;
/// Before a guest on Small is moved back to Normal, the link is probed: copies of the pictures'
/// packets just sent (the browser drops what it already has) added on top, rising to what Normal
/// needs over [`PROBE_RAMP`] and held for [`PROBE_HOLD`]. The move happens only if they all
/// arrive and no queue builds up on the way ([`PROBE_QUEUE`] over the quickest the guest's
/// transport feedback has seen): the probe stops the moment either shows, long before a buffer
/// on the way fills, so a link that can't take Normal never loses the picture or the sound to it.
const PROBE_RAMP: Duration = Duration::from_secs(3);
const PROBE_HOLD: Duration = Duration::from_millis(1500);
const PROBE_QUEUE: Duration = Duration::from_millis(25);
const PROBE_EVERY: Duration = Duration::from_millis(5);
/// A queue this long on the way, on Normal, says the link is full.
const QUEUE_FULL: Duration = Duration::from_millis(80);
/// The packets kept for probing (the last few pictures').
const PROBE_KEEP: usize = 200;

/// The video section a guest's page offers for the program: a `recvonly` one that takes H.264
/// (the page asks for it when admitted with `returnVideo`). Without one, nothing is sent.
pub(crate) fn asked_for(offer: &str) -> bool {
    let mut video = false;
    let mut recvonly = false;
    let mut h264 = false;
    let mut found = false;
    for line in offer.lines().chain(std::iter::once("m=end")) {
        if line.starts_with("m=") {
            found |= video && recvonly && h264;
            video = line.starts_with("m=video");
            recvonly = false;
            h264 = false;
        } else if line == "a=recvonly" {
            recvonly = true;
        } else if line.starts_with("a=rtpmap:") && line.to_ascii_lowercase().contains(" h264/90000") {
            h264 = true;
        }
    }
    found
}

/// One picture of the program, cut into RTP payloads once for every guest.
pub(crate) struct Frame {
    pub quality: ReturnQuality,
    pub payloads: Vec<Bytes>,
    pub key: bool,
    /// Its time on the 90 kHz clock (wrapping).
    pub ts: u32,
    pub bytes: usize,
}

/// Both versions' feeds.
#[derive(Default)]
pub(crate) struct Program {
    feeds: [Feed; 2],
}

impl Program {
    pub fn feed(&self, q: ReturnQuality) -> &Feed {
        &self.feeds[q.index()]
    }
}

/// What every guest's connection shares, for one version: the payloader and the keyframes asked
/// for.
pub(crate) struct Feed {
    payloader: Mutex<H264Payloader>,
    keyframe: AtomicBool,
    /// When a keyframe was last asked for (ms on `epoch`; 0: never).
    asked_at: AtomicU64,
    epoch: Instant,
}

impl Default for Feed {
    fn default() -> Feed {
        Feed {
            payloader: Mutex::new(H264Payloader::default()),
            keyframe: AtomicBool::new(false),
            asked_at: AtomicU64::new(0),
            epoch: Instant::now(),
        }
    }
}

impl Feed {
    /// A picture as Annex B (parameter sets before each keyframe), shown at `pts_ns`.
    pub fn frame(&self, quality: ReturnQuality, annex_b: &[u8], key: bool, pts_ns: i64) -> Option<Arc<Frame>> {
        let payloads = self.payloader.lock().payload(MTU, &Bytes::copy_from_slice(annex_b)).ok()?;
        if payloads.is_empty() {
            return None;
        }
        let bytes = payloads.iter().map(|p| p.len() + 12).sum();
        let ts = (pts_ns.max(0) as i128 * 90_000 / 1_000_000_000) as u64 as u32;
        Some(Arc::new(Frame { quality, payloads, key, ts, bytes }))
    }

    /// A guest needs a keyframe (they joined, their decoder lost the picture, they were behind):
    /// asked of the encoder, at most every [`KEYFRAME_EVERY`] for everyone. Whether it was asked
    /// (or one is on its way).
    pub fn ask_keyframe(&self) -> bool {
        let now = self.epoch.elapsed().as_millis() as u64 + 1;
        let last = self.asked_at.load(Ordering::Relaxed);
        if last != 0 && now.saturating_sub(last) < KEYFRAME_EVERY.as_millis() as u64 {
            return self.keyframe.load(Ordering::Acquire);
        }
        if self.asked_at.compare_exchange(last, now, Ordering::AcqRel, Ordering::Relaxed).is_ok() {
            self.keyframe.store(true, Ordering::Release);
            return true;
        }
        false
    }

    /// Whether a keyframe was asked for since the last call.
    pub fn take_keyframe(&self) -> bool {
        self.keyframe.swap(false, Ordering::AcqRel)
    }
}

/// One guest's program track: what it sends on.
pub(crate) struct Out {
    pub track: Arc<TrackLocalStaticRTP>,
    pub sender: Arc<dyn RtpSender>,
    pub ssrc: u32,
}

/// What a connection knows of its guest's link, from their reports.
struct Link {
    kbps: f64,
    /// The counters at the last look.
    lost: i64,
    received: u64,
    plis: u32,
    /// No raising the estimate before this (after it was lowered).
    hold_until: Option<Instant>,
}

/// Which version a connection sends, and its moves between them.
struct Versions {
    on: ReturnQuality,
    /// A move asked for: it happens at that version's next keyframe.
    to: Option<ReturnQuality>,
    ask_to: bool,
    /// Since when the estimate has been under Normal's need, or over it with the margin.
    low_since: Option<Instant>,
    high_since: Option<Instant>,
    /// The wait before trying Normal again, and when the last move up was.
    up_after: Duration,
    upped_at: Option<Instant>,
}

impl Versions {
    /// The estimate looked at: whether a move is to be asked for.
    fn decide(&mut self, kbps: f64, now: Instant) -> Option<ReturnQuality> {
        let need = ReturnQuality::Normal.kbps() as f64;
        if self.to.is_some() {
            return None;
        }
        if self.on == ReturnQuality::Normal && self.upped_at.is_some_and(|t| now.duration_since(t) >= TRY_HELD) {
            self.up_after = UP_AFTER;
            self.upped_at = None;
        }
        match self.on {
            ReturnQuality::Normal if kbps < need * DOWN_MARGIN => {
                self.high_since = None;
                let since = *self.low_since.get_or_insert(now);
                if now.duration_since(since) >= DOWN_AFTER {
                    // a try that didn't hold: a longer wait before the next
                    if self.upped_at.is_some_and(|t| now.duration_since(t) < TRY_FAILED_WITHIN) {
                        self.up_after = (self.up_after * 2).min(UP_AFTER_MOST);
                    }
                    self.low_since = None;
                    return Some(ReturnQuality::Small);
                }
            }
            ReturnQuality::Small if kbps >= need * UP_MARGIN => {
                self.low_since = None;
                let since = *self.high_since.get_or_insert(now);
                if now.duration_since(since) >= self.up_after {
                    self.high_since = None;
                    self.upped_at = Some(now);
                    return Some(ReturnQuality::Normal);
                }
            }
            _ => {
                self.low_since = None;
                self.high_since = None;
            }
        }
        None
    }
}

/// One guest's program until their connection ends: pictures of the version they're on sent
/// paced, within what their link carries; moved between versions as their link says.
pub(crate) async fn send(
    out: Out,
    mut frames: tokio::sync::mpsc::Receiver<Arc<Frame>>,
    state: Arc<State>,
    program: Arc<Program>,
    changed: Arc<dyn Fn() + Send + Sync>,
) {
    let pt = payload_type(&out.sender).await;
    let mut seq: u16 = crate::peer::random_u32() as u16;
    let ts_base = crate::peer::random_u32();
    let mut link = Link { kbps: START_KBPS as f64, lost: 0, received: 0, plis: 0, hold_until: None };
    state.video_kbps.store(START_KBPS, Ordering::Relaxed);
    let mut v = Versions {
        on: ReturnQuality::Normal,
        to: None,
        ask_to: false,
        low_since: None,
        high_since: None,
        up_after: UP_AFTER,
        upped_at: None,
    };
    let show = |v: &Versions| {
        state.video_on.store(v.on.index() as u8, Ordering::Relaxed);
        state.video_to.store(v.to.map_or(u8::MAX, |q| q.index() as u8), Ordering::Relaxed);
    };
    show(&v);
    // pictures wait for a keyframe: at the start, after a gap, and after a picture too many for
    // the link (then without asking for one: the encoder's own comes soon enough)
    let mut waiting_key = true;
    let mut ask = true;
    // what may be sent now (bytes; a keyframe may run it below zero)
    let mut budget = 0.0f64;
    let mut filled = Instant::now();
    let mut resent_seen = 0u64;
    let mut severe = 0u32;
    state.resends.ssrc.store(out.ssrc, Ordering::Relaxed);
    let mut look = tokio::time::interval(LOOK_EVERY);
    look.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // the probe before a move up: the pictures' last packets, and what it has sent and found
    let mut recent: std::collections::VecDeque<rtc::rtp::Packet> = std::collections::VecDeque::new();
    let mut probe: Option<Probe> = None;
    let mut probe_tick = tokio::time::interval(PROBE_EVERY);
    probe_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            frame = frames.recv() => {
                let Some(frame) = frame else { break };
                if !state.connected.load(Ordering::Relaxed) {
                    (waiting_key, ask) = (true, true);
                    continue;
                }
                // behind (pictures were dropped on the way here): from the next keyframe
                if state.video_behind.swap(false, Ordering::AcqRel) {
                    (waiting_key, ask) = (true, true);
                }
                let now = Instant::now();
                // a little over the estimate, which the encoders run at or under: their own
                // swings around their rate aren't a reason to drop pictures
                let rate = link.kbps * 1.3 * 1000.0 / 8.0;
                budget = (budget + now.duration_since(filled).as_secs_f64() * rate).min(rate);
                filled = now;
                // what was resent meanwhile went over the same link
                let resent = state.resends.resent_bytes.load(Ordering::Relaxed);
                budget -= resent.saturating_sub(resent_seen) as f64;
                resent_seen = resent;
                if Some(frame.quality) == v.to {
                    if !frame.key {
                        if v.ask_to {
                            v.ask_to = !program.feed(frame.quality).ask_keyframe();
                        }
                        continue;
                    }
                    // the move: this keyframe starts the other version, on the same stream
                    tracing::info!(from = v.on.label(), to = frame.quality.label(), kbps = link.kbps as u32,
                        "guests: a guest's return picture moved");
                    v.on = frame.quality;
                    v.to = None;
                    show(&v);
                    changed();
                } else if frame.quality != v.on {
                    continue;
                } else if waiting_key && !frame.key {
                    if ask {
                        ask = !program.feed(v.on).ask_keyframe();
                    }
                    continue;
                } else if !frame.key && budget < 0.0 {
                    // more than the link carries: the guest picks up at the next keyframe
                    waiting_key = true;
                    continue;
                }
                (waiting_key, ask) = (false, false);
                budget -= frame.bytes as f64;
                let pace = (link.kbps.max(150.0) * 1000.0 / 8.0) * PACE;
                if send_frame(&out, &frame, pt, &mut seq, ts_base, pace, &mut recent).await.is_err() {
                    (waiting_key, ask) = (true, true);
                }
            }
            _ = probe_tick.tick(), if probe.is_some() => {
                let Some(p) = probe.as_mut() else { continue };
                let r = &state.resends;
                let queue = Duration::from_micros(r.queue_us.load(Ordering::Relaxed) as u64);
                // packets sent since it began, reported lost (two: one can be a report racing its packet)
                let lost = r.probe_lost.load(Ordering::Relaxed).saturating_sub(p.fb_lost);
                let took = p.started.elapsed();
                let failed = queue > PROBE_QUEUE || lost > 1 || v.on != ReturnQuality::Small || v.to.is_some();
                if failed || took >= PROBE_RAMP + PROBE_HOLD {
                    *r.probe_from.lock() = None;
                }
                if failed {
                    // the link can't take Normal (or something else moved): a longer wait
                    v.up_after = (v.up_after * 2).min(UP_AFTER_MOST);
                    tracing::info!(queue_ms = queue.as_millis() as u64, lost, after_ms = took.as_millis() as u64,
                        wait_s = v.up_after.as_secs(), "guests: a guest's link didn't take the probe for Normal");
                    probe = None;
                    continue;
                }
                if took >= PROBE_RAMP + PROBE_HOLD {
                    tracing::info!(queue_ms = queue.as_millis() as u64, "guests: a guest's link took the probe for Normal");
                    probe = None;
                    v.to = Some(ReturnQuality::Normal);
                    v.ask_to = !program.feed(ReturnQuality::Normal).ask_keyframe();
                    v.upped_at = Some(Instant::now());
                    show(&v);
                    changed();
                    continue;
                }
                // what's added on top of Small, rising to what Normal needs with its margin
                let extra = (ReturnQuality::Normal.kbps() as f64 * DOWN_MARGIN - ReturnQuality::Small.kbps() as f64)
                    * (took.as_secs_f64() / PROBE_RAMP.as_secs_f64()).min(1.0);
                let now = Instant::now();
                p.due += now.duration_since(p.last).as_secs_f64() * extra * 1000.0 / 8.0;
                p.last = now;
                while p.due > 0.0 && !p.copies.is_empty() {
                    let copy = p.copies[p.next % p.copies.len()].clone();
                    p.next += 1;
                    p.due -= (copy.payload.len() + 12) as f64;
                    if out.track.write_rtp(copy).await.is_err() {
                        break;
                    }
                }
            }
            _ = look.tick() => {
                if state.ended.load(Ordering::Relaxed) {
                    break;
                }
                let resends = look_at(&out, &state, program.feed(v.on), &mut link).await;
                state.video_kbps.store(link.kbps as u32, Ordering::Relaxed);
                // most of what goes out asked for again, twice running: Normal doesn't fit, now
                severe = if resends > RESENDS_SEVERE { severe + 1 } else { 0 };
                // right after a try of Normal, one look is enough: every moment over the link
                // costs the guest picture and sound
                let trying = v.upped_at.is_some_and(|t| t.elapsed() < Duration::from_secs(3));
                if severe >= if trying { 1 } else { 2 } && v.on == ReturnQuality::Normal && v.to.is_none() {
                    // a try of Normal that didn't hold: a longer wait before the next
                    if v.upped_at.is_some_and(|t| t.elapsed() < TRY_FAILED_WITHIN) {
                        v.up_after = (v.up_after * 2).min(UP_AFTER_MOST);
                    }
                    tracing::info!(resends = format!("{:.0} %", resends * 100.0), kbps = link.kbps as u32,
                        "guests: a guest's return picture is to move: their link can't take it");
                    v.to = Some(ReturnQuality::Small);
                    v.ask_to = !program.feed(ReturnQuality::Small).ask_keyframe();
                    v.low_since = None;
                    v.up_after = v.up_after.max(UP_AFTER * 2);
                    show(&v);
                    changed();
                }
                // a check's own limit on the link (Guests::limit_return)
                let cap = state.video_cap.load(Ordering::Relaxed);
                if cap > 0 {
                    link.kbps = link.kbps.min(cap as f64);
                }
                // on Small, nothing sent says the link carries more than Normal needs: the
                // estimate isn't let past that (a try of Normal then starts at Normal's pace)
                if v.on == ReturnQuality::Small {
                    link.kbps = link.kbps.min(ReturnQuality::Normal.kbps() as f64 * UP_MARGIN * 1.05);
                }
                let kbps = link.kbps;
                let decided = if probe.is_some() { None } else { v.decide(kbps, Instant::now()) };
                if decided == Some(ReturnQuality::Normal) && v.on == ReturnQuality::Small {
                    // not yet: the link is probed first
                    v.upped_at = None;
                    let queue = state.resends.queue_us.load(Ordering::Relaxed) as u64;
                    if queue > PROBE_QUEUE.as_micros() as u64 {
                        v.up_after = (v.up_after * 2).min(UP_AFTER_MOST);
                    } else {
                        tracing::info!("guests: a guest's link is probed for Normal");
                        let now = Instant::now();
                        probe = Some(Probe {
                            started: now,
                            last: now,
                            due: 0.0,
                            next: 0,
                            fb_lost: state.resends.probe_lost.load(Ordering::Relaxed),
                            // copies of what went before it only: anything newer is told apart
                            // by its sequence number as sent new
                            copies: recent.iter().cloned().collect(),
                        });
                        state.resends.probe_new_from.store(seq as u32, Ordering::Relaxed);
                        *state.resends.probe_from.lock() = Some(now);
                    }
                } else if let Some(to) = decided {
                    tracing::info!(from = v.on.label(), to = to.label(), kbps = kbps as u32,
                        "guests: a guest's return picture is to move");
                    v.to = Some(to);
                    v.ask_to = !program.feed(to).ask_keyframe();
                    show(&v);
                    // the app starts the other version's encoder if it isn't running
                    changed();
                } else if v.ask_to && let Some(to) = v.to {
                    v.ask_to = !program.feed(to).ask_keyframe();
                }
            }
        }
    }
    state.video.store(false, Ordering::Relaxed);
}

/// The payload type the guest's page took H.264 under (its constrained baseline with
/// packetization mode 1 first).
async fn payload_type(sender: &Arc<dyn RtpSender>) -> u8 {
    let Ok(p) = sender.get_parameters().await else { return 102 };
    let codecs = &p.rtp_parameters.codecs;
    let h264 = |c: &&rtc::rtp_transceiver::rtp_sender::RTCRtpCodecParameters| {
        c.rtp_codec.mime_type.eq_ignore_ascii_case("video/H264")
    };
    let line =
        |c: &&rtc::rtp_transceiver::rtp_sender::RTCRtpCodecParameters, s: &str| c.rtp_codec.sdp_fmtp_line.contains(s);
    codecs
        .iter()
        .filter(h264)
        .find(|c| line(c, "packetization-mode=1") && line(c, "42e01f"))
        .or_else(|| codecs.iter().filter(h264).find(|c| line(c, "packetization-mode=1")))
        .or_else(|| codecs.iter().find(h264))
        .map_or(102, |c| c.payload_type)
}

/// Sends one picture's packets, no faster than `pace` bytes a second.
/// A probe of the link for Normal, under way.
struct Probe {
    started: Instant,
    last: Instant,
    /// Bytes due to go now, and the next of the kept packets to copy.
    due: f64,
    next: usize,
    /// The probe's lost packets counted before it started.
    fb_lost: u64,
    /// The packets it sends copies of: the pictures' last, as they were when it began.
    copies: Vec<rtc::rtp::Packet>,
}

/// Sends one picture's packets, no faster than `pace` bytes a second; the last few kept in
/// `recent` for a probe.
async fn send_frame(
    out: &Out,
    frame: &Frame,
    pt: u8,
    seq: &mut u16,
    ts_base: u32,
    pace: f64,
    recent: &mut std::collections::VecDeque<rtc::rtp::Packet>,
) -> Result<(), ()> {
    let start = Instant::now();
    let mut sent = 0usize;
    let last = frame.payloads.len().saturating_sub(1);
    for (i, payload) in frame.payloads.iter().enumerate() {
        let packet = rtc::rtp::Packet {
            header: rtc::rtp::Header {
                version: 2,
                marker: i == last,
                payload_type: pt,
                sequence_number: *seq,
                timestamp: frame.ts.wrapping_add(ts_base),
                ssrc: out.ssrc,
                ..Default::default()
            },
            payload: payload.clone(),
        };
        *seq = seq.wrapping_add(1);
        if recent.len() >= PROBE_KEEP {
            recent.pop_front();
        }
        recent.push_back(packet.clone());
        out.track.write_rtp(packet).await.map_err(|_| ())?;
        sent += payload.len() + 12;
        let due = Duration::from_secs_f64(sent as f64 / pace);
        let took = start.elapsed();
        if due > took + Duration::from_millis(4) {
            tokio::time::sleep(due - took).await;
        }
    }
    Ok(())
}

/// Looks at the guest's reports: a keyframe asked for when their decoder lost the picture, the
/// estimate lowered when the pictures' packets keep being asked for again (what NACKs recover
/// doesn't show in the reports' loss), on loss or a growing round trip, and raised slowly while
/// it's clean. The share of this look's picture packets asked for again.
async fn look_at(out: &Out, state: &State, feed: &Feed, link: &mut Link) -> f64 {
    // packets asked for again since the last look, against the pictures' packets sent
    let asked = state.resends.asked.swap(0, Ordering::Relaxed);
    let sent = state.resends.originals.swap(0, Ordering::Relaxed).max(1);
    let resends = asked as f64 / sent as f64;
    let Ok(report) = out.sender.get_stats(Instant::now()).await else { return resends };
    let mut plis = 0u32;
    let mut lost = None;
    for entry in report.iter() {
        match entry {
            RTCStatsReportEntry::OutboundRtp(s) if s.sent_rtp_stream_stats.rtp_stream_stats.ssrc == out.ssrc => {
                plis = s.pli_count + s.fir_count;
            }
            RTCStatsReportEntry::RemoteInboundRtp(s)
                if s.received_rtp_stream_stats.rtp_stream_stats.ssrc == out.ssrc =>
            {
                lost = Some((s.received_rtp_stream_stats.packets_lost, s.received_rtp_stream_stats.packets_received));
            }
            _ => {}
        }
    }
    if plis > link.plis {
        feed.ask_keyframe();
    }
    link.plis = plis;
    let was = link.kbps;
    let now = Instant::now();
    // a new receiver report: the share lost since the last
    if let Some((l, r)) = lost
        && (l != link.lost || r != link.received)
    {
        let missed = (l - link.lost).max(0) as f64;
        let got = r.saturating_sub(link.received) as f64;
        let first = link.received == 0 && link.lost == 0;
        (link.lost, link.received) = (l, r);
        let loss = if first || got + missed == 0.0 { 0.0 } else { missed / (got + missed) };
        if loss > 0.08 {
            link.kbps *= 1.0 - 0.5 * loss.min(0.8);
            link.hold_until = Some(now + Duration::from_secs(3));
        } else if loss < 0.02 && link.hold_until.is_none_or(|t| now >= t) {
            link.kbps = link.kbps * 1.05 + 10.0;
        }
    }
    // a queue building on the way to them (their transport feedback): the link is full
    let queue = Duration::from_micros(state.resends.queue_us.load(Ordering::Relaxed) as u64);
    if queue > QUEUE_FULL && link.hold_until.is_none_or(|t| now >= t) {
        link.kbps *= 0.8;
        link.hold_until = Some(now + Duration::from_secs(2));
    }
    // the pictures' packets keep being asked for again: more is sent than the link carries
    if resends > RESENDS_TOO_MANY {
        link.kbps *= 1.0 - 0.5 * resends.min(0.8);
        link.hold_until = Some(now + Duration::from_secs(3));
    }
    // a queue building up on the way: the round trip well over the best seen
    let rtt = state.rtt_us.load(Ordering::Relaxed) / 1000;
    let best = state.best_rtt_ms.load(Ordering::Relaxed);
    if rtt > 0 && best > 0 && rtt > best + 150 && link.hold_until.is_none_or(|t| now >= t) {
        link.kbps *= 0.85;
        link.hold_until = Some(now + Duration::from_secs(2));
    }
    link.kbps = link.kbps.clamp(FLOOR_KBPS as f64, MOST_KBPS);
    let _ = was;
    resends
}

/// What a connection's resends did, for its estimate and its pictures' budget.
#[derive(Default)]
pub(crate) struct Resends {
    /// The picture's SSRC (0: none yet).
    pub ssrc: AtomicU32,
    /// Its packets sent the first time, and asked for again (resent or not), since the last look.
    pub originals: AtomicU64,
    pub asked: AtomicU64,
    /// Bytes resent, and packets not resent (too old, or over the budget), all along.
    pub resent_bytes: AtomicU64,
    pub refused: AtomicU64,
    /// From the guest's transport feedback ([`DelayWatch`]): the queue on the way now (µs over
    /// the quickest lately), and packets reported lost, all along.
    pub queue_us: AtomicU32,
    pub fb_lost: AtomicU64,
    /// While a probe runs: when it began, and packets sent since then reported lost.
    pub probe_from: parking_lot::Mutex<Option<Instant>>,
    pub probe_lost: AtomicU64,
    /// The picture's first sequence number sent new since the probe began: its copies are older
    /// (the browser reports nothing for a copy of what it has, so their loss says nothing).
    pub probe_new_from: AtomicU32,
}

/// Reads the guest's transport-wide feedback (when and whether each packet arrived): how long a
/// queue is building on the way to them, and what was lost, for the probe before a move to Normal
/// and the estimate. Driven by the congestion-control interceptor, which records what leaves and
/// matches the feedback to it; it sets no rate itself.
pub(crate) struct DelayWatch {
    state: Arc<State>,
    base: Instant,
    /// The quickest a packet has come (arrival minus departure, on the guest's clock minus ours),
    /// per span of a second, over the last ten.
    minima: std::collections::VecDeque<f64>,
    span: Option<(Instant, f64)>,
}

impl DelayWatch {
    pub fn new(state: Arc<State>) -> DelayWatch {
        DelayWatch { state, base: Instant::now(), minima: Default::default(), span: None }
    }
}

impl rtc::interceptor::BandwidthEstimator for DelayWatch {
    fn on_reports(&mut self, now: Instant, reports: &[rtc::interceptor::PacketReport]) {
        let mut newest: Option<f64> = None;
        let mut lost = 0u64;
        for r in reports {
            match r.arrival.filter(|_| r.arrived) {
                Some(at) => {
                    let d = at.as_secs_f64() - r.departure.saturating_duration_since(self.base).as_secs_f64();
                    match &mut self.span {
                        Some((start, least)) if now.duration_since(*start) < Duration::from_secs(1) => {
                            *least = least.min(d)
                        }
                        _ => {
                            if let Some((_, least)) = self.span.take() {
                                self.minima.push_back(least);
                                if self.minima.len() > 10 {
                                    self.minima.pop_front();
                                }
                            }
                            self.span = Some((now, d));
                        }
                    }
                    newest = Some(newest.map_or(d, |n: f64| n.max(d)));
                }
                None => {
                    lost += 1;
                    let res = &self.state.resends;
                    let copy = r.ssrc == res.ssrc.load(Ordering::Relaxed)
                        && r.rtp_sequence_number.wrapping_sub(res.probe_new_from.load(Ordering::Relaxed) as u16)
                            >= 0x8000;
                    if !copy && res.probe_from.lock().is_some_and(|t| r.departure >= t) {
                        res.probe_lost.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
        if lost > 0 {
            self.state.resends.fb_lost.fetch_add(lost, Ordering::Relaxed);
        }
        if let Some(d) = newest {
            let least = self.minima.iter().copied().chain(self.span.map(|s| s.1)).fold(f64::INFINITY, f64::min);
            let queue = ((d - least).max(0.0) * 1e6) as u32;
            self.state.resends.queue_us.store(queue, Ordering::Relaxed);
        }
    }

    fn target_bitrate(&self) -> f64 {
        // nothing paces by it: the connection sets its own rates
        ReturnQuality::Normal.kbps() as f64 * 1000.0
    }
}

/// Holds a connection's resends of lost picture packets to a share of its guest's link
/// ([`RESEND_SHARE`] of the estimate) and to packets still fresh ([`RESEND_OLDEST`]): on a slow
/// link with a short buffer, resending everything asked for buries the link (and the return
/// sound in it) under copies of stale pictures. Sits between the NACK responder and the wire.
pub(crate) struct ResendLimit {
    state: Arc<State>,
    /// When each of the picture's recent packets first went out, by sequence number.
    sent_at: Vec<(u16, Option<Instant>)>,
    tokens: f64,
    filled: Option<Instant>,
    read: std::collections::VecDeque<rtc::interceptor::TaggedPacket>,
    write: std::collections::VecDeque<rtc::interceptor::TaggedPacket>,
}

impl ResendLimit {
    pub fn new(state: Arc<State>) -> ResendLimit {
        ResendLimit {
            state,
            sent_at: vec![(0, None); 2048],
            tokens: 0.0,
            filled: None,
            read: Default::default(),
            write: Default::default(),
        }
    }

    /// Whether `packet`, a resend, goes out.
    fn allow(&mut self, seq: u16, bytes: usize, now: Instant) -> bool {
        let r = &self.state.resends;
        r.asked.fetch_add(1, Ordering::Relaxed);
        let rate = (self.state.video_kbps.load(Ordering::Relaxed).max(FLOOR_KBPS) as f64 * 1000.0 / 8.0) * RESEND_SHARE;
        let since = self.filled.map_or(0.0, |t| now.duration_since(t).as_secs_f64());
        self.tokens = (self.tokens + since * rate).min(rate * 0.2);
        self.filled = Some(now);
        let fresh = matches!(self.sent_at[seq as usize % self.sent_at.len()],
            (s, Some(t)) if s == seq && now.duration_since(t) <= RESEND_OLDEST);
        if fresh && self.tokens >= bytes as f64 {
            self.tokens -= bytes as f64;
            r.resent_bytes.fetch_add(bytes as u64, Ordering::Relaxed);
            true
        } else {
            r.refused.fetch_add(1, Ordering::Relaxed);
            false
        }
    }
}

impl rtc::sansio::Protocol<rtc::interceptor::TaggedPacket, rtc::interceptor::TaggedPacket, ()> for ResendLimit {
    type Rout = rtc::interceptor::TaggedPacket;
    type Wout = rtc::interceptor::TaggedPacket;
    type Eout = ();
    type Error = rtc::shared::error::Error;
    type Time = Instant;

    fn handle_read(&mut self, msg: rtc::interceptor::TaggedPacket) -> Result<(), Self::Error> {
        self.read.push_back(msg);
        Ok(())
    }

    fn poll_read(&mut self) -> Option<Self::Rout> {
        self.read.pop_front()
    }

    fn handle_write(&mut self, msg: rtc::interceptor::TaggedPacket) -> Result<(), Self::Error> {
        if let rtc::interceptor::Packet::Rtp(p) = &msg.message.packet
            && p.header.ssrc == self.state.resends.ssrc.load(Ordering::Relaxed)
        {
            let seq = p.header.sequence_number;
            if msg.message.has(&rtc::interceptor::Attribute::Retransmission) {
                let bytes = p.payload.len() + 12;
                if !self.allow(seq, bytes, msg.now) {
                    return Ok(());
                }
            } else {
                let n = self.sent_at.len();
                // a copy for a probe goes as it is (its first time stays the one that counts)
                if !matches!(self.sent_at[seq as usize % n], (s, Some(_)) if s == seq) {
                    self.sent_at[seq as usize % n] = (seq, Some(msg.now));
                    self.state.resends.originals.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        self.write.push_back(msg);
        Ok(())
    }

    fn poll_write(&mut self) -> Option<Self::Wout> {
        self.write.pop_front()
    }
}

impl rtc::interceptor::Interceptor for ResendLimit {
    fn bind_local_stream(&mut self, _info: &rtc::interceptor::StreamInfo) {}
    fn unbind_local_stream(&mut self, _info: &rtc::interceptor::StreamInfo) {}
    fn bind_remote_stream(&mut self, _info: &rtc::interceptor::StreamInfo) {}
    fn unbind_remote_stream(&mut self, _info: &rtc::interceptor::StreamInfo) {}
}

#[cfg(test)]
#[path = "tests/program.rs"]
mod tests;

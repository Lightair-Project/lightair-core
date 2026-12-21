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
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
/// Pictures go out at this many times the guest's estimate (so a keyframe takes a few frames).
const PACE: f64 = 3.0;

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
    let mut look = tokio::time::interval(LOOK_EVERY);
    look.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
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
                let pace = (link.kbps.max(400.0) * 1000.0 / 8.0) * PACE;
                if send_frame(&out, &frame, pt, &mut seq, ts_base, pace).await.is_err() {
                    (waiting_key, ask) = (true, true);
                }
            }
            _ = look.tick() => {
                if state.ended.load(Ordering::Relaxed) {
                    break;
                }
                if look_at(&out, &state, program.feed(v.on), &mut link).await {
                    state.video_kbps.store(link.kbps as u32, Ordering::Relaxed);
                }
                // a check's own limit on the link (Guests::limit_return)
                let cap = state.video_cap.load(Ordering::Relaxed);
                if cap > 0 {
                    link.kbps = link.kbps.min(cap as f64);
                }
                let kbps = link.kbps;
                if let Some(to) = v.decide(kbps, Instant::now()) {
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
async fn send_frame(out: &Out, frame: &Frame, pt: u8, seq: &mut u16, ts_base: u32, pace: f64) -> Result<(), ()> {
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
/// estimate lowered on loss or a growing round trip and raised slowly while it's clean. Whether
/// the estimate changed.
async fn look_at(out: &Out, state: &State, feed: &Feed, link: &mut Link) -> bool {
    let Ok(report) = out.sender.get_stats(Instant::now()).await else { return false };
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
    // a queue building up on the way: the round trip well over the best seen
    let rtt = state.rtt_us.load(Ordering::Relaxed) / 1000;
    let best = state.best_rtt_ms.load(Ordering::Relaxed);
    if rtt > 0 && best > 0 && rtt > best + 150 && link.hold_until.is_none_or(|t| now >= t) {
        link.kbps *= 0.85;
        link.hold_until = Some(now + Duration::from_secs(2));
    }
    link.kbps = link.kbps.clamp(FLOOR_KBPS as f64, MOST_KBPS);
    (link.kbps - was).abs() >= 1.0
}

#[cfg(test)]
#[path = "tests/program.rs"]
mod tests;

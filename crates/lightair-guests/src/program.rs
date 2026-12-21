//! The program sent back to guests as video. The host's app encodes the program once for every
//! guest (H.264, small and low latency: no B-frames, a keyframe when asked) and hands each picture
//! over ([`crate::Guests::send_program`]); it's cut into RTP payloads here once, and each admitted
//! guest whose page asked for it (a `recvonly` video section in their offer) gets it on their own
//! connection.
//!
//! Each connection follows its own network without encoding again: it paces what it sends (a
//! keyframe spread over a few frames rather than one burst ahead of the return sound), keeps an
//! estimate of what the guest's link carries from their receiver reports (loss) and the round trip
//! (a queue building up), and spends no more than that: a picture that doesn't fit is dropped and
//! the guest picks up again at the next keyframe. The one encoder runs at the lowest estimate of
//! the guests it serves, never under [`LEAST_KBPS`]. A guest whose decoder lost the picture (PLI
//! or FIR) gets a keyframe asked for, at most a few times a second for everyone together.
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

/// The most the return picture is sent at, kbit/s (the encoder's starting rate too).
pub const MOST_KBPS: u32 = 1200;
/// The least the encoder runs at, kbit/s: a guest whose link carries less gets fewer pictures.
pub const LEAST_KBPS: u32 = 300;
/// What a connection assumes its guest's link carries until their reports say otherwise.
const START_KBPS: u32 = 1000;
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
    pub payloads: Vec<Bytes>,
    pub key: bool,
    /// Its time on the 90 kHz clock (wrapping).
    pub ts: u32,
    pub bytes: usize,
}

/// What every guest's connection shares: the payloader and the keyframes asked for.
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
    pub fn frame(&self, annex_b: &[u8], key: bool, pts_ns: i64) -> Option<Arc<Frame>> {
        let payloads = self.payloader.lock().payload(MTU, &Bytes::copy_from_slice(annex_b)).ok()?;
        if payloads.is_empty() {
            return None;
        }
        let bytes = payloads.iter().map(|p| p.len() + 12).sum();
        let ts = (pts_ns.max(0) as i128 * 90_000 / 1_000_000_000) as u64 as u32;
        Some(Arc::new(Frame { payloads, key, ts, bytes }))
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

/// One guest's program until their connection ends: pictures from `frames` sent paced, within
/// what their link carries.
pub(crate) async fn send(
    out: Out,
    mut frames: tokio::sync::mpsc::Receiver<Arc<Frame>>,
    state: Arc<State>,
    feed: Arc<Feed>,
) {
    let pt = payload_type(&out.sender).await;
    let mut seq: u16 = crate::peer::random_u32() as u16;
    let ts_base = crate::peer::random_u32();
    let mut link = Link { kbps: START_KBPS as f64, lost: 0, received: 0, plis: 0, hold_until: None };
    state.video_kbps.store(START_KBPS, Ordering::Relaxed);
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
                // a little over the estimate, which the encoder runs at or under: its own swings
                // around its rate aren't a reason to drop pictures
                let rate = link.kbps * 1.3 * 1000.0 / 8.0;
                budget = (budget + now.duration_since(filled).as_secs_f64() * rate).min(rate);
                filled = now;
                if waiting_key && !frame.key {
                    if ask {
                        ask = !feed.ask_keyframe();
                    }
                    continue;
                }
                if !frame.key && budget < 0.0 {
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
                if look_at(&out, &state, &feed, &mut link).await {
                    state.video_kbps.store(link.kbps as u32, Ordering::Relaxed);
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
    link.kbps = link.kbps.clamp(FLOOR_KBPS as f64, MOST_KBPS as f64);
    (link.kbps - was).abs() >= 1.0
}

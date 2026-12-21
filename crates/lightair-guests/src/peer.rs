//! One guest's WebRTC connection: their camera (H.264, or VP8 from a browser without H.264) and
//! microphone (Opus) in, the sound sent back to them (Opus) out. Media is always DTLS-SRTP
//! (WebRTC has no other way); ICE finds the way with this computer's addresses, IPv4 and IPv6
//! (`net`), public STUN servers' answers and the router's opened port (`portmap`). The answer is
//! made once every candidate is gathered, so signalling is one offer and one answer.
//!
//! Pictures are put together from RTP here (out-of-order packets reordered, lost ones asked for
//! again by NACK, a new keyframe asked for when a picture can't be finished) and handed on as
//! H.264 access units in Annex B, or VP8 frames decoded here (`vp8`); the sound is decoded to
//! 48 kHz stereo, a lost packet concealed.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::net::{IpAddr, SocketAddrV4};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use rtc::interceptor::Registry;
use rtc::media::Sample;
use rtc::media_stream::MediaStreamTrack;
use rtc::peer_connection::configuration::RTCConfigurationBuilder;
use rtc::peer_connection::configuration::interceptor_registry::register_default_interceptors;
use rtc::peer_connection::configuration::media_engine::{MIME_TYPE_H264, MIME_TYPE_OPUS, MIME_TYPE_VP8, MediaEngine};
use rtc::peer_connection::sdp::RTCSessionDescription;
use rtc::peer_connection::transport::RTCIceServer;
use rtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use rtc::rtp::packetizer::Depacketizer;
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind,
};
use rtc::statistics::StatsSelector;
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::media_stream::track_local::static_sample::TrackLocalStaticSample;
use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};
use webrtc::peer_connection::{
    PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCIceGatheringState, RTCPeerConnectionState,
};
use webrtc::rtp_transceiver::RtpSender;
use webrtc::runtime::default_runtime;

use crate::portmap::{Mapper, Router};
use crate::{Route, Sink};
use crate::opus;

/// What the server knows of a connection, updated as it goes.
#[derive(Default)]
pub(crate) struct State {
    pub connected: AtomicBool,
    /// Failed or closed: the guest has to offer again.
    pub ended: AtomicBool,
    /// The round trip, in microseconds (0: not measured yet).
    pub rtt_us: AtomicU32,
    /// The way the call goes ([`Route`] as a number), once connected.
    pub route: AtomicU8,
    /// The public address the router opened for this connection (NAT-PMP or PCP), if it did.
    pub mapped: parking_lot::Mutex<Option<SocketAddrV4>>,
}

/// The server's hold on a connection: the sound for the guest goes in here; dropping it hangs up.
pub(crate) struct Handle {
    pub state: Arc<State>,
    audio: tokio::sync::mpsc::Sender<Vec<f32>>,
    _stop: tokio::sync::oneshot::Sender<()>,
}

impl Handle {
    /// Interleaved stereo at 48 kHz for the guest to hear (dropped if the connection is behind).
    pub fn send_audio(&self, samples: Vec<f32>) {
        let _ = self.audio.try_send(samples);
    }
}

pub(crate) struct Context {
    pub key: String,
    pub sink: Arc<dyn Sink>,
    pub ice: Vec<String>,
    /// The UDP port this connection asks for: a same-network guest's forwarded slot (taken if
    /// free, else a random one), or 0 for a random one.
    pub udp_port: u16,
    /// Called whenever the connection's state changes.
    pub changed: Arc<dyn Fn() + Send + Sync>,
    /// The router to open the connection's port on (NAT-PMP or PCP), if it answers either.
    pub router: Option<(Arc<Mapper>, Router)>,
}

/// How long ICE may gather candidates before the answer goes without the rest.
const GATHER_FOR: Duration = Duration::from_secs(3);

fn codecs() -> (Vec<RTCRtpCodecParameters>, RTCRtpCodecParameters) {
    let h264 = |profile: &str, payload_type: u8| RTCRtpCodecParameters {
        rtp_codec: RTCRtpCodec {
            mime_type: MIME_TYPE_H264.to_owned(),
            clock_rate: 90_000,
            channels: 0,
            sdp_fmtp_line: format!("level-asymmetry-allowed=1;packetization-mode=1;profile-level-id={profile}"),
            rtcp_feedback: vec![],
        },
        payload_type,
    };
    // every browser sends constrained baseline; main and high where it has them; VP8 after
    // H.264 (decoded in software), for browsers without H.264
    let vp8 = RTCRtpCodecParameters {
        rtp_codec: RTCRtpCodec {
            mime_type: MIME_TYPE_VP8.to_owned(),
            clock_rate: 90_000,
            channels: 0,
            sdp_fmtp_line: String::new(),
            rtcp_feedback: vec![],
        },
        payload_type: 96,
    };
    let video = vec![h264("42e01f", 102), h264("42001f", 127), h264("4d001f", 125), h264("640c1f", 112), vp8];
    let audio = RTCRtpCodecParameters {
        rtp_codec: RTCRtpCodec {
            mime_type: MIME_TYPE_OPUS.to_owned(),
            clock_rate: 48_000,
            channels: 2,
            sdp_fmtp_line: "minptime=10;useinbandfec=1".to_owned(),
            rtcp_feedback: vec![],
        },
        payload_type: 111,
    };
    (video, audio)
}

#[derive(Clone)]
struct Events {
    ctx: Arc<Context>,
    state: Arc<State>,
    gathered: tokio::sync::mpsc::Sender<()>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Events {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let _ = self.gathered.try_send(());
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        match state {
            RTCPeerConnectionState::Connected => self.state.connected.store(true, Ordering::Relaxed),
            RTCPeerConnectionState::Disconnected => self.state.connected.store(false, Ordering::Relaxed),
            RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed => {
                self.state.connected.store(false, Ordering::Relaxed);
                self.state.ended.store(true, Ordering::Relaxed);
            }
            _ => return,
        }
        (self.ctx.changed)();
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        let kind = track.kind().await;
        let ctx = self.ctx.clone();
        tokio::spawn(async move {
            match kind {
                RtpCodecKind::Video => receive_video(track, ctx).await,
                RtpCodecKind::Audio => receive_audio(track, ctx).await,
                _ => {}
            }
        });
    }
}

/// Answers a guest's offer: the answer's SDP, and the connection's handle.
pub(crate) async fn answer(offer: String, ctx: Context) -> Result<(String, Handle), String> {
    let e = |e: rtc::shared::error::Error| e.to_string();
    let ctx = Arc::new(ctx);
    let (video_codecs, audio_codec) = codecs();
    let mut media = MediaEngine::default();
    for c in video_codecs {
        media.register_codec(c, RtpCodecKind::Video).map_err(e)?;
    }
    media.register_codec(audio_codec.clone(), RtpCodecKind::Audio).map_err(e)?;
    let registry = register_default_interceptors(Registry::new(), &mut media).map_err(e)?;
    let config = RTCConfigurationBuilder::new()
        .with_ice_servers(vec![RTCIceServer { urls: ctx.ice.clone(), ..Default::default() }])
        .build();
    let (gathered_tx, mut gathered) = tokio::sync::mpsc::channel(1);
    let state = Arc::new(State::default());
    let events = Events { ctx: ctx.clone(), state: state.clone(), gathered: gathered_tx };
    let runtime = default_runtime().ok_or("no runtime")?;
    // IPv6 too when there's a way out over it; the port this guest's slot forwards (same
    // network), else a random one
    let v6 = crate::net::ipv6_address().is_some();
    let port = crate::net::pick_port(ctx.udp_port, v6);
    // the router asked to open that port while ICE gathers
    let opening = match (&ctx.router, port) {
        (Some((mapper, router)), p) if p != 0 => {
            let (mapper, router) = (mapper.clone(), *router);
            Some(tokio::task::spawn_blocking(move || mapper.open(&router, p)))
        }
        _ => None,
    };
    let pc = PeerConnectionBuilder::new()
        .with_configuration(config)
        .with_media_engine(media)
        .with_interceptor_registry(registry)
        .with_handler(Arc::new(events))
        .with_runtime(runtime)
        .with_udp_addrs(crate::net::bind_addresses(port, v6))
        .build()
        .await
        .map_err(e)?;
    // the sound sent back to the guest
    let ssrc = random_u32() | 1;
    let back = Arc::new(
        TrackLocalStaticSample::new(
            Instant::now(),
            MediaStreamTrack::new(
                "lightair".into(),
                "lightair-return".into(),
                "lightair-return".into(),
                RtpCodecKind::Audio,
                vec![RTCRtpEncodingParameters {
                    rtp_coding_parameters: RTCRtpCodingParameters { ssrc: Some(ssrc), ..Default::default() },
                    codec: audio_codec.rtp_codec.clone(),
                    ..Default::default()
                }],
            ),
        )
        .map_err(e)?,
    );
    let sender = pc.add_track(Arc::clone(&back) as Arc<dyn TrackLocal>).await.map_err(e)?;
    let offer = RTCSessionDescription::offer(offer).map_err(e)?;
    if let Err(err) = pc.set_remote_description(offer).await {
        let _ = pc.close().await;
        return Err(err.to_string());
    }
    let answer = match pc.create_answer(None).await {
        Ok(a) => a,
        Err(err) => {
            let _ = pc.close().await;
            return Err(err.to_string());
        }
    };
    pc.set_local_description(answer).await.map_err(e)?;
    let gathering = Instant::now();
    let _ = tokio::time::timeout(GATHER_FOR, gathered.recv()).await;
    let mapped = match opening {
        Some(task) => {
            let left = GATHER_FOR.saturating_sub(gathering.elapsed()).max(Duration::from_millis(500));
            tokio::time::timeout(left, task).await.ok().and_then(|r| r.ok()).flatten()
        }
        None => None,
    };
    *state.mapped.lock() = mapped;
    let Some(mut sdp) = pc.local_description().await.map(|d| d.sdp) else {
        let _ = pc.close().await;
        return Err("no answer was made".into());
    };
    if let Some(m) = mapped {
        sdp = with_candidate(&sdp, &mapped_candidate(m, port));
    }
    let payload_type = sender
        .get_parameters()
        .await
        .ok()
        .and_then(|p| p.rtp_parameters.codecs.first().map(|c| c.payload_type))
        .unwrap_or(111);
    let (audio_tx, audio_rx) = tokio::sync::mpsc::channel::<Vec<f32>>(64);
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    let s = state.clone();
    tokio::spawn(async move { run(pc, back, sender, ssrc, payload_type, audio_rx, stop_rx, s, ctx, port).await });
    Ok((sdp, Handle { state, audio: audio_tx, _stop: stop_tx }))
}

/// The connection while it lasts: the return sound encoded and sent, the round trip measured.
#[allow(clippy::too_many_arguments)]
async fn run(
    pc: impl PeerConnection,
    back: Arc<TrackLocalStaticSample>,
    sender: Arc<dyn RtpSender>,
    ssrc: u32,
    payload_type: u8,
    mut audio: tokio::sync::mpsc::Receiver<Vec<f32>>,
    mut stop: tokio::sync::oneshot::Receiver<()>,
    state: Arc<State>,
    ctx: Arc<Context>,
    port: u16,
) {
    let mut encoder = opus::Encoder::new(96);
    let mut stats = tokio::time::interval(Duration::from_secs(2));
    loop {
        tokio::select! {
            _ = &mut stop => break,
            block = audio.recv() => {
                let Some(block) = block else { break };
                if !state.connected.load(Ordering::Relaxed) {
                    continue;
                }
                let Some(enc) = encoder.as_mut() else { continue };
                let mut packets: Vec<Bytes> = Vec::new();
                enc.push(&block, &mut |p| packets.push(Bytes::copy_from_slice(p)));
                for data in packets {
                    let sample = Sample { data, duration: Duration::from_millis(20), ..Sample::new(Instant::now()) };
                    if back.sample_writer(ssrc, payload_type).write_sample(&sample).await.is_err() {
                        break;
                    }
                }
            }
            _ = stats.tick() => {
                let report = pc.get_stats(Instant::now(), StatsSelector::None).await;
                let rtt = report
                    .candidate_pairs()
                    .filter(|p| p.nominated && p.current_round_trip_time > 0.0)
                    .map(|p| p.current_round_trip_time)
                    .fold(0.0f64, f64::max);
                let us = (rtt * 1e6) as u32;
                let was = state.rtt_us.load(Ordering::Relaxed);
                let mut changed = false;
                // only a change worth showing (5 ms or a fifth), so a steady connection redraws nothing
                let diff = us.abs_diff(was);
                if us != was && (was == 0 || diff >= 5_000.max(was / 5)) {
                    state.rtt_us.store(us, Ordering::Relaxed);
                    changed = true;
                }
                let mapped = state.mapped.lock().is_some();
                let route = route_of(&sender, mapped).await as u8;
                if state.connected.load(Ordering::Relaxed) && state.route.swap(route, Ordering::Relaxed) != route {
                    changed = true;
                }
                if changed {
                    (ctx.changed)();
                }
            }
        }
        if state.ended.load(Ordering::Relaxed) {
            break;
        }
    }
    let _ = pc.close().await;
    state.connected.store(false, Ordering::Relaxed);
    state.ended.store(true, Ordering::Relaxed);
    if state.mapped.lock().take().is_some()
        && let Some((mapper, _)) = &ctx.router
    {
        mapper.close(port);
    }
    (ctx.changed)();
}

/// The way a connected call goes, from its selected candidate pair: relayed if either end is a
/// TURN relay; this network if the guest's address is a private one; through the router's
/// opened port if one was opened for the call and it came over the internet; else direct.
async fn route_of(sender: &Arc<dyn RtpSender>, mapped: bool) -> Route {
    use rtc::peer_connection::transport::RTCIceCandidateType;
    let Ok(Some(dtls)) = sender.transport().await else { return Route::Unknown };
    let Ok(Some(pair)) = dtls.ice_transport().get_selected_candidate_pair().await else { return Route::Unknown };
    let (local, remote) = (pair.local(), pair.remote());
    if local.typ == RTCIceCandidateType::Relay || remote.typ == RTCIceCandidateType::Relay {
        return Route::Relayed;
    }
    let near = match remote.address.parse::<IpAddr>() {
        Ok(IpAddr::V4(a)) => crate::net::is_private_v4(a) || crate::net::is_carrier_v4(a) || a.is_loopback(),
        Ok(IpAddr::V6(a)) => {
            let s = a.segments();
            a.is_loopback() || (s[0] & 0xfe00) == 0xfc00 || (s[0] & 0xffc0) == 0xfe80
        }
        Err(_) => false,
    };
    if near {
        Route::Local
    } else if mapped {
        Route::Router
    } else {
        Route::Direct
    }
}

/// The candidate line for the router's opened port (server-reflexive: it reaches `port` here).
fn mapped_candidate(m: SocketAddrV4, port: u16) -> String {
    let base = crate::net::ipv4_address().map_or_else(|| "0.0.0.0".to_string(), |a| a.to_string());
    // a server-reflexive candidate's priority (type 100), a little under STUN's own
    format!("candidate:4242 1 udp 1694498814 {} {} typ srflx raddr {base} rport {port}", m.ip(), m.port())
}

/// `sdp` with one more candidate (`candidate:…`), after the candidates of each section that has
/// some (with BUNDLE, the first).
fn with_candidate(sdp: &str, candidate: &str) -> String {
    let lines: Vec<&str> = sdp.split("\r\n").collect();
    let mut out = String::with_capacity(sdp.len() + candidate.len() * 2);
    for (i, l) in lines.iter().enumerate() {
        if i > 0 {
            out.push_str("\r\n");
        }
        out.push_str(l);
        let next_is_candidate = lines.get(i + 1).is_some_and(|n| n.starts_with("a=candidate:"));
        if l.starts_with("a=candidate:") && !next_is_candidate {
            out.push_str("\r\na=");
            out.push_str(candidate);
        }
    }
    out
}

async fn receive_video(track: Arc<dyn TrackRemote>, ctx: Arc<Context>) {
    let ssrc = track.ssrcs().await.first().copied().unwrap_or(0);
    let is_vp8 = track.codec(ssrc).await.is_some_and(|c| c.mime_type.eq_ignore_ascii_case(MIME_TYPE_VP8));
    let mut pictures = Assembler { vp8: is_vp8, ..Assembler::default() };
    let vp8 = if is_vp8 { crate::vp8::decoder(ctx.key.clone(), ctx.sink.clone()) } else { None };
    let mut keyframe_seen = false;
    let ask = |track: &Arc<dyn TrackRemote>| {
        let track = track.clone();
        async move {
            let _ = track.write_rtcp(vec![Box::new(PictureLossIndication { sender_ssrc: 0, media_ssrc: ssrc })]).await;
        }
    };
    ask(&track).await;
    let mut asked = Some(Instant::now());
    while let Some(event) = track.poll().await {
        let TrackRemoteEvent::OnRtpPacket(packet) = event else {
            if matches!(event, TrackRemoteEvent::OnEnded) {
                break;
            }
            continue;
        };
        let now = Instant::now();
        let mut lost = false;
        pictures.push(
            packet,
            now,
            &mut |unit, pts, key| {
                keyframe_seen |= key;
                match &vp8 {
                    // dropped if the decoder is behind (a keyframe is asked for then)
                    Some(d) => {
                        if d.try_send((unit.to_vec(), pts)).is_err() {
                            keyframe_seen = false;
                        }
                    }
                    None if !is_vp8 => ctx.sink.video(&ctx.key, unit, pts),
                    None => {}
                }
            },
            &mut lost,
        );
        // a picture lost (or none whole yet): a keyframe, asked for at most twice a second
        let want = lost || !keyframe_seen;
        if want
            && asked
                .is_none_or(|t| now.duration_since(t) > Duration::from_millis(if keyframe_seen { 500 } else { 1000 }))
        {
            asked = Some(now);
            ask(&track).await;
        }
    }
}

async fn receive_audio(track: Arc<dyn TrackRemote>, ctx: Arc<Context>) {
    let Some(mut decoder) = opus::Decoder::new() else {
        tracing::warn!("guests: no Opus decoder");
        return;
    };
    let mut last: Option<u16> = None;
    while let Some(event) = track.poll().await {
        let TrackRemoteEvent::OnRtpPacket(packet) = event else {
            if matches!(event, TrackRemoteEvent::OnEnded) {
                break;
            }
            continue;
        };
        let seq = packet.header.sequence_number;
        if let Some(l) = last {
            let ahead = seq.wrapping_sub(l);
            if ahead == 0 || ahead > 0x8000 {
                // late or repeated: already concealed
                continue;
            }
            // a few packets lost: concealed, 20 ms each
            for _ in 1..ahead.min(6) {
                let pcm = decoder.decode(None, opus::FRAME);
                if !pcm.is_empty() {
                    ctx.sink.audio(&ctx.key, pcm, 2, opus::RATE);
                }
            }
        }
        last = Some(seq);
        let pcm = decoder.decode(Some(&packet.payload), opus::FRAME);
        if !pcm.is_empty() {
            ctx.sink.audio(&ctx.key, pcm, 2, opus::RATE);
        }
    }
}

/// Puts H.264 or VP8 pictures together from RTP packets: reordered by sequence number, a picture ending
/// at the packet with the marker bit. A picture that can't be finished in time is dropped (and
/// said so, for a keyframe to be asked for).
#[derive(Default)]
struct Assembler {
    /// VP8 (else H.264).
    vp8: bool,
    pending: BTreeMap<u64, rtc::rtp::Packet>,
    /// The first packet of the next picture.
    next: Option<u64>,
    last_seq: Option<u64>,
    last_ts: Option<u64>,
    /// When the oldest packet waiting arrived.
    waiting_since: Option<Instant>,
}

/// How long a picture may wait for a missing packet (a NACK's resend comes in one round trip).
const LATE: Duration = Duration::from_millis(250);
/// The most packets kept waiting.
const MOST_PENDING: usize = 2000;

fn unwrap(last: Option<u64>, value: u64, bits: u32) -> u64 {
    let Some(last) = last else { return value + (1 << bits) };
    let span = 1u64 << bits;
    let base = last & !(span - 1);
    [base.wrapping_sub(span), base, base + span]
        .into_iter()
        .map(|b| b.wrapping_add(value))
        .min_by_key(|c| c.abs_diff(last))
        .unwrap_or(value)
}

impl Assembler {
    fn push(&mut self, packet: rtc::rtp::Packet, now: Instant, out: &mut dyn FnMut(&[u8], u64, bool), lost: &mut bool) {
        let seq = unwrap(self.last_seq, packet.header.sequence_number as u64, 16);
        self.last_seq = Some(self.last_seq.map_or(seq, |l| l.max(seq)));
        if self.next.is_some_and(|n| seq < n) {
            return; // a resend that came too late
        }
        if self.pending.is_empty() {
            self.waiting_since = Some(now);
        }
        self.pending.insert(seq, packet);
        if self.next.is_none() {
            self.next = self.pending.keys().next().copied();
        }
        while let Some((unit, ts)) = self.take_picture() {
            if !unit.is_empty() {
                let key = self.is_key(&unit);
                out(&unit, ts, key);
            }
            self.waiting_since = (!self.pending.is_empty()).then_some(now);
        }
        // a hole that won't be filled: skip to the next picture's start
        let stale = self.waiting_since.is_some_and(|t| now.duration_since(t) > LATE);
        if !self.pending.is_empty() && (stale || self.pending.len() > MOST_PENDING) {
            *lost = true;
            self.skip();
            self.waiting_since = (!self.pending.is_empty()).then_some(now);
            while let Some((unit, ts)) = self.take_picture() {
                if !unit.is_empty() {
                    let key = self.is_key(&unit);
                    out(&unit, ts, key);
                }
            }
        }
    }

    /// The next picture, if all its packets are here.
    fn take_picture(&mut self) -> Option<(Vec<u8>, u64)> {
        let start = self.next?;
        let mut seq = start;
        let ts = self.pending.get(&start)?.header.timestamp;
        loop {
            let p = self.pending.get(&seq)?;
            if p.header.timestamp != ts {
                // the picture ended without a marker: it's whole up to here
                break;
            }
            if p.header.marker {
                seq += 1;
                break;
            }
            seq += 1;
        }
        let mut h264 = rtc::rtp::codec::h264::H264Packet::default();
        let mut vp8 = rtc::rtp::codec::vp8::Vp8Packet::default();
        let mut unit = Vec::new();
        for s in start..seq {
            let Some(p) = self.pending.remove(&s) else { continue };
            let b = if self.vp8 { vp8.depacketize(&p.payload) } else { h264.depacketize(&p.payload) };
            if let Ok(b) = b {
                unit.extend_from_slice(&b);
            }
        }
        self.next = Some(seq);
        let pts = unwrap(self.last_ts, ts as u64, 32);
        self.last_ts = Some(pts);
        Some((unit, pts))
    }

    /// Drops what waits up to the first packet that starts a picture after the hole.
    fn skip(&mut self) {
        let Some(next) = self.next else { return };
        let keys: Vec<u64> = self.pending.keys().copied().filter(|k| *k > next).collect();
        let mut start = None;
        for k in keys {
            let prev = self.pending.get(&(k - 1));
            let cur = &self.pending[&k];
            // after a marker, or where the timestamp changes, a picture starts
            if prev.is_some_and(|p| p.header.marker || p.header.timestamp != cur.header.timestamp) {
                start = Some(k);
                break;
            }
            if prev.is_none() {
                // its predecessor is missing too: maybe a start (a resend may still fill the gap)
                let before = self.pending.range(..k).next_back().map(|(_, p)| p.header.timestamp);
                if before != Some(cur.header.timestamp) {
                    start = Some(k);
                    break;
                }
            }
        }
        match start {
            Some(s) => {
                self.pending.retain(|k, _| *k >= s);
                self.next = Some(s);
            }
            None => {
                self.pending.clear();
                self.next = None;
            }
        }
    }
}

impl Assembler {
    fn is_key(&self, unit: &[u8]) -> bool {
        if self.vp8 { crate::vp8::is_keyframe(unit) } else { has_idr(unit) }
    }
}

/// Whether an Annex B access unit holds an IDR picture.
fn has_idr(unit: &[u8]) -> bool {
    let mut i = 0;
    while i + 3 < unit.len() {
        if unit[i] == 0 && unit[i + 1] == 0 && unit[i + 2] == 1 {
            if unit[i + 3] & 0x1f == 5 {
                return true;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    false
}

fn random_u32() -> u32 {
    let mut b = [0u8; 4];
    let _ = getrandom::fill(&mut b);
    u32::from_le_bytes(b)
}

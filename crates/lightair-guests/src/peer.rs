//! One guest's WebRTC connection: their camera (H.264, or VP8 from a browser without H.264) and
//! microphone (Opus) in, the sound sent back to them (Opus) out, and the page's data channels
//! (`control`: JSON messages; `upload`: their recording's pieces). Media is always DTLS-SRTP
//! (WebRTC has no other way); ICE finds the way with this computer's addresses, IPv4 and IPv6
//! (`net`), STUN servers' answers, the router's opened port (`portmap`) and, with the host's
//! relay, TURN.
//!
//! Signalling comes in two shapes. The same-network page's old exchange is one offer and one
//! answer made once every candidate is gathered. The guests protocol (`signal`) trickles:
//! the answer goes at once and each candidate follows as it's found (`Event::Candidate`); the
//! guest's candidates are added as they come; a new offer on the same connection (an ICE
//! restart, after either side's network changed) is answered without hanging up.
//!
//! The program goes back to a guest whose page asked for it as a video track of its own
//! (`program`): one encode for every guest, each connection pacing and dropping what its guest's
//! link can't carry, on a task apart from the sound's.
//!
//! The guest's picture and sound are played together (`sync`): each picture is handed on when
//! it's due, each block of sound with the moment it's to be played.
//!
//! Pictures are put together from RTP here (out-of-order packets reordered, lost ones asked for
//! again by NACK, a new keyframe asked for when a picture can't be finished) and handed on as
//! H.264 access units in Annex B, or VP8 frames decoded here (`vp8`); the sound is decoded to
//! 48 kHz stereo, a lost packet concealed.

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddrV4};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use rtc::interceptor::{Registry, Slot};
use rtc::media::Sample;
use rtc::media_stream::MediaStreamTrack;
use rtc::peer_connection::configuration::RTCConfigurationBuilder;
use rtc::peer_connection::configuration::interceptor_registry::register_default_interceptors;
use rtc::peer_connection::configuration::media_engine::{MIME_TYPE_H264, MIME_TYPE_OPUS, MIME_TYPE_VP8, MediaEngine};
use rtc::peer_connection::sdp::RTCSessionDescription;
use rtc::peer_connection::configuration::RTCIceTransportPolicy;
use rtc::peer_connection::transport::{RTCIceCandidateInit, RTCIceServer};
use rtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use rtc::rtp::packetizer::Depacketizer;
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind,
};
use rtc::rtp_transceiver::{RTCRtpTransceiverDirection, RTCRtpTransceiverInit};
use rtc::statistics::StatsSelector;
use serde_json::{Value, json};
use webrtc::data_channel::{DataChannel, DataChannelEvent};
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::media_stream::track_local::static_rtp::TrackLocalStaticRTP;
use webrtc::media_stream::track_local::static_sample::TrackLocalStaticSample;
use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};
use webrtc::peer_connection::{
    PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCIceGatheringState, RTCPeerConnectionState,
};
use webrtc::rtp_transceiver::RtpSender;
use webrtc::runtime::default_runtime;

use crate::opus;
use crate::portmap::{Mapper, Router};
use crate::{Route, Sink};

/// The most a control message may be (the protocol's limit).
pub(crate) const CONTROL_MAX: usize = 16 << 10;

/// What a connection measured over its last few seconds, for the host's view of the guest.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CallStats {
    /// What comes in from the guest (picture and sound), kbit/s.
    pub kbps_in: u32,
    /// Packets lost on the way in, as a share of those sent (0–1).
    pub loss: f32,
    /// The picture's size and rate as it arrives.
    pub width: u32,
    pub height: u32,
    pub fps: f32,
    /// The connection's round trip, ms (0: not measured yet).
    pub rtt_ms: u32,
    /// The guest's camera codec ("H264", "VP8"), once a picture came.
    pub codec: &'static str,
    pub route: Route,
}

/// What the server knows of a connection, updated as it goes.
#[derive(Default)]
pub(crate) struct State {
    pub connected: AtomicBool,
    /// Failed or closed: the guest has to offer again.
    pub ended: AtomicBool,
    /// The round trip, in microseconds (0: not measured yet), and the lowest seen (ms).
    pub rtt_us: AtomicU32,
    pub best_rtt_ms: AtomicU32,
    /// The way the call goes ([`Route`] as a number), once connected.
    pub route: AtomicU8,
    /// The public address the router opened for this connection (NAT-PMP or PCP), if it did.
    pub mapped: parking_lot::Mutex<Option<SocketAddrV4>>,
    /// Pictures put together, and the last one's size (width << 16 | height), for the stats.
    pub pictures: AtomicU64,
    pub size: AtomicU32,
    pub vp8: AtomicBool,
    pub stats: parking_lot::Mutex<CallStats>,
    /// When the connection first came up, and how long that took from the offer.
    pub connected_after: parking_lot::Mutex<Option<Duration>>,
    /// The program goes back on this connection as video (its page asked for it).
    pub video: AtomicBool,
    /// What the guest's link carries for the program picture, as estimated (kbit/s).
    pub video_kbps: AtomicU32,
    /// Pictures were dropped before reaching the connection's sender (it was behind).
    pub video_behind: AtomicBool,
    /// How long the guest's picture and sound are held to play together (ms).
    pub playout_ms: AtomicU32,
    /// The program's version sent now, and the one being moved to (`u8::MAX`: none), as
    /// [`crate::ReturnQuality`]'s index; a check's limit on the link's estimate (kbit/s, 0: none).
    pub video_on: AtomicU8,
    pub video_to: AtomicU8,
    pub video_cap: AtomicU32,
    /// The picture's resends: what's asked for again and what goes (`program::ResendLimit`).
    pub resends: crate::program::Resends,
}

/// What a connection tells its owner (the guests protocol's side of it), on the runtime's
/// threads: keep it quick.
pub(crate) enum Event {
    /// A local candidate for the guest (`RTCIceCandidateInit` as JSON).
    Candidate(Value),
    /// The page's control channel opened (say hello).
    ControlOpen,
    /// A message on the control channel.
    Control(Value),
    /// Bytes on the upload channel.
    Upload(Bytes),
}

pub(crate) type Events = Arc<dyn Fn(Event) + Send + Sync>;

/// The server's hold on a connection: the sound for the guest goes in here; dropping it hangs up.
pub(crate) struct Handle {
    peer: PeerRef,
    _stop: tokio::sync::oneshot::Sender<()>,
}

impl std::ops::Deref for Handle {
    type Target = PeerRef;
    fn deref(&self) -> &PeerRef {
        &self.peer
    }
}

impl Handle {
    /// A reference to the connection that doesn't keep it up (for work done away from the lock).
    pub fn clone_ref(&self) -> PeerRef {
        self.peer.clone()
    }
}

/// The connection, to work with; it ends when its [`Handle`] goes.
#[derive(Clone)]
pub(crate) struct PeerRef {
    pub state: Arc<State>,
    audio: tokio::sync::mpsc::Sender<Vec<f32>>,
    /// The program's pictures, when the page asked for them.
    video: Option<tokio::sync::mpsc::Sender<Arc<crate::program::Frame>>>,
    control: tokio::sync::mpsc::UnboundedSender<String>,
    pc: Arc<dyn PeerConnection>,
    ctx: Arc<Context>,
    port: u16,
}

impl PeerRef {
    /// Interleaved stereo at 48 kHz for the guest to hear (dropped if the connection is behind).
    pub fn send_audio(&self, samples: Vec<f32>) {
        let _ = self.audio.try_send(samples);
    }

    /// A picture of the program, if this guest takes it (dropped when their sender is behind:
    /// it starts again from a keyframe).
    pub fn send_video(&self, frame: &Arc<crate::program::Frame>) {
        if let Some(v) = &self.video
            && self.takes_video(frame.quality)
            && v.try_send(frame.clone()).is_err()
        {
            self.state.video_behind.store(true, Ordering::Relaxed);
        }
    }

    /// Whether this guest takes version `q` of the program now (it's what they're sent, or
    /// what they're moving to).
    pub fn takes_video(&self, q: crate::ReturnQuality) -> bool {
        let i = q.index() as u8;
        self.video.is_some()
            && self.state.video.load(Ordering::Relaxed)
            && self.state.connected.load(Ordering::Relaxed)
            && (self.state.video_on.load(Ordering::Relaxed) == i || self.state.video_to.load(Ordering::Relaxed) == i)
    }

    /// The version this guest's picture is on (once the program goes back to them).
    pub fn return_quality(&self) -> Option<crate::ReturnQuality> {
        (self.video.is_some() && self.state.video.load(Ordering::Relaxed))
            .then(|| crate::program::ReturnQuality::from_index(self.state.video_on.load(Ordering::Relaxed)))
            .flatten()
    }

    /// A message for the page on the control channel (in order; held until the channel opens).
    pub fn send_control(&self, message: &Value) {
        let text = message.to_string();
        if text.len() <= CONTROL_MAX {
            let _ = self.control.send(text);
        }
    }

    /// One of the guest's candidates (`RTCIceCandidateInit` as JSON).
    pub async fn add_candidate(&self, c: &Value) -> Result<(), String> {
        let init: RTCIceCandidateInit = serde_json::from_value(c.clone()).map_err(|e| e.to_string())?;
        if !init.candidate.starts_with("candidate:") || init.candidate.len() > 1024 {
            return Err("not a candidate".into());
        }
        self.pc.add_ice_candidate(init).await.map_err(|e| e.to_string())
    }

    /// A new offer on this connection (an ICE restart, or a track added): the answer's SDP.
    /// Its candidates follow as events.
    pub async fn renegotiate(&self, offer: String) -> Result<String, String> {
        let offer = RTCSessionDescription::offer(offer).map_err(|e| e.to_string())?;
        self.pc.set_remote_description(offer).await.map_err(|e| e.to_string())?;
        let answer = self.pc.create_answer(None).await.map_err(|e| e.to_string())?;
        self.pc.set_local_description(answer).await.map_err(|e| e.to_string())?;
        // the router's port again if the network changed under it
        if self.state.mapped.lock().is_none() {
            open_router_port(&self.ctx, &self.state, self.port);
        }
        self.pc.local_description().await.map(|d| d.sdp).ok_or_else(|| "no answer was made".to_string())
    }
}

/// An ICE server for both sides: STUN, or TURN with a login.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IceServer {
    pub urls: Vec<String>,
    pub username: Option<String>,
    pub credential: Option<String>,
}

impl IceServer {
    pub fn stun(url: &str) -> IceServer {
        IceServer { urls: vec![url.to_string()], ..IceServer::default() }
    }

    /// As the page's `RTCIceServer`.
    pub fn to_json(&self) -> Value {
        let mut v = json!({ "urls": self.urls });
        if let Some(u) = &self.username {
            v["username"] = json!(u);
        }
        if let Some(c) = &self.credential {
            v["credential"] = json!(c);
        }
        v
    }
}

pub(crate) struct Context {
    pub key: String,
    pub sink: Arc<dyn Sink>,
    pub ice: Vec<IceServer>,
    /// Hide my address: only relay candidates, both sides.
    pub relay_only: bool,
    /// The UDP port this connection asks for: a same-network guest's forwarded slot (taken if
    /// free, else a random one), or 0 for a random one.
    pub udp_port: u16,
    /// Called whenever the connection's state changes.
    pub changed: Arc<dyn Fn() + Send + Sync>,
    /// The router to open the connection's port on (NAT-PMP or PCP), if it answers either.
    pub router: Option<(Arc<Mapper>, Router)>,
    /// Trickle and the data channels (the guests protocol); `None`: the same-network page's old
    /// one-offer exchange, every candidate in the answer.
    pub events: Option<Events>,
    /// The local log of calls' routes, a line added when the call ends.
    pub log: Option<std::path::PathBuf>,
    /// The program's pictures, shared by every guest (`None`: no program goes back as video).
    pub program: Option<Arc<crate::program::Program>>,
}

/// How long ICE may gather candidates before the answer goes without the rest.
const GATHER_FOR: Duration = Duration::from_secs(3);

/// The Opus line the answer carries: stereo (and the offer's bitrate) when the page asked for it
/// (the Music and Max quality presets), so the browser sends stereo only then.
fn opus_fmtp(offer: &str) -> String {
    let pt = offer
        .lines()
        .find_map(|l| l.strip_prefix("a=rtpmap:").filter(|r| r.to_ascii_lowercase().contains(" opus/48000")))
        .and_then(|r| r.split(' ').next());
    let fmtp = pt.and_then(|pt| offer.lines().find_map(|l| l.strip_prefix(&format!("a=fmtp:{pt} "))));
    let mut line = "minptime=10;useinbandfec=1".to_string();
    if let Some(f) = fmtp
        && f.split(';').any(|p| p.trim() == "stereo=1")
    {
        line.push_str(";stereo=1;sprop-stereo=1");
        if let Some(rate) = f.split(';').find_map(|p| p.trim().strip_prefix("maxaveragebitrate="))
            && let Ok(rate) = rate.trim().parse::<u32>()
        {
            line.push_str(&format!(";maxaveragebitrate={}", rate.clamp(6_000, 510_000)));
        }
    }
    line
}

/// H.264 at `profile` (its `profile-level-id`), packetization mode 1.
fn h264_codec(profile: &str) -> RTCRtpCodec {
    RTCRtpCodec {
        mime_type: MIME_TYPE_H264.to_owned(),
        clock_rate: 90_000,
        channels: 0,
        sdp_fmtp_line: format!("level-asymmetry-allowed=1;packetization-mode=1;profile-level-id={profile}"),
        rtcp_feedback: vec![],
    }
}

fn codecs(offer: &str) -> (Vec<RTCRtpCodecParameters>, RTCRtpCodecParameters) {
    let h264 = |profile: &str, payload_type: u8| RTCRtpCodecParameters { rtp_codec: h264_codec(profile), payload_type };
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
            sdp_fmtp_line: opus_fmtp(offer),
            rtcp_feedback: vec![],
        },
        payload_type: 111,
    };
    (video, audio)
}

#[derive(Clone)]
struct Handler {
    ctx: Arc<Context>,
    state: Arc<State>,
    gathered: tokio::sync::mpsc::Sender<()>,
    /// The page's control channel, once it's here, and a nudge for the sender waiting for it.
    control: Arc<parking_lot::Mutex<Option<Arc<dyn DataChannel>>>>,
    control_here: Arc<tokio::sync::Notify>,
    /// The answer's first section's id, for candidates that don't say.
    mid: Arc<parking_lot::Mutex<String>>,
    offered_at: Instant,
    /// The guest's clock, from their sender reports.
    clock: Arc<crate::sync::Clock>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let _ = self.gathered.try_send(());
        }
    }

    async fn on_ice_candidate(&self, event: rtc::peer_connection::event::RTCPeerConnectionIceEvent) {
        let Some(events) = &self.ctx.events else { return };
        let Ok(init) = event.candidate.to_json() else { return };
        // rtcp-mux: component 1 only
        if init.candidate.split(' ').nth(1) == Some("2") {
            return;
        }
        events(Event::Candidate(candidate_json(&init.candidate, init.sdp_mid, init.sdp_mline_index, &self.mid.lock())));
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        match state {
            RTCPeerConnectionState::Connected => {
                self.state.connected.store(true, Ordering::Relaxed);
                self.state.connected_after.lock().get_or_insert_with(|| self.offered_at.elapsed());
            }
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
        let (ctx, state, clock) = (self.ctx.clone(), self.state.clone(), self.clock.clone());
        tokio::spawn(async move {
            match kind {
                RtpCodecKind::Video => receive_video(track, ctx, state, clock).await,
                RtpCodecKind::Audio => receive_audio(track, ctx, clock).await,
                _ => {}
            }
        });
    }

    async fn on_data_channel(&self, dc: Arc<dyn DataChannel>) {
        let Some(events) = self.ctx.events.clone() else { return };
        let label = dc.label().await.unwrap_or_default();
        let (control, here) = (self.control.clone(), self.control_here.clone());
        tokio::spawn(async move {
            let is_control = label == "control";
            if label != "control" && label != "upload" {
                let _ = dc.close().await;
                return;
            }
            let mut opened = false;
            let mut open = |dc: &Arc<dyn DataChannel>| {
                if is_control && !std::mem::replace(&mut opened, true) {
                    *control.lock() = Some(dc.clone());
                    here.notify_waiters();
                    here.notify_one();
                    events(Event::ControlOpen);
                }
            };
            if matches!(dc.ready_state().await, Ok(webrtc::data_channel::RTCDataChannelState::Open)) {
                open(&dc);
            }
            while let Some(event) = dc.poll().await {
                match event {
                    DataChannelEvent::OnOpen => open(&dc),
                    DataChannelEvent::OnMessage(m) => {
                        if is_control {
                            if m.is_string
                                && m.data.len() <= CONTROL_MAX
                                && let Ok(v) = serde_json::from_slice::<Value>(&m.data)
                                && v.get("t").is_some_and(Value::is_string)
                            {
                                events(Event::Control(v));
                            }
                        } else if !m.is_string {
                            events(Event::Upload(m.data.freeze()));
                        }
                    }
                    DataChannelEvent::OnClose => break,
                    _ => {}
                }
            }
            if is_control {
                control.lock().take();
            }
        });
    }
}

/// A candidate as the page's `RTCIceCandidateInit`.
fn candidate_json(candidate: &str, mid: Option<String>, index: Option<u16>, first_mid: &str) -> Value {
    json!({
        "candidate": candidate,
        "sdpMid": mid.unwrap_or_else(|| first_mid.to_string()),
        "sdpMLineIndex": index.unwrap_or(0),
    })
}

/// The first media section's id in `sdp` ("0" if it has none).
fn first_mid(sdp: &str) -> String {
    sdp.lines().find_map(|l| l.strip_prefix("a=mid:")).unwrap_or("0").trim().to_string()
}

/// Asks the router to open `port` for this connection, on a thread of its own; the mapped
/// address goes to the guest as a candidate (trickle) when it comes.
fn open_router_port(ctx: &Arc<Context>, state: &Arc<State>, port: u16) {
    let (Some((mapper, router)), Some(events)) = (ctx.router.clone(), ctx.events.clone()) else { return };
    if port == 0 || ctx.relay_only {
        return;
    }
    let state = state.clone();
    tokio::task::spawn_blocking(move || {
        if let Some(m) = mapper.open(&router, port) {
            let had = state.mapped.lock().replace(m);
            if had.is_some() {
                // one hold per connection
                mapper.close(port);
            }
            events(Event::Candidate(candidate_json(&mapped_candidate(m, port), None, Some(0), "0")));
        }
    });
}

/// Answers a guest's offer: the answer's SDP, and the connection's handle.
pub(crate) async fn answer(offer: String, ctx: Context) -> Result<(String, Handle), String> {
    let e = |e: rtc::shared::error::Error| e.to_string();
    let offered_at = Instant::now();
    let ctx = Arc::new(ctx);
    let (video_codecs, audio_codec) = codecs(&offer);
    let mut media = MediaEngine::default();
    for c in video_codecs {
        media.register_codec(c, RtpCodecKind::Video).map_err(e)?;
    }
    media.register_codec(audio_codec.clone(), RtpCodecKind::Audio).map_err(e)?;
    // the guest's sender reports kept, to play their picture and sound together
    let reports = crate::sync::Reports::default();
    let clock = Arc::new(crate::sync::Clock::new(reports.clone()));
    let state = Arc::new(State::default());
    let registry = Registry::new()
        .with(Slot::Custom(20_000), crate::sync::ReportTaker::new(reports))
        // the picture's resends held to a share of the guest's link, between the NACK
        // responder and the wire
        .with(Slot::Custom(3_500), crate::program::ResendLimit::new(state.clone()))
        // transport-wide sequence numbers on what goes out, and the guest's feedback on them read
        // (a queue building on the way, what's lost): for the probe before a move to Normal
        .with(Slot::TwccSender, rtc::interceptor::TwccSenderBuilder::new().build())
        .with(
            Slot::CongestionControl,
            rtc::interceptor::CongestionControlBuilder::new(crate::program::DelayWatch::new(state.clone())).build(),
        );
    let registry = register_default_interceptors(registry, &mut media).map_err(e)?;
    let servers = ctx
        .ice
        .iter()
        .map(|s| RTCIceServer {
            urls: s.urls.clone(),
            username: s.username.clone().unwrap_or_default(),
            credential: s.credential.clone().unwrap_or_default(),
        })
        .collect();
    let policy = if ctx.relay_only { RTCIceTransportPolicy::Relay } else { RTCIceTransportPolicy::All };
    let config = RTCConfigurationBuilder::new().with_ice_servers(servers).with_ice_transport_policy(policy).build();
    let (gathered_tx, mut gathered) = tokio::sync::mpsc::channel(1);
    let control: Arc<parking_lot::Mutex<Option<Arc<dyn DataChannel>>>> = Arc::default();
    let control_here = Arc::new(tokio::sync::Notify::new());
    let mid = Arc::new(parking_lot::Mutex::new(first_mid(&offer)));
    let handler = Handler {
        ctx: ctx.clone(),
        state: state.clone(),
        gathered: gathered_tx,
        control: control.clone(),
        control_here: control_here.clone(),
        mid: mid.clone(),
        offered_at,
        clock,
    };
    let runtime = default_runtime().ok_or("no runtime")?;
    // IPv6 too when there's a way out over it; the port this guest's slot forwards (same
    // network), else a random one
    let v6 = crate::net::ipv6_address().is_some();
    let port = crate::net::pick_port(ctx.udp_port, v6);
    let pc = PeerConnectionBuilder::new()
        .with_configuration(config)
        .with_media_engine(media)
        .with_interceptor_registry(registry)
        .with_handler(Arc::new(handler))
        .with_runtime(runtime)
        .with_udp_addrs(crate::net::bind_addresses(port, v6))
        .build()
        .await
        .map_err(e)?;
    let pc: Arc<dyn PeerConnection> = Arc::new(pc);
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
    // the program as video, sent only (the page's `recvonly` section takes it)
    let program = match &ctx.program {
        Some(feed) if crate::program::asked_for(&offer) => {
            let ssrc = random_u32() | 1;
            // a stream of its own: the browser doesn't hold the return sound back to line it up
            // with the picture (conversation follows the sound)
            let track = Arc::new(TrackLocalStaticRTP::new(MediaStreamTrack::new(
                "lightair-program".into(),
                "lightair-program".into(),
                "lightair-program".into(),
                RtpCodecKind::Video,
                vec![RTCRtpEncodingParameters {
                    rtp_coding_parameters: RTCRtpCodingParameters { ssrc: Some(ssrc), ..Default::default() },
                    codec: h264_codec("42e01f"),
                    ..Default::default()
                }],
            )));
            let init = RTCRtpTransceiverInit {
                direction: RTCRtpTransceiverDirection::Sendonly,
                streams: vec![],
                send_encodings: vec![],
            };
            let made = pc.add_transceiver_from_track(Arc::clone(&track) as Arc<dyn TrackLocal>, Some(init)).await;
            match made {
                Ok(t) => match t.sender().await {
                    Ok(Some(sender)) => Some((crate::program::Out { track, sender, ssrc }, feed.clone())),
                    _ => None,
                },
                Err(err) => {
                    tracing::info!(%err, "guests: the program can't go back as video on this call");
                    None
                }
            }
        }
        _ => None,
    };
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
    let sdp = if ctx.events.is_some() {
        // trickle: the answer now, its candidates (and the router's port) as they come
        open_router_port(&ctx, &state, port);
        pc.local_description().await.map(|d| d.sdp)
    } else {
        // the router asked to open the port while ICE gathers; every candidate in the answer
        let opening = match (&ctx.router, port) {
            (Some((mapper, router)), p) if p != 0 && !ctx.relay_only => {
                let (mapper, router) = (mapper.clone(), *router);
                Some(tokio::task::spawn_blocking(move || mapper.open(&router, p)))
            }
            _ => None,
        };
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
        pc.local_description().await.map(|d| match mapped {
            Some(m) => with_candidate(&d.sdp, &mapped_candidate(m, port)),
            None => d.sdp,
        })
    };
    let Some(sdp) = sdp else {
        let _ = pc.close().await;
        return Err("no answer was made".into());
    };
    *mid.lock() = first_mid(&sdp);
    let payload_type = sender
        .get_parameters()
        .await
        .ok()
        .and_then(|p| p.rtp_parameters.codecs.first().map(|c| c.payload_type))
        .unwrap_or(111);
    let (audio_tx, audio_rx) = tokio::sync::mpsc::channel::<Vec<f32>>(64);
    let (control_tx, control_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(send_control(control_rx, control, control_here));
    let link = Link { pc: pc.clone(), back, sender, ssrc, payload_type };
    let (s, c) = (state.clone(), ctx.clone());
    tokio::spawn(async move { run(link, audio_rx, stop_rx, s, c, port).await });
    // the program's pictures on a task of their own, never in the sound's way
    let video = program.map(|(out, feed)| {
        let (tx, rx) = tokio::sync::mpsc::channel(crate::program::QUEUED);
        state.video.store(true, Ordering::Relaxed);
        tokio::spawn(crate::program::send(out, rx, state.clone(), feed, ctx.changed.clone()));
        tx
    });
    let peer = PeerRef { state, audio: audio_tx, video, control: control_tx, pc, ctx, port };
    Ok((sdp, Handle { peer, _stop: stop_tx }))
}

/// Sends the control channel's messages in order, waiting for the channel to open.
async fn send_control(
    mut queue: tokio::sync::mpsc::UnboundedReceiver<String>,
    control: Arc<parking_lot::Mutex<Option<Arc<dyn DataChannel>>>>,
    here: Arc<tokio::sync::Notify>,
) {
    while let Some(text) = queue.recv().await {
        loop {
            let dc = control.lock().clone();
            match dc {
                Some(dc) => {
                    let _ = dc.send_text(&text).await;
                    break;
                }
                None => {
                    // until the page's channel comes (or the connection ends)
                    if tokio::time::timeout(Duration::from_secs(30), here.notified()).await.is_err() {
                        break;
                    }
                }
            }
        }
    }
}

/// What the connection's task holds.
struct Link {
    pc: Arc<dyn PeerConnection>,
    back: Arc<TrackLocalStaticSample>,
    sender: Arc<dyn RtpSender>,
    ssrc: u32,
    payload_type: u8,
}

/// The connection while it lasts: the return sound encoded and sent, the stats measured.
async fn run(
    link: Link,
    mut audio: tokio::sync::mpsc::Receiver<Vec<f32>>,
    mut stop: tokio::sync::oneshot::Receiver<()>,
    state: Arc<State>,
    ctx: Arc<Context>,
    port: u16,
) {
    let started = std::time::SystemTime::now();
    let mut encoder = opus::Encoder::new(96);
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    let mut last = Measure::default();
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
                    if link.back.sample_writer(link.ssrc, link.payload_type).write_sample(&sample).await.is_err() {
                        break;
                    }
                }
            }
            _ = tick.tick() => {
                if measure(&link, &state, &mut last).await {
                    (ctx.changed)();
                }
            }
        }
        if state.ended.load(Ordering::Relaxed) {
            break;
        }
    }
    let _ = link.pc.close().await;
    state.connected.store(false, Ordering::Relaxed);
    state.ended.store(true, Ordering::Relaxed);
    let mapped = state.mapped.lock().take().is_some();
    if mapped && let Some((mapper, _)) = &ctx.router {
        mapper.close(port);
    }
    if let Some(file) = &ctx.log {
        log_call(file, &ctx, &state, mapped, started);
    }
    (ctx.changed)();
}

/// One call in the local log of routes (kept on this computer, never sent): when, how long it
/// took to connect, the route, its round trip, or that it never connected.
fn log_call(file: &std::path::Path, ctx: &Context, state: &State, mapped: bool, started: std::time::SystemTime) {
    use std::io::Write;
    let stats = *state.stats.lock();
    let after = *state.connected_after.lock();
    let ms = |t: std::time::SystemTime| t.duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
    let line = json!({
        "at": ms(started),
        "ended": ms(std::time::SystemTime::now()),
        "guest": ctx.key,
        "outcome": if after.is_some() { "connected" } else { "failed" },
        "why": if after.is_some() { Value::Null } else { json!("no path between the guest and this computer") },
        "connectMs": after.map(|d| d.as_millis() as u64),
        "route": stats.route.label(),
        "routerPort": mapped,
        "relayOnly": ctx.relay_only,
        "rttMs": stats.rtt_ms,
        "codec": stats.codec,
    });
    let wrote = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)
        .and_then(|mut f| writeln!(f, "{line}"));
    if let Err(e) = wrote {
        tracing::debug!(%e, "guests: the route log wasn't written");
    }
}

/// The counters at the last measure.
#[derive(Default)]
struct Measure {
    at: Option<Instant>,
    bytes: u64,
    received: u64,
    lost: i64,
    pictures: u64,
}

/// Measures the connection (every 2 s): what comes in, what's lost, the picture's rate, the
/// round trip and the route. Whether something worth showing changed (a steady connection
/// changes nothing, so the app redraws nothing).
async fn measure(link: &Link, state: &State, last: &mut Measure) -> bool {
    let now = Instant::now();
    let report = link.pc.get_stats(now, StatsSelector::None).await;
    let rtt = report
        .candidate_pairs()
        .filter(|p| p.nominated && p.current_round_trip_time > 0.0)
        .map(|p| p.current_round_trip_time)
        .fold(0.0f64, f64::max);
    let (mut bytes, mut received, mut lost) = (0u64, 0u64, 0i64);
    for s in report.inbound_rtp_streams() {
        bytes += s.bytes_received;
        received += s.received_rtp_stream_stats.packets_received;
        lost += s.received_rtp_stream_stats.packets_lost;
    }
    let pictures = state.pictures.load(Ordering::Relaxed);
    let mut stats = *state.stats.lock();
    let was = stats;
    if let Some(at) = last.at {
        let secs = now.duration_since(at).as_secs_f64().max(0.001);
        stats.kbps_in = ((bytes.saturating_sub(last.bytes)) as f64 * 8.0 / 1000.0 / secs) as u32;
        let got = received.saturating_sub(last.received) as f64;
        let missed = (lost - last.lost).max(0) as f64;
        stats.loss = if got + missed > 0.0 { (missed / (got + missed)) as f32 } else { 0.0 };
        stats.fps = ((pictures.saturating_sub(last.pictures)) as f64 / secs) as f32;
    }
    *last = Measure { at: Some(now), bytes, received, lost, pictures };
    let size = state.size.load(Ordering::Relaxed);
    (stats.width, stats.height) = (size >> 16, size & 0xffff);
    if pictures > 0 {
        stats.codec = if state.vp8.load(Ordering::Relaxed) { "VP8" } else { "H264" };
    }
    // the round trip: only a change worth showing (5 ms or a fifth)
    let us = (rtt * 1e6) as u32;
    let was_us = state.rtt_us.load(Ordering::Relaxed);
    if us != was_us && (was_us == 0 || us.abs_diff(was_us) >= 5_000.max(was_us / 5)) {
        state.rtt_us.store(us, Ordering::Relaxed);
    }
    stats.rtt_ms = state.rtt_us.load(Ordering::Relaxed).div_ceil(1000);
    if us > 0 {
        let ms = us.div_ceil(1000);
        let best = state.best_rtt_ms.load(Ordering::Relaxed);
        if best == 0 || ms < best {
            state.best_rtt_ms.store(ms, Ordering::Relaxed);
        }
    }
    if state.connected.load(Ordering::Relaxed) {
        let mapped = state.mapped.lock().is_some();
        let route = route_of(&link.sender, mapped).await;
        state.route.store(route as u8, Ordering::Relaxed);
        stats.route = route;
    }
    *state.stats.lock() = stats;
    // worth a redraw: the route, the size, the round trip as filtered, or a clear change in
    // rate or loss
    stats.route != was.route
        || (stats.width, stats.height) != (was.width, was.height)
        || stats.rtt_ms != was.rtt_ms
        || stats.kbps_in.abs_diff(was.kbps_in) > (was.kbps_in / 5).max(50)
        || (stats.loss - was.loss).abs() > 0.01
        || (stats.fps - was.fps).abs() > 2.0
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

async fn receive_video(
    track: Arc<dyn TrackRemote>,
    ctx: Arc<Context>,
    state: Arc<State>,
    clock: Arc<crate::sync::Clock>,
) {
    let ssrc = track.ssrcs().await.first().copied().unwrap_or(0);
    let is_vp8 = track.codec(ssrc).await.is_some_and(|c| c.mime_type.eq_ignore_ascii_case(MIME_TYPE_VP8));
    let mut pictures = Assembler { vp8: is_vp8, ..Assembler::default() };
    let vp8 = if is_vp8 { crate::vp8::decoder(ctx.key.clone(), ctx.sink.clone()) } else { None };
    state.vp8.store(is_vp8, Ordering::Relaxed);
    // pictures handed on when they're due (with the sound captured with them), by a task of
    // their own
    let (due_tx, due_rx) = tokio::sync::mpsc::channel(PLAYOUT_MOST);
    let dropped = Arc::new(AtomicBool::new(false));
    let lead = if is_vp8 { crate::sync::DECODE_LEAD_VP8 } else { crate::sync::DECODE_LEAD };
    tokio::spawn(play_out(due_rx, ctx.clone(), vp8, lead, dropped.clone()));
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
        // a picture the decoder or the playout couldn't take: a keyframe again
        if dropped.swap(false, Ordering::Relaxed) {
            keyframe_seen = false;
        }
        pictures.push(
            packet,
            now,
            &mut |unit, pts, key| {
                keyframe_seen |= key;
                state.pictures.fetch_add(1, Ordering::Relaxed);
                if key && let Some((w, h)) = if is_vp8 { crate::vp8::size(unit) } else { crate::sps::size(unit) } {
                    state.size.store((w.min(0xffff) << 16) | h.min(0xffff), Ordering::Relaxed);
                }
                let due = clock.picture(ssrc, pts as u32, now);
                state.playout_ms.store(clock.delay().as_millis() as u32, Ordering::Relaxed);
                if due_tx.try_send((due, unit.to_vec(), pts)).is_err() {
                    keyframe_seen = false;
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

/// Pictures waiting to be shown at most (about two seconds).
const PLAYOUT_MOST: usize = 60;

/// Hands each picture on when it's due (`lead` early, for decoding): to the app (H.264) or to
/// the VP8 decoder. A picture with no time yet (the guest's clock isn't known) goes at once.
async fn play_out(
    mut pictures: tokio::sync::mpsc::Receiver<(Option<Instant>, Vec<u8>, u64)>,
    ctx: Arc<Context>,
    vp8: Option<std::sync::mpsc::SyncSender<crate::vp8::Frame>>,
    lead: Duration,
    dropped: Arc<AtomicBool>,
) {
    while let Some((due, unit, pts)) = pictures.recv().await {
        if let Some(due) = due {
            let now = Instant::now();
            let at = due.checked_sub(lead).unwrap_or(due);
            if at > now {
                // never longer than the most the delay can be (a clock gone wrong)
                let wait = (at - now).min(crate::sync::MOST_DELAY + Duration::from_millis(100));
                tokio::time::sleep(wait).await;
            }
        }
        match &vp8 {
            // dropped if the decoder is behind (a keyframe is asked for then)
            Some(d) => {
                if d.try_send((unit, pts)).is_err() {
                    dropped.store(true, Ordering::Relaxed);
                }
            }
            None => ctx.sink.video(&ctx.key, &unit, pts),
        }
    }
}

/// No sound from a guest for this long (their link stalled, or they went): what they were saying
/// is faded out rather than cut.
const SOUND_STALL: Duration = Duration::from_millis(250);
/// The fade's length.
const FADE_FRAMES: usize = 720; // 15 ms at 48 kHz

async fn receive_audio(track: Arc<dyn TrackRemote>, ctx: Arc<Context>, clock: Arc<crate::sync::Clock>) {
    let Some(mut decoder) = opus::Decoder::new() else {
        tracing::warn!("guests: no Opus decoder");
        return;
    };
    let ssrc = track.ssrcs().await.first().copied().unwrap_or(0);
    let mut last: Option<u16> = None;
    // whether sound is going out (a fade is owed when it stops), and when its next block falls
    let mut sounding = false;
    let mut next_at: Option<Instant> = None;
    loop {
        let event = match tokio::time::timeout(SOUND_STALL, track.poll()).await {
            Ok(Some(e)) => e,
            Ok(None) => break,
            Err(_) => {
                if std::mem::replace(&mut sounding, false) {
                    fade_out(&mut decoder, &ctx, next_at);
                }
                continue;
            }
        };
        let TrackRemoteEvent::OnRtpPacket(packet) = event else {
            if matches!(event, TrackRemoteEvent::OnEnded) {
                break;
            }
            continue;
        };
        // when this packet's sound is to be played, on the guest's clock mapped here
        let at = clock.sound(ssrc, packet.header.timestamp, Instant::now());
        let seq = packet.header.sequence_number;
        if let Some(l) = last {
            let ahead = seq.wrapping_sub(l);
            if ahead == 0 || ahead > 0x8000 {
                // late or repeated: already concealed
                continue;
            }
            // a few packets lost: concealed, 20 ms each, played where they would have been
            let missing = ahead.min(6);
            for k in 1..missing {
                let pcm = decoder.decode(None, opus::FRAME);
                if !pcm.is_empty() {
                    let back = Duration::from_millis(20 * u64::from(missing - k));
                    let at = at.and_then(|a| a.checked_sub(back));
                    ctx.sink.audio_at(&ctx.key, pcm, 2, opus::RATE, at);
                }
            }
        }
        last = Some(seq);
        let pcm = decoder.decode(Some(&packet.payload), opus::FRAME);
        if !pcm.is_empty() {
            ctx.sink.audio_at(&ctx.key, pcm, 2, opus::RATE, at);
            sounding = true;
            next_at = at.map(|a| a + Duration::from_millis(20));
        }
    }
    // they went (left, sent away, the connection ended): mid-word, faded rather than cut
    if sounding {
        fade_out(&mut decoder, &ctx, next_at);
    }
}

/// The guest's sound carried on for one block past its last (the decoder's own continuation) and
/// faded to silence over [`FADE_FRAMES`], so stopping mid-word doesn't click.
fn fade_out(decoder: &mut opus::Decoder, ctx: &Context, at: Option<Instant>) {
    let mut pcm = decoder.decode(None, opus::FRAME).to_vec();
    if pcm.is_empty() {
        return;
    }
    for (i, frame) in pcm.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        let gain = if i < FADE_FRAMES { 1.0 - i as f32 / FADE_FRAMES as f32 } else { 0.0 };
        frame[0] *= gain;
        frame[1] *= gain;
    }
    ctx.sink.audio_at(&ctx.key, &pcm, 2, opus::RATE, at);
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

pub(crate) fn random_u32() -> u32 {
    let mut b = [0u8; 4];
    let _ = getrandom::fill(&mut b);
    u32::from_le_bytes(b)
}

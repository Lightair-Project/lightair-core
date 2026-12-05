//! RTSP played from a server run in the test: over TCP with the RTP packets interleaved, the
//! SDP's description of each medium, H.264 and HEVC in every packetisation, AAC with several
//! access units to a packet, Digest authentication, and sound lined up with pictures by the
//! server's reports.

use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;
use std::time::Duration;

use lightair_encode::audio_config::aac_specific_config;
use lightair_media::packet::{Codec, TrackKind};
use lightair_media::{Demuxer, Packet};
use sha2::Digest;

use super::kit::*;
use crate::support::bits::{H264Sps, Vui, h264_pps, hevc_main10_sps, hevc_pps, hevc_vps};

// ------------------------------------------------------------------------------------ text

fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            out.push(if i <= c.len() { T[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[derive(Clone, Copy, PartialEq)]
pub enum Algorithm {
    Md5,
    Sha256,
}

impl Algorithm {
    fn name(self) -> &'static str {
        match self {
            Algorithm::Md5 => "MD5",
            Algorithm::Sha256 => "SHA-256",
        }
    }

    fn hash(self, s: &str) -> String {
        match self {
            Algorithm::Md5 => hex(&md5::Md5::digest(s.as_bytes())),
            Algorithm::Sha256 => hex(&sha2::Sha256::digest(s.as_bytes())),
        }
    }
}

/// The values of a `Digest` Authorization header.
fn digest_fields(header: &str) -> Vec<(String, String)> {
    header
        .trim_start_matches("Digest")
        .split(',')
        .filter_map(|kv| {
            let (k, v) = kv.split_once('=')?;
            Some((k.trim().to_ascii_lowercase(), v.trim().trim_matches('"').to_string()))
        })
        .collect()
}

// ---------------------------------------------------------------------------------- the server

/// Who may play, and how the server asks.
#[derive(Clone)]
pub struct Login {
    pub user: &'static str,
    pub password: &'static str,
    pub algorithm: Algorithm,
}

#[derive(Clone)]
pub struct Config {
    pub sdp: String,
    pub login: Option<Login>,
    /// The `rtptime` of each medium at the instant playing starts, for `RTP-Info`.
    pub rtp_info: Vec<(&'static str, u32)>,
}

/// The interleaved channels the client set up, by medium.
#[derive(Default, Clone, Copy)]
pub struct Setup {
    pub video: Option<u8>,
    pub audio: Option<u8>,
}

#[derive(Debug, PartialEq)]
pub enum Event {
    Request(String),
}

struct Request {
    method: String,
    url: String,
    headers: Vec<(String, String)>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

enum Item {
    Request(Request),
    Frame,
}

pub struct Conn {
    tcp: TcpStream,
    buf: Vec<u8>,
    quit: Arc<AtomicBool>,
    events: Sender<Event>,
}

impl Conn {
    fn fill(&mut self) -> io::Result<()> {
        let mut tmp = [0u8; 4096];
        loop {
            if self.quit.load(Ordering::SeqCst) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "the test is over"));
            }
            match self.tcp.read(&mut tmp) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => {
                    self.buf.extend_from_slice(&tmp[..n]);
                    return Ok(());
                }
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {}
                Err(e) => return Err(e),
            }
        }
    }

    fn next(&mut self) -> io::Result<Item> {
        loop {
            if self.buf.first() == Some(&b'$') {
                if self.buf.len() >= 4 {
                    let len = u16::from_be_bytes([self.buf[2], self.buf[3]]) as usize;
                    if self.buf.len() >= 4 + len {
                        self.buf.drain(..4 + len);
                        return Ok(Item::Frame);
                    }
                }
            } else if let Some(end) = self.buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&self.buf[..end]).into_owned();
                self.buf.drain(..end + 4);
                let mut lines = head.lines();
                let mut first = lines.next().unwrap_or("").split(' ');
                let (method, url) = (first.next().unwrap_or("").to_string(), first.next().unwrap_or("").to_string());
                let headers = lines
                    .filter_map(|l| l.split_once(':').map(|(k, v)| (k.trim().to_string(), v.trim().to_string())))
                    .collect();
                let _ = self.events.send(Event::Request(method.clone()));
                return Ok(Item::Request(Request { method, url, headers }));
            }
            self.fill()?;
        }
    }

    fn reply(&mut self, cseq: &str, status: &str, headers: &[(&str, String)], body: &str) -> io::Result<()> {
        let mut out = format!("RTSP/1.0 {status}\r\nCSeq: {cseq}\r\n");
        for (k, v) in headers {
            out += &format!("{k}: {v}\r\n");
        }
        if !body.is_empty() {
            out += &format!("Content-Length: {}\r\n", body.len());
        }
        out += "\r\n";
        out += body;
        self.tcp.write_all(out.as_bytes())
    }

    /// An interleaved frame: RTP on the medium's channel, RTCP on the next.
    pub fn frame(&mut self, channel: u8, data: &[u8]) -> io::Result<()> {
        let mut out = vec![b'$', channel];
        out.extend_from_slice(&(data.len() as u16).to_be_bytes());
        out.extend_from_slice(data);
        self.tcp.write_all(&out)
    }

    /// A sender report (RFC 3550 §6.4.1) saying `rtp` is the instant `ntp_secs` seconds after 1900.
    pub fn sender_report(&mut self, rtp_channel: u8, ssrc: u32, ntp_secs: u32, rtp: u32) -> io::Result<()> {
        let mut p = vec![0x80, 200, 0, 6];
        p.extend_from_slice(&ssrc.to_be_bytes());
        p.extend_from_slice(&ntp_secs.to_be_bytes());
        p.extend_from_slice(&0u32.to_be_bytes());
        p.extend_from_slice(&rtp.to_be_bytes());
        p.extend_from_slice(&[0; 8]);
        self.frame(rtp_channel + 1, &p)
    }
}

pub struct RtspServer {
    pub port: u16,
    pub events: Receiver<Event>,
    quit: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

const NONCE: &str = "dcd98b7102dd2f0e8b11d0f600bfb0c093";
const REALM: &str = "lightair-test";

impl RtspServer {
    /// `script(n, conn, setup)` runs after the nth connection's `PLAY` and sends the RTP; the
    /// connection then goes on answering requests until the client leaves.
    pub fn start(
        cfg: Config,
        mut script: impl FnMut(usize, &mut Conn, Setup) -> io::Result<()> + Send + 'static,
    ) -> RtspServer {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
        listener.set_nonblocking(true).expect("non-blocking");
        let port = listener.local_addr().expect("address").port();
        let (events_tx, events) = mpsc::channel();
        let quit = Arc::new(AtomicBool::new(false));
        let q = quit.clone();
        let thread = std::thread::spawn(move || {
            let mut n = 0;
            while !q.load(Ordering::SeqCst) {
                let tcp = match listener.accept() {
                    Ok((t, _)) => t,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(_) => break,
                };
                tcp.set_nonblocking(false).expect("blocking");
                tcp.set_read_timeout(Some(Duration::from_millis(20))).expect("timeout");
                let mut conn = Conn { tcp, buf: vec![], quit: q.clone(), events: events_tx.clone() };
                let _ = serve(&mut conn, port, &cfg, n, &mut script);
                n += 1;
            }
        });
        RtspServer { port, events, quit, thread: Some(thread) }
    }

    pub fn url(&self, userinfo: &str) -> String {
        format!("rtsp://{userinfo}127.0.0.1:{}/cam", self.port)
    }
}

impl Drop for RtspServer {
    fn drop(&mut self) {
        self.quit.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Whether the request carries a valid Digest answer for the login.
fn authorized(r: &Request, login: &Login) -> bool {
    let Some(h) = r.header("Authorization") else { return false };
    let f = digest_fields(h);
    let get = |k: &str| f.iter().find(|(a, _)| a == k).map(|(_, v)| v.as_str()).unwrap_or("");
    let alg = login.algorithm;
    let ha1 = alg.hash(&format!("{}:{REALM}:{}", login.user, login.password));
    let ha2 = alg.hash(&format!("{}:{}", r.method, get("uri")));
    let expected = if get("qop") == "auth" {
        alg.hash(&format!("{ha1}:{NONCE}:{}:{}:auth:{ha2}", get("nc"), get("cnonce")))
    } else {
        alg.hash(&format!("{ha1}:{NONCE}:{ha2}"))
    };
    get("username") == login.user && get("nonce") == NONCE && get("response") == expected
}

fn serve(
    c: &mut Conn,
    port: u16,
    cfg: &Config,
    n: usize,
    script: &mut impl FnMut(usize, &mut Conn, Setup) -> io::Result<()>,
) -> io::Result<()> {
    let base = format!("rtsp://127.0.0.1:{port}/cam/");
    let mut setup = Setup::default();
    let mut played = false;
    loop {
        let Item::Request(r) = c.next()? else { continue };
        let cseq = r.header("CSeq").unwrap_or("0").to_string();
        if let Some(login) = &cfg.login
            && !authorized(&r, login)
        {
            let challenge = format!(
                "Digest realm=\"{REALM}\", nonce=\"{NONCE}\", qop=\"auth\", algorithm={}",
                login.algorithm.name()
            );
            c.reply(&cseq, "401 Unauthorized", &[("WWW-Authenticate", challenge)], "")?;
            continue;
        }
        match r.method.as_str() {
            "OPTIONS" => c.reply(
                &cseq,
                "200 OK",
                &[("Public", "OPTIONS, DESCRIBE, SETUP, PLAY, GET_PARAMETER, TEARDOWN".into())],
                "",
            )?,
            "DESCRIBE" => c.reply(
                &cseq,
                "200 OK",
                &[("Content-Base", base.clone()), ("Content-Type", "application/sdp".into())],
                &cfg.sdp,
            )?,
            "SETUP" => {
                let transport = r.header("Transport").unwrap_or("");
                let channel: u8 = transport
                    .split("interleaved=")
                    .nth(1)
                    .and_then(|v| v.split(['-', ';']).next())
                    .and_then(|v| v.parse().ok())
                    .expect("an interleaved transport");
                if r.url.ends_with("/video") {
                    setup.video = Some(channel);
                } else if r.url.ends_with("/audio") {
                    setup.audio = Some(channel);
                }
                c.reply(
                    &cseq,
                    "200 OK",
                    &[
                        ("Transport", format!("RTP/AVP/TCP;unicast;interleaved={}-{}", channel, channel + 1)),
                        ("Session", "A1B2C3D4;timeout=60".into()),
                    ],
                    "",
                )?;
            }
            "PLAY" => {
                let mut h = vec![("Session", "A1B2C3D4".to_string()), ("Range", "npt=0.000-".to_string())];
                if !cfg.rtp_info.is_empty() {
                    let info: Vec<String> =
                        cfg.rtp_info.iter().map(|(m, t)| format!("url={base}{m};seq=0;rtptime={t}")).collect();
                    h.push(("RTP-Info", info.join(",")));
                }
                c.reply(&cseq, "200 OK", &h, "")?;
                if !played {
                    played = true;
                    script(n, c, setup)?;
                }
            }
            _ => c.reply(&cseq, "200 OK", &[], "")?,
        }
    }
}

// -------------------------------------------------------------------------------- RTP, written

pub struct Rtp {
    seq: u16,
    ssrc: u32,
    pt: u8,
}

impl Rtp {
    pub fn new(ssrc: u32, pt: u8) -> Rtp {
        Rtp { seq: 1000, ssrc, pt }
    }

    pub fn packet(&mut self, ts: u32, marker: bool, payload: &[u8]) -> Vec<u8> {
        let mut p = vec![0x80, (marker as u8) << 7 | self.pt, (self.seq >> 8) as u8, self.seq as u8];
        self.seq = self.seq.wrapping_add(1);
        p.extend_from_slice(&ts.to_be_bytes());
        p.extend_from_slice(&self.ssrc.to_be_bytes());
        p.extend_from_slice(payload);
        p
    }
}

/// How one picture's NAL units go into RTP packets.
#[derive(Clone, Copy)]
pub enum Pack {
    /// Each NAL unit in a packet of its own.
    Single,
    /// All of them in one aggregation packet (STAP-A, HEVC's AP).
    Aggregate,
    /// The one NAL unit cut into fragments of this many bytes (FU-A, HEVC's FU).
    Fragments(usize),
}

pub fn h264_packets(rtp: &mut Rtp, ts: u32, nals: &[Vec<u8>], how: Pack) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    match how {
        Pack::Single => {
            for (i, n) in nals.iter().enumerate() {
                out.push(rtp.packet(ts, i + 1 == nals.len(), n));
            }
        }
        Pack::Aggregate => {
            let mut p = vec![0x78];
            for n in nals {
                p.extend_from_slice(&(n.len() as u16).to_be_bytes());
                p.extend_from_slice(n);
            }
            out.push(rtp.packet(ts, true, &p));
        }
        Pack::Fragments(size) => {
            let n = &nals[0];
            let chunks: Vec<&[u8]> = n[1..].chunks(size).collect();
            for (i, c) in chunks.iter().enumerate() {
                let s = if i == 0 { 0x80 } else { 0 } | if i + 1 == chunks.len() { 0x40 } else { 0 };
                let mut p = vec![(n[0] & 0xE0) | 28, s | (n[0] & 0x1F)];
                p.extend_from_slice(c);
                out.push(rtp.packet(ts, i + 1 == chunks.len(), &p));
            }
        }
    }
    out
}

pub fn hevc_packets(rtp: &mut Rtp, ts: u32, nals: &[Vec<u8>], how: Pack) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    match how {
        Pack::Single => {
            for (i, n) in nals.iter().enumerate() {
                out.push(rtp.packet(ts, i + 1 == nals.len(), n));
            }
        }
        Pack::Aggregate => {
            let mut p = vec![48 << 1, 1];
            for n in nals {
                p.extend_from_slice(&(n.len() as u16).to_be_bytes());
                p.extend_from_slice(n);
            }
            out.push(rtp.packet(ts, true, &p));
        }
        Pack::Fragments(size) => {
            let n = &nals[0];
            let ty = (n[0] >> 1) & 0x3f;
            let chunks: Vec<&[u8]> = n[2..].chunks(size).collect();
            for (i, c) in chunks.iter().enumerate() {
                let s = if i == 0 { 0x80 } else { 0 } | if i + 1 == chunks.len() { 0x40 } else { 0 };
                let mut p = vec![(n[0] & 0x81) | (49 << 1), n[1], s | ty];
                p.extend_from_slice(c);
                out.push(rtp.packet(ts, i + 1 == chunks.len(), &p));
            }
        }
    }
    out
}

/// An RFC 3640 packet (AAC-hbr: 13-bit sizes, 3-bit indices) holding these access units.
pub fn aac_packet(rtp: &mut Rtp, ts: u32, frames: &[Vec<u8>]) -> Vec<u8> {
    let mut p = ((frames.len() * 16) as u16).to_be_bytes().to_vec();
    for f in frames {
        p.extend_from_slice(&((f.len() as u16) << 3).to_be_bytes());
    }
    for f in frames {
        p.extend_from_slice(f);
    }
    rtp.packet(ts, true, &p)
}

// ------------------------------------------------------------------------------------- the SDP

fn sps_with(reorder: u32) -> Vec<u8> {
    H264Sps {
        vui: Some(Vui { timing: Some((1, 50)), colour: Some((1, 1, 1)), reorder: Some(reorder), ..Vui::default() }),
        ..H264Sps::high_1080p()
    }
    .nal()
}

fn sdp_video_h264(sprop: Option<(&[u8], &[u8])>) -> String {
    let sets = sprop.map(|(s, p)| format!(";sprop-parameter-sets={},{}", base64(s), base64(p))).unwrap_or_default();
    format!(
        "m=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\na=fmtp:96 packetization-mode=1{sets}\r\na=control:video\r\n"
    )
}

fn sdp_audio_aac() -> String {
    format!(
        "m=audio 0 RTP/AVP 97\r\na=rtpmap:97 MPEG4-GENERIC/44100/2\r\na=fmtp:97 streamtype=5;profile-level-id=1;mode=AAC-hbr;sizelength=13;indexlength=3;indexdeltalength=3;config={}\r\na=control:audio\r\n",
        hex(&aac_specific_config(44100, 2))
    )
}

fn sdp(media: &[String]) -> String {
    format!("v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=test\r\nt=0 0\r\na=control:*\r\n{}", media.concat())
}

// ----------------------------------------------------------------------------------- helpers

/// A NAL unit: its header byte(s), a tag, and `size` bytes of filler.
fn nal(header: &[u8], tag: u8, size: usize) -> Vec<u8> {
    let mut n = header.to_vec();
    n.push(tag);
    n.extend((0..size).map(|i| (i * 13 + tag as usize) as u8));
    n
}

/// A picture's NAL units as an access unit the way the input hands it out.
fn length_prefixed(nals: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    for n in nals {
        out.extend_from_slice(&(n.len() as u32).to_be_bytes());
        out.extend_from_slice(n);
    }
    out
}

fn ns(d: &dyn Demuxer, p: &Packet) -> i64 {
    d.tracks()[p.track].timebase.to_ns(p.pts)
}

fn of(d: &dyn Demuxer, packets: &[Packet], kind: TrackKind) -> Vec<Packet> {
    packets.iter().filter(|p| d.tracks()[p.track].kind == kind).cloned().collect()
}

fn open(url: &str, g: &Guard) -> lightair_media::Result<Box<dyn Demuxer>> {
    lightair_media::net::open_with(url, g.stop())
}

const MS: i64 = 1_000_000;

/// Pictures sent as (key frame, NAL units, packing).
fn pictures() -> Vec<(bool, Vec<Vec<u8>>, Pack)> {
    (0..12)
        .map(|k| {
            let key = k % 6 == 0;
            let slice_hdr = if key { 0x65 } else { 0x41 };
            match k % 3 {
                // a key frame cut into fragments, the others as a single NAL unit
                0 => (key, vec![nal(&[slice_hdr], k as u8, 3000)], Pack::Fragments(1100)),
                // an SEI NAL unit and the slice in one aggregation packet
                1 => (key, vec![nal(&[0x06], 0xA0 + k as u8, 6), nal(&[slice_hdr], k as u8, 50)], Pack::Aggregate),
                _ => (key, vec![nal(&[slice_hdr], k as u8, 200)], Pack::Single),
            }
        })
        .collect()
}

fn aac_frames() -> Vec<Vec<u8>> {
    (0..24u8).map(|j| (0..100 + j as usize).map(|i| (i as u8) ^ j).collect()).collect()
}

#[test]
fn h264_and_aac_are_put_together_from_every_packetisation_on_one_clock() {
    let g = Guard::new();
    let (sps, pps) = (sps_with(0), h264_pps());
    let (vbase, abase) = (1_000_000u32, 5_000_000u32);
    let cfg = Config {
        sdp: sdp(&[sdp_video_h264(Some((&sps, &pps))), sdp_audio_aac()]),
        login: None,
        rtp_info: vec![("video", vbase), ("audio", abase)],
    };
    let pics = pictures();
    let frames = aac_frames();
    let (p2, f2) = (pics.clone(), frames.clone());
    let server = RtspServer::start(cfg, move |_, c, s| {
        let (mut v, mut a) = (Rtp::new(0x1111, 96), Rtp::new(0x2222, 97));
        let (vch, ach) = (s.video.expect("video set up"), s.audio.expect("audio set up"));
        // the sound starts 200 ms after the pictures; two access units to a packet
        let audio_at = |j: usize| abase + 8820 + (j * 1024) as u32;
        for (k, (_, nals, how)) in p2.iter().enumerate() {
            // (the sound of a pair first: the input has sound and pictures to line up when the
            // first picture is whole)
            let j = k * 2;
            c.frame(ach, &aac_packet(&mut a, audio_at(j), &f2[j..j + 2]))?;
            for pkt in h264_packets(&mut v, vbase + k as u32 * 3600, nals, *how) {
                c.frame(vch, &pkt)?;
            }
        }
        loop {
            if let Err(e) = c.next() {
                return if e.kind() == io::ErrorKind::Interrupted || e.kind() == io::ErrorKind::UnexpectedEof {
                    Ok(())
                } else {
                    Err(e)
                };
            }
        }
    });
    let mut d = open(&server.url(""), &g).expect("the input opens");

    let tracks: Vec<_> = d.tracks().iter().map(|t| (t.kind, t.codec.clone())).collect();
    assert_eq!(tracks, [(TrackKind::Video, Codec::H264), (TrackKind::Audio, Codec::Aac)]);
    let cfg = lightair_media::headers::h264::parse_avcc(&d.tracks()[0].config)
        .expect("an avcC from the SDP's parameter sets");
    assert_eq!(cfg.sps[0][..], sps[..]);
    assert_eq!(cfg.pps[0][..], pps[..]);
    assert_eq!(d.tracks()[0].video.as_ref().map(|v| (v.width, v.height)), Some((1920, 1080)));
    let a = d.tracks()[1].audio.as_ref().expect("audio");
    assert_eq!((a.rate, a.channels), (44100, 2));

    let got = read_until(&mut *d, |p| {
        let v = p.iter().filter(|x| x.track == 0).count();
        v >= pics.len() && p.len() - v >= frames.len()
    });
    let video = of(&*d, &got, TrackKind::Video);
    let audio = of(&*d, &got, TrackKind::Audio);
    assert_eq!(video.len(), pics.len());
    assert_eq!(audio.len(), frames.len());
    let t0 = ns(&*d, &video[0]);
    for (k, (p, (key, nals, _))) in video.iter().zip(&pics).enumerate() {
        assert_eq!(&p.data[..], &length_prefixed(nals)[..], "picture {k}: its NAL units, put back together");
        assert_eq!(p.keyframe, *key, "picture {k}: key frame");
        assert_eq!(ns(&*d, p) - t0, k as i64 * 40 * MS, "picture {k}: time");
    }
    for (j, (p, f)) in audio.iter().zip(&frames).enumerate() {
        assert_eq!(&p.data[..], &f[..], "AAC frame {j}");
        // 200 ms after the first picture, a frame (1024 samples at 44.1 kHz) apart
        let want = 200 * MS + (j as i64 * 1024 * 1_000_000_000) / 44100;
        let off = ns(&*d, p) - t0 - want;
        assert!(off.abs() < 50_000, "AAC frame {j}: {off} ns from where it belongs");
    }
    // leaving says so to the server
    drop(d);
    while server.events.recv_timeout(Duration::from_secs(10)).expect("the server saw the client leave")
        != Event::Request("TEARDOWN".into())
    {}
}

#[test]
fn pictures_decoded_out_of_order_get_decode_times_from_the_streams_reorder_depth() {
    let g = Guard::new();
    // parameter sets in band only (the SDP has none), and a stream with one B-frame between
    // anchors: I0 P2 B1 P4 B3 P6 B5 in decode order
    let (sps, pps) = (sps_with(1), h264_pps());
    let cfg = Config { sdp: sdp(&[sdp_video_h264(None)]), login: None, rtp_info: vec![] };
    let order = [0u32, 2, 1, 4, 3, 6, 5, 8, 7, 10];
    let (s2, p2) = (sps.clone(), pps.clone());
    let server = RtspServer::start(cfg, move |_, c, s| {
        let mut v = Rtp::new(0x1111, 96);
        let ch = s.video.expect("video");
        for (k, frame) in order.iter().enumerate() {
            let ts = 7_000 + frame * 3600;
            let slice = nal(&[if k == 0 { 0x65 } else { 0x41 }], k as u8, 30);
            let nals = if k == 0 { vec![s2.clone(), p2.clone(), slice] } else { vec![slice] };
            let how = if k == 0 { Pack::Aggregate } else { Pack::Single };
            for pkt in h264_packets(&mut v, ts, &nals, how) {
                c.frame(ch, &pkt)?;
            }
        }
        loop {
            if c.next().is_err() {
                return Ok(());
            }
        }
    });
    let mut d = open(&server.url(""), &g).expect("the input opens");
    let cfg = lightair_media::headers::h264::parse_avcc(&d.tracks()[0].config)
        .expect("an avcC from the stream's own parameter sets");
    assert_eq!((cfg.sps[0][..].to_vec(), cfg.pps[0][..].to_vec()), (sps, pps));
    let got = read_until(&mut *d, |p| p.len() >= order.len());
    let pts: Vec<i64> = got.iter().map(|p| p.pts).collect();
    let dts: Vec<i64> = got.iter().map(|p| p.dts).collect();
    for k in 0..order.len() {
        assert_eq!(pts[k] - pts[0], (order[k] as i64 - order[0] as i64) * 3600, "picture {k}: presentation time");
        assert!(dts[k] <= pts[k], "picture {k} decodes after it shows: dts {} pts {}", dts[k], pts[k]);
        if k > 0 {
            assert!(dts[k] > dts[k - 1], "decode times rise: {dts:?}");
        }
    }
    // with one picture of reordering, each picture decodes when the one before it in
    // presentation order shows
    let mut sorted = pts.clone();
    sorted.sort_unstable();
    for k in 1..order.len() {
        assert_eq!(dts[k], sorted[k - 1], "picture {k}: decode time");
    }
}

#[test]
fn hevc_is_put_together_from_aggregation_and_fragmentation_units() {
    let g = Guard::new();
    let sps = hevc_main10_sps(Vui { timing: Some((1, 50)), ..Vui::default() }, 0);
    let (vps, pps) = (hevc_vps(), hevc_pps());
    let sdp_video = format!(
        "m=video 0 RTP/AVP 98\r\na=rtpmap:98 H265/90000\r\na=fmtp:98 sprop-vps={};sprop-sps={};sprop-pps={}\r\na=control:video\r\n",
        base64(&vps),
        base64(&sps),
        base64(&pps)
    );
    let cfg = Config { sdp: sdp(&[sdp_video]), login: None, rtp_info: vec![] };
    // an IDR (type 19) in fragments, a prefix SEI (39) and a trailing picture (1) in one
    // aggregation packet, a picture in a packet of its own
    let pictures: Vec<(bool, Vec<Vec<u8>>, Pack)> = vec![
        (true, vec![nal(&[19 << 1, 1], 0, 2500)], Pack::Fragments(900)),
        (false, vec![nal(&[39 << 1, 1], 0x77, 8), nal(&[1 << 1, 1], 1, 60)], Pack::Aggregate),
        (false, vec![nal(&[1 << 1, 1], 2, 300)], Pack::Single),
    ];
    let p2 = pictures.clone();
    let server = RtspServer::start(cfg, move |_, c, s| {
        let mut v = Rtp::new(0x3333, 98);
        for (k, (_, nals, how)) in p2.iter().enumerate() {
            for pkt in hevc_packets(&mut v, 9000 + k as u32 * 3600, nals, *how) {
                c.frame(s.video.expect("video"), &pkt)?;
            }
        }
        loop {
            if c.next().is_err() {
                return Ok(());
            }
        }
    });
    let mut d = open(&server.url(""), &g).expect("the input opens");
    assert_eq!(d.tracks()[0].codec, Codec::Hevc);
    let hvcc = lightair_media::headers::hevc::parse_hvcc(&d.tracks()[0].config).expect("an hvcC from the SDP");
    assert_eq!(hvcc.units(32).next().map(|u| u.to_vec()), Some(vps));
    assert_eq!(hvcc.units(33).next().map(|u| u.to_vec()), Some(sps));
    assert_eq!(hvcc.units(34).next().map(|u| u.to_vec()), Some(pps));
    assert_eq!(d.tracks()[0].video.as_ref().map(|v| (v.width, v.height, v.bit_depth)), Some((1920, 1080, 10)));
    let got = read_until(&mut *d, |p| p.len() >= pictures.len());
    for (k, (p, (key, nals, _))) in got.iter().zip(&pictures).enumerate() {
        assert_eq!(&p.data[..], &length_prefixed(nals)[..], "picture {k}");
        assert_eq!(p.keyframe, *key, "picture {k}: key frame");
        assert_eq!(p.pts - got[0].pts, k as i64 * 3600, "picture {k}: time");
    }
}

#[test]
fn rtcp_sender_reports_line_up_sound_with_pictures() {
    let g = Guard::new();
    let (sps, pps) = (sps_with(0), h264_pps());
    // no RTP-Info: only the reports say that the sound's first frame is half a second after the
    // picture's, though both streams' first packets arrive together
    let cfg =
        Config { sdp: sdp(&[sdp_video_h264(Some((&sps, &pps))), sdp_audio_aac()]), login: None, rtp_info: vec![] };
    let (vbase, abase) = (400_000u32, 9_000_000u32);
    let wall = 3_900_000_000u32;
    let server = RtspServer::start(cfg, move |_, c, s| {
        let (vch, ach) = (s.video.expect("video"), s.audio.expect("audio"));
        // at `wall`, the picture clock read `vbase` and the sound clock half a second before its
        // first frame
        c.sender_report(vch, 0x1111, wall, vbase)?;
        c.sender_report(ach, 0x2222, wall, abase - 22_050)?;
        let (mut v, mut a) = (Rtp::new(0x1111, 96), Rtp::new(0x2222, 97));
        let frames = aac_frames();
        for k in 0..6u32 {
            c.frame(ach, &aac_packet(&mut a, abase + k * 2048, &frames[..2]))?;
            for pkt in h264_packets(
                &mut v,
                vbase + k * 3600,
                &[nal(&[if k == 0 { 0x65 } else { 0x41 }], k as u8, 40)],
                Pack::Single,
            ) {
                c.frame(vch, &pkt)?;
            }
        }
        loop {
            if c.next().is_err() {
                return Ok(());
            }
        }
    });
    let mut d = open(&server.url(""), &g).expect("the input opens");
    let got = read_until(&mut *d, |p| p.len() >= 6 + 12);
    let first_v = got.iter().find(|p| d.tracks()[p.track].kind == TrackKind::Video).expect("a picture");
    let first_a = got.iter().find(|p| d.tracks()[p.track].kind == TrackKind::Audio).expect("a frame");
    let gap = ns(&*d, first_a) - ns(&*d, first_v);
    assert!((gap - 500 * MS).abs() < 50_000, "the sound starts {gap} ns after the picture, not half a second");
}

#[test]
#[ignore = "bug: sound whose first packet comes after the first whole picture is dropped for good (RTSP never gives it a clock once the tracks are set up)"]
fn sound_that_starts_a_moment_after_the_first_picture_is_not_lost() {
    let g = Guard::within(Duration::from_secs(5));
    let (sps, pps) = (sps_with(0), h264_pps());
    let (vbase, abase) = (400_000u32, 9_000_000u32);
    let cfg = Config {
        sdp: sdp(&[sdp_video_h264(Some((&sps, &pps))), sdp_audio_aac()]),
        login: None,
        rtp_info: vec![("video", vbase), ("audio", abase)],
    };
    let server = RtspServer::start(cfg, move |_, c, s| {
        let (vch, ach) = (s.video.expect("video"), s.audio.expect("audio"));
        let (mut v, mut a) = (Rtp::new(0x1111, 96), Rtp::new(0x2222, 97));
        // a whole picture, a second one, then the sound
        for k in 0..2u32 {
            for pkt in h264_packets(
                &mut v,
                vbase + k * 3600,
                &[nal(&[if k == 0 { 0x65 } else { 0x41 }], k as u8, 40)],
                Pack::Single,
            ) {
                c.frame(vch, &pkt)?;
            }
        }
        let frames = aac_frames();
        for j in (0..8).step_by(2) {
            c.frame(ach, &aac_packet(&mut a, abase + (j * 1024) as u32, &frames[j..j + 2]))?;
        }
        loop {
            if c.next().is_err() {
                return Ok(());
            }
        }
    });
    let mut d = open(&server.url(""), &g).expect("the input opens");
    let audio_track = d.tracks().iter().position(|t| t.kind == TrackKind::Audio).expect("an audio track");
    let got = read_until(&mut *d, |p| p.iter().filter(|x| x.track == audio_track).count() >= 8);
    assert!(got.len() >= 10);
}

fn digest_server(login: Login) -> (Guard, RtspServer) {
    let g = Guard::new();
    let (sps, pps) = (sps_with(0), h264_pps());
    let cfg = Config { sdp: sdp(&[sdp_video_h264(Some((&sps, &pps)))]), login: Some(login), rtp_info: vec![] };
    let server = RtspServer::start(cfg, move |_, c, s| {
        let mut v = Rtp::new(0x1111, 96);
        for k in 0..3u32 {
            for pkt in
                h264_packets(&mut v, k * 3600, &[nal(&[if k == 0 { 0x65 } else { 0x41 }], k as u8, 40)], Pack::Single)
            {
                c.frame(s.video.expect("video"), &pkt)?;
            }
        }
        loop {
            if c.next().is_err() {
                return Ok(());
            }
        }
    });
    (g, server)
}

#[test]
fn digest_authentication_is_answered_with_md5_and_with_sha256() {
    for algorithm in [Algorithm::Md5, Algorithm::Sha256] {
        let (g, server) = digest_server(Login { user: "viewer", password: "p@ss:w0rd", algorithm });
        let url = server.url("viewer:p%40ss%3Aw0rd@");
        let mut d = open(&url, &g).unwrap_or_else(|e| panic!("{}: the input opens: {e}", algorithm.name()));
        let got = read_until(&mut *d, |p| p.len() >= 3);
        assert!(got[0].keyframe, "{}", algorithm.name());
    }
}

#[test]
fn a_wrong_password_is_refused_with_a_clear_error() {
    let (g, server) = digest_server(Login { user: "viewer", password: "right", algorithm: Algorithm::Md5 });
    let err = match open(&server.url("viewer:wrong@"), &g) {
        Ok(_) => panic!("a wrong password opened the stream"),
        Err(e) => e.to_string(),
    };
    assert!(err.contains("password"), "{err}");
    let err = match open(&server.url(""), &g) {
        Ok(_) => panic!("no password opened the stream"),
        Err(e) => e.to_string(),
    };
    assert!(err.contains("password"), "{err}");
    assert!(!g.ended());
}

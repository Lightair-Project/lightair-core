//! RTSP pulled (`rtsp://[user:password@]host[:port]/path`, `rtsps://` in TLS), written from RFC
//! 2326 (RTSP 1.0), RFC 8866 (SDP) and the RTP payload RFCs in [`super::rtp`]:
//!
//! - `OPTIONS`, `DESCRIBE` (the SDP: each medium's payload type, clock rate, `fmtp` and control
//!   URL), `SETUP` of the first picture and the first sound Lightair decodes, over TCP
//!   (interleaved in the RTSP connection, RFC 2326 §10.12: no ports to open, no loss), `PLAY`;
//!   kept alive with `GET_PARAMETER` (or `OPTIONS`) within the session's timeout, and receiver
//!   reports sent back; `TEARDOWN` when done;
//! - Basic and Digest authentication (RFC 7617, RFC 7616 with MD5 or SHA-256, `qop=auth`);
//! - H.264 and HEVC with their `avcC`/`hvcC` built from `sprop-parameter-sets` or
//!   `sprop-vps/sps/pps`, or from the first parameter sets in band; AAC (`mpeg4-generic`, its
//!   `config`); Opus;
//! - times from each medium's RTP clock, aligned between sound and pictures by `RTP-Info`'s
//!   `rtptime` (the same instant for every medium) and by RTCP sender reports' wall-clock times
//!   (which win when both are there); decode times rebuilt from the stream's reorder depth;
//! - a lost packet drops pictures until the next keyframe.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use bytes::Bytes;

use super::live::{self, Conn, Incoming, LiveDemuxer, PacketSource, Packets, SILENCE, Url, io_other};
use super::rtp::{self, Depacketizer, Rtp};
use crate::demux::conf;
use crate::packet::{Codec, Packet, Track};
use crate::sniff::Format;
use crate::time::Timebase;
use crate::{Error, Result};

/// How long to wait after `PLAY` for what describes the tracks and lines them up.
const SETTLE: Duration = Duration::from_secs(2);
const TRACKS_WAIT: Duration = Duration::from_secs(10);
const REPORT_EVERY: Duration = Duration::from_secs(5);

#[derive(Clone)]
struct Target {
    tls: bool,
    host: String,
    port: u16,
    /// The URL without its user and password.
    url: String,
    user: Option<String>,
    password: Option<String>,
}

impl Target {
    fn parse(location: &str) -> Result<Target> {
        let u = Url::parse(location)?;
        let tls = u.scheme == "rtsps";
        let port = u.port.unwrap_or(if tls { 322 } else { 554 });
        let host = if u.host.contains(':') { format!("[{}]", u.host) } else { u.host.clone() };
        let mut url = format!("{}://{host}:{port}{}", u.scheme, u.path);
        if !u.query.is_empty() {
            url.push('?');
            url.push_str(&u.query);
        }
        Ok(Target { tls, host: u.host.clone(), port, url, user: u.user.clone(), password: u.password.clone() })
    }
}

/// Opens an RTSP input: a live demuxer that sets the session up again whenever the stream ends.
pub fn open(location: &str, stop: Arc<AtomicBool>) -> Result<LiveDemuxer> {
    let target = Target::parse(location)?;
    LiveDemuxer::open("RTSP", Box::new(move |stop| connect(&target, stop)), stop)
}

fn connect(target: &Target, stop: &Arc<AtomicBool>) -> Result<Box<dyn crate::Demuxer>> {
    let conn = Conn::open(&target.host, target.port, target.tls, stop)?;
    let mut c = Client::new(Incoming::new(conn), stop.clone(), target.clone());
    let tracks = c.start()?;
    Ok(Box::new(Packets { format: Format::Unknown, tracks, source: c, selected: None }))
}

// ------------------------------------------------------------------------ text and encodings

fn base64_encode(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                out.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0u32);
    for ch in s.bytes() {
        let v = match ch {
            b'A'..=b'Z' => ch - b'A',
            b'a'..=b'z' => ch - b'a' + 26,
            b'0'..=b'9' => ch - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' | b' ' => continue,
            _ => return None,
        } as u32;
        acc = acc << 6 | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok()).collect()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// `key=value` pairs separated by `sep` (quotes around values removed).
fn pairs(s: &str, sep: char) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut items = Vec::new();
    for ch in s.chars() {
        match ch {
            '"' => quoted = !quoted,
            c if c == sep && !quoted => items.push(std::mem::take(&mut cur)),
            c => cur.push(c),
        }
    }
    items.push(cur);
    for it in items {
        let it = it.trim();
        if it.is_empty() {
            continue;
        }
        let (k, v) = it.split_once('=').unwrap_or((it, ""));
        out.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
    }
    out
}

fn find<'a>(kv: &'a [(String, String)], k: &str) -> Option<&'a str> {
    kv.iter().find(|(a, _)| a == k).map(|(_, v)| v.as_str())
}

// ------------------------------------------------------------------------------------ SDP

#[derive(Debug, Clone)]
struct Media {
    kind: String,
    pt: u8,
    encoding: String,
    clock: u32,
    channels: u16,
    fmtp: Vec<(String, String)>,
    control: Option<String>,
}

/// The SDP's media sections (the session-level control apart).
fn parse_sdp(text: &str) -> (Option<String>, Vec<Media>) {
    let mut session_control = None;
    let mut media: Vec<Media> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some(m) = line.strip_prefix("m=") {
            let f: Vec<&str> = m.split_whitespace().collect();
            let pt = f.get(3).and_then(|p| p.parse().ok()).unwrap_or(255);
            media.push(Media {
                kind: f.first().unwrap_or(&"").to_string(),
                pt,
                encoding: String::new(),
                clock: 0,
                channels: 1,
                fmtp: Vec::new(),
                control: None,
            });
            // static payload types
            if let Some(m) = media.last_mut() {
                match pt {
                    0 | 8 => {
                        m.encoding = if pt == 0 { "PCMU".into() } else { "PCMA".into() };
                        m.clock = 8000;
                    }
                    14 => {
                        m.encoding = "MPA".into();
                        m.clock = 90000;
                    }
                    26 => {
                        m.encoding = "JPEG".into();
                        m.clock = 90000;
                    }
                    33 => {
                        m.encoding = "MP2T".into();
                        m.clock = 90000;
                    }
                    _ => {}
                }
            }
            continue;
        }
        let Some(a) = line.strip_prefix("a=") else { continue };
        let (name, value) = a.split_once(':').unwrap_or((a, ""));
        match (name, media.last_mut()) {
            ("control", None) => session_control = Some(value.trim().to_string()),
            ("control", Some(m)) => m.control = Some(value.trim().to_string()),
            ("rtpmap", Some(m)) => {
                let (pt, enc) = value.split_once(' ').unwrap_or((value, ""));
                if pt.trim().parse::<u8>().ok() == Some(m.pt) {
                    let mut it = enc.trim().split('/');
                    m.encoding = it.next().unwrap_or("").to_ascii_uppercase();
                    m.clock = it.next().and_then(|c| c.parse().ok()).unwrap_or(0);
                    m.channels = it.next().and_then(|c| c.parse().ok()).unwrap_or(1);
                }
            }
            ("fmtp", Some(m)) => {
                let (pt, params) = value.split_once(' ').unwrap_or((value, ""));
                if pt.trim().parse::<u8>().ok() == Some(m.pt) {
                    m.fmtp = pairs(params, ';');
                }
            }
            _ => {}
        }
    }
    (session_control, media)
}

/// A control URL against the base.
fn resolve(base: &str, control: Option<&str>) -> String {
    match control {
        None | Some("") | Some("*") => base.to_string(),
        Some(c) if c.contains("://") => c.to_string(),
        Some(c) => {
            if base.ends_with('/') {
                format!("{base}{}", c.trim_start_matches('/'))
            } else {
                format!("{base}/{}", c.trim_start_matches('/'))
            }
        }
    }
}

// ---------------------------------------------------------------------------- authentication

enum Auth {
    Basic,
    Digest { realm: String, nonce: String, opaque: Option<String>, qop: bool, sha256: bool, nc: u32 },
}

fn digest_hash(sha256: bool, s: &str) -> String {
    if sha256 {
        use sha2::Digest;
        hex(&sha2::Sha256::digest(s.as_bytes()))
    } else {
        use md5::Digest;
        hex(&md5::Md5::digest(s.as_bytes()))
    }
}

// --------------------------------------------------------------------------- the response

struct Response {
    status: u16,
    reason: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Response {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    fn headers_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.headers.iter().filter(move |(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

// ------------------------------------------------------------------------------ the tracks

/// Rebuilds decode times from presentation times in decode order: with a reorder depth `d`, the
/// `k`th packet decodes when the `(k - d)`th smallest time so far shows; the first `d` take
/// times before the first, a frame apart.
struct Reorder {
    depth: usize,
    k: usize,
    heap: BinaryHeap<Reverse<i64>>,
    pending: Vec<Packet>,
}

impl Reorder {
    fn new(depth: usize) -> Reorder {
        Reorder { depth, k: 0, heap: BinaryHeap::new(), pending: Vec::new() }
    }

    fn push(&mut self, mut p: Packet, out: &mut VecDeque<Packet>) {
        if self.depth == 0 {
            p.dts = p.pts;
            out.push_back(p);
            return;
        }
        self.heap.push(Reverse(p.pts));
        if self.k < self.depth {
            self.k += 1;
            self.pending.push(p);
            return;
        }
        let Reverse(min) = self.heap.pop().expect("just pushed");
        if self.k == self.depth {
            let mut v: Vec<i64> = self.pending.iter().map(|q| q.pts).chain(std::iter::once(p.pts)).collect();
            v.sort_unstable();
            let dur = v.windows(2).map(|w| w[1] - w[0]).filter(|d| *d > 0).min().unwrap_or(1);
            let d = self.depth as i64;
            for (j, mut q) in std::mem::take(&mut self.pending).into_iter().enumerate() {
                q.dts = min - (d - j as i64) * dur;
                out.push_back(q);
            }
        }
        self.k += 1;
        p.dts = min;
        out.push_back(p);
    }
}

struct RtspTrack {
    media: Media,
    url: String,
    codec: Codec,
    channel: u8,
    dep: Depacketizer,
    /// Our track's index once the tracks are known.
    index: Option<usize>,
    config: Option<Bytes>,
    /// The extended RTP time that is time 0.
    base: Option<i64>,
    rtptime: Option<u32>,
    ssrc: Option<u32>,
    /// The latest sender report: wall-clock ns and extended RTP time.
    sr: Option<(i128, i64)>,
    reorder: Option<Reorder>,
    duration: i64,
}

impl RtspTrack {
    fn video(&self) -> bool {
        matches!(self.codec, Codec::H264 | Codec::Hevc)
    }

    /// The configuration record: from the parameter sets in band (the stream's own), else the
    /// SDP's.
    fn video_config(&self) -> Option<Bytes> {
        let f = &self.media.fmtp;
        match self.codec {
            Codec::H264 => {
                let (mut sps, mut pps) = (self.dep.sps.clone(), self.dep.pps.clone());
                if (sps.is_none() || pps.is_none())
                    && let Some(sets) = find(f, "sprop-parameter-sets")
                {
                    for s in sets.split(',').filter_map(base64_decode) {
                        match s.first().map(|h| h & 0x1f) {
                            Some(7) if sps.is_none() => sps = Some(s),
                            Some(8) if pps.is_none() => pps = Some(s),
                            _ => {}
                        }
                    }
                }
                conf::build_avcc(&sps?, &[&pps?[..]]).map(Bytes::from)
            }
            Codec::Hevc => {
                let get = |own: &Option<Vec<u8>>, key: &str| {
                    own.clone().or_else(|| find(f, key).and_then(|v| v.split(',').next().and_then(base64_decode)))
                };
                let vps = get(&self.dep.vps, "sprop-vps")?;
                let sps = get(&self.dep.sps, "sprop-sps")?;
                let pps = get(&self.dep.pps, "sprop-pps")?;
                conf::build_hvcc(&[&vps[..]], &sps, &[&pps[..]]).map(Bytes::from)
            }
            _ => None,
        }
    }
}

/// The payload format and codec of a medium Lightair reads.
fn format_of(m: &Media) -> Option<(rtp::Format, Codec)> {
    match (m.kind.as_str(), m.encoding.as_str()) {
        ("video", "H264") => Some((rtp::Format::H264, Codec::H264)),
        ("video", "H265") | ("video", "HEVC") => Some((rtp::Format::Hevc, Codec::Hevc)),
        ("audio", "MPEG4-GENERIC") => {
            let mode = find(&m.fmtp, "mode").unwrap_or("").to_ascii_lowercase();
            if !mode.starts_with("aac") {
                return None;
            }
            let n = |k: &str| find(&m.fmtp, k).and_then(|v| v.parse::<u8>().ok()).unwrap_or(0);
            let asc = find(&m.fmtp, "config").and_then(hex_decode)?;
            let frame = crate::headers::aac::parse_asc(&asc).map(|a| a.output_frame_length()).unwrap_or(1024);
            // (with SBR the RTP clock is the core rate: a frame of 1024 samples there)
            let frame = if frame > 1024 { 1024 } else { frame };
            Some((
                rtp::Format::Aac {
                    size_len: n("sizelength"),
                    index_len: n("indexlength"),
                    delta_len: n("indexdeltalength"),
                    frame,
                },
                Codec::Aac,
            ))
        }
        ("audio", "OPUS") => Some((rtp::Format::Opus, Codec::Opus)),
        _ => None,
    }
}

// ------------------------------------------------------------------------------ the client

struct Client {
    inc: Incoming,
    stop: Arc<AtomicBool>,
    target: Target,
    cseq: u32,
    session: Option<String>,
    timeout: Duration,
    get_parameter: bool,
    auth: Option<Auth>,
    tracks: Vec<RtspTrack>,
    queue: VecDeque<Packet>,
    last_keepalive: Instant,
    last_report: Instant,
    our_ssrc: u32,
    /// Sound and pictures lined up by sender reports.
    aligned_by_reports: bool,
    /// When the tracks were lined up: the pictures' time 0.
    lined_at: Instant,
    ended: bool,
}

impl Client {
    fn new(inc: Incoming, stop: Arc<AtomicBool>, target: Target) -> Client {
        let seed =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(1);
        Client {
            inc,
            stop,
            target,
            cseq: 0,
            session: None,
            timeout: Duration::from_secs(60),
            get_parameter: false,
            auth: None,
            tracks: Vec::new(),
            queue: VecDeque::new(),
            last_keepalive: Instant::now(),
            last_report: Instant::now(),
            our_ssrc: seed ^ 0x5a5a_1234,
            aligned_by_reports: false,
            lined_at: Instant::now(),
            ended: false,
        }
    }

    fn authorization(&mut self, method: &str, uri: &str) -> Option<String> {
        let user = self.target.user.clone()?;
        let pass = self.target.password.clone().unwrap_or_default();
        match self.auth.as_mut()? {
            Auth::Basic => Some(format!("Basic {}", base64_encode(format!("{user}:{pass}").as_bytes()))),
            Auth::Digest { realm, nonce, opaque, qop, sha256, nc } => {
                let h = |s: &str| digest_hash(*sha256, s);
                let ha1 = h(&format!("{user}:{realm}:{pass}"));
                let ha2 = h(&format!("{method}:{uri}"));
                let mut v = format!("Digest username=\"{user}\", realm=\"{realm}\", nonce=\"{nonce}\", uri=\"{uri}\"");
                if *qop {
                    *nc += 1;
                    let cnonce = format!("{:08x}{:08x}", self.our_ssrc, *nc);
                    let resp = h(&format!("{ha1}:{nonce}:{:08x}:{cnonce}:auth:{ha2}", *nc));
                    v += &format!(", qop=auth, nc={:08x}, cnonce=\"{cnonce}\", response=\"{resp}\"", *nc);
                } else {
                    v += &format!(", response=\"{}\"", h(&format!("{ha1}:{nonce}:{ha2}")));
                }
                if *sha256 {
                    v += ", algorithm=SHA-256";
                }
                if let Some(o) = opaque {
                    v += &format!(", opaque=\"{o}\"");
                }
                Some(v)
            }
        }
    }

    /// Takes the server's challenge; false when there's none Lightair answers.
    fn challenge(&mut self, r: &Response) -> bool {
        let mut basic = false;
        let mut best: Option<Auth> = None;
        for h in r.headers_named("WWW-Authenticate") {
            let (scheme, rest) = h.trim().split_once(' ').unwrap_or((h.trim(), ""));
            if scheme.eq_ignore_ascii_case("basic") {
                basic = true;
            } else if scheme.eq_ignore_ascii_case("digest") {
                let kv = pairs(rest, ',');
                let alg = find(&kv, "algorithm").unwrap_or("MD5").to_ascii_uppercase();
                let sha256 = alg.starts_with("SHA-256");
                if !(sha256 || alg.starts_with("MD5")) {
                    continue;
                }
                let d = Auth::Digest {
                    realm: find(&kv, "realm").unwrap_or("").to_string(),
                    nonce: find(&kv, "nonce").unwrap_or("").to_string(),
                    opaque: find(&kv, "opaque").map(str::to_string),
                    qop: find(&kv, "qop").is_some_and(|q| q.split(',').any(|x| x.trim() == "auth")),
                    sha256,
                    nc: 0,
                };
                // SHA-256 preferred over MD5
                if best.is_none() || sha256 {
                    best = Some(d);
                }
            }
        }
        self.auth = best.or(basic.then_some(Auth::Basic));
        self.auth.is_some()
    }

    fn send_request(&mut self, method: &str, url: &str, extra: &[(&str, String)]) -> Result<u32> {
        self.cseq += 1;
        let mut req = format!("{method} {url} RTSP/1.0\r\nCSeq: {}\r\nUser-Agent: Lightair\r\n", self.cseq);
        if let Some(a) = self.authorization(method, url) {
            req += &format!("Authorization: {a}\r\n");
        }
        if let Some(s) = &self.session {
            req += &format!("Session: {s}\r\n");
        }
        for (k, v) in extra {
            req += &format!("{k}: {v}\r\n");
        }
        req += "\r\n";
        self.inc.conn.write_all(req.as_bytes())?;
        Ok(self.cseq)
    }

    /// A request and its answer, authenticating once when asked to.
    fn request(&mut self, method: &str, url: &str, extra: &[(&str, String)]) -> Result<Response> {
        for attempt in 0..2 {
            let cseq = self.send_request(method, url, extra)?;
            let r = loop {
                let r = self.read_response()?;
                let matches = r.header("CSeq").and_then(|c| c.trim().parse::<u32>().ok()).is_none_or(|c| c == cseq);
                if matches {
                    break r;
                }
            };
            if r.status == 401 && attempt == 0 {
                if self.target.user.is_none() {
                    return Err(io_other(
                        "the RTSP server wants a user name and password (rtsp://user:password@host/…)",
                    ));
                }
                if self.challenge(&r) {
                    continue;
                }
            }
            if r.status == 401 {
                return Err(io_other("the RTSP server refused the user name or password"));
            }
            if !(200..300).contains(&r.status) {
                return Err(io_other(format!("the RTSP server answered {method} with {} {}", r.status, r.reason)));
            }
            return Ok(r);
        }
        unreachable!("the loop returns")
    }

    /// Reads the next RTSP message (interleaved data on the way is handled).
    fn read_response(&mut self) -> Result<Response> {
        loop {
            self.inc.need(1, &self.stop, SILENCE)?;
            if self.inc.available()[0] == b'$' {
                self.interleaved()?;
                continue;
            }
            // the head, up to the empty line
            let end = loop {
                if let Some(i) = self.inc.available().windows(4).position(|w| w == b"\r\n\r\n") {
                    break i;
                }
                if self.inc.available().len() > 64 << 10 {
                    return Err(Error::Invalid("an RTSP answer too long".into()));
                }
                self.inc.more(&self.stop, SILENCE)?;
            };
            let head = String::from_utf8_lossy(&self.inc.available()[..end]).into_owned();
            self.inc.consume(end + 4);
            let mut lines = head.lines();
            let first = lines.next().unwrap_or("");
            let headers: Vec<(String, String)> = lines
                .filter_map(|l| l.split_once(':').map(|(k, v)| (k.trim().to_string(), v.trim().to_string())))
                .collect();
            let len = headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("Content-Length"))
                .and_then(|(_, v)| v.parse::<usize>().ok())
                .unwrap_or(0);
            if len > 1 << 20 {
                return Err(Error::Invalid("an RTSP answer too long".into()));
            }
            let body = self.inc.take(len, &self.stop, SILENCE)?;
            if !first.starts_with("RTSP/") {
                // a request from the server: answered as not done here
                let cseq = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("CSeq")).map(|(_, v)| v.clone());
                if let Some(c) = cseq {
                    let _ = self
                        .inc
                        .conn
                        .write_all(format!("RTSP/1.0 501 Not Implemented\r\nCSeq: {c}\r\n\r\n").as_bytes());
                }
                continue;
            }
            let mut f = first.splitn(3, ' ');
            f.next();
            let status = f.next().and_then(|s| s.parse().ok()).unwrap_or(0);
            let reason = f.next().unwrap_or("").to_string();
            return Ok(Response { status, reason, headers, body });
        }
    }

    /// One interleaved frame (`$`, channel, length, data): RTP or RTCP for a track.
    fn interleaved(&mut self) -> Result<()> {
        let h = self.inc.take(4, &self.stop, SILENCE)?;
        let len = u16::from_be_bytes([h[2], h[3]]) as usize;
        let data = self.inc.take(len, &self.stop, SILENCE)?;
        let ch = h[1];
        let Some(t) = self.tracks.iter_mut().find(|t| t.channel == ch || t.channel.wrapping_add(1) == ch) else {
            return Ok(());
        };
        if ch == t.channel {
            if let Some(p) = Rtp::parse(&data) {
                t.ssrc.get_or_insert(p.ssrc);
                t.dep.push(&p);
            }
        } else {
            for sr in rtp::sender_reports(&data) {
                if t.ssrc.is_none_or(|s| s == sr.ssrc) {
                    // the RTP time extended near the stream's
                    let near = t.dep.unwrap;
                    let ext = extend_near(near, sr.rtp);
                    t.sr = Some((sr.ntp_ns, ext));
                }
            }
        }
        Ok(())
    }

    /// Sets the session up and plays; the tracks.
    fn start(&mut self) -> Result<Vec<Track>> {
        let url = self.target.url.clone();
        let opts = self.request("OPTIONS", &url, &[])?;
        self.get_parameter = opts.header("Public").is_some_and(|p| p.to_ascii_uppercase().contains("GET_PARAMETER"));
        let d = self.request("DESCRIBE", &url, &[("Accept", "application/sdp".into())])?;
        let base = d
            .header("Content-Base")
            .or(d.header("Content-Location"))
            .map(str::to_string)
            .unwrap_or_else(|| url.clone());
        let (session_control, media) = parse_sdp(&String::from_utf8_lossy(&d.body));
        let base = match session_control.as_deref() {
            Some(c) if c.contains("://") => c.to_string(),
            _ => base,
        };
        // the first picture and the first sound Lightair decodes
        let mut chosen: Vec<(Media, rtp::Format, Codec)> = Vec::new();
        for kind in ["video", "audio"] {
            let mut skipped = Vec::new();
            for m in media.iter().filter(|m| m.kind == kind) {
                match format_of(m) {
                    Some((f, c)) => {
                        chosen.push((m.clone(), f, c));
                        break;
                    }
                    None => skipped.push(m.encoding.clone()),
                }
            }
            if !skipped.is_empty() && !chosen.iter().any(|c| c.0.kind == kind) {
                tracing::info!("RTSP: no {kind} Lightair reads in the stream ({})", skipped.join(", "));
            }
        }
        if chosen.is_empty() {
            let all: Vec<String> = media.iter().map(|m| format!("{} {}", m.kind, m.encoding)).collect();
            return Err(Error::NoDecoder(format!("the RTSP stream's {}", all.join(", "))));
        }
        for (i, (m, f, c)) in chosen.into_iter().enumerate() {
            let track_url = resolve(&base, m.control.as_deref());
            let ch = (2 * i) as u8;
            let r = self.request(
                "SETUP",
                &track_url,
                &[("Transport", format!("RTP/AVP/TCP;unicast;interleaved={}-{}", ch, ch + 1))],
            )?;
            if let Some(s) = r.header("Session") {
                let mut parts = s.split(';');
                self.session = Some(parts.next().unwrap_or("").trim().to_string());
                for p in parts {
                    if let Some(t) = p.trim().strip_prefix("timeout=").and_then(|t| t.parse::<u64>().ok()) {
                        self.timeout = Duration::from_secs(t.clamp(5, 600));
                    }
                }
            }
            let transport = r.header("Transport").unwrap_or("").to_string();
            let tp = pairs(&transport, ';');
            if !transport.to_ascii_uppercase().contains("TCP") {
                return Err(io_other("the RTSP server doesn't send over TCP"));
            }
            let channel = find(&tp, "interleaved").and_then(|v| v.split('-').next()?.parse().ok()).unwrap_or(ch);
            let ssrc = find(&tp, "ssrc").and_then(|v| u32::from_str_radix(v, 16).ok());
            let duration = match f {
                rtp::Format::Aac { frame, .. } => frame as i64,
                _ => 0,
            };
            self.tracks.push(RtspTrack {
                media: m,
                url: track_url,
                codec: c,
                channel,
                dep: Depacketizer::new(f),
                index: None,
                config: None,
                base: None,
                rtptime: None,
                ssrc,
                sr: None,
                reorder: None,
                duration,
            });
        }
        let play = self.request("PLAY", &base, &[("Range", "npt=0.000-".into())])?;
        if let Some(info) = play.header("RTP-Info") {
            for item in info.split(',') {
                let kv = pairs(item, ';');
                let Some(u) = find(&kv, "url") else { continue };
                let rtptime = find(&kv, "rtptime").and_then(|v| v.parse::<u32>().ok());
                if let Some(t) =
                    self.tracks.iter_mut().find(|t| t.url == u || t.url.ends_with(u) || u.ends_with(&t.url))
                {
                    t.rtptime = rtptime;
                }
            }
        }
        self.last_keepalive = Instant::now();
        self.wait_tracks()
    }

    /// Reads until each track is described and the tracks can be lined up; then the tracks.
    fn wait_tracks(&mut self) -> Result<Vec<Track>> {
        let started = Instant::now();
        loop {
            let described =
                self.tracks.iter().all(|t| !t.video() || (t.video_config().is_some() && !t.dep.out.is_empty()));
            let lined = self.tracks.len() == 1
                || self.tracks.iter().all(|t| t.rtptime.is_some())
                || self.tracks.iter().all(|t| t.sr.is_some());
            let some = self.tracks.iter().any(|t| !t.dep.out.is_empty());
            if (described && lined && some) || (started.elapsed() > SETTLE && described && some) {
                break;
            }
            if started.elapsed() > TRACKS_WAIT {
                if some {
                    break;
                }
                return Err(io_other("the RTSP stream sent nothing"));
            }
            self.step()?;
        }
        // the tracks
        let mut out = Vec::new();
        for t in &mut self.tracks {
            let tb = Timebase::new(1, t.media.clock.max(1));
            let track = match t.codec {
                Codec::H264 | Codec::Hevc => t
                    .video_config()
                    .and_then(|c| live::video_track(out.len(), t.media.pt as u64, t.codec.clone(), c, tb)),
                Codec::Aac => find(&t.media.fmtp, "config")
                    .and_then(hex_decode)
                    .and_then(|c| live::audio_track(out.len(), t.media.pt as u64, Codec::Aac, Bytes::from(c), tb)),
                Codec::Opus => {
                    let stereo = t.media.channels >= 2 || find(&t.media.fmtp, "stereo") == Some("1");
                    live::audio_track(
                        out.len(),
                        t.media.pt as u64,
                        Codec::Opus,
                        live::opus_head(1 + stereo as u8, 0),
                        tb,
                    )
                }
                _ => None,
            };
            let Some(track) = track else {
                tracing::info!(
                    "RTSP: the {} track ({}) couldn't be described; left out",
                    t.media.kind,
                    t.media.encoding
                );
                continue;
            };
            if t.video() {
                let depth = crate::headers::video_params(&t.codec, &track.config)
                    .and_then(|p| p.reorder_depth)
                    .unwrap_or(if track.config.get(1) == Some(&66) { 0 } else { 2 });
                t.reorder = Some(Reorder::new(depth.min(16) as usize));
            }
            t.config = Some(track.config.clone());
            t.index = Some(out.len());
            out.push(track);
        }
        if out.is_empty() {
            return Err(Error::Invalid("the RTSP stream's tracks couldn't be described".into()));
        }
        self.tracks.retain(|t| t.index.is_some());
        self.line_up();
        Ok(out)
    }

    /// Time 0 of each track: the same instant for all, by sender reports, else `RTP-Info`, else
    /// each track's first unit.
    fn line_up(&mut self) {
        self.lined_at = Instant::now();
        let firsts: Vec<Option<i64>> = self.tracks.iter().map(|t| t.dep.out.front().map(|u| u.ts)).collect();
        if self.tracks.iter().all(|t| t.sr.is_some()) && firsts.iter().all(Option::is_some) {
            // the earliest first unit's wall-clock time is 0
            let zero = self
                .tracks
                .iter()
                .zip(&firsts)
                .map(|(t, f)| {
                    let (ntp, rtp) = t.sr.expect("all");
                    ntp + (f.expect("all") - rtp) as i128 * 1_000_000_000 / t.media.clock.max(1) as i128
                })
                .min()
                .expect("tracks");
            for t in &mut self.tracks {
                let (ntp, rtp) = t.sr.expect("all");
                t.base = Some(rtp + ((zero - ntp) * t.media.clock.max(1) as i128 / 1_000_000_000) as i64);
            }
            self.aligned_by_reports = true;
            return;
        }
        if self.tracks.iter().all(|t| t.rtptime.is_some()) && firsts.iter().all(Option::is_some) {
            for (t, f) in self.tracks.iter_mut().zip(&firsts) {
                let f = f.expect("all");
                t.base = Some(f + (t.rtptime.expect("all").wrapping_sub(f as u32) as i32) as i64);
            }
            return;
        }
        for (t, f) in self.tracks.iter_mut().zip(&firsts) {
            t.base = *f;
        }
        if self.tracks.len() > 1 {
            tracing::info!(
                "RTSP: sound and pictures lined up by their first packets until the server reports its clock"
            );
        }
    }

    /// Once every track has a sender report, sound is moved to the pictures' clock if they
    /// disagree (a server that gave no `RTP-Info`, or one that's off).
    fn check_alignment(&mut self) {
        if self.aligned_by_reports
            || self.tracks.len() < 2
            || !self.tracks.iter().all(|t| t.sr.is_some() && t.base.is_some())
        {
            return;
        }
        self.aligned_by_reports = true;
        let zero_of = |t: &RtspTrack| {
            let (ntp, rtp) = t.sr.expect("all");
            ntp + (t.base.expect("all") - rtp) as i128 * 1_000_000_000 / t.media.clock.max(1) as i128
        };
        let reference = zero_of(&self.tracks[0]);
        for t in self.tracks.iter_mut().skip(1) {
            let off = zero_of(t) - reference;
            if off.abs() > 2_000_000 {
                let (ntp, rtp) = t.sr.expect("all");
                t.base = Some(rtp + ((reference - ntp) * t.media.clock.max(1) as i128 / 1_000_000_000) as i64);
                tracing::info!(
                    "RTSP: the {} moved {} ms to line up with the server's clock",
                    t.media.kind,
                    off / 1_000_000
                );
            }
        }
    }

    /// Reads one thing off the connection; keeps the session alive.
    fn step(&mut self) -> Result<()> {
        if self.last_keepalive.elapsed() > self.timeout / 2 {
            self.last_keepalive = Instant::now();
            let url = self.target.url.clone();
            let method = if self.get_parameter { "GET_PARAMETER" } else { "OPTIONS" };
            self.send_request(method, &url, &[])?;
        }
        if self.last_report.elapsed() > REPORT_EVERY {
            self.last_report = Instant::now();
            self.report()?;
        }
        self.inc.need(1, &self.stop, SILENCE)?;
        if self.inc.available()[0] == b'$' {
            self.interleaved()
        } else {
            let r = self.read_response()?;
            if r.status == 454 || r.status == 404 {
                // the session or the stream went
                self.ended = true;
            }
            Ok(())
        }
    }

    /// A receiver report and our name for each track (RFC 3550 §6.4.2, §6.5).
    fn report(&mut self) -> Result<()> {
        let mut msgs = Vec::new();
        for t in &self.tracks {
            let mut p = vec![0x80, 201, 0, 1];
            p.extend_from_slice(&self.our_ssrc.to_be_bytes());
            let cname = b"lightair";
            let len_words = (4 + 2 + cname.len() + 1).div_ceil(4);
            let mut sdes = vec![0x81, 202];
            sdes.extend_from_slice(&(len_words as u16).to_be_bytes());
            sdes.extend_from_slice(&self.our_ssrc.to_be_bytes());
            sdes.push(1);
            sdes.push(cname.len() as u8);
            sdes.extend_from_slice(cname);
            while sdes.len() < 4 + len_words * 4 {
                sdes.push(0);
            }
            p.extend_from_slice(&sdes);
            let mut frame = vec![b'$', t.channel.wrapping_add(1)];
            frame.extend_from_slice(&(p.len() as u16).to_be_bytes());
            frame.extend_from_slice(&p);
            msgs.extend_from_slice(&frame);
        }
        self.inc.conn.write_all(&msgs)?;
        Ok(())
    }

    /// A track that had no unit when the tracks were lined up (sound that starts after the first
    /// picture) takes its time 0 from its first unit: by `RTP-Info` when every track has one,
    /// else by sender reports onto a track that has a base, else by the unit's arrival, as if its
    /// first unit were due that long after the pictures began.
    fn base_late_tracks(&mut self) {
        for i in 0..self.tracks.len() {
            if self.tracks[i].base.is_some() {
                continue;
            }
            let Some(first) = self.tracks[i].dep.out.front().map(|u| u.ts) else { continue };
            let clock = self.tracks[i].media.clock.max(1) as i128;
            let reference = self.tracks.iter().find(|r| r.base.is_some() && r.sr.is_some());
            let all_info = self.tracks.iter().all(|t| t.rtptime.is_some());
            let base = if all_info && self.tracks.iter().any(|t| t.base.is_some()) {
                let rtptime = self.tracks[i].rtptime.expect("all");
                first + (rtptime.wrapping_sub(first as u32) as i32) as i64
            } else if let (Some(r), Some((ntp, rtp))) = (reference, self.tracks[i].sr) {
                let (rntp, rrtp) = r.sr.expect("found with one");
                let rclock = r.media.clock.max(1) as i128;
                let zero = rntp + (r.base.expect("found with one") - rrtp) as i128 * 1_000_000_000 / rclock;
                rtp + ((zero - ntp) * clock / 1_000_000_000) as i64
            } else {
                let elapsed = self.lined_at.elapsed().as_nanos() as i128;
                first - (elapsed * clock / 1_000_000_000) as i64
            };
            self.tracks[i].base = Some(base);
        }
    }

    /// The units each track has put together, as packets on the queue.
    fn drain(&mut self) {
        self.check_alignment();
        self.base_late_tracks();
        for t in &mut self.tracks {
            let (Some(index), Some(base)) = (t.index, t.base) else {
                continue;
            };
            while let Some(u) = t.dep.out.pop_front() {
                let pts = u.ts - base;
                let p = Packet {
                    track: index,
                    pts,
                    dts: pts,
                    duration: t.duration,
                    keyframe: u.key,
                    data: u.data,
                    alpha: None,
                };
                match t.reorder.as_mut() {
                    Some(r) => r.push(p, &mut self.queue),
                    None => self.queue.push_back(p),
                }
            }
        }
    }
}

/// An RTP time extended near a stream's running time.
fn extend_near(near: live::Unwrap, rtp: u32) -> i64 {
    let mut u = near;
    u.next(rtp as u64, 32)
}

impl PacketSource for Client {
    fn next(&mut self) -> Result<Option<Packet>> {
        loop {
            if let Some(p) = self.queue.pop_front() {
                return Ok(Some(p));
            }
            if self.ended {
                return Ok(None);
            }
            self.step()?;
            self.drain();
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        if self.session.is_some() {
            let url = self.target.url.clone();
            let _ = self.send_request("TEARDOWN", &url, &[]);
        }
    }
}

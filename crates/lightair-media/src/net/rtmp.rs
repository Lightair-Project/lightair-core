//! RTMP and RTMPS pulled (`rtmp://host[:port]/app/stream`, `rtmps://` in TLS), written from
//! Adobe's RTMP specification (the handshake, the chunk stream, AMF0 commands) and the Enhanced
//! RTMP specification (v2: FourCC video and audio tags).
//!
//! The client plays the stream: `connect`, `createStream`, `play`; it answers pings, keeps the
//! acknowledgement window, and reads FLV-tagged messages (aggregate messages too) into packets:
//! H.264 (`avcC`), HEVC (Enhanced RTMP `hvc1`, and the older codec id 12), AV1 (`av01`), VP9
//! (`vp09`), AAC (its AudioSpecificConfig) and Opus (Enhanced RTMP's `Opus`, with its `OpusHead`),
//! each track described from its sequence header. Times are the stream's milliseconds, a picture's
//! composition offset added to its presentation time.
//!
//! The first path segment is the application, the rest (with the query) the stream's name.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use bytes::Bytes;

use super::live::{
    self, Conn, Incoming, LiveDemuxer, PacketSource, Packets, SILENCE, Unwrap, Url, io_other, stopped, stopped_err,
};
use crate::packet::{Codec, Packet, Track};
use crate::sniff::Format;
use crate::time::{Rational, Timebase};
use crate::{Error, Result};

/// How long to wait for the stream's sequence headers once playing.
const TRACKS_WAIT: Duration = Duration::from_secs(10);
/// With no metadata saying which kinds come: how long after the first media message to wait for
/// the other kind's sequence header.
const OTHER_KIND_WAIT: Duration = Duration::from_millis(1500);
const OUT_CHUNK: usize = 4096;
const OUR_WINDOW: u32 = 2_500_000;

#[derive(Clone)]
struct Target {
    tls: bool,
    host: String,
    port: u16,
    app: String,
    play: String,
    tc_url: String,
}

impl Target {
    fn parse(location: &str) -> Result<Target> {
        let url = Url::parse(location)?;
        let tls = url.scheme == "rtmps";
        let port = url.port.unwrap_or(if tls { 443 } else { 1935 });
        let path = url.path.trim_start_matches('/');
        let (app, stream) = path.split_once('/').unwrap_or((path, ""));
        if app.is_empty() || stream.is_empty() {
            return Err(Error::Invalid("an RTMP address needs an application and a stream name".into()));
        }
        let play = if url.query.is_empty() { stream.to_string() } else { format!("{stream}?{}", url.query) };
        let host = if url.host.contains(':') { format!("[{}]", url.host) } else { url.host.clone() };
        Ok(Target {
            tls,
            host: url.host.clone(),
            port,
            app: app.to_string(),
            play,
            tc_url: format!("{}://{host}:{port}/{app}", url.scheme),
        })
    }
}

/// Opens an RTMP input: a live demuxer that plays the stream again whenever it ends.
pub fn open(location: &str, stop: Arc<AtomicBool>) -> Result<LiveDemuxer> {
    let target = Target::parse(location)?;
    LiveDemuxer::open("RTMP", Box::new(move |stop| connect(&target, stop)), stop)
}

fn connect(target: &Target, stop: &Arc<AtomicBool>) -> Result<Box<dyn crate::Demuxer>> {
    let conn = Conn::open(&target.host, target.port, target.tls, stop)?;
    let mut s = Session::new(Incoming::new(conn), stop.clone());
    s.handshake()?;
    s.play(target)?;
    let tracks = s.wait_tracks()?;
    Ok(Box::new(Packets { format: Format::Flv, tracks, source: s, selected: None }))
}

// ------------------------------------------------------------------------------------- AMF0

#[derive(Debug, Clone, PartialEq)]
enum Amf {
    Number(f64),
    Bool(bool),
    Str(String),
    Object(Vec<(String, Amf)>),
    Null,
    Array(Vec<Amf>),
}

impl Amf {
    fn get(&self, key: &str) -> Option<&Amf> {
        match self {
            Amf::Object(kv) => kv.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    fn num(&self) -> Option<f64> {
        match self {
            Amf::Number(n) => Some(*n),
            Amf::Bool(b) => Some(*b as u8 as f64),
            _ => None,
        }
    }

    fn str(&self) -> Option<&str> {
        match self {
            Amf::Str(s) => Some(s),
            _ => None,
        }
    }
}

fn amf_write(out: &mut Vec<u8>, v: &Amf) {
    let key = |out: &mut Vec<u8>, k: &str| {
        out.extend_from_slice(&(k.len().min(u16::MAX as usize) as u16).to_be_bytes());
        out.extend_from_slice(&k.as_bytes()[..k.len().min(u16::MAX as usize)]);
    };
    match v {
        Amf::Number(n) => {
            out.push(0);
            out.extend_from_slice(&n.to_be_bytes());
        }
        Amf::Bool(b) => out.extend_from_slice(&[1, *b as u8]),
        Amf::Str(s) => {
            out.push(2);
            key(out, s);
        }
        Amf::Object(kv) => {
            out.push(3);
            for (k, v) in kv {
                key(out, k);
                amf_write(out, v);
            }
            out.extend_from_slice(&[0, 0, 9]);
        }
        Amf::Null => out.push(5),
        Amf::Array(items) => {
            out.push(10);
            out.extend_from_slice(&(items.len() as u32).to_be_bytes());
            for i in items {
                amf_write(out, i);
            }
        }
    }
}

/// AMF0 values one after another, as far as they read.
fn amf_read(mut b: &[u8]) -> Vec<Amf> {
    fn key(b: &mut &[u8]) -> Option<String> {
        let n = u16::from_be_bytes([*b.first()?, *b.get(1)?]) as usize;
        let s = String::from_utf8_lossy(b.get(2..2 + n)?).into_owned();
        *b = &b[2 + n..];
        Some(s)
    }
    fn props(b: &mut &[u8], depth: u32) -> Option<Vec<(String, Amf)>> {
        let mut kv = Vec::new();
        loop {
            if b.len() >= 3 && b[..3] == [0, 0, 9] {
                *b = &b[3..];
                return Some(kv);
            }
            if b.is_empty() {
                return Some(kv);
            }
            let k = key(b)?;
            let v = one(b, depth + 1)?;
            kv.push((k, v));
        }
    }
    fn one(b: &mut &[u8], depth: u32) -> Option<Amf> {
        if depth > 16 {
            return None;
        }
        let t = *b.first()?;
        *b = &b[1..];
        Some(match t {
            0 => {
                let v = f64::from_be_bytes(b.get(..8)?.try_into().ok()?);
                *b = &b[8..];
                Amf::Number(v)
            }
            1 => {
                let v = *b.first()? != 0;
                *b = &b[1..];
                Amf::Bool(v)
            }
            2 => Amf::Str(key(b)?),
            3 => Amf::Object(props(b, depth)?),
            5 | 6 => Amf::Null,
            8 => {
                *b = b.get(4..)?;
                Amf::Object(props(b, depth)?)
            }
            10 => {
                let n = u32::from_be_bytes(b.get(..4)?.try_into().ok()?) as usize;
                *b = &b[4..];
                let mut items = Vec::new();
                for _ in 0..n.min(4096) {
                    items.push(one(b, depth + 1)?);
                }
                Amf::Array(items)
            }
            11 => {
                *b = b.get(10..)?;
                Amf::Null
            }
            12 => {
                let n = u32::from_be_bytes(b.get(..4)?.try_into().ok()?) as usize;
                let s = String::from_utf8_lossy(b.get(4..4 + n)?).into_owned();
                *b = &b[4 + n..];
                Amf::Str(s)
            }
            _ => return None,
        })
    }
    let mut out = Vec::new();
    while !b.is_empty() {
        match one(&mut b, 0) {
            Some(v) => out.push(v),
            None => break,
        }
    }
    out
}

fn command(name: &str, txn: f64, args: &[Amf]) -> Vec<u8> {
    let mut out = Vec::new();
    amf_write(&mut out, &Amf::Str(name.into()));
    amf_write(&mut out, &Amf::Number(txn));
    for a in args {
        amf_write(&mut out, a);
    }
    out
}

// ------------------------------------------------------------------------------ the session

#[derive(Default)]
struct ChunkState {
    ts: u32,
    delta: u32,
    len: u32,
    type_id: u8,
    msid: u32,
    ext: bool,
    buf: Vec<u8>,
}

struct Message {
    type_id: u8,
    ts: u32,
    data: Vec<u8>,
}

/// A media message held until the tracks are known.
struct Held {
    video: bool,
    ts: i64,
    data: Vec<u8>,
}

enum Tag {
    Config(Codec, Bytes),
    Frame { key: bool, cts: i32, data: Bytes },
    End,
    Skip(&'static str),
}

struct Session {
    inc: Incoming,
    stop: Arc<AtomicBool>,
    chunk_in: usize,
    chunks: HashMap<u32, ChunkState>,
    window: u32,
    acked: u64,
    sid: u32,
    clock: Unwrap,
    metadata: Option<Amf>,
    video_cfg: Option<(Codec, Bytes)>,
    audio_cfg: Option<(Codec, Bytes)>,
    /// Track indices once known.
    video: Option<usize>,
    audio: Option<usize>,
    video_codec: Option<Codec>,
    frame_ms: i64,
    audio_ms: i64,
    held: Vec<Held>,
    queue: VecDeque<Packet>,
    ended: bool,
    warned: Vec<&'static str>,
}

impl Session {
    fn new(inc: Incoming, stop: Arc<AtomicBool>) -> Session {
        Session {
            inc,
            stop,
            chunk_in: 128,
            chunks: HashMap::new(),
            window: OUR_WINDOW,
            acked: 0,
            sid: 0,
            clock: Unwrap::default(),
            metadata: None,
            video_cfg: None,
            audio_cfg: None,
            video: None,
            audio: None,
            video_codec: None,
            frame_ms: 0,
            audio_ms: 0,
            held: Vec::new(),
            queue: VecDeque::new(),
            ended: false,
            warned: Vec::new(),
        }
    }

    fn warn_once(&mut self, what: &'static str) {
        if !self.warned.contains(&what) {
            self.warned.push(what);
            tracing::info!("RTMP: {what}");
        }
    }

    fn take(&mut self, n: usize) -> Result<Vec<u8>> {
        self.inc.take(n, &self.stop, SILENCE)
    }

    fn handshake(&mut self) -> Result<()> {
        // C0 and C1: version 3, our time, zeros, then random-looking bytes
        let mut c1 = vec![0u8; 1536];
        let mut x = 0x9E37_79B9u32 ^ (Instant::now().elapsed().subsec_nanos());
        for b in c1[8..].iter_mut() {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            *b = x as u8;
        }
        let mut c0c1 = vec![3u8];
        c0c1.extend_from_slice(&c1);
        self.inc.conn.write_all(&c0c1)?;
        let s0 = self.inc.take(1, &self.stop, live::CONNECT)?;
        if s0[0] != 3 {
            return Err(Error::Invalid(format!("not an RTMP server (version {})", s0[0])));
        }
        let s1 = self.inc.take(1536, &self.stop, live::CONNECT)?;
        // C2 echoes S1
        self.inc.conn.write_all(&s1)?;
        let _s2 = self.inc.take(1536, &self.stop, live::CONNECT)?;
        Ok(())
    }

    /// Sends a message on chunk stream `csid`, in chunks of [`OUT_CHUNK`].
    fn send(&mut self, csid: u8, type_id: u8, msid: u32, payload: &[u8]) -> Result<()> {
        let mut out = Vec::with_capacity(payload.len() + 16);
        out.push(csid & 0x3f);
        out.extend_from_slice(&[0, 0, 0]);
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..]);
        out.push(type_id);
        out.extend_from_slice(&msid.to_le_bytes());
        for (i, c) in payload.chunks(OUT_CHUNK).enumerate() {
            if i > 0 {
                out.push(0xC0 | (csid & 0x3f));
            }
            out.extend_from_slice(c);
        }
        self.inc.conn.write_all(&out)?;
        Ok(())
    }

    fn play(&mut self, t: &Target) -> Result<()> {
        self.send(2, 1, 0, &(OUT_CHUNK as u32).to_be_bytes())?;
        let fourccs: Vec<Amf> =
            ["av01", "vp09", "hvc1", "avc1", "Opus", "mp4a"].iter().map(|s| Amf::Str((*s).into())).collect();
        let connect = command(
            "connect",
            1.0,
            &[Amf::Object(vec![
                ("app".into(), Amf::Str(t.app.clone())),
                ("flashVer".into(), Amf::Str("LNX 9,0,124,2".into())),
                ("tcUrl".into(), Amf::Str(t.tc_url.clone())),
                ("fpad".into(), Amf::Bool(false)),
                ("capabilities".into(), Amf::Number(15.0)),
                ("audioCodecs".into(), Amf::Number(4071.0)),
                ("videoCodecs".into(), Amf::Number(252.0)),
                ("videoFunction".into(), Amf::Number(1.0)),
                ("objectEncoding".into(), Amf::Number(0.0)),
                ("fourCcList".into(), Amf::Array(fourccs)),
            ])],
        );
        self.send(3, 20, 0, &connect)?;
        self.wait_result(1.0)?;
        self.send(3, 20, 0, &command("createStream", 2.0, &[Amf::Null]))?;
        let r = self.wait_result(2.0)?;
        self.sid = r.get(3).and_then(Amf::num).unwrap_or(1.0) as u32;
        // a second of buffer, then play (from the live point, or a recording from its start)
        let mut buf_len = vec![0, 3];
        buf_len.extend_from_slice(&self.sid.to_be_bytes());
        buf_len.extend_from_slice(&1000u32.to_be_bytes());
        self.send(2, 4, 0, &buf_len)?;
        let play = command("play", 0.0, &[Amf::Null, Amf::Str(t.play.clone()), Amf::Number(-2.0)]);
        self.send(8, 20, self.sid, &play)?;
        Ok(())
    }

    /// Reads until the `_result` of transaction `txn` (control messages handled on the way).
    fn wait_result(&mut self, txn: f64) -> Result<Vec<Amf>> {
        let until = Instant::now() + live::CONNECT * 2;
        while Instant::now() < until {
            let m = self.message()?;
            if matches!(m.type_id, 20 | 17) {
                let body = if m.type_id == 17 { m.data.get(1..).unwrap_or(&[]) } else { &m.data[..] };
                let v = amf_read(body);
                let name = v.first().and_then(Amf::str).unwrap_or("");
                let t = v.get(1).and_then(Amf::num).unwrap_or(-1.0);
                if t == txn && name == "_result" {
                    return Ok(v);
                }
                if t == txn && name == "_error" {
                    let why = v.get(3).and_then(|o| o.get("description")).and_then(Amf::str).unwrap_or("refused");
                    return Err(io_other(format!("the RTMP server refused: {why}")));
                }
            } else {
                self.handle(m)?;
            }
        }
        Err(io_other("the RTMP server didn't answer"))
    }

    /// Reads one whole message off the chunk stream (acknowledging as the window asks).
    fn message(&mut self) -> Result<Message> {
        loop {
            if stopped(&self.stop) {
                return Err(stopped_err());
            }
            let b0 = self.take(1)?[0];
            let fmt = b0 >> 6;
            let csid = match b0 & 0x3f {
                0 => 64 + self.take(1)?[0] as u32,
                1 => {
                    let b = self.take(2)?;
                    64 + b[0] as u32 + 256 * b[1] as u32
                }
                c => c as u32,
            };
            let hlen = [11, 7, 3, 0][fmt as usize];
            let h = self.take(hlen)?;
            let field = if hlen >= 3 { u32::from_be_bytes([0, h[0], h[1], h[2]]) } else { 0 };
            let ext_here = {
                let st = self.chunks.entry(csid).or_default();
                if fmt < 3 { field == 0xFF_FFFF } else { st.ext }
            };
            let ext = if ext_here { Some(u32::from_be_bytes(self.take(4)?.try_into().expect("4"))) } else { None };
            let chunk_in = self.chunk_in;
            let st = self.chunks.entry(csid).or_default();
            let starting = st.buf.is_empty();
            match fmt {
                0 => {
                    st.len = u32::from_be_bytes([0, h[3], h[4], h[5]]);
                    st.type_id = h[6];
                    st.msid = u32::from_le_bytes([h[7], h[8], h[9], h[10]]);
                    st.ts = ext.unwrap_or(field);
                    st.delta = 0;
                    st.ext = ext_here;
                    st.buf.clear();
                }
                1 | 2 => {
                    if fmt == 1 {
                        st.len = u32::from_be_bytes([0, h[3], h[4], h[5]]);
                        st.type_id = h[6];
                    }
                    st.delta = ext.unwrap_or(field);
                    st.ts = st.ts.wrapping_add(st.delta);
                    st.ext = ext_here;
                    st.buf.clear();
                }
                _ => {
                    if starting {
                        st.ts = st.ts.wrapping_add(st.delta);
                    }
                }
            }
            let len = st.len as usize;
            if len > 32 << 20 {
                return Err(Error::Invalid("an RTMP message too large".into()));
            }
            let n = chunk_in.min(len - st.buf.len());
            let data = self.take(n)?;
            let st = self.chunks.get_mut(&csid).expect("entry");
            st.buf.extend_from_slice(&data);
            let done = st.buf.len() >= len;
            let m = done.then(|| Message { type_id: st.type_id, ts: st.ts, data: std::mem::take(&mut st.buf) });
            self.ack()?;
            if let Some(m) = m {
                return Ok(m);
            }
        }
    }

    fn ack(&mut self) -> Result<()> {
        if self.inc.total - self.acked >= self.window as u64 / 2 {
            self.acked = self.inc.total;
            self.send(2, 3, 0, &(self.inc.total as u32).to_be_bytes())?;
        }
        Ok(())
    }

    /// A control, command or data message (not audio or video).
    fn handle(&mut self, m: Message) -> Result<()> {
        let d = &m.data;
        match m.type_id {
            1 if d.len() >= 4 => {
                self.chunk_in = (u32::from_be_bytes([d[0], d[1], d[2], d[3]]) & 0x7fff_ffff).max(1) as usize
            }
            2 if d.len() >= 4 => {
                self.chunks.remove(&u32::from_be_bytes([d[0], d[1], d[2], d[3]]));
            }
            4 if d.len() >= 2 => {
                let event = u16::from_be_bytes([d[0], d[1]]);
                match event {
                    // ping: answered with the same time
                    6 if d.len() >= 6 => {
                        let mut r = vec![0, 7];
                        r.extend_from_slice(&d[2..6]);
                        self.send(2, 4, 0, &r)?;
                    }
                    // stream EOF: the publisher went
                    1 if self.sid != 0 && d.len() >= 6 && u32::from_be_bytes([d[2], d[3], d[4], d[5]]) == self.sid => {
                        self.ended = true;
                    }
                    _ => {}
                }
            }
            5 if d.len() >= 4 => self.window = u32::from_be_bytes([d[0], d[1], d[2], d[3]]).max(1),
            6 => self.send(2, 5, 0, &OUR_WINDOW.to_be_bytes())?,
            20 | 17 => {
                let body = if m.type_id == 17 { d.get(1..).unwrap_or(&[]) } else { &d[..] };
                let v = amf_read(body);
                if v.first().and_then(Amf::str) == Some("onStatus") {
                    let code = v.get(3).and_then(|o| o.get("code")).and_then(Amf::str).unwrap_or("");
                    tracing::debug!("RTMP: {code}");
                    match code {
                        "NetStream.Play.StreamNotFound" | "NetStream.Play.Failed" | "NetStream.Play.BadName" => {
                            let why = v.get(3).and_then(|o| o.get("description")).and_then(Amf::str).unwrap_or(code);
                            return Err(io_other(format!("the RTMP server can't play it: {why}")));
                        }
                        "NetStream.Play.UnpublishNotify" | "NetStream.Play.Stop" | "NetStream.Play.Complete" => {
                            self.ended = true;
                        }
                        _ => {}
                    }
                }
            }
            18 | 15 => {
                let body = if m.type_id == 15 { d.get(1..).unwrap_or(&[]) } else { &d[..] };
                let v = amf_read(body);
                let mut it = v.iter();
                let mut name = it.next().and_then(Amf::str);
                if name == Some("@setDataFrame") {
                    name = it.next().and_then(Amf::str);
                }
                if name == Some("onMetaData")
                    && let Some(meta) = it.next()
                {
                    self.metadata = Some(meta.clone());
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Reads messages until a media one: (is video, time in ms, body). `None` when the stream ended.
    fn media(&mut self) -> Result<Option<(bool, i64, Vec<u8>)>> {
        loop {
            if self.ended {
                return Ok(None);
            }
            if let Some(h) = self.held.pop() {
                // (aggregate messages' parts, held in reverse)
                return Ok(Some((h.video, h.ts, h.data)));
            }
            let m = self.message()?;
            match m.type_id {
                8 | 9 => {
                    let ts = self.clock.next(m.ts as u64, 32);
                    return Ok(Some((m.type_id == 9, ts, m.data)));
                }
                22 => {
                    // aggregate: FLV tags, their times relative to the first one's
                    let mut parts = Vec::new();
                    let d = &m.data;
                    let mut i = 0;
                    let mut first: Option<u32> = None;
                    while i + 11 <= d.len() {
                        let t = d[i];
                        let size = u32::from_be_bytes([0, d[i + 1], d[i + 2], d[i + 3]]) as usize;
                        let ts = u32::from_be_bytes([d[i + 7], d[i + 4], d[i + 5], d[i + 6]]);
                        let Some(body) = d.get(i + 11..i + 11 + size) else { break };
                        let f = *first.get_or_insert(ts);
                        if t == 8 || t == 9 {
                            let at = self.clock.next(m.ts.wrapping_add(ts.wrapping_sub(f)) as u64, 32);
                            parts.push(Held { video: t == 9, ts: at, data: body.to_vec() });
                        }
                        i += 11 + size + 4;
                    }
                    parts.reverse();
                    self.held = parts;
                }
                _ => self.handle(m)?,
            }
        }
    }

    fn video_tag(&mut self, d: &[u8]) -> Tag {
        let Some(&b0) = d.first() else { return Tag::Skip("an empty video message") };
        if b0 & 0x80 == 0 {
            let frame_type = b0 >> 4;
            let codec = match b0 & 0x0f {
                7 => Codec::H264,
                12 => Codec::Hevc,
                _ => return Tag::Skip("a video codec Lightair doesn't read over RTMP"),
            };
            if frame_type == 5 || d.len() < 5 {
                return Tag::Skip("a video command frame");
            }
            let cts = si24(&d[2..5]);
            let body = Bytes::copy_from_slice(&d[5..]);
            return match d[1] {
                0 => Tag::Config(codec, body),
                1 => Tag::Frame { key: frame_type == 1, cts, data: body },
                _ => Tag::End,
            };
        }
        let frame_type = (b0 >> 4) & 7;
        let packet = b0 & 0x0f;
        if packet == 6 || packet == 7 {
            return Tag::Skip("multitrack or extended video messages (only the first track is read)");
        }
        if d.len() < 5 {
            return Tag::Skip("a short video message");
        }
        let codec = match &d[1..5] {
            b"avc1" => Codec::H264,
            b"hvc1" => Codec::Hevc,
            b"av01" => Codec::Av1,
            b"vp09" => Codec::Vp9,
            _ => return Tag::Skip("a video codec Lightair doesn't read over RTMP"),
        };
        if frame_type == 5 {
            return Tag::Skip("a video command frame");
        }
        let body = &d[5..];
        match packet {
            0 => Tag::Config(codec, Bytes::copy_from_slice(body)),
            1 if matches!(codec, Codec::H264 | Codec::Hevc) => {
                if body.len() < 3 {
                    return Tag::Skip("a short video message");
                }
                Tag::Frame { key: frame_type == 1, cts: si24(&body[..3]), data: Bytes::copy_from_slice(&body[3..]) }
            }
            1 | 3 => Tag::Frame { key: frame_type == 1, cts: 0, data: Bytes::copy_from_slice(body) },
            2 => Tag::End,
            _ => Tag::Skip("video metadata"),
        }
    }

    fn audio_tag(&mut self, d: &[u8]) -> Tag {
        let Some(&b0) = d.first() else { return Tag::Skip("an empty audio message") };
        match b0 >> 4 {
            10 => {
                if d.len() < 2 {
                    return Tag::Skip("a short audio message");
                }
                let body = Bytes::copy_from_slice(&d[2..]);
                if d[1] == 0 { Tag::Config(Codec::Aac, body) } else { Tag::Frame { key: true, cts: 0, data: body } }
            }
            9 => {
                let packet = b0 & 0x0f;
                if packet == 5 || packet == 7 {
                    return Tag::Skip("multitrack or extended audio messages (only the first track is read)");
                }
                if d.len() < 5 {
                    return Tag::Skip("a short audio message");
                }
                let codec = match &d[1..5] {
                    b"mp4a" => Codec::Aac,
                    b"Opus" => Codec::Opus,
                    _ => return Tag::Skip("an audio codec Lightair doesn't read over RTMP"),
                };
                let body = Bytes::copy_from_slice(&d[5..]);
                match packet {
                    0 => Tag::Config(codec, body),
                    1 => Tag::Frame { key: true, cts: 0, data: body },
                    2 => Tag::End,
                    _ => Tag::Skip("audio channel layout"),
                }
            }
            _ => Tag::Skip("an audio codec Lightair doesn't read over RTMP (only AAC and Opus)"),
        }
    }

    fn meta_says(&self, key: &str) -> Option<bool> {
        let m = self.metadata.as_ref()?;
        if let Some(v) = m.get(key).and_then(Amf::num) {
            return Some(v != 0.0);
        }
        let codec_key = if key == "hasVideo" { "videocodecid" } else { "audiocodecid" };
        match m.get(codec_key) {
            Some(Amf::Number(n)) => Some(*n != 0.0),
            Some(Amf::Str(s)) => Some(!s.is_empty()),
            _ => Some(false),
        }
    }

    /// Plays until each kind of media the stream carries has its sequence header; the tracks.
    fn wait_tracks(&mut self) -> Result<Vec<Track>> {
        let until = Instant::now() + TRACKS_WAIT;
        let mut first_media: Option<Instant> = None;
        let mut early: Vec<(bool, i64, Vec<u8>)> = Vec::new();
        loop {
            let want_v = self.meta_says("hasVideo");
            let want_a = self.meta_says("hasAudio");
            let have_v = self.video_cfg.is_some();
            let have_a = self.audio_cfg.is_some();
            let ready = match (want_v, want_a) {
                (Some(v), Some(a)) => (!v || have_v) && (!a || have_a) && (have_v || have_a),
                _ => {
                    (have_v && have_a)
                        || ((have_v || have_a) && first_media.is_some_and(|t| t.elapsed() > OTHER_KIND_WAIT))
                }
            };
            if ready || (Instant::now() > until && (have_v || have_a)) {
                break;
            }
            if Instant::now() > until {
                return Err(io_other("the RTMP stream sent no pictures or sound"));
            }
            let Some((video, ts, data)) = self.media()? else {
                return Err(io_other("the RTMP stream ended before it started"));
            };
            first_media.get_or_insert_with(Instant::now);
            let tag = if video { self.video_tag(&data) } else { self.audio_tag(&data) };
            match tag {
                Tag::Config(c, b) if video => self.video_cfg = Some((c, b)),
                Tag::Config(c, b) => self.audio_cfg = Some((c, b)),
                Tag::Frame { .. } => early.push((video, ts, data)),
                _ => {}
            }
        }
        let mut tracks = Vec::new();
        if let Some((codec, cfg)) = self.video_cfg.clone() {
            match live::video_track(tracks.len(), 9, codec.clone(), cfg, Timebase::MILLIS) {
                Some(mut t) => {
                    let fps = self.metadata.as_ref().and_then(|m| m.get("framerate")).and_then(Amf::num).unwrap_or(0.0);
                    if let Some(v) = t.video.as_mut()
                        && v.frame_rate.is_none()
                        && fps > 0.0
                    {
                        v.frame_rate = Some(Rational::new((fps * 1000.0).round() as u32, 1000));
                    }
                    let rate = t.video.as_ref().and_then(|v| v.frame_rate).map(|r| r.as_f64()).unwrap_or(0.0);
                    self.frame_ms = if rate > 0.0 { (1000.0 / rate).round() as i64 } else { 0 };
                    self.video = Some(t.index);
                    self.video_codec = Some(codec);
                    tracks.push(t);
                }
                None => self.warn_once("the picture's sequence header couldn't be read"),
            }
        }
        if let Some((codec, cfg)) = self.audio_cfg.clone() {
            let cfg = if codec == Codec::Opus && !cfg.starts_with(b"OpusHead") { live::opus_head(2, 0) } else { cfg };
            match live::audio_track(tracks.len(), 8, codec, cfg, Timebase::MILLIS) {
                Some(t) => {
                    let a = t.audio.as_ref().expect("audio");
                    self.audio_ms = if a.frame_samples > 0 && a.rate > 0 {
                        (a.frame_samples as i64 * 1000 + a.rate as i64 / 2) / a.rate as i64
                    } else {
                        0
                    };
                    self.audio = Some(t.index);
                    tracks.push(t);
                }
                None => self.warn_once("the sound's sequence header couldn't be read"),
            }
        }
        if tracks.is_empty() {
            return Err(Error::Invalid("the RTMP stream's codecs couldn't be read".into()));
        }
        for (video, ts, data) in early {
            self.convert(video, ts, &data);
        }
        Ok(tracks)
    }

    /// A media message into a packet on the queue.
    fn convert(&mut self, video: bool, ts: i64, data: &[u8]) {
        let tag = if video { self.video_tag(data) } else { self.audio_tag(data) };
        match tag {
            Tag::Frame { key, cts, data } => {
                let Some(track) = (if video { self.video } else { self.audio }) else { return };
                if data.is_empty() {
                    return;
                }
                let key = key || (video && self.video_codec.as_ref().is_some_and(|c| live::is_keyframe(c, &data)));
                self.queue.push_back(Packet {
                    track,
                    pts: ts + cts as i64,
                    dts: ts,
                    duration: if video { self.frame_ms } else { self.audio_ms },
                    keyframe: !video || key,
                    data,
                    alpha: None,
                });
            }
            Tag::Config(_, cfg) => {
                let same =
                    if video { self.video_cfg.as_ref() } else { self.audio_cfg.as_ref() }.map(|(_, c)| c == &cfg);
                if same == Some(false) {
                    self.warn_once(
                        "the stream's codec settings changed; pictures may not decode until it's started again",
                    );
                }
            }
            Tag::End => {}
            Tag::Skip(why) => self.warn_once(why),
        }
    }
}

fn si24(b: &[u8]) -> i32 {
    ((((b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32) << 8) as i32) >> 8
}

impl PacketSource for Session {
    fn next(&mut self) -> Result<Option<Packet>> {
        loop {
            if let Some(p) = self.queue.pop_front() {
                return Ok(Some(p));
            }
            let Some((video, ts, data)) = self.media()? else { return Ok(None) };
            self.convert(video, ts, &data);
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.sid != 0 {
            let msg = command("deleteStream", 0.0, &[Amf::Null, Amf::Number(self.sid as f64)]);
            let _ = self.send(3, 20, 0, &msg);
        }
    }
}

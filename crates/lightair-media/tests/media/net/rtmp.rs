//! RTMP played from a server run in the test (handshake, `connect`, `createStream`, `play`, then
//! FLV-tagged messages), the smallest server a client needs: pictures and sound come out with the
//! sequence headers' configuration and the stream's times.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;
use std::time::Duration;

use lightair_encode::audio_config::aac_specific_config;
use lightair_encode::nal::{avc_config, hevc_config};
use lightair_media::Codec;
use lightair_media::packet::TrackKind;

use super::kit::*;
use crate::support::bits::{Vui, h264_pps, hevc_main10_sps, hevc_pps, hevc_vps};

// ------------------------------------------------------------------------------ AMF0, written

pub enum Amf {
    Num(f64),
    Str(&'static str),
    Obj(Vec<(&'static str, Amf)>),
    Null,
}

fn amf(out: &mut Vec<u8>, v: &Amf) {
    let key = |out: &mut Vec<u8>, k: &str| {
        out.extend_from_slice(&(k.len() as u16).to_be_bytes());
        out.extend_from_slice(k.as_bytes());
    };
    match v {
        Amf::Num(n) => {
            out.push(0);
            out.extend_from_slice(&n.to_be_bytes());
        }
        Amf::Str(s) => {
            out.push(2);
            key(out, s);
        }
        Amf::Obj(kv) => {
            out.push(3);
            for (k, v) in kv {
                key(out, k);
                amf(out, v);
            }
            out.extend_from_slice(&[0, 0, 9]);
        }
        Amf::Null => out.push(5),
    }
}

fn amf_values(values: &[Amf]) -> Vec<u8> {
    let mut out = Vec::new();
    for v in values {
        amf(&mut out, v);
    }
    out
}

/// A string at `at` in AMF0 bytes (type 2), and where it ends.
fn amf_string_at(d: &[u8], at: usize) -> Option<(String, usize)> {
    if *d.get(at)? != 2 {
        return None;
    }
    let n = u16::from_be_bytes([*d.get(at + 1)?, *d.get(at + 2)?]) as usize;
    let s = String::from_utf8_lossy(d.get(at + 3..at + 3 + n)?).into_owned();
    Some((s, at + 3 + n))
}

// ---------------------------------------------------------------------------------- the server

/// What the server saw the client do.
#[derive(Debug, PartialEq)]
pub enum Event {
    Connect {
        app: String,
    },
    Play {
        name: String,
    },
    /// The client answered a ping with the same time.
    Pong(u32),
}

struct Chunks {
    len: usize,
    type_id: u8,
    msid: u32,
    buf: Vec<u8>,
}

pub struct Msg {
    pub type_id: u8,
    pub data: Vec<u8>,
}

/// One client connection, from the server's side.
pub struct Conn {
    tcp: TcpStream,
    chunk_in: usize,
    chunk_out: usize,
    streams: HashMap<u32, Chunks>,
    quit: Arc<AtomicBool>,
    events: Sender<Event>,
}

impl Conn {
    fn read_exact(&mut self, n: usize) -> io::Result<Vec<u8>> {
        let mut out = vec![0u8; n];
        let mut at = 0;
        while at < n {
            if self.quit.load(Ordering::SeqCst) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "the test is over"));
            }
            match self.tcp.read(&mut out[at..]) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(k) => at += k,
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }

    /// The next whole message from the client (chunk streams put together).
    pub fn message(&mut self) -> io::Result<Msg> {
        loop {
            let b0 = self.read_exact(1)?[0];
            let (fmt, csid) = (b0 >> 6, (b0 & 0x3f) as u32);
            let hlen = [11, 7, 3, 0][fmt as usize];
            let h = self.read_exact(hlen)?;
            let ext = hlen >= 3 && h[..3] == [0xFF, 0xFF, 0xFF];
            if ext {
                self.read_exact(4)?;
            }
            let chunk_in = self.chunk_in;
            let st = self.streams.entry(csid).or_insert(Chunks { len: 0, type_id: 0, msid: 0, buf: vec![] });
            if fmt <= 1 {
                st.len = u32::from_be_bytes([0, h[3], h[4], h[5]]) as usize;
                st.type_id = h[6];
            }
            if fmt == 0 {
                st.msid = u32::from_le_bytes([h[7], h[8], h[9], h[10]]);
            }
            let want = chunk_in.min(st.len - st.buf.len());
            let body = self.read_exact(want)?;
            let st = self.streams.get_mut(&csid).expect("there");
            st.buf.extend_from_slice(&body);
            if st.buf.len() >= st.len {
                return Ok(Msg { type_id: st.type_id, data: std::mem::take(&mut st.buf) });
            }
        }
    }

    pub fn send(&mut self, csid: u8, type_id: u8, msid: u32, ts: u32, payload: &[u8]) -> io::Result<()> {
        let mut out = vec![csid];
        out.extend_from_slice(&ts.to_be_bytes()[1..]);
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..]);
        out.push(type_id);
        out.extend_from_slice(&msid.to_le_bytes());
        for (i, c) in payload.chunks(self.chunk_out).enumerate() {
            if i > 0 {
                out.push(0xC0 | csid);
            }
            out.extend_from_slice(c);
        }
        self.tcp.write_all(&out)
    }

    pub fn video(&mut self, ts: u32, body: &[u8]) -> io::Result<()> {
        self.send(6, 9, 1, ts, body)
    }

    pub fn audio(&mut self, ts: u32, body: &[u8]) -> io::Result<()> {
        self.send(7, 8, 1, ts, body)
    }

    /// Several tags in one aggregate message (RTMP type 22); each is (is video, time, body).
    pub fn aggregate(&mut self, parts: &[(bool, u32, Vec<u8>)]) -> io::Result<()> {
        let mut out = Vec::new();
        for (video, ts, body) in parts {
            out.push(if *video { 9 } else { 8 });
            out.extend_from_slice(&(body.len() as u32).to_be_bytes()[1..]);
            out.extend_from_slice(&ts.to_be_bytes()[1..]);
            out.push((ts >> 24) as u8);
            out.extend_from_slice(&[0, 0, 0]);
            out.extend_from_slice(body);
            out.extend_from_slice(&(11 + body.len() as u32).to_be_bytes());
        }
        self.send(6, 22, 1, parts[0].1, &out)
    }

    pub fn status(&mut self, level: &'static str, code: &'static str, description: &'static str) -> io::Result<()> {
        let info = Amf::Obj(vec![
            ("level", Amf::Str(level)),
            ("code", Amf::Str(code)),
            ("description", Amf::Str(description)),
        ]);
        self.send(5, 20, 1, 0, &amf_values(&[Amf::Str("onStatus"), Amf::Num(0.0), Amf::Null, info]))
    }

    pub fn metadata(&mut self, props: Vec<(&'static str, Amf)>) -> io::Result<()> {
        self.send(5, 18, 1, 0, &amf_values(&[Amf::Str("onMetaData"), Amf::Obj(props)]))
    }

    /// A ping request (user control event 6) with this time.
    pub fn ping(&mut self, time: u32) -> io::Result<()> {
        let mut d = vec![0, 6];
        d.extend_from_slice(&time.to_be_bytes());
        self.send(2, 4, 0, 0, &d)
    }

    /// Reads what the client says until it hangs up or the test ends, telling the test of pongs.
    pub fn listen(&mut self) {
        while let Ok(m) = self.message() {
            if m.type_id == 4 && m.data.len() >= 6 && m.data[..2] == [0, 7] {
                let t = u32::from_be_bytes([m.data[2], m.data[3], m.data[4], m.data[5]]);
                let _ = self.events.send(Event::Pong(t));
            }
        }
    }

    /// The handshake and the commands up to `play`.
    fn open(&mut self) -> io::Result<()> {
        let c0c1 = self.read_exact(1537)?;
        let s1: Vec<u8> = (0..1536).map(|i| (i % 251) as u8).collect();
        let mut hello = vec![3u8];
        hello.extend_from_slice(&s1);
        hello.extend_from_slice(&c0c1[1..]); // S2 echoes C1
        self.tcp.write_all(&hello)?;
        self.read_exact(1536)?; // C2
        loop {
            let m = self.message()?;
            match m.type_id {
                1 => {
                    self.chunk_in =
                        (u32::from_be_bytes([m.data[0], m.data[1], m.data[2], m.data[3]]) & 0x7fff_ffff) as usize
                }
                20 => {
                    let Some((name, at)) = amf_string_at(&m.data, 0) else { continue };
                    let txn = f64::from_be_bytes(m.data[at + 1..at + 9].try_into().expect("a number"));
                    match name.as_str() {
                        "connect" => {
                            // the command object's `app` property
                            let key = b"\x00\x03app";
                            let app = m
                                .data
                                .windows(key.len())
                                .position(|w| w == key)
                                .and_then(|i| amf_string_at(&m.data, i + key.len()))
                                .map(|(s, _)| s)
                                .unwrap_or_default();
                            let _ = self.events.send(Event::Connect { app });
                            self.send(2, 5, 0, 0, &2_500_000u32.to_be_bytes())?;
                            let mut bw = 2_500_000u32.to_be_bytes().to_vec();
                            bw.push(2);
                            self.send(2, 6, 0, 0, &bw)?;
                            self.send(2, 1, 0, 0, &512u32.to_be_bytes())?;
                            self.chunk_out = 512;
                            let props = Amf::Obj(vec![("fmsVer", Amf::Str("test/1,0"))]);
                            let info = Amf::Obj(vec![
                                ("level", Amf::Str("status")),
                                ("code", Amf::Str("NetConnection.Connect.Success")),
                            ]);
                            self.send(3, 20, 0, 0, &amf_values(&[Amf::Str("_result"), Amf::Num(txn), props, info]))?;
                        }
                        "createStream" => {
                            self.send(
                                3,
                                20,
                                0,
                                0,
                                &amf_values(&[Amf::Str("_result"), Amf::Num(txn), Amf::Null, Amf::Num(1.0)]),
                            )?;
                        }
                        "play" => {
                            // name, transaction, null, the stream's name
                            if let Some((stream, _)) = amf_string_at(&m.data, at + 9 + 1) {
                                let _ = self.events.send(Event::Play { name: stream });
                            }
                            self.send(2, 4, 0, 0, &[0, 0, 0, 0, 0, 1])?; // StreamBegin
                            self.status("status", "NetStream.Play.Start", "playing")?;
                            return Ok(());
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    }
}

/// An RTMP server on the loopback. `script(n, conn)` runs once the nth connection (from 0) has
/// asked to play: it sends the stream, and the connection closes when it returns.
pub struct RtmpServer {
    pub port: u16,
    pub events: Receiver<Event>,
    quit: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl RtmpServer {
    pub fn start(mut script: impl FnMut(usize, &mut Conn) -> io::Result<()> + Send + 'static) -> RtmpServer {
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
                let mut conn = Conn {
                    tcp,
                    chunk_in: 128,
                    chunk_out: 128,
                    streams: HashMap::new(),
                    quit: q.clone(),
                    events: events_tx.clone(),
                };
                if conn.open().is_ok() {
                    let _ = script(n, &mut conn);
                }
                n += 1;
            }
        });
        RtmpServer { port, events, quit, thread: Some(thread) }
    }

    pub fn url(&self, path: &str) -> String {
        format!("rtmp://127.0.0.1:{}/{path}", self.port)
    }
}

impl Drop for RtmpServer {
    fn drop(&mut self) {
        self.quit.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

// ------------------------------------------------------------------------------- FLV payloads

fn avcc() -> Vec<u8> {
    avc_config(&[sps(), h264_pps()]).expect("an avcC")
}

pub fn avc_header() -> Vec<u8> {
    [&[0x17, 0, 0, 0, 0][..], &avcc()].concat()
}

/// A picture of one slice NAL unit (`size` bytes, its first payload byte `tag`), length-prefixed.
pub fn slice(key: bool, tag: u8, size: usize) -> Vec<u8> {
    let mut nal = vec![if key { 0x65 } else { 0x41 }, tag];
    nal.extend((0..size).map(|i| (i * 7 + tag as usize) as u8));
    [&(nal.len() as u32).to_be_bytes()[..], &nal].concat()
}

/// A classic FLV video tag body for an H.264 picture with composition offset `cts`.
pub fn avc_frame(key: bool, cts: i32, nals: &[u8]) -> Vec<u8> {
    let mut v = vec![if key { 0x17 } else { 0x27 }, 1];
    v.extend_from_slice(&cts.to_be_bytes()[1..]);
    v.extend_from_slice(nals);
    v
}

pub fn aac_header() -> Vec<u8> {
    [&[0xAF, 0][..], &aac_specific_config(44100, 2)].concat()
}

pub fn aac_frame(tag: u8) -> Vec<u8> {
    vec![0xAF, 1, tag, 0x21, 0x22, 0x23]
}

const KEY_EVERY: usize = 5;

/// What the main script sends: (video?, time in ms, tag body, the picture's data and cts).
fn h264_aac_stream() -> Vec<(bool, u32, Vec<u8>)> {
    let mut all = Vec::new();
    for i in 0..30usize {
        let key = i % KEY_EVERY == 0;
        // some pictures are larger than a chunk, to cross chunk boundaries
        let size = if i % 4 == 0 { 1500 } else { 40 };
        all.push((true, 40 * i as u32, avc_frame(key, CTS[i % CTS.len()], &slice(key, i as u8, size))));
    }
    for k in 0..52usize {
        all.push((false, 23 * k as u32, aac_frame(k as u8)));
    }
    all.sort_by_key(|(video, ts, _)| (*ts, !*video));
    all
}

const CTS: [i32; 4] = [80, 160, 80, 120];

#[test]
fn h264_and_aac_come_out_as_the_stream_sent_them_with_their_times() {
    let g = Guard::new();
    let stream = h264_aac_stream();
    let sent = stream.clone();
    let server = RtmpServer::start(move |_, c| {
        c.ping(0x1234_5678)?;
        c.metadata(vec![
            ("width", Amf::Num(1920.0)),
            ("height", Amf::Num(1080.0)),
            ("videocodecid", Amf::Num(7.0)),
            ("audiocodecid", Amf::Num(10.0)),
        ])?;
        c.video(0, &avc_header())?;
        c.audio(0, &aac_header())?;
        // the middle of the stream arrives in aggregate messages
        let mut i = 0;
        while i < stream.len() {
            if (60..140).contains(&stream[i].1) && i + 3 <= stream.len() {
                c.aggregate(&stream[i..i + 3])?;
                i += 3;
            } else {
                let (video, ts, body) = &stream[i];
                if *video {
                    c.video(*ts, body)?
                } else {
                    c.audio(*ts, body)?
                }
                i += 1;
            }
        }
        c.listen();
        Ok(())
    });
    let mut d = lightair_media::net::open_with(&server.url("live/cam1?key=7"), g.stop()).expect("the input opens");

    let tracks: Vec<_> = d.tracks().iter().map(|t| (t.kind, t.codec.clone())).collect();
    assert_eq!(tracks, [(TrackKind::Video, Codec::H264), (TrackKind::Audio, Codec::Aac)]);
    let cfg = lightair_media::headers::h264::parse_avcc(&d.tracks()[0].config).expect("a usable avcC");
    assert_eq!(cfg.sps[0][..], sps()[..], "the sequence header's SPS");
    assert_eq!(cfg.pps[0][..], h264_pps()[..], "the sequence header's PPS");
    let v = d.tracks()[0].video.clone().expect("video");
    assert_eq!((v.width, v.height), (1920, 1080));
    let a = d.tracks()[1].audio.clone().expect("audio");
    assert_eq!((a.rate, a.channels), (44100, 2));

    let got = read_until(&mut *d, |p| p.len() >= sent.len());
    // sound and pictures keep the order and times the server gave them, on one shifted clock
    let mut shift = None;
    let (mut vi, mut ai) = (0usize, 0usize);
    for (n, p) in got.iter().enumerate() {
        let (video, ts, body) = &sent[n];
        assert_eq!(d.tracks()[p.track].kind == TrackKind::Video, *video, "packet {n}: its kind");
        let s = *shift.get_or_insert(p.dts - *ts as i64);
        assert_eq!(p.dts, *ts as i64 + s, "packet {n}: decode time");
        if *video {
            let cts = CTS[vi % CTS.len()] as i64;
            assert_eq!(p.pts - p.dts, cts, "picture {vi}: composition offset");
            assert_eq!(p.keyframe, vi % KEY_EVERY == 0, "picture {vi}: key frame");
            assert_eq!(&p.data[..], &body[5..], "picture {vi}: the NAL units");
            vi += 1;
        } else {
            assert_eq!(&p.data[..], &body[2..], "frame {ai}: the AAC frame");
            assert!(p.keyframe);
            ai += 1;
        }
    }
    // it answered the server's ping, and said which application and stream it wanted
    let mut seen = Vec::new();
    while seen.len() < 3 {
        seen.push(server.events.recv_timeout(Duration::from_secs(10)).expect("the server saw the client"));
    }
    assert!(seen.contains(&Event::Connect { app: "live".into() }), "{seen:?}");
    assert!(seen.contains(&Event::Play { name: "cam1?key=7".into() }), "{seen:?}");
    assert!(seen.contains(&Event::Pong(0x1234_5678)), "{seen:?}");
}

/// An Enhanced RTMP video tag (FourCC): the frame type, the packet type, the codec, the body.
fn enhanced(frame_type: u8, packet: u8, fourcc: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut v = vec![0x80 | frame_type << 4 | packet];
    v.extend_from_slice(fourcc);
    v.extend_from_slice(body);
    v
}

#[test]
fn enhanced_rtmp_hevc_is_read_from_its_hvc1_sequence_header() {
    let g = Guard::new();
    let sps = hevc_main10_sps(Vui { timing: Some((1, 50)), ..Vui::default() }, 0);
    let hvcc = hevc_config(&[hevc_vps(), sps, hevc_pps()]).expect("an hvcC");
    let hvcc2 = hvcc.clone();
    // IDR_W_RADL then trailing pictures: a coded frame with its offset, and one without (type 3)
    let nal = |t: u8, tag: u8| -> Vec<u8> {
        let n = [t << 1, 1, tag, 0x55, 0x66];
        [&(n.len() as u32).to_be_bytes()[..], &n].concat()
    };
    let frames = [
        (0u32, true, 1u8, 40i32, nal(19, 0)),
        (40, false, 1, 40, nal(1, 1)),
        (80, false, 3, 0, nal(1, 2)),
        (120, false, 3, 0, nal(1, 3)),
    ];
    let sent = frames.clone();
    let server = RtmpServer::start(move |_, c| {
        c.metadata(vec![("videocodecid", Amf::Str("hvc1"))])?;
        c.video(0, &enhanced(1, 0, b"hvc1", &hvcc2))?;
        for (ts, key, packet, cts, nals) in &frames {
            let body = if *packet == 1 { [&cts.to_be_bytes()[1..], &nals[..]].concat() } else { nals.clone() };
            c.video(*ts, &enhanced(if *key { 1 } else { 2 }, *packet, b"hvc1", &body))?;
        }
        c.listen();
        Ok(())
    });
    let mut d = lightair_media::net::open_with(&server.url("live/hevc"), g.stop()).expect("the input opens");
    assert_eq!(d.tracks().len(), 1);
    assert_eq!(d.tracks()[0].codec, Codec::Hevc);
    assert_eq!(&d.tracks()[0].config[..], &hvcc[..], "the sequence header's own record");
    let v = d.tracks()[0].video.clone().expect("video");
    assert_eq!((v.width, v.height, v.bit_depth), (1920, 1080, 10));
    let got = read_until(&mut *d, |p| p.len() >= sent.len());
    let s = got[0].dts;
    for (p, (ts, key, _, cts, nals)) in got.iter().zip(&sent) {
        assert_eq!((p.dts - s, p.pts - p.dts, p.keyframe), (*ts as i64, *cts as i64, *key), "picture at {ts} ms");
        assert_eq!(&p.data[..], &nals[..]);
    }
}

#[test]
fn a_stream_the_server_cant_play_is_an_error_with_its_reason() {
    let g = Guard::new();
    let server = RtmpServer::start(|_, c| {
        c.status("error", "NetStream.Play.StreamNotFound", "no stream called that is published")?;
        c.listen();
        Ok(())
    });
    let err = match lightair_media::net::open_with(&server.url("live/missing"), g.stop()) {
        Ok(_) => panic!("a stream that isn't there opened"),
        Err(e) => e.to_string(),
    };
    assert!(err.contains("no stream called that is published"), "{err}");
}

//! What the live network inputs share: one [`Demuxer`] over a run of connections
//! ([`LiveDemuxer`]: a dropped or silent source is connected to again until the caller stops,
//! the new connection's times continuing the timeline where the wall clock is), the byte pipe the
//! MPEG-TS inputs read from ([`Pipe`]), the tracks built from codec configuration records, and a
//! TCP or TLS connection read with a deadline.

use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use bytes::Bytes;

use crate::demux::{Demuxer, Metadata, SeekMode, Source};
use crate::headers;
use crate::packet::{AudioInfo, Codec, Colour, Packet, Rotation, Track, TrackKind, VideoInfo};
use crate::sniff::Format;
use crate::time::{Rational, Timebase};
use crate::{Error, Result};

/// How long a source that was sending may stay silent before it counts as gone.
pub(crate) const SILENCE: Duration = Duration::from_secs(2);
/// How long connecting to a server may take.
pub(crate) const CONNECT: Duration = Duration::from_secs(5);
/// The step every wait is cut into, to see a stop.
pub(crate) const STEP: Duration = Duration::from_millis(100);
/// Where the first connection's first packet lands: far enough from 0 that no track of it starts
/// before 0 (a negative time means "decode, don't show").
const START_NS: i64 = 5_000_000_000;
/// How far behind the player's clock a packet may come before the timeline moves on.
const BEHIND_NS: i64 = 250_000_000;
const RETRY_FIRST: Duration = Duration::from_millis(500);
const RETRY_MOST: Duration = Duration::from_secs(5);

pub(crate) fn io_other(msg: impl Into<String>) -> Error {
    Error::Io(io::Error::other(msg.into()))
}

pub(crate) fn stopped(stop: &AtomicBool) -> bool {
    stop.load(Ordering::Relaxed)
}

/// Sleeps `d` in steps, false when stopped meanwhile.
pub(crate) fn nap(d: Duration, stop: &AtomicBool) -> bool {
    let until = Instant::now() + d;
    while Instant::now() < until {
        if stopped(stop) {
            return false;
        }
        std::thread::sleep(STEP.min(until.saturating_duration_since(Instant::now())));
    }
    !stopped(stop)
}

/// The error for a wait that was stopped.
pub(crate) fn stopped_err() -> Error {
    Error::Io(io::Error::new(io::ErrorKind::Interrupted, "stopped"))
}

// ---------------------------------------------------------------------------------- the URL

/// A network URL's parts: `scheme://[user[:password]@]host[:port][/path][?query]`.
#[derive(Debug, Clone)]
pub(crate) struct Url {
    pub scheme: String,
    pub user: Option<String>,
    pub password: Option<String>,
    pub host: String,
    pub port: Option<u16>,
    /// From the `/` after the authority, without the query (empty when there is none).
    pub path: String,
    /// After the `?`, without it.
    pub query: String,
}

impl Url {
    pub fn parse(s: &str) -> Result<Url> {
        let bad = || Error::Invalid(format!("not a URL Lightair reads: {s}"));
        let (scheme, rest) = s.split_once("://").ok_or_else(bad)?;
        let (rest, query) = match rest.split_once('?') {
            Some((a, q)) => (a, q.to_string()),
            None => (rest, String::new()),
        };
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], rest[i..].to_string()),
            None => (rest, String::new()),
        };
        let (userinfo, hostport) = match authority.rsplit_once('@') {
            Some((u, h)) => (Some(u), h),
            None => (None, authority),
        };
        let (user, password) = match userinfo {
            Some(u) => match u.split_once(':') {
                Some((a, b)) => (Some(percent_decode(a)), Some(percent_decode(b))),
                None => (Some(percent_decode(u)), None),
            },
            None => (None, None),
        };
        let (host, port) = if let Some(h) = hostport.strip_prefix('[') {
            // [IPv6]:port
            let (h, after) = h.split_once(']').ok_or_else(bad)?;
            let port = after.strip_prefix(':').map(|p| p.parse::<u16>().map_err(|_| bad())).transpose()?;
            (h.to_string(), port)
        } else {
            match hostport.rsplit_once(':') {
                Some((h, p)) if !p.is_empty() => (h.to_string(), Some(p.parse::<u16>().map_err(|_| bad())?)),
                Some((h, _)) => (h.to_string(), None),
                None => (hostport.to_string(), None),
            }
        };
        Ok(Url { scheme: scheme.to_ascii_lowercase(), user, password, host, port, path, query })
    }

    /// A query parameter's value (the first with that name), percent-decoded.
    pub fn param(&self, name: &str) -> Option<String> {
        self.query.split('&').find_map(|kv| {
            let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
            k.eq_ignore_ascii_case(name).then(|| percent_decode(v))
        })
    }
}

pub(crate) fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(v) = u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16)
        {
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ------------------------------------------------------------------------ the connection

/// A TCP connection, in TLS for `rtmps://` and `rtsps://`, read in steps so a stop is seen.
pub(crate) enum Conn {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

fn tls_config() -> Arc<rustls::ClientConfig> {
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            use rustls_platform_verifier::BuilderVerifierExt;
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let config = rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .expect("TLS 1.2 and 1.3 are supported")
                .with_platform_verifier()
                .expect("the system's certificate verifier")
                .with_no_client_auth();
            Arc::new(config)
        })
        .clone()
}

impl Conn {
    /// Connects to `host:port` (each address it resolves to in turn), in TLS when `tls`.
    pub fn open(host: &str, port: u16, tls: bool, stop: &AtomicBool) -> Result<Conn> {
        let addrs: Vec<_> = (host, port).to_socket_addrs()?.collect();
        let mut last = io::Error::new(io::ErrorKind::NotFound, format!("{host} wasn't found"));
        let mut tcp = None;
        for a in addrs {
            if stopped(stop) {
                return Err(stopped_err());
            }
            match TcpStream::connect_timeout(&a, CONNECT) {
                Ok(s) => {
                    tcp = Some(s);
                    break;
                }
                Err(e) => last = e,
            }
        }
        let tcp = tcp.ok_or(Error::Io(last))?;
        tcp.set_nodelay(true)?;
        tcp.set_read_timeout(Some(STEP))?;
        tcp.set_write_timeout(Some(CONNECT))?;
        if !tls {
            return Ok(Conn::Plain(tcp));
        }
        let name = rustls::pki_types::ServerName::try_from(host.to_string())
            .map_err(|_| Error::Invalid(format!("{host} isn't a server name for TLS")))?;
        let conn = rustls::ClientConnection::new(tls_config(), name).map_err(|e| io_other(e.to_string()))?;
        Ok(Conn::Tls(Box::new(rustls::StreamOwned::new(conn, tcp))))
    }

    /// Reads what's there, waiting at most one step (`Ok(None)`: nothing came in time; `Ok(Some(0))`:
    /// the connection was closed).
    pub fn read_some(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
        let r = match self {
            Conn::Plain(s) => s.read(buf),
            Conn::Tls(s) => s.read(buf),
        };
        match r {
            Ok(n) => Ok(Some(n)),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
                ) =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    pub fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
        match self {
            Conn::Plain(s) => s.write_all(data),
            Conn::Tls(s) => {
                s.write_all(data)?;
                s.flush()
            }
        }
    }
}

/// A connection's incoming bytes, buffered: what a protocol reader takes whole messages from.
pub(crate) struct Incoming {
    pub conn: Conn,
    buf: Vec<u8>,
    at: usize,
    /// Bytes received in all.
    pub total: u64,
    /// When anything last came in.
    pub last: Instant,
}

impl Incoming {
    pub fn new(conn: Conn) -> Incoming {
        Incoming { conn, buf: Vec::with_capacity(64 << 10), at: 0, total: 0, last: Instant::now() }
    }

    pub fn available(&self) -> &[u8] {
        &self.buf[self.at..]
    }

    pub fn consume(&mut self, n: usize) {
        self.at = (self.at + n).min(self.buf.len());
        if self.at == self.buf.len() {
            self.buf.clear();
            self.at = 0;
        } else if self.at > (1 << 20) {
            self.buf.drain(..self.at);
            self.at = 0;
        }
    }

    /// Reads once more (at most a step's wait). False when nothing came; an error when the
    /// connection closed, the caller stopped or nothing came for `silence`.
    pub fn more(&mut self, stop: &AtomicBool, silence: Duration) -> Result<bool> {
        if stopped(stop) {
            return Err(stopped_err());
        }
        let old = self.buf.len();
        self.buf.resize(old + (64 << 10), 0);
        let r = self.conn.read_some(&mut self.buf[old..]);
        let n = match r {
            Ok(Some(0)) => {
                self.buf.truncate(old);
                return Err(Error::Io(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "the server closed the connection",
                )));
            }
            Ok(Some(n)) => n,
            Ok(None) => 0,
            Err(e) => {
                self.buf.truncate(old);
                return Err(Error::Io(e));
            }
        };
        self.buf.truncate(old + n);
        if n == 0 {
            if self.last.elapsed() > silence {
                return Err(Error::Io(io::Error::new(io::ErrorKind::TimedOut, "nothing came from the server")));
            }
            return Ok(false);
        }
        self.total += n as u64;
        self.last = Instant::now();
        Ok(true)
    }

    /// Makes `n` bytes available.
    pub fn need(&mut self, n: usize, stop: &AtomicBool, silence: Duration) -> Result<()> {
        while self.available().len() < n {
            self.more(stop, silence)?;
        }
        Ok(())
    }

    /// The next `n` bytes, consumed.
    pub fn take(&mut self, n: usize, stop: &AtomicBool, silence: Duration) -> Result<Vec<u8>> {
        self.need(n, stop, silence)?;
        let v = self.available()[..n].to_vec();
        self.consume(n);
        Ok(v)
    }
}

// ------------------------------------------------------------------------------- the pipe

/// The sending end of a [`Pipe`]: what a network thread pushes received bytes into. A full pipe
/// (the reader stalled) drops what comes, as a live stream must.
#[derive(Clone)]
pub(crate) struct PipeIn {
    tx: SyncSender<Bytes>,
    closed: Arc<AtomicBool>,
}

impl PipeIn {
    /// Whether the pipe's reader is gone (the session is over).
    pub fn closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    /// False once the pipe's reader is gone.
    pub fn send(&self, b: Bytes) -> bool {
        match self.tx.try_send(b) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                tracing::debug!("network input: the reader fell behind; data dropped");
                true
            }
            Err(TrySendError::Disconnected(_)) => false,
        }
    }
}

/// A byte stream from a network thread as a forward-only [`Source`]: it waits for data (seeing a
/// stop), and ends when the sender is gone, when stopped, or once data has come and then nothing
/// more for [`SILENCE`].
pub(crate) struct Pipe {
    rx: Receiver<Bytes>,
    cur: Bytes,
    pos: u64,
    stop: Arc<AtomicBool>,
    started: bool,
    last: Instant,
    closed: Arc<AtomicBool>,
}

impl Drop for Pipe {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Relaxed);
    }
}

/// About 10 MB of 1316-byte datagrams.
const PIPE_CHUNKS: usize = 8192;

impl Pipe {
    pub fn new(stop: Arc<AtomicBool>) -> (PipeIn, Pipe) {
        let (tx, rx) = std::sync::mpsc::sync_channel(PIPE_CHUNKS);
        let closed = Arc::new(AtomicBool::new(false));
        let pipe =
            Pipe { rx, cur: Bytes::new(), pos: 0, stop, started: false, last: Instant::now(), closed: closed.clone() };
        (PipeIn { tx, closed }, pipe)
    }
}

impl Read for Pipe {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.cur.is_empty() {
            if stopped(&self.stop) {
                return Ok(0);
            }
            match self.rx.recv_timeout(STEP) {
                Ok(b) => {
                    self.cur = b;
                    self.started = true;
                    self.last = Instant::now();
                }
                Err(RecvTimeoutError::Timeout) => {
                    if self.started && self.last.elapsed() > SILENCE {
                        return Ok(0);
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return Ok(0),
            }
        }
        let n = buf.len().min(self.cur.len());
        buf[..n].copy_from_slice(&self.cur[..n]);
        self.cur = self.cur.slice(n..);
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for Pipe {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let target = match to {
            SeekFrom::Start(p) => p,
            SeekFrom::Current(d) => self.pos.checked_add_signed(d).unwrap_or(0),
            SeekFrom::End(_) => return Err(io::Error::new(io::ErrorKind::Unsupported, "a live stream has no end")),
        };
        if target < self.pos {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "a live stream can't go back"));
        }
        // forward: what's skipped is read and dropped
        let mut scratch = [0u8; 4096];
        while self.pos < target {
            let want = ((target - self.pos) as usize).min(scratch.len());
            if self.read(&mut scratch[..want])? == 0 {
                break;
            }
        }
        Ok(self.pos)
    }
}

impl Source for Pipe {
    fn len(&self) -> Option<u64> {
        None
    }
}

/// An MPEG transport stream read from a pipe as it comes, timestamps from its first sample.
pub(crate) fn ts_session(pipe: Pipe) -> Result<Box<dyn Demuxer>> {
    crate::demux::ts::TsDemuxer::open(Box::new(pipe), true).map(|d| Box::new(d) as Box<dyn Demuxer>)
}

// ---------------------------------------------------------------------------- the tracks

/// A video track from its codec's configuration record (`avcC`, `hvcC`, `av1C`, `vpcC`). `None`
/// when the record says nothing usable.
pub(crate) fn video_track(index: usize, id: u64, codec: Codec, config: Bytes, timebase: Timebase) -> Option<Track> {
    let params = headers::video_params(&codec, &config)?;
    let (width, height) = params.size?;
    let mut colour = params.colour.unwrap_or(Colour::UNSPECIFIED);
    if let Some(full) = params.full_range {
        colour.full_range = full;
    }
    Some(Track {
        index,
        id,
        kind: TrackKind::Video,
        codec,
        config,
        alpha_config: None,
        timebase,
        duration: None,
        samples: None,
        video: Some(VideoInfo {
            width,
            height,
            rotation: Rotation::None,
            flip: false,
            pixel_aspect: params.sample_aspect.unwrap_or(Rational::new(1, 1)),
            colour,
            frame_rate: params.frame_rate,
            bit_depth: params.bit_depth,
            chroma_shift: params.chroma_shift,
            alpha: false,
        }),
        audio: None,
        language: None,
        title: None,
        default: true,
    })
}

/// An audio track from its codec's configuration record (AAC's AudioSpecificConfig,
/// `OpusHead`).
pub(crate) fn audio_track(index: usize, id: u64, codec: Codec, config: Bytes, timebase: Timebase) -> Option<Track> {
    let params = headers::audio_params(&codec, &config)?;
    Some(Track {
        index,
        id,
        kind: TrackKind::Audio,
        codec,
        config,
        alpha_config: None,
        timebase,
        duration: None,
        samples: None,
        video: None,
        audio: Some(AudioInfo {
            rate: params.rate,
            channels: params.channels,
            bits: params.bits,
            frame_samples: params.frame_samples,
            priming: 0,
        }),
        language: None,
        title: None,
        default: true,
    })
}

/// An `OpusHead` for a stream that has none in band (RTP's Opus): `channels`, 48 kHz.
pub(crate) fn opus_head(channels: u8, pre_skip: u16) -> Bytes {
    let mut h = b"OpusHead".to_vec();
    h.push(1);
    h.push(channels.clamp(1, 2));
    h.extend_from_slice(&pre_skip.to_le_bytes());
    h.extend_from_slice(&48_000u32.to_le_bytes());
    h.extend_from_slice(&0i16.to_le_bytes());
    h.push(0);
    Bytes::from(h)
}

/// Whether a length-prefixed H.264 or HEVC access unit starts a picture that decodes on its own
/// (an IDR, an HEVC IRAP).
pub(crate) fn is_keyframe(codec: &Codec, data: &[u8]) -> bool {
    let mut i = 0;
    while i + 4 < data.len() {
        let n = u32::from_be_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]) as usize;
        let Some(&h) = data.get(i + 4) else { break };
        match codec {
            Codec::H264 if h & 0x1f == 5 => return true,
            Codec::Hevc if (16..=21).contains(&((h >> 1) & 0x3f)) => return true,
            _ => {}
        }
        i += 4 + n;
    }
    false
}

// ------------------------------------------------------------------------ the run of sessions

/// Makes one connection's demuxer (waiting for the source as long as it should, seeing the stop).
pub(crate) type Connect = Box<dyn FnMut(&Arc<AtomicBool>) -> Result<Box<dyn Demuxer>> + Send>;

/// A live input over a run of connections: when one ends (the source stopped, the network
/// dropped), it connects again (waiting longer each time, up to 5 s) until stopped. Each
/// connection's times are moved onto one timeline: the first starts at a fixed point, a later one
/// where the wall clock says it comes after the last, so a player's clock carries on. Pictures
/// after a reconnection start at a keyframe. It ends only when stopped, or when the source comes
/// back with something its decoders can't take (another codec or picture size).
pub struct LiveDemuxer {
    what: &'static str,
    connect: Connect,
    stop: Arc<AtomicBool>,
    inner: Option<Box<dyn Demuxer>>,
    format: Format,
    tracks: Vec<Track>,
    /// The connection's track → ours.
    map: Vec<Option<usize>>,
    selected: Option<Vec<usize>>,
    /// Added to the connection's times (ns), from its first packet.
    shift_ns: Option<i64>,
    /// The end of the latest packet handed out (ns), and when it was.
    last_end_ns: i64,
    last_wall: Option<Instant>,
    /// Each track's first packet's time less its arrival (ns since `epoch`): what the player's
    /// clock expects. A packet much later than that (the source restarted within a connection,
    /// a long stall) moves the timeline on to now.
    lead: Vec<Option<i64>>,
    epoch: Instant,
    need_key: Vec<bool>,
    errors: u32,
    retry: Duration,
    warnings: Vec<String>,
    ended: bool,
}

impl LiveDemuxer {
    /// Connects the first time: its error is the input's (nothing is retried yet).
    pub(crate) fn open(what: &'static str, mut connect: Connect, stop: Arc<AtomicBool>) -> Result<LiveDemuxer> {
        let inner = connect(&stop)?;
        let mut tracks = inner.tracks().to_vec();
        for (i, t) in tracks.iter_mut().enumerate() {
            t.index = i;
            t.duration = None;
            t.samples = None;
        }
        let n = tracks.len();
        let need_key = tracks.iter().map(|t| t.kind == TrackKind::Video).collect();
        Ok(LiveDemuxer {
            what,
            connect,
            stop,
            format: inner.format(),
            inner: Some(inner),
            tracks,
            map: (0..n).map(Some).collect(),
            selected: None,
            shift_ns: None,
            last_end_ns: 0,
            last_wall: None,
            lead: vec![None; n],
            epoch: Instant::now(),
            need_key,
            errors: 0,
            retry: RETRY_FIRST,
            warnings: Vec::new(),
            ended: false,
        })
    }

    fn warn(&mut self, s: impl Into<String>) {
        let s = s.into();
        tracing::info!("{}: {s}", self.what);
        if !self.warnings.contains(&s) && self.warnings.len() < 50 {
            self.warnings.push(s);
        }
    }

    /// Connects again, waiting between attempts. False when stopped (or nothing fits any more).
    fn reconnect(&mut self) -> bool {
        loop {
            if stopped(&self.stop) {
                return false;
            }
            match (self.connect)(&self.stop) {
                Ok(d) => {
                    if !self.adopt(d) {
                        return false;
                    }
                    self.retry = RETRY_FIRST;
                    return true;
                }
                Err(e) => {
                    if stopped(&self.stop) {
                        return false;
                    }
                    tracing::debug!("{}: not back yet ({e})", self.what);
                    if !nap(self.retry, &self.stop) {
                        return false;
                    }
                    self.retry = (self.retry * 2).min(RETRY_MOST);
                }
            }
        }
    }

    /// Takes a new connection's demuxer, its tracks matched to ours by kind and codec.
    fn adopt(&mut self, mut d: Box<dyn Demuxer>) -> bool {
        let mut map = vec![None; d.tracks().len()];
        let mut used = vec![false; self.tracks.len()];
        for (i, t) in d.tracks().iter().enumerate() {
            let Some(j) = self.tracks.iter().position(|o| !used[o.index] && o.kind == t.kind && o.codec == t.codec)
            else {
                continue;
            };
            let ours = &self.tracks[j];
            if let (Some(a), Some(b)) = (&ours.video, &t.video)
                && (a.width, a.height) != (b.width, b.height)
            {
                self.warn(format!(
                    "the stream came back at {}×{} (it was {}×{}); start it again to play it",
                    b.width, b.height, a.width, a.height
                ));
                self.ended = true;
                return false;
            }
            used[j] = true;
            map[i] = Some(j);
        }
        if map.iter().all(Option::is_none) {
            self.warn("the stream came back with other codecs; start it again to play it");
            self.ended = true;
            return false;
        }
        if let Some(sel) = &self.selected {
            let inner_sel: Vec<usize> =
                map.iter().enumerate().filter(|(_, m)| m.is_some_and(|j| sel.contains(&j))).map(|(i, _)| i).collect();
            d.select(&inner_sel);
        }
        self.map = map;
        self.inner = Some(d);
        self.shift_ns = None;
        for (k, t) in self.tracks.iter().enumerate() {
            self.need_key[k] = t.kind == TrackKind::Video;
        }
        self.warn("connected again");
        true
    }

    fn place(&mut self, mut p: Packet) -> Option<Packet> {
        let j = (*self.map.get(p.track)?)?;
        if self.selected.as_ref().is_some_and(|s| !s.contains(&j)) {
            return None;
        }
        if self.need_key[j] {
            if !p.keyframe {
                return None;
            }
            self.need_key[j] = false;
        }
        let tb = self.tracks[j].timebase;
        let shift_ns = match self.shift_ns {
            Some(s) => s,
            None => {
                let first = tb.to_ns(p.dts.min(p.pts));
                // a later connection starts where the player's clock is now (its relation to the
                // wall clock set by the first packets), never before what was handed out
                let now = self.epoch.elapsed().as_nanos().min(i64::MAX as u128) as i64;
                let base = match (self.last_wall, self.lead.iter().flatten().min()) {
                    (None, _) => START_NS,
                    (Some(_), Some(lead)) => self.last_end_ns.max(now + lead),
                    (Some(w), None) => self.last_end_ns + w.elapsed().as_nanos().min(i64::MAX as u128) as i64,
                };
                let s = base - first;
                self.shift_ns = Some(s);
                s
            }
        };
        // the timeline keeps up with the wall clock
        let wall = self.epoch.elapsed().as_nanos().min(i64::MAX as u128) as i64;
        let lead = tb.to_ns(p.pts.min(p.dts)).saturating_add(shift_ns) - wall;
        let shift_ns = match self.lead[j] {
            None => {
                self.lead[j] = Some(lead);
                shift_ns
            }
            Some(want) if want - lead > BEHIND_NS => {
                let s = shift_ns + (want - lead);
                tracing::debug!(
                    "{}: the stream fell {} ms behind; moved on to now",
                    self.what,
                    (want - lead) / 1_000_000
                );
                self.shift_ns = Some(s);
                s
            }
            Some(_) => shift_ns,
        };
        let shift = tb.from_ns(shift_ns);
        p.track = j;
        p.pts = p.pts.saturating_add(shift);
        p.dts = p.dts.saturating_add(shift);
        let end = tb.to_ns(p.pts.saturating_add(p.duration.max(0)));
        self.last_end_ns = self.last_end_ns.max(end);
        self.last_wall = Some(Instant::now());
        Some(p)
    }
}

impl Demuxer for LiveDemuxer {
    fn format(&self) -> Format {
        self.format
    }

    fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    fn duration_ns(&self) -> Option<i64> {
        None
    }

    fn select(&mut self, tracks: &[usize]) {
        self.selected = Some(tracks.to_vec());
        let inner_sel: Vec<usize> = self
            .map
            .iter()
            .enumerate()
            .filter(|(_, m)| m.is_some_and(|j| tracks.contains(&j)))
            .map(|(i, _)| i)
            .collect();
        if let Some(d) = self.inner.as_mut() {
            d.select(&inner_sel);
        }
    }

    fn read(&mut self) -> Result<Option<Packet>> {
        loop {
            if self.ended || stopped(&self.stop) {
                return Ok(None);
            }
            if self.inner.is_none() && !self.reconnect() {
                return Ok(None);
            }
            let r = self.inner.as_mut().expect("connected").read();
            match r {
                Ok(Some(p)) => {
                    self.errors = 0;
                    if let Some(p) = self.place(p) {
                        return Ok(Some(p));
                    }
                }
                Ok(None) => {
                    if stopped(&self.stop) {
                        return Ok(None);
                    }
                    self.warn("the stream stopped; waiting for it to come back");
                    self.inner = None;
                }
                Err(e) => {
                    if stopped(&self.stop) {
                        return Ok(None);
                    }
                    self.errors += 1;
                    if matches!(e, Error::Io(_)) || self.errors > 100 {
                        self.warn(format!("the stream was lost ({e}); waiting for it to come back"));
                        self.inner = None;
                    }
                }
            }
        }
    }

    fn seek(&mut self, _track: usize, _ts: i64, _mode: SeekMode) -> Result<i64> {
        Err(Error::Invalid("a live stream can't be sought".into()))
    }

    fn metadata(&self) -> Metadata {
        Metadata::default()
    }

    fn warnings(&self) -> Vec<String> {
        let mut w = self.warnings.clone();
        if let Some(d) = &self.inner {
            w.extend(d.warnings());
        }
        w
    }
}

// ------------------------------------------------------- a demuxer over packets made elsewhere

/// What a protocol session gives [`Packets`]: its tracks once known, then packets.
pub(crate) trait PacketSource: Send {
    /// The next packet (blocking, seeing the stop); `None` when the session is over.
    fn next(&mut self) -> Result<Option<Packet>>;
}

/// A [`Demuxer`] over a protocol session that makes packets itself (RTMP, RTSP).
pub(crate) struct Packets<S: PacketSource> {
    pub format: Format,
    pub tracks: Vec<Track>,
    pub source: S,
    pub selected: Option<Vec<usize>>,
}

impl<S: PacketSource> Demuxer for Packets<S> {
    fn format(&self) -> Format {
        self.format
    }

    fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    fn duration_ns(&self) -> Option<i64> {
        None
    }

    fn select(&mut self, tracks: &[usize]) {
        self.selected = Some(tracks.to_vec());
    }

    fn read(&mut self) -> Result<Option<Packet>> {
        loop {
            let Some(p) = self.source.next()? else { return Ok(None) };
            if self.selected.as_ref().is_none_or(|s| s.contains(&p.track)) {
                return Ok(Some(p));
            }
        }
    }

    fn seek(&mut self, _track: usize, _ts: i64, _mode: SeekMode) -> Result<i64> {
        Err(Error::Invalid("a live stream can't be sought".into()))
    }
}

/// Unwraps a timestamp of `bits` bits into a running 64-bit one, near the last.
#[derive(Default, Clone, Copy)]
pub(crate) struct Unwrap {
    last: Option<i64>,
}

impl Unwrap {
    pub fn next(&mut self, raw: u64, bits: u32) -> i64 {
        let span = 1i64 << bits;
        let raw = (raw & (span as u64 - 1)) as i64;
        let v = match self.last {
            None => raw,
            Some(last) => {
                let base = last - last.rem_euclid(span);
                let mut v = base + raw;
                if v - last > span / 2 {
                    v -= span;
                } else if last - v > span / 2 {
                    v += span;
                }
                v
            }
        };
        self.last = Some(v);
        v
    }
}

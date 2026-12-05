//! What the network tests share: a transport stream to send, a guard that bounds every test, and
//! the comparison of a live read with the same bytes read from a file.

#![allow(dead_code)]

use std::net::UdpSocket;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::Duration;

use lightair_media::packet::TrackKind;
use lightair_media::{Demuxer, Packet};

use crate::support::bits::{H264Sps, Vui, h264_pps};
use crate::support::ts::*;
use crate::support::{open, read_all};

pub const VIDEO_TICKS: u64 = 3600;
pub const AUDIO_TICKS: u64 = 2090;

pub fn sps() -> Vec<u8> {
    H264Sps {
        vui: Some(Vui { timing: Some((1, 50)), colour: Some((1, 1, 1)), ..Vui::default() }),
        ..H264Sps::high_1080p()
    }
    .nal()
}

/// A transport stream of `frames` H.264 pictures at 25 fps (a key frame every `gop`, each
/// picture's first payload byte its number from `first`) and the AAC frames between them.
pub fn ts_clip(first: usize, frames: usize, gop: usize) -> Vec<u8> {
    let mut mux = Mux::new();
    mux.psi(&[h264(VIDEO_PID), aac(AUDIO_PID)]);
    add_pictures(&mut mux, first, frames, gop);
    mux.out
}

/// More pictures and sound on an existing mux (times continue from picture number `first`).
pub fn add_pictures(mux: &mut Mux, first: usize, frames: usize, gop: usize) {
    add_pictures_at(mux, first, first, frames, gop)
}

/// Pictures numbered (tagged) from `tag_first` whose times are those of pictures from
/// `time_first`: a segment cut out of a stream, or one whose clock starts elsewhere.
pub fn add_pictures_at(mux: &mut Mux, tag_first: usize, time_first: usize, frames: usize, gop: usize) {
    let (sps, pps) = (sps(), h264_pps());
    for n in 0..frames {
        let i = time_first + n;
        let t = 90_000 + i as u64 * VIDEO_TICKS;
        let au = access_unit(n % gop == 0, &sps, &pps, (tag_first + n) as u8);
        mux.pes(VIDEO_PID, &pes(0xE0, t, Some(t), &au));
        // the sound that starts before the next picture
        let mut k = (i as u64 * VIDEO_TICKS).div_ceil(AUDIO_TICKS);
        while k * AUDIO_TICKS < (i as u64 + 1) * VIDEO_TICKS {
            let frame = adts(4, &[0x40 | (k as u8 & 0x3f), 0x21, 0x22, 0x23, 0x24, 0x25]);
            mux.pes(AUDIO_PID, &pes(0xC0, 90_000 + k * AUDIO_TICKS, None, &frame));
            k += 1;
        }
    }
}

/// A transport stream's PAT and PMT only, as a repeating table would send them.
pub fn psi_only() -> Vec<u8> {
    let mut mux = Mux::new();
    mux.psi(&[h264(VIDEO_PID), aac(AUDIO_PID)]);
    mux.out
}

/// 188 bytes of nothing (PID 0x1FFF): valid in any transport stream, ignored by every demuxer.
pub fn null_packet() -> Vec<u8> {
    let mut p = vec![0x47, 0x1F, 0xFF, 0x10];
    p.resize(188, 0xFF);
    p
}

/// What a test may run for at most: when the limit passes, or the guard is dropped, the stop
/// flag is set, so a stuck read ends and the input's threads go.
pub struct Guard {
    stop: Arc<AtomicBool>,
    done: Option<mpsc::Sender<()>>,
    watch: Option<JoinHandle<()>>,
}

impl Guard {
    pub fn new() -> Guard {
        Guard::within(Duration::from_secs(30))
    }

    pub fn within(limit: Duration) -> Guard {
        let stop = Arc::new(AtomicBool::new(false));
        let (done, rx) = mpsc::channel::<()>();
        let s = stop.clone();
        let watch = std::thread::spawn(move || {
            if let Err(RecvTimeoutError::Timeout) = rx.recv_timeout(limit) {
                s.store(true, Ordering::SeqCst);
            }
        });
        Guard { stop, done: Some(done), watch: Some(watch) }
    }

    pub fn stop(&self) -> Arc<AtomicBool> {
        self.stop.clone()
    }

    /// Whether the limit passed (or `end` was called).
    pub fn ended(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    pub fn end(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.done.take();
        if let Some(w) = self.watch.take() {
            let _ = w.join();
        }
    }
}

/// Opens a live input on a thread of its own (opening waits for the source).
pub fn open_live(url: &str, stop: &Arc<AtomicBool>) -> JoinHandle<lightair_media::Result<Box<dyn Demuxer>>> {
    let (url, stop) = (url.to_string(), stop.clone());
    std::thread::spawn(move || lightair_media::net::open_with(&url, stop))
}

/// A UDP port nobody holds right now.
pub fn free_udp_port() -> u16 {
    UdpSocket::bind("127.0.0.1:0").expect("a port").local_addr().expect("its address").port()
}

/// Reads packets until `want` says enough (it sees every packet so far); the packets. Fails if
/// the input ends first.
pub fn read_until(d: &mut dyn Demuxer, mut want: impl FnMut(&[Packet]) -> bool) -> Vec<Packet> {
    let mut got = Vec::new();
    while !want(&got) {
        match d.read().expect("a live input doesn't fail") {
            Some(p) => got.push(p),
            None => panic!("the input ended after {} packets", got.len()),
        }
    }
    got
}

/// The packets of one kind of track.
pub fn of_kind<'a>(d: &dyn Demuxer, packets: &'a [Packet], kind: TrackKind) -> Vec<&'a Packet> {
    packets.iter().filter(|p| d.tracks()[p.track].kind == kind).collect()
}

/// The packets the same bytes give read from a file: the oracle for what a live input yields.
pub fn from_file(bytes: &[u8]) -> (Box<dyn Demuxer>, Vec<Packet>) {
    let mut d = open(bytes.to_vec());
    let packets = read_all(&mut *d);
    (d, packets)
}

/// The packets of `kind` are the file's, in order: the same data and key frames, and times that
/// differ from the file's by one amount for the whole stream (the timeline starts elsewhere).
/// Returns that amount in nanoseconds, so a caller can check sound and pictures share it.
pub fn assert_same_packets(
    live: (&dyn Demuxer, &[Packet]),
    file: (&dyn Demuxer, &[Packet]),
    kind: TrackKind,
    count: usize,
) -> i64 {
    let a = of_kind(live.0, live.1, kind);
    let b = of_kind(file.0, file.1, kind);
    assert!(
        a.len() >= count && b.len() >= count,
        "{kind:?}: {} live and {} file packets, wanted {count}",
        a.len(),
        b.len()
    );
    let tl = live.0.tracks().iter().find(|t| t.kind == kind).expect("a live track").timebase;
    let tf = file.0.tracks().iter().find(|t| t.kind == kind).expect("a file track").timebase;
    let offset = tl.to_ns(a[0].pts) - tf.to_ns(b[0].pts);
    for (i, (x, y)) in a.iter().zip(&b).take(count).enumerate() {
        assert_eq!(x.data, y.data, "{kind:?} packet {i}: the data");
        assert_eq!(x.keyframe, y.keyframe, "{kind:?} packet {i}: key frame");
        let off = tl.to_ns(x.pts) - tf.to_ns(y.pts);
        assert!(
            (off - offset).abs() <= 1000,
            "{kind:?} packet {i}: time off by {off} ns, the first was off by {offset}"
        );
        let doff = tl.to_ns(x.dts) - tf.to_ns(y.dts);
        assert!((doff - offset).abs() <= 1000, "{kind:?} packet {i}: decode time off by {doff} ns, not {offset}");
    }
    offset
}

pub const PICTURES: usize = 30;

/// Reads `PICTURES` pictures and all the sound with them from an input that was sent `clip`, and
/// checks both kinds of track against the same bytes read from a file: the same packets, and
/// one shift of the clock for sound and pictures.
pub fn assert_clip(d: &mut dyn Demuxer, clip: &[u8]) {
    let (fd, file) = from_file(clip);
    let audio_in_file = of_kind(&*fd, &file, TrackKind::Audio).len();
    let tracks: Vec<_> = d.tracks().iter().map(|t| (t.kind, t.codec.clone())).collect();
    assert!(tracks.contains(&(TrackKind::Video, lightair_media::packet::Codec::H264)), "{tracks:?}");
    assert!(tracks.contains(&(TrackKind::Audio, lightair_media::packet::Codec::Aac)), "{tracks:?}");
    let kinds: Vec<TrackKind> = d.tracks().iter().map(|t| t.kind).collect();
    let live = read_until(d, |p| {
        let v = p.iter().filter(|x| kinds[x.track] == TrackKind::Video).count();
        v >= PICTURES && p.len() - v >= audio_in_file
    });
    let ov = assert_same_packets((&*d, &live), (&*fd, &file), TrackKind::Video, PICTURES);
    let oa = assert_same_packets((&*d, &live), (&*fd, &file), TrackKind::Audio, audio_in_file);
    assert!((ov - oa).abs() <= 1000, "sound and pictures moved by different amounts: {ov} and {oa} ns");
}

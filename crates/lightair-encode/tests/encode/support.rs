//! What the tests read their files back with: Lightair's own demuxers and decoders, and the
//! boxes of an MP4 as bytes where the file's layout is the behaviour.

#![allow(dead_code)]

use std::path::{Path, PathBuf};

use lightair_encode::{AudioFormat, Container, Packet as EncPacket, Recorder, RecorderOptions, TrackFormat, TrackSpec};
use lightair_media::decode::{AudioFrame, audio_decoder};
use lightair_media::{Demuxer, Packet, Timebase, Track, TrackKind};

/// A demuxer for a file the test wrote.
pub fn open(path: &Path) -> Box<dyn Demuxer> {
    lightair_media::demux::open(path).unwrap_or_else(|e| panic!("{} doesn't open: {e}", path.display()))
}

/// Every packet in the file's order.
pub fn read_all(d: &mut dyn Demuxer) -> Vec<Packet> {
    let mut out = Vec::new();
    while let Some(p) = d.read().expect("the file reads to its end") {
        out.push(p);
    }
    out
}

/// The first track of a kind.
pub fn track(d: &dyn Demuxer, kind: TrackKind) -> Track {
    d.tracks().iter().find(|t| t.kind == kind).unwrap_or_else(|| panic!("a {kind:?} track")).clone()
}

/// A track's length in samples at `rate` (its own timebase may be another).
pub fn samples_long(t: &Track, rate: u32) -> i64 {
    t.timebase.rescale(t.duration.expect("a known length"), Timebase::per_second(rate))
}

/// A file's first sound track as a player plays it: decoded, its priming dropped and cut at the
/// track's length.
pub fn played(path: &Path) -> (Track, Vec<f32>) {
    let mut d = open(path);
    let t = track(&*d, TrackKind::Audio);
    d.select(&[t.index]);
    let packets = read_all(&mut *d);
    let mut dec = audio_decoder(&t).unwrap_or_else(|e| panic!("a decoder for {:?}: {e}", t.codec));
    let mut frames: Vec<AudioFrame> = Vec::new();
    for p in &packets {
        dec.send(p).unwrap();
        while let Some(f) = dec.receive().unwrap() {
            frames.push(f);
        }
    }
    dec.flush().unwrap();
    while let Some(f) = dec.receive().unwrap() {
        frames.push(f);
    }
    let rate = t.audio.as_ref().expect("sound").rate;
    let end = t.duration.map(|d| t.timebase.rescale(d, Timebase::per_second(rate)));
    let ch = t.audio.as_ref().unwrap().channels as usize;
    let mut out = Vec::new();
    for f in &frames {
        for (j, frame) in f.samples.chunks_exact(ch).enumerate() {
            let at = f.pts + j as i64;
            if at >= 0 && end.is_none_or(|e| at < e) {
                out.extend_from_slice(frame);
            }
        }
    }
    (t, out)
}

/// A sound-only file of `format`: `packets` (each with the frames it holds) one after the
/// other from time 0, its real length `frames`.
pub fn sound_file(
    path: &Path,
    container: Container,
    format: AudioFormat,
    packets: &[(Vec<u8>, u64)],
    frames: Option<u64>,
    options: RecorderOptions,
) -> PathBuf {
    let rate = format.sample_rate as i64;
    let mut rec = Recorder::create(path, container, vec![TrackSpec::new(TrackFormat::Audio(format))], options)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let mut at = 0i64;
    for (data, n) in packets {
        rec.write(0, EncPacket::audio(data, at * 1_000_000_000 / rate)).unwrap();
        at += *n as i64;
    }
    if let Some(n) = frames {
        rec.set_audio_length(0, n);
    }
    rec.finish().unwrap();
    path.to_path_buf()
}

/// Options for a finished file that isn't synced to the disk at each fragment (faster tests).
pub fn options() -> RecorderOptions {
    RecorderOptions { sync_fragments: false, ..RecorderOptions::default() }
}

/// The boxes at the top of an MP4, by type, in file order.
pub fn top_boxes(file: &[u8]) -> Vec<[u8; 4]> {
    let mut out = Vec::new();
    let mut at = 0usize;
    while at + 8 <= file.len() {
        let size32 = u32::from_be_bytes(file[at..at + 4].try_into().unwrap()) as usize;
        let kind: [u8; 4] = file[at + 4..at + 8].try_into().unwrap();
        let size = match size32 {
            1 => u64::from_be_bytes(file[at + 8..at + 16].try_into().unwrap()) as usize,
            0 => file.len() - at,
            n => n,
        };
        out.push(kind);
        if size < 8 {
            break;
        }
        at += size;
    }
    out
}

/// The payload of the first box of type `kind` anywhere inside `data` whose size fits where it
/// is (a search through the bytes, so boxes inside sample entries are found too).
pub fn find_box<'a>(data: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    (4..data.len().saturating_sub(4)).find_map(|i| {
        if &data[i..i + 4] != kind {
            return None;
        }
        let size = u32::from_be_bytes(data[i - 4..i].try_into().unwrap()) as usize;
        (size >= 8 && i - 4 + size <= data.len()).then(|| &data[i + 4..i - 4 + size])
    })
}

/// The finished `moov` of an MP4 (the last one: a recording's first becomes free space).
pub fn moov(file: &[u8]) -> &[u8] {
    let mut at = 0usize;
    let mut found = None;
    while at + 8 <= file.len() {
        let size = u32::from_be_bytes(file[at..at + 4].try_into().unwrap()) as usize;
        if &file[at + 4..at + 8] == b"moov" {
            found = Some(&file[at + 8..at + size]);
        }
        if size < 8 {
            break;
        }
        at += size;
    }
    found.expect("a moov")
}

/// `ffmpeg` on the PATH, for the comparison job's check no Lightair decoder can make (FFV1's
/// pictures back); a test that needs it fails without.
#[cfg(feature = "ffmpeg-oracle")]
pub fn ffmpeg() -> PathBuf {
    let exe = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|d| d.join(exe))
        .find(|p| p.is_file())
        .expect("ffmpeg on the PATH (ffmpeg-oracle tests compare with it)")
}

/// A deterministic noisy wave (a slow sine plus pseudo-random bits), interleaved, as integers
/// of `bits`.
pub fn signal(frames: usize, channels: usize, bits: u32) -> Vec<i32> {
    let mut x = 0x1234_5678u32;
    let full = (1i64 << (bits - 1)) as f32;
    (0..frames * channels)
        .map(|i| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            let wave = ((i / channels) as f32 * 0.031 + (i % channels) as f32).sin() * full * 0.4;
            let noise = (x % 1024) as i32 - 512;
            (wave as i32 + noise).clamp(-(full as i32), full as i32 - 1)
        })
        .collect()
}

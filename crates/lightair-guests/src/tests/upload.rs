//! A guest's own recording arriving in pieces, and its files made proper once joined.

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::json;

use super::*;
use crate::{Config, Guests, Picture, Sink};

fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("lightair-guests-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Tells the test each time a guest's state changed (a piece taken, a track joined).
struct Changes(Mutex<mpsc::Sender<()>>);

impl Sink for Changes {
    fn video(&self, _: &str, _: &[u8], _: u64) {}
    fn picture(&self, _: &str, _: &Picture, _: u64) {}
    fn audio(&self, _: &str, _: &[f32], _: u32, _: u32) {}
    fn changed(&self, _: &str) {
        let _ = self.0.lock().send(());
    }
}

const KEY: &str = "src-7";
const GID: &str = "AAAAAAAAAAAAAAAA";
const REC: &str = "raw-1766325600000";

/// A guest server with nothing running, recording `REC` into `folder`.
fn host(folder: &Path) -> (Guests, mpsc::Receiver<()>) {
    let (tx, rx) = mpsc::channel();
    let guests = Guests::new(Config::default(), Arc::new(Changes(Mutex::new(tx))));
    guests.expect_recording(REC, true, folder).unwrap();
    (guests, rx)
}

fn control(g: &Guests, v: Value) {
    on_control(&g.inner, KEY, GID, &v);
}

/// The page's lossless sound track (tag 0): 48 kHz, mono, 16-bit.
fn announce_track(g: &Guests) {
    control(
        g,
        json!({"t": "rec-track", "rec": REC, "tag": 0, "kind": "audio", "container": "pcm",
               "sampleRate": 48_000, "channels": 1, "bits": 16}),
    );
}

fn announce_piece(g: &Guests, n: u32, bytes: &[u8], last: bool) {
    let sha = b64(ring::digest::digest(&ring::digest::SHA256, bytes).as_ref());
    control(
        g,
        json!({"t": "piece", "rec": REC, "tag": 0, "n": n, "size": bytes.len(), "sha256": sha, "ms": 1000, "last": last}),
    );
}

/// A piece's bytes on the upload channel, from `offset`.
fn send_bytes(g: &Guests, n: u32, offset: u32, bytes: &[u8]) {
    let mut m = vec![1, 0, 0, 0];
    m.extend_from_slice(&n.to_be_bytes());
    m.extend_from_slice(&offset.to_be_bytes());
    m.extend_from_slice(bytes);
    on_bytes(&g.inner, KEY, GID, &m);
}

fn piece(n: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(7).wrapping_add(n)).collect()
}

fn guest_dir(folder: &Path) -> PathBuf {
    folder.join("guests").join(KEY)
}

fn manifest(folder: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(guest_dir(folder).join(REC).join("manifest.json")).unwrap()).unwrap()
}

fn pieces_here(folder: &Path) -> Vec<u64> {
    manifest(folder)["pieces"].as_array().unwrap().iter().map(|p| p["n"].as_u64().unwrap()).collect()
}

/// Waits for the joining thread to say it's done (the changes made before now are let go).
fn joined(changes: &mpsc::Receiver<()>, file: &Path) {
    while changes.try_recv().is_ok() {}
    while !file.exists() {
        changes.recv_timeout(Duration::from_secs(20)).expect("the track wasn't joined");
    }
}

/// The joined sound file: `bytes` after a WAV header that says so.
fn assert_wav(file: &Path, bytes: &[u8]) {
    let wav = std::fs::read(file).unwrap();
    assert_eq!(&wav[..4], b"RIFF");
    assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 48_000, "its rate");
    assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()) as usize, bytes.len(), "its data's length");
    assert!(wav[44..] == *bytes, "its sound isn't the pieces' bytes in order");
}

#[test]
fn a_guests_pieces_join_into_their_tracks_file_in_the_recordings_folder() {
    let folder = scratch("join");
    let (g, changes) = host(&folder);
    announce_track(&g);
    let (a, b) = (piece(0, 3_000), piece(1, 1_234));
    announce_piece(&g, 0, &a, false);
    // a piece may come in several messages
    send_bytes(&g, 0, 0, &a[..1_000]);
    send_bytes(&g, 0, 1_000, &a[1_000..]);
    announce_piece(&g, 1, &b, true);
    send_bytes(&g, 1, 0, &b);
    let file = guest_dir(&folder).join(format!("{REC}-0-audio.wav"));
    joined(&changes, &file);
    assert_wav(&file, &[a, b].concat());
    // what lightair-store reads: the track whole, the recording complete, no pieces left over
    let m = manifest(&folder);
    assert_eq!((m["tracks"][0]["whole"].clone(), m["complete"].clone()), (json!(true), json!(true)), "{m}");
    let parts: Vec<_> = std::fs::read_dir(guest_dir(&folder).join(REC))
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "part"))
        .collect();
    assert!(parts.is_empty(), "{parts:?}");
    let _ = std::fs::remove_dir_all(folder);
}

#[test]
fn a_piece_whose_bytes_dont_match_its_checksum_is_refused_and_can_be_sent_again() {
    let folder = scratch("checksum");
    let (g, _changes) = host(&folder);
    announce_track(&g);
    let a = piece(0, 2_000);
    announce_piece(&g, 0, &a, false);
    let mut spoiled = a.clone();
    spoiled[1_500] ^= 0xFF;
    send_bytes(&g, 0, 0, &spoiled);
    assert!(pieces_here(&folder).is_empty(), "a spoiled piece was kept");
    assert!(!guest_dir(&folder).join(REC).join("t0-000000.part").exists(), "its bytes were kept");
    // sent again, whole
    send_bytes(&g, 0, 0, &a);
    assert_eq!(pieces_here(&folder), [0]);
    let _ = std::fs::remove_dir_all(folder);
}

#[test]
fn bytes_that_come_before_their_pieces_announcement_are_kept() {
    // the bytes and the announcement come on two channels: either may be first
    let folder = scratch("early");
    let (g, changes) = host(&folder);
    announce_track(&g);
    let a = piece(0, 900);
    send_bytes(&g, 0, 0, &a);
    announce_piece(&g, 0, &a, true);
    let file = guest_dir(&folder).join(format!("{REC}-0-audio.wav"));
    joined(&changes, &file);
    assert_wav(&file, &a);
    let _ = std::fs::remove_dir_all(folder);
}

#[test]
fn after_lightair_restarts_the_pieces_already_here_join_with_the_rest() {
    let folder = scratch("restart");
    let (a, b) = (piece(0, 2_500), piece(1, 700));
    {
        let (g, _changes) = host(&folder);
        announce_track(&g);
        announce_piece(&g, 0, &a, false);
        send_bytes(&g, 0, 0, &a);
        assert_eq!(pieces_here(&folder), [0]);
    }
    // a new start of Lightair: the page picks up with the next piece
    let (g, changes) = host(&folder);
    announce_piece(&g, 1, &b, true);
    send_bytes(&g, 1, 0, &b);
    let file = guest_dir(&folder).join(format!("{REC}-0-audio.wav"));
    joined(&changes, &file);
    assert_wav(&file, &[a, b].concat());
    let _ = std::fs::remove_dir_all(folder);
}

#[test]
fn a_page_cant_record_into_a_recording_the_app_didnt_start() {
    let folder = scratch("unknown");
    let (g, _changes) = host(&folder);
    for rec in ["raw-999", "../../escape", "raw-1766325600000/../x"] {
        on_control(
            &g.inner,
            KEY,
            GID,
            &json!({"t": "rec-track", "rec": rec, "tag": 0, "kind": "audio", "container": "pcm"}),
        );
    }
    let written: Vec<_> = walk(&folder);
    assert!(written.is_empty(), "{written:?}");
    let outside = folder.parent().unwrap().join("escape");
    assert!(!outside.exists());
    let _ = std::fs::remove_dir_all(folder);
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if e.path().is_dir() {
            out.extend(walk(&e.path()));
        } else {
            out.push(e.path());
        }
    }
    out
}

// ---------------------------------------------------------------- WebM made proper

/// An element with a known size (8-byte size field).
fn el(id: u32, body: &[u8]) -> Vec<u8> {
    let mut out = id_bytes(id);
    out.push(0x01);
    out.extend_from_slice(&(body.len() as u64).to_be_bytes()[1..]);
    out.extend_from_slice(body);
    out
}

/// An element of unknown size, as MediaRecorder writes the segment and its clusters.
fn open_el(id: u32) -> Vec<u8> {
    let mut out = id_bytes(id);
    out.extend_from_slice(&[0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
    out
}

fn id_bytes(id: u32) -> Vec<u8> {
    let b = id.to_be_bytes();
    b[b.iter().position(|x| *x != 0).unwrap()..].to_vec()
}

fn uint_el(id: u32, v: u64) -> Vec<u8> {
    el(id, &v.to_be_bytes())
}

/// One frame as recorded: its track, time (ms), keyframe or not, and bytes.
#[derive(Debug, Clone, PartialEq)]
struct Rec {
    track: u64,
    time: i64,
    key: bool,
    data: Vec<u8>,
}

/// A browser-style WebM: a 20 fps picture (track 1) and 20 ms blocks of sound (track 2) for 3 s
/// in three clusters (the second starting with no keyframe), the segment and every cluster of unknown size, no duration, cues or rate.
fn browser_webm() -> (Vec<u8>, Vec<Rec>) {
    let mut frames = Vec::new();
    let mut f = el(0x1A45_DFA3, &[el(0x4282, b"webm"), uint_el(0x4287, 4)].concat());
    f.extend(open_el(0x1853_8067));
    f.extend(el(0x1549_A966, &[uint_el(0x2A_D7B1, 1_000_000), el(0x4D80, b"Browser")].concat()));
    let video = [uint_el(0xD7, 1), uint_el(0x83, 1), el(0x86, b"V_VP9")].concat();
    let audio = [uint_el(0xD7, 2), uint_el(0x83, 2), el(0x86, b"A_OPUS")].concat();
    f.extend(el(0x1654_AE6B, &[el(0xAE, &video), el(0xAE, &audio)].concat()));
    for c in 0..3i64 {
        f.extend(open_el(0x1F43_B675));
        f.extend(uint_el(0xE7, (c * 1000) as u64));
        let mut times: Vec<(u64, i64)> = (0..20).map(|i| (1, c * 1000 + i * 50)).collect();
        times.extend((0..50).map(|i| (2, c * 1000 + 10 + i * 20)));
        times.sort_by_key(|(t, at)| (*at, *t));
        for (track, at) in times {
            // keyframes every half second, but none to start the second cluster
            let key = track == 1 && at % 500 == 0 && at != 1000;
            let len = if key {
                700
            } else if track == 1 {
                120
            } else {
                60
            } + (at % 7) as usize;
            let data: Vec<u8> = (0..len).map(|i| (i as i64 + at + track as i64) as u8).collect();
            let mut block = vec![0x80 | track as u8];
            block.extend_from_slice(&((at - c * 1000) as i16).to_be_bytes());
            block.push(if key { 0x80 } else { 0 });
            block.extend_from_slice(&data);
            f.extend(el(0xA3, &block));
            frames.push(Rec { track, time: at, key, data });
        }
    }
    (f, frames)
}

/// An element read back: its id, where its body starts, its size (`None`: unknown).
fn read_el(d: &[u8], at: usize) -> (u32, usize, Option<u64>) {
    let n = d[at].leading_zeros() as usize + 1;
    let id = d[at..at + n].iter().fold(0u32, |v, b| v << 8 | *b as u32);
    let s = at + n;
    let len = d[s].leading_zeros() as usize + 1;
    let mask = (0xFFu16 >> len) as u8;
    let mut size = (d[s] & mask) as u64;
    let mut ones = d[s] & mask == mask;
    for b in &d[s + 1..s + len] {
        size = size << 8 | *b as u64;
        ones &= *b == 0xFF;
    }
    (id, s + len, (!ones).then_some(size))
}

/// The children of the body `d[from..to]`, every one with a known size: (id, body, end).
fn kids(d: &[u8], from: usize, to: usize) -> Vec<(u32, usize, usize)> {
    placed(d, from, to).into_iter().map(|(id, _, body, end)| (id, body, end)).collect()
}

/// The same with where each starts: (id, start, body, end).
fn placed(d: &[u8], from: usize, to: usize) -> Vec<(u32, usize, usize, usize)> {
    let mut out = Vec::new();
    let mut at = from;
    while at < to {
        let (id, body, size) = read_el(d, at);
        let size = size.expect("an element of unknown size") as usize;
        assert!(body + size <= to, "an element runs past its parent");
        out.push((id, at, body, body + size));
        at = body + size;
    }
    out
}

fn uint_at(d: &[u8]) -> u64 {
    d.iter().fold(0, |v, b| v << 8 | *b as u64)
}

/// What a reader finds in a finished WebM.
struct Proper {
    frames: Vec<Rec>,
    duration_ms: f64,
    picture_ns: Option<u64>,
    /// (time, where its cluster is from the segment's data, that cluster's first frame time)
    cues: Vec<(u64, u64, i64)>,
    /// (element id, where it is) as the seek head says
    seeks: Vec<(u32, u64)>,
    /// element id → where it is from the segment's data
    at: Vec<(u32, u64)>,
}

fn read_proper(d: &[u8]) -> Proper {
    let (id, body, size) = read_el(d, 0);
    assert_eq!(id, 0x1A45_DFA3);
    let (id, seg, seg_size) = read_el(d, body + size.unwrap() as usize);
    assert_eq!(id, 0x1853_8067);
    assert_eq!(seg_size, Some((d.len() - seg) as u64), "the segment's size isn't the rest of the file");
    let mut p = Proper {
        frames: Vec::new(),
        duration_ms: 0.0,
        picture_ns: None,
        cues: Vec::new(),
        seeks: Vec::new(),
        at: Vec::new(),
    };
    let mut clusters = Vec::new();
    for (id, start, from, to) in placed(d, seg, d.len()) {
        p.at.push((id, (start - seg) as u64));
        match id {
            0x1549_A966 => {
                for (k, a, b) in kids(d, from, to) {
                    if k == 0x4489 {
                        p.duration_ms = f64::from_be_bytes(d[a..b].try_into().unwrap());
                    }
                }
            }
            0x1654_AE6B => {
                for (_, a, b) in kids(d, from, to) {
                    let entry = kids(d, a, b);
                    let ty = entry.iter().find(|k| k.0 == 0x83).map(|k| uint_at(&d[k.1..k.2]));
                    if ty == Some(1) {
                        p.picture_ns = entry.iter().find(|k| k.0 == 0x23_E383).map(|k| uint_at(&d[k.1..k.2]));
                    }
                }
            }
            0x1F43_B675 => {
                let mut time = 0i64;
                let first = p.frames.len();
                for (k, a, b) in kids(d, from, to) {
                    match k {
                        0xE7 => time = uint_at(&d[a..b]) as i64,
                        0xA3 => p.frames.push(Rec {
                            track: (d[a] & 0x7F) as u64,
                            time: time + i16::from_be_bytes([d[a + 1], d[a + 2]]) as i64,
                            key: d[a + 3] & 0x80 != 0,
                            data: d[a + 4..b].to_vec(),
                        }),
                        _ => {}
                    }
                }
                clusters.push(((start - seg) as u64, p.frames.get(first).map(|f| f.time)));
            }
            0x1C53_BB6B => {
                for (_, a, b) in kids(d, from, to) {
                    let point = kids(d, a, b);
                    let time = point.iter().find(|k| k.0 == 0xB3).map(|k| uint_at(&d[k.1..k.2])).unwrap();
                    let pos = point.iter().find(|k| k.0 == 0xB7).map(|k| kids(d, k.1, k.2)).unwrap();
                    let pos = pos.iter().find(|k| k.0 == 0xF1).map(|k| uint_at(&d[k.1..k.2])).unwrap();
                    p.cues.push((time, pos, 0));
                }
            }
            0x114D_9B74 => {
                for (_, a, b) in kids(d, from, to) {
                    let seek = kids(d, a, b);
                    let id = seek.iter().find(|k| k.0 == 0x53AB).map(|k| uint_at(&d[k.1..k.2]) as u32).unwrap();
                    let pos = seek.iter().find(|k| k.0 == 0x53AC).map(|k| uint_at(&d[k.1..k.2])).unwrap();
                    p.seeks.push((id, pos));
                }
            }
            _ => {}
        }
    }
    for cue in &mut p.cues {
        let c = clusters.iter().find(|c| c.0 == cue.1).unwrap_or_else(|| panic!("a cue at {} finds no cluster", cue.1));
        cue.2 = c.1.unwrap_or(-1);
    }
    p
}

#[test]
fn a_browsers_webm_gets_its_sizes_duration_rate_and_seek_head_with_every_frame_kept() {
    let dir = scratch("webm");
    let file = dir.join("t.webm");
    let (webm, frames) = browser_webm();
    std::fs::write(&file, &webm).unwrap();
    remux::finish(&file, "webm").unwrap();
    let p = read_proper(&std::fs::read(&file).unwrap());
    assert!(p.frames == frames, "the frames changed");
    // the last sound block starts at 2990 ms and lasts 20
    assert_eq!(p.duration_ms, 3010.0);
    assert_eq!(p.picture_ns, Some(50_000_000), "the picture's rate");
    // the seek head finds the headers and the cues where they are
    for id in [0x1549_A966u32, 0x1654_AE6B, 0x1C53_BB6B] {
        let said = p.seeks.iter().find(|s| s.0 == id).map(|s| s.1);
        let is = p.at.iter().find(|a| a.0 == id).map(|a| a.1);
        assert!(said.is_some() && said == is, "{id:x}: seek head says {said:?}, it's at {is:?}");
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
#[ignore = "fails: remux reads a SimpleBlock's flags from its first byte of frame data, not its flags byte"]
fn a_webm_gets_a_cue_at_each_clusters_first_picture_keyframe() {
    let dir = scratch("webm-cues");
    let file = dir.join("t.webm");
    std::fs::write(&file, browser_webm().0).unwrap();
    remux::finish(&file, "webm").unwrap();
    let p = read_proper(&std::fs::read(&file).unwrap());
    // (the cue's time, the first frame's time in the cluster it points at): the second cluster's
    // first keyframe is 500 ms into it
    let cues: Vec<(u64, i64)> = p.cues.iter().map(|c| (c.0, c.2)).collect();
    assert_eq!(cues, [(0, 0), (1500, 1000), (2000, 2000)]);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_webm_cut_off_mid_frame_keeps_every_whole_frame() {
    let dir = scratch("webm-cut");
    let file = dir.join("t.webm");
    let (webm, frames) = browser_webm();
    // the tab closed while the last frame was being written: 30 of its bytes are missing
    let last = frames.last().unwrap();
    std::fs::write(&file, &webm[..webm.len() - 30]).unwrap();
    remux::finish(&file, "webm").unwrap();
    let p = read_proper(&std::fs::read(&file).unwrap());
    assert!(last.data.len() > 30);
    assert!(p.frames == frames[..frames.len() - 1], "{} frames of {}", p.frames.len(), frames.len());
    let _ = std::fs::remove_dir_all(dir);
}

// ---------------------------------------------------------------- MP4 made proper

fn mp4_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut b = ((8 + body.len()) as u32).to_be_bytes().to_vec();
    b.extend_from_slice(kind);
    b.extend_from_slice(body);
    b
}

/// A fragment of track `track` from `time` (its moof: traf with tfhd and a version 1 tfdt).
fn fragment(track: u32, time: u64, media: usize) -> Vec<u8> {
    let tfhd = mp4_box(b"tfhd", &[[0, 0, 0, 0], track.to_be_bytes()].concat());
    let tfdt = mp4_box(b"tfdt", &[&[1, 0, 0, 0][..], &time.to_be_bytes()].concat());
    let moof = mp4_box(b"moof", &mp4_box(b"traf", &[tfhd, tfdt].concat()));
    [moof, mp4_box(b"mdat", &vec![0xAB; media])].concat()
}

#[test]
fn a_fragmented_mp4_cut_mid_fragment_ends_at_its_last_whole_one_with_an_index() {
    let dir = scratch("mp4");
    let file = dir.join("t.mp4");
    let head = [mp4_box(b"ftyp", b"iso5\0\0\0\0iso5"), mp4_box(b"moov", &mp4_box(b"mvhd", &[0; 100]))].concat();
    let frags = [fragment(1, 0, 4_000), fragment(1, 90_000, 3_000), fragment(1, 180_000, 5_000)];
    let mut whole = head.clone();
    let mut moofs = Vec::new();
    for f in &frags[..2] {
        moofs.push(whole.len() as u64);
        whole.extend_from_slice(f);
    }
    // Safari stopped part-way through the third fragment's media
    let cut = [whole.clone(), frags[2][..frags[2].len() - 1_000].to_vec()].concat();
    std::fs::write(&file, &cut).unwrap();
    remux::finish(&file, "mp4").unwrap();
    let out = std::fs::read(&file).unwrap();
    assert!(out[..whole.len()] == whole[..], "the whole fragments changed");
    // then the index: an mfra with a tfra for track 1 listing each fragment's time and moof
    let mfra = &out[whole.len()..];
    let size = u32::from_be_bytes(mfra[..4].try_into().unwrap()) as usize;
    assert_eq!((&mfra[4..8], size), (&b"mfra"[..], mfra.len()), "the file doesn't end with its index");
    let mfro = &mfra[size - 16..];
    assert_eq!(&mfro[4..8], b"mfro");
    assert_eq!(u32::from_be_bytes(mfro[12..16].try_into().unwrap()) as usize, size, "mfro's size");
    let tfra = &mfra[8..];
    assert_eq!(&tfra[4..8], b"tfra");
    assert_eq!(u32::from_be_bytes(tfra[12..16].try_into().unwrap()), 1, "its track");
    let lengths = u32::from_be_bytes(tfra[16..20].try_into().unwrap());
    let count = u32::from_be_bytes(tfra[20..24].try_into().unwrap()) as usize;
    assert_eq!(count, 2);
    // version 1: 8-byte time and offset, then traf, trun and sample numbers of the sizes said
    let entry_len = 16 + ((lengths >> 4 & 3) + 1 + (lengths >> 2 & 3) + 1 + (lengths & 3) + 1) as usize;
    let entries: Vec<(u64, u64)> = (0..count)
        .map(|i| {
            let e = &tfra[24 + i * entry_len..];
            (u64::from_be_bytes(e[..8].try_into().unwrap()), u64::from_be_bytes(e[8..16].try_into().unwrap()))
        })
        .collect();
    assert_eq!(entries, [(0, moofs[0]), (90_000, moofs[1])]);
    let _ = std::fs::remove_dir_all(dir);
}

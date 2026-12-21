//! A guest's own recording arriving on this computer (§6.4–6.5 of the guests protocol): its
//! tracks and numbered pieces announced on the control channel, their bytes on the `upload`
//! channel, each piece written into **that recording's own folder** (the app names it when the
//! recording starts; nothing the page sends is ever a path), its size and SHA-256 checked,
//! confirmed back so the page can delete it, and resumable by piece number after any break
//! (the page's `index` is answered with what's still `need`ed). When a track's pieces are all
//! here they're joined into its file (a WAV header written for lossless sound); when every track
//! is whole the page is told `rec-complete`.
//!
//! The host's part of the Auto upload is here too: the Mac's own download is shared by every
//! guest's call and upload, so it grants each uploading guest a rate (`upload-grant`), growing
//! while every call stays clean and halving the moment one struggles; while the link is tight,
//! guests take turns rather than all sending at once. Calls always come first.

use std::collections::{BTreeMap, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::channel;
use crate::signal::now_ms;

#[path = "remux.rs"]
mod remux;
use crate::{Inner, b64};

/// The largest piece (the protocol's limit).
const MOST_PIECE: u64 = 8 << 20;
/// The most a track may be (a day of 4K at a high bitrate is far less).
const MOST_TRACK: u64 = 256 << 30;
/// Tracks per recording and guest (`tag` 0–15).
const MOST_TAGS: u8 = 16;

/// Where guests' recordings go.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UploadMode {
    /// From the call's own measurements (the default).
    #[default]
    Auto,
    During,
    After,
}

impl UploadMode {
    pub fn label(self) -> &'static str {
        match self {
            UploadMode::Auto => "auto",
            UploadMode::During => "during",
            UploadMode::After => "after",
        }
    }

    pub fn from_label(s: &str) -> UploadMode {
        match s {
            "during" => UploadMode::During,
            "after" => UploadMode::After,
            _ => UploadMode::Auto,
        }
    }
}

/// A recording guests record for, as the app started it.
#[derive(Debug, Clone)]
struct Recording {
    folder: PathBuf,
    kind: &'static str,
    at: u64,
    running: bool,
}

#[derive(Debug, Clone)]
struct Track {
    kind: String,
    container: String,
    started_at: u64,
    sample_rate: u32,
    channels: u16,
    bits: u16,
    /// The last piece's number, once it's announced.
    last: Option<u32>,
    whole: bool,
}

struct Piece {
    size: u64,
    sha256: String,
    started_at: u64,
    ms: u64,
    last: bool,
    got: u64,
    file: Option<File>,
    /// The bytes' SHA-256 as they come.
    hash: Option<ring::digest::Context>,
    done: bool,
}

/// One guest's recording arriving.
#[derive(Default)]
struct Incoming {
    dir: PathBuf,
    tracks: BTreeMap<u8, Track>,
    pieces: BTreeMap<(u8, u32), Piece>,
    /// Tracks being joined into their file now (on a thread of their own).
    joining: Vec<u8>,
    complete: bool,
}

/// How far a guest's upload is, for the host's view.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UploadView {
    pub rec: String,
    /// The page's state (sending, paused, after, waiting, done) and why.
    pub state: String,
    pub reason: Option<String>,
    /// Bytes confirmed here, of how many the page has.
    pub here: u64,
    pub total: u64,
    /// What the page sends now, and the estimate it gives.
    pub kbps: u32,
    pub eta_s: Option<u64>,
    /// The rate this computer grants it (`None`: not granted yet), and whether it waits its turn.
    pub granted_kbps: Option<u32>,
    pub waiting_turn: bool,
    pub complete: bool,
}

/// The guests' uploads, and the Mac's download shared between them.
#[derive(Default)]
pub(crate) struct Uploads {
    recordings: HashMap<String, Recording>,
    current: Option<String>,
    incoming: HashMap<(String, String), Incoming>,
    /// The rate every upload together may use (kbit/s), and when the link was last tight.
    budget: u32,
    tight_at: Option<Instant>,
    /// Who sends now while it's tight, and since when.
    turn: Option<(String, Instant)>,
    granted: HashMap<String, u32>,
    last_round: Option<Instant>,
    /// Bytes that came before their piece was announced (the two channels aren't ordered with
    /// each other), by guest: (tag, n, offset, bytes), at most [`MOST_EARLY`] bytes each.
    early: HashMap<String, Vec<Early>>,
    /// Each guest's page clock: its offset from this computer's (ms), the last measured.
    pub clocks: HashMap<String, i64>,
    last_fetch: Option<Instant>,
    /// (guest, recording) pairs given upload addresses in the host's storage, until fetched.
    pub in_storage: std::collections::HashSet<(String, String)>,
}

/// Bytes of piece `(tag, n)` at `offset`, come before the piece's announcement.
type Early = (u8, u32, u64, Vec<u8>);

/// The most bytes kept per guest for pieces not announced yet.
const MOST_EARLY: usize = 1 << 20;

impl Uploads {
    /// The recording guests record for now: its id, kind and start.
    pub fn current(&self) -> Option<(String, &'static str, u64)> {
        let rec = self.current.as_ref()?;
        let r = self.recordings.get(rec)?;
        r.running.then(|| (rec.clone(), r.kind, r.at))
    }
}

/// Whether `rec` is a recording id the protocol accepts.
pub(crate) fn valid_rec(rec: &str) -> bool {
    (1..=32).contains(&rec.len()) && rec.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// A folder name for a guest's key (a source's id: letters, digits and dashes).
fn safe(key: &str) -> String {
    key.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').take(64).collect()
}

impl Inner {
    /// Registers a recording guests record for; with `start`, tells every connected guest.
    pub(crate) fn recording(&self, rec: &str, kind: &'static str, folder: &Path, start: bool) -> Result<(), String> {
        if !valid_rec(rec) {
            return Err("A recording's id is 1–32 letters, digits, - or _.".into());
        }
        let at = now_ms();
        {
            let mut u = self.uploads.lock();
            let was = u.recordings.get(rec).map(|r| r.at);
            u.recordings.insert(
                rec.to_string(),
                Recording { folder: folder.to_path_buf(), kind, at: was.unwrap_or(at), running: start },
            );
            if start {
                u.current = Some(rec.to_string());
            }
        }
        if start {
            for key in self.connected_keys() {
                channel::send(self, &key, &json!({"t": "record", "on": true, "rec": rec, "kind": kind, "at": at}));
                crate::storage::send_urls(self, &key, rec, 0);
            }
        }
        Ok(())
    }

    /// Stops the recording `rec` on every guest's page (their last pieces follow).
    pub(crate) fn stop_recording(&self, rec: &str) {
        let at = now_ms();
        {
            let mut u = self.uploads.lock();
            if let Some(r) = u.recordings.get_mut(rec) {
                r.running = false;
            }
            if u.current.as_deref() == Some(rec) {
                u.current = None;
            }
        }
        for key in self.connected_keys() {
            channel::send(self, &key, &json!({"t": "record", "on": false, "rec": rec, "at": at}));
        }
    }

    pub(crate) fn connected_keys(&self) -> Vec<String> {
        let state = self.state.lock();
        state
            .invites
            .iter()
            .filter(|i| i.guest.as_ref().is_some_and(|g| g.admitted && g.proto.is_some() && g.peer.is_some()))
            .map(|i| i.key.clone())
            .collect()
    }

    /// Where guests' recordings go: this computer, or the host's storage.
    pub(crate) fn upload_dest(&self) -> &'static str {
        if self.storage.lock().is_some() { "storage" } else { "mac" }
    }

    /// What guests' uploads send now (as granted) and may use together, once any has started.
    pub(crate) fn upload_budget(&self) -> Option<(u32, u32)> {
        let u = self.uploads.lock();
        (u.budget > 0).then(|| (u.granted.values().sum::<u32>().min(u.budget), u.budget))
    }

    /// `key`'s guest's upload, for the host's view.
    pub(crate) fn upload_view(&self, key: &str) -> Option<UploadView> {
        let page = {
            let state = self.state.lock();
            state.invites.iter().find(|i| i.key == key)?.guest.as_ref()?.proto.as_ref()?.page.upload.clone()
        };
        let rec = page["rec"].as_str().map(str::to_string)?;
        let u = self.uploads.lock();
        let incoming = u.incoming.get(&(key.to_string(), rec.clone()));
        let here = incoming.map_or(0, |i| i.pieces.values().filter(|p| p.done).map(|p| p.size).sum());
        let turn = u.turn.as_ref().map(|(k, _)| k.as_str());
        let tight = u.tight_at.is_some_and(|t| t.elapsed() < TIGHT_FOR);
        Some(UploadView {
            rec,
            state: page["state"].as_str().unwrap_or("").chars().take(16).collect(),
            reason: page["reason"].as_str().map(|r| r.chars().take(16).collect()),
            here: here.max(page["here"].as_u64().unwrap_or(0)),
            total: page["total"].as_u64().unwrap_or(0),
            kbps: page["kbps"].as_f64().map_or(0, |k| k.clamp(0.0, 1e7) as u32),
            eta_s: page["etaS"].as_f64().map(|e| e.clamp(0.0, 1e7) as u64),
            granted_kbps: u.granted.get(key).copied(),
            waiting_turn: tight && turn.is_some_and(|t| t != key),
            complete: incoming.is_some_and(|i| i.complete),
        })
    }
}

/// A control message about the recording (`rec-track`, `piece`, `index`, `more-urls`).
pub(crate) fn on_control(inner: &Arc<Inner>, key: &str, gid: &str, v: &Value) {
    let Some(rec) = v["rec"].as_str().filter(|r| valid_rec(r)) else { return };
    // the page's times on this computer's clock (the session's), once its clock is known
    let mac_time = {
        let offset = inner.uploads.lock().clocks.get(key).copied();
        let started = v["startedAt"].as_f64().map(|s| s.max(0.0) as u64);
        started.zip(offset).map(|(p, o)| (p as i64 - o).max(0) as u64)
    };
    let t = v["t"].as_str().unwrap_or("");
    if t == "more-urls" {
        crate::storage::more_urls(inner, key, rec, v["from"].as_u64().unwrap_or(0));
        return;
    }
    let mut u = inner.uploads.lock();
    // only a recording the app started (never a name the page makes up)
    let Some(folder) = u.recordings.get(rec).map(|r| r.folder.clone()) else {
        drop(u);
        tracing::info!("guests: a page announced a recording this computer doesn't know");
        return;
    };
    let incoming = u.incoming.entry((key.to_string(), rec.to_string())).or_insert_with(|| {
        let dir = folder.join("guests").join(safe(key));
        let mut i = Incoming { dir, ..Incoming::default() };
        i.load(rec);
        i
    });
    let mut replies = Vec::new();
    match t {
        "rec-track" => {
            let Some(tag) = v["tag"].as_u64().filter(|t| *t < MOST_TAGS as u64).map(|t| t as u8) else { return };
            let container = v["container"].as_str().unwrap_or("");
            if !matches!(container, "webm" | "mp4" | "pcm") {
                return;
            }
            // (a page reconnecting announces its tracks again, maybe before its clock is
            // measured: the start already known stays)
            let known = incoming.tracks.get(&tag).map(|t| t.started_at).filter(|s| *s > 0);
            let track = Track {
                kind: v["kind"]
                    .as_str()
                    .filter(|k| matches!(*k, "camera" | "screen" | "audio"))
                    .unwrap_or("camera")
                    .into(),
                container: container.into(),
                started_at: mac_time.or(known).unwrap_or(0),
                sample_rate: v["sampleRate"].as_u64().map_or(48_000, |r| r.clamp(8_000, 192_000) as u32),
                channels: v["channels"].as_u64().map_or(1, |c| c.clamp(1, 8) as u16),
                bits: v["bits"].as_u64().map_or(24, |b| if b == 16 { 16 } else { 24 }),
                last: incoming.tracks.get(&tag).and_then(|t| t.last),
                whole: incoming.tracks.get(&tag).is_some_and(|t| t.whole),
            };
            incoming.tracks.insert(tag, track);
            incoming.save(rec);
        }
        "piece" => {
            let (Some(tag), Some(n), Some(size), Some(sha)) = (
                v["tag"].as_u64().filter(|t| *t < MOST_TAGS as u64).map(|t| t as u8),
                v["n"].as_u64().filter(|n| *n <= u32::MAX as u64).map(|n| n as u32),
                v["size"].as_u64().filter(|s| *s > 0 && *s <= MOST_PIECE),
                v["sha256"].as_str().filter(|s| s.len() == 43),
            ) else {
                return;
            };
            if !incoming.tracks.contains_key(&tag) {
                replies.push(json!({"t": "piece-bad", "rec": rec, "tag": tag, "n": n, "reason": "unknown track"}));
            } else if incoming.pieces.get(&(tag, n)).is_some_and(|p| p.done && p.sha256 == sha) {
                // here already (a resend after a break)
                replies.push(json!({"t": "piece-ok", "rec": rec, "tag": tag, "n": n}));
            } else {
                let track_bytes: u64 =
                    incoming.pieces.iter().filter(|((t, _), _)| *t == tag).map(|(_, p)| p.size).sum();
                if track_bytes + size > MOST_TRACK {
                    replies.push(json!({"t": "piece-bad", "rec": rec, "tag": tag, "n": n, "reason": "too large"}));
                } else {
                    let last = v["last"] == true;
                    if last && let Some(t) = incoming.tracks.get_mut(&tag) {
                        t.last = Some(n);
                    }
                    incoming.pieces.insert(
                        (tag, n),
                        Piece {
                            size,
                            sha256: sha.to_string(),
                            started_at: mac_time.unwrap_or(0),
                            ms: v["ms"].as_u64().unwrap_or(0),
                            last,
                            got: 0,
                            file: None,
                            hash: None,
                            done: false,
                        },
                    );
                }
            }
        }
        "index" => {
            let mut need = Vec::new();
            for p in v["pieces"].as_array().map(|a| &a[..a.len().min(400)]).unwrap_or(&[]) {
                let (Some(tag), Some(n)) = (p["tag"].as_u64(), p["n"].as_u64()) else { continue };
                let have = incoming
                    .pieces
                    .get(&(tag as u8, n as u32))
                    .is_some_and(|x| x.done && p["sha256"].as_str().is_none_or(|s| s == x.sha256));
                if have {
                    replies.push(json!({"t": "piece-ok", "rec": rec, "tag": tag, "n": n}));
                } else {
                    need.push(json!({"tag": tag, "n": n}));
                }
            }
            if v["done"] == true {
                // no more pieces will come: a track whose last piece wasn't marked ends at its
                // highest number (the tab closed while recording)
                let listed: Vec<(u8, u32)> = v["pieces"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|p| Some((p["tag"].as_u64()? as u8, p["n"].as_u64()? as u32)))
                    .collect();
                incoming.end_tracks(&listed);
            }
            replies.push(json!({"t": "need", "rec": rec, "pieces": need}));
            if v["done"] == true && incoming.complete {
                replies.push(json!({"t": "rec-complete", "rec": rec}));
            }
        }
        _ => {}
    }
    // tracks all here but not joined yet (Lightair restarted while joining)
    let jobs = incoming.whole_tracks(rec);
    // bytes that came before this piece's announcement
    let early: Vec<Early> = if t == "piece" {
        let (tag, n) = (v["tag"].as_u64().unwrap_or(99) as u8, v["n"].as_u64().unwrap_or(0) as u32);
        let mine = u.early.get_mut(key).map(|e| {
            let (m, rest): (Vec<_>, Vec<_>) = e.drain(..).partition(|(t, x, _, _)| *t == tag && *x == n);
            *e = rest;
            m
        });
        mine.unwrap_or_default()
    } else {
        Vec::new()
    };
    drop(u);
    for r in replies {
        channel::send(inner, key, &r);
    }
    join(inner, key, rec, jobs);
    for (tag, n, offset, bytes) in early {
        let mut m = Vec::with_capacity(12 + bytes.len());
        m.extend_from_slice(&[1, tag, 0, 0]);
        m.extend_from_slice(&n.to_be_bytes());
        m.extend_from_slice(&(offset as u32).to_be_bytes());
        m.extend_from_slice(&bytes);
        on_bytes(inner, key, gid, &m);
    }
}

/// Bytes on the `upload` channel: `u8 version | u8 tag | u16 0 | u32 n | u32 offset`, then the
/// piece's bytes from that offset.
pub(crate) fn on_bytes(inner: &Arc<Inner>, key: &str, _gid: &str, bytes: &[u8]) {
    if bytes.len() < 12 || bytes[0] != 1 {
        return;
    }
    let tag = bytes[1];
    let n = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    let offset = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as u64;
    let data = &bytes[12..];
    let rec = {
        let state = inner.state.lock();
        state
            .invites
            .iter()
            .find(|i| i.key == key)
            .and_then(|i| i.guest.as_ref()?.proto.as_ref()?.page.upload["rec"].as_str().map(str::to_string))
    };
    let mut u = inner.uploads.lock();
    // the piece is in whichever of this guest's recordings announced it
    let found = u
        .incoming
        .iter()
        .filter(|((k, r), _)| k == key && rec.as_ref().is_none_or(|x| x == r))
        .find(|(_, i)| i.pieces.get(&(tag, n)).is_some_and(|p| !p.done))
        .map(|((_, r), _)| r.clone());
    let Some(rec) = found else {
        // its announcement may still be on its way on the control channel
        let early = u.early.entry(key.to_string()).or_default();
        let held: usize = early.iter().map(|(_, _, _, b)| b.len()).sum();
        if held + data.len() <= MOST_EARLY {
            early.push((tag, n, offset, data.to_vec()));
        } else {
            drop(u);
            channel::send(inner, key, &json!({"t": "piece-bad", "tag": tag, "n": n, "reason": "not announced"}));
        }
        return;
    };
    let Some(incoming) = u.incoming.get_mut(&(key.to_string(), rec.clone())) else { return };
    let reply = incoming.write(&rec, tag, n, offset, data);
    let jobs =
        if reply.as_ref().is_some_and(|r| r["t"] == "piece-ok") { incoming.whole_tracks(&rec) } else { Vec::new() };
    if reply.is_some() {
        incoming.save(&rec);
    }
    drop(u);
    if let Some(r) = reply {
        channel::send(inner, key, &r);
        inner.sink.changed(key);
    }
    join(inner, key, &rec, jobs);
}

impl Incoming {
    fn rec_dir(&self, rec: &str) -> PathBuf {
        self.dir.join(rec)
    }

    fn part(&self, rec: &str, tag: u8, n: u32) -> PathBuf {
        self.rec_dir(rec).join(format!("t{tag}-{n:06}.part"))
    }

    /// Bytes for piece `(tag, n)` at `offset`: the reply once the piece is whole (or wrong).
    fn write(&mut self, rec: &str, tag: u8, n: u32, offset: u64, data: &[u8]) -> Option<Value> {
        let path = self.part(rec, tag, n);
        let dir = self.rec_dir(rec);
        let p = self.pieces.get_mut(&(tag, n))?;
        let bad = |reason: &str| Some(json!({"t": "piece-bad", "rec": rec, "tag": tag, "n": n, "reason": reason}));
        if offset == 0 && p.got != 0 {
            // sent again from the start
            p.got = 0;
            p.file = None;
        }
        if offset != p.got || offset + data.len() as u64 > p.size {
            p.got = 0;
            p.file = None;
            let _ = std::fs::remove_file(&path);
            return bad("out of order");
        }
        if p.file.is_none() {
            let _ = std::fs::create_dir_all(&dir);
            p.file = OpenOptions::new().create(true).write(true).truncate(true).open(&path).ok();
            p.hash = Some(ring::digest::Context::new(&ring::digest::SHA256));
        }
        let Some(f) = p.file.as_mut() else { return bad("can't write") };
        if f.seek(SeekFrom::Start(offset)).and_then(|_| f.write_all(data)).is_err() {
            p.file = None;
            p.got = 0;
            return bad("can't write");
        }
        p.got += data.len() as u64;
        if let Some(h) = p.hash.as_mut() {
            h.update(data);
        }
        if p.got < p.size {
            return None;
        }
        p.file = None;
        let ok = p.hash.take().is_some_and(|h| b64(h.finish().as_ref()) == p.sha256);
        if !ok {
            p.got = 0;
            let _ = std::fs::remove_file(&path);
            return bad("checksum");
        }
        p.done = true;
        Some(json!({"t": "piece-ok", "rec": rec, "tag": tag, "n": n}))
    }

    /// The tracks whose pieces are all here (0 to its last) and not yet joined: marked as being
    /// joined, with what joining each needs.
    fn whole_tracks(&mut self, rec: &str) -> Vec<Join> {
        let tags: Vec<u8> = self
            .tracks
            .iter()
            .filter(|(tag, t)| !t.whole && t.last.is_some() && !self.joining.contains(tag))
            .map(|(t, _)| *t)
            .collect();
        let mut jobs = Vec::new();
        for tag in tags {
            let last = self.tracks[&tag].last.unwrap_or(0);
            if !(0..=last).all(|n| self.pieces.get(&(tag, n)).is_some_and(|p| p.done)) {
                continue;
            }
            let track = self.tracks[&tag].clone();
            let ext = match track.container.as_str() {
                "pcm" => "wav",
                "mp4" => "mp4",
                _ => "webm",
            };
            jobs.push(Join {
                tag,
                out: self.dir.join(format!("{rec}-{tag}-{}.{ext}", track.kind)),
                parts: (0..=last).map(|n| self.part(rec, tag, n)).collect(),
                data_len: (0..=last).filter_map(|n| self.pieces.get(&(tag, n))).map(|p| p.size).sum(),
                wav: (track.container == "pcm").then_some((track.sample_rate, track.channels, track.bits)),
                container: track.container.clone(),
            });
            self.joining.push(tag);
        }
        jobs
    }

    /// Every track without a marked last piece ends at the highest piece known (here or `listed`).
    fn end_tracks(&mut self, listed: &[(u8, u32)]) {
        let known: Vec<(u8, u32)> = self.pieces.keys().copied().chain(listed.iter().copied()).collect();
        for (tag, t) in self.tracks.iter_mut() {
            if t.last.is_none() {
                t.last = known.iter().filter(|(x, _)| x == tag).map(|(_, n)| *n).max();
            }
        }
    }

    fn check_complete(&mut self) -> bool {
        if self.complete || self.tracks.is_empty() || !self.tracks.values().all(|t| t.whole) {
            return false;
        }
        self.complete = true;
        true
    }

    /// The manifest kept beside the pieces: what's here (times on this computer's clock, the
    /// session's), so a restart of Lightair resumes and the recording lines guests up.
    fn save(&self, rec: &str) {
        let tracks: Vec<Value> = self
            .tracks
            .iter()
            .map(|(tag, t)| {
                json!({"tag": tag, "kind": t.kind, "container": t.container, "macStartedAt": t.started_at,
                       "sampleRate": t.sample_rate, "channels": t.channels, "bits": t.bits,
                       "last": t.last, "whole": t.whole})
            })
            .collect();
        let pieces: Vec<Value> = self
            .pieces
            .iter()
            .filter(|(_, p)| p.done)
            .map(|((tag, n), p)| {
                json!({"tag": tag, "n": n, "size": p.size, "sha256": p.sha256, "macStartedAt": p.started_at,
                       "ms": p.ms, "last": p.last})
            })
            .collect();
        let m = json!({"v": 1, "rec": rec, "tracks": tracks, "pieces": pieces, "complete": self.complete});
        let dir = self.rec_dir(rec);
        let _ = std::fs::create_dir_all(&dir);
        let tmp = dir.join("manifest.json.tmp");
        if std::fs::write(&tmp, m.to_string()).is_ok() {
            let _ = std::fs::rename(&tmp, dir.join("manifest.json"));
        }
    }

    fn load(&mut self, rec: &str) {
        let Ok(text) = std::fs::read(self.rec_dir(rec).join("manifest.json")) else { return };
        let Ok(m) = serde_json::from_slice::<Value>(&text) else { return };
        for t in m["tracks"].as_array().into_iter().flatten() {
            let Some(tag) = t["tag"].as_u64().filter(|t| *t < MOST_TAGS as u64) else { continue };
            self.tracks.insert(
                tag as u8,
                Track {
                    kind: t["kind"].as_str().unwrap_or("camera").into(),
                    container: t["container"].as_str().unwrap_or("webm").into(),
                    started_at: t["macStartedAt"].as_u64().unwrap_or(0),
                    sample_rate: t["sampleRate"].as_u64().unwrap_or(48_000) as u32,
                    channels: t["channels"].as_u64().unwrap_or(1) as u16,
                    bits: t["bits"].as_u64().unwrap_or(24) as u16,
                    last: t["last"].as_u64().map(|l| l as u32),
                    whole: t["whole"] == true,
                },
            );
        }
        for p in m["pieces"].as_array().into_iter().flatten() {
            let (Some(tag), Some(n)) = (p["tag"].as_u64(), p["n"].as_u64()) else { continue };
            self.pieces.insert(
                (tag as u8, n as u32),
                Piece {
                    size: p["size"].as_u64().unwrap_or(0),
                    sha256: p["sha256"].as_str().unwrap_or("").into(),
                    started_at: p["macStartedAt"].as_u64().unwrap_or(0),
                    ms: p["ms"].as_u64().unwrap_or(0),
                    last: p["last"] == true,
                    got: p["size"].as_u64().unwrap_or(0),
                    file: None,
                    hash: None,
                    done: true,
                },
            );
        }
        self.complete = m["complete"] == true;
    }
}

/// A track to join into its file.
struct Join {
    tag: u8,
    out: PathBuf,
    parts: Vec<PathBuf>,
    data_len: u64,
    wav: Option<(u32, u16, u16)>,
    container: String,
}

impl Join {
    /// Joins the pieces beside the file, makes it proper (`remux`: a browser's WebM gets its
    /// sizes, duration, cues and rate; Safari's MP4 its index), then puts it in place: the file's
    /// name only ever holds a finished file.
    fn run(&self) -> std::io::Result<()> {
        let mut name = self.out.file_name().unwrap_or_default().to_os_string();
        name.push(".joining");
        let joining = self.out.with_file_name(name);
        let mut f = File::create(&joining)?;
        if let Some((rate, channels, bits)) = self.wav {
            f.write_all(&wav_header(rate, channels, bits, self.data_len))?;
        }
        for p in &self.parts {
            std::io::copy(&mut File::open(p)?, &mut f)?;
        }
        f.sync_all()?;
        drop(f);
        if let Err(e) = remux::finish(&joining, &self.container) {
            tracing::warn!(%e, "guests: a guest's file couldn't be made proper; kept as recorded");
        }
        std::fs::rename(&joining, &self.out)?;
        for p in &self.parts {
            let _ = std::fs::remove_file(p);
        }
        Ok(())
    }
}

/// Joins whole tracks into their files on a thread of their own (a long recording is gigabytes),
/// then tells the page once every track is whole.
fn join(inner: &Arc<Inner>, key: &str, rec: &str, jobs: Vec<Join>) {
    if jobs.is_empty() {
        return;
    }
    let weak = Arc::downgrade(inner);
    let (key, rec) = (key.to_string(), rec.to_string());
    let spawned = std::thread::Builder::new().name("lightair-guests-join".into()).spawn(move || {
        let done: Vec<(u8, bool)> = jobs
            .iter()
            .map(|j| {
                let r = j.run();
                if let Err(e) = &r {
                    tracing::warn!(%e, "guests: a guest's track couldn't be joined");
                }
                (j.tag, r.is_ok())
            })
            .collect();
        let Some(inner) = weak.upgrade() else { return };
        let mut u = inner.uploads.lock();
        let Some(incoming) = u.incoming.get_mut(&(key.clone(), rec.clone())) else { return };
        for (tag, ok) in done {
            incoming.joining.retain(|t| *t != tag);
            if ok && let Some(t) = incoming.tracks.get_mut(&tag) {
                t.whole = true;
            }
        }
        let complete = incoming.check_complete();
        incoming.save(&rec);
        drop(u);
        if complete {
            tracing::info!("guests: a guest's recording is all here");
            channel::send(&inner, &key, &json!({"t": "rec-complete", "rec": rec}));
        }
        inner.sink.changed(&key);
    });
    if spawned.is_err() {
        tracing::warn!("guests: couldn't join a guest's tracks");
    }
}

/// A WAV header for `data_len` bytes of little-endian PCM.
fn wav_header(rate: u32, channels: u16, bits: u16, data_len: u64) -> Vec<u8> {
    let block = channels as u32 * bits as u32 / 8;
    // a WAV can't say more than 4 GiB; players read on to the end of the file then
    let data = data_len.min(u32::MAX as u64 - 36) as u32;
    let mut h = Vec::with_capacity(44);
    h.extend_from_slice(b"RIFF");
    h.extend_from_slice(&(36 + data).to_le_bytes());
    h.extend_from_slice(b"WAVEfmt ");
    h.extend_from_slice(&16u32.to_le_bytes());
    h.extend_from_slice(&1u16.to_le_bytes());
    h.extend_from_slice(&channels.to_le_bytes());
    h.extend_from_slice(&rate.to_le_bytes());
    h.extend_from_slice(&(rate * block).to_le_bytes());
    h.extend_from_slice(&(block as u16).to_le_bytes());
    h.extend_from_slice(&bits.to_le_bytes());
    h.extend_from_slice(b"data");
    h.extend_from_slice(&data.to_le_bytes());
    h
}

/// How long the link counts as tight after a call struggled.
const TIGHT_FOR: Duration = Duration::from_secs(30);
/// How long one guest sends before the next takes its turn while it's tight.
const TURN: Duration = Duration::from_secs(30);
/// The budget's start and bounds (kbit/s), and its steps.
const START_BUDGET: u32 = 2_000;
const LEAST_BUDGET: u32 = 300;
const MOST_BUDGET: u32 = 500_000;
const STEP: u32 = 1_000;

/// Every 2 s (the server's housekeeping): the Mac's download shared out. A call that struggles
/// (loss over 2 %, or its round trip well above its best) halves what uploads may use and makes
/// the link tight for a while, when one guest sends at a time, in turn; while every call is
/// clean, the budget grows by a step when the uploads use most of it.
pub(crate) fn share(inner: &Inner) {
    let now = Instant::now();
    {
        let mut u = inner.uploads.lock();
        if u.last_round.is_some_and(|t| now.duration_since(t) < Duration::from_secs(2)) {
            return;
        }
        u.last_round = Some(now);
    }
    // who wants to send, and how the calls are
    let mut senders: Vec<(String, u32)> = Vec::new();
    let mut struggling = false;
    {
        let state = inner.state.lock();
        for inv in &state.invites {
            let Some(g) = &inv.guest else { continue };
            let Some(p) = g.peer.as_ref().filter(|p| p.state.connected.load(std::sync::atomic::Ordering::Relaxed))
            else {
                continue;
            };
            let stats = *p.state.stats.lock();
            let best = p.state.best_rtt_ms.load(std::sync::atomic::Ordering::Relaxed);
            if stats.loss > 0.02 || (best > 0 && stats.rtt_ms as f32 > best as f32 * 1.5 + 50.0) {
                struggling = true;
            }
            let Some(s) = &g.proto else { continue };
            let up = &s.page.upload;
            let wants = matches!(up["state"].as_str(), Some("sending" | "waiting" | "paused"))
                && up["dest"].as_str().is_none_or(|d| d == "mac")
                && up["here"].as_u64() < up["total"].as_u64();
            if wants {
                senders.push((inv.key.clone(), up["kbps"].as_f64().map_or(0, |k| k.clamp(0.0, 1e7) as u32)));
            }
        }
    }
    let grants: Vec<(String, u32)> = {
        let mut u = inner.uploads.lock();
        if u.budget == 0 {
            u.budget = START_BUDGET;
        }
        if struggling {
            u.budget = (u.budget / 2).max(LEAST_BUDGET);
            u.tight_at = Some(now);
        } else {
            let used: u32 = senders.iter().map(|(_, k)| *k).sum();
            if used * 10 >= u.budget * 8 {
                u.budget = (u.budget + STEP.max(u.budget / 8)).min(MOST_BUDGET);
            }
        }
        let tight = u.tight_at.is_some_and(|t| now.duration_since(t) < TIGHT_FOR);
        let mut grants: Vec<(String, u32)> = Vec::new();
        if senders.is_empty() {
            u.turn = None;
        } else if tight {
            // one at a time, in turn
            let keys: Vec<&String> = senders.iter().map(|(k, _)| k).collect();
            let next = match &u.turn {
                Some((k, since)) if keys.contains(&k) && now.duration_since(*since) < TURN => k.clone(),
                Some((k, _)) => {
                    let at = keys.iter().position(|x| *x == k).map_or(0, |i| (i + 1) % keys.len());
                    keys[at].clone()
                }
                None => keys[0].clone(),
            };
            if u.turn.as_ref().is_none_or(|(k, _)| *k != next) {
                u.turn = Some((next.clone(), now));
            }
            for (k, _) in &senders {
                grants.push((k.clone(), if *k == next { u.budget } else { 0 }));
            }
        } else {
            u.turn = None;
            let each = u.budget / senders.len() as u32;
            for (k, _) in &senders {
                grants.push((k.clone(), each));
            }
        }
        // only what changed clearly is sent
        let mut out = Vec::new();
        for (k, g) in grants {
            let was = u.granted.get(&k).copied();
            if was.is_none_or(|w| (g == 0) != (w == 0) || g.abs_diff(w) > w / 10) {
                u.granted.insert(k.clone(), g);
                out.push((k, g));
            }
        }
        out
    };
    for (key, kbps) in grants {
        channel::send(inner, &key, &json!({"t": "upload-grant", "kbps": kbps}));
    }
}

/// A recording's announcement read from the host's storage (its manifest), as if on the call.
pub(crate) fn on_storage_control(inner: &Arc<Inner>, key: &str, v: &Value) {
    on_control(inner, key, "", v);
}

/// The storage's manifest says no more pieces will come: tracks end at their highest piece.
pub(crate) fn storage_done(inner: &Arc<Inner>, key: &str, rec: &str) {
    let mut u = inner.uploads.lock();
    let Some(incoming) = u.incoming.get_mut(&(key.to_string(), rec.to_string())) else { return };
    incoming.end_tracks(&[]);
    let jobs = incoming.whole_tracks(rec);
    incoming.save(rec);
    drop(u);
    join(inner, key, rec, jobs);
}

/// Whether piece `(tag, n)` of `key`'s `rec` is here.
pub(crate) fn have(inner: &Inner, key: &str, rec: &str, tag: u8, n: u32) -> bool {
    let u = inner.uploads.lock();
    u.incoming.get(&(key.to_string(), rec.to_string())).is_some_and(|i| i.pieces.get(&(tag, n)).is_some_and(|p| p.done))
}

/// A whole piece fetched from storage: written and checked like one that came over the call.
/// Whether it's here now.
pub(crate) fn put_whole(inner: &Arc<Inner>, key: &str, rec: &str, tag: u8, n: u32, bytes: &[u8]) -> bool {
    let mut u = inner.uploads.lock();
    let Some(incoming) = u.incoming.get_mut(&(key.to_string(), rec.to_string())) else { return false };
    let reply = incoming.write(rec, tag, n, 0, bytes);
    let ok = reply.as_ref().is_some_and(|r| r["t"] == "piece-ok");
    let jobs = if ok { incoming.whole_tracks(rec) } else { Vec::new() };
    if ok {
        incoming.save(rec);
    }
    drop(u);
    if let Some(r) = reply {
        channel::send(inner, key, &r);
        inner.sink.changed(key);
    }
    join(inner, key, rec, jobs);
    ok
}

/// Whether every track of `key`'s `rec` is here.
pub(crate) fn complete(inner: &Inner, key: &str, rec: &str) -> bool {
    inner.uploads.lock().incoming.get(&(key.to_string(), rec.to_string())).is_some_and(|i| i.complete)
}

impl Inner {
    /// What to look for in the host's storage: each guest given upload addresses there, until
    /// their recording is fetched whole (every 10 s at most).
    pub(crate) fn storage_fetches(&self) -> Vec<(String, String)> {
        let mut u = self.uploads.lock();
        if u.last_fetch.is_some_and(|t| t.elapsed() < Duration::from_secs(10)) {
            return Vec::new();
        }
        u.last_fetch = Some(Instant::now());
        u.in_storage.iter().cloned().collect()
    }
}

#[cfg(test)]
#[path = "tests/upload.rs"]
mod tests;

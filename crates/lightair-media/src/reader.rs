//! The reader: one [`Media`] per open file, shared by everything in the process that reads it,
//! and cursors over it.
//!
//! - [`Video`]: the exact frame shown at any time. A seek lands on the sync sample at or before
//!   the time ([`Demuxer::seek`]) and decodes forward, dropping what comes before; times are
//!   compared in the track's own timebase, never through floats. Pictures presented before the
//!   sync sample a run started from (an HEVC CRA's RASL pictures, an open GOP's leading
//!   pictures) are dropped: their references were never decoded. Decoding runs on a thread of
//!   its own a few pictures ahead of what's been asked for (look-ahead).
//! - A cache of decoded pictures shared by every cursor of every file, bounded in bytes (a GPU
//!   picture counts by its size) and in how many decoder buffers it keeps alive: scrubbing back
//!   and forth over what's been decoded doesn't decode again.
//! - [`Paced`]: frames at an asked rate, held or skipped where the file's own rate differs (frame
//!   `n` is the file's last frame at or before `start + n / rate`).
//! - [`RealTime`]: the frame for a clock (a live source's): looping, restart, speed.
//! - [`Media::audio`] and [`Media::audio_range`]: sound at any rate and channel count (resampled
//!   with a synchronous FFT resampler), priming dropped by its negative timestamps, padding by
//!   the track's length; a range is decoded from a seek, not from the start of the file, and
//!   lands on the same samples a whole decode would.
//! - [`Media::keyframes`]: sync samples only (filmstrips).
//!
//! A broken packet is logged and skipped; the file goes on.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, Weak};
use std::time::SystemTime;

use crate::decode::{self, Pixels, VideoFrame, VideoOptions};
use crate::demux::{self, Demuxer, SeekMode};
use crate::packet::{Track, TrackKind};
use crate::probe::MediaInfo;
use crate::time::{Rational, Timebase};
use crate::{Error, Result};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A file as it was when opened: a file changed on disk (or another file now at its path, or
/// behind a descriptor number used again) is opened again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    modified: Option<SystemTime>,
    len: u64,
    /// The file itself (Unix: its device and inode).
    file: (u64, u64),
}

impl Stamp {
    fn of(path: &Path) -> Result<Stamp> {
        #[cfg(unix)]
        let m = match crate::demux::lent::file(path)? {
            Some(f) => f.metadata()?,
            None => std::fs::metadata(path)?,
        };
        #[cfg(not(unix))]
        let m = std::fs::metadata(path)?;
        #[cfg(unix)]
        let file = {
            use std::os::unix::fs::MetadataExt;
            (m.dev(), m.ino())
        };
        #[cfg(not(unix))]
        let file = (0, 0);
        Ok(Stamp { modified: m.modified().ok(), len: m.len(), file })
    }
}

/// One open file: what it holds, shared by every reader of it in the process ([`open`]).
pub struct Media {
    id: u64,
    path: PathBuf,
    stamp: Stamp,
    info: MediaInfo,
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static OPEN: LazyLock<Mutex<HashMap<PathBuf, Weak<Media>>>> = LazyLock::new(Default::default);
/// The files opened last, kept open (and their decoded pictures cached) between uses: a frame, a
/// thumbnail, a probe asked for one after another doesn't open the file again each time.
static RECENT: LazyLock<Mutex<std::collections::VecDeque<Arc<Media>>>> = LazyLock::new(Default::default);
/// How many files [`RECENT`] keeps.
const RECENT_FILES: usize = 8;

fn keep(media: &Arc<Media>) {
    let mut recent = lock(&RECENT);
    recent.retain(|m| !Arc::ptr_eq(m, media) && m.path != media.path);
    recent.push_front(media.clone());
    recent.truncate(RECENT_FILES);
}

/// The file at `path`, opened once for the whole process: a second caller gets the same
/// [`Media`] while anyone holds it and the file hasn't changed (its modification time and
/// length).
pub fn open(path: &Path) -> Result<Arc<Media>> {
    let stamp = Stamp::of(path)?;
    let open = lock(&OPEN).get(path).and_then(Weak::upgrade).filter(|m| m.stamp == stamp);
    if let Some(m) = open {
        keep(&m);
        return Ok(m);
    }
    let info = crate::probe::probe(path)?;
    let media = Arc::new(Media { id: NEXT_ID.fetch_add(1, Ordering::Relaxed), path: path.to_path_buf(), stamp, info });
    let mut open = lock(&OPEN);
    open.retain(|_, w| w.strong_count() > 0);
    open.insert(path.to_path_buf(), Arc::downgrade(&media));
    drop(open);
    keep(&media);
    Ok(media)
}

impl Drop for Media {
    fn drop(&mut self) {
        lock(&CACHE).forget(self.id);
    }
}

impl Media {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn info(&self) -> &MediaInfo {
        &self.info
    }

    /// The video track shown: the first marked default, else the first.
    pub fn video_track(&self) -> Option<&Track> {
        let video = || self.info.tracks.iter().filter(|t| t.kind == TrackKind::Video && t.video.is_some());
        video().find(|t| t.default).or_else(|| video().next())
    }

    /// The file's audio tracks, in order.
    pub fn audio_tracks(&self) -> impl Iterator<Item = &Track> {
        self.info.tracks.iter().filter(|t| t.kind == TrackKind::Audio && t.audio.is_some())
    }

    /// Audio track `nth` (counted among the audio tracks), or (`None`) the first marked
    /// default, else the first.
    pub fn audio_track(&self, nth: Option<u32>) -> Option<&Track> {
        match nth {
            Some(n) => self.audio_tracks().nth(n as usize),
            None => self.audio_tracks().find(|t| t.default).or_else(|| self.audio_tracks().next()),
        }
    }

    /// A cursor over the video track shown.
    pub fn video(self: &Arc<Self>, options: VideoOptions) -> Result<Video> {
        let track = self.video_track().ok_or_else(|| Error::Invalid("no video track".into()))?.clone();
        Ok(Video::new(self.clone(), track, options))
    }

    /// A cursor over the video track shown whose pictures aren't kept in the shared cache: only
    /// the few decoded ahead ([`STREAMING_AHEAD`]) and the last handed out are held. For media
    /// played on and on in real time (a live source, a stinger), where nothing is looked at twice
    /// and a cache of decoder surfaces would only grow.
    pub fn video_streaming(self: &Arc<Self>, options: VideoOptions) -> Result<Video> {
        let mut video = self.video(options)?;
        video.keep = false;
        Ok(video)
    }

    /// The sync sample at or before each of `times` (in the track's timebase, ascending),
    /// decoded: a filmstrip's pictures. A time that lands on the same sync sample as the one
    /// before gets the same picture. Only sync samples are read and decoded.
    pub fn keyframes(&self, track: usize, times: &[i64], options: VideoOptions) -> Result<Vec<VideoFrame>> {
        let t = self.info.tracks.get(track).ok_or_else(|| Error::Invalid(format!("no track {track}")))?;
        let mut demux = demux::open(&self.path)?;
        demux.select(&[track]);
        let mut dec = decode::video_decoder(t, options)?;
        let mut out: Vec<VideoFrame> = Vec::with_capacity(times.len());
        let mut last: Option<(i64, VideoFrame)> = None;
        for &at in times {
            let sync = match demux.seek(track, at, SeekMode::SyncBefore) {
                Ok(s) => s,
                Err(e) => {
                    tracing::debug!("filmstrip: no sync sample for {at}: {e}");
                    match &last {
                        Some((_, f)) => {
                            out.push(f.clone());
                            continue;
                        }
                        None => return Err(e),
                    }
                }
            };
            if let Some((s, f)) = &last
                && *s == sync
            {
                out.push(f.clone());
                continue;
            }
            let picture = Self::one_sync(&mut *demux, &mut *dec, track)?;
            match picture {
                Some(f) => {
                    last = Some((sync, f.clone()));
                    out.push(f);
                }
                None => {
                    if let Some((_, f)) = &last {
                        out.push(f.clone());
                    }
                }
            }
        }
        Ok(out)
    }

    /// The next sync sample of `track` decoded on its own.
    fn one_sync(
        demux: &mut dyn Demuxer,
        dec: &mut dyn decode::VideoDecoder,
        track: usize,
    ) -> Result<Option<VideoFrame>> {
        let _ = dec.reset();
        loop {
            let Some(p) = demux.read()? else { return Ok(None) };
            if p.track != track || !p.keyframe {
                continue;
            }
            if let Err(e) = dec.send(&p) {
                tracing::warn!("filmstrip: a sync sample at {} didn't decode: {e}", p.pts);
                continue;
            }
            dec.flush()?;
            let mut got = None;
            while let Some(f) = dec.receive()? {
                if got.is_none() || f.pts == p.pts {
                    got = Some(f);
                }
            }
            if got.is_some() {
                return Ok(got);
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The cache of decoded pictures

/// What a picture costs the cache: its bytes, and whether it holds a decoder's buffer.
fn cost(frame: &VideoFrame) -> (usize, bool) {
    match &frame.image.pixels {
        Pixels::Cpu(c) => (c.planes.iter().map(|p| p.data.len()).sum(), false),
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        // (about: NV12 is 1.5 bytes a pixel, P010 3, 4:4:4 with alpha 8)
        Pixels::PixelBuffer(_) => (frame.image.width as usize * frame.image.height as usize * 2, true),
        #[cfg(windows)]
        Pixels::D3d11(_) => (frame.image.width as usize * frame.image.height as usize * 3, true),
        #[cfg(all(feature = "android", target_os = "android"))]
        Pixels::HardwareBuffer(_) => (frame.image.width as usize * frame.image.height as usize * 3 / 2, true),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    media: u64,
    track: usize,
    gpu: bool,
    pts: i64,
}

struct Entry {
    frame: VideoFrame,
    /// Where it stops being shown: the next frame's `pts` once known, else `pts + duration`.
    end: i64,
    /// The next frame is known (`end` is its `pts`).
    linked: bool,
    /// The stream's first frame (shown for times before it too) or last (shown for all after).
    first: bool,
    last: bool,
    bytes: usize,
    gpu: bool,
    used: u64,
}

struct Cache {
    entries: BTreeMap<Key, Entry>,
    bytes: usize,
    buffers: usize,
    clock: u64,
    max_bytes: usize,
    max_buffers: usize,
}

/// The cache's default size in bytes, for every file together.
pub const CACHE_BYTES: usize = 512 << 20;
/// The most decoder buffers the cache keeps alive (each is a picture in the decoder's own pool).
#[cfg(not(target_os = "android"))]
pub const CACHE_BUFFERS: usize = 48;
/// The most decoder buffers the cache keeps alive: on Android an image reader lends out only a
/// few (`decode::android`'s), and a decoder whose images are all held stops.
#[cfg(target_os = "android")]
pub const CACHE_BUFFERS: usize = 6;

static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(|| {
    Mutex::new(Cache {
        entries: BTreeMap::new(),
        bytes: 0,
        buffers: 0,
        clock: 0,
        max_bytes: CACHE_BYTES,
        max_buffers: CACHE_BUFFERS,
    })
});

/// Sets how much the cache of decoded pictures keeps: bytes in all, and decoder buffers.
pub fn set_cache_limits(bytes: usize, buffers: usize) {
    let mut c = lock(&CACHE);
    c.max_bytes = bytes;
    c.max_buffers = buffers;
    c.evict();
}

impl Cache {
    fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }

    /// The frame shown at `ts`, if it's here.
    fn lookup(&mut self, base: Key, ts: i64) -> Option<VideoFrame> {
        let now = self.tick();
        let lo = Key { pts: i64::MIN, ..base };
        let hit = match self.entries.range_mut(lo..=Key { pts: ts, ..base }).next_back() {
            Some((_, e)) if ts < e.end || e.last => Some(e),
            Some(_) => None,
            None => match self.entries.range_mut(Key { pts: ts, ..base }..=Key { pts: i64::MAX, ..base }).next() {
                Some((_, e)) if e.first => Some(e),
                _ => None,
            },
        }?;
        hit.used = now;
        Some(hit.frame.clone())
    }

    /// The frame after the one at `pts`, if it's known and here; `Err(())` when it's known
    /// there's none (the stream's last).
    fn successor(&mut self, base: Key, pts: i64) -> std::result::Result<Option<VideoFrame>, ()> {
        let Some(e) = self.entries.get(&Key { pts, ..base }) else { return Ok(None) };
        if e.last {
            return Err(());
        }
        if !e.linked {
            return Ok(None);
        }
        let next = e.end;
        let now = self.tick();
        Ok(self.entries.get_mut(&Key { pts: next, ..base }).map(|e| {
            e.used = now;
            e.frame.clone()
        }))
    }

    fn insert(&mut self, key: Key, frame: VideoFrame, first: bool) {
        let (bytes, gpu) = cost(&frame);
        let used = self.tick();
        let end = frame.pts + frame.duration.max(1);
        if let Some(old) =
            self.entries.insert(key, Entry { frame, end, linked: false, first, last: false, bytes, gpu, used })
        {
            self.bytes -= old.bytes;
            self.buffers -= usize::from(old.gpu);
            // keep what was known about it
            if let Some(e) = self.entries.get_mut(&key) {
                e.first |= old.first;
                if old.linked {
                    e.end = old.end;
                    e.linked = true;
                }
                e.last |= old.last;
            }
        }
        self.bytes += bytes;
        self.buffers += usize::from(gpu);
        self.evict();
    }

    /// The frame at `prev` is followed by the one at `next` (`None`: it's the last).
    fn link(&mut self, base: Key, prev: i64, next: Option<i64>) {
        if let Some(e) = self.entries.get_mut(&Key { pts: prev, ..base }) {
            match next {
                Some(n) => {
                    e.end = n;
                    e.linked = true;
                }
                None => e.last = true,
            }
        }
    }

    fn evict(&mut self) {
        while self.bytes > self.max_bytes || self.buffers > self.max_buffers {
            let over_buffers = self.buffers > self.max_buffers;
            let Some(k) = self
                .entries
                .iter()
                .filter(|(_, e)| !over_buffers || e.gpu)
                .min_by_key(|(_, e)| e.used)
                .map(|(k, _)| *k)
            else {
                break;
            };
            let e = self.entries.remove(&k).expect("just found");
            self.bytes -= e.bytes;
            self.buffers -= usize::from(e.gpu);
        }
    }

    fn forget(&mut self, media: u64) {
        let gone: Vec<Key> = self.entries.keys().filter(|k| k.media == media).copied().collect();
        for k in gone {
            let e = self.entries.remove(&k).expect("listed");
            self.bytes -= e.bytes;
            self.buffers -= usize::from(e.gpu);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Video: the exact frame for a time

/// Pictures decoded ahead of what's been asked for.
pub const AHEAD: usize = 4;
/// Pictures a streaming cursor ([`Media::video_streaming`]) decodes ahead: it's asked for them
/// in order, as they're due.
pub const STREAMING_AHEAD: usize = 2;

/// How far ahead of the decoding position a time can be and still be reached by decoding on,
/// rather than seeking (in seconds).
const NEAR_SECONDS: u32 = 2;

enum Cmd {
    Seek { run: u64, ts: i64 },
}

enum Msg {
    /// The run for `run` starts at the sync sample at `sync`.
    Seeked(u64, i64),
    Frame(u64, VideoFrame),
    /// The run for `run` reached the end of the track.
    End(u64),
    Failed(u64, String),
}

struct Worker {
    cmds: Sender<Cmd>,
    msgs: Receiver<Msg>,
    run: u64,
    /// The time the current run was asked for, and the sync sample it started from.
    target: i64,
    sync: Option<i64>,
    /// The last frame received in this run, and the `pts` of the one before it.
    latest: Option<VideoFrame>,
    before: Option<i64>,
    ended: bool,
    /// A step back to the sync sample before was taken for this run (a frame was lost).
    stepped_back: bool,
}

/// A cursor over one video track of a [`Media`]: [`Video::frame_at`] for any time, and
/// [`Video::next_frame`] for the frames in order after it.
pub struct Video {
    media: Arc<Media>,
    track: Track,
    options: VideoOptions,
    worker: Option<Worker>,
    /// The frame handed out last (its `pts`).
    at: Option<i64>,
    /// Its pictures go into the shared cache (not for [`Media::video_streaming`]'s).
    keep: bool,
}

impl Video {
    fn new(media: Arc<Media>, track: Track, options: VideoOptions) -> Video {
        Video { media, track, options, worker: None, at: None, keep: true }
    }

    /// Another cursor over the same track, made the same way (cached or not), not positioned.
    fn twin(&self) -> Video {
        Video { keep: self.keep, ..Video::new(self.media.clone(), self.track.clone(), self.options) }
    }

    /// The time (in the track's timebase) of the frame after the one handed out last, once it's
    /// decoded: when the one handed out stops being shown (a frame's own length can fall short
    /// of it, or run past it).
    pub fn next_pts(&self) -> Option<i64> {
        let latest = self.worker.as_ref()?.latest.as_ref()?.pts;
        self.at.is_some_and(|at| at < latest).then_some(latest)
    }

    /// Starts decoding from the sync sample before `ns` on the cursor's thread and returns at
    /// once: a later [`Video::frame_at_ns`] for a time just after it finds the pictures ready.
    pub fn prepare_ns(&mut self, ns: i64) -> Result<()> {
        let ts = Timebase::NANOS.rescale_floor(ns, self.track.timebase);
        self.seek_worker(ts)
    }

    pub fn track(&self) -> &Track {
        &self.track
    }

    pub fn media(&self) -> &Arc<Media> {
        &self.media
    }

    pub fn timebase(&self) -> Timebase {
        self.track.timebase
    }

    fn key(&self) -> Key {
        Key { media: self.media.id, track: self.track.index, gpu: self.options.gpu, pts: 0 }
    }

    fn near(&self) -> i64 {
        Timebase::new(NEAR_SECONDS, 1).rescale(1, self.track.timebase)
    }

    /// The frame shown at `ts` (in the track's timebase): the last frame whose `pts` is at or
    /// before it (the first frame for a time before it, the last for a time after the end).
    /// `None` only when the track has no frame at all.
    pub fn frame_at(&mut self, ts: i64) -> Result<Option<VideoFrame>> {
        let base = self.key();
        if self.keep
            && let Some(f) = lock(&CACHE).lookup(base, ts)
        {
            self.at = Some(f.pts);
            return Ok(Some(f));
        }
        let near = self.near();
        let reuse = self.worker.as_ref().is_some_and(|w| match &w.latest {
            Some(l) => l.pts <= ts && (ts - l.pts <= near || w.ended),
            None => !w.ended && w.target <= ts && ts - w.target <= near,
        });
        if !reuse {
            self.seek_worker(ts)?;
        }
        // the last frame at or before `ts` so far
        let mut shown = self.worker.as_ref().and_then(|w| w.latest.clone()).filter(|l| l.pts <= ts);
        // decode on until a frame after `ts` (or the end): the one before it is shown at `ts`
        let got = loop {
            let Some(f) = self.pull()? else { break shown };
            if f.pts <= ts {
                shown = Some(f);
                continue;
            }
            if shown.is_some() {
                break shown;
            }
            let w = self.worker.as_mut().expect("positioned");
            // nothing at or before `ts` though the run started at or before it: the frame shown
            // at `ts` was lost (it didn't decode). Once, from the sync sample before.
            match w.sync {
                Some(sync) if sync <= ts && sync > i64::MIN / 2 && !w.stepped_back => {
                    let target = w.target;
                    self.seek_worker(sync - 1)?;
                    let w = self.worker.as_mut().expect("positioned");
                    w.stepped_back = true;
                    w.target = target;
                }
                // a time before the first frame: the first frame
                _ => break Some(f),
            }
        };
        if let Some(f) = &got {
            self.at = Some(f.pts);
        }
        Ok(got)
    }

    /// [`Video::frame_at`] for a time in nanoseconds.
    pub fn frame_at_ns(&mut self, ns: i64) -> Result<Option<VideoFrame>> {
        let ts = Timebase::NANOS.rescale_floor(ns, self.track.timebase);
        self.frame_at(ts)
    }

    /// The frame after the one handed out last (the first frame if none was); `None` at the end.
    pub fn next_frame(&mut self) -> Result<Option<VideoFrame>> {
        let Some(at) = self.at else { return self.frame_at(i64::MIN / 2) };
        let base = self.key();
        match if self.keep { lock(&CACHE).successor(base, at) } else { Ok(None) } {
            Ok(Some(f)) => {
                self.at = Some(f.pts);
                return Ok(Some(f));
            }
            Ok(None) => {}
            Err(()) => return Ok(None),
        }
        // the worker's last frame follows it
        if let Some(w) = &self.worker
            && w.before == Some(at)
            && let Some(l) = &w.latest
        {
            self.at = Some(l.pts);
            return Ok(Some(l.clone()));
        }
        // decode: from where the worker is when it's just there, else from a seek
        let positioned = self.worker.as_ref().is_some_and(|w| w.latest.as_ref().map(|l| l.pts) == Some(at) && !w.ended);
        if !positioned {
            self.seek_worker(at)?;
            loop {
                match self.pull()? {
                    Some(f) if f.pts <= at => continue,
                    Some(f) => {
                        self.at = Some(f.pts);
                        return Ok(Some(f));
                    }
                    None => return Ok(None),
                }
            }
        }
        match self.pull()? {
            Some(f) => {
                self.at = Some(f.pts);
                Ok(Some(f))
            }
            None => Ok(None),
        }
    }

    /// Positions the decoding thread (started on first use) at the sync sample before `ts`.
    fn seek_worker(&mut self, ts: i64) -> Result<()> {
        if self.worker.is_none() {
            let mut demux = demux::open(&self.media.path)?;
            demux.select(&[self.track.index]);
            let dec = decode::video_decoder(&self.track, self.options)?;
            let (cmds, cmd_rx) = mpsc::channel();
            let (msg_tx, msgs) = mpsc::sync_channel(if self.keep { AHEAD } else { STREAMING_AHEAD });
            let track = self.track.index;
            std::thread::Builder::new()
                .name("lightair-media decode".into())
                .spawn(move || decode_thread(demux, dec, track, cmd_rx, msg_tx))?;
            self.worker = Some(Worker {
                cmds,
                msgs,
                run: 0,
                target: 0,
                sync: None,
                latest: None,
                before: None,
                ended: true,
                stepped_back: false,
            });
        }
        let w = self.worker.as_mut().expect("made");
        w.run += 1;
        w.target = ts;
        w.sync = None;
        w.latest = None;
        w.before = None;
        w.ended = false;
        w.stepped_back = false;
        if w.cmds.send(Cmd::Seek { run: w.run, ts }).is_err() {
            self.worker = None;
            return Err(Error::Invalid("the decoding thread stopped".into()));
        }
        Ok(())
    }

    /// The next frame of the current run, cached and linked to the one before; `None` at its end.
    fn pull(&mut self) -> Result<Option<VideoFrame>> {
        let base = self.key();
        let keep = self.keep;
        let w = self.worker.as_mut().ok_or_else(|| Error::Invalid("nothing to decode".into()))?;
        if w.ended {
            return Ok(None);
        }
        loop {
            let msg = match w.msgs.recv() {
                Ok(m) => m,
                Err(_) => {
                    w.ended = true;
                    self.worker = None;
                    return Err(Error::Invalid("the decoding thread stopped".into()));
                }
            };
            match msg {
                Msg::Seeked(g, sync) if g == w.run => w.sync = Some(sync),
                Msg::Frame(g, f) if g == w.run => {
                    // decoders hand frames out in presentation order; one out of order is dropped
                    let latest = w.latest.as_ref().map(|l| l.pts);
                    if latest.is_some_and(|l| f.pts <= l) {
                        tracing::debug!("a frame out of order ({} after {latest:?}) dropped", f.pts);
                        continue;
                    }
                    if keep {
                        let mut cache = lock(&CACHE);
                        // the first frame of a run from the file's start is the stream's first (a
                        // run that starts exactly on a later sync sample isn't: earlier times
                        // aren't its)
                        let first = latest.is_none() && w.target <= 0 && w.sync.is_some_and(|s| w.target <= s);
                        cache.insert(Key { pts: f.pts, ..base }, f.clone(), first);
                        if let Some(l) = latest {
                            cache.link(base, l, Some(f.pts));
                        }
                    }
                    w.before = latest;
                    w.latest = Some(f.clone());
                    return Ok(Some(f));
                }
                Msg::End(g) if g == w.run => {
                    w.ended = true;
                    if keep && let Some(l) = &w.latest {
                        lock(&CACHE).link(base, l.pts, None);
                    }
                    return Ok(None);
                }
                Msg::Failed(g, e) if g == w.run => {
                    w.ended = true;
                    return Err(Error::Invalid(e));
                }
                _ => {} // from a run given up
            }
        }
    }
}

/// The decoding thread: runs the demuxer and decoder for one cursor, a run at a time.
fn decode_thread(
    mut demux: Box<dyn Demuxer>,
    mut dec: Box<dyn decode::VideoDecoder>,
    track: usize,
    cmds: Receiver<Cmd>,
    out: SyncSender<Msg>,
) {
    let mut run = 0;
    let mut running = false;
    // pictures presented before the sync sample a run started from have references that were
    // never decoded (leading pictures): dropped
    let mut floor = i64::MIN;
    let mut errors = 0;
    loop {
        let cmd = if running {
            match cmds.try_recv() {
                Ok(c) => Some(c),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => return,
            }
        } else {
            match cmds.recv() {
                Ok(c) => Some(c),
                Err(_) => return,
            }
        };
        if let Some(Cmd::Seek { run: g, ts }) = cmd {
            run = g;
            errors = 0;
            let _ = dec.reset();
            match demux.seek(track, ts, SeekMode::SyncBefore) {
                Ok(sync) => {
                    floor = sync;
                    running = true;
                    if out.send(Msg::Seeked(run, sync)).is_err() {
                        return;
                    }
                }
                Err(e) => {
                    running = false;
                    if out.send(Msg::Failed(run, e.to_string())).is_err() {
                        return;
                    }
                }
            }
            continue;
        }
        if !running {
            continue;
        }
        let end = match demux.read() {
            Ok(Some(p)) if p.track == track => {
                errors = 0;
                if let Err(e) = dec.send(&p) {
                    tracing::warn!("a frame at {} didn't decode (skipped): {e}", p.pts);
                }
                false
            }
            Ok(Some(_)) => continue,
            Ok(None) => {
                if let Err(e) = dec.flush() {
                    tracing::warn!("the decoder's last frames were lost: {e}");
                }
                true
            }
            Err(e) => {
                errors += 1;
                tracing::warn!("damaged data skipped: {e}");
                if errors > 32 {
                    let _ = dec.flush();
                    true
                } else {
                    continue;
                }
            }
        };
        loop {
            match dec.receive() {
                Ok(Some(f)) => {
                    if f.pts >= floor && out.send(Msg::Frame(run, f)).is_err() {
                        return;
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!("a decoded frame was lost: {e}");
                    break;
                }
            }
        }
        if end {
            running = false;
            if out.send(Msg::End(run)).is_err() {
                return;
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Pacing

/// A frame rate given as a float (29.97, 59.94, 23.976) as the exact fraction it stands for.
pub fn rate_of(fps: f64) -> Rational {
    if !(fps.is_finite() && fps > 0.0) {
        return Rational::new(30, 1);
    }
    let ntsc = fps * 1001.0 / 1000.0;
    if (ntsc - ntsc.round()).abs() < 1e-3 && (fps - fps.round()).abs() > 1e-3 {
        return Rational::new(ntsc.round() as u32 * 1000, 1001);
    }
    if (fps - fps.round()).abs() < 1e-6 {
        return Rational::new(fps.round() as u32, 1);
    }
    Rational::new((fps * 1000.0).round() as u32, 1000)
}

/// Frames at an asked rate from `start`: frame `n` is the file's last frame at or before
/// `start + n / rate` (held where the file is slower, skipped where it's faster), give or take an
/// eighth of a frame (times rounded to milliseconds). Times are
/// integers in nanoseconds; the file's in its own timebase.
pub struct Paced {
    video: Video,
    start_ns: i64,
    rate: Rational,
    n: u64,
    shown: Option<VideoFrame>,
    ahead: Option<VideoFrame>,
    ended: bool,
}

impl Paced {
    pub fn new(video: Video, start_ns: i64, rate: Rational) -> Paced {
        let rate = if rate.num == 0 || rate.den == 0 { Rational::new(30, 1) } else { rate };
        Paced { video, start_ns, rate, n: 0, shown: None, ahead: None, ended: false }
    }

    /// Starts again from `start_ns` (a seek), keeping the cursor and its decoder.
    pub fn restart(&mut self, start_ns: i64) {
        self.start_ns = start_ns;
        self.n = 0;
        self.shown = None;
        self.ahead = None;
        self.ended = false;
    }

    /// The time of frame `n` in nanoseconds.
    pub fn time_ns(&self, n: u64) -> i64 {
        // rounded to the nearest nanosecond: truncating made frame n land a hair before the source
        // frame at the same time (33 333 333 ns against 1/30 s), so it was held a frame too long
        let num = self.rate.num as i128;
        self.start_ns + ((n as i128 * 1_000_000_000 * self.rate.den as i128 + num / 2) / num) as i64
    }

    /// The time of the next frame handed out.
    pub fn next_ns(&self) -> i64 {
        self.time_ns(self.n)
    }

    pub fn video(&self) -> &Video {
        &self.video
    }

    /// The next frame; `None` once the file's last frame has been shown for its whole length.
    pub fn next_frame(&mut self) -> Result<Option<VideoFrame>> {
        let tb = self.video.timebase();
        let t_ns = self.next_ns();
        // a frame stamped a little after its step still counts (an eighth of a step): files with
        // times in whole milliseconds put 30 fps frames at 0, 33, 67, 100 ms, and 67 just missed
        // 66.67, so every third frame was skipped and the one before shown twice (20 distinct
        // pictures a second from a 30 fps file)
        let slack = (self.time_ns(1) - self.time_ns(0)) / 8;
        // to the nearest tick: a frame's own time in nanoseconds never falls short of its tick
        let ts = Timebase::NANOS.rescale(t_ns + slack, tb);
        if self.shown.is_none() {
            self.shown = self.video.frame_at(ts)?;
        }
        loop {
            if self.ahead.is_none() && !self.ended {
                self.ahead = self.video.next_frame()?;
                self.ended = self.ahead.is_none();
            }
            match &self.ahead {
                Some(f) if f.pts <= ts => self.shown = self.ahead.take(),
                _ => break,
            }
        }
        let Some(f) = &self.shown else { return Ok(None) };
        if self.ended {
            // a frame at time t exists while t is before the stream's end (last pts + its length);
            // a last frame with no length of its own is held for one output step
            let own = tb.to_ns(f.duration);
            let own = if own > 0 { own } else { self.time_ns(1) - self.time_ns(0) };
            let end_ns = tb.to_ns(f.pts) + own;
            if t_ns >= end_ns {
                return Ok(None);
            }
        }
        self.n += 1;
        Ok(Some(f.clone()))
    }
}

/// Frames for a clock: a live source's media played in real time from when it was (re)started,
/// at a speed, looping or not.
///
/// Looping is seamless: a second before the end, a second cursor is made on a thread of its
/// own and starts decoding the start, so the next round's first frame is ready when it's due.
/// The cursor of the round just ended is let go at once (a decoder and its pictures kept idle
/// for the rest of the round would double what a looping source holds).
pub struct RealTime {
    video: Video,
    /// The clock's time (ns) at which the media's start is shown.
    origin_ns: i64,
    speed: f64,
    looping: bool,
    duration_ns: i64,
    /// The round (loops so far) `video` is positioned in.
    round: i64,
    /// The cursor for the next round, decoding its start (looping, near the end).
    next: Option<Video>,
    /// The next round's cursor being made (opened and started) on a thread of its own.
    making: Option<mpsc::Receiver<Option<Video>>>,
    /// The round the next cursor was last tried for (once each).
    tried: Option<i64>,
}

/// How long before a looping file's end the next round starts decoding.
const LOOP_LEAD_NS: i64 = 1_000_000_000;

impl RealTime {
    pub fn new(video: Video, clock_ns: i64, speed: f64, looping: bool) -> RealTime {
        let tb = video.timebase();
        let duration_ns = video
            .track()
            .duration
            .map(|d| tb.to_ns(d))
            .or(video.media().info().duration_ns.gt(&0).then_some(video.media().info().duration_ns))
            .unwrap_or(0);
        RealTime {
            video,
            origin_ns: clock_ns,
            speed: if speed > 0.0 { speed } else { 1.0 },
            looping,
            duration_ns,
            round: 0,
            next: None,
            making: None,
            tried: None,
        }
    }

    /// Shows the start again from `clock_ns`.
    pub fn restart(&mut self, clock_ns: i64) {
        self.origin_ns = clock_ns;
    }

    /// Shows media time `media_ns` at `clock_ns` (and on from there): playing from a place.
    pub fn start_at(&mut self, media_ns: i64, clock_ns: i64) {
        self.origin_ns = clock_ns - (media_ns as f64 / self.speed) as i64;
    }

    /// Plays at `speed` from now on, from where it is at `clock_ns`.
    pub fn set_speed(&mut self, speed: f64, clock_ns: i64) {
        let speed = if speed > 0.0 { speed } else { 1.0 };
        let at = self.media_ns(clock_ns);
        self.speed = speed;
        self.origin_ns = clock_ns - (at as f64 / speed) as i64;
    }

    pub fn set_looping(&mut self, looping: bool) {
        self.looping = looping;
    }

    /// Takes the next round's cursor once it's been made.
    fn collect_next(&mut self) {
        if let Some(rx) = &self.making
            && let Ok(made) = rx.try_recv()
        {
            self.making = None;
            self.next = made;
        }
    }

    /// The media's length the clock loops over (0: not known).
    pub fn duration_ns(&self) -> i64 {
        self.duration_ns
    }

    /// The media's time at `clock_ns`, counted on through the loops.
    fn played_ns(&self, clock_ns: i64) -> i64 {
        (((clock_ns - self.origin_ns).max(0)) as f64 * self.speed) as i64
    }

    /// The media's time shown at `clock_ns` (looped when looping).
    pub fn media_ns(&self, clock_ns: i64) -> i64 {
        let t = self.played_ns(clock_ns);
        if self.looping && self.duration_ns > 0 { t.rem_euclid(self.duration_ns) } else { t }
    }

    /// The first clock time at which media time `media_ns` of the round shown at `clock_ns` is
    /// shown (a frame's end: when the next one is due).
    pub fn clock_at(&self, media_ns: i64, clock_ns: i64) -> i64 {
        let round = if self.looping && self.duration_ns > 0 {
            self.played_ns(clock_ns).div_euclid(self.duration_ns)
        } else {
            0
        };
        let want = round * self.duration_ns.max(0) + media_ns;
        let mut c = self.origin_ns + (want as f64 / self.speed).ceil() as i64;
        // (past the float's rounding)
        while self.played_ns(c) < want {
            c += 1;
        }
        c
    }

    /// The media time (ns) of the frame after the one [`RealTime::frame`] gave last, once it's
    /// decoded (see [`Video::next_pts`]).
    pub fn next_ns(&self) -> Option<i64> {
        self.video.next_pts().map(|pts| self.video.timebase().to_ns(pts))
    }

    /// Played to the end (never when looping).
    pub fn ended(&self, clock_ns: i64) -> bool {
        !self.looping && self.duration_ns > 0 && self.media_ns(clock_ns) >= self.duration_ns
    }

    /// The frame shown at `clock_ns`; `None` once played to the end.
    pub fn frame(&mut self, clock_ns: i64) -> Result<Option<VideoFrame>> {
        if self.ended(clock_ns) {
            return Ok(None);
        }
        let t = self.media_ns(clock_ns);
        if self.looping && self.duration_ns > 0 {
            let round = self.played_ns(clock_ns).div_euclid(self.duration_ns);
            if round != self.round {
                // the next round: from the cursor that has been decoding its start (else a seek)
                self.collect_next();
                if round == self.round + 1
                    && let Some(next) = self.next.take()
                {
                    let mut last = std::mem::replace(&mut self.video, next);
                    // (its last picture let go: nothing of a round is held after it)
                    if let Some(w) = last.worker.as_mut() {
                        w.latest = None;
                    }
                    drop(last);
                }
                self.next = None;
                self.making = None;
                self.round = round;
            }
            if self.next.is_none()
                && self.making.is_none()
                && self.tried != Some(round)
                && self.duration_ns - t <= LOOP_LEAD_NS.min(self.duration_ns / 2)
            {
                self.tried = Some(round);
                let mut next = self.video.twin();
                let (tx, rx) = mpsc::channel();
                let spawned = std::thread::Builder::new().name("lightair-media loop".into()).spawn(move || {
                    let made = match next.prepare_ns(0) {
                        Ok(()) => Some(next),
                        Err(e) => {
                            tracing::debug!("the next round can't start decoding early: {e}");
                            None
                        }
                    };
                    let _ = tx.send(made);
                });
                if spawned.is_ok() {
                    self.making = Some(rx);
                }
            }
            self.collect_next();
        }
        self.video.frame_at_ns(t)
    }
}

// ---------------------------------------------------------------------------------------------
// Sound

/// Samples of input decoded before a range's start so the resampler's and decoder's edges fall
/// outside it.
const AUDIO_PAD: i64 = 4096;
/// The shortest part a long track is decoded in, in seconds ([`Media::audio`]).
const PART_SECONDS: i64 = 30;

impl Media {
    /// Audio track `track` (an index into the file's tracks) decoded whole: interleaved f32 with
    /// `channels` at `rate`.
    pub fn audio(&self, track: usize, rate: u32, channels: u16) -> Result<Vec<f32>> {
        if let Some(all) = self.audio_in_parts(track, rate, channels) {
            return Ok(all);
        }
        self.audio_whole(track, rate, channels)
    }

    fn audio_whole(&self, track: usize, rate: u32, channels: u16) -> Result<Vec<f32>> {
        let (src, r, ch) = self.decode_audio(track, 0, None)?;
        let mixed = remix(&src, ch, channels);
        resample(&mixed, channels, r, rate)
    }

    /// A long track from a file whose index seeks to the exact sample (MP4, MOV, WAV, AIFF, CAF, MP3)
    /// decoded in parts at once, one per core: each part is a range, which lands on the samples a
    /// whole decode gives. `None` when it isn't worth it or a part couldn't be read so.
    fn audio_in_parts(&self, track: usize, rate: u32, channels: u16) -> Option<Vec<f32>> {
        use crate::sniff::Format;
        if !matches!(
            self.info.format,
            Format::Mp4 | Format::Mov | Format::Wav | Format::Aiff | Format::Caf | Format::Mp3
        ) {
            return None;
        }
        let t = self.info.tracks.get(track)?;
        let r = t.audio.as_ref()?.rate.max(1);
        let length = t.timebase.rescale(t.duration?, Timebase::per_second(r));
        let parts = std::thread::available_parallelism().map_or(1, |n| n.get()).min(8) as i64;
        let parts = parts.min(length / (PART_SECONDS * r as i64));
        if parts < 2 {
            return None;
        }
        let rate = rate.max(1);
        let total = (length as u64 * rate as u64).div_ceil(r as u64);
        let each = total.div_ceil(parts as u64);
        let pieces: Vec<Option<Vec<f32>>> = std::thread::scope(|s| {
            let jobs: Vec<_> = (0..parts as u64)
                .map(|k| {
                    let from = k * each;
                    let frames = each.min(total.saturating_sub(from)) as usize;
                    s.spawn(move || self.range(track, rate, channels, from, frames).ok().flatten())
                })
                .collect();
            jobs.into_iter().map(|j| j.join().ok().flatten()).collect()
        });
        let mut all = Vec::with_capacity(total as usize * channels.max(1) as usize);
        for p in pieces {
            all.extend(p?);
        }
        Some(all)
    }

    /// `frames` frames of audio track `track` from frame `from`, both at `rate`: the same
    /// samples [`Media::audio`] gives there, decoded from a seek (shorter where the track ends).
    pub fn audio_range(&self, track: usize, rate: u32, channels: u16, from: u64, frames: usize) -> Result<Vec<f32>> {
        if let Some(r) = self.range(track, rate, channels, from, frames)? {
            return Ok(r);
        }
        // the decoder plays at another rate than the container says (HE-AAC): whole and cut
        let c = channels.max(1) as usize;
        let all = self.audio_whole(track, rate, channels)?;
        let start = (from as usize * c).min(all.len());
        Ok(all[start..(start + frames * c).min(all.len())].to_vec())
    }

    /// [`Media::audio_range`], or `None` when the decoder plays at another rate than the
    /// container says.
    fn range(&self, track: usize, rate: u32, channels: u16, from: u64, frames: usize) -> Result<Option<Vec<f32>>> {
        let t = self.info.tracks.get(track).ok_or_else(|| Error::Invalid(format!("no track {track}")))?;
        let r = t.audio.as_ref().map_or(rate, |a| a.rate).max(1);
        let rate = rate.max(1);
        let c = channels.max(1) as usize;
        if r == rate {
            let (src, got_rate, ch) = self.decode_audio(track, from as i64, Some(from as i64 + frames as i64))?;
            return Ok((got_rate == r).then(|| remix(&src, ch, channels)));
        }
        // start on an input sample that lands exactly on an output sample, so the output's samples
        // fall where a whole decode puts them
        let g = gcd(r as u64, rate as u64);
        let step_in = (r as u64 / g) as i64;
        let step_out = (rate as u64 / g) as i64;
        let in_start = (from as i128 * r as i128 / rate as i128) as i64;
        let s0 = ((in_start - AUDIO_PAD).max(0) / step_in) * step_in;
        let o0 = s0 / step_in * step_out;
        let in_end =
            (((from as i128 + frames as i128) * r as i128 + rate as i128 - 1) / rate as i128) as i64 + AUDIO_PAD;
        let (src, got_rate, ch) = self.decode_audio(track, s0, Some(in_end))?;
        if got_rate != r {
            return Ok(None);
        }
        let mixed = remix(&src, ch, channels);
        let out = resample(&mixed, channels, r, rate)?;
        let skip = ((from as i64 - o0).max(0) as usize) * c;
        let start = skip.min(out.len());
        Ok(Some(out[start..(start + frames * c).min(out.len())].to_vec()))
    }

    /// Samples `from..to` (at the decoder's rate; `to: None` for the end) of an audio track,
    /// interleaved at its own channel count, with priming and padding dropped; and the rate and
    /// channel count.
    fn decode_audio(&self, track: usize, from: i64, to: Option<i64>) -> Result<(Vec<f32>, u32, u16)> {
        let t = self.info.tracks.get(track).ok_or_else(|| Error::Invalid(format!("no track {track}")))?;
        let info = t.audio.as_ref().ok_or_else(|| Error::Invalid(format!("track {track} has no sound")))?;
        let mut demux = demux::open(&self.path)?;
        demux.select(&[track]);
        let mut dec = decode::audio_decoder(t)?;
        let mut rate = info.rate.max(1);
        let tb = t.timebase;
        // the track's length in samples: AAC's padding stops there
        let length = t.duration.map(|d| tb.rescale(d, Timebase::per_second(rate)));
        let to = match (to, length) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        if from > 0 {
            // a packet or two before, so the decoder has warmed up by `from`
            let preroll = info.frame_samples.max(1024) as i64 * 2;
            let at = Timebase::per_second(rate).rescale_floor((from - preroll).max(0), tb);
            demux.seek(track, at, SeekMode::SyncBefore)?;
        }
        let mut channels = info.channels.max(1);
        let mut out: Vec<f32> = Vec::new();
        let mut first = true;
        let mut errors = 0;
        'read: loop {
            let p = match demux.read() {
                Ok(Some(p)) => Some(p),
                Ok(None) => {
                    let _ = dec.flush();
                    None
                }
                Err(e) => {
                    errors += 1;
                    tracing::warn!("damaged audio skipped: {e}");
                    if errors > 32 {
                        break;
                    }
                    continue;
                }
            };
            let at_end = p.is_none();
            if p.as_ref().is_some_and(|p| p.track != track) {
                continue;
            }
            if let Some(p) = &p
                && let Err(e) = dec.send(p)
            {
                tracing::warn!("audio at {} didn't decode (skipped): {e}", p.pts);
            }
            loop {
                let f = match dec.receive() {
                    Ok(Some(f)) => f,
                    Ok(None) => break,
                    Err(e) => {
                        tracing::warn!("decoded audio lost: {e}");
                        break;
                    }
                };
                if first {
                    first = false;
                    if f.rate != rate {
                        rate = f.rate;
                    }
                    channels = f.channels.max(1);
                }
                let c = channels as usize;
                let n = f.frames() as i64;
                let (lo, hi) = (
                    f.pts.max(from).max(0),
                    match to {
                        Some(t) => (f.pts + n).min(t),
                        None => f.pts + n,
                    },
                );
                if hi > lo {
                    // silence for a gap, then the overlap
                    let have = from.max(0) + (out.len() / c) as i64;
                    if lo > have {
                        out.resize(out.len() + ((lo - have) as usize) * c, 0.0);
                    }
                    let have = from.max(0) + (out.len() / c) as i64;
                    let lo = lo.max(have);
                    if hi > lo {
                        let a = ((lo - f.pts) as usize) * c;
                        let b = ((hi - f.pts) as usize) * c;
                        out.extend_from_slice(&f.samples[a..b.min(f.samples.len())]);
                    }
                }
                if to.is_some_and(|t| f.pts + n >= t) {
                    break 'read;
                }
            }
            if at_end {
                break;
            }
        }
        Ok((out, rate, channels))
    }
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a.max(1)
}

/// Interleaved samples from `from` channels to `to`, with the gains players use: mono spread to
/// two channels at −3 dB each (centred at equal power); two channels to mono summed at −3 dB;
/// 5.1 (L R C LFE Ls Rs) to stereo with the centre and surrounds at −3 dB, the LFE left out; more
/// channels to mono through stereo; otherwise the first channels kept and missing ones silent.
pub fn remix(samples: &[f32], from: u16, to: u16) -> Vec<f32> {
    let (f, t) = (from.max(1) as usize, to.max(1) as usize);
    if f == t {
        return samples.to_vec();
    }
    const M3DB: f32 = std::f32::consts::FRAC_1_SQRT_2;
    let frames = samples.len() / f;
    let mut out = Vec::with_capacity(frames * t);
    let stereo = |fr: &[f32]| -> (f32, f32) {
        match fr.len() {
            1 => (fr[0] * M3DB, fr[0] * M3DB),
            6 => (fr[0] + M3DB * fr[2] + M3DB * fr[4], fr[1] + M3DB * fr[2] + M3DB * fr[5]),
            _ => (fr[0], fr[1]),
        }
    };
    for fr in samples.chunks_exact(f) {
        if t == 1 {
            let (l, r) = stereo(fr);
            out.push((l + r) * M3DB);
        } else if t == 2 || f == 6 {
            let (l, r) = stereo(fr);
            out.push(l);
            out.push(r);
            out.extend(std::iter::repeat_n(0.0, t - 2));
        } else if f == 1 {
            out.push(fr[0] * M3DB);
            out.push(fr[0] * M3DB);
            out.extend(std::iter::repeat_n(0.0, t - 2));
        } else {
            for c in 0..t {
                out.push(fr.get(c).copied().unwrap_or(0.0));
            }
        }
    }
    out
}

/// Interleaved samples from rate `from` to `to` (a synchronous FFT resampler, its delay trimmed:
/// output sample `k` is at time `k / to` of the input's `0`).
pub fn resample(samples: &[f32], channels: u16, from: u32, to: u32) -> Result<Vec<f32>> {
    use rubato::audioadapter_buffers::direct::InterleavedSlice;
    use rubato::{Fft, FixedSync, Resampler};
    let c = channels.max(1) as usize;
    if from == to || samples.is_empty() {
        return Ok(samples.to_vec());
    }
    let frames = samples.len() / c;
    // chunks of 1024 frames in; FFTs over the whole chunk when the rate comes down (measured
    // twice as fast for 48 kHz to 8 kHz), over quarters otherwise
    let sub = if to < from { 1 } else { 4 };
    let mut r = Fft::<f32>::new_custom(
        from as usize,
        to as usize,
        1024,
        sub,
        c,
        rubato::WindowFunction::BlackmanHarris2,
        FixedSync::Input,
    )
    .map_err(|e| Error::Invalid(format!("resampler: {e}")))?;
    let input = InterleavedSlice::new(&samples[..frames * c], c, frames)
        .map_err(|e| Error::Invalid(format!("resampler: {e}")))?;
    let out = r.process_all(&input, frames, None).map_err(|e| Error::Invalid(format!("resampler: {e}")))?;
    let mut out = out.take_data();
    // the length in integers (the resampler rounds a float ratio up)
    let len = (frames as u64 * to as u64).div_ceil(from as u64) as usize;
    out.truncate(len * c);
    Ok(out)
}

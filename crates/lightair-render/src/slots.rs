//! One object of a video several share. A raw take records its overlays side by side in one video
//! (a sheet), since a Mac's video encoder can't keep up with a file each at the canvas's rate
//! (`docs/plans/raw-recording.md`). Beside it each object has a small `.slot` file saying which
//! sheet, where in it the object is, and from when to when: together they're the sheet's map.
//!
//! A `.slot` reads as a video of that object alone, everywhere media are read
//! ([`crate::media::backend`]): its own size and length, thumbnails and frames, no sound. Clips
//! playing in step share one decode of the sheet: readers of the same sheet at about the same
//! moment take their part of the same decoded picture ([`Shared`]).

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use serde::{Deserialize, Serialize};

use crate::media::{Backend, Contents, MediaError, Picture, Probe, VideoReader};

pub const EXTENSION: &str = "slot";

/// An object's place in a sheet.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Slot {
    /// The sheet: a video beside this file.
    pub sheet: String,
    /// Its picture's size.
    pub sheet_size: (u32, u32),
    /// The object's box in it (pixels): left, top, width, height.
    pub at: [u32; 4],
    /// When the object has it, on the sheet's own clock (`to_ms` none: to its end).
    #[serde(default)]
    pub from_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_ms: Option<u64>,
}

impl Slot {
    pub fn write(&self, path: &Path) -> std::io::Result<()> {
        std::fs::write(path, serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?)
    }
}

pub fn is_slot(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == EXTENSION)
}

/// The video slot `path` is in.
pub(crate) fn sheet_of(path: &Path) -> Option<PathBuf> {
    read(path).ok().map(|(_, sheet)| sheet)
}

/// The slot `path` is and its sheet's file.
fn read(path: &Path) -> Result<(Slot, PathBuf), MediaError> {
    let bad = || MediaError::Unreadable(path.to_path_buf());
    let slot: Slot = serde_json::from_slice(&std::fs::read(path)?).map_err(|_| bad())?;
    let ([x, y, w, h], (sw, sh)) = (slot.at, slot.sheet_size);
    let inside = |a: u32, len: u32, whole: u32| len > 0 && a.checked_add(len).is_some_and(|end| end <= whole);
    let name = Path::new(&slot.sheet).file_name().ok_or_else(bad)?;
    if !inside(x, w, sw) || !inside(y, h, sh) {
        return Err(bad());
    }
    let sheet = path.with_file_name(name);
    Ok((slot, sheet))
}

/// The backend with `.slot` files read through it.
pub(crate) struct Slots(pub Arc<dyn Backend>);

impl Backend for Slots {
    fn probe(&self, path: &Path) -> Result<Probe, MediaError> {
        if !is_slot(path) {
            return self.0.probe(path);
        }
        let (slot, sheet) = read(path)?;
        let p = self.0.probe(&sheet)?;
        Ok(Probe { width: slot.at[2], height: slot.at[3], duration_ms: length(&slot, p.duration_ms), ..p })
    }

    fn contents(&self, path: &Path) -> Result<Contents, MediaError> {
        if !is_slot(path) {
            return self.0.contents(path);
        }
        let (slot, sheet) = read(path)?;
        let c = self.0.contents(&sheet)?;
        let duration_ms = length(&slot, c.duration_ms);
        Ok(Contents { width: slot.at[2], height: slot.at[3], duration_ms, audio: false, ..c })
    }

    fn audio_tracks(&self, path: &Path) -> Vec<String> {
        if is_slot(path) { Vec::new() } else { self.0.audio_tracks(path) }
    }

    fn video(
        &self,
        path: &Path,
        start_ms: u64,
        fps: f64,
        size: (u32, u32),
    ) -> Result<Box<dyn VideoReader>, MediaError> {
        if !is_slot(path) {
            return self.0.video(path, start_ms, fps, size);
        }
        let (slot, sheet) = read(path)?;
        let mut r = SlotReader {
            inner: self.0.clone(),
            shared: None,
            sheet,
            slot,
            size,
            fps: if fps > 0.0 { fps } else { 30.0 },
            start_ms,
            read: 0,
        };
        r.join()?;
        Ok(Box::new(r))
    }

    fn frame_at(&self, path: &Path, t_ms: u64, size: (u32, u32)) -> Result<Vec<u8>, MediaError> {
        if !is_slot(path) {
            return self.0.frame_at(path, t_ms, size);
        }
        let (slot, sheet) = read(path)?;
        let whole = self.0.frame_at(&sheet, slot.from_ms + t_ms, slot.sheet_size)?;
        cut(&whole, slot.sheet_size, slot.at, size).ok_or_else(|| MediaError::Unreadable(path.to_path_buf()))
    }

    fn audio(&self, path: &Path, track: Option<u32>, rate: u32, channels: u32) -> Result<Vec<f32>, MediaError> {
        if is_slot(path) { Ok(Vec::new()) } else { self.0.audio(path, track, rate, channels) }
    }

    fn audio_range(
        &self,
        path: &Path,
        track: Option<u32>,
        rate: u32,
        channels: u32,
        from: u64,
        frames: usize,
    ) -> Result<Vec<f32>, MediaError> {
        if is_slot(path) { Ok(Vec::new()) } else { self.0.audio_range(path, track, rate, channels, from, frames) }
    }

    fn thumbnails(
        &self,
        path: &Path,
        every_ms: u64,
        size: (u32, u32),
        keyframes: bool,
    ) -> Result<Vec<Vec<u8>>, MediaError> {
        if !is_slot(path) {
            return self.0.thumbnails(path, every_ms, size, keyframes);
        }
        // the sheet's own, small enough that the object is as big as asked, cut to it
        let (slot, sheet) = read(path)?;
        let every = every_ms.max(1);
        let ([x, y, w, h], (sw, sh)) = (slot.at, slot.sheet_size);
        let k = (size.0 as f64 / w as f64).max(size.1 as f64 / h as f64).min(1.0);
        let on = |v: u32| (v as f64 * k).round() as u32;
        let small = ((on(sw).max(2)) & !1, (on(sh).max(2)) & !1);
        let at = [on(x).min(small.0 - 1), on(y).min(small.1 - 1), on(w).max(1), on(h).max(1)];
        let at = [at[0], at[1], at[2].min(small.0 - at[0]), at[3].min(small.1 - at[1])];
        let all = self.0.thumbnails(&sheet, every, small, keyframes)?;
        let first = (slot.from_ms / every) as usize;
        let last = slot.to_ms.map_or(usize::MAX, |t| t.div_ceil(every) as usize);
        let mine = all.into_iter().take(last).skip(first);
        Ok(mine.filter_map(|t| cut(&t, small, at, size)).collect())
    }
}

fn length(slot: &Slot, sheet_ms: u64) -> u64 {
    slot.to_ms.unwrap_or(sheet_ms).min(sheet_ms).saturating_sub(slot.from_ms)
}

/// The part `at` of `whole` (4 bytes a pixel, `from` its size), at `size`.
fn cut(whole: &[u8], from: (u32, u32), at: [u32; 4], size: (u32, u32)) -> Option<Vec<u8>> {
    let [x, y, w, h] = at.map(|v| v as usize);
    let row = from.0 as usize * 4;
    let mut out = Vec::with_capacity(w * h * 4);
    for line in y..y + h {
        out.extend_from_slice(whole.get(line * row + x * 4..line * row + (x + w) * 4)?);
    }
    scaled(out, (at[2], at[3]), size)
}

fn scaled(px: Vec<u8>, from: (u32, u32), size: (u32, u32)) -> Option<Vec<u8>> {
    if from == size {
        return Some(px);
    }
    let img = image::RgbaImage::from_raw(from.0, from.1, px)?;
    Some(image::imageops::resize(&img, size.0, size.1, image::imageops::FilterType::Triangle).into_raw())
}

/// Pictures a shared decode keeps: clips drawn one after another take the same one, and one a
/// frame or two off still finds its own. (Few: they may be the decoder's own buffers.)
const KEPT: usize = 4;
/// A reader this far ahead of a decode joins it (ms); further, it starts its own.
const NEAR_MS: u64 = 500;

/// A decode of a sheet at its full size, for the readers in step with it.
struct Shared {
    sheet: PathBuf,
    fps: f64,
    reader: Box<dyn VideoReader>,
    /// The last pictures and their times.
    kept: VecDeque<(u64, Arc<Picture>)>,
    ended: bool,
}

/// Every decode running (gone with its last reader).
static SHARED: Mutex<Vec<Weak<Mutex<Shared>>>> = Mutex::new(Vec::new());

impl Shared {
    /// Whether it still has, or soon reads, the picture at `ms`.
    fn near(&self, ms: u64) -> bool {
        let next = self.reader.next_ms();
        let oldest = self.kept.front().map_or(next, |(t, _)| *t);
        ms + 1 >= oldest && ms <= next + NEAR_MS && !self.ended
    }

    /// The picture showing at `ms`: `Ok(None)` past the end, `Err` when it's gone by.
    fn at(&mut self, ms: u64) -> Result<Option<Arc<Picture>>, ()> {
        while !self.ended && self.reader.next_ms() <= ms + 1 {
            let t = self.reader.next_ms();
            match self.reader.next_picture() {
                Some(p) => {
                    self.kept.push_back((t, Arc::new(p)));
                    while self.kept.len() > KEPT {
                        self.kept.pop_front();
                    }
                }
                None => self.ended = true,
            }
        }
        if self.ended && self.reader.next_ms() <= ms + 1 {
            return Ok(None);
        }
        self.kept.iter().rev().find(|(t, _)| *t <= ms + 1).map(|(_, p)| Some(p.clone())).ok_or(())
    }
}

struct SlotReader {
    inner: Arc<dyn Backend>,
    shared: Option<Arc<Mutex<Shared>>>,
    sheet: PathBuf,
    slot: Slot,
    size: (u32, u32),
    fps: f64,
    start_ms: u64,
    read: u64,
}

impl SlotReader {
    /// The object's own time of its next picture, in the sheet.
    fn at_ms(&self) -> u64 {
        self.slot.from_ms + self.next_ms()
    }

    /// Takes part in a decode of the sheet that's about where it is, or starts one.
    fn join(&mut self) -> Result<(), MediaError> {
        let at = self.at_ms();
        self.shared = None;
        let mut all = SHARED.lock().unwrap_or_else(|e| e.into_inner());
        all.retain(|w| w.strong_count() > 0);
        let found = all.iter().filter_map(Weak::upgrade).find(|s| {
            // (one being read right now is waited for: it's a frame's work)
            let s = s.lock().unwrap_or_else(|e| e.into_inner());
            s.sheet == self.sheet && s.fps == self.fps && s.near(at)
        });
        let shared = match found {
            Some(s) => s,
            None => {
                let reader = self.inner.video(&self.sheet, at, self.fps, self.slot.sheet_size)?;
                tracing::debug!(sheet = %self.sheet.display(), at, "a shared video's decode starts");
                let (sheet, fps) = (self.sheet.clone(), self.fps);
                let s = Arc::new(Mutex::new(Shared { sheet, fps, reader, kept: VecDeque::new(), ended: false }));
                all.push(Arc::downgrade(&s));
                s
            }
        };
        self.shared = Some(shared);
        Ok(())
    }

    /// The sheet's picture with the object's next in it.
    fn whole(&mut self) -> Option<Arc<Picture>> {
        let at = self.at_ms();
        if self.slot.to_ms.is_some_and(|to| at >= to) {
            return None;
        }
        for _ in 0..2 {
            let took = self.shared.as_ref()?.lock().unwrap_or_else(|e| e.into_inner()).at(at);
            match took {
                Ok(p) => return p,
                // the others went on without it: a decode of its own (or theirs, where they are)
                Err(()) => self.join().ok()?,
            }
        }
        None
    }

    fn picture(&mut self) -> Option<Vec<u8>> {
        let whole = self.whole()?;
        self.cut_from(&whole)
    }

    /// The object's picture in `whole`, as bytes.
    fn cut_from(&mut self, whole: &Picture) -> Option<Vec<u8>> {
        let [_, _, w, h] = self.slot.at;
        let px = match whole {
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            Picture::Buffer(b) if b.is_direct() => b.rgba_of(self.slot.at)?,
            p => cut(&p.rgba(), self.slot.sheet_size, self.slot.at, (w, h))?,
        };
        self.read += 1;
        scaled(px, (w, h), self.size)
    }
}

impl VideoReader for SlotReader {
    fn next_ms(&self) -> u64 {
        self.start_ms + (self.read as f64 * 1000.0 / self.fps) as u64
    }

    fn next(&mut self, buf: &mut Vec<u8>) -> bool {
        match self.picture() {
            Some(p) => {
                *buf = p;
                true
            }
            None => false,
        }
    }

    /// On macOS and iOS its box copied on the GPU, with nothing read back.
    fn next_picture(&mut self) -> Option<Picture> {
        let whole = self.whole()?;
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        if (self.slot.at[2], self.slot.at[3]) == self.size
            && let Picture::Buffer(b) = &*whole
            && let Some(t) = b.texture_of(self.slot.at)
        {
            self.read += 1;
            return Some(Picture::Texture(t));
        }
        self.cut_from(&whole).map(Picture::Rgba)
    }

    fn seek(&mut self, start_ms: u64) -> bool {
        (self.start_ms, self.read) = (start_ms, 0);
        self.join().is_ok()
    }
}

//! A raw take's screen in the Editor (docs/plans/raw-takes-as-live.md, 1d): how it looked live and
//! how it looks now ([`TakeScreen`], on its medium: one for each screen object of the show), and
//! what the take's files say of it, in the medium's own time ([`Inputs`]): the pointer, clicks and
//! keys on it, and the views and pointer places recorded as it was shown.
//!
//! A take from before screens were kept so (a medium with a `studio_take` and no [`TakeScreen`], in a
//! project edited then) is drawn as it always was: across the frame, its look in a file of the
//! workspace's.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime};

use lightair_model::{Id, ScreenZoomPointer};
use lightair_store::input_log::{Entry, Log, Record};
use lightair_store::views::{self, Kept, Rect, Views};
use serde::{Deserialize, Serialize};

use crate::edit::{Edit, Look, Mask, Pointer, Zoom};
use crate::sequence::{Background, Media};

/// A screen of a raw take: which it was, and how it zooms, shows the pointer, clicks and keys and
/// shrinks cameras, live and now. Its zooms are on its clips ([`crate::sequence::Clip::zooms`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TakeScreen {
    /// Its object in the show, and the source it showed.
    pub object: Id,
    pub source: Id,
    /// When its file starts on the take's clock (ms).
    #[serde(default)]
    pub start_ms: u64,
    /// The take kept what its zooms and pointer did (`views.bin`).
    #[serde(default)]
    pub recorded: bool,
    /// Its file has the system's pointer in it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pointer_in_file: bool,
    /// How it looked live, and looks now (`None`: the screen as it is, nothing drawn on it).
    pub live: Option<ScreenZoomPointer>,
    pub look: Option<ScreenZoomPointer>,
    /// The cameras of its scene (their objects and names): what `shrink` can name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cameras: Vec<(Id, String)>,
    /// What only the Editor has: the frame around it, what's behind it, areas hidden, the pointer
    /// gone while keys are pressed, and the stretches (the medium's ms) with no keys or pointer shown.
    #[serde(default)]
    pub frame: Look,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backdrop: Option<Background>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub masks: Vec<Mask>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hide_typing: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keys_hidden: Vec<(u64, u64)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pointer_hidden: Vec<(u64, u64)>,
}

impl TakeScreen {
    /// `object` as it was live.
    pub fn new(object: Id, source: Id, start_ms: u64, live: Option<ScreenZoomPointer>) -> TakeScreen {
        TakeScreen {
            object,
            source,
            start_ms,
            recorded: false,
            pointer_in_file: false,
            look: live.clone(),
            live,
            cameras: Vec::new(),
            frame: Look::default(),
            backdrop: None,
            masks: Vec::new(),
            hide_typing: false,
            keys_hidden: Vec::new(),
            pointer_hidden: Vec::new(),
        }
    }

    /// Whether there's a card around it: space, or something behind it.
    pub fn framed(&self) -> bool {
        self.frame.padding > 0.0 || self.frame.inset > 0.0 || self.backdrop.is_some()
    }

    /// Its pointer moves, fades and turns as it did live: where it was recorded is where it is.
    pub fn pointer_as_live(&self) -> bool {
        let same = |a: &ScreenZoomPointer, b: &ScreenZoomPointer| {
            a.pointer_drawn == b.pointer_drawn
                && a.pointer_hidden == b.pointer_hidden
                && a.pointer_smoothing == b.pointer_smoothing
                && a.pointer_idle_s == b.pointer_idle_s
                && a.pointer_tilt == b.pointer_tilt
        };
        self.recorded && !self.hide_typing && matches!((&self.live, &self.look), (Some(a), Some(b)) if same(a, b))
    }

    /// The cameras it shrinks do as they did live.
    pub fn shrinks_as_live(&self) -> bool {
        let of = |l: &Option<ScreenZoomPointer>| {
            l.as_ref().filter(|l| !l.shrink.is_empty()).map(|l| (l.shrink.clone(), l.shrink_to, l.zoom_scale))
        };
        self.recorded && of(&self.live) == of(&self.look)
    }

    /// As the edit of a take: what the pointer and keys lanes, the click sounds and the frame's
    /// controls read and change ([`TakeScreen::set_edit`]).
    fn edit(&self, duration_ms: u64) -> Edit {
        let mut e = Edit::new(duration_ms.max(1));
        let l = self.look.clone().unwrap_or_else(|| ScreenZoomPointer {
            pointer_drawn: false,
            clicks: 0,
            ..ScreenZoomPointer::default()
        });
        e.pointer = Pointer {
            style: l.pointer_style,
            size: l.pointer_size,
            smoothing: l.pointer_smoothing,
            hidden: self.look.is_none() || l.pointer_hidden,
            clicks: if l.pointer_drawn { l.clicks } else { 0 },
            idle_hide: l.pointer_idle_s > 0.0,
            hide_typing: self.hide_typing,
            idle_s: l.pointer_idle_s,
            tilt: l.pointer_tilt,
        };
        e.keys = l.keys;
        e.click_sound = l.click_sound;
        e.look = self.frame;
        e.backdrop = self.backdrop.clone();
        e.masks = self.masks.clone();
        e.keys_hidden = self.keys_hidden.clone();
        e.pointer_hidden = self.pointer_hidden.clone();
        e
    }

    fn set_edit(&mut self, e: &Edit, was: &Edit) {
        self.frame = Look { backdrop: -1, ..e.look };
        self.backdrop = e.backdrop_now();
        self.masks = e.masks.clone();
        self.hide_typing = e.pointer.hide_typing;
        self.keys_hidden = e.keys_hidden.clone();
        self.pointer_hidden = e.pointer_hidden.clone();
        if (e.pointer, e.keys, e.click_sound) == (was.pointer, was.keys, was.click_sound) {
            return;
        }
        let l = self.look.get_or_insert_with(|| ScreenZoomPointer {
            zoom: ScreenZoomPointer::ZOOM_OFF,
            pointer_drawn: false,
            clicks: 0,
            ..ScreenZoomPointer::default()
        });
        (l.keys, l.click_sound) = (e.keys, e.click_sound);
        let (p, q) = (&e.pointer, &was.pointer);
        if p.hidden != q.hidden {
            l.pointer_hidden = p.hidden;
        }
        if p.style != q.style {
            (l.pointer_style, l.pointer_drawn) = (p.style, true);
        }
        if p.clicks != q.clicks {
            l.clicks = p.clicks;
        }
        (l.pointer_size, l.pointer_smoothing, l.pointer_tilt) = (p.size, p.smoothing, p.tilt);
        if (p.idle_hide, p.idle_s) != (q.idle_hide, q.idle_s) {
            l.pointer_idle_s = if p.idle_hide { if p.idle_s > 0.0 { p.idle_s } else { 3.0 } } else { 0.0 };
        }
    }
}

impl Media {
    /// Its picture is the whole frame with the take's screen in it, drawn with its look: a take's
    /// main picture in a project made before screens had places of their own.
    pub fn fills_frame(&self) -> bool {
        self.studio_take.is_some() && self.screen.is_none()
    }

    /// How a take's screen looks, as an edit: from the medium itself, else from its file in the
    /// workspace, else the take's own (a new one when there's none).
    pub fn take_edit(&self) -> Edit {
        self.saved_edit().unwrap_or_else(|| Edit::new(self.duration_ms.max(1)))
    }

    /// [`Media::take_edit`] when there is one.
    pub fn saved_edit(&self) -> Option<Edit> {
        if let Some(s) = &self.screen {
            return Some(s.edit(self.duration_ms));
        }
        Edit::load(&self.look.clone().or_else(|| Some(self.studio_take.as_ref()?.join("edit.json")))?).ok()
    }

    /// Changes how a take's screen looks, kept in the medium. False for one whose look is a file.
    pub fn change_take_edit(&mut self, f: impl FnOnce(&mut Edit)) -> bool {
        let duration = self.duration_ms;
        let Some(s) = &mut self.screen else { return false };
        let was = s.edit(duration);
        let mut e = was.clone();
        f(&mut e);
        s.set_edit(&e, &was);
        true
    }

    /// The pointer, clicks and keys of the take it's a screen of, on it and in its own time.
    pub fn take_log(&self) -> Option<Arc<Log>> {
        let folder = self.studio_take.as_ref()?;
        match &self.screen {
            Some(s) => Some(inputs(folder, s).log.clone()).filter(|l| !l.records.is_empty()),
            None => Log::read(&folder.join("input.bin")).ok().map(Arc::new),
        }
    }

    /// What the take kept of its screen as it was shown.
    pub fn take_inputs(&self) -> Option<Arc<Inputs>> {
        Some(inputs(self.studio_take.as_ref()?, self.screen.as_ref()?))
    }

    /// The zooms it did live, or (from a take that didn't keep them) those its clicks and keys make.
    pub fn live_zooms(&self) -> Vec<Zoom> {
        let Some(s) = &self.screen else { return Vec::new() };
        let Some(live) = &s.live else { return Vec::new() };
        match self.take_inputs().filter(|_| s.recorded) {
            Some(i) => crate::screen_zoom::recorded(&i.kept.views, live, s.start_ms, self.duration_ms),
            None => crate::screen_zoom::made(live, self.take_log().as_deref(), self.duration_ms),
        }
    }

    /// The zooms its look makes now ([`crate::screen_zoom::zooms_for`]).
    pub fn look_zooms(&self) -> Vec<Zoom> {
        let Some(s) = &self.screen else { return Vec::new() };
        let log = self.take_log();
        let live = self.live_zooms();
        crate::screen_zoom::zooms_for(s.look.as_ref(), s.live.as_ref(), &live, log.as_deref(), self.duration_ms)
    }
}

/// What a take's files say of one of its screens, in its medium's time.
#[derive(Debug, Default)]
pub struct Inputs {
    /// The pointer, clicks and keys, in points from the screen's top-left corner (its size in points
    /// the log's display).
    pub log: Arc<Log>,
    /// As it was shown (µs on the take's clock).
    pub kept: Kept,
    /// Its size in points.
    pub points: (f32, f32),
}

type Stamp = Option<(SystemTime, u64)>;

fn stamp(file: &Path) -> Stamp {
    let m = std::fs::metadata(file).ok()?;
    Some((m.modified().ok()?, m.len()))
}

/// A take's files as they were read: again when they change.
struct Take {
    stamps: [Stamp; 3],
    views: Views,
    log: Option<Log>,
    /// Each file's source and when it starts (by name).
    files: HashMap<String, (Id, u64)>,
    screens: HashMap<(Id, u64), Arc<Inputs>>,
}

/// The takes read lately: the last few.
static TAKES: LazyLock<Mutex<Vec<(PathBuf, Take)>>> = LazyLock::new(Default::default);
const KEPT_TAKES: usize = 8;

fn with_take<T>(folder: &Path, f: impl FnOnce(&mut Take) -> T) -> T {
    let mut takes = TAKES.lock().unwrap_or_else(|e| e.into_inner());
    let stamps = [views::FILE, "input.bin", "take.json"].map(|n| stamp(&folder.join(n)));
    let at = takes.iter().position(|(p, t)| p == folder && t.stamps == stamps);
    let mut entry = match at {
        Some(i) => takes.remove(i),
        None => {
            takes.retain(|(p, _)| p != folder);
            let doc: serde_json::Value = std::fs::read(folder.join("take.json"))
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or_default();
            let files = doc["video"].as_array().into_iter().flatten().filter_map(|v| {
                let id: Id = serde_json::from_value(v["input"].clone()).ok()?;
                Some((v["file"].as_str()?.to_string(), (id, v["start_ms"].as_u64().unwrap_or(0))))
            });
            let take = Take {
                stamps,
                views: Views::read(&folder.join(views::FILE)).unwrap_or_default(),
                log: Log::read(&folder.join("input.bin")).ok(),
                files: files.collect(),
                screens: HashMap::new(),
            };
            (folder.to_path_buf(), take)
        }
    };
    let out = f(&mut entry.1);
    takes.push(entry);
    if takes.len() > KEPT_TAKES {
        takes.remove(0);
    }
    out
}

fn inputs(folder: &Path, s: &TakeScreen) -> Arc<Inputs> {
    with_take(folder, |t| {
        if let Some(i) = t.screens.get(&(s.object, s.start_ms)) {
            return i.clone();
        }
        let frames = t.views.get(s.source).map(|k| k.frames.clone()).unwrap_or_default();
        let made = Arc::new(Inputs {
            points: frames
                .0
                .first()
                .map(|(_, f)| (f.2.max(1.0), f.3.max(1.0)))
                .unwrap_or_else(|| t.log.as_ref().map(crate::zoom::display).map_or((1.0, 1.0), |d| (d.2, d.3))),
            log: Arc::new(t.log.as_ref().map(|l| log_on(l, &frames, s.start_ms)).unwrap_or_default()),
            kept: t.views.get(s.object).cloned().unwrap_or_default(),
        });
        t.screens.insert((s.object, s.start_ms), made.clone());
        made
    })
}

/// `log` on one screen: positions from its corner, wherever it was on the desktop then (`frames`;
/// none kept: where the log says the take's screen was), times from its file's start.
fn log_on(log: &Log, frames: &views::Track<Rect>, start_ms: u64) -> Log {
    let first = frames.0.first().map(|f| f.1).unwrap_or_else(|| crate::zoom::display(log));
    let size = (first.2.max(1.0), first.3.max(1.0));
    let start = Duration::from_millis(start_ms);
    let on = |at: Duration, x: f32, y: f32| {
        let f = frames.held(at.as_micros() as u64).unwrap_or(first);
        ((x - f.0) / f.2.max(1.0) * size.0, (y - f.1) / f.3.max(1.0) * size.1)
    };
    let zero = Duration::ZERO;
    let mut records = vec![
        Record { at: zero, entry: Entry::Display { x: 0.0, y: 0.0 } },
        Record { at: zero, entry: Entry::DisplaySize { w: size.0, h: size.1 } },
    ];
    // (where the pointer was, and how it looked, as its file began)
    let (mut place, mut shape) = (None, None);
    let mut begun = false;
    for r in &log.records {
        let entry = match r.entry {
            Entry::Display { .. } | Entry::DisplaySize { .. } => continue,
            Entry::Move { x, y } => {
                let (x, y) = on(r.at, x, y);
                Entry::Move { x, y }
            }
            Entry::Down { button, x, y } => {
                let (x, y) = on(r.at, x, y);
                Entry::Down { button, x, y }
            }
            Entry::Up { button, x, y } => {
                let (x, y) = on(r.at, x, y);
                Entry::Up { button, x, y }
            }
            e => e,
        };
        if r.at < start {
            match entry {
                Entry::Move { .. } => place = Some(entry),
                Entry::Shape(_) => shape = Some(entry),
                _ => {}
            }
            continue;
        }
        if !std::mem::replace(&mut begun, true) {
            records.extend([place, shape].into_iter().flatten().map(|entry| Record { at: zero, entry }));
        }
        records.push(Record { at: r.at - start, entry });
    }
    if !begun {
        records.extend([place, shape].into_iter().flatten().map(|entry| Record { at: zero, entry }));
    }
    Log { listening: log.listening, records }
}

/// The furthest a take's picture is shown from where its file has it (ms, either way): a show running
/// far behind.
const LATEST_MS: i32 = 250;
/// And beside a privacy cut: less than its cover is longer than the cut at each end
/// ([`crate::covers`]), so no frame from inside one can come out from under it.
const LATEST_BY_A_CUT_MS: i32 = 40;

/// How much later than its file has it the picture of `m` was on air at `ms` of it (ms; before nought:
/// sooner): the show's frame had one captured a little before.
pub fn late(m: &Media, ms: u64) -> i32 {
    let late = kept_late(m, ms);
    if late.abs() <= LATEST_BY_A_CUT_MS {
        return late;
    }
    // (every moment between the two: a cut can be shorter than the show was late)
    let shown = ms.saturating_add_signed(-(late as i64));
    let (a, b) = (ms.min(shown), ms.max(shown));
    match crate::covers::covered(m).iter().any(|(x, y)| *x <= b && a <= *y) {
        true => late.clamp(-LATEST_BY_A_CUT_MS, LATEST_BY_A_CUT_MS),
        false => late,
    }
}

/// [`late`], as the take has it.
fn kept_late(m: &Media, ms: u64) -> i32 {
    let Some(folder) = m.take_folder() else { return 0 };
    let Some(name) = m.path.file_name().map(|n| n.to_string_lossy().into_owned()) else { return 0 };
    with_take(&folder, |t| {
        let Some((source, start)) = t.files.get(&name) else { return 0 };
        let us = t.views.get(*source).and_then(|k| k.late.held((ms + start) * 1000)).unwrap_or(0);
        // (down to the millisecond, as the times of the files' pictures are)
        us.div_euclid(1000).clamp(-LATEST_MS, LATEST_MS)
    })
}

/// How `object` of the take in `folder` was shrunk at `us` of it (its take's clock).
pub(crate) fn shrunk(folder: &Path, object: Id, us: u64) -> Option<views::Shrunk> {
    with_take(folder, |t| t.views.get(object).and_then(|k| k.shrunk.at(us))).filter(|s| s.by < 1.0)
}

impl crate::sequence::SeqRef<'_> {
    /// Where a point of the screen `clip` shows (`m`, its medium; shares of what it shows of it) is on
    /// the canvas at `t` (shares of that): through the card around it and where the clip is.
    pub fn point_of(&self, clip: &crate::sequence::Clip, m: &Media, p: (f32, f32), t: u64) -> (f32, f32) {
        self.point_seen(clip, m, p, t, views::WHOLE)
    }

    /// [`crate::sequence::SeqRef::point_of`], for a screen that shows `view` of itself: one that follows its
    /// pointer goes by where that is in it.
    pub(crate) fn point_seen(
        &self,
        clip: &crate::sequence::Clip,
        m: &Media,
        p: (f32, f32),
        t: u64,
        view: views::Rect,
    ) -> (f32, f32) {
        let (w, h) = (self.size.0.max(1) as f32, self.size.1.max(1) as f32);
        let inner = m.screen.as_ref().map_or(views::WHOLE, |s| crate::seqrender::inner_box(m, s));
        let (px, py) = (inner.0 + p.0 * inner.2, inner.1 + p.1 * inner.3);
        let px = if clip.flip_h { 1.0 - px } else { px };
        let py = if clip.flip_v { 1.0 - py } else { py };
        let aspect = m.width.max(1) as f32 / m.height.max(1) as f32;
        let (_, _, bw, bh) = crate::compose::fit(aspect, 0.0, 0.0, w, h);
        let tr = clip.transform_at(t);
        let mut placed = ((w / 2.0 + tr.x, h / 2.0 + tr.y), (bw * tr.scale, bh * tr.scale));
        if m.screen.is_some()
            && let Some((at, _)) =
                clip.reframe.as_ref().and_then(|_| crate::reframe::follow_at(clip, m, clip.source_held(t)))
        {
            placed = crate::seqrender::followed((w, h), clip, m, placed, at, view);
        }
        let (center, draw) = placed;
        let (dx, dy) = ((px - 0.5) * draw.0, (py - 0.5) * draw.1);
        let (s, c) = tr.rotation.to_radians().sin_cos();
        ((center.0 + dx * c - dy * s) / w, (center.1 + dx * s + dy * c) / h)
    }

    /// The point of the screen `clip` shows (shares of what it shows of it) under a point of the canvas
    /// at `t`: the way back from [`crate::sequence::SeqRef::point_of`].
    pub fn point_on(&self, clip: &crate::sequence::Clip, m: &Media, at: (f32, f32), t: u64) -> (f32, f32) {
        // (it's the same turn, scale and move for every point: three of them say what it is)
        let o = self.point_of(clip, m, (0.0, 0.0), t);
        let (x, y) = (self.point_of(clip, m, (1.0, 0.0), t), self.point_of(clip, m, (0.0, 1.0), t));
        let (ax, ay, bx, by) = (x.0 - o.0, x.1 - o.1, y.0 - o.0, y.1 - o.1);
        let (dx, dy) = (at.0 - o.0, at.1 - o.1);
        let det = ax * by - ay * bx;
        if det.abs() < 1e-9 {
            return (0.5, 0.5);
        }
        ((dx * by - dy * bx) / det, (ax * dy - ay * dx) / det)
    }
}

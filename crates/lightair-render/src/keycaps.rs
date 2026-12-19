//! Keycaps (docs/plans/keycaps.md): the keys pressed, drawn as rounded caps over a screen
//! recording. Shared by the Editor's take render (`export::Renderer`) and the live screen look
//! (`lightair-host`'s pointer), so both look alike.
//!
//! - **Grouping.** Key events become *groups*: a shortcut is its modifiers and key (⌘ ⇧ 4), a
//!   special key (Return, Esc, Tab, arrows, function and page keys) stands alone, and, with
//!   [`KeyWhich::All`], typed letters join into a word. Plain typing is never grouped otherwise.
//! - **Showing.** A group appears at once when its key goes down, stays while it's held and for
//!   `stay_ms` after, then fades out over [`FADE_MS`] (never in). Up to three show side by side.
//! - **Pictures.** Each group is a premultiplied RGBA picture (cached), placed by
//!   [`Track::shown`] in the frame's pixels, which the caller draws ([`blend_over`] on a frame in
//!   memory; the live compositor as a sprite).
//!
//! Key codes are the platform's own (macOS virtual key codes, Windows virtual keys): a take is
//! drawn with the labels of the platform it is rendered on.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use lightair_model::keycaps::{KeyPosition, KeyStyle, KeyWhich, Keycaps};
use lightair_store::input_log::{Entry, Log};
use tiny_skia::{FillRule, Paint, PathBuilder, Pixmap, Stroke, Transform};

use crate::generate::Raster;
use crate::sequence::TextStyle;

/// How long a group fades out once its time is up.
pub const FADE_MS: u64 = 100;
/// The most groups shown at once.
const MOST: usize = 3;
/// A key typed within this long of the last one joins its word (All keys).
const WORD_GAP_MS: u64 = 1_000;
/// The longest word shown (its last letters, when it's longer).
const WORD_MAX: usize = 24;
/// A cap's height as a fraction of the picture's height at size 1.
const CAP_H: f32 = 0.045;

/// One key event: when (ms), down or up, the platform's key code and the modifiers held
/// (`lightair_platform::input::modifiers`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct KeyEv {
    pub at_ms: u64,
    pub down: bool,
    pub code: u16,
    pub modifiers: u16,
}

/// The key events of an input log.
pub fn events_of(log: &Log) -> Vec<KeyEv> {
    log.records
        .iter()
        .filter_map(|r| {
            let at_ms = r.at.as_millis() as u64;
            match r.entry {
                Entry::KeyDown { code, modifiers } => Some(KeyEv { at_ms, down: true, code, modifiers }),
                Entry::KeyUp { code, modifiers } => Some(KeyEv { at_ms, down: false, code, modifiers }),
                _ => None,
            }
        })
        .collect()
}

// ------------------------------------------------------------------ labels

const CMD: u16 = 8;
const CTRL: u16 = 2;
const ALT: u16 = 4;
const SHIFT: u16 = 1;

/// The label of a key code, `None` for a key with no cap (modifiers, media keys).
pub fn label(code: u16) -> Option<&'static str> {
    #[cfg(target_os = "macos")]
    let name = match code {
        0 => "A", 1 => "S", 2 => "D", 3 => "F", 4 => "H", 5 => "G", 6 => "Z", 7 => "X", 8 => "C", 9 => "V",
        11 => "B", 12 => "Q", 13 => "W", 14 => "E", 15 => "R", 16 => "Y", 17 => "T", 18 => "1", 19 => "2",
        20 => "3", 21 => "4", 22 => "6", 23 => "5", 24 => "=", 25 => "9", 26 => "7", 27 => "-", 28 => "8",
        29 => "0", 30 => "]", 31 => "O", 32 => "U", 33 => "[", 34 => "I", 35 => "P", 36 => "Return", 37 => "L",
        38 => "J", 39 => "'", 40 => "K", 41 => ";", 42 => "\\", 43 => ",", 44 => "/", 45 => "N", 46 => "M",
        47 => ".", 48 => "Tab", 49 => "Space", 50 => "`", 51 => "⌫", 53 => "Esc", 76 => "Enter", 96 => "F5",
        97 => "F6", 98 => "F7", 99 => "F3", 100 => "F8", 101 => "F9", 103 => "F11", 105 => "F13", 107 => "F14",
        109 => "F10", 111 => "F12", 113 => "F15", 115 => "Home", 116 => "PgUp", 117 => "⌦", 118 => "F4",
        119 => "End", 120 => "F2", 121 => "PgDn", 122 => "F1", 123 => "←", 124 => "→", 125 => "↓", 126 => "↑",
        _ => return None,
    };
    #[cfg(not(target_os = "macos"))]
    let name = match code {
        0x08 => "⌫", 0x09 => "Tab", 0x0D => "Return", 0x1B => "Esc", 0x20 => "Space", 0x21 => "PgUp", 0x22 => "PgDn",
        0x23 => "End", 0x24 => "Home", 0x25 => "←", 0x26 => "↑", 0x27 => "→", 0x28 => "↓", 0x2E => "⌦",
        0x30 => "0", 0x31 => "1", 0x32 => "2", 0x33 => "3", 0x34 => "4", 0x35 => "5", 0x36 => "6", 0x37 => "7",
        0x38 => "8", 0x39 => "9", 0x41 => "A", 0x42 => "B", 0x43 => "C", 0x44 => "D", 0x45 => "E", 0x46 => "F",
        0x47 => "G", 0x48 => "H", 0x49 => "I", 0x4A => "J", 0x4B => "K", 0x4C => "L", 0x4D => "M", 0x4E => "N",
        0x4F => "O", 0x50 => "P", 0x51 => "Q", 0x52 => "R", 0x53 => "S", 0x54 => "T", 0x55 => "U", 0x56 => "V",
        0x57 => "W", 0x58 => "X", 0x59 => "Y", 0x5A => "Z", 0x70 => "F1", 0x71 => "F2", 0x72 => "F3", 0x73 => "F4",
        0x74 => "F5", 0x75 => "F6", 0x76 => "F7", 0x77 => "F8", 0x78 => "F9", 0x79 => "F10", 0x7A => "F11",
        0x7B => "F12", 0xBA => ";", 0xBB => "=", 0xBC => ",", 0xBD => "-", 0xBE => ".", 0xBF => "/", 0xC0 => "`",
        0xDB => "[", 0xDC => "\\", 0xDD => "]", 0xDE => "'",
        _ => return None,
    };
    Some(name)
}

/// The modifiers held, as caps (⌃ ⌥ ⇧ ⌘ on macOS, Ctrl Win Alt Shift elsewhere).
fn modifier_caps(m: u16) -> Vec<&'static str> {
    let mut out = Vec::new();
    if cfg!(target_os = "macos") {
        for (bit, cap) in [(CTRL, "⌃"), (ALT, "⌥"), (SHIFT, "⇧"), (CMD, "⌘")] {
            if m & bit != 0 {
                out.push(cap);
            }
        }
    } else {
        for (bit, cap) in [(CTRL, "Ctrl"), (CMD, "Win"), (ALT, "Alt"), (SHIFT, "Shift")] {
            if m & bit != 0 {
                out.push(cap);
            }
        }
    }
    out
}

/// A key that's shown on its own: Return, Enter, Esc, Tab, the arrows, function and page keys.
fn is_special(label: &str) -> bool {
    matches!(label, "Return" | "Enter" | "Esc" | "Tab" | "←" | "→" | "↑" | "↓" | "Home" | "End" | "PgUp" | "PgDn")
        || (label.len() >= 2 && label.starts_with('F') && label[1..].chars().all(|c| c.is_ascii_digit()))
}

/// Whether a key pressed is shown at all with `which`: the gate before anything is kept (the
/// live feed keeps no other key, so plain typing is never held in memory unless asked for).
pub fn is_shown(code: u16, modifiers: u16, which: KeyWhich) -> bool {
    let Some(l) = label(code) else { return false };
    let shortcut = modifiers & (CMD | CTRL | ALT) != 0;
    shortcut || is_special(l) || which == KeyWhich::All
}

// ------------------------------------------------------------------ groups

/// Keys shown together: their caps, from when to when (ms).
#[derive(Debug, Clone, PartialEq)]
pub struct Group {
    pub start_ms: u64,
    /// When the last key of it went up (or, held, until it does).
    pub end_ms: u64,
    pub caps: Vec<String>,
    /// A word typed (one cap for all of it).
    pub word: bool,
    code: u16,
    open: bool,
}

/// The groups of key events, in time order. `hidden` are stretches (ms) where no key is shown.
pub fn groups(events: &[KeyEv], keys: &Keycaps, hidden: &[(u64, u64)]) -> Vec<Group> {
    let mut out: Vec<Group> = Vec::new();
    let mut word: Option<usize> = None;
    for e in events {
        if !e.down {
            // the key coming up ends its group (a group's last key decides)
            if let Some(g) = out.iter_mut().rev().find(|g| g.open && g.code == e.code) {
                g.end_ms = g.end_ms.max(e.at_ms);
                g.open = false;
            }
            continue;
        }
        if hidden.iter().any(|&(a, b)| a <= e.at_ms && e.at_ms < b) {
            continue;
        }
        let Some(l) = label(e.code) else { continue };
        let shortcut = e.modifiers & (CMD | CTRL | ALT) != 0;
        let special = is_special(l);
        if shortcut || special {
            word = None;
            let mut caps: Vec<String> = modifier_caps(e.modifiers).into_iter().map(String::from).collect();
            caps.push(l.to_string());
            // the same shortcut again while it's still up: it stays, held from now on
            if let Some(g) = out.last_mut()
                && g.caps == caps
                && !g.word
                && e.at_ms <= g.end_ms + keys.stay_ms as u64
            {
                g.end_ms = e.at_ms + 150;
                g.open = true;
                g.code = e.code;
                continue;
            }
            out.push(Group { start_ms: e.at_ms, end_ms: e.at_ms + 150, caps, word: false, code: e.code, open: true });
            continue;
        }
        if keys.which != KeyWhich::All {
            continue;
        }
        // typing: a word
        let shifted = e.modifiers & SHIFT != 0;
        match l {
            "Space" => word = None,
            "⌫" => {
                if let Some(i) = word {
                    let g: &mut Group = &mut out[i];
                    let mut s = g.caps[0].clone();
                    s.pop();
                    if s.is_empty() {
                        out.remove(i);
                        word = None;
                    } else {
                        g.caps[0] = s;
                        g.end_ms = e.at_ms + 150;
                    }
                }
            }
            "⌦" => {}
            _ => {
                let ch = if shifted { l.to_string() } else { l.to_lowercase() };
                let joined = word.filter(|&i| e.at_ms <= out[i].end_ms + WORD_GAP_MS);
                match joined {
                    Some(i) => {
                        let g = &mut out[i];
                        g.caps[0].push_str(&ch);
                        // the last letters only, when it grows long
                        let n = g.caps[0].chars().count();
                        if n > WORD_MAX {
                            g.caps[0] = g.caps[0].chars().skip(n - WORD_MAX).collect();
                        }
                        g.end_ms = e.at_ms + 150;
                        g.open = true;
                        g.code = e.code;
                    }
                    None => {
                        out.push(Group {
                            start_ms: e.at_ms,
                            end_ms: e.at_ms + 150,
                            caps: vec![ch],
                            word: true,
                            code: e.code,
                            open: true,
                        });
                        word = Some(out.len() - 1);
                    }
                }
            }
        }
    }
    out
}

// ------------------------------------------------------------------ the track

/// A take's (or the live screen's) keys over time.
pub struct Track {
    groups: Vec<Group>,
    keys: Keycaps,
}

/// A group to draw now: its picture, where its top left goes (frame pixels) and how opaque.
#[derive(Clone)]
pub struct Shown {
    pub raster: Arc<Raster>,
    /// What the picture is (for caching it as a texture).
    pub id: u64,
    pub x: f32,
    pub y: f32,
    pub opacity: f32,
}

impl std::fmt::Debug for Shown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Shown({:#x} at {},{} · {})", self.id, self.x, self.y, self.opacity)
    }
}

impl PartialEq for Shown {
    fn eq(&self, o: &Shown) -> bool {
        self.id == o.id && self.x == o.x && self.y == o.y && self.opacity == o.opacity
    }
}

impl Track {
    pub fn build(events: &[KeyEv], keys: &Keycaps, hidden: &[(u64, u64)]) -> Track {
        Track { groups: groups(events, keys, hidden), keys: *keys }
    }

    /// Whether anything shows or fades at `t_ms` (the caller asks for frames only then).
    pub fn active_at(&self, t_ms: u64) -> bool {
        self.keys.on && self.groups.iter().any(|g| self.opacity(g, t_ms) > 0.0)
    }

    /// The group's opacity: 1 from its key going down until `stay_ms` after it's up, then out.
    fn opacity(&self, g: &Group, t_ms: u64) -> f32 {
        if t_ms < g.start_ms {
            return 0.0;
        }
        // held: shown while the key is down (a lost key-up ends after a few seconds)
        let end = if g.open { g.end_ms.max(t_ms.min(g.start_ms + 5_000)) } else { g.end_ms };
        let gone = end + self.keys.stay_ms as u64;
        if t_ms <= gone {
            1.0
        } else {
            (1.0 - (t_ms - gone) as f32 / FADE_MS as f32).clamp(0.0, 1.0)
        }
    }

    /// What to draw over a frame `frame` pixels big at `t_ms`: the newest groups, side by side.
    pub fn shown(&self, t_ms: u64, frame: (u32, u32)) -> Vec<Shown> {
        if !self.keys.on || frame.0 == 0 || frame.1 == 0 {
            return Vec::new();
        }
        // the newest groups that show now, oldest first
        let mut visible: Vec<(&Group, f32)> = self
            .groups
            .iter()
            .filter(|g| g.start_ms <= t_ms)
            .map(|g| (g, self.opacity(g, t_ms)))
            .filter(|(_, o)| *o > 0.0)
            .collect();
        let skip = visible.len().saturating_sub(MOST);
        visible.drain(..skip);
        if visible.is_empty() {
            return Vec::new();
        }
        let cap_h = (frame.1 as f32 * CAP_H * self.keys.size.clamp(0.5, 2.0)).round().max(12.0);
        let pics: Vec<(Arc<Raster>, u64, f32)> = visible
            .iter()
            .map(|(g, o)| {
                let (r, id) = picture(&g.caps, g.word, self.keys.style, cap_h as u32);
                (r, id, *o)
            })
            .collect();
        let gap = cap_h * 0.6;
        let total: f32 = pics.iter().map(|p| p.0.size.0 as f32).sum::<f32>() + gap * (pics.len() as f32 - 1.0);
        let (fw, fh) = (frame.0 as f32, frame.1 as f32);
        let margin_x = fw * 0.04;
        let margin_y = fh * 0.06;
        let height = pics.iter().map(|p| p.0.size.1 as f32).fold(0.0, f32::max);
        let top = matches!(self.keys.position, KeyPosition::TopLeft | KeyPosition::TopCentre | KeyPosition::TopRight);
        let y = if top { margin_y } else { fh - margin_y - height };
        let mut x = match self.keys.position {
            KeyPosition::TopLeft | KeyPosition::BottomLeft => margin_x,
            KeyPosition::TopCentre | KeyPosition::BottomCentre => (fw - total) / 2.0,
            KeyPosition::TopRight | KeyPosition::BottomRight => fw - margin_x - total,
        };
        x = x.max(0.0);
        let mut out = Vec::new();
        for (raster, id, opacity) in pics {
            let w = raster.size.0 as f32;
            out.push(Shown { raster, id, x: x.round(), y: y.round(), opacity });
            x += w + gap;
        }
        out
    }
}

// ------------------------------------------------------------------ pictures

type Key = (String, bool, KeyStyle, u32);
type Pictures = HashMap<Key, (Arc<Raster>, u64)>;
static CACHE: Mutex<Option<Pictures>> = Mutex::new(None);

/// A group's picture at a cap height, drawn once and kept.
fn picture(caps: &[String], word: bool, style: KeyStyle, cap_h: u32) -> (Arc<Raster>, u64) {
    let key: Key = (caps.join("\u{1}"), word, style, cap_h);
    let mut guard = CACHE.lock().unwrap();
    let map = guard.get_or_insert_with(HashMap::new);
    if let Some(hit) = map.get(&key) {
        return hit.clone();
    }
    if map.len() > 128 {
        map.clear();
    }
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut h);
    let id = h.finish();
    let r = Arc::new(draw(caps, style, cap_h as f32));
    map.insert(key, (r.clone(), id));
    (r, id)
}

fn rounded(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    let r = r.min(w / 2.0).min(h / 2.0);
    let k = r * 0.5523;
    let mut p = PathBuilder::new();
    p.move_to(x + r, y);
    p.line_to(x + w - r, y);
    p.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    p.line_to(x + w, y + h - r);
    p.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    p.line_to(x + r, y + h);
    p.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    p.line_to(x, y + r);
    p.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    p.close();
    p.finish()
}

fn paint(rgb: u32, alpha: f32) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color_rgba8((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8, (alpha.clamp(0.0, 1.0) * 255.0) as u8);
    p.anti_alias = true;
    p
}

/// Draws one group: a cap for each of its keys (a word is one wide cap), side by side.
fn draw(caps: &[String], style: KeyStyle, h: f32) -> Raster {
    let font = h * 0.46;
    let lip = (h * 0.07).round().max(1.0);
    let (text_rgb, face, face_alpha, lip_rgb, border) = match style {
        KeyStyle::Dark => (0xFFFFFF, 0x1D1D20, 0.90, 0x000000, Some((0xFFFFFF, 0.20))),
        KeyStyle::Light => (0x1D1D20, 0xF6F6F7, 0.96, 0x9A9AA0, None),
        KeyStyle::Outline => (0xFFFFFF, 0x000000, 0.30, 0x000000, Some((0xFFFFFF, 0.90))),
        KeyStyle::Plain => (0xFFFFFF, 0x000000, 0.0, 0x000000, None),
    };
    let texts: Vec<Raster> = caps
        .iter()
        .map(|c| {
            let mut t = TextStyle::title(c);
            t.size = font;
            t.color = text_rgb;
            t.width = 4_000.0;
            t.align = 1;
            if style == KeyStyle::Plain {
                t.outline = Some(0x000000);
            }
            crate::generate::text(&t)
        })
        .collect();
    let pad = h * 0.30;
    let gap = h * 0.14;
    let widths: Vec<f32> = texts
        .iter()
        .map(|t| {
            let w = t.size.0 as f32 + 2.0 * pad * 0.6;
            if style == KeyStyle::Plain { t.size.0 as f32 } else { w.max(h) }
        })
        .collect();
    let width = widths.iter().sum::<f32>() + gap * (caps.len() as f32 - 1.0);
    let (pw, ph) = (width.ceil().max(2.0) as u32, (h + lip).ceil() as u32);
    let Some(mut pm) = Pixmap::new(pw, ph) else { return Raster { rgba: vec![0; 16], size: (2, 2) } };
    let mut x = 0.0;
    for (t, w) in texts.iter().zip(&widths) {
        if style != KeyStyle::Plain {
            // the cap's lip under its face, the face, then its border
            // (an outlined cap is flat: no lip)
            if style != KeyStyle::Outline
                && let Some(p) = rounded(x, lip, *w, h, h * 0.2)
            {
                pm.fill_path(&p, &paint(lip_rgb, if style == KeyStyle::Light { 1.0 } else { 0.55 }), FillRule::Winding, Transform::identity(), None);
            }
            if let Some(p) = rounded(x, 0.0, *w, h, h * 0.2) {
                pm.fill_path(&p, &paint(face, face_alpha), FillRule::Winding, Transform::identity(), None);
                if let Some((rgb, a)) = border {
                    let stroke = Stroke { width: (h * 0.035).max(1.0), ..Default::default() };
                    if let Some(inner) = rounded(x + 0.5, 0.5, *w - 1.0, h - 1.0, h * 0.2) {
                        pm.stroke_path(&inner, &paint(rgb, a), &stroke, Transform::identity(), None);
                    }
                }
            }
        }
        // the text, centred on the face
        let (tw, th) = (t.size.0 as i32, t.size.1 as i32);
        let ox = (x + (*w - tw as f32) / 2.0).round() as i32;
        let oy = ((h - th as f32) / 2.0).round() as i32;
        over(pm.data_mut(), (pw, ph), &t.rgba, (tw as u32, th as u32), ox, oy);
        x += w + gap;
    }
    Raster { rgba: pm.take(), size: (pw, ph) }
}

/// `src` (premultiplied) over `dst` (premultiplied) at (`x`, `y`).
fn over(dst: &mut [u8], dsize: (u32, u32), src: &[u8], ssize: (u32, u32), x: i32, y: i32) {
    for sy in 0..ssize.1 as i32 {
        let dy = y + sy;
        if dy < 0 || dy >= dsize.1 as i32 {
            continue;
        }
        for sx in 0..ssize.0 as i32 {
            let dx = x + sx;
            if dx < 0 || dx >= dsize.0 as i32 {
                continue;
            }
            let s = ((sy as u32 * ssize.0 + sx as u32) * 4) as usize;
            let d = ((dy as u32 * dsize.0 + dx as u32) * 4) as usize;
            let a = src[s + 3] as u32;
            if a == 0 {
                continue;
            }
            for k in 0..4 {
                dst[d + k] = (src[s + k] as u32 + dst[d + k] as u32 * (255 - a) / 255).min(255) as u8;
            }
        }
    }
}

/// Draws `shown` over a frame (RGBA, opaque, `size`) in memory.
pub fn blend_over(frame: &mut [u8], size: (u32, u32), shown: &[Shown]) {
    for s in shown {
        let (w, h) = s.raster.size;
        let k = (s.opacity.clamp(0.0, 1.0) * 256.0) as u32;
        for sy in 0..h as i32 {
            let dy = s.y as i32 + sy;
            if dy < 0 || dy >= size.1 as i32 {
                continue;
            }
            for sx in 0..w as i32 {
                let dx = s.x as i32 + sx;
                if dx < 0 || dx >= size.0 as i32 {
                    continue;
                }
                let si = ((sy as u32 * w + sx as u32) * 4) as usize;
                let a = s.raster.rgba[si + 3] as u32 * k / 256;
                if a == 0 {
                    continue;
                }
                let di = ((dy as u32 * size.0 + dx as u32) * 4) as usize;
                for c in 0..3 {
                    let v = s.raster.rgba[si + c] as u32 * k / 256 + frame[di + c] as u32 * (255 - a) / 255;
                    frame[di + c] = v.min(255) as u8;
                }
            }
        }
    }
}

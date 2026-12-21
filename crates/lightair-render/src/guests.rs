//! A raw recording's remote guests in the Editor: each guest's camera (or screen) and voice, as
//! recorded in their browser, lined up by time with the host's own files.
//!
//! - Each guest's picture is a camera of the take ([`TakeRole::Camera`]): multi-camera layouts
//!   count it among A, B, C… after the host's own. It goes on a picture track of its own, under
//!   the host's, named for them and in their colour.
//! - Their voice goes on a sound track of its own, named for them, in their colour: a file of its
//!   own (lossless sound), or the picture's own sound taken apart.
//! - A file still coming is a stand-in where it will be (its medium points at the file it will
//!   be, [`GuestOf::arriving`]), as long as it's expected to last: the Editor draws it striped
//!   with how far it's come and, when it arrives, takes in its facts in place. Nothing moves.
//! - The guest's sound as heard on the call (their strip's file in the take, marked with their
//!   key) is kept in the project but not placed once their own voice is part of the take.
//! - A file added by hand (Add a guest's file…) is lined up by [`place_added`]: a guest's own
//!   file by where their page said their track started, else by the time the file says it was
//!   made, else at the start, to be slid into place.

use std::path::{Path, PathBuf};

use lightair_model::Id;
use lightair_store::raw_guests::{self, Added, GuestFile, GuestKind, Placed, RawGuest};
use serde::{Deserialize, Serialize};

use crate::sequence::{Media, MediaKind, Part, SeqMut, TakeRole, Track, TrackKind};

/// Whose a medium is, when it's a guest's own file (kept in the medium's extra fields as
/// `"guest"`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GuestOf {
    /// Their key (their Guest source's id).
    pub key: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub colour: Option<u32>,
    pub kind: GuestKind,
    /// Where it starts on the recording's clock (ms), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_ms: Option<i64>,
    /// Still coming: its file isn't here yet.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub arriving: bool,
    /// The guests' recording it's from (`raw-<started_ms>`), for how far it's come.
    #[serde(default)]
    pub rec: String,
    /// Added by hand, and how it was lined up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placed: Option<Placed>,
    /// A picture whose own sound is their voice (else its sound is a copy of a voice file of
    /// its own, and isn't used).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub voice: bool,
    /// The file it will be. While it's coming the medium plays what's here so far (a file
    /// joined from its pieces beside it, `lightair_store::raw_guests::so_far`), when anything is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<PathBuf>,
    /// How much of it can be played so far (ms from its start), while it's coming.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub here_ms: Option<u64>,
}

impl Media {
    /// Whose it is, when it's a guest's own file.
    pub fn guest(&self) -> Option<GuestOf> {
        self.extra.get("guest").and_then(|v| serde_json::from_value(v.clone()).ok())
    }

    pub fn set_guest(&mut self, guest: Option<&GuestOf>) {
        match guest.and_then(|g| serde_json::to_value(g).ok()) {
            Some(v) => {
                self.extra.insert("guest".into(), v);
            }
            None => {
                self.extra.remove("guest");
            }
        }
    }

    /// A guest's file still coming.
    pub fn arriving(&self) -> bool {
        self.extra.get("guest").is_some_and(|g| g["arriving"] == true)
    }

    /// A normal recording's track file that is a guest's sound as heard on the call: their key.
    pub fn call_of(&self) -> Option<&str> {
        self.extra.get("call_of").and_then(|v| v.as_str())
    }

    pub fn set_call_of(&mut self, key: &str) {
        self.extra.insert("call_of".into(), serde_json::Value::String(key.to_string()));
    }

    /// A guest's file still coming: more of it is here, now at `path` (`here_ms` of it can be
    /// played). Its length as expected stays (its clips don't move).
    pub fn grew(&mut self, path: PathBuf, here_ms: u64) {
        if !self.audio.is_empty() {
            self.audio = vec![path.clone()];
        }
        self.path = path;
        if let Some(mut g) = self.guest() {
            g.here_ms = Some(here_ms);
            self.set_guest(Some(&g));
        }
    }

    /// A guest's file that has come: its facts read from the file, in place (its id, name and
    /// whose it is stay; it's no longer coming).
    pub fn arrived(&mut self, read: Media) {
        self.kind = read.kind;
        self.duration_ms = read.duration_ms;
        self.width = read.width;
        self.height = read.height;
        self.audio = read.audio;
        self.tracks = read.tracks;
        if let Some(mut g) = self.guest() {
            if g.kind.picture() && !g.voice {
                self.audio.clear();
            }
            if g.kind == GuestKind::Voice && read.kind == MediaKind::Video {
                // (a voice recorded with a picture, used as sound alone)
                self.kind = MediaKind::Audio;
                self.width = 0;
                self.height = 0;
                self.audio.clear();
            }
            g.arriving = false;
            g.here_ms = None;
            self.set_guest(Some(&g));
        }
    }
}

/// The colour of someone without one of their own: from their name, as the Studio's badges
/// pick it.
pub fn colour_for(name: &str) -> u32 {
    const COLOURS: [u32; 6] = [0x7C4DBA, 0x2F8A63, 0xC0622F, 0x3A6FB0, 0xB04A6F, 0x7A7A2E];
    let n = name.bytes().fold(0u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32)) as usize;
    COLOURS[n % COLOURS.len()]
}

/// A guest's file as a medium: read from the file when it's here, else a stand-in as long as
/// it's expected to last.
fn medium(guest: &RawGuest, f: &GuestFile, rec: &str, wall_ms: u64) -> Option<Media> {
    let mut of = GuestOf {
        key: guest.key.clone(),
        name: guest.name.clone(),
        colour: Some(guest.colour.unwrap_or_else(|| colour_for(&guest.name))),
        kind: f.kind,
        at_ms: f.at_ms,
        arriving: !f.here,
        rec: rec.to_string(),
        placed: f.added,
        voice: f.has_voice,
        file: Some(f.path.clone()),
        here_ms: None,
    };
    let mut m = if f.here {
        let mut m = Media::from_file(&f.path).ok()?;
        if f.kind.picture() && !f.has_voice {
            m.audio.clear();
        }
        m
    } else {
        // what's here so far plays; the rest is a stand-in
        let so_far = raw_guests::so_far(f).and_then(|(p, _)| Some((Media::from_file(&p).ok()?, p)));
        let mut m = Media::sized(if f.kind.picture() { (1920, 1080) } else { (0, 0) });
        m.id = Id::new();
        m.path = f.path.clone();
        m.kind = if f.kind.picture() { MediaKind::Video } else { MediaKind::Audio };
        if let Some((read, path)) = &so_far {
            (m.width, m.height) = if f.kind.picture() { (read.width.max(2), read.height.max(2)) } else { (0, 0) };
            m.path = path.clone();
            of.here_ms = Some(read.duration_ms);
        }
        // they record until the recording stops (through its pauses)
        m.duration_ms = wall_ms.saturating_sub(f.at_ms.unwrap_or(0).max(0) as u64).max(1_000);
        if f.has_voice {
            m.audio = vec![m.path.clone()];
        }
        m
    };
    m.name = guest.name.clone();
    m.set_guest(Some(&of));
    Some(m)
}

/// A raw recording's guests as parts: each one's pictures, then their voice when it's a file of
/// its own (a picture's own sound is taken apart when it's placed).
pub fn guest_parts(folder: &Path) -> Vec<Part> {
    let wall = wall_ms(folder);
    let rec = raw_guests::clock(folder).map(|c| c.2).unwrap_or_default();
    let mut out = Vec::new();
    for g in raw_guests::read(folder) {
        for f in g.pictures() {
            out.extend(medium(&g, f, &rec, wall).map(Part::of));
        }
        if let Some(v) = g.files.iter().find(|f| f.kind == GuestKind::Voice) {
            out.extend(medium(&g, v, &rec, wall).map(Part::of));
        }
    }
    out
}

/// A normal recording's guests' own voices (in `folder`, beside the recording's file), as parts:
/// its picture keeps the guests as they were on the call; their voices come from their own
/// recordings (each a file of its own, or their picture's sound used alone), in place of their
/// sound as heard on the call once here.
pub fn guest_voice_parts(folder: &Path) -> Vec<Part> {
    let wall = wall_ms(folder);
    let rec = raw_guests::clock(folder).map(|c| c.2).unwrap_or_default();
    let mut out = Vec::new();
    for g in raw_guests::read(folder) {
        let Some(v) = g.voice() else { continue };
        let Some(mut m) = medium(&g, v, &rec, wall) else { continue };
        if let Some(mut of) = m.guest().filter(|o| o.kind.picture()) {
            of.kind = GuestKind::Voice;
            m.set_guest(Some(&of));
            m.kind = MediaKind::Audio;
            m.width = 0;
            m.height = 0;
            m.audio.clear();
        }
        out.push(Part::of(m));
    }
    out
}

/// How long the recording ran on the clock (its files' length and its pauses).
fn wall_ms(folder: &Path) -> u64 {
    let take_ms = raw_guests::clock(folder).map_or(0, |c| c.1);
    take_ms + raw_guests::pauses(folder).iter().map(|p| p.1).sum::<u64>()
}

/// Where a guest's file plays against the host's files, which leave out the recording's pauses
/// (`pauses`: where on their clock, and how long) while the guest's runs through them: for each
/// stretch between pauses, (where on the host's clock, from where in the guest's file, how much).
/// `at_ms`: when the guest's file starts after the recording did; `len`: its length.
pub fn stretches(at_ms: i64, len: u64, pauses: &[(u64, u64)]) -> Vec<(u64, u64, u64)> {
    let mut out = Vec::new();
    let mut paused: i64 = 0;
    let mut bounds: Vec<(u64, u64)> = pauses.to_vec();
    bounds.sort_unstable();
    for k in 0..=bounds.len() {
        let h_lo = if k == 0 { 0 } else { bounds[k - 1].0 as i64 };
        if k > 0 {
            paused += bounds[k - 1].1 as i64;
        }
        let h_hi = bounds.get(k).map_or(i64::MAX / 4, |b| b.0 as i64);
        // the guest's file time at host time h: h + paused − at
        let (mut h, mut g) = (h_lo, h_lo + paused - at_ms);
        if g < 0 {
            h -= g;
            g = 0;
        }
        let g_hi = (h_hi + paused - at_ms).min(len as i64);
        if h < h_hi && g_hi > g {
            out.push((h as u64, g as u64, (g_hi - g) as u64));
        }
    }
    out
}

/// The take's sound files that are a guest's as heard on the call (their strip's), when that
/// guest's own voice is part of the take: kept aside, not placed.
pub fn call_sounds_aside(folder: &Path, take: &serde_json::Value) -> Vec<PathBuf> {
    let guests = raw_guests::read(folder);
    take["audio_tracks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| t["guest"].as_str().is_some_and(|k| guests.iter().any(|g| g.key == k && g.voice().is_some())))
        .filter_map(|t| Some(folder.join(t["file"].as_str()?)))
        .collect()
}

impl SeqMut<'_> {
    /// Places guests' parts from `start` (the recording's start on the timeline), each at its
    /// own time and in stretches around the recording's `pauses`: their pictures on picture
    /// tracks of their own under the host's (the lowest track of `host` clips), their voices on
    /// sound tracks of their own at the end, all named for them in their colour. A guest's sound
    /// as heard on the call among `host` is muted once their own voice is here. The clips placed.
    pub(crate) fn place_guests(&mut self, parts: Vec<Part>, start: u64, host: &[Id], pauses: &[(u64, u64)]) -> Vec<Id> {
        let mut placed = Vec::new();
        // under the host's lowest picture track (its pictures are the first cameras)
        let lowest = self
            .tracks
            .iter()
            .enumerate()
            .filter(|(_, t)| t.kind == TrackKind::Video && t.clips.iter().any(|c| host.contains(&c.id)))
            .map(|(i, _)| i)
            .max();
        let mut next_picture =
            lowest.map_or_else(|| self.tracks.iter().filter(|t| t.kind == TrackKind::Video).count(), |i| i + 1);
        let mut voiced: Vec<String> = Vec::new();
        for part in parts {
            let Some(m) = part.media else { continue };
            let Some(g) = m.guest() else { continue };
            let picture = m.kind == MediaKind::Video;
            let length = m.duration_ms;
            let id = self.add_media(m);
            let colour = g.colour.unwrap_or_else(|| colour_for(&g.name));
            let own_track = |kind: TrackKind| {
                let mut t = Track::empty(kind);
                t.name = Some(g.name.clone());
                t.colour = Some(colour);
                t.extra.insert("guest".into(), serde_json::Value::String(g.key.clone()));
                t
            };
            let mut track = own_track(if picture { TrackKind::Video } else { TrackKind::Audio });
            let mut clips = Vec::new();
            for (h, from, len) in stretches(g.at_ms.unwrap_or(0), length, pauses) {
                let mut clip = crate::sequence::Clip::new(id, start + h, len.max(1));
                clip.in_ms = from;
                clip.out_ms = from + len.max(1);
                if picture {
                    clip.role = Some(if g.kind == GuestKind::Screen { TakeRole::Screen } else { TakeRole::Camera });
                }
                clips.push(clip.id);
                track.clips.push(clip);
            }
            if clips.is_empty() {
                continue;
            }
            if picture {
                let i = next_picture.min(self.tracks.iter().take_while(|t| t.kind == TrackKind::Video).count());
                self.tracks.insert(i, track);
                next_picture = i + 1;
            } else {
                self.tracks.push(track);
                if !g.arriving {
                    voiced.push(g.key.clone());
                }
            }
            placed.extend(clips.iter().copied());
            if !picture {
                continue;
            }
            // its own sound: their voice, on a track of their own (else it's a copy: muted)
            let has_voice = self.media(id).is_some_and(|m| !m.audio.is_empty());
            let mut voice = own_track(TrackKind::Audio);
            for cid in clips {
                let sound = (has_voice && self.detach_sound(cid).is_some())
                    .then(|| {
                        self.tracks
                            .iter()
                            .flat_map(|t| t.clips.iter())
                            .find(|c| c.link == Some(cid) && c.id != cid)
                            .map(|c| c.id)
                    })
                    .flatten();
                match sound.and_then(|s| self.find(s).map(|f| (s, f))) {
                    Some((s, (t, i))) => {
                        // moved onto their own track (an emptied track it landed on goes again)
                        let c = self.tracks[t].clips.remove(i);
                        voice.clips.push(c);
                        if self.tracks[t].clips.is_empty()
                            && self.tracks[t].kind == TrackKind::Audio
                            && !self.tracks[t].is_guests()
                        {
                            self.tracks.remove(t);
                        }
                        placed.push(s);
                    }
                    None => {
                        if let Some(c) = self.clip_mut(cid) {
                            c.muted = true;
                        }
                    }
                }
            }
            if !voice.clips.is_empty() {
                voice.sort();
                self.tracks.push(voice);
                if !g.arriving {
                    voiced.push(g.key.clone());
                }
            }
        }
        self.mute_calls(host, &voiced);
        placed
    }

    /// Of `clips`, those playing a guest's sound as heard on the call (a normal recording's
    /// track file) whose own voice is here (`keys`): muted, kept.
    pub fn mute_calls(&mut self, clips: &[Id], keys: &[String]) {
        let calls: Vec<Id> = clips
            .iter()
            .filter(|c| {
                self.clip(**c)
                    .and_then(|c| self.media(c.media))
                    .and_then(|m| m.call_of())
                    .is_some_and(|k| keys.iter().any(|x| x == k))
            })
            .copied()
            .collect();
        for c in calls {
            if let Some(c) = self.clip_mut(c) {
                c.muted = true;
            }
        }
    }
}

/// Lines up a file added by hand to the raw recording at `folder` (copied into its
/// `guests/added/`) and keeps where it goes beside it: a guest's own file (named as their page
/// names it: "<show> - <their name> - camera.webm") where their page said that track started;
/// else by the time the file itself says it was made (an MP4's or a Matroska file's creation
/// time); else at the start. How it was placed.
pub fn place_added(folder: &Path, file: &Path) -> Placed {
    let kind = raw_guests::kind_by_name(file).unwrap_or(GuestKind::Camera);
    let (started, duration, _) = raw_guests::clock(folder).unwrap_or((0, 0, String::new()));
    let stem = file.file_stem().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default();
    // whose: a guest named in it (their whole name, the longest that fits)
    let guests = raw_guests::read(folder);
    let guest = guests
        .iter()
        .filter(|g| g.key != "added" && !g.name.is_empty() && stem.contains(&g.name.to_lowercase()))
        .max_by_key(|g| g.name.len());
    // their track of this kind's start, as their page said during the show
    let theirs = guest.and_then(|g| {
        let same = |f: &&GuestFile| f.added.is_none() && (f.kind == kind || (kind == GuestKind::Voice && f.has_voice));
        g.files.iter().filter(same).find_map(|f| f.at_ms)
    });
    // the time the file says it was made
    let made = || {
        let created = lightair_media::demux::open(file).ok()?.metadata().created?;
        let at = iso_ms(&created)? - started;
        // (only when it's within the recording, give or take a minute)
        (started > 0 && at > -60_000 && at < duration as i64 + 60_000).then_some(at)
    };
    let (at_ms, placed) = match theirs {
        Some(at) => (at, Placed::ByGuest),
        None => match made() {
            Some(at) => (at, Placed::ByFile),
            None => (0, Placed::AtStart),
        },
    };
    let added = Added { guest: guest.map(|g| g.key.clone()), kind, at_ms, placed };
    if let Err(e) = raw_guests::write_added(file, &added) {
        tracing::warn!(%e, "where an added guest's file goes couldn't be kept");
    }
    placed
}

/// "2026-12-21T20:00:05Z" (or with a fraction, or an offset) as ms since the epoch.
fn iso_ms(s: &str) -> Option<i64> {
    let s = s.trim();
    let (date, time) = s.split_once(['T', ' '])?;
    let mut d = date.split('-').map(|x| x.parse::<i64>().ok());
    let (y, mo, da) = (d.next()??, d.next()??, d.next()??);
    // the offset from UTC at the end
    let (clock, offset_s) = if let Some(c) = time.strip_suffix('Z') {
        (c, 0)
    } else if let Some(i) = time.rfind(['+', '-']).filter(|i| *i > 0) {
        let (c, o) = time.split_at(i);
        let sign = if o.starts_with('-') { -1 } else { 1 };
        let mut hm = o[1..].split(':').map(|x| x.parse::<i64>().ok());
        let (h, m) = (hm.next().flatten().unwrap_or(0), hm.next().flatten().unwrap_or(0));
        (c, sign * (h * 3600 + m * 60))
    } else {
        (time, 0)
    };
    let mut t = clock.split(':');
    let (h, mi) = (t.next()?.parse::<i64>().ok()?, t.next()?.parse::<i64>().ok()?);
    let sec = t.next().and_then(|x| x.parse::<f64>().ok()).unwrap_or(0.0);
    // days since 1970-01-01 (proleptic Gregorian)
    let (y2, m2) = if mo <= 2 { (y - 1, mo + 9) } else { (y, mo - 3) };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * m2 + 2) / 5 + da - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some((days * 86_400 + h * 3600 + mi * 60 - offset_s) * 1000 + (sec * 1000.0).round() as i64)
}

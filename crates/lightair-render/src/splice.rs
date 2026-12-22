//! The edit model's edits (docs/plans/editor-edit-model.md, E1-01): a stretch of a source put on
//! the timeline by **insert** (what's after moves on) or **overwrite** (it replaces what was
//! there), and a stretch of the timeline taken away by **lift** (leaving a gap) or **extract**
//! (closing it), or picked clips by **ripple delete**; and the three-point rule that finds the
//! fourth mark from three ([`three_point`]).
//!
//! Which tracks take part is the caller's: the source's picture goes on the patched video track
//! and its sound on the patched audio track ([`Patch`]); lift and extract act on the targeted
//! tracks. Locked tracks never change. Every track that isn't locked moves along with an insert
//! or an extract where it can (it has nothing in the way), so picture and sound stay in sync.

use lightair_model::Id;

use crate::sequence::{Clip, MediaKind, SeqMut, Sequence, TrackKind};

/// A stretch of a medium: its own time, `in_ms..out_ms`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceRange {
    pub media: Id,
    pub in_ms: u64,
    pub out_ms: u64,
}

impl SourceRange {
    pub fn len_ms(&self) -> u64 {
        self.out_ms.saturating_sub(self.in_ms)
    }
}

/// Where a source goes: its picture on a video track, its sound on an audio track (track
/// indices; `None`: that part isn't used).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Patch {
    pub video: Option<usize>,
    pub audio: Option<usize>,
}

/// Which of the four marks an edit was worked out from (for the edit strip's pill).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreePoint {
    /// Source in and out, timeline in (or the playhead).
    SourceBothTimelineIn,
    /// Source in and out, timeline out: backed up from it.
    SourceBothTimelineOut,
    /// Source in, timeline in and out.
    SourceInTimelineBoth,
    /// Source out, timeline in and out: backed up from the source out.
    SourceOutTimelineBoth,
    /// Fewer than three: the source from its in (or start) to its end, at the playhead.
    Two,
}

impl ThreePoint {
    pub fn label(self) -> &'static str {
        match self {
            ThreePoint::SourceBothTimelineIn => "Source in/out + timeline in",
            ThreePoint::SourceBothTimelineOut => "Source in/out + timeline out",
            ThreePoint::SourceInTimelineBoth => "Source in + timeline in/out",
            ThreePoint::SourceOutTimelineBoth => "Source out + timeline in/out",
            ThreePoint::Two => "Source + playhead",
        }
    }
}

/// The three-point rule: from the source's marks (`source_in`, `source_out`, within its
/// `source_len`), the timeline's (`timeline_in`, `timeline_out`) and the playhead, the stretch of
/// the source to use and where it goes on the timeline. Any three marks fix the fourth; with
/// two or fewer the playhead is the timeline in. `None` when nothing would be used.
pub fn three_point(
    source_in: Option<u64>,
    source_out: Option<u64>,
    source_len: u64,
    timeline_in: Option<u64>,
    timeline_out: Option<u64>,
    playhead: u64,
) -> Option<(u64, u64, u64, ThreePoint)> {
    let timeline = match (timeline_in, timeline_out) {
        (Some(a), Some(b)) if b > a => Some((a, b)),
        _ => None,
    };
    let (sin, sout, at, case) = match (source_in, source_out, timeline) {
        // the timeline's length decides how much of the source
        (Some(si), _, Some((a, b))) => (si, si + (b - a), a, ThreePoint::SourceInTimelineBoth),
        (None, Some(so), Some((a, b))) => (so.saturating_sub(b - a), so, a, ThreePoint::SourceOutTimelineBoth),
        (Some(si), Some(so), None) => match (timeline_in, timeline_out) {
            (None, Some(b)) => (si, so, b.saturating_sub(so.saturating_sub(si)), ThreePoint::SourceBothTimelineOut),
            (a, _) => (si, so, a.unwrap_or(playhead), ThreePoint::SourceBothTimelineIn),
        },
        (None, None, Some((a, b))) => (0, b - a, a, ThreePoint::SourceInTimelineBoth),
        (si, so, None) => (si.unwrap_or(0), so.unwrap_or(source_len), timeline_in.unwrap_or(playhead), ThreePoint::Two),
    };
    let sout = sout.min(source_len.max(sin + 1));
    (sout > sin).then_some((sin, sout, at, case))
}

impl Sequence {
    /// Takes away what track `t` has between `a` and `b` (clips across an edge cut there; the
    /// gap stays). Whether anything went. A locked track is left as it is.
    pub fn clear_range(&mut self, t: usize, a: u64, b: u64) -> bool {
        let mut rights = Vec::new();
        let any = self.clear_into(t, a, b, &mut rights);
        self.link_anew(&rights);
        any
    }

    /// The clips cut off on the right of a cut, linked anew: those that were linked together
    /// (a picture and its sound) stay linked with each other, apart from their left halves.
    fn link_anew(&mut self, rights: &[Id]) {
        // (a new id for each old link: `Id::default()` is a new one)
        let mut fresh: std::collections::HashMap<Id, Id> = std::collections::HashMap::new();
        for id in rights {
            if let Some(c) = self.clip_mut(*id)
                && let Some(old) = c.link
            {
                c.link = Some(*fresh.entry(old).or_default());
            }
        }
    }

    /// As [`Sequence::clear_range`], the right halves of the cuts added to `rights` (to be
    /// linked anew together).
    fn clear_into(&mut self, t: usize, a: u64, b: u64, rights: &mut Vec<Id>) -> bool {
        if b <= a || self.tracks.get(t).is_none_or(|tr| tr.locked) {
            return false;
        }
        let under: Vec<Id> =
            self.tracks[t].clips.iter().filter(|c| c.start_ms < b && c.end_ms() > a).map(|c| c.id).collect();
        for id in &under {
            let Some(c) = self.clip(*id) else { continue };
            let (start, end) = (c.start_ms, c.end_ms());
            // the part from `a` on, then the part up to `b`: that's what goes
            let inner = if a > start { self.split(*id, a) } else { Some(*id) };
            let Some(inner) = inner else { continue };
            if b < end
                && let Some(right) = self.split(inner, b)
            {
                rights.push(right);
            }
            self.take_out(inner);
        }
        !under.is_empty()
    }

    /// Moves track `t`'s clips that start at or after `from` by `by` ms.
    fn shift_track(&mut self, t: usize, from: u64, by: i64) {
        for c in self.tracks[t].clips.iter_mut().filter(|c| c.start_ms >= from) {
            c.start_ms = (c.start_ms as i64 + by).max(0) as u64;
        }
    }

    /// Opens `len` ms of room at `at` on every unlocked track: a clip across `at` is cut there,
    /// and everything from `at` on (markers too) moves on by `len`.
    pub fn open_gap(&mut self, at: u64, len: u64) {
        if len == 0 {
            return;
        }
        let mut rights = Vec::new();
        for t in 0..self.tracks.len() {
            if self.tracks[t].locked {
                continue;
            }
            let across: Vec<Id> =
                self.tracks[t].clips.iter().filter(|c| c.start_ms < at && c.end_ms() > at).map(|c| c.id).collect();
            for id in across {
                rights.extend(self.split(id, at));
            }
            self.shift_track(t, at, len as i64);
            self.tracks[t].sort();
        }
        self.shift_markers(at, len as i64);
        self.link_anew(&rights);
    }

    /// Closes `a..b` on every unlocked track that has nothing there (what's after it moves up),
    /// markers too. The tracks that still have something there stay as they are.
    fn close_gap(&mut self, a: u64, b: u64) {
        if b <= a {
            return;
        }
        for t in 0..self.tracks.len() {
            if self.tracks[t].locked || !self.tracks[t].free(a, b, None) {
                continue;
            }
            self.shift_track(t, b, -((b - a) as i64));
            self.tracks[t].sort();
        }
        self.shift_markers(a, -((b - a) as i64));
    }

    /// Lift: takes away `a..b` on the `targets` (track indices), leaving a gap. Whether
    /// anything went.
    pub fn lift(&mut self, a: u64, b: u64, targets: &[usize]) -> bool {
        let (mut any, mut rights) = (false, Vec::new());
        for &t in targets {
            any |= self.clear_into(t, a, b, &mut rights);
        }
        self.link_anew(&rights);
        any
    }

    /// Extract: takes away `a..b` on the `targets` and closes the gap (on every unlocked track
    /// with nothing left there). Whether anything changed.
    pub fn extract(&mut self, a: u64, b: u64, targets: &[usize]) -> bool {
        if b <= a {
            return false;
        }
        let any = self.lift(a, b, targets);
        let before = self.duration_ms();
        self.close_gap(a, b);
        any || self.duration_ms() != before
    }

    /// Ripple delete: takes the `clips` away and closes the gap each leaves (the latest first),
    /// on every unlocked track with nothing else there. Locked clips stay. Whether anything
    /// went. (A privacy cut's cover isn't part of what runs: it goes with no gap to close.)
    pub fn ripple_delete(&mut self, clips: &[Id]) -> bool {
        let (covers, clips): (Vec<Id>, Vec<Id>) =
            clips.iter().partition(|c| self.clip(**c).is_some_and(|c| c.cover.is_some()));
        let unlocked = |s: &Self, c: &Id| s.find(*c).is_some_and(|(t, _)| !s.tracks[t].locked);
        let covers: Vec<Id> = covers.into_iter().filter(|c| unlocked(self, c)).collect();
        covers.iter().for_each(|c| self.remove(*c));
        let mut spans: Vec<(u64, u64, Id)> = clips
            .iter()
            .filter_map(|id| {
                let (t, _) = self.find(*id)?;
                let c = self.clip(*id)?;
                (!self.tracks[t].locked).then_some((c.start_ms, c.end_ms(), *id))
            })
            .collect();
        if spans.is_empty() {
            return !covers.is_empty();
        }
        spans.sort_by_key(|s| std::cmp::Reverse(s.0));
        // clips that share a stretch (a picture and its sound) go together, closed once
        let mut i = 0;
        while i < spans.len() {
            let (mut a, mut b) = (spans[i].0, spans[i].1);
            let mut j = i;
            while j < spans.len() && spans[j].1 > a && spans[j].0 < b {
                a = a.min(spans[j].0);
                b = b.max(spans[j].1);
                self.remove(spans[j].2);
                j += 1;
            }
            self.close_gap(a, b);
            i = j;
        }
        true
    }

    /// Whether frame-time edits may put something on track `t` of `kind` (it's there, of that
    /// kind, not locked and not the captions track).
    pub fn can_take(&self, t: usize, kind: TrackKind) -> bool {
        self.tracks.get(t).is_some_and(|tr| tr.kind == kind && !tr.locked && !tr.captions)
    }
}

impl SeqMut<'_> {
    /// The clips `src` makes at `at`, on the patched tracks: its picture on the video track, its
    /// sound on the audio track (linked), or the one it has. Placed as they are (the room must
    /// be made first). Their ids.
    fn put_source(&mut self, at: u64, src: SourceRange, patch: Patch) -> Vec<Id> {
        let Some(m) = self.media(src.media) else { return Vec::new() };
        let (picture, sound) = match m.kind {
            MediaKind::Audio => (false, true),
            MediaKind::Image => (true, false),
            _ => (true, !m.audio.is_empty()),
        };
        let len = src.len_ms();
        if len == 0 {
            return Vec::new();
        }
        let v = patch.video.filter(|t| picture && self.can_take(*t, TrackKind::Video));
        let a = patch.audio.filter(|t| sound && self.can_take(*t, TrackKind::Audio));
        let make = || {
            let mut c = Clip::new(src.media, at, len);
            c.in_ms = src.in_ms;
            c.out_ms = src.out_ms;
            c
        };
        let mut made = Vec::new();
        let mut picture_clip = None;
        if let Some(t) = v {
            let mut c = make();
            // its sound: on the audio track when that's patched, else not heard (unpatched)
            c.muted = sound;
            picture_clip = Some(c.id);
            made.push(c.id);
            self.tracks[t].clips.push(c);
            self.tracks[t].sort();
        }
        if let Some(t) = a {
            let mut c = make();
            if let Some(p) = picture_clip {
                c.link = Some(p);
                if let Some(pc) = self.clip_mut(p) {
                    pc.link = Some(p);
                }
            }
            made.push(c.id);
            self.tracks[t].clips.push(c);
            self.tracks[t].sort();
        }
        made
    }

    /// Insert: `src` at `at` on the patched tracks, everything from `at` on (on every unlocked
    /// track) moving on to make room. The clips made.
    pub fn insert_source(&mut self, at: u64, src: SourceRange, patch: Patch) -> Vec<Id> {
        if src.len_ms() == 0 || (patch.video.is_none() && patch.audio.is_none()) {
            return Vec::new();
        }
        self.open_gap(at, src.len_ms());
        self.put_source(at, src, patch)
    }

    /// Overwrite: `src` at `at` on the patched tracks, replacing what they had there (nothing
    /// moves). The clips made.
    pub fn overwrite_source(&mut self, at: u64, src: SourceRange, patch: Patch) -> Vec<Id> {
        let len = src.len_ms();
        if len == 0 {
            return Vec::new();
        }
        let mut rights = Vec::new();
        for t in [patch.video, patch.audio].into_iter().flatten() {
            self.clear_into(t, at, at + len, &mut rights);
        }
        self.link_anew(&rights);
        self.put_source(at, src, patch)
    }
}

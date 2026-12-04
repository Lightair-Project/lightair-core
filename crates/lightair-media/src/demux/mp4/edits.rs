//! Edit lists (`elst`): mapping a track's media time onto the movie's presentation time, so 0
//! is the first sample shown and what comes before it (B-frame pre-roll, AAC priming, a trim
//! inside a GOP) gets a negative time.
//!
//! Empty edits delay the track. Media segments are mapped piecewise, at their rate. Segments
//! that skip media forward are followed from the sync sample before each one (its pre-roll
//! shares the end of the segment before; said in a warning); a segment that goes back in the
//! media ends the list there (said too).

use crate::time::Timebase;

/// One media segment, in the track's timebase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Segment {
    /// Where it starts on the presentation timeline.
    pub pres: i64,
    /// Where it starts in the media.
    pub media: i64,
    /// Where it ends in the media (`None`: runs to the end of the media).
    pub media_end: Option<i64>,
    /// Playback rate, 16.16 (65536 is normal speed).
    pub rate: i64,
}

/// An `elst` entry as stored: duration in the movie's timescale, media time in the track's.
#[derive(Debug, Clone, Copy)]
pub(super) struct Entry {
    pub duration: u64,
    pub media_time: i64,
    pub rate: i32,
}

#[derive(Debug, Clone, Default)]
pub(super) struct EditMap {
    pub segs: Vec<Segment>,
    /// The presentation's end, when the edits bound it.
    pub end: Option<i64>,
}

impl EditMap {
    /// Builds the map; `warn` gets what was approximated. Without `rates` (sound), segments
    /// play at normal speed whatever rate they state.
    pub fn new(
        entries: &[Entry],
        movie: Timebase,
        track: Timebase,
        rates: bool,
        warn: &mut dyn FnMut(String),
    ) -> EditMap {
        let mut segs: Vec<Segment> = Vec::new();
        let mut pres: i64 = 0;
        let mut open_end = false;
        let n = entries.len();
        for (k, e) in entries.iter().enumerate() {
            let dur = movie.rescale(e.duration.min(i64::MAX as u64) as i64, track);
            if e.media_time < 0 {
                pres = pres.saturating_add(dur);
                continue;
            }
            if e.rate <= 0 {
                if e.rate == 0 {
                    warn("a still-frame edit is shown as a gap".into());
                } else {
                    warn("a reversed edit is ignored".into());
                }
                pres = pres.saturating_add(dur);
                continue;
            }
            let rate = if rates || e.rate == 65536 {
                e.rate as i64
            } else {
                warn("a speed change in a sound track's edit list is played at normal speed".into());
                65536
            };
            // A zero duration on the last edit means "to the end" (fragmented files).
            let to_end = e.duration == 0 && k + 1 == n;
            let media_len = (dur as i128 * rate as i128 / 65536) as i64;
            let media_end = if to_end { None } else { Some(e.media_time.saturating_add(media_len)) };
            if let Some(prev) = segs.last() {
                let prev_end = prev.media_end.unwrap_or(i64::MAX);
                if e.media_time < prev_end {
                    warn("an edit list that goes back in the media is read up to there".into());
                    break;
                }
                if e.media_time > prev_end {
                    warn("an edit list that skips media is approximate at each cut".into());
                }
            }
            segs.push(Segment { pres, media: e.media_time, media_end, rate });
            if to_end {
                open_end = true;
            } else {
                pres = pres.saturating_add(dur);
            }
        }
        let end = if segs.is_empty() || open_end { None } else { Some(pres) };
        // An edit list of only empty edits shows nothing; take the media as is instead.
        if segs.is_empty() {
            return EditMap { segs: Vec::new(), end: None };
        }
        EditMap { segs, end }
    }

    /// A plain shift: media time `media` shown at 0, the presentation ending at `end`.
    pub fn shift(media: i64, end: Option<i64>) -> EditMap {
        EditMap { segs: vec![Segment { pres: 0, media, media_end: None, rate: 65536 }], end }
    }

    pub fn is_identity(&self) -> bool {
        self.segs.is_empty()
    }

    fn seg_for(&self, media: i64) -> Option<&Segment> {
        let k = self.segs.partition_point(|s| s.media <= media);
        self.segs.get(k.saturating_sub(1))
    }

    /// Presentation time of composition time `cts`, and the segment's rate.
    pub fn map(&self, cts: i64) -> (i64, i64) {
        match self.seg_for(cts) {
            None => (cts, 65536),
            Some(s) => {
                let d = cts as i128 - s.media as i128;
                let p = s.pres as i128 + if s.rate == 65536 { d } else { d * 65536 / s.rate as i128 };
                (p.clamp(i64::MIN as i128, i64::MAX as i128) as i64, s.rate)
            }
        }
    }

    /// Scales a media duration by a segment's rate.
    pub fn scale(d: i64, rate: i64) -> i64 {
        if rate == 65536 || rate <= 0 { d } else { (d as i128 * 65536 / rate as i128) as i64 }
    }

    /// Media time shown at presentation time `pts` (the inverse of [`EditMap::map`]).
    pub fn unmap(&self, pts: i64) -> i64 {
        if self.segs.is_empty() {
            return pts;
        }
        let k = self.segs.partition_point(|s| s.pres <= pts);
        let s = &self.segs[k.saturating_sub(1)];
        let d = pts as i128 - s.pres as i128;
        let m = s.media as i128 + if s.rate == 65536 { d } else { d * s.rate as i128 / 65536 };
        m.clamp(i64::MIN as i128, i64::MAX as i128) as i64
    }

    /// The media time the first segment starts at (a track's priming, B-frame offset or trim).
    pub fn first_media(&self) -> i64 {
        self.segs.first().map(|s| s.media).unwrap_or(0)
    }

    /// Where the first segment starts on the presentation timeline (an empty edit's delay).
    pub fn first_pres(&self) -> i64 {
        self.segs.first().map(|s| s.pres).unwrap_or(0)
    }
}

//! The sound path through its public surface: the mix (clips placed to the sample, faded, sped,
//! ducked), what is delivered (rates, loudness, mono, the speech input), the resampler and
//! reversed sound. Its media are made up by a backend of this program's own (`backend.rs`): no
//! FFmpeg, no files, and nothing compares with another decoder: every number a test expects is
//! worked out in the test from what the sound is.

mod backend;
mod delivery;
mod mix;
mod resample;

use std::path::Path;

use lightair_model::Id;
use lightair_render::sequence::{Clip, Media, Project, SeqMut, Track, TrackKind};

/// A project of one canvas with no tracks, the made-up media installed.
pub fn project() -> Project {
    backend::install();
    let mut p = Project::new("", (320, 180), 30);
    p.first_mut().tracks.clear();
    p
}

/// Adds a made-up file as a medium.
pub fn medium(s: &mut SeqMut, file: &str) -> Id {
    s.add_media(Media::from_file(Path::new(file)).unwrap())
}

/// All of `media` as a clip at `start` on a new audio track, after `edit`.
pub fn clip(s: &mut SeqMut, media: Id, start: u64, edit: impl FnOnce(&mut Clip)) {
    let len = s.media(media).map_or(1_000, |m| m.duration_ms);
    let mut c = Clip::new(media, start, len);
    edit(&mut c);
    s.tracks.push(Track { clips: vec![c], ..Track::empty(TrackKind::Audio) });
}

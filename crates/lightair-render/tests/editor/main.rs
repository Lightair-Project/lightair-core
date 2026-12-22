//! The Editor's engine through its public surface: a project's canvases, marks and saved
//! documents, keys and speed ramps, subtitles, compound clips, multicam, the sound (faders,
//! effects, ducking, loudness) and the picture (blend modes, keys, masks, grading, adjustment
//! layers, track effects, 3D tilt), motion tracking, and raw recordings: opened as they went on
//! air, scene by scene, with their screens' zooms, their privacy cuts and blurred faces hidden. One test program, its media made up by a
//! backend of its own (`backend.rs`): no files. Picture tests skip themselves without a GPU.

mod backend;
mod background;

mod canvases;
mod compounds;
mod covers;
mod documents;
mod dubbing;
mod ducking;
mod envelope;
mod face_blur;
mod guests;
mod keys;
mod layouts;
mod looks;
mod loudness;
mod marks;
mod multicam;
mod pictures;
mod raw_takes;
mod scenes;
mod slots;
mod sound;
mod speed;
mod strip;
mod subtitles;
mod take_screens;
mod tracking;
mod tracks;
mod transitions;

use std::path::Path;

use lightair_model::Id;
use lightair_render::seqrender::SequenceRenderer;
use lightair_render::sequence::{Clip, Media, Project, SeqMut, SeqRef, Track, TrackKind};

/// A project of one 320×180 canvas with no tracks, the made-up media installed.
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

/// A clip of all of `media` at `start` on a new track: a video track goes in front of the
/// others, an audio track below them. The clip's id.
pub fn clip_on_new_track(s: &mut SeqMut, kind: TrackKind, media: Id, start: u64, edit: impl FnOnce(&mut Clip)) -> Id {
    let len = s.media(media).map_or(1_000, |m| m.duration_ms);
    let mut c = Clip::new(media, start, len);
    edit(&mut c);
    let id = c.id;
    let track = Track { clips: vec![c], ..Track::empty(kind) };
    match kind {
        TrackKind::Video => s.tracks.insert(0, track),
        TrackKind::Audio => s.tracks.push(track),
    }
    id
}

/// A renderer for `s`, or `None` (and a note) where there's no GPU.
pub fn renderer(s: SeqRef<'_>) -> Option<SequenceRenderer> {
    match SequenceRenderer::new(s) {
        Ok(r) => Some(r),
        Err(e) => {
            eprintln!("no GPU here ({e}); skipping");
            None
        }
    }
}

/// The colour at (x, y) of an RGBA frame `w` wide.
pub fn px(frame: &[u8], w: u32, x: u32, y: u32) -> [i32; 3] {
    let i = ((y * w + x) * 4) as usize;
    [frame[i] as i32, frame[i + 1] as i32, frame[i + 2] as i32]
}

/// Whether two colours are within `by` of each other in every channel.
pub fn near(a: [i32; 3], b: [i32; 3], by: i32) -> bool {
    a.iter().zip(&b).all(|(x, y)| (x - y).abs() <= by)
}

/// The left channel at `ms` of interleaved stereo at `rate`.
pub fn left(stereo: &[f32], rate: u32, ms: u64) -> f32 {
    stereo[(ms * rate as u64 / 1000) as usize * 2]
}

/// The right channel at `ms` of interleaved stereo at `rate`.
pub fn right(stereo: &[f32], rate: u32, ms: u64) -> f32 {
    stereo[(ms * rate as u64 / 1000) as usize * 2 + 1]
}

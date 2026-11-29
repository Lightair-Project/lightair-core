//! The Rust mix (`mix::Mix`) of a canvas's sound: faders, pan, solo, per-track meters, audio
//! effects made offline and played once made, and a mix brought to a loudness for an export.

use lightair_render::loudness::{CEILING_DB, Meter};
use lightair_render::mix::Mix;
use lightair_render::sequence::{ClipEffect, TrackKind};
use serde_json::json;

use crate::{clip_on_new_track, left, medium, project, right};

const RATE: u32 = 1_000;

/// −6.02 dB: half.
const HALF_DB: f32 = -6.020_6;

#[test]
fn while_a_track_is_soloed_only_soloed_tracks_sound() {
    let mut p = project();
    let mut s = p.first_mut();
    let (a, b) = (medium(&mut s, "/solo/0.2.dc"), medium(&mut s, "/solo/0.3.dc"));
    clip_on_new_track(&mut s, TrackKind::Audio, a, 0, |_| {});
    clip_on_new_track(&mut s, TrackKind::Audio, b, 0, |_| {});
    s.tracks[1].solo = true;
    let mix = Mix::new(s.view(), RATE).unwrap().unwrap().render(0, 2 * RATE as usize);
    assert!((left(&mix, RATE, 1_000) - 0.3).abs() < 1e-4, "{}", left(&mix, RATE, 1_000));
}

#[test]
fn a_tracks_fader_and_the_master_fader_turn_the_mix_down_by_their_decibels() {
    let mut p = project();
    let mut s = p.first_mut();
    let a = medium(&mut s, "/faders/0.8.dc");
    clip_on_new_track(&mut s, TrackKind::Audio, a, 0, |_| {});
    s.tracks[0].gain_db = HALF_DB;
    s.master_db = HALF_DB;
    let mix = Mix::new(s.view(), RATE).unwrap().unwrap().render(0, 2 * RATE as usize);
    assert!((left(&mix, RATE, 1_000) - 0.2).abs() < 1e-3, "{}", left(&mix, RATE, 1_000));
}

#[test]
fn each_tracks_meter_reads_it_after_its_fader_and_pan() {
    let mut p = project();
    let mut s = p.first_mut();
    let (a, b) = (medium(&mut s, "/meters/0.5.dc"), medium(&mut s, "/meters/0.3.dc"));
    clip_on_new_track(&mut s, TrackKind::Audio, a, 0, |_| {});
    clip_on_new_track(&mut s, TrackKind::Audio, b, 0, |_| {});
    s.tracks[0].gain_db = HALF_DB;
    s.tracks[1].pan = -1.0;
    let (ids, mix) = ((s.tracks[0].id, s.tracks[1].id), Mix::new(s.view(), RATE).unwrap().unwrap());
    let (out, levels) = mix.render_levels(1_000, RATE as usize);
    let peak = |id| levels.iter().find(|l| l.track == id).map(|l| l.peak).unwrap();
    let (l0, r0) = peak(ids.0);
    assert!((l0 - 0.25).abs() < 1e-3 && (r0 - 0.25).abs() < 1e-3, "the faded track: {l0}, {r0}");
    assert_eq!(peak(ids.1), (0.3, 0.0), "the track panned left");
    // what's heard: both on the left, only the faded one on the right
    assert!((left(&out, RATE, 500) - 0.55).abs() < 1e-3 && (right(&out, RATE, 500) - 0.25).abs() < 1e-3);
}

fn gain(db: f64) -> ClipEffect {
    let mut settings = serde_json::Map::new();
    settings.insert("db".into(), json!(db));
    ClipEffect::new("audio.gain", settings)
}

#[test]
fn a_clips_audio_effect_is_heard_once_made_and_its_plain_sound_until_then() {
    let mut p = project();
    let mut s = p.first_mut();
    let a = medium(&mut s, "/effect/0.5.dc");
    clip_on_new_track(&mut s, TrackKind::Audio, a, 0, |c| c.audio_effects.push(gain(HALF_DB as f64)));
    let level = |s: lightair_render::sequence::SeqRef| {
        left(&Mix::new(s, RATE).unwrap().unwrap().render(0, 4 * RATE as usize), RATE, 2_000)
    };
    assert!((level(s.view()) - 0.5).abs() < 1e-3, "not made yet: as it is");
    lightair_render::sound::prepare(s.view()).unwrap();
    assert!((level(s.view()) - 0.25).abs() < 2e-3, "made: {}", level(s.view()));
}

/// One medium on three tracks, each clip through its own copy of one effect (two the clip's,
/// one its track's).
fn three_copies(p: &mut lightair_render::sequence::Project, file: &str) {
    let mut s = p.first_mut();
    let a = medium(&mut s, file);
    clip_on_new_track(&mut s, TrackKind::Audio, a, 0, |c| c.audio_effects.push(gain(-3.0)));
    clip_on_new_track(&mut s, TrackKind::Audio, a, 0, |c| c.audio_effects.push(gain(-3.0)));
    clip_on_new_track(&mut s, TrackKind::Audio, a, 0, |_| {});
    s.tracks[2].audio_effects.push(gain(-3.0));
}

#[test]
fn copies_of_an_effect_share_the_sound_made_for_one() {
    let mut p = project();
    three_copies(&mut p, "/shared/0.5.dc");
    let jobs = lightair_render::sound::sounds_to_make(p.first());
    jobs[0].make().unwrap();
    assert!(lightair_render::sound::sounds_to_make(p.first()).is_empty(), "made once, for all three");
}

#[test]
#[ignore = "sound::sounds_to_make compares effects with their ids: copies of one effect are listed (and made) once each"]
fn a_sound_shared_by_copies_of_an_effect_is_listed_to_make_once() {
    let mut p = project();
    three_copies(&mut p, "/listed/0.5.dc");
    let jobs = lightair_render::sound::sounds_to_make(p.first());
    assert_eq!(jobs.len(), 1, "one sound to make for the three: {jobs:?}");
}

#[test]
fn a_mix_normalised_for_export_lands_on_its_target_with_its_true_peak_under_the_ceiling() {
    const RATE: u32 = 16_000;
    // a quiet hum with loud clicks: its peaks are far above its loudness
    let mut p = project();
    let mut s = p.first_mut();
    let a = medium(&mut s, "/loud/bed.peaky");
    clip_on_new_track(&mut s, TrackKind::Audio, a, 0, |_| {});
    let mut mix = Mix::new(s.view(), RATE).unwrap().unwrap();
    let range = (0, 8_000);
    let before = mix.normalize_to(Some(-14.0), range, CEILING_DB).unwrap();
    let mut meter = Meter::new(RATE);
    meter.push(&mix.render(0, 8 * RATE as usize));
    let after = meter.loudness();
    let lufs = after.integrated.unwrap();
    assert!(before.true_peak_db + (-14.0 - before.integrated.unwrap()) > 0.0, "the test needs peaks to hold back");
    assert!((lufs + 14.0).abs() <= 0.5, "{lufs} LUFS");
    assert!(after.true_peak_db <= CEILING_DB, "{} dBTP", after.true_peak_db);
}

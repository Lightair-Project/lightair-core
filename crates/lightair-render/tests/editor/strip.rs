//! An Editor track through its strip, as Live's mixer runs one (`mix::Mix`): its trim and
//! polarity, mono and sync offset, its effects on the whole track (after the trim, before the
//! fader), and an effect keyed by another track.

use lightair_render::mix::Mix;
use lightair_render::sequence::{ClipEffect, TrackKind};
use serde_json::json;

use crate::{clip_on_new_track, left, medium, project, right};

const RATE: u32 = 1_000;
/// For effects that work in time (delays, a ducker's attack): a rate they run at properly.
const FX_RATE: u32 = 8_000;

fn effect(kind: &str, settings: serde_json::Value) -> ClipEffect {
    ClipEffect::new(kind, settings.as_object().cloned().unwrap_or_default())
}

#[test]
fn a_tracks_polarity_flips_its_sound() {
    let mut p = project();
    let mut s = p.first_mut();
    let a = medium(&mut s, "/strip/0.3.dc");
    clip_on_new_track(&mut s, TrackKind::Audio, a, 0, |_| {});
    s.tracks[0].invert = true;
    let mix = Mix::new(s.view(), RATE).unwrap().unwrap().render(0, 2 * RATE as usize);
    assert!((left(&mix, RATE, 1_000) + 0.3).abs() < 1e-4, "{}", left(&mix, RATE, 1_000));
}

#[test]
fn a_mono_track_plays_both_sides_alike() {
    let mut p = project();
    let mut s = p.first_mut();
    let a = medium(&mut s, "/strip/0.4_0.lr");
    clip_on_new_track(&mut s, TrackKind::Audio, a, 0, |_| {});
    s.tracks[0].mono = true;
    let mix = Mix::new(s.view(), RATE).unwrap().unwrap().render(0, 2 * RATE as usize);
    let (l, r) = (left(&mix, RATE, 1_000), right(&mix, RATE, 1_000));
    assert!((l - 0.2).abs() < 1e-4 && (r - 0.2).abs() < 1e-4, "{l}, {r}");
}

#[test]
fn a_tracks_sync_offset_holds_its_sound_back() {
    let mut p = project();
    let mut s = p.first_mut();
    let a = medium(&mut s, "/strip/0.5.dc");
    clip_on_new_track(&mut s, TrackKind::Audio, a, 0, |_| {});
    s.tracks[0].sync_ms = 300;
    let mix = Mix::new(s.view(), RATE).unwrap().unwrap().render(0, 2 * RATE as usize);
    assert_eq!(left(&mix, RATE, 100), 0.0, "not yet");
    assert!((left(&mix, RATE, 400) - 0.5).abs() < 1e-4, "{}", left(&mix, RATE, 400));
}

#[test]
fn a_tracks_trim_feeds_its_effects() {
    // 0.2 raised 12 dB is 0.8; a limiter at −12 dBFS after the trim holds it near 0.25. Were
    // the trim after the effects, the limiter would see 0.2 and let it by, and 0.8 would come out.
    let mut p = project();
    let mut s = p.first_mut();
    let a = medium(&mut s, "/strip/0.2.dc");
    clip_on_new_track(&mut s, TrackKind::Audio, a, 0, |_| {});
    s.tracks[0].trim_db = 12.0;
    s.tracks[0].audio_effects.push(effect("audio.limiter", json!({"ceiling_db": -12.0})));
    let mix = Mix::new(s.view(), FX_RATE).unwrap().unwrap().render(0, 3 * FX_RATE as usize);
    let v = left(&mix, FX_RATE, 2_000).abs();
    assert!(v < 0.3 && v > 0.1, "limited after the trim: {v}");
}

#[test]
fn a_tracks_delay_rings_on_past_its_clips_end() {
    // the track's effects hear the track as one piece: a delay's echo goes on after the clip
    let mut p = project();
    let mut s = p.first_mut();
    let a = medium(&mut s, "/strip/0.5.dc");
    clip_on_new_track(&mut s, TrackKind::Audio, a, 0, |_| {});
    s.tracks[0].audio_effects.push(effect("audio.delay", json!({"time_ms": 350.0, "feedback": 0.0, "mix": 0.5})));
    let mix = Mix::new(s.view(), FX_RATE).unwrap().unwrap().render(0, 5 * FX_RATE as usize);
    let after = left(&mix, FX_RATE, 4_200).abs();
    assert!(after > 0.05, "the echo goes on after the clip ends at 4 s: {after}");
    assert!(left(&mix, FX_RATE, 4_600).abs() < 0.02, "and stops one delay later");
}

#[test]
fn a_ducker_keyed_by_another_track_turns_its_track_down_while_that_one_plays() {
    let mut p = project();
    let mut s = p.first_mut();
    let (music, voice) = (medium(&mut s, "/strip/0.2.dc"), medium(&mut s, "/strip/0.5.dc"));
    clip_on_new_track(&mut s, TrackKind::Audio, music, 0, |_| {});
    clip_on_new_track(&mut s, TrackKind::Audio, voice, 2_000, |_| {});
    let key = s.tracks[1].id;
    s.tracks[0].audio_effects.push(effect("audio.ducker", json!({"source": key.to_string(), "amount_db": 12.0})));
    let mix = Mix::new(s.view(), FX_RATE).unwrap().unwrap();
    let music_alone = |ms: u64| {
        // the voice's own level taken away where it plays: what's left is the music
        let out = mix.render(ms, 1);
        out[0] - if ms >= 2_000 { 0.5 } else { 0.0 }
    };
    let before = music_alone(1_500);
    let under = music_alone(3_500);
    assert!((before - 0.2).abs() < 0.01, "full before the voice: {before}");
    assert!(under < 0.08, "12 dB down under it: {under}");
}

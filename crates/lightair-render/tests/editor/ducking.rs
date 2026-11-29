//! A canvas's sound mixed in Rust (`mix::Mix`), sample by sample: clips placed, faded and sped;
//! music ducked under voices by a fixed depth, worked out ahead (`duck::curve`). Each test reads
//! files of its own (`/<test>/…`), so no two share what the cache keeps of them.

use lightair_render::mix::Mix;
use lightair_render::sequence::{Clip, Project, TrackKind};

use crate::{clip_on_new_track, left, medium, project};

const RATE: u32 = 1_000;

/// A clip's file, where it starts, and what's done to it.
type Placed<'a> = (&'a str, u64, &'a dyn Fn(&mut Clip));

/// A project with one audio track per placed clip.
fn sequence(clips: &[Placed]) -> Project {
    let mut p = project();
    let mut s = p.first_mut();
    for (file, start, edit) in clips {
        let m = medium(&mut s, file);
        clip_on_new_track(&mut s, TrackKind::Audio, m, *start, edit);
    }
    p
}

fn mix(p: &Project, secs: usize) -> Vec<f32> {
    Mix::new(p.first(), RATE).unwrap().unwrap().render(0, secs * RATE as usize)
}

#[test]
fn clips_are_placed_faded_and_sped() {
    // placed at 1 s, at half volume, faded in over a second
    let s = sequence(&[("/placed/0.5.dc", 1_000, &|c| {
        c.volume = 0.5;
        c.fade_in_ms = 1_000;
    })]);
    let all = mix(&s, 6);
    assert_eq!(left(&all, RATE, 500), 0.0, "before it starts");
    assert!((left(&all, RATE, 1_500) - 0.125).abs() < 0.01, "half faded in: {}", left(&all, RATE, 1_500));
    assert!((left(&all, RATE, 3_000) - 0.25).abs() < 1e-4);
    assert_eq!(left(&all, RATE, 5_500), 0.0, "after it ends");
    // any stretch renders the same alone as in a run
    let piece = Mix::new(s.first(), RATE).unwrap().unwrap().render(2_000, RATE as usize);
    assert_eq!(&piece[..], &all[2 * RATE as usize * 2..3 * RATE as usize * 2]);

    // twice as fast: half as long, the same level
    let s = sequence(&[("/placed/0.5.dc", 0, &|c| c.speed = 2.0)]);
    assert_eq!(s.duration_ms(), 2_000);
    let fast = mix(&s, 3);
    assert!((left(&fast, RATE, 1_000) - 0.5).abs() < 1e-3, "{}", left(&fast, RATE, 1_000));
    assert_eq!(left(&fast, RATE, 2_500), 0.0);

    // a muted clip: nothing to mix
    let s = sequence(&[("/placed/0.5.dc", 0, &|c| c.muted = true)]);
    assert!(Mix::new(s.first(), RATE).unwrap().is_none());
}

/// Music (ducked, 0.4) under a 0.3 voice that speaks `words` (source ms of its transcript).
/// Both play for four seconds from 0; the voice's own sound is 0.3 all along, so the music
/// alone is the mix minus 0.3.
fn voice_over_music(dir: &str, words: &[(u64, u64)]) -> Project {
    let (music, voice) = (format!("/{dir}/0.4.dc"), format!("/{dir}/0.3.dc"));
    let mut p = sequence(&[(&music, 0, &|c| c.duck = true), (&voice, 0, &|_| {})]);
    let mut s = p.first_mut();
    let voice = s.tracks[1].clips[0].media;
    s.media_mut(voice).unwrap().transcript = Some(lightair_render::speech::Transcript {
        language: "en".into(),
        words: words
            .iter()
            .map(|&(start_ms, end_ms)| lightair_render::speech::Word { start_ms, end_ms, text: "x".into() })
            .collect(),
    });
    p
}

fn bed(project: &Project, ms: u64) -> f32 {
    left(&mix(project, 4), RATE, ms) - 0.3
}

fn db(gain: f32) -> f32 {
    20.0 * (gain / 0.4).log10()
}

#[test]
fn the_bed_is_fully_down_when_the_first_word_starts() {
    let s = voice_over_music("first-word", &[(1_500, 2_000)]);
    assert!((bed(&s, 1_000) - 0.4).abs() < 1e-3, "still up well before the word: {}", bed(&s, 1_000));
    let at_word = db(bed(&s, 1_500));
    assert!((at_word + 12.0).abs() < 0.3, "{at_word} dB at the first word");
    let on_the_way = db(bed(&s, 1_425));
    assert!(on_the_way < -3.0 && on_the_way > -9.0, "going down before the word: {on_the_way} dB");
}

#[test]
fn a_short_gap_between_words_holds_the_bed_down_but_a_long_pause_lets_it_back_up() {
    // 200 ms between the first two words, 1.4 s before the third
    let s = voice_over_music("gaps", &[(500, 1_000), (1_200, 1_600), (3_000, 3_300)]);
    let gap = db(bed(&s, 1_100));
    assert!((gap + 12.0).abs() < 0.3, "no swell in a short gap: {gap} dB");
    let pause = db(bed(&s, 2_600));
    assert!(pause > -0.3, "back up in a long pause: {pause} dB");
}

#[test]
fn the_depth_does_not_depend_on_how_loud_the_voice_is() {
    let depth = |voice_volume: f32| {
        let voice = format!("/depth-{voice_volume}/0.3.dc");
        let mut s =
            sequence(&[("/depth/0.4.dc", 0, &|c| c.duck = true), (&voice, 0, &move |c| c.volume = voice_volume)]);
        // found from its level (no transcript)
        let curve = lightair_render::duck::curve(s.first_mut().view()).expect("a voice over the threshold ducks");
        curve.db_at(2_000.0)
    };
    let (quiet, loud) = (depth(0.1), depth(1.0));
    assert!((quiet + 12.0).abs() < 0.01 && (loud + 12.0).abs() < 0.01, "{quiet} dB and {loud} dB");
}

#[test]
fn ducking_off_for_the_canvas_leaves_the_bed_alone() {
    let mut s = voice_over_music("off", &[(500, 3_000)]);
    assert!(bed(&s, 2_000) < 0.2, "ducked while on");
    s.first_mut().seq.ducking.on = false;
    assert!(lightair_render::duck::curve(s.first()).is_none());
    assert!((bed(&s, 2_000) - 0.4).abs() < 1e-3, "{}", bed(&s, 2_000));
}

#[test]
fn ducking_written_as_volume_keys_sounds_like_the_live_curve() {
    let mut s = voice_over_music("as-keys", &[(500, 1_200), (3_000, 3_300)]);
    let times = [0, 300, 400, 500, 900, 1_400, 1_800, 2_200, 2_800, 3_100, 3_800];
    let live: Vec<f32> = times.iter().map(|&t| bed(&s, t)).collect();
    assert!(live.iter().any(|v| *v < 0.2), "the test needs a ducked stretch");
    let music = s.first().tracks[0].clips[0].id;
    assert!(s.first_mut().duck_as_keys(music));
    assert!(!s.first().tracks[0].clips[0].duck, "stops ducking by itself");
    for (t, want) in times.iter().zip(&live) {
        let got = bed(&s, *t);
        assert!((got - want).abs() < 0.01, "at {t} ms: {got} instead of {want}");
    }
}

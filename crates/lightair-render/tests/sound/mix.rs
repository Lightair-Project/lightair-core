//! The mix: where sound lands, how it is shaped, and that any stretch of it renders the same
//! alone as in a run.

use lightair_render::mix::Mix;
use lightair_render::sequence::{Project, VolumeKey};
use lightair_render::speech::{Transcript, Word};

use crate::{clip, medium, project};

fn mix_of(p: &Project, rate: u32) -> Mix {
    Mix::new(p.first(), rate).unwrap().expect("something sounds")
}

/// A project of one clip of `file` at `start` ms.
fn one(file: &str, start: u64, edit: impl FnOnce(&mut lightair_render::sequence::Clip)) -> Project {
    let mut p = project();
    let mut s = p.first_mut();
    let m = medium(&mut s, file);
    clip(&mut s, m, start, edit);
    p
}

/// The frames (counted from `first`) in `piece` that hold sound, with the value on the left.
fn sounding(piece: &[f32], first: u64) -> Vec<(u64, f32)> {
    piece
        .chunks(2)
        .enumerate()
        .filter(|(_, f)| f[0] != 0.0 || f[1] != 0.0)
        .map(|(i, f)| (first + i as u64, f[0]))
        .collect()
}

/// Where the impulse is found when the mix is read in the player's blocks: every block of
/// `block` frames from `from` for `blocks` of them.
fn found_in_blocks(mix: &Mix, from: u64, blocks: u64, block: usize) -> Vec<(u64, f32)> {
    let mut out = Vec::new();
    for b in 0..blocks {
        let first = from + b * block as u64;
        out.extend(sounding(&mix.render_at(first, block), first));
    }
    out
}

#[test]
fn an_impulse_lands_on_its_frame_at_48_and_44_1_khz_from_the_start_and_an_hour_in() {
    // the clip starts at 1 s, the impulse is 250 ms into its file: 1.25 s on the timeline
    let p = one("/lands/250.impulse", 1_000, |_| {});
    for (rate, frame) in [(48_000u32, 60_000u64), (44_100, 55_125)] {
        let m = mix_of(&p, rate);
        let piece = m.render_at(frame - 8, 16);
        assert_eq!(sounding(&piece, frame - 8), [(frame, 1.0)], "{rate} Hz");
        assert_eq!(piece[8 * 2 + 1], 1.0, "the right channel too");
        // in the player's blocks of 1024, which put it in the middle of the third
        assert_eq!(found_in_blocks(&m, 0, 64, 1024), [(frame, 1.0)], "{rate} Hz in 1024-frame blocks");
    }

    // at the very start of the timeline
    let p = one("/lands/0.impulse", 0, |_| {});
    assert_eq!(sounding(&mix_of(&p, 48_000).render_at(0, 64), 0), [(0, 1.0)]);

    // an hour in (the mix is asked for the frames around it; no hour is decoded)
    let hour = 3_600_000;
    let p = one("/lands/250.impulse", hour, |_| {});
    for (rate, frame) in [(48_000u64, 172_812_000u64), (44_100, 158_771_025)] {
        let m = mix_of(&p, rate as u32);
        assert_eq!(frame, (hour + 250) * rate / 1000);
        let first = frame / 1024 * 1024 - 1024;
        assert_eq!(found_in_blocks(&m, first, 3, 1024), [(frame, 1.0)], "{rate} Hz, an hour in");
        assert_eq!(sounding(&m.render_at(frame - 3, 7), frame - 3), [(frame, 1.0)]);
    }
}

#[test]
fn a_clip_trimmed_and_placed_lands_its_sound_where_the_timeline_says() {
    // 400 ms into the file is its in point; the impulse at 1 s is 600 ms into the clip, placed at 2 s
    let p = one("/trim/1000.impulse", 2_000, |c| {
        c.in_ms = 400;
        c.out_ms = 3_000;
    });
    for rate in [48_000u32, 44_100] {
        let frame = 2_600 * rate as u64 / 1000;
        let found = found_in_blocks(&mix_of(&p, rate), 0, 200, 1024);
        assert_eq!(found, [(frame, 1.0)], "{rate} Hz");
    }
}

#[test]
fn a_fade_and_volume_keys_move_every_sample_not_every_millisecond() {
    let steps = |piece: &[f32], from: usize, to: usize| -> Vec<f32> {
        (from..to).map(|i| piece[(i + 1) * 2] - piece[i * 2]).collect()
    };
    let rate = 48_000u32;
    let step = 1.0 / (rate as f32 / 10.0); // a 100 ms ramp from 0 to 1
    let cases: Vec<(&str, Project)> = vec![
        ("fade in", one("/fade/1.dc", 0, |c| c.fade_in_ms = 100)),
        (
            "volume keys",
            one("/fade/1.dc", 0, |c| {
                c.volume_keys = vec![
                    VolumeKey { at_ms: 0, volume: 0.0, bend: 0.0 },
                    VolumeKey { at_ms: 100, volume: 1.0, bend: 0.0 },
                ]
            }),
        ),
    ];
    for (what, p) in cases {
        let piece = mix_of(&p, rate).render_at(0, 5_000);
        // every sample a step above the one before, across the millisecond edges (every 48 samples)
        for (i, d) in steps(&piece, 0, 4_700).into_iter().enumerate() {
            assert!((d - step).abs() < step * 0.05, "{what}: sample {i} to {}: a step of {d}, not {step}", i + 1);
        }
        assert!((piece[4_800 * 2] - 1.0).abs() < 1e-4, "{what}: all the way up after the ramp");
    }
    // and down at the end of a clip
    let p = one("/fade/1.dc", 0, |c| c.fade_out_ms = 100);
    let end = 4 * rate as usize;
    let piece = mix_of(&p, rate).render_at(end as u64 - 4_800, 4_700);
    let down: Vec<f32> = steps(&piece, 0, 4_600);
    assert!(down.iter().all(|d| (d + step).abs() < step * 0.05), "fade out falls steadily: {:?}", &down[..4]);
}

/// Music (0.4, ducked) under a 0.3 voice speaking from 1.5 s to 2 s; the bed is the mix minus 0.3.
fn voice_over_music() -> Project {
    let mut p = project();
    {
        let mut s = p.first_mut();
        let music = medium(&mut s, "/duck/0.4.dc");
        clip(&mut s, music, 0, |c| c.duck = true);
        let voice = medium(&mut s, "/duck/0.3.dc");
        clip(&mut s, voice, 0, |_| {});
        s.media_mut(voice).unwrap().transcript = Some(Transcript {
            language: "en".into(),
            words: vec![Word { start_ms: 1_500, end_ms: 2_000, text: "x".into() }],
        });
    }
    p
}

#[test]
fn the_bed_goes_down_before_the_first_word_and_the_same_wherever_playback_starts() {
    let rate = 48_000u32;
    let p = voice_over_music();
    let m = mix_of(&p, rate);
    let whole = m.render_at(0, 4 * rate as usize);
    let bed = |ms: u64| whole[(ms * rate as u64 / 1000) as usize * 2] - 0.3;
    assert!((bed(1_000) - 0.4).abs() < 1e-4, "up well before: {}", bed(1_000));
    // 100 ms before the word it's already going down, and it keeps going until the word
    let (early, nearer, at_word) = (bed(1_400), bed(1_450), bed(1_500));
    assert!(early < 0.39 && nearer < early && at_word < nearer, "{early} {nearer} {at_word}");
    assert!((20.0 * (at_word / 0.4).log10() + 12.0).abs() < 0.3, "12 dB down when the word lands");

    // playing from anywhere (before the ramp, in it, at the word, after it) gives the same samples
    for from_ms in [0u64, 900, 1_380, 1_500, 1_900, 2_400] {
        let first = from_ms * rate as u64 / 1000;
        let piece = m.render_at(first, 12_345);
        assert_eq!(piece[..], whole[first as usize * 2..(first as usize + 12_345) * 2], "from {from_ms} ms");
    }
    // a mix made fresh and started in the ramp gives them too
    let fresh = mix_of(&p, rate).render_at(1_380 * 48, 4_800);
    assert_eq!(fresh[..], whole[1_380 * 48 * 2..(1_380 * 48 + 4_800) * 2]);
}

#[test]
fn a_mix_read_piece_after_piece_is_the_mix_read_whole_with_a_clip_sped_up_or_slowed() {
    let rate = 48_000u32;
    for (what, speed) in [("sped up", 1.5f32), ("slowed down", 0.75), ("not changed", 1.0)] {
        let p = one("/pieces/0.5@440.sine", 250, |c| {
            c.speed = speed;
            c.fade_in_ms = 300;
            c.fade_out_ms = 300;
        });
        let m = mix_of(&p, rate);
        let total = 2 * rate as usize;
        let whole = m.render_at(0, total);
        let mut joined = Vec::new();
        let sizes = [1024usize, 333, 4_800, 1, 977, 2_048];
        let mut at = 0;
        let mut k = 0;
        while at < total {
            let n = sizes[k % sizes.len()].min(total - at);
            joined.extend(m.render_at(at as u64, n));
            at += n;
            k += 1;
        }
        assert_eq!(joined.len(), whole.len());
        // (a different mix, started cold in the middle, gives the same too)
        let cold = mix_of(&p, rate).render_at(30_000, 20_000);
        assert_eq!(cold[..], whole[60_000..100_000], "{what}: started cold in the middle");
        let worst = joined.iter().zip(&whole).map(|(a, b)| (a - b).abs()).fold(0f32, f32::max);
        assert_eq!(worst, 0.0, "{what}: pieces join to the sample");
    }
}

/// The amplitude of a tone at `hz` in `x` (mono, `rate`), and the share of the rest of the sound
/// (everything the tone doesn't explain) against it, both as energy.
fn tone_and_rest(x: &[f32], hz: f64, rate: u32) -> (f64, f64) {
    let n = x.len() as f64;
    let (mut a, mut b) = (0f64, 0f64);
    for (i, v) in x.iter().enumerate() {
        let ph = std::f64::consts::TAU * hz * i as f64 / rate as f64;
        a += *v as f64 * ph.cos();
        b += *v as f64 * ph.sin();
    }
    let (a, b) = (2.0 * a / n, 2.0 * b / n);
    let tone = (a * a + b * b) / 2.0;
    let total = x.iter().map(|v| (*v as f64).powi(2)).sum::<f64>() / n;
    ((a * a + b * b).sqrt(), (total - tone).max(0.0) / tone)
}

#[test]
fn changing_a_clips_tempo_keeps_a_tones_pitch_and_level() {
    let rate = 48_000u32;
    for speed in [1.5f32, 0.75, 2.0, 0.5] {
        let p = one("/tempo/0.5@440.sine", 0, |c| c.speed = speed);
        let m = mix_of(&p, rate);
        // a second from the middle of the sped clip, one channel
        let piece = m.render_at(rate as u64 * 2, rate as usize);
        let left: Vec<f32> = piece.chunks(2).map(|f| f[0]).collect();
        let (amplitude, rest) = tone_and_rest(&left, 440.0, rate);
        assert!((amplitude - 0.5).abs() < 0.05, "x{speed}: a 440 Hz tone of {amplitude}, not 0.5");
        // what's left over (grain edges, a pitch shifted away) is a few percent of the tone's energy
        assert!(rest < 0.02, "x{speed}: {:.1}% of the energy is off the tone", rest * 100.0);
    }
}

#[test]
fn a_clips_length_follows_its_speed() {
    let p = one("/tempo/0.5@440.sine", 0, |c| c.speed = 2.0);
    assert_eq!(p.duration_ms(), 10_000);
    let m = mix_of(&p, 48_000);
    let end = m.render_at(9_990 * 48, 480);
    assert!(end[..200].iter().any(|v| v.abs() > 0.1), "still sounding just before the end");
    assert!(m.render_at(10_010 * 48, 480).iter().all(|v| *v == 0.0), "silent after it");
}

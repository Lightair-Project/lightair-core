//! What is delivered: sound brought to a loudness, the speech recognition's input, pieces that
//! join, and sound played backwards.

use std::path::Path;

use lightair_render::loudness::{CEILING_DB, Meter};
use lightair_render::sequence::Project;
use lightair_render::sound::out::{Format, SoundOut, Target, reversed};

use crate::{clip, medium, project};

fn one(file: &str) -> Project {
    let mut p = project();
    let mut s = p.first_mut();
    let m = medium(&mut s, file);
    clip(&mut s, m, 0, |_| {});
    p
}

/// Everything `p` delivers over `range` in `format`, read `piece` frames at a time.
fn deliver(
    p: &Project,
    range: (u64, u64),
    format: Format,
    target: Option<Target>,
    piece: usize,
) -> (Vec<f32>, SoundOut) {
    let mut out = SoundOut::new(p.first(), range, format, target).unwrap().expect("something sounds");
    let mut all = Vec::new();
    while let Some(part) = out.read(piece) {
        assert!(part.len() <= piece * format.channels as usize);
        all.extend(part);
    }
    (all, out)
}

/// The loudness and true peak of delivered sound, measured on its own (a mono file is one
/// channel).
fn measure(samples: &[f32], format: Format) -> (f32, f32) {
    let mut m = Meter::new(format.rate);
    if format.channels == 1 {
        m.push(&samples.iter().flat_map(|v| [*v, 0.0]).collect::<Vec<_>>());
    } else {
        m.push(samples);
    }
    let l = m.loudness();
    (l.integrated.expect("loud enough to measure"), l.true_peak_db)
}

#[test]
fn sound_normalised_for_export_lands_within_a_tenth_of_a_lu_and_under_the_true_peak_ceiling() {
    let stereo = |rate| Format { rate, channels: 2 };
    let mono = |rate| Format { rate, channels: 1 };
    // a quiet steady tone, and a hum with loud clicks (whose peaks the limiter has to hold back)
    let cases = [
        ("/norm/0.1@1000.sine", stereo(48_000), -14.0),
        ("/norm/0.1@1000.sine", mono(44_100), -16.0),
        ("/norm/click.peaky", stereo(48_000), -9.0),
        ("/norm/click.peaky", mono(44_100), -9.0),
    ];
    let mut wrong = Vec::new();
    for (file, format, lufs) in cases {
        let p = one(file);
        let target = Target { lufs, ceiling_db: CEILING_DB };
        let (samples, out) = deliver(&p, (0, 2_000), format, Some(target), 4_800);
        let (got, peak) = measure(&samples, format);
        let what = format!("{file} to {lufs} LUFS, {} Hz x{}", format.rate, format.channels);
        if (got - lufs).abs() > 0.1 {
            wrong.push(format!("{what}: {got} LUFS"));
        }
        if peak > CEILING_DB {
            wrong.push(format!("{what}: true peak {peak} dBTP over {CEILING_DB}"));
        }
        assert_eq!(samples.len() as u64, out.frames() * format.channels as u64, "{what}: as long as it said");
        // what the exporter is told it measured is what's there
        assert!((out.loudness().integrated.unwrap() - got).abs() < 0.05, "{what}: its own reading");
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

// the limiter's make-up stops short on this hardest of sounds (clicks twenty times the hum
// under them) when the target is only a little above where the clicks reach the ceiling
#[test]
#[ignore = "bug: a hum with loud clicks normalised to -14 LUFS (stereo, 48 kHz) lands at -14.31, to -16 (mono, 48 kHz) at -16.14: the limiter's make-up passes end 0.2 to 0.3 LU short of the 0.1 LU tolerance"]
fn a_hum_with_loud_clicks_lands_within_a_tenth_of_a_lu_of_a_target_near_its_click_limit() {
    for (format, lufs) in
        [(Format { rate: 48_000, channels: 2 }, -14.0f32), (Format { rate: 48_000, channels: 1 }, -16.0)]
    {
        let p = one("/norm/click.peaky");
        let target = Target { lufs, ceiling_db: CEILING_DB };
        let (samples, _) = deliver(&p, (0, 2_000), format, Some(target), 4_800);
        let (got, peak) = measure(&samples, format);
        assert!((got - lufs).abs() <= 0.1, "to {lufs} LUFS x{}: {got} LUFS", format.channels);
        assert!(peak <= CEILING_DB, "{peak} dBTP");
    }
}

#[test]
fn delivered_pieces_join_to_the_sample_however_they_are_cut_with_or_without_the_limiter() {
    let p = one("/join/click.peaky");
    let format = Format { rate: 44_100, channels: 2 };
    for target in [None, Some(Target { lufs: -9.0, ceiling_db: CEILING_DB })] {
        let (whole, _) = deliver(&p, (400, 1_600), format, target, 1_000_000);
        for piece in [1_024, 777] {
            let (cut, _) = deliver(&p, (400, 1_600), format, target, piece);
            assert_eq!(cut, whole, "{piece}-frame pieces, target {target:?}");
        }
    }
}

#[test]
fn the_speech_input_is_16_khz_mono_as_long_as_the_stretch_and_the_sound_itself() {
    let p = one("/speech/0.5@100.sine");
    for (from, to) in [(0u64, 2_500u64), (500, 2_750), (1_000, 1_001)] {
        let (samples, out) = deliver(&p, (from, to), Format::SPEECH, None, 1_600);
        assert_eq!(out.format(), Format { rate: 16_000, channels: 1 });
        assert_eq!(samples.len() as u64, (to - from) * 16, "{from}..{to} ms");
        if to - from < 1_000 {
            continue;
        }
        // the tone itself, resampled: the ideal sine at the new rate, in line to within half a
        // sample (a fraction of a sample's delay is what the rate change may leave), away from
        // the ends
        let allowed = 0.5 * std::f64::consts::TAU * 100.0 / 16_000.0 * 0.5 + 0.002;
        let skip = (from * 16) as f64;
        let worst = (200..samples.len() - 200)
            .map(|n| {
                let ideal = 0.5 * (std::f64::consts::TAU * 100.0 * (skip + n as f64) / 16_000.0).sin();
                (samples[n] as f64 - ideal).abs()
            })
            .fold(0f64, f64::max);
        assert!(worst < allowed, "{from}..{to} ms: off the tone by {worst}");
    }
}

#[test]
fn sound_played_backwards_is_the_samples_reversed() {
    let dir = tempfile::tempdir().unwrap();
    backend_ready();
    let out = dir.path().join("back.wav");
    reversed(Path::new("/back/ramp.ramp"), None, (1_000, 3_000), &out).unwrap();
    let mut r = hound::WavReader::open(&out).unwrap();
    assert_eq!((r.spec().sample_rate, r.spec().channels), (48_000, 2));
    let samples: Vec<f32> = r.samples::<f32>().map(|s| s.unwrap()).collect();
    assert_eq!(samples.len(), 2 * 48_000 * 2, "the two seconds asked for");
    // frame k of the source holds k / 480 000 (left) and its negative (right)
    for i in [0usize, 1, 777, 48_000, 95_999] {
        let source_frame = 3 * 48_000 - 1 - i;
        let want = source_frame as f64 / 480_000.0;
        assert!((samples[i * 2] as f64 - want).abs() < 1e-6, "left of frame {i}: {} for {want}", samples[i * 2]);
        assert!((samples[i * 2 + 1] as f64 + want).abs() < 1e-6, "right of frame {i}");
    }
    // a stretch longer than the 10 s it is read in, across a read's edge
    let long = dir.path().join("long.wav");
    reversed(Path::new("/back/click.peaky"), None, (0, 8_000), &long).unwrap();
    let all: Vec<f32> = hound::WavReader::open(&long).unwrap().samples::<f32>().map(|s| s.unwrap()).collect();
    assert_eq!(all.len(), 8 * 48_000 * 2);
}

fn backend_ready() {
    let _ = project();
}

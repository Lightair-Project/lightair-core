//! Loudness measured as BS.1770 and EBU R128 say (the platforms' meters), and the true-peak
//! limiter an export's sound goes through.

use lightair_render::loudness::{Meter, limit, limiter_tail};

const RATE: u32 = 48_000;

/// `secs` of a sine at `hz`, its peak at `dbfs`, starting at `phase` (radians), both channels.
fn sine(hz: f64, dbfs: f64, secs: f64, phase: f64) -> Vec<f32> {
    let a = 10f64.powf(dbfs / 20.0);
    (0..(secs * RATE as f64) as usize)
        .flat_map(|i| {
            let v = (a * (std::f64::consts::TAU * hz * i as f64 / RATE as f64 + phase).sin()) as f32;
            [v, v]
        })
        .collect()
}

fn measure(stereo: &[f32]) -> lightair_render::loudness::Loudness {
    let mut m = Meter::new(RATE);
    // in uneven pieces, as a mix arrives
    for piece in stereo.chunks(2 * 7_919) {
        m.push(piece);
    }
    m.loudness()
}

#[test]
fn the_calibration_tone_reads_minus_23_lufs() {
    // EBU Tech 3341's: 1 kHz at −23 dBFS in both channels
    let l = measure(&sine(1_000.0, -23.0, 20.0, 0.0));
    let i = l.integrated.unwrap();
    assert!((i + 23.0).abs() < 0.1, "integrated {i}");
    let short = l.short_term_max.unwrap();
    assert!((short + 23.0).abs() < 0.1, "short-term {short}");
}

#[test]
fn the_true_peak_is_found_between_samples() {
    // a quarter of the rate, 45° on: every sample is at 0.707 of the wave's peak
    let l = measure(&sine(RATE as f64 / 4.0, 0.0, 2.0, std::f64::consts::FRAC_PI_4));
    assert!((l.sample_peak_db + 3.01).abs() < 0.05, "sample peak {}", l.sample_peak_db);
    assert!(l.true_peak_db > -0.4 && l.true_peak_db < 0.2, "true peak {}", l.true_peak_db);
}

#[test]
fn silence_and_stretches_far_quieter_than_the_rest_are_gated_out() {
    let mut stereo = sine(1_000.0, -23.0, 10.0, 0.0);
    stereo.extend(sine(1_000.0, -45.0, 10.0, 0.0));
    stereo.extend(vec![0.0; 10 * RATE as usize * 2]);
    let i = measure(&stereo).integrated.unwrap();
    assert!((i + 23.0).abs() < 0.2, "integrated {i}: the loud third only");
}

#[test]
fn the_limiter_holds_true_peaks_under_its_ceiling_and_leaves_the_rest_turned_up() {
    // a quiet tone with a loud click every second, turned up by 20 dB
    let mut input = sine(440.0, -26.0, 3.0, 0.0);
    for click in 0..3 {
        for i in 0..96 {
            let v = 0.9 * (std::f64::consts::TAU * 3_000.0 * i as f64 / RATE as f64).sin() as f32;
            let at = (click * RATE as usize + 1_000 + i) * 2;
            input[at] += v;
            input[at + 1] += v;
        }
    }
    let frames = input.len() / 2 - limiter_tail(RATE);
    let out = limit(&input, 10.0, -1.0, RATE, 0, frames);
    let l = measure(&out);
    assert!(l.true_peak_db <= -1.0, "true peak {} dBTP", l.true_peak_db);
    // most of a second after a click, the tone is ten times as loud as it came in
    let peak = |s: &[f32], from: usize| s[from * 2..(from + 4_800) * 2].iter().fold(0f32, |m, v| m.max(v.abs()));
    let (was, now) = (peak(&input, RATE as usize * 2 - 6_000), peak(&out, RATE as usize * 2 - 6_000));
    assert!((now / was - 10.0).abs() < 0.1, "{was} became {now}");
}

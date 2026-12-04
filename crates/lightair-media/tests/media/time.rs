//! Timebase conversions: integer arithmetic, nearest tick, no drift.

use lightair_media::Timebase;

#[test]
fn rescaling_rounds_to_the_nearest_tick_and_halves_away_from_zero() {
    let halves = Timebase::per_second(2);
    let whole = Timebase::per_second(1);
    // 0.5, 1.5, 2.5 seconds' worth of ticks
    let up: Vec<i64> = [1, 3, 5].iter().map(|&t| halves.rescale(t, whole)).collect();
    let down: Vec<i64> = [-1, -3, -5].iter().map(|&t| halves.rescale(t, whole)).collect();
    assert_eq!(up, [1, 2, 3]);
    assert_eq!(down, [-1, -2, -3]);
    // a third of a second is 0.67 of a half-second tick and 1.33 for two thirds
    assert_eq!(Timebase::per_second(3).rescale(1, halves), 1);
    assert_eq!(Timebase::per_second(3).rescale(2, halves), 1);
}

#[test]
fn flooring_gives_the_tick_a_time_falls_in_even_before_zero() {
    let one_second = Timebase::per_second(1);
    assert_eq!(Timebase::MILLIS.rescale_floor(1999, one_second), 1);
    assert_eq!(Timebase::MILLIS.rescale_floor(-1, one_second), -1, "-1 ms is in the second before zero");
    assert_eq!(Timebase::MILLIS.rescale(-1, one_second), 0);
}

#[test]
fn a_frame_number_survives_the_trip_through_nanoseconds_at_ntsc_rates() {
    // 30000/1001 fps: a tick is 1001/30000 s, which no float holds exactly
    let ntsc = Timebase::new(1001, 30000);
    for n in (0..5_000_000i64).step_by(997) {
        assert_eq!(ntsc.from_ns(ntsc.to_ns(n)), n, "frame {n}");
    }
}

#[test]
fn sample_counts_survive_the_trip_through_nanoseconds_and_milliseconds_dont_drift() {
    for rate in [44100u32, 48000, 96000, 22050] {
        let tb = Timebase::per_second(rate);
        for n in (0..2_000_000i64).step_by(1013) {
            assert_eq!(tb.from_ns(tb.to_ns(n)), n, "sample {n} at {rate} Hz");
        }
    }
    // a year of 48 kHz sound is a whole number of milliseconds: no float error accumulates
    let year = 48000i64 * 86_400 * 365;
    assert_eq!(Timebase::per_second(48000).to_ms(year), 86_400 * 365 * 1000);
}

#[test]
fn huge_times_clamp_instead_of_wrapping() {
    assert_eq!(Timebase::per_second(1).rescale(i64::MAX, Timebase::NANOS), i64::MAX);
    assert_eq!(Timebase::per_second(1).rescale(i64::MIN, Timebase::NANOS), i64::MIN);
}

#[test]
fn the_same_timebase_changes_nothing_and_a_zero_part_is_taken_as_one() {
    let tb = Timebase::new(1, 90_000);
    assert_eq!(tb.rescale(123_456_789, tb), 123_456_789);
    assert_eq!(Timebase::new(0, 0), Timebase::new(1, 1));
}

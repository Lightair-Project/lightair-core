//! A guest's picture and sound played together through their sender reports.

use std::time::{Duration, Instant};

use super::*;

const SOUND: u32 = 1;
const PICTURE: u32 = 2;

/// A clock whose guest's two streams both say RTP time 0 was `ntp` on their clock.
fn clock(ntp: f64) -> Clock {
    let reports: Reports = Arc::default();
    reports.lock().insert(SOUND, Report { ntp, rtp: 0 });
    reports.lock().insert(PICTURE, Report { ntp, rtp: 0 });
    Clock::new(reports)
}

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

#[test]
fn nothing_is_timed_before_the_streams_sender_reports() {
    let c = Clock::new(Arc::default());
    let t0 = Instant::now();
    assert_eq!(c.sound(SOUND, 0, t0), None);
    assert_eq!(c.picture(PICTURE, 0, t0), None);
}

#[test]
fn a_picture_plays_with_the_sound_captured_with_it() {
    let c = clock(5_000.0);
    let t0 = Instant::now();
    // sound captured at 0.5 s on the guest's clock arrives after 40 ms; the picture captured
    // with it after 70 ms
    let sound_at = c.sound(SOUND, 24_000, t0 + ms(540)).unwrap();
    let picture_at = c.picture(PICTURE, 45_000, t0 + ms(570)).unwrap();
    let apart = if sound_at > picture_at { sound_at - picture_at } else { picture_at - sound_at };
    assert!(apart < ms(1), "picture and sound {apart:?} apart");
    // and a picture captured 100 ms later plays 100 ms later
    let next = c.picture(PICTURE, 54_000, t0 + ms(670)).unwrap();
    let gap = next - picture_at;
    assert!(gap > ms(99) && gap < ms(101), "{gap:?}");
}

#[test]
fn the_delay_covers_pictures_that_come_later_than_their_sound() {
    let c = clock(100.0);
    let t0 = Instant::now();
    // a second of the call: sound in 20 ms blocks after 30 ms, pictures 33 ms apart after 90 ms
    for i in 0..50u32 {
        c.sound(SOUND, i * 960, t0 + ms(30 + 20 * i as u64));
    }
    let mut last = None;
    for i in 0..30u32 {
        let captured = 33 * i as u64;
        let arrives = t0 + ms(captured + 90);
        let due = c.picture(PICTURE, i * 2_970, arrives).unwrap();
        last = Some((due, arrives));
    }
    // 60 ms later than the sound: the delay covers it, so a picture is due no sooner than it's here
    let (due, arrives) = last.unwrap();
    assert!(due >= arrives, "a picture due {:?} before it came", arrives - due);
    assert!(c.delay() >= ms(60) && c.delay() < ms(100), "{:?}", c.delay());
}

#[test]
fn the_delay_never_holds_the_conversation_back_more_than_its_bound() {
    let c = clock(100.0);
    let t0 = Instant::now();
    for i in 0..50u32 {
        c.sound(SOUND, i * 960, t0 + ms(30 + 20 * i as u64));
    }
    // pictures a whole second behind their sound
    for i in 0..30u32 {
        c.picture(PICTURE, i * 2_970, t0 + ms(33 * i as u64 + 1_030));
    }
    assert!(c.delay() <= MOST_DELAY, "{:?}", c.delay());
}

#[test]
fn sound_stays_continuous_across_the_rtp_clock_wrapping() {
    let reports: Reports = Arc::default();
    // the sender report taken just before RTP time wraps
    reports.lock().insert(SOUND, Report { ntp: 100.0, rtp: u32::MAX - 23_999 });
    let c = Clock::new(reports);
    let t0 = Instant::now();
    let before = c.sound(SOUND, u32::MAX - 23_999, t0 + ms(30)).unwrap();
    // one second later on the guest's clock, past the wrap
    let after = c.sound(SOUND, 24_000, t0 + ms(1_030)).unwrap();
    let gap = after - before;
    assert!(gap > ms(999) && gap < ms(1_001), "{gap:?}");
}

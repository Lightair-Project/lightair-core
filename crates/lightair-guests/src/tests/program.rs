//! Which version of the program a guest gets as their link changes, and whether their page
//! takes the picture at all.

use std::time::{Duration, Instant};

use super::*;

/// A connection as it starts: on Normal.
fn versions() -> Versions {
    Versions {
        on: ReturnQuality::Normal,
        to: None,
        ask_to: false,
        low_since: None,
        high_since: None,
        up_after: UP_AFTER,
        upped_at: None,
    }
}

/// Normal's rate times `k`: what the guest's link carries.
fn link(k: f64) -> f64 {
    ReturnQuality::Normal.kbps() as f64 * k
}

/// The link looked at every half second from `from` for `long`: the first move asked for, and
/// when. The move is made at once (as at the next keyframe).
fn watch(v: &mut Versions, kbps: f64, from: Instant, long: Duration) -> Option<(ReturnQuality, Duration)> {
    let mut t = Duration::ZERO;
    while t <= long {
        if let Some(q) = v.decide(kbps, from + t) {
            v.on = q;
            v.to = None;
            return Some((q, t));
        }
        t += Duration::from_millis(500);
    }
    None
}

#[test]
fn a_short_dip_keeps_normal_and_a_lasting_one_moves_to_small() {
    let mut v = versions();
    let t0 = Instant::now();
    // under Normal's need for less than DOWN_AFTER, then fine again
    assert_eq!(watch(&mut v, link(0.5), t0, DOWN_AFTER - Duration::from_millis(500)), None);
    assert_eq!(watch(&mut v, link(2.0), t0 + DOWN_AFTER, Duration::from_secs(1)), None);
    // under it for good: Small once it has lasted DOWN_AFTER
    let (q, after) = watch(&mut v, link(0.5), t0 + Duration::from_secs(10), Duration::from_secs(10)).unwrap();
    assert_eq!((q, after), (ReturnQuality::Small, DOWN_AFTER));
}

#[test]
fn small_goes_back_to_normal_only_with_room_to_spare() {
    let mut v = versions();
    let t0 = Instant::now();
    watch(&mut v, link(0.5), t0, Duration::from_secs(5)).unwrap();
    // just over Normal's need: not enough to go back
    let t1 = t0 + Duration::from_secs(10);
    assert_eq!(watch(&mut v, link(1.2), t1, Duration::from_secs(60)), None);
    // well over it for UP_AFTER: back to Normal
    let (q, after) = watch(&mut v, link(2.0), t1 + Duration::from_secs(61), Duration::from_secs(60)).unwrap();
    assert_eq!((q, after), (ReturnQuality::Normal, UP_AFTER));
}

#[test]
fn a_try_at_normal_that_fails_at_once_doubles_the_wait_for_the_next() {
    let mut v = versions();
    let mut t = Instant::now();
    let mut waits = Vec::new();
    for _ in 0..3 {
        // down, then up again after the wait, then the link struggles at once
        let (_, _) = watch(&mut v, link(0.5), t, Duration::from_secs(5)).unwrap();
        t += Duration::from_secs(5);
        let (_, wait) = watch(&mut v, link(2.0), t, Duration::from_secs(400)).unwrap();
        waits.push(wait);
        t += wait + Duration::from_secs(1);
    }
    assert_eq!(waits, [UP_AFTER, UP_AFTER * 2, UP_AFTER * 4]);
}

#[test]
fn a_try_at_normal_that_holds_resets_the_wait() {
    let mut v = versions();
    let mut t = Instant::now();
    // two failed tries: the wait has grown
    for _ in 0..2 {
        watch(&mut v, link(0.5), t, Duration::from_secs(5)).unwrap();
        t += Duration::from_secs(5);
        let (_, wait) = watch(&mut v, link(2.0), t, Duration::from_secs(400)).unwrap();
        t += wait + Duration::from_secs(1);
    }
    // this one holds for longer than TRY_HELD
    assert_eq!(watch(&mut v, link(2.0), t, TRY_HELD + Duration::from_secs(1)), None);
    t += TRY_HELD + Duration::from_secs(2);
    watch(&mut v, link(0.5), t, Duration::from_secs(5)).unwrap();
    t += Duration::from_secs(5);
    let (_, wait) = watch(&mut v, link(2.0), t, Duration::from_secs(400)).unwrap();
    assert_eq!(wait, UP_AFTER);
}

#[test]
fn the_wait_stops_growing_at_its_most() {
    let mut v = versions();
    let mut t = Instant::now();
    let mut wait = Duration::ZERO;
    for _ in 0..8 {
        watch(&mut v, link(0.5), t, Duration::from_secs(5)).unwrap();
        t += Duration::from_secs(5);
        wait = watch(&mut v, link(2.0), t, Duration::from_secs(600)).unwrap().1;
        t += wait + Duration::from_secs(1);
    }
    assert_eq!(wait, UP_AFTER_MOST);
}

/// An offer's SDP, its sections as given.
fn offer(sections: &str) -> String {
    format!("v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n{sections}")
}

#[test]
fn a_page_gets_the_picture_only_with_a_receive_only_h264_section() {
    let audio = "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=sendrecv\r\na=rtpmap:111 opus/48000/2\r\n";
    let camera = "m=video 9 UDP/TLS/RTP/SAVPF 102\r\na=sendonly\r\na=rtpmap:102 H264/90000\r\n";
    let program =
        "m=video 9 UDP/TLS/RTP/SAVPF 102 96\r\na=recvonly\r\na=rtpmap:96 VP8/90000\r\na=rtpmap:102 H264/90000\r\n";
    let vp8_only = "m=video 9 UDP/TLS/RTP/SAVPF 96\r\na=recvonly\r\na=rtpmap:96 VP8/90000\r\n";
    assert!(asked_for(&offer(&format!("{audio}{camera}{program}"))));
    // its camera's H.264 doesn't count: it sends, it doesn't receive
    assert!(!asked_for(&offer(&format!("{audio}{camera}"))));
    // a browser without H.264 gets no picture (its call still works)
    assert!(!asked_for(&offer(&format!("{audio}{camera}{vp8_only}"))));
}

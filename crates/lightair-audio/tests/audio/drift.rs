//! A timed input (a guest's sound, stamped with when it was captured) holds its sound at its set
//! age: a backlog beyond it goes at once rather than being played out slowly behind the picture.

use lightair_audio::clock::{DriftInput, Pulled, PushStamp};

const RATE: u32 = 48_000;
const BLOCK: usize = 480;
/// The age it holds: 100 ms.
const AGE: usize = 4_800;
/// Some moment on the system clock (ns).
const T0: u64 = 1_000_000_000_000;

fn ns(frames: usize) -> u64 {
    frames as u64 * 1_000_000_000 / RATE as u64
}

/// A timed mono input and its source's end: the ring and the stamp.
fn timed() -> (DriftInput, rtrb::Producer<f32>, std::sync::Arc<PushStamp>) {
    let (tx, rx) = rtrb::RingBuffer::new(RATE as usize * 4);
    let stamp = PushStamp::shared();
    let input = DriftInput::new(rx, Some(stamp.clone()), 1, 1.0, RATE, BLOCK, 0).timed(AGE);
    (input, tx, stamp)
}

/// Pushes frames `from..to` of the source (each frame's value is when it was captured: its
/// number), the last captured at `captured_ns`, pushed at `now_ns`.
fn push(tx: &mut rtrb::Producer<f32>, stamp: &PushStamp, from: usize, to: usize, now_ns: u64, captured_ns: u64) {
    for i in from..to {
        tx.push(i as f32).unwrap();
    }
    stamp.stamp_at(now_ns, captured_ns);
}

#[test]
fn a_backlog_beyond_a_timed_inputs_age_goes_at_once() {
    let (mut input, mut tx, stamp) = timed();
    // the call came up with 400 ms of sound piled up: it arrives at once, its last frame
    // captured just now
    let backlog = RATE as usize * 4 / 10;
    let now = T0 + ns(backlog);
    push(&mut tx, &stamp, 0, backlog, now, now);
    let mut out = vec![vec![0f32; BLOCK]];
    assert_eq!(input.pull(&mut out, BLOCK, now), Pulled::Played);
    // what plays now was captured no longer ago than its age and the slack allowed beyond it
    let age_ms = (backlog as f32 - out[0][0]) * 1000.0 / RATE as f32;
    assert!(age_ms <= 100.0 + 80.0 + 10.0, "the sound played is {age_ms} ms old");
}

#[test]
fn a_timed_input_with_a_steady_source_never_drops_its_sound() {
    // the source delivers 20 ms every 20 ms, 30 ms after capturing it; the mixer takes 10 ms
    // every 10 ms: once started, every block plays and nothing is let go
    let (mut input, mut tx, stamp) = timed();
    let mut out = vec![vec![0f32; BLOCK]];
    let mut pushed = 0;
    let mut started = false;
    let mut played = 0;
    for tick in 0..600u64 {
        let now = T0 + tick * 10_000_000;
        if tick % 2 == 0 {
            push(&mut tx, &stamp, pushed, pushed + 2 * BLOCK, now, now - 30_000_000);
            pushed += 2 * BLOCK;
        }
        match input.pull(&mut out, BLOCK, now) {
            Pulled::Played => {
                started = true;
                played += 1;
            }
            other => assert!(!started, "at {tick}: {other:?} after it had started"),
        }
    }
    assert!(played > 500, "only {played} blocks played");
    assert_eq!(input.resyncs, 0, "sound was let go");
}

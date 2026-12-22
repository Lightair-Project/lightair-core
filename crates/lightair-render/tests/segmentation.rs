//! macOS: person segmentations take turns across the process (two at once crash inside Vision).
//! Its own test program: the turn is the process's, and nothing else here may take it.

#![cfg(target_os = "macos")]

use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use lightair_render::reframe::vision::{Care, PersonSequence, person_matte, segmentation_lock, segmentation_unlock};

const SIZE: (usize, usize) = (256, 144);

/// A way to segment a picture.
type Segment = fn(&[u8]);

fn matte(picture: &[u8]) {
    person_matte(picture, SIZE.0, SIZE.1, Care::Balanced);
}

fn sequence(picture: &[u8]) {
    if let Some(mut s) = PersonSequence::new(1) {
        s.next(picture, SIZE.0, SIZE.1);
    }
}

#[test]
fn a_segmentation_waits_for_the_one_running_and_goes_on_once_its_over() {
    let ways: [(&str, Segment); 2] = [("person_matte", matte), ("PersonSequence::next", sequence)];
    for (name, segment) in ways {
        let picture = vec![128u8; SIZE.0 * SIZE.1 * 4];
        // (the first loads Vision's model; the next says how long one takes when it's its turn)
        segment(&picture);
        let started = Instant::now();
        segment(&picture);
        let takes = started.elapsed();

        segmentation_lock();
        let (done, finished) = channel();
        let other = std::thread::spawn(move || {
            segment(&picture);
            let _ = done.send(());
        });
        // many times as long as it takes: one that doesn't wait is over well before (a slow machine
        // can only make this miss that, never fail)
        let early = finished.recv_timeout(takes * 10 + Duration::from_millis(100));
        segmentation_unlock();
        assert_eq!(early, Err(RecvTimeoutError::Timeout), "{name} ran while another segmentation did");
        finished.recv_timeout(Duration::from_secs(60)).unwrap_or_else(|e| panic!("{name} never got its turn: {e}"));
        other.join().unwrap();
    }
}

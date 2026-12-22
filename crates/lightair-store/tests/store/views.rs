//! What a raw take's screens showed live (`views.bin`): kept frame by frame, read back by time, and
//! as far as it got when the take stopped abruptly.

use std::time::Duration;

use lightair_model::Id;
use lightair_store::views::{Frame, Screen, Shrunk, Views, WHOLE, Writer};

#[test]
fn a_take_cut_short_keeps_its_zooms_and_shrunk_cameras_up_to_there() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("views.bin");
    let (screen, camera) = (Id::new(), Id::new());
    let (closer, small) = ((0.25, 0.25, 0.5, 0.5), Shrunk { by: 0.6, about: (1.0, 1.0) });
    let mut w = Writer::create(&path).unwrap();
    // in at 1 s with a camera getting smaller, out again at 2 s
    for ms in (0..3_000u64).step_by(100) {
        let zoomed = (1_000..2_000).contains(&ms);
        let view = if zoomed { closer } else { WHOLE };
        let frame = Frame {
            screens: vec![Screen { object: screen, view, pointer: None }],
            shrunk: if zoomed { vec![(camera, small)] } else { Vec::new() },
            late: Vec::new(),
        };
        w.frame(Duration::from_millis(ms), &frame).unwrap();
    }
    w.flush().unwrap();

    let whole = Views::read(&path).unwrap();
    let us = |ms: u64| ms * 1_000;
    let view = |v: &Views, ms: u64| v.get(screen).unwrap().views.at(us(ms));
    assert_eq!([999, 1_000, 1_999, 2_000].map(|ms| view(&whole, ms).unwrap()), [WHOLE, closer, closer, WHOLE]);
    let shrunk = &whole.get(camera).unwrap().shrunk;
    assert_eq!((shrunk.at(us(1_500)), shrunk.at(us(2_500)).map(|s| s.by)), (Some(small), Some(1.0)));

    // the last record (the camera at its own size again) torn in its middle
    let bytes = std::fs::read(&path).unwrap();
    std::fs::write(&path, &bytes[..bytes.len() - 10]).unwrap();
    let torn = Views::read(&path).unwrap();
    assert_eq!([999, 1_500, 2_500].map(|ms| view(&torn, ms).unwrap()), [WHOLE, closer, WHOLE], "all but that one");
    assert_eq!(torn.get(camera).unwrap().shrunk.at(us(2_500)), Some(small));
}

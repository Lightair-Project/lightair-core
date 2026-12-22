//! Dragging a file out: a small card for the seconds given (20) with a made-up file behind it.
//! Drag it into a folder, a chat or a mail; how it ended is printed.

mod common;

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use lightair_platform::drag_file::{self, Picture};
use lightair_platform::input::pointer;
use lightair_platform::overlay::{Options, Overlay};

/// Stripes in two colours, half seen through towards the bottom.
fn picture() -> Picture {
    let (width, height) = (320, 180);
    let mut rgba = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        for x in 0..width {
            let colour = if (x + y) / 20 % 2 == 0 { [91, 108, 240] } else { [24, 169, 153] };
            rgba.extend(colour);
            rgba.push(255 - (y * 128 / height) as u8);
        }
    }
    Picture { width, height, rgba, scale: 2.0, grab: (80.0, 45.0) }
}

fn main() -> std::io::Result<()> {
    let seconds = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(20);
    common::begin();
    let file = std::env::temp_dir().join("Lightair drag example.txt");
    std::fs::write(&file, "Dragged out of Lightair's example.\n")?;

    let card = common::Test::new([0.36, 0.42, 0.94, 1.0]);
    let handle = card.handle();
    let Some(overlay) = Overlay::new(&handle, Options::default()) else { return Ok(()) };
    card.fill([0.36, 0.42, 0.94, 1.0]);
    let place = common::middle(240.0, 150.0);
    overlay.place(place);
    overlay.show();

    let dragging = Rc::new(Cell::new(false));
    common::run(Duration::from_secs(seconds), || {
        let (x, y) = pointer();
        // (it starts only while the button is down)
        if !dragging.get() && place.contains(x as f64, y as f64) {
            let done = dragging.clone();
            let started = drag_file::start(&handle, &file, Some(picture()), move |ended| {
                println!("{ended:?}");
                done.set(false);
            });
            dragging.set(started);
        }
        true
    });
    std::fs::remove_file(&file)
}

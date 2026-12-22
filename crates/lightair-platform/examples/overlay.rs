//! Overlays over the whole computer for the seconds given (8): the main display dimmed, menu bar
//! included, with clicks going through, and a bar that takes them. Prints the displays, the window
//! under the pointer when it changes, and what looking it up costs.

mod common;

use std::time::{Duration, Instant};

use lightair_platform::input::pointer;
use lightair_platform::overlay::{Options, Overlay, WindowFinder, displays};

fn main() {
    let seconds = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(8);
    common::begin();
    for display in displays() {
        println!("{display:?}");
    }
    let Some(main) = displays().into_iter().next() else { return };

    let shade = common::Test::new([0.02, 0.03, 0.05, 0.5]);
    let bar = common::Test::new([0.11, 0.11, 0.12, 1.0]);
    let over_shade = Overlay::new(&shade.handle(), Options { click_through: true, ..Options::default() });
    let over_bar = Overlay::new(&bar.handle(), Options { order: 1, keys: true, ..Options::default() });
    let (Some(over_shade), Some(over_bar)) = (over_shade, over_bar) else { return };
    shade.fill([0.02, 0.03, 0.05, 0.5]);
    bar.fill([0.11, 0.11, 0.12, 1.0]);
    over_shade.place(main.frame);
    over_bar.place(common::middle(640.0, 52.0));
    over_shade.show();
    over_bar.show();
    println!("left out of captures: {} and {}", over_shade.uncaptured(), over_bar.uncaptured());

    let mut finder = WindowFinder::new();
    let mut last = None;
    let (mut lookups, mut took, mut worst) = (0u32, Duration::ZERO, Duration::ZERO);
    common::run(Duration::from_secs(seconds), || {
        let (x, y) = pointer();
        let start = Instant::now();
        let found = finder.at(x as f64, y as f64);
        let cost = start.elapsed();
        (lookups, took, worst) = (lookups + 1, took + cost, worst.max(cost));
        if found != last {
            match &found {
                Some(w) => println!("under the pointer: {} \"{}\" ({:?}) {:?}", w.app, w.title, w.app_id, w.frame),
                None => println!("under the pointer: no window"),
            }
            last = found;
        }
        true
    });
    println!("{lookups} lookups: {:?} each, {worst:?} at worst", took / lookups.max(1));
}

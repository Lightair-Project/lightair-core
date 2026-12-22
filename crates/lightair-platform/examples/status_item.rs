//! The icon in each of its states, with a menu.
//!
//! - `pictures <folder>` draws every state to files (dark and light, 1x and 2x, and Windows' icon
//!   at its sizes) and puts nothing on the screen.
//! - Otherwise the icon is there for the seconds given (20): a click starts and stops a made-up
//!   recording, a right click opens the menu, what happens is printed.

mod common;

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use lightair_platform::status_item::{Event, Item, Look, Row, State, StatusItem, tray_picture};

const LOOKS: [(State, bool); 9] = [
    (State::Ready, false),
    (State::Ready, true),
    (State::Countdown(3), false),
    (State::Recording(42), false),
    (State::Recording(71), true),
    (State::Recording(3723), false),
    (State::Paused(42), false),
    (State::Paused(42), true),
    (State::Recording(41), false),
];

/// A dark and a light bar behind the icons.
const BARS: [[u8; 3]; 2] = [[29, 44, 57], [226, 232, 238]];

fn pictures(folder: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(folder)?;
    for (bar, dark) in BARS.into_iter().zip([true, false]) {
        let shade = if dark { "dark" } else { "light" };
        #[cfg(target_os = "macos")]
        for scale in [1.0, 2.0] {
            let all: Vec<_> = LOOKS
                .iter()
                .filter_map(|&(state, live)| {
                    lightair_platform::status_item::menu_bar_picture(Look { state, live }, dark, scale)
                })
                .collect();
            sheet(&folder.join(format!("mac-{shade}-{scale}x.bmp")), &all, bar)?;
        }
        for px in [16, 20, 24, 32] {
            let all: Vec<_> =
                LOOKS.iter().map(|&(state, live)| (px, px, tray_picture(Look { state, live }, !dark, px))).collect();
            sheet(&folder.join(format!("windows-{shade}-{px}.bmp")), &all, bar)?;
        }
    }
    Ok(())
}

/// Pictures side by side, four times their size.
fn sheet(path: &Path, all: &[(usize, usize, Vec<u8>)], back: [u8; 3]) -> std::io::Result<()> {
    const ZOOM: usize = 4;
    let gap = 6;
    let w: usize = gap + all.iter().map(|p| p.0 + gap).sum::<usize>();
    let h = all.iter().map(|p| p.1).max().unwrap_or(0) + 2 * gap;
    let mut out = vec![0u8; w * h * ZOOM * ZOOM * 4];
    let mut left = gap;
    for (pw, ph, pixels) in all {
        for y in 0..ph * ZOOM {
            for x in 0..pw * ZOOM {
                let from = (y / ZOOM * pw + x / ZOOM) * 4;
                let to = ((y + gap * ZOOM) * w * ZOOM + x + left * ZOOM) * 4;
                out[to..to + 4].copy_from_slice(&pixels[from..from + 4]);
            }
        }
        left += pw + gap;
    }
    common::write_bmp(path, w * ZOOM, h * ZOOM, &out, back)
}

const STOP: u32 = 1;
const PAUSE: u32 = 2;
const HIDE_ICONS: u32 = 3;
const QUIT: u32 = 4;

fn menu(state: State, hidden: bool) -> Vec<Row> {
    let shortcut = if cfg!(target_os = "macos") { "⌃⌘R" } else { "Ctrl+Alt+R" };
    let first = |title: &str| Item::new(STOP, title).shortcut(shortcut).into();
    match state {
        State::Ready => vec![
            first("New recording"),
            Item::new(0, "Last recording").enabled(false).into(),
            Row::Separator,
            Item::new(HIDE_ICONS, "Hide desktop icons").checked(hidden).into(),
            Row::Separator,
            Item::new(QUIT, "Quit").into(),
        ],
        State::Paused(_) => vec![first("Stop"), Item::new(PAUSE, "Resume").into()],
        _ => vec![first("Stop"), Item::new(PAUSE, "Pause").into()],
    }
}

fn main() -> std::io::Result<()> {
    let first = std::env::args().nth(1);
    common::begin();
    if first.as_deref() == Some("pictures") {
        let folder = std::env::args().nth(2).unwrap_or_else(|| "icon-pictures".into());
        return pictures(Path::new(&folder));
    }
    let seconds = first.and_then(|s| s.parse().ok()).unwrap_or(20);

    let events: Rc<RefCell<Vec<Event>>> = Rc::default();
    let seen = events.clone();
    let Some(icon) = StatusItem::new(move |event| seen.borrow_mut().push(event)) else {
        println!("no icon here");
        return Ok(());
    };
    let state = Cell::new(State::Ready);
    let hidden = Cell::new(false);
    let quit = Cell::new(false);
    let mut second = Instant::now();
    icon.set_menu(menu(state.get(), false));
    common::run(Duration::from_secs(seconds), || {
        let toggle = || if state.get() == State::Ready { State::Recording(0) } else { State::Ready };
        for event in events.take() {
            println!("{event:?}");
            match event {
                Event::Click { .. } | Event::Picked(STOP) => state.set(toggle()),
                Event::Picked(PAUSE) => state.set(match state.get() {
                    State::Paused(t) => State::Recording(t),
                    State::Recording(t) => State::Paused(t),
                    other => other,
                }),
                Event::Picked(HIDE_ICONS) => hidden.set(!hidden.get()),
                Event::Picked(QUIT) => quit.set(true),
                _ => {}
            }
        }
        if second.elapsed() >= Duration::from_secs(1) {
            second += Duration::from_secs(1);
            if let State::Recording(t) = state.get() {
                state.set(State::Recording(t + 1));
            }
            println!("{:?}: at {:?}, its time can be read: {}", state.get(), icon.place(), icon.shows_time());
        }
        icon.set(Look { state: state.get(), live: false });
        icon.set_menu(menu(state.get(), hidden.get()));
        !quit.get()
    });
    Ok(())
}

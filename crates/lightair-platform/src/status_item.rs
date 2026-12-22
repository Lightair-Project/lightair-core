//! Lightair's icon in the menu bar (macOS) or by the clock (Windows): the mark, the mark with a red
//! dot while live, and while recording a red pill with the time (macOS) or a red mark (Windows,
//! whose icons hold no text). A click and a right click are told apart; the right click opens a
//! menu given as plain data.
//!
//! Main thread only. The handler is called from the system's own event, outside the toolkit's
//! update, and may be called again while a menu is open: keep it short and pass the event on.
//! Drop the [`StatusItem`] before the process ends, or Windows shows a dead icon until the pointer
//! touches it.

use crate::overlay::Frame;

#[cfg(target_os = "macos")]
#[path = "status_item_mac.rs"]
mod imp;
#[cfg(windows)]
#[path = "status_item_win.rs"]
mod imp;

/// What the icon says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum State {
    /// Nothing is being recorded.
    Ready,
    /// The number before a recording starts.
    Countdown(u32),
    /// Recording, for this many seconds.
    Recording(u64),
    /// Paused, at this many seconds.
    Paused(u64),
}

/// How the icon looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Look {
    pub state: State,
    /// The show is on air: the mark with its dot red (beside the pill while recording).
    pub live: bool,
}

/// A recording's time as the icon and the small time pill show it: `0:42`, `12:05`, `1:02:03`.
pub fn time_text(seconds: u64) -> String {
    let (h, m, s) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

/// What someone did with the icon. `at` is the icon's place on the desktop.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Event {
    Click {
        at: Frame,
    },
    /// Comes before the menu opens: a menu set in the handler is the one that opens.
    RightClick {
        at: Frame,
    },
    /// A row of the menu, by its id.
    Picked(u32),
}

/// A row of the icon's menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Row {
    Item(Item),
    Separator,
}

/// A row that can be picked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// What [`Event::Picked`] carries.
    pub id: u32,
    pub title: String,
    /// The shortcut shown beside it, as the platform writes it ("⌃⌘R", "Ctrl+Alt+R"); empty for
    /// none. Only shown: the shortcut itself is the app's to listen for.
    pub shortcut: String,
    pub checked: bool,
    pub enabled: bool,
}

impl Item {
    pub fn new(id: u32, title: impl Into<String>) -> Item {
        Item { id, title: title.into(), shortcut: String::new(), checked: false, enabled: true }
    }

    pub fn shortcut(self, shortcut: impl Into<String>) -> Item {
        Item { shortcut: shortcut.into(), ..self }
    }

    pub fn checked(self, checked: bool) -> Item {
        Item { checked, ..self }
    }

    pub fn enabled(self, enabled: bool) -> Item {
        Item { enabled, ..self }
    }
}

impl From<Item> for Row {
    fn from(item: Item) -> Row {
        Row::Item(item)
    }
}

/// The icon. It's there until this is dropped.
pub struct StatusItem {
    #[cfg(any(target_os = "macos", windows))]
    imp: imp::StatusItem,
}

#[cfg(any(target_os = "macos", windows))]
impl StatusItem {
    /// Puts the icon there, showing the plain mark. `None` off the main thread or when the system
    /// won't have it.
    pub fn new(handler: impl Fn(Event) + 'static) -> Option<StatusItem> {
        imp::StatusItem::new(std::rc::Rc::new(handler)).map(|imp| StatusItem { imp })
    }

    /// Shows a look; nothing is drawn when it's the one shown.
    pub fn set(&self, look: Look) {
        self.imp.set(look)
    }

    /// What the pointer resting on it says, and a screen reader.
    pub fn set_tip(&self, tip: &str) {
        self.imp.set_tip(tip)
    }

    /// The menu a right click opens; with no rows none does.
    pub fn set_menu(&self, rows: Vec<Row>) {
        self.imp.set_menu(rows)
    }

    /// Where it is on the desktop now, when it's to be seen.
    pub fn place(&self) -> Option<Frame> {
        self.imp.place()
    }

    /// Whether someone can read the time in it now. `false` on Windows, and on a Mac whose menu bar is
    /// full (macOS 27 puts a new icon behind its overflow button then), has it under the notch or is hidden
    /// (a full-screen app): show the small time pill then.
    /// Cheap enough to ask every second; it settles a moment after the icon changes.
    pub fn shows_time(&self) -> bool {
        self.imp.shows_time()
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
impl StatusItem {
    pub fn new(_: impl Fn(Event) + 'static) -> Option<StatusItem> {
        None
    }
    pub fn set(&self, _: Look) {}
    pub fn set_tip(&self, _: &str) {}
    pub fn set_menu(&self, _: Vec<Row>) {}
    pub fn place(&self) -> Option<Frame> {
        None
    }
    pub fn shows_time(&self) -> bool {
        false
    }
}

/// The macOS icon as pixels, for looking at it outside the menu bar: straight RGBA, `scale` pixels to a
/// point, as on a dark or light menu bar.
#[cfg(target_os = "macos")]
#[doc(hidden)]
pub fn menu_bar_picture(look: Look, dark: bool, scale: f64) -> Option<(usize, usize, Vec<u8>)> {
    imp::picture(look, dark, scale)
}

/// Lightair's mark: an L of two round-ended bars and a dot, its edges on whole units so it's
/// crisp at its smallest. The origin is its top left.
#[derive(Debug, Clone, Copy)]
struct Mark {
    /// How thick the bars are, and the L's height and width.
    bar: f64,
    height: f64,
    foot: f64,
    /// The dot's middle and radius.
    dot: (f64, f64, f64),
}

impl Mark {
    /// The mark at a height, in whole units.
    fn new(height: f64) -> Mark {
        // in the logo's own units the L is 478 high and 412 wide, its bars 150 thick, the dot 206
        // across, reaching 25 past the foot
        let k = height / 478.0;
        let half = |v: f64| (v * k * 2.0).round() / 2.0;
        let radius = half(206.0) / 2.0;
        let foot = (412.0 * k).round();
        let right = foot + half(25.0);
        Mark { bar: (150.0 * k).round().max(1.0), height, foot, dot: (right - radius, radius, radius) }
    }

    fn width(&self) -> f64 {
        self.dot.0 + self.dot.2
    }
}

/// The Windows icon as straight RGBA pixels, `px` square, for a dark or light taskbar: drawn from
/// the shapes at the very size it's shown at.
#[cfg_attr(not(windows), doc(hidden))]
pub fn tray_picture(look: Look, light: bool, px: usize) -> Vec<u8> {
    const RED: [f64; 3] = [255.0, 59.0, 74.0];
    let plain = if light { [20.0, 20.0, 20.0] } else { [255.0; 3] };
    let red = if light { [211.0, 32.0, 46.0] } else { [255.0, 107.0, 118.0] };
    let recording = matches!(look.state, State::Recording(_) | State::Countdown(_));
    let ink = if recording { red } else { plain };
    let dot = if look.live { RED } else { ink };

    let size = px as f64;
    let mark = Mark::new((size * 478.0 / 580.0).round().max(1.0));
    let (left, top) = (((size - mark.width()) / 2.0).round(), ((size - mark.height) / 2.0).round());
    let r = mark.bar / 2.0;
    // how far a point is outside a round-ended bar between two points
    let bar = |x: f64, y: f64, a: (f64, f64), b: (f64, f64)| {
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let along = (((x - a.0) * dx + (y - a.1) * dy) / (dx * dx + dy * dy).max(1e-9)).clamp(0.0, 1.0);
        (x - a.0 - along * dx).hypot(y - a.1 - along * dy) - r
    };
    let base = mark.height - r;
    let mut out = Vec::with_capacity(px * px * 4);
    for row in 0..px {
        for column in 0..px {
            let (x, y) = (column as f64 + 0.5 - left, row as f64 + 0.5 - top);
            let l = bar(x, y, (r, r), (r, base)).min(bar(x, y, (r, base), (mark.foot - r, base)));
            let round = (x - mark.dot.0).hypot(y - mark.dot.1) - mark.dot.2;
            // (the two never touch, so a pixel is one's or the other's)
            let (outside, colour) = if l < round { (l, ink) } else { (round, dot) };
            let cover = (0.5 - outside).clamp(0.0, 1.0);
            out.extend(colour.map(|c| c as u8));
            out.push((cover * 255.0).round() as u8);
        }
    }
    out
}

/// Runs a handler so a panic in it never crosses the system's code that called us.
#[cfg(any(target_os = "macos", windows))]
pub(crate) fn guarded<T>(run: impl FnOnce() -> T) -> Option<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)).ok()
}

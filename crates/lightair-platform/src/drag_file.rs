//! Dragging a file out of a window into another app, with a picture of it under the pointer.
//!
//! Main thread only.

use std::path::Path;

use crate::overlay::{Handle, Window};

#[cfg(target_os = "macos")]
#[path = "drag_file_mac.rs"]
mod imp;
#[cfg(windows)]
#[path = "drag_file_win.rs"]
mod imp;

/// What's shown under the pointer.
#[derive(Debug, Clone, PartialEq)]
pub struct Picture {
    /// In pixels.
    pub width: usize,
    pub height: usize,
    /// Straight (not premultiplied) RGBA, `width * height * 4` bytes.
    pub rgba: Vec<u8>,
    /// Pixels to a point (Windows draws it pixel for pixel).
    pub scale: f64,
    /// Where the pointer holds it, in points from its top left.
    pub grab: (f64, f64),
}

/// How a drag ended.
#[derive(Debug, Clone, PartialEq)]
pub enum Ended {
    /// Something took the file.
    Dropped {
        /// Where, on the desktop.
        at: (f64, f64),
        /// The window there; `None` for the desktop, the Dock, the taskbar or a window of ours.
        window: Option<Window>,
    },
    /// Nothing took it, or Esc was pressed.
    Cancelled,
}

/// Starts dragging the file at `path` from a window, while the mouse button is down: from the
/// pointer's first move after a press. Others can only copy it, never move it away. Returns at once;
/// `ended` is called on the main thread when it's over, outside the toolkit's update.
///
/// `false` when it can't start (no such file, the button is up already, the window is gone, another
/// drag is on); `ended` is never called then.
///
/// The system keeps the button's release to itself, so the window is sent one, far outside it, just before
/// `ended`: the toolkit sees the button up and nothing is clicked.
pub fn start(window: &Handle, path: &Path, picture: Option<Picture>, ended: impl FnOnce(Ended) + 'static) -> bool {
    if !path.exists() {
        tracing::warn!("dragging a file out: it isn't there");
        return false;
    }
    let picture = picture.filter(|p| {
        let whole = p.width > 0 && p.height > 0 && p.scale > 0.0 && p.rgba.len() == p.width * p.height * 4;
        if !whole {
            tracing::warn!("dragging a file out: its picture's size doesn't match its pixels");
        }
        whole
    });
    #[cfg(any(target_os = "macos", windows))]
    {
        imp::start(&window.0, path, picture, Box::new(ended))
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = (window, picture, ended);
        false
    }
}

/// What's called when a drag is over.
#[cfg(any(target_os = "macos", windows))]
type Done = Box<dyn FnOnce(Ended)>;

/// The window a file was dropped on.
#[cfg(any(target_os = "macos", windows))]
fn dropped(x: f64, y: f64) -> Ended {
    let ours = crate::overlay::own_at(x, y);
    Ended::Dropped { at: (x, y), window: if ours { None } else { crate::overlay::WindowFinder::new().at(x, y) } }
}

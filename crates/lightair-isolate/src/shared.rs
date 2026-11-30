//! The process's models: where they're kept (the app says, once) and the realtime model loaded
//! once for every stream that wants it, freed when the last one goes.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};

use crate::{Error, Realtime, files};

static DATA_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);
static REALTIME: Mutex<Option<Weak<Realtime>>> = Mutex::new(None);

/// Look-ahead of the shared realtime model, in 10 ms frames.
pub const LOOKAHEAD: usize = 2;

/// Samples a realtime stream holds each output sample back: the analysis window (2048) and the
/// look-ahead frames (480 each). 63 ms at 48 kHz.
pub const LATENCY: usize = 2048 + 480 * LOOKAHEAD;

/// Tells this crate where Lightair's data folder is (models live in `models/voice-isolator`).
pub fn set_data_dir(dir: impl Into<PathBuf>) {
    *DATA_DIR.lock().unwrap() = Some(dir.into());
}

fn data_dir() -> Option<PathBuf> {
    DATA_DIR.lock().unwrap().clone()
}

/// Whether the realtime model is downloaded.
pub fn realtime_available() -> bool {
    data_dir().is_some_and(|d| files::REALTIME.present(&d))
}

/// Whether the offline model is downloaded.
pub fn offline_available() -> bool {
    data_dir().is_some_and(|d| files::OFFLINE.present(&d))
}

/// The realtime model, loaded on first use (a few hundred milliseconds; not on an audio thread).
pub fn realtime() -> Result<Arc<Realtime>, Error> {
    let mut slot = REALTIME.lock().unwrap();
    if let Some(m) = slot.as_ref().and_then(Weak::upgrade) {
        return Ok(m);
    }
    let dir = data_dir().ok_or_else(|| Error::Model("no data folder set".into()))?;
    if !files::REALTIME.present(&dir) {
        return Err(Error::Model("the live voice isolation model isn't downloaded".into()));
    }
    let m = Realtime::load(&files::REALTIME.path(&dir), LOOKAHEAD)?;
    *slot = Some(Arc::downgrade(&m));
    Ok(m)
}

/// The offline model, loaded for one job (it holds about 1 GB of GPU memory while it works).
pub fn offline() -> Result<crate::Offline, Error> {
    let dir = data_dir().ok_or_else(|| Error::Model("no data folder set".into()))?;
    if !files::OFFLINE.present(&dir) {
        return Err(Error::Model("the voice isolation model for recordings isn't downloaded".into()));
    }
    crate::Offline::load(&files::OFFLINE.path(&dir))
}

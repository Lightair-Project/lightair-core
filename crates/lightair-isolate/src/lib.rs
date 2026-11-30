//! Voice isolation: a 48 kHz neural network that keeps the foreground voice and removes
//! everything around it (noise, music, other voices, the room's tail), run on Lightair's own
//! Metal kernels. Two checkpoints of one network:
//!
//! - [`Realtime`]: a causal stream for live sound, 10 ms frames with 20 ms of look-ahead
//!   (63 ms of delay), each frame attending to the last 12 s.
//! - [`Offline`]: recordings, in 8 s windows seen whole.
//!
//! The weights aren't bundled: [`files`] names the downloads (pinned, with their SHA-256).
//! Apple platforms only; elsewhere loading fails with [`Error::Unsupported`].

pub mod files;
pub mod shared;

/// What an app built with this crate must carry (Apache-2.0 §4): the original's notice and the
/// licence's text. Show them wherever the app lists its third-party notices.
pub mod notice {
    /// The attribution notice (the original network's, with its training data's credits).
    pub const NOTICE: &str = include_str!("../NOTICE.md");
    /// The Apache License 2.0, in full.
    pub const LICENCE: &str = include_str!("../LICENSE-APACHE-2.0");
    /// Both, as one text.
    pub fn text() -> String {
        format!("{NOTICE}\n\n{LICENCE}")
    }
}

#[cfg(target_vendor = "apple")]
#[doc(hidden)]
pub mod bench;
#[cfg(target_vendor = "apple")]
mod dsp;
#[cfg(target_vendor = "apple")]
mod gpu;
#[cfg(target_vendor = "apple")]
mod net;
#[cfg(target_vendor = "apple")]
mod offline;
#[cfg(target_vendor = "apple")]
mod realtime;
#[cfg(target_vendor = "apple")]
mod weights;

#[cfg(target_vendor = "apple")]
pub use offline::Offline;
#[cfg(target_vendor = "apple")]
pub use realtime::{Realtime, Stream};

#[cfg(not(target_vendor = "apple"))]
mod stub;
#[cfg(not(target_vendor = "apple"))]
pub use stub::{Offline, Realtime, Stream};

/// The rate both models work at.
pub const SAMPLE_RATE: u32 = 48_000;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("voice isolation needs a Mac or iPhone GPU")]
    Unsupported,
    #[error("no Metal GPU")]
    NoGpu,
    #[error("GPU: {0}")]
    Gpu(String),
    #[error("model: {0}")]
    Model(String),
}

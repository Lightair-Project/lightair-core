//! The engine's clocks (docs/plans/audio-engine.md, "Clock"): the mixer runs on one clock (the
//! main output device's), and everything on another clock (an input device, a capture, a decoder,
//! a second output, the system clock that times the picture) meets it through a resampler whose
//! ratio follows the difference, measured, never by dropping or adding samples.
//!
//! - [`Resampler`]: windowed-sinc polyphase resampling, a ratio per block.
//! - [`DriftControl`]: a PI controller holding a buffer's fill level; [`DriftInput`] and
//!   [`DriftOutput`] put the two together for a ring in and a ring out.
//! - [`FrameClock`]: which system time each mixed frame belongs to.
//! - [`Delay`]: lines an output up with the slowest path through the effects.

mod delay;
mod drift;
mod frames;
mod resample;

pub use delay::Delay;
pub use drift::{DriftControl, DriftInput, DriftOutput, MOST_CORRECTION, Pulled, PushStamp};
pub use frames::FrameClock;
pub use resample::Resampler;

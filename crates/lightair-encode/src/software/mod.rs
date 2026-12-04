//! Encoders that run on the CPU, for machines or platforms without a hardware or system
//! encoder: H.264 through OpenH264 (the `openh264` feature) and Opus (on Windows, whose media
//! framework has no Opus encoder), VP9 (with alpha) through libvpx ([`vp9`]) and AV1 through SVT-AV1
//! ([`av1`]).

pub mod av1;
pub mod ffv1;
#[cfg(feature = "openh264")]
mod h264;
#[cfg(windows)]
mod opus;
pub mod vp9;

#[cfg(feature = "openh264")]
pub use h264::{Frame, H264Encoder};
#[cfg(windows)]
pub use opus::OpusEncoder;

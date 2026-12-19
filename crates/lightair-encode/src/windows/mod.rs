//! The platform encoders on Windows: the GPUs' hardware video encoders (NVIDIA, AMD, Intel)
//! driven through each maker's own interface (NVENC, AMF, oneVPL) or through Media Foundation,
//! fed Direct3D 11 textures (drawn into their input slots, or copied in on the GPU), and sound
//! through Media Foundation's AAC encoder (Opus in software); H.264 in software through
//! Microsoft's encoder (`SoftwareH264`) for PCs without a hardware one.

mod amf;
mod audio;
mod blit;
mod d3d;
mod mf;
mod nvenc;
mod sdk;
mod soft_h264;
mod tuning;
mod vendor;
mod video;
mod vpl;

pub use audio::{AacEncoder, AudioEncoder};
pub use blit::{Blit, video_device};
pub use mf::{EncoderInfo, Vendor};
pub use sdk::{encoder_api, set_encoder_api, vendor_encoders};
pub use soft_h264::SoftwareH264;
pub use tuning::{Backend, EncoderApi};
pub use video::{InputSlot, Options, RateControl, VideoEncoder, hardware_encoders};

pub use crate::encoder::{
    AudioSettings, EncodedAudio, EncodedVideo, Hardware, InputFormat, VideoOutput, VideoSettings, VideoSink,
};

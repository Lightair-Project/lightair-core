//! Hand-written declarations from SVT-AV1 3.1's public headers (`EbSvtAv1.h`, `EbSvtAv1Enc.h`).
//!
//! The encoder's configuration struct is large and has grown with every release, so it is held
//! as an opaque, 8-byte-aligned block of the header's size and written through the byte offsets
//! of the fields this crate sets. The library fills it with its defaults first
//! (`svt_av1_enc_init_handle`), so a field left alone keeps the library's own value. The
//! offsets and size are those of the 3.1 headers (the version `build.rs` builds), asserted
//! against each other below; `Encoder::new` refuses a library whose version string isn't 3.x.

use std::ffi::{c_char, c_void};
use std::mem::{offset_of, size_of};

/// `sizeof(EbSvtAv1EncConfiguration)` in the 3.1 headers.
pub const CONFIG_SIZE: usize = 616;

/// Offsets of the configuration fields this crate sets, and their C types' widths.
#[allow(dead_code)]
pub mod cfg {
    pub const ENC_MODE: usize = 0; // i8
    pub const INTRA_PERIOD_LENGTH: usize = 4; // i32
    pub const INTRA_REFRESH_TYPE: usize = 8; // enum, 4 bytes
    pub const HIERARCHICAL_LEVELS: usize = 12; // u32
    pub const PRED_STRUCTURE: usize = 16; // u8
    pub const SOURCE_WIDTH: usize = 20; // u32
    pub const SOURCE_HEIGHT: usize = 24; // u32
    pub const FRAME_RATE_NUMERATOR: usize = 36; // u32
    pub const FRAME_RATE_DENOMINATOR: usize = 40; // u32
    pub const ENCODER_BIT_DEPTH: usize = 44; // u32
    pub const ENCODER_COLOR_FORMAT: usize = 48; // enum, 4 bytes
    pub const PROFILE: usize = 52; // enum, 4 bytes
    pub const TIER: usize = 56; // u32
    pub const LEVEL: usize = 60; // u32
    pub const COLOR_PRIMARIES: usize = 64; // enum, 4 bytes
    pub const TRANSFER_CHARACTERISTICS: usize = 68; // enum, 4 bytes
    pub const MATRIX_COEFFICIENTS: usize = 72; // enum, 4 bytes
    pub const COLOR_RANGE: usize = 76; // enum, 4 bytes
    pub const CHROMA_SAMPLE_POSITION: usize = 108; // enum, 4 bytes
    pub const RATE_CONTROL_MODE: usize = 112; // u8
    pub const QP: usize = 116; // u32
    pub const TARGET_BIT_RATE: usize = 124; // u32
    pub const MAX_BIT_RATE: usize = 128; // u32
    pub const MAX_QP_ALLOWED: usize = 132; // u32
    pub const MIN_QP_ALLOWED: usize = 136; // u32
    pub const FILM_GRAIN_DENOISE_STRENGTH: usize = 288; // u32
    pub const SCENE_CHANGE_DETECTION: usize = 308; // u32
    pub const TILE_COLUMNS: usize = 312; // i32
    pub const TILE_ROWS: usize = 316; // i32
    pub const LOOK_AHEAD_DISTANCE: usize = 320; // u32
    pub const ENABLE_ADAPTIVE_QUANTIZATION: usize = 336; // u8
    pub const ENABLE_TF: usize = 337; // u8
    pub const TUNE: usize = 339; // u8
    pub const LEVEL_OF_PARALLELISM: usize = 364; // u32
    pub const FORCE_KEY_FRAMES: usize = 389; // bool
    pub const ENABLE_QM: usize = 394; // bool
}

// The offsets only make sense in this order and inside the block.
const _: () = {
    use cfg::*;
    assert!(ENC_MODE < INTRA_PERIOD_LENGTH && INTRA_PERIOD_LENGTH < INTRA_REFRESH_TYPE);
    assert!(PRED_STRUCTURE < SOURCE_WIDTH && SOURCE_WIDTH < SOURCE_HEIGHT && SOURCE_HEIGHT < FRAME_RATE_NUMERATOR);
    assert!(ENCODER_BIT_DEPTH < ENCODER_COLOR_FORMAT && COLOR_RANGE < CHROMA_SAMPLE_POSITION);
    assert!(CHROMA_SAMPLE_POSITION < RATE_CONTROL_MODE && MIN_QP_ALLOWED < FILM_GRAIN_DENOISE_STRENGTH);
    assert!(TILE_COLUMNS < TILE_ROWS && LOOK_AHEAD_DISTANCE < ENABLE_ADAPTIVE_QUANTIZATION);
    assert!(LEVEL_OF_PARALLELISM < FORCE_KEY_FRAMES && ENABLE_QM < CONFIG_SIZE);
    assert!(CONFIG_SIZE.is_multiple_of(8));
};

/// The configuration block, 8-byte aligned like the C struct.
#[repr(C, align(8))]
pub struct Config(pub [u8; CONFIG_SIZE]);

/// `EbBufferHeaderType`.
#[repr(C)]
pub struct BufferHeader {
    pub size: u32,
    pub p_buffer: *mut u8,
    pub n_filled_len: u32,
    pub n_alloc_len: u32,
    pub p_app_private: *mut c_void,
    pub wrapper_ptr: *mut c_void,
    pub n_tick_count: u32,
    pub dts: i64,
    pub pts: i64,
    pub temporal_layer_index: u8,
    pub qp: u32,
    pub avg_qp: u32,
    pub pic_type: u32,
    pub luma_sse: u64,
    pub cr_sse: u64,
    pub cb_sse: u64,
    pub flags: u32,
    pub luma_ssim: f64,
    pub cr_ssim: f64,
    pub cb_ssim: f64,
    pub metadata: *mut c_void,
}

const _: () = {
    assert!(size_of::<BufferHeader>() == 144);
    assert!(offset_of!(BufferHeader, p_buffer) == 8);
    assert!(offset_of!(BufferHeader, n_filled_len) == 16);
    assert!(offset_of!(BufferHeader, dts) == 48);
    assert!(offset_of!(BufferHeader, pts) == 56);
    assert!(offset_of!(BufferHeader, pic_type) == 76);
    assert!(offset_of!(BufferHeader, flags) == 104);
    assert!(offset_of!(BufferHeader, metadata) == 136);
};

/// `EbSvtIOFormat`: the picture planes an input buffer points to. Strides are in samples.
#[repr(C)]
pub struct IoFormat {
    pub luma: *mut u8,
    pub cb: *mut u8,
    pub cr: *mut u8,
    pub y_stride: u32,
    pub cr_stride: u32,
    pub cb_stride: u32,
}

const _: () = assert!(size_of::<IoFormat>() == 40);

/// `EbComponentType`.
#[repr(C)]
pub struct Component {
    pub size: u32,
    pub p_component_private: *mut c_void,
    pub p_application_private: *mut c_void,
}

pub const EB_ERROR_NONE: i32 = 0;
pub const EB_NO_ERROR_EMPTY_QUEUE: i32 = 0x8000_2033_u32 as i32;

pub const EB_BUFFERFLAG_EOS: u32 = 0x1;
pub const EB_AV1_KEY_PICTURE: u32 = 3;
pub const EB_AV1_INVALID_PICTURE: u32 = 0xFF;

#[cfg(svtav1_linked)]
unsafe extern "C" {
    pub fn svt_av1_get_version() -> *const c_char;
    pub fn svt_av1_enc_init_handle(handle: *mut *mut Component, config: *mut Config) -> i32;
    pub fn svt_av1_enc_set_parameter(handle: *mut Component, config: *mut Config) -> i32;
    pub fn svt_av1_enc_init(handle: *mut Component) -> i32;
    pub fn svt_av1_enc_stream_header(handle: *mut Component, out: *mut *mut BufferHeader) -> i32;
    pub fn svt_av1_enc_stream_header_release(header: *mut BufferHeader) -> i32;
    pub fn svt_av1_enc_send_picture(handle: *mut Component, buffer: *mut BufferHeader) -> i32;
    pub fn svt_av1_enc_get_packet(handle: *mut Component, out: *mut *mut BufferHeader, pic_send_done: u8) -> i32;
    pub fn svt_av1_enc_release_out_buffer(buffer: *mut *mut BufferHeader);
    pub fn svt_av1_enc_deinit(handle: *mut Component) -> i32;
    pub fn svt_av1_enc_deinit_handle(handle: *mut Component) -> i32;
}

/// Stand-ins for a build without the library: nothing calls them, because `Encoder::new`
/// returns `Error::Unavailable` first; they fail anyway.
#[cfg(not(svtav1_linked))]
mod absent {
    use super::*;

    const FAIL: i32 = 0x8000_1001_u32 as i32;

    pub unsafe fn svt_av1_get_version() -> *const c_char {
        std::ptr::null()
    }
    pub unsafe fn svt_av1_enc_init_handle(_: *mut *mut Component, _: *mut Config) -> i32 {
        FAIL
    }
    pub unsafe fn svt_av1_enc_set_parameter(_: *mut Component, _: *mut Config) -> i32 {
        FAIL
    }
    pub unsafe fn svt_av1_enc_init(_: *mut Component) -> i32 {
        FAIL
    }
    pub unsafe fn svt_av1_enc_stream_header(_: *mut Component, _: *mut *mut BufferHeader) -> i32 {
        FAIL
    }
    pub unsafe fn svt_av1_enc_stream_header_release(_: *mut BufferHeader) -> i32 {
        FAIL
    }
    pub unsafe fn svt_av1_enc_send_picture(_: *mut Component, _: *mut BufferHeader) -> i32 {
        FAIL
    }
    pub unsafe fn svt_av1_enc_get_packet(_: *mut Component, _: *mut *mut BufferHeader, _: u8) -> i32 {
        FAIL
    }
    pub unsafe fn svt_av1_enc_release_out_buffer(_: *mut *mut BufferHeader) {}
    pub unsafe fn svt_av1_enc_deinit(_: *mut Component) -> i32 {
        FAIL
    }
    pub unsafe fn svt_av1_enc_deinit_handle(_: *mut Component) -> i32 {
        FAIL
    }
}

#[cfg(not(svtav1_linked))]
pub use absent::*;

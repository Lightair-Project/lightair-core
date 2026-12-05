//! The parts of libvpx's C interface this crate uses, declared by hand from its public headers
//! (`vpx_codec.h`, `vpx_encoder.h`, `vpx_decoder.h`, `vp8cx.h`, `vp8dx.h`, `vpx_image.h`).
//!
//! Only the leading fields of the encoder's configuration are named: they have kept their
//! offsets across the 1.x releases, and the rest of the struct is opaque padding that
//! `vpx_codec_enc_config_default` fills in. When libvpx isn't linked the same functions exist
//! here and fail, so the safe layer has one code path.

#![allow(non_camel_case_types, dead_code)]

use std::ffi::{c_char, c_int, c_long, c_uint, c_ulong, c_void};

pub type Iface = *const c_void;
pub type Iter = *const c_void;

/// `vpx_codec_ctx_t` (56 bytes in 1.15): opaque, aligned to a pointer.
#[repr(C)]
pub struct Ctx {
    _opaque: [u64; 16],
}

impl Ctx {
    pub fn zeroed() -> Ctx {
        Ctx { _opaque: [0; 16] }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct FixedBuf {
    pub buf: *mut c_void,
    pub sz: usize,
}

/// The leading fields of `vpx_codec_enc_cfg_t`, then padding past the real struct's end.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct EncCfg {
    pub g_usage: c_uint,
    pub g_threads: c_uint,
    pub g_profile: c_uint,
    pub g_w: c_uint,
    pub g_h: c_uint,
    pub g_bit_depth: c_uint,
    pub g_input_bit_depth: c_uint,
    pub g_timebase_num: c_int,
    pub g_timebase_den: c_int,
    pub g_error_resilient: c_uint,
    pub g_pass: c_int,
    pub g_lag_in_frames: c_uint,
    pub rc_dropframe_thresh: c_uint,
    pub rc_resize_allowed: c_uint,
    pub rc_scaled_width: c_uint,
    pub rc_scaled_height: c_uint,
    pub rc_resize_up_thresh: c_uint,
    pub rc_resize_down_thresh: c_uint,
    pub rc_end_usage: c_int,
    pub rc_twopass_stats_in: FixedBuf,
    pub rc_firstpass_mb_stats_in: FixedBuf,
    pub rc_target_bitrate: c_uint,
    pub rc_min_quantizer: c_uint,
    pub rc_max_quantizer: c_uint,
    pub rc_undershoot_pct: c_uint,
    pub rc_overshoot_pct: c_uint,
    pub rc_buf_sz: c_uint,
    pub rc_buf_initial_sz: c_uint,
    pub rc_buf_optimal_sz: c_uint,
    pub rc_2pass_vbr_bias_pct: c_uint,
    pub rc_2pass_vbr_minsection_pct: c_uint,
    pub rc_2pass_vbr_maxsection_pct: c_uint,
    pub rc_2pass_vbr_corpus_complexity: c_uint,
    pub kf_mode: c_int,
    pub kf_min_dist: c_uint,
    pub kf_max_dist: c_uint,
    _rest: [u64; 128],
}

const _: () = {
    use std::mem::offset_of;
    assert!(offset_of!(EncCfg, g_bit_depth) == 20);
    assert!(offset_of!(EncCfg, g_timebase_num) == 28);
    assert!(offset_of!(EncCfg, g_pass) == 40);
    assert!(offset_of!(EncCfg, g_lag_in_frames) == 44);
    assert!(offset_of!(EncCfg, rc_end_usage) == 72);
    assert!(offset_of!(EncCfg, rc_twopass_stats_in) == 80);
    assert!(offset_of!(EncCfg, rc_target_bitrate) == 112);
    assert!(offset_of!(EncCfg, rc_2pass_vbr_bias_pct) == 144);
    assert!(offset_of!(EncCfg, kf_mode) == 160);
    assert!(offset_of!(EncCfg, kf_max_dist) == 168);
    assert!(size_of::<EncCfg>() >= 504);
    // the same on 64-bit Windows, macOS and Linux (only `long` differs: the flags, durations and
    // deadlines in the function signatures below use `c_long`/`c_ulong` for that)
    assert!(size_of::<Ctx>() >= 56);
};

impl EncCfg {
    pub fn zeroed() -> EncCfg {
        // SAFETY: plain integers and null pointers
        unsafe { std::mem::zeroed() }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct DecCfg {
    pub threads: c_uint,
    pub w: c_uint,
    pub h: c_uint,
}

/// `vpx_image_t`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Image {
    pub fmt: c_int,
    pub cs: c_int,
    pub range: c_int,
    pub w: c_uint,
    pub h: c_uint,
    pub bit_depth: c_uint,
    pub d_w: c_uint,
    pub d_h: c_uint,
    pub r_w: c_uint,
    pub r_h: c_uint,
    pub x_chroma_shift: c_uint,
    pub y_chroma_shift: c_uint,
    pub planes: [*mut u8; 4],
    pub stride: [c_int; 4],
    pub bps: c_int,
    pub user_priv: *mut c_void,
    pub img_data: *mut u8,
    pub img_data_owner: c_int,
    pub self_allocd: c_int,
    pub fb_priv: *mut c_void,
}

const _: () = {
    use std::mem::offset_of;
    assert!(offset_of!(Image, planes) == 48);
    assert!(offset_of!(Image, stride) == 80);
    assert!(offset_of!(Image, bps) == 96);
    assert!(size_of::<Image>() == 136);
};

impl Image {
    pub fn zeroed() -> Image {
        // SAFETY: plain integers and null pointers
        unsafe { std::mem::zeroed() }
    }
}

/// `vpx_codec_frame_buffer_t`: a buffer the decoder writes a picture into.
#[repr(C)]
pub struct FrameBuffer {
    pub data: *mut u8,
    pub size: usize,
    pub priv_: *mut c_void,
}

const _: () = {
    use std::mem::offset_of;
    // pointers and `size_t` are 8 bytes on both 64-bit targets (macOS and Windows), so the
    // layout is the same: data 0, size 8, priv 16
    assert!(size_of::<usize>() == 8);
    assert!(offset_of!(FrameBuffer, data) == 0);
    assert!(offset_of!(FrameBuffer, size) == 8);
    assert!(offset_of!(FrameBuffer, priv_) == 16);
    assert!(size_of::<FrameBuffer>() == 24);
};

/// `vpx_get_frame_buffer_cb_fn_t`.
pub type GetFrameBuffer = unsafe extern "C" fn(priv_: *mut c_void, min_size: usize, fb: *mut FrameBuffer) -> c_int;
/// `vpx_release_frame_buffer_cb_fn_t`.
pub type ReleaseFrameBuffer = unsafe extern "C" fn(priv_: *mut c_void, fb: *mut FrameBuffer) -> c_int;

/// The start of `vpx_codec_cx_pkt_t`: the kind, then (for frame and statistics packets) the
/// buffer, its size, and for frames the time, duration and flags.
#[repr(C)]
pub struct CxPkt {
    pub kind: c_int,
    pub buf: *mut c_void,
    pub sz: usize,
    pub pts: i64,
    pub duration: c_ulong,
    pub flags: u32,
}

const _: () = {
    use std::mem::offset_of;
    assert!(offset_of!(CxPkt, buf) == 8);
    assert!(offset_of!(CxPkt, pts) == 24);
    assert!(offset_of!(CxPkt, duration) == 32);
    // `unsigned long` is 4 bytes on 64-bit Windows (LLP64) and 8 elsewhere (LP64), which moves
    // the flags: offsets from the headers compiled for each target
    #[cfg(windows)]
    {
        assert!(size_of::<c_ulong>() == 4 && size_of::<c_long>() == 4);
        assert!(offset_of!(CxPkt, flags) == 36);
    }
    #[cfg(not(windows))]
    {
        assert!(size_of::<c_ulong>() == 8 && size_of::<c_long>() == 8);
        assert!(offset_of!(CxPkt, flags) == 40);
    }
    assert!(offset_of!(CxPkt, flags) == 32 + size_of::<c_ulong>());
};

pub const CX_FRAME_PKT: c_int = 0;
pub const CX_STATS_PKT: c_int = 1;

pub const FRAME_IS_KEY: u32 = 0x1;
pub const FRAME_IS_INVISIBLE: u32 = 0x4;

pub const EFLAG_FORCE_KF: c_long = 1;

pub const IMG_FMT_PLANAR: c_int = 0x100;
pub const IMG_FMT_HIGHBITDEPTH: c_int = 0x800;
pub const IMG_FMT_I420: c_int = IMG_FMT_PLANAR | 2;
pub const IMG_FMT_I422: c_int = IMG_FMT_PLANAR | 5;
pub const IMG_FMT_I444: c_int = IMG_FMT_PLANAR | 6;
pub const IMG_FMT_I440: c_int = IMG_FMT_PLANAR | 7;

pub const CODEC_USE_HIGHBITDEPTH: c_long = 0x40000;

// control ids (vp8cx.h)
pub const VP8E_SET_CPUUSED: c_int = 13;
pub const VP8E_SET_ENABLEAUTOALTREF: c_int = 14;
pub const VP8E_SET_STATIC_THRESHOLD: c_int = 17;
pub const VP8E_SET_ARNR_MAXFRAMES: c_int = 21;
pub const VP8E_SET_ARNR_STRENGTH: c_int = 22;
pub const VP8E_SET_CQ_LEVEL: c_int = 25;
pub const VP8E_SET_MAX_INTRA_BITRATE_PCT: c_int = 26;
pub const VP9E_SET_TILE_COLUMNS: c_int = 33;
pub const VP9E_SET_TILE_ROWS: c_int = 34;
pub const VP9E_SET_FRAME_PARALLEL_DECODING: c_int = 35;
pub const VP9E_SET_AQ_MODE: c_int = 36;
pub const VP9E_SET_NOISE_SENSITIVITY: c_int = 38;
pub const VP9E_SET_TUNE_CONTENT: c_int = 43;
pub const VP9E_SET_COLOR_SPACE: c_int = 46;
pub const VP9E_SET_COLOR_RANGE: c_int = 51;
pub const VP9E_SET_ROW_MT: c_int = 55;

#[cfg(vpx_linked)]
unsafe extern "C" {
    pub fn vpx_codec_vp8_dx() -> Iface;
    pub fn vpx_codec_vp9_dx() -> Iface;
    pub fn vpx_codec_vp8_cx() -> Iface;
    pub fn vpx_codec_vp9_cx() -> Iface;
    pub fn vpx_codec_dec_init_ver(ctx: *mut Ctx, iface: Iface, cfg: *const DecCfg, flags: c_long, ver: c_int) -> c_int;
    pub fn vpx_codec_decode(
        ctx: *mut Ctx,
        data: *const u8,
        data_sz: c_uint,
        user_priv: *mut c_void,
        deadline: c_long,
    ) -> c_int;
    pub fn vpx_codec_get_frame(ctx: *mut Ctx, iter: *mut Iter) -> *mut Image;
    pub fn vpx_codec_set_frame_buffer_functions(
        ctx: *mut Ctx,
        get: GetFrameBuffer,
        release: ReleaseFrameBuffer,
        priv_: *mut c_void,
    ) -> c_int;
    pub fn vpx_codec_enc_config_default(iface: Iface, cfg: *mut EncCfg, usage: c_uint) -> c_int;
    pub fn vpx_codec_enc_init_ver(ctx: *mut Ctx, iface: Iface, cfg: *const EncCfg, flags: c_long, ver: c_int) -> c_int;
    pub fn vpx_codec_enc_config_set(ctx: *mut Ctx, cfg: *const EncCfg) -> c_int;
    pub fn vpx_codec_encode(
        ctx: *mut Ctx,
        img: *const Image,
        pts: i64,
        duration: c_ulong,
        flags: c_long,
        deadline: c_ulong,
    ) -> c_int;
    pub fn vpx_codec_get_cx_data(ctx: *mut Ctx, iter: *mut Iter) -> *const CxPkt;
    pub fn vpx_codec_control_(ctx: *mut Ctx, ctrl_id: c_int, ...) -> c_int;
    pub fn vpx_codec_destroy(ctx: *mut Ctx) -> c_int;
    pub fn vpx_codec_error(ctx: *mut Ctx) -> *const c_char;
    pub fn vpx_codec_error_detail(ctx: *mut Ctx) -> *const c_char;
}

#[cfg(not(vpx_linked))]
mod absent {
    use super::*;

    const FAIL: c_int = 1;

    pub unsafe fn vpx_codec_vp8_dx() -> Iface {
        std::ptr::null()
    }
    pub unsafe fn vpx_codec_vp9_dx() -> Iface {
        std::ptr::null()
    }
    pub unsafe fn vpx_codec_vp8_cx() -> Iface {
        std::ptr::null()
    }
    pub unsafe fn vpx_codec_vp9_cx() -> Iface {
        std::ptr::null()
    }
    pub unsafe fn vpx_codec_dec_init_ver(_: *mut Ctx, _: Iface, _: *const DecCfg, _: c_long, _: c_int) -> c_int {
        FAIL
    }
    pub unsafe fn vpx_codec_decode(_: *mut Ctx, _: *const u8, _: c_uint, _: *mut c_void, _: c_long) -> c_int {
        FAIL
    }
    pub unsafe fn vpx_codec_get_frame(_: *mut Ctx, _: *mut Iter) -> *mut Image {
        std::ptr::null_mut()
    }
    pub unsafe fn vpx_codec_set_frame_buffer_functions(
        _: *mut Ctx,
        _: GetFrameBuffer,
        _: ReleaseFrameBuffer,
        _: *mut c_void,
    ) -> c_int {
        FAIL
    }
    pub unsafe fn vpx_codec_enc_config_default(_: Iface, _: *mut EncCfg, _: c_uint) -> c_int {
        FAIL
    }
    pub unsafe fn vpx_codec_enc_init_ver(_: *mut Ctx, _: Iface, _: *const EncCfg, _: c_long, _: c_int) -> c_int {
        FAIL
    }
    pub unsafe fn vpx_codec_enc_config_set(_: *mut Ctx, _: *const EncCfg) -> c_int {
        FAIL
    }
    pub unsafe fn vpx_codec_encode(_: *mut Ctx, _: *const Image, _: i64, _: c_ulong, _: c_long, _: c_ulong) -> c_int {
        FAIL
    }
    pub unsafe fn vpx_codec_get_cx_data(_: *mut Ctx, _: *mut Iter) -> *const CxPkt {
        std::ptr::null()
    }
    pub unsafe fn vpx_codec_control_(_: *mut Ctx, _: c_int, _: c_int) -> c_int {
        FAIL
    }
    pub unsafe fn vpx_codec_destroy(_: *mut Ctx) -> c_int {
        FAIL
    }
    pub unsafe fn vpx_codec_error(_: *mut Ctx) -> *const c_char {
        std::ptr::null()
    }
    pub unsafe fn vpx_codec_error_detail(_: *mut Ctx) -> *const c_char {
        std::ptr::null()
    }
}

#[cfg(not(vpx_linked))]
pub use absent::*;

//! Safe bindings to libvpx (BSD-3-Clause), the one C library in Lightair's media stack
//! (decision D1): VP8 and VP9 decoding, VP9 encoding, 8 and 10-bit.
//!
//! - [`Decoder`]: packets in, [`Picture`]s out (planar YCbCr, 8 or 16-bit samples).
//! - [`Encoder`]: [`Input`] pictures in, [`Packet`]s out, with the settings of
//!   [`EncoderConfig`] (good-quality speed presets, constant quality or bitrate, row
//!   multithreading, tile columns, look-ahead and alt-ref frames, two passes).
//! - VP9 with alpha is two VP9 streams (WebM carries the second one in each block's
//!   `BlockAdditional` with id 1; its luma plane is the alpha channel). Each stream is one
//!   [`Encoder`] or [`Decoder`]; combining them is the caller's.
//!
//! [`AVAILABLE`] says whether libvpx was linked (see `build.rs`); when it wasn't, every
//! constructor returns [`Error::Unavailable`].

use std::collections::VecDeque;
use std::ffi::c_void;
use std::ffi::{CStr, c_int, c_long, c_ulong};
use std::sync::{Arc, Mutex, OnceLock};

mod sys;

/// Whether libvpx is linked into this build.
pub const AVAILABLE: bool = cfg!(vpx_linked);

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// This build has no libvpx (`AVAILABLE` is false).
    #[error("libvpx isn't available in this build")]
    Unavailable,
    /// libvpx refused or failed.
    #[error("libvpx: {what}: {message}")]
    Codec { what: &'static str, code: i32, message: String },
    /// A picture or setting that can't be passed on.
    #[error("{0}")]
    Invalid(&'static str),
}

/// Which codec a [`Decoder`] reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    Vp8,
    Vp9,
}

fn codec_error(ctx: *mut sys::Ctx, what: &'static str, code: c_int) -> Error {
    // SAFETY: libvpx returns NUL-terminated strings owned by the context (or null)
    let message = unsafe {
        let p = sys::vpx_codec_error_detail(ctx);
        let p = if p.is_null() { sys::vpx_codec_error(ctx) } else { p };
        if p.is_null() { String::new() } else { CStr::from_ptr(p).to_string_lossy().into_owned() }
    };
    Error::Codec { what, code, message }
}

/// The ABI version this libvpx's `*_init_ver` functions accept. It is the sum of several
/// header constants that change between releases, and the functions check it for equality
/// before doing anything else, so the matching one is found by trying.
fn abi_version(encoder: bool) -> Result<c_int> {
    static ENC: OnceLock<Option<c_int>> = OnceLock::new();
    static DEC: OnceLock<Option<c_int>> = OnceLock::new();
    const ABI_MISMATCH: c_int = 3;
    let probe = || -> Option<c_int> {
        // SAFETY: the init functions return at once on a version mismatch; a context that
        // initialised is destroyed again
        unsafe {
            for ver in 1..96 {
                let mut ctx = sys::Ctx::zeroed();
                let code = if encoder {
                    let iface = sys::vpx_codec_vp9_cx();
                    let mut cfg = sys::EncCfg::zeroed();
                    if iface.is_null() || sys::vpx_codec_enc_config_default(iface, &mut cfg, 0) != 0 {
                        return None;
                    }
                    cfg.g_w = 64;
                    cfg.g_h = 64;
                    sys::vpx_codec_enc_init_ver(&mut ctx, iface, &cfg, 0, ver)
                } else {
                    let iface = sys::vpx_codec_vp9_dx();
                    if iface.is_null() {
                        return None;
                    }
                    sys::vpx_codec_dec_init_ver(&mut ctx, iface, &sys::DecCfg::default(), 0, ver)
                };
                if code == 0 {
                    sys::vpx_codec_destroy(&mut ctx);
                    return Some(ver);
                }
                if code != ABI_MISMATCH {
                    return None;
                }
            }
            None
        }
    };
    let cell = if encoder { &ENC } else { &DEC };
    cell.get_or_init(probe).ok_or(if AVAILABLE {
        Error::Invalid("no ABI version of libvpx matched")
    } else {
        Error::Unavailable
    })
}

// ---------------------------------------------------------------------------------------------
// Decoding

/// What decoding needs.
#[derive(Debug, Clone, Copy)]
pub struct DecoderConfig {
    pub codec: Codec,
    /// Worker threads (0 or 1: the caller's thread only).
    pub threads: u32,
}

impl DecoderConfig {
    pub fn new(codec: Codec) -> DecoderConfig {
        DecoderConfig { codec, threads: threads_default() }
    }
}

fn threads_default() -> u32 {
    std::thread::available_parallelism().map_or(1, |n| n.get().min(16)) as u32
}

pub struct Decoder {
    ctx: Box<sys::Ctx>,
    iter: sys::Iter,
    /// The buffers libvpx decodes into (VP9; `None` for VP8, which allocates its own).
    frames: Option<Arc<FramePool>>,
}

// SAFETY: a libvpx context is used from one thread at a time, which `&mut self` guarantees
unsafe impl Send for Decoder {}

impl Decoder {
    pub fn new(config: DecoderConfig) -> Result<Decoder> {
        let ver = abi_version(false)?;
        let mut ctx = Box::new(sys::Ctx::zeroed());
        // SAFETY: the interface functions return static tables
        let iface = unsafe {
            match config.codec {
                Codec::Vp8 => sys::vpx_codec_vp8_dx(),
                Codec::Vp9 => sys::vpx_codec_vp9_dx(),
            }
        };
        if iface.is_null() {
            return Err(Error::Unavailable);
        }
        let cfg = sys::DecCfg { threads: config.threads.max(1), w: 0, h: 0 };
        // SAFETY: valid context, interface and configuration
        let code = unsafe { sys::vpx_codec_dec_init_ver(&mut *ctx, iface, &cfg, 0, ver) };
        if code != 0 {
            return Err(codec_error(&mut *ctx, "decoder init", code));
        }
        // VP9 decodes into buffers of ours, so that a picture's planes can outlive the next
        // decode without being copied out. (VP8 refuses; it keeps its own.)
        let frames = (config.codec == Codec::Vp9).then(|| Arc::new(FramePool::default()));
        let frames = frames.filter(|pool| {
            // SAFETY: the pool outlives the context: `Decoder` destroys the context first and
            // drops its `Arc` after, and the callbacks only touch the pool through this pointer
            let code = unsafe {
                sys::vpx_codec_set_frame_buffer_functions(
                    &mut *ctx,
                    get_frame_buffer,
                    release_frame_buffer,
                    Arc::as_ptr(pool) as *mut c_void,
                )
            };
            code == 0
        });
        Ok(Decoder { ctx, iter: std::ptr::null(), frames })
    }

    /// Decodes one packet (a VP9 superframe is one packet). Pictures it produced are then
    /// available from [`Decoder::next_picture`]; pictures from earlier packets that weren't
    /// taken are dropped.
    pub fn decode(&mut self, data: &[u8]) -> Result<()> {
        self.iter = std::ptr::null();
        let size = u32::try_from(data.len()).map_err(|_| Error::Invalid("a packet over 4 GiB"))?;
        // SAFETY: `data` is valid for `size` bytes for the call's length
        let code = unsafe { sys::vpx_codec_decode(&mut *self.ctx, data.as_ptr(), size, std::ptr::null_mut(), 0) };
        if code != 0 {
            return Err(codec_error(&mut *self.ctx, "decode", code));
        }
        Ok(())
    }

    /// The next picture the last [`Decoder::decode`] made, borrowed until the next call.
    pub fn next_picture(&mut self) -> Option<Picture<'_>> {
        // SAFETY: libvpx's image stays valid until the next decode or destroy, which need
        // `&mut self`, and the borrow of `self` lasts as long as the picture
        let img = unsafe { sys::vpx_codec_get_frame(&mut *self.ctx, &mut self.iter) };
        if img.is_null() {
            return None;
        }
        // SAFETY: non-null, valid per the above
        let img = unsafe { &*img };
        let slot = self.frames.as_ref().and_then(|pool| pool.slot_of(img.planes[0]).map(|slot| (pool, slot)));
        Some(Picture { img, slot })
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: initialised in `new`
        unsafe { sys::vpx_codec_destroy(&mut *self.ctx) };
        if let Some(pool) = &self.frames {
            // whatever libvpx still referenced is let go with it; planes kept by the caller
            // keep their buffers until they drop
            pool.release_all();
        }
    }
}

/// A decoded picture: planar Y, Cb, Cr, borrowed from the decoder.
pub struct Picture<'a> {
    img: &'a sys::Image,
    /// The pool and the buffer in it the picture is in.
    slot: Option<(&'a Arc<FramePool>, usize)>,
}

impl Picture<'_> {
    /// The displayed size.
    pub fn width(&self) -> u32 {
        self.img.d_w
    }

    pub fn height(&self) -> u32 {
        self.img.d_h
    }

    /// Bits per sample: 8, 10 or 12.
    pub fn bit_depth(&self) -> u8 {
        self.img.bit_depth as u8
    }

    /// Bytes per sample in memory: 1, or 2 (little-endian, in the low bits) for the
    /// high-bit-depth layout.
    pub fn sample_bytes(&self) -> usize {
        if self.img.fmt & sys::IMG_FMT_HIGHBITDEPTH != 0 { 2 } else { 1 }
    }

    /// log2 of the chroma planes' horizontal and vertical subsampling: (1, 1) is 4:2:0.
    pub fn chroma_shift(&self) -> (u8, u8) {
        (self.img.x_chroma_shift as u8, self.img.y_chroma_shift as u8)
    }

    /// The stream's colour space as libvpx names it: 1 BT.601, 2 BT.709, 3 SMPTE 170M,
    /// 4 SMPTE 240M, 5 BT.2020, 7 sRGB, 0 unknown.
    pub fn colour_space(&self) -> u8 {
        self.img.cs as u8
    }

    pub fn full_range(&self) -> bool {
        self.img.range == 1
    }

    /// Plane `index` (0 Y, 1 Cb, 2 Cr): its rows (the last one without padding) and the stride
    /// in bytes.
    pub fn plane(&self, index: usize) -> (&[u8], usize) {
        assert!(index < 3);
        let (sx, sy) = if index == 0 { (0, 0) } else { self.chroma_shift() };
        let cols = (self.width() as usize).div_ceil(1 << sx);
        let rows = (self.height() as usize).div_ceil(1 << sy);
        let stride = self.img.stride[index] as usize;
        let row_bytes = cols * self.sample_bytes();
        let len = stride * (rows - 1) + row_bytes;
        // SAFETY: libvpx's image holds `rows` rows of `stride` bytes at this plane's pointer
        (unsafe { std::slice::from_raw_parts(self.img.planes[index], len) }, stride)
    }

    /// Plane `index` as [`Picture::plane`] describes it, kept alive past the decoder's next
    /// call without a copy: the decoder's buffer stays out of use until the returned plane (and
    /// any other of this picture's) is dropped. `None` when this decoder's buffers aren't its own
    /// to lend (VP8); copy the plane then.
    pub fn retain_plane(&self, index: usize) -> Option<RetainedPlane> {
        let (pool, slot) = self.slot?;
        let (data, _) = self.plane(index);
        let (ptr, len) = (data.as_ptr(), data.len());
        if !pool.hold(slot, ptr, len) {
            return None;
        }
        Some(RetainedPlane { pool: pool.clone(), slot, ptr, len })
    }
}

/// A plane of a picture still in the decoder's own buffer, which it keeps from being written
/// again while this lives (see [`Picture::retain_plane`]).
pub struct RetainedPlane {
    pool: Arc<FramePool>,
    slot: usize,
    ptr: *const u8,
    len: usize,
}

// SAFETY: the bytes are only read, and nothing writes the buffer while it's held
unsafe impl Send for RetainedPlane {}
unsafe impl Sync for RetainedPlane {}

impl AsRef<[u8]> for RetainedPlane {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: `ptr..ptr+len` is inside the buffer of `slot`, which the pool neither frees nor
        // hands to libvpx again while this holds it
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl Drop for RetainedPlane {
    fn drop(&mut self) {
        self.pool.unhold(self.slot);
    }
}

// ---------------------------------------------------------------------------------------------
// Frame buffers

/// How many buffers that nothing uses are kept for the next pictures (a steady stream needs one
/// or two; more would only sit there).
const IDLE_KEPT: usize = 1;

/// The buffers libvpx decodes VP9 pictures into (its external frame buffer interface). A buffer
/// is in use while libvpx references it (as the picture it is making, or as a reference for the
/// next ones) or while a [`RetainedPlane`] borrows it; it is written again only when neither.
#[derive(Default)]
struct FramePool {
    slots: Mutex<Vec<Option<Slot>>>,
}

struct Slot {
    data: Box<[u8]>,
    /// libvpx has been given it and hasn't released it.
    decoder: bool,
    /// Planes borrowed from it.
    holds: usize,
}

impl Slot {
    fn idle(&self) -> bool {
        !self.decoder && self.holds == 0
    }
}

impl FramePool {
    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Option<Slot>>> {
        self.slots.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A buffer of at least `min` bytes for libvpx: an idle one that fits (the smallest), else a
    /// new one (zeroed, as libvpx's contract asks; an idle one is handed on as it is, which is
    /// also what libvpx's own buffer list does). Returns its index, address and size.
    fn take(&self, min: usize) -> (usize, *mut u8, usize) {
        let mut slots = self.lock();
        let best = slots
            .iter()
            .enumerate()
            .filter_map(|(i, s)| s.as_ref().filter(|s| s.idle() && s.data.len() >= min).map(|s| (i, s.data.len())))
            .min_by_key(|&(_, len)| len);
        let index = match best {
            Some((i, _)) => i,
            None => {
                // too small ones are no use (the picture size changed): freed for the new one
                let slot = Slot { data: vec![0u8; min].into_boxed_slice(), decoder: false, holds: 0 };
                for s in slots.iter_mut() {
                    if s.as_ref().is_some_and(|s| s.idle() && s.data.len() < min) {
                        *s = None;
                    }
                }
                match slots.iter().position(Option::is_none) {
                    Some(i) => {
                        slots[i] = Some(slot);
                        i
                    }
                    None => {
                        slots.push(Some(slot));
                        slots.len() - 1
                    }
                }
            }
        };
        let slot = slots[index].as_mut().expect("just chosen");
        slot.decoder = true;
        (index, slot.data.as_mut_ptr(), slot.data.len())
    }

    /// Frees buffers beyond what's worth keeping idle.
    fn trim(slots: &mut [Option<Slot>]) {
        let mut idle = 0;
        for s in slots.iter_mut() {
            if s.as_ref().is_some_and(Slot::idle) {
                idle += 1;
                if idle > IDLE_KEPT {
                    *s = None;
                }
            }
        }
    }

    fn release(&self, index: usize) {
        let mut slots = self.lock();
        if let Some(Some(s)) = slots.get_mut(index) {
            s.decoder = false;
        }
        Self::trim(&mut slots);
    }

    fn release_all(&self) {
        let mut slots = self.lock();
        for s in slots.iter_mut().flatten() {
            s.decoder = false;
        }
        Self::trim(&mut slots);
    }

    /// The buffer `ptr` lies in.
    fn slot_of(&self, ptr: *const u8) -> Option<usize> {
        let slots = self.lock();
        let p = ptr as usize;
        slots.iter().position(|s| {
            s.as_ref().is_some_and(|s| {
                let start = s.data.as_ptr() as usize;
                p >= start && p < start + s.data.len()
            })
        })
    }

    /// Takes a hold on `slot` for `ptr..ptr+len`, which must lie inside it.
    fn hold(&self, slot: usize, ptr: *const u8, len: usize) -> bool {
        let mut slots = self.lock();
        let Some(Some(s)) = slots.get_mut(slot) else { return false };
        let start = s.data.as_ptr() as usize;
        let (p, end) = (ptr as usize, ptr as usize + len);
        if p < start || end > start + s.data.len() {
            return false;
        }
        s.holds += 1;
        true
    }

    fn unhold(&self, slot: usize) {
        let mut slots = self.lock();
        if let Some(Some(s)) = slots.get_mut(slot) {
            s.holds = s.holds.saturating_sub(1);
        }
        Self::trim(&mut slots);
    }
}

/// libvpx asks for a buffer (`vpx_get_frame_buffer_cb_fn_t`).
unsafe extern "C" fn get_frame_buffer(
    pool: *mut c_void,
    min_size: usize,
    fb: *mut sys::FrameBuffer,
) -> std::ffi::c_int {
    if pool.is_null() || fb.is_null() {
        return -1;
    }
    // SAFETY: `pool` is the pointer given at registration, alive as long as the context is
    let pool = unsafe { &*(pool as *const FramePool) };
    let (index, data, size) = pool.take(min_size);
    // SAFETY: `fb` is libvpx's, valid for the call
    unsafe {
        (*fb).data = data;
        (*fb).size = size;
        (*fb).priv_ = index as *mut c_void;
    }
    0
}

/// libvpx no longer references a buffer (`vpx_release_frame_buffer_cb_fn_t`).
unsafe extern "C" fn release_frame_buffer(pool: *mut c_void, fb: *mut sys::FrameBuffer) -> std::ffi::c_int {
    if pool.is_null() || fb.is_null() {
        return -1;
    }
    // SAFETY: as in `get_frame_buffer`
    let (pool, index) = unsafe { (&*(pool as *const FramePool), (*fb).priv_ as usize) };
    pool.release(index);
    0
}

// ---------------------------------------------------------------------------------------------
// Encoding

/// How the encoder spends bits.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RateControl {
    /// Constant quality (`--end-usage=q`): `cq_level` 0 (best) to 63; the bitrate is whatever
    /// that takes. This is what an export at "quality X" wants.
    ConstantQuality { cq_level: u8 },
    /// Constrained quality: the bitrate averages `kbps` but never spends more than
    /// `cq_level` asks for.
    ConstrainedQuality { kbps: u32, cq_level: u8 },
    /// Variable bitrate around `kbps`.
    Vbr { kbps: u32 },
    /// Constant bitrate, for live streams.
    Cbr { kbps: u32 },
}

/// How long the encoder may think about a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Deadline {
    /// Good quality: `cpu_used` 0 (slowest, best) to 5 sets the speed.
    Good,
    /// Best quality: exhaustive, very slow.
    Best,
    /// As fast as frames come: `cpu_used` 5 to 9 (VP9's real-time speeds).
    Realtime,
}

/// Which pass of a two-pass encode this encoder is.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Pass {
    #[default]
    Single,
    /// The first pass: collects statistics ([`Encoder::take_stats`]); its packets are thrown
    /// away.
    First,
    /// The last pass: given the statistics the first made.
    Last(Vec<u8>),
}

#[derive(Debug, Clone)]
pub struct EncoderConfig {
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    /// The time base as a fraction of a second; frames' pts are in these units (1/fps for
    /// frame numbers).
    pub timebase: (u32, u32),
    /// 8 or 10 (VP9 profiles 0 and 2 for 4:2:0, 1 and 3 for 4:4:4).
    pub bit_depth: u8,
    /// log2 of the chroma subsampling: (1, 1) 4:2:0 or (0, 0) 4:4:4.
    pub chroma_shift: (u8, u8),
    pub rate: RateControl,
    /// The quantizer range (0 to 63); the constant-quality level sits between them.
    pub min_q: u8,
    pub max_q: u8,
    pub deadline: Deadline,
    pub cpu_used: i32,
    pub threads: u32,
    /// Row-based multithreading (VP9): more speed from the same threads at no cost in quality.
    pub row_mt: bool,
    /// log2 of the tile columns requested (VP9; libvpx limits it by the picture's width).
    pub tile_columns: u8,
    /// Frames of look-ahead (0 to 25): what alt-ref frames and good rate control need.
    pub lag_in_frames: u32,
    pub auto_alt_ref: bool,
    /// The longest distance between keyframes, in frames.
    pub keyframe_max: u32,
    /// The shortest; equal to `keyframe_max` for keyframes at a fixed interval (and none placed
    /// at scene cuts), which a stream paired with an alpha stream needs.
    pub keyframe_min: u32,
    pub error_resilient: bool,
    /// Adaptive quantisation mode (0 off, 3 cyclic refresh for live); `None`: libvpx's own.
    pub aq_mode: Option<u8>,
    /// Tune for screen content (text and flat graphics).
    pub screen_content: bool,
    /// H.273 matrix coefficients (1 BT.709, 6 BT.601, 9 BT.2020, 0 RGB) and range, written in the
    /// VP9 header.
    pub matrix: u8,
    pub full_range: bool,
    pub pass: Pass,
}

impl EncoderConfig {
    /// VP9, 8-bit 4:2:0, good quality at libvpx's usual export settings: speed 1, row-mt, 25
    /// frames of look-ahead with alt-ref frames, two-second keyframes at 30 fps, constant
    /// quality level 31.
    pub fn vp9(width: u32, height: u32, timebase: (u32, u32)) -> EncoderConfig {
        EncoderConfig {
            codec: Codec::Vp9,
            width,
            height,
            timebase,
            bit_depth: 8,
            chroma_shift: (1, 1),
            rate: RateControl::ConstantQuality { cq_level: 31 },
            min_q: 0,
            max_q: 63,
            deadline: Deadline::Good,
            cpu_used: 1,
            threads: threads_default(),
            row_mt: true,
            tile_columns: 2,
            lag_in_frames: 25,
            auto_alt_ref: true,
            keyframe_max: 240,
            keyframe_min: 0,
            error_resilient: false,
            aq_mode: None,
            screen_content: false,
            matrix: 1,
            full_range: false,
            pass: Pass::Single,
        }
    }

    /// The VP9 profile these settings need.
    pub fn profile(&self) -> u32 {
        let high = self.chroma_shift != (1, 1);
        match (self.bit_depth > 8, high) {
            (false, false) => 0,
            (false, true) => 1,
            (true, false) => 2,
            (true, true) => 3,
        }
    }
}

/// A picture to encode. Samples are 8-bit, or 16-bit little-endian words (10 significant bits,
/// in the low bits) for 10-bit streams; strides are in bytes.
#[derive(Debug, Clone, Copy)]
pub struct Input<'a> {
    pub planes: [&'a [u8]; 3],
    pub strides: [usize; 3],
}

/// 16-bit samples as the bytes [`Input`] takes.
pub fn sample_bytes(samples: &[u16]) -> &[u8] {
    // SAFETY: u16 has no padding and u8 has weaker alignment; the length is exact. The words are
    // in the machine's order, which libvpx reads as little-endian (every target here is)
    unsafe { std::slice::from_raw_parts(samples.as_ptr().cast(), samples.len() * 2) }
}

/// One encoded packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet {
    pub data: Vec<u8>,
    /// In the encoder's time base.
    pub pts: i64,
    pub duration: u64,
    pub keyframe: bool,
}

pub struct Encoder {
    ctx: Box<sys::Ctx>,
    cfg: sys::EncCfg,
    config: EncoderConfig,
    packets: VecDeque<Packet>,
    stats: Vec<u8>,
    /// Kept alive while libvpx reads the first pass's statistics.
    _stats_in: Vec<u8>,
    flushed: bool,
}

// SAFETY: a libvpx context is used from one thread at a time, which `&mut self` guarantees
unsafe impl Send for Encoder {}

fn control(ctx: &mut sys::Ctx, id: c_int, value: c_int, what: &'static str) -> Result<()> {
    // SAFETY: every control used takes one int (or unsigned) argument
    let code = unsafe { sys::vpx_codec_control_(ctx, id, value) };
    if code != 0 { Err(codec_error(ctx, what, code)) } else { Ok(()) }
}

impl Encoder {
    pub fn new(config: EncoderConfig) -> Result<Encoder> {
        let ver = abi_version(true)?;
        if config.width == 0 || config.height == 0 {
            return Err(Error::Invalid("an empty picture size"));
        }
        if !matches!(config.bit_depth, 8 | 10) {
            return Err(Error::Invalid("only 8 and 10-bit are supported"));
        }
        if config.codec == Codec::Vp8 {
            return Err(Error::Invalid("VP8 encoding isn't offered"));
        }
        if !matches!(config.chroma_shift, (1, 1) | (0, 0)) {
            return Err(Error::Invalid("only 4:2:0 and 4:4:4 are supported"));
        }
        let mut ctx = Box::new(sys::Ctx::zeroed());
        // SAFETY: a static table
        let iface = unsafe { sys::vpx_codec_vp9_cx() };
        if iface.is_null() {
            return Err(Error::Unavailable);
        }
        let mut cfg = sys::EncCfg::zeroed();
        // SAFETY: `cfg` is larger than libvpx's struct
        let code = unsafe { sys::vpx_codec_enc_config_default(iface, &mut cfg, 0) };
        if code != 0 {
            return Err(codec_error(&mut *ctx, "default configuration", code));
        }
        cfg.g_w = config.width;
        cfg.g_h = config.height;
        cfg.g_threads = config.threads.max(1);
        cfg.g_profile = config.profile();
        cfg.g_bit_depth = config.bit_depth as u32;
        cfg.g_input_bit_depth = config.bit_depth as u32;
        cfg.g_timebase_num = config.timebase.0.max(1) as c_int;
        cfg.g_timebase_den = config.timebase.1.max(1) as c_int;
        cfg.g_error_resilient = config.error_resilient as u32;
        cfg.g_lag_in_frames = config.lag_in_frames.min(25);
        cfg.rc_min_quantizer = config.min_q.min(63) as u32;
        cfg.rc_max_quantizer = config.max_q.min(63) as u32;
        let (end_usage, kbps) = match config.rate {
            RateControl::ConstantQuality { .. } => (3, 0),
            RateControl::ConstrainedQuality { kbps, .. } => (2, kbps),
            RateControl::Vbr { kbps } => (0, kbps),
            RateControl::Cbr { kbps } => (1, kbps),
        };
        cfg.rc_end_usage = end_usage;
        cfg.rc_target_bitrate = kbps;
        cfg.kf_mode = 1;
        cfg.kf_min_dist = config.keyframe_min;
        cfg.kf_max_dist = config.keyframe_max.max(1);
        let mut stats_in = Vec::new();
        match &config.pass {
            Pass::Single => cfg.g_pass = 0,
            Pass::First => cfg.g_pass = 1,
            Pass::Last(stats) => {
                cfg.g_pass = 2;
                stats_in = stats.clone();
                cfg.rc_twopass_stats_in.buf = stats_in.as_mut_ptr().cast();
                cfg.rc_twopass_stats_in.sz = stats_in.len();
            }
        }
        let flags = if config.bit_depth > 8 { sys::CODEC_USE_HIGHBITDEPTH } else { 0 };
        // SAFETY: valid context, interface and configuration; the statistics buffer outlives
        // the encoder
        let code = unsafe { sys::vpx_codec_enc_init_ver(&mut *ctx, iface, &cfg, flags, ver) };
        if code != 0 {
            return Err(codec_error(&mut *ctx, "encoder init", code));
        }
        let mut encoder = Encoder {
            ctx,
            cfg,
            config,
            packets: VecDeque::new(),
            stats: Vec::new(),
            _stats_in: stats_in,
            flushed: false,
        };
        encoder.set_controls()?;
        Ok(encoder)
    }

    fn set_controls(&mut self) -> Result<()> {
        let c = &self.config;
        let ctx = &mut *self.ctx;
        control(ctx, sys::VP8E_SET_CPUUSED, c.cpu_used, "cpu-used")?;
        control(ctx, sys::VP8E_SET_ENABLEAUTOALTREF, c.auto_alt_ref as c_int, "auto-alt-ref")?;
        match c.rate {
            RateControl::ConstantQuality { cq_level } | RateControl::ConstrainedQuality { cq_level, .. } => {
                control(ctx, sys::VP8E_SET_CQ_LEVEL, cq_level.min(63) as c_int, "cq-level")?
            }
            _ => {}
        }
        control(ctx, sys::VP9E_SET_ROW_MT, c.row_mt as c_int, "row-mt")?;
        control(ctx, sys::VP9E_SET_TILE_COLUMNS, c.tile_columns as c_int, "tile-columns")?;
        // frame-parallel decoding trades quality for decode threading; decoders here use tiles
        control(ctx, sys::VP9E_SET_FRAME_PARALLEL_DECODING, 0, "frame-parallel")?;
        if let Some(aq) = c.aq_mode {
            control(ctx, sys::VP9E_SET_AQ_MODE, aq as c_int, "aq-mode")?;
        }
        if c.screen_content {
            control(ctx, sys::VP9E_SET_TUNE_CONTENT, 1, "tune-content")?;
        }
        let space = match c.matrix {
            1 => 2,
            6 => 1,
            5 => 3,
            9 => 5,
            0 => 7,
            _ => 0,
        };
        control(ctx, sys::VP9E_SET_COLOR_SPACE, space, "color-space")?;
        control(ctx, sys::VP9E_SET_COLOR_RANGE, c.full_range as c_int, "color-range")?;
        Ok(())
    }

    pub fn config(&self) -> &EncoderConfig {
        &self.config
    }

    /// Changes the target bitrate (VBR, CBR and constrained quality) from the next frame on.
    pub fn set_bitrate(&mut self, kbps: u32) -> Result<()> {
        self.cfg.rc_target_bitrate = kbps;
        // SAFETY: the configuration is a changed copy of the one libvpx gave
        let code = unsafe { sys::vpx_codec_enc_config_set(&mut *self.ctx, &self.cfg) };
        if code != 0 { Err(codec_error(&mut *self.ctx, "set bitrate", code)) } else { Ok(()) }
    }

    fn image(&self, input: &Input<'_>) -> Result<sys::Image> {
        let (w, h) = (self.config.width as usize, self.config.height as usize);
        let (sx, sy) = self.config.chroma_shift;
        let high = self.config.bit_depth > 8;
        let bytes = if high { 2 } else { 1 };
        let mut img = sys::Image::zeroed();
        img.fmt = match (sx, sy) {
            (1, 1) => sys::IMG_FMT_I420,
            _ => sys::IMG_FMT_I444,
        } | if high { sys::IMG_FMT_HIGHBITDEPTH } else { 0 };
        img.w = w as u32;
        img.h = h as u32;
        img.d_w = w as u32;
        img.d_h = h as u32;
        img.r_w = w as u32;
        img.r_h = h as u32;
        img.bit_depth = self.config.bit_depth as u32;
        img.x_chroma_shift = sx as u32;
        img.y_chroma_shift = sy as u32;
        img.bps = if high { 16 } else { 8 } * if sx == 1 { 3 } else { 6 } / 2;
        for i in 0..3 {
            let (px, py) = if i == 0 { (0, 0) } else { (sx, sy) };
            let cols = w.div_ceil(1 << px);
            let rows = h.div_ceil(1 << py);
            let (stride, data) = (input.strides[i], input.planes[i]);
            if stride < cols * bytes || data.len() < stride * (rows - 1) + cols * bytes {
                return Err(Error::Invalid("a plane is smaller than the picture's size and stride"));
            }
            img.planes[i] = data.as_ptr() as *mut u8;
            img.stride[i] = stride as c_int;
        }
        Ok(img)
    }

    /// Encodes one picture shown at `pts` (in the time base) for `duration` units; a keyframe
    /// when `force_keyframe`. Packets that become ready (later, with look-ahead) come from
    /// [`Encoder::next_packet`].
    pub fn encode(&mut self, input: &Input<'_>, pts: i64, duration: u64, force_keyframe: bool) -> Result<()> {
        let img = self.image(input)?;
        let flags = if force_keyframe { sys::EFLAG_FORCE_KF } else { 0 };
        self.call_encode(&img, pts, duration, flags)
    }

    fn deadline(&self) -> c_ulong {
        match self.config.deadline {
            Deadline::Good => 1_000_000,
            Deadline::Best => 0,
            Deadline::Realtime => 1,
        }
    }

    fn call_encode(&mut self, img: *const sys::Image, pts: i64, duration: u64, flags: c_long) -> Result<()> {
        let deadline = self.deadline();
        // SAFETY: `img` is null (flush) or a picture over planes that outlive the call; libvpx
        // copies what it needs
        let code = unsafe { sys::vpx_codec_encode(&mut *self.ctx, img, pts, duration as c_ulong, flags, deadline) };
        if code != 0 {
            return Err(codec_error(&mut *self.ctx, "encode", code));
        }
        self.collect();
        Ok(())
    }

    fn collect(&mut self) {
        let mut iter: sys::Iter = std::ptr::null();
        loop {
            // SAFETY: a packet is valid until the next call into the encoder; it is copied
            let pkt = unsafe { sys::vpx_codec_get_cx_data(&mut *self.ctx, &mut iter) };
            if pkt.is_null() {
                break;
            }
            // SAFETY: non-null per the check
            let pkt = unsafe { &*pkt };
            // SAFETY: `buf` and `sz` describe libvpx's buffer for both packet kinds
            let bytes = unsafe { std::slice::from_raw_parts(pkt.buf.cast::<u8>(), pkt.sz) };
            match pkt.kind {
                sys::CX_FRAME_PKT => {
                    if self.config.pass == Pass::First {
                        continue;
                    }
                    self.packets.push_back(Packet {
                        data: bytes.to_vec(),
                        pts: pkt.pts,
                        duration: pkt.duration as u64,
                        keyframe: pkt.flags & sys::FRAME_IS_KEY != 0,
                    });
                }
                sys::CX_STATS_PKT => self.stats.extend_from_slice(bytes),
                _ => {}
            }
        }
    }

    /// Takes the next finished packet, in decode order.
    pub fn next_packet(&mut self) -> Option<Packet> {
        self.packets.pop_front()
    }

    /// Encodes every frame still held (look-ahead): their packets become available. No pictures
    /// may follow.
    pub fn flush(&mut self) -> Result<()> {
        if self.flushed {
            return Ok(());
        }
        loop {
            let (before, stats_before) = (self.packets.len(), self.stats.len());
            self.call_encode(std::ptr::null(), 0, 0, 0)?;
            if self.packets.len() == before && self.stats.len() == stats_before {
                break;
            }
        }
        self.flushed = true;
        Ok(())
    }

    /// The first pass's statistics gathered so far, for the last pass's [`Pass::Last`] (after
    /// [`Encoder::flush`]).
    pub fn take_stats(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.stats)
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: initialised in `new`
        unsafe { sys::vpx_codec_destroy(&mut *self.ctx) };
    }
}

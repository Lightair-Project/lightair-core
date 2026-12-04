//! Safe bindings to SVT-AV1's encoder (BSD-3-Clause-Clear with the AOMedia patent licence):
//! AV1 in software, 8 and 10-bit 4:2:0, the speed and quality of the library's own presets.
//!
//! [`Encoder`]: pictures in ([`Input`]), temporal units out ([`Packet`], decode order, each
//! with the temporal delimiter OBU the library writes). [`AVAILABLE`] says whether the library
//! was linked (see `build.rs`); when it wasn't, [`Encoder::new`] returns [`Error::Unavailable`].

use std::ffi::{CStr, c_void};
use std::ptr;

mod sys;

/// Whether SVT-AV1 is linked into this build.
pub const AVAILABLE: bool = cfg!(svtav1_linked);

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// This build has no SVT-AV1 (`AVAILABLE` is false), or its version isn't 3.x.
    #[error("SVT-AV1 isn't available in this build")]
    Unavailable,
    /// SVT-AV1 refused or failed.
    #[error("SVT-AV1: {what}: error {code:#x}")]
    Codec { what: &'static str, code: u32 },
    /// A picture or setting that can't be passed on.
    #[error("{0}")]
    Invalid(&'static str),
}

fn check(what: &'static str, code: i32) -> Result<()> {
    if code == sys::EB_ERROR_NONE { Ok(()) } else { Err(Error::Codec { what, code: code as u32 }) }
}

/// Rate control.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Rate {
    /// Constant rate factor: quantizer 1 (best) to 63; the encoder spends bits where they show.
    Crf(u32),
    /// Variable bitrate around an average, in kbit/s.
    Vbr(u32),
    /// Constant bitrate, in kbit/s (needs [`Config::low_delay`] for streaming use).
    Cbr(u32),
}

/// What the encoder's decisions favour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tune {
    /// Visual quality.
    Vq = 0,
    /// PSNR.
    Psnr = 1,
    /// SSIM.
    Ssim = 2,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    /// 8 or 10.
    pub bit_depth: u8,
    /// -2 .. 13: 0 is the best compression and the slowest, 13 the fastest.
    pub preset: i8,
    pub rate: Rate,
    /// Frames between keyframes (closed GOPs, every keyframe a clean seek point); `None`: the
    /// encoder decides.
    pub keyframe_interval: Option<u32>,
    /// No frame reordering (`dts = pts`, one packet out per picture in).
    pub low_delay: bool,
    /// Frames of look-ahead; `None`: the library's choice for the rate mode.
    pub look_ahead: Option<u32>,
    /// Tile columns and rows as powers of two (0: one, 1: two, 2: four); `None`: the library's.
    pub tiles_log2: Option<(u8, u8)>,
    /// How many threads' worth of parallelism, 1 to 6 (higher: the highest); 0: by the cores.
    pub parallelism: u32,
    pub tune: Tune,
    /// 0 off, 1 on, 2 adaptive: the temporally filtered alt-ref frames.
    pub temporal_filter: u8,
    /// Film-grain denoising and synthesis strength; 0 off.
    pub film_grain: u32,
    /// Scene-change detection places keyframes at cuts.
    pub scene_change_detection: bool,
    /// Colour description (H.273 code points) and range for the sequence header.
    pub primaries: u8,
    pub transfer: u8,
    pub matrix: u8,
    pub full_range: bool,
    /// The sequence's level (`seq_level_idx` as the library takes it: 20 is level 2.0, 51 is 5.1);
    /// 0: found from the stream.
    pub level: u32,
}

impl Config {
    /// An export's defaults for `width`×`height` at `fps_num/fps_den`: preset 6, CRF 32,
    /// 8-bit, VQ tuning, reordering and look-ahead on, automatic keyframes and tiles.
    pub fn new(width: u32, height: u32, fps_num: u32, fps_den: u32) -> Config {
        Config {
            width,
            height,
            fps_num,
            fps_den,
            bit_depth: 8,
            preset: 6,
            rate: Rate::Crf(32),
            keyframe_interval: None,
            low_delay: false,
            look_ahead: None,
            tiles_log2: None,
            parallelism: 0,
            tune: Tune::Vq,
            temporal_filter: 1,
            film_grain: 0,
            scene_change_detection: true,
            primaries: 2,
            transfer: 2,
            matrix: 2,
            full_range: false,
            level: 0,
        }
    }
}

/// One picture: planar 4:2:0, 8-bit samples or 16-bit little-endian (10 significant bits).
/// Strides are in bytes.
#[derive(Debug, Clone, Copy)]
pub struct Input<'a> {
    pub planes: [&'a [u8]; 3],
    pub strides: [usize; 3],
}

/// A temporal unit.
#[derive(Debug, Clone)]
pub struct Packet {
    pub data: Vec<u8>,
    /// The `pts` given with the picture (the encoder carries it through).
    pub pts: i64,
    /// A key frame.
    pub keyframe: bool,
    /// The last packet of the stream (after [`Encoder::finish`]).
    pub last: bool,
}

pub struct Encoder {
    handle: *mut sys::Component,
    config: Config,
    header: Vec<u8>,
    sent_eos: bool,
    inited: bool,
}

// SAFETY: the handle is used from one thread at a time (`&mut self`); the library's own
// threads are internal to it.
unsafe impl Send for Encoder {}

fn put<T: Copy>(block: &mut sys::Config, offset: usize, value: T) {
    debug_assert!(offset + size_of::<T>() <= sys::CONFIG_SIZE);
    // SAFETY: in bounds (asserted), unaligned writes are allowed through `write_unaligned`
    unsafe { ptr::write_unaligned(block.0.as_mut_ptr().add(offset) as *mut T, value) }
}

use std::mem::size_of;

fn version_ok() -> bool {
    // SAFETY: the library returns a static NUL-terminated string
    let p = unsafe { sys::svt_av1_get_version() };
    if p.is_null() {
        return false;
    }
    let v = unsafe { CStr::from_ptr(p) }.to_string_lossy();
    v.starts_with("v3.")
}

impl Encoder {
    pub fn new(config: Config) -> Result<Encoder> {
        use sys::cfg::*;
        if !AVAILABLE || !version_ok() {
            return Err(Error::Unavailable);
        }
        if !matches!(config.bit_depth, 8 | 10) {
            return Err(Error::Invalid("SVT-AV1 here encodes 8 and 10-bit pictures"));
        }
        if config.width < 64 || config.height < 64 || config.width > 16384 || config.height > 8704 {
            return Err(Error::Invalid("SVT-AV1 takes pictures from 64×64 to 16384×8704"));
        }
        let mut block = Box::new(sys::Config([0; sys::CONFIG_SIZE]));
        let mut handle: *mut sys::Component = ptr::null_mut();
        // SAFETY: the block is the header's size and alignment; the library fills it with defaults
        check("init_handle", unsafe { sys::svt_av1_enc_init_handle(&mut handle, &mut *block) })?;
        let mut enc = Encoder { handle, config: config.clone(), header: Vec::new(), sent_eos: false, inited: false };
        let c = &config;
        let b = &mut *block;
        put(b, ENC_MODE, c.preset.clamp(-2, 13));
        put(b, PRED_STRUCTURE, if c.low_delay { 1u8 } else { 2u8 });
        put(b, SOURCE_WIDTH, c.width);
        put(b, SOURCE_HEIGHT, c.height);
        put(b, FRAME_RATE_NUMERATOR, c.fps_num.max(1));
        put(b, FRAME_RATE_DENOMINATOR, c.fps_den.max(1));
        put(b, ENCODER_BIT_DEPTH, c.bit_depth as u32);
        put(b, ENCODER_COLOR_FORMAT, 1u32); // EB_YUV420
        put(b, PROFILE, 0u32);
        put(b, LEVEL, c.level);
        put(b, COLOR_PRIMARIES, c.primaries as u32);
        put(b, TRANSFER_CHARACTERISTICS, c.transfer as u32);
        put(b, MATRIX_COEFFICIENTS, c.matrix as u32);
        put(b, COLOR_RANGE, c.full_range as u32);
        put(b, TUNE, c.tune as u8);
        put(b, ENABLE_TF, c.temporal_filter.min(2));
        put(b, FILM_GRAIN_DENOISE_STRENGTH, c.film_grain);
        put(b, SCENE_CHANGE_DETECTION, c.scene_change_detection as u32);
        put(b, LEVEL_OF_PARALLELISM, c.parallelism);
        // closed GOPs: every keyframe is a seek point, and a requested one is honoured
        put(b, INTRA_REFRESH_TYPE, 2u32);
        put(b, FORCE_KEY_FRAMES, true);
        match c.keyframe_interval {
            Some(n) => put(b, INTRA_PERIOD_LENGTH, n.clamp(1, i32::MAX as u32) as i32),
            None => put(b, INTRA_PERIOD_LENGTH, -2i32),
        }
        if let Some(n) = c.look_ahead {
            put(b, LOOK_AHEAD_DISTANCE, n.min(120));
        }
        if let Some((cols, rows)) = c.tiles_log2 {
            put(b, TILE_COLUMNS, cols as i32);
            put(b, TILE_ROWS, rows as i32);
        }
        match c.rate {
            Rate::Crf(qp) => {
                put(b, RATE_CONTROL_MODE, 0u8);
                put(b, ENABLE_ADAPTIVE_QUANTIZATION, 2u8);
                put(b, QP, qp.clamp(1, 63));
            }
            Rate::Vbr(kbps) => {
                put(b, RATE_CONTROL_MODE, 1u8);
                put(b, TARGET_BIT_RATE, kbps.max(1).saturating_mul(1000));
            }
            Rate::Cbr(kbps) => {
                put(b, RATE_CONTROL_MODE, 2u8);
                put(b, TARGET_BIT_RATE, kbps.max(1).saturating_mul(1000));
            }
        }
        // SAFETY: the handle came from init_handle; the library copies the block
        check("set_parameter", unsafe { sys::svt_av1_enc_set_parameter(enc.handle, b) })?;
        // SAFETY: as above
        check("init", unsafe { sys::svt_av1_enc_init(enc.handle) })?;
        enc.inited = true;
        let mut head: *mut sys::BufferHeader = ptr::null_mut();
        // SAFETY: the handle is initialised; the header buffer is the library's until released
        check("stream_header", unsafe { sys::svt_av1_enc_stream_header(enc.handle, &mut head) })?;
        if !head.is_null() {
            // SAFETY: filled by the library: `p_buffer` holds `n_filled_len` bytes
            unsafe {
                let h = &*head;
                if !h.p_buffer.is_null() {
                    enc.header = std::slice::from_raw_parts(h.p_buffer, h.n_filled_len as usize).to_vec();
                }
                sys::svt_av1_enc_stream_header_release(head);
            }
        }
        Ok(enc)
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// The sequence header OBU (with its size field), available before the first picture.
    pub fn sequence_header(&self) -> &[u8] {
        &self.header
    }

    /// Sends one picture shown at `pts` (carried through to its packet); `keyframe` forces a
    /// key frame. Pictures after [`Encoder::finish`] are refused.
    pub fn send(&mut self, input: &Input<'_>, pts: i64, keyframe: bool) -> Result<()> {
        if self.sent_eos {
            return Err(Error::Invalid("the encoder was finished"));
        }
        let (w, h) = (self.config.width as usize, self.config.height as usize);
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        let bytes = if self.config.bit_depth > 8 { 2 } else { 1 };
        let rows = [h, ch, ch];
        let widths = [w, cw, cw];
        for i in 0..3 {
            let (stride, row, len) = (input.strides[i], widths[i] * bytes, input.planes[i].len());
            if stride < row || stride % bytes != 0 || len < stride * (rows[i] - 1) + row {
                return Err(Error::Invalid("a picture's plane is smaller than the encoder's size and stride"));
            }
        }
        let mut io = sys::IoFormat {
            luma: input.planes[0].as_ptr() as *mut u8,
            cb: input.planes[1].as_ptr() as *mut u8,
            cr: input.planes[2].as_ptr() as *mut u8,
            y_stride: (input.strides[0] / bytes) as u32,
            cb_stride: (input.strides[1] / bytes) as u32,
            cr_stride: (input.strides[2] / bytes) as u32,
        };
        let mut header = new_header();
        header.p_buffer = &mut io as *mut sys::IoFormat as *mut u8;
        header.n_filled_len = ((w * h + 2 * cw * ch) * bytes) as u32;
        header.n_alloc_len = header.n_filled_len;
        header.pts = pts;
        header.pic_type = if keyframe { sys::EB_AV1_KEY_PICTURE } else { sys::EB_AV1_INVALID_PICTURE };
        // SAFETY: the planes outlive the call and the library only reads them (it copies the
        // picture before returning)
        check("send_picture", unsafe { sys::svt_av1_enc_send_picture(self.handle, &mut header) })
    }

    /// Tells the encoder no more pictures come; [`Encoder::receive`] with `done` drains it.
    pub fn finish(&mut self) -> Result<()> {
        if self.sent_eos {
            return Ok(());
        }
        let mut header = new_header();
        header.flags = sys::EB_BUFFERFLAG_EOS;
        header.pic_type = sys::EB_AV1_INVALID_PICTURE;
        // SAFETY: an end-of-stream marker carries no picture
        check("send_picture (end)", unsafe { sys::svt_av1_enc_send_picture(self.handle, &mut header) })?;
        self.sent_eos = true;
        Ok(())
    }

    /// The next finished packet. Without `done` it doesn't wait (`None`: nothing ready; in
    /// [`Config::low_delay`] mode the library does wait for the picture just sent). With `done`
    /// (after [`Encoder::finish`]) it waits, and `None` never comes before the packet marked
    /// [`Packet::last`].
    pub fn receive(&mut self, done: bool) -> Result<Option<Packet>> {
        let mut out: *mut sys::BufferHeader = ptr::null_mut();
        // SAFETY: the handle is initialised; `out` is the library's until released
        let code = unsafe { sys::svt_av1_enc_get_packet(self.handle, &mut out, done as u8) };
        if code == sys::EB_NO_ERROR_EMPTY_QUEUE {
            return Ok(None);
        }
        check("get_packet", code)?;
        if out.is_null() {
            return Ok(None);
        }
        // SAFETY: filled by the library: `p_buffer` holds `n_filled_len` bytes until released
        let packet = unsafe {
            let h = &*out;
            let data = if h.p_buffer.is_null() || h.n_filled_len == 0 {
                Vec::new()
            } else {
                std::slice::from_raw_parts(h.p_buffer, h.n_filled_len as usize).to_vec()
            };
            Packet {
                data,
                pts: h.pts,
                keyframe: h.pic_type == sys::EB_AV1_KEY_PICTURE || h.pic_type == 5,
                last: h.flags & sys::EB_BUFFERFLAG_EOS != 0,
            }
        };
        // SAFETY: returns the buffer to the library's pool
        unsafe { sys::svt_av1_enc_release_out_buffer(&mut out) };
        Ok(Some(packet))
    }
}

fn new_header() -> sys::BufferHeader {
    sys::BufferHeader {
        size: size_of::<sys::BufferHeader>() as u32,
        p_buffer: ptr::null_mut(),
        n_filled_len: 0,
        n_alloc_len: 0,
        p_app_private: ptr::null_mut(),
        wrapper_ptr: ptr::null_mut(),
        n_tick_count: 0,
        dts: 0,
        pts: 0,
        temporal_layer_index: 0,
        qp: 0,
        avg_qp: 0,
        pic_type: sys::EB_AV1_INVALID_PICTURE,
        luma_sse: 0,
        cr_sse: 0,
        cb_sse: 0,
        flags: 0,
        luma_ssim: 0.0,
        cr_ssim: 0.0,
        cb_ssim: 0.0,
        metadata: ptr::null_mut::<c_void>(),
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: the handle is ours; deinit only after init succeeded
        unsafe {
            if self.inited {
                sys::svt_av1_enc_deinit(self.handle);
            }
            if !self.handle.is_null() {
                sys::svt_av1_enc_deinit_handle(self.handle);
            }
        }
    }
}

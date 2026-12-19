//! Opus both ways (a Rust translation of libopus, BSD-3-Clause): the guest's microphone decoded
//! to 48 kHz stereo, and the sound sent back to them encoded in 20 ms packets.

use unsafe_libopus::varargs::{VarArg, VarArgs};
use unsafe_libopus::{
    OPUS_APPLICATION_AUDIO, OPUS_SET_BITRATE_REQUEST, OPUS_SET_INBAND_FEC_REQUEST, OPUS_SET_PACKET_LOSS_PERC_REQUEST,
    OpusDecoder, OpusEncoder, opus_decode_float, opus_decoder_create, opus_decoder_destroy, opus_encode_float,
    opus_encoder_create, opus_encoder_ctl_impl, opus_encoder_destroy,
};

/// Opus's rate, which WebRTC always uses.
pub(crate) const RATE: u32 = 48_000;
/// Frames in 20 ms.
pub(crate) const FRAME: usize = 960;
/// The longest packet Opus decodes: 120 ms.
const MAX_FRAMES: usize = 5760;

pub(crate) struct Decoder {
    st: *mut OpusDecoder,
    out: Vec<f32>,
}

// SAFETY: the decoder's state is used by one thread at a time (its owner's).
unsafe impl Send for Decoder {}

impl Decoder {
    pub fn new() -> Option<Decoder> {
        let mut err = 0;
        // SAFETY: 48 kHz stereo is a valid configuration; `err` is a valid place for the result
        let st = unsafe { opus_decoder_create(RATE as i32, 2, &mut err) };
        (!st.is_null() && err == 0).then(|| Decoder { st, out: vec![0.0; MAX_FRAMES * 2] })
    }

    /// One packet decoded (`None`: a lost packet concealed, `frames` long), interleaved stereo.
    pub fn decode(&mut self, packet: Option<&[u8]>, frames: usize) -> &[f32] {
        let (ptr, len) = match packet {
            Some(p) if !p.is_empty() => (p.as_ptr(), p.len() as i32),
            _ => (std::ptr::null(), 0),
        };
        let want = if packet.is_some() { MAX_FRAMES } else { frames.clamp(120, MAX_FRAMES) };
        // SAFETY: `out` holds MAX_FRAMES stereo frames; `ptr` is `len` readable bytes or null
        let n = unsafe { opus_decode_float(self.st, ptr, len, self.out.as_mut_ptr(), want as i32, 0) };
        if n <= 0 {
            return &[];
        }
        &self.out[..n as usize * 2]
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: `st` came from `opus_decoder_create` and isn't used afterwards
        unsafe { opus_decoder_destroy(self.st) };
    }
}

pub(crate) struct Encoder {
    st: *mut OpusEncoder,
    /// Interleaved stereo waiting to fill a packet.
    pending: Vec<f32>,
    packet: Vec<u8>,
}

// SAFETY: as the decoder.
unsafe impl Send for Encoder {}

impl Encoder {
    /// Stereo at `kbps`, with in-band error correction for a lossy network.
    pub fn new(kbps: i32) -> Option<Encoder> {
        let mut err = 0;
        // SAFETY: a valid configuration; `err` is a valid place for the result
        let st = unsafe { opus_encoder_create(RATE as i32, 2, OPUS_APPLICATION_AUDIO, &mut err) };
        if st.is_null() || err != 0 {
            return None;
        }
        let set = |request: i32, value: i32| {
            // SAFETY: `st` is a live encoder; each request takes one i32
            unsafe { opus_encoder_ctl_impl(st, request, VarArgs::new(vec![VarArg::I32(value)])) };
        };
        set(OPUS_SET_BITRATE_REQUEST, kbps * 1000);
        set(OPUS_SET_INBAND_FEC_REQUEST, 1);
        set(OPUS_SET_PACKET_LOSS_PERC_REQUEST, 5);
        Some(Encoder { st, pending: Vec::with_capacity(FRAME * 4), packet: vec![0; 1500] })
    }

    /// Takes interleaved stereo at 48 kHz; calls `out` with each finished 20 ms packet.
    pub fn push(&mut self, samples: &[f32], out: &mut dyn FnMut(&[u8])) {
        self.pending.extend_from_slice(samples);
        while self.pending.len() >= FRAME * 2 {
            // SAFETY: `pending` holds a whole stereo frame; `packet` has room for the largest packet
            let n = unsafe {
                opus_encode_float(
                    self.st,
                    self.pending.as_ptr(),
                    FRAME as i32,
                    self.packet.as_mut_ptr(),
                    self.packet.len() as i32,
                )
            };
            self.pending.drain(..FRAME * 2);
            if n > 0 {
                out(&self.packet[..n as usize]);
            }
        }
        // a long gap in what comes is never caught up: keep at most 100 ms waiting
        if self.pending.len() > FRAME * 10 {
            self.pending.clear();
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: `st` came from `opus_encoder_create` and isn't used afterwards
        unsafe { opus_encoder_destroy(self.st) };
    }
}

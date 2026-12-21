//! VP8 from guests whose browser sends it (Firefox builds without H.264, and any browser that
//! prefers it): frames decoded by libvpx (`lightair-vpx`, BSD-3-Clause) on a thread of their own,
//! each handed to the app as a [`Picture`] it turns into the same kind of picture an H.264
//! guest's decoder makes.

use crate::Sink;
use std::sync::Arc;

/// A decoded picture: 8-bit 4:2:0 planes (Y, Cb, Cr), each its rows and stride in bytes.
pub struct Picture<'a> {
    pub width: u32,
    pub height: u32,
    pub y: (&'a [u8], usize),
    pub cb: (&'a [u8], usize),
    pub cr: (&'a [u8], usize),
    /// Full-range samples (0–255) rather than video range (16–235).
    pub full_range: bool,
}

impl Picture<'_> {
    /// Writes the picture as BGRA (opaque), `stride` bytes a row, into `out` (at least
    /// `stride × height` bytes): BT.601, which VP8 uses.
    pub fn write_bgra(&self, out: &mut [u8], stride: usize) {
        self.write(out, stride, [2, 1, 0]);
    }

    /// As [`Picture::write_bgra`], in RGBA order.
    pub fn write_rgba(&self, out: &mut [u8], stride: usize) {
        self.write(out, stride, [0, 1, 2]);
    }

    /// `order`: where red, green and blue go in each pixel.
    fn write(&self, out: &mut [u8], stride: usize, order: [usize; 3]) {
        let (w, h) = (self.width as usize, self.height as usize);
        if out.len() < stride * h.saturating_sub(1) + w * 4 {
            return;
        }
        // fixed point, 16 fractional bits
        let (ys, yo, cs): (i32, i32, i64) = if self.full_range { (65536, 0, 65536) } else { (76309, 16, 74607) };
        let scale = |k: i64| (k * cs / 65536) as i32;
        let (rv, gu, gv, bu) = (scale(91881), scale(22554), scale(46802), scale(116130));
        for row in 0..h {
            let yrow = &self.y.0[row * self.y.1..];
            let urow = &self.cb.0[(row / 2) * self.cb.1..];
            let vrow = &self.cr.0[(row / 2) * self.cr.1..];
            let o = &mut out[row * stride..row * stride + w * 4];
            for (col, px) in o.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let y = (yrow[col] as i32 - yo) * ys;
                let u = urow[col / 2] as i32 - 128;
                let v = vrow[col / 2] as i32 - 128;
                let clamp = |x: i32| ((x + 32768) >> 16).clamp(0, 255) as u8;
                px[order[0]] = clamp(y + rv * v);
                px[order[1]] = clamp(y - gu * u - gv * v);
                px[order[2]] = clamp(y + bu * u);
                px[3] = 255;
            }
        }
    }
}

/// A frame for the decoder: its bytes and its time on the 90 kHz clock.
pub(crate) type Frame = (Vec<u8>, u64);

/// Starts a decoder for `key`'s VP8 frames: frames go in the returned channel, pictures go to
/// the sink. It ends when the channel closes. `None` when this build has no libvpx.
pub(crate) fn decoder(key: String, sink: Arc<dyn Sink>) -> Option<std::sync::mpsc::SyncSender<Frame>> {
    if !lightair_vpx::AVAILABLE {
        tracing::warn!("guests: a guest sends VP8 and this build has no VP8 decoder");
        return None;
    }
    // a few frames of slack: a decoder that falls behind drops frames rather than delaying them
    let (tx, rx) = std::sync::mpsc::sync_channel::<Frame>(8);
    let spawned = std::thread::Builder::new().name("lightair-guests-vp8".into()).spawn(move || {
        let config = lightair_vpx::DecoderConfig { threads: 2, ..lightair_vpx::DecoderConfig::new(lightair_vpx::Codec::Vp8) };
        let mut decoder = match lightair_vpx::Decoder::new(config) {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!(%e, "guests: the VP8 decoder didn't start");
                return;
            }
        };
        for (frame, pts) in rx {
            if let Err(e) = decoder.decode(&frame) {
                tracing::debug!(%e, "guests: a VP8 frame didn't decode");
                continue;
            }
            while let Some(p) = decoder.next_picture() {
                if p.bit_depth() != 8 || p.chroma_shift() != (1, 1) {
                    continue;
                }
                let picture = Picture {
                    width: p.width(),
                    height: p.height(),
                    y: p.plane(0),
                    cb: p.plane(1),
                    cr: p.plane(2),
                    full_range: p.full_range(),
                };
                sink.picture(&key, &picture, pts);
            }
        }
    });
    spawned.ok().map(|_| tx)
}

/// Whether a whole VP8 frame is a keyframe (its first byte's lowest bit is 0).
pub(crate) fn is_keyframe(frame: &[u8]) -> bool {
    frame.first().is_some_and(|b| b & 1 == 0)
}

/// A VP8 keyframe's size (its header: a start code, then 14-bit width and height).
pub(crate) fn size(frame: &[u8]) -> Option<(u32, u32)> {
    if !is_keyframe(frame) || frame.len() < 10 || frame[3..6] != [0x9d, 0x01, 0x2a] {
        return None;
    }
    let w = u16::from_le_bytes([frame[6], frame[7]]) & 0x3fff;
    let h = u16::from_le_bytes([frame[8], frame[9]]) & 0x3fff;
    (w > 0 && h > 0).then_some((w as u32, h as u32))
}

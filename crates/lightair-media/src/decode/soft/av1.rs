//! AV1 in software through rav1d (a Rust decoder, BSD-2-Clause), called through its `dav1d_*`
//! C-API functions, which the crate exports as ordinary Rust functions.
//!
//! Packets are AV1 temporal units in the low-overhead OBU format that MP4 and Matroska store.
//! The track's configuration OBUs (the sequence header from `av1C`) are sent first, so decoding
//! can start at any sync sample. Pictures come out as planar [`PixelFormat::Yuv`], 8, 10 or
//! 12-bit, with film grain applied; with frame threading they trail the input by a few frames
//! and [`VideoDecoder::flush`] drains them, as dav1d's own player does.

use std::collections::VecDeque;
use std::ptr::NonNull;

use bytes::Bytes;
use rav1d::include::dav1d::common::Dav1dDataProps;
use rav1d::include::dav1d::data::Dav1dData;
use rav1d::include::dav1d::dav1d::{Dav1dContext, Dav1dSettings};
use rav1d::include::dav1d::headers::{DAV1D_PIXEL_LAYOUT_I400, DAV1D_PIXEL_LAYOUT_I420, DAV1D_PIXEL_LAYOUT_I422};
use rav1d::include::dav1d::picture::Dav1dPicture;
use rav1d::src::lib::{
    dav1d_close, dav1d_data_create, dav1d_data_unref, dav1d_default_settings, dav1d_flush, dav1d_get_picture,
    dav1d_open, dav1d_picture_unref, dav1d_send_data,
};

use crate::decode::{CpuImage, Image, PixelFormat, Pixels, Plane, VideoDecoder, VideoFrame, VideoOptions};
use crate::packet::{Codec, Colour, Packet, Track};
use crate::{Error, Result};

/// How many threads and frames rav1d works on at once.
#[derive(Debug, Clone, Copy, Default)]
pub struct Av1Threads {
    /// Worker threads; 0: the machine's logical processors.
    pub threads: u32,
    /// Frames decoded in parallel (frame threading); 0: its own choice (the square root of the
    /// thread count, at most 8).
    pub frame_delay: u32,
}

/// The decoder for an AV1 track.
pub fn decoder(track: &Track, options: VideoOptions) -> Result<Box<dyn VideoDecoder>> {
    decoder_with_threads(track, options, Av1Threads::default())
}

pub fn decoder_with_threads(
    track: &Track,
    options: VideoOptions,
    threads: Av1Threads,
) -> Result<Box<dyn VideoDecoder>> {
    if track.codec != Codec::Av1 {
        return Err(Error::NoDecoder(track.codec.name()));
    }
    let mut settings = std::mem::MaybeUninit::<Dav1dSettings>::uninit();
    // SAFETY: writes the whole struct
    unsafe { dav1d_default_settings(NonNull::new(settings.as_mut_ptr()).expect("non-null")) };
    // SAFETY: initialised just above
    let mut settings = unsafe { settings.assume_init() };
    settings.n_threads = threads.threads as i32;
    settings.max_frame_delay = threads.frame_delay as i32;
    let mut ctx: Option<Dav1dContext> = None;
    // SAFETY: both pointers are valid for the call
    let res = unsafe { dav1d_open(NonNull::new(&mut ctx), NonNull::new(&mut settings)) };
    if res.0 < 0 || ctx.is_none() {
        return Err(Error::Invalid(format!("rav1d wouldn't start (error {})", res.0)));
    }
    // the sequence header, after av1C's four bytes
    let config_obus = track.config.get(4..).map(Bytes::copy_from_slice).unwrap_or_default();
    Ok(Box::new(Rav1d {
        ctx,
        config_obus,
        config_sent: false,
        track_colour: track.video.as_ref().map(|v| v.colour).unwrap_or_default(),
        keep_depth: options.keep_depth,
        out: VecDeque::new(),
    }))
}

struct Rav1d {
    ctx: Option<Dav1dContext>,
    config_obus: Bytes,
    config_sent: bool,
    track_colour: Colour,
    keep_depth: bool,
    out: VecDeque<VideoFrame>,
}

// SAFETY: a decoder context may move between threads as long as one thread uses it at a time,
// which `&mut self` guarantees; rav1d keeps its own worker threads behind it
unsafe impl Send for Rav1d {}

const EAGAIN: i32 = -(libc::EAGAIN);

impl Rav1d {
    fn ctx(&self) -> &Dav1dContext {
        self.ctx.as_ref().expect("open until dropped")
    }

    /// Hands `bytes` to the decoder, taking pictures out whenever it asks to.
    fn feed(&mut self, bytes: &[u8], pts: i64, duration: i64) -> Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let mut data = Dav1dData::default();
        // SAFETY: `data` is a valid, empty Dav1dData
        let buf = unsafe { dav1d_data_create(NonNull::new(&mut data), bytes.len()) };
        if buf.is_null() {
            return Err(Error::Invalid("out of memory for an AV1 packet".into()));
        }
        // SAFETY: `buf` has room for `bytes.len()` bytes
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf, bytes.len()) };
        data.m = Dav1dDataProps { timestamp: pts, duration, ..Default::default() };
        loop {
            // SAFETY: a context from `dav1d_open` and data made above
            let res = unsafe { dav1d_send_data(Some(*self.ctx()), NonNull::new(&mut data)) };
            if res.0 < 0 && res.0 != EAGAIN {
                // SAFETY: releases what's left of the data
                unsafe { dav1d_data_unref(NonNull::new(&mut data)) };
                return Err(Error::Invalid(format!("AV1 packet refused (error {})", res.0)));
            }
            // one picture per round: asking twice with nothing sent in between would drain
            // the frame threads
            let got = self.take_picture()?;
            if res.0 == 0 || data.sz == 0 {
                return Ok(());
            }
            if !got && res.0 != EAGAIN {
                return Ok(());
            }
        }
    }

    /// One `dav1d_get_picture`; whether a picture came.
    fn take_picture(&mut self) -> Result<bool> {
        let mut pic = Dav1dPicture::default();
        // SAFETY: a context from `dav1d_open` and an empty picture to fill
        let res = unsafe { dav1d_get_picture(Some(*self.ctx()), NonNull::new(&mut pic)) };
        if res.0 == EAGAIN {
            return Ok(false);
        }
        if res.0 < 0 {
            return Err(Error::Invalid(format!("AV1 decode error {}", res.0)));
        }
        let image = copy_picture(&pic, self.track_colour, self.keep_depth);
        let (pts, duration) = (pic.m.timestamp, pic.m.duration);
        // SAFETY: a picture from `dav1d_get_picture`
        unsafe { dav1d_picture_unref(NonNull::new(&mut pic)) };
        self.out.push_back(VideoFrame { pts, duration, image: image? });
        Ok(true)
    }
}

impl VideoDecoder for Rav1d {
    fn name(&self) -> &str {
        "rav1d"
    }

    fn send(&mut self, packet: &Packet) -> Result<()> {
        if !self.config_sent {
            self.config_sent = true;
            if !self.config_obus.is_empty() {
                let obus = self.config_obus.clone();
                self.feed(&obus, i64::MIN, 0)?;
            }
        }
        self.feed(&packet.data, packet.pts, packet.duration)
    }

    fn receive(&mut self) -> Result<Option<VideoFrame>> {
        Ok(self.out.pop_front())
    }

    fn flush(&mut self) -> Result<()> {
        // the first empty answer starts the drain, the second ends it
        let mut empty = 0;
        while empty < 2 {
            if self.take_picture()? {
                empty = 0;
            } else {
                empty += 1;
            }
        }
        Ok(())
    }

    fn reset(&mut self) -> Result<()> {
        // SAFETY: a context from `dav1d_open`
        unsafe { dav1d_flush(*self.ctx()) };
        self.out.clear();
        self.config_sent = false;
        Ok(())
    }
}

impl Drop for Rav1d {
    fn drop(&mut self) {
        // SAFETY: closes the context made in `decoder_with_threads`, once
        unsafe { dav1d_close(NonNull::new(&mut self.ctx)) };
    }
}

fn copy_picture(pic: &Dav1dPicture, track: Colour, keep_depth: bool) -> Result<Image> {
    let (w, h) = (pic.p.w as usize, pic.p.h as usize);
    let depth = pic.p.bpc as u8;
    let (sx, sy) = match pic.p.layout {
        DAV1D_PIXEL_LAYOUT_I400 | DAV1D_PIXEL_LAYOUT_I420 => (1u8, 1u8),
        DAV1D_PIXEL_LAYOUT_I422 => (1, 0),
        _ => (0, 0),
    };
    let gray = pic.p.layout == DAV1D_PIXEL_LAYOUT_I400;
    let out_depth = if keep_depth { depth } else { 8 };
    let wide_in = depth > 8;
    let mut planes = Vec::with_capacity(3);
    for p in 0..3 {
        let (cols, rows) = if p == 0 { (w, h) } else { (w.div_ceil(1 << sx), h.div_ceil(1 << sy)) };
        let out_wide = out_depth > 8;
        let stride = cols * if out_wide { 2 } else { 1 };
        let mut data = Vec::with_capacity(stride * rows);
        if gray && p > 0 {
            let mid = 1u16 << (out_depth - 1);
            for _ in 0..cols * rows {
                if out_wide {
                    data.extend_from_slice(&mid.to_le_bytes());
                } else {
                    data.push(mid as u8);
                }
            }
        } else {
            let base = pic.data[p].ok_or_else(|| Error::Invalid("an AV1 picture without a plane".into()))?;
            let src_stride = pic.stride[(p > 0) as usize];
            for r in 0..rows {
                // SAFETY: the picture holds `rows` rows of `cols` samples, `src_stride` bytes apart
                let row = unsafe {
                    std::slice::from_raw_parts(
                        base.as_ptr().cast::<u8>().offset(r as isize * src_stride),
                        cols * if wide_in { 2 } else { 1 },
                    )
                };
                if wide_in == out_wide && depth == out_depth {
                    data.extend_from_slice(row);
                } else if !out_wide {
                    // 10 or 12-bit down to 8, rounded
                    let reduce = depth - 8;
                    for s in row.as_chunks::<2>().0 {
                        let v = u16::from_le_bytes([s[0], s[1]]) as u32;
                        data.push(((v + (1 << (reduce - 1))) >> reduce).min(255) as u8);
                    }
                } else {
                    data.extend_from_slice(row);
                }
            }
        }
        planes.push(Plane { data: Bytes::from(data), stride });
    }
    let colour = match pic.seq_hdr {
        // SAFETY: the picture keeps its sequence header alive
        Some(hdr) => {
            let hdr = unsafe { hdr.as_ref() };
            Colour {
                primaries: hdr.pri as u8,
                transfer: hdr.trc as u8,
                matrix: hdr.mtrx as u8,
                full_range: hdr.color_range != 0,
            }
        }
        None => Colour::UNSPECIFIED,
    };
    let merged = Colour {
        primaries: if colour.primaries != 2 { colour.primaries } else { track.primaries },
        transfer: if colour.transfer != 2 { colour.transfer } else { track.transfer },
        matrix: if colour.matrix != 2 { colour.matrix } else { track.matrix },
        full_range: colour.full_range || track.full_range,
    }
    .or_default_for(w as u32, h as u32);
    Ok(Image {
        pixels: Pixels::Cpu(CpuImage {
            width: w as u32,
            height: h as u32,
            format: PixelFormat::Yuv { depth: out_depth, chroma_shift: (sx, sy) },
            planes,
        }),
        colour: merged,
        width: w as u32,
        height: h as u32,
    })
}

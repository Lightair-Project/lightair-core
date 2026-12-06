//! Lightair's own Direct3D 11 video decoding: `ID3D11VideoDecoder` driven with the steps a
//! [`dxva::Codec`] gives (Lightair's header parsing and picture management), whatever the codec.
//!
//! - **Configure**: a decoder profile and surface format the GPU takes
//!   (`CheckVideoDecoderFormat`), a configuration with the bitstream mode the codec needs
//!   (`GetVideoDecoderConfig`, unencrypted), the decoder, and a texture array of surfaces with
//!   an output view for each.
//! - **Decode**: `DecoderBeginFrame` on the surface (retried while the GPU still uses it), each
//!   buffer copied into the decoder's own (`GetDecoderBuffer`), `SubmitDecoderBuffers`,
//!   `DecoderEndFrame`. A picture that fails is logged; it stays a reference (its surface holds
//!   whatever the GPU made of it) but is never shown.
//! - **Show**: the surface copied into a texture of the frame's own (pooled), or read back into
//!   memory for CPU pictures, so the decoder can reuse the surface at once.
//!
//! A new codec needs only a [`dxva::Codec`]; [`open_with`] runs it (H.264, HEVC, MPEG-2, VP9
//! and AV1 have one).
//!
//! **Handing over**: a stream can turn out to be one the GPU doesn't decode only once its first
//! picture header is read (a VP9 track with no configuration record that is 4:4:4 or 12-bit, a
//! stream labelled 8-bit that is 10-bit on a GPU without 10-bit VP9). Until the first picture
//! is shown the packets sent are kept; when the codec refuses the stream
//! ([`Error::NoDecoder`]) or no decoder can be made for its real format, the next decoder in
//! order (Media Foundation's, then the software decoders) gets the packets again and the stream
//! from then on.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_DECODER, D3D11_TEX2D_VDOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_VDOV_DIMENSION_TEXTURE2D,
    D3D11_VIDEO_DECODER_BUFFER_BITSTREAM, D3D11_VIDEO_DECODER_BUFFER_DESC, D3D11_VIDEO_DECODER_BUFFER_FILM_GRAIN,
    D3D11_VIDEO_DECODER_BUFFER_INVERSE_QUANTIZATION_MATRIX, D3D11_VIDEO_DECODER_BUFFER_PICTURE_PARAMETERS,
    D3D11_VIDEO_DECODER_BUFFER_SLICE_CONTROL, D3D11_VIDEO_DECODER_BUFFER_TYPE, D3D11_VIDEO_DECODER_CONFIG,
    D3D11_VIDEO_DECODER_DESC, D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC, D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC_0,
    ID3D11Texture2D, ID3D11VideoDecoder, ID3D11VideoDecoderOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
use windows::core::GUID;

use super::device::{Device, device, platform};
use super::{Pool, TextureRef};
use crate::decode::dxva::{self, BufferKind, DecodeJob, Shown, Step, StreamFormat};
use crate::decode::{Image, Pixels, VideoDecoder, VideoFrame, VideoOptions};
use crate::packet::{Colour, Packet, Track};
use crate::{Error, Result};

/// `E_PENDING`: the surface is still in use by the GPU.
const E_PENDING: windows::core::HRESULT = windows::core::HRESULT(0x8000000A_u32 as i32);

/// `DXVA_NoEncrypt`.
const NO_ENCRYPT: GUID = GUID::from_u128(0x1b81bed0_a0c7_11d3_b984_00c04f2e73c5);

/// How long `DecoderBeginFrame` is retried while the GPU still uses a surface.
const BEGIN_LIMIT: Duration = Duration::from_secs(2);

/// Whether the GPU decodes `profile` into surfaces of `format` (a [`dxva::profile`] and a
/// [`dxva::dxgi`] value).
pub fn supports(profile: u128, format: u32) -> bool {
    let Ok(d) = device() else { return false };
    let guid = GUID::from_u128(profile);
    let offered = (0..unsafe { d.video.GetVideoDecoderProfileCount() })
        .any(|i| unsafe { d.video.GetVideoDecoderProfile(i) }.is_ok_and(|g| g == guid));
    offered
        && unsafe { d.video.CheckVideoDecoderFormat(&guid, DXGI_FORMAT(format as i32)) }.is_ok_and(|ok| ok.as_bool())
}

/// A decoder for the track through Lightair's own DXVA codecs (H.264, HEVC, MPEG-2, VP9, AV1).
pub fn open(track: &Track, options: VideoOptions) -> Result<Box<dyn VideoDecoder>> {
    let codec = dxva::codec(track)?;
    Ok(Box::new(open_with(codec, track, options)?))
}

/// A decoder running `codec`'s steps. Refuses at once when the track's configuration already
/// says what the stream needs and the GPU doesn't decode it.
pub fn open_with(codec: Box<dyn dxva::Codec>, track: &Track, options: VideoOptions) -> Result<D3d11Decoder> {
    let device = device()?;
    let mut d = D3d11Decoder {
        name: format!("Direct3D 11 {}", codec.name()),
        codec,
        device,
        options,
        track_colour: track.video.as_ref().map(|v| v.colour).unwrap_or_default(),
        session: None,
        steps: Vec::new(),
        ready: VecDeque::new(),
        failed: 0,
        decoded: false,
        track: track.clone(),
        replay: Some(Vec::new()),
        fallback: None,
    };
    if let Some(format) = d.codec.initial_format() {
        d.configure(&format)?;
    }
    Ok(d)
}

/// A decoder and its surfaces for one stream format.
struct Session {
    format: StreamFormat,
    decoder: ID3D11VideoDecoder,
    surfaces: ID3D11Texture2D,
    views: Vec<ID3D11VideoDecoderOutputView>,
    dxgi: DXGI_FORMAT,
    /// Surfaces whose last picture failed: not shown.
    broken: Vec<bool>,
    pool: Arc<Pool>,
    staging: Option<ID3D11Texture2D>,
}

/// Video decoded by the GPU through Direct3D 11, with Lightair's own codec logic.
pub struct D3d11Decoder {
    name: String,
    codec: Box<dyn dxva::Codec>,
    device: Arc<Device>,
    options: VideoOptions,
    track_colour: Colour,
    session: Option<Session>,
    steps: Vec<Step>,
    ready: VecDeque<VideoFrame>,
    failed: u64,
    /// Whether the GPU has decoded a picture of this stream yet.
    decoded: bool,
    track: Track,
    /// The packets sent since the start (or the last reset) while no picture has been shown:
    /// what a decoder taking over is given again. `None` once a picture was shown (or too many
    /// packets went by to keep them).
    replay: Option<Vec<Packet>>,
    /// The decoder that took the stream over.
    fallback: Option<Box<dyn VideoDecoder>>,
}

/// Packets kept for a hand-over before it is given up (a stream with no picture for this long
/// stays with this decoder).
const REPLAY_LIMIT: usize = 512;

// SAFETY: the Direct3D objects are free-threaded and the device multithread-protected; the
// decoder is used from one thread at a time.
unsafe impl Send for D3d11Decoder {}

impl D3d11Decoder {
    /// Makes the decoder and surfaces for `format`, unless the current ones fit it.
    fn configure(&mut self, format: &StreamFormat) -> Result<()> {
        if let Some(s) = &self.session
            && s.format.profiles == format.profiles
            && s.format.formats == format.formats
            && s.format.width == format.width
            && s.format.height == format.height
            && s.format.surfaces >= format.surfaces
        {
            let s = self.session.as_mut().expect("a session");
            s.format.visible = format.visible;
            s.format.colour = format.colour;
            return Ok(());
        }
        self.session = None;
        let d = &self.device;
        let offered: Vec<GUID> = (0..unsafe { d.video.GetVideoDecoderProfileCount() })
            .filter_map(|i| unsafe { d.video.GetVideoDecoderProfile(i) }.ok())
            .collect();
        let mut chosen = None;
        'search: for &p in &format.profiles {
            let guid = GUID::from_u128(p);
            if !offered.contains(&guid) {
                continue;
            }
            for &f in &format.formats {
                let fmt = DXGI_FORMAT(f as i32);
                if unsafe { d.video.CheckVideoDecoderFormat(&guid, fmt) }.is_ok_and(|ok| ok.as_bool()) {
                    chosen = Some((guid, fmt));
                    break 'search;
                }
            }
        }
        let Some((guid, dxgi)) = chosen else {
            // the stream's sampling and depth, as people know them: 4:2:2 and 4:4:4 first, since
            // a GPU lacks those far more often than a depth
            let sampling = match format.chroma_shift {
                (1, 1) => "",
                (1, 0) => " in 4:2:2",
                (0, 0) => " in 4:4:4",
                _ => " in this chroma layout",
            };
            return Err(Error::NoDecoder(format!(
                "{}{sampling} at {}-bit (the GPU has no decoder for it)",
                self.codec.name(),
                format.bit_depth
            )));
        };
        // the coded size: what the decoder writes
        let desc = D3D11_VIDEO_DECODER_DESC {
            Guid: guid,
            SampleWidth: format.width,
            SampleHeight: format.height,
            OutputFormat: dxgi,
        };
        let count = unsafe { d.video.GetVideoDecoderConfigCount(&desc) }
            .map_err(platform("the GPU's decoder has no configuration for the stream"))?;
        let mut config = None;
        for i in 0..count {
            let mut c = D3D11_VIDEO_DECODER_CONFIG::default();
            if unsafe { d.video.GetVideoDecoderConfig(&desc, i, &mut c) }.is_err() {
                continue;
            }
            let raw_ok = format.bitstream_raw == 0 || c.ConfigBitstreamRaw == format.bitstream_raw as u32;
            if raw_ok && c.guidConfigBitstreamEncryption == NO_ENCRYPT {
                config = Some(c);
                break;
            }
        }
        let config = config.ok_or_else(|| {
            Error::NoDecoder(format!("{} (the GPU's decoder doesn't take this bitstream mode)", self.codec.name()))
        })?;
        let decoder = unsafe { d.video.CreateVideoDecoder(&desc, &config) }
            .map_err(platform("the GPU wouldn't make a video decoder"))?;
        let surfaces_count = format.surfaces.max(config.ConfigMinRenderTargetBuffCount as u32).max(2);
        let tex = D3D11_TEXTURE2D_DESC {
            Width: format.width,
            Height: format.height,
            MipLevels: 1,
            ArraySize: surfaces_count,
            Format: dxgi,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_DECODER.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut surfaces = None;
        unsafe { d.device.CreateTexture2D(&tex, None, Some(&mut surfaces)) }
            .map_err(platform("Direct3D 11 wouldn't make the decoder's surfaces"))?;
        let surfaces = surfaces.ok_or_else(|| Error::Invalid("no surfaces".into()))?;
        let mut views = Vec::with_capacity(surfaces_count as usize);
        for i in 0..surfaces_count {
            let vd = D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC {
                DecodeProfile: guid,
                ViewDimension: D3D11_VDOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VDOV { ArraySlice: i } },
            };
            let mut view = None;
            unsafe { d.video.CreateVideoDecoderOutputView(&surfaces, &vd, Some(&mut view)) }
                .map_err(platform("Direct3D 11 wouldn't make a view of a decoder surface"))?;
            views.push(view.ok_or_else(|| Error::Invalid("no view".into()))?);
        }
        tracing::debug!(
            profile = ?guid,
            format = dxgi.0,
            width = format.width,
            height = format.height,
            surfaces = surfaces_count,
            "{}: decoder made",
            self.name
        );
        self.session = Some(Session {
            format: format.clone(),
            decoder,
            surfaces,
            views,
            dxgi,
            broken: vec![false; surfaces_count as usize],
            pool: Pool::new(),
            staging: None,
        });
        Ok(())
    }

    /// Gives the stream to the next decoder in order, with the packets sent so far. Leaves the
    /// decoder as it was when none can take it.
    fn hand_over(&mut self, why: &Error) -> Result<()> {
        let Some(packets) = self.replay.take() else { return Err(clone_error(why)) };
        // the GPU decodes the codec but not this stream: Media Foundation's decoder runs on the
        // same GPU, so a software decoder (VP9, AV1) first, Media Foundation's for the others
        let next = crate::decode::soft::video_decoder(&self.track, self.options).or_else(|e| {
            tracing::debug!("{}: no software decoder takes the stream: {e}", self.name);
            super::mf::open(&self.track, self.options)
        });
        let mut next = match next {
            Ok(n) => n,
            Err(_) => {
                self.replay = Some(packets);
                return Err(clone_error(why));
            }
        };
        tracing::debug!("{}: {why}; {} takes the stream over", self.name, next.name());
        for p in &packets {
            next.send(p)?;
        }
        self.steps.clear();
        self.session = None;
        self.fallback = Some(next);
        Ok(())
    }

    fn run_steps(&mut self) -> Result<()> {
        let steps = std::mem::take(&mut self.steps);
        for step in steps {
            match step {
                Step::Configure(f) => self.configure(&f)?,
                Step::Decode(job) => {
                    if let Err(e) = self.decode(&job) {
                        // refused before it has decoded any picture: the GPU doesn't decode this
                        // stream (NVIDIA's VP9 decoder refuses pictures under 128 lines), so the
                        // next decoder takes it with the packets sent so far
                        if !self.decoded && self.replay.is_some() {
                            return Err(e);
                        }
                        self.failed += 1;
                        tracing::warn!("{}: a picture couldn't be decoded, not shown: {e}", self.name);
                        if let Some(s) = self.session.as_mut()
                            && let Some(b) = s.broken.get_mut(job.surface as usize)
                        {
                            *b = true;
                        }
                    } else {
                        self.decoded = true;
                    }
                }
                Step::Show(s) => match self.show(s) {
                    Ok(Some(f)) => {
                        self.replay = None;
                        self.ready.push_back(f);
                    }
                    Ok(None) => {}
                    Err(e) => tracing::warn!("{}: a decoded picture was lost: {e}", self.name),
                },
            }
        }
        Ok(())
    }

    fn decode(&mut self, job: &DecodeJob) -> Result<()> {
        let s = self.session.as_mut().ok_or_else(|| Error::Invalid("a picture before the decoder was made".into()))?;
        let view = s.views.get(job.surface as usize).ok_or_else(|| Error::Invalid("no such surface".into()))?;
        let vc = &self.device.video_context;
        let start = Instant::now();
        loop {
            match unsafe { vc.DecoderBeginFrame(&s.decoder, view, 0, None) } {
                Ok(()) => break,
                Err(e) if e.code() == E_PENDING && start.elapsed() < BEGIN_LIMIT => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(e) => return Err(platform("the GPU wouldn't start a picture")(e)),
            }
        }
        let result = submit(s, vc, job);
        let end = unsafe { vc.DecoderEndFrame(&s.decoder) };
        result?;
        end.map_err(platform("the GPU wouldn't finish a picture"))?;
        if let Some(b) = s.broken.get_mut(job.surface as usize) {
            *b = false;
        }
        Ok(())
    }

    fn show(&mut self, shown: Shown) -> Result<Option<VideoFrame>> {
        let Some(s) = self.session.as_mut() else { return Ok(None) };
        if s.broken.get(shown.surface as usize).copied().unwrap_or(true) {
            return Ok(None);
        }
        let colour = picture_colour(self.track_colour, s.format.colour);
        let visible = s.format.visible;
        let (w, h) = (s.format.width, s.format.height);
        let pixels = if self.options.gpu {
            let t: TextureRef =
                self.device.copy_out(&s.pool, &s.surfaces, shown.surface as u32, w, h, s.dxgi, visible)?;
            Pixels::D3d11(t)
        } else {
            Pixels::Cpu(self.device.read_back(
                &mut s.staging,
                &s.surfaces,
                shown.surface as u32,
                w,
                h,
                s.dxgi,
                visible,
                self.options.keep_depth,
            )?)
        };
        Ok(Some(VideoFrame {
            pts: shown.pts,
            duration: shown.duration,
            image: Image { pixels, colour, width: visible.width, height: visible.height },
        }))
    }
}

/// Copies a job's buffers into the decoder's and submits them.
fn submit(s: &Session, vc: &windows::Win32::Graphics::Direct3D11::ID3D11VideoContext, job: &DecodeJob) -> Result<()> {
    let mut descs = Vec::with_capacity(job.buffers.len());
    for (kind, data) in &job.buffers {
        let kind_d3d = buffer_type(*kind);
        let mut size = 0u32;
        let mut at: *mut core::ffi::c_void = std::ptr::null_mut();
        unsafe { vc.GetDecoderBuffer(&s.decoder, kind_d3d, &mut size, &mut at) }
            .map_err(platform("the GPU's decoder gave no buffer"))?;
        let fits = !at.is_null() && data.len() <= size as usize;
        if fits {
            unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), at as *mut u8, data.len()) };
        }
        unsafe { vc.ReleaseDecoderBuffer(&s.decoder, kind_d3d) }
            .map_err(platform("the GPU's decoder didn't take a buffer back"))?;
        if !fits {
            return Err(Error::Invalid(format!("a {kind:?} buffer of {} bytes in the decoder's {size}", data.len())));
        }
        let mbs = if matches!(kind, BufferKind::SliceControl | BufferKind::Bitstream) { job.mbs } else { 0 };
        descs.push(D3D11_VIDEO_DECODER_BUFFER_DESC {
            BufferType: kind_d3d,
            DataSize: data.len() as u32,
            NumMBsInBuffer: mbs,
            ..Default::default()
        });
    }
    unsafe { vc.SubmitDecoderBuffers(&s.decoder, &descs) }.map_err(platform("the GPU's decoder refused a picture"))
}

fn buffer_type(kind: BufferKind) -> D3D11_VIDEO_DECODER_BUFFER_TYPE {
    match kind {
        BufferKind::PictureParameters => D3D11_VIDEO_DECODER_BUFFER_PICTURE_PARAMETERS,
        BufferKind::InverseQuantization => D3D11_VIDEO_DECODER_BUFFER_INVERSE_QUANTIZATION_MATRIX,
        BufferKind::SliceControl => D3D11_VIDEO_DECODER_BUFFER_SLICE_CONTROL,
        BufferKind::Bitstream => D3D11_VIDEO_DECODER_BUFFER_BITSTREAM,
        BufferKind::FilmGrain => D3D11_VIDEO_DECODER_BUFFER_FILM_GRAIN,
    }
}

/// The container's colour where it says, the stream's otherwise.
pub(crate) fn picture_colour(track: Colour, stream: Colour) -> Colour {
    Colour {
        primaries: if track.primaries == 2 { stream.primaries } else { track.primaries },
        transfer: if track.transfer == 2 { stream.transfer } else { track.transfer },
        matrix: if track.matrix == 2 { stream.matrix } else { track.matrix },
        full_range: track.full_range || stream.full_range,
    }
}

impl VideoDecoder for D3d11Decoder {
    fn name(&self) -> &str {
        self.fallback.as_ref().map_or(&self.name, |f| f.name())
    }

    fn send(&mut self, packet: &Packet) -> Result<()> {
        if let Some(f) = &mut self.fallback {
            return f.send(packet);
        }
        if let Some(kept) = &mut self.replay {
            if kept.len() < REPLAY_LIMIT {
                kept.push(packet.clone());
            } else {
                self.replay = None;
            }
        }
        let sent = self.codec.send(packet, &mut self.steps);
        let ran = self.run_steps();
        // a refusal before any picture was shown (the packet just kept is replayed too)
        let refused = match (&ran, &sent) {
            (Err(e), _) => Some(e),
            (Ok(()), Err(e @ Error::NoDecoder(_))) => Some(e),
            _ => None,
        };
        if let Some(e) = refused
            && self.replay.is_some()
        {
            let e = clone_error(e);
            if self.hand_over(&e).is_ok() {
                return Ok(());
            }
        }
        ran?;
        sent
    }

    fn receive(&mut self) -> Result<Option<VideoFrame>> {
        if let Some(f) = &mut self.fallback {
            return f.receive();
        }
        Ok(self.ready.pop_front())
    }

    fn flush(&mut self) -> Result<()> {
        if let Some(f) = &mut self.fallback {
            return f.flush();
        }
        self.codec.flush(&mut self.steps);
        match self.run_steps() {
            Err(e) if self.replay.is_some() => {
                if self.hand_over(&e).is_ok() {
                    return self.fallback.as_mut().expect("just made").flush();
                }
                Err(e)
            }
            r => r,
        }
    }

    fn reset(&mut self) -> Result<()> {
        if let Some(f) = &mut self.fallback {
            return f.reset();
        }
        if self.replay.is_some() {
            self.replay = Some(Vec::new());
        }
        self.codec.reset();
        self.steps.clear();
        self.ready.clear();
        if let Some(s) = self.session.as_mut() {
            s.broken.iter_mut().for_each(|b| *b = false);
        }
        Ok(())
    }
}

impl Drop for D3d11Decoder {
    fn drop(&mut self) {
        if self.failed > 0 {
            tracing::debug!(failed = self.failed, "{}: pictures that failed", self.name);
        }
    }
}

/// A copy of an error for the cases where one is reported twice.
fn clone_error(e: &Error) -> Error {
    match e {
        Error::NoDecoder(s) => Error::NoDecoder(s.clone()),
        Error::Invalid(s) => Error::Invalid(s.clone()),
        Error::Platform { what, status } => Error::Platform { what, status: *status },
        Error::Unsupported(f) => Error::Unsupported(*f),
        Error::Io(e) => Error::Io(std::io::Error::new(e.kind(), e.to_string())),
    }
}

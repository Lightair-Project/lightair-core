//! Decoding on Windows, the GPU first and nothing that needs a Store extension.
//!
//! Video is tried in this order:
//!
//! 1. Lightair's own Direct3D 11 video decoding ([`d3d11`]): it drives `ID3D11VideoDecoder`
//!    with its own header parsing and picture management ([`crate::decode::dxva`]) for H.264,
//!    HEVC (8/10/12-bit, 4:2:2 and 4:4:4 where the GPU offers them), MPEG-2, VP9 and AV1. Needs
//!    only the GPU's driver: no Media Foundation codec, so it works on Windows "N" editions and
//!    without Microsoft's HEVC extension. A stream it finds, at its first picture, to be one the
//!    GPU doesn't decode (VP9 4:4:4 or 12-bit, a depth the GPU lacks) is handed, with the packets
//!    sent so far, to the next decoder.
//! 2. Media Foundation's decoder transforms ([`mf`]): H.264, HEVC (with Microsoft's extension),
//!    VP9, AV1, MPEG-2 and MJPEG, fed Lightair's packets, on the same Direct3D 11 device.
//! 3. The software decoders (`decode::soft`), tried by `decode::video_decoder` after this.
//!
//! Audio: AAC (with HE-AAC), AC-3 and E-AC-3 through Media Foundation's decoders ([`audio`]); the
//! software AAC-LC decoder is the last resort when Media Foundation has none (an "N" edition
//! without the Media Feature Pack).
//!
//! Pictures come out as [`TextureRef`]s: a texture of their own on the device (copied out of the
//! decoder's surfaces, so the decoder never writes a picture the compositor still holds), shared
//! through an NT handle (on the engine's device too: the compositor draws on Direct3D 12).

use std::fmt;
use std::sync::{Arc, Mutex, Weak};

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Fence, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

use crate::decode::dxva::Rect;
use crate::decode::{AudioDecoder, VideoDecoder, VideoOptions};
use crate::packet::{Codec, Track};
use crate::{Error, Result};

pub mod audio;
pub mod d3d11;
pub mod device;
pub mod heif;
pub mod mf;

pub use device::set_device;

/// A decoded picture on a Direct3D 11 device: a texture held until the last clone is dropped,
/// then handed back to its decoder's pool.
#[derive(Clone)]
pub struct TextureRef {
    held: Arc<Held>,
}

struct Held {
    texture: Option<ID3D11Texture2D>,
    slice: u32,
    format: DXGI_FORMAT,
    size: (u32, u32),
    visible: Rect,
    shared: Option<HANDLE>,
    device: ID3D11Device,
    pool: Weak<Pool>,
    /// The fence value the GPU reaches once the picture is written, when it may not have yet.
    done: Option<(ID3D11Fence, u64)>,
}

impl Held {
    /// Waits (a few seconds at most) until the GPU has written the picture.
    fn wait(&self) {
        let Some((fence, value)) = &self.done else { return };
        if unsafe { fence.GetCompletedValue() } >= *value {
            return;
        }
        let Ok(event) = (unsafe { CreateEventW(None, false, false, None) }) else {
            // no event: wait by asking
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while unsafe { fence.GetCompletedValue() } < *value && std::time::Instant::now() < deadline {
                std::thread::yield_now();
            }
            return;
        };
        if unsafe { fence.SetEventOnCompletion(*value, event) }.is_ok() {
            unsafe { WaitForSingleObject(event, 2000) };
        }
        let _ = unsafe { CloseHandle(event) };
    }
}

// SAFETY: Direct3D 11 textures and devices are free-threaded objects; the devices Lightair
// decodes on are multithread-protected. The handle is only read.
unsafe impl Send for Held {}
unsafe impl Sync for Held {}

impl TextureRef {
    /// The texture.
    pub fn texture(&self) -> &ID3D11Texture2D {
        self.held.texture.as_ref().expect("a held texture")
    }

    /// The array slice the picture is in (0: decoded pictures are copied into textures of their
    /// own).
    pub fn array_slice(&self) -> u32 {
        self.held.slice
    }

    /// `DXGI_FORMAT_NV12`, `P010`, `P016`, `YUY2`, `Y210`, `Y216`, `AYUV`, `Y410` or `Y416`.
    pub fn dxgi_format(&self) -> DXGI_FORMAT {
        self.held.format
    }

    /// The texture's size (the decoder's coded size, larger than the picture).
    pub fn texture_size(&self) -> (u32, u32) {
        self.held.size
    }

    /// The part of the texture that is the picture: x, y, width, height.
    pub fn visible(&self) -> (u32, u32, u32, u32) {
        let v = self.held.visible;
        (v.x, v.y, v.width, v.height)
    }

    /// An NT handle another device opens the texture with (`ID3D11Device1::OpenSharedResource1`,
    /// or Direct3D 12's `OpenSharedHandle`), when the driver lets the format be shared.
    /// The GPU has finished writing it by the time this returns (it waits for that).
    pub fn shared_handle(&self) -> Option<HANDLE> {
        let shared = self.held.shared?;
        self.held.wait();
        Some(shared)
    }

    /// The device the texture is on.
    pub fn device(&self) -> &ID3D11Device {
        &self.held.device
    }
}

impl fmt::Debug for TextureRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TextureRef")
            .field("format", &self.held.format.0)
            .field("size", &self.held.size)
            .field("visible", &self.held.visible)
            .field("shared", &self.held.shared.is_some())
            .finish()
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let Some(texture) = self.texture.take() else { return };
        match self.pool.upgrade() {
            Some(pool) => pool.give_back(texture, self.shared.take()),
            None => {
                if let Some(h) = self.shared.take() {
                    let _ = unsafe { CloseHandle(h) };
                }
            }
        }
    }
}

/// Textures of one size and format, reused as frames are dropped.
pub(crate) struct Pool {
    free: Mutex<Vec<(ID3D11Texture2D, Option<HANDLE>)>>,
}

// SAFETY: as `Held`.
unsafe impl Send for Pool {}
unsafe impl Sync for Pool {}

impl Pool {
    pub(crate) fn new() -> Arc<Pool> {
        Arc::new(Pool { free: Mutex::new(Vec::new()) })
    }

    /// A free texture and its handle, if one is waiting.
    pub(crate) fn take(&self) -> Option<(ID3D11Texture2D, Option<HANDLE>)> {
        self.free.lock().unwrap_or_else(|e| e.into_inner()).pop()
    }

    fn give_back(&self, texture: ID3D11Texture2D, handle: Option<HANDLE>) {
        let mut free = self.free.lock().unwrap_or_else(|e| e.into_inner());
        // a few kept for reuse; the rest released
        if free.len() < 8 {
            free.push((texture, handle));
        } else if let Some(h) = handle {
            let _ = unsafe { CloseHandle(h) };
        }
    }

    /// Wraps a texture of this pool as a frame's.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn hold(
        self: &Arc<Pool>,
        texture: ID3D11Texture2D,
        shared: Option<HANDLE>,
        format: DXGI_FORMAT,
        size: (u32, u32),
        visible: Rect,
        device: ID3D11Device,
        done: Option<(ID3D11Fence, u64)>,
    ) -> TextureRef {
        TextureRef {
            held: Arc::new(Held {
                texture: Some(texture),
                slice: 0,
                format,
                size,
                visible,
                shared,
                device,
                pool: Arc::downgrade(self),
                done,
            }),
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        for (_, h) in self.free.get_mut().unwrap_or_else(|e| e.into_inner()).drain(..) {
            if let Some(h) = h {
                let _ = unsafe { CloseHandle(h) };
            }
        }
    }
}

/// The best Windows video decoder for a track: Lightair's own Direct3D 11 decoding, then Media
/// Foundation's. (`decode::video_decoder` tries the software decoders after these.)
pub fn video_decoder(track: &Track, options: VideoOptions) -> Result<Box<dyn VideoDecoder>> {
    match d3d11::open(track, options) {
        Ok(d) => return Ok(d),
        Err(e) => tracing::debug!("Direct3D 11 video decoding can't decode track {}: {e}", track.index),
    }
    match mf::open(track, options) {
        Ok(d) => Ok(d),
        Err(e) => {
            tracing::debug!("Media Foundation can't decode track {}: {e}", track.index);
            // a 4:2:2 or 4:4:4 picture, alpha: the format is the reason, not a missing decoder
            let plain = track.video.as_ref().is_some_and(|v| v.chroma_shift == (1, 1) && !v.alpha);
            Err(match track.codec {
                _ if !plain && matches!(e, Error::NoDecoder(_)) => e,
                Codec::Hevc => Error::NoDecoder(
                    "HEVC (this GPU has no HEVC decoder; Microsoft's \"HEVC Video Extensions\" would add one)".into(),
                ),
                _ => Error::NoDecoder(track.codec.name()),
            })
        }
    }
}

/// The Windows audio decoder for a track: Media Foundation's (AAC, AC-3, E-AC-3).
pub fn audio_decoder(track: &Track) -> Result<Box<dyn AudioDecoder>> {
    audio::open(track)
}

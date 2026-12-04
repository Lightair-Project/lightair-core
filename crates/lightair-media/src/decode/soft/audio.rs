//! Software audio decoders: MP3, FLAC, Vorbis and ALAC through symphonia's codecs, PCM in every
//! layout, Opus through a pure-Rust libopus. All give interleaved `f32` at the stream's own rate
//! (Opus at 48 kHz), with timestamps counted in samples.
//!
//! Output timestamps are contiguous: the first packet after a start or [`AudioDecoder::reset`]
//! sets where the sound begins (in samples at the output rate), every following run continues
//! from the last. A packet that fails to decode is dropped and the next one sets the position
//! again.

use std::collections::VecDeque;

use symphonia::core::audio::{Channels, Position};
use symphonia::core::codecs::audio::well_known::{
    CODEC_ID_AAC, CODEC_ID_ALAC, CODEC_ID_FLAC, CODEC_ID_MP3, CODEC_ID_VORBIS,
};
use symphonia::core::codecs::audio::{AudioCodecId, AudioCodecParameters, AudioDecoderOptions};
use symphonia::core::errors::Error as SymError;
use symphonia::core::packet::PacketRef;
use symphonia::core::units::{Duration, Timestamp};

use crate::decode::{AudioDecoder, AudioFrame};
use crate::packet::{Codec, Packet, PcmFormat, Track};
use crate::time::Timebase;
use crate::{Error, Result};

/// The decoder for a track; AAC only when `last_resort` is set.
pub fn decoder(track: &Track, last_resort: bool) -> Result<Box<dyn AudioDecoder>> {
    let info = track.audio.as_ref().ok_or_else(|| Error::Invalid("an audio track without audio info".into()))?;
    let (rate, channels) = (info.rate, info.channels);
    match &track.codec {
        Codec::Pcm(f) => Ok(Box::new(PcmDecoder::new(track, *f)?)),
        Codec::Opus => Ok(Box::new(OpusDecoder::new(track)?)),
        Codec::Mp3 => symphonia_decoder(track, "MP3", CODEC_ID_MP3, rate, channels, None),
        Codec::Flac => {
            let info =
                flac_streaminfo(&track.config).ok_or_else(|| Error::Invalid("FLAC without its stream info".into()))?;
            symphonia_decoder(track, "FLAC", CODEC_ID_FLAC, rate, channels, Some(info))
        }
        Codec::Alac => {
            let cookie = alac_cookie(&track.config);
            symphonia_decoder(track, "ALAC", CODEC_ID_ALAC, rate, channels, Some(cookie))
        }
        Codec::Vorbis => {
            if track.config.is_empty() {
                return Err(Error::Invalid("Vorbis without its headers".into()));
            }
            symphonia_decoder(track, "Vorbis", CODEC_ID_VORBIS, rate, channels, Some(track.config.to_vec()))
        }
        Codec::Aac if last_resort => {
            if track.config.len() < 2 {
                return Err(Error::Invalid("AAC without its AudioSpecificConfig".into()));
            }
            symphonia_decoder(track, "AAC", CODEC_ID_AAC, rate, channels, Some(track.config.to_vec()))
        }
        other => Err(Error::NoDecoder(other.name())),
    }
}

/// FLAC's STREAMINFO from a configuration record: the `fLaC` marker and metadata blocks, or the
/// bare 34 bytes.
fn flac_streaminfo(config: &[u8]) -> Option<Vec<u8>> {
    if config.len() == 34 {
        return Some(config.to_vec());
    }
    let mut rest = config.strip_prefix(b"fLaC").unwrap_or(config);
    while rest.len() >= 4 {
        let kind = rest[0] & 0x7F;
        let last = rest[0] & 0x80 != 0;
        let len = ((rest[1] as usize) << 16) | ((rest[2] as usize) << 8) | rest[3] as usize;
        let body = rest.get(4..4 + len)?;
        if kind == 0 && len >= 34 {
            return Some(body[..34].to_vec());
        }
        if last {
            break;
        }
        rest = &rest[4 + len..];
    }
    None
}

/// ALAC's 24-byte magic cookie, with the `size 'alac' version/flags` wrapper MP4 puts around it
/// taken off.
fn alac_cookie(config: &[u8]) -> Vec<u8> {
    let mut c = config;
    while c.len() > 24 && c.len() >= 12 && &c[4..8] == b"alac" {
        c = &c[12..];
    }
    c.to_vec()
}

fn positioned(channels: u16) -> Channels {
    match Position::from_count(u32::from(channels)) {
        Some(p) if channels <= 18 => Channels::Positioned(p),
        _ => Channels::Discrete(channels),
    }
}

fn symphonia_decoder(
    track: &Track,
    name: &'static str,
    codec: AudioCodecId,
    rate: u32,
    channels: u16,
    extra: Option<Vec<u8>>,
) -> Result<Box<dyn AudioDecoder>> {
    let mut p = AudioCodecParameters::new();
    p.for_codec(codec).with_sample_rate(rate);
    if channels > 0 {
        p.with_channels(positioned(channels));
    }
    if let Some(bits) = track.audio.as_ref().map(|a| a.bits).filter(|b| *b > 0) {
        p.with_bits_per_sample(u32::from(bits));
    }
    if let Some(e) = extra {
        p.with_extra_data(e.into_boxed_slice());
    }
    let inner = symphonia::default::get_codecs()
        .make_audio_decoder(&p, &AudioDecoderOptions::default().gapless(false))
        .map_err(|e| match e {
            SymError::Unsupported(_) => Error::NoDecoder(track.codec.name()),
            e => Error::Invalid(format!("{name}: {e}")),
        })?;
    Ok(Box::new(SymphoniaDecoder {
        name,
        inner,
        rate,
        timebase: track.timebase,
        queue: VecDeque::new(),
        next_pts: None,
    }))
}

/// Where the next run of samples starts: the packet's own time when nothing's been output since
/// a start or reset, else straight after the last run.
struct Clock {
    timebase: Timebase,
    rate: u32,
}

impl Clock {
    fn samples(&self, pts: i64) -> i64 {
        self.timebase.rescale(pts, Timebase::per_second(self.rate))
    }
}

struct SymphoniaDecoder {
    name: &'static str,
    inner: Box<dyn symphonia::core::codecs::audio::AudioDecoder>,
    rate: u32,
    timebase: Timebase,
    queue: VecDeque<AudioFrame>,
    next_pts: Option<i64>,
}

impl AudioDecoder for SymphoniaDecoder {
    fn name(&self) -> &str {
        self.name
    }

    fn send(&mut self, packet: &Packet) -> Result<()> {
        let clock = Clock { timebase: self.timebase, rate: self.rate };
        let start = *self.next_pts.get_or_insert_with(|| clock.samples(packet.pts));
        let dur = Duration::new(packet.duration.max(0) as u64);
        let pref = PacketRef::new(0, Timestamp::new(packet.pts), dur, &packet.data);
        match self.inner.decode_ref(&pref) {
            Ok(buf) => {
                let frames = buf.frames();
                if frames > 0 {
                    let spec = buf.spec();
                    let channels = spec.channels().count() as u16;
                    let rate = spec.rate();
                    let mut samples = Vec::new();
                    buf.copy_to_vec_interleaved::<f32>(&mut samples);
                    self.next_pts = Some(start + frames as i64);
                    self.queue.push_back(AudioFrame { pts: start, rate, channels, samples });
                }
                Ok(())
            }
            Err(SymError::DecodeError(e)) => {
                tracing::debug!("{}: dropped a damaged packet: {e}", self.name);
                self.next_pts = None;
                Ok(())
            }
            Err(SymError::IoError(e)) => {
                tracing::debug!("{}: dropped a short packet: {e}", self.name);
                self.next_pts = None;
                Ok(())
            }
            Err(e) => Err(Error::Invalid(format!("{}: {e}", self.name))),
        }
    }

    fn receive(&mut self) -> Result<Option<AudioFrame>> {
        Ok(self.queue.pop_front())
    }

    fn flush(&mut self) -> Result<()> {
        Ok(())
    }

    fn reset(&mut self) -> Result<()> {
        self.inner.reset();
        self.queue.clear();
        self.next_pts = None;
        Ok(())
    }
}

/// PCM in any of its layouts, converted straight to `f32`.
struct PcmDecoder {
    format: PcmFormat,
    channels: u16,
    clock: Clock,
    queue: VecDeque<AudioFrame>,
    next_pts: Option<i64>,
}

impl PcmDecoder {
    fn new(track: &Track, format: PcmFormat) -> Result<PcmDecoder> {
        let a = track.audio.as_ref().ok_or_else(|| Error::Invalid("PCM without audio info".into()))?;
        let ok = matches!((format.float, format.bits), (true, 32 | 64) | (false, 8 | 16 | 24 | 32));
        if !ok || a.channels == 0 {
            return Err(Error::NoDecoder(track.codec.name()));
        }
        Ok(PcmDecoder {
            format,
            channels: a.channels,
            clock: Clock { timebase: track.timebase, rate: a.rate },
            queue: VecDeque::new(),
            next_pts: None,
        })
    }

    fn convert(&self, data: &[u8]) -> Vec<f32> {
        let f = self.format;
        let width = usize::from(f.bits / 8);
        let n = data.len() / width;
        let n = n - n % usize::from(self.channels);
        let mut out = Vec::with_capacity(n);
        for chunk in data.chunks_exact(width).take(n) {
            let v = match (f.float, f.bits) {
                (true, 32) => {
                    let b = [chunk[0], chunk[1], chunk[2], chunk[3]];
                    if f.big_endian { f32::from_be_bytes(b) } else { f32::from_le_bytes(b) }
                }
                (true, _) => {
                    let mut b = [0u8; 8];
                    b.copy_from_slice(chunk);
                    (if f.big_endian { f64::from_be_bytes(b) } else { f64::from_le_bytes(b) }) as f32
                }
                (false, 8) => {
                    if f.signed {
                        f32::from(chunk[0] as i8) / 128.0
                    } else {
                        (f32::from(chunk[0]) - 128.0) / 128.0
                    }
                }
                (false, 16) => {
                    let b = [chunk[0], chunk[1]];
                    let v = if f.big_endian { i16::from_be_bytes(b) } else { i16::from_le_bytes(b) };
                    f32::from(v) / 32768.0
                }
                (false, 24) => {
                    let v = if f.big_endian {
                        i32::from_be_bytes([chunk[0], chunk[1], chunk[2], 0]) >> 8
                    } else {
                        i32::from_le_bytes([0, chunk[0], chunk[1], chunk[2]]) >> 8
                    };
                    v as f32 / 8_388_608.0
                }
                _ => {
                    let b = [chunk[0], chunk[1], chunk[2], chunk[3]];
                    let v = if f.big_endian { i32::from_be_bytes(b) } else { i32::from_le_bytes(b) };
                    (f64::from(v) / 2_147_483_648.0) as f32
                }
            };
            out.push(v);
        }
        out
    }
}

impl AudioDecoder for PcmDecoder {
    fn name(&self) -> &str {
        "PCM"
    }

    fn send(&mut self, packet: &Packet) -> Result<()> {
        let samples = self.convert(&packet.data);
        if samples.is_empty() {
            return Ok(());
        }
        let start = *self.next_pts.get_or_insert_with(|| self.clock.samples(packet.pts));
        self.next_pts = Some(start + (samples.len() / usize::from(self.channels)) as i64);
        self.queue.push_back(AudioFrame { pts: start, rate: self.clock.rate, channels: self.channels, samples });
        Ok(())
    }

    fn receive(&mut self) -> Result<Option<AudioFrame>> {
        Ok(self.queue.pop_front())
    }

    fn flush(&mut self) -> Result<()> {
        Ok(())
    }

    fn reset(&mut self) -> Result<()> {
        self.queue.clear();
        self.next_pts = None;
        Ok(())
    }
}

/// What the `OpusHead` (or an MP4 `dOps`) says.
struct OpusConfig {
    channels: u8,
    gain_q8: i16,
    family: u8,
    streams: u8,
    coupled: u8,
    mapping: Vec<u8>,
}

impl OpusConfig {
    fn parse(config: &[u8]) -> Option<OpusConfig> {
        // OpusHead is little-endian; MP4's dOps has the same fields big-endian, without the
        // magic and with the version first.
        let (le, b) = match config.strip_prefix(b"OpusHead") {
            Some(rest) => (true, rest),
            None => (false, config),
        };
        if b.len() < 11 {
            return None;
        }
        let channels = b[1];
        let gain_raw = [b[8], b[9]];
        let gain_q8 = if le { i16::from_le_bytes(gain_raw) } else { i16::from_be_bytes(gain_raw) };
        let family = b[10];
        if channels == 0 {
            return None;
        }
        if family == 0 {
            if channels > 2 {
                return None;
            }
            return Some(OpusConfig {
                channels,
                gain_q8,
                family,
                streams: 1,
                coupled: channels - 1,
                mapping: (0..channels).collect(),
            });
        }
        let streams = *b.get(11)?;
        let coupled = *b.get(12)?;
        let mapping = b.get(13..13 + usize::from(channels))?.to_vec();
        Some(OpusConfig { channels, gain_q8, family, streams, coupled, mapping })
    }

    /// For channel counts where Vorbis order (mapping family 1) differs from the WAV order every
    /// other decoder here uses: `out[i] = in[map[i]]`.
    fn reorder(&self) -> Option<&'static [usize]> {
        if self.family != 1 {
            return None;
        }
        match self.channels {
            3 => Some(&[0, 2, 1]),
            5 => Some(&[0, 2, 1, 3, 4]),
            6 => Some(&[0, 2, 1, 5, 3, 4]),
            7 => Some(&[0, 2, 1, 6, 5, 3, 4]),
            8 => Some(&[0, 2, 1, 7, 5, 6, 3, 4]),
            _ => None,
        }
    }
}

const OPUS_RATE: u32 = 48_000;
/// The longest Opus packet: 120 ms at 48 kHz.
const OPUS_MAX_FRAME: usize = 5760;

struct OpusDecoder {
    cfg: OpusConfig,
    st: *mut unsafe_libopus::OpusMSDecoder,
    gain: f32,
    clock: Clock,
    buf: Vec<f32>,
    queue: VecDeque<AudioFrame>,
    next_pts: Option<i64>,
}

// The decoder state is owned by this value alone and only touched through `&mut self`.
unsafe impl Send for OpusDecoder {}

impl OpusDecoder {
    fn new(track: &Track) -> Result<OpusDecoder> {
        let cfg =
            OpusConfig::parse(&track.config).ok_or_else(|| Error::Invalid("Opus without a usable OpusHead".into()))?;
        let st = Self::create(&cfg)?;
        Ok(OpusDecoder {
            gain: 10f32.powf(f32::from(cfg.gain_q8) / (20.0 * 256.0)),
            buf: vec![0.0; OPUS_MAX_FRAME * usize::from(cfg.channels)],
            cfg,
            st,
            clock: Clock { timebase: track.timebase, rate: OPUS_RATE },
            queue: VecDeque::new(),
            next_pts: None,
        })
    }

    fn create(cfg: &OpusConfig) -> Result<*mut unsafe_libopus::OpusMSDecoder> {
        let mut err = 0i32;
        // SAFETY: the mapping slice holds `channels` bytes, as the call needs.
        let st = unsafe {
            unsafe_libopus::opus_multistream_decoder_create(
                OPUS_RATE as i32,
                i32::from(cfg.channels),
                i32::from(cfg.streams),
                i32::from(cfg.coupled),
                cfg.mapping.as_ptr(),
                &mut err,
            )
        };
        if st.is_null() || err != 0 {
            return Err(Error::Invalid(format!("Opus decoder setup failed ({err})")));
        }
        Ok(st)
    }
}

impl Drop for OpusDecoder {
    fn drop(&mut self) {
        // SAFETY: `st` came from `opus_multistream_decoder_create` and isn't used afterwards.
        unsafe { unsafe_libopus::opus_multistream_decoder_destroy(self.st) };
    }
}

impl AudioDecoder for OpusDecoder {
    fn name(&self) -> &str {
        "Opus"
    }

    fn send(&mut self, packet: &Packet) -> Result<()> {
        if packet.data.is_empty() {
            return Ok(());
        }
        let ch = usize::from(self.cfg.channels);
        // SAFETY: `data` is valid for its length and `buf` holds `OPUS_MAX_FRAME` frames of
        // `channels` samples, the most a packet can decode to.
        let n = unsafe {
            unsafe_libopus::opus_multistream_decode_float(
                self.st,
                packet.data.as_ptr(),
                packet.data.len() as i32,
                self.buf.as_mut_ptr(),
                OPUS_MAX_FRAME as i32,
                0,
            )
        };
        if n < 0 {
            tracing::debug!("Opus: dropped a damaged packet ({n})");
            self.next_pts = None;
            return Ok(());
        }
        let n = n as usize;
        let start = *self.next_pts.get_or_insert_with(|| self.clock.samples(packet.pts));
        let mut samples = self.buf[..n * ch].to_vec();
        if let Some(map) = self.cfg.reorder() {
            let mut tmp = vec![0.0f32; ch];
            for frame in samples.chunks_exact_mut(ch) {
                for (i, m) in map.iter().enumerate() {
                    tmp[i] = frame[*m];
                }
                frame.copy_from_slice(&tmp);
            }
        }
        if self.cfg.gain_q8 != 0 {
            for s in &mut samples {
                *s *= self.gain;
            }
        }
        self.next_pts = Some(start + n as i64);
        self.queue.push_back(AudioFrame {
            pts: start,
            rate: OPUS_RATE,
            channels: u16::from(self.cfg.channels),
            samples,
        });
        Ok(())
    }

    fn receive(&mut self) -> Result<Option<AudioFrame>> {
        Ok(self.queue.pop_front())
    }

    fn flush(&mut self) -> Result<()> {
        Ok(())
    }

    /// A seek: the state is rebuilt, the next packet starts fresh (the stream's 80 ms pre-roll
    /// before the wanted sample is the reader's to send).
    fn reset(&mut self) -> Result<()> {
        let st = Self::create(&self.cfg)?;
        // SAFETY: the old state is replaced and never used again.
        unsafe { unsafe_libopus::opus_multistream_decoder_destroy(self.st) };
        self.st = st;
        self.queue.clear();
        self.next_pts = None;
        Ok(())
    }
}

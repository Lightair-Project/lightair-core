//! Audio files: WAV (also RF64/BW64), AIFF/AIFC, CAF, MP3, FLAC and ADTS AAC, read through
//! symphonia's format readers and handed out in Lightair's track and packet model.
//!
//! One audio track per file, with the timebase `1 / sample rate`. Packet timestamps count
//! samples from the first sample shown: an encoder's priming (MP3's LAME/Xing delay) comes out as
//! negative timestamps, and the track's `duration` leaves out the priming and the padding.
//! Seeking lands on the packet containing the time, backed up as far as the codec needs to
//! rebuild its state (MP3's bit reservoir and filter memory), at the packet's exact time.

use std::io::{Read, Seek, SeekFrom};
use std::sync::Mutex;

use bytes::Bytes;
use symphonia::core::audio::Channels;
use symphonia::core::codecs::CodecParameters;
use symphonia::core::codecs::audio::AudioCodecParameters;
use symphonia::core::codecs::audio::well_known::*;
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode as SymSeekMode, SeekTo, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::{MetadataOptions, StandardTag};
use symphonia::core::units::Timestamp;

use crate::demux::{Demuxer, Metadata, SeekMode, Source};
use crate::packet::{AudioInfo, Codec, Packet, PcmFormat, Track, TrackKind};
use crate::sniff::{self, Format};
use crate::time::Timebase;
use crate::{Error, Result};

/// Opens an audio file whose format [`crate::sniff`] has named.
pub fn open(mut src: Box<dyn Source>, format: Format) -> Result<Box<dyn Demuxer>> {
    let len = src.len();
    // RF64 and BW64 (WAV with 64-bit sizes) are read directly: symphonia's reader has no ds64.
    if format == Format::Wav {
        let mut tag = [0u8; 4];
        src.read_exact(&mut tag)?;
        src.seek(SeekFrom::Start(0))?;
        if &tag == b"RF64" || &tag == b"BW64" {
            return Ok(Box::new(Rf64Demuxer::open(src)?));
        }
    }
    // ADTS has no header of its own: the codec's configuration comes from the first frame's.
    let adts = if format == Format::Adts { adts_config(&mut *src)? } else { None };
    src.seek(SeekFrom::Start(0))?;

    let patch = if format == Format::Flac { flac_block_size_patch(&mut *src) } else { None };
    src.seek(SeekFrom::Start(0))?;
    let mss = MediaSourceStream::new(
        Box::new(Adapter { inner: Mutex::new(src), len, pos: 0, patch }),
        MediaSourceStreamOptions::default(),
    );
    let mut hint = Hint::new();
    hint.with_extension(match format {
        Format::Wav => "wav",
        Format::Aiff => "aiff",
        Format::Caf => "caf",
        Format::Mp3 => "mp3",
        Format::Flac => "flac",
        _ => "aac",
    });
    let mut reader = symphonia::default::get_probe()
        .probe(&hint, mss, FormatOptions::default(), MetadataOptions::default())
        .map_err(|e| map_err(e, format))?;

    let sym =
        reader.default_track(TrackType::Audio).ok_or_else(|| Error::Invalid("no audio in the file".into()))?.clone();
    let params = sym
        .codec_params
        .as_ref()
        .and_then(CodecParameters::audio)
        .ok_or_else(|| Error::Invalid("the audio's parameters are missing".into()))?;
    let rate = params
        .sample_rate
        .or(adts.map(|a| a.rate))
        .filter(|r| *r > 0)
        .ok_or_else(|| Error::Invalid("the sample rate is missing".into()))?;
    let channels = params
        .channels
        .as_ref()
        .map(Channels::count)
        .filter(|c| *c > 0)
        .or(adts.map(|a| a.channels as usize))
        .ok_or_else(|| Error::Invalid("the channel count is missing".into()))? as u16;
    let (codec, config) = convert_codec(params, adts)?;
    let priming = sym.delay.unwrap_or(0);
    let frame_samples = match codec {
        Codec::Mp3 => params.max_frames_per_packet.unwrap_or(1152) as u32,
        Codec::Aac => 1024,
        _ => 0,
    };
    let duration = sym.duration.map(|d| d.get() as i64).or(sym.num_frames.map(|n| n as i64));
    let track = Track {
        index: 0,
        id: u64::from(sym.id),
        kind: TrackKind::Audio,
        codec,
        config,
        alpha_config: None,
        timebase: Timebase::per_second(rate),
        duration,
        samples: None,
        video: None,
        audio: Some(AudioInfo {
            rate,
            channels,
            bits: params.bits_per_sample.unwrap_or(0) as u16,
            frame_samples,
            priming,
        }),
        language: sym.language.clone(),
        title: None,
        default: true,
    };

    let metadata = read_metadata(&mut *reader);
    Ok(Box::new(AudioFileDemuxer {
        format,
        reader,
        sym_track: sym.id,
        tracks: vec![track],
        metadata,
        at_end: false,
        duration_ns: duration.map(|d| Timebase::per_second(rate).to_ns(d)),
    }))
}

struct AudioFileDemuxer {
    format: Format,
    reader: Box<dyn FormatReader>,
    sym_track: u32,
    tracks: Vec<Track>,
    metadata: Metadata,
    /// A seek past the end: nothing more to read until the next seek.
    at_end: bool,
    duration_ns: Option<i64>,
}

impl Demuxer for AudioFileDemuxer {
    fn format(&self) -> Format {
        self.format
    }

    fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    fn duration_ns(&self) -> Option<i64> {
        self.duration_ns
    }

    fn select(&mut self, _tracks: &[usize]) {}

    fn read(&mut self) -> Result<Option<Packet>> {
        if self.at_end {
            return Ok(None);
        }
        loop {
            let p = match self.reader.next_packet() {
                Ok(Some(p)) => p,
                Ok(None) | Err(SymError::ResetRequired) => return Ok(None),
                // a file cut short (a WAV whose data chunk says more than is there): its whole
                // packets were given, the rest is not there
                Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    tracing::warn!("the audio file ends before its data should");
                    self.at_end = true;
                    return Ok(None);
                }
                Err(e) => return Err(map_err(e, self.format)),
            };
            if p.track_id != self.sym_track {
                continue;
            }
            let pts = p.pts.get();
            return Ok(Some(Packet {
                track: 0,
                pts,
                dts: pts,
                // `dur` is the whole block's length; the trims are for symphonia's own gapless output.
                duration: p.dur.get() as i64,
                keyframe: true,
                data: Bytes::from(p.data.into_vec()),
                alpha: None,
            }));
        }
    }

    /// Every packet of an audio file is a sync sample, so both modes land on the packet that
    /// holds `ts` (for MP3, a few packets before it, to rebuild the bit reservoir and the
    /// synthesis filter). The packets that follow are labelled exactly; the ones before `ts`
    /// are the decoder's warm-up, for the caller to drop after decoding.
    fn seek(&mut self, _track: usize, ts: i64, _mode: SeekMode) -> Result<i64> {
        let audio = self.tracks[0].audio.as_ref();
        let min = -i64::from(audio.map_or(0, |a| a.priming));
        let ts = ts.max(min);
        self.at_end = false;
        // MP3's synthesis filter carries over from the frame before, on top of the bit reservoir
        // the reader backs up for: one more frame, so the first samples at `ts` are exact.
        let warm = if self.tracks[0].codec == Codec::Mp3 { audio.map_or(0, |a| i64::from(a.frame_samples)) } else { 0 };
        // Accurate: the reader walks the frame headers from the start, so the packet's time is
        // exact for any file (the coarse mode guesses it from the byte offset, which is off for
        // variable bit rates and files with a tag frame, and labels the samples a frame or more
        // early).
        let target = (ts - warm).max(min);
        match self
            .reader
            .seek(SymSeekMode::Accurate, SeekTo::Timestamp { ts: Timestamp::new(target), track_id: self.sym_track })
        {
            Ok(done) => Ok(done.actual_ts.get()),
            Err(SymError::SeekError(symphonia::core::errors::SeekErrorKind::OutOfRange)) => {
                self.at_end = true;
                Ok(ts)
            }
            Err(e) => Err(map_err(e, self.format)),
        }
    }

    fn metadata(&self) -> Metadata {
        self.metadata.clone()
    }
}

fn map_err(e: SymError, format: Format) -> Error {
    match e {
        SymError::IoError(e) => Error::Io(e),
        SymError::DecodeError(s) => Error::Invalid(s.to_string()),
        SymError::Unsupported(_) => Error::Unsupported(format),
        SymError::SeekError(k) => Error::Invalid(format!("can't seek: {k:?}")),
        other => Error::Invalid(other.to_string()),
    }
}

/// Title, artist and encoder from the file's tags (ID3, Vorbis comments, RIFF INFO…).
fn read_metadata(reader: &mut dyn FormatReader) -> Metadata {
    let mut m = Metadata::default();
    let mut log = reader.metadata();
    let Some(rev) = log.skip_to_latest() else { return m };
    for tag in &rev.media.tags {
        match &tag.std {
            Some(StandardTag::TrackTitle(v)) if m.title.is_none() => m.title = Some(v.to_string()),
            Some(StandardTag::Artist(v)) if m.artist.is_none() => m.artist = Some(v.to_string()),
            Some(StandardTag::Encoder(v)) | Some(StandardTag::EncodedBy(v)) if m.encoder.is_none() => {
                m.encoder = Some(v.to_string())
            }
            Some(StandardTag::EncodingDate(v)) | Some(StandardTag::RecordingDate(v)) if m.created.is_none() => {
                m.created = Some(v.to_string())
            }
            _ => {}
        }
    }
    m
}

/// How a PCM codec id stores its samples.
fn pcm_format(id: symphonia::core::codecs::audio::AudioCodecId) -> Option<PcmFormat> {
    let (bits, float, big_endian, signed) = match id {
        CODEC_ID_PCM_S32LE => (32, false, false, true),
        CODEC_ID_PCM_S32BE => (32, false, true, true),
        CODEC_ID_PCM_S24LE => (24, false, false, true),
        CODEC_ID_PCM_S24BE => (24, false, true, true),
        CODEC_ID_PCM_S16LE => (16, false, false, true),
        CODEC_ID_PCM_S16BE => (16, false, true, true),
        CODEC_ID_PCM_S8 => (8, false, false, true),
        CODEC_ID_PCM_U8 => (8, false, false, false),
        CODEC_ID_PCM_F32LE => (32, true, false, true),
        CODEC_ID_PCM_F32BE => (32, true, true, true),
        CODEC_ID_PCM_F64LE => (64, true, false, true),
        CODEC_ID_PCM_F64BE => (64, true, true, true),
        _ => return None,
    };
    Some(PcmFormat { bits, float, big_endian, signed })
}

/// Our codec and its configuration record for symphonia's.
fn convert_codec(params: &AudioCodecParameters, adts: Option<AdtsConfig>) -> Result<(Codec, Bytes)> {
    if let Some(p) = pcm_format(params.codec) {
        return Ok((Codec::Pcm(p), Bytes::new()));
    }
    Ok(match params.codec {
        CODEC_ID_MP3 => (Codec::Mp3, Bytes::new()),
        CODEC_ID_MP2 => (Codec::Unknown("MP2".into()), Bytes::new()),
        CODEC_ID_MP1 => (Codec::Unknown("MP1".into()), Bytes::new()),
        CODEC_ID_FLAC => {
            // "fLaC", then metadata blocks: STREAMINFO alone, flagged as the last.
            let info = params.extra_data.as_deref().unwrap_or(&[]);
            let mut c = Vec::with_capacity(8 + info.len());
            c.extend_from_slice(b"fLaC");
            c.extend_from_slice(&[0x80, 0, 0, info.len() as u8]);
            c.extend_from_slice(info);
            (Codec::Flac, Bytes::from(c))
        }
        CODEC_ID_ALAC => (Codec::Alac, Bytes::from(params.extra_data.as_deref().unwrap_or(&[]).to_vec())),
        CODEC_ID_AAC => {
            let a = adts.ok_or_else(|| Error::Invalid("AAC without a first frame header".into()))?;
            (Codec::Aac, Bytes::copy_from_slice(&a.audio_specific_config()))
        }
        CODEC_ID_PCM_ALAW => (Codec::Unknown("A-law".into()), Bytes::new()),
        CODEC_ID_PCM_MULAW => (Codec::Unknown("mu-law".into()), Bytes::new()),
        other => (Codec::Unknown(format!("audio {other}")), Bytes::new()),
    })
}

/// What an ADTS frame header says about the stream.
#[derive(Clone, Copy)]
struct AdtsConfig {
    /// The MPEG-4 audio object type (2 is AAC-LC).
    object_type: u8,
    freq_index: u8,
    channel_config: u8,
    rate: u32,
    channels: u16,
}

impl AdtsConfig {
    /// The two-byte AudioSpecificConfig for it.
    fn audio_specific_config(&self) -> [u8; 2] {
        let v = (u16::from(self.object_type) << 11)
            | (u16::from(self.freq_index) << 7)
            | (u16::from(self.channel_config) << 3);
        v.to_be_bytes()
    }
}

/// Finds the first ADTS frame (after an ID3v2 tag) and reads its configuration.
fn adts_config(src: &mut dyn Source) -> Result<Option<AdtsConfig>> {
    const RATES: [u32; 13] = [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350];
    src.seek(SeekFrom::Start(0))?;
    let mut head = vec![0u8; 16 << 10];
    let mut n = 0;
    while n < head.len() {
        let r = src.read(&mut head[n..])?;
        if r == 0 {
            break;
        }
        n += r;
    }
    head.truncate(n);
    let mut start = sniff::id3v2_len(&head).unwrap_or(0);
    if start >= head.len() {
        src.seek(SeekFrom::Start(start as u64))?;
        head.clear();
        head.resize(16 << 10, 0);
        let mut n = 0;
        while n < head.len() {
            let r = src.read(&mut head[n..])?;
            if r == 0 {
                break;
            }
            n += r;
        }
        head.truncate(n);
        start = 0;
    }
    let data = &head[start.min(head.len())..];
    for o in 0..data.len().saturating_sub(7) {
        let h = &data[o..];
        if sniff::adts_frame_len(h).is_none() {
            continue;
        }
        let profile = h[2] >> 6;
        let freq_index = (h[2] >> 2) & 0x0F;
        let channel_config = ((h[2] & 1) << 2) | (h[3] >> 6);
        let channels = match channel_config {
            0 => 2,
            7 => 8,
            c => u16::from(c),
        };
        return Ok(Some(AdtsConfig {
            object_type: profile + 1,
            freq_index,
            channel_config,
            rate: RATES[freq_index as usize],
            channels,
        }));
    }
    Ok(None)
}

/// A [`Source`] as symphonia's media source (which must be `Sync`).
struct Adapter {
    inner: Mutex<Box<dyn Source>>,
    len: Option<u64>,
    /// The read position, for `patch`.
    pos: u64,
    /// Bytes to show in place of the file's own, at an offset.
    patch: Option<(u64, [u8; 2])>,
}

impl Read for Adapter {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.get_mut().unwrap_or_else(|e| e.into_inner()).read(buf)?;
        if let Some((at, bytes)) = self.patch {
            for (i, b) in bytes.iter().enumerate() {
                let o = at + i as u64;
                if o >= self.pos && o < self.pos + n as u64 {
                    buf[(o - self.pos) as usize] = *b;
                }
            }
        }
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for Adapter {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        let p = self.inner.get_mut().unwrap_or_else(|e| e.into_inner()).seek(pos)?;
        self.pos = p;
        Ok(p)
    }
}

/// A FLAC file whose STREAMINFO gives different minimum and maximum block sizes but whose frames
/// say they are fixed-size (some writers put the short last block in the minimum): the frame
/// header's blocking-strategy bit is what counts, so the minimum is shown as the maximum.
fn flac_block_size_patch(src: &mut dyn Source) -> Option<(u64, [u8; 2])> {
    src.seek(SeekFrom::Start(0)).ok()?;
    let mut head = [0u8; 10];
    src.read_exact(&mut head).ok()?;
    let mut at = 0u64;
    if &head[..3] == b"ID3" {
        let size = head[6..10].iter().fold(0u64, |a, &b| (a << 7) | u64::from(b & 0x7F));
        at = 10 + size + if head[5] & 0x10 != 0 { 10 } else { 0 };
    }
    src.seek(SeekFrom::Start(at)).ok()?;
    let mut tag = [0u8; 4];
    src.read_exact(&mut tag).ok()?;
    if &tag != b"fLaC" {
        return None;
    }
    let mut pos = at + 4;
    let mut info_at = None;
    loop {
        let mut h = [0u8; 4];
        src.read_exact(&mut h).ok()?;
        let len = u64::from(u32::from_be_bytes([0, h[1], h[2], h[3]]));
        if h[0] & 0x7F == 0 && len >= 34 && info_at.is_none() {
            info_at = Some(pos + 4);
        }
        pos += 4 + len;
        if h[0] & 0x80 != 0 {
            break;
        }
        src.seek(SeekFrom::Start(pos)).ok()?;
    }
    let info_at = info_at?;
    src.seek(SeekFrom::Start(info_at)).ok()?;
    let mut sizes = [0u8; 4];
    src.read_exact(&mut sizes).ok()?;
    if sizes[..2] == sizes[2..] {
        return None;
    }
    src.seek(SeekFrom::Start(pos)).ok()?;
    let mut frame = [0u8; 2];
    src.read_exact(&mut frame).ok()?;
    // sync code 0b11111111111110, then the reserved bit and the blocking strategy (0: fixed)
    if frame[0] == 0xFF && frame[1] == 0xF8 { Some((info_at, [sizes[2], sizes[3]])) } else { None }
}

impl MediaSource for Adapter {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        self.len
    }
}

/// A WAV file with 64-bit sizes (RF64, BW64), PCM or float, read straight from the data chunk.
struct Rf64Demuxer {
    src: Box<dyn Source>,
    tracks: Vec<Track>,
    data_start: u64,
    /// Whole frames in the data chunk.
    frames: u64,
    block_align: usize,
    /// The next frame to read.
    pos: u64,
}

/// Frames per packet.
const RF64_PACKET_FRAMES: u64 = 4096;

impl Rf64Demuxer {
    fn open(mut src: Box<dyn Source>) -> Result<Rf64Demuxer> {
        let bad = |what: &str| Error::Invalid(format!("RF64: {what}"));
        let mut head = [0u8; 12];
        src.read_exact(&mut head)?;
        if &head[8..12] != b"WAVE" {
            return Err(bad("not a WAVE file"));
        }
        let mut data_size_64 = None;
        let mut fmt: Option<[u8; 40]> = None;
        let mut fmt_len = 0;
        loop {
            let mut ch = [0u8; 8];
            if src.read_exact(&mut ch).is_err() {
                return Err(bad("no data chunk"));
            }
            let id = [ch[0], ch[1], ch[2], ch[3]];
            let size32 = u32::from_le_bytes([ch[4], ch[5], ch[6], ch[7]]);
            match &id {
                b"ds64" => {
                    let mut b = vec![0u8; size32 as usize];
                    src.read_exact(&mut b)?;
                    if b.len() < 16 {
                        return Err(bad("short ds64"));
                    }
                    data_size_64 = Some(u64::from_le_bytes(b[8..16].try_into().unwrap()));
                }
                b"fmt " => {
                    let n = (size32 as usize).min(40);
                    let mut b = [0u8; 40];
                    src.read_exact(&mut b[..n])?;
                    src.seek(SeekFrom::Current(i64::from(size32) - n as i64))?;
                    fmt = Some(b);
                    fmt_len = n;
                }
                b"data" => {
                    let data_start = src.stream_position()?;
                    let size = if size32 == u32::MAX { data_size_64.unwrap_or(0) } else { u64::from(size32) };
                    let f = fmt.ok_or_else(|| bad("data before fmt"))?;
                    if fmt_len < 16 {
                        return Err(bad("short fmt"));
                    }
                    return Self::finish(src, data_start, size, &f);
                }
                _ => {
                    let size = if &id == b"JUNK" || size32 != u32::MAX { u64::from(size32) } else { 0 };
                    src.seek(SeekFrom::Current((size + (size & 1)) as i64))?;
                }
            }
            if matches!(&id, b"ds64" | b"fmt ") && size32 & 1 == 1 {
                src.seek(SeekFrom::Current(1))?;
            }
        }
    }

    fn finish(src: Box<dyn Source>, data_start: u64, size: u64, f: &[u8; 40]) -> Result<Rf64Demuxer> {
        let u16at = |o: usize| u16::from_le_bytes([f[o], f[o + 1]]);
        let mut tag = u16at(0);
        let channels = u16at(2);
        let rate = u32::from_le_bytes([f[4], f[5], f[6], f[7]]);
        let block_align = usize::from(u16at(12));
        let bits = u16at(14);
        if tag == 0xFFFE {
            // WAVE_FORMAT_EXTENSIBLE: the sample format is the sub-format GUID's first field.
            tag = u16at(24);
        }
        if channels == 0 || rate == 0 || block_align == 0 {
            return Err(Error::Invalid("RF64: bad fmt".into()));
        }
        let float = match (tag, bits) {
            (1, 8 | 16 | 24 | 32) => false,
            (3, 32 | 64) => true,
            _ => return Err(Error::Unsupported(Format::Wav)),
        };
        let size = match src.len() {
            Some(len) => size.min(len.saturating_sub(data_start)),
            None => size,
        };
        let frames = size / block_align as u64;
        let tb = Timebase::per_second(rate);
        let track = Track {
            index: 0,
            id: 1,
            kind: TrackKind::Audio,
            codec: Codec::Pcm(PcmFormat { bits, float, big_endian: false, signed: bits > 8 }),
            config: Bytes::new(),
            alpha_config: None,
            timebase: tb,
            duration: Some(frames as i64),
            samples: Some(frames.div_ceil(RF64_PACKET_FRAMES)),
            video: None,
            audio: Some(AudioInfo { rate, channels, bits, frame_samples: 0, priming: 0 }),
            language: None,
            title: None,
            default: true,
        };
        Ok(Rf64Demuxer { src, tracks: vec![track], data_start, frames, block_align, pos: 0 })
    }
}

impl Demuxer for Rf64Demuxer {
    fn format(&self) -> Format {
        Format::Wav
    }

    fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    fn duration_ns(&self) -> Option<i64> {
        self.tracks[0].duration.map(|d| self.tracks[0].timebase.to_ns(d))
    }

    fn select(&mut self, _tracks: &[usize]) {}

    fn read(&mut self) -> Result<Option<Packet>> {
        if self.pos >= self.frames {
            return Ok(None);
        }
        let n = RF64_PACKET_FRAMES.min(self.frames - self.pos);
        let mut data = vec![0u8; n as usize * self.block_align];
        self.src.seek(SeekFrom::Start(self.data_start + self.pos * self.block_align as u64))?;
        self.src.read_exact(&mut data)?;
        let pts = self.pos as i64;
        self.pos += n;
        Ok(Some(Packet {
            track: 0,
            pts,
            dts: pts,
            duration: n as i64,
            keyframe: true,
            data: Bytes::from(data),
            alpha: None,
        }))
    }

    fn seek(&mut self, _track: usize, ts: i64, _mode: SeekMode) -> Result<i64> {
        self.pos = (ts.max(0) as u64).min(self.frames);
        Ok(self.pos as i64)
    }
}

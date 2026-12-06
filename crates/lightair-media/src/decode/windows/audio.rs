//! Audio through Media Foundation's decoder transforms: AAC (LC and HE-AAC, raw frames with the
//! AudioSpecificConfig), AC-3 and E-AC-3. Output is 32-bit float (16-bit PCM converted when a
//! decoder gives only that), at the rate and channel count the decoder reports.
//!
//! Times are the decoder's own output times (the packets' times carried through its delay) in
//! samples at the output rate, like the other audio decoders: a run within a millisecond of
//! where the last one ended continues it. Media Foundation's AC-3 and E-AC-3 decoder gives its
//! sound 32 samples after the time it stamps (at every rate and channel count, against FFmpeg's
//! decoder and the source); those times are moved back by that much.

use std::collections::VecDeque;

use windows::Win32::Media::MediaFoundation::{
    IMFMediaType, IMFSample, IMFTransform, MF_MT_AAC_PAYLOAD_TYPE, MF_MT_AUDIO_BITS_PER_SAMPLE,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_MT_USER_DATA,
    MFAudioFormat_AAC, MFAudioFormat_Dolby_AC3, MFAudioFormat_Dolby_DDPlus, MFAudioFormat_Float, MFAudioFormat_PCM,
    MFCreateMediaType, MFMediaType_Audio, MFT_CATEGORY_AUDIO_DECODER, MFT_MESSAGE_COMMAND_DRAIN,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
};
use windows::core::GUID;

use super::device::platform;
use super::mf::{Mf, Output, memory_sample, process_output, transform};
use crate::decode::{AudioDecoder, AudioFrame};
use crate::packet::{Codec, Packet, Track};
use crate::time::Timebase;
use crate::{Error, Result};

/// A Media Foundation decoder for an audio track (AAC, AC-3, E-AC-3).
pub fn open(track: &Track) -> Result<Box<dyn AudioDecoder>> {
    let sub = match track.codec {
        Codec::Aac => MFAudioFormat_AAC,
        Codec::Ac3 => MFAudioFormat_Dolby_AC3,
        Codec::Eac3 => MFAudioFormat_Dolby_DDPlus,
        _ => return Err(Error::NoDecoder(track.codec.name())),
    };
    let info = track.audio.as_ref().ok_or_else(|| Error::Invalid("an audio track without sound".into()))?;
    let mf = Mf::start()?;
    let mft = transform(MFT_CATEGORY_AUDIO_DECODER, MFMediaType_Audio, sub)
        .ok_or_else(|| Error::NoDecoder(track.codec.name()))?;
    let (rate, channels) = if track.codec == Codec::Aac {
        // the core rate and channels of the AudioSpecificConfig (the decoder doubles for SBR)
        crate::headers::aac::parse_asc(&track.config).map_or((info.rate, info.channels), |a| (a.rate, a.channels))
    } else {
        (info.rate, info.channels)
    };
    let what = "Media Foundation's audio decoder refused the stream";
    unsafe {
        let input: IMFMediaType = MFCreateMediaType().map_err(platform(what))?;
        input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).map_err(platform(what))?;
        input.SetGUID(&MF_MT_SUBTYPE, &sub).map_err(platform(what))?;
        input.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate).map_err(platform(what))?;
        input.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels.max(1) as u32).map_err(platform(what))?;
        if track.codec == Codec::Aac {
            // raw AAC frames; the tail of HEAACWAVEINFO, then the AudioSpecificConfig
            input.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0).map_err(platform(what))?;
            let mut user = vec![0u8; 12];
            user[2] = 0xfe;
            user.extend_from_slice(&track.config);
            input.SetBlob(&MF_MT_USER_DATA, &user).map_err(platform(what))?;
        }
        mft.SetInputType(0, &input, 0).map_err(platform(what))?;
    }
    let mut d = MfAudioDecoder {
        name: format!("Media Foundation {}", track.codec.name()),
        _mf: mf,
        mft,
        timebase: track.timebase,
        rate,
        channels,
        float: true,
        late: if matches!(track.codec, Codec::Ac3 | Codec::Eac3) { AC3_LATE } else { 0 },
        next: None,
        ready: VecDeque::new(),
    };
    d.choose_output()?;
    unsafe {
        let _ = d.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
        let _ = d.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
    }
    Ok(Box::new(d))
}

/// How many samples Media Foundation's AC-3 and E-AC-3 decoder's sound comes after its times.
const AC3_LATE: i64 = 32;

/// Audio decoded by a Media Foundation transform.
pub struct MfAudioDecoder {
    name: String,
    _mf: Mf,
    mft: IMFTransform,
    timebase: Timebase,
    rate: u32,
    channels: u16,
    /// Float output (else 16-bit PCM).
    float: bool,
    /// How many samples the decoder's sound comes after the times it stamps.
    late: i64,
    /// The next sample's time, in samples at `rate`.
    next: Option<i64>,
    ready: VecDeque<AudioFrame>,
}

// SAFETY: the transform is used from one thread at a time.
unsafe impl Send for MfAudioDecoder {}

impl MfAudioDecoder {
    /// Float output if offered, else 16-bit PCM; the rate and channels it gives.
    fn choose_output(&mut self) -> Result<()> {
        let mut types = Vec::new();
        for i in 0..64 {
            let Ok(t) = (unsafe { self.mft.GetOutputAvailableType(0, i) }) else { break };
            types.push(t);
        }
        let is = |t: &IMFMediaType, g: GUID| unsafe { t.GetGUID(&MF_MT_SUBTYPE) }.is_ok_and(|s| s == g);
        let pcm16 = |t: &&IMFMediaType| {
            is(t, MFAudioFormat_PCM) && unsafe { t.GetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE) }.is_ok_and(|b| b == 16)
        };
        let pick = types
            .iter()
            .find(|t| is(t, MFAudioFormat_Float))
            .or_else(|| types.iter().find(pcm16))
            .ok_or_else(|| Error::NoDecoder("audio (no float or 16-bit output)".into()))?;
        unsafe { self.mft.SetOutputType(0, pick, 0) }
            .map_err(platform("Media Foundation's audio decoder refused its own output"))?;
        self.float = is(pick, MFAudioFormat_Float);
        if let Ok(r) = unsafe { pick.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND) } {
            self.rate = r;
        }
        if let Ok(c) = unsafe { pick.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS) } {
            self.channels = c as u16;
        }
        Ok(())
    }

    fn drain(&mut self) -> Result<()> {
        for _ in 0..256 {
            match process_output(&self.mft)? {
                Output::NeedMore => return Ok(()),
                Output::StreamChange => self.choose_output()?,
                Output::Sample(s) => self.take(&s)?,
            }
        }
        Ok(())
    }

    fn take(&mut self, sample: &IMFSample) -> Result<()> {
        let buffer = unsafe { sample.ConvertToContiguousBuffer() }.map_err(platform("decoded sound can't be read"))?;
        let mut at: *mut u8 = std::ptr::null_mut();
        let mut len = 0u32;
        unsafe { buffer.Lock(&mut at, None, Some(&mut len)) }.map_err(platform("decoded sound can't be read"))?;
        let bytes = unsafe { std::slice::from_raw_parts(at, len as usize) };
        let samples: Vec<f32> = if self.float {
            bytes.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect()
        } else {
            bytes.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b) as f32 / 32768.0).collect()
        };
        let _ = unsafe { buffer.Unlock() };
        let channels = self.channels.max(1);
        let frames = samples.len() / channels as usize;
        if frames == 0 {
            return Ok(());
        }
        // the decoder's own time for the run (it carries the packets' times through its delay),
        // counted on from the last run when within a millisecond of it
        let stamped = unsafe { sample.GetSampleTime() }
            .ok()
            .map(|t| Timebase::per_second(10_000_000).rescale(t, Timebase::per_second(self.rate)) - self.late);
        let pts = match (self.next, stamped) {
            (Some(n), Some(t)) if (n - t).abs() <= self.rate as i64 / 1000 => n,
            (_, Some(t)) => t,
            (Some(n), None) => n,
            (None, None) => 0,
        };
        self.next = Some(pts + frames as i64);
        self.ready.push_back(AudioFrame { pts, rate: self.rate, channels, samples });
        Ok(())
    }
}

impl AudioDecoder for MfAudioDecoder {
    fn name(&self) -> &str {
        &self.name
    }

    fn send(&mut self, packet: &Packet) -> Result<()> {
        if packet.data.is_empty() {
            return Ok(());
        }
        let hns = self.timebase.rescale(packet.pts, Timebase::per_second(10_000_000));
        let sample = memory_sample(&packet.data, hns, 0)?;
        if let Err(e) = unsafe { self.mft.ProcessInput(0, &sample, 0) } {
            self.drain()?;
            if let Err(e2) = unsafe { self.mft.ProcessInput(0, &sample, 0) } {
                tracing::warn!("{}: a packet couldn't be decoded, skipped: {e} / {e2}", self.name);
            }
        }
        self.drain()
    }

    fn receive(&mut self) -> Result<Option<AudioFrame>> {
        Ok(self.ready.pop_front())
    }

    fn flush(&mut self) -> Result<()> {
        unsafe { self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0) }
            .map_err(platform("Media Foundation's audio decoder wouldn't finish"))?;
        self.drain()?;
        // the samples it keeps back aren't given at the end: silence in their place, so the sound
        // lasts as long as the stream
        if let Some(pts) = self.next.filter(|_| self.late > 0) {
            let channels = self.channels.max(1);
            let samples = vec![0.0; self.late as usize * channels as usize];
            self.next = Some(pts + self.late);
            self.ready.push_back(AudioFrame { pts, rate: self.rate, channels, samples });
        }
        Ok(())
    }

    fn reset(&mut self) -> Result<()> {
        let _ = unsafe { self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) };
        self.ready.clear();
        self.next = None;
        Ok(())
    }
}

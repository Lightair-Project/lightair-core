//! Sound through AudioToolbox's `AudioConverter`: AAC (LC, HE-AAC v1 and v2), ALAC, and AC-3
//! and E-AC-3 where the system has their decoders.
//!
//! Each packet is decoded as it's sent, to interleaved 32-bit float at the stream's own rate and
//! channel count (HE-AAC: the rate and channels after SBR and parametric stereo). A run's time
//! is the packet's, in samples at that rate, so the priming before 0 comes out with negative
//! times for the reader to trim. More than two channels come in WAVE order (L R C LFE, then the
//! surrounds).

use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr::{self, NonNull};

use objc2_audio_toolbox::{
    AudioConverterDispose, AudioConverterFillComplexBuffer, AudioConverterNew, AudioConverterRef, AudioConverterReset,
    AudioConverterSetProperty, AudioFormatGetProperty, AudioFormatGetPropertyInfo, AudioFormatInfo,
    kAudioConverterDecompressionMagicCookie, kAudioConverterOutputChannelLayout, kAudioFormatProperty_DecodeFormatIDs,
    kAudioFormatProperty_FormatInfo, kAudioFormatProperty_FormatList,
};
use objc2_core_audio_types::{
    AudioBuffer, AudioBufferList, AudioChannelBitmap, AudioChannelDescription, AudioChannelFlags, AudioChannelLayout,
    AudioFormatListItem, AudioStreamBasicDescription, AudioStreamPacketDescription,
    kAudioChannelLayoutTag_UseChannelBitmap, kAudioFormatAC3, kAudioFormatAppleLossless, kAudioFormatEnhancedAC3,
    kAudioFormatFlagIsFloat, kAudioFormatFlagIsPacked, kAudioFormatLinearPCM, kAudioFormatMPEG4AAC,
    kAudioFormatMPEG4AAC_HE, kAudioFormatMPEG4AAC_HE_V2,
};

use crate::decode::{AudioDecoder, AudioFrame};
use crate::packet::{Codec, Packet, Track};
use crate::time::Timebase;
use crate::{Error, Result};

/// The input callback's "no more for now": any non-zero status the converter passes back.
const NO_DATA_NOW: i32 = i32::from_be_bytes(*b"more");

/// Opens a decoder for `track`, or says why AudioToolbox can't decode it.
pub(super) fn open(track: &Track) -> Result<Box<dyn AudioDecoder>> {
    let audio = track.audio.as_ref().ok_or_else(|| Error::Invalid("a sound track without sound".into()))?;
    let no_decoder = || Error::NoDecoder(track.codec.name());
    let (id, cookie) = match &track.codec {
        Codec::Aac => (kAudioFormatMPEG4AAC, aac_cookie(&track.config)),
        Codec::Alac => (kAudioFormatAppleLossless, track.config.to_vec()),
        Codec::Ac3 => (kAudioFormatAC3, Vec::new()),
        Codec::Eac3 => (kAudioFormatEnhancedAC3, Vec::new()),
        _ => return Err(no_decoder()),
    };
    if !can_decode(id) {
        return Err(no_decoder());
    }
    let mut input = AudioStreamBasicDescription {
        mSampleRate: audio.rate as f64,
        mFormatID: id,
        mFormatFlags: 0,
        mBytesPerPacket: 0,
        mFramesPerPacket: audio.frame_samples,
        mBytesPerFrame: 0,
        mChannelsPerFrame: audio.channels as u32,
        mBitsPerChannel: 0,
        mReserved: 0,
    };
    if !cookie.is_empty() {
        // the cookie says what the stream really is (HE-AAC's doubled rate, ALAC's frame size)
        if let Some(asbd) = described(&input, &cookie) {
            input = asbd;
        }
    }
    if input.mSampleRate <= 0.0 || input.mChannelsPerFrame == 0 {
        return Err(Error::Invalid(format!("{} without a rate or channels", track.codec.name())));
    }
    let channels = input.mChannelsPerFrame;
    let output = AudioStreamBasicDescription {
        mSampleRate: input.mSampleRate,
        mFormatID: kAudioFormatLinearPCM,
        mFormatFlags: kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked,
        mBytesPerPacket: 4 * channels,
        mFramesPerPacket: 1,
        mBytesPerFrame: 4 * channels,
        mChannelsPerFrame: channels,
        mBitsPerChannel: 32,
        mReserved: 0,
    };
    let mut converter: AudioConverterRef = ptr::null_mut();
    let status =
        unsafe { AudioConverterNew(NonNull::from(&input), NonNull::from(&output), NonNull::from(&mut converter)) };
    if status != 0 || converter.is_null() {
        tracing::debug!(status, "AudioToolbox has no decoder for {}", track.codec.name());
        return Err(no_decoder());
    }
    let decoder = AppleAudioDecoder {
        name: format!("AudioToolbox {}", track.codec.name()),
        converter,
        rate: input.mSampleRate.round() as u32,
        channels: channels as u16,
        timebase: track.timebase,
        offset: decoder_offset(&track.codec, input.mFormatID),
        next: None,
        ready: VecDeque::new(),
        out: vec![0.0; 8192 * channels as usize],
    };
    if !cookie.is_empty() {
        let status = unsafe {
            AudioConverterSetProperty(
                converter,
                kAudioConverterDecompressionMagicCookie,
                cookie.len() as u32,
                NonNull::new_unchecked(cookie.as_ptr() as *mut c_void),
            )
        };
        if status != 0 {
            return Err(Error::Platform { what: "the sound decoder refused the stream's configuration", status });
        }
    }
    if channels > 2 {
        decoder.wave_order(channels);
    }
    Ok(Box::new(decoder))
}

/// How far the system decoder's output is shifted against the stream's timeline (which the
/// priming in the container counts in), in output samples; measured against the source.
/// - AC-3, E-AC-3: the decoders leave out the 256 samples of delay the format has, so their
///   first sample is the stream's 256th.
/// - HE-AAC (v1 and v2): the SBR decoder adds 962 samples of delay (481 at the core rate) that
///   the priming doesn't include.
fn decoder_offset(codec: &Codec, decoded: u32) -> i64 {
    match codec {
        Codec::Ac3 | Codec::Eac3 => 256,
        Codec::Aac if decoded == kAudioFormatMPEG4AAC_HE || decoded == kAudioFormatMPEG4AAC_HE_V2 => -962,
        _ => 0,
    }
}

/// Whether the system has a decoder for the format.
fn can_decode(id: u32) -> bool {
    let mut size = 0u32;
    let status = unsafe {
        AudioFormatGetPropertyInfo(kAudioFormatProperty_DecodeFormatIDs, 0, ptr::null(), NonNull::from(&mut size))
    };
    if status != 0 || size == 0 {
        return false;
    }
    let mut ids = vec![0u32; size as usize / 4];
    let status = unsafe {
        AudioFormatGetProperty(kAudioFormatProperty_DecodeFormatIDs, 0, ptr::null(), &mut size, ids.as_mut_ptr().cast())
    };
    status == 0 && ids.contains(&id)
}

/// The stream's description from its cookie: for layered AAC, the richest layer this system
/// decodes (HE-AAC v2 over HE-AAC over LC).
fn described(base: &AudioStreamBasicDescription, cookie: &[u8]) -> Option<AudioStreamBasicDescription> {
    let info = AudioFormatInfo {
        mASBD: *base,
        mMagicCookie: NonNull::new(cookie.as_ptr() as *mut c_void)?,
        mMagicCookieSize: cookie.len() as u32,
    };
    let spec = (&info as *const AudioFormatInfo).cast::<c_void>();
    let spec_size = std::mem::size_of::<AudioFormatInfo>() as u32;
    let mut size = 0u32;
    let status = unsafe {
        AudioFormatGetPropertyInfo(kAudioFormatProperty_FormatList, spec_size, spec, NonNull::from(&mut size))
    };
    let item_size = std::mem::size_of::<AudioFormatListItem>();
    if status == 0 && size as usize >= item_size {
        let mut items = vec![AudioFormatListItem { mASBD: *base, mChannelLayoutTag: 0 }; size as usize / item_size];
        let status = unsafe {
            AudioFormatGetProperty(
                kAudioFormatProperty_FormatList,
                spec_size,
                spec,
                &mut size,
                items.as_mut_ptr().cast(),
            )
        };
        if status == 0 {
            let count = size as usize / item_size;
            if let Some(item) = items[..count].iter().find(|i| can_decode(i.mASBD.mFormatID)) {
                return Some(item.mASBD);
            }
        }
    }
    let mut asbd = *base;
    let mut size = std::mem::size_of::<AudioStreamBasicDescription>() as u32;
    let status = unsafe {
        AudioFormatGetProperty(
            kAudioFormatProperty_FormatInfo,
            cookie.len() as u32,
            cookie.as_ptr().cast(),
            &mut size,
            (&mut asbd as *mut AudioStreamBasicDescription).cast(),
        )
    };
    (status == 0).then_some(asbd)
}

/// AudioToolbox's AAC cookie: an ES descriptor around the AudioSpecificConfig.
fn aac_cookie(config: &[u8]) -> Vec<u8> {
    if config.is_empty() {
        return Vec::new();
    }
    // the esds payload without its version and flags
    super::video::esds(config, 0x40, 0x05)[4..].to_vec()
}

/// What the input callback hands the converter: one packet, once.
struct Input<'a> {
    data: &'a [u8],
    channels: u32,
    description: AudioStreamPacketDescription,
    given: bool,
    /// No more input ever: the converter gives what it holds.
    end: bool,
}

unsafe extern "C-unwind" fn supply(
    _converter: AudioConverterRef,
    packets: NonNull<u32>,
    data: NonNull<AudioBufferList>,
    descriptions: *mut *mut AudioStreamPacketDescription,
    user: *mut c_void,
) -> i32 {
    let input = unsafe { &mut *(user as *mut Input<'_>) };
    if input.given || input.data.is_empty() {
        unsafe { *packets.as_ptr() = 0 };
        return if input.end { 0 } else { NO_DATA_NOW };
    }
    unsafe {
        let list = data.as_ptr();
        (*list).mNumberBuffers = 1;
        (*list).mBuffers[0] = AudioBuffer {
            mNumberChannels: input.channels,
            mDataByteSize: input.data.len() as u32,
            mData: input.data.as_ptr() as *mut c_void,
        };
        *packets.as_ptr() = 1;
        if !descriptions.is_null() {
            *descriptions = &mut input.description;
        }
    }
    input.given = true;
    0
}

pub struct AppleAudioDecoder {
    name: String,
    converter: AudioConverterRef,
    rate: u32,
    channels: u16,
    timebase: Timebase,
    /// Where the decoder's first sample falls against the stream's timeline, in samples at
    /// `rate` (see [`decoder_offset`]).
    offset: i64,
    /// Where the next decoded sample falls, in samples at `rate`: from the first packet after a
    /// reset, then counted, and taken from a packet again when they disagree (a gap).
    next: Option<i64>,
    ready: VecDeque<AudioFrame>,
    out: Vec<f32>,
}

// The converter is used by one thread at a time (the decoder's owner).
unsafe impl Send for AppleAudioDecoder {}

impl AppleAudioDecoder {
    /// Channels in WAVE order (front left, right, centre, LFE, back, side), the mix's order.
    fn wave_order(&self, channels: u32) {
        // WAVE's speaker bits for the usual layouts, in their order
        let bitmap: u32 = match channels {
            3 => 0x7,   // L R C
            4 => 0x33,  // L R Ls Rs
            5 => 0x37,  // L R C Ls Rs
            6 => 0x3f,  // L R C LFE Ls Rs
            7 => 0x13f, // L R C LFE Ls Rs Cs
            8 => 0x63f, // L R C LFE Ls Rs Lside Rside
            _ => return,
        };
        let layout = AudioChannelLayout {
            mChannelLayoutTag: kAudioChannelLayoutTag_UseChannelBitmap,
            mChannelBitmap: AudioChannelBitmap(bitmap),
            mNumberChannelDescriptions: 0,
            mChannelDescriptions: [AudioChannelDescription {
                mChannelLabel: 0,
                mChannelFlags: AudioChannelFlags(0),
                mCoordinates: [0.0; 3],
            }],
        };
        let status = unsafe {
            AudioConverterSetProperty(
                self.converter,
                kAudioConverterOutputChannelLayout,
                std::mem::size_of::<AudioChannelLayout>() as u32,
                NonNull::from(&layout).cast(),
            )
        };
        if status != 0 {
            tracing::debug!(status, "{}: channels stay in the stream's order", self.name);
        }
    }

    /// Runs the converter over one packet (or none: the end) until it wants more.
    fn convert(&mut self, data: &[u8], pts: Option<i64>, end: bool) -> Result<()> {
        let channels = self.channels as u32;
        let mut input = Input {
            data,
            channels,
            description: AudioStreamPacketDescription {
                mStartOffset: 0,
                mVariableFramesInPacket: 0,
                mDataByteSize: data.len() as u32,
            },
            given: false,
            end,
        };
        if let Some(pts) = pts {
            let at = self.timebase.rescale(pts, Timebase::per_second(self.rate)) + self.offset;
            match self.next {
                // within a millisecond: the same run, counted on
                Some(n) if (n - at).abs() <= self.rate as i64 / 1000 => {}
                _ => self.next = Some(at),
            }
        }
        loop {
            let capacity = self.out.len() as u32 / channels;
            let mut list = AudioBufferList {
                mNumberBuffers: 1,
                mBuffers: [AudioBuffer {
                    mNumberChannels: channels,
                    mDataByteSize: capacity * channels * 4,
                    mData: self.out.as_mut_ptr().cast(),
                }],
            };
            let mut frames = capacity;
            let status = unsafe {
                AudioConverterFillComplexBuffer(
                    self.converter,
                    Some(supply),
                    (&mut input as *mut Input<'_>).cast(),
                    NonNull::from(&mut frames),
                    NonNull::from(&mut list),
                    ptr::null_mut(),
                )
            };
            if status != 0 && status != NO_DATA_NOW {
                // a damaged packet: skipped, the decoder starts clean
                tracing::warn!(status, "{}: a packet couldn't be decoded, skipped", self.name);
                unsafe { AudioConverterReset(self.converter) };
                return Ok(());
            }
            if frames > 0 {
                let n = frames as usize * channels as usize;
                let at = self.next.unwrap_or(0);
                self.next = Some(at + frames as i64);
                self.ready.push_back(AudioFrame {
                    pts: at,
                    rate: self.rate,
                    channels: self.channels,
                    samples: self.out[..n].to_vec(),
                });
            }
            if status == NO_DATA_NOW || frames < capacity {
                return Ok(());
            }
        }
    }
}

impl AudioDecoder for AppleAudioDecoder {
    fn name(&self) -> &str {
        &self.name
    }

    fn send(&mut self, packet: &Packet) -> Result<()> {
        if packet.data.is_empty() {
            return Ok(());
        }
        self.convert(&packet.data, Some(packet.pts), false)
    }

    fn receive(&mut self) -> Result<Option<AudioFrame>> {
        Ok(self.ready.pop_front())
    }

    fn flush(&mut self) -> Result<()> {
        self.convert(&[], None, true)
    }

    fn reset(&mut self) -> Result<()> {
        unsafe { AudioConverterReset(self.converter) };
        self.ready.clear();
        self.next = None;
        Ok(())
    }
}

impl Drop for AppleAudioDecoder {
    fn drop(&mut self) {
        unsafe { AudioConverterDispose(self.converter) };
    }
}

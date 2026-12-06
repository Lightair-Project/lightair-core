//! AAC (LC, HE-AAC v1 and v2) through the system's `AMediaCodec` decoder, to interleaved 32-bit
//! float at the stream's own rate and channel count (HE-AAC: after SBR and parametric stereo).
//!
//! A run's time is its first packet's, in samples at the output rate, counted on from there (the
//! codec's own times only anchor the first output after a seek): the priming before 0 comes out
//! with negative times for the reader to trim, as from AudioToolbox.
//!
//! AAC-LC goes in as ADTS, up to [`BATCH`] frames a buffer: each buffer is a round trip to the
//! codec's process (about 2 ms on an A50s, whatever it holds), so one frame a buffer decoded 10 s
//! of sound in 1–1.6 s; batched, 0.3 s. Explicit HE-AAC, which ADTS can't say, goes one packet a
//! buffer.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use super::ndk::{Codec, FLAG_END_OF_STREAM, Format, Output};
use crate::decode::{AudioDecoder, AudioFrame};
use crate::packet::{Codec as TrackCodec, Packet, Track};
use crate::time::Timebase;
use crate::{Error, Result};

const MICROS: Timebase = Timebase::per_second(1_000_000);
const TIME_OFFSET_US: i64 = 1 << 40;
const INPUT_WAIT: Duration = Duration::from_millis(500);
const DRAIN_WAIT: Duration = Duration::from_millis(500);
/// `pcm-encoding`: 16-bit and float.
const PCM_16: i32 = 2;
const PCM_FLOAT: i32 = 4;
/// AAC frames sent in one input buffer (as ADTS), for mono or stereo; fewer with more channels,
/// so a batch's sound fits one output buffer (64 stereo frames came back as 64 Ki samples, cut).
const BATCH: usize = 16;
/// The input buffers asked for: room for a batch.
const MAX_INPUT: i32 = 1 << 16;
const ADTS_RATES: [u32; 13] = [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350];

/// The ADTS header's fixed part for a stream (profile, rate index, channels), when ADTS can say it.
fn adts_of(config: &[u8]) -> Option<(u8, u8, u8)> {
    let asc = crate::headers::aac::parse_asc(config)?;
    let rate = ADTS_RATES.iter().position(|r| *r == asc.rate)? as u8;
    let plain = asc.object_type == 2 && !asc.sbr && !asc.ps && asc.frame_length == 1024;
    (plain && (1..=7).contains(&asc.channel_config)).then_some((asc.object_type - 1, rate, asc.channel_config))
}

/// `payload` (one raw AAC frame) with its ADTS header, appended to `out`.
fn put_adts(out: &mut Vec<u8>, (profile, rate, channels): (u8, u8, u8), payload: &[u8]) {
    let len = payload.len() + 7;
    out.extend_from_slice(&[
        0xFF,
        0xF1,
        (profile << 6) | (rate << 2) | (channels >> 2),
        ((channels & 3) << 6) | (len >> 11) as u8,
        (len >> 3) as u8,
        (((len & 7) as u8) << 5) | 0x1F,
        0xFC,
    ]);
    out.extend_from_slice(payload);
}

pub struct AndroidAudioDecoder {
    name: String,
    codec: Codec,
    timebase: Timebase,
    rate: u32,
    channels: u16,
    float: bool,
    /// Packet times (in the track's timebase) by the time given to the codec.
    times: HashMap<i64, i64>,
    /// The next output's time in samples (`None`: anchored by the next output).
    next: Option<i64>,
    ready: VecDeque<AudioFrame>,
    draining: bool,
    ended: bool,
    /// ADTS: the header's fixed part, and the frames not sent yet (their bytes, the first one's
    /// time given to the codec, how many).
    adts: Option<(u8, u8, u8)>,
    batch: Vec<u8>,
    batch_time: Option<i64>,
    batched: usize,
}

pub fn open(track: &Track) -> Result<Box<dyn AudioDecoder>> {
    let no = || Error::NoDecoder(track.codec.name());
    if track.codec != TrackCodec::Aac {
        return Err(no());
    }
    let audio = track.audio.as_ref().ok_or_else(no)?;
    let codec = Codec::decoder("audio/mp4a-latm").ok_or_else(no)?;
    let format = Format::new();
    format.set_str(c"mime", "audio/mp4a-latm");
    format.set_i32(c"sample-rate", audio.rate as i32);
    format.set_i32(c"channel-count", audio.channels.max(1) as i32);
    // ADTS needs the config record too (Android's decoder gave nothing without it)
    let adts = adts_of(&track.config);
    if adts.is_some() {
        format.set_i32(c"is-adts", 1);
        format.set_i32(c"max-input-size", MAX_INPUT);
    }
    if !track.config.is_empty() {
        format.set_buffer(c"csd-0", &track.config);
    }
    format.set_i32(c"pcm-encoding", PCM_FLOAT);
    if let Err(e) = unsafe { codec.configure(&format, std::ptr::null_mut(), false) } {
        tracing::debug!("the system's AAC decoder refused the track: {e}");
        return Err(no());
    }
    let mut codec = codec;
    codec.start()?;
    let name = format!("MediaCodec AAC ({})", codec.name());
    let mut d = AndroidAudioDecoder {
        name,
        codec,
        timebase: track.timebase,
        rate: audio.rate,
        channels: audio.channels.max(1),
        float: true,
        times: HashMap::new(),
        next: None,
        ready: VecDeque::new(),
        draining: false,
        ended: false,
        adts,
        batch: Vec::new(),
        batch_time: None,
        batched: 0,
    };
    if let Some(f) = d.codec.output_format() {
        d.take_format(&f);
    }
    Ok(Box::new(d))
}

impl AndroidAudioDecoder {
    fn take_format(&mut self, f: &Format) {
        if let Some(r) = f.i32(c"sample-rate").filter(|r| *r > 0) {
            self.rate = r as u32;
        }
        if let Some(c) = f.i32(c"channel-count").filter(|c| *c > 0) {
            self.channels = c as u16;
        }
        self.float = f.i32(c"pcm-encoding").unwrap_or(PCM_16) == PCM_FLOAT;
    }

    /// The frames batched so far, as one input buffer.
    fn send_batch(&mut self, flags: u32) -> Result<()> {
        let Some(time) = self.batch_time.take() else { return Ok(()) };
        let index = self.input()?;
        let buf = self.codec.input_buffer(index);
        let n = self.batch.len().min(buf.len());
        if n < self.batch.len() {
            tracing::warn!("{}: {} bytes of sound didn't fit the decoder's buffer", self.name, self.batch.len() - n);
        }
        buf[..n].copy_from_slice(&self.batch[..n]);
        self.codec.queue_input(index, n, time as u64, flags)?;
        self.batch.clear();
        self.batched = 0;
        Ok(())
    }

    fn input(&mut self) -> Result<usize> {
        let deadline = Instant::now() + INPUT_WAIT;
        loop {
            if let Some(i) = self.codec.dequeue_input(0) {
                return Ok(i);
            }
            // a codec frees its input buffers as its output is taken: wait on the output (waiting
            // on the input instead took 2.8 ms a packet on an A50s, 1.6 s for 10 s of sound)
            self.pump(1_000);
            if Instant::now() >= deadline {
                return Err(Error::Platform { what: "the sound decoder stopped taking data", status: -1 });
            }
        }
    }

    /// Takes whatever the codec has decoded. Whether anything came.
    fn pump(&mut self, wait_us: i64) -> bool {
        let mut any = false;
        let mut wait = wait_us;
        loop {
            match self.codec.dequeue_output(wait) {
                Output::Buffer { index, offset, size, time_us, flags } => {
                    any = true;
                    wait = 0;
                    if size > 0 {
                        let data = self.codec.output_buffer(index);
                        let bytes = data.get(offset..offset + size).unwrap_or(&[]);
                        let samples: Vec<f32> = if self.float {
                            bytes.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect()
                        } else {
                            bytes.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b) as f32 / 32768.0).collect()
                        };
                        let rate = Timebase::per_second(self.rate);
                        let at = match self.next {
                            Some(n) => n,
                            None => match self.times.get(&time_us) {
                                Some(&pts) => self.timebase.rescale(pts, rate),
                                None => MICROS.rescale(time_us - TIME_OFFSET_US, rate),
                            },
                        };
                        let frames = samples.len() / self.channels as usize;
                        self.next = Some(at + frames as i64);
                        if frames > 0 {
                            self.ready.push_back(AudioFrame {
                                pts: at,
                                rate: self.rate,
                                channels: self.channels,
                                samples,
                            });
                        }
                    }
                    self.times.remove(&time_us);
                    self.codec.release_output(index, false);
                    if flags & FLAG_END_OF_STREAM != 0 {
                        self.ended = true;
                        return any;
                    }
                }
                Output::FormatChanged => {
                    if let Some(f) = self.codec.output_format() {
                        self.take_format(&f);
                    }
                }
                Output::TryAgain => return any,
            }
        }
    }
}

impl AudioDecoder for AndroidAudioDecoder {
    fn name(&self) -> &str {
        &self.name
    }

    fn send(&mut self, packet: &Packet) -> Result<()> {
        if packet.data.is_empty() {
            return Ok(());
        }
        let time = self.timebase.rescale(packet.pts, MICROS) + TIME_OFFSET_US;
        let Some(header) = self.adts else {
            let index = self.input()?;
            let buf = self.codec.input_buffer(index);
            let n = packet.data.len().min(buf.len());
            buf[..n].copy_from_slice(&packet.data[..n]);
            self.codec.queue_input(index, n, time as u64, 0)?;
            self.times.insert(time, packet.pts);
            self.pump(0);
            return Ok(());
        };
        if self.batch_time.is_none() {
            self.batch_time = Some(time);
            self.times.insert(time, packet.pts);
        }
        put_adts(&mut self.batch, header, &packet.data);
        self.batched += 1;
        if self.batched >= (BATCH * 2 / self.channels.max(1) as usize).clamp(1, BATCH)
            || self.batch.len() > MAX_INPUT as usize / 2
        {
            self.send_batch(0)?;
        }
        self.pump(0);
        Ok(())
    }

    fn receive(&mut self) -> Result<Option<AudioFrame>> {
        if self.ready.is_empty() {
            if self.draining {
                let deadline = Instant::now() + DRAIN_WAIT;
                while self.ready.is_empty() && !self.ended && Instant::now() < deadline {
                    self.pump(10_000);
                }
            } else {
                self.pump(0);
            }
        }
        Ok(self.ready.pop_front())
    }

    fn flush(&mut self) -> Result<()> {
        if self.draining {
            return Ok(());
        }
        self.send_batch(0)?;
        let index = self.input()?;
        self.codec.queue_input(index, 0, 0, FLAG_END_OF_STREAM)?;
        self.draining = true;
        Ok(())
    }

    fn reset(&mut self) -> Result<()> {
        self.codec.flush()?;
        self.batch.clear();
        self.batch_time = None;
        self.batched = 0;
        self.ready.clear();
        self.times.clear();
        self.next = None;
        self.draining = false;
        self.ended = false;
        Ok(())
    }
}

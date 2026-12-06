//! AAC (LC, HE-AAC v1 and v2) through the system's `AMediaCodec` decoder, to interleaved 32-bit
//! float at the stream's own rate and channel count (HE-AAC: after SBR and parametric stereo).
//!
//! A run's time is its first packet's, in samples at the output rate, counted on from there (the
//! codec's own times only anchor the first output after a seek): the priming before 0 comes out
//! with negative times for the reader to trim, as from AudioToolbox.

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

    fn input(&mut self) -> Result<usize> {
        let deadline = Instant::now() + INPUT_WAIT;
        loop {
            if let Some(i) = self.codec.dequeue_input(2_000) {
                return Ok(i);
            }
            self.pump(0);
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
        let index = self.input()?;
        let time = self.timebase.rescale(packet.pts, MICROS) + TIME_OFFSET_US;
        let buf = self.codec.input_buffer(index);
        let n = packet.data.len().min(buf.len());
        buf[..n].copy_from_slice(&packet.data[..n]);
        self.codec.queue_input(index, n, time as u64, 0)?;
        self.times.insert(time, packet.pts);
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
        let index = self.input()?;
        self.codec.queue_input(index, 0, 0, FLAG_END_OF_STREAM)?;
        self.draining = true;
        Ok(())
    }

    fn reset(&mut self) -> Result<()> {
        self.codec.flush()?;
        self.ready.clear();
        self.times.clear();
        self.next = None;
        self.draining = false;
        self.ended = false;
        Ok(())
    }
}

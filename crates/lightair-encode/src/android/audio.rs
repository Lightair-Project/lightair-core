//! AAC-LC through the system's `AMediaCodec` encoder: interleaved float in, whole packets out
//! (raw AAC, no ADTS), each timed from the first input frame it holds.

use std::time::{Duration, Instant};

use lightair_media::decode::android::ndk::{Codec, FLAG_CODEC_CONFIG, FLAG_END_OF_STREAM, Format, Output};

use crate::Error;
use crate::encoder::{AudioSettings, EncodedAudio};
use crate::format::{AudioCodec, AudioFormat};

const FRAMES: u32 = 1024;
const FLUSH_WAIT: Duration = Duration::from_secs(2);

pub struct AudioEncoder {
    codec: Codec,
    format: AudioFormat,
    channels: usize,
    rate: u32,
    /// The program time of the first frame given, and frames given and packets made since.
    start_ns: Option<i64>,
    given: u64,
    made: u64,
    /// Input not yet in a codec buffer (16-bit, interleaved).
    pending: Vec<i16>,
    ended: bool,
    name: String,
}

// MediaCodec's synchronous calls come from one thread at a time (`&mut self`).
unsafe impl Send for AudioEncoder {}

impl AudioEncoder {
    pub fn new(settings: &AudioSettings) -> Result<AudioEncoder, Error> {
        if settings.codec != AudioCodec::Aac {
            return Err(Error::Unsupported(format!("{} has no encoder on Android", settings.codec.name())));
        }
        let mime = "audio/mp4a-latm";
        let codec = Codec::encoder(mime).ok_or_else(|| Error::Unsupported("this phone has no AAC encoder".into()))?;
        let f = Format::new();
        f.set_str(c"mime", mime);
        f.set_i32(c"sample-rate", settings.sample_rate as i32);
        f.set_i32(c"channel-count", settings.channels as i32);
        f.set_i32(c"bitrate", (settings.bitrate_kbps * 1000) as i32);
        f.set_i32(c"aac-profile", 2);
        f.set_i32(c"max-input-size", 1 << 16);
        unsafe { codec.configure(&f, std::ptr::null_mut(), true) }.map_err(|e| Error::Unsupported(e.to_string()))?;
        let mut codec = codec;
        codec.start().map_err(|e| Error::Unsupported(e.to_string()))?;
        // the frames it adds before the first real one, when it says (Android 11 and later); else
        // AAC-LC's usual 2048 (Android's own encoder on an A50s: 2048, measured on its sound)
        let priming =
            codec.output_format().and_then(|f| f.i32(c"encoder-delay")).filter(|d| *d > 0).unwrap_or(2048) as u32;
        let name = format!("MediaCodec AAC ({})", codec.name());
        tracing::info!(
            priming,
            "{name}: {} Hz, {} channels, {} kb/s",
            settings.sample_rate,
            settings.channels,
            settings.bitrate_kbps
        );
        Ok(AudioEncoder {
            codec,
            format: AudioFormat::new(
                AudioCodec::Aac,
                settings.sample_rate,
                settings.channels,
                settings.bitrate_kbps,
                priming,
            ),
            channels: settings.channels.max(1) as usize,
            rate: settings.sample_rate,
            start_ns: None,
            given: 0,
            made: 0,
            pending: Vec::new(),
            ended: false,
            name,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    fn time_us(&self, frames: u64) -> u64 {
        frames * 1_000_000 / self.rate.max(1) as u64
    }

    /// Gives the codec as much pending input as it has room for now; with `end`, all of it and
    /// then the end of the stream.
    fn feed(&mut self, end: bool, out: &mut Vec<EncodedAudio>) -> Result<(), Error> {
        let deadline = Instant::now() + FLUSH_WAIT;
        while !self.pending.is_empty() || (end && !self.ended) {
            let wait = if end { 5_000 } else { 0 };
            let Some(index) = self.codec.dequeue_input(wait) else {
                self.drain(out, 0);
                if !end || Instant::now() >= deadline {
                    return Ok(());
                }
                continue;
            };
            let buf = self.codec.input_buffer(index);
            let room = buf.len() / 2 / self.channels * self.channels;
            let n = self.pending.len().min(room);
            for (dst, s) in buf.as_chunks_mut::<2>().0.iter_mut().zip(&self.pending[..n]) {
                *dst = s.to_le_bytes();
            }
            let time = self.time_us(self.given);
            self.pending.drain(..n);
            self.given += (n / self.channels) as u64;
            let last = end && self.pending.is_empty();
            let flags = if last { FLAG_END_OF_STREAM } else { 0 };
            self.codec
                .queue_input(index, n * 2, time, flags)
                .map_err(|_| Error::Platform { what: "the sound encoder refused its input", status: -1 })?;
            if last {
                self.ended = true;
            }
        }
        Ok(())
    }

    /// Takes the packets ready, waiting up to `wait_us` for the first. Whether the end came.
    fn drain(&mut self, out: &mut Vec<EncodedAudio>, wait_us: i64) -> bool {
        let mut wait = wait_us;
        loop {
            match self.codec.dequeue_output(wait) {
                Output::Buffer { index, offset, size, flags, .. } => {
                    wait = 0;
                    if flags & FLAG_CODEC_CONFIG == 0 && size > 0 {
                        let data = self.codec.output_buffer(index).get(offset..offset + size).unwrap_or(&[]).to_vec();
                        let start = self.start_ns.unwrap_or(0);
                        let pts_ns =
                            start + (self.made * FRAMES as u64 * 1_000_000_000 / self.rate.max(1) as u64) as i64;
                        self.made += 1;
                        out.push(EncodedAudio { data, pts_ns, frames: FRAMES });
                    }
                    self.codec.release_output(index, false);
                    if flags & FLAG_END_OF_STREAM != 0 {
                        return true;
                    }
                }
                Output::FormatChanged => {
                    if let Some(f) = self.codec.output_format()
                        && let Some(d) = f.i32(c"encoder-delay").filter(|d| *d > 0)
                    {
                        self.format.priming_frames = d.max(0) as u32;
                    }
                }
                Output::TryAgain => return false,
            }
        }
    }
}

impl crate::encoder::AudioEncode for AudioEncoder {
    fn format(&self) -> &AudioFormat {
        &self.format
    }

    fn encode(&mut self, interleaved: &[f32], pts_ns: i64) -> Result<Vec<EncodedAudio>, Error> {
        if self.ended {
            return Ok(Vec::new());
        }
        self.start_ns.get_or_insert(pts_ns);
        self.pending.extend(interleaved.iter().map(|s| (s.clamp(-1.0, 1.0) * 32767.0).round() as i16));
        let mut out = Vec::new();
        self.feed(false, &mut out)?;
        self.drain(&mut out, 0);
        Ok(out)
    }

    fn flush(&mut self) -> Result<Vec<EncodedAudio>, Error> {
        let mut out = Vec::new();
        // silence for the priming and a frame more: the encoder gives only whole frames and keeps
        // back what's still in its delay line when the stream ends (the file's length trims it off)
        let pad = (self.format.priming_frames + FRAMES) as usize * self.channels;
        self.pending.extend(std::iter::repeat_n(0i16, pad));
        self.feed(true, &mut out)?;
        let deadline = Instant::now() + FLUSH_WAIT;
        while !self.drain(&mut out, 10_000) && Instant::now() < deadline {}
        Ok(out)
    }
}

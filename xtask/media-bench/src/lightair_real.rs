//! Lightair's side of the video and sound rows: the reader, the Editor's native backend, the
//! Rust mix, the loudness normaliser and the resampler, called in this process. Each function
//! says in its comment what is timed, so the table can say what it compares.
//!
//! Timing is in-process: CPU is the whole process's user plus system time over the run (every
//! thread the reader and the GPU use), memory is the process's peak so far (one process runs
//! every row, so it only ever grows). Every cold run first empties the reader's cache of decoded
//! pictures, so a repeat doesn't read what the run before left there.

use std::path::Path;
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

use lightair_media::TrackKind;
use lightair_media::decode::{PixelFormat, Pixels, VideoFrame, VideoOptions};
use lightair_media::reader::{self, Paced};
use lightair_render::loudness::CEILING_DB;
use lightair_render::media::{self, Backend};
use lightair_render::mix::Mix;
use lightair_render::native::NativeBackend;
use lightair_render::sequence::{Clip, Media as SeqMedia, Project, Track, TrackKind as SeqTrack};
use lightair_render::sound::out::{Format, SoundOut, Target};
use lightair_render::sound::resample::{Quality, resample as resample_audio};
use sha2::{Digest, Sha256};

use crate::lightair::{LoudnessRun, Res, Seek};
use crate::proc::{self, Meas, self_cpu_ms, self_rss_mb};

fn e<T: std::fmt::Display>(x: T) -> String {
    x.to_string()
}

/// The process's media are read by Lightair's own stack alone (no FFmpeg behind it), and the GPU
/// is up before the first row is timed.
fn setup() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        media::set_backend(Arc::new(NativeBackend));
        let _ = lightair_render::shared_gpu();
    });
}

/// The reader's cache of decoded pictures emptied: the next run starts cold.
fn cold() {
    reader::set_cache_limits(0, 0);
    reader::set_cache_limits(reader::CACHE_BYTES, reader::CACHE_BUFFERS);
}

/// `f` timed: wall and process CPU over it.
fn timed<T>(f: impl FnOnce() -> Res<T>) -> Res<(T, Meas)> {
    let (cpu0, t0) = (self_cpu_ms(), Instant::now());
    let out = f()?;
    let m = Meas {
        wall_ms: t0.elapsed().as_secs_f64() * 1000.0,
        cpu_ms: self_cpu_ms() - cpu0,
        rss_mb: self_rss_mb(),
        work: None,
        note: String::new(),
    };
    Ok((out, m))
}

/// `n` cold runs of `f`; the median by wall time.
fn median_cold(n: usize, mut f: impl FnMut() -> Res<Option<f64>>) -> Res<Meas> {
    let mut runs = Vec::new();
    for _ in 0..n {
        cold();
        let (work, mut m) = timed(&mut f)?;
        m.work = work;
        runs.push(m);
    }
    Ok(proc::median(runs))
}

fn cpu_options() -> VideoOptions {
    VideoOptions { gpu: false, keep_depth: true }
}

// ---------------------------------------------------------------- decode

/// Every frame of the first video track decoded in order, the pictures kept as the decoder gives
/// them (on the GPU where a platform decoder makes them); median of three cold runs.
pub fn decode_meas(path: &Path) -> Res<Meas> {
    setup();
    let mut meas = median_cold(3, || {
        let m = reader::open(path).map_err(e)?;
        let mut v = m.video(VideoOptions::default()).map_err(e)?;
        let mut n = 0u64;
        while v.next_frame().map_err(e)?.is_some() {
            n += 1;
        }
        Ok(Some(n as f64))
    })?;
    meas.note = "fps".into();
    Ok(meas)
}

// ---------------------------------------------------------------- playback

/// The file played paced to its own rate for `secs` seconds, the way the Editor's player reads
/// it ([`Paced`]; pictures stay on the GPU, no drawing). The clock starts when the first frame
/// is in hand. A frame more than one frame-time later than its slot counts as dropped.
pub fn playback_meas(path: &Path, secs: f64) -> Res<Meas> {
    setup();
    cold();
    let (cpu0, t0) = (self_cpu_ms(), Instant::now());
    let m = reader::open(path).map_err(e)?;
    let v = m.video(VideoOptions::default()).map_err(e)?;
    let fps = v.track().video.as_ref().and_then(|v| v.frame_rate).map(|r| r.as_f64()).unwrap_or(30.0);
    let rate = reader::rate_of(fps);
    let mut paced = Paced::new(v, 0, rate);
    let frames = (secs * fps).round() as u64;
    let slot = Duration::from_secs_f64(rate.den as f64 / rate.num as f64);
    let (mut delivered, mut late, mut worst) = (0u64, 0u64, Duration::ZERO);
    let (mut start, mut first_ms) = (None::<Instant>, 0.0);
    for n in 0..frames {
        if let Some(s) = start {
            let due = s + slot.mul_f64(n as f64);
            let now = Instant::now();
            if due > now {
                std::thread::sleep(due - now);
            }
        }
        let Some(_f) = paced.next_frame().map_err(e)? else { break };
        let now = Instant::now();
        match start {
            None => {
                first_ms = t0.elapsed().as_secs_f64() * 1000.0;
                start = Some(now);
            }
            Some(s) => {
                let behind = now.saturating_duration_since(s + slot.mul_f64(n as f64));
                worst = worst.max(behind);
                if behind > slot {
                    late += 1;
                }
            }
        }
        delivered += 1;
    }
    let wall = t0.elapsed().as_secs_f64() * 1000.0;
    let cpu = self_cpu_ms() - cpu0;
    Ok(Meas {
        wall_ms: wall,
        cpu_ms: cpu,
        rss_mb: self_rss_mb(),
        work: Some(delivered as f64),
        note: format!(
            "{delivered}/{frames} frames delivered, {late} dropped (more than a frame late), worst lateness {:.1} ms, first frame after {first_ms:.0} ms, {:.0}% of one core; decode only, no drawing",
            worst.as_secs_f64() * 1000.0,
            if wall > 0.0 { 100.0 * cpu / wall } else { 0.0 },
        ),
    })
}

// ---------------------------------------------------------------- scrub

fn nearest(times: &[f64], t: f64) -> u64 {
    let i = times.partition_point(|&x| x < t);
    let mut best = i.min(times.len().saturating_sub(1));
    if i > 0 && (times[i - 1] - t).abs() <= (times.get(i).map_or(f64::MAX, |x| x - t)).abs() {
        best = i - 1;
    }
    best as u64
}

/// Seeks to each time (ms): per time the cold seek (a cursor kept across the seeks, as the
/// Editor's scrubbing keeps one), the same seek again, and the frame as RGBA at `size`
/// through the Editor's backend. The frame shown is named by its time among `frame_times`.
pub fn scrub(path: &Path, times_ms: &[u64], frame_times: &[f64], size: (u32, u32)) -> Res<Vec<Seek>> {
    setup();
    let backend = NativeBackend;
    // RGBA first, from a cold cache
    cold();
    let mut rgba = Vec::new();
    for &t in times_ms {
        let t0 = Instant::now();
        let px = backend.frame_at(path, t, size).map_err(e)?;
        rgba.push((t0.elapsed().as_secs_f64() * 1000.0, px));
    }
    cold();
    let m = reader::open(path).map_err(e)?;
    let mut v = m.video(VideoOptions::default()).map_err(e)?;
    let tb = v.timebase();
    let mut out = Vec::new();
    for (&t, (rgba_ms, _px)) in times_ms.iter().zip(rgba) {
        let (cpu0, t0) = (self_cpu_ms(), Instant::now());
        let f = v.frame_at_ns(t as i64 * 1_000_000).map_err(e)?.ok_or("no frame")?;
        let ready_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let cpu_ms = self_cpu_ms() - cpu0;
        let t1 = Instant::now();
        let g = v.frame_at_ns(t as i64 * 1_000_000).map_err(e)?.ok_or("no frame")?;
        let cached_ms = t1.elapsed().as_secs_f64() * 1000.0;
        debug_assert_eq!(f.pts, g.pts);
        let index = nearest(frame_times, tb.to_ns(f.pts) as f64 / 1e9);
        out.push(Seek {
            ready_ms,
            cpu_ms,
            rss_mb: self_rss_mb(),
            cached_ms,
            rgba_ms,
            index,
            time_ms: tb.to_ns(f.pts) as f64 / 1e6,
            luma: Vec::new(),
            luma_wide: false,
        });
    }
    drop(v);
    // the same frames decoded on the CPU, their luma planes kept (untimed)
    cold();
    let mut v = m.video(cpu_options()).map_err(e)?;
    for (seek, &t) in out.iter_mut().zip(times_ms) {
        let f = v.frame_at_ns(t as i64 * 1_000_000).map_err(e)?.ok_or("no frame")?;
        let (luma, wide) = luma_plane(&f)?;
        seek.luma = luma;
        seek.luma_wide = wide;
    }
    Ok(out)
}

/// A CPU picture's luma plane as FFmpeg's planar formats lay it out: 8-bit bytes, or 16-bit
/// little-endian samples with the 10 bits in the low bits.
fn luma_plane(f: &VideoFrame) -> Res<(Vec<u8>, bool)> {
    let Pixels::Cpu(img) = &f.image.pixels else { return Err("not a CPU picture".into()) };
    let (w, h) = (img.width as usize, img.height as usize);
    let p = &img.planes[0];
    let (wide, shift) = match img.format {
        PixelFormat::Nv12 | PixelFormat::Yuv { depth: 8, .. } => (false, 0),
        PixelFormat::P010 | PixelFormat::P210 => (true, 6),
        PixelFormat::Yuv { .. } => (true, 0),
        _ => return Err("a picture format with no luma plane".into()),
    };
    let mut out = Vec::with_capacity(w * h * (1 + wide as usize));
    for y in 0..h {
        let row = &p.data[y * p.stride..];
        if wide {
            for x in 0..w {
                out.extend((u16::from_le_bytes([row[x * 2], row[x * 2 + 1]]) >> shift).to_le_bytes());
            }
        } else {
            out.extend(&row[..w]);
        }
    }
    Ok((out, wide))
}

// ---------------------------------------------------------------- filmstrip, waveform

/// A filmstrip as the Editor makes it: a sync-sample picture every 500 ms at 160x90, BGRA in
/// memory (converted on the GPU and read back); median of five cold runs.
pub fn filmstrip_meas(path: &Path) -> Res<Meas> {
    setup();
    let mut n = 0;
    let mut m = median_cold(5, || {
        let strip = NativeBackend.thumbnails(path, 500, (160, 90), true).map_err(e)?;
        n = strip.len();
        Ok(Some(n as f64))
    })?;
    m.work = None;
    m.note = format!("{n} thumbnails, sync samples only, as BGRA");
    Ok(m)
}

/// A whole audio track decoded to f32, 48 kHz stereo (what FFmpeg's rows decode); the note
/// carries the Editor's waveform read (8 kHz mono). Median of five cold runs each.
pub fn waveform_meas(path: &Path) -> Res<Meas> {
    setup();
    let track = {
        let m = reader::open(path).map_err(e)?;
        m.audio_track(None).ok_or("no audio track")?.index
    };
    let read = |rate: u32, channels: u16| -> Res<Meas> {
        median_cold(5, || {
            let m = reader::open(path).map_err(e)?;
            let x = m.audio(track, rate, channels).map_err(e)?;
            std::hint::black_box(&x);
            Ok(None)
        })
    };
    let mut m = read(48_000, 2)?;
    let w = read(8_000, 1)?;
    m.note = format!("48 kHz stereo; the waveform's 8 kHz mono: {:.1} ms, cpu {:.1} ms", w.wall_ms, w.cpu_ms);
    Ok(m)
}

// ---------------------------------------------------------------- sound

/// One audio track per input, each input's three clips (source 0-2 s at 1x, 3-5 s at 1.25x,
/// 1-3 s at 0.8x) end to end: the graph the FFmpeg rows run today.
fn mix_project(inputs: &[&Path]) -> Res<(Project, u64)> {
    let mut project = Project::new("", (320, 180), 30);
    let mut s = project.first_mut();
    s.tracks.clear();
    let clips = [(0u64, 2000u64, 1.0f64), (3000, 5000, 1.25), (1000, 3000, 0.8)];
    let mut total = 0;
    for input in inputs {
        let m = SeqMedia::from_file(input).map_err(e)?;
        let id = s.add_media(m);
        let (mut at, mut placed) = (0u64, Vec::new());
        for (a, b, speed) in clips {
            let mut c = Clip::new(id, at, b - a);
            c.in_ms = a;
            c.out_ms = b;
            c.speed = speed as f32;
            at += ((b - a) as f64 / speed).round() as u64;
            placed.push(c);
        }
        total = at;
        s.tracks.push(Track { clips: placed, ..Track::empty(SeqTrack::Audio) });
    }
    Ok((project, total))
}

/// The two inputs' mix (three clips each, at their speeds) built and rendered whole as 48 kHz
/// stereo f32; median of five cold runs, the last run's samples returned.
pub fn mix_meas(inputs: &[&Path]) -> Res<(Meas, Vec<f32>)> {
    setup();
    let (mut project, total) = mix_project(inputs)?;
    let s = project.first_mut();
    let mut last = Vec::new();
    let m = median_cold(5, || {
        let mix = Mix::new(s.view(), 48_000).map_err(e)?.ok_or("nothing sounds")?;
        last = mix.render(0, (total * 48) as usize);
        Ok(None)
    })?;
    let mut m = m;
    m.note = "Mix::new (first window read) and render of the whole 6.1 s".into();
    Ok((m, last))
}

/// A one-file sequence (the file's sound from 0 to its end).
fn single(path: &Path) -> Res<(Project, u64)> {
    let mut project = Project::new("", (320, 180), 30);
    let mut s = project.first_mut();
    s.tracks.clear();
    let m = SeqMedia::from_file(path).map_err(e)?;
    let len = m.duration_ms;
    let id = s.add_media(m);
    s.tracks.push(Track { clips: vec![Clip::new(id, 0, len)], ..Track::empty(SeqTrack::Audio) });
    Ok((project, len))
}

/// The time from a seek (play at a time) to the first 2048 frames of sound in the Rust mix,
/// median over seeks: with the mix kept (what play and seek do while the sequence is
/// unchanged), then a new mix's first play (its first window read). Returns (kept, cold).
pub fn sound_start(path: &Path) -> Res<(f64, f64)> {
    setup();
    let (mut project, len) = single(path)?;
    let s = project.first_mut();
    let mut cold_runs = Vec::new();
    for _ in 0..9 {
        cold();
        let t0 = Instant::now();
        let mix = Mix::new(s.view(), 48_000).map_err(e)?.ok_or("nothing sounds")?;
        let x = mix.render(0, 2048);
        std::hint::black_box(&x);
        cold_runs.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    let mix = Mix::new(s.view(), 48_000).map_err(e)?.ok_or("nothing sounds")?;
    let mut kept = Vec::new();
    for k in 0..25u64 {
        let at = (k * 997 + 313) % len.saturating_sub(100).max(1);
        let t0 = Instant::now();
        let x = mix.render(at, 2048);
        std::hint::black_box(&x);
        kept.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    Ok((proc::percentile(&mut kept, 0.5), proc::percentile(&mut cold_runs, 0.5)))
}

/// The first sound as the click: its sample index in the mono 48 kHz decode, as seconds.
fn clicks(path: &Path) -> Res<Vec<f64>> {
    let m = reader::open(path).map_err(e)?;
    let t = m.audio_track(None).ok_or("no audio")?.index;
    let x = m.audio(t, 48_000, 1).map_err(e)?;
    Ok(crate::metrics::click_onsets(&x, 48_000))
}

/// Mean luma of a CPU picture's Y plane, 0 to 255 (every eighth sample).
fn luma(f: &VideoFrame) -> Option<f64> {
    let Pixels::Cpu(img) = &f.image.pixels else { return None };
    let p = img.planes.first()?;
    let (w, h) = (img.width as usize, img.height as usize);
    let wide = !matches!(img.format, PixelFormat::Nv12 | PixelFormat::Yuv { depth: 8, .. });
    let shift = match img.format {
        PixelFormat::P010 | PixelFormat::P210 => 8,
        PixelFormat::Yuv { depth, .. } if depth > 8 => depth as u32 - 8,
        _ => 0,
    };
    let (mut sum, mut n) = (0f64, 0f64);
    for y in (0..h).step_by(8) {
        for x in (0..w).step_by(8) {
            let v = if wide {
                let o = y * p.stride + x * 2;
                u16::from_le_bytes([p.data[o], p.data[o + 1]]) as u32
            } else {
                p.data[y * p.stride + x] as u32
            };
            sum += (v >> shift) as f64;
            n += 1.0;
        }
    }
    (n > 0.0).then(|| sum / n)
}

/// The A/V offset in ms: the mean over the flashes of the click's time minus the time of the
/// frame where the picture goes bright (a frame whose mean luma crosses 128), both read by
/// Lightair's decoders.
pub fn avsync_offset_ms(path: &Path) -> Res<f64> {
    setup();
    let m = reader::open(path).map_err(e)?;
    let mut v = m.video(cpu_options()).map_err(e)?;
    let tb = v.timebase();
    let (mut flashes, mut prev) = (Vec::new(), false);
    while let Some(f) = v.next_frame().map_err(e)? {
        let bright = luma(&f).ok_or("no CPU picture")? > 128.0;
        if bright && !prev {
            flashes.push(tb.to_ns(f.pts) as f64 / 1e9);
        }
        prev = bright;
    }
    let clicks = clicks(path)?;
    if flashes.is_empty() || clicks.is_empty() {
        return Err("no flashes or clicks found".into());
    }
    let offs: Vec<f64> = flashes.iter().zip(&clicks).map(|(f, c)| (c - f) * 1000.0).collect();
    Ok(offs.iter().sum::<f64>() / offs.len() as f64)
}

/// A file's sound at its own rate and mono (`resample` then changes the rate).
fn native_mono(path: &Path) -> Res<(Vec<f32>, u32)> {
    let m = reader::open(path).map_err(e)?;
    let t = m.audio_track(None).ok_or("no audio")?;
    let rate = t.audio.as_ref().ok_or("no audio")?.rate;
    let index = t.index;
    Ok((m.audio(index, rate, 1).map_err(e)?, rate))
}

/// The file at `to_rate` through `lightair_render::sound::resample` (the high-quality one that
/// exports use), mono f32.
pub fn resample(path: &Path, to_rate: u32) -> Res<Vec<f32>> {
    setup();
    let (x, rate) = native_mono(path)?;
    Ok(resample_audio(&x, rate, to_rate, 1, Quality::Best))
}

/// The file's sound brought to `target` LUFS with the true peak held under the ceiling (the
/// exports' normaliser, `SoundOut`), then measured by the bench's own meter.
pub fn loudness_run(path: &Path, target: f32) -> Res<LoudnessRun> {
    setup();
    let (mut project, len) = single(path)?;
    let s = project.first_mut();
    let t = Target { lufs: target, ceiling_db: CEILING_DB };
    let mut out = SoundOut::new(s.view(), (0, len), Format::MIX, Some(t)).map_err(e)?.ok_or("nothing sounds")?;
    let before = out.loudness_before().ok_or("no measurement")?;
    let mut x = Vec::new();
    while let Some(p) = out.read(48_000) {
        x.extend(p);
    }
    Ok(LoudnessRun {
        lufs: crate::metrics::loudness_lufs(&x, 2, 48_000),
        true_peak_db: crate::metrics::true_peak_db(&x, 2),
        before_lufs: before.integrated,
        before_tp: before.true_peak_db,
        limited: before.true_peak_db + (target - before.integrated.unwrap_or(target)) > CEILING_DB - 0.1,
    })
}

// ---------------------------------------------------------------- colour and correctness

/// The first frame as the Editor shows it, RGBA at the file's shown size (converted on the GPU).
pub fn first_frame_rgba(path: &Path) -> Res<(u32, u32, Vec<u8>)> {
    setup();
    let p = NativeBackend.probe(path).map_err(e)?;
    let px = NativeBackend.frame_at(path, 0, (p.width, p.height)).map_err(e)?;
    Ok((p.width, p.height, px))
}

/// Gives `out` a CPU picture's planes as planar rows at the sizes FFmpeg's `yuv420p`,
/// `yuv420p10le` and `yuv422p10le` have (the biplanar formats' chroma split, their 10 bits
/// brought down from the high end of 16): the bytes of FFmpeg's raw output for that format.
fn emit_frame(f: &VideoFrame, out: &mut dyn FnMut(&[u8])) -> Res<()> {
    let Pixels::Cpu(img) = &f.image.pixels else { return Err("not a CPU picture".into()) };
    let (w, hh) = (img.width as usize, img.height as usize);
    let mut rows = |plane: usize, width: usize, height: usize, bytes: usize| {
        let p = &img.planes[plane];
        for y in 0..height {
            out(&p.data[y * p.stride..y * p.stride + width * bytes]);
        }
    };
    match img.format {
        PixelFormat::Yuv { depth, chroma_shift: (sx, sy) } => {
            let b = if depth > 8 { 2 } else { 1 };
            let (cw, ch) = (w.div_ceil(1 << sx), hh.div_ceil(1 << sy));
            rows(0, w, hh, b);
            rows(1, cw, ch, b);
            rows(2, cw, ch, b);
        }
        PixelFormat::Nv12 | PixelFormat::P010 | PixelFormat::P210 => {
            let wide = img.format != PixelFormat::Nv12;
            let sy = (img.format != PixelFormat::P210) as usize;
            let (cw, ch) = (w.div_ceil(2), hh.div_ceil(1 << sy));
            let sample = |p: &lightair_media::decode::Plane, x: usize, y: usize| -> u16 {
                if wide {
                    let o = y * p.stride + x * 2;
                    u16::from_le_bytes([p.data[o], p.data[o + 1]]) >> 6
                } else {
                    p.data[y * p.stride + x] as u16
                }
            };
            let (yp, cp) = (&img.planes[0], &img.planes[1]);
            // one row at a time
            let mut line: Vec<u8> = Vec::with_capacity(w * 2);
            let mut put_row = |out: &mut dyn FnMut(&[u8]), n: usize, get: &dyn Fn(usize) -> u16| {
                line.clear();
                for x in 0..n {
                    let v = get(x);
                    if wide {
                        line.extend_from_slice(&v.to_le_bytes());
                    } else {
                        line.push(v as u8);
                    }
                }
                out(&line);
            };
            for y in 0..hh {
                put_row(out, w, &|x| sample(yp, x, y));
            }
            for c in 0..2 {
                for y in 0..ch {
                    put_row(out, cw, &|x| sample(cp, x * 2 + c, y));
                }
            }
        }
        _ => return Err("a picture format with no planar form to compare".into()),
    }
    Ok(())
}

fn hash_text(h: Sha256) -> String {
    h.finalize().iter().take(6).map(|b| format!("{b:02x}")).collect()
}

/// Every frame (at most `max`) of the first video track in order through `sink`, as
/// [`emit_frame`] lays them out. `soft`: Lightair's own software decoder (what a computer with
/// no platform decoder runs), else the decoder the reader picks on this computer
/// (VideoToolbox, rav1d, libvpx...). Returns the number of frames.
fn decode_frames(path: &Path, soft: bool, max: usize, sink: &mut dyn FnMut(&[u8])) -> Res<usize> {
    setup();
    let mut n = 0;
    if !soft {
        let m = reader::open(path).map_err(e)?;
        let mut v = m.video(cpu_options()).map_err(e)?;
        while n < max {
            let Some(f) = v.next_frame().map_err(e)? else { break };
            emit_frame(&f, sink)?;
            n += 1;
        }
        return if n == 0 { Err("no frames".into()) } else { Ok(n) };
    }
    let info = lightair_media::probe(path).map_err(e)?;
    let track = info.tracks.iter().find(|t| t.kind == TrackKind::Video).ok_or("no video track")?.clone();
    let mut dec = lightair_media::decode::soft::video_decoder(&track, cpu_options()).map_err(e)?;
    let mut demux = lightair_media::demux::open(path).map_err(e)?;
    demux.select(&[track.index]);
    let mut drain = |dec: &mut Box<dyn lightair_media::decode::VideoDecoder>, n: &mut usize| -> Res<()> {
        while *n < max {
            let Some(f) = dec.receive().map_err(e)? else { break };
            emit_frame(&f, sink)?;
            *n += 1;
        }
        Ok(())
    };
    while n < max {
        let Some(p) = demux.read().map_err(e)? else { break };
        if p.track != track.index {
            continue;
        }
        dec.send(&p).map_err(e)?;
        drain(&mut dec, &mut n)?;
    }
    if n < max {
        dec.flush().map_err(e)?;
        drain(&mut dec, &mut n)?;
    }
    if n == 0 { Err("no frames".into()) } else { Ok(n) }
}

/// The decoded picture planes of the first video track, every frame in order, as SHA-256 of
/// what FFmpeg's `-f hash` would hash (its planar pixel format); the first 12 hex digits.
pub fn decode_hash(path: &Path) -> Res<String> {
    let mut h = Sha256::new();
    decode_frames(path, false, usize::MAX, &mut |b| h.update(b))?;
    Ok(hash_text(h))
}

/// As [`decode_hash`] through Lightair's software decoder, `None` when there is none for the
/// codec.
pub fn decode_hash_soft(path: &Path) -> Option<String> {
    let mut h = Sha256::new();
    decode_frames(path, true, usize::MAX, &mut |b| h.update(b)).ok()?;
    Some(hash_text(h))
}

/// The first `frames` frames as FFmpeg's raw planar bytes, by the reader's decoder or by
/// Lightair's software decoder.
pub fn decode_raw(path: &Path, soft: bool, frames: usize) -> Res<Vec<u8>> {
    let mut out = Vec::new();
    decode_frames(path, soft, frames, &mut |b| out.extend_from_slice(b))?;
    Ok(out)
}

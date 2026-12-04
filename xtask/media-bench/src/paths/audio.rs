//! Audio paths: waveform decode, the mix, loudness, the resampler, start latency, A/V offset.

use std::io::Read;
use std::process::Stdio;
use std::time::Instant;

use anyhow::Result;

use super::*;
use crate::lightair;
use crate::metrics;
use crate::table::Verdict;

pub fn waveform(ctx: &Ctx, rows: &mut Vec<Row>) -> Result<()> {
    for name in ["music.mp3", "music.flac", "aac_priming.m4a", "music_s16.wav", "h264_1080p30_bf.mp4"]
        .into_iter()
        .take(ctx.n(5, 2))
    {
        let Some(p) = file(name) else { continue };
        let mut r = Row::new(
            "waveform",
            "Waveform: decode a whole track (f32, 48 kHz, stereo)",
            name,
            ">= 2x faster than today",
        );
        // today: `sound.rs` ffmpeg_decode_track
        let today = av(&["-i", &s(&p), "-map", "0:a:0", "-f", "f32le", "-ac", "2", "-ar", "48000", "-"]);
        let best = av(&["-threads", "0", "-i", &s(&p), "-map", "0:a:0", "-ac", "2", "-ar", "48000", "-f", "null", "-"]);
        r.best = Cell::Meas(ff_median(&best, ctx.n(7, 3))?);
        r.today = Cell::Meas(ff_median(&today, ctx.n(7, 3))?);
        r.set_lightair(lightair::waveform_meas(&p));
        r.judge(|l, _, t| l.wall_ms * 2.0 <= t.wall_ms);
        rows.push(r);
    }
    Ok(())
}

/// `sound.rs`'s per-input graph: each input cut into clips at their speeds, joined, then mixed.
fn today_mix_graph(inputs: usize, clips: &[(f64, f64, f64)]) -> String {
    let mut f = String::new();
    for i in 0..inputs {
        for (k, (a, b, speed)) in clips.iter().enumerate() {
            let tempo =
                if *speed < 0.5 { format!("atempo={},atempo=0.5", speed / 0.5) } else { format!("atempo={speed}") };
            f.push_str(&format!("[{i}:a]atrim=start={a:.3}:end={b:.3},asetpts=PTS-STARTPTS,{tempo}[a{i}c{k}];"));
        }
        for k in 0..clips.len() {
            f.push_str(&format!("[a{i}c{k}]"));
        }
        f.push_str(&format!("concat=n={}:v=0:a=1[a{i}];", clips.len()));
    }
    for i in 0..inputs {
        f.push_str(&format!("[a{i}]"));
    }
    f.push_str(&format!("amix=inputs={inputs}:normalize=0:dropout_transition=0[aout]"));
    f
}

fn decode_f32(p: &Path, rate: u32, channels: u32, af: Option<&str>) -> Result<(Meas, Vec<f32>)> {
    let mut a = av(&["-i", &s(p)]);
    if let Some(af) = af {
        a.extend(av(&["-af", af]));
    }
    a.extend(av(&["-f", "f32le", "-ac", &channels.to_string(), "-ar", &rate.to_string(), "-"]));
    let (m, d) = run_ff(a, Options { keep_stdout: true, feed: None })?;
    Ok((m, metrics::f32le(&d.stdout)))
}

fn lufs_text(x: &[f32], ch: usize, rate: u32) -> String {
    format!("{:.2} LUFS, true peak {:.2} dBTP", metrics::loudness_lufs(x, ch, rate), metrics::true_peak_db(x, ch))
}

pub fn sound(ctx: &Ctx, rows: &mut Vec<Row>) -> Result<()> {
    // --- the mix: today's graph over two inputs and three clips
    if let (Some(a), Some(b)) = (file("music.mp3"), file("music.flac")) {
        let clips = [(0.0, 2.0, 1.0), (3.0, 5.0, 1.25), (1.0, 3.0, 0.8)];
        let graph = today_mix_graph(2, &clips);
        let base = |sink: &[&str]| {
            let mut v = av(&["-i", &s(&a), "-i", &s(&b), "-filter_complex", &graph, "-map", "[aout]"]);
            v.extend(av(sink));
            v
        };
        let today = base(&["-f", "f32le", "-ac", "2", "-ar", "48000", "-"]);
        let best = base(&["-ac", "2", "-ar", "48000", "-f", "null", "-"]);
        let mut r = Row::new(
            "sound",
            "Sound: mix two tracks, three clips each (today's graph)",
            "music.mp3 + music.flac",
            "play and seek start within one audio buffer; loudness within 0.1 LU",
        );
        r.best = Cell::Meas(ff_median(&best, ctx.n(5, 3))?);
        let (mut m, d) = run_ff(today, Options { keep_stdout: true, feed: None })?;
        let x = metrics::f32le(&d.stdout);
        m.note = lufs_text(&x, 2, 48_000);
        r.today = Cell::Meas(m);
        match lightair::mix_meas(&[&a, &b]) {
            Ok((mut lm, lx)) => {
                lm.note = lufs_text(&lx, 2, 48_000);
                r.lightair = Cell::Meas(lm);
                r.judge(|l, _, t| l.wall_ms <= t.wall_ms);
            }
            Err(e) => r.lightair = Cell::Text(format!("pending: {e}")),
        }
        rows.push(r);
    }
    // --- start latency: the time to the first samples of a seek into a file
    if let Some(p) = file("aac_priming.m4a") {
        let mut runs = Vec::new();
        for _ in 0..ctx.n(9, 4) {
            let t0 = Instant::now();
            let mut c = proc::ffmpeg(&["-ss", "3", "-i", &s(&p), "-f", "f32le", "-ac", "2", "-ar", "48000", "-"]);
            let mut child = c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
            let mut buf = vec![0u8; 2048 * 8];
            child.stdout.take().unwrap().read_exact(&mut buf)?;
            runs.push(t0.elapsed().as_secs_f64() * 1000.0);
            let _ = child.kill();
            let _ = child.wait();
        }
        let med = proc::percentile(&mut runs, 0.5);
        let mut r = Row::new(
            "sound",
            "Sound: start after a seek (time to the first 2048 frames)",
            "aac_priming.m4a",
            "within one audio buffer (about 10 ms)",
        );
        r.today = Cell::Text(format!("{med:.1} ms (a new ffmpeg per play and seek)"));
        r.best = Cell::Text("same".into());
        match lightair::sound_start(&p) {
            Ok((kept, cold)) => {
                r.lightair = Cell::Text(format!(
                    "{kept:.3} ms to the first 2048 frames after a seek with the mix kept (what play and seek do while the sequence is unchanged); {cold:.1} ms for a new mix's first play (its first window read)"
                ));
                r.verdict = if kept <= 10.7 { Verdict::Pass } else { Verdict::Fail };
            }
            Err(e) => r.lightair = Cell::Text(format!("pending: {e}")),
        }
        rows.push(r);
    }
    // --- loudness: the meter this bench uses against FFmpeg's ebur128
    if let Some(p) = file("noise_loudness.wav") {
        let (_, x) = decode_f32(&p, 48_000, 2, None)?;
        let out =
            proc::ffmpeg(&["-nostats", "-v", "info", "-i", &s(&p), "-af", "ebur128=peak=true", "-f", "null", "-"])
                .stdin(Stdio::null())
                .output()?;
        let log = String::from_utf8_lossy(&out.stderr).into_owned();
        let summary = log.rsplit("Summary:").next().unwrap_or("");
        let grab = |key: &str| {
            summary
                .lines()
                .find(|l| l.trim_start().starts_with(key))
                .and_then(|l| l.split_whitespace().nth(1)?.parse::<f64>().ok())
        };
        let (i, tp) = (grab("I:"), grab("Peak:"));
        let mine = metrics::loudness_lufs(&x, 2, 48_000);
        let mine_tp = metrics::true_peak_db(&x, 2);
        let mut r = Row::new(
            "sound",
            "Loudness and true peak of a program (the bench's meter against ebur128)",
            "noise_loudness.wav",
            "within 0.1 LU of the target; true peak <= the ceiling",
        );
        r.best = Cell::Text(format!(
            "ebur128: {} LUFS, {} dBTP",
            i.map(|v| format!("{v:.1}")).unwrap_or("?".into()),
            tp.map(|v| format!("{v:.1}")).unwrap_or("?".into())
        ));
        r.today = Cell::Text(format!(
            "bench meter: {mine:.2} LUFS, {mine_tp:.2} dBTP (difference {:+.2} LU, {:+.2} dB)",
            i.map(|v| mine - v).unwrap_or(f64::NAN),
            tp.map(|v| mine_tp - v).unwrap_or(f64::NAN)
        ));
        // the exports' normaliser (SoundOut) to two targets, the second hot enough to need the
        // true-peak limiter, measured by the bench's own meter
        let mut parts = Vec::new();
        let mut pass = true;
        for target in [-16.0f32, -9.0] {
            match lightair::loudness_run(&p, target) {
                Ok(l) => {
                    let ok = (l.lufs - target as f64).abs() <= 0.1 && l.true_peak_db <= -1.0 + 0.05;
                    pass &= ok;
                    parts.push(format!(
                        "target {target:.0} LUFS{}: got {:.2} LUFS, true peak {:.2} dBTP (ceiling -1.0){}",
                        if l.limited { " with the limiter" } else { "" },
                        l.lufs,
                        l.true_peak_db,
                        if ok { "" } else { " MISSED" }
                    ));
                    if target == -16.0 {
                        parts.insert(
                            0,
                            format!(
                                "Lightair's meter before: {} LUFS, {:.2} dBTP (bench meter {mine:.2}, {mine_tp:.2})",
                                l.before_lufs.map(|v| format!("{v:.2}")).unwrap_or("?".into()),
                                l.before_tp
                            ),
                        );
                    }
                }
                Err(e) => {
                    parts.push(format!("pending: {e}"));
                    pass = false;
                }
            }
        }
        r.lightair = Cell::Text(parts.join("; "));
        r.verdict = if pass { Verdict::Pass } else { Verdict::Fail };
        rows.push(r);
    }
    // --- the resampler
    if let (Some(sweep), Some(tone)) = (file("sweep_96k.wav"), file("tone1k_96k.wav")) {
        let swr_best = "aresample=resampler=swr:filter_size=128:phase_shift=15:cutoff=0.99:linear_interp=0";
        let measure_with = |af: Option<&str>| -> Result<(Meas, String, (f64, f64))> {
            let (m, sw) = decode_f32(&sweep, 48_000, 1, af)?;
            let (_, tn) = decode_f32(&tone, 48_000, 1, af)?;
            let q = (metrics::sweep_alias_db(&sw, 48_000, 26_000.0), metrics::thd_n_db(&tn, 48_000, 1000.0));
            Ok((m, format!("aliasing {:.1} dBFS, THD+N {:.1} dB", q.0, q.1), q))
        };
        let (mt, tt, qt) = measure_with(None)?;
        let (mb, tb, _) = measure_with(Some(swr_best))?;
        let mut r = Row::new(
            "sound",
            "Resampler 96 to 48 kHz: aliasing (sweep above 26 kHz) and THD+N (1 kHz)",
            "sweep_96k.wav, tone1k_96k.wav",
            "cleaner than swr's default (lower aliasing and THD+N)",
        );
        r.today = Cell::Text(format!("swr default: {tt}; {:.0} ms", mt.wall_ms));
        r.best =
            Cell::Text(format!("swr tuned (filter_size 128, phase_shift 15, cutoff 0.99): {tb}; {:.0} ms", mb.wall_ms));
        match (lightair::resample(&sweep, 48_000), lightair::resample(&tone, 48_000)) {
            (Ok(sw), Ok(tn)) => {
                let (a, t) = (metrics::sweep_alias_db(&sw, 48_000, 26_000.0), metrics::thd_n_db(&tn, 48_000, 1000.0));
                r.lightair = Cell::Text(format!("aliasing {a:.1} dBFS, THD+N {t:.1} dB"));
                r.verdict = if a < qt.0 && t < qt.1 { Verdict::Pass } else { Verdict::Fail };
            }
            (Err(e), _) | (_, Err(e)) => r.lightair = Cell::Text(format!("pending: {e}")),
        }
        rows.push(r);
    }
    Ok(())
}

/// First frame times of the flashes and the click onsets, as FFmpeg decodes them: offsets in ms.
fn av_offsets(p: &Path) -> Result<Vec<f64>> {
    let out =
        proc::ffmpeg(&["-v", "info", "-i", &s(p), "-an", "-vf", "scale=16:9,format=gray,showinfo", "-f", "null", "-"])
            .stdin(Stdio::null())
            .output()?;
    let log = String::from_utf8_lossy(&out.stderr);
    let mut flashes = Vec::new();
    let mut prev_bright = false;
    for l in log.lines().filter(|l| l.contains("Parsed_showinfo") && l.contains("pts_time:")) {
        let t: Option<f64> =
            l.split("pts_time:").nth(1).and_then(|x| x.split_whitespace().next()).and_then(|x| x.parse().ok());
        let mean: Option<f64> =
            l.split("mean:[").nth(1).and_then(|x| x.split([' ', ']']).next()).and_then(|x| x.parse().ok());
        if let (Some(t), Some(m)) = (t, mean) {
            let bright = m > 128.0;
            if bright && !prev_bright {
                flashes.push(t);
            }
            prev_bright = bright;
        }
    }
    let (_, x) = decode_f32(p, 48_000, 1, None)?;
    let clicks = metrics::click_onsets(&x, 48_000);
    Ok(flashes.iter().zip(&clicks).map(|(f, c)| (c - f) * 1000.0).collect())
}

pub fn avsync(ctx: &Ctx, rows: &mut Vec<Row>) -> Result<()> {
    for name in ["avsync_flash_click.mp4", "avsync_flash_click_pcm.mov"].into_iter().take(ctx.n(2, 1)) {
        let Some(p) = file(name) else { continue };
        let offs = av_offsets(&p)?;
        let mut r = Row::new(
            "avsync",
            "A/V offset (click minus flash, every second for 6 s)",
            name,
            "0 +- 1 sample (0.02 ms) at the start and after an hour",
        );
        let text = if offs.is_empty() {
            "no flashes or clicks found".to_string()
        } else {
            let mean = offs.iter().sum::<f64>() / offs.len() as f64;
            let max = offs.iter().fold(0.0f64, |a, b| a.max(b.abs()));
            format!("mean {mean:+.3} ms, worst {max:.3} ms over {} events", offs.len())
        };
        r.best = Cell::Text(format!("decode: {text}"));
        r.today = Cell::Text("same decode path".into());
        match lightair::avsync_offset_ms(&p) {
            Ok(ms) => {
                r.lightair = Cell::Text(format!("{ms:+.3} ms"));
                r.verdict = if ms.abs() <= 0.0209 { Verdict::Pass } else { Verdict::Fail };
            }
            Err(e) => r.lightair = Cell::Text(format!("pending: {e}")),
        }
        rows.push(r);
    }
    Ok(())
}

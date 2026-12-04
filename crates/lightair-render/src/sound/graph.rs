//! The sequence's sound as an FFmpeg filter graph: kept only as the reference the Rust mix
//! ([`crate::mix`]) is compared against in tests. Nothing in Lightair plays, measures or exports
//! through it; it goes when the FFmpeg backend does.

use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

use super::{RATE, sound_files, sounding};
use crate::duck::DuckCurve;
use crate::media::{self, MediaError};
use crate::sequence::{Clip, SeqRef};

/// FFmpeg's `atempo` stages for `speed` (each takes 0.5..100): halves until what's left is in
/// range.
fn tempo_chain(speed: f64) -> String {
    let mut s = speed.clamp(crate::keys::SPEED_MIN as f64, crate::keys::SPEED_MAX as f64);
    let mut out = Vec::new();
    while s < 0.5 {
        out.push("atempo=0.5".to_string());
        s /= 0.5;
    }
    out.push(format!("atempo={s:.6}"));
    out.join(",")
}

/// A clip's volume over its own time `t` (seconds from its start) as an FFmpeg expression.
fn volume_expr(c: &Clip) -> String {
    let k = &c.volume_keys;
    if k.is_empty() {
        return format!("{:.4}", c.volume);
    }
    let mut e = format!("{:.4}", k[k.len() - 1].volume);
    for i in (0..k.len() - 1).rev() {
        let (a, b) = (&k[i], &k[i + 1]);
        let (ta, tb) = (a.at_ms as f64 / 1000.0, b.at_ms as f64 / 1000.0);
        e = format!(
            "if(lt(t,{tb:.3}),{:.4}+({:.4})*(max(t,{ta:.3})-{ta:.3})/{:.3},{e})",
            a.volume,
            b.volume - a.volume,
            (tb - ta).max(0.001)
        );
    }
    e
}

/// The sound of the whole sequence as an FFmpeg filter over `inputs` (in order, from input
/// 1), or `None` when nothing makes a sound.
pub fn mix_of(seq: SeqRef<'_>) -> (Vec<PathBuf>, Option<String>) {
    mix_of_at(seq, 0)
}

/// A compound's mix put inside another's: its inputs numbered from after `base`, its labels
/// given `prefix` (so its `[aout]` is `[<prefix>aout]`).
fn relabel(graph: &str, base: usize, prefix: &str) -> String {
    let mut out = String::with_capacity(graph.len() + 64);
    let mut rest = graph;
    while let Some(i) = rest.find('[') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let Some(j) = after.find(']') else {
            out.push_str(&rest[i..]);
            return out;
        };
        let label = &after[..j];
        match label.split_once(':') {
            // an input: `[3:a]`, `[3:a:1]`
            Some((n, tail)) if n.chars().all(|c| c.is_ascii_digit()) && !n.is_empty() => {
                let n: usize = n.parse().unwrap_or(0);
                out.push_str(&format!("[{}:{tail}]", n + base));
            }
            _ => out.push_str(&format!("[{prefix}{label}]")),
        }
        rest = &after[j + 1..];
    }
    out.push_str(rest);
    out
}

fn mix_of_at(seq: SeqRef<'_>, depth: u8) -> (Vec<PathBuf>, Option<String>) {
    let mut inputs: Vec<PathBuf> = Vec::new();
    let mut parts = Vec::new();
    // compounds' own mixes, which parts read
    let mut nested: Vec<String> = Vec::new();
    // which parts are turned down under the others
    let mut ducked: Vec<bool> = Vec::new();
    for (t, c) in sounding(seq) {
        let c: &Clip = &c;
        // a compound clip's sound: its compound's mix, read as a file's sound would be
        let mut feeds: Vec<String> = Vec::new();
        if let Some(id) = c.compound {
            if let Some(n) = seq.nested(id).filter(|_| depth < 8)
                && let (more, Some(graph)) = mix_of_at(n, depth + 1)
            {
                let prefix = format!("n{}_", nested.len());
                nested.push(relabel(&graph, inputs.len(), &prefix));
                inputs.extend(more);
                feeds.push(format!("[{prefix}aout]"));
            }
        } else {
            for (f, track) in sound_files(seq, t, c) {
                inputs.push(f);
                let pick = track.map_or(String::new(), |n| format!(":{n}"));
                feeds.push(format!("[{}:a{pick}]", inputs.len()));
            }
        }
        for feed in feeds {
            let len = c.len_ms() as f64 / 1000.0;
            // a ramp at its average speed, so it fits (the graph can't vary its tempo)
            let (from, to, tempo) = if c.speed_ramped() {
                let avg = (c.out_ms - c.in_ms) as f64 / c.len_ms().max(1) as f64;
                (c.in_ms as f64 / 1000.0, c.out_ms as f64 / 1000.0, tempo_chain(avg))
            } else {
                (c.in_ms as f64 / 1000.0, c.out_ms as f64 / 1000.0, tempo_chain(c.speed as f64))
            };
            let mut shape = format!("volume='{}':eval=frame", volume_expr(c));
            if c.fade_in_ms > 0 {
                shape.push_str(&format!(",afade=t=in:st=0:d={:.3}", c.fade_in_ms as f64 / 1000.0));
            }
            if c.fade_out_ms > 0 {
                let d = (c.fade_out_ms as f64 / 1000.0).min(len);
                shape.push_str(&format!(",afade=t=out:st={:.3}:d={d:.3}", len - d));
            }
            // its track's fader and pan
            let g = t.gain();
            if (g - 1.0).abs() > 1e-6 {
                shape.push_str(&format!(",volume={g:.6}"));
            }
            if t.pan != 0.0 {
                let (l, r) = t.balance();
                shape.push_str(&format!(",aformat=channel_layouts=stereo,pan=stereo|c0={l:.4}*c0|c1={r:.4}*c1"));
            }
            parts.push(format!(
                "{feed}atrim=start={from:.3}:end={to:.3},asetpts=PTS-STARTPTS,{tempo},{shape},adelay={}|{}[s{}]",
                c.start_ms,
                c.start_ms,
                parts.len()
            ));
            ducked.push(c.duck);
        }
    }
    if parts.is_empty() {
        return (inputs, None);
    }
    // the compounds' mixes first, then the parts that read them
    let body: String = nested.iter().chain(&parts).cloned().collect::<Vec<_>>().join(";");
    let labels = |pick: &dyn Fn(bool) -> bool| -> (String, usize) {
        let l: Vec<String> = (0..parts.len()).filter(|k| pick(ducked[*k])).map(|k| format!("[s{k}]")).collect();
        (l.concat(), l.len())
    };
    let (voices, nv) = labels(&|d| !d);
    let (music, nm) = labels(&|d| d);
    // the music down by the ducking curve while someone speaks: multiplied by its gain track
    let duck = (nv > 0 && nm > 0).then(|| crate::duck::curve(seq)).flatten().and_then(|c| {
        match gain_track(&c, seq.duration_ms() + 1_000) {
            Ok(path) => Some(path),
            Err(e) => {
                tracing::warn!("ducking: {e}");
                None
            }
        }
    });
    let f = match duck {
        Some(track) => {
            inputs.push(track);
            let g = inputs.len();
            format!(
                "{body};{voices}amix=inputs={nv}:normalize=0:dropout_transition=0[vmix];{music}amix=inputs={nm}:normalize=0:dropout_transition=0,aformat=sample_fmts=fltp:sample_rates={RATE}:channel_layouts=stereo[music];[{g}:a]aresample={RATE},aformat=sample_fmts=fltp:channel_layouts=mono,pan=stereo|c0=c0|c1=c0[gain];[music][gain]amultiply[ducked];[vmix][ducked]amix=inputs=2:normalize=0:dropout_transition=0[aout]"
            )
        }
        None => {
            let (all, n) = labels(&|_| true);
            format!("{body};{all}amix=inputs={n}:normalize=0:dropout_transition=0[aout]")
        }
    };
    // the master fader; then timestamps counted by samples from 0 (a sped part's leave the
    // ducked branch's off, and a trim or a seek after the mix goes by them)
    let master = if seq.master_db != 0.0 { format!("volume={:.3}dB,", seq.master_db) } else { String::new() };
    let f = format!("{}[premaster];[premaster]{master}asetpts=N/SR/TB[aout]", f.strip_suffix("[aout]").unwrap_or(&f));
    (inputs, Some(f))
}

/// FFmpeg reading the sequence's sound, its mix at `[aout]`; `None` if it has none.
fn mixing(seq: SeqRef<'_>) -> Result<Option<Command>, MediaError> {
    let (inputs, mix) = mix_of(seq);
    let Some(mix) = mix else { return Ok(None) };
    let mut cmd = media::command(media::ffmpeg()?);
    cmd.args(["-v", "error", "-y"]);
    for i in &inputs {
        cmd.arg("-i").arg(i);
    }
    // the inputs are numbered from 1 in the mix (0 is the pictures, when exporting)
    let f = (1..=inputs.len()).fold(mix, |f, n| f.replace(&format!("[{n}:a"), &format!("[{}:a", n - 1)));
    cmd.args(["-filter_complex", &f, "-map", "[aout]"]);
    Ok(Some(cmd))
}

/// The sequence's sound from `from_ms`, as it's mixed: FFmpeg writing interleaved stereo f32 at
/// `rate` to its stdout (for the player). Voices not yet cleaned play as they are.
pub fn stream(seq: SeqRef<'_>, from_ms: u64, rate: u32) -> Result<Option<Child>, MediaError> {
    let Some(mut cmd) = mixing(seq)? else { return Ok(None) };
    cmd.args([
        "-ss",
        &format!("{:.3}", from_ms as f64 / 1000.0),
        "-f",
        "f32le",
        "-ac",
        "2",
        "-ar",
        &rate.to_string(),
        "-",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
    Ok(Some(cmd.spawn()?))
}

/// The gain track's rate (samples a second): the curve is smooth, the graph resamples it.
const GAIN_RATE: u32 = 1_000;

/// The ducking curve as a gain track the graph multiplies the ducked mix by: a mono WAV of the
/// gain (a factor) at [`GAIN_RATE`], from 0 to `until_ms` (1 after the curve ends), in the cache.
fn gain_track(curve: &DuckCurve, until_ms: u64) -> Result<PathBuf, MediaError> {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for (t, d) in &curve.points {
        t.hash(&mut h);
        d.to_bits().hash(&mut h);
    }
    until_ms.hash(&mut h);
    let path = super::cache().join(format!("duck-{:016x}.wav", h.finish()));
    if path.is_file() {
        return Ok(path);
    }
    std::fs::create_dir_all(super::cache())?;
    let n = (until_ms * GAIN_RATE as u64 / 1000) as usize + 1;
    let samples: Vec<f32> = (0..n).map(|i| curve.gain_at(i as f64 * 1000.0 / GAIN_RATE as f64)).collect();
    let part = super::part_beside(&path);
    let mut f = std::io::BufWriter::new(std::fs::File::create(&part)?);
    let data = (samples.len() * 4) as u32;
    f.write_all(b"RIFF")?;
    f.write_all(&(36 + data).to_le_bytes())?;
    f.write_all(b"WAVEfmt ")?;
    f.write_all(&16u32.to_le_bytes())?;
    f.write_all(&3u16.to_le_bytes())?;
    f.write_all(&1u16.to_le_bytes())?;
    f.write_all(&GAIN_RATE.to_le_bytes())?;
    f.write_all(&(GAIN_RATE * 4).to_le_bytes())?;
    f.write_all(&4u16.to_le_bytes())?;
    f.write_all(&32u16.to_le_bytes())?;
    f.write_all(b"data")?;
    f.write_all(&data.to_le_bytes())?;
    for s in &samples {
        f.write_all(&s.to_le_bytes())?;
    }
    f.flush()?;
    drop(f);
    std::fs::rename(&part, &path)?;
    Ok(path)
}

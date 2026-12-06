//! Open and probe.

use std::path::Path;
use std::process::Command;

use anyhow::Result;

use super::*;
use crate::lightair::{self, Facts};
use crate::proc::ffprobe_bin;

const FILES: &[&str] = &[
    "h264_1080p30_bf.mp4",
    "moov_at_end.mp4",
    "fragmented.mp4",
    "vfr_phone_rot90.mp4",
    "editlist_trim.mp4",
    "multi_audio_named.mp4",
    "prores_422hq_1080p30.mov",
    "hevc_4k60_10bit.mp4",
    "music.mp3",
    "music.flac",
    "aac_priming.m4a",
];

fn ffprobe_cmd(path: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(ffprobe_bin());
    c.args(["-v", "error"]).args(args).arg(path);
    c
}

/// The three `ffprobe` runs the Editor makes to open a clip (`media.rs`: probe, audio track
/// names, contents), one after the other.
fn today_cmds(p: &Path) -> Vec<Command> {
    vec![
        ffprobe_cmd(
            p,
            &[
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=width,height,avg_frame_rate:stream_side_data=rotation:format=duration",
                "-of",
                "json",
            ],
        ),
        ffprobe_cmd(
            p,
            &["-select_streams", "a", "-show_entries", "stream=index:stream_tags=title,handler_name", "-of", "json"],
        ),
        ffprobe_cmd(
            p,
            &[
                "-show_entries",
                "stream=codec_type,width,height,nb_frames:stream_side_data=rotation:format=duration,format_name",
                "-of",
                "json",
            ],
        ),
    ]
}

fn best_cmd(p: &Path) -> Command {
    ffprobe_cmd(
        p,
        &["-show_entries", "format=duration:stream=codec_type,codec_name,width,height,avg_frame_rate", "-of", "json"],
    )
}

fn timed(mk: &dyn Fn() -> Vec<Command>, n: usize) -> Result<Meas> {
    let mut runs = Vec::new();
    for i in 0..=n {
        let mut m = Meas::default();
        for c in mk() {
            let d = measure(c, Options::default())?;
            m.wall_ms += d.meas.wall_ms;
            m.cpu_ms += d.meas.cpu_ms;
            m.rss_mb = m.rss_mb.max(d.meas.rss_mb);
        }
        if i > 0 {
            runs.push(m);
        }
    }
    Ok(median_of(runs))
}

/// What `ffprobe` says, in the terms Lightair's probe is compared in.
pub fn ffprobe_facts(p: &Path) -> Result<Facts> {
    let v = ffprobe_json(
        p,
        &["-show_entries", "format=duration:stream=codec_type,width,height,avg_frame_rate:stream_tags=title"],
    )?;
    let mut f = Facts {
        duration_s: v["format"]["duration"].as_str().and_then(|d| d.parse().ok()).unwrap_or(0.0),
        ..Default::default()
    };
    for st in v["streams"].as_array().cloned().unwrap_or_default() {
        match st["codec_type"].as_str() {
            Some("video") if st["avg_frame_rate"] != "0/0" || f.video_tracks == 0 => {
                f.video_tracks += 1;
                if f.video_tracks == 1 {
                    f.width = st["width"].as_u64().unwrap_or(0) as u32;
                    f.height = st["height"].as_u64().unwrap_or(0) as u32;
                }
            }
            Some("audio") => {
                f.audio_tracks += 1;
                f.audio_titles.push(st["tags"]["title"].as_str().unwrap_or("").to_string());
            }
            _ => {}
        }
    }
    Ok(f)
}

pub fn probe(ctx: &Ctx, rows: &mut Vec<Row>) -> Result<()> {
    let names: Vec<&str> = FILES.iter().copied().take(ctx.n(FILES.len(), 4)).collect();
    let mut agree = (0usize, 0usize);
    let mut notes = Vec::new();
    let mut first_err: Option<String> = None;
    for name in names {
        let Some(p) = file(name) else { continue };
        let moov_first = matches!(
            name,
            "h264_1080p30_bf.mp4"
                | "vfr_phone_rot90.mp4"
                | "editlist_trim.mp4"
                | "multi_audio_named.mp4"
                | "hevc_4k60_10bit.mp4"
        );
        let mut r = Row::new(
            "probe",
            "Open and probe",
            name,
            if moov_first { "<= 5 ms and <= 1/5 of ffprobe" } else { "<= 1/5 of ffprobe" },
        );
        r.best = Cell::Meas(timed(&|| vec![best_cmd(&p)], ctx.n(9, 4))?);
        r.today = Cell::Meas(timed(&|| today_cmds(&p), ctx.n(7, 3))?);
        match lightair::probe_meas(&p, 200) {
            Ok(m) => r.lightair = Cell::Meas(m),
            Err(e) => r.lightair = Cell::Text(format!("pending: {e}")),
        }
        r.judge(|l, b, _| (!moov_first || l.wall_ms <= 5.0) && l.wall_ms <= b.wall_ms / 5.0);
        // agreement with ffprobe
        if let Err(e) = lightair::facts(&p) {
            first_err = first_err.or(Some(format!("{name}: {e}")));
        }
        if let (Ok(a), Ok(b)) = (lightair::facts(&p), ffprobe_facts(&p)) {
            agree.1 += 1;
            let mut bad = Vec::new();
            if (a.duration_s - b.duration_s).abs() > 0.05 {
                bad.push(format!("duration {:.3} vs {:.3}", a.duration_s, b.duration_s));
            }
            if (a.width, a.height) != (b.width, b.height) && a.video_tracks > 0 {
                bad.push(format!("size {}x{} vs {}x{}", a.width, a.height, b.width, b.height));
            }
            if (a.video_tracks, a.audio_tracks) != (b.video_tracks, b.audio_tracks) {
                bad.push("track counts".into());
            }
            if !b.audio_titles.iter().all(String::is_empty) && a.audio_titles != b.audio_titles {
                bad.push("audio track names".into());
            }
            if bad.is_empty() {
                agree.0 += 1;
            } else {
                notes.push(format!("{name}: {}", bad.join(", ")));
            }
        }
        rows.push(r);
    }
    let mut r = Row::new("probe", "Probe agrees with ffprobe", "corpus", "same results on every file ffprobe reads");
    if agree.1 == 0 {
        r.lightair = Cell::Text(format!("pending: {}", first_err.unwrap_or_default()));
    } else {
        r.lightair = Cell::Text(format!(
            "{}/{} files agree{}",
            agree.0,
            agree.1,
            if notes.is_empty() { String::new() } else { format!("; {}", notes.join("; ")) }
        ));
        r.verdict = if agree.0 == agree.1 { crate::table::Verdict::Pass } else { crate::table::Verdict::Fail };
    }
    r.best = Cell::Text("reference".into());
    rows.push(r);
    Ok(())
}

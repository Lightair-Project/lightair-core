//! What an Editor export carries for where it's going: the canvas's captions as subtitles (in
//! the file and beside it), and its sound brought to a platform's loudness, as FFmpeg's own
//! tools read them. Needs FFmpeg (skipped without it) and a GPU.

use std::path::{Path, PathBuf};
use std::process::Command;

use lightair_render::exporter::{ExportSettings, PRESETS};
use lightair_render::loudness::LoudnessTarget;
use lightair_render::media;
use lightair_render::seqrender::SequenceRenderer;
use lightair_render::sequence::{Media, Project};
use lightair_render::subtitles::{SubtitleFile, SubtitleOut};

fn lavfi(dir: &Path, name: &str, input: &str) -> Option<PathBuf> {
    let out = dir.join(name);
    Command::new(media::ffmpeg().ok()?)
        .args(["-v", "error", "-y", "-f", "lavfi", "-i", input])
        .arg(&out)
        .status()
        .ok()?
        .success()
        .then_some(out)
}

fn ffmpeg_says(args: &[&str], file: &Path) -> String {
    let out = Command::new(media::ffmpeg().unwrap())
        .args(["-v", "info", "-nostats", "-i"])
        .arg(file)
        .args(args)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr)
}

/// The text of the SubRip cue timed `times`, without the style tags a `tx3g` track's text
/// style comes out as (`<font face=… size=…>`).
fn cue_after<'a>(srt: &'a str, times: &str) -> Option<&'a str> {
    let line = srt[srt.find(&format!("{times}\n"))? + times.len() + 1..].lines().next()?;
    let line = if line.starts_with("<font") { &line[line.find('>')? + 1..] } else { line };
    Some(line.strip_suffix("</font>").unwrap_or(line))
}

fn renderer(p: &Project) -> Option<SequenceRenderer> {
    SequenceRenderer::new(p.first()).map_err(|e| eprintln!("no renderer here ({e}); skipping")).ok()
}

#[test]
fn captions_go_out_in_the_file_and_beside_it_timed_from_the_exported_range() {
    crate::sound_cache();
    let dir = tempfile::tempdir().unwrap();
    let Some(red) = lavfi(dir.path(), "red.mp4", "color=c=red:s=320x180:r=30:d=3") else {
        eprintln!("FFmpeg isn't installed; skipping");
        return;
    };
    let mut p = Project::new("", (320, 180), 30);
    let mut s = p.first_mut();
    let m = s.add_media(Media::from_file(&red).unwrap());
    s.append(m).unwrap();
    let (style, place) = s.caption_style();
    let lines = [(500, 1_500, "Hello there".to_string()), (2_000, 2_800, "Second line".to_string())];
    s.set_captions(&lines, &style, place);
    let Some(mut r) = renderer(&p) else { return };
    let settings = ExportSettings {
        audio: None,
        subtitles: SubtitleOut { embed: true, file: Some(SubtitleFile::Vtt) },
        ..ExportSettings::default()
    };
    let out = r.export_with(&dir.path().join("captioned"), &settings, (1_000, 3_000), |_| true).unwrap();

    let inside = ffmpeg_says(&["-map", "0:s:0", "-f", "srt", "-"], &out);
    assert!(inside.contains("mov_text"), "a subtitle track in the MP4: {inside}");
    assert_eq!(cue_after(&inside, "00:00:00,000 --> 00:00:00,500"), Some("Hello there"), "{inside}");
    assert_eq!(cue_after(&inside, "00:00:01,000 --> 00:00:01,800"), Some("Second line"), "{inside}");
    let beside = std::fs::read_to_string(out.with_extension("vtt")).unwrap();
    assert!(beside.starts_with("WEBVTT") && beside.contains("00:00:01.000 --> 00:00:01.800\nSecond line"), "{beside}");
}

#[test]
fn an_export_brought_to_a_loudness_reads_at_it_on_ffmpegs_meter() {
    crate::sound_cache();
    let dir = tempfile::tempdir().unwrap();
    // a quiet tone with a loud click every half second: its peaks are far above its loudness
    let peaky = "aevalsrc=0.03*sin(2*PI*440*t)+0.9*sin(2*PI*3000*t)*lt(mod(t\\,0.5)\\,0.002):s=48000:d=6";
    let Some(tone) = lavfi(dir.path(), "peaky.wav", peaky) else {
        eprintln!("FFmpeg isn't installed; skipping");
        return;
    };
    let mut p = Project::new("", (320, 180), 30);
    let mut s = p.first_mut();
    let m = s.add_media(Media::from_file(&tone).unwrap());
    s.place(m, 0, None).unwrap();
    let Some(mut r) = renderer(&p) else { return };
    // the Podcast preset (AAC in M4A), for streaming
    let podcast = PRESETS.iter().find(|(name, _, _)| *name == "Podcast").expect("a podcast preset").2;
    let settings = ExportSettings { loudness: LoudnessTarget::Streaming, ..podcast };
    let out = r.export_with(&dir.path().join("loud"), &settings, (0, 6_000), |_| true).unwrap();

    let meter = ffmpeg_says(&["-af", "ebur128=peak=true", "-f", "null", "-"], &out);
    let summary = &meter[meter.rfind("Summary:").expect("ebur128's summary")..];
    let number = |label: &str| -> f32 {
        let at = summary.find(label).unwrap_or_else(|| panic!("{label} in {summary}")) + label.len();
        summary[at..].split_whitespace().next().unwrap().parse().unwrap()
    };
    let (lufs, peak) = (number("I:"), number("Peak:"));
    assert!((lufs + 14.0).abs() <= 0.5, "{lufs} LUFS");
    assert!(peak <= -1.0, "true peak {peak} dBTP");
}

//! What an Editor export carries for where it's going: the canvas's captions as subtitles (in
//! the file, read back by Lightair's own reader, and beside it), and (with `ffmpeg-oracle`) its
//! sound brought to a platform's loudness as FFmpeg's meter reads it. Needs a GPU.

use lightair_media::packet::TextFormat;
use lightair_media::{Codec, Timebase, TrackKind};
use lightair_render::exporter::ExportSettings;
use lightair_render::seqrender::SequenceRenderer;
use lightair_render::sequence::{Media, Project};
use lightair_render::subtitles::{SubtitleFile, SubtitleOut};

use crate::support::{RED, solid};

fn renderer(p: &Project) -> Option<SequenceRenderer> {
    SequenceRenderer::new(p.first()).map_err(|e| eprintln!("no renderer here ({e}); skipping")).ok()
}

/// A timed-text sample's text: a 16-bit length, then the UTF-8 (style boxes after it).
fn tx3g_text(sample: &[u8]) -> String {
    let n = u16::from_be_bytes([sample[0], sample[1]]) as usize;
    String::from_utf8(sample[2..2 + n].to_vec()).unwrap()
}

#[test]
fn captions_go_out_in_the_file_and_beside_it_timed_from_the_exported_range() {
    if !cfg!(any(target_os = "macos", windows)) {
        eprintln!("no H.264 encoder on this platform; skipping");
        return;
    }
    crate::sound_cache();
    let dir = tempfile::tempdir().unwrap();
    let Some(red) = solid(dir.path(), "red.mp4", (320, 180), RED, 3) else { return };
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

    // a timed-text track in the MP4: its cues' text at their times (ms), empty samples for gaps
    let mut d = lightair_media::demux::open(&out).unwrap();
    let t = d.tracks().iter().find(|t| t.kind == TrackKind::Subtitle).cloned().expect("a subtitle track in the MP4");
    assert_eq!(t.codec, Codec::Text(TextFormat::Tx3g));
    d.select(&[t.index]);
    let ms = |v: i64| t.timebase.rescale(v, Timebase::per_second(1_000));
    let mut cues = Vec::new();
    while let Some(p) = d.read().unwrap() {
        if p.track == t.index {
            let text = tx3g_text(&p.data);
            if !text.is_empty() {
                cues.push((ms(p.pts), ms(p.pts + p.duration), text));
            }
        }
    }
    assert_eq!(cues, [(0, 500, "Hello there".to_string()), (1_000, 1_800, "Second line".to_string())]);
    let beside = std::fs::read_to_string(out.with_extension("vtt")).unwrap();
    assert!(beside.starts_with("WEBVTT") && beside.contains("00:00:01.000 --> 00:00:01.800\nSecond line"), "{beside}");
}

/// The export's loudness on an independent meter: FFmpeg's `ebur128` (the comparison job's).
#[cfg(feature = "ffmpeg-oracle")]
#[test]
fn an_export_brought_to_a_loudness_reads_at_it_on_ffmpegs_meter() {
    use lightair_render::exporter::PRESETS;
    use lightair_render::loudness::LoudnessTarget;

    if !cfg!(target_os = "macos") {
        eprintln!("the Podcast preset's AAC is AudioToolbox's; skipping");
        return;
    }
    crate::sound_cache();
    let dir = tempfile::tempdir().unwrap();
    // a quiet tone with a loud click every half second: its peaks are far above its loudness
    let peaky: Vec<f32> = (0..6 * 48_000)
        .map(|n| {
            let t = n as f32 / 48_000.0;
            let click = if t % 0.5 < 0.002 { 0.9 * (t * 3000.0 * std::f32::consts::TAU).sin() } else { 0.0 };
            0.03 * (t * 440.0 * std::f32::consts::TAU).sin() + click
        })
        .collect();
    let tone = crate::support::wav(dir.path(), "peaky.wav", &peaky);
    let mut p = Project::new("", (320, 180), 30);
    let mut s = p.first_mut();
    let m = s.add_media(Media::from_file(&tone).unwrap());
    s.place(m, 0, None).unwrap();
    let Some(mut r) = renderer(&p) else { return };
    // the Podcast preset (AAC in M4A), for streaming
    let podcast = PRESETS.iter().find(|(name, _, _)| *name == "Podcast").expect("a podcast preset").2;
    let settings = ExportSettings { loudness: LoudnessTarget::Streaming, ..podcast };
    let out = r.export_with(&dir.path().join("loud"), &settings, (0, 6_000), |_| true).unwrap();

    let meter = std::process::Command::new(crate::oracle::ffmpeg())
        .args(["-v", "info", "-nostats", "-i"])
        .arg(&out)
        .args(["-af", "ebur128=peak=true", "-f", "null", "-"])
        .output()
        .unwrap();
    let meter = String::from_utf8_lossy(&meter.stderr);
    let summary = &meter[meter.rfind("Summary:").expect("ebur128's summary")..];
    let number = |label: &str| -> f32 {
        let at = summary.find(label).unwrap_or_else(|| panic!("{label} in {summary}")) + label.len();
        summary[at..].split_whitespace().next().unwrap().parse().unwrap()
    };
    let (lufs, peak) = (number("I:"), number("Peak:"));
    assert!((lufs + 14.0).abs() <= 0.5, "{lufs} LUFS");
    assert!(peak <= -1.0, "true peak {peak} dBTP");
}

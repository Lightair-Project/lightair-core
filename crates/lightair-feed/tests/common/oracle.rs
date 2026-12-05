//! The comparison job's side (`ffmpeg-oracle`): FFmpeg (found on the PATH) makes material with
//! its own encoders, decodes what the muxer wrote reporting any error, serves RTMP, and ffprobe
//! counts frames.

use std::path::{Path, PathBuf};
use std::process::Command;

use lightair_feed::ts::{NalFormat, VideoCodec, split_nals};

use super::{Material, Unit, scratch};

/// A program on the PATH (the comparison job installs FFmpeg); a test that needs it fails
/// without.
pub fn tool(name: &str) -> PathBuf {
    let exe = if cfg!(windows) { format!("{name}.exe") } else { name.to_string() };
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|d| d.join(&exe))
        .find(|p| p.is_file())
        .unwrap_or_else(|| panic!("{name} on the PATH (ffmpeg-oracle tests compare with it)"))
}

pub fn run(args: &[&str]) -> String {
    let out = Command::new(tool("ffmpeg")).args(["-hide_banner", "-v", "error", "-y"]).args(args).output().unwrap();
    assert!(out.status.success(), "ffmpeg {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// Access units from an elementary stream with access unit delimiters, length-prefixed.
pub fn access_units(es: &[u8], codec: VideoCodec) -> Vec<Unit> {
    let is_aud = |n: &[u8]| match codec {
        VideoCodec::H264 => n[0] & 0x1F == 9,
        VideoCodec::Hevc => (n[0] >> 1) & 0x3F == 35,
    };
    let is_key = |n: &[u8]| match codec {
        VideoCodec::H264 => n[0] & 0x1F == 5,
        VideoCodec::Hevc => matches!((n[0] >> 1) & 0x3F, 16..=21),
    };
    let mut units: Vec<Unit> = vec![];
    for n in split_nals(es, NalFormat::AnnexB) {
        if is_aud(n) || units.is_empty() {
            units.push((vec![], false));
        }
        if is_aud(n) {
            continue;
        }
        let u = units.last_mut().unwrap();
        // as VideoToolbox gives them: 4-byte lengths
        u.0.extend_from_slice(&(n.len() as u32).to_be_bytes());
        u.0.extend_from_slice(n);
        u.1 |= is_key(n);
    }
    units.retain(|u| !u.0.is_empty());
    units
}

/// Raw AAC access units from ADTS.
pub fn aac_units(adts: &[u8]) -> Vec<Vec<u8>> {
    let mut out = vec![];
    let mut i = 0;
    while i + 7 <= adts.len() {
        let len = (((adts[i + 3] & 3) as usize) << 11) | ((adts[i + 4] as usize) << 3) | ((adts[i + 5] >> 5) as usize);
        let header = if adts[i + 1] & 1 == 0 { 9 } else { 7 };
        out.push(adts[i + header..i + len].to_vec());
        i += len;
    }
    out
}

/// Two seconds of 30 fps test picture (x264 or x265, parameter sets in band in the keyframes)
/// and 48 kHz stereo tone (FFmpeg's AAC).
pub fn material(codec: VideoCodec, name: &str) -> Material {
    let (encoder, ext, aud) = match codec {
        VideoCodec::H264 => ("libx264", "h264", ["-x264-params", "aud=1:keyint=30:bframes=0"]),
        VideoCodec::Hevc => ("libx265", "hevc", ["-x265-params", "aud=1:keyint=30:bframes=0:log-level=error"]),
    };
    let video = scratch(&format!("{name}.{ext}"));
    let audio = scratch(&format!("{name}.aac"));
    run(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=640x360:rate=30",
        "-t",
        "2",
        "-c:v",
        encoder,
        "-pix_fmt",
        "yuv420p",
        aud[0],
        aud[1],
        video.to_str().unwrap(),
    ]);
    run(&[
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:sample_rate=48000",
        "-t",
        "2",
        "-ac",
        "2",
        "-c:a",
        "aac",
        "-f",
        "adts",
        audio.to_str().unwrap(),
    ]);
    Material {
        units: access_units(&std::fs::read(&video).unwrap(), codec),
        parameter_sets: vec![],
        sounds: aac_units(&std::fs::read(&audio).unwrap()),
    }
}

/// Frames and their codec, as ffprobe counts them.
pub fn probe(path: &Path) -> String {
    let out = Command::new(tool("ffprobe"))
        .args([
            "-v",
            "error",
            "-count_frames",
            "-show_entries",
            "stream=codec_name,nb_read_frames",
            "-of",
            "csv=p=0",
            path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

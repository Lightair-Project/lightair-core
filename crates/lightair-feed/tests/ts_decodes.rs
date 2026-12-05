//! The muxer's output, checked by a real decoder: two seconds of picture (H.264, then HEVC) and
//! tone (AAC) packed the way a phone's encoder hands them over, then read back and every picture
//! and sound decoded by Lightair's reader (the platform's decoders). Made by Apple's encoders, so
//! macOS only. With `ffmpeg-oracle`, FFmpeg's own encoders make the material and its decoder
//! reads the stream, reporting any error.

mod common;

use common::{Material, read_ts, scratch};
use lightair_feed::ts::{AudioConfig, Muxer, NalFormat, VideoCodec};

/// The material as one transport stream, interleaved by time as the encoders would deliver it.
fn mux(codec: VideoCodec, m: &Material) -> Vec<u8> {
    let mut mux = Muxer::new(codec, Some(AudioConfig { sample_rate: 48000, channels: 2 }));
    mux.parameter_sets(m.parameter_sets.clone());
    let mut ts = vec![];
    let (mut v, mut a) = (0, 0);
    while v < m.units.len() || a < m.sounds.len() {
        let vt = v as u64 * 1_000_000 / 30;
        let at = a as u64 * 1024 * 1_000_000 / 48000;
        if v < m.units.len() && (a >= m.sounds.len() || vt <= at) {
            ts.extend(mux.video(&m.units[v].0, NalFormat::LengthPrefixed, vt, None, m.units[v].1));
            v += 1;
        } else {
            ts.extend(mux.audio(&m.sounds[a], at));
            a += 1;
        }
    }
    ts
}

fn mux_and_read_back(codec: VideoCodec) {
    let Some(m) = common::material(codec) else { return };
    assert!(m.units.len() == 60 && m.units[0].1, "{} units", m.units.len());
    let ext = if codec == VideoCodec::H264 { "h264" } else { "hevc" };
    let out = scratch(&format!("lightair-{ext}.ts"));
    std::fs::write(&out, mux(codec, &m)).unwrap();

    // every picture and sound unit there, of its codec
    let ours = if codec == VideoCodec::H264 { lightair_media::Codec::H264 } else { lightair_media::Codec::Hevc };
    let (video, audio) = read_ts(&out);
    assert_eq!(video, Some((ours, m.units.len())), "the pictures");
    assert_eq!(audio, Some((lightair_media::Codec::Aac, m.sounds.len())), "the sound");

    // and every one decodes
    use lightair_media::TrackKind;
    use lightair_media::decode::{VideoOptions, audio_decoder, video_decoder};
    let mut d = lightair_media::demux::open(&out).unwrap();
    let tracks = d.tracks().to_vec();
    let v = tracks.iter().find(|t| t.kind == TrackKind::Video).unwrap();
    let a = tracks.iter().find(|t| t.kind == TrackKind::Audio).unwrap();
    let mut vd = video_decoder(v, VideoOptions { gpu: false, keep_depth: false }).expect("a picture decoder");
    let mut ad = audio_decoder(a).expect("a sound decoder");
    let (mut pictures, mut sound) = (0, 0);
    while let Some(p) = d.read().unwrap() {
        if p.track == v.index {
            vd.send(&p).unwrap_or_else(|e| panic!("picture at {}: {e}", p.pts));
            while vd.receive().unwrap().is_some() {
                pictures += 1;
            }
        } else if p.track == a.index {
            ad.send(&p).unwrap_or_else(|e| panic!("sound at {}: {e}", p.pts));
            while let Some(f) = ad.receive().unwrap() {
                sound += f.samples.len() / 2;
            }
        }
    }
    vd.flush().unwrap();
    while vd.receive().unwrap().is_some() {
        pictures += 1;
    }
    assert_eq!(pictures, m.units.len(), "every picture decoded");
    assert!(sound >= 96_000 - 2_048, "two seconds of sound decoded: {sound} frames");
}

#[test]
fn h264_and_aac_read_back_and_decode() {
    mux_and_read_back(VideoCodec::H264);
}

#[test]
fn hevc_and_aac_read_back_and_decode() {
    mux_and_read_back(VideoCodec::Hevc);
}

/// FFmpeg's material, muxed, decoded by FFmpeg without a single error, every frame there.
#[cfg(feature = "ffmpeg-oracle")]
fn mux_and_decode_in_ffmpeg(codec: VideoCodec) {
    use common::oracle::{material, probe, run};
    let ext = if codec == VideoCodec::H264 { "h264" } else { "hevc" };
    let m = material(codec, &format!("in-{ext}"));
    assert!(m.units.len() >= 59 && m.units[0].1, "{} units", m.units.len());
    let out = scratch(&format!("out-{ext}.ts"));
    std::fs::write(&out, mux(codec, &m)).unwrap();

    let errors = run(&["-i", out.to_str().unwrap(), "-f", "null", "-"]);
    assert!(errors.trim().is_empty(), "decoder errors: {errors}");
    let probe = probe(&out);
    let lines: Vec<&str> = probe.lines().collect();
    assert!(lines.iter().any(|l| l.starts_with(&format!("{ext},{}", m.units.len()))), "{probe}");
    assert!(lines.iter().any(|l| l.starts_with("aac,")), "{probe}");
}

#[cfg(feature = "ffmpeg-oracle")]
#[test]
fn h264_and_aac_decode_in_ffmpeg() {
    mux_and_decode_in_ffmpeg(VideoCodec::H264);
}

#[cfg(feature = "ffmpeg-oracle")]
#[test]
fn hevc_and_aac_decode_in_ffmpeg() {
    mux_and_decode_in_ffmpeg(VideoCodec::Hevc);
}

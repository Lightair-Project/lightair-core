//! FFV1, the lossless archive's encoder, into Matroska: what Lightair reads of it (the codec, its
//! configuration record, every picture a keyframe), and (with `ffmpeg-oracle`) its pictures back
//! bit for bit, decoded by FFmpeg as Lightair has no FFV1 decoder. (VP9 and AV1 from the software
//! encoders are decoded back in lightair-media's own tests, `soft_video.rs`.)

use lightair_encode::software::ffv1;
use lightair_encode::{Color, Container, NalLayout, Packet as EncPacket, Recorder, TrackFormat, TrackSpec};
use lightair_media::{Codec, TrackKind};

use crate::support::{self, open, read_all, track};

const W: usize = 64;
const H: usize = 64;

/// One test picture at `depth` bits: gradients, a block that moves 4 pixels a frame, an alpha
/// ramp.
struct Picture {
    y: Vec<u16>,
    u: Vec<u16>,
    v: Vec<u16>,
    a: Vec<u16>,
}

fn picture(i: usize, depth: u8) -> Picture {
    let deep = |v8: usize, fine: usize| -> u16 { if depth == 8 { v8 as u16 } else { (v8 * 4 + fine % 4) as u16 } };
    let mut y = Vec::with_capacity(W * H);
    let mut a = Vec::with_capacity(W * H);
    for r in 0..H {
        for c in 0..W {
            let block = (4 * i..4 * i + 10).contains(&c) && (20..30).contains(&r);
            y.push(deep(if block { 225 } else { 30 + c * 2 + r + 3 * i }, c + 2 * r));
            a.push(deep(((c as i32 - 24) * 16).clamp(0, 255) as usize, 0));
        }
    }
    let (cw, ch) = (W / 2, H / 2);
    let u = (0..cw * ch).map(|k| deep(100 + k % cw, k)).collect();
    let v = (0..cw * ch).map(|k| deep(170 - k / cw, k + 1)).collect();
    Picture { y, u, v, a }
}

fn bytes8(v: &[u16]) -> Vec<u8> {
    v.iter().map(|&s| s as u8).collect()
}

fn frame_ns(i: usize) -> i64 {
    i as i64 * 1_000_000_000 / 30
}

/// FFmpeg's decode of a file's video as raw `pix_fmt` bytes.
#[cfg(feature = "ffmpeg-oracle")]
fn ffmpeg_raw(path: &std::path::Path, pix_fmt: &str) -> Vec<u8> {
    let out = std::process::Command::new(support::ffmpeg())
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-f", "rawvideo", "-pix_fmt", pix_fmt, "-"])
        .output()
        .unwrap();
    assert!(out.status.success() && out.stderr.is_empty(), "FFmpeg: {}", String::from_utf8_lossy(&out.stderr));
    out.stdout
}

#[test]
fn ffv1_in_matroska_is_lossless_in_ycbcr_deep_ycbcr_and_rgba() {
    let dir = tempfile::tempdir().unwrap();
    let rgba = |i: usize| -> Vec<u8> {
        let p = picture(i, 8);
        (0..W * H).flat_map(|k| [p.y[k] as u8, (k % 251) as u8, (255 - p.y[k]) as u8, p.a[k] as u8]).collect()
    };
    type Case = (&'static str, ffv1::Options, &'static str);
    let cases: [Case; 3] = [
        ("4:2:0 8-bit", ffv1::Options::ycbcr(W as u32, H as u32, 8, ffv1::Chroma::C420), "yuv420p"),
        ("4:2:0 10-bit", ffv1::Options::ycbcr(W as u32, H as u32, 10, ffv1::Chroma::C420), "yuv420p10le"),
        ("RGBA", ffv1::Options::rgba(W as u32, H as u32, 8), "rgba"),
    ];
    for (what, opts, pix_fmt) in cases {
        let ten = opts.bit_depth == 10;
        let is_rgba = pix_fmt == "rgba";
        let enc = ffv1::Encoder::new(opts).unwrap();
        let path = dir.path().join(format!("{pix_fmt}.mkv"));
        let spec = TrackSpec::new(TrackFormat::Video(enc.format((30, 1), Color::BT709)));
        let mut rec = Recorder::create(&path, Container::Mkv, vec![spec], support::options()).unwrap();
        let mut raw = Vec::new();
        let mut out = Vec::new();
        for i in 0..4 {
            let p = picture(i, if ten { 10 } else { 8 });
            if is_rgba {
                let px = rgba(i);
                enc.encode(&ffv1::Input::Rgba8 { data: &px, stride: W * 4 }, &mut out).unwrap();
                raw.extend_from_slice(&px);
            } else if ten {
                let plane = |data, stride| Some(ffv1::PlaneRef::U16 { data, stride });
                let planes = [plane(&p.y[..], W), plane(&p.u[..], W / 2), plane(&p.v[..], W / 2), None];
                enc.encode(&ffv1::Input::Planar { planes }, &mut out).unwrap();
                raw.extend(p.y.iter().chain(&p.u).chain(&p.v).flat_map(|s| s.to_le_bytes()));
            } else {
                let (y, u, v) = (bytes8(&p.y), bytes8(&p.u), bytes8(&p.v));
                let plane = |data, stride| Some(ffv1::PlaneRef::U8 { data, stride });
                let planes = [plane(&y[..], W), plane(&u[..], W / 2), plane(&v[..], W / 2), None];
                enc.encode(&ffv1::Input::Planar { planes }, &mut out).unwrap();
                raw.extend(y.iter().chain(&u).chain(&v));
            }
            rec.write(0, EncPacket::video(&out, NalLayout::Raw, frame_ns(i), true)).unwrap();
        }
        rec.finish().unwrap();

        // what Lightair reads: FFV1 with the encoder's configuration record, every picture a key
        let mut d = open(&path);
        let t = track(&*d, TrackKind::Video);
        assert_eq!((&t.codec, t.config.as_ref()), (&Codec::Ffv1, enc.config_record()), "{what}");
        let packets = read_all(&mut *d);
        assert!(packets.len() == 4 && packets.iter().all(|p| p.keyframe), "{what}: four intra pictures");

        // every sample back exactly, by FFmpeg's decoder (the comparison job's)
        #[cfg(feature = "ffmpeg-oracle")]
        {
            let decoded = ffmpeg_raw(&path, pix_fmt);
            assert_eq!(decoded.len(), raw.len(), "{what}: four whole pictures");
            assert!(decoded == raw, "{what}: every sample back exactly");
        }
        #[cfg(not(feature = "ffmpeg-oracle"))]
        let _ = (&raw, pix_fmt);
    }
}

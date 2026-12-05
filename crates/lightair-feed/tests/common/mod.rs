//! Test material: two seconds of picture and tone, as a phone's encoders hand them over, made by
//! Lightair's own encoders (VideoToolbox and AudioToolbox, so macOS only); and what arrived, read
//! back by Lightair's own reader.
#![allow(dead_code)]

#[cfg(feature = "ffmpeg-oracle")]
pub mod oracle;

use std::path::{Path, PathBuf};

use lightair_feed::ts::VideoCodec;

pub fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("ts-decodes");
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

/// A video access unit (length-prefixed) and whether it's a keyframe.
pub type Unit = (Vec<u8>, bool);

/// Encoded material: pictures, the encoder's parameter sets (SPS, PPS, and VPS for HEVC,
/// without lengths, as a phone's encoder gives them apart from its pictures), and raw AAC units.
pub struct Material {
    pub units: Vec<Unit>,
    pub parameter_sets: Vec<Vec<u8>>,
    pub sounds: Vec<Vec<u8>>,
}

/// The NAL units of an `avcC` or `hvcC` record (the parameter sets), without lengths.
pub fn parameter_sets(codec: VideoCodec, record: &[u8]) -> Vec<Vec<u8>> {
    let mut out = vec![];
    let mut take = |at: &mut usize| {
        let n = u16::from_be_bytes([record[*at], record[*at + 1]]) as usize;
        out.push(record[*at + 2..*at + 2 + n].to_vec());
        *at += 2 + n;
    };
    match codec {
        VideoCodec::H264 => {
            let mut at = 6;
            for _ in 0..record[5] & 0x1F {
                take(&mut at);
            }
            let pps = record[at];
            at += 1;
            for _ in 0..pps {
                take(&mut at);
            }
        }
        VideoCodec::Hevc => {
            let mut at = 23;
            for _ in 0..record[22] {
                let count = u16::from_be_bytes([record[at + 1], record[at + 2]]);
                at += 3;
                for _ in 0..count {
                    take(&mut at);
                }
            }
        }
    }
    out
}

/// Two seconds of a moving test picture at 30 fps (640×360, a keyframe every second, no
/// B-frames) and of a 440 Hz stereo tone at 48 kHz, through Apple's encoders; `None` (said)
/// where they aren't.
#[cfg(target_os = "macos")]
pub fn material(codec: VideoCodec) -> Option<Material> {
    #![allow(deprecated)]
    use std::ptr::NonNull;
    use std::sync::{Arc, Mutex};

    use lightair_encode::apple::{AudioEncoder, AudioSettings, EncodedVideo, VideoEncoder, VideoOutput, VideoSettings};
    use objc2_core_foundation::CFRetained;
    use objc2_core_video::{
        CVPixelBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferLockBaseAddress,
        CVPixelBufferLockFlags, CVPixelBufferPoolCreatePixelBuffer, CVPixelBufferUnlockBaseAddress,
    };

    let (w, h) = (640usize, 360usize);
    let ours = match codec {
        VideoCodec::H264 => lightair_encode::VideoCodec::H264,
        VideoCodec::Hevc => lightair_encode::VideoCodec::Hevc { main10: false },
    };
    let mut settings = VideoSettings::streaming(ours, w as u32, h as u32, 30, 2_000);
    settings.keyframe_interval_s = 1.0;
    let got: Arc<Mutex<Vec<EncodedVideo>>> = Arc::default();
    let sink = got.clone();
    let encoder = match VideoEncoder::new(
        settings,
        Box::new(move |out| {
            if let VideoOutput::Packet(p) = out {
                sink.lock().unwrap().push(p);
            }
        }),
    ) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("no {codec:?} encoder here ({e}); skipping");
            return None;
        }
    };
    let pool = encoder.pixel_buffer_pool().expect("the session's pool");
    for n in 0..60usize {
        let mut out: *mut CVPixelBuffer = std::ptr::null_mut();
        let rc = unsafe { CVPixelBufferPoolCreatePixelBuffer(None, &pool, NonNull::from(&mut out)) };
        assert_eq!(rc, 0, "a buffer from the pool");
        let buffer = unsafe { CFRetained::from_raw(NonNull::new(out).unwrap()) };
        unsafe { CVPixelBufferLockBaseAddress(&buffer, CVPixelBufferLockFlags(0)) };
        let base = CVPixelBufferGetBaseAddress(&buffer) as *mut u8;
        let stride = CVPixelBufferGetBytesPerRow(&buffer);
        // colour gradients, and a light square crossing them 8 pixels a frame (BGRA)
        for y in 0..h {
            for x in 0..w {
                let square = (8 * n..8 * n + 60).contains(&x) && (150..210).contains(&y);
                let px = if square { [230, 230, 230, 255] } else { [(x / 3) as u8, (y * 2 / 3) as u8, 128, 255] };
                unsafe { std::ptr::copy_nonoverlapping(px.as_ptr(), base.add(y * stride + x * 4), 4) };
            }
        }
        unsafe { CVPixelBufferUnlockBaseAddress(&buffer, CVPixelBufferLockFlags(0)) };
        encoder.encode(&buffer, n as i64 * 1_000_000_000 / 30, n == 0).expect("the frame is taken");
    }
    encoder.flush();
    let pictures = got.lock().unwrap().clone();
    let format = pictures[0].format.clone().expect("the first picture carries the format");
    let units = pictures.iter().map(|p| (p.data.clone(), p.keyframe)).collect();

    let mut aac = AudioEncoder::new(AudioSettings::aac(128)).expect("AudioToolbox's AAC encoder");
    let tone: Vec<f32> =
        (0..96_000).flat_map(|i| [0.2 * (i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin(); 2]).collect();
    let mut sounds = aac.encode(&tone, 0).unwrap();
    sounds.extend(aac.flush().unwrap());
    Some(Material {
        units,
        parameter_sets: parameter_sets(codec, &format.config),
        sounds: sounds.into_iter().map(|s| s.data).collect(),
    })
}

/// Where Apple's encoders aren't, there's no material: said, and the test skips.
#[cfg(not(target_os = "macos"))]
pub fn material(_codec: VideoCodec) -> Option<Material> {
    eprintln!("the material is made by Apple's encoders (macOS); skipping");
    None
}

/// A track's codec and how many packets it has.
pub type Counted = Option<(lightair_media::Codec, usize)>;

/// What a transport stream holds, as Lightair's reader reads it: its video's codec and how many
/// pictures, and its audio's codec and how many units.
pub fn read_ts(path: &Path) -> (Counted, Counted) {
    use lightair_media::TrackKind;
    let mut d = lightair_media::demux::open(path).unwrap_or_else(|e| panic!("{} doesn't open: {e}", path.display()));
    let tracks = d.tracks().to_vec();
    let mut counts = vec![0usize; tracks.len()];
    while let Some(p) = d.read().expect("the stream reads to its end") {
        counts[p.track] += 1;
    }
    let of = |kind: TrackKind| tracks.iter().find(|t| t.kind == kind).map(|t| (t.codec.clone(), counts[t.index]));
    (of(TrackKind::Video), of(TrackKind::Audio))
}

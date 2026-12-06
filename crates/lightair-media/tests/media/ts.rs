//! The MPEG transport stream demuxer: PAT and PMT, Annex B turned into what MP4 holds, the
//! 33-bit clock wrapping, and seeking.

use lightair_media::packet::{Codec, TrackKind};
use lightair_media::{Format, SeekMode};

use crate::support::bits::{H264Sps, Vui, h264_pps};
use crate::support::ts::*;
use crate::support::{of_track, open, read_all};

fn sps() -> Vec<u8> {
    H264Sps {
        vui: Some(Vui { timing: Some((1, 50)), colour: Some((1, 1, 1)), ..Vui::default() }),
        ..H264Sps::high_1080p()
    }
    .nal()
}

/// `frames` pictures at 25 fps starting at presentation time `start` (90 kHz), a key frame every
/// `gop`, in decode order without reordering.
fn video(mux: &mut Mux, start: u64, frames: usize, gop: usize) {
    let (sps, pps) = (sps(), h264_pps());
    for i in 0..frames {
        let t = start + i as u64 * 3600;
        let au = access_unit(i % gop == 0, &sps, &pps, i as u8);
        mux.pes(VIDEO_PID, &pes(0xE0, t, Some(t), &au));
    }
}

fn stream(start: u64, frames: usize, gop: usize) -> Vec<u8> {
    let mut mux = Mux::new();
    mux.psi(&[h264(VIDEO_PID)]);
    video(&mut mux, start, frames, gop);
    mux.out
}

#[test]
fn h264_comes_out_length_prefixed_with_an_avcc_built_from_the_streams_parameter_sets() {
    let mut d = open(stream(900_000, 6, 3));
    assert_eq!(d.format(), Format::MpegTs);
    let t = d.tracks()[0].clone();
    assert_eq!((t.kind, t.codec.clone()), (TrackKind::Video, Codec::H264));
    let cfg = lightair_media::headers::h264::parse_avcc(&t.config).expect("a usable avcC");
    assert_eq!(cfg.sps[0][..], sps()[..]);
    assert_eq!(cfg.pps[0][..], h264_pps()[..]);
    let v = t.video.unwrap();
    assert_eq!((v.width, v.height), (1920, 1080));
    assert_eq!(v.frame_rate.map(|r| (r.num, r.den)), Some((25, 1)));

    let packets = read_all(&mut *d);
    assert_eq!(packets.len(), 6);
    let key: Vec<bool> = packets.iter().map(|p| p.keyframe).collect();
    assert_eq!(key, [true, false, false, true, false, false]);
    // one slice NAL unit of 5 bytes, after a 4-byte length; the delimiter is gone and the key
    // frame's parameter sets stay in the picture
    assert_eq!(&packets[1].data[..], &[0, 0, 0, 5, 0x41, 1, 0x11, 0x22, 0x33][..]);
    assert_eq!(packets[3].data.len(), 4 + sps().len() + 4 + h264_pps().len() + 9);
    assert_eq!(packets[0].pts, 0, "time starts at the first picture shown, not at the stream's clock");
    assert_eq!(packets[2].pts, 7200);
}

#[test]
fn the_33_bit_clock_wrapping_does_not_break_the_timeline() {
    // start two seconds before the clock wraps, run for four
    let start = (1u64 << 33) - 2 * 90_000;
    let mut d = open(stream(start, 100, 25));
    let packets = read_all(&mut *d);
    let times: Vec<i64> = packets.iter().map(|p| p.pts).collect();
    assert_eq!(times, (0..100).map(|i| i * 3600).collect::<Vec<i64>>());
    assert!(d.warnings().is_empty(), "{:?}", d.warnings());
}

fn stream_with_a_jump() -> Vec<u8> {
    let mut mux = Mux::new();
    mux.psi(&[h264(VIDEO_PID)]);
    video(&mut mux, 0, 50, 25);
    video(&mut mux, 5_000_000, 50, 25); // the clock jumps a minute ahead
    mux.out
}

#[test]
fn a_jump_in_the_timeline_carries_on_from_where_it_was() {
    let mut d = open(stream_with_a_jump());
    let packets = read_all(&mut *d);
    assert_eq!(packets.len(), 100);
    assert!(packets.windows(2).all(|w| w[1].pts >= w[0].pts && w[1].pts - w[0].pts <= 3600), "no gap, no step back");
    assert!(packets[99].pts >= 99 * 3600 - 3600, "the second half follows the first");
    assert!(d.warnings().iter().any(|w| w.contains("jump")), "{:?}", d.warnings());
}

#[test]
fn the_first_picture_after_a_jump_is_shown_after_the_last_one_before_it() {
    let mut d = open(stream_with_a_jump());
    let packets = read_all(&mut *d);
    let times: Vec<i64> = packets.iter().map(|p| p.pts).collect();
    assert!(times.windows(2).all(|w| w[1] > w[0]), "two pictures share a time: {times:?}");
}

#[test]
fn adts_aac_comes_out_as_raw_frames_with_a_built_audio_specific_config() {
    let mut mux = Mux::new();
    mux.psi(&[aac(AUDIO_PID)]);
    for k in 0..3u64 {
        // four 1024-sample frames to a PES packet
        let frames: Vec<u8> = (0..4).flat_map(|i| adts(4, &[(k * 4 + i) as u8; 20])).collect();
        mux.pes(AUDIO_PID, &pes(0xC0, 90_000 + k * 8359, None, &frames));
    }
    let mut d = open(mux.out);
    let t = d.tracks()[0].clone();
    assert_eq!(t.codec, Codec::Aac);
    let a = t.audio.unwrap();
    assert_eq!((a.rate, a.channels, a.frame_samples), (44100, 2, 1024));
    assert_eq!(&t.config[..], &lightair_encode::audio_config::aac_specific_config(44100, 2)[..]);
    let packets = read_all(&mut *d);
    assert_eq!(packets.len(), 12);
    assert_eq!(&packets[5].data[..], &[5u8; 20][..], "the ADTS header is taken off");
    assert_eq!(packets[0].pts, 0);
    assert!((packets[1].pts - 2090).abs() <= 1, "a frame is 1024 samples: {}", packets[1].pts);
    assert!((packets[4].pts - 8359).abs() <= 1, "the next PES packet says where it starts");
}

#[test]
fn the_192_byte_layout_with_a_time_stamp_before_each_packet_reads_the_same() {
    let build = |lead: usize| {
        let mut mux = Mux::new().with_lead(lead);
        mux.psi(&[h264(VIDEO_PID)]);
        video(&mut mux, 0, 30, 10);
        mux.out
    };
    let plain = read_all(&mut *open(build(0)));
    let m2ts = read_all(&mut *open(build(4)));
    assert_eq!(plain.len(), 30);
    assert_eq!(plain, m2ts);
}

#[test]
fn seeking_lands_on_the_key_frame_before_or_after_the_time() {
    // ten seconds, a key frame every second
    let mut d = open(stream(900_000, 250, 25));
    let sec = |s: f64| (s * 90_000.0) as i64;
    assert_eq!(d.seek(0, sec(3.5), SeekMode::SyncBefore).unwrap(), sec(3.0));
    let p = d.read().unwrap().unwrap();
    assert!(p.keyframe && p.pts == sec(3.0), "reading carries on from the key frame: {p:?}");
    assert_eq!(d.seek(0, sec(3.5), SeekMode::SyncAfter).unwrap(), sec(4.0));
    assert_eq!(d.read().unwrap().unwrap().pts, sec(4.0));
    assert_eq!(d.seek(0, sec(0.2), SeekMode::SyncBefore).unwrap(), 0);
    let all = read_all(&mut *d);
    assert_eq!(all.len(), 250, "after a seek back to the start every picture is read");
}

#[test]
fn audio_and_video_share_one_time_zero() {
    let mut mux = Mux::new();
    mux.psi(&[h264(VIDEO_PID), aac(AUDIO_PID)]);
    // sound starts 0.1 s after the first picture
    video(&mut mux, 900_000, 10, 5);
    let frames: Vec<u8> = (0..4).flat_map(|i| adts(4, &[i; 20])).collect();
    mux.pes(AUDIO_PID, &pes(0xC0, 909_000, None, &frames));
    let mut d = open(mux.out);
    let packets = read_all(&mut *d);
    assert_eq!(of_track(&packets, 0)[0].pts, 0);
    assert_eq!(of_track(&packets, 1)[0].pts, 9000, "sound keeps its offset from the picture");
}

#[test]
fn hevc_in_a_transport_stream_gets_an_hvcc_built_from_the_streams_parameter_sets() {
    use crate::support::bits::{hevc_main10_sps, hevc_pps, hevc_vps};
    let (vps, sps, pps) =
        (hevc_vps(), hevc_main10_sps(Vui { colour: Some((9, 16, 9)), ..Vui::default() }, 2), hevc_pps());
    let sc = [0, 0, 0, 1];
    let mut mux = Mux::new();
    mux.psi(&[Stream { stream_type: 0x24, pid: VIDEO_PID, descriptors: vec![] }]);
    for i in 0..4u64 {
        let key = i == 0;
        let mut au = Vec::new();
        if key {
            for set in [&vps, &sps, &pps] {
                au.extend_from_slice(&sc);
                au.extend_from_slice(set);
            }
        }
        au.extend_from_slice(&sc);
        au.extend_from_slice(&[if key { 19 << 1 } else { 1 << 1 }, 1, i as u8, 0x77, 0x77]);
        let t = 90_000 + i * 3000;
        mux.pes(VIDEO_PID, &pes(0xE0, t, Some(t), &au));
    }
    let mut d = open(mux.out);
    let t = d.tracks()[0].clone();
    assert_eq!(t.codec, Codec::Hevc);
    let p = lightair_media::headers::video_params(&Codec::Hevc, &t.config).expect("a usable hvcC");
    assert_eq!((p.size, p.bit_depth), (Some((1920, 1080)), 10));
    assert!(p.colour.is_some_and(|c| c.is_hdr()));
    let packets = read_all(&mut *d);
    assert_eq!(packets.len(), 4);
    assert!(packets[0].keyframe && !packets[1].keyframe);
    assert_eq!(&packets[1].data[..], &[0, 0, 0, 5, 1 << 1, 1, 1, 0x77, 0x77][..]);
}

/// FFmpeg's TS where the sound runs on past the pictures and the last sound PES holds 17 AAC
/// frames with a time only for the first. Made with:
/// `ffmpeg -f lavfi -i testsrc2=s=64x36:r=10:d=1 -f lavfi -i sine=f=440:r=48000:d=1.05
///  -c:v libx264 -g 10 -c:a aac -ac 1 -b:a 32k -t 1.06 sound-past-pictures.ts`
/// (FFmpeg 9.0). ffprobe: sound from 142080 (90 kHz), its last frame at 238080, 51 frames of 1024.
const SOUND_PAST_PICTURES: &str = "sound-past-pictures.ts";

#[test]
fn a_files_length_runs_to_the_end_of_its_last_sound_frame_when_a_pes_holds_several() {
    let d = lightair_media::demux::open(&crate::support::fixture(SOUND_PAST_PICTURES)).unwrap();
    // from the earliest start (the sound's, 142080) to the end of its last frame (238080 + 1920)
    assert_eq!(d.duration_ns(), Some(1_088_000_000));
}

#[test]
fn the_reader_gives_every_sample_ffmpeg_decodes_from_a_ts_whose_sound_outlasts_its_pictures() {
    let m = lightair_media::reader::open(&crate::support::fixture(SOUND_PAST_PICTURES)).unwrap();
    let t = m.audio_tracks().next().expect("a sound track").index;
    let got = m.audio(t, 48_000, 1).unwrap();
    // `ffmpeg -i sound-past-pictures.ts -map 0:a -f s16le -` gives 104448 bytes: 52224 samples
    assert_eq!(got.len(), 52_224);
}

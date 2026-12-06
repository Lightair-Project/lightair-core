//! The Matroska and WebM demuxer: timestamps, the index, lacing, alpha, Opus delay, damage.

use lightair_encode::audio_config::opus_head;
use lightair_media::packet::{Codec, TrackKind};
use lightair_media::{Format, SeekMode, Timebase};

use crate::support::ebml::*;
use crate::support::{open, read_all};

fn vp8_track() -> Vec<u8> {
    track(1, 1, "V_VP8", &[video_settings(64, 48, &[])])
}

/// `clusters` clusters of ten 100-tick frames, a key frame first in each.
fn video_clusters(clusters: u64) -> Vec<Cluster> {
    (0..clusters)
        .map(|c| Cluster {
            time: c * 1000,
            blocks: (0..10).map(|i| Blk::new(1, (i * 100) as i16, i == 0, &[(c * 10 + i) as u8])).collect(),
        })
        .collect()
}

#[test]
fn packet_times_are_the_cluster_time_plus_the_block_offset_in_the_files_own_scale() {
    // a scale of 0.1 ms: a tick is 100 000 ns
    let mut mkv = Mkv::new(vec![vp8_track()], video_clusters(2));
    mkv.scale = 100_000;
    let mut d = open(mkv.build());
    let tb = d.tracks()[0].timebase;
    let packets = read_all(&mut *d);
    assert_eq!(packets.len(), 20);
    assert_eq!(packets[13].pts, 1300);
    assert_eq!(tb.to_ns(packets[13].pts), 130_000_000, "1300 ticks of 0.1 ms are 130 ms");
    assert!(packets[0].keyframe && !packets[1].keyframe && packets[10].keyframe);
}

#[test]
fn a_file_with_cues_seeks_to_the_key_frame_before_or_after_the_time() {
    let mut d = open(Mkv::new(vec![vp8_track()], video_clusters(5)).cues(&[1]).duration(5000.0).build());
    assert_eq!(d.seek(0, 2350, SeekMode::SyncBefore).unwrap(), 2000);
    let p = d.read().unwrap().unwrap();
    assert!(p.keyframe && p.pts == 2000 && p.data[0] == 20, "reading carries on from the key frame: {p:?}");
    assert_eq!(d.seek(0, 2350, SeekMode::SyncAfter).unwrap(), 3000);
    assert_eq!(d.read().unwrap().unwrap().pts, 3000);
    assert_eq!(d.seek(0, 4000, SeekMode::SyncBefore).unwrap(), 4000);
    assert!(d.warnings().is_empty(), "a file with cues needs no index built: {:?}", d.warnings());
}

#[test]
fn a_file_without_cues_is_indexed_by_reading_it_and_says_so() {
    let mut d = open(Mkv::new(vec![vp8_track()], video_clusters(5)).duration(5000.0).build());
    assert_eq!(d.seek(0, 2350, SeekMode::SyncBefore).unwrap(), 2000);
    assert_eq!(d.read().unwrap().unwrap().data[0], 20);
    assert_eq!(d.seek(0, 2350, SeekMode::SyncAfter).unwrap(), 3000);
    assert!(d.warnings().iter().any(|w| w.contains("index")), "{:?}", d.warnings());
}

#[test]
fn a_live_file_with_unknown_sizes_reads_through_every_cluster() {
    let mkv = Mkv::new(vec![vp8_track()], video_clusters(3)).live();
    let mut d = open(mkv.build());
    let packets = read_all(&mut *d);
    assert_eq!(packets.len(), 30);
    assert_eq!(packets.last().unwrap().pts, 2900);
    assert!(d.duration_ns().is_some_and(|ns| ns >= 2_900_000_000), "the length comes from the last cluster");
}

#[test]
fn a_file_cut_in_the_middle_of_a_cluster_gives_what_was_whole() {
    let bytes = Mkv::new(vec![vp8_track()], video_clusters(2)).build();
    // the second cluster's last block is a SimpleBlock of 4 + 1 + 4 bytes: cut it in half
    let mut d = open(bytes[..bytes.len() - 4].to_vec());
    let packets = read_all(&mut *d);
    assert_eq!(packets.len(), 19);
    assert!(d.warnings().iter().any(|w| w.contains("truncated")), "{:?}", d.warnings());
}

fn pcm_track() -> Vec<u8> {
    // 16-bit mono at 1000 Hz: one sample is one tick
    let audio = el(id::AUDIO, &cat(&[float(id::SAMPLING_FREQUENCY, 1000.0), uint(id::CHANNELS, 1), uint(0x6264, 16)]));
    track(1, 2, "A_PCM/INT/LIT", &[audio])
}

#[test]
fn laced_frames_come_out_one_by_one_one_after_the_other_in_time() {
    let (a, b, c) = ([1u8; 20], [2u8; 24], [3u8; 18]);
    let same = ([4u8; 20], [5u8; 20], [6u8; 20]);
    let cases = [
        (Lacing::Xiph, [&a[..], &b[..], &c[..]]),
        (Lacing::Ebml, [&a[..], &b[..], &c[..]]),
        (Lacing::Fixed, [&same.0[..], &same.1[..], &same.2[..]]),
    ];
    for (lacing, frames) in cases {
        let clusters = vec![Cluster { time: 0, blocks: vec![Blk::laced(1, 100, lacing, &frames)] }];
        let mut d = open(Mkv::new(vec![pcm_track()], clusters).build());
        let packets = read_all(&mut *d);
        let got: Vec<(i64, i64, &[u8])> = packets.iter().map(|p| (p.pts, p.duration, &p.data[..])).collect();
        let at =
            |i: usize| (100 + frames[..i].iter().map(|f| f.len() as i64 / 2).sum::<i64>(), frames[i].len() as i64 / 2);
        let want: Vec<(i64, i64, &[u8])> = (0..3).map(|i| (at(i).0, at(i).1, frames[i])).collect();
        assert_eq!(got, want, "{lacing:?} lacing");
    }
}

#[test]
fn ebml_lacing_with_sizes_that_grow_and_shrink_keeps_every_frame_whole() {
    // differences of -40 and +90 take more than one byte of signed variable-length integer
    let sizes = [100usize, 60, 150, 150];
    let frames: Vec<Vec<u8>> = sizes.iter().enumerate().map(|(i, n)| vec![i as u8 + 1; *n]).collect();
    let refs: Vec<&[u8]> = frames.iter().map(|f| f.as_slice()).collect();
    let clusters = vec![Cluster { time: 0, blocks: vec![Blk::laced(1, 0, Lacing::Ebml, &refs)] }];
    let mut d = open(Mkv::new(vec![pcm_track()], clusters).build());
    let lens: Vec<usize> = read_all(&mut *d).iter().map(|p| p.data.len()).collect();
    assert_eq!(lens, sizes);
}

#[test]
fn vp9_alpha_rides_along_with_its_picture() {
    let track = track(1, 1, "V_VP9", &[video_settings(64, 48, &[uint(id::ALPHA_MODE, 1)])]);
    let clusters = vec![Cluster {
        time: 0,
        blocks: vec![
            Blk::new(1, 0, true, b"colour0").duration(33).alpha(b"alpha0"),
            Blk::new(1, 33, false, b"colour1").duration(33).alpha(b"alpha1"),
            Blk::new(1, 66, false, b"opaque").duration(33),
        ],
    }];
    let mut d = open(Mkv::new(vec![track], clusters).webm().build());
    assert_eq!(d.format(), Format::WebM);
    assert!(d.tracks()[0].video.as_ref().unwrap().alpha);
    let packets = read_all(&mut *d);
    let alphas: Vec<Option<&[u8]>> = packets.iter().map(|p| p.alpha.as_deref()).collect();
    assert_eq!(alphas, [Some(&b"alpha0"[..]), Some(&b"alpha1"[..]), None]);
    assert_eq!(&packets[1].data[..], b"colour1");
    assert!(packets[0].keyframe && !packets[1].keyframe, "a block with no reference is a key frame");
}

fn opus_track() -> Vec<u8> {
    track(
        1,
        2,
        "A_OPUS",
        &[
            audio_settings(48000.0, 2),
            el(id::CODEC_PRIVATE, &opus_head(2, 336, 48000)),
            uint(id::CODEC_DELAY, 7_000_000),
            uint(id::SEEK_PRE_ROLL, 80_000_000),
        ],
    )
}

#[test]
fn opus_codec_delay_comes_off_the_timestamps() {
    // 336 samples of pre-skip are 7 ms: the first packet is shown 7 ms before time zero
    let frame = [0xFC, 1, 2, 3];
    let blocks = (0..4).map(|i| Blk::new(1, i * 20, true, &frame)).collect();
    let mut d = open(Mkv::new(vec![opus_track()], vec![Cluster { time: 0, blocks }]).webm().build());
    let t = d.tracks()[0].clone();
    assert_eq!((t.kind, t.codec.clone()), (TrackKind::Audio, Codec::Opus));
    assert_eq!(t.audio.as_ref().unwrap().priming, 336);
    let packets = read_all(&mut *d);
    let times: Vec<i64> = packets.iter().map(|p| p.pts).collect();
    assert_eq!(times, [-7, 13, 33, 53]);
    assert!(packets.iter().all(|p| p.duration == 20), "a 20 ms packet is 20 ticks long");
}

#[test]
fn a_seek_in_opus_starts_80_ms_before_the_time_for_the_decoder_to_warm_up() {
    let frame = [0xFC, 1, 2, 3];
    let clusters: Vec<Cluster> = (0..5)
        .map(|c| Cluster {
            time: c * 1000,
            blocks: (0..50).map(|i| Blk::new(1, (i * 20) as i16, true, &frame)).collect(),
        })
        .collect();
    let mut d = open(Mkv::new(vec![opus_track()], clusters).cues(&[1]).duration(5000.0).webm().build());
    let at = d.seek(0, 2500, SeekMode::SyncBefore).unwrap();
    assert!((2500 - 7 - 100..=2500 - 7 - 80).contains(&at), "landed at {at}");
    assert_eq!(d.read().unwrap().unwrap().pts, at);
}

#[test]
fn decode_times_are_rebuilt_for_a_stream_with_b_frames() {
    use crate::support::bits::{H264Sps, h264_pps};
    let sps = H264Sps { profile: 100, ..H264Sps::high_1080p() }.nal();
    let avcc = lightair_encode::nal::avc_config(&[sps, h264_pps()]).unwrap();
    let tr = track(1, 1, "V_MPEG4/ISO/AVC", &[video_settings(1920, 1080, &[]), el(id::CODEC_PRIVATE, &avcc)]);
    // decode order I P B B, shown I B B P
    let order = [(0i16, true), (300, false), (100, false), (200, false), (600, false), (400, false), (500, false)];
    let blocks = order.iter().map(|&(t, key)| Blk::new(1, t, key, &[1, 2, 3, 4, 5])).collect();
    let mut d = open(Mkv::new(vec![tr], vec![Cluster { time: 0, blocks }]).build());
    let packets = read_all(&mut *d);
    let pts: Vec<i64> = packets.iter().map(|p| p.pts).collect();
    assert_eq!(pts, [0, 300, 100, 200, 600, 400, 500], "presentation times are the file's");
    assert!(packets.windows(2).all(|w| w[0].dts < w[1].dts), "decode times only go forward");
    assert!(packets.iter().all(|p| p.dts <= p.pts), "a frame isn't decoded after it's shown");
}

#[test]
fn track_names_and_languages_are_kept_and_the_first_track_of_a_kind_is_the_default() {
    let tr = |n: u64, name: &str, lang: &str| {
        track(n, 2, "A_OPUS", &[audio_settings(48000.0, 2), string(id::NAME, name), string(id::LANGUAGE, lang)])
    };
    let clusters =
        vec![Cluster { time: 0, blocks: vec![Blk::new(1, 0, true, &[0xFC, 1]), Blk::new(2, 0, true, &[0xFC, 2])] }];
    let d = open(Mkv::new(vec![tr(1, "Commentary", "eng"), tr(2, "Original", "jpn")], clusters).build());
    let names: Vec<_> = d.tracks().iter().map(|t| (t.title.clone().unwrap(), t.language.clone().unwrap())).collect();
    assert_eq!(names, [("Commentary".into(), "eng".into()), ("Original".into(), "jpn".into())]);
}

#[test]
fn garbage_between_clusters_is_skipped_said_and_reading_goes_on() {
    let bytes = Mkv::new(vec![vp8_track()], video_clusters(3)).live().build();
    let at: Vec<usize> =
        bytes.windows(4).enumerate().filter(|(_, w)| *w == [0x1F, 0x43, 0xB6, 0x75]).map(|(i, _)| i).collect();
    let mut damaged = bytes[..at[1]].to_vec();
    damaged.extend_from_slice(&[0x13, 0x37, 0xAB, 0xCD, 0x00, 0x00, 0x9F, 0x11, 0x42, 0x42, 0x42, 0x42, 0x42]);
    damaged.extend_from_slice(&bytes[at[1]..]);
    let mut d = open(damaged);
    let packets = read_all(&mut *d);
    assert_eq!(packets.len(), 30, "every picture is still found");
    assert!(!d.warnings().is_empty(), "the damage is said");
    assert_eq!(packets.last().unwrap().pts, 2900);
}

/// A sound track at 48 kHz stereo whose `CodecDelay` isn't a whole millisecond, as FFmpeg writes
/// them: Opus's 312-sample pre-skip (6.5 ms) and AC-3's 256-sample encoder delay (5.333 ms).
fn sub_tick_delay_track(number: u64, codec_id: &str, delay_ns: u64, private: Option<Vec<u8>>) -> Vec<u8> {
    let mut extra = vec![audio_settings(48000.0, 2), uint(id::CODEC_DELAY, delay_ns)];
    if let Some(p) = private {
        extra.push(el(id::CODEC_PRIVATE, &p));
        extra.push(uint(id::SEEK_PRE_ROLL, 80_000_000));
    }
    track(number, 2, codec_id, &extra)
}

#[test]
fn a_codec_delay_that_isnt_a_whole_tick_is_taken_off_exactly_in_samples_and_pictures_stay_in_ticks() {
    // (codec, delay, its samples, a frame's ticks and samples, CodecPrivate)
    let cases = [
        ("A_OPUS", 6_500_000u64, 312i64, 20i16, 960i64, Some(opus_head(2, 312, 48000))),
        ("A_AC3", 5_333_333, 256, 32, 1536, None),
    ];
    for (codec, delay_ns, delay, frame_ms, frame, private) in cases {
        let sound = sub_tick_delay_track(2, codec, delay_ns, private);
        let mut blocks: Vec<Blk> = (0..10).map(|i| Blk::new(1, i * 100, i == 0, &[i as u8])).collect();
        blocks.extend((0..1000 / frame_ms).map(|k| Blk::new(2, k * frame_ms, true, &[0xFC, 0x0B, 0x77, k as u8])));
        blocks.sort_by_key(|b| b.rel);
        let mkv = Mkv::new(vec![vp8_track(), sound], vec![Cluster { time: 0, blocks }]).duration(1000.0);
        let mut d = open(mkv.build());
        let (v, a) = (d.tracks()[0].clone(), d.tracks()[1].clone());
        assert_eq!(a.timebase, Timebase::per_second(48_000), "{codec}: the sound is timed in samples");
        assert_eq!(a.duration, Some(48_000 - delay), "{codec}: its length in samples, the delay taken off");
        assert_eq!(v.timebase, Timebase::MILLIS, "{codec}: the pictures stay in the file's ticks");
        let packets = read_all(&mut *d);
        let sound: Vec<(i64, i64)> = packets.iter().filter(|p| p.track == 1).map(|p| (p.pts, p.duration)).collect();
        let want: Vec<(i64, i64)> = (0..sound.len() as i64).map(|k| (k * frame - delay, frame)).collect();
        assert_eq!(sound, want, "{codec}: the first frame at exactly -{delay} samples, each a frame after the last");
        let pictures: Vec<i64> = packets.iter().filter(|p| p.track == 0).map(|p| p.pts).collect();
        assert_eq!(pictures, (0..10).map(|i| i * 100).collect::<Vec<i64>>(), "{codec}");
    }
}

#[test]
fn seeking_a_track_timed_in_samples_takes_and_gives_samples_and_reading_carries_on_from_there() {
    let sound = sub_tick_delay_track(1, "A_OPUS", 6_500_000, Some(opus_head(2, 312, 48000)));
    let frame = [0xFC, 1, 2, 3];
    let clusters: Vec<Cluster> = (0..5)
        .map(|c| Cluster {
            time: c * 1000,
            blocks: (0..50).map(|i| Blk::new(1, (i * 20) as i16, true, &frame)).collect(),
        })
        .collect();
    let mut d = open(Mkv::new(vec![sound], clusters).cues(&[1]).duration(5000.0).webm().build());
    // 2.5 s; the 80 ms the decoder warms up for comes before it
    let at = d.seek(0, 120_000, SeekMode::SyncBefore).unwrap();
    assert!((120_000 - 100 * 48..=120_000 - 80 * 48).contains(&at), "landed at {at}, not in samples before 2.5 s");
    assert_eq!((at + 312) % 960, 0, "landed on a packet's own time: {at}");
    assert_eq!(d.read().unwrap().unwrap().pts, at, "reading carries on from where the seek said");
}

/// 20 ms Opus packets, mono at 48 kHz, of `source` (then silence, for the encoder's look-ahead).
fn opus_packets(source: &[f32]) -> Vec<Vec<u8>> {
    use unsafe_libopus::*;
    let mut err = 0;
    // SAFETY: plain calls on an encoder made and destroyed here; buffers are as large as the
    // calls are told.
    unsafe {
        let enc = opus_encoder_create(48000, 1, OPUS_APPLICATION_AUDIO, &mut err);
        assert!(!enc.is_null() && err == 0);
        let mut out = Vec::new();
        for k in 0..source.len().div_ceil(960) + 1 {
            let pcm: Vec<f32> = (0..960).map(|i| source.get(k * 960 + i).copied().unwrap_or(0.0)).collect();
            let mut buf = vec![0u8; 1500];
            let n = opus_encode_float(enc, pcm.as_ptr(), 960, buf.as_mut_ptr(), buf.len() as i32);
            assert!(n > 0, "encoder said {n}");
            buf.truncate(n as usize);
            out.push(buf);
        }
        opus_encoder_destroy(enc);
        out
    }
}

#[test]
fn opus_in_webm_with_ffmpegs_6_5_ms_codec_delay_plays_in_step_with_its_source() {
    // a second of a rising sweep: it matches itself only in step, so the decoded sound lines up
    // with the source at one offset alone
    let source: Vec<f32> = (0..48_000)
        .map(|n| {
            let t = n as f64 / 48_000.0;
            (0.5 * (std::f64::consts::TAU * (200.0 * t + 4000.0 * t * t)).sin()) as f32
        })
        .collect();
    // libopus's encoder runs 312 samples behind: the pre-skip, 6.5 ms, as FFmpeg writes it
    let track = track(
        1,
        2,
        "A_OPUS",
        &[
            audio_settings(48000.0, 1),
            el(id::CODEC_PRIVATE, &opus_head(1, 312, 48000)),
            uint(id::CODEC_DELAY, 6_500_000),
        ],
    );
    let blocks = opus_packets(&source).iter().enumerate().map(|(k, p)| Blk::new(1, k as i16 * 20, true, p)).collect();
    let bytes = Mkv::new(vec![track], vec![Cluster { time: 0, blocks }]).duration(1000.0).webm().build();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sweep.webm");
    std::fs::write(&path, bytes).unwrap();
    let m = lightair_media::reader::open(&path).unwrap();
    let t = m.audio_tracks().next().unwrap().index;
    let got = m.audio(t, 48_000, 1).unwrap();
    let lag = (-60i64..=60)
        .max_by(|&a, &b| {
            let c =
                |l: i64| (4800..40_000).map(|n| source[n] as f64 * got[(n as i64 + l) as usize] as f64).sum::<f64>();
            c(a).total_cmp(&c(b))
        })
        .unwrap();
    assert_eq!(lag, 0, "the decoded sound is {lag} samples off its source");
}

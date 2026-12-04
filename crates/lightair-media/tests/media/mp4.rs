//! The MP4 and QuickTime demuxer: times with edits applied, seeking, fragments, damage.

use lightair_media::packet::{Codec, Rotation, TrackKind};
use lightair_media::{SeekMode, Timebase};

use crate::support::mp4::*;
use crate::support::{Growing, of_track, open, read_all};

fn mjpeg() -> Vec<u8> {
    video_entry(b"jpeg", 64, 48, 24, &[])
}

/// `n` frames of 100 ticks in a 1000 ticks a second track.
fn frames(n: usize) -> Vec<Smp> {
    (0..n).map(|_| Smp::new(100)).collect()
}

#[test]
fn the_first_frame_shown_is_at_zero_when_the_edit_list_skips_the_b_frame_delay() {
    // decode order I P B B: shown order I B B P, the I frame composed two frames late
    // composition offsets 200, 400, 100, 100: shown at media times 200, 500, 300, 400
    let smp = |cts| Smp::new(100).cts(cts);
    let samples = vec![smp(200), smp(400), smp(100), smp(100)];
    let t = Trk::video(1, 1000, mjpeg(), samples).edits(&[Edit { duration: 400, media_time: 200 }]);
    let mut d = open(Mp4::new(vec![t]).build());
    let packets = read_all(&mut *d);

    let mut shown: Vec<i64> = packets.iter().map(|p| p.pts).collect();
    shown.sort();
    assert_eq!(shown, [0, 100, 200, 300], "presentation times start at 0 and step by a frame");
    let dts: Vec<i64> = packets.iter().map(|p| p.dts).collect();
    assert!(dts.windows(2).all(|w| w[0] < w[1]), "decode times only go forward: {dts:?}");
    assert!(packets.iter().all(|p| p.dts <= p.pts), "a frame is never decoded after it is shown");
}

#[test]
fn negative_composition_offsets_never_put_a_frame_before_its_decode_time() {
    let smp = |cts| Smp::new(100).cts(cts);
    let samples = vec![smp(-100), smp(100), smp(-100), smp(0)];
    let mut d = open(Mp4::new(vec![Trk::video(1, 1000, mjpeg(), samples)]).build());
    let packets = read_all(&mut *d);
    assert_eq!(packets.len(), 4);
    assert!(packets.iter().all(|p| p.dts <= p.pts), "{packets:?}");
    assert!(packets.windows(2).all(|w| w[0].dts < w[1].dts), "decode times only go forward");
}

#[test]
fn an_edit_list_trim_decodes_from_the_key_frame_and_shows_from_the_trim() {
    // keyframes at samples 0 and 5; the edit shows media time 300 to 700
    let mut samples = frames(10);
    for (i, s) in samples.iter_mut().enumerate() {
        s.sync = i % 5 == 0;
    }
    let t = Trk::video(1, 1000, mjpeg(), samples).edits(&[Edit { duration: 400, media_time: 300 }]);
    let mut d = open(Mp4::new(vec![t]).build());
    assert_eq!(d.tracks()[0].duration, Some(400), "the track is as long as the edit");
    let packets = read_all(&mut *d);

    assert!(packets[0].keyframe && packets[0].pts == -300, "decoding starts at the key frame before the trim");
    let first_shown = packets.iter().find(|p| p.pts >= 0).unwrap();
    assert_eq!((first_shown.pts, first_shown.data[0]), (0, 3), "the first frame shown is media frame 3");
    assert!(packets.iter().all(|p| p.pts < 400), "nothing past the end of the edit comes out");
    assert_eq!(packets.last().unwrap().data[0], 6);
}

#[test]
fn an_empty_edit_delays_the_track_and_counts_in_its_length() {
    // 500 ms of nothing, then the media
    let t = Trk::video(1, 1000, mjpeg(), frames(5))
        .edits(&[Edit { duration: 500, media_time: -1 }, Edit { duration: 500, media_time: 0 }]);
    let mut d = open(Mp4::new(vec![t]).build());
    assert_eq!(d.tracks()[0].duration, Some(1000));
    assert_eq!(d.duration_ns(), Some(1_000_000_000));
    let packets = read_all(&mut *d);
    assert_eq!(packets[0].pts, 500, "the first frame waits for the empty edit");
}

#[test]
fn aac_priming_in_the_edit_list_comes_out_as_negative_times_and_the_end_is_cut() {
    // 12 packets of 1024 at 44.1 kHz; the file says 2112 samples of priming and 8000 shown
    let samples: Vec<Smp> = (0..12).map(|_| Smp::new(1024)).collect();
    let t = Trk::audio(1, 44100, aac_entry(44100, 2), samples)
        .edits(&[Edit { duration: (8000u64 * 1000 / 44100) as u32 + 1, media_time: 2112 }]);
    let mut d = open(Mp4::new(vec![t]).build());
    let a = d.tracks()[0].audio.clone().unwrap();
    assert_eq!(a.priming, 2112);
    let packets = read_all(&mut *d);
    assert_eq!(packets[0].pts, -2112, "the encoder's priming is before time zero");
    assert!(packets.iter().all(|p| p.dts < 8000), "the padding past the edit isn't given");
    assert_eq!(packets.last().unwrap().pts, 7104);
}

#[test]
fn itunes_gapless_numbers_stand_in_for_a_missing_edit_list() {
    let samples: Vec<Smp> = (0..12).map(|_| Smp::new(1024)).collect();
    let mut mp4 = Mp4::new(vec![Trk::audio(1, 44100, aac_entry(44100, 2), samples)]).brand(b"M4A ");
    mp4.moov_extra.push(bx(b"udta", &itun_smpb(2112, 700, 10000)));
    let mut d = open(mp4.build());
    assert_eq!(d.tracks()[0].audio.as_ref().unwrap().priming, 2112);
    assert_eq!(d.tracks()[0].duration, Some(10000), "the length is the original one, without the padding");
    assert_eq!(read_all(&mut *d)[0].pts, -2112);
}

#[test]
fn a_file_with_its_index_at_the_end_reads_the_same_as_one_with_it_first() {
    let t = || Trk::video(1, 1000, mjpeg(), frames(6));
    let a = Mp4::new(vec![t(), Trk::audio(2, 44100, aac_entry(44100, 2), vec![Smp::new(1024); 5]).tag(100)]);
    let first = read_all(&mut *open(a.build()));
    let last = read_all(&mut *open(a.build_moov_last()));
    assert_eq!(first.len(), 11);
    assert_eq!(first, last);
}

#[test]
fn a_file_cut_inside_a_sample_ends_at_the_last_whole_one_without_failing() {
    let mp4 = Mp4::new(vec![Trk::video(1, 1000, mjpeg(), frames(8))]);
    let mut bytes = mp4.build();
    bytes.truncate(mp4.sample_offset(0, 5) + 3); // sample 5 is three bytes long here
    let mut d = open(bytes);
    let packets = read_all(&mut *d);
    assert_eq!(packets.len(), 5);
    assert_eq!(packets.last().unwrap().data[0], 4);
    assert!(!d.warnings().is_empty(), "the cut is said");
}

#[test]
fn the_tkhd_matrix_turns_a_portrait_phone_video_upright() {
    // a 90 degree turn: a = 0, b = 1, c = -1, d = 0
    let turned = [0, 0x10000, 0, -0x10000, 0, 0, 0, 0, 0x4000_0000];
    let entry = video_entry(b"jpeg", 1920, 1080, 24, &[]);
    let d = open(Mp4::new(vec![Trk::video(1, 1000, entry, frames(2)).matrix(turned)]).build());
    let v = d.tracks()[0].video.clone().unwrap();
    assert_eq!(v.rotation, Rotation::Cw90);
    assert_eq!(v.shown_size(), (1080, 1920), "width and height swap when shown");
}

#[test]
#[ignore = "bug: tkhd's matrix is read as its first four numbers (a, b, u, c), so a mirror has no determinant and shows as a 180 degree turn"]
fn a_mirrored_matrix_is_a_flip_not_a_half_turn() {
    // mirrored left to right: a = -1, d = 1
    let mirrored = [-0x10000, 0, 0, 0, 0x10000, 0, 0, 0, 0x4000_0000];
    let d = open(Mp4::new(vec![Trk::video(1, 1000, mjpeg(), frames(2)).matrix(mirrored)]).build());
    let v = d.tracks()[0].video.clone().unwrap();
    assert!(v.flip && v.rotation == Rotation::None, "{:?} flip {}", v.rotation, v.flip);
}

#[test]
fn colour_and_pixel_aspect_come_from_the_sample_entry() {
    let entry = video_entry(b"jpeg", 720, 480, 24, &[colr_nclx(9, 16, 9, true), pasp(32, 27)]);
    let d = open(Mp4::new(vec![Trk::video(1, 1000, entry, frames(2))]).build());
    let v = d.tracks()[0].video.clone().unwrap();
    assert_eq!((v.colour.primaries, v.colour.transfer, v.colour.matrix), (9, 16, 9));
    assert!(v.colour.full_range && v.colour.is_hdr());
    assert_eq!(v.shown_size(), (720 * 32 / 27, 480), "the pixel aspect widens the picture as shown");
}

#[test]
fn alpha_is_reported_for_prores_4444_with_32_bit_depth_and_for_hevc_with_an_alpha_layer() {
    let prores = video_entry(b"ap4h", 64, 48, 32, &[]);
    let opaque = video_entry(b"ap4h", 64, 48, 24, &[]);
    let hevc = video_entry(b"hvc1", 64, 48, 24, &[bx(b"lhvC", &[1, 0, 0, 0, 0, 0, 0, 0])]);
    let mov = |entry| Mp4::new(vec![Trk::video(1, 1000, entry, frames(2))]).brand(b"qt  ").build();
    let alpha = |entry| open(mov(entry)).tracks()[0].video.as_ref().unwrap().alpha;
    assert!(alpha(prores), "ProRes 4444 at 32 bits has alpha");
    assert!(!alpha(opaque), "at 24 bits it doesn't");
    assert!(alpha(hevc), "an lhvC record is the alpha layer");
}

#[test]
fn several_sound_tracks_keep_their_names_and_the_muxers_default_names_are_dropped() {
    let aac = || aac_entry(48000, 2);
    let t = |id| Trk::audio(id, 48000, aac(), vec![Smp::new(1024); 2]);
    let mp4 = Mp4::new(vec![
        t(1).named("Microphone"),
        t(2).named("Game"),
        t(3).handler_name("SoundHandler"),
        t(4).handler_name("Commentary"),
    ]);
    let d = open(mp4.build());
    let titles: Vec<Option<&str>> = d.tracks().iter().map(|t| t.title.as_deref()).collect();
    assert_eq!(titles, [Some("Microphone"), Some("Game"), None, Some("Commentary")]);
    assert!(d.tracks().iter().all(|t| t.kind == TrackKind::Audio && t.codec == Codec::Aac));
}

#[test]
fn seeking_lands_on_the_key_frame_before_or_after_the_time() {
    let mut samples = frames(30);
    for (i, s) in samples.iter_mut().enumerate() {
        s.sync = i % 10 == 0;
    }
    let mut d = open(Mp4::new(vec![Trk::video(1, 1000, mjpeg(), samples)]).build());
    let tb = d.tracks()[0].timebase;
    assert_eq!(tb, Timebase::per_second(1000));

    assert_eq!(d.seek(0, 1550, SeekMode::SyncBefore).unwrap(), 1000);
    let p = d.read().unwrap().unwrap();
    assert!(p.keyframe && p.pts == 1000 && p.data[0] == 10, "reading carries on from the key frame: {p:?}");

    assert_eq!(d.seek(0, 1550, SeekMode::SyncAfter).unwrap(), 2000);
    assert_eq!(d.read().unwrap().unwrap().pts, 2000);

    assert_eq!(d.seek(0, 2000, SeekMode::SyncBefore).unwrap(), 2000, "a key frame at the time is the one");
    assert_eq!(d.seek(0, 2000, SeekMode::SyncAfter).unwrap(), 2000);
    assert_eq!(d.seek(0, 0, SeekMode::SyncBefore).unwrap(), 0);
}

#[test]
fn seeking_with_an_edit_list_is_in_presentation_time() {
    let mut samples = frames(20);
    for (i, s) in samples.iter_mut().enumerate() {
        s.sync = i % 5 == 0;
    }
    // shows media 300 on: presentation 0 is media 300, the key frames are at media 0, 500, 1000, 1500
    let t = Trk::video(1, 1000, mjpeg(), samples).edits(&[Edit { duration: 1700, media_time: 300 }]);
    let mut d = open(Mp4::new(vec![t]).build());
    assert_eq!(d.seek(0, 100, SeekMode::SyncAfter).unwrap(), 200, "media 500 is shown at 200");
    assert_eq!(d.seek(0, 300, SeekMode::SyncBefore).unwrap(), 200);
    assert_eq!(d.seek(0, 300, SeekMode::SyncAfter).unwrap(), 700);
    assert_eq!(d.seek(0, 100, SeekMode::SyncBefore).unwrap(), -300, "media 0 is the key frame before the trim");
}

#[test]
fn a_seek_in_sound_backs_up_one_packet_for_the_decoder_to_warm_up() {
    let samples: Vec<Smp> = (0..20).map(|_| Smp::new(1024)).collect();
    let mut d = open(Mp4::new(vec![Trk::audio(1, 44100, aac_entry(44100, 2), samples)]).build());
    // inside packet 10 (time 10240..11264): the packet before it is where decoding starts
    assert_eq!(d.seek(0, 10500, SeekMode::SyncBefore).unwrap(), 9 * 1024);
    assert_eq!(d.read().unwrap().unwrap().data[0], 9);
}

#[test]
fn a_seek_moves_every_selected_track_to_the_same_moment() {
    let mut v = frames(30);
    for (i, s) in v.iter_mut().enumerate() {
        s.sync = i % 10 == 0;
    }
    let a: Vec<Smp> = (0..150).map(|_| Smp::new(1024)).collect();
    let mut d =
        open(Mp4::new(vec![Trk::video(1, 1000, mjpeg(), v), Trk::audio(2, 44100, aac_entry(44100, 2), a)]).build());
    let at = d.seek(0, 1550, SeekMode::SyncBefore).unwrap();
    assert_eq!(at, 1000);
    let packets = read_all(&mut *d);
    let first_sound = of_track(&packets, 1)[0];
    let sound_ms = first_sound.pts * 1000 / 44100;
    assert!(
        (0..=50).contains(&(1000 - sound_ms)),
        "sound resumes at (or just before) the key frame's time, not {sound_ms} ms"
    );
}

#[test]
fn a_fragmented_file_reads_every_fragment_in_time() {
    let t = Trk::video(1, 1000, mjpeg(), vec![]).tag(0);
    let frag = |k: u64| vec![(1u32, frames(4), k * 400)];
    let f = Fragmented::new(vec![t], vec![frag(0), frag(1), frag(2)]);
    let mut d = open(f.build());
    let packets = read_all(&mut *d);
    let times: Vec<i64> = packets.iter().map(|p| p.pts).collect();
    assert_eq!(times, (0..12).map(|i| i * 100).collect::<Vec<i64>>());
    assert!(packets.iter().all(|p| p.keyframe));
}

#[test]
fn a_fragmented_file_seeks_into_a_later_fragment() {
    let t = Trk::video(1, 1000, mjpeg(), vec![]);
    let frag = |k: u64| {
        let mut s = frames(4);
        for x in s.iter_mut().skip(1) {
            x.sync = false;
        }
        vec![(1u32, s, k * 400)]
    };
    let f = Fragmented::new(vec![t], (0..5).map(frag).collect());
    let mut d = open(f.build());
    assert_eq!(d.seek(0, 1300, SeekMode::SyncBefore).unwrap(), 1200);
    let p = d.read().unwrap().unwrap();
    assert!(p.keyframe && p.pts == 1200);
}

#[test]
fn a_recording_still_being_written_is_read_as_it_grows() {
    let t = Trk::video(1, 1000, mjpeg(), vec![]);
    let frag = |k: u64| vec![(1u32, frames(4), k * 400)];
    let f = Fragmented::new(vec![t], vec![frag(0), frag(1), frag(2)]);
    let growing = Growing::new([f.header(), f.fragment(0)].concat());
    let mut d = lightair_media::demux::open_source(Box::new(growing.clone())).unwrap();
    assert_eq!(read_all(&mut *d).len(), 4);

    growing.append(&f.fragment(1));
    assert_eq!(read_all(&mut *d).len(), 4, "the next fragment is read once it is there");

    // a fragment whose last bytes haven't arrived: its whole samples come out, the cut one is
    // waited for (not skipped, not an error)
    let third = f.fragment(2);
    growing.append(&third[..third.len() - 5]);
    let partial = read_all(&mut *d);
    assert_eq!(partial.iter().map(|p| p.pts).collect::<Vec<_>>(), [800, 900, 1000]);
    growing.append(&third[third.len() - 5..]);
    let rest = read_all(&mut *d);
    assert_eq!(rest.iter().map(|p| p.pts).collect::<Vec<_>>(), [1100]);
    assert_eq!(rest[0].data.len(), 8, "the sample comes out whole");
}

#[test]
fn a_file_with_no_index_says_so_instead_of_pretending() {
    let mp4 = Mp4::new(vec![Trk::video(1, 1000, mjpeg(), frames(3))]);
    let bytes = mp4.build_moov_last();
    let moov_at = bytes.windows(4).position(|w| w == b"moov").unwrap() - 4;
    let r = lightair_media::demux::open_source(Box::new(std::io::Cursor::new(bytes[..moov_at].to_vec())));
    assert!(r.is_err(), "a recording that was never finished has no tracks to read");
}

#[test]
fn sound_stored_as_pcm_comes_out_in_whole_frames_with_continuous_times() {
    // 10 000 frames of 16-bit stereo, one sample per frame as QuickTime stores it
    let mut t = Trk::audio(1, 48000, audio_entry(b"sowt", 2, 16, 48000, &[]), vec![Smp::new(1).size(4); 10_000]);
    t.const_size = Some(4);
    let mut d = open(Mp4::new(vec![t]).brand(b"qt  ").build());
    assert!(matches!(&d.tracks()[0].codec, Codec::Pcm(p) if p.bits == 16 && !p.big_endian));
    let packets = read_all(&mut *d);
    assert!(packets.iter().all(|p| p.data.len() % 4 == 0));
    let mut next = 0;
    for p in &packets {
        assert_eq!(p.pts, next, "times follow on from the frames before");
        next += (p.data.len() / 4) as i64;
    }
    assert_eq!(next, 10_000);
}

#[test]
fn a_fragmented_files_length_is_known_when_it_opens_from_its_last_fragment() {
    let t = Trk::video(1, 1000, mjpeg(), vec![]);
    let frag = |k: u64| vec![(1u32, frames(4), k * 400)];
    let f = Fragmented::new(vec![t], (0..40).map(frag).collect());
    let d = open(f.build());
    assert_eq!(d.duration_ns(), Some(16_000_000_000), "40 fragments of 0.4 s");
}

#[test]
fn garbage_between_fragments_is_skipped_and_said() {
    let t = Trk::video(1, 1000, mjpeg(), vec![]);
    let frag = |k: u64| vec![(1u32, frames(4), k * 400)];
    let f = Fragmented::new(vec![t], (0..5).map(frag).collect());
    let mut bytes = f.header();
    for k in 0..5 {
        bytes.extend(f.fragment(k));
        if k == 1 {
            bytes.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF, 1, 2, 3, 4, 5, 6, 7, 8, 9]);
        }
    }
    let mut d = open(bytes);
    let packets = read_all(&mut *d);
    assert_eq!(packets.len(), 20, "every fragment is found");
    assert!(!d.warnings().is_empty());
}

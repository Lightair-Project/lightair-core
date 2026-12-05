//! Matroska and WebM as Lightair writes them: the WebM profile, VP9's alpha in each block's
//! additions, the codecs' configuration records, lossless and PCM sound, colour, subtitles and
//! chapters, read back by Lightair's own demuxer (and decoders, for sound).

use std::path::Path;

use lightair_encode::stills::flac::FlacEncoder;
use lightair_encode::video_config::{Av1Params, Vp9Chroma, av1_config, vp9_config};
use lightair_encode::{
    AudioCodec, AudioFormat, Color, Container, NalLayout, Packet as EncPacket, Pcm, Recorder, SubtitleFormat,
    TrackFormat, TrackSpec, VideoCodec, VideoFormat,
};
use lightair_media::packet::TextFormat;
use lightair_media::{Codec, Colour, Format, Timebase, TrackKind};

use crate::support::{self, open, played, read_all, signal, sound_file, track};

fn frame_ns(i: usize) -> i64 {
    i as i64 * 1_000_000_000 / 30
}

fn vp9(color: Color) -> VideoFormat {
    VideoFormat::with_config(VideoCodec::Vp9, 320, 240, (30, 1), vp9_config(0, 21, 8, Vp9Chroma::Yuv420, &color), color)
}

/// Picture `i`'s made-up bytes (the writers never look inside a picture).
fn picture(i: usize) -> Vec<u8> {
    (0..40 + i % 9).map(|k| (i * 7 + k) as u8).collect()
}

/// Two seconds of `video`'s pictures (a key frame every 15), finished.
fn pictures(path: &Path, container: Container, video: VideoFormat) {
    let mut rec =
        Recorder::create(path, container, vec![TrackSpec::new(TrackFormat::Video(video))], support::options()).unwrap();
    for i in 0..60 {
        rec.write(0, EncPacket::video(&picture(i), NalLayout::Raw, frame_ns(i), i % 15 == 0)).unwrap();
    }
    rec.finish().unwrap();
}

#[test]
fn webm_is_webm_and_vp9_alpha_rides_with_each_picture() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("overlay.webm");
    let video = TrackSpec::new(TrackFormat::Video(vp9(Color::BT709).with_alpha(vec![])));
    let opus = TrackSpec::new(TrackFormat::Audio(AudioFormat::new(AudioCodec::Opus, 48000, 2, 128, 312)));
    let mut rec = Recorder::create(&path, Container::WebM, vec![video, opus], support::options()).unwrap();
    let alpha = |i: usize| vec![0xA0 | (i % 16) as u8; 12 + i % 5];
    for i in 0..60 {
        let data = picture(i);
        let p = EncPacket::video(&data, NalLayout::Raw, frame_ns(i), i % 15 == 0);
        rec.write_with_alpha(0, p, &alpha(i)).unwrap();
        // 20 ms Opus packets: a picture's worth (33 ms) of them
        for k in (i * 5 / 3)..((i + 1) * 5 / 3) {
            rec.write(1, EncPacket::audio(&[k as u8; 9], k as i64 * 20_000_000)).unwrap();
        }
    }
    rec.finish().unwrap();

    let mut d = open(&path);
    assert_eq!(d.format(), Format::WebM, "the webm DocType");
    let v = track(&*d, TrackKind::Video);
    assert!(v.video.as_ref().unwrap().alpha, "the track says it has alpha");
    let a = track(&*d, TrackKind::Audio);
    let packets = read_all(&mut *d);
    let pics: Vec<_> = packets.iter().filter(|p| p.track == v.index).collect();
    assert_eq!(pics.len(), 60);
    for (i, p) in pics.iter().enumerate() {
        assert_eq!(p.data.as_ref(), picture(i).as_slice(), "picture {i}");
        assert_eq!(p.alpha.as_deref(), Some(alpha(i).as_slice()), "picture {i}'s alpha");
    }
    assert_eq!(a.audio.as_ref().unwrap().priming, 312, "Opus's pre-skip");
    // the first packet shown before 0 by the pre-skip (6.5 ms), to Matroska's 1 ms tick
    let first = packets.iter().find(|p| p.track == a.index).unwrap();
    let first = a.timebase.rescale(first.pts, Timebase::per_second(48000));
    assert!((-336..=-288).contains(&first), "the first packet at {first} samples");
}

#[test]
fn a_vp9_picture_without_alpha_takes_no_alpha_plane() {
    let dir = tempfile::tempdir().unwrap();
    let spec = TrackSpec::new(TrackFormat::Video(vp9(Color::BT709)));
    let mut rec = Recorder::create(dir.path().join("a.webm"), Container::WebM, vec![spec], support::options()).unwrap();
    let data = picture(0);
    let p = EncPacket::video(&data, NalLayout::Raw, 0, true);
    assert!(rec.write_with_alpha(0, p, &[1, 2, 3]).is_err());
}

#[test]
fn matroska_keeps_each_codecs_configuration_record() {
    let dir = tempfile::tempdir().unwrap();
    let av1c = av1_config(&Av1Params { bit_depth: 10, ..Av1Params::main(8) }, &[0x0A, 0x0B, 0, 0, 0, 0x24, 0xC4, 0x7F]);
    let ffv1 = vec![3, 0x5A, 0x11, 0xC3, 0x99, 7, 8, 9];
    for (container, codec, config) in [
        (Container::Mkv, VideoCodec::Av1, av1c.clone()),
        (Container::WebM, VideoCodec::Av1, av1c),
        (Container::Mkv, VideoCodec::Ffv1, ffv1),
    ] {
        let path = dir.path().join(format!("{codec:?}.{}", container.extension()));
        pictures(&path, container, VideoFormat::with_config(codec, 320, 240, (30, 1), config.clone(), Color::BT709));
        let t = track(&*open(&path), TrackKind::Video);
        let want = if codec == VideoCodec::Av1 { Codec::Av1 } else { Codec::Ffv1 };
        assert_eq!((&t.codec, t.config.as_ref()), (&want, config.as_slice()), "{container:?} {codec:?}");
    }
    for (container, format) in [
        (Container::Mkv, AudioFormat::new(AudioCodec::Aac, 48000, 2, 128, 2112)),
        (Container::WebM, AudioFormat::new(AudioCodec::Opus, 48000, 2, 128, 312)),
    ] {
        let path = dir.path().join(format!("{:?}.{}", format.codec, container.extension()));
        let packets: Vec<(Vec<u8>, u64)> = (0..20).map(|i| (vec![i; 10], format.packet_frames as u64)).collect();
        sound_file(&path, container, format.clone(), &packets, None, support::options());
        let t = track(&*open(&path), TrackKind::Audio);
        assert_eq!(t.config.as_ref(), format.config.as_slice(), "{container:?} {:?}", format.codec);
    }
}

#[test]
fn lossless_and_pcm_sound_in_matroska_decodes_to_exactly_what_was_encoded() {
    let dir = tempfile::tempdir().unwrap();
    let frames = 4096 * 3 + 1000;
    // FLAC at 16 and 24 bits, its last block short
    for bits in [16, 24] {
        let pcm = signal(frames, 2, bits);
        let mut enc = FlacEncoder::new(48000, 2, bits, 4096).unwrap();
        let format = enc.format();
        let mut out = enc.push_i32(&pcm).unwrap();
        out.extend(enc.finish().unwrap());
        let packets: Vec<(Vec<u8>, u64)> = out.iter().map(|f| (f.data.clone(), f.frames as u64)).collect();
        let path = dir.path().join(format!("flac{bits}.mkv"));
        sound_file(&path, Container::Mkv, format, &packets, Some(frames as u64), support::options());
        let (t, got) = played(&path);
        let scale = (1i64 << (bits - 1)) as f32;
        let want: Vec<f32> = pcm.iter().map(|&v| v as f32 / scale).collect();
        assert_eq!((t.codec.clone(), got.len()), (Codec::Flac, want.len()), "FLAC {bits}-bit: every sample");
        assert!(got == want, "FLAC {bits}-bit: the same numbers back");
    }
    // PCM, little-endian integers and floats
    for pcm in [Pcm::S16, Pcm::S24, Pcm::S32, Pcm::F32] {
        let bits = if pcm == Pcm::F32 { 24 } else { pcm.bits() };
        let ints = signal(frames, 2, bits);
        let scale = (1i64 << (bits - 1)) as f32;
        let want: Vec<f32> = ints.iter().map(|&v| v as f32 / scale).collect();
        let bytes: Vec<u8> = match pcm {
            Pcm::S16 => ints.iter().flat_map(|&v| (v as i16).to_le_bytes()).collect(),
            Pcm::S24 => ints.iter().flat_map(|&v| v.to_le_bytes()[..3].to_vec()).collect(),
            Pcm::S32 => ints.iter().flat_map(|&v| v.to_le_bytes()).collect(),
            Pcm::F32 => want.iter().flat_map(|&v| v.to_le_bytes()).collect(),
        };
        let block = pcm.bytes() as usize * 2;
        let packets: Vec<(Vec<u8>, u64)> =
            bytes.chunks(1024 * block).map(|c| (c.to_vec(), (c.len() / block) as u64)).collect();
        let path = dir.path().join(format!("{pcm:?}.mkv"));
        sound_file(&path, Container::Mkv, AudioFormat::pcm(pcm, 48000, 2), &packets, None, support::options());
        // (Matroska's length is in whole milliseconds: every sample, and nothing more, is the test)
        let (_, got) = played(&path);
        assert!(got == want, "{pcm:?}: the same numbers back ({} of {})", got.len(), want.len());
    }
}

#[test]
fn matroska_and_webm_tag_each_picture_track_with_its_colour() {
    let dir = tempfile::tempdir().unwrap();
    let full = Color { full_range: true, ..Color::BT709 };
    for container in [Container::Mkv, Container::WebM] {
        for (n, color) in [Color::BT709, Color::BT2100_PQ, Color::BT2100_HLG, full].into_iter().enumerate() {
            let path = dir.path().join(format!("c{n}.{}", container.extension()));
            // VP9 in Matroska has no configuration record: the Colour element is all there is
            pictures(&path, container, vp9(color));
            let v = track(&*open(&path), TrackKind::Video).video.unwrap();
            let want = Colour {
                primaries: color.primaries as u8,
                transfer: color.transfer as u8,
                matrix: color.matrix as u8,
                full_range: color.full_range,
            };
            assert_eq!(v.colour, want, "{container:?} {color:?}");
        }
    }
}

#[test]
fn subtitles_are_text_in_matroska_and_webvtt_in_webm_at_their_times() {
    let dir = tempfile::tempdir().unwrap();
    for (container, format, kind) in [
        (Container::Mkv, SubtitleFormat::text(), TextFormat::Utf8),
        (Container::WebM, SubtitleFormat::web_vtt(), TextFormat::WebVtt),
    ] {
        let path = dir.path().join(format!("subs.{}", container.extension()));
        let video = TrackSpec::new(TrackFormat::Video(vp9(Color::BT709)));
        let subs = TrackSpec::new(TrackFormat::Subtitle(format));
        let mut rec = Recorder::create(&path, container, vec![video, subs], support::options()).unwrap();
        for i in 0..90 {
            if i == 15 {
                rec.write_cue(1, 500_000_000, 1_500_000_000, "Hello there").unwrap();
            }
            if i == 60 {
                rec.write_cue(1, 2_000_000_000, 2_800_000_000, "Second line\nand a third").unwrap();
            }
            rec.write(0, EncPacket::video(&picture(i), NalLayout::Raw, frame_ns(i), i % 30 == 0)).unwrap();
        }
        rec.finish().unwrap();
        let mut d = open(&path);
        let t = track(&*d, TrackKind::Subtitle);
        assert_eq!(t.codec, Codec::Text(kind), "{container:?}");
        let cues: Vec<(i64, i64, String)> = read_all(&mut *d)
            .iter()
            .filter(|p| p.track == t.index)
            .map(|p| {
                let text = String::from_utf8(p.data.to_vec()).unwrap();
                (t.timebase.to_ms(p.pts), t.timebase.to_ms(p.pts + p.duration), text)
            })
            .collect();
        assert_eq!(
            cues,
            [(500, 1500, "Hello there".to_string()), (2000, 2800, "Second line\nand a third".to_string())],
            "{container:?}"
        );
    }
}

#[test]
fn markers_are_chapters_in_matroska_and_left_out_of_webm() {
    let dir = tempfile::tempdir().unwrap();
    for container in [Container::Mkv, Container::WebM] {
        let path = dir.path().join(format!("ch.{}", container.extension()));
        let spec = TrackSpec::new(TrackFormat::Video(vp9(Color::BT709)));
        let mut rec = Recorder::create(&path, container, vec![spec], support::options()).unwrap();
        for i in 0..60 {
            rec.write(0, EncPacket::video(&picture(i), NalLayout::Raw, frame_ns(i), i % 15 == 0)).unwrap();
        }
        rec.add_marker(0, "Cold open");
        rec.add_marker(1_200_000_000, "Topic one");
        rec.finish().unwrap();
        let chapters = open(&path).metadata().chapters;
        if container == Container::Mkv {
            assert_eq!(chapters, [(0, "Cold open".to_string()), (1_200_000_000, "Topic one".to_string())]);
        } else {
            assert!(chapters.is_empty(), "WebM has no chapters: {chapters:?}");
        }
    }
}

#[test]
#[ignore = "bug: the segment's Duration leaves out Opus's CodecDelay, so a reader that takes the delay off \
            (as Matroska's timeline says) ends the sound 6.5 ms early: 47 664 frames read back for 48 000"]
fn opus_in_webm_is_as_long_as_its_input() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("opus.webm");
    // a second of sound: 312 frames of pre-skip and the input fill 51 packets of 960
    let packets: Vec<(Vec<u8>, u64)> = (0..51).map(|i| (vec![i as u8; 9], 960)).collect();
    let format = AudioFormat::new(AudioCodec::Opus, 48000, 2, 128, 312);
    sound_file(&path, Container::WebM, format, &packets, Some(48_000), support::options());
    let t = track(&*open(&path), TrackKind::Audio);
    let len = crate::support::samples_long(&t, 48_000);
    // to Matroska's 1 ms tick
    assert!((len - 48_000).abs() <= 48, "{len} frames for a second");
}

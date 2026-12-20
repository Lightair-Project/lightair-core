//! MP4, MOV and M4A as Lightair writes its exports: fast start, colour tags, PCM in each
//! layout, lossless sound, AAC's priming and the exact length of sound, chapters, `tx3g`
//! subtitles and alpha, each read back by Lightair's own demuxer (and decoders, for sound).

use std::path::{Path, PathBuf};

use lightair_encode::stills::flac::FlacEncoder;
use lightair_encode::video_config::{Av1Params, av1_config};
use lightair_encode::{
    AudioCodec, AudioFormat, Color, Container, NalLayout, Packet as EncPacket, Pcm, ProRes, Recorder, RecorderOptions,
    SubtitleFormat, TrackFormat, TrackSpec, VideoCodec, VideoFormat,
};
use lightair_media::packet::{ProResKind, TextFormat};
use lightair_media::{Codec, Colour, Packet, Timebase, TrackKind};

use crate::support::{
    self, find_box, moov, open, played, read_all, samples_long, signal, sound_file, top_boxes, track,
};

const FPS: i64 = 30;

fn frame_ns(i: usize) -> i64 {
    i as i64 * 1_000_000_000 / FPS
}

/// The picture format a container takes without a bitstream to parse: AV1 in MP4 (an `av1C`
/// with no sequence header, so the `colr` box is the only colour), ProRes 422 HQ in MOV.
fn picture_format(container: Container, color: Color) -> VideoFormat {
    match container {
        Container::Mov => VideoFormat::with_config(VideoCodec::ProRes(ProRes::Hq), 320, 240, (30, 1), vec![], color),
        _ => VideoFormat::with_config(VideoCodec::Av1, 320, 240, (30, 1), av1_config(&Av1Params::main(4), &[]), color),
    }
}

/// Picture `i`'s made-up bytes (the writers never look inside a picture of these codecs).
fn picture(i: usize) -> Vec<u8> {
    (0..40 + i % 9).map(|k| (i * 7 + k) as u8).collect()
}

/// Two seconds of pictures (a key frame every 15) and 16-bit stereo sound, in fragments of half
/// a second, with two markers.
fn movie(path: &Path, container: Container, fast_start: bool) -> PathBuf {
    let video = TrackSpec::new(TrackFormat::Video(picture_format(container, Color::BT709)));
    let sound = TrackSpec::new(TrackFormat::Audio(AudioFormat::pcm(Pcm::S16, 48000, 2))).named("Mic");
    let options = RecorderOptions { fragment_ms: 500, fast_start, ..support::options() };
    let mut rec = Recorder::create(path, container, vec![video, sound], options).unwrap();
    for i in 0..60 {
        rec.write(0, EncPacket::video(&picture(i), NalLayout::Raw, frame_ns(i), i % 15 == 0)).unwrap();
        let pcm: Vec<u8> = (0..1600 * 2).flat_map(|k| (((i * 3200 + k) % 4000) as i16).to_le_bytes()).collect();
        rec.write(1, EncPacket::audio(&pcm, frame_ns(i))).unwrap();
    }
    rec.add_marker(0, "Intro");
    rec.add_marker(1_000_000_000, "Main");
    rec.finish().unwrap();
    path.to_path_buf()
}

#[test]
fn a_fast_start_file_has_its_index_first_and_reads_exactly_as_the_plain_one() {
    let dir = tempfile::tempdir().unwrap();
    for container in [Container::Mp4, Container::Mov] {
        let ext = container.extension();
        let plain = movie(&dir.path().join(format!("plain.{ext}")), container, false);
        let fast = movie(&dir.path().join(format!("fast.{ext}")), container, true);
        let bytes = std::fs::read(&fast).unwrap();
        let top = top_boxes(&bytes);
        let (index, media) = (top.iter().position(|b| b == b"moov"), top.iter().position(|b| b == b"mdat"));
        assert!(index.is_some_and(|i| media.is_some_and(|m| i < m)), "{ext}: the index before the media: {top:?}");
        assert!(!top.contains(b"moof"), "{ext}: no fragments left: {top:?}");

        let (mut a, mut b) = (open(&plain), open(&fast));
        let (pa, pb) = (read_all(&mut *a), read_all(&mut *b));
        let tb = a.tracks()[0].timebase;
        let pictures = |p: &[Packet]| -> Vec<(i64, i64, bool, Vec<u8>)> {
            p.iter()
                .filter(|p| p.track == 0)
                .map(|p| {
                    (tb.rescale(p.pts, Timebase::MPEG), tb.rescale(p.dts, Timebase::MPEG), p.keyframe, p.data.to_vec())
                })
                .collect()
        };
        // PCM comes out in runs of the reader's own size: the sound is its bytes in order
        let sound =
            |p: &[Packet]| -> Vec<u8> { p.iter().filter(|p| p.track == 1).flat_map(|p| p.data.to_vec()).collect() };
        let want: Vec<(i64, i64, bool, Vec<u8>)> =
            (0..60).map(|i| (i as i64 * 3000, i as i64 * 3000, i % 15 == 0, picture(i))).collect();
        assert!(pictures(&pa) == want, "{ext}: the plain file's pictures as written");
        assert!(pictures(&pb) == want, "{ext}: the fast-start file's pictures as written");
        let written: Vec<u8> = (0..60 * 3200).flat_map(|k| ((k % 4000) as i16).to_le_bytes()).collect();
        assert!(sound(&pa) == written && sound(&pb) == written, "{ext}: the sound's bytes in order");
        let chapters = b.metadata().chapters;
        assert_eq!(chapters, [(0, "Intro".to_string()), (1_000_000_000, "Main".to_string())], "{ext}");
        assert_eq!(a.metadata().chapters, chapters, "{ext}");
    }
}

#[test]
fn every_picture_track_is_tagged_with_its_colour() {
    let dir = tempfile::tempdir().unwrap();
    let full = Color { full_range: true, ..Color::BT709 };
    for container in [Container::Mp4, Container::Mov] {
        for (n, color) in [Color::BT709, Color::BT2100_PQ, Color::BT2100_HLG, full].into_iter().enumerate() {
            let path = dir.path().join(format!("c{n}.{}", container.extension()));
            let spec = TrackSpec::new(TrackFormat::Video(picture_format(container, color)));
            let mut rec = Recorder::create(&path, container, vec![spec], support::options()).unwrap();
            for i in 0..3 {
                rec.write(0, EncPacket::video(&picture(i), NalLayout::Raw, frame_ns(i), i == 0)).unwrap();
            }
            rec.finish().unwrap();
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

/// `frames` stereo frames of `pcm`, as a PCM track's packets hold them (little-endian,
/// interleaved), and the numbers a decoder should give for them.
fn pcm_sound(pcm: Pcm, frames: usize) -> (Vec<u8>, Vec<f32>) {
    let bits = if pcm == Pcm::F32 { 24 } else { pcm.bits() };
    let ints = signal(frames, 2, bits);
    let scale = (1i64 << (bits - 1)) as f32;
    let want: Vec<f32> = ints.iter().map(|&v| v as f32 / scale).collect();
    let bytes = match pcm {
        Pcm::S16 => ints.iter().flat_map(|&v| (v as i16).to_le_bytes()).collect(),
        Pcm::S24 => ints.iter().flat_map(|&v| v.to_le_bytes()[..3].to_vec()).collect(),
        Pcm::S32 => ints.iter().flat_map(|&v| v.to_le_bytes()).collect(),
        Pcm::F32 => want.iter().flat_map(|&v| v.to_le_bytes()).collect(),
    };
    (bytes, want)
}

#[test]
fn pcm_in_mp4_and_mov_reads_back_as_the_very_same_samples_in_every_layout() {
    let dir = tempfile::tempdir().unwrap();
    for container in [Container::Mp4, Container::Mov] {
        for pcm in [Pcm::S16, Pcm::S24, Pcm::S32, Pcm::F32] {
            let what = format!("{container:?} {pcm:?}");
            let frames = 4 * 1000 + 333;
            let (bytes, want) = pcm_sound(pcm, frames);
            let block = pcm.bytes() as usize * 2;
            let packets: Vec<(Vec<u8>, u64)> =
                bytes.chunks(1000 * block).map(|c| (c.to_vec(), (c.len() / block) as u64)).collect();
            let path = dir.path().join(format!("{pcm:?}.{}", container.extension()));
            sound_file(&path, container, AudioFormat::pcm(pcm, 48000, 2), &packets, None, support::options());
            let (t, got) = played(&path);
            assert_eq!(samples_long(&t, 48000), frames as i64, "{what}: its length");
            assert_eq!(got.len(), want.len(), "{what}: every sample comes back");
            assert!(got == want, "{what}: the same numbers back");
            if let Codec::Pcm(f) = &t.codec {
                // QuickTime's 24- and 32-bit entries (`in24`, `in32`, `fl32`) are big-endian
                assert_eq!(f.big_endian, container == Container::Mov && pcm != Pcm::S16, "{what}: {f:?}");
            } else {
                panic!("{what}: read as {:?}", t.codec);
            }
        }
    }
}

/// Sound of `frames` frames through a codec with `per` frames a packet and `priming` frames
/// before the first real one: the made-up packets (nothing here decodes them) and their count.
fn padded_packets(frames: u64, per: u64, priming: u64) -> Vec<(Vec<u8>, u64)> {
    let n = (frames + priming).div_ceil(per);
    (0..n).map(|i| (vec![i as u8; 30], per)).collect()
}

/// An AAC (priming 2112) or Apple Lossless (no priming) file whose input was `frames` long.
fn lossy_and_lossless(dir: &Path, container: Container, frames: u64) -> Vec<(&'static str, PathBuf, u64)> {
    let aac = AudioFormat::new(AudioCodec::Aac, 48000, 2, 128, 2112);
    let alac = AudioFormat::alac(48000, 2, 16, 4096, &[]);
    let ext = container.extension();
    let a = dir.join(format!("aac.{ext}"));
    let l = dir.join(format!("alac.{ext}"));
    sound_file(&a, container, aac, &padded_packets(frames, 1024, 2112), Some(frames), support::options());
    sound_file(&l, container, alac, &padded_packets(frames, 4096, 0), Some(frames), support::options());
    vec![("AAC", a, 2112), ("Apple Lossless", l, 0)]
}

#[test]
fn sound_is_exactly_as_long_as_its_input_after_priming_and_padding() {
    // three seconds and 77 frames: not a whole number of packets or of milliseconds (a sound
    // file once ended on its last whole millisecond, 29 frames early)
    let frames = 48000 * 3 + 77;
    let dir = tempfile::tempdir().unwrap();
    for container in [Container::M4a, Container::Mp4, Container::Mov] {
        for (codec, path, priming) in lossy_and_lossless(dir.path(), container, frames) {
            let mut d = open(&path);
            let t = track(&*d, TrackKind::Audio);
            assert_eq!(samples_long(&t, 48000), frames as i64, "{container:?} {codec}: its length");
            let first = read_all(&mut *d)[0].pts;
            assert_eq!(
                t.timebase.rescale(first, Timebase::per_second(48000)),
                -(priming as i64),
                "{container:?} {codec}: the priming comes before 0"
            );
        }
    }
}

/// The file with its edit lists turned into free space: what a player that reads only iTunes'
/// gapless information sees.
fn without_edit_lists(path: &Path) -> PathBuf {
    let mut bytes = std::fs::read(path).unwrap();
    let at: Vec<usize> = bytes.windows(4).enumerate().filter(|(_, w)| *w == b"edts").map(|(i, _)| i).collect();
    assert!(!at.is_empty(), "the file has edit lists");
    for i in at {
        bytes[i..i + 4].copy_from_slice(b"free");
    }
    let out = path.with_extension("noedts.m4a");
    std::fs::write(&out, bytes).unwrap();
    out
}

/// The numbers of a file's `iTunSMPB` text: priming, padding and length, in samples.
fn itunsmpb(path: &Path) -> (u32, u32, u64) {
    let bytes = std::fs::read(path).unwrap();
    let name = bytes.windows(8).position(|w| w == b"iTunSMPB").expect("iTunSMPB");
    let data = find_box(&bytes[name..], b"data").expect("its data box");
    // after the data's type and locale, hexadecimal fields: 0, priming, padding, length, …
    let text = String::from_utf8_lossy(&data[8..]).into_owned();
    let f: Vec<&str> = text.split_whitespace().collect();
    let hex = |s: &str| u64::from_str_radix(s, 16).unwrap();
    (hex(f[1]) as u32, hex(f[2]) as u32, hex(f[3]))
}

#[test]
fn players_that_ignore_edit_lists_get_the_exact_length_and_priming_from_itunsmpb() {
    let frames = 48000 * 2 + 501;
    let dir = tempfile::tempdir().unwrap();
    for container in [Container::M4a, Container::Mp4] {
        for (codec, path, priming) in lossy_and_lossless(dir.path(), container, frames) {
            let what = format!("{container:?} {codec}");
            let per = if priming > 0 { 1024 } else { 4096 };
            let packets = (frames + priming).div_ceil(per);
            assert_eq!(itunsmpb(&path), (priming as u32, (packets * per - priming - frames) as u32, frames), "{what}");
            if priming == 0 {
                continue;
            }
            // and Lightair's reader, which takes them for AAC when a file has no edit list
            let mut d = open(&without_edit_lists(&path));
            let t = track(&*d, TrackKind::Audio);
            assert_eq!(samples_long(&t, 48000), frames as i64, "{what}: its length");
            let first = read_all(&mut *d)[0].pts;
            assert_eq!(t.timebase.rescale(first, Timebase::per_second(48000)), -(priming as i64), "{what}");
        }
    }
}

#[test]
fn flac_in_mp4_decodes_to_exactly_what_was_encoded_short_last_block_too() {
    let dir = tempfile::tempdir().unwrap();
    for bits in [16, 24] {
        let frames = 4096 * 3 + 1000;
        let pcm = signal(frames, 2, bits);
        let mut enc = FlacEncoder::new(48000, 2, bits, 4096).unwrap();
        let format = enc.format();
        let mut out = enc.push_i32(&pcm).unwrap();
        out.extend(enc.finish().unwrap());
        let packets: Vec<(Vec<u8>, u64)> = out.iter().map(|f| (f.data.clone(), f.frames as u64)).collect();
        let path = dir.path().join(format!("flac{bits}.mp4"));
        sound_file(&path, Container::Mp4, format, &packets, Some(frames as u64), support::options());
        let (t, got) = played(&path);
        assert_eq!(t.codec, Codec::Flac, "{bits}-bit");
        let scale = (1i64 << (bits - 1)) as f32;
        let want: Vec<f32> = pcm.iter().map(|&v| v as f32 / scale).collect();
        assert_eq!(got.len(), want.len(), "{bits}-bit: every sample, the short last block's too");
        assert!(got == want, "{bits}-bit: lossless means the same numbers back");
    }
}

#[cfg(target_os = "macos")]
#[test]
fn apple_lossless_in_m4a_decodes_to_exactly_its_input() {
    use lightair_encode::apple::{AudioEncoder, AudioSettings};
    let frames = 4096 * 2 + 777;
    // 16-bit numbers as floats: the encoder's conversion to its 16 bits is exact
    let pcm = signal(frames, 2, 16);
    let input: Vec<f32> = pcm.iter().map(|&v| v as f32 / 32768.0).collect();
    let mut enc = match AudioEncoder::new(AudioSettings::alac(48000, 2, 16)) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("no Apple Lossless encoder here ({e}); skipping");
            return;
        }
    };
    let format = enc.format().clone();
    let mut packets = enc.encode(&input, 0).unwrap();
    packets.extend(enc.flush().unwrap());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("alac.m4a");
    let mut rec =
        Recorder::create(&path, Container::M4a, vec![TrackSpec::new(TrackFormat::Audio(format))], support::options())
            .unwrap();
    for p in &packets {
        rec.write(0, p.packet()).unwrap();
    }
    rec.set_audio_length(0, frames as u64);
    rec.finish().unwrap();
    let (t, got) = played(&path);
    assert_eq!(t.codec, Codec::Alac);
    assert_eq!(got.len(), input.len(), "every sample, no more");
    assert!(got == input, "lossless means the same numbers back");
}

#[test]
fn markers_become_chapters_in_movies_and_in_sound_only_files_fast_start_too() {
    let dir = tempfile::tempdir().unwrap();
    let want = vec![
        (0, "Cold open".to_string()),
        (700_000_000, "Topic one".to_string()),
        (1_500_000_000, "Ünïcødé".to_string()),
    ];
    for (container, fast_start) in
        [(Container::Mp4, true), (Container::Mov, false), (Container::M4a, true), (Container::M4a, false)]
    {
        let path = dir.path().join(format!("ch{fast_start}.{}", container.extension()));
        let format = if container == Container::M4a {
            TrackFormat::Audio(AudioFormat::alac(48000, 2, 16, 4096, &[]))
        } else {
            TrackFormat::Video(picture_format(container, Color::BT709))
        };
        let options = RecorderOptions { fast_start, ..support::options() };
        let mut rec = Recorder::create(&path, container, vec![TrackSpec::new(format)], options).unwrap();
        for i in 0..60 {
            if container == Container::M4a {
                // 60 packets of 4096 frames: 5.1 s of made-up Apple Lossless
                rec.write(0, EncPacket::audio(&[i as u8; 20], i as i64 * 4096 * 1_000_000_000 / 48000)).unwrap();
            } else {
                rec.write(0, EncPacket::video(&picture(i), NalLayout::Raw, frame_ns(i), i % 15 == 0)).unwrap();
            }
        }
        for (at, title) in &want {
            rec.add_marker(*at, title.clone());
        }
        rec.finish().unwrap();
        let d = open(&path);
        assert_eq!(d.metadata().chapters, want, "{container:?}, fast start {fast_start}");
    }
}

/// A cue's text from a `tx3g` sample (a 16-bit length, then the text).
fn cue_text(data: &[u8]) -> String {
    let n = u16::from_be_bytes([data[0], data[1]]) as usize;
    String::from_utf8(data[2..2 + n].to_vec()).unwrap()
}

#[test]
fn cues_in_mp4_and_mov_are_timed_text_samples_with_gaps_between_them() {
    let dir = tempfile::tempdir().unwrap();
    for container in [Container::Mp4, Container::Mov] {
        let path = dir.path().join(format!("subs.{}", container.extension()));
        let video = TrackSpec::new(TrackFormat::Video(picture_format(container, Color::BT709)));
        let subs = TrackSpec::new(TrackFormat::Subtitle(SubtitleFormat::text()));
        let mut rec = Recorder::create(&path, container, vec![video, subs], support::options()).unwrap();
        for i in 0..90 {
            rec.write(0, EncPacket::video(&picture(i), NalLayout::Raw, frame_ns(i), i % 30 == 0)).unwrap();
            if i == 10 {
                rec.write_cue(1, 500_000_000, 1_500_000_000, "Hello there").unwrap();
            }
            if i == 55 {
                rec.write_cue(1, 2_000_000_000, 2_800_000_000, "Second line\nand a third").unwrap();
            }
        }
        rec.finish().unwrap();
        let mut d = open(&path);
        let t = track(&*d, TrackKind::Subtitle);
        assert_eq!(t.codec, Codec::Text(TextFormat::Tx3g), "{container:?}");
        let packets = read_all(&mut *d);
        let ms = |ts: i64| t.timebase.to_ms(ts);
        let cues: Vec<(i64, i64, String)> = packets
            .iter()
            .filter(|p| p.track == t.index)
            .map(|p| (ms(p.pts), ms(p.pts + p.duration), cue_text(&p.data)))
            .filter(|c| !c.2.is_empty())
            .collect();
        assert_eq!(
            cues,
            [(500, 1500, "Hello there".to_string()), (2000, 2800, "Second line\nand a third".to_string())],
            "{container:?}"
        );
    }
}

#[test]
fn prores_4444_keeps_its_alpha_and_422_has_none() {
    let dir = tempfile::tempdir().unwrap();
    for (flavour, alpha, kind) in [
        (ProRes::P4444, true, ProResKind::P4444),
        (ProRes::P4444, false, ProResKind::P4444),
        (ProRes::Hq, false, ProResKind::Hq),
    ] {
        let path = dir.path().join(format!("{flavour:?}{alpha}.mov"));
        let f = VideoFormat::with_config(VideoCodec::ProRes(flavour), 320, 240, (30, 1), vec![], Color::BT709);
        let f = if alpha { f.with_alpha(vec![]) } else { f };
        let mut rec =
            Recorder::create(&path, Container::Mov, vec![TrackSpec::new(TrackFormat::Video(f))], support::options())
                .unwrap();
        rec.write(0, EncPacket::video(&picture(0), NalLayout::Raw, 0, true)).unwrap();
        rec.finish().unwrap();
        let t = track(&*open(&path), TrackKind::Video);
        assert_eq!((t.codec, t.video.unwrap().alpha), (Codec::ProRes(kind), alpha), "{flavour:?} with alpha {alpha}");
    }
}

#[test]
fn hevc_with_straight_alpha_is_marked_so_and_premultiplied_alpha_is_not() {
    let dir = tempfile::tempdir().unwrap();
    for straight in [true, false] {
        let path = dir.path().join(format!("hevc{straight}.mov"));
        let mut f =
            VideoFormat::with_config(VideoCodec::Hevc { main10: false }, 320, 240, (30, 1), vec![1; 23], Color::BT709)
                .with_alpha(vec![]);
        f.alpha_straight = straight;
        let mut rec =
            Recorder::create(&path, Container::Mov, vec![TrackSpec::new(TrackFormat::Video(f))], support::options())
                .unwrap();
        let nal = [0, 0, 0, 3, 0x26, 0x01, 0xAF];
        rec.write(0, EncPacket::video(&nal, NalLayout::LengthPrefixed, 0, true)).unwrap();
        rec.finish().unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let entry = find_box(moov(&bytes), b"hvc1").expect("an hvc1 sample entry");
        // QuickTime's `almo` (alpha mode): straight alpha is said, premultiplied is the default
        assert_eq!(find_box(entry, b"almo").is_some(), straight, "straight {straight}");
    }
}

#[test]
fn a_container_refuses_a_codec_it_cant_carry_before_writing_anything() {
    let dir = tempfile::tempdir().unwrap();
    let prores = TrackFormat::Video(picture_format(Container::Mov, Color::BT709));
    let av1 = TrackFormat::Video(picture_format(Container::Mp4, Color::BT709));
    let opus = TrackFormat::Audio(AudioFormat::new(AudioCodec::Opus, 48000, 2, 128, 312));
    let aac = TrackFormat::Audio(AudioFormat::new(AudioCodec::Aac, 48000, 2, 128, 2112));
    let text = TrackFormat::Subtitle(SubtitleFormat::text());
    for (container, format) in [
        (Container::Mp4, prores.clone()),
        (Container::Mov, opus.clone()),
        (Container::Mov, av1.clone()),
        (Container::M4a, opus),
        (Container::M4a, av1),
        (Container::WebM, prores),
        (Container::WebM, aac),
        (Container::WebM, text),
    ] {
        let path = dir.path().join(format!("no.{}", container.extension()));
        let made = Recorder::create(&path, container, vec![TrackSpec::new(format.clone())], support::options());
        assert!(made.is_err(), "{container:?} took {format:?}");
        assert!(!path.exists(), "{container:?}: nothing written");
    }
}

/// The payloads of every box of type `kind` inside `data` whose size fits where it is.
fn all_boxes<'a>(data: &'a [u8], kind: &[u8; 4]) -> Vec<&'a [u8]> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(b) = find_box(&data[from..], kind) {
        let at = b.as_ptr() as usize - data.as_ptr() as usize;
        out.push(&data[at..at + b.len()]);
        from = at;
    }
    out
}

/// User-data text as QuickTime and FFmpeg read it: a 16-bit length, the language (0x55C4,
/// undetermined), then the UTF-8 text. Bare text there is taken for a length and garbled.
fn quicktime_text(text: &str) -> Vec<u8> {
    let mut v = (text.len() as u16).to_be_bytes().to_vec();
    v.extend_from_slice(&0x55C4u16.to_be_bytes());
    v.extend_from_slice(text.as_bytes());
    v
}

#[test]
fn the_title_and_track_names_are_written_where_each_player_reads_them_exactly() {
    // MOV: the title as QuickTime text (©nam); a track's name as plain text in `name` (QuickTime,
    // AVFoundation) and in ©nam (FFmpeg). MP4: the title as plain text in `name`; a track's name
    // in ©nam (FFmpeg) and 3GPP `titl` (AVFoundation). A length before plain text is read as part
    // of the name ("\0\u{7}U…Program").
    let dir = tempfile::tempdir().unwrap();
    let title = "Évening show ☕";
    for container in [Container::Mp4, Container::Mov] {
        let path = dir.path().join(format!("titled.{}", container.extension()));
        let video = TrackSpec::new(TrackFormat::Video(picture_format(container, Color::BT709)));
        let sound = TrackSpec::new(TrackFormat::Audio(AudioFormat::pcm(Pcm::S16, 48000, 2))).named("Program");
        let options = RecorderOptions { title: Some(title.into()), ..support::options() };
        let mut rec = Recorder::create(&path, container, vec![video, sound], options).unwrap();
        for i in 0..3 {
            rec.write(0, EncPacket::video(&picture(i), NalLayout::Raw, frame_ns(i), i == 0)).unwrap();
            rec.write(1, EncPacket::audio(&[0u8; 1600 * 4], frame_ns(i))).unwrap();
        }
        rec.finish().unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let moov = moov(&bytes);
        let names = all_boxes(moov, b"name");
        let nams = all_boxes(moov, b"\xA9nam");
        if container == Container::Mov {
            assert!(nams.contains(&&quicktime_text(title)[..]), "MOV: the title, as QuickTime text: {nams:?}");
            assert!(names.contains(&&b"Program"[..]), "MOV: the track's name, plain: {names:?}");
            assert!(nams.contains(&&quicktime_text("Program")[..]), "MOV: and for FFmpeg: {nams:?}");
        } else {
            assert!(names.contains(&title.as_bytes()), "MP4: the title, plain: {names:?}");
            assert!(nams.contains(&&quicktime_text("Program")[..]), "MP4: the track's name for FFmpeg: {nams:?}");
            let titl = all_boxes(moov, b"titl");
            assert!(titl.iter().any(|t| t.ends_with(b"Program\0")), "MP4: and in titl for AVFoundation: {titl:?}");
        }
        let t = track(&*open(&path), TrackKind::Audio);
        assert_eq!(t.title.as_deref(), Some("Program"), "{container:?}: Lightair reads the name back exactly");
    }
}

#[test]
fn a_track_name_too_long_for_user_data_text_is_cut_on_a_character_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("long.mov");
    // 35 000 two-byte characters: 70 000 bytes, and byte 65 535 falls inside one
    let long = "é".repeat(35_000);
    let video = TrackSpec::new(TrackFormat::Video(picture_format(Container::Mov, Color::BT709)));
    let sound = TrackSpec::new(TrackFormat::Audio(AudioFormat::pcm(Pcm::S16, 48000, 2))).named(long.clone());
    let mut rec = Recorder::create(&path, Container::Mov, vec![video, sound], support::options()).unwrap();
    rec.write(0, EncPacket::video(&picture(0), NalLayout::Raw, 0, true)).unwrap();
    rec.write(1, EncPacket::audio(&[0u8; 1600 * 4], 0)).unwrap();
    rec.finish().unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let names = all_boxes(moov(&bytes), b"name");
    let kept = &long[..65_534];
    assert!(names.contains(&kept.as_bytes()), "the name cut to 65 534 bytes, whole characters only");
}

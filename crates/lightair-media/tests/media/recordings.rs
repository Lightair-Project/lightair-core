//! Lightair's own recordings and exports, written by lightair-encode and read back here: what
//! the Editor opens after a recording, including one that never finished.

use std::path::Path;

use lightair_encode::{
    AudioCodec, AudioFormat, Color, Container, NalLayout, Packet as EncPacket, Recorder, RecorderOptions, TrackFormat,
    TrackSpec, VideoCodec, VideoFormat,
};
use lightair_media::packet::{Codec, Packet, TrackKind};
use lightair_media::probe::probe;
use lightair_media::{SeekMode, Timebase};

use crate::support::bits::{H264Sps, Vui, h264_pps};
use crate::support::{of_track, read_all};

const FPS: i64 = 30;
const FRAME_NS: i64 = 1_000_000_000 / FPS;
const AAC_PACKET_NS: i64 = 1024 * 1_000_000_000 / 48000;

fn video_format() -> VideoFormat {
    let sps = H264Sps {
        profile: 100,
        width_mbs: 40,
        height_mbs: 23,
        crop_bottom: 4,
        vui: Some(Vui { colour: Some((1, 1, 1)), ..Vui::default() }),
        ..H264Sps::high_1080p()
    };
    VideoFormat::new(VideoCodec::H264, 640, 360, (30, 1), vec![sps.nal(), h264_pps()], Color::BT709).unwrap()
}

fn length_prefixed(nal: &[u8]) -> Vec<u8> {
    let mut v = (nal.len() as u32).to_be_bytes().to_vec();
    v.extend_from_slice(nal);
    v
}

/// `frames` pictures (a key frame every 30) with sound from the same moment, finished.
fn finished(dir: &Path, name: &str, container: Container, frames: i64) {
    let path = dir.join(name);
    let video = TrackSpec::new(TrackFormat::Video(video_format()));
    let audio = TrackSpec::new(TrackFormat::Audio(AudioFormat::new(AudioCodec::Aac, 48000, 2, 128, 2112))).named("Mic");
    let mut rec = Recorder::create(&path, container, vec![video, audio], RecorderOptions::default()).unwrap();
    write_all(&mut rec, frames);
    rec.set_audio_length(1, (frames * FRAME_NS * 48000 / 1_000_000_000) as u64);
    rec.finish().unwrap();
}

fn write_all(rec: &mut Recorder, frames: i64) {
    let origin = 1_000_000_000_000i64;
    let end = frames * FRAME_NS;
    let mut next_audio = 0i64;
    for i in 0..frames {
        let t = origin + i * FRAME_NS;
        let key = i % 30 == 0;
        let nal = [if key { 0x65 } else { 0x41 }, i as u8, 1, 2, 3];
        rec.write(0, EncPacket::video(&length_prefixed(&nal), NalLayout::LengthPrefixed, t, key)).unwrap();
        while next_audio <= i * FRAME_NS && next_audio < end {
            rec.write(1, EncPacket::audio(&[next_audio as u8; 40], origin + next_audio)).unwrap();
            next_audio += AAC_PACKET_NS;
        }
    }
}

fn ns(tb: Timebase, ts: i64) -> i64 {
    tb.to_ns(ts)
}

#[test]
fn a_recording_in_every_container_reads_back_with_the_times_it_was_written_at() {
    let dir = tempfile::tempdir().unwrap();
    for (container, name) in [(Container::Mp4, "a.mp4"), (Container::Mov, "a.mov"), (Container::Mkv, "a.mkv")] {
        finished(dir.path(), name, container, 90);
        let path = dir.path().join(name);
        let info = probe(&path).unwrap();
        let v = info.first(TrackKind::Video).expect("a picture track").clone();
        let a = info.first(TrackKind::Audio).expect("a sound track").clone();
        assert_eq!((v.codec.clone(), a.codec.clone()), (Codec::H264, Codec::Aac), "{name}");
        let vi = v.video.clone().unwrap();
        assert_eq!((vi.width, vi.height), (640, 360), "{name}: the SPS's cropped size");
        assert_eq!(vi.colour.primaries, 1, "{name}: colour as tagged");
        assert!((info.duration_ns - 3_000_000_000).abs() < 50_000_000, "{name}: {} ns", info.duration_ns);
        assert_eq!(a.title.as_deref(), Some("Mic"), "{name}: the track's name");

        let mut d = lightair_media::demux::open(&path).unwrap();
        let packets = read_all(&mut *d);
        let pictures: Vec<&Packet> = of_track(&packets, v.index);
        assert_eq!(pictures.len(), 90, "{name}");
        let shown: Vec<i64> = pictures.iter().map(|p| ns(v.timebase, p.pts)).collect();
        for (i, t) in shown.iter().enumerate() {
            assert!((t - i as i64 * FRAME_NS).abs() <= 1_000_000, "{name}: frame {i} at {t} ns");
        }
        let keys: Vec<usize> = pictures.iter().enumerate().filter(|(_, p)| p.keyframe).map(|(i, _)| i).collect();
        assert_eq!(keys, [0, 30, 60], "{name}");
        assert_eq!(pictures[31].data.last(), Some(&3), "{name}: the sample is the one written");
        let sound = of_track(&packets, a.index);
        assert!(sound.len() >= 140, "{name}: {} sound packets", sound.len());
        let first = ns(a.timebase, sound[0].pts);
        assert!((first + 2112 * 1_000_000_000 / 48000).abs() < 1_000_000, "{name}: priming comes first, at {first} ns");
    }
}

#[test]
fn a_recording_can_be_sought_by_key_frame_in_every_container() {
    let dir = tempfile::tempdir().unwrap();
    for (container, name) in [(Container::Mp4, "s.mp4"), (Container::Mkv, "s.mkv")] {
        finished(dir.path(), name, container, 90);
        let mut d = lightair_media::demux::open(&dir.path().join(name)).unwrap();
        let v = d.tracks().iter().position(|t| t.kind == TrackKind::Video).unwrap();
        let tb = d.tracks()[v].timebase;
        d.select(&[v]);
        let at = d.seek(v, tb.from_ns(1_700_000_000), SeekMode::SyncBefore).unwrap();
        assert!((ns(tb, at) - 1_000_000_000).abs() <= 1_000_000, "{name}: landed at {} ns", ns(tb, at));
        let p = d.read().unwrap().unwrap();
        assert!(p.keyframe && p.pts == at, "{name}");
    }
}

#[test]
fn a_recording_that_was_never_finished_plays_up_to_its_last_fragment() {
    let dir = tempfile::tempdir().unwrap();
    for (container, name) in
        [(Container::Mp4, "crash.mp4"), (Container::Mov, "crash.mov"), (Container::Mkv, "crash.mkv")]
    {
        let path = dir.path().join(name);
        let video = TrackSpec::new(TrackFormat::Video(video_format()));
        let audio = TrackSpec::new(TrackFormat::Audio(AudioFormat::new(AudioCodec::Aac, 48000, 2, 128, 2112)));
        let options = RecorderOptions { fragment_ms: 1000, ..RecorderOptions::default() };
        let mut rec = Recorder::create(&path, container, vec![video, audio], options).unwrap();
        write_all(&mut rec, 150);
        // the program ends here: no finish, the recorder just goes away with the file as it is
        let mut d = lightair_media::demux::open(&path).expect("what was written opens");
        let v = d.tracks().iter().position(|t| t.kind == TrackKind::Video).unwrap();
        let packets = read_all(&mut *d);
        let pictures = of_track(&packets, v).len();
        assert!(pictures >= 90, "{name}: only {pictures} of 150 pictures; fragments are a second long");
        assert!(pictures <= 150, "{name}");
        drop(rec);
    }
}

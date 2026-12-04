//! `probe`: what a file holds, read from its headers, as the callers that list media rely on it.

use lightair_media::packet::{Codec, TrackKind};
use lightair_media::probe::probe;
use lightair_media::{Error, Format};

use crate::support::mp4::*;

fn write(dir: &std::path::Path, name: &str, bytes: &[u8]) -> std::path::PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, bytes).unwrap();
    p
}

#[test]
fn a_movie_is_listed_with_its_length_tracks_picture_and_sound() {
    let dir = tempfile::tempdir().unwrap();
    let entry = video_entry(b"jpeg", 1920, 1080, 24, &[colr_nclx(1, 1, 1, false)]);
    let video = Trk::video(1, 30000, entry, (0..90).map(|_| Smp::new(1001)).collect());
    let audio = Trk::audio(2, 48000, aac_entry(48000, 2), (0..140).map(|_| Smp::new(1024)).collect());
    let mut mp4 = Mp4::new(vec![video, audio]);
    mp4.moov_extra.push(bx(b"udta", &bx(b"\xa9nam", &[&[0, 5, 0x15, 0xC7][..], b"Title"].concat())));
    let info = probe(&write(dir.path(), "clip.mp4", &mp4.build())).unwrap();

    assert_eq!(info.format, Format::Mp4);
    assert!((info.duration_ns - 3_003_000_000).abs() < 1_000_000, "the longer track: {}", info.duration_ns);
    assert_eq!((info.tracks.len(), info.still), (2, None));
    let v = info.first(TrackKind::Video).unwrap();
    let vi = v.video.as_ref().unwrap();
    assert_eq!((v.codec.clone(), vi.width, vi.height), (Codec::Mjpeg, 1920, 1080));
    assert_eq!(vi.frame_rate.map(|r| (r.num, r.den)), Some((30000, 1001)), "29.97 fps exactly");
    assert_eq!(v.samples, Some(90));
    let a = info.first(TrackKind::Audio).unwrap().audio.as_ref().unwrap();
    assert_eq!((a.rate, a.channels), (48000, 2));
    assert_eq!(info.metadata.title.as_deref(), Some("Title"));
    assert!(info.warnings.is_empty(), "{:?}", info.warnings);
}

#[test]
fn the_default_track_of_a_kind_is_the_first_enabled_one_and_all_of_a_kind_are_listed_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let a = |id| Trk::audio(id, 48000, aac_entry(48000, 2), vec![Smp::new(1024); 4]);
    let mp4 = Mp4::new(vec![a(1).disabled().named("Old"), a(2).named("Main"), a(3).named("Extra")]);
    let info = probe(&write(dir.path(), "m.mp4", &mp4.build())).unwrap();
    assert_eq!(info.first(TrackKind::Audio).unwrap().title.as_deref(), Some("Main"));
    let all: Vec<_> = info.of_kind(TrackKind::Audio).map(|t| t.title.clone().unwrap()).collect();
    assert_eq!(all, ["Old", "Main", "Extra"]);
    assert!(info.first(TrackKind::Video).is_none());
}

#[test]
fn what_cannot_be_probed_says_why() {
    let dir = tempfile::tempdir().unwrap();
    let missing = probe(&dir.path().join("nothing.mp4"));
    assert!(matches!(missing, Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound));
    let text = probe(&write(dir.path(), "a.mp4", b"this is not a movie, whatever its name says"));
    assert!(matches!(text, Err(Error::Unsupported(Format::Unknown))));
    let avi = probe(&write(dir.path(), "a.avi", &[b"RIFF\x24\0\0\0AVI ", &[0u8; 60][..]].concat()));
    assert!(matches!(&avi, Err(Error::Unsupported(Format::Avi))), "{avi:?}");
    // an MP4 whose index was never written
    let unfinished = probe(&write(dir.path(), "u.mp4", &[ftyp(b"isom"), bx(b"mdat", &[0; 100])].concat()));
    assert!(matches!(unfinished, Err(Error::Invalid(m)) if m.contains("moov")));
}

/// A source that counts the bytes read through it.
struct Counting {
    inner: std::io::Cursor<Vec<u8>>,
    read: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl std::io::Read for Counting {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read.fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
        Ok(n)
    }
}

impl std::io::Seek for Counting {
    fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(to)
    }
}

impl lightair_media::Source for Counting {
    fn len(&self) -> Option<u64> {
        Some(self.inner.get_ref().len() as u64)
    }
}

#[test]
fn opening_a_movie_reads_its_index_and_not_its_media() {
    // 50 pictures of 100 kB each after the index
    let samples = (0..50).map(|_| Smp::new(100).size(100_000)).collect();
    let mp4 = Mp4::new(vec![Trk::video(1, 1000, video_entry(b"jpeg", 64, 48, 24, &[]), samples)]);
    let bytes = mp4.build();
    assert!(bytes.len() > 5_000_000);
    let read = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let src = Counting { inner: std::io::Cursor::new(bytes), read: read.clone() };
    let d = lightair_media::demux::open_source(Box::new(src)).unwrap();
    assert_eq!(d.tracks()[0].samples, Some(50), "the pictures are counted from the tables");
    assert_eq!(d.duration_ns(), Some(5_000_000_000));
    let n = read.load(std::sync::atomic::Ordering::Relaxed);
    assert!(n < 64 << 10, "{n} bytes read to open a 5 MB file");
}

//! Telling what a file is by its content, never its extension.

use std::io::Cursor;

use lightair_media::Error;
use lightair_media::demux::open_source;
use lightair_media::sniff::{Format, sniff, sniff_file, sniff_source};

use crate::support::audio::{id3_tag, mp3_frame};
use crate::support::ebml::{Cluster, Mkv, track, video_settings};
use crate::support::mp4::ftyp;
use crate::support::ts::{Mux, adts, h264};

fn ebml(doctype: &str) -> Vec<u8> {
    let mut mkv = Mkv::new(vec![track(1, 1, "V_VP8", &[video_settings(8, 8, &[])])], Vec::<Cluster>::new());
    mkv.doctype = doctype.into();
    mkv.build()
}

fn riff(kind: &[u8; 4]) -> Vec<u8> {
    let mut v = b"RIFF".to_vec();
    v.extend_from_slice(&[0x24, 0, 0, 0]);
    v.extend_from_slice(kind);
    v.resize(64, 0);
    v
}

fn padded(head: &[u8]) -> Vec<u8> {
    let mut v = head.to_vec();
    v.resize(v.len().max(64), 0);
    v
}

fn ts() -> Vec<u8> {
    let mut mux = Mux::new();
    mux.psi(&[h264(0x101)]);
    mux.out
}

fn mp3() -> Vec<u8> {
    [mp3_frame(&[]), mp3_frame(&[]), mp3_frame(&[])].concat()
}

#[test]
fn every_format_is_recognised_by_its_content() {
    let ftyp_with = |major: &[u8; 4], compat: &[&[u8; 4]]| {
        let mut b = major.to_vec();
        b.extend_from_slice(&[0, 0, 0, 0]);
        for c in compat {
            b.extend_from_slice(*c);
        }
        let mut v = ((b.len() + 8) as u32).to_be_bytes().to_vec();
        v.extend_from_slice(b"ftyp");
        v.extend(b);
        v.resize(v.len() + 32, 0);
        v
    };
    let mut bmp = b"BM".to_vec();
    bmp.resize(14, 0);
    bmp.extend_from_slice(&[40, 0, 0, 0]);
    let cases: Vec<(&str, Vec<u8>, Format)> = vec![
        ("MP4", ftyp(b"isom"), Format::Mp4),
        ("3GP is MP4 family", ftyp(b"3gp4"), Format::Mp4),
        ("QuickTime brand", ftyp(b"qt  "), Format::Mov),
        ("QuickTime without ftyp", padded(&[0, 0, 0, 20, b'm', b'o', b'o', b'v']), Format::Mov),
        ("HEIC", ftyp_with(b"heic", &[]), Format::Heic),
        ("AVIF", ftyp_with(b"avif", &[]), Format::Avif),
        ("generic image brand with an AVIF compatible one", ftyp_with(b"mif1", &[b"avif"]), Format::Avif),
        ("generic image brand otherwise HEIC", ftyp_with(b"mif1", &[b"heic"]), Format::Heic),
        ("Matroska", ebml("matroska"), Format::Matroska),
        ("WebM", ebml("webm"), Format::WebM),
        ("Ogg", padded(b"OggS"), Format::Ogg),
        ("WAV", riff(b"WAVE"), Format::Wav),
        ("RF64", [&b"RF64"[..], &[0xFF; 4], b"WAVE"].concat(), Format::Wav),
        ("WebP", riff(b"WEBP"), Format::WebP),
        ("AIFF", padded(b"FORM\0\0\0\x24AIFF"), Format::Aiff),
        ("AIFF-C", padded(b"FORM\0\0\0\x24AIFC"), Format::Aiff),
        ("CAF", padded(b"caff\0\x01"), Format::Caf),
        ("FLAC", padded(b"fLaC"), Format::Flac),
        ("PNG", padded(b"\x89PNG\r\n\x1a\n"), Format::Png),
        ("JPEG", padded(&[0xFF, 0xD8, 0xFF, 0xE0]), Format::Jpeg),
        ("GIF89a", padded(b"GIF89a"), Format::Gif),
        ("GIF87a", padded(b"GIF87a"), Format::Gif),
        ("TIFF little-endian", padded(b"II*\0"), Format::Tiff),
        ("TIFF big-endian", padded(b"MM\0*"), Format::Tiff),
        ("BMP", padded(&bmp), Format::Bmp),
        ("MPEG transport stream", ts(), Format::MpegTs),
        ("ADTS AAC", [adts(4, &[1; 30]), adts(4, &[2; 30])].concat(), Format::Adts),
        ("MP3", mp3(), Format::Mp3),
        ("MP3 behind a small tag", [id3_tag(300), mp3()].concat(), Format::Mp3),
        // formats Lightair recognises and doesn't read, so its message can name them
        ("AVI", riff(b"AVI "), Format::Avi),
        (
            "Windows Media",
            padded(&[0x30, 0x26, 0xB2, 0x75, 0x8E, 0x66, 0xCF, 0x11, 0xA6, 0xD9, 0x00, 0xAA, 0x00, 0x62, 0xCE, 0x6C]),
            Format::Asf,
        ),
        ("Flash video", padded(b"FLV\x01\x05"), Format::Flv),
        ("MPEG program stream", padded(&[0, 0, 1, 0xBA, 0x44]), Format::MpegPs),
    ];
    for (what, bytes, want) in cases {
        assert_eq!(sniff(&bytes), want, "{what}");
    }
}

#[test]
fn what_is_not_media_is_unknown() {
    assert_eq!(sniff(b""), Format::Unknown);
    assert_eq!(sniff(b"just some text, not a movie\n"), Format::Unknown);
    assert_eq!(sniff(&[0x47]), Format::Unknown, "one sync byte is no transport stream");
    assert_eq!(sniff(&[0x47; 10]), Format::Unknown);
    assert_eq!(sniff(&[0xFF; 100]), Format::Unknown, "a run of ones isn't MPEG audio");
}

#[test]
fn a_tag_longer_than_the_sniffed_start_is_looked_past_to_the_audio_behind_it() {
    let long = id3_tag(9000);
    let mp3_file = [long.clone(), mp3()].concat();
    let flac_file = [long.clone(), b"fLaC".to_vec(), vec![0; 40]].concat();
    let aac_file = [long.clone(), adts(4, &[1; 30]), adts(4, &[2; 30])].concat();
    assert_eq!(sniff_source(&mut Cursor::new(mp3_file.clone())).unwrap(), Format::Mp3);
    assert_eq!(sniff_source(&mut Cursor::new(flac_file)).unwrap(), Format::Flac);
    assert_eq!(sniff_source(&mut Cursor::new(aac_file)).unwrap(), Format::Adts);
    // the first 4096 bytes alone are all tag: taken to lead an MP3, the commonest
    assert_eq!(sniff(&mp3_file[..4096]), Format::Mp3);
}

#[test]
fn the_extension_never_decides() {
    let dir = tempfile::tempdir().unwrap();
    let png = padded(b"\x89PNG\r\n\x1a\n");
    let write = |name: &str, bytes: &[u8]| {
        let p = dir.path().join(name);
        std::fs::write(&p, bytes).unwrap();
        p
    };
    assert_eq!(sniff_file(&write("clip.mp4", &png)).unwrap(), Format::Png);
    assert_eq!(sniff_file(&write("picture.png", &ebml("webm"))).unwrap(), Format::WebM);
    assert_eq!(sniff_file(&write("noextension", &ftyp(b"isom"))).unwrap(), Format::Mp4);
    assert_eq!(sniff_file(&write("notes.mov", b"hello there, this is text")).unwrap(), Format::Unknown);
}

#[test]
fn a_format_it_recognises_and_cannot_read_is_named_in_the_error() {
    let cases = [
        (riff(b"AVI "), Format::Avi, "AVI"),
        (
            padded(&[0x30, 0x26, 0xB2, 0x75, 0x8E, 0x66, 0xCF, 0x11, 0xA6, 0xD9, 0x00, 0xAA, 0x00, 0x62, 0xCE, 0x6C]),
            Format::Asf,
            "Windows Media",
        ),
        (padded(b"FLV\x01\x05"), Format::Flv, "Flash video"),
        (padded(&[0, 0, 1, 0xBA, 0x44]), Format::MpegPs, "MPEG program stream"),
        (padded(b"nothing known here"), Format::Unknown, "unknown"),
    ];
    for (bytes, format, word) in cases {
        let Err(e) = open_source(Box::new(Cursor::new(bytes))) else { panic!("{format:?} opened") };
        assert!(matches!(e, Error::Unsupported(f) if f == format), "{e:?}");
        assert!(e.to_string().contains(word), "the message says what it is: {e}");
    }
}

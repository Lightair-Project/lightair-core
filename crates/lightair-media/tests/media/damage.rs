//! Files damaged in every way a disk, a network or a crash does it: whatever the demuxers make
//! of them, they end, and they don't panic.

use std::io::Cursor;

use crate::support::audio::{lame_tag_frame, mp3_frame, wav};
use crate::support::bits::{H264Sps, h264_pps};
use crate::support::ebml::{Blk, Cluster, Mkv, track, video_settings};
use crate::support::mp4::*;
use crate::support::ogg::opus_file;
use crate::support::ts::{Mux, VIDEO_PID, access_unit, h264, pes};

fn mp4() -> Vec<u8> {
    let entry = video_entry(b"jpeg", 64, 48, 24, &[]);
    let v = Trk::video(1, 1000, entry, (0..12).map(|i| Smp::new(100).cts((i % 3) * 100 - 100)).collect());
    let a = Trk::audio(2, 44100, aac_entry(44100, 2), vec![Smp::new(1024); 10]);
    Mp4::new(vec![v, a]).build()
}

fn fragmented() -> Vec<u8> {
    let t = Trk::video(1, 1000, video_entry(b"jpeg", 64, 48, 24, &[]), vec![]);
    let f = Fragmented::new(vec![t], (0..4).map(|k| vec![(1u32, vec![Smp::new(100); 4], k * 400)]).collect());
    f.build()
}

fn mkv() -> Vec<u8> {
    let clusters = (0..3u64)
        .map(|c| Cluster {
            time: c * 1000,
            blocks: (0..5).map(|i| Blk::new(1, (i * 200) as i16, i == 0, &[i as u8; 9])).collect(),
        })
        .collect();
    Mkv::new(vec![track(1, 1, "V_VP9", &[video_settings(64, 48, &[])])], clusters).cues(&[1]).duration(3000.0).build()
}

fn ts() -> Vec<u8> {
    let (sps, pps) = (H264Sps::high_1080p().nal(), h264_pps());
    let mut mux = Mux::new();
    mux.psi(&[h264(VIDEO_PID)]);
    for i in 0..20u64 {
        let au = access_unit(i % 5 == 0, &sps, &pps, i as u8);
        mux.pes(VIDEO_PID, &pes(0xE0, 90_000 + i * 3600, Some(90_000 + i * 3600), &au));
    }
    mux.out
}

fn mp3() -> Vec<u8> {
    let mut b = lame_tag_frame(20, 576, 500);
    for i in 0..20u8 {
        b.extend(mp3_frame(&[i]));
    }
    b
}

/// What happens to `bytes` opened, read to the end and sought: nothing may panic or hang.
fn survive(bytes: Vec<u8>) {
    let Ok(mut d) = lightair_media::demux::open_source(Box::new(Cursor::new(bytes))) else { return };
    let mut n = 0;
    while let Ok(Some(_)) = d.read() {
        n += 1;
        assert!(n < 100_000, "a small file can't hold this many packets");
    }
    for k in 0..d.tracks().len().min(2) {
        let _ = d.seek(k, 150, lightair_media::SeekMode::SyncBefore);
        let _ = d.read();
        let _ = d.seek(k, 1_000_000_000_000, lightair_media::SeekMode::SyncAfter);
        let _ = d.read();
    }
    let _ = (d.duration_ns(), d.metadata(), d.warnings(), d.tracks().len());
}

#[test]
fn damaged_files_of_every_format_end_without_panicking() {
    let files: Vec<(&str, Vec<u8>)> = vec![
        ("mp4", mp4()),
        ("fragmented mp4", fragmented()),
        ("matroska", mkv()),
        ("ogg", opus_file(312, 30, 5, None)),
        ("transport stream", ts()),
        ("wav", wav(16, 2, 44100, &[7u8; 4000])),
        ("mp3", mp3()),
    ];
    let mut x = 0x9E37_79B9u32;
    let mut rnd = move || {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        x
    };
    for (name, bytes) in files {
        survive(bytes.clone());
        // cut at many places
        for k in 0..60 {
            let at = (bytes.len() as u64 * k / 60) as usize;
            survive(bytes[..at].to_vec());
        }
        // single bytes and short runs overwritten, sizes and counts being the likeliest to hurt
        for _ in 0..400 {
            let mut b = bytes.clone();
            let at = rnd() as usize % b.len();
            let run = 1 + rnd() as usize % 4;
            for i in at..(at + run).min(b.len()) {
                b[i] = match rnd() % 3 {
                    0 => 0xFF,
                    1 => 0x00,
                    _ => rnd() as u8,
                };
            }
            survive(b);
        }
        // a stretch cut out of the middle
        for _ in 0..20 {
            let mut b = bytes.clone();
            let at = rnd() as usize % b.len();
            let n = (rnd() as usize % 300).min(b.len() - at);
            b.drain(at..at + n);
            survive(b);
        }
        eprintln!("{name}: survived");
    }
}

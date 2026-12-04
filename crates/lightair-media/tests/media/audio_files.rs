//! Sound files: WAV, RF64, AIFF, MP3 with its gapless numbers, FLAC, ADTS.

use lightair_media::packet::{Codec, Packet};
use lightair_media::{Format, SeekMode};

use crate::support::audio::*;
use crate::support::ts::adts;
use crate::support::{open, read_all};

/// 16-bit stereo ramp: frame `n` is (n, -n) as little-endian samples.
fn ramp(frames: usize) -> Vec<u8> {
    (0..frames).flat_map(|n| [n as i16, -(n as i16)]).flat_map(i16::to_le_bytes).collect()
}

fn joined(packets: &[Packet]) -> Vec<u8> {
    packets.iter().flat_map(|p| p.data.iter().copied()).collect()
}

#[test]
fn a_wav_file_gives_its_samples_back_exactly_from_time_zero() {
    let data = ramp(30_000);
    let mut d = open(wav(16, 2, 44100, &data));
    assert_eq!(d.format(), Format::Wav);
    let t = d.tracks()[0].clone();
    assert!(matches!(&t.codec, Codec::Pcm(p) if p.bits == 16 && !p.big_endian && !p.float));
    assert_eq!((t.audio.as_ref().unwrap().rate, t.audio.as_ref().unwrap().channels), (44100, 2));
    assert_eq!(t.duration, Some(30_000));
    let packets = read_all(&mut *d);
    assert_eq!(packets[0].pts, 0);
    assert_eq!(joined(&packets), data, "not a sample changed, none left out");
    let mut next = 0;
    for p in &packets {
        assert_eq!(p.pts, next, "times are the frames before");
        next += (p.data.len() / 4) as i64;
    }
}

#[test]
fn seeking_in_a_wav_lands_on_the_exact_sample_asked_for() {
    let data = ramp(30_000);
    let mut d = open(wav(16, 2, 44100, &data));
    let at = d.seek(0, 12_345, SeekMode::SyncBefore).unwrap();
    let p = d.read().unwrap().unwrap();
    assert_eq!(p.pts, at);
    assert!(at <= 12_345 && 12_345 - at < 4096, "landed at {at}");
    let off = at as usize * 4;
    assert_eq!(&p.data[..8], &data[off..off + 8], "the packet holds the frames at its time");
}

#[test]
fn a_wav_cut_inside_its_last_frame_still_gives_every_whole_frame_before_it() {
    let data = ramp(1000);
    let mut bytes = wav(16, 2, 44100, &data);
    bytes.truncate(bytes.len() - 2);
    let mut d = open(bytes);
    let got = joined(&read_all(&mut *d));
    assert!(got.starts_with(&data[..999 * 4]), "the frames before the cut are all there");
}

#[test]
#[ignore = "bug: a WAV whose data chunk runs past the end of the file (cut one frame or more short) ends with Err(UnexpectedEof) after its last whole packet instead of Ok(None)"]
fn a_wav_whose_data_runs_past_the_end_of_the_file_ends_cleanly() {
    let data = ramp(1000);
    let mut bytes = wav(16, 2, 44100, &data);
    bytes.truncate(bytes.len() - 4 * 100);
    let mut d = open(bytes);
    let mut got = Vec::new();
    loop {
        match d.read() {
            Ok(Some(p)) => got.extend_from_slice(&p.data),
            Ok(None) => break,
            Err(e) => panic!("the end of a cut file is an error after {} bytes: {e}", got.len()),
        }
    }
    assert_eq!(got, data[..900 * 4]);
}

#[test]
fn an_rf64_file_with_sizes_in_ds64_reads_whole() {
    let data = ramp(10_000);
    let mut d = open(rf64(16, 2, 48000, &data));
    assert_eq!(d.format(), Format::Wav);
    assert_eq!(d.tracks()[0].duration, Some(10_000));
    let packets = read_all(&mut *d);
    assert_eq!(joined(&packets), data);
    assert_eq!(d.seek(0, 5000, SeekMode::SyncBefore).unwrap(), 5000, "RF64 seeks to the exact frame");
    assert_eq!(&d.read().unwrap().unwrap().data[..4], &data[5000 * 4..5000 * 4 + 4]);
}

#[test]
fn aiff_is_big_endian_pcm_with_its_rate_read_from_the_extended_float() {
    let be: Vec<u8> = ramp(2000).chunks(2).flat_map(|c| [c[1], c[0]]).collect();
    let mut d = open(aiff16(2, 44100, &be));
    assert_eq!(d.format(), Format::Aiff);
    let t = d.tracks()[0].clone();
    assert!(matches!(&t.codec, Codec::Pcm(p) if p.bits == 16 && p.big_endian), "{:?}", t.codec);
    assert_eq!(t.audio.as_ref().unwrap().rate, 44100);
    assert_eq!(joined(&read_all(&mut *d)), be);
}

#[test]
fn an_mp3_with_a_lame_tag_starts_before_zero_by_the_encoder_delay_and_ends_before_the_padding() {
    // 100 frames of 1152 samples after the tag frame; 576 samples of delay, 1000 of padding
    let mut bytes = lame_tag_frame(100, 576, 1000);
    for i in 0..100u8 {
        bytes.extend(mp3_frame(&[i]));
    }
    let mut d = open(bytes);
    assert_eq!(d.format(), Format::Mp3);
    let t = d.tracks()[0].clone();
    assert_eq!(t.codec, Codec::Mp3);
    let a = t.audio.clone().unwrap();
    assert_eq!((a.rate, a.channels, a.frame_samples), (44100, 2, 1152));
    // the encoder's 576 plus the 529 samples every decoder's filters delay the start by
    assert_eq!(a.priming, 576 + 529);
    assert_eq!(t.duration, Some(100 * 1152 - 576 - 1000), "the sound is what the frames hold less delay and padding");
    let packets = read_all(&mut *d);
    assert_eq!(packets.len(), 100, "the tag frame isn't sound");
    assert_eq!(packets[0].pts, -(a.priming as i64), "the priming is before time zero");
    assert_eq!(packets[1].pts - packets[0].pts, 1152);
    assert_eq!(packets[3].data[36], 3);
}

#[test]
fn seeking_in_an_mp3_labels_every_packet_after_it_at_its_true_time() {
    let mut bytes = lame_tag_frame(100, 576, 1000);
    for i in 0..100u8 {
        bytes.extend(mp3_frame(&[i]));
    }
    let mut d = open(bytes.clone());
    let all = read_all(&mut *d);
    let ts = all[60].pts + 500;
    let at = d.seek(0, ts, SeekMode::SyncBefore).unwrap();
    let after = read_all(&mut *d);
    assert_eq!(after[0].pts, at);
    assert!(at <= ts - 1152, "starts a frame early for the filter's memory: {at} for {ts}");
    for p in &after {
        let same = all.iter().find(|q| q.data == p.data).expect("a packet of the file");
        assert_eq!(p.pts, same.pts, "a packet after a seek has the time it has without one");
    }
}

#[test]
fn an_adts_file_gives_raw_aac_frames_and_the_audio_specific_config() {
    let bytes: Vec<u8> = (0..40u8).flat_map(|i| adts(4, &[i; 50])).collect();
    let mut d = open(bytes);
    assert_eq!(d.format(), Format::Adts);
    let t = d.tracks()[0].clone();
    assert_eq!(t.codec, Codec::Aac);
    assert_eq!(&t.config[..], &lightair_encode::audio_config::aac_specific_config(44100, 2)[..]);
    let packets = read_all(&mut *d);
    assert_eq!(packets.len(), 40);
    assert_eq!(&packets[7].data[..], &[7u8; 50][..], "the 7-byte header is off");
    assert_eq!(packets[7].pts, 7 * 1024);
}

/// A FLAC file of `frames` stereo frames made with Lightair's own writer, 4096-sample blocks.
fn flac_file(dir: &std::path::Path, frames: usize) -> std::path::PathBuf {
    let path = dir.join("tone.flac");
    let mut w = lightair_encode::stills::flac::FlacWriter::create(&path, 44100, 2, 16, 4096).unwrap();
    let samples: Vec<f32> = (0..frames * 2).map(|i| ((i % 2000) as f32 - 1000.0) / 1000.0 * 0.5).collect();
    w.write_f32(&samples).unwrap();
    w.finish().unwrap();
    path
}

#[test]
fn flac_is_read_with_its_rate_depth_and_length() {
    let dir = tempfile::tempdir().unwrap();
    let mut d = lightair_media::demux::open(&flac_file(dir.path(), 4096 * 3)).unwrap();
    assert_eq!(d.format(), Format::Flac);
    let t = d.tracks()[0].clone();
    assert_eq!(t.codec, Codec::Flac);
    let a = t.audio.clone().unwrap();
    assert_eq!((a.rate, a.channels, a.bits), (44100, 2, 16));
    assert_eq!(t.duration, Some(4096 * 3));
    let packets = read_all(&mut *d);
    assert_eq!(packets.iter().map(|p| p.pts).collect::<Vec<_>>(), [0, 4096, 8192]);
    assert_eq!(packets.iter().map(|p| p.duration).sum::<i64>(), 4096 * 3);
}

#[test]
#[ignore = "bug: a FLAC file written by lightair-encode's FlacWriter whose last frame is shorter than the block (any length that isn't a multiple of 4096) fails to open with 'unexpected end of file': the writer's STREAMINFO has the short frame as its minimum block size, which the reader takes to mean variable-size blocks"]
fn a_flac_file_with_a_short_last_frame_opens() {
    let dir = tempfile::tempdir().unwrap();
    let mut d = lightair_media::demux::open(&flac_file(dir.path(), 20_000)).unwrap();
    assert_eq!(d.tracks()[0].duration, Some(20_000));
    assert_eq!(read_all(&mut *d).len(), 5);
}

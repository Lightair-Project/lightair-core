//! The software audio decoders: PCM in every layout exactly, FLAC bit for bit, Opus as sound.

use bytes::Bytes;
use lightair_encode::stills::flac::FlacEncoder;
use lightair_media::decode::{AudioFrame, audio_decoder};
use lightair_media::packet::{AudioInfo, PcmFormat, TrackKind};
use lightair_media::{Codec, Packet, Timebase, Track};

fn track(codec: Codec, rate: u32, channels: u16, bits: u16, config: Vec<u8>) -> Track {
    Track {
        index: 0,
        id: 1,
        kind: TrackKind::Audio,
        codec,
        config: Bytes::from(config),
        alpha_config: None,
        timebase: Timebase::per_second(rate),
        duration: None,
        samples: None,
        video: None,
        audio: Some(AudioInfo { rate, channels, bits, frame_samples: 0, priming: 0 }),
        language: None,
        title: None,
        default: true,
    }
}

fn packet(pts: i64, duration: i64, data: Vec<u8>) -> Packet {
    Packet { track: 0, pts, dts: pts, duration, keyframe: true, data: Bytes::from(data), alpha: None }
}

fn decode(t: &Track, packets: &[Packet]) -> Vec<AudioFrame> {
    let mut d = audio_decoder(t).expect("a decoder");
    let mut out = Vec::new();
    for p in packets {
        d.send(p).unwrap();
        while let Some(f) = d.receive().unwrap() {
            out.push(f);
        }
    }
    d.flush().unwrap();
    while let Some(f) = d.receive().unwrap() {
        out.push(f);
    }
    out
}

fn samples(frames: &[AudioFrame]) -> Vec<f32> {
    frames.iter().flat_map(|f| f.samples.iter().copied()).collect()
}

#[test]
fn pcm_in_every_layout_decodes_to_exactly_the_same_numbers() {
    let pcm = |bits, float, big_endian, signed| Codec::Pcm(PcmFormat { bits, float, big_endian, signed });
    let ints16 = [0i16, 1, -1, 32767, -32768, 12345];
    let want16: Vec<f32> = ints16.iter().map(|&v| v as f32 / 32768.0).collect();
    let ints24 = [0i32, 1, -1, 8_388_607, -8_388_608, 1_000_000];
    let want24: Vec<f32> = ints24.iter().map(|&v| v as f32 / 8_388_608.0).collect();
    let floats = [0.0f32, 0.25, -0.5, 1.0, -1.0, 0.1];
    type Case = (&'static str, Codec, u16, Vec<u8>, Vec<f32>);
    let cases: Vec<Case> = vec![
        (
            "16 little",
            pcm(16, false, false, true),
            16,
            ints16.iter().flat_map(|v| v.to_le_bytes()).collect(),
            want16.clone(),
        ),
        ("16 big", pcm(16, false, true, true), 16, ints16.iter().flat_map(|v| v.to_be_bytes()).collect(), want16),
        (
            "24 little",
            pcm(24, false, false, true),
            24,
            ints24.iter().flat_map(|v| v.to_le_bytes()[..3].to_vec()).collect(),
            want24.clone(),
        ),
        (
            "24 big",
            pcm(24, false, true, true),
            24,
            ints24.iter().flat_map(|v| v.to_be_bytes()[1..].to_vec()).collect(),
            want24,
        ),
        (
            "32 integer",
            pcm(32, false, false, true),
            32,
            [0i32, 1 << 30, -(1 << 30), i32::MIN, 1 << 29, -1].iter().flat_map(|v| v.to_le_bytes()).collect(),
            vec![0.0, 0.5, -0.5, -1.0, 0.25, -1.0 / 2_147_483_648.0],
        ),
        (
            "float little",
            pcm(32, true, false, true),
            32,
            floats.iter().flat_map(|v| v.to_le_bytes()).collect(),
            floats.to_vec(),
        ),
        (
            "float big",
            pcm(32, true, true, true),
            32,
            floats.iter().flat_map(|v| v.to_be_bytes()).collect(),
            floats.to_vec(),
        ),
        (
            "double",
            pcm(64, true, false, true),
            64,
            floats.iter().flat_map(|v| (*v as f64).to_le_bytes()).collect(),
            floats.to_vec(),
        ),
        (
            "8 unsigned",
            pcm(8, false, false, false),
            8,
            vec![128, 0, 255, 192, 64, 128],
            vec![0.0, -1.0, 127.0 / 128.0, 0.5, -0.5, 0.0],
        ),
        (
            "8 signed",
            pcm(8, false, false, true),
            8,
            vec![0, 128, 127, 64, 192, 1],
            vec![0.0, -1.0, 127.0 / 128.0, 0.5, -0.5, 1.0 / 128.0],
        ),
    ];
    for (what, codec, bits, bytes, want) in cases {
        let t = track(codec, 48000, 2, bits, vec![]);
        let got = samples(&decode(&t, &[packet(0, 3, bytes)]));
        assert_eq!(got, want, "{what}");
    }
}

#[test]
fn decoded_sound_is_timed_from_the_first_packet_and_follows_on_until_a_reset() {
    let t =
        track(Codec::Pcm(PcmFormat { bits: 16, float: false, big_endian: false, signed: true }), 48000, 2, 16, vec![]);
    let mut d = audio_decoder(&t).unwrap();
    let four_frames = vec![0u8; 16];
    d.send(&packet(-2112, 4, four_frames.clone())).unwrap();
    d.send(&packet(-2108, 4, four_frames.clone())).unwrap();
    let a = d.receive().unwrap().unwrap();
    let b = d.receive().unwrap().unwrap();
    assert_eq!((a.pts, b.pts, a.frames(), a.rate, a.channels), (-2112, -2108, 4, 48000, 2));
    d.reset().unwrap();
    d.send(&packet(96_000, 4, four_frames)).unwrap();
    assert_eq!(d.receive().unwrap().unwrap().pts, 96_000, "after a seek the next packet says where the sound is");
}

/// A deterministic noisy waveform the encoder has to predict: a slow wave plus pseudo-random bits.
fn signal(frames: usize, channels: usize) -> Vec<i32> {
    let mut x = 0x1234_5678u32;
    (0..frames * channels)
        .map(|i| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            let wave = ((i / channels) as f32 * 0.05).sin() * 12000.0;
            (wave as i32 + (x % 512) as i32 - 256).clamp(-32768, 32767)
        })
        .collect()
}

#[test]
fn flac_decodes_to_exactly_the_samples_that_were_encoded() {
    for channels in [1usize, 2] {
        let pcm = signal(4096 * 3 + 1000, channels);
        let mut enc = FlacEncoder::new(44100, channels as u32, 16, 4096).unwrap();
        let mut frames = enc.push_i32(&pcm).unwrap();
        frames.extend(enc.finish().unwrap());
        let mut config = b"fLaC".to_vec();
        config.extend_from_slice(&[0x80, 0, 0, 34]);
        config.extend(enc.stream_info());
        let t = track(Codec::Flac, 44100, channels as u16, 16, config);
        let packets: Vec<Packet> =
            frames.iter().map(|f| packet(f.start_frame as i64, f.frames as i64, f.data.clone())).collect();
        let out = decode(&t, &packets);
        let got = samples(&out);
        let want: Vec<f32> = pcm.iter().map(|&v| v as f32 / 32768.0).collect();
        assert_eq!(got.len(), want.len(), "{channels} channel(s): every sample comes out");
        assert!(got == want, "{channels} channel(s): lossless means the same numbers back");
        assert_eq!(out[1].pts, 4096, "the second packet starts where the first ended");
    }
}

#[test]
fn a_damaged_flac_packet_is_dropped_and_the_next_one_still_decodes() {
    let pcm = signal(4096 * 3, 2);
    let mut enc = FlacEncoder::new(44100, 2, 16, 4096).unwrap();
    let frames = enc.push_i32(&pcm).unwrap();
    let mut config = b"fLaC".to_vec();
    config.extend_from_slice(&[0x80, 0, 0, 34]);
    config.extend(enc.stream_info());
    let t = track(Codec::Flac, 44100, 2, 16, config);
    let mut packets: Vec<Packet> =
        frames.iter().map(|f| packet(f.start_frame as i64, f.frames as i64, f.data.clone())).collect();
    packets[1].data = Bytes::from(vec![0xFF; 20]);
    let out = decode(&t, &packets);
    assert_eq!(out.len(), 2, "the damaged one is gone");
    assert_eq!(out[1].pts, 2 * 4096, "and the next says where it is itself");
    let tail: Vec<f32> = pcm[2 * 4096 * 2..].iter().map(|&v| v as f32 / 32768.0).collect();
    assert!(out[1].samples == tail);
}

/// 20 ms Opus packets of a 1 kHz sine at half scale, mono, 48 kHz.
fn opus_sine(packets: usize) -> Vec<Vec<u8>> {
    use unsafe_libopus::*;
    let mut err = 0;
    // SAFETY: plain calls on an encoder made and destroyed here; buffers are as large as the
    // calls are told.
    unsafe {
        let enc = opus_encoder_create(48000, 1, OPUS_APPLICATION_AUDIO, &mut err);
        assert!(!enc.is_null() && err == 0);
        let mut out = Vec::new();
        for k in 0..packets {
            let pcm: Vec<f32> = (0..960)
                .map(|i| (((k * 960 + i) as f32) * 2.0 * std::f32::consts::PI * 1000.0 / 48000.0).sin() * 0.5)
                .collect();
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
fn opus_decodes_to_the_sound_that_was_encoded_at_48_khz_one_packet_after_the_other() {
    let head = lightair_encode::audio_config::opus_head(1, 312, 48000);
    let t = track(Codec::Opus, 48000, 1, 0, head);
    let coded = opus_sine(50);
    let packets: Vec<Packet> =
        coded.into_iter().enumerate().map(|(i, d)| packet(i as i64 * 960 - 312, 960, d)).collect();
    let out = decode(&t, &packets);
    assert_eq!(out.len(), 50);
    assert!(out.iter().all(|f| f.rate == 48000 && f.channels == 1 && f.frames() == 960));
    assert_eq!(out[0].pts, -312, "the first packet's own time, pre-skip and all");
    assert_eq!(out[49].pts, -312 + 49 * 960, "each run follows the last");
    // the middle second-ish: a 1 kHz tone at half scale has an RMS of 0.354 and crosses zero
    // 2000 times a second
    let mid: Vec<f32> = out[10..40].iter().flat_map(|f| f.samples.iter().copied()).collect();
    let rms = (mid.iter().map(|s| s * s).sum::<f32>() / mid.len() as f32).sqrt();
    let crossings = mid.windows(2).filter(|w| (w[0] < 0.0) != (w[1] < 0.0)).count() as f32;
    let seconds = mid.len() as f32 / 48000.0;
    assert!((rms - 0.354).abs() < 0.04, "rms {rms}");
    assert!((crossings / seconds - 2000.0).abs() < 60.0, "{} crossings a second", crossings / seconds);
}

#[test]
fn opus_after_a_reset_decodes_a_packet_with_no_memory_of_the_ones_before() {
    let head = lightair_encode::audio_config::opus_head(1, 312, 48000);
    let t = track(Codec::Opus, 48000, 1, 0, head);
    let coded = opus_sine(30);
    let mut d = audio_decoder(&t).unwrap();
    for (i, c) in coded.iter().enumerate().take(10) {
        d.send(&packet(i as i64 * 960, 960, c.clone())).unwrap();
    }
    while d.receive().unwrap().is_some() {}
    d.reset().unwrap();
    d.send(&packet(500_000, 960, coded[25].clone())).unwrap();
    let f = d.receive().unwrap().unwrap();
    assert_eq!((f.pts, f.frames()), (500_000, 960));
    let fresh = {
        let mut d2 = audio_decoder(&t).unwrap();
        d2.send(&packet(500_000, 960, coded[25].clone())).unwrap();
        d2.receive().unwrap().unwrap()
    };
    assert!(f.samples == fresh.samples, "the state is rebuilt, so the output is the same as from a new decoder");
}

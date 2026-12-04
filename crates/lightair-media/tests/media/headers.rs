//! What codec configuration records say: picture size, bit depth, chroma, colour, reorder depth,
//! the sound's rate and channels, Opus's header from MP4's.

use lightair_encode::audio_config::{aac_specific_config, es_descriptor, flac_streaminfo, opus_dops, opus_head};
use lightair_encode::nal::{avc_config, hevc_config};
use lightair_media::Codec;
use lightair_media::headers::{self, aac, flac, opus};
use lightair_media::packet::Colour;

use crate::support::bits::*;

fn avcc(sps: &H264Sps) -> Vec<u8> {
    avc_config(&[sps.nal(), h264_pps()]).unwrap()
}

fn hdtv_vui() -> Vui {
    Vui { colour: Some((1, 1, 1)), timing: Some((1, 50)), reorder: Some(2), ..Vui::default() }
}

#[test]
fn an_avcc_says_size_depth_chroma_colour_rate_and_reorder_depth() {
    let sps = H264Sps { vui: Some(hdtv_vui()), ..H264Sps::high_1080p() };
    let p = headers::video_params(&Codec::H264, &avcc(&sps)).expect("params");
    assert_eq!(p.size, Some((1920, 1080)), "1088 coded rows, 8 cropped");
    assert_eq!((p.bit_depth, p.chroma_shift), (8, (1, 1)));
    assert_eq!(p.colour, Some(Colour { primaries: 1, transfer: 1, matrix: 1, full_range: false }));
    assert_eq!(p.frame_rate.map(|r| (r.num, r.den)), Some((25, 1)), "the VUI counts two ticks to a frame");
    assert_eq!(p.reorder_depth, Some(2));
    assert_eq!(p.nal_length_size, Some(4));
    assert_eq!(p.profile.as_deref(), Some("High"));
}

#[test]
fn ten_bit_422_h264_is_told_apart_from_8_bit_420() {
    let sps = H264Sps {
        profile: 122,
        chroma_format: 2,
        bit_depth: 10,
        crop_bottom: 0,
        height_mbs: 45,
        ..H264Sps::high_1080p()
    };
    let p = headers::video_params(&Codec::H264, &avcc(&sps)).unwrap();
    assert_eq!((p.bit_depth, p.chroma_shift), (10, (1, 0)));
    assert_eq!(p.size, Some((1920, 720)));
}

#[test]
fn a_vui_that_gives_only_the_range_still_gives_the_range_and_an_explicit_aspect_is_read() {
    let vui = Vui { full_range: true, aspect: Some((255, 32, 27)), ..Vui::default() };
    let sps = H264Sps { vui: Some(vui), ..H264Sps::high_1080p() };
    let p = headers::video_params(&Codec::H264, &avcc(&sps)).unwrap();
    assert_eq!((p.colour, p.full_range), (None, Some(true)));
    assert_eq!(p.sample_aspect.map(|r| (r.num, r.den)), Some((32, 27)));
}

#[test]
fn reorder_depth_is_zero_for_baseline_unknown_for_main_without_a_vui_and_the_vuis_when_given() {
    let depth = |profile, vui| {
        let sps = H264Sps { profile, vui, ..H264Sps::high_1080p() };
        headers::video_params(&Codec::H264, &avcc(&sps)).unwrap().reorder_depth
    };
    assert_eq!(depth(66, None), Some(0), "baseline has no B-frames");
    assert_eq!(depth(77, None), None, "main might: the demuxer then looks at the stream");
    assert_eq!(depth(77, Some(Vui { reorder: Some(1), ..Vui::default() })), Some(1));
}

#[test]
fn an_hvcc_says_hdr10_ten_bit_and_the_cropped_size() {
    let vui = Vui { colour: Some((9, 16, 9)), timing: Some((1001, 60000)), ..Vui::default() };
    let sps = hevc_main10_sps(vui, 2);
    let hvcc = hevc_config(&[hevc_vps(), sps, hevc_pps()]).unwrap();
    let p = headers::video_params(&Codec::Hevc, &hvcc).expect("params");
    assert_eq!(p.size, Some((1920, 1080)));
    assert_eq!((p.bit_depth, p.chroma_shift), (10, (1, 1)));
    let c = p.colour.expect("colour");
    assert_eq!((c.primaries, c.transfer, c.matrix), (9, 16, 9));
    assert!(c.is_hdr(), "PQ is HDR");
    assert_eq!(p.reorder_depth, Some(2));
    assert_eq!(p.frame_rate.map(|r| (r.num, r.den)), Some((60000, 1001)));
    assert_eq!(p.profile.as_deref(), Some("Main 10"));
}

#[test]
fn damaged_and_cut_records_give_nothing_and_never_panic() {
    let avc = avcc(&H264Sps { vui: Some(hdtv_vui()), ..H264Sps::high_1080p() });
    let hvc =
        hevc_config(&[hevc_vps(), hevc_main10_sps(Vui { colour: Some((9, 16, 9)), ..Vui::default() }, 2), hevc_pps()])
            .unwrap();
    let asc = aac_specific_config(44100, 2);
    for n in 0..avc.len() {
        let _ = headers::video_params(&Codec::H264, &avc[..n]);
    }
    for n in 0..hvc.len() {
        let _ = headers::video_params(&Codec::Hevc, &hvc[..n]);
    }
    for n in 0..asc.len() {
        let _ = headers::audio_params(&Codec::Aac, &asc[..n]);
    }
    // noise of every length, for every codec that has a record
    let mut x = 0x2545_F491u32;
    let mut noise = |n: usize| -> Vec<u8> {
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as u8
            })
            .collect()
    };
    let codecs = [
        Codec::H264,
        Codec::Hevc,
        Codec::Av1,
        Codec::Vp9,
        Codec::Aac,
        Codec::Opus,
        Codec::Flac,
        Codec::Alac,
        Codec::Ac3,
        Codec::Eac3,
    ];
    for codec in &codecs {
        for n in 0..80 {
            let mut data = noise(n);
            if n > 0 && matches!(codec, Codec::H264 | Codec::Hevc) {
                data[0] = 1; // a plausible first byte gets further in
            }
            let _ = headers::video_params(codec, &data);
            let _ = headers::audio_params(codec, &data);
        }
    }
    assert!(headers::video_params(&Codec::H264, &[]).is_none());
    assert!(headers::audio_params(&Codec::Aac, &[]).is_none());
}

fn asc_bits(f: impl FnOnce(&mut BitWriter)) -> Vec<u8> {
    let mut w = BitWriter::new();
    f(&mut w);
    // the bits padded to a byte, without a NAL's stop bit or escaping
    while !w.bit_len().is_multiple_of(8) {
        w.bit(false);
    }
    w.bytes_so_far()
}

#[test]
fn an_audio_specific_config_gives_rate_channels_frame_length_and_profile_for_lc_and_he_aac() {
    let lc = headers::audio_params(&Codec::Aac, &aac_specific_config(44100, 2)).unwrap();
    assert_eq!((lc.rate, lc.channels, lc.frame_samples), (44100, 2, 1024));
    assert_eq!(lc.profile.as_deref(), Some("AAC LC"));

    // HE-AAC: object type 5 (SBR) with core 24 kHz, extension 48 kHz, then LC and its flags
    let he = asc_bits(|w| {
        w.bits(5, 5).bits(6, 4).bits(2, 4).bits(3, 4).bits(2, 5).bits(0, 3);
    });
    let he = headers::audio_params(&Codec::Aac, &he).unwrap();
    assert_eq!((he.rate, he.channels, he.frame_samples), (48000, 2, 2048), "decoded at twice the core rate");
    assert_eq!(he.profile.as_deref(), Some("HE-AAC"));

    // HE-AAC v2: object type 29 (parametric stereo) from one coded channel makes two
    let v2 = asc_bits(|w| {
        w.bits(29, 5).bits(6, 4).bits(1, 4).bits(3, 4).bits(2, 5).bits(0, 3);
    });
    let v2 = headers::audio_params(&Codec::Aac, &v2).unwrap();
    assert_eq!((v2.rate, v2.channels), (48000, 2));
    assert_eq!(v2.profile.as_deref(), Some("HE-AAC v2"));
}

#[test]
fn an_esds_hands_back_the_audio_specific_config_the_writer_put_in() {
    let asc = aac_specific_config(48000, 2);
    let mut esds = vec![0, 0, 0, 0];
    esds.extend(es_descriptor(1, &asc, 192_000));
    let es = aac::parse_esds(&esds).expect("an esds");
    assert_eq!((es.object_type, es.avg_bitrate), (0x40, 192_000));
    assert_eq!(es.specific, asc);
}

#[test]
fn opus_head_made_from_mp4s_dops_has_the_fields_in_the_other_byte_order() {
    // stereo: what the MP4 writer makes from an OpusHead comes back as the same OpusHead
    let head = opus_head(2, 312, 44100);
    assert_eq!(opus::dops_to_opus_head(&opus_dops(&head)).unwrap(), head);

    // 5.1 with a channel mapping: version, 6 channels, pre-skip 312, 48 kHz, gain -256, family 1,
    // 4 streams (2 coupled), mapping
    let mut dops = vec![0, 6];
    dops.extend_from_slice(&312u16.to_be_bytes());
    dops.extend_from_slice(&48000u32.to_be_bytes());
    dops.extend_from_slice(&(-256i16).to_be_bytes());
    dops.extend_from_slice(&[1, 4, 2, 0, 4, 1, 2, 3, 5]);
    let h = opus::parse_opus_head(&opus::dops_to_opus_head(&dops).unwrap()).unwrap();
    assert_eq!((h.channels, h.pre_skip, h.input_rate, h.output_gain), (6, 312, 48000, -256));
    assert_eq!(h.mapping, Some((4, 2, vec![0, 4, 1, 2, 3, 5])));
}

#[test]
fn a_dfla_box_yields_the_flac_stream_header_with_its_streaminfo() {
    let info = flac_streaminfo(48000, 2, 24, 4096, 123_456);
    let mut dfla = vec![0, 0, 0, 0, 0x80, 0, 0, 34];
    dfla.extend_from_slice(&info);
    let header = flac::dfla_to_flac_header(&dfla).unwrap();
    assert_eq!(&header[..4], b"fLaC");
    let s = flac::find_streaminfo(&header).unwrap();
    assert_eq!((s.rate, s.channels, s.bits, s.total_samples), (48000, 2, 24, 123_456));
    assert_eq!((s.min_block, s.max_block), (4096, 4096));
    assert!(flac::dfla_to_flac_header(&[0, 0, 0, 0, 0x80, 0, 0, 34, 1, 2, 3]).is_none(), "a cut STREAMINFO is nothing");
}

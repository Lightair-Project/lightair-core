//! Every codec-configuration and parameter-set parser, each fed the same bytes.

#![no_main]

use libfuzzer_sys::fuzz_target;
use lightair_media::Codec;
use lightair_media::headers::{aac, ac3, alac, av1, flac, h264, hevc, opus, video_params, audio_params, vp9};

fuzz_target!(|data: &[u8]| {
    let _ = h264::parse_avcc(data);
    let _ = h264::parse_sps(data);
    let _ = hevc::parse_hvcc(data);
    let _ = hevc::parse_lhvc(data);
    let _ = hevc::parse_sps(data);
    let _ = vp9::parse_vpcc(data);
    let _ = av1::parse_av1c(data);
    let _ = av1::find_sequence_header(data);
    let _ = av1::parse_sequence_header(data);
    let _ = aac::parse_asc(data);
    let _ = aac::parse_esds(data);
    let _ = opus::parse_dops(data);
    let _ = opus::parse_opus_head(data);
    let _ = opus::dops_to_opus_head(data);
    let _ = ac3::parse_dac3(data);
    let _ = ac3::parse_dec3(data);
    let _ = alac::parse_alac(data);
    let _ = flac::parse_streaminfo(data);
    let _ = flac::find_streaminfo(data);
    let _ = flac::dfla_to_flac_header(data);
    for c in [Codec::H264, Codec::Hevc, Codec::Av1, Codec::Vp9] {
        let _ = video_params(&c, data);
    }
    for c in [Codec::Aac, Codec::Opus, Codec::Flac, Codec::Alac, Codec::Ac3, Codec::Eac3] {
        let _ = audio_params(&c, data);
    }
});

//! NVIDIA's hardware encoder driven through its own interface (NVENC API 13.0, the Video Codec
//! SDK's `nvEncodeAPI.h`, MIT): H.264, HEVC (Main, Main 10) and AV1 where the GPU has them,
//! from the session's Direct3D 11 textures registered once and mapped per picture, with the
//! rate control, look-ahead, adaptive quantisation, B-frame hierarchy, multipass and colour
//! tags set directly. `nvEncodeAPI64.dll` comes with the driver (570 or later for API 13.0)
//! and is loaded at run time.
//!
//! The structures below are the header's own layouts; each is checked against its size and the
//! offsets of the fields used, as the header lays them out for 64-bit Windows.

// the header's names, and fields kept for their place in the layout
#![allow(non_snake_case, non_camel_case_types, dead_code, clippy::upper_case_acronyms)]

use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::mem::{offset_of, size_of};
use std::ptr::null_mut;
use std::sync::OnceLock;

use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{GUID, Interface, PCWSTR};

use super::sdk::{Coded, Engine, Input};
use super::tuning::{self, Caps, Multipass, Plan, Rate};
use super::vendor::{Adapter, Library};
use crate::Error;
use crate::format::{H264Profile, VideoCodec};

// ------------------------------------------------------------------- the header's definitions

const NVENCAPI_MAJOR_VERSION: u32 = 13;
const NVENCAPI_MINOR_VERSION: u32 = 0;
const NVENCAPI_VERSION: u32 = NVENCAPI_MAJOR_VERSION | (NVENCAPI_MINOR_VERSION << 24);

const fn struct_version(v: u32) -> u32 {
    NVENCAPI_VERSION | (v << 16) | (0x7 << 28)
}

const NV_ENC_CAPS_PARAM_VER: u32 = struct_version(1);
const NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER: u32 = struct_version(1);
const NV_ENC_PRESET_CONFIG_VER: u32 = struct_version(5) | (1 << 31);
const NV_ENC_CONFIG_VER: u32 = struct_version(9) | (1 << 31);
const NV_ENC_RC_PARAMS_VER: u32 = struct_version(1);
const NV_ENC_INITIALIZE_PARAMS_VER: u32 = struct_version(7) | (1 << 31);
const NV_ENC_RECONFIGURE_PARAMS_VER: u32 = struct_version(2) | (1 << 31);
const NV_ENC_REGISTER_RESOURCE_VER: u32 = struct_version(5);
const NV_ENC_MAP_INPUT_RESOURCE_VER: u32 = struct_version(4);
const NV_ENC_CREATE_BITSTREAM_BUFFER_VER: u32 = struct_version(1);
const NV_ENC_PIC_PARAMS_VER: u32 = struct_version(7) | (1 << 31);
const NV_ENC_LOCK_BITSTREAM_VER: u32 = struct_version(2) | (1 << 31);
const NV_ENC_EVENT_PARAMS_VER: u32 = struct_version(2);
const NV_ENC_SEQUENCE_PARAM_PAYLOAD_VER: u32 = struct_version(1);
const NV_ENCODE_API_FUNCTION_LIST_VER: u32 = struct_version(2);

// the header's own values (checked: NVENCAPI 13.0 for 64-bit Windows)
const _: () = assert!(NV_ENC_PRESET_CONFIG_VER == 0xF005_000D);
const _: () = assert!(NV_ENC_CONFIG_VER == 0xF009_000D);
const _: () = assert!(NV_ENC_INITIALIZE_PARAMS_VER == 0xF007_000D);
const _: () = assert!(NV_ENC_REGISTER_RESOURCE_VER == 0x7005_000D);
const _: () = assert!(NV_ENC_LOCK_BITSTREAM_VER == 0xF002_000D);

type NVENCSTATUS = i32;
const NV_ENC_SUCCESS: NVENCSTATUS = 0;
const NV_ENC_ERR_LOCK_BUSY: NVENCSTATUS = 13;
const NV_ENC_ERR_INVALID_VERSION: NVENCSTATUS = 15;
const NV_ENC_ERR_NEED_MORE_INPUT: NVENCSTATUS = 17;

const NV_ENC_DEVICE_TYPE_DIRECTX: u32 = 0;
const NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX: u32 = 0;
const NV_ENC_INPUT_IMAGE: u32 = 0;

const NV_ENC_BUFFER_FORMAT_NV12: u32 = 0x0000_0001;
const NV_ENC_BUFFER_FORMAT_YUV420_10BIT: u32 = 0x0001_0000;

const NV_ENC_PARAMS_RC_VBR: u32 = 1;
const NV_ENC_PARAMS_RC_CBR: u32 = 2;

const NV_ENC_MULTI_PASS_DISABLED: u32 = 0;
const NV_ENC_TWO_PASS_QUARTER_RESOLUTION: u32 = 1;
const NV_ENC_TWO_PASS_FULL_RESOLUTION: u32 = 2;

const NV_ENC_TUNING_INFO_HIGH_QUALITY: u32 = 1;

const NV_ENC_PIC_STRUCT_FRAME: u32 = 1;
const NV_ENC_PIC_TYPE_IDR: u32 = 3;
const NV_ENC_PIC_FLAG_FORCEIDR: u32 = 0x2;
const NV_ENC_PIC_FLAG_OUTPUT_SPSPPS: u32 = 0x4;
const NV_ENC_PIC_FLAG_EOS: u32 = 0x8;

const NV_ENC_BFRAME_REF_MODE_DISABLED: u32 = 0;
const NV_ENC_BFRAME_REF_MODE_MIDDLE: u32 = 2;

const NV_ENC_CAPS_NUM_MAX_BFRAMES: u32 = 0;
const NV_ENC_CAPS_WIDTH_MAX: u32 = 16;
const NV_ENC_CAPS_HEIGHT_MAX: u32 = 17;
const NV_ENC_CAPS_ASYNC_ENCODE_SUPPORT: u32 = 30;
const NV_ENC_CAPS_SUPPORT_LOOKAHEAD: u32 = 37;
const NV_ENC_CAPS_SUPPORT_TEMPORAL_AQ: u32 = 38;
const NV_ENC_CAPS_SUPPORT_10BIT_ENCODE: u32 = 39;
const NV_ENC_CAPS_SUPPORT_BFRAME_REF_MODE: u32 = 43;

const NV_ENC_CODEC_H264_GUID: GUID = GUID::from_u128(0x6bc82762_4e63_4ca4_aa85_1e50f321f6bf);
const NV_ENC_CODEC_HEVC_GUID: GUID = GUID::from_u128(0x790cdc88_4522_4d7b_9425_bda9975f7603);
const NV_ENC_CODEC_AV1_GUID: GUID = GUID::from_u128(0x0a352289_0aa7_4759_862d_5d15cd16d254);
const NV_ENC_H264_PROFILE_BASELINE_GUID: GUID = GUID::from_u128(0x0727bcaa_78c4_4c83_8c2f_ef3dff267c6a);
const NV_ENC_H264_PROFILE_MAIN_GUID: GUID = GUID::from_u128(0x60b5c1d4_67fe_4790_94d5_c4726d7b6e6d);
const NV_ENC_H264_PROFILE_HIGH_GUID: GUID = GUID::from_u128(0xe7cbc309_4f7a_4b89_af2a_d537c92be310);
const NV_ENC_HEVC_PROFILE_MAIN_GUID: GUID = GUID::from_u128(0xb514c39a_b55b_40fa_878f_f1253b4dfdec);
const NV_ENC_HEVC_PROFILE_MAIN10_GUID: GUID = GUID::from_u128(0xfa4d2b6c_3a5b_411a_8018_0a3f5e3c9be5);
const NV_ENC_AV1_PROFILE_MAIN_GUID: GUID = GUID::from_u128(0x5f2a39f5_f14e_4f95_9a9e_b76d568fcf97);
const NV_ENC_PRESET_GUIDS: [GUID; 7] = [
    GUID::from_u128(0xfc0a8d3e_45f8_4cf8_80c7_298871590ebf),
    GUID::from_u128(0xf581cfb8_88d6_4381_93f0_df13f9c27dab),
    GUID::from_u128(0x36850110_3a07_441f_94d5_3670631f91f6),
    GUID::from_u128(0x90a7b826_df06_4862_b9d2_cd6d73a08681),
    GUID::from_u128(0x21c6e6b4_297a_4cba_998f_b6cbde72ade3),
    GUID::from_u128(0x8e75c279_6299_4ab6_8302_0b215a335cf5),
    GUID::from_u128(0x84848c12_6f71_4c13_931b_53e283f57974),
];

#[repr(C)]
#[derive(Clone, Copy)]
struct NV_ENC_QP {
    qpInterP: u32,
    qpInterB: u32,
    qpIntra: u32,
}

#[repr(C)]
struct NV_ENC_CAPS_PARAM {
    version: u32,
    capsToQuery: u32,
    reserved: [u32; 62],
}
const _: () = assert!(size_of::<NV_ENC_CAPS_PARAM>() == 256);

#[repr(C)]
struct NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS {
    version: u32,
    deviceType: u32,
    device: *mut c_void,
    reserved: *mut c_void,
    apiVersion: u32,
    reserved1: [u32; 253],
    reserved2: [*mut c_void; 64],
}
const _: () = assert!(size_of::<NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS>() == 1552);
const _: () = assert!(offset_of!(NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS, device) == 8);
const _: () = assert!(offset_of!(NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS, apiVersion) == 24);

/// `NV_ENC_RC_PARAMS`: the bit fields are `flags` (bit 3 spatial AQ, 5 look-ahead, 8 temporal
/// AQ, 9 zero reorder delay, 12–15 AQ strength).
#[repr(C)]
#[derive(Clone, Copy)]
struct NV_ENC_RC_PARAMS {
    version: u32,
    rateControlMode: u32,
    constQP: NV_ENC_QP,
    averageBitRate: u32,
    maxBitRate: u32,
    vbvBufferSize: u32,
    vbvInitialDelay: u32,
    flags: u32,
    minQP: NV_ENC_QP,
    maxQP: NV_ENC_QP,
    initialRCQP: NV_ENC_QP,
    temporallayerIdxMask: u32,
    temporalLayerQP: [u8; 8],
    targetQuality: u8,
    targetQualityLSB: u8,
    lookaheadDepth: u16,
    lowDelayKeyFrameScale: u8,
    yDcQPIndexOffset: i8,
    uDcQPIndexOffset: i8,
    vDcQPIndexOffset: i8,
    qpMapMode: u32,
    multiPass: u32,
    alphaLayerBitrateRatio: u32,
    cbQPIndexOffset: i8,
    crQPIndexOffset: i8,
    reserved2: u16,
    lookaheadLevel: u32,
    viewBitrateRatios: [u8; 7],
    reserved3: u8,
    reserved1: u32,
}
const _: () = assert!(size_of::<NV_ENC_RC_PARAMS>() == 128);
const _: () = assert!(offset_of!(NV_ENC_RC_PARAMS, averageBitRate) == 20);
const _: () = assert!(offset_of!(NV_ENC_RC_PARAMS, vbvBufferSize) == 28);
const _: () = assert!(offset_of!(NV_ENC_RC_PARAMS, minQP) == 40);
const _: () = assert!(offset_of!(NV_ENC_RC_PARAMS, targetQuality) == 88);
const _: () = assert!(offset_of!(NV_ENC_RC_PARAMS, lookaheadDepth) == 90);
const _: () = assert!(offset_of!(NV_ENC_RC_PARAMS, qpMapMode) == 96);
const _: () = assert!(offset_of!(NV_ENC_RC_PARAMS, multiPass) == 100);
const _: () = assert!(offset_of!(NV_ENC_RC_PARAMS, lookaheadLevel) == 112);
const _: () = assert!(offset_of!(NV_ENC_RC_PARAMS, reserved1) == 124);

const RC_ENABLE_AQ: u32 = 1 << 3;
const RC_ENABLE_LOOKAHEAD: u32 = 1 << 5;
const RC_ENABLE_TEMPORAL_AQ: u32 = 1 << 8;
const RC_ZERO_REORDER_DELAY: u32 = 1 << 9;
const RC_AQ_STRENGTH_MASK: u32 = 0xF << 12;

#[repr(C)]
#[derive(Clone, Copy)]
struct NV_ENC_CONFIG_H264_VUI_PARAMETERS {
    overscanInfoPresentFlag: u32,
    overscanInfo: u32,
    videoSignalTypePresentFlag: u32,
    videoFormat: u32,
    videoFullRangeFlag: u32,
    colourDescriptionPresentFlag: u32,
    colourPrimaries: u32,
    transferCharacteristics: u32,
    colourMatrix: u32,
    chromaSampleLocationFlag: u32,
    chromaSampleLocationTop: u32,
    chromaSampleLocationBot: u32,
    bitstreamRestrictionFlag: u32,
    timingInfoPresentFlag: u32,
    numUnitInTicks: u32,
    timeScale: u32,
    reserved: [u32; 12],
}
const _: () = assert!(size_of::<NV_ENC_CONFIG_H264_VUI_PARAMETERS>() == 112);

/// `NV_ENC_CONFIG_H264`: `flags` bit 6 AUD, bit 12 SPS/PPS before every IDR.
#[repr(C)]
#[derive(Clone, Copy)]
struct NV_ENC_CONFIG_H264 {
    flags: u32,
    level: u32,
    idrPeriod: u32,
    separateColourPlaneFlag: u32,
    disableDeblockingFilterIDC: u32,
    numTemporalLayers: u32,
    spsId: u32,
    ppsId: u32,
    adaptiveTransformMode: u32,
    fmoMode: u32,
    bdirectMode: u32,
    entropyCodingMode: u32,
    stereoMode: u32,
    intraRefreshPeriod: u32,
    intraRefreshCnt: u32,
    maxNumRefFrames: u32,
    sliceMode: u32,
    sliceModeData: u32,
    h264VUIParameters: NV_ENC_CONFIG_H264_VUI_PARAMETERS,
    ltrNumFrames: u32,
    ltrTrustMode: u32,
    chromaFormatIDC: u32,
    maxTemporalLayers: u32,
    useBFramesAsRef: u32,
    numRefL0: u32,
    numRefL1: u32,
    outputBitDepth: u32,
    inputBitDepth: u32,
    tfLevel: u32,
    reserved1: [u32; 264],
    reserved2: [*mut c_void; 64],
}
const _: () = assert!(size_of::<NV_ENC_CONFIG_H264>() == 1792);
const _: () = assert!(offset_of!(NV_ENC_CONFIG_H264, idrPeriod) == 8);
const _: () = assert!(offset_of!(NV_ENC_CONFIG_H264, maxNumRefFrames) == 60);
const _: () = assert!(offset_of!(NV_ENC_CONFIG_H264, h264VUIParameters) == 72);
const _: () = assert!(offset_of!(NV_ENC_CONFIG_H264, chromaFormatIDC) == 192);
const _: () = assert!(offset_of!(NV_ENC_CONFIG_H264, useBFramesAsRef) == 200);
const _: () = assert!(offset_of!(NV_ENC_CONFIG_H264, outputBitDepth) == 212);
const _: () = assert!(offset_of!(NV_ENC_CONFIG_H264, reserved1) == 224);

const H264_OUTPUT_AUD: u32 = 1 << 6;
const H264_REPEAT_SPSPPS: u32 = 1 << 12;
/// `enableFillerDataInsertion`: filler NAL units hold a CBR stream at its rate.
const H264_FILLER_DATA: u32 = 1 << 17;

/// `NV_ENC_CONFIG_HEVC`: `flags` bit 4 AUD, bit 7 VPS/SPS/PPS before every IDR, bits 9–10 the
/// chroma format.
#[repr(C)]
#[derive(Clone, Copy)]
struct NV_ENC_CONFIG_HEVC {
    level: u32,
    tier: u32,
    minCUSize: u32,
    maxCUSize: u32,
    flags: u32,
    idrPeriod: u32,
    intraRefreshPeriod: u32,
    intraRefreshCnt: u32,
    maxNumRefFramesInDPB: u32,
    ltrNumFrames: u32,
    vpsId: u32,
    spsId: u32,
    ppsId: u32,
    sliceMode: u32,
    sliceModeData: u32,
    maxTemporalLayersMinus1: u32,
    hevcVUIParameters: NV_ENC_CONFIG_H264_VUI_PARAMETERS,
    ltrTrustMode: u32,
    useBFramesAsRef: u32,
    numRefL0: u32,
    numRefL1: u32,
    tfLevel: u32,
    disableDeblockingFilterIDC: u32,
    outputBitDepth: u32,
    inputBitDepth: u32,
    numTemporalLayers: u32,
    numViews: u32,
    reserved1: [u32; 208],
    reserved2: [*mut c_void; 64],
}
const _: () = assert!(size_of::<NV_ENC_CONFIG_HEVC>() == 1560);
const _: () = assert!(offset_of!(NV_ENC_CONFIG_HEVC, idrPeriod) == 20);
const _: () = assert!(offset_of!(NV_ENC_CONFIG_HEVC, hevcVUIParameters) == 64);
const _: () = assert!(offset_of!(NV_ENC_CONFIG_HEVC, useBFramesAsRef) == 180);
const _: () = assert!(offset_of!(NV_ENC_CONFIG_HEVC, outputBitDepth) == 200);
const _: () = assert!(offset_of!(NV_ENC_CONFIG_HEVC, inputBitDepth) == 204);
const _: () = assert!(offset_of!(NV_ENC_CONFIG_HEVC, reserved1) == 216);

const HEVC_OUTPUT_AUD: u32 = 1 << 4;
const HEVC_REPEAT_SPSPPS: u32 = 1 << 7;
const HEVC_CHROMA_SHIFT: u32 = 9;
const HEVC_CHROMA_MASK: u32 = 0x3 << 9;
/// `enableFillerDataInsertion`, as H.264's.
const HEVC_FILLER_DATA: u32 = 1 << 14;

/// `NV_ENC_CONFIG_AV1`: `flags` bit 0 Annex B output, 4 no sequence header, 5 the sequence
/// header with every key frame, bits 7–8 the chroma format.
#[repr(C)]
#[derive(Clone, Copy)]
struct NV_ENC_CONFIG_AV1 {
    level: u32,
    tier: u32,
    minPartSize: u32,
    maxPartSize: u32,
    flags: u32,
    idrPeriod: u32,
    intraRefreshPeriod: u32,
    intraRefreshCnt: u32,
    maxNumRefFramesInDPB: u32,
    numTileColumns: u32,
    numTileRows: u32,
    reserved2: u32,
    tileWidths: *mut u32,
    tileHeights: *mut u32,
    maxTemporalLayersMinus1: u32,
    colorPrimaries: u32,
    transferCharacteristics: u32,
    matrixCoefficients: u32,
    colorRange: u32,
    chromaSamplePosition: u32,
    useBFramesAsRef: u32,
    filmGrainParams: *mut c_void,
    numFwdRefs: u32,
    numBwdRefs: u32,
    outputBitDepth: u32,
    inputBitDepth: u32,
    ltrNumFrames: u32,
    numTemporalLayers: u32,
    tfLevel: u32,
    reserved1: [u32; 230],
    reserved3: [*mut c_void; 62],
}
const _: () = assert!(size_of::<NV_ENC_CONFIG_AV1>() == 1552);
const _: () = assert!(offset_of!(NV_ENC_CONFIG_AV1, idrPeriod) == 20);
const _: () = assert!(offset_of!(NV_ENC_CONFIG_AV1, tileWidths) == 48);
const _: () = assert!(offset_of!(NV_ENC_CONFIG_AV1, colorPrimaries) == 68);
const _: () = assert!(offset_of!(NV_ENC_CONFIG_AV1, colorRange) == 80);
const _: () = assert!(offset_of!(NV_ENC_CONFIG_AV1, useBFramesAsRef) == 88);
const _: () = assert!(offset_of!(NV_ENC_CONFIG_AV1, filmGrainParams) == 96);
const _: () = assert!(offset_of!(NV_ENC_CONFIG_AV1, outputBitDepth) == 112);
const _: () = assert!(offset_of!(NV_ENC_CONFIG_AV1, reserved1) == 132);

const AV1_ANNEXB: u32 = 1 << 0;
const AV1_DISABLE_SEQ_HDR: u32 = 1 << 4;
const AV1_REPEAT_SEQ_HDR: u32 = 1 << 5;
const AV1_CHROMA_SHIFT: u32 = 7;
const AV1_CHROMA_MASK: u32 = 0x3 << 7;

#[repr(C)]
#[derive(Clone, Copy)]
union NV_ENC_CODEC_CONFIG {
    h264Config: NV_ENC_CONFIG_H264,
    hevcConfig: NV_ENC_CONFIG_HEVC,
    av1Config: NV_ENC_CONFIG_AV1,
    reserved: [u32; 320],
}
const _: () = assert!(size_of::<NV_ENC_CODEC_CONFIG>() == 1792);

#[repr(C)]
#[derive(Clone, Copy)]
struct NV_ENC_CONFIG {
    version: u32,
    profileGUID: GUID,
    gopLength: u32,
    frameIntervalP: i32,
    monoChromeEncoding: u32,
    frameFieldMode: u32,
    mvPrecision: u32,
    rcParams: NV_ENC_RC_PARAMS,
    encodeCodecConfig: NV_ENC_CODEC_CONFIG,
    reserved: [u32; 278],
    reserved2: [*mut c_void; 64],
}
const _: () = assert!(size_of::<NV_ENC_CONFIG>() == 3584);
const _: () = assert!(offset_of!(NV_ENC_CONFIG, profileGUID) == 4);
const _: () = assert!(offset_of!(NV_ENC_CONFIG, gopLength) == 20);
const _: () = assert!(offset_of!(NV_ENC_CONFIG, frameIntervalP) == 24);
const _: () = assert!(offset_of!(NV_ENC_CONFIG, rcParams) == 40);
const _: () = assert!(offset_of!(NV_ENC_CONFIG, encodeCodecConfig) == 168);

#[repr(C)]
struct NV_ENC_PRESET_CONFIG {
    version: u32,
    reserved: u32,
    presetCfg: NV_ENC_CONFIG,
    reserved1: [u32; 256],
    reserved2: [*mut c_void; 64],
}
const _: () = assert!(size_of::<NV_ENC_PRESET_CONFIG>() == 5128);
const _: () = assert!(offset_of!(NV_ENC_PRESET_CONFIG, presetCfg) == 8);

#[repr(C)]
#[derive(Clone, Copy)]
struct NVENC_EXTERNAL_ME_HINT_COUNTS_PER_BLOCKTYPE {
    words: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NV_ENC_INITIALIZE_PARAMS {
    version: u32,
    encodeGUID: GUID,
    presetGUID: GUID,
    encodeWidth: u32,
    encodeHeight: u32,
    darWidth: u32,
    darHeight: u32,
    frameRateNum: u32,
    frameRateDen: u32,
    enableEncodeAsync: u32,
    enablePTD: u32,
    flags: u32,
    privDataSize: u32,
    reserved: u32,
    privData: *mut c_void,
    encodeConfig: *mut NV_ENC_CONFIG,
    maxEncodeWidth: u32,
    maxEncodeHeight: u32,
    maxMEHintCountsPerBlock: [NVENC_EXTERNAL_ME_HINT_COUNTS_PER_BLOCKTYPE; 2],
    tuningInfo: u32,
    bufferFormat: u32,
    numStateBuffers: u32,
    outputStatsLevel: u32,
    reserved1: [u32; 284],
    reserved2: [*mut c_void; 64],
}
const _: () = assert!(size_of::<NV_ENC_INITIALIZE_PARAMS>() == 1800);
const _: () = assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, encodeGUID) == 4);
const _: () = assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, presetGUID) == 20);
const _: () = assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, encodeWidth) == 36);
const _: () = assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, enableEncodeAsync) == 60);
const _: () = assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, privData) == 80);
const _: () = assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, encodeConfig) == 88);
const _: () = assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, maxMEHintCountsPerBlock) == 104);
const _: () = assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, tuningInfo) == 136);
const _: () = assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, bufferFormat) == 140);
const _: () = assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, reserved1) == 152);

#[repr(C)]
struct NV_ENC_RECONFIGURE_PARAMS {
    version: u32,
    reserved: u32,
    reInitEncodeParams: NV_ENC_INITIALIZE_PARAMS,
    /// bit 0 reset the encoder, bit 1 force an IDR
    flags: u32,
    reserved2: u32,
}
const _: () = assert!(size_of::<NV_ENC_RECONFIGURE_PARAMS>() == 1816);
const _: () = assert!(offset_of!(NV_ENC_RECONFIGURE_PARAMS, reInitEncodeParams) == 8);
const _: () = assert!(offset_of!(NV_ENC_RECONFIGURE_PARAMS, flags) == 1808);

#[repr(C)]
struct NV_ENC_REGISTER_RESOURCE {
    version: u32,
    resourceType: u32,
    width: u32,
    height: u32,
    pitch: u32,
    subResourceIndex: u32,
    resourceToRegister: *mut c_void,
    registeredResource: *mut c_void,
    bufferFormat: u32,
    bufferUsage: u32,
    pInputFencePoint: *mut c_void,
    chromaOffset: [u32; 2],
    chromaOffsetIn: [u32; 2],
    reserved1: [u32; 244],
    reserved2: [*mut c_void; 61],
}
const _: () = assert!(size_of::<NV_ENC_REGISTER_RESOURCE>() == 1536);
const _: () = assert!(offset_of!(NV_ENC_REGISTER_RESOURCE, resourceToRegister) == 24);
const _: () = assert!(offset_of!(NV_ENC_REGISTER_RESOURCE, registeredResource) == 32);
const _: () = assert!(offset_of!(NV_ENC_REGISTER_RESOURCE, bufferFormat) == 40);
const _: () = assert!(offset_of!(NV_ENC_REGISTER_RESOURCE, pInputFencePoint) == 48);
const _: () = assert!(offset_of!(NV_ENC_REGISTER_RESOURCE, reserved1) == 72);

#[repr(C)]
struct NV_ENC_MAP_INPUT_RESOURCE {
    version: u32,
    subResourceIndex: u32,
    inputResource: *mut c_void,
    registeredResource: *mut c_void,
    mappedResource: *mut c_void,
    mappedBufferFmt: u32,
    reserved1: [u32; 251],
    reserved2: [*mut c_void; 63],
}
const _: () = assert!(size_of::<NV_ENC_MAP_INPUT_RESOURCE>() == 1544);
const _: () = assert!(offset_of!(NV_ENC_MAP_INPUT_RESOURCE, registeredResource) == 16);
const _: () = assert!(offset_of!(NV_ENC_MAP_INPUT_RESOURCE, mappedResource) == 24);
const _: () = assert!(offset_of!(NV_ENC_MAP_INPUT_RESOURCE, mappedBufferFmt) == 32);

#[repr(C)]
struct NV_ENC_CREATE_BITSTREAM_BUFFER {
    version: u32,
    size: u32,
    memoryHeap: u32,
    reserved: u32,
    bitstreamBuffer: *mut c_void,
    bitstreamBufferPtr: *mut c_void,
    reserved1: [u32; 58],
    reserved2: [*mut c_void; 64],
}
const _: () = assert!(size_of::<NV_ENC_CREATE_BITSTREAM_BUFFER>() == 776);
const _: () = assert!(offset_of!(NV_ENC_CREATE_BITSTREAM_BUFFER, bitstreamBuffer) == 16);

#[repr(C)]
struct NV_ENC_PIC_PARAMS {
    version: u32,
    inputWidth: u32,
    inputHeight: u32,
    inputPitch: u32,
    encodePicFlags: u32,
    frameIdx: u32,
    inputTimeStamp: u64,
    inputDuration: u64,
    inputBuffer: *mut c_void,
    outputBitstream: *mut c_void,
    completionEvent: *mut c_void,
    bufferFmt: u32,
    pictureStruct: u32,
    pictureType: u32,
    /// `NV_ENC_CODEC_PIC_PARAMS`: left zero (no per-picture codec settings)
    codecPicParams: [u64; 193],
    meHintCountsPerBlock: [NVENC_EXTERNAL_ME_HINT_COUNTS_PER_BLOCKTYPE; 2],
    meExternalHints: *mut c_void,
    reserved2: [u32; 7],
    reserved5: [*mut c_void; 2],
    qpDeltaMap: *mut i8,
    qpDeltaMapSize: u32,
    reservedBitFields: u32,
    meHintRefPicDist: [u16; 2],
    reserved4: u32,
    alphaBuffer: *mut c_void,
    meExternalSbHints: *mut c_void,
    meSbHintsCount: u32,
    stateBufferIdx: u32,
    outputReconBuffer: *mut c_void,
    reserved3: [u32; 284],
    reserved6: [*mut c_void; 57],
}
const _: () = assert!(size_of::<NV_ENC_PIC_PARAMS>() == 3360);
const _: () = assert!(offset_of!(NV_ENC_PIC_PARAMS, inputTimeStamp) == 24);
const _: () = assert!(offset_of!(NV_ENC_PIC_PARAMS, inputBuffer) == 40);
const _: () = assert!(offset_of!(NV_ENC_PIC_PARAMS, completionEvent) == 56);
const _: () = assert!(offset_of!(NV_ENC_PIC_PARAMS, bufferFmt) == 64);
const _: () = assert!(offset_of!(NV_ENC_PIC_PARAMS, codecPicParams) == 80);
const _: () = assert!(offset_of!(NV_ENC_PIC_PARAMS, meHintCountsPerBlock) == 1624);
const _: () = assert!(offset_of!(NV_ENC_PIC_PARAMS, reserved5) == 1696);
const _: () = assert!(offset_of!(NV_ENC_PIC_PARAMS, meHintRefPicDist) == 1728);
const _: () = assert!(offset_of!(NV_ENC_PIC_PARAMS, outputReconBuffer) == 1760);
const _: () = assert!(offset_of!(NV_ENC_PIC_PARAMS, reserved6) == 2904);

#[repr(C)]
struct NV_ENC_LOCK_BITSTREAM {
    version: u32,
    /// bit 0: don't wait for the picture
    flags: u32,
    outputBitstream: *mut c_void,
    sliceOffsets: *mut u32,
    frameIdx: u32,
    hwEncodeStatus: u32,
    numSlices: u32,
    bitstreamSizeInBytes: u32,
    outputTimeStamp: u64,
    outputDuration: u64,
    bitstreamBufferPtr: *mut c_void,
    pictureType: u32,
    pictureStruct: u32,
    frameAvgQP: u32,
    frameSatd: u32,
    ltrFrameIdx: u32,
    ltrFrameBitmap: u32,
    temporalId: u32,
    intraMBCount: u32,
    interMBCount: u32,
    averageMVX: i32,
    averageMVY: i32,
    alphaLayerSizeInBytes: u32,
    outputStatsPtrSize: u32,
    reserved: u32,
    outputStatsPtr: *mut c_void,
    frameIdxDisplay: u32,
    reserved1: [u32; 219],
    reserved2: [*mut c_void; 63],
    reservedInternal: [u32; 8],
}
const _: () = assert!(size_of::<NV_ENC_LOCK_BITSTREAM>() == 1544);
const _: () = assert!(offset_of!(NV_ENC_LOCK_BITSTREAM, bitstreamSizeInBytes) == 36);
const _: () = assert!(offset_of!(NV_ENC_LOCK_BITSTREAM, outputTimeStamp) == 40);
const _: () = assert!(offset_of!(NV_ENC_LOCK_BITSTREAM, bitstreamBufferPtr) == 56);
const _: () = assert!(offset_of!(NV_ENC_LOCK_BITSTREAM, pictureType) == 64);
const _: () = assert!(offset_of!(NV_ENC_LOCK_BITSTREAM, outputStatsPtr) == 120);
const _: () = assert!(offset_of!(NV_ENC_LOCK_BITSTREAM, reserved2) == 1008);
const _: () = assert!(offset_of!(NV_ENC_LOCK_BITSTREAM, reservedInternal) == 1512);

#[repr(C)]
struct NV_ENC_EVENT_PARAMS {
    version: u32,
    reserved: u32,
    completionEvent: *mut c_void,
    reserved1: [u32; 254],
    reserved2: [*mut c_void; 64],
}
const _: () = assert!(size_of::<NV_ENC_EVENT_PARAMS>() == 1544);

#[repr(C)]
struct NV_ENC_SEQUENCE_PARAM_PAYLOAD {
    version: u32,
    inBufferSize: u32,
    spsId: u32,
    ppsId: u32,
    spsppsBuffer: *mut c_void,
    outSPSPPSPayloadSize: *mut u32,
    reserved: [u32; 250],
    reserved2: [*mut c_void; 64],
}
const _: () = assert!(size_of::<NV_ENC_SEQUENCE_PARAM_PAYLOAD>() == 1544);
const _: () = assert!(offset_of!(NV_ENC_SEQUENCE_PARAM_PAYLOAD, spsppsBuffer) == 16);

type Enc = *mut c_void;
type Unused = *const c_void;

/// `NV_ENCODE_API_FUNCTION_LIST`: the entries used are typed, the rest kept as addresses.
#[repr(C)]
struct NV_ENCODE_API_FUNCTION_LIST {
    version: u32,
    reserved: u32,
    nvEncOpenEncodeSession: Unused,
    nvEncGetEncodeGUIDCount: Unused,
    nvEncGetEncodeProfileGUIDCount: Unused,
    nvEncGetEncodeProfileGUIDs: Unused,
    nvEncGetEncodeGUIDs: Unused,
    nvEncGetInputFormatCount: Unused,
    nvEncGetInputFormats: Unused,
    nvEncGetEncodeCaps: Option<unsafe extern "system" fn(Enc, GUID, *mut NV_ENC_CAPS_PARAM, *mut i32) -> NVENCSTATUS>,
    nvEncGetEncodePresetCount: Unused,
    nvEncGetEncodePresetGUIDs: Unused,
    nvEncGetEncodePresetConfig: Unused,
    nvEncInitializeEncoder: Option<unsafe extern "system" fn(Enc, *mut NV_ENC_INITIALIZE_PARAMS) -> NVENCSTATUS>,
    nvEncCreateInputBuffer: Unused,
    nvEncDestroyInputBuffer: Unused,
    nvEncCreateBitstreamBuffer:
        Option<unsafe extern "system" fn(Enc, *mut NV_ENC_CREATE_BITSTREAM_BUFFER) -> NVENCSTATUS>,
    nvEncDestroyBitstreamBuffer: Option<unsafe extern "system" fn(Enc, *mut c_void) -> NVENCSTATUS>,
    nvEncEncodePicture: Option<unsafe extern "system" fn(Enc, *mut NV_ENC_PIC_PARAMS) -> NVENCSTATUS>,
    nvEncLockBitstream: Option<unsafe extern "system" fn(Enc, *mut NV_ENC_LOCK_BITSTREAM) -> NVENCSTATUS>,
    nvEncUnlockBitstream: Option<unsafe extern "system" fn(Enc, *mut c_void) -> NVENCSTATUS>,
    nvEncLockInputBuffer: Unused,
    nvEncUnlockInputBuffer: Unused,
    nvEncGetEncodeStats: Unused,
    nvEncGetSequenceParams: Option<unsafe extern "system" fn(Enc, *mut NV_ENC_SEQUENCE_PARAM_PAYLOAD) -> NVENCSTATUS>,
    nvEncRegisterAsyncEvent: Option<unsafe extern "system" fn(Enc, *mut NV_ENC_EVENT_PARAMS) -> NVENCSTATUS>,
    nvEncUnregisterAsyncEvent: Option<unsafe extern "system" fn(Enc, *mut NV_ENC_EVENT_PARAMS) -> NVENCSTATUS>,
    nvEncMapInputResource: Option<unsafe extern "system" fn(Enc, *mut NV_ENC_MAP_INPUT_RESOURCE) -> NVENCSTATUS>,
    nvEncUnmapInputResource: Option<unsafe extern "system" fn(Enc, *mut c_void) -> NVENCSTATUS>,
    nvEncDestroyEncoder: Option<unsafe extern "system" fn(Enc) -> NVENCSTATUS>,
    nvEncInvalidateRefFrames: Unused,
    nvEncOpenEncodeSessionEx:
        Option<unsafe extern "system" fn(*mut NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS, *mut Enc) -> NVENCSTATUS>,
    nvEncRegisterResource: Option<unsafe extern "system" fn(Enc, *mut NV_ENC_REGISTER_RESOURCE) -> NVENCSTATUS>,
    nvEncUnregisterResource: Option<unsafe extern "system" fn(Enc, *mut c_void) -> NVENCSTATUS>,
    nvEncReconfigureEncoder: Option<unsafe extern "system" fn(Enc, *mut NV_ENC_RECONFIGURE_PARAMS) -> NVENCSTATUS>,
    reserved1: Unused,
    nvEncCreateMVBuffer: Unused,
    nvEncDestroyMVBuffer: Unused,
    nvEncRunMotionEstimationOnly: Unused,
    nvEncGetLastErrorString: Option<unsafe extern "system" fn(Enc) -> *const i8>,
    nvEncSetIOCudaStreams: Unused,
    nvEncGetEncodePresetConfigEx:
        Option<unsafe extern "system" fn(Enc, GUID, GUID, u32, *mut NV_ENC_PRESET_CONFIG) -> NVENCSTATUS>,
    nvEncGetSequenceParamEx: Unused,
    nvEncRestoreEncoderState: Unused,
    nvEncLookaheadPicture: Unused,
    reserved2: [Unused; 275],
}
const _: () = assert!(size_of::<NV_ENCODE_API_FUNCTION_LIST>() == 2552);
const _: () = assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncGetEncodeCaps) == 64);
const _: () = assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncInitializeEncoder) == 96);
const _: () = assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncCreateBitstreamBuffer) == 120);
const _: () = assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncEncodePicture) == 136);
const _: () = assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncLockBitstream) == 144);
const _: () = assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncGetSequenceParams) == 184);
const _: () = assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncRegisterAsyncEvent) == 192);
const _: () = assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncMapInputResource) == 208);
const _: () = assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncDestroyEncoder) == 224);
const _: () = assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncOpenEncodeSessionEx) == 240);
const _: () = assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncReconfigureEncoder) == 264);
const _: () = assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncGetLastErrorString) == 304);
const _: () = assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncGetEncodePresetConfigEx) == 320);
const _: () = assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncLookaheadPicture) == 344);

/// A zeroed header structure (all of them are plain data whose zero is "unset").
fn zeroed<T>() -> Box<T> {
    // SAFETY: every structure here is integers, arrays, unions of those and raw pointers, for
    // which all-zero bytes are a valid value
    unsafe { Box::new(std::mem::zeroed()) }
}

// ------------------------------------------------------------------- the library

struct Api {
    list: Box<NV_ENCODE_API_FUNCTION_LIST>,
}

// The function list is filled once and only read after.
unsafe impl Send for Api {}
unsafe impl Sync for Api {}

/// The driver's NVENC library, loaded once.
fn api() -> Result<&'static Api, Error> {
    static API: OnceLock<Result<Api, String>> = OnceLock::new();
    API.get_or_init(load).as_ref().map_err(|e| Error::Unsupported(e.clone()))
}

fn load() -> Result<Api, String> {
    let lib = Library::load("nvEncodeAPI64.dll").ok_or("the NVIDIA driver's encoder library isn't installed")?;
    let max_version =
        lib.symbol(b"NvEncodeAPIGetMaxSupportedVersion\0").ok_or("no NvEncodeAPIGetMaxSupportedVersion")?;
    let create = lib.symbol(b"NvEncodeAPICreateInstance\0").ok_or("no NvEncodeAPICreateInstance")?;
    // SAFETY: the driver's exports have these signatures (nvEncodeAPI.h)
    let max_version: unsafe extern "system" fn(*mut u32) -> NVENCSTATUS = unsafe { std::mem::transmute(max_version) };
    let create: unsafe extern "system" fn(*mut NV_ENCODE_API_FUNCTION_LIST) -> NVENCSTATUS =
        unsafe { std::mem::transmute(create) };
    let mut supported = 0u32;
    if unsafe { max_version(&mut supported) } != NV_ENC_SUCCESS {
        return Err("the NVIDIA driver didn't say which encoder interface it has".into());
    }
    if !tuning::nvenc_version_ok(supported, NVENCAPI_MAJOR_VERSION, NVENCAPI_MINOR_VERSION) {
        return Err(format!(
            "the NVIDIA driver has encoder interface {}.{}; Lightair needs {NVENCAPI_MAJOR_VERSION}.{NVENCAPI_MINOR_VERSION} (driver 570 or later)",
            supported >> 4,
            supported & 0xF
        ));
    }
    let mut list = zeroed::<NV_ENCODE_API_FUNCTION_LIST>();
    list.version = NV_ENCODE_API_FUNCTION_LIST_VER;
    let status = unsafe { create(&mut *list) };
    if status != NV_ENC_SUCCESS {
        return Err(format!("the NVIDIA driver wouldn't give its encoder interface (status {status})"));
    }
    Ok(Api { list })
}

macro_rules! call {
    ($api:expr, $f:ident ( $($arg:expr),* )) => {
        match $api.list.$f {
            Some(f) => unsafe { f($($arg),*) },
            None => -1,
        }
    };
}

fn status_error(api: &Api, encoder: Enc, what: &'static str, status: NVENCSTATUS) -> Error {
    if !encoder.is_null()
        && let Some(f) = api.list.nvEncGetLastErrorString
    {
        let text = unsafe { f(encoder) };
        if !text.is_null() {
            let detail = unsafe { std::ffi::CStr::from_ptr(text) }.to_string_lossy();
            if !detail.is_empty() {
                tracing::warn!(status, %detail, "{what}");
            }
        }
    }
    if status == NV_ENC_ERR_INVALID_VERSION {
        return Error::Unsupported("the NVIDIA driver is too old for Lightair's encoder (570 or later)".into());
    }
    Error::Platform { what, status }
}

// ------------------------------------------------------------------- the engine

/// A bitstream buffer and the event that says it's filled (asynchronous mode).
struct Output {
    buffer: *mut c_void,
    event: Option<HANDLE>,
}

/// A registered input texture (kept alive while registered).
struct Registered {
    _texture: ID3D11Texture2D,
    resource: *mut c_void,
}

struct Nvenc {
    api: &'static Api,
    encoder: Enc,
    plan: Plan,
    name: String,
    format: u32,
    /// Boxed so the init parameters' pointer to it stays put (a reconfiguration resends both).
    config: Box<NV_ENC_CONFIG>,
    init: Box<NV_ENC_INITIALIZE_PARAMS>,
    outputs: Vec<Output>,
    /// Output buffers given to the encoder, in the order given.
    queue: VecDeque<usize>,
    /// How many at the front of `queue` the encoder has committed (before a "need more
    /// input", none are).
    lockable: usize,
    next_output: usize,
    registered: HashMap<usize, Registered>,
    /// Mapped inputs by picture id, unmapped when the picture comes out.
    mapped: HashMap<u64, *mut c_void>,
    frame_index: u32,
    eos_event: Option<HANDLE>,
    drained: bool,
}

// The encoder session is used from the session's worker thread only.
unsafe impl Send for Nvenc {}

fn codec_guid(codec: VideoCodec) -> Option<GUID> {
    match codec {
        VideoCodec::H264 => Some(NV_ENC_CODEC_H264_GUID),
        VideoCodec::Hevc { .. } => Some(NV_ENC_CODEC_HEVC_GUID),
        VideoCodec::Av1 => Some(NV_ENC_CODEC_AV1_GUID),
        _ => None,
    }
}

/// Opens NVENC on `device` for `plan`.
pub(crate) fn open(device: &ID3D11Device, adapter: &Adapter, mut plan: Plan) -> Result<Box<dyn Engine>, Error> {
    let api = api()?;
    let codec = codec_guid(plan.codec).ok_or(Error::Unsupported(format!("NVENC has no {}", plan.codec.name())))?;
    let mut open = zeroed::<NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS>();
    open.version = NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER;
    open.deviceType = NV_ENC_DEVICE_TYPE_DIRECTX;
    open.device = device.as_raw();
    open.apiVersion = NVENCAPI_VERSION;
    let mut encoder: Enc = null_mut();
    let status = call!(api, nvEncOpenEncodeSessionEx(&mut *open, &mut encoder));
    if status != NV_ENC_SUCCESS || encoder.is_null() {
        return Err(status_error(api, null_mut(), "NVENC wouldn't open a session", status));
    }
    let mut engine = Nvenc {
        api,
        encoder,
        plan: plan.clone(),
        name: format!("NVENC {} on {}", plan.codec.name(), adapter.name),
        format: if plan.input_ten_bit { NV_ENC_BUFFER_FORMAT_YUV420_10BIT } else { NV_ENC_BUFFER_FORMAT_NV12 },
        config: zeroed(),
        init: zeroed(),
        outputs: Vec::new(),
        queue: VecDeque::new(),
        lockable: 0,
        next_output: 0,
        registered: HashMap::new(),
        mapped: HashMap::new(),
        frame_index: 0,
        eos_event: None,
        drained: false,
    };
    // from here a failure destroys the session (Drop)
    let caps = engine.caps(codec)?;
    plan.fit(&caps.0).map_err(|e| Error::Unsupported(format!("NVENC {}: {e}", plan.codec.name())))?;
    engine.plan = plan.clone();
    engine.configure(codec, caps.1)?;
    tracing::debug!(encoder = %engine.name, plan = ?engine.plan, "NVENC configured");
    Ok(Box::new(engine))
}

impl Nvenc {
    fn cap(&self, codec: GUID, which: u32) -> i32 {
        let mut param = zeroed::<NV_ENC_CAPS_PARAM>();
        param.version = NV_ENC_CAPS_PARAM_VER;
        param.capsToQuery = which;
        let mut value = 0i32;
        let status = call!(self.api, nvEncGetEncodeCaps(self.encoder, codec, &mut *param, &mut value));
        if status == NV_ENC_SUCCESS { value } else { 0 }
    }

    /// What the GPU can do for `codec`, and whether it runs asynchronously.
    fn caps(&self, codec: GUID) -> Result<(Caps, bool), Error> {
        let max_width = self.cap(codec, NV_ENC_CAPS_WIDTH_MAX);
        if max_width <= 0 {
            return Err(Error::Unsupported(format!("this NVIDIA GPU has no {} encoder", self.plan.codec.name())));
        }
        let caps = Caps {
            max_bframes: self.cap(codec, NV_ENC_CAPS_NUM_MAX_BFRAMES).max(0) as u32,
            // "middle" B-frames as references: 2, or 3 where both modes are offered
            b_pyramid: self.cap(codec, NV_ENC_CAPS_SUPPORT_BFRAME_REF_MODE) & 2 != 0,
            lookahead: self.cap(codec, NV_ENC_CAPS_SUPPORT_LOOKAHEAD) != 0,
            max_lookahead: 31,
            temporal_aq: self.cap(codec, NV_ENC_CAPS_SUPPORT_TEMPORAL_AQ) != 0,
            ten_bit: self.cap(codec, NV_ENC_CAPS_SUPPORT_10BIT_ENCODE) != 0,
            max_width: max_width as u32,
            max_height: self.cap(codec, NV_ENC_CAPS_HEIGHT_MAX).max(0) as u32,
            constant_quality: true,
            multipass: true,
        };
        let asynchronous = self.cap(codec, NV_ENC_CAPS_ASYNC_ENCODE_SUPPORT) != 0;
        Ok((caps, asynchronous))
    }

    /// Takes the preset's configuration, sets the plan over it, and starts the encoder.
    fn configure(&mut self, codec: GUID, asynchronous: bool) -> Result<(), Error> {
        let plan = self.plan.clone();
        let preset = NV_ENC_PRESET_GUIDS[(tuning::nvenc_preset(&plan) - 1) as usize];
        let tuning_info = NV_ENC_TUNING_INFO_HIGH_QUALITY;
        let mut preset_config = zeroed::<NV_ENC_PRESET_CONFIG>();
        preset_config.version = NV_ENC_PRESET_CONFIG_VER;
        preset_config.presetCfg.version = NV_ENC_CONFIG_VER;
        let status = call!(
            self.api,
            nvEncGetEncodePresetConfigEx(self.encoder, codec, preset, tuning_info, &mut *preset_config)
        );
        if status != NV_ENC_SUCCESS {
            return Err(status_error(self.api, self.encoder, "NVENC has no such preset", status));
        }
        *self.config = preset_config.presetCfg;
        let c = &mut *self.config;
        c.version = NV_ENC_CONFIG_VER;
        c.profileGUID = match plan.codec {
            VideoCodec::H264 => match plan.h264_profile {
                H264Profile::Baseline => NV_ENC_H264_PROFILE_BASELINE_GUID,
                H264Profile::Main => NV_ENC_H264_PROFILE_MAIN_GUID,
                H264Profile::High => NV_ENC_H264_PROFILE_HIGH_GUID,
            },
            VideoCodec::Hevc { .. } if plan.ten_bit => NV_ENC_HEVC_PROFILE_MAIN10_GUID,
            VideoCodec::Hevc { .. } => NV_ENC_HEVC_PROFILE_MAIN_GUID,
            _ => NV_ENC_AV1_PROFILE_MAIN_GUID,
        };
        let bframes =
            if plan.codec == VideoCodec::H264 && plan.h264_profile == H264Profile::Baseline { 0 } else { plan.bframes };
        c.gopLength = plan.gop;
        c.frameIntervalP = bframes as i32 + 1;
        set_rate(&mut c.rcParams, &plan, bframes);
        let ref_mode = if plan.b_pyramid && bframes >= 2 {
            NV_ENC_BFRAME_REF_MODE_MIDDLE
        } else {
            NV_ENC_BFRAME_REF_MODE_DISABLED
        };
        let out_depth = if plan.ten_bit { 10 } else { 8 };
        let in_depth = if plan.input_ten_bit { 10 } else { 8 };
        let v = plan.vui;
        // a stream's CBR is padded up to its rate (what platforms expect), B-frames or not (the
        // desktop streams with them over RTMP: the plan's purpose is then Recording); recordings
        // (VBR) and exports aren't
        let filler = plan.purpose != tuning::Use::Export && plan.rate.is_cbr();
        // SAFETY: the union member written is the one for the codec being configured
        unsafe {
            match plan.codec {
                VideoCodec::H264 => {
                    let h = &mut c.encodeCodecConfig.h264Config;
                    h.flags = (h.flags | H264_REPEAT_SPSPPS) & !H264_OUTPUT_AUD & !H264_FILLER_DATA;
                    if filler {
                        h.flags |= H264_FILLER_DATA;
                    }
                    h.idrPeriod = plan.gop;
                    // NV_ENC_LEVEL_H264_41 is 41
                    if let Some(level) = plan.level {
                        h.level = level as u32;
                    }
                    h.chromaFormatIDC = 1;
                    h.useBFramesAsRef = ref_mode;
                    h.outputBitDepth = 8;
                    h.inputBitDepth = 8;
                    set_vui(&mut h.h264VUIParameters, &v);
                }
                VideoCodec::Hevc { .. } => {
                    let h = &mut c.encodeCodecConfig.hevcConfig;
                    h.flags =
                        ((h.flags | HEVC_REPEAT_SPSPPS) & !HEVC_OUTPUT_AUD & !HEVC_CHROMA_MASK & !HEVC_FILLER_DATA)
                            | (1 << HEVC_CHROMA_SHIFT);
                    if filler {
                        h.flags |= HEVC_FILLER_DATA;
                    }
                    h.idrPeriod = plan.gop;
                    // NV_ENC_LEVEL_HEVC_41 is 123: thirty times the level
                    if let Some(level) = plan.level {
                        h.level = level as u32 * 3;
                    }
                    h.useBFramesAsRef = ref_mode;
                    h.outputBitDepth = out_depth;
                    h.inputBitDepth = in_depth;
                    set_vui(&mut h.hevcVUIParameters, &v);
                }
                _ => {
                    let a = &mut c.encodeCodecConfig.av1Config;
                    a.flags = ((a.flags | AV1_REPEAT_SEQ_HDR) & !AV1_DISABLE_SEQ_HDR & !AV1_ANNEXB & !AV1_CHROMA_MASK)
                        | (1 << AV1_CHROMA_SHIFT);
                    a.idrPeriod = plan.gop;
                    a.useBFramesAsRef = ref_mode;
                    a.outputBitDepth = out_depth;
                    a.inputBitDepth = in_depth;
                    a.colorPrimaries = v.primaries as u32;
                    a.transferCharacteristics = v.transfer as u32;
                    a.matrixCoefficients = v.matrix as u32;
                    a.colorRange = v.full_range as u32;
                }
            }
        }
        self.plan.bframes = bframes;

        let i = &mut *self.init;
        i.version = NV_ENC_INITIALIZE_PARAMS_VER;
        i.encodeGUID = codec;
        i.presetGUID = preset;
        i.encodeWidth = plan.width;
        i.encodeHeight = plan.height;
        i.darWidth = plan.width;
        i.darHeight = plan.height;
        i.frameRateNum = plan.fps_num;
        i.frameRateDen = plan.fps_den;
        i.enableEncodeAsync = asynchronous as u32;
        i.enablePTD = 1;
        i.encodeConfig = &mut *self.config;
        i.maxEncodeWidth = plan.width;
        i.maxEncodeHeight = plan.height;
        i.tuningInfo = tuning_info;
        i.bufferFormat = self.format;
        let status = call!(self.api, nvEncInitializeEncoder(self.encoder, &mut *self.init));
        if status != NV_ENC_SUCCESS {
            return Err(status_error(self.api, self.encoder, "NVENC didn't take the settings", status));
        }

        // one output buffer per picture the encoder may hold, and each one's event
        for _ in 0..self.capacity() + 1 {
            let mut create = zeroed::<NV_ENC_CREATE_BITSTREAM_BUFFER>();
            create.version = NV_ENC_CREATE_BITSTREAM_BUFFER_VER;
            let status = call!(self.api, nvEncCreateBitstreamBuffer(self.encoder, &mut *create));
            if status != NV_ENC_SUCCESS {
                return Err(status_error(self.api, self.encoder, "NVENC wouldn't make an output buffer", status));
            }
            let mut output = Output { buffer: create.bitstreamBuffer, event: None };
            if asynchronous {
                let event = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
                    .map_err(|e| Error::Platform { what: "an event for NVENC", status: e.code().0 })?;
                output.event = Some(event);
                self.register_event(event)?;
            }
            self.outputs.push(output);
        }
        if asynchronous {
            let event = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
                .map_err(|e| Error::Platform { what: "an event for NVENC", status: e.code().0 })?;
            self.eos_event = Some(event);
            self.register_event(event)?;
        }
        Ok(())
    }

    fn register_event(&self, event: HANDLE) -> Result<(), Error> {
        let mut params = zeroed::<NV_ENC_EVENT_PARAMS>();
        params.version = NV_ENC_EVENT_PARAMS_VER;
        params.completionEvent = event.0;
        let status = call!(self.api, nvEncRegisterAsyncEvent(self.encoder, &mut *params));
        if status != NV_ENC_SUCCESS {
            return Err(status_error(self.api, self.encoder, "NVENC wouldn't take an event", status));
        }
        Ok(())
    }

    fn register(&mut self, texture: &ID3D11Texture2D) -> Result<*mut c_void, Error> {
        let key = texture.as_raw() as usize;
        if let Some(r) = self.registered.get(&key) {
            return Ok(r.resource);
        }
        let mut reg = zeroed::<NV_ENC_REGISTER_RESOURCE>();
        reg.version = NV_ENC_REGISTER_RESOURCE_VER;
        reg.resourceType = NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX;
        reg.width = self.plan.width;
        reg.height = self.plan.height;
        reg.resourceToRegister = texture.as_raw();
        reg.bufferFormat = self.format;
        reg.bufferUsage = NV_ENC_INPUT_IMAGE;
        let status = call!(self.api, nvEncRegisterResource(self.encoder, &mut *reg));
        if status != NV_ENC_SUCCESS || reg.registeredResource.is_null() {
            return Err(status_error(self.api, self.encoder, "NVENC wouldn't take a picture's texture", status));
        }
        self.registered.insert(key, Registered { _texture: texture.clone(), resource: reg.registeredResource });
        Ok(reg.registeredResource)
    }

    fn unmap(&mut self, id: u64) {
        if let Some(mapped) = self.mapped.remove(&id) {
            let _ = call!(self.api, nvEncUnmapInputResource(self.encoder, mapped));
        }
    }

    /// Takes the picture out of the output at the front of the queue.
    fn lock_front(&mut self, wait: bool) -> Result<Option<Coded>, Error> {
        let Some(&index) = self.queue.front() else { return Ok(None) };
        let asynchronous = self.outputs[index].event.is_some();
        let mut lock = zeroed::<NV_ENC_LOCK_BITSTREAM>();
        lock.version = NV_ENC_LOCK_BITSTREAM_VER;
        lock.outputBitstream = self.outputs[index].buffer;
        // synchronous mode without waiting: "busy" while it isn't done
        lock.flags = (!asynchronous && !wait) as u32;
        let status = call!(self.api, nvEncLockBitstream(self.encoder, &mut *lock));
        if status == NV_ENC_ERR_LOCK_BUSY {
            return Ok(None);
        }
        if status != NV_ENC_SUCCESS {
            return Err(status_error(self.api, self.encoder, "NVENC failed a picture", status));
        }
        let data = if lock.bitstreamBufferPtr.is_null() {
            Vec::new()
        } else {
            unsafe {
                std::slice::from_raw_parts(lock.bitstreamBufferPtr as *const u8, lock.bitstreamSizeInBytes as usize)
            }
            .to_vec()
        };
        let _ = call!(self.api, nvEncUnlockBitstream(self.encoder, self.outputs[index].buffer));
        self.queue.pop_front();
        self.lockable = self.lockable.saturating_sub(1);
        let id = lock.outputTimeStamp;
        self.unmap(id);
        // an AV1 key frame carries the sequence header (it's repeated with every one)
        let keyframe = lock.pictureType == NV_ENC_PIC_TYPE_IDR
            || (self.plan.codec == VideoCodec::Av1 && tuning::av1_sequence_header(&data).is_some());
        Ok(Some(Coded { id, data, keyframe }))
    }
}

/// The plan's rate control over a preset's.
fn set_rate(rc: &mut NV_ENC_RC_PARAMS, plan: &Plan, bframes: u32) {
    rc.version = NV_ENC_RC_PARAMS_VER;
    match plan.rate {
        Rate::Cbr { kbps, buffer_kbits } => {
            rc.rateControlMode = NV_ENC_PARAMS_RC_CBR;
            rc.averageBitRate = kbps.saturating_mul(1000);
            rc.maxBitRate = kbps.saturating_mul(1000);
            rc.vbvBufferSize = buffer_kbits.saturating_mul(1000);
            rc.vbvInitialDelay = rc.vbvBufferSize;
            rc.targetQuality = 0;
            rc.targetQualityLSB = 0;
        }
        Rate::Vbr { kbps, peak_kbps, buffer_kbits } => {
            rc.rateControlMode = NV_ENC_PARAMS_RC_VBR;
            rc.averageBitRate = kbps.saturating_mul(1000);
            rc.maxBitRate = peak_kbps.saturating_mul(1000);
            rc.vbvBufferSize = buffer_kbits.saturating_mul(1000);
            rc.vbvInitialDelay = rc.vbvBufferSize;
            rc.targetQuality = 0;
            rc.targetQualityLSB = 0;
        }
        Rate::Quality { quality, peak_kbps, .. } => {
            // constant quality: VBR with a target quality and no average
            rc.rateControlMode = NV_ENC_PARAMS_RC_VBR;
            rc.averageBitRate = 0;
            rc.maxBitRate = peak_kbps.map_or(0, |p| p.saturating_mul(1000));
            rc.vbvBufferSize = rc.maxBitRate;
            rc.vbvInitialDelay = rc.vbvBufferSize;
            let (whole, fraction) = tuning::nvenc_target_quality(plan.codec, quality);
            rc.targetQuality = whole;
            rc.targetQualityLSB = fraction;
        }
    }
    let mut flags = rc.flags
        & !(RC_ENABLE_AQ | RC_ENABLE_LOOKAHEAD | RC_ENABLE_TEMPORAL_AQ | RC_ZERO_REORDER_DELAY | RC_AQ_STRENGTH_MASK);
    if plan.spatial_aq {
        // the strength left at 0: the driver's own
        flags |= RC_ENABLE_AQ;
    }
    let lookahead = tuning::nvenc_lookahead(&Plan { bframes, ..plan.clone() });
    if lookahead > 0 {
        flags |= RC_ENABLE_LOOKAHEAD;
        rc.lookaheadDepth = lookahead;
    } else {
        rc.lookaheadDepth = 0;
    }
    if plan.temporal_aq && lookahead > 0 {
        flags |= RC_ENABLE_TEMPORAL_AQ;
    }
    if plan.low_latency {
        flags |= RC_ZERO_REORDER_DELAY;
    }
    rc.flags = flags;
    rc.multiPass = match plan.multipass {
        Multipass::Off => NV_ENC_MULTI_PASS_DISABLED,
        Multipass::Quarter => NV_ENC_TWO_PASS_QUARTER_RESOLUTION,
        Multipass::Full => NV_ENC_TWO_PASS_FULL_RESOLUTION,
    };
}

fn set_vui(vui: &mut NV_ENC_CONFIG_H264_VUI_PARAMETERS, v: &tuning::Vui) {
    vui.videoSignalTypePresentFlag = 1;
    // unspecified video format
    vui.videoFormat = 5;
    vui.videoFullRangeFlag = v.full_range as u32;
    vui.colourDescriptionPresentFlag = 1;
    vui.colourPrimaries = v.primaries as u32;
    vui.transferCharacteristics = v.transfer as u32;
    vui.colourMatrix = v.matrix as u32;
}

impl Engine for Nvenc {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn plan(&self) -> &Plan {
        &self.plan
    }

    fn capacity(&self) -> usize {
        4 + self.plan.bframes as usize + tuning::nvenc_lookahead(&self.plan) as usize
    }

    fn submit(&mut self, input: &Input) -> Result<(), Error> {
        if self.drained {
            return Err(Error::Invalid("NVENC was drained"));
        }
        let registered = self.register(&input.texture)?;
        let mut map = zeroed::<NV_ENC_MAP_INPUT_RESOURCE>();
        map.version = NV_ENC_MAP_INPUT_RESOURCE_VER;
        map.registeredResource = registered;
        let status = call!(self.api, nvEncMapInputResource(self.encoder, &mut *map));
        if status != NV_ENC_SUCCESS || map.mappedResource.is_null() {
            return Err(status_error(self.api, self.encoder, "NVENC couldn't map a picture", status));
        }
        let index = self.next_output;
        self.next_output = (self.next_output + 1) % self.outputs.len();
        let mut pic = zeroed::<NV_ENC_PIC_PARAMS>();
        pic.version = NV_ENC_PIC_PARAMS_VER;
        pic.inputWidth = self.plan.width;
        pic.inputHeight = self.plan.height;
        pic.inputPitch = self.plan.width;
        pic.encodePicFlags = if input.keyframe { NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS } else { 0 };
        pic.frameIdx = self.frame_index;
        pic.inputTimeStamp = input.id;
        pic.inputDuration = (self.plan.frame_hns() * 100) as u64;
        pic.inputBuffer = map.mappedResource;
        pic.outputBitstream = self.outputs[index].buffer;
        pic.completionEvent = self.outputs[index].event.map_or(null_mut(), |e| e.0);
        pic.bufferFmt = map.mappedBufferFmt;
        pic.pictureStruct = NV_ENC_PIC_STRUCT_FRAME;
        let status = call!(self.api, nvEncEncodePicture(self.encoder, &mut *pic));
        match status {
            NV_ENC_SUCCESS => {
                self.mapped.insert(input.id, map.mappedResource);
                self.queue.push_back(index);
                self.lockable = self.queue.len();
            }
            NV_ENC_ERR_NEED_MORE_INPUT => {
                self.mapped.insert(input.id, map.mappedResource);
                self.queue.push_back(index);
            }
            _ => {
                let _ = call!(self.api, nvEncUnmapInputResource(self.encoder, map.mappedResource));
                return Err(status_error(self.api, self.encoder, "NVENC refused a picture", status));
            }
        }
        self.frame_index = self.frame_index.wrapping_add(1);
        Ok(())
    }

    fn collect(&mut self, wait_ms: u32) -> Result<Vec<Coded>, Error> {
        let mut out = Vec::new();
        let mut wait = wait_ms;
        while self.lockable > 0 {
            let Some(&index) = self.queue.front() else { break };
            let ready = match self.outputs[index].event {
                Some(event) => (unsafe { WaitForSingleObject(event, wait) }) == WAIT_OBJECT_0,
                None => true,
            };
            if !ready {
                break;
            }
            match self.lock_front(wait > 0)? {
                Some(coded) => out.push(coded),
                None => break,
            }
            wait = 0;
        }
        if out.is_empty() && wait_ms > 0 && self.lockable == 0 && !self.queue.is_empty() {
            // nothing committed yet (B-frames waiting for their reference)
            std::thread::sleep(std::time::Duration::from_millis(wait_ms.min(2) as u64));
        }
        Ok(out)
    }

    fn pending(&self) -> usize {
        self.queue.len()
    }

    fn drain(&mut self) -> Result<(), Error> {
        if self.drained {
            return Ok(());
        }
        self.drained = true;
        let mut pic = zeroed::<NV_ENC_PIC_PARAMS>();
        pic.version = NV_ENC_PIC_PARAMS_VER;
        pic.encodePicFlags = NV_ENC_PIC_FLAG_EOS;
        pic.completionEvent = self.eos_event.map_or(null_mut(), |e| e.0);
        let status = call!(self.api, nvEncEncodePicture(self.encoder, &mut *pic));
        // every output given is committed now
        self.lockable = self.queue.len();
        if status != NV_ENC_SUCCESS {
            return Err(status_error(self.api, self.encoder, "NVENC wouldn't finish the stream", status));
        }
        Ok(())
    }

    fn set_kbps(&mut self, kbps: u32) -> Result<(), Error> {
        self.plan.rate = self.plan.rate.with_kbps(kbps, None);
        let bframes = self.plan.bframes;
        set_rate(&mut self.config.rcParams, &self.plan, bframes);
        let mut re = zeroed::<NV_ENC_RECONFIGURE_PARAMS>();
        re.version = NV_ENC_RECONFIGURE_PARAMS_VER;
        re.reInitEncodeParams = *self.init;
        re.reInitEncodeParams.encodeConfig = &mut *self.config;
        let status = call!(self.api, nvEncReconfigureEncoder(self.encoder, &mut *re));
        if status != NV_ENC_SUCCESS {
            return Err(status_error(self.api, self.encoder, "NVENC didn't take the new bitrate", status));
        }
        Ok(())
    }

    fn header(&mut self) -> Vec<u8> {
        let mut buffer = vec![0u8; 1024];
        let mut size = 0u32;
        let mut payload = zeroed::<NV_ENC_SEQUENCE_PARAM_PAYLOAD>();
        payload.version = NV_ENC_SEQUENCE_PARAM_PAYLOAD_VER;
        payload.inBufferSize = buffer.len() as u32;
        payload.spsppsBuffer = buffer.as_mut_ptr() as *mut c_void;
        payload.outSPSPPSPayloadSize = &mut size;
        if call!(self.api, nvEncGetSequenceParams(self.encoder, &mut *payload)) != NV_ENC_SUCCESS {
            return Vec::new();
        }
        buffer.truncate(size as usize);
        buffer
    }
}

impl Drop for Nvenc {
    fn drop(&mut self) {
        // given up with pictures still inside (B-frames waiting for their reference: an export
        // cancelled): the stream finished and its pictures thrown away first, or unmapping their
        // textures waits for the GPU forever
        if !self.queue.is_empty() && self.drain().is_ok() {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while !self.queue.is_empty() && std::time::Instant::now() < deadline {
                if self.collect(50).is_err() {
                    break;
                }
            }
        }
        let api = self.api;
        let ids: Vec<u64> = self.mapped.keys().copied().collect();
        for id in ids {
            self.unmap(id);
        }
        for (_, r) in self.registered.drain() {
            let _ = call!(api, nvEncUnregisterResource(self.encoder, r.resource));
        }
        let events: Vec<HANDLE> = self.outputs.iter().filter_map(|o| o.event).chain(self.eos_event).collect();
        for event in &events {
            let mut params = zeroed::<NV_ENC_EVENT_PARAMS>();
            params.version = NV_ENC_EVENT_PARAMS_VER;
            params.completionEvent = event.0;
            let _ = call!(api, nvEncUnregisterAsyncEvent(self.encoder, &mut *params));
        }
        for o in &self.outputs {
            let _ = call!(api, nvEncDestroyBitstreamBuffer(self.encoder, o.buffer));
        }
        let _ = call!(api, nvEncDestroyEncoder(self.encoder));
        for event in events {
            let _ = unsafe { CloseHandle(event) };
        }
    }
}

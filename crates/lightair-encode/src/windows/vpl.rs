//! Intel's hardware encoder (Quick Sync) driven through oneVPL 2.x (Intel's MIT headers,
//! API 2.15): H.264, HEVC (Main, Main 10) and AV1 where the GPU has them, on the session's
//! Direct3D 11 device, with the rate control (CBR, VBR, ICQ, look-ahead ICQ, QVBR), look-ahead,
//! B-pyramid, per-block rate control and colour set through the encoder's parameters. The GPU
//! runtime (`libmfx64-gen.dll`, Xe graphics and later) comes with the driver; it's found in
//! the driver store the way Intel's dispatcher finds it, and loaded at run time.
//!
//! Each picture is copied on the GPU into a surface the runtime allocates for the encoder (one
//! texture-to-texture copy, no trip through memory): importing the caller's texture directly is
//! still an experimental part of oneVPL 2.15. Older Intel GPUs (Gen 9–11, the 1.x runtime) are
//! left to Media Foundation.
//!
//! The structures below are the headers' own layouts, checked against their sizes and the
//! offsets of the fields used, as the headers lay them out for 64-bit Windows.

#![allow(non_snake_case, non_camel_case_types, dead_code)]

use std::collections::VecDeque;
use std::ffi::c_void;
use std::mem::{offset_of, size_of};
use std::ptr::null_mut;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D11::{D3D11_BOX, D3D11_TEXTURE2D_DESC, ID3D11Device, ID3D11Texture2D};
use windows::core::Interface;

use super::sdk::{Coded, Engine, Input};
use super::tuning::{self, Caps, Plan, Rate, Use};
use super::vendor::{self, Adapter, Library};
use crate::Error;
use crate::format::{H264Profile, VideoCodec};

// ------------------------------------------------------------------- the headers' definitions

type mfxStatus = i32;
type mfxSession = *mut c_void;
type mfxSyncPoint = *mut c_void;

const MFX_ERR_NONE: mfxStatus = 0;
const MFX_ERR_MORE_DATA: mfxStatus = -10;
const MFX_ERR_NOT_ENOUGH_BUFFER: mfxStatus = -5;
const MFX_WRN_IN_EXECUTION: mfxStatus = 1;
const MFX_WRN_DEVICE_BUSY: mfxStatus = 2;
const MFX_WRN_PARTIAL_ACCELERATION: mfxStatus = 4;
const MFX_WRN_INCOMPATIBLE_VIDEO_PARAM: mfxStatus = 5;

const MFX_ACCEL_MODE_VIA_D3D11: u32 = 0x0300;
const MFX_HANDLE_D3D11_DEVICE: u32 = 3;
const MFX_RESOURCE_DX11_TEXTURE: u32 = 5;

const MFX_CODEC_AVC: u32 = tuning::fourcc(b"AVC ");
const MFX_CODEC_HEVC: u32 = tuning::fourcc(b"HEVC");
const MFX_CODEC_AV1: u32 = tuning::fourcc(b"AV1 ");
const MFX_FOURCC_NV12: u32 = tuning::fourcc(b"NV12");
const MFX_FOURCC_P010: u32 = tuning::fourcc(b"P010");

const MFX_PROFILE_AVC_BASELINE: u16 = 66;
const MFX_PROFILE_AVC_MAIN: u16 = 77;
const MFX_PROFILE_AVC_HIGH: u16 = 100;
const MFX_PROFILE_HEVC_MAIN: u16 = 1;
const MFX_PROFILE_HEVC_MAIN10: u16 = 2;
const MFX_PROFILE_AV1_MAIN: u16 = 1;

const MFX_CHROMAFORMAT_YUV420: u16 = 1;
const MFX_PICSTRUCT_PROGRESSIVE: u16 = 1;
const MFX_IOPATTERN_IN_VIDEO_MEMORY: u16 = 0x01;
const MFX_GOP_CLOSED: u16 = 1;
const MFX_GOP_STRICT: u16 = 2;
const MFX_CODINGOPTION_ON: u16 = 0x10;
const MFX_CODINGOPTION_OFF: u16 = 0x20;
const MFX_B_REF_OFF: u16 = 1;
const MFX_B_REF_PYRAMID: u16 = 2;

const MFX_FRAMETYPE_I: u16 = 0x0001;
const MFX_FRAMETYPE_REF: u16 = 0x0040;
const MFX_FRAMETYPE_IDR: u16 = 0x0080;

const MFX_EXTBUFF_CODING_OPTION: u32 = tuning::fourcc(b"CDOP");
const MFX_EXTBUFF_CODING_OPTION2: u32 = tuning::fourcc(b"CDO2");
const MFX_EXTBUFF_CODING_OPTION3: u32 = tuning::fourcc(b"CDO3");
const MFX_EXTBUFF_VIDEO_SIGNAL_INFO: u32 = tuning::fourcc(b"VSIN");
const _: () = assert!(MFX_EXTBUFF_CODING_OPTION == 1347372099);
const _: () = assert!(MFX_EXTBUFF_VIDEO_SIGNAL_INFO == 1313428310);

#[repr(C)]
#[derive(Clone, Copy)]
struct mfxExtBuffer {
    BufferId: u32,
    BufferSz: u32,
}

/// `mfxFrameInfo` (4-byte packed in the header; every field here is naturally aligned).
#[repr(C)]
#[derive(Clone, Copy)]
struct mfxFrameInfo {
    reserved: [u32; 4],
    ChannelId: u16,
    BitDepthLuma: u16,
    BitDepthChroma: u16,
    Shift: u16,
    FrameId: [u16; 4],
    FourCC: u32,
    Width: u16,
    Height: u16,
    CropX: u16,
    CropY: u16,
    CropW: u16,
    CropH: u16,
    FrameRateExtN: u32,
    FrameRateExtD: u32,
    reserved3: u16,
    AspectRatioW: u16,
    AspectRatioH: u16,
    PicStruct: u16,
    ChromaFormat: u16,
    reserved2: u16,
}
const _: () = assert!(size_of::<mfxFrameInfo>() == 68);
const _: () = assert!(offset_of!(mfxFrameInfo, BitDepthLuma) == 18);
const _: () = assert!(offset_of!(mfxFrameInfo, FourCC) == 32);
const _: () = assert!(offset_of!(mfxFrameInfo, Width) == 36);
const _: () = assert!(offset_of!(mfxFrameInfo, CropW) == 44);
const _: () = assert!(offset_of!(mfxFrameInfo, FrameRateExtN) == 48);
const _: () = assert!(offset_of!(mfxFrameInfo, AspectRatioW) == 58);
const _: () = assert!(offset_of!(mfxFrameInfo, PicStruct) == 62);
const _: () = assert!(offset_of!(mfxFrameInfo, ChromaFormat) == 64);

/// `mfxInfoMFX`, the encoder's member of its union. `InitialDelayInKB`, `TargetKbps` and
/// `MaxKbps` share their places with QPI/QPP/QPB, `ICQQuality` and the AVBR fields.
#[repr(C)]
#[derive(Clone, Copy)]
struct mfxInfoMFX {
    reserved: [u32; 7],
    LowPower: u16,
    BRCParamMultiplier: u16,
    FrameInfo: mfxFrameInfo,
    CodecId: u32,
    CodecProfile: u16,
    CodecLevel: u16,
    NumThread: u16,
    TargetUsage: u16,
    GopPicSize: u16,
    GopRefDist: u16,
    GopOptFlag: u16,
    IdrInterval: u16,
    RateControlMethod: u16,
    InitialDelayInKB: u16,
    BufferSizeInKB: u16,
    TargetKbps: u16,
    MaxKbps: u16,
    NumSlice: u16,
    NumRefFrame: u16,
    EncodedOrder: u16,
}
const _: () = assert!(size_of::<mfxInfoMFX>() == 136);
const _: () = assert!(offset_of!(mfxInfoMFX, LowPower) == 28);
const _: () = assert!(offset_of!(mfxInfoMFX, FrameInfo) == 32);
const _: () = assert!(offset_of!(mfxInfoMFX, CodecId) == 100);
const _: () = assert!(offset_of!(mfxInfoMFX, TargetUsage) == 110);
const _: () = assert!(offset_of!(mfxInfoMFX, RateControlMethod) == 120);
const _: () = assert!(offset_of!(mfxInfoMFX, TargetKbps) == 126);
const _: () = assert!(offset_of!(mfxInfoMFX, EncodedOrder) == 134);

#[repr(C)]
#[derive(Clone, Copy)]
struct mfxVideoParam {
    AllocId: u32,
    reserved: [u32; 2],
    reserved3: u16,
    AsyncDepth: u16,
    mfx: mfxInfoMFX,
    /// the rest of the union (its video-processing member is larger)
    vpp_tail: [u8; 32],
    Protected: u16,
    IOPattern: u16,
    ExtParam: *mut *mut mfxExtBuffer,
    NumExtParam: u16,
    reserved2: u16,
}
const _: () = assert!(size_of::<mfxVideoParam>() == 208);
const _: () = assert!(offset_of!(mfxVideoParam, AsyncDepth) == 14);
const _: () = assert!(offset_of!(mfxVideoParam, mfx) == 16);
const _: () = assert!(offset_of!(mfxVideoParam, Protected) == 184);
const _: () = assert!(offset_of!(mfxVideoParam, IOPattern) == 186);
const _: () = assert!(offset_of!(mfxVideoParam, ExtParam) == 192);
const _: () = assert!(offset_of!(mfxVideoParam, NumExtParam) == 200);

#[repr(C)]
struct mfxBitstream {
    EncryptedData: *mut c_void,
    ExtParam: *mut *mut mfxExtBuffer,
    NumExtParam: u16,
    reserved1: u16,
    CodecId: u32,
    DecodeTimeStamp: i64,
    TimeStamp: u64,
    Data: *mut u8,
    DataOffset: u32,
    DataLength: u32,
    MaxLength: u32,
    PicStruct: u16,
    FrameType: u16,
    DataFlag: u16,
    reserved2: u16,
}
const _: () = assert!(size_of::<mfxBitstream>() == 72);
const _: () = assert!(offset_of!(mfxBitstream, DecodeTimeStamp) == 24);
const _: () = assert!(offset_of!(mfxBitstream, TimeStamp) == 32);
const _: () = assert!(offset_of!(mfxBitstream, Data) == 40);
const _: () = assert!(offset_of!(mfxBitstream, DataLength) == 52);
const _: () = assert!(offset_of!(mfxBitstream, FrameType) == 62);

#[repr(C)]
struct mfxFrameData {
    ExtParam: *mut *mut mfxExtBuffer,
    NumExtParam: u16,
    reserved: [u16; 9],
    MemType: u16,
    PitchHigh: u16,
    TimeStamp: u64,
    FrameOrder: u32,
    Locked: u16,
    Pitch: u16,
    Y: *mut u8,
    UV: *mut u8,
    V: *mut u8,
    A: *mut u8,
    MemId: *mut c_void,
    Corrupted: u16,
    DataFlag: u16,
}
const _: () = assert!(size_of::<mfxFrameData>() == 96);
const _: () = assert!(offset_of!(mfxFrameData, TimeStamp) == 32);
const _: () = assert!(offset_of!(mfxFrameData, FrameOrder) == 40);
const _: () = assert!(offset_of!(mfxFrameData, Y) == 48);
const _: () = assert!(offset_of!(mfxFrameData, MemId) == 80);

#[repr(C)]
struct mfxFrameSurface1 {
    FrameInterface: *mut mfxFrameSurfaceInterface,
    Version: u16,
    reserved1: [u16; 3],
    Info: mfxFrameInfo,
    Data: mfxFrameData,
}
const _: () = assert!(size_of::<mfxFrameSurface1>() == 184);
const _: () = assert!(offset_of!(mfxFrameSurface1, Info) == 16);
const _: () = assert!(offset_of!(mfxFrameSurface1, Data) == 88);

type SurfaceFn = unsafe extern "C" fn(*mut mfxFrameSurface1) -> mfxStatus;

#[repr(C)]
struct mfxFrameSurfaceInterface {
    Context: *mut c_void,
    Version: u16,
    reserved1: [u16; 3],
    AddRef: Option<SurfaceFn>,
    Release: Option<SurfaceFn>,
    GetRefCounter: *const c_void,
    Map: *const c_void,
    Unmap: *const c_void,
    GetNativeHandle: Option<unsafe extern "C" fn(*mut mfxFrameSurface1, *mut *mut c_void, *mut u32) -> mfxStatus>,
    GetDeviceHandle: *const c_void,
    Synchronize: *const c_void,
    OnComplete: *const c_void,
    QueryInterface: *const c_void,
    reserved2: [*mut c_void; 2],
}
const _: () = assert!(size_of::<mfxFrameSurfaceInterface>() == 112);
const _: () = assert!(offset_of!(mfxFrameSurfaceInterface, AddRef) == 16);
const _: () = assert!(offset_of!(mfxFrameSurfaceInterface, Release) == 24);
const _: () = assert!(offset_of!(mfxFrameSurfaceInterface, GetNativeHandle) == 56);
const _: () = assert!(offset_of!(mfxFrameSurfaceInterface, Synchronize) == 72);

#[repr(C)]
struct mfxEncodeCtrl {
    Header: mfxExtBuffer,
    reserved: [u32; 4],
    reserved1: u16,
    MfxNalUnitType: u16,
    SkipFrame: u16,
    QP: u16,
    FrameType: u16,
    NumExtParam: u16,
    NumPayload: u16,
    reserved2: u16,
    ExtParam: *mut *mut mfxExtBuffer,
    Payload: *mut *mut c_void,
}
const _: () = assert!(size_of::<mfxEncodeCtrl>() == 56);
const _: () = assert!(offset_of!(mfxEncodeCtrl, FrameType) == 32);
const _: () = assert!(offset_of!(mfxEncodeCtrl, ExtParam) == 40);

/// A coding-option buffer as its header and its 16-bit fields (each field set by its index:
/// its offset in the header less 8, halved). The 8- and 32-bit fields between are left zero.
#[repr(C)]
#[derive(Clone, Copy)]
struct Options<const N: usize> {
    header: mfxExtBuffer,
    fields: [u16; N],
}

type mfxExtCodingOption = Options<28>;
type mfxExtCodingOption2 = Options<30>;
type mfxExtCodingOption3 = Options<252>;
const _: () = assert!(size_of::<mfxExtCodingOption>() == 64);
const _: () = assert!(size_of::<mfxExtCodingOption2>() == 68);
const _: () = assert!(size_of::<mfxExtCodingOption3>() == 512);

// mfxExtCodingOption: AUDelimiter at 56, PicTimingSEI at 60
const CO_AUD: usize = (56 - 8) / 2;
const CO_PIC_TIMING_SEI: usize = (60 - 8) / 2;
// mfxExtCodingOption2: MBBRC 26, LookAheadDepth 30, RepeatPPS 34, BRefType 36, AdaptiveI 38,
// AdaptiveB 40
const CO2_MBBRC: usize = (26 - 8) / 2;
const CO2_LOOKAHEAD_DEPTH: usize = (30 - 8) / 2;
const CO2_REPEAT_PPS: usize = (34 - 8) / 2;
const CO2_B_REF_TYPE: usize = (36 - 8) / 2;
const CO2_ADAPTIVE_I: usize = (38 - 8) / 2;
const CO2_ADAPTIVE_B: usize = (40 - 8) / 2;
// mfxExtCodingOption3: QVBRQuality 18, LowDelayBRC 166, AdaptiveCQM 186
const CO3_QVBR_QUALITY: usize = (18 - 8) / 2;
const CO3_LOW_DELAY_BRC: usize = (166 - 8) / 2;
const CO3_ADAPTIVE_CQM: usize = (186 - 8) / 2;

#[repr(C)]
#[derive(Clone, Copy)]
struct mfxExtVideoSignalInfo {
    Header: mfxExtBuffer,
    VideoFormat: u16,
    VideoFullRange: u16,
    ColourDescriptionPresent: u16,
    ColourPrimaries: u16,
    TransferCharacteristics: u16,
    MatrixCoefficients: u16,
}
const _: () = assert!(size_of::<mfxExtVideoSignalInfo>() == 20);
const _: () = assert!(offset_of!(mfxExtVideoSignalInfo, MatrixCoefficients) == 18);

#[repr(C)]
#[derive(Clone, Copy)]
struct mfxInitializationParam {
    AccelerationMode: u32,
    reserved: [u16; 3],
    NumExtParam: u16,
    ExtParam: *mut *mut mfxExtBuffer,
    VendorImplID: u32,
    reserved2: [u32; 3],
}
const _: () = assert!(size_of::<mfxInitializationParam>() == 40);
const _: () = assert!(offset_of!(mfxInitializationParam, ExtParam) == 16);
const _: () = assert!(offset_of!(mfxInitializationParam, VendorImplID) == 24);

// ------------------------------------------------------------------- the runtime

type InitializeFn = unsafe extern "C" fn(mfxInitializationParam, *mut mfxSession) -> mfxStatus;
type SessionFn = unsafe extern "C" fn(mfxSession) -> mfxStatus;
type QueryVersionFn = unsafe extern "C" fn(mfxSession, *mut u32) -> mfxStatus;
type SetHandleFn = unsafe extern "C" fn(mfxSession, u32, *mut c_void) -> mfxStatus;
type SyncFn = unsafe extern "C" fn(mfxSession, mfxSyncPoint, u32) -> mfxStatus;
type QueryFn = unsafe extern "C" fn(mfxSession, *mut mfxVideoParam, *mut mfxVideoParam) -> mfxStatus;
type ParamFn = unsafe extern "C" fn(mfxSession, *mut mfxVideoParam) -> mfxStatus;
type EncodeFn = unsafe extern "C" fn(
    mfxSession,
    *mut mfxEncodeCtrl,
    *mut mfxFrameSurface1,
    *mut mfxBitstream,
    *mut mfxSyncPoint,
) -> mfxStatus;
type SurfaceForEncodeFn = unsafe extern "C" fn(mfxSession, *mut *mut mfxFrameSurface1) -> mfxStatus;

struct Fns {
    initialize: InitializeFn,
    close: SessionFn,
    query_version: QueryVersionFn,
    set_handle: SetHandleFn,
    sync: SyncFn,
    query: QueryFn,
    init: ParamFn,
    reset: ParamFn,
    encode_close: SessionFn,
    get_video_param: ParamFn,
    encode: EncodeFn,
    surface_for_encode: SurfaceForEncodeFn,
}

/// The runtime, found from the first Intel GPU asked for (one driver serves them all).
fn runtime(adapter: &Adapter) -> Result<&'static Fns, Error> {
    static FNS: OnceLock<Result<Fns, String>> = OnceLock::new();
    FNS.get_or_init(|| load(adapter.device_id)).as_ref().map_err(|e| Error::Unsupported(e.clone()))
}

fn load(device_id: u32) -> Result<Fns, String> {
    const NAME: &str = "libmfx64-gen.dll";
    let lib = vendor::intel_runtime_folder(device_id)
        .and_then(|folder| Library::load(&format!("{folder}{NAME}")))
        .or_else(|| Library::load(NAME))
        .ok_or("Intel's oneVPL runtime isn't installed (Xe graphics or later, with a current driver)")?;
    macro_rules! get {
        ($name:literal, $ty:ty) => {{
            let f = lib.symbol(concat!($name, "\0").as_bytes()).ok_or(concat!("the oneVPL runtime has no ", $name))?;
            // SAFETY: the runtime's exports have the headers' signatures
            unsafe { std::mem::transmute::<*const c_void, $ty>(f) }
        }};
    }
    Ok(Fns {
        initialize: get!("MFXInitialize", InitializeFn),
        close: get!("MFXClose", SessionFn),
        query_version: get!("MFXQueryVersion", QueryVersionFn),
        set_handle: get!("MFXVideoCORE_SetHandle", SetHandleFn),
        sync: get!("MFXVideoCORE_SyncOperation", SyncFn),
        query: get!("MFXVideoENCODE_Query", QueryFn),
        init: get!("MFXVideoENCODE_Init", ParamFn),
        reset: get!("MFXVideoENCODE_Reset", ParamFn),
        encode_close: get!("MFXVideoENCODE_Close", SessionFn),
        get_video_param: get!("MFXVideoENCODE_GetVideoParam", ParamFn),
        encode: get!("MFXVideoENCODE_EncodeFrameAsync", EncodeFn),
        surface_for_encode: get!("MFXMemory_GetSurfaceForEncode", SurfaceForEncodeFn),
    })
}

fn zeroed<T>() -> Box<T> {
    // SAFETY: every structure here is integers, arrays of them and raw pointers
    unsafe { Box::new(std::mem::zeroed()) }
}

// ------------------------------------------------------------------- the parameters

/// The encoder's parameters and the option buffers they point to (boxed: the pointers stay put).
struct Params {
    vp: mfxVideoParam,
    co: mfxExtCodingOption,
    co2: mfxExtCodingOption2,
    co3: mfxExtCodingOption3,
    vsi: mfxExtVideoSignalInfo,
    ext: [*mut mfxExtBuffer; 4],
}

impl Params {
    fn new(codec: VideoCodec) -> Box<Params> {
        let mut p = zeroed::<Params>();
        p.co.header =
            mfxExtBuffer { BufferId: MFX_EXTBUFF_CODING_OPTION, BufferSz: size_of::<mfxExtCodingOption>() as u32 };
        p.co2.header =
            mfxExtBuffer { BufferId: MFX_EXTBUFF_CODING_OPTION2, BufferSz: size_of::<mfxExtCodingOption2>() as u32 };
        p.co3.header =
            mfxExtBuffer { BufferId: MFX_EXTBUFF_CODING_OPTION3, BufferSz: size_of::<mfxExtCodingOption3>() as u32 };
        p.vsi.Header = mfxExtBuffer {
            BufferId: MFX_EXTBUFF_VIDEO_SIGNAL_INFO,
            BufferSz: size_of::<mfxExtVideoSignalInfo>() as u32,
        };
        p.link(codec);
        p
    }

    /// Points the parameters at their own option buffers (H.264 and HEVC take the first
    /// coding options; AV1 doesn't).
    fn link(self: &mut Box<Self>, codec: VideoCodec) {
        let mut n = 0;
        if codec != VideoCodec::Av1 {
            self.ext[n] = &mut self.co.header;
            n += 1;
        }
        self.ext[n] = &mut self.co2.header;
        self.ext[n + 1] = &mut self.co3.header;
        self.ext[n + 2] = &mut self.vsi.Header;
        self.vp.ExtParam = self.ext.as_mut_ptr();
        self.vp.NumExtParam = (n + 3) as u16;
    }

    /// A copy whose option buffers are its own.
    fn copy(&self, codec: VideoCodec) -> Box<Params> {
        let mut p = zeroed::<Params>();
        p.vp = self.vp;
        p.co = self.co;
        p.co2 = self.co2;
        p.co3 = self.co3;
        p.vsi = self.vsi;
        p.link(codec);
        p
    }

    fn set_rate(&mut self, plan: &Plan) {
        let m = tuning::vpl_multiplier(plan);
        let mfx = &mut self.vp.mfx;
        mfx.BRCParamMultiplier = m;
        mfx.RateControlMethod = tuning::vpl_rate_control(plan.codec, &plan.rate, plan.lookahead);
        let kb = |bits: u64| tuning::vpl_kbps((bits / 8000).min(u32::MAX as u64) as u32, m);
        match plan.rate {
            Rate::Cbr { kbps, .. } => {
                mfx.TargetKbps = tuning::vpl_kbps(kbps, m);
                mfx.MaxKbps = mfx.TargetKbps;
                mfx.BufferSizeInKB = kb(plan.buffer_bits());
                mfx.InitialDelayInKB = mfx.BufferSizeInKB / 2;
            }
            Rate::Vbr { kbps, peak_kbps, .. } => {
                mfx.TargetKbps = tuning::vpl_kbps(kbps, m);
                mfx.MaxKbps = tuning::vpl_kbps(peak_kbps, m);
                mfx.BufferSizeInKB = kb(plan.buffer_bits());
                mfx.InitialDelayInKB = mfx.BufferSizeInKB / 2;
            }
            Rate::Quality { quality, kbps, peak_kbps } => {
                let level = tuning::quality_level(quality, 51) as u16;
                if let Some(peak) = peak_kbps {
                    // quality held under a ceiling
                    mfx.TargetKbps = tuning::vpl_kbps(kbps.min(peak), m);
                    mfx.MaxKbps = tuning::vpl_kbps(peak, m);
                    self.co3.fields[CO3_QVBR_QUALITY] = level;
                } else {
                    // ICQQuality shares TargetKbps's place
                    mfx.TargetKbps = level;
                    mfx.MaxKbps = 0;
                }
                mfx.BufferSizeInKB = 0;
                mfx.InitialDelayInKB = 0;
            }
        }
    }
}

// ------------------------------------------------------------------- the engine

/// One call's output: a bitstream buffer and its sync point.
struct Task {
    buffer: Vec<u8>,
    bs: Box<mfxBitstream>,
    sync: mfxSyncPoint,
}

struct Vpl {
    fns: &'static Fns,
    session: mfxSession,
    device: ID3D11Device,
    params: Box<Params>,
    plan: Plan,
    name: String,
    tasks: Vec<Task>,
    /// Tasks given to the encoder with a sync point, oldest first.
    queue: VecDeque<usize>,
    /// Pictures given and not yet out.
    inside: usize,
    /// Coded pictures taken out while making room.
    stash: Vec<Coded>,
    initialized: bool,
    drained: bool,
}

// The session is used from the session's worker thread only.
unsafe impl Send for Vpl {}

/// Opens oneVPL's encoder on `device` for `plan`.
pub(crate) fn open(device: &ID3D11Device, adapter: &Adapter, mut plan: Plan) -> Result<Box<dyn Engine>, Error> {
    let fns = runtime(adapter)?;
    let codec_id = match plan.codec {
        VideoCodec::H264 => MFX_CODEC_AVC,
        VideoCodec::Hevc { .. } => MFX_CODEC_HEVC,
        VideoCodec::Av1 => MFX_CODEC_AV1,
        c => return Err(Error::Unsupported(format!("oneVPL has no {}", c.name()))),
    };
    let init = mfxInitializationParam {
        AccelerationMode: MFX_ACCEL_MODE_VIA_D3D11,
        reserved: [0; 3],
        NumExtParam: 0,
        ExtParam: null_mut(),
        // Intel's runtime numbers its implementations by adapter
        VendorImplID: adapter.index,
        reserved2: [0; 3],
    };
    let mut session: mfxSession = null_mut();
    let status = unsafe { (fns.initialize)(init, &mut session) };
    if status != MFX_ERR_NONE || session.is_null() {
        return Err(Error::Unsupported(format!("oneVPL wouldn't open a session on this GPU (status {status})")));
    }
    let mut engine = Vpl {
        fns,
        session,
        device: device.clone(),
        params: Params::new(plan.codec),
        plan: plan.clone(),
        name: format!("Quick Sync {} on {}", plan.codec.name(), adapter.name),
        tasks: Vec::new(),
        queue: VecDeque::new(),
        inside: 0,
        stash: Vec::new(),
        initialized: false,
        drained: false,
    };
    // from here a failure closes the session (Drop)
    let mut version = 0u32;
    unsafe { (fns.query_version)(session, &mut version) };
    if version >> 16 < 2 {
        return Err(Error::Unsupported("Intel's runtime here is the 1.x one (Media Foundation is used)".into()));
    }
    let status = unsafe { (fns.set_handle)(session, MFX_HANDLE_D3D11_DEVICE, device.as_raw()) };
    if status != MFX_ERR_NONE {
        return Err(Error::Platform { what: "oneVPL wouldn't take the Direct3D 11 device", status });
    }
    // what Quick Sync has by generation: B-frames and look-ahead everywhere it runs (Xe and
    // later); the parameters' check below corrects the rest
    let caps = Caps {
        max_bframes: 3,
        b_pyramid: true,
        lookahead: true,
        max_lookahead: 100,
        temporal_aq: false,
        ten_bit: !matches!(plan.codec, VideoCodec::H264),
        max_width: 8192,
        max_height: 8192,
        constant_quality: true,
        multipass: false,
    };
    plan.fit(&caps).map_err(|e| Error::Unsupported(format!("oneVPL {}: {e}", plan.codec.name())))?;
    engine.plan = plan;
    engine.configure(codec_id)?;
    tracing::debug!(encoder = %engine.name, plan = ?engine.plan, "oneVPL configured");
    Ok(Box::new(engine))
}

fn align16(v: u32) -> u16 {
    (v.div_ceil(16) * 16).min(u16::MAX as u32) as u16
}

impl Vpl {
    fn configure(&mut self, codec_id: u32) -> Result<(), Error> {
        let p = self.plan.clone();
        let par = &mut self.params;
        par.vp.AsyncDepth = if p.purpose == Use::Live { 1 } else { 4 };
        par.vp.IOPattern = MFX_IOPATTERN_IN_VIDEO_MEMORY;
        let mfx = &mut par.vp.mfx;
        mfx.CodecId = codec_id;
        mfx.CodecProfile = match p.codec {
            VideoCodec::H264 => match p.h264_profile {
                H264Profile::Baseline => MFX_PROFILE_AVC_BASELINE,
                H264Profile::Main => MFX_PROFILE_AVC_MAIN,
                H264Profile::High => MFX_PROFILE_AVC_HIGH,
            },
            VideoCodec::Hevc { .. } if p.ten_bit => MFX_PROFILE_HEVC_MAIN10,
            VideoCodec::Hevc { .. } => MFX_PROFILE_HEVC_MAIN,
            _ => MFX_PROFILE_AV1_MAIN,
        };
        // MFX_LEVEL_AVC_41 is 41, MFX_LEVEL_HEVC_41 is 123 (thirty times the level)
        if let Some(level) = p.level {
            mfx.CodecLevel = match p.codec {
                VideoCodec::Hevc { .. } => level as u16 * 3,
                _ => level as u16,
            };
        }
        // AV1 is coded by the low-power engine only
        if p.codec == VideoCodec::Av1 {
            mfx.LowPower = MFX_CODINGOPTION_ON;
        }
        mfx.TargetUsage = tuning::vpl_target_usage(p.effort);
        let bframes =
            if p.codec == VideoCodec::H264 && p.h264_profile == H264Profile::Baseline { 0 } else { p.bframes };
        mfx.GopPicSize = p.gop.min(u16::MAX as u32) as u16;
        mfx.GopRefDist = bframes as u16 + 1;
        mfx.GopOptFlag = MFX_GOP_CLOSED | if p.purpose == Use::Live { MFX_GOP_STRICT } else { 0 };
        // every intra picture an IDR (H.264 counts from 0, HEVC from 1)
        mfx.IdrInterval = if matches!(p.codec, VideoCodec::Hevc { .. }) { 1 } else { 0 };
        let f = &mut mfx.FrameInfo;
        f.FourCC = if p.input_ten_bit { MFX_FOURCC_P010 } else { MFX_FOURCC_NV12 };
        f.ChromaFormat = MFX_CHROMAFORMAT_YUV420;
        f.BitDepthLuma = if p.input_ten_bit { 10 } else { 8 };
        f.BitDepthChroma = f.BitDepthLuma;
        // P010 keeps its 10 bits at the top of each 16
        f.Shift = p.input_ten_bit as u16;
        f.Width = align16(p.width);
        f.Height = align16(p.height);
        f.CropW = p.width as u16;
        f.CropH = p.height as u16;
        f.FrameRateExtN = p.fps_num;
        f.FrameRateExtD = p.fps_den;
        f.AspectRatioW = 1;
        f.AspectRatioH = 1;
        f.PicStruct = MFX_PICSTRUCT_PROGRESSIVE;
        par.set_rate(&p);

        par.co.fields[CO_AUD] = MFX_CODINGOPTION_OFF;
        par.co.fields[CO_PIC_TIMING_SEI] = MFX_CODINGOPTION_OFF;
        par.co2.fields[CO2_MBBRC] = if p.spatial_aq { MFX_CODINGOPTION_ON } else { MFX_CODINGOPTION_OFF };
        par.co2.fields[CO2_REPEAT_PPS] = MFX_CODINGOPTION_OFF;
        if bframes > 0 {
            par.co2.fields[CO2_B_REF_TYPE] = if p.b_pyramid { MFX_B_REF_PYRAMID } else { MFX_B_REF_OFF };
        }
        if p.lookahead > 0 {
            par.co2.fields[CO2_LOOKAHEAD_DEPTH] = p.lookahead.min(100) as u16;
            par.co2.fields[CO2_ADAPTIVE_I] = MFX_CODINGOPTION_ON;
            par.co2.fields[CO2_ADAPTIVE_B] = MFX_CODINGOPTION_ON;
        }
        if p.purpose == Use::Live {
            par.co3.fields[CO3_LOW_DELAY_BRC] = MFX_CODINGOPTION_ON;
        }
        if p.purpose == Use::Export && p.codec != VideoCodec::Av1 {
            par.co3.fields[CO3_ADAPTIVE_CQM] = MFX_CODINGOPTION_ON;
        }
        let v = p.vui;
        par.vsi.VideoFormat = 5;
        par.vsi.VideoFullRange = v.full_range as u16;
        par.vsi.ColourDescriptionPresent = 1;
        par.vsi.ColourPrimaries = v.primaries as u16;
        par.vsi.TransferCharacteristics = v.transfer as u16;
        par.vsi.MatrixCoefficients = v.matrix as u16;

        // the runtime's check: what it can't do comes back corrected (or refused)
        let mut out = self.params.copy(p.codec);
        let status = unsafe { (self.fns.query)(self.session, &mut self.params.vp, &mut out.vp) };
        if status < 0 {
            return Err(Error::Unsupported(format!(
                "Quick Sync can't make {} with these settings (status {status})",
                p.codec.name()
            )));
        }
        if status == MFX_WRN_INCOMPATIBLE_VIDEO_PARAM {
            tracing::debug!("oneVPL corrected the encoder's settings");
            self.params = out;
        }
        let status = unsafe { (self.fns.init)(self.session, &mut self.params.vp) };
        if status < 0 || status == MFX_WRN_PARTIAL_ACCELERATION {
            return Err(Error::Unsupported(format!(
                "Quick Sync wouldn't start {} at {}×{} (status {status})",
                p.codec.name(),
                p.width,
                p.height
            )));
        }
        self.initialized = true;
        // what it runs with
        let mut actual = self.params.copy(p.codec);
        if unsafe { (self.fns.get_video_param)(self.session, &mut actual.vp) } == MFX_ERR_NONE {
            self.plan.bframes = actual.vp.mfx.GopRefDist.saturating_sub(1) as u32;
            self.plan.lookahead = actual.co2.fields[CO2_LOOKAHEAD_DEPTH] as u32;
        } else {
            self.plan.bframes = bframes;
        }
        let raw = p.width as usize * p.height as usize * if p.input_ten_bit { 3 } else { 2 };
        let size = raw.max(1 << 20);
        for _ in 0..self.capacity() + 1 {
            self.tasks.push(Task { buffer: vec![0; size], bs: zeroed(), sync: null_mut() });
        }
        Ok(())
    }

    fn free_task(&self) -> Option<usize> {
        self.tasks.iter().position(|t| t.sync.is_null())
    }

    /// One encode call with task `index`; `Ok(true)` when the task now holds a picture to come.
    fn encode(
        &mut self,
        ctrl: *mut mfxEncodeCtrl,
        surface: *mut mfxFrameSurface1,
        index: usize,
    ) -> Result<bool, Error> {
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let task = &mut self.tasks[index];
            task.bs.Data = task.buffer.as_mut_ptr();
            task.bs.MaxLength = task.buffer.len() as u32;
            task.bs.DataOffset = 0;
            task.bs.DataLength = 0;
            let status = unsafe { (self.fns.encode)(self.session, ctrl, surface, &mut *task.bs, &mut task.sync) };
            match status {
                MFX_ERR_MORE_DATA => return Ok(false),
                MFX_WRN_DEVICE_BUSY if Instant::now() < deadline => {
                    // the encoder is behind: take what's done, then try again
                    let done = self.take_ready(1)?;
                    self.stash.extend(done);
                    std::thread::sleep(Duration::from_millis(1));
                }
                MFX_ERR_NOT_ENOUGH_BUFFER => {
                    let len = task.buffer.len() * 2;
                    task.buffer.resize(len, 0);
                }
                s if s >= 0 => {
                    if task.sync.is_null() {
                        return Ok(false);
                    }
                    self.queue.push_back(index);
                    return Ok(true);
                }
                s => return Err(Error::Platform { what: "Quick Sync refused a picture", status: s }),
            }
        }
    }

    /// Takes out the finished pictures, waiting up to `wait_ms` for the first.
    fn take_ready(&mut self, wait_ms: u32) -> Result<Vec<Coded>, Error> {
        let mut out = Vec::new();
        let mut wait = wait_ms;
        while let Some(&index) = self.queue.front() {
            let status = unsafe { (self.fns.sync)(self.session, self.tasks[index].sync, wait) };
            if status == MFX_WRN_IN_EXECUTION {
                break;
            }
            self.queue.pop_front();
            let task = &mut self.tasks[index];
            task.sync = null_mut();
            if status < 0 {
                return Err(Error::Platform { what: "Quick Sync failed a picture", status });
            }
            let start = task.bs.DataOffset as usize;
            let end = (start + task.bs.DataLength as usize).min(task.buffer.len());
            let data = task.buffer[start..end].to_vec();
            let kind = task.bs.FrameType;
            let keyframe =
                kind & MFX_FRAMETYPE_IDR != 0 || (self.plan.codec == VideoCodec::Av1 && kind & MFX_FRAMETYPE_I != 0);
            self.inside = self.inside.saturating_sub(1);
            out.push(Coded { id: task.bs.TimeStamp, data, keyframe });
            wait = 0;
        }
        Ok(out)
    }
}

impl Engine for Vpl {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn plan(&self) -> &Plan {
        &self.plan
    }

    fn capacity(&self) -> usize {
        self.params.vp.AsyncDepth as usize + self.plan.bframes as usize + self.plan.lookahead as usize + 2
    }

    fn submit(&mut self, input: &Input) -> Result<(), Error> {
        if self.drained {
            return Err(Error::Invalid("Quick Sync was drained"));
        }
        let Some(index) = self.free_task() else {
            return Err(Error::Unsupported("Quick Sync has no free output".into()));
        };
        let mut surface: *mut mfxFrameSurface1 = null_mut();
        let status = unsafe { (self.fns.surface_for_encode)(self.session, &mut surface) };
        if status != MFX_ERR_NONE || surface.is_null() {
            return Err(Error::Platform { what: "Quick Sync had no surface for a picture", status });
        }
        let release = |surface: *mut mfxFrameSurface1| unsafe {
            if let Some(f) = (*surface).FrameInterface.as_ref().and_then(|i| i.Release) {
                f(surface);
            }
        };
        if let Err(e) = self.copy_in(surface, &input.texture) {
            release(surface);
            return Err(e);
        }
        unsafe {
            (*surface).Data.TimeStamp = input.id;
            (*surface).Data.FrameOrder = input.id as u32;
        }
        let mut ctrl = zeroed::<mfxEncodeCtrl>();
        let ctrl_ptr = if input.keyframe {
            ctrl.FrameType = MFX_FRAMETYPE_I | MFX_FRAMETYPE_REF | MFX_FRAMETYPE_IDR;
            &mut *ctrl as *mut mfxEncodeCtrl
        } else {
            null_mut()
        };
        let result = self.encode(ctrl_ptr, surface, index);
        // the encoder holds its own reference while it reads the picture
        release(surface);
        result?;
        self.inside += 1;
        Ok(())
    }

    fn collect(&mut self, wait_ms: u32) -> Result<Vec<Coded>, Error> {
        let wait = if self.stash.is_empty() { wait_ms } else { 0 };
        let mut out = std::mem::take(&mut self.stash);
        out.extend(self.take_ready(wait)?);
        if out.is_empty() && self.queue.is_empty() && self.inside > 0 && wait_ms > 0 {
            // pictures held for B-frames or look-ahead: nothing to wait on yet
            std::thread::sleep(Duration::from_millis(wait_ms.min(2) as u64));
        }
        Ok(out)
    }

    fn pending(&self) -> usize {
        self.inside + self.stash.len()
    }

    fn drain(&mut self) -> Result<(), Error> {
        if self.drained {
            return Ok(());
        }
        self.drained = true;
        // empty calls until the encoder has nothing more
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let index = match self.free_task() {
                Some(i) => i,
                None if Instant::now() < deadline => {
                    // every output busy: the oldest are taken out and kept for collect
                    let done = self.take_ready(100)?;
                    self.stash.extend(done);
                    continue;
                }
                None => return Err(Error::Platform { what: "Quick Sync didn't finish the stream", status: 0 }),
            };
            if !self.encode(null_mut(), null_mut(), index)? {
                return Ok(());
            }
        }
    }

    fn set_kbps(&mut self, kbps: u32) -> Result<(), Error> {
        self.plan.rate = self.plan.rate.with_kbps(kbps, None);
        if matches!(self.plan.rate, Rate::Quality { .. }) {
            return Ok(());
        }
        let plan = self.plan.clone();
        self.params.set_rate(&plan);
        let status = unsafe { (self.fns.reset)(self.session, &mut self.params.vp) };
        if status < 0 {
            return Err(Error::Platform { what: "Quick Sync didn't take the new bitrate", status });
        }
        Ok(())
    }

    fn header(&mut self) -> Vec<u8> {
        // the headers come in band, with every keyframe
        Vec::new()
    }
}

impl Vpl {
    /// Copies the picture into the runtime's surface, on the GPU.
    fn copy_in(&self, surface: *mut mfxFrameSurface1, source: &ID3D11Texture2D) -> Result<(), Error> {
        let iface = unsafe { (*surface).FrameInterface.as_ref() }
            .ok_or(Error::Unsupported("Quick Sync's surface has no interface".into()))?;
        let native = iface.GetNativeHandle.ok_or(Error::Unsupported("Quick Sync's surface has no texture".into()))?;
        let mut resource: *mut c_void = null_mut();
        let mut kind = 0u32;
        let status = unsafe { native(surface, &mut resource, &mut kind) };
        if status != MFX_ERR_NONE || resource.is_null() || kind != MFX_RESOURCE_DX11_TEXTURE {
            return Err(Error::Unsupported("Quick Sync's surface isn't a Direct3D 11 texture".into()));
        }
        // SAFETY: the runtime keeps the texture alive while the surface is held
        let target = unsafe { ID3D11Texture2D::from_raw_borrowed(&resource) }
            .ok_or(Error::Unsupported("Quick Sync's surface has no texture".into()))?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { target.GetDesc(&mut desc) };
        if desc.ArraySize != 1 {
            return Err(Error::Unsupported("Quick Sync's surfaces are a texture array here".into()));
        }
        let context = unsafe { self.device.GetImmediateContext() }
            .map_err(|e| Error::Platform { what: "no immediate context", status: e.code().0 })?;
        let area = D3D11_BOX { left: 0, top: 0, front: 0, right: self.plan.width, bottom: self.plan.height, back: 1 };
        unsafe { context.CopySubresourceRegion(target, 0, 0, 0, 0, source, 0, Some(&area)) };
        Ok(())
    }
}

impl Drop for Vpl {
    fn drop(&mut self) {
        unsafe {
            if self.initialized {
                (self.fns.encode_close)(self.session);
            }
            (self.fns.close)(self.session);
        }
    }
}

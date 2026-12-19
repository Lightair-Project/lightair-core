//! AMD's hardware encoder driven through its own interface (Advanced Media Framework 1.4.36,
//! AMD's MIT headers): H.264, HEVC (Main, Main 10) and AV1 where the GPU has them, on the
//! session's Direct3D 11 device, the textures wrapped as AMF surfaces (no copy), with the
//! usage, rate control, pre-analysis (look-ahead, temporal and perceptual AQ), B-frames, VBV
//! and colour set as the encoder's properties. `amfrt64.dll` comes with the driver and is
//! loaded at run time.
//!
//! AMF's objects are C++ interfaces; they're called here through their virtual tables, whose
//! slot numbers are the headers' C declarations' (checked against the headers for 64-bit
//! Windows).

#![allow(non_camel_case_types, clippy::upper_case_acronyms)]

use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::mem::{offset_of, size_of};
use std::ptr::null_mut;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::core::{GUID, Interface};

use super::sdk::{Coded, Engine, Input};
use super::tuning::{self, Caps, Multipass, Plan, Rate};
use super::vendor::{Adapter, Library};
use crate::Error;
use crate::format::{H264Profile, VideoCodec};

// ------------------------------------------------------------------- the headers' definitions

type AMF_RESULT = i32;
const AMF_OK: AMF_RESULT = 0;
const AMF_NOT_FOUND: AMF_RESULT = 11;
const AMF_EOF: AMF_RESULT = 23;
const AMF_REPEAT: AMF_RESULT = 24;
const AMF_INPUT_FULL: AMF_RESULT = 25;
const AMF_NEED_MORE_INPUT: AMF_RESULT = 44;

const AMF_SURFACE_NV12: i32 = 1;
const AMF_SURFACE_P010: i32 = 10;
const AMF_DX11_0: i32 = 110;

/// The headers' version Lightair is written against (1.4.36).
const AMF_VERSION: u64 = tuning::amf_version(1, 4, 36, 0);
/// The oldest runtime asked for: AV1 encoding and pre-analysis arrived by 1.4.24.
const AMF_OLDEST: u64 = tuning::amf_version(1, 4, 24, 0);

const AMF_VARIANT_BOOL: i32 = 1;
const AMF_VARIANT_INT64: i32 = 2;
const AMF_VARIANT_SIZE: i32 = 5;
const AMF_VARIANT_RATE: i32 = 7;
const AMF_VARIANT_INTERFACE: i32 = 12;

/// `AMFVariantStruct`: the type, then a 16-byte union (8-byte aligned).
#[repr(C)]
#[derive(Clone, Copy)]
struct Variant {
    kind: i32,
    _pad: u32,
    value: [u64; 2],
}
const _: () = assert!(size_of::<Variant>() == 24);
const _: () = assert!(offset_of!(Variant, value) == 8);

impl Variant {
    fn int(v: i64) -> Variant {
        Variant { kind: AMF_VARIANT_INT64, _pad: 0, value: [v as u64, 0] }
    }

    fn bool(v: bool) -> Variant {
        Variant { kind: AMF_VARIANT_BOOL, _pad: 0, value: [v as u64, 0] }
    }

    /// `AMFSize` (two 32-bit ints) or `AMFRate` (two 32-bit unsigned).
    fn pair(kind: i32, a: u32, b: u32) -> Variant {
        Variant { kind, _pad: 0, value: [a as u64 | ((b as u64) << 32), 0] }
    }

    fn empty() -> Variant {
        Variant { kind: 0, _pad: 0, value: [0, 0] }
    }

    fn as_int(&self) -> Option<i64> {
        match self.kind {
            AMF_VARIANT_INT64 => Some(self.value[0] as i64),
            AMF_VARIANT_BOOL => Some((self.value[0] & 0xFF) as i64),
            _ => None,
        }
    }
}

/// `AMFBuffer`'s interface ID.
const IID_AMF_BUFFER: GUID =
    GUID::from_values(0xb04b7248, 0xb6f0, 0x4321, [0xb6, 0x91, 0xba, 0xa4, 0x74, 0x0f, 0x9f, 0xcb]);

// virtual table slots (AMFInterface 0–2, AMFPropertyStorage 3–12, then each interface's own)
const RELEASE: usize = 1;
const QUERY_INTERFACE: usize = 2;
const SET_PROPERTY: usize = 3;
const GET_PROPERTY: usize = 4;
const FACTORY_CREATE_CONTEXT: usize = 0;
const FACTORY_CREATE_COMPONENT: usize = 1;
const CONTEXT_TERMINATE: usize = 13;
const CONTEXT_INIT_DX11: usize = 18;
const CONTEXT_CREATE_SURFACE_FROM_DX11: usize = 49;
const COMPONENT_INIT: usize = 17;
const COMPONENT_TERMINATE: usize = 19;
const COMPONENT_DRAIN: usize = 20;
const COMPONENT_SUBMIT_INPUT: usize = 22;
const COMPONENT_QUERY_OUTPUT: usize = 23;
const COMPONENT_GET_CAPS: usize = 26;
const DATA_SET_PTS: usize = 19;
const DATA_GET_PTS: usize = 20;
const DATA_SET_DURATION: usize = 21;
const BUFFER_GET_SIZE: usize = 24;
const BUFFER_GET_NATIVE: usize = 25;

/// An AMF object: its first word is its virtual table.
type Obj = *mut c_void;

/// Slot `index` of `obj`'s virtual table, as the function type `F`.
///
/// # Safety
/// `obj` is a live AMF object whose table has that slot with that signature.
unsafe fn slot<F: Copy>(obj: Obj, index: usize) -> F {
    debug_assert_eq!(size_of::<F>(), size_of::<*const c_void>());
    unsafe {
        let table = *(obj as *const *const *const c_void);
        let f = *table.add(index);
        std::mem::transmute_copy(&f)
    }
}

fn release(obj: Obj) {
    if !obj.is_null() {
        unsafe { slot::<unsafe extern "system" fn(Obj) -> i32>(obj, RELEASE)(obj) };
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn set_property(obj: Obj, name: &str, value: Variant) -> AMF_RESULT {
    let name = wide(name);
    unsafe {
        slot::<unsafe extern "system" fn(Obj, *const u16, Variant) -> AMF_RESULT>(obj, SET_PROPERTY)(
            obj,
            name.as_ptr(),
            value,
        )
    }
}

fn get_property(obj: Obj, name: &str) -> Option<Variant> {
    let name = wide(name);
    let mut value = Variant::empty();
    let r = unsafe {
        slot::<unsafe extern "system" fn(Obj, *const u16, *mut Variant) -> AMF_RESULT>(obj, GET_PROPERTY)(
            obj,
            name.as_ptr(),
            &mut value,
        )
    };
    (r == AMF_OK).then_some(value)
}

fn amf_error(what: &'static str, status: AMF_RESULT) -> Error {
    Error::Platform { what, status }
}

// ------------------------------------------------------------------- the runtime

struct Runtime {
    factory: Obj,
}

// The factory is created once and only read after; AMF's objects are free-threaded.
unsafe impl Send for Runtime {}
unsafe impl Sync for Runtime {}

fn runtime() -> Result<&'static Runtime, Error> {
    static RUNTIME: OnceLock<Result<Runtime, String>> = OnceLock::new();
    RUNTIME.get_or_init(load).as_ref().map_err(|e| Error::Unsupported(e.clone()))
}

fn load() -> Result<Runtime, String> {
    let lib = Library::load("amfrt64.dll").ok_or("the AMD driver's media runtime isn't installed")?;
    let query = lib.symbol(b"AMFQueryVersion\0").ok_or("no AMFQueryVersion")?;
    let init = lib.symbol(b"AMFInit\0").ok_or("no AMFInit")?;
    // SAFETY: the runtime's exports have these signatures (core/Factory.h)
    let query: unsafe extern "C" fn(*mut u64) -> AMF_RESULT = unsafe { std::mem::transmute(query) };
    let init: unsafe extern "C" fn(u64, *mut Obj) -> AMF_RESULT = unsafe { std::mem::transmute(init) };
    let mut version = 0u64;
    if unsafe { query(&mut version) } != AMF_OK {
        return Err("the AMD media runtime didn't say its version".into());
    }
    if version < AMF_OLDEST {
        return Err(format!(
            "the AMD media runtime is {}.{}.{}; Lightair needs 1.4.24 or later (update the driver)",
            version >> 48,
            (version >> 32) & 0xFFFF,
            (version >> 16) & 0xFFFF
        ));
    }
    let mut factory: Obj = null_mut();
    let status = unsafe { init(version.min(AMF_VERSION), &mut factory) };
    if status != AMF_OK || factory.is_null() {
        return Err(format!("the AMD media runtime wouldn't start (status {status})"));
    }
    Ok(Runtime { factory })
}

// ------------------------------------------------------------------- the encoder's properties

/// One codec's property names (each encoder names its own).
struct Names {
    component: &'static str,
    usage: &'static str,
    profile: &'static str,
    quality_preset: &'static str,
    frame_size: &'static str,
    frame_rate: &'static str,
    rate_control: &'static str,
    target_bitrate: &'static str,
    peak_bitrate: &'static str,
    vbv_size: &'static str,
    vbv_fullness: &'static str,
    qvbr_level: &'static str,
    enforce_hrd: &'static str,
    filler: &'static str,
    skip_frame: &'static str,
    pre_analysis: &'static str,
    /// The pre-encode pass (two-pass rate control); H.264 takes it as an integer.
    pre_encode: &'static str,
    pre_encode_int: bool,
    low_latency: Option<&'static str>,
    bit_depth: Option<&'static str>,
    in_profile: &'static str,
    out_profile: &'static str,
    in_transfer: &'static str,
    out_transfer: &'static str,
    in_primaries: &'static str,
    out_primaries: &'static str,
    /// Full range: a boolean (H.264, AV1) or 0/1 (HEVC).
    range: &'static str,
    range_int: bool,
    force_type: &'static str,
    force_key: i64,
    /// Headers with a forced keyframe.
    force_headers: &'static [&'static str],
    extradata: &'static str,
    output_type: &'static str,
    output_key: i64,
    /// The coded picture's own presentation time on the output, where the encoder sets one:
    /// with B-pictures the output's `GetPts` follows the output order, not the picture's.
    output_pts: Option<&'static str>,
    gop: &'static str,
    /// Where the encoder writes its parameter sets.
    header_mode: Option<(&'static str, bool)>,
    b_pattern: Option<&'static str>,
    /// How long `QueryOutput` blocks waiting for a picture (ms).
    query_timeout: &'static str,
}

const H264: Names = Names {
    component: "AMFVideoEncoderVCE_AVC",
    usage: "Usage",
    profile: "Profile",
    quality_preset: "QualityPreset",
    frame_size: "FrameSize",
    frame_rate: "FrameRate",
    rate_control: "RateControlMethod",
    target_bitrate: "TargetBitrate",
    peak_bitrate: "PeakBitrate",
    vbv_size: "VBVBufferSize",
    vbv_fullness: "InitialVBVBufferFullness",
    qvbr_level: "QvbrQualityLevel",
    enforce_hrd: "EnforceHRD",
    filler: "FillerDataEnable",
    skip_frame: "RateControlSkipFrameEnable",
    pre_analysis: "EnablePreAnalysis",
    pre_encode: "RateControlPreanalysisEnable",
    pre_encode_int: true,
    low_latency: Some("LowLatencyInternal"),
    bit_depth: None,
    in_profile: "InColorProfile",
    out_profile: "OutColorProfile",
    in_transfer: "InColorTransferChar",
    out_transfer: "OutColorTransferChar",
    in_primaries: "InColorPrimaries",
    out_primaries: "OutColorPrimaries",
    range: "FullRangeColor",
    range_int: false,
    force_type: "ForcePictureType",
    force_key: 2,
    force_headers: &["InsertSPS", "InsertPPS"],
    extradata: "ExtraData",
    output_type: "OutputDataType",
    output_key: 0,
    output_pts: Some("PresentationTimeStamp"),
    gop: "IDRPeriod",
    // parameter sets every GOP (a count of frames)
    header_mode: Some(("HeaderInsertionSpacing", false)),
    b_pattern: Some("BPicturesPattern"),
    query_timeout: "QueryTimeout",
};

const HEVC: Names = Names {
    component: "AMFVideoEncoderHW_HEVC",
    usage: "HevcUsage",
    profile: "HevcProfile",
    quality_preset: "HevcQualityPreset",
    frame_size: "HevcFrameSize",
    frame_rate: "HevcFrameRate",
    rate_control: "HevcRateControlMethod",
    target_bitrate: "HevcTargetBitrate",
    peak_bitrate: "HevcPeakBitrate",
    vbv_size: "HevcVBVBufferSize",
    vbv_fullness: "HevcInitialVBVBufferFullness",
    qvbr_level: "HevcQvbrQualityLevel",
    enforce_hrd: "HevcEnforceHRD",
    filler: "HevcFillerDataEnable",
    skip_frame: "HevcRateControlSkipFrameEnable",
    pre_analysis: "HevcEnablePreAnalysis",
    pre_encode: "HevcRateControlPreAnalysisEnable",
    pre_encode_int: false,
    low_latency: Some("LowLatencyInternal"),
    bit_depth: Some("HevcColorBitDepth"),
    in_profile: "HevcInColorProfile",
    out_profile: "HevcOutColorProfile",
    in_transfer: "HevcInColorTransferChar",
    out_transfer: "HevcOutColorTransferChar",
    in_primaries: "HevcInColorPrimaries",
    out_primaries: "HevcOutColorPrimaries",
    range: "HevcNominalRange",
    range_int: true,
    force_type: "HevcForcePictureType",
    force_key: 2,
    force_headers: &["HevcInsertHeader"],
    extradata: "HevcExtraData",
    output_type: "HevcOutputDataType",
    output_key: 0,
    output_pts: None,
    gop: "HevcGOPSize",
    // IDR-aligned headers
    header_mode: Some(("HevcHeaderInsertionMode", true)),
    b_pattern: None,
    query_timeout: "HevcQueryTimeout",
};

const AV1: Names = Names {
    component: "AMFVideoEncoderHW_AV1",
    usage: "Av1Usage",
    profile: "Av1Profile",
    quality_preset: "Av1QualityPreset",
    frame_size: "Av1FrameSize",
    frame_rate: "Av1FrameRate",
    rate_control: "Av1RateControlMethod",
    target_bitrate: "Av1TargetBitrate",
    peak_bitrate: "Av1PeakBitrate",
    vbv_size: "Av1VBVBufferSize",
    vbv_fullness: "Av1InitialVBVBufferFullness",
    qvbr_level: "Av1QvbrQualityLevel",
    enforce_hrd: "Av1EnforceHRD",
    filler: "Av1FillerData",
    skip_frame: "Av1RateControlSkipFrameEnable",
    pre_analysis: "Av1EnablePreAnalysis",
    pre_encode: "Av1RateControlPreEncode",
    pre_encode_int: false,
    low_latency: None,
    bit_depth: Some("Av1ColorBitDepth"),
    in_profile: "Av1InputColorProfile",
    out_profile: "Av1OutputColorProfile",
    in_transfer: "Av1InputColorTransferChar",
    out_transfer: "Av1OutputColorTransferChar",
    in_primaries: "Av1InputColorPrimaries",
    out_primaries: "Av1OutputColorPrimaries",
    range: "Av1NominalRange",
    range_int: false,
    force_type: "Av1ForceFrameType",
    force_key: 1,
    force_headers: &["Av1ForceInsertSequenceHeader"],
    extradata: "Av1ExtraData",
    output_type: "Av1OutputFrameType",
    output_key: 0,
    output_pts: None,
    gop: "Av1GOPSize",
    // the sequence header with every key frame
    header_mode: Some(("Av1HeaderInsertionMode", true)),
    b_pattern: Some("Av1BPicturesPattern"),
    query_timeout: "Av1QueryTimeout",
};

fn names(codec: VideoCodec) -> Option<&'static Names> {
    match codec {
        VideoCodec::H264 => Some(&H264),
        VideoCodec::Hevc { .. } => Some(&HEVC),
        VideoCodec::Av1 => Some(&AV1),
        _ => None,
    }
}

// ------------------------------------------------------------------- the engine

struct Amf {
    context: Obj,
    component: Obj,
    names: &'static Names,
    plan: Plan,
    name: String,
    /// Presentation times (100 ns) of pictures inside, to their ids.
    ids: HashMap<i64, u64>,
    /// Coded pictures taken out while making room for an input.
    ready: VecDeque<Coded>,
    inside: usize,
    drained: bool,
    /// Coded pictures whose time matched no picture inside (dropped).
    unmatched: u64,
}

// AMF's objects are free-threaded; the engine is used from one worker thread.
unsafe impl Send for Amf {}

/// Opens AMF's encoder on `device` for `plan`.
pub(crate) fn open(device: &ID3D11Device, adapter: &Adapter, mut plan: Plan) -> Result<Box<dyn Engine>, Error> {
    let rt = runtime()?;
    let names = names(plan.codec).ok_or(Error::Unsupported(format!("AMF has no {}", plan.codec.name())))?;
    let mut context: Obj = null_mut();
    let r = unsafe {
        slot::<unsafe extern "system" fn(Obj, *mut Obj) -> AMF_RESULT>(rt.factory, FACTORY_CREATE_CONTEXT)(
            rt.factory,
            &mut context,
        )
    };
    if r != AMF_OK || context.is_null() {
        return Err(amf_error("AMF wouldn't make a context", r));
    }
    let mut engine = Amf {
        context,
        component: null_mut(),
        names,
        plan: plan.clone(),
        name: format!("AMF {} on {}", plan.codec.name(), adapter.name),
        ids: HashMap::new(),
        ready: VecDeque::new(),
        inside: 0,
        drained: false,
        unmatched: 0,
    };
    // from here a failure terminates what was made (Drop)
    let r = unsafe {
        slot::<unsafe extern "system" fn(Obj, *mut c_void, i32) -> AMF_RESULT>(context, CONTEXT_INIT_DX11)(
            context,
            device.as_raw(),
            AMF_DX11_0,
        )
    };
    if r != AMF_OK {
        return Err(amf_error("AMF wouldn't take the Direct3D 11 device", r));
    }
    let id = wide(names.component);
    let mut component: Obj = null_mut();
    let r = unsafe {
        slot::<unsafe extern "system" fn(Obj, Obj, *const u16, *mut Obj) -> AMF_RESULT>(
            rt.factory,
            FACTORY_CREATE_COMPONENT,
        )(rt.factory, context, id.as_ptr(), &mut component)
    };
    if r != AMF_OK || component.is_null() {
        return Err(Error::Unsupported(format!("this AMD GPU has no {} encoder (status {r})", plan.codec.name())));
    }
    engine.component = component;
    let caps = engine.caps();
    plan.fit(&caps).map_err(|e| Error::Unsupported(format!("AMF {}: {e}", plan.codec.name())))?;
    engine.plan = plan;
    engine.configure()?;
    tracing::debug!(encoder = %engine.name, plan = ?engine.plan, "AMF configured");
    Ok(Box::new(engine))
}

impl Amf {
    /// What the encoder says it can do.
    fn caps(&self) -> Caps {
        let mut caps_obj: Obj = null_mut();
        let r = unsafe {
            slot::<unsafe extern "system" fn(Obj, *mut Obj) -> AMF_RESULT>(self.component, COMPONENT_GET_CAPS)(
                self.component,
                &mut caps_obj,
            )
        };
        let read = |name: &str| -> Option<i64> {
            if caps_obj.is_null() { None } else { get_property(caps_obj, name).and_then(|v| v.as_int()) }
        };
        let (bframes, pre_analysis, ten_bit) = match self.plan.codec {
            VideoCodec::H264 => (read("BFrames").unwrap_or(0) != 0, read("PreAnalysis"), false),
            // HEVC here has no B-frames; Main 10 when its highest profile is
            VideoCodec::Hevc { .. } => (false, read("HevcPreAnalysis"), read("HevcMaxProfile").unwrap_or(1) >= 2),
            // AV1 (RDNA 3 and later) is 10-bit; B-frames on RDNA 4, tried when set
            _ => (true, read("Av1PreAnalysis"), true),
        };
        if r == AMF_OK {
            release(caps_obj);
        }
        Caps {
            max_bframes: if bframes { 3 } else { 0 },
            b_pyramid: bframes,
            lookahead: pre_analysis.unwrap_or(1) != 0,
            max_lookahead: 40,
            temporal_aq: pre_analysis.unwrap_or(1) != 0,
            ten_bit,
            max_width: 0,
            max_height: 0,
            constant_quality: true,
            multipass: true,
        }
    }

    /// Sets a property; `false` when the encoder doesn't take it (logged).
    fn set(&self, name: &str, value: Variant) -> bool {
        let r = set_property(self.component, name, value);
        if r != AMF_OK {
            tracing::debug!(property = name, status = r, "AMF didn't take a property");
        }
        r == AMF_OK
    }

    /// Sets a property the encode can't do without.
    fn require(&self, name: &'static str, value: Variant) -> Result<(), Error> {
        match set_property(self.component, name, value) {
            AMF_OK => Ok(()),
            AMF_NOT_FOUND => Err(Error::Unsupported(format!("AMF has no {name}"))),
            r => Err(amf_error("AMF didn't take the settings", r)),
        }
    }

    fn configure(&mut self) -> Result<(), Error> {
        let n = self.names;
        let p = self.plan.clone();
        // the usage first: it sets every other property's default
        let usage = tuning::amf_usage(p.codec, &p);
        if !self.set(n.usage, Variant::int(usage)) {
            // an older runtime without the high-quality usage: transcoding's
            self.require(n.usage, Variant::int(0))?;
        }
        // QueryOutput returns at once when no picture is ready: the worker polls it itself, and
        // the high-quality usages' own default (50 ms) held each picture that long, so live
        // encodes kept up with about 18 frames a second
        self.set(n.query_timeout, Variant::int(0));
        let profile = match p.codec {
            VideoCodec::H264 => match p.h264_profile {
                H264Profile::Baseline => 66,
                H264Profile::Main => 77,
                H264Profile::High => 100,
            },
            VideoCodec::Hevc { .. } if p.ten_bit => 2,
            _ => 1,
        };
        self.require(n.profile, Variant::int(profile))?;
        // AMF's levels: 41 for H.264 4.1, 123 for HEVC 4.1 (thirty times it); the encoder's own
        // when it refuses one
        if let Some(level) = p.level {
            let (name, value) = match p.codec {
                VideoCodec::H264 => ("ProfileLevel", level as i64),
                _ => ("HevcProfileLevel", level as i64 * 3),
            };
            if !matches!(p.codec, VideoCodec::Av1) && !self.set(name, Variant::int(value)) {
                tracing::warn!(level, "AMF didn't take the level; its own instead");
            }
        }
        if let Some(depth) = n.bit_depth {
            self.require(depth, Variant::int(if p.ten_bit { 10 } else { 8 }))?;
        }
        self.require(n.frame_size, Variant::pair(AMF_VARIANT_SIZE, p.width, p.height))?;
        self.require(n.frame_rate, Variant::pair(AMF_VARIANT_RATE, p.fps_num, p.fps_den))?;
        self.set(n.quality_preset, Variant::int(tuning::amf_quality_preset(p.codec, p.effort)));
        if p.codec == VideoCodec::Av1 {
            // the picture exactly the asked size (older firmware pads to 64×16)
            self.set("Av1AlignmentMode", Variant::int(3));
        }
        if let Some(ll) = n.low_latency {
            self.set(ll, Variant::bool(p.low_latency));
        }

        // keyframes: the GOP, and the headers with each
        self.require(n.gop, Variant::int(p.gop as i64))?;
        if matches!(p.codec, VideoCodec::Hevc { .. }) {
            self.set("HevcGOPSPerIDR", Variant::int(1));
        }
        if let Some((mode, aligned)) = n.header_mode {
            self.set(mode, Variant::int(if aligned { 2 } else { p.gop as i64 }));
        }

        // B-frames
        let mut bframes = 0;
        if let Some(pattern) = n.b_pattern
            && p.bframes > 0
            && self.set(pattern, Variant::int(p.bframes as i64))
        {
            match p.codec {
                VideoCodec::H264 => {
                    // the pattern alone leaves the most B-pictures in a row at its default, 0: an
                    // encoder that won't take this makes none
                    if self.set("MaxConsecutiveBPictures", Variant::int(p.bframes as i64)) {
                        bframes = p.bframes;
                        self.set("BReferenceEnable", Variant::bool(p.b_pyramid));
                    }
                }
                _ => {
                    bframes = p.bframes;
                    self.set("Av1MaxConsecutiveBPictures", Variant::int(p.bframes as i64));
                }
            }
        }
        self.plan.bframes = bframes;

        // rate control
        self.require(n.rate_control, Variant::int(tuning::amf_rate_control(p.codec, &p.rate)))?;
        self.apply_rate(&p.rate)?;
        // every picture coded (no skipping to save bits)
        self.set(n.skip_frame, Variant::bool(false));
        let cbr = p.rate.is_cbr();
        self.set(n.enforce_hrd, Variant::bool(cbr));
        self.set(n.filler, Variant::bool(cbr));
        if p.multipass != Multipass::Off && !matches!(p.rate, Rate::Quality { .. }) {
            let v = if n.pre_encode_int { Variant::int(1) } else { Variant::bool(true) };
            self.set(n.pre_encode, v);
        }

        // adaptive quantisation: pre-analysis (look-ahead, temporal and perceptual AQ) when
        // looking ahead, else the encoder's own variance-based AQ
        let pre_analysis = p.lookahead > 0 && self.set(n.pre_analysis, Variant::bool(true));
        if pre_analysis {
            self.set("PALookAheadBufferDepth", Variant::int(p.lookahead as i64));
            self.set("PATemporalAQMode", Variant::int(if p.temporal_aq { 1 } else { 0 }));
            self.set("PAPerceptualAQMode", Variant::int(if p.spatial_aq { 1 } else { 0 }));
        } else {
            self.plan.lookahead = 0;
            self.plan.temporal_aq = false;
        }
        match p.codec {
            VideoCodec::H264 => self.set("EnableVBAQ", Variant::bool(p.spatial_aq && !pre_analysis)),
            VideoCodec::Hevc { .. } => self.set("HevcEnableVBAQ", Variant::bool(p.spatial_aq && !pre_analysis)),
            _ => self.set("Av1AQMode", Variant::int((p.spatial_aq && !pre_analysis) as i64)),
        };

        // colour: the input is already YCbCr in the plan's matrix and range
        let v = p.vui;
        let profile = tuning::amf_color_profile(&v);
        self.set(n.in_profile, Variant::int(profile));
        self.set(n.out_profile, Variant::int(profile));
        self.set(n.in_transfer, Variant::int(v.transfer as i64));
        self.set(n.out_transfer, Variant::int(v.transfer as i64));
        self.set(n.in_primaries, Variant::int(v.primaries as i64));
        self.set(n.out_primaries, Variant::int(v.primaries as i64));
        self.set(n.range, if n.range_int { Variant::int(v.full_range as i64) } else { Variant::bool(v.full_range) });

        let format = if p.input_ten_bit { AMF_SURFACE_P010 } else { AMF_SURFACE_NV12 };
        let r = unsafe {
            slot::<unsafe extern "system" fn(Obj, i32, i32, i32) -> AMF_RESULT>(self.component, COMPONENT_INIT)(
                self.component,
                format,
                p.width as i32,
                p.height as i32,
            )
        };
        if r != AMF_OK {
            return Err(Error::Unsupported(format!(
                "AMF {} didn't take {}×{} (status {r})",
                p.codec.name(),
                p.width,
                p.height
            )));
        }
        Ok(())
    }

    fn apply_rate(&self, rate: &Rate) -> Result<(), Error> {
        let n = self.names;
        let kbps = |k: u32| Variant::int(k as i64 * 1000);
        match *rate {
            Rate::Cbr { kbps: k, buffer_kbits } => {
                self.require(n.target_bitrate, kbps(k))?;
                self.set(n.peak_bitrate, kbps(k));
                self.set(n.vbv_size, kbps(buffer_kbits));
            }
            Rate::Vbr { kbps: k, peak_kbps, buffer_kbits } => {
                self.require(n.target_bitrate, kbps(k))?;
                self.set(n.peak_bitrate, kbps(peak_kbps));
                self.set(n.vbv_size, kbps(buffer_kbits));
            }
            Rate::Quality { quality, kbps: k, peak_kbps } => {
                self.require(n.qvbr_level, Variant::int(tuning::quality_level(quality, 51) as i64))?;
                let peak = tuning::ceiling_kbps(k, peak_kbps);
                self.set(n.target_bitrate, kbps(k));
                self.set(n.peak_bitrate, kbps(peak));
                self.set(n.vbv_size, kbps(peak));
            }
        }
        self.set(n.vbv_fullness, Variant::int(64));
        Ok(())
    }

    /// Takes out what the encoder has; `Ok(true)` when it said the stream ended.
    fn query(&mut self) -> Result<bool, Error> {
        loop {
            let mut data: Obj = null_mut();
            let r = unsafe {
                slot::<unsafe extern "system" fn(Obj, *mut Obj) -> AMF_RESULT>(self.component, COMPONENT_QUERY_OUTPUT)(
                    self.component,
                    &mut data,
                )
            };
            match r {
                AMF_OK if !data.is_null() => {
                    let coded = self.read(data);
                    release(data);
                    if let Some(c) = coded {
                        self.ready.push_back(c);
                    }
                }
                AMF_OK | AMF_REPEAT | AMF_NEED_MORE_INPUT => return Ok(false),
                AMF_EOF => {
                    self.inside = 0;
                    return Ok(true);
                }
                r => return Err(amf_error("AMF failed a picture", r)),
            }
        }
    }

    /// A coded picture's bytes, time and kind.
    fn read(&mut self, data: Obj) -> Option<Coded> {
        let mut buffer: Obj = null_mut();
        let r = unsafe {
            slot::<unsafe extern "system" fn(Obj, *const GUID, *mut Obj) -> AMF_RESULT>(data, QUERY_INTERFACE)(
                data,
                &IID_AMF_BUFFER,
                &mut buffer,
            )
        };
        if r != AMF_OK || buffer.is_null() {
            return None;
        }
        let size = unsafe { slot::<unsafe extern "system" fn(Obj) -> usize>(buffer, BUFFER_GET_SIZE)(buffer) };
        let native =
            unsafe { slot::<unsafe extern "system" fn(Obj) -> *mut c_void>(buffer, BUFFER_GET_NATIVE)(buffer) };
        let mut bytes = if native.is_null() {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(native as *const u8, size) }.to_vec()
        };
        if self.plan.codec == VideoCodec::Av1 {
            // the encoder pads AV1 to whole 8×8 blocks whatever its alignment mode
            tuning::av1_set_frame_size(&mut bytes, self.plan.width, self.plan.height);
        }
        let pts =
            self.names.output_pts.and_then(|name| get_property(buffer, name)).and_then(|v| v.as_int()).unwrap_or_else(
                || unsafe { slot::<unsafe extern "system" fn(Obj) -> i64>(buffer, DATA_GET_PTS)(buffer) },
            );
        let kind = get_property(buffer, self.names.output_type).and_then(|v| v.as_int());
        release(buffer);
        self.inside = self.inside.saturating_sub(1);
        let Some(id) = self.ids.remove(&pts) else {
            // a time no picture inside has: the encoder's output times aren't the inputs'
            self.unmatched += 1;
            if self.unmatched.is_power_of_two() {
                tracing::warn!(encoder = %self.name, pts, dropped = self.unmatched, "AMF coded a picture with a time no input had; dropped");
            }
            return None;
        };
        let keyframe = kind == Some(self.names.output_key)
            || (self.plan.codec == VideoCodec::Av1 && tuning::av1_sequence_header(&bytes).is_some());
        Some(Coded { id, data: bytes, keyframe })
    }
}

impl Engine for Amf {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn plan(&self) -> &Plan {
        &self.plan
    }

    fn capacity(&self) -> usize {
        // AMF's own input queue is 16 deep
        (4 + self.plan.bframes + self.plan.lookahead) as usize
    }

    fn submit(&mut self, input: &Input) -> Result<(), Error> {
        if self.drained {
            return Err(Error::Invalid("AMF was drained"));
        }
        let mut surface: Obj = null_mut();
        let r = unsafe {
            slot::<unsafe extern "system" fn(Obj, *mut c_void, *mut Obj, *mut c_void) -> AMF_RESULT>(
                self.context,
                CONTEXT_CREATE_SURFACE_FROM_DX11,
            )(self.context, input.texture.as_raw(), &mut surface, null_mut())
        };
        if r != AMF_OK || surface.is_null() {
            return Err(amf_error("AMF couldn't wrap a picture's texture", r));
        }
        let pts = input.pts_ns.div_euclid(100);
        unsafe {
            slot::<unsafe extern "system" fn(Obj, i64)>(surface, DATA_SET_PTS)(surface, pts);
            slot::<unsafe extern "system" fn(Obj, i64)>(surface, DATA_SET_DURATION)(surface, self.plan.frame_hns());
        }
        if input.keyframe {
            set_property(surface, self.names.force_type, Variant::int(self.names.force_key));
            for h in self.names.force_headers {
                set_property(surface, h, Variant::bool(true));
            }
        }
        self.ids.insert(pts, input.id);
        let deadline = Instant::now() + Duration::from_secs(1);
        let result = loop {
            let r = unsafe {
                slot::<unsafe extern "system" fn(Obj, Obj) -> AMF_RESULT>(self.component, COMPONENT_SUBMIT_INPUT)(
                    self.component,
                    surface,
                )
            };
            match r {
                AMF_OK | AMF_NEED_MORE_INPUT => break Ok(()),
                AMF_INPUT_FULL if Instant::now() < deadline => {
                    // room is made by taking outputs
                    if let Err(e) = self.query() {
                        break Err(e);
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                r => break Err(amf_error("AMF refused a picture", r)),
            }
        };
        // the encoder holds its own reference while it reads the picture
        release(surface);
        match result {
            Ok(()) => {
                self.inside += 1;
                Ok(())
            }
            Err(e) => {
                self.ids.remove(&pts);
                Err(e)
            }
        }
    }

    fn collect(&mut self, wait_ms: u32) -> Result<Vec<Coded>, Error> {
        let deadline = Instant::now() + Duration::from_millis(wait_ms as u64);
        loop {
            self.query()?;
            if !self.ready.is_empty() || self.inside == 0 || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(self.ready.drain(..).collect())
    }

    fn pending(&self) -> usize {
        self.inside + self.ready.len()
    }

    fn drain(&mut self) -> Result<(), Error> {
        if self.drained {
            return Ok(());
        }
        self.drained = true;
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let r = unsafe {
                slot::<unsafe extern "system" fn(Obj) -> AMF_RESULT>(self.component, COMPONENT_DRAIN)(self.component)
            };
            match r {
                AMF_OK => return Ok(()),
                AMF_INPUT_FULL if Instant::now() < deadline => {
                    self.query()?;
                    std::thread::sleep(Duration::from_millis(1));
                }
                r => return Err(amf_error("AMF wouldn't finish the stream", r)),
            }
        }
    }

    fn set_kbps(&mut self, kbps: u32) -> Result<(), Error> {
        self.plan.rate = self.plan.rate.with_kbps(kbps, None);
        let rate = self.plan.rate;
        self.apply_rate(&rate)
    }

    fn header(&mut self) -> Vec<u8> {
        let Some(v) = get_property(self.component, self.names.extradata) else { return Vec::new() };
        if v.kind != AMF_VARIANT_INTERFACE || v.value[0] == 0 {
            return Vec::new();
        }
        let obj = v.value[0] as Obj;
        let mut buffer: Obj = null_mut();
        let r = unsafe {
            slot::<unsafe extern "system" fn(Obj, *const GUID, *mut Obj) -> AMF_RESULT>(obj, QUERY_INTERFACE)(
                obj,
                &IID_AMF_BUFFER,
                &mut buffer,
            )
        };
        let mut out = Vec::new();
        if r == AMF_OK && !buffer.is_null() {
            let size = unsafe { slot::<unsafe extern "system" fn(Obj) -> usize>(buffer, BUFFER_GET_SIZE)(buffer) };
            let native =
                unsafe { slot::<unsafe extern "system" fn(Obj) -> *mut c_void>(buffer, BUFFER_GET_NATIVE)(buffer) };
            if !native.is_null() {
                out = unsafe { std::slice::from_raw_parts(native as *const u8, size) }.to_vec();
            }
            release(buffer);
        }
        // the variant held a reference of its own
        release(obj);
        if self.plan.codec == VideoCodec::Av1 {
            tuning::av1_set_frame_size(&mut out, self.plan.width, self.plan.height);
        }
        out
    }
}

impl Drop for Amf {
    fn drop(&mut self) {
        unsafe {
            if !self.component.is_null() {
                slot::<unsafe extern "system" fn(Obj) -> AMF_RESULT>(self.component, COMPONENT_TERMINATE)(
                    self.component,
                );
                release(self.component);
            }
            if !self.context.is_null() {
                slot::<unsafe extern "system" fn(Obj) -> AMF_RESULT>(self.context, CONTEXT_TERMINATE)(self.context);
                release(self.context);
            }
        }
    }
}

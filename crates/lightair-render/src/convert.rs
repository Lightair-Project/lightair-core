//! Decoded pictures made RGBA on the GPU, at the decoder's precision: what a hardware decoder
//! wrote (an IOSurface's planes on macOS, through [`crate::texture`]) or what a software decoder
//! gave (uploaded from memory, [`upload`]) goes through the same shader.
//!
//! - **Samples** are read exactly (integer textures): 8-bit, 10-bit (P010/P210, in the high bits
//!   of 16), 16-bit (4:4:4 with alpha).
//! - **Range and matrix** from the picture's colour (ITU-T H.273 code points): BT.601, BT.709,
//!   BT.2020, SMPTE 240M, FCC; limited or full range. Unspecified: BT.709 for HD and larger,
//!   BT.601 below ([`lightair_media::Colour::or_default_for`]).
//! - **Chroma** upsampled bilinearly where its samples sit: co-sited on the left for 4:2:0 and
//!   4:2:2 (H.264/HEVC's default, chroma location type 0), centred vertically; top-left (type 2)
//!   when the stream says so.
//! - **Transfer**: SDR is shown as it is (its R'G'B' are the canvas's); a picture whose primaries
//!   aren't BT.709's (BT.2020, Display P3; not SD's, shown as BT.709 as players do) is converted in linear light,
//!   taking the canvas's sRGB curve as the SDR decoding. **HDR** (PQ, HLG) is tone-mapped onto the
//!   SDR canvas: PQ's nits, or HLG through the BT.2100 reference OOTF at 1000 nits (system gamma
//!   1.2), are divided by BT.2408's 203-nit SDR white, then **extended Reinhard on luminance**
//!   (`L·(1 + L/W²)/(1 + L)`, W the content's peak, 1000 nits unless known) brings the peak to
//!   white without clipping, keeping hue; then BT.2020 to BT.709 primaries and the sRGB curve.
//! - **Rotation and mirroring** (a phone's portrait video), in the same pass.
//! - **Scaling** in linear light, Lanczos-3 (separable, two passes, the kernel widened by the step
//!   when shrinking), on premultiplied alpha at 16-bit float.
//! - **Out**: `Rgba16Float` for drawing (straight alpha, sRGB-encoded colours, as the compositor's
//!   picture layers take them), or `Rgba8Unorm` with ordered dithering for reading back.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use lightair_media::Colour;
use lightair_media::decode::{CpuImage, PixelFormat};

/// Where chroma samples sit relative to luma (H.273 chroma location types).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Siting {
    /// On the first luma column, between rows (type 0: H.264, HEVC, MPEG-2's default).
    #[default]
    Left,
    /// Between columns and rows (type 1: MPEG-1, JPEG).
    Center,
    /// On the first luma sample (type 2: often BT.2020/HDR).
    TopLeft,
}

/// How a picture is to be converted.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Spec {
    pub colour: Colour,
    pub siting: Siting,
    /// Quarter turns clockwise to show it upright.
    pub turns: u8,
    /// Mirrored left to right before turning.
    pub flip: bool,
    /// The size to scale to (after turning); `None` keeps the picture's own.
    pub out: Option<(u32, u32)>,
    /// HDR content's peak in nits (1000 when unknown).
    pub peak_nits: f32,
}

impl Spec {
    /// A picture of `size` with `colour`, shown as it is.
    pub fn new(colour: Colour, size: (u32, u32)) -> Spec {
        Spec {
            colour: colour.or_default_for(size.0, size.1),
            siting: Siting::Left,
            turns: 0,
            flip: false,
            out: None,
            peak_nits: 1000.0,
        }
    }

    /// The size the picture is shown at: turned, then scaled.
    pub fn shown(&self, coded: (u32, u32)) -> (u32, u32) {
        self.out.unwrap_or(if self.turns % 2 == 1 { (coded.1, coded.0) } else { coded })
    }
}

/// How a picture's samples are laid out in its textures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// R'G'B'A, 16-bit float, straight alpha (one `Rgba16Float` texture).
    RgbaFloat,
    /// R'G'B'A 8-bit (one `Rgba8Uint` texture); `bgra`: stored B, G, R, A.
    Rgba8 { bgra: bool },
    /// Y, then interleaved CbCr (`R8Uint` + `Rg8Uint`, or `R16Uint` + `Rg16Uint`): `depth` bits in
    /// the high bits of each sample, chroma subsampled by `sub` (1 or 2 across and down).
    Biplanar { depth: u8, container: u8, sub: (u8, u8) },
    /// Y, Cb, Cr and perhaps A in planes of their own (`R8Uint` or `R16Uint`), `depth` bits in the
    /// low bits.
    Planar { depth: u8, sub: (u8, u8), alpha: bool },
    /// A, Y, Cb, Cr per pixel, 16-bit each (one `Rgba16Uint` texture), video-range Y'CbCr and
    /// full-range alpha.
    Aycc16,
    /// Y0, Cb, Y1, Cr for each pair of pixels (YUY2, Y210, Y216: Direct3D's packed 4:2:2), one
    /// texture of half the width (`Rgba8Unorm` or `Rgba16Unorm`, sampled as normalised values),
    /// `depth` bits in the high bits of each `container`-bit sample.
    Packed422 { depth: u8, container: u8 },
    /// Cb, Y, Cr, A per pixel (Y410, Y416), or Cr, Cb, Y, A (AYUV: `ayuv`), one texture of the
    /// picture's size (sampled as normalised values); `depth` bits in the low bits. Shown
    /// opaque: a decoder's alpha channel isn't picture.
    Packed444 { depth: u8, ayuv: bool },
}

/// A picture's samples on the GPU, ready to convert.
pub struct Planes {
    pub kind: Kind,
    /// The coded picture's size (luma).
    pub size: (u32, u32),
    pub textures: Vec<wgpu::Texture>,
    /// The part of each texture that is the plane (a multi-planar texture is given once per
    /// plane); empty: all of each.
    pub aspects: Vec<wgpu::TextureAspect>,
}

/// Kr and Kb of an H.273 matrix.
fn kr_kb(matrix: u8) -> (f32, f32) {
    match matrix {
        5 | 6 => (0.299, 0.114),
        4 => (0.30, 0.11),
        7 => (0.212, 0.087),
        9 | 10 => (0.2627, 0.0593),
        _ => (0.2126, 0.0722),
    }
}

/// Y'CbCr to R'G'B', by rows.
fn ycbcr_matrix(matrix: u8) -> [[f32; 3]; 3] {
    let (kr, kb) = kr_kb(matrix);
    let kg = 1.0 - kr - kb;
    [
        [1.0, 0.0, 2.0 * (1.0 - kr)],
        [1.0, -2.0 * kb * (1.0 - kb) / kg, -2.0 * kr * (1.0 - kr) / kg],
        [1.0, 2.0 * (1.0 - kb), 0.0],
    ]
}

/// The chromaticities (x, y) of red, green, blue and white for an H.273 primaries code; `None`
/// for BT.709 itself, for what isn't known, and for standard definition's 525- and 625-line
/// primaries (codes 5, 6, 7): close to BT.709's, and shown as BT.709 by players and cameras
/// alike, so converting them would only make SD video look unlike it does everywhere else.
fn primaries(code: u8) -> Option<[(f64, f64); 4]> {
    const D65: (f64, f64) = (0.3127, 0.3290);
    Some(match code {
        9 => [(0.708, 0.292), (0.170, 0.797), (0.131, 0.046), D65],
        11 | 12 => [(0.680, 0.320), (0.265, 0.690), (0.150, 0.060), D65],
        _ => return None,
    })
}

type M3 = [[f64; 3]; 3];

fn mul(a: &M3, b: &M3) -> M3 {
    let mut m = [[0.0; 3]; 3];
    for i in 0..3 {
        for j in 0..3 {
            m[i][j] = (0..3).map(|k| a[i][k] * b[k][j]).sum();
        }
    }
    m
}

fn inverse(m: &M3) -> M3 {
    let [[a, b, c], [d, e, f], [g, h, i]] = *m;
    let det = a * (e * i - f * h) - b * (d * i - f * g) + c * (d * h - e * g);
    let k = 1.0 / det;
    [
        [(e * i - f * h) * k, (c * h - b * i) * k, (b * f - c * e) * k],
        [(f * g - d * i) * k, (a * i - c * g) * k, (c * d - a * f) * k],
        [(d * h - e * g) * k, (b * g - a * h) * k, (a * e - b * d) * k],
    ]
}

/// Linear RGB in these primaries to CIE XYZ.
fn to_xyz(p: &[(f64, f64); 4]) -> M3 {
    let xyz = |(x, y): (f64, f64)| [x / y, 1.0, (1.0 - x - y) / y];
    let (r, g, b, w) = (xyz(p[0]), xyz(p[1]), xyz(p[2]), xyz(p[3]));
    let m = [[r[0], g[0], b[0]], [r[1], g[1], b[1]], [r[2], g[2], b[2]]];
    let inv = inverse(&m);
    let s: Vec<f64> = (0..3).map(|i| (0..3).map(|k| inv[i][k] * w[k]).sum()).collect();
    [
        [m[0][0] * s[0], m[0][1] * s[1], m[0][2] * s[2]],
        [m[1][0] * s[0], m[1][1] * s[1], m[1][2] * s[2]],
        [m[2][0] * s[0], m[2][1] * s[1], m[2][2] * s[2]],
    ]
}

/// Linear RGB in an H.273 primaries code's primaries to BT.709's; `None` when they're BT.709's
/// (or unknown).
pub fn gamut_to_bt709(code: u8) -> Option<[[f32; 3]; 3]> {
    let p = primaries(code)?;
    let bt709 = [(0.640, 0.330), (0.300, 0.600), (0.150, 0.060), (0.3127, 0.3290)];
    let m = mul(&inverse(&to_xyz(&bt709)), &to_xyz(&p));
    Some(m.map(|r| r.map(|v| v as f32)))
}

/// Normalising code values: (Y offset, Y scale, C offset, C scale) at `depth` bits.
fn range(depth: u8, full: bool) -> [f32; 4] {
    let k = (1u64 << depth.saturating_sub(8)) as f32;
    if full {
        let max = ((1u64 << depth) - 1) as f32;
        [0.0, 1.0 / max, (1u64 << (depth - 1)) as f32, 1.0 / max]
    } else {
        [16.0 * k, 1.0 / (219.0 * k), 128.0 * k, 1.0 / (224.0 * k)]
    }
}

const FLAG_LINEAR_OUT: u32 = 1;
const FLAG_GAMUT: u32 = 2;
const FLAG_ALPHA: u32 = 4;
const FLAG_DITHER: u32 = 8;
const FLAG_SWAP_RB: u32 = 16;
const FLAG_EXTENDED: u32 = 32;

/// What a picture is converted for when it's drawn into an HDR canvas: HDR content kept (not
/// tone-mapped onto SDR) up to the canvas's peak, `white_nits` being the canvas's 1.0, SDR
/// content as it is; values past SDR white and colours outside BT.709 (negative) kept, written
/// sRGB-encoded with the curve mirrored, for a 16-bit float texture.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HdrTarget {
    pub white_nits: f32,
    pub peak_nits: f32,
}

/// The convert pass's uniforms (the layout of `Params` in convert.wgsl).
fn params(planes: &Planes, spec: &Spec, linear_out: bool, dither: bool, hdr: Option<HdrTarget>) -> Vec<u8> {
    let c = spec.colour.or_default_for(planes.size.0, planes.size.1);
    let m = ycbcr_matrix(c.matrix);
    let (depth, shift, kind, sub, mut flags) = match planes.kind {
        Kind::RgbaFloat => (8, 0, 0u32, (1, 1), FLAG_ALPHA),
        Kind::Rgba8 { bgra } => (8, 0, 4, (1, 1), FLAG_ALPHA | if bgra { FLAG_SWAP_RB } else { 0 }),
        Kind::Biplanar { depth, container, sub } => (depth, container - depth, 1, sub, 0),
        Kind::Planar { depth, sub, alpha } => (depth, 0, 2, sub, if alpha { FLAG_ALPHA } else { 0 }),
        Kind::Aycc16 => (16, 0, 3, (1, 1), FLAG_ALPHA),
        Kind::Packed422 { depth, container } => (depth, container - depth, 5, (2, 1), 0),
        Kind::Packed444 { depth, .. } => (depth, 0, 6, (1, 1), 0),
    };
    let r = range(depth, c.full_range);
    let alpha_scale = 1.0 / ((1u64 << depth) - 1) as f32;
    let gamut = gamut_to_bt709(c.primaries);
    if gamut.is_some() {
        flags |= FLAG_GAMUT;
    }
    if linear_out {
        flags |= FLAG_LINEAR_OUT;
    }
    if dither {
        flags |= FLAG_DITHER;
    }
    if hdr.is_some() {
        flags |= FLAG_EXTENDED;
    }
    let g = gamut.unwrap_or([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]);
    // where chroma sample 0 sits, in luma pixels
    let site_x = if sub.0 == 2 && spec.siting == Siting::Center { 1.0 } else { 0.5 };
    let site_y = if sub.1 == 2 && spec.siting != Siting::TopLeft { 1.0 } else { 0.5 };
    let transfer = match c.transfer {
        16 => 1u32,
        18 => 2,
        // linear light, 1.0 being SDR white (a 16-bit float capture of an HDR display)
        8 => 3,
        _ => 0,
    };
    let peak = if spec.peak_nits > 0.0 { spec.peak_nits } else { 1000.0 };
    // SDR white: the canvas's for an HDR canvas, else BT.2408's
    let white = hdr.map_or(SDR_WHITE_NITS, |h| h.white_nits.max(1.0));
    let canvas_peak = hdr.map_or(0.0, |h| h.peak_nits.max(h.white_nits) / h.white_nits.max(1.0));
    let f: [f32; 44] = [
        m[0][0],
        m[0][1],
        m[0][2],
        0.0,
        m[1][0],
        m[1][1],
        m[1][2],
        0.0,
        m[2][0],
        m[2][1],
        m[2][2],
        0.0,
        r[0],
        r[1],
        r[2],
        r[3],
        g[0][0],
        g[0][1],
        g[0][2],
        0.0,
        g[1][0],
        g[1][1],
        g[1][2],
        0.0,
        g[2][0],
        g[2][1],
        g[2][2],
        0.0,
        planes.size.0 as f32,
        planes.size.1 as f32,
        sub.0 as f32,
        sub.1 as f32,
        site_x,
        site_y,
        alpha_scale,
        0.0,
        // the peak in SDR-white units (HLG's peak is its reference display's), SDR white in nits,
        // HLG's system gamma, HLG's display peak
        (if transfer == 2 { 1000.0 } else { peak }) / white,
        white,
        1.2,
        1000.0,
        // an HDR canvas's peak in SDR-white units
        canvas_peak,
        0.0,
        0.0,
        0.0,
    ];
    // planes sampled as normalised values (Direct3D's decoded pictures): the scale back to codes
    let scale = planes.textures.first().map_or(0, |t| norm_scale(t.format()));
    let ayuv = matches!(planes.kind, Kind::Packed444 { ayuv: true, .. }) as u32;
    let u: [u32; 8] = [kind, shift as u32, transfer, flags, spec.turns as u32 % 4, spec.flip as u32, ayuv, scale];
    let mut out = Vec::with_capacity(208);
    for v in f {
        out.extend_from_slice(&v.to_le_bytes());
    }
    for v in u {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

/// What a normalised sample is multiplied by to give its integer code (0: the texture holds
/// integers).
fn norm_scale(format: wgpu::TextureFormat) -> u32 {
    use wgpu::TextureFormat as F;
    match format {
        F::R8Unorm | F::Rg8Unorm | F::Rgba8Unorm | F::NV12 => 255,
        F::R16Unorm | F::Rg16Unorm | F::Rgba16Unorm | F::P010 => 65535,
        F::Rgb10a2Unorm => 1023,
        _ => 0,
    }
}

/// How the planes' samples are read in the shader.
const LOAD_UINT: &str = "fn ld(t: texture_2d<u32>, c: vec2<i32>) -> vec4<u32> { return textureLoad(t, c, 0); }";
const LOAD_NORM: &str = "fn ld(t: texture_2d<f32>, c: vec2<i32>) -> vec4<u32> { \
    return vec4<u32>(round(textureLoad(t, c, 0) * f32(p.turn.w))); }";

/// BT.2408's reference white for SDR content shown in an HDR signal.
const SDR_WHITE_NITS: f32 = 203.0;

/// The pipelines and scratch textures for one device.
struct Converter {
    device: wgpu::Device,
    queue: wgpu::Queue,
    convert_layout: wgpu::BindGroupLayout,
    resample_layout: wgpu::BindGroupLayout,
    convert_module: wgpu::ShaderModule,
    /// The same with planes of normalised samples (`Unorm` formats).
    convert_layout_norm: wgpu::BindGroupLayout,
    convert_module_norm: wgpu::ShaderModule,
    convert_pipes_norm: HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>,
    resample_module: wgpu::ShaderModule,
    convert_pipes: HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>,
    resample_pipes: HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>,
    /// Linear-light pictures between passes, by size.
    scratch: HashMap<(u32, u32, u8), wgpu::Texture>,
    blank_u: wgpu::Texture,
    blank_f: wgpu::Texture,
}

static CONVERTERS: LazyLock<Mutex<Vec<Converter>>> = LazyLock::new(Default::default);

fn tex_entry(binding: u32, sample_type: wgpu::TextureSampleType) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type,
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

fn uniform_entry() -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding: 0,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

fn blank(device: &wgpu::Device, format: wgpu::TextureFormat) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("convert-blank"),
        size: wgpu::Extent3d { width: 1, height: 1, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    })
}

/// The HDR transfer functions (PQ and HLG, both ways) and the highlight roll-off, as WGSL:
/// prepended to any shader that converts HDR, so they're written once.
pub const HDR_WGSL: &str = include_str!("hdr.wgsl");

impl Converter {
    fn new(device: &wgpu::Device, queue: &wgpu::Queue) -> Converter {
        let common = include_str!("convert_common.wgsl");
        let convert_src = include_str!("convert.wgsl");
        let convert_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("convert"),
            source: wgpu::ShaderSource::Wgsl(format!("{common}\n{HDR_WGSL}\n{LOAD_UINT}\n{convert_src}").into()),
        });
        let convert_module_norm = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("convert-norm"),
            source: wgpu::ShaderSource::Wgsl(
                format!(
                    "{common}\n{HDR_WGSL}\n{LOAD_NORM}\n{}",
                    convert_src.replace("texture_2d<u32>", "texture_2d<f32>")
                )
                .into(),
            ),
        });
        let resample_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("resample"),
            source: wgpu::ShaderSource::Wgsl(format!("{common}\n{}", include_str!("resample.wgsl")).into()),
        });
        let u = wgpu::TextureSampleType::Uint;
        let convert_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("convert"),
            entries: &[
                uniform_entry(),
                tex_entry(1, u),
                tex_entry(2, u),
                tex_entry(3, u),
                tex_entry(4, u),
                tex_entry(5, wgpu::TextureSampleType::Float { filterable: false }),
            ],
        });
        let f = wgpu::TextureSampleType::Float { filterable: false };
        let convert_layout_norm = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("convert-norm"),
            entries: &[
                uniform_entry(),
                tex_entry(1, f),
                tex_entry(2, f),
                tex_entry(3, f),
                tex_entry(4, f),
                tex_entry(5, f),
            ],
        });
        let resample_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("resample"),
            entries: &[uniform_entry(), tex_entry(1, wgpu::TextureSampleType::Float { filterable: false })],
        });
        Converter {
            device: device.clone(),
            queue: queue.clone(),
            convert_layout,
            resample_layout,
            convert_module,
            convert_layout_norm,
            convert_module_norm,
            convert_pipes_norm: HashMap::new(),
            resample_module,
            convert_pipes: HashMap::new(),
            resample_pipes: HashMap::new(),
            scratch: HashMap::new(),
            blank_u: blank(device, wgpu::TextureFormat::R8Uint),
            blank_f: blank(device, wgpu::TextureFormat::Rgba16Float),
        }
    }

    fn pipeline(&mut self, resample: bool, norm: bool, format: wgpu::TextureFormat) -> wgpu::RenderPipeline {
        let (pipes, module, layout, entry) = if resample {
            (&mut self.resample_pipes, &self.resample_module, &self.resample_layout, "resample")
        } else if norm {
            (&mut self.convert_pipes_norm, &self.convert_module_norm, &self.convert_layout_norm, "convert")
        } else {
            (&mut self.convert_pipes, &self.convert_module, &self.convert_layout, "convert")
        };
        pipes
            .entry(format)
            .or_insert_with(|| {
                let pl = self.device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some(entry),
                    bind_group_layouts: &[Some(layout)],
                    immediate_size: 0,
                });
                self.device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some(entry),
                    layout: Some(&pl),
                    vertex: wgpu::VertexState {
                        module,
                        entry_point: Some("vs"),
                        buffers: &[],
                        compilation_options: Default::default(),
                    },
                    fragment: Some(wgpu::FragmentState {
                        module,
                        entry_point: Some(entry),
                        targets: &[Some(wgpu::ColorTargetState {
                            format,
                            blend: None,
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                        compilation_options: Default::default(),
                    }),
                    primitive: Default::default(),
                    depth_stencil: None,
                    multisample: Default::default(),
                    multiview_mask: None,
                    cache: None,
                })
            })
            .clone()
    }

    fn target(&self, size: (u32, u32), format: wgpu::TextureFormat) -> wgpu::Texture {
        self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("lightair-converted"),
            size: wgpu::Extent3d { width: size.0, height: size.1, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        })
    }

    fn scratch(&mut self, size: (u32, u32), n: u8) -> wgpu::Texture {
        if let Some(t) = self.scratch.get(&(size.0, size.1, n)) {
            return t.clone();
        }
        // a few sizes at a time
        if self.scratch.len() > 8 {
            self.scratch.clear();
        }
        let t = self.target(size, wgpu::TextureFormat::Rgba16Float);
        self.scratch.insert((size.0, size.1, n), t.clone());
        t
    }

    fn uniform(&self, bytes: &[u8]) -> wgpu::Buffer {
        let b = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("convert-params"),
            size: bytes.len() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.queue.write_buffer(&b, 0, bytes);
        b
    }

    fn pass(
        enc: &mut wgpu::CommandEncoder,
        pipe: &wgpu::RenderPipeline,
        group: &wgpu::BindGroup,
        target: &wgpu::Texture,
    ) {
        let view = target.create_view(&Default::default());
        let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("convert"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        pass.set_pipeline(pipe);
        pass.set_bind_group(0, group, &[]);
        pass.draw(0..3, 0..1);
    }

    #[allow(clippy::too_many_arguments)]
    fn resample_pass(
        &mut self,
        enc: &mut wgpu::CommandEncoder,
        from: &wgpu::Texture,
        to: &wgpu::Texture,
        axis: u32,
        last: bool,
        dither: bool,
        extended: bool,
    ) {
        let mut bytes = Vec::with_capacity(32);
        for v in [from.width() as f32, from.height() as f32, to.width() as f32, to.height() as f32] {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        for v in [axis, last as u32, dither as u32, extended as u32] {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        let ub = self.uniform(&bytes);
        let view = from.create_view(&Default::default());
        let group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("resample"),
            layout: &self.resample_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: ub.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&view) },
            ],
        });
        let pipe = self.pipeline(true, false, to.format());
        Self::pass(enc, &pipe, &group, to);
    }

    fn convert(
        &mut self,
        planes: &Planes,
        spec: &Spec,
        format: wgpu::TextureFormat,
        reuse: Option<&wgpu::Texture>,
        hdr: Option<HdrTarget>,
    ) -> Option<wgpu::Texture> {
        let (w, h) = planes.size;
        if w == 0 || h == 0 {
            return None;
        }
        let turned = if spec.turns % 2 == 1 { (h, w) } else { (w, h) };
        let out = spec.out.unwrap_or(turned);
        if out.0 == 0 || out.1 == 0 {
            return None;
        }
        let dither = !matches!(format, wgpu::TextureFormat::Rgba16Float | wgpu::TextureFormat::Rgba32Float);
        let final_tex = match reuse {
            Some(t) if (t.width(), t.height()) == out && t.format() == format => t.clone(),
            _ => self.target(out, format),
        };
        let scale = out != turned;
        let first = if scale { self.scratch(turned, 0) } else { final_tex.clone() };
        // (an HDR canvas's pictures only into float)
        let hdr = hdr.filter(|_| !dither);
        let ub = self.uniform(&params(planes, spec, scale, dither && !scale, hdr));
        let ext = hdr.is_some();
        let views: Vec<wgpu::TextureView> = planes
            .textures
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let aspect = planes.aspects.get(i).copied().unwrap_or(wgpu::TextureAspect::All);
                t.create_view(&wgpu::TextureViewDescriptor { aspect, ..Default::default() })
            })
            .collect();
        let norm = planes.textures.first().is_some_and(|t| norm_scale(t.format()) != 0);
        let blank_u = self.blank_u.create_view(&Default::default());
        let blank_f = self.blank_f.create_view(&Default::default());
        let float = matches!(planes.kind, Kind::RgbaFloat);
        // unused bindings get a blank of the layout's sample type
        let blank = if norm { &blank_f } else { &blank_u };
        let plane = |i: usize| if float { blank } else { views.get(i).unwrap_or(blank) };
        let group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("convert"),
            layout: if norm { &self.convert_layout_norm } else { &self.convert_layout },
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: ub.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(plane(0)) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(plane(1)) },
                wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(plane(2)) },
                wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::TextureView(plane(3)) },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: wgpu::BindingResource::TextureView(if float { &views[0] } else { &blank_f }),
                },
            ],
        });
        let pipe = self.pipeline(false, norm, first.format());
        let mut enc = self.device.create_command_encoder(&Default::default());
        Self::pass(&mut enc, &pipe, &group, &first);
        if scale {
            let across = out.0 != turned.0;
            let down = out.1 != turned.1;
            match (across, down) {
                (true, true) => {
                    let mid = self.scratch((out.0, turned.1), 1);
                    self.resample_pass(&mut enc, &first, &mid, 0, false, false, ext);
                    self.resample_pass(&mut enc, &mid, &final_tex, 1, true, dither, ext);
                }
                (true, false) => self.resample_pass(&mut enc, &first, &final_tex, 0, true, dither, ext),
                _ => self.resample_pass(&mut enc, &first, &final_tex, 1, true, dither, ext),
            }
        }
        self.queue.submit([enc.finish()]);
        Some(final_tex)
    }
}

/// `planes` converted as `spec` says into a new texture of `format` (`Rgba16Float` to draw,
/// `Rgba8Unorm` to read back), or into `reuse` when it's the right size and format. The work is
/// submitted before this returns; whatever holds the planes' memory must stay alive until the
/// GPU has done it.
pub fn convert(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    planes: &Planes,
    spec: &Spec,
    format: wgpu::TextureFormat,
    reuse: Option<&wgpu::Texture>,
) -> Option<wgpu::Texture> {
    convert_for(device, queue, planes, spec, format, reuse, None)
}

/// [`convert`], for an HDR canvas when `hdr` says so (a float `format` only: an 8-bit one ignores
/// it).
pub fn convert_for(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    planes: &Planes,
    spec: &Spec,
    format: wgpu::TextureFormat,
    reuse: Option<&wgpu::Texture>,
    hdr: Option<HdrTarget>,
) -> Option<wgpu::Texture> {
    let mut all = CONVERTERS.lock().unwrap_or_else(|e| e.into_inner());
    let i = match all.iter().position(|c| &c.device == device) {
        Some(i) => i,
        None => {
            all.push(Converter::new(device, queue));
            all.len() - 1
        }
    };
    all[i].convert(planes, spec, format, reuse, hdr)
}

fn plane_texture(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    format: wgpu::TextureFormat,
    size: (u32, u32),
    data: &[u8],
    stride: usize,
) -> Option<wgpu::Texture> {
    let bpp = format.block_copy_size(None)? as usize;
    if size.0 == 0
        || size.1 == 0
        || stride < size.0 as usize * bpp
        || data.len() < stride * (size.1 as usize - 1) + size.0 as usize * bpp
    {
        return None;
    }
    let t = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("lightair-plane"),
        size: wgpu::Extent3d { width: size.0, height: size.1, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    queue.write_texture(
        t.as_image_copy(),
        data,
        wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(stride as u32), rows_per_image: Some(size.1) },
        wgpu::Extent3d { width: size.0, height: size.1, depth_or_array_layers: 1 },
    );
    Some(t)
}

/// A picture in memory (a software decoder's, a still's) uploaded as it is, ready to convert.
pub fn upload(device: &wgpu::Device, queue: &wgpu::Queue, image: &CpuImage) -> Option<Planes> {
    use wgpu::TextureFormat as F;
    let (w, h) = (image.width, image.height);
    let half = |n: u32, s: u8| if s > 0 { n.div_ceil(2) } else { n };
    let p = &image.planes;
    let one = |i: usize, f: F, size: (u32, u32)| -> Option<wgpu::Texture> {
        let pl = p.get(i)?;
        plane_texture(device, queue, f, size, &pl.data, pl.stride)
    };
    let (kind, textures) = match image.format {
        PixelFormat::Rgba8 => (Kind::Rgba8 { bgra: false }, vec![one(0, F::Rgba8Uint, (w, h))?]),
        PixelFormat::Bgra8 => (Kind::Rgba8 { bgra: true }, vec![one(0, F::Rgba8Uint, (w, h))?]),
        PixelFormat::Rgba16F => (Kind::RgbaFloat, vec![one(0, F::Rgba16Float, (w, h))?]),
        PixelFormat::Nv12 => (
            Kind::Biplanar { depth: 8, container: 8, sub: (2, 2) },
            vec![one(0, F::R8Uint, (w, h))?, one(1, F::Rg8Uint, (half(w, 1), half(h, 1)))?],
        ),
        PixelFormat::P010 => (
            Kind::Biplanar { depth: 10, container: 16, sub: (2, 2) },
            vec![one(0, F::R16Uint, (w, h))?, one(1, F::Rg16Uint, (half(w, 1), half(h, 1)))?],
        ),
        PixelFormat::P210 => (
            Kind::Biplanar { depth: 10, container: 16, sub: (2, 1) },
            vec![one(0, F::R16Uint, (w, h))?, one(1, F::Rg16Uint, (half(w, 1), h))?],
        ),
        PixelFormat::Yuv { depth, chroma_shift: (sx, sy) } => {
            let f = if depth > 8 { F::R16Uint } else { F::R8Uint };
            let c = (half(w, sx), half(h, sy));
            (
                Kind::Planar { depth, sub: (1 << sx.min(1), 1 << sy.min(1)), alpha: false },
                vec![one(0, f, (w, h))?, one(1, f, c)?, one(2, f, c)?],
            )
        }
        PixelFormat::YuvaPlanar { depth, chroma_shift: (sx, sy) } => {
            let f = if depth > 8 { F::R16Uint } else { F::R8Uint };
            let c = (half(w, sx), half(h, sy));
            (
                Kind::Planar { depth, sub: (1 << sx.min(1), 1 << sy.min(1)), alpha: true },
                vec![one(0, f, (w, h))?, one(1, f, c)?, one(2, f, c)?, one(3, f, (w, h))?],
            )
        }
        PixelFormat::Yuva444 { depth } => {
            let f = if depth > 8 { F::R16Uint } else { F::R8Uint };
            (
                Kind::Planar { depth, sub: (1, 1), alpha: true },
                vec![one(0, f, (w, h))?, one(1, f, (w, h))?, one(2, f, (w, h))?, one(3, f, (w, h))?],
            )
        }
    };
    Some(Planes { kind, size: (w, h), textures, aspects: Vec::new() })
}

/// A texture's pixels read back as 8-bit RGBA: `Rgba16Float` converted on the CPU, 8-bit ones as
/// they are (see [`crate::compose::read_texture`]).
pub fn read_rgba(texture: &wgpu::Texture) -> Option<Vec<u8>> {
    if texture.format() != wgpu::TextureFormat::Rgba16Float {
        return crate::compose::read_texture(texture);
    }
    let half = read_raw(texture, 8)?;
    let mut out = Vec::with_capacity(half.len() / 2);
    for px in half.as_chunks::<2>().0 {
        let v = f16_to_f32(u16::from_le_bytes(*px));
        out.push((v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8);
    }
    Some(out)
}

/// A `Rgba16Float` texture's pixels as f32 RGBA (for checks of colour and precision).
pub fn read_rgba_f32(texture: &wgpu::Texture) -> Option<Vec<f32>> {
    if texture.format() != wgpu::TextureFormat::Rgba16Float {
        return None;
    }
    let half = read_raw(texture, 8)?;
    Some(half.as_chunks::<2>().0.iter().map(|px| f16_to_f32(u16::from_le_bytes(*px))).collect())
}

fn read_raw(texture: &wgpu::Texture, bpp: u32) -> Option<Vec<u8>> {
    let gpu = crate::compose::shared_gpu().ok()?;
    let (device, queue) = (&gpu.device, &gpu.queue);
    let (w, h) = (texture.width(), texture.height());
    let row = (w * bpp).div_ceil(256) * 256;
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: (row * h) as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(row), rows_per_image: Some(h) },
        },
        wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
    );
    queue.submit([encoder.finish()]);
    let slice = buffer.slice(..);
    slice.map_async(wgpu::MapMode::Read, |_| {});
    device.poll(wgpu::PollType::wait_indefinitely()).ok()?;
    let mut out = Vec::with_capacity((w * h * bpp) as usize);
    {
        let data = slice.get_mapped_range().ok()?;
        for y in 0..h as usize {
            let start = y * row as usize;
            out.extend_from_slice(&data[start..start + (w * bpp) as usize]);
        }
    }
    Some(out)
}

/// An IEEE half to f32.
fn f16_to_f32(h: u16) -> f32 {
    let sign = if h & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exp = ((h >> 10) & 0x1F) as i32;
    let frac = (h & 0x3FF) as f32;
    sign * match exp {
        0 => frac * 2f32.powi(-24),
        31 => {
            if frac == 0.0 {
                f32::INFINITY
            } else {
                f32::NAN
            }
        }
        e => (1.0 + frac / 1024.0) * 2f32.powi(e - 15),
    }
}

//! The effect catalog's shader effects (`fx.*`, the Live filter's) on a clip's picture: the
//! same effects ported to WGSL (fx.wgsl), each one pass or several, run on the GPU before the
//! picture is composited. Their settings are the .effect files' uniforms, read from those files
//! (names, order, defaults), so the two stay in step. The .effect files in `fx/` are copies of
//! the desktop's Lightair Effect Stack module's (`modules/lightair-effect-stack/data/fx/` in the
//! desktop repo), which stays their source; the desktop's `cargo xtask check` fails if they differ.

use std::collections::HashMap;

use crate::sequence::ClipEffect;

const PRELUDE: &str = include_str!("fx_prelude.wgsl");
const EFFECTS: &str = include_str!("fx.wgsl");

macro_rules! effect_files {
    ($($name:literal),* $(,)?) => {
        &[$(($name, include_str!(concat!("../fx/", $name, ".effect")))),*]
    };
}

/// Each effect's .effect file (for its uniforms).
const FILES: &[(&str, &str)] = effect_files!(
    "blur",
    "bulge",
    "chroma",
    "duotone",
    "edges",
    "emboss",
    "glow",
    "grain",
    "halftone",
    "invert",
    "kaleido",
    "mirror",
    "mono",
    "pixelate",
    "posterize",
    "scanlines",
    "sketch",
    "swirl",
    "tiltshift",
    "vhs",
    "vignette",
    "wave",
);

/// Effects Lightair adds that have no .effect file (so none in the Live filter's module): their
/// settings in order, with defaults. They're run from a clip's `effects` like the catalog's, and
/// the Editor's Adjust tab holds their controls.
const INTERNAL: &[(&str, &[(&str, f32)])] = &[
    // an unsharp mask: amount 0..2, radius in pixels, only_edges (0 or 1)
    ("sharpen", &[("amount", 0.6), ("radius", 1.0), ("only_edges", 0.0)]),
    // strength, keep_detail, colour (noise) 0..1, over_time (0 or 1)
    ("denoise", &[("strength", 0.5), ("keep_detail", 0.5), ("colour", 0.5), ("over_time", 1.0)]),
];

/// A uniform of an effect: its name, whether it's a colour, its default.
#[derive(Debug, Clone, PartialEq)]
pub struct Uniform {
    pub name: String,
    pub colour: bool,
    pub default: [f32; 4],
}

/// An effect's uniforms, in order (`u.p[0]`, `u.p[1]`, …).
pub fn uniforms(name: &str) -> Vec<Uniform> {
    if let Some((_, own)) = INTERNAL.iter().find(|(n, _)| *n == name) {
        return own
            .iter()
            .map(|(k, d)| Uniform { name: k.to_string(), colour: false, default: [*d, 0.0, 0.0, 0.0] })
            .collect();
    }
    let Some((_, file)) = FILES.iter().find(|(n, _)| *n == name) else { return Vec::new() };
    file.lines()
        .filter_map(|l| {
            let l = l.trim().strip_prefix("uniform ")?;
            let (decl, value) = l.split_once('=').map_or((l.trim_end_matches(';'), ""), |(a, b)| (a, b));
            let mut parts = decl.split_whitespace();
            let (ty, name) = (parts.next()?, parts.next()?.trim_end_matches(';'));
            let nums: Vec<f32> = value
                .split(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-'))
                .filter(|s| !s.is_empty())
                .filter_map(|s| s.parse().ok())
                .collect();
            let colour = ty.starts_with("float4") || ty.starts_with("float3");
            let default = if colour {
                [
                    nums.first().copied().unwrap_or(1.0),
                    nums.get(1).copied().unwrap_or(1.0),
                    nums.get(2).copied().unwrap_or(1.0),
                    nums.get(3).copied().unwrap_or(1.0),
                ]
            } else {
                [nums.first().copied().unwrap_or(0.0), 0.0, 0.0, 0.0]
            };
            Some(Uniform { name: name.to_string(), colour, default })
        })
        .collect()
}

/// The effects there are (their names without "fx."), and how many passes each runs.
pub fn passes() -> &'static HashMap<String, usize> {
    static P: std::sync::OnceLock<HashMap<String, usize>> = std::sync::OnceLock::new();
    P.get_or_init(|| {
        let mut m: HashMap<String, usize> = HashMap::new();
        for line in EFFECTS.lines() {
            let Some(rest) = line.trim().strip_prefix("fn fs_") else { continue };
            let Some(name_pass) = rest.split('(').next() else { continue };
            if let Some((name, pass)) = name_pass.rsplit_once('_')
                && let Ok(n) = pass.parse::<usize>()
            {
                let e = m.entry(name.to_string()).or_insert(0);
                *e = (*e).max(n + 1);
            }
        }
        m
    })
}

/// A setting as the shader takes it: a number, or a colour ("#RRGGBB(AA)", or an older
/// workspace's 0xAABBGGRR number) as red, green, blue, alpha.
fn value_of(u: &Uniform, settings: &serde_json::Map<String, serde_json::Value>) -> [f32; 4] {
    match settings.get(&u.name) {
        Some(v) if u.colour => lightair_model::Colour::of(v).map_or(u.default, lightair_model::Colour::unit),
        Some(v) => match v.as_f64().or_else(|| v.as_bool().map(|b| if b { 1.0 } else { 0.0 })) {
            Some(x) => [x as f32, 0.0, 0.0, 0.0],
            None => u.default,
        },
        None => u.default,
    }
}

/// A colour look-up table ("fx.lut", settings `file`: a .cube file's path, `amount` 0…1): each
/// colour graded through a 3D table, as the desktop's LUT filter does. Pictures come in
/// premultiplied; the table is read with the colour unpremultiplied, in the picture's own
/// (sRGB-encoded) values, as .cube files expect.
const LUT_SHADER: &str = r#"
struct L {
    // x amount, y the table's size
    a: vec4<f32>,
    lo: vec4<f32>,
    hi: vec4<f32>,
};
@group(0) @binding(0) var<uniform> l: L;
@group(0) @binding(1) var picture: texture_2d<f32>;
@group(0) @binding(2) var table: texture_3d<f32>;
@group(0) @binding(3) var lin: sampler;

struct VOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs(@builtin(vertex_index) i: u32) -> VOut {
    let xy = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    var o: VOut;
    o.pos = vec4<f32>(xy.x * 2.0 - 1.0, 1.0 - xy.y * 2.0, 0.0, 1.0);
    o.uv = xy;
    return o;
}

@fragment
fn fs_lut(v: VOut) -> @location(0) vec4<f32> {
    let c = textureSampleLevel(picture, lin, v.uv, 0.0);
    if c.a <= 0.0 {
        return c;
    }
    let rgb = clamp(c.rgb / c.a, vec3<f32>(0.0), vec3<f32>(1.0));
    let n = l.a.y;
    let t = clamp((rgb - l.lo.xyz) / max(l.hi.xyz - l.lo.xyz, vec3<f32>(1e-6)), vec3<f32>(0.0), vec3<f32>(1.0));
    let graded = textureSampleLevel(table, lin, (t * (n - 1.0) + 0.5) / n, 0.0).rgb;
    let out = mix(rgb, clamp(graded, vec3<f32>(0.0), vec3<f32>(1.0)), clamp(l.a.x, 0.0, 1.0));
    return vec4<f32>(out * c.a, c.a);
}
"#;

/// The largest table read (65³, the biggest common one).
pub const LUT_MAX: usize = 65;

/// A 3D table from a .cube file (Adobe/Resolve): its size, its domain (low, high) and its
/// entries, red changing fastest. 1D tables and tables over [`LUT_MAX`] are refused.
#[derive(Debug, Clone, PartialEq)]
pub struct Cube {
    pub size: usize,
    pub lo: [f32; 3],
    pub hi: [f32; 3],
    pub entries: Vec<[f32; 3]>,
}

pub fn parse_cube(text: &str) -> Result<Cube, String> {
    let (mut size, mut lo, mut hi) = (0usize, [0.0f32; 3], [1.0f32; 3]);
    let mut entries = Vec::new();
    let three = |rest: &str| -> Option<[f32; 3]> {
        let v: Vec<f32> = rest.split_whitespace().filter_map(|x| x.parse().ok()).collect();
        (v.len() == 3).then(|| [v[0], v[1], v[2]])
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (word, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        match word {
            "TITLE" => {}
            "LUT_1D_SIZE" => return Err("a 1D table (only 3D ones are read)".into()),
            "LUT_3D_SIZE" => size = rest.trim().parse().map_err(|_| format!("a size of “{}”", rest.trim()))?,
            "DOMAIN_MIN" => lo = three(rest).ok_or("an unreadable DOMAIN_MIN")?,
            "DOMAIN_MAX" => hi = three(rest).ok_or("an unreadable DOMAIN_MAX")?,
            _ if word.chars().next().is_some_and(|c| c.is_ascii_digit() || c == '-' || c == '.') => {
                entries.push(three(line).ok_or_else(|| format!("an unreadable line: “{line}”"))?);
            }
            // other keywords (LUT_3D_INPUT_RANGE, …) don't change the table
            _ => {}
        }
    }
    if !(2..=LUT_MAX).contains(&size) {
        return Err(format!("a table of {size} (2 to {LUT_MAX} are read)"));
    }
    if entries.len() != size * size * size {
        return Err(format!("{} entries for a table of {size}³", entries.len()));
    }
    Ok(Cube { size, lo, hi, entries })
}

/// A look's table from a file, as a 3D table: a `.cube` (3D, or 1D: [`parse_cube_1d`]) or a `.png`
/// ([`png_lut`]: a Hald image, or square tiles side by side such as 1024×32). Shared by the
/// Editor's LUT and a canvas's look.
pub fn read_lut(path: &std::path::Path) -> Result<Cube, String> {
    let png = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("png"));
    if png {
        let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
        return png_lut(&bytes);
    }
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    if text.lines().any(|l| l.trim_start().starts_with("LUT_1D_SIZE")) {
        parse_cube_1d(&text)
    } else {
        parse_cube(&text)
    }
}

/// A 1D .cube (`LUT_1D_SIZE`, a curve a channel, its domain from `DOMAIN_MIN`/`DOMAIN_MAX` or
/// `LUT_1D_INPUT_RANGE`) as a 3D table of [`LUT_MAX`]: each channel through its own curve.
pub fn parse_cube_1d(text: &str) -> Result<Cube, String> {
    let (mut size, mut lo, mut hi) = (0usize, [0.0f32; 3], [1.0f32; 3]);
    let mut curve: Vec<[f32; 3]> = Vec::new();
    let three = |rest: &str| -> Option<[f32; 3]> {
        let v: Vec<f32> = rest.split_whitespace().filter_map(|x| x.parse().ok()).collect();
        (v.len() == 3).then(|| [v[0], v[1], v[2]])
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (word, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        match word {
            "LUT_1D_SIZE" => size = rest.trim().parse().map_err(|_| format!("a size of “{}”", rest.trim()))?,
            "LUT_3D_SIZE" => return Err("a 3D table (parse_cube reads it)".into()),
            "DOMAIN_MIN" => lo = three(rest).ok_or("an unreadable DOMAIN_MIN")?,
            "DOMAIN_MAX" => hi = three(rest).ok_or("an unreadable DOMAIN_MAX")?,
            "LUT_1D_INPUT_RANGE" => {
                let v: Vec<f32> = rest.split_whitespace().filter_map(|x| x.parse().ok()).collect();
                if let [a, b] = v[..] {
                    (lo, hi) = ([a; 3], [b; 3]);
                }
            }
            _ if word.chars().next().is_some_and(|c| c.is_ascii_digit() || c == '-' || c == '.') => {
                curve.push(three(line).ok_or_else(|| format!("an unreadable line: “{line}”"))?);
            }
            _ => {}
        }
    }
    if !(2..=65_536).contains(&size) {
        return Err(format!("a 1D table of {size} (2 to 65536 are read)"));
    }
    if curve.len() != size {
        return Err(format!("{} entries for a 1D table of {size}", curve.len()));
    }
    // a channel's curve at t (0…1 across the domain), linearly between entries
    let at = |c: usize, t: f32| -> f32 {
        let x = t.clamp(0.0, 1.0) * (size - 1) as f32;
        let i = (x.floor() as usize).min(size - 2);
        let f = x - i as f32;
        curve[i][c] * (1.0 - f) + curve[i + 1][c] * f
    };
    let n = LUT_MAX;
    let mut entries = Vec::with_capacity(n * n * n);
    for b in 0..n {
        for g in 0..n {
            for r in 0..n {
                let t = |k: usize| k as f32 / (n - 1) as f32;
                entries.push([at(0, t(r)), at(1, t(g)), at(2, t(b))]);
            }
        }
    }
    Ok(Cube { size: n, lo, hi, entries })
}

/// A .png look as a 3D table: a Hald image (square, `level³` pixels a side, the table's entries
/// row by row, red fastest) or square tiles side by side (`n` of `n`×`n`, blue across the tiles,
/// red across a tile, green down it: 1024×32, 4096×64). Read as stored (no colour management).
pub fn png_lut(bytes: &[u8]) -> Result<Cube, String> {
    let mut d = png::Decoder::new(std::io::Cursor::new(bytes));
    d.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = d.read_info().map_err(|e| e.to_string())?;
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).map_err(|e| e.to_string())?;
    let (w, h) = (info.width as usize, info.height as usize);
    let channels = match info.color_type {
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        other => return Err(format!("a {other:?} picture (colour ones are read)")),
    };
    let px = |x: usize, y: usize| -> [f32; 3] {
        let i = (y * w + x) * channels;
        [buf[i] as f32 / 255.0, buf[i + 1] as f32 / 255.0, buf[i + 2] as f32 / 255.0]
    };
    let level = (1..=8).find(|l| l * l * l == w);
    let (n, entries): (usize, Vec<[f32; 3]>) = if w == h
        && let Some(l) = level
    {
        let n = l * l;
        (n, (0..n * n * n).map(|i| px(i % w, i / w)).collect())
    } else if h >= 2 && w == h * h {
        let n = h;
        let mut e = Vec::with_capacity(n * n * n);
        for b in 0..n {
            for g in 0..n {
                for r in 0..n {
                    e.push(px(b * n + r, g));
                }
            }
        }
        (n, e)
    } else {
        return Err(format!("a {w}×{h} picture (a Hald image or square tiles side by side are read)"));
    };
    if n > LUT_MAX {
        return Err(format!("a table of {n} (up to {LUT_MAX} is read)"));
    }
    Ok(Cube { size: n, lo: [0.0; 3], hi: [1.0; 3], entries })
}

/// A custom shader ("fx.custom", settings `file`: a `.wgsl` file's path, `amount` 0…1): the file
/// defines `fn main_image(uv: vec2<f32>) -> vec4<f32>` with the effects' prelude in scope
/// (`img`, `src`, `time()`, `u.size`, `u.texel`, `luma`, …; pictures premultiplied, `uv` 0…1 from
/// the top left), and `amount` mixes its result with the picture.
const CUSTOM_ENTRY: &str = r#"
@fragment
fn fs_custom(v: VOut) -> @location(0) vec4<f32> {
    return mix(img(v.uv), main_image(v.uv), clamp(u.p[0].x, 0.0, 1.0));
}
"#;

/// A custom shader's pipeline, and the file's time it was made from (`None`: it didn't compile).
struct Custom {
    modified: Option<std::time::SystemTime>,
    pipeline: Option<wgpu::RenderPipeline>,
}

/// A Studio grade's table, named in place of a file: this, then its preset's name.
const GRADE_TABLE: &str = "studio-grade:";

/// A table on the GPU, and the file's time it was read at.
struct Lut {
    modified: Option<std::time::SystemTime>,
    table: Option<(wgpu::Texture, Cube)>,
}

/// What a denoise keeps from its last frame: its result, the one before, and when it was made.
struct Temporal {
    cur: wgpu::Texture,
    prev: wgpu::Texture,
    /// The clip's time (seconds) `cur` is for.
    at: f32,
    /// `cur` holds a result (not yet at the first frame, or after a jump).
    valid: bool,
    /// `prev` holds the result before `cur`.
    prev_valid: bool,
}

/// The effects' pipelines, made as they're first used.
pub struct Fx {
    device: wgpu::Device,
    queue: wgpu::Queue,
    module: wgpu::ShaderModule,
    layout: wgpu::BindGroupLayout,
    pipeline_layout: wgpu::PipelineLayout,
    pipelines: HashMap<String, wgpu::RenderPipeline>,
    linear: wgpu::Sampler,
    point: wgpu::Sampler,
    /// Three targets per size, passes going round them (never writing what they read).
    /// Each run's textures, by its picture's size and its slot (the layer it's for: two layers
    /// of one size in a frame keep their results apart).
    targets: HashMap<((u32, u32), usize), [wgpu::Texture; 3]>,
    /// "fx.lut": its pipeline and layout (made when first used), and the tables read, by file.
    lut: Option<(wgpu::RenderPipeline, wgpu::BindGroupLayout)>,
    luts: HashMap<std::path::PathBuf, Lut>,
    /// "fx.custom": the shaders compiled, by file.
    customs: HashMap<std::path::PathBuf, Custom>,
    /// "fx.denoise" over time: each layer's last results, by size and slot.
    temporal: HashMap<((u32, u32), usize), Temporal>,
}

/// One effect to run: one of the catalog's (its passes and settings), or a table.
enum Run {
    Catalog(String, usize, Vec<[f32; 4]>),
    Lut(std::path::PathBuf, f32),
    Custom(std::path::PathBuf, f32),
}

impl Fx {
    pub fn new(device: &wgpu::Device, queue: &wgpu::Queue) -> Fx {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("lightair-fx"),
            source: wgpu::ShaderSource::Wgsl(format!("{PRELUDE}\n{EFFECTS}").into()),
        });
        let tex = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let samp = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: None,
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                tex(1),
                tex(2),
                samp(3),
                samp(4),
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let sampler = |filter| {
            device.create_sampler(&wgpu::SamplerDescriptor {
                mag_filter: filter,
                min_filter: filter,
                address_mode_u: wgpu::AddressMode::ClampToEdge,
                address_mode_v: wgpu::AddressMode::ClampToEdge,
                ..Default::default()
            })
        };
        Fx {
            device: device.clone(),
            queue: queue.clone(),
            module,
            layout,
            pipeline_layout,
            pipelines: HashMap::new(),
            linear: sampler(wgpu::FilterMode::Linear),
            point: sampler(wgpu::FilterMode::Nearest),
            targets: HashMap::new(),
            lut: None,
            luts: HashMap::new(),
            customs: HashMap::new(),
            temporal: HashMap::new(),
        }
    }

    /// The custom shader in `file` as a pipeline, made again when the file changes (`None`: it
    /// can't be read or doesn't compile, logged once per change).
    fn custom(&mut self, file: &std::path::Path) -> Option<wgpu::RenderPipeline> {
        let modified = std::fs::metadata(file).and_then(|m| m.modified()).ok();
        if let Some(c) = self.customs.get(file)
            && c.modified == modified
        {
            return c.pipeline.clone();
        }
        let pipeline = match std::fs::read_to_string(file) {
            Ok(code) => {
                let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
                let module = self.device.create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("lightair-custom-shader"),
                    source: wgpu::ShaderSource::Wgsl(format!("{PRELUDE}\n{code}\n{CUSTOM_ENTRY}").into()),
                });
                let pipeline = self.device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some("lightair-custom-shader"),
                    layout: Some(&self.pipeline_layout),
                    vertex: wgpu::VertexState {
                        module: &module,
                        entry_point: Some("vs"),
                        compilation_options: Default::default(),
                        buffers: &[],
                    },
                    primitive: wgpu::PrimitiveState::default(),
                    depth_stencil: None,
                    multisample: wgpu::MultisampleState::default(),
                    fragment: Some(wgpu::FragmentState {
                        module: &module,
                        entry_point: Some("fs_custom"),
                        compilation_options: Default::default(),
                        targets: &[Some(wgpu::ColorTargetState {
                            format: wgpu::TextureFormat::Rgba8Unorm,
                            blend: None,
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                    }),
                    multiview_mask: None,
                    cache: None,
                });
                match pollster::block_on(scope.pop()) {
                    None => Some(pipeline),
                    Some(e) => {
                        tracing::warn!(file = %file.display(), error = %e, "a custom shader that doesn't compile");
                        None
                    }
                }
            }
            Err(e) => {
                tracing::warn!(file = %file.display(), error = %e, "a custom shader that can't be read");
                None
            }
        };
        self.customs.insert(file.to_path_buf(), Custom { modified, pipeline: pipeline.clone() });
        pipeline
    }

    fn lut_pipeline(&mut self) -> (wgpu::RenderPipeline, wgpu::BindGroupLayout) {
        if let Some(p) = &self.lut {
            return p.clone();
        }
        let module = self.device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("lightair-lut"),
            source: wgpu::ShaderSource::Wgsl(LUT_SHADER.into()),
        });
        let tex = |binding, view_dimension| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension,
                multisampled: false,
            },
            count: None,
        };
        let layout = self.device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("lightair-lut"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                tex(1, wgpu::TextureViewDimension::D2),
                tex(2, wgpu::TextureViewDimension::D3),
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let pipeline_layout = self.device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = self.device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("fs_lut"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs_lut"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        self.lut = Some((pipeline, layout));
        self.lut.clone().unwrap()
    }

    /// The table in `file`, read again when the file changes (none: unreadable, logged once).
    fn table(&mut self, file: &std::path::Path) -> Option<(wgpu::Texture, Cube)> {
        // a Studio grade's table, made from its preset ([`GRADE_TABLE`])
        let grade = file.to_str().and_then(|f| f.strip_prefix(GRADE_TABLE));
        let modified = if grade.is_some() { None } else { std::fs::metadata(file).and_then(|m| m.modified()).ok() };
        if let Some(l) = self.luts.get(file)
            && l.modified == modified
        {
            return l.table.clone();
        }
        let read = match grade {
            Some(name) => crate::studio_grade::cube(name).ok_or_else(|| format!("no grade {name}")),
            None => read_lut(std::path::Path::new(file)),
        };
        let table = match read {
            Ok(cube) => {
                let n = cube.size as u32;
                let texture = self.device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("lightair-lut"),
                    size: wgpu::Extent3d { width: n, height: n, depth_or_array_layers: n },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D3,
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                    view_formats: &[],
                });
                let to8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
                let bytes: Vec<u8> = cube.entries.iter().flat_map(|e| [to8(e[0]), to8(e[1]), to8(e[2]), 255]).collect();
                self.queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &texture,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    &bytes,
                    wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(4 * n), rows_per_image: Some(n) },
                    wgpu::Extent3d { width: n, height: n, depth_or_array_layers: n },
                );
                Some((texture, cube))
            }
            Err(e) => {
                tracing::warn!(file = %file.display(), %e, "a LUT that wasn't read");
                None
            }
        };
        self.luts.insert(file.to_path_buf(), Lut { modified, table: table.clone() });
        table
    }

    fn pipeline(&mut self, entry: &str) -> &wgpu::RenderPipeline {
        if !self.pipelines.contains_key(entry) {
            let p = self.device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(entry),
                layout: Some(&self.pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &self.module,
                    entry_point: Some("vs"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &self.module,
                    entry_point: Some(entry),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: wgpu::TextureFormat::Rgba8Unorm,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: None,
            });
            self.pipelines.insert(entry.to_string(), p);
        }
        &self.pipelines[entry]
    }

    /// Runs `effects` (those switched on and known) on `input` (`size`) at `time` seconds into
    /// `slot`'s textures (one per layer of a frame): the texture holding the result, or `None`
    /// when there was nothing to run.
    pub fn run(
        &mut self,
        input: &wgpu::Texture,
        size: (u32, u32),
        effects: &[ClipEffect],
        time: f32,
        slot: usize,
    ) -> Option<wgpu::Texture> {
        let runs: Vec<Run> = effects
            .iter()
            .filter(|e| e.on)
            .filter_map(|e| {
                // the Studio's colour grade: its preset baked into a table, at its intensity
                if e.kind == crate::studio_grade::KIND {
                    let preset = e.settings.get("filter_preset").and_then(|v| v.as_str()).filter(|p| !p.is_empty())?;
                    let amount = e.settings.get("filter_preset_amt").and_then(|v| v.as_f64()).unwrap_or(80.0) / 100.0;
                    return Some(Run::Lut(format!("{GRADE_TABLE}{preset}").into(), amount.clamp(0.0, 1.0) as f32));
                }
                let name = e.kind.strip_prefix("fx.")?.to_string();
                if name == "lut" || name == "custom" {
                    let file = e.settings.get("file")?.as_str().filter(|f| !f.is_empty())?;
                    let amount = e.settings.get("amount").and_then(|v| v.as_f64()).unwrap_or(1.0) as f32;
                    return Some(if name == "lut" {
                        Run::Lut(file.into(), amount)
                    } else {
                        Run::Custom(file.into(), amount)
                    });
                }
                let n = *passes().get(&name)?;
                let values = uniforms(&name).iter().map(|u| value_of(u, &e.settings)).collect();
                Some(Run::Catalog(name, n, values))
            })
            .collect();
        if runs.is_empty() {
            return None;
        }
        let targets = self.targets.entry((size, slot)).or_insert_with(|| {
            let make = || {
                self.device.create_texture(&wgpu::TextureDescriptor {
                    label: None,
                    size: wgpu::Extent3d { width: size.0, height: size.1, depth_or_array_layers: 1 },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                        | wgpu::TextureUsages::TEXTURE_BINDING
                        | wgpu::TextureUsages::COPY_SRC,
                    view_formats: &[],
                })
            };
            [make(), make(), make()]
        });
        let targets = targets.clone();
        let mut encoder = self.device.create_command_encoder(&Default::default());
        // each effect reads the last one's result as its source
        let mut current: Option<usize> = None;
        for run in runs {
            let (name, n, values, custom) = match run {
                Run::Catalog(name, n, values) => (name, n, values, None),
                Run::Custom(file, amount) => {
                    let Some(pipeline) = self.custom(&file) else { continue };
                    ("custom".to_string(), 1, vec![[amount, 0.0, 0.0, 0.0]], Some(pipeline))
                }
                Run::Lut(file, amount) => {
                    let Some((table, cube)) = self.table(&file) else { continue };
                    let (pipeline, layout) = self.lut_pipeline();
                    let out = (0..3).find(|i| Some(*i) != current).unwrap_or(0);
                    let mut u = [0f32; 12];
                    u[0] = amount;
                    u[1] = cube.size as f32;
                    u[4..7].copy_from_slice(&cube.lo);
                    u[8..11].copy_from_slice(&cube.hi);
                    let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
                        label: None,
                        size: (u.len() * 4) as u64,
                        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                        mapped_at_creation: false,
                    });
                    let bytes: Vec<u8> = u.iter().flat_map(|v| v.to_le_bytes()).collect();
                    self.queue.write_buffer(&buffer, 0, &bytes);
                    let picture = match current {
                        None => input.create_view(&Default::default()),
                        Some(i) => targets[i].create_view(&Default::default()),
                    };
                    let table_view = table.create_view(&wgpu::TextureViewDescriptor {
                        dimension: Some(wgpu::TextureViewDimension::D3),
                        ..Default::default()
                    });
                    let group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                        label: None,
                        layout: &layout,
                        entries: &[
                            wgpu::BindGroupEntry { binding: 0, resource: buffer.as_entire_binding() },
                            wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&picture) },
                            wgpu::BindGroupEntry {
                                binding: 2,
                                resource: wgpu::BindingResource::TextureView(&table_view),
                            },
                            wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::Sampler(&self.linear) },
                        ],
                    });
                    let view = targets[out].create_view(&Default::default());
                    {
                        let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                            label: None,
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
                        rp.set_pipeline(&pipeline);
                        rp.set_bind_group(0, &group, &[]);
                        rp.draw(0..3, 0..1);
                    }
                    current = Some(out);
                    continue;
                }
            };
            let source_view = match current {
                None => input.create_view(&Default::default()),
                Some(i) => targets[i].create_view(&Default::default()),
            };
            // a denoise over time reads its last result (when this frame follows it closely),
            // and keeps this one for the next
            let temporal = name == "denoise" && n == 3 && values.get(3).is_some_and(|v| v[0] > 0.5);
            let n = if name == "denoise" && !temporal { 2 } else { n };
            let mut last: Option<(wgpu::Texture, Option<wgpu::Texture>)> = None;
            if temporal {
                let make = |this: &Self| {
                    this.device.create_texture(&wgpu::TextureDescriptor {
                        label: Some("denoise state"),
                        size: wgpu::Extent3d { width: size.0, height: size.1, depth_or_array_layers: 1 },
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format: wgpu::TextureFormat::Rgba8Unorm,
                        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                        view_formats: &[],
                    })
                };
                if !self.temporal.contains_key(&(size, slot)) {
                    let st = Temporal { cur: make(self), prev: make(self), at: 0.0, valid: false, prev_valid: false };
                    self.temporal.insert((size, slot), st);
                }
                let st = self.temporal.get_mut(&(size, slot)).unwrap();
                let dt = time - st.at;
                if st.valid && dt.abs() < 1e-4 {
                    // the same frame again: it reads what it read before
                } else if st.valid && dt > 0.0 && dt <= 0.1 {
                    std::mem::swap(&mut st.cur, &mut st.prev);
                    st.prev_valid = true;
                } else {
                    st.prev_valid = false;
                }
                st.at = time;
                st.valid = true;
                last = Some((st.cur.clone(), st.prev_valid.then(|| st.prev.clone())));
            }
            let mut image = current;
            for pass in 0..n {
                let out = (0..3).find(|i| Some(*i) != image && Some(*i) != current).unwrap_or(0);
                // size, texel; clock; p[8]
                let mut u = [0f32; 40];
                u[0..4].copy_from_slice(&[size.0 as f32, size.1 as f32, 1.0 / size.0 as f32, 1.0 / size.1 as f32]);
                u[4] = time;
                if temporal && pass == 2 && last.as_ref().is_some_and(|l| l.1.is_some()) {
                    u[5] = 1.0;
                }
                for (k, v) in values.iter().take(8).enumerate() {
                    u[8 + k * 4..12 + k * 4].copy_from_slice(v);
                }
                let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: None,
                    size: (u.len() * 4) as u64,
                    usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                let bytes: Vec<u8> = u.iter().flat_map(|v| v.to_le_bytes()).collect();
                self.queue.write_buffer(&buffer, 0, &bytes);
                let image_view = match image {
                    None => input.create_view(&Default::default()),
                    Some(i) => targets[i].create_view(&Default::default()),
                };
                // (the over-time pass reads the last result where the source goes)
                let prev_view = (temporal && pass == 2)
                    .then(|| last.as_ref().and_then(|l| l.1.as_ref()).map(|t| t.create_view(&Default::default())))
                    .flatten();
                let group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: None,
                    layout: &self.layout,
                    entries: &[
                        wgpu::BindGroupEntry { binding: 0, resource: buffer.as_entire_binding() },
                        wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&image_view) },
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: wgpu::BindingResource::TextureView(prev_view.as_ref().unwrap_or(&source_view)),
                        },
                        wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::Sampler(&self.linear) },
                        wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::Sampler(&self.point) },
                    ],
                });
                let pipeline = match &custom {
                    Some(p) => p.clone(),
                    None => self.pipeline(&format!("fs_{name}_{pass}")).clone(),
                };
                let view = targets[out].create_view(&Default::default());
                {
                    let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: None,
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
                    rp.set_pipeline(&pipeline);
                    rp.set_bind_group(0, &group, &[]);
                    rp.draw(0..3, 0..1);
                }
                if temporal
                    && pass == 2
                    && let Some((keep, _)) = &last
                {
                    encoder.copy_texture_to_texture(
                        targets[out].as_image_copy(),
                        keep.as_image_copy(),
                        wgpu::Extent3d { width: size.0, height: size.1, depth_or_array_layers: 1 },
                    );
                }
                image = Some(out);
            }
            current = image;
        }
        self.queue.submit([encoder.finish()]);
        current.map(|i| targets[i].clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_effect_has_its_passes() {
        for (name, _) in FILES {
            assert!(passes().get(*name).is_some_and(|n| *n >= 1), "{name} has no passes in fx.wgsl");
        }
    }

    #[test]
    fn a_colour_setting_reaches_the_shader_as_rgba() {
        let mono = uniforms("mono");
        let tint = mono.iter().find(|u| u.name == "tint_color").expect("mono's tint colour");
        assert!(tint.colour);
        let mut s = serde_json::Map::new();
        s.insert("tint_color".into(), serde_json::json!("#FF000080"));
        assert_eq!(value_of(tint, &s), [1.0, 0.0, 0.0, 128.0 / 255.0]);
        // an older workspace's 0xAABBGGRR number: opaque red
        s.insert("tint_color".into(), serde_json::json!(0xFF0000FFu32));
        assert_eq!(value_of(tint, &s), [1.0, 0.0, 0.0, 1.0]);
    }

    #[test]
    fn cube_files_are_read() {
        let cube = parse_cube(
            "# a comment\nTITLE \"Warm\"\nLUT_3D_SIZE 2\nDOMAIN_MIN 0 0 0\nDOMAIN_MAX 1 1 1\n\n\
             0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1.0 1.0 1.0\n",
        )
        .unwrap();
        assert_eq!((cube.size, cube.entries.len(), cube.entries[1]), (2, 8, [1.0, 0.0, 0.0]), "red changes fastest");
        assert!(parse_cube("LUT_3D_SIZE 2\n0 0 0\n").unwrap_err().contains("1 entries"));
        assert!(parse_cube("LUT_1D_SIZE 4\n").is_err());
        assert!(parse_cube("LUT_3D_SIZE 129\n").is_err());
    }
}

//! A camera's background blurred, removed or replaced behind the person: the Studio's
//! `studio.bg_blur`, `studio.bg_remove` and `studio.bg_replace` effects, drawn on the GPU from a
//! person mask. One compositor for the phones' engine (`lightair-engine`'s `background`, its
//! masks pushed by the host) and the Editor (a take's camera clip, its masks studied once:
//! [`crate::matte`]), so a take's camera looks in the Editor as it did live.
//!
//! The settings are the effect's own ([`Look`], read from the source by [`look`]): a take keeps
//! them as they were when it stopped, not a copy in other terms.

use lightair_model::Source;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// What a camera's background effect asks for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Look {
    /// 0 nothing, 1 blur, 2 remove (what's below shows through), 3 a colour, 4 an image.
    pub mode: u32,
    /// 0–100.
    pub blur: f32,
    pub feather: f32,
    /// −100–100: the edge drawn in (−) or out (+).
    pub shift: f32,
    pub colour: lightair_model::Colour,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// Vision's levels: 0 fast, 1 balanced, 2 accurate. The Editor finds the person as Live
    /// does, at this level, unless `refine` is on.
    pub quality: u32,
    /// The Editor's careful matte (Vision at its most careful, what's held kept, the edge
    /// snapped to the picture, steadied over time) in place of Live's: off, a take looks as it
    /// did live.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub refine: bool,
}

impl Default for Look {
    fn default() -> Self {
        Look {
            mode: 0,
            blur: 60.0,
            feather: 30.0,
            shift: 0.0,
            colour: lightair_model::Colour::rgb(0x1A1A1A),
            image: None,
            quality: 1,
            refine: false,
        }
    }
}

impl Look {
    /// It does something.
    pub fn on(&self) -> bool {
        (1..=4).contains(&self.mode)
    }
}

pub const KINDS: [&str; 3] = ["studio.bg_blur", "studio.bg_remove", "studio.bg_replace"];

/// The source's background effect (the last switched on), if it has one. macOS's own camera
/// effect does it in the camera's picture itself (Portrait blurs, Backgrounds replaces): no
/// mask, nothing drawn here, and a take records it with the picture.
pub fn look(source: &Source) -> Option<Look> {
    let e = source.effects.iter().rev().find(|e| e.enabled && KINDS.contains(&e.kind.as_str()))?;
    let d = lightair_model::catalog::def(&e.kind)?;
    let mut s = serde_json::Map::new();
    s.extend(d.defaults());
    if let Value::Object(own) = &e.settings {
        s.extend(own.clone());
    }
    if cfg!(target_os = "macos")
        && s.get("bg_model").and_then(Value::as_i64) == Some(lightair_model::catalog::BG_MODEL_SYSTEM)
    {
        return None;
    }
    let num = |k: &str, default: f64| s.get(k).and_then(Value::as_f64).unwrap_or(default) as f32;
    let mode = match e.kind.as_str() {
        "studio.bg_blur" => 1,
        "studio.bg_remove" => 2,
        _ => match s.get("bg_mode").and_then(Value::as_i64) {
            Some(4) => 4,
            _ => 3,
        },
    };
    let image = s.get("bg_image").and_then(Value::as_str).filter(|f| !f.is_empty()).map(String::from);
    Some(Look {
        // an image not chosen yet: its colour
        mode: if mode == 4 && image.is_none() { 3 } else { mode },
        blur: num("bg_blur", 60.0),
        feather: num("bg_feather", 30.0),
        shift: num("bg_shift", 0.0),
        colour: s.get("bg_color").and_then(lightair_model::Colour::of).unwrap_or(lightair_model::Colour::rgb(0x1A1A1A)),
        image,
        quality: s.get("bg_quality").and_then(Value::as_u64).unwrap_or(1).min(2) as u32,
        refine: s.get("bg_refine").and_then(Value::as_bool).unwrap_or(false),
    })
}

/// The mask's threshold and softness for an edge shift and feather (both as the desktop's).
pub fn edge(shift: f32, feather: f32) -> (f32, f32) {
    let threshold = (0.5 - shift.clamp(-100.0, 100.0) * 0.004).clamp(0.05, 0.95);
    let softness = 0.01 + feather.clamp(0.0, 100.0) / 100.0 * 0.25;
    (threshold, softness)
}

/// The cover scale of a picture of `image` size behind one of `out` size (centred, cropped).
pub fn cover(out: (u32, u32), image: (u32, u32)) -> (f32, f32) {
    let ao = out.0 as f32 / out.1.max(1) as f32;
    let ai = image.0 as f32 / image.1.max(1) as f32;
    if ao > ai { (1.0, ai / ao) } else { (ao / ai, 1.0) }
}

/// A person mask as the compositor takes it: one byte of coverage a pixel, row by row.
pub struct Mask<'a> {
    pub bytes: &'a [u8],
    pub size: (u32, u32),
    /// Quarter turns clockwise and mirroring, as the picture's; 0 and false for one drawn as it is.
    pub rotation: u32,
    pub mirrored: bool,
    /// Names the mask: uploaded again only when it changes.
    pub serial: u64,
}

/// The working textures blur samples (16-bit float, for the weighted sums).
const WORK: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;

pub struct Pipelines {
    layout: wgpu::BindGroupLayout,
    down: wgpu::RenderPipeline,
    blur: wgpu::RenderPipeline,
    composite: wgpu::RenderPipeline,
    sampler: wgpu::Sampler,
    dummy: wgpu::Texture,
    out_format: wgpu::TextureFormat,
}

/// A camera's textures for its background (kept between frames).
#[derive(Default)]
pub struct State {
    mask: Option<(u64, wgpu::Texture)>,
    down: Option<(wgpu::Texture, wgpu::Texture)>,
    out: Option<wgpu::Texture>,
}

impl Pipelines {
    /// The pipelines, drawing the result in `out_format`.
    pub fn new(device: &wgpu::Device, out_format: wgpu::TextureFormat) -> Pipelines {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("camera background"),
            source: wgpu::ShaderSource::Wgsl(include_str!("cam_background.wgsl").into()),
        });
        let tex = || wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        };
        let entry = |binding, ty| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
            ty,
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("camera background"),
            entries: &[
                entry(
                    0,
                    wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                ),
                entry(1, tex()),
                entry(2, wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering)),
                entry(3, tex()),
                entry(4, tex()),
            ],
        });
        let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = |fs: &str, format: wgpu::TextureFormat| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("camera background"),
                layout: Some(&pl),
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
                    entry_point: Some(fs),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: None,
            })
        };
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let dummy = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("camera background dummy"),
            size: wgpu::Extent3d { width: 1, height: 1, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: WORK,
            usage: wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        Pipelines {
            down: pipeline("fs_down", WORK),
            blur: pipeline("fs_blur", WORK),
            composite: pipeline("fs_composite", out_format),
            layout,
            sampler,
            dummy,
            out_format,
        }
    }
}

fn target(device: &wgpu::Device, size: (u32, u32), format: wgpu::TextureFormat) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("camera background"),
        size: wgpu::Extent3d { width: size.0.max(1), height: size.1.max(1), depth_or_array_layers: 1 },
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

fn size(t: &wgpu::Texture) -> (u32, u32) {
    (t.width(), t.height())
}

/// The mask as a texture (uploaded again only when it's a new one).
fn mask_texture<'a>(device: &wgpu::Device, queue: &wgpu::Queue, st: &'a mut State, mask: &Mask) -> &'a wgpu::Texture {
    let fresh = !matches!(&st.mask, Some((serial, t)) if *serial == mask.serial && size(t) == mask.size);
    if fresh {
        let reuse = st.mask.take().map(|(_, t)| t).filter(|t| size(t) == mask.size);
        let t = reuse.unwrap_or_else(|| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some("person mask"),
                size: wgpu::Extent3d { width: mask.size.0, height: mask.size.1, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::R8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            })
        });
        queue.write_texture(
            t.as_image_copy(),
            mask.bytes,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(mask.size.0),
                rows_per_image: Some(mask.size.1),
            },
            wgpu::Extent3d { width: mask.size.0, height: mask.size.1, depth_or_array_layers: 1 },
        );
        st.mask = Some((mask.serial, t));
    }
    &st.mask.as_ref().expect("just set").1
}

/// One full-target pass of `pipeline`.
#[allow(clippy::too_many_arguments)]
fn pass(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    p: &Pipelines,
    encoder: &mut wgpu::CommandEncoder,
    pipeline: &wgpu::RenderPipeline,
    params: [f32; 16],
    src: &wgpu::Texture,
    mask: &wgpu::Texture,
    behind: &wgpu::Texture,
    dst: &wgpu::Texture,
) {
    let bytes: Vec<u8> = params.iter().flat_map(|v| v.to_le_bytes()).collect();
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: bytes.len() as u64,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    queue.write_buffer(&buffer, 0, &bytes);
    let (sv, mv, bv, dv) = (
        src.create_view(&Default::default()),
        mask.create_view(&Default::default()),
        behind.create_view(&Default::default()),
        dst.create_view(&Default::default()),
    );
    let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout: &p.layout,
        entries: &[
            wgpu::BindGroupEntry { binding: 0, resource: buffer.as_entire_binding() },
            wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&sv) },
            wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::Sampler(&p.sampler) },
            wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(&mv) },
            wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::TextureView(&bv) },
        ],
    });
    let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("camera background"),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: &dv,
            depth_slice: None,
            resolve_target: None,
            ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store },
        })],
        depth_stencil_attachment: None,
        timestamp_writes: None,
        occlusion_query_set: None,
        multiview_mask: None,
    });
    rp.set_pipeline(pipeline);
    rp.set_bind_group(0, &group, &[]);
    rp.draw(0..3, 0..1);
}

/// The camera with its background done as `look` asks, as a texture of the camera's size (in
/// the pipelines' format, straight alpha). `image`: the picture behind for mode 4; `linear`:
/// the camera holds linear light already (an HDR canvas's).
#[allow(clippy::too_many_arguments)]
pub fn draw(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    p: &Pipelines,
    st: &mut State,
    camera: &wgpu::Texture,
    mask: &Mask,
    image: Option<&wgpu::Texture>,
    look: &Look,
    linear: bool,
) -> wgpu::Texture {
    let full = size(camera);
    let mut encoder = device.create_command_encoder(&Default::default());
    let mask_t = mask_texture(device, queue, st, mask).clone();
    let (threshold, softness) = edge(look.shift, look.feather);
    let lin = if linear { 1.0 } else { 0.0 };
    let turn = [mask.rotation as f32, if mask.mirrored { 1.0 } else { 0.0 }];
    let mut behind = p.dummy.clone();
    if look.mode == 1 {
        // as much as the Studio's Blur: a Gaussian of about 4 to 32 camera pixels, drawn as small
        // as it allows
        let sigma = 4.0 + 28.0 * look.blur.clamp(0.0, 100.0) / 100.0;
        let d: u32 = if sigma >= 10.0 { 4 } else { 2 };
        let small = ((full.0 / d).max(1), (full.1 / d).max(1));
        if !matches!(&st.down, Some((t, _)) if size(t) == small) {
            st.down = Some((target(device, small, WORK), target(device, small, WORK)));
        }
        let (a, b) = st.down.clone().expect("just set");
        let sigma_small = sigma / d as f32;
        let reach = (sigma_small * 3.0).ceil().clamp(1.0, 64.0);
        let params = |dir: [f32; 2], x: f32| {
            let mut v = [0f32; 16];
            v[..4].copy_from_slice(&[1.0, threshold, softness, lin]);
            v[8..10].copy_from_slice(&turn);
            v[12..16].copy_from_slice(&[x, reach, dir[0], dir[1]]);
            v
        };
        pass(device, queue, p, &mut encoder, &p.down, params([0.0, 0.0], d as f32), camera, &mask_t, &p.dummy, &a);
        pass(device, queue, p, &mut encoder, &p.blur, params([1.0, 0.0], sigma_small), &a, &mask_t, &p.dummy, &b);
        pass(device, queue, p, &mut encoder, &p.blur, params([0.0, 1.0], sigma_small), &b, &mask_t, &p.dummy, &a);
        behind = a;
    } else if look.mode == 4
        && let Some(i) = image
    {
        behind = i.clone();
    }
    let out = st.out.take().filter(|t| size(t) == full).unwrap_or_else(|| target(device, full, p.out_format));
    let c = look.colour;
    let (sx, sy) = if look.mode == 4 { cover(full, size(&behind)) } else { (1.0, 1.0) };
    let params = [
        look.mode as f32,
        threshold,
        softness,
        lin,
        c.r as f32 / 255.0,
        c.g as f32 / 255.0,
        c.b as f32 / 255.0,
        1.0,
        turn[0],
        turn[1],
        sx,
        sy,
        0.0,
        0.0,
        0.0,
        0.0,
    ];
    pass(device, queue, p, &mut encoder, &p.composite, params, camera, &mask_t, &behind, &out);
    queue.submit([encoder.finish()]);
    st.out = Some(out.clone());
    out
}

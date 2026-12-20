//! Mip chains for pictures drawn much smaller than they are (a 4K source in a corner of a 1080p
//! canvas): a bilinear sample of a big picture skips most of its pixels and shimmers. The chain
//! is made on the GPU in the frame's own command encoder, for the layers that need it only, as
//! the frame is drawn; level 0 of the chain is half the picture's size, made from the picture
//! itself with a tent filter, so no copy of the full size is ever made.

use std::collections::{HashMap, HashSet};

const SHADER: &str = r#"
@group(0) @binding(0) var src: texture_2d<f32>;
@group(0) @binding(1) var smp: sampler;
struct VO { @builtin(position) p: vec4<f32>, @location(0) uv: vec2<f32> };
@vertex
fn vs(@builtin(vertex_index) i: u32) -> VO {
    let c = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    var o: VO;
    o.p = vec4(c * 2.0 - 1.0, 0.0, 1.0);
    o.uv = vec2(c.x, 1.0 - c.y);
    return o;
}
// four bilinear taps three quarters of a texel either side of the pixel's centre: a [1 3 3 1]
// tent over the four texels under each axis
@fragment
fn fs(v: VO) -> @location(0) vec4<f32> {
    let t = 0.75 / vec2<f32>(textureDimensions(src));
    return 0.25 * (
        textureSampleLevel(src, smp, v.uv + vec2(-t.x, -t.y), 0.0)
        + textureSampleLevel(src, smp, v.uv + vec2(t.x, -t.y), 0.0)
        + textureSampleLevel(src, smp, v.uv + vec2(-t.x, t.y), 0.0)
        + textureSampleLevel(src, smp, v.uv + vec2(t.x, t.y), 0.0));
}
"#;

/// Whether mip chains are made (`LIGHTAIR_MIPS=0` turns them off, to compare).
pub(crate) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("LIGHTAIR_MIPS").map_or(true, |v| v != "0"))
}

/// How many levels (from the half-size one) a layer drawn at `ratio` of its picture's size
/// needs, or `None` when it's near enough full size for the bilinear sample to do.
pub(crate) fn levels_for(ratio: f32) -> Option<u32> {
    if ratio.is_nan() || ratio <= 0.0 || ratio >= 0.5 {
        return None;
    }
    Some((1.0 / ratio).log2().ceil().max(1.0) as u32 + 1)
}

pub(crate) struct Mips {
    layout: wgpu::BindGroupLayout,
    pipeline_layout: wgpu::PipelineLayout,
    shader: wgpu::ShaderModule,
    sampler: wgpu::Sampler,
    pipelines: HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>,
    chains: HashMap<usize, wgpu::Texture>,
    used: HashSet<usize>,
    /// The pictures are the same as the last draw's (a motion-blurred frame's later samples):
    /// chains already made are used again as they are.
    held: bool,
}

impl Mips {
    pub fn new(device: &wgpu::Device) -> Mips {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("mip"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("mip"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("mip"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Mips {
            layout,
            pipeline_layout,
            shader,
            sampler,
            pipelines: HashMap::new(),
            chains: HashMap::new(),
            used: HashSet::new(),
            held: false,
        }
    }

    /// `src` drawn down into a chain of `levels` (from half its size), encoded into `encoder`;
    /// `key` names the layer, so each keeps its chain from frame to frame.
    pub fn chain(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        key: usize,
        src: &wgpu::Texture,
        levels: u32,
    ) -> Option<wgpu::Texture> {
        let (w0, h0) = ((src.width() / 2).max(1), (src.height() / 2).max(1));
        let most = w0.max(h0).ilog2() + 1;
        let levels = levels.min(most).max(1);
        let format = src.format();
        let fits = |t: &wgpu::Texture| {
            t.width() == w0 && t.height() == h0 && t.format() == format && t.mip_level_count() >= levels
        };
        if self.held
            && let Some(t) = self.chains.get(&key).filter(|t| fits(t))
        {
            self.used.insert(key);
            return Some(t.clone());
        }
        if !self.chains.get(&key).is_some_and(fits) {
            let t = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("mip chain"),
                size: wgpu::Extent3d { width: w0, height: h0, depth_or_array_layers: 1 },
                mip_level_count: levels,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
            self.chains.insert(key, t);
        }
        self.used.insert(key);
        let chain = self.chains.get(&key)?.clone();
        let pipeline = self.pipelines.entry(format).or_insert_with(|| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("mip"),
                layout: Some(&self.pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &self.shader,
                    entry_point: Some("vs"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &self.shader,
                    entry_point: Some("fs"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            })
        });
        for k in 0..chain.mip_level_count().min(levels) {
            let from = if k == 0 {
                src.create_view(&Default::default())
            } else {
                chain.create_view(&wgpu::TextureViewDescriptor {
                    base_mip_level: k - 1,
                    mip_level_count: Some(1),
                    ..Default::default()
                })
            };
            let to = chain.create_view(&wgpu::TextureViewDescriptor {
                base_mip_level: k,
                mip_level_count: Some(1),
                ..Default::default()
            });
            let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &self.layout,
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&from) },
                    wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(&self.sampler) },
                ],
            });
            let mut p = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("mip"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &to,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            p.set_pipeline(pipeline);
            p.set_bind_group(0, &group, &[]);
            p.draw(0..3, 0..1);
        }
        Some(chain)
    }

    /// Whether the next draws show the same pictures as the last (their chains kept as made).
    pub fn hold(&mut self, held: bool) {
        self.held = held;
    }

    /// The frame is drawn: the chains of layers that weren't in it go.
    pub fn end_frame(&mut self) {
        // (one frame drawn several times: its chains stay until a frame of its own is drawn)
        if self.held {
            return;
        }
        let used = std::mem::take(&mut self.used);
        self.chains.retain(|k, _| used.contains(k));
    }
}

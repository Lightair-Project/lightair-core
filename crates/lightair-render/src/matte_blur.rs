//! A camera's background blurred behind the person, on the GPU (`Clip::background` Blur,
//! docs/plans/screen-studio-leftovers.md, SS2-4).
//!
//! The background is blurred without the person in it, so no halo of their colours spreads
//! round them: the picture is taken down to a smaller size with the person's part weighted out
//! (the colour times how much each pixel is background, and that weight beside it), blurred
//! there with a Gaussian across and then down, and divided by the blurred weight, which fills
//! in behind the person from what's around them. The sharp picture is then laid over that
//! through the person's matte, at the picture's own size. Light is blurred as light (in linear
//! light), so bright spots spread as a lens spreads them.

use std::collections::HashMap;

const SHADER: &str = r#"
struct P {
    // x: the Gaussian's sigma (small texels), y: its reach (taps each side), zw: its direction
    blur: vec4<f32>,
    // x: the picture is in linear light already, y: how many picture pixels make a small one
    info: vec4<f32>,
};
@group(0) @binding(0) var src: texture_2d<f32>;
@group(0) @binding(1) var matte: texture_2d<f32>;
@group(0) @binding(2) var samp: sampler;
@group(0) @binding(3) var<uniform> p: P;
@group(0) @binding(4) var blurred: texture_2d<f32>;

struct V { @builtin(position) pos: vec4<f32>, @location(0) uv: vec2<f32> };

@vertex
fn vs(@builtin(vertex_index) i: u32) -> V {
    let uv = vec2(f32((i << 1u) & 2u), f32(i & 2u));
    var o: V;
    o.pos = vec4(uv * vec2(2.0, -2.0) + vec2(-1.0, 1.0), 0.0, 1.0);
    o.uv = uv;
    return o;
}

fn lin(c: vec3<f32>) -> vec3<f32> {
    if (p.info.x > 0.5) { return c; }
    return pow(max(c, vec3(0.0)), vec3(2.2));
}

fn enc(c: vec3<f32>) -> vec3<f32> {
    if (p.info.x > 0.5) { return c; }
    return pow(max(c, vec3(0.0)), vec3(1.0 / 2.2));
}

// the picture taken down, the person weighted out: (colour × background, background)
@fragment
fn fs_down(v: V) -> @location(0) vec4<f32> {
    let d = p.info.y;
    let texel = 1.0 / vec2<f32>(textureDimensions(src));
    var sum = vec4(0.0);
    // a d×d box: four bilinear taps, each the mean of 2×2 picture pixels
    let n = max(d / 2.0, 1.0);
    let base = v.uv - texel * (d * 0.5 - 1.0);
    let ni = i32(n);
    for (var y = 0; y < ni; y++) {
        for (var x = 0; x < ni; x++) {
            let uv = select(v.uv, base + texel * vec2(f32(x), f32(y)) * 2.0, d > 1.5);
            let c = textureSampleLevel(src, samp, uv, 0.0);
            let b = 1.0 - textureSampleLevel(matte, samp, uv, 0.0).r;
            sum += vec4(lin(c.rgb) * b, b);
        }
    }
    return sum / f32(ni * ni);
}

// a Gaussian along one direction, at the small size
@fragment
fn fs_blur(v: V) -> @location(0) vec4<f32> {
    let size = vec2<i32>(textureDimensions(src));
    let at = vec2<i32>(v.pos.xy);
    let dir = vec2<i32>(p.blur.zw);
    let sigma = max(p.blur.x, 0.3);
    let reach = i32(p.blur.y);
    var sum = vec4(0.0);
    var wsum = 0.0;
    for (var i = -reach; i <= reach; i++) {
        let q = clamp(at + dir * i, vec2(0), size - vec2(1));
        let w = exp(-f32(i * i) / (2.0 * sigma * sigma));
        sum += textureLoad(src, q, 0) * w;
        wsum += w;
    }
    return sum / wsum;
}

// the sharp picture over the background blurred without the person, through the matte
@fragment
fn fs_final(v: V) -> @location(0) vec4<f32> {
    let c = textureSampleLevel(src, samp, v.uv, 0.0);
    let m = textureSampleLevel(matte, samp, v.uv, 0.0).r;
    let b = textureSampleLevel(blurred, samp, v.uv, 0.0);
    // (deep inside a large person there's no background near: never seen, the matte covers it)
    let back = select(c.rgb, enc(b.rgb / max(b.a, 1e-4)), b.a > 1e-3);
    return vec4(mix(back, c.rgb, m), c.a);
}
"#;

const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;

pub(crate) struct MatteBlur {
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    down: wgpu::RenderPipeline,
    blur: wgpu::RenderPipeline,
    finish: wgpu::RenderPipeline,
    dummy: wgpu::Texture,
    /// Each layer's working textures (small, small again, the result), by its place and size.
    kept: HashMap<usize, (wgpu::Texture, wgpu::Texture, wgpu::Texture)>,
}

impl MatteBlur {
    pub fn new(device: &wgpu::Device) -> MatteBlur {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("matte blur"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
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
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("matte blur"),
            entries: &[
                tex(0),
                tex(1),
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                tex(4),
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let make = |entry: &str| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("matte blur"),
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
                    entry_point: Some(entry),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: FORMAT,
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
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            ..Default::default()
        });
        let dummy = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("matte blur dummy"),
            size: wgpu::Extent3d { width: 1, height: 1, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: FORMAT,
            usage: wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        MatteBlur {
            down: make("fs_down"),
            blur: make("fs_blur"),
            finish: make("fs_final"),
            layout,
            sampler,
            dummy,
            kept: HashMap::new(),
        }
    }

    /// `picture` with what's behind the person blurred by `amount` (0..1, as the Studio's
    /// Blur), `matte` saying where the person is; `linear`: the
    /// picture holds linear light already. A texture of the picture's size, made for layer
    /// `slot` (kept for its next frame).
    #[allow(clippy::too_many_arguments)]
    pub fn run(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        picture: &wgpu::Texture,
        matte: &wgpu::Texture,
        amount: f32,
        linear: bool,
        slot: usize,
    ) -> Option<wgpu::Texture> {
        let (w, h) = (picture.width(), picture.height());
        if w < 2 || h < 2 || amount <= 0.0 {
            return None;
        }
        // as the Studio's camera background blurs (its quarter-size Gaussian, taps spaced out
        // with the amount): about 4 to 32 picture pixels
        let sigma = 4.0 + 28.0 * amount.clamp(0.0, 1.0);
        // blurred at a smaller size, as small as the blur allows
        let d: u32 = if sigma >= 10.0 {
            4
        } else if sigma >= 3.0 {
            2
        } else {
            1
        };
        let (sw, sh) = ((w / d).max(1), (h / d).max(1));
        let texture = |width, height, label| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: FORMAT,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            })
        };
        let fits = |k: &(wgpu::Texture, wgpu::Texture, wgpu::Texture)| {
            (k.0.width(), k.0.height(), k.2.width(), k.2.height()) == (sw, sh, w, h)
        };
        if !self.kept.get(&slot).is_some_and(fits) {
            self.kept.insert(
                slot,
                (
                    texture(sw, sh, "matte blur small"),
                    texture(sw, sh, "matte blur small 2"),
                    texture(w, h, "matte blur out"),
                ),
            );
        }
        let (a, b, out) = self.kept.get(&slot)?.clone();
        let sigma_small = sigma / d as f32;
        let reach = (sigma_small * 3.0).ceil().clamp(1.0, 64.0);
        let uniforms = |dir: (f32, f32)| {
            let v: [f32; 8] = [sigma_small, reach, dir.0, dir.1, if linear { 1.0 } else { 0.0 }, d as f32, 0.0, 0.0];
            let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: None,
                size: 32,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let bytes: Vec<u8> = v.iter().flat_map(|x| x.to_le_bytes()).collect();
            queue.write_buffer(&buffer, 0, &bytes);
            buffer
        };
        let group = |src: &wgpu::Texture, blurred: &wgpu::Texture, u: &wgpu::Buffer| {
            let (sv, mv, bv) = (
                src.create_view(&Default::default()),
                matte.create_view(&Default::default()),
                blurred.create_view(&Default::default()),
            );
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &self.layout,
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&sv) },
                    wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&mv) },
                    wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::Sampler(&self.sampler) },
                    wgpu::BindGroupEntry { binding: 3, resource: u.as_entire_binding() },
                    wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::TextureView(&bv) },
                ],
            })
        };
        let still = uniforms((0.0, 0.0));
        let across = uniforms((1.0, 0.0));
        let down = uniforms((0.0, 1.0));
        let mut encoder = device.create_command_encoder(&Default::default());
        let mut pass = |target: &wgpu::Texture, pipeline: &wgpu::RenderPipeline, g: &wgpu::BindGroup| {
            let view = target.create_view(&Default::default());
            let mut p = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("matte blur"),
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
            p.set_pipeline(pipeline);
            p.set_bind_group(0, g, &[]);
            p.draw(0..3, 0..1);
        };
        pass(&a, &self.down, &group(picture, &self.dummy, &still));
        pass(&b, &self.blur, &group(&a, &self.dummy, &across));
        pass(&a, &self.blur, &group(&b, &self.dummy, &down));
        pass(&out, &self.finish, &group(picture, &a, &still));
        queue.submit([encoder.finish()]);
        Some(out)
    }

    /// The layers not drawn this frame let their textures go.
    pub fn keep_only(&mut self, slots: &[usize]) {
        self.kept.retain(|k, _| slots.contains(k));
    }
}

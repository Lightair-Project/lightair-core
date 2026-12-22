//! A screen drawn with its look: the part of it a zoom shows, then the clicks, the pointer and the
//! keys over it. One drawing for the live picture and for the same screen in a raw take, so the
//! Editor's is what viewers saw.
//!
//! - **What** ([`Drawing`]): the part of the screen shown, and the pictures over it in order
//!   ([`Sprite`]), in the pixels of the screen's own picture. [`sprites`] makes them from where the
//!   pointer is and the clicks; the live picture's come from the system, a take's from its files.
//! - **How** ([`Painter`]): the screen's picture is copied into a texture, through the zoom's view
//!   (a crop scaled up), then the sprites are drawn over it: Lightair's shapes ([`crate::shapes`],
//!   premultiplied, in the look's colour) or the system pointer's own picture, blended as
//!   premultiplied colour, then the keys ([`crate::keycaps`]), which stay put while it zooms.

use std::collections::HashMap;

use crate::keycaps::Shown;
use crate::shapes::{RES, arrow, crosshair, disc, dot, ibeam, ring};

/// A part of a picture: x, y, width and height, shares of it.
pub type Rect = (f32, f32, f32, f32);

/// All of a picture.
pub const WHOLE: Rect = (0.0, 0.0, 1.0, 1.0);

/// The pointer's size in display points at size 1.
pub const POINTS: f32 = 22.0;
/// The side of the system pointer's picture in display points, at its own size.
pub const SYSTEM_POINTS: f32 = 32.0;

/// What's drawn on a screen: the part of it shown (`None`: all of it, not zoomed), then the sprites
/// over it, in order, in the screen's own pixels.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Drawing {
    pub view: Option<Rect>,
    pub sprites: Vec<Sprite>,
    /// The keys pressed ([`crate::keycaps`]), in the screen's pixels, not zoomed.
    pub keys: Vec<Shown>,
}

impl Drawing {
    /// The pointer as it's drawn, when it shows.
    pub fn pointer(&self) -> Option<&Sprite> {
        self.sprites.last().filter(|s| s.opacity > 0.001 && !matches!(s.art, Art::ClickRing | Art::ClickDisc))
    }

    /// Nothing to draw: the screen as it is.
    pub fn is_none(&self) -> bool {
        self.view.is_none() && self.keys.is_empty() && self.sprites.iter().all(|s| s.opacity <= 0.001)
    }
}

/// A picture drawn square, `size` pixels on a side, with its hot spot (a fraction of the size)
/// at `at`, turned by `angle` degrees about it, at `opacity`. Art is premultiplied.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sprite {
    pub art: Art,
    pub at: (f32, f32),
    pub size: f32,
    pub hot: (f32, f32),
    pub angle: f32,
    pub opacity: f32,
}

/// Which picture a sprite draws: Lightair's own shapes ([`crate::shapes`]; the dot, ring and click
/// disc in the look's colour), or the system pointer's own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Art {
    Arrow,
    IBeam,
    Crosshair,
    Dot,
    Ring,
    ClickRing,
    ClickDisc,
    System,
}

/// The pointer now: where it is on the screen (its pixels), its turn (degrees), how much it shows,
/// its shape (`lightair_platform::input::Shape` as a number), and the hot spot of the system
/// pointer's own picture when that's what is drawn.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pose {
    pub at: (f32, f32),
    pub tilt: f32,
    pub opacity: f32,
    pub shape: u8,
    pub system: Option<(f32, f32)>,
}

/// How a pointer and its clicks look: its style (0 pointer, 1 dot, 2 ring), its size (1: the
/// system's), its clicks (0 none, 1 circle, 2 ripple), and as the system draws it (`plain`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Marks {
    pub style: i64,
    pub size: f32,
    pub clicks: i64,
    pub plain: bool,
}

/// The hot spots of the arrow, the I-beam and the crosshair.
fn hots() -> [(f32, f32); 3] {
    static HOTS: std::sync::OnceLock<[(f32, f32); 3]> = std::sync::OnceLock::new();
    *HOTS.get_or_init(|| [arrow().hot, ibeam().hot, crosshair().hot])
}

/// The clicks (where on the screen, in its pixels, and how far along each is, 0 to 1), then the
/// pointer, on a screen `size` pixels big that shows `view` of itself; `scale`: its pixels a
/// display point.
pub fn sprites(
    marks: &Marks,
    pose: &Pose,
    clicks: &[(f32, f32, f32)],
    size: (f32, f32),
    scale: f32,
    view: Option<Rect>,
) -> Vec<Sprite> {
    // the screen's pixels → the view's
    let (vx, vy, vk) = match view {
        Some((x, y, w, _)) => (x * size.0, y * size.1, 1.0 / w.max(1e-6)),
        None => (0.0, 0.0, 1.0),
    };
    let place = |(x, y): (f32, f32)| ((x - vx) * vk, (y - vy) * vk);
    let points = if marks.plain && pose.system.is_some() { SYSTEM_POINTS } else { POINTS };
    let side = points * marks.size * scale * vk;
    let mut out = Vec::new();
    // clicks under the pointer
    for &(x, y, k) in clicks.iter().filter(|_| marks.clicks > 0) {
        let (art, grow, fade) = if marks.clicks == 1 {
            (Art::ClickDisc, 0.9 + 0.3 * k, 0.45)
        } else {
            (Art::ClickRing, 0.6 + 1.4 * k, 0.9)
        };
        out.push(Sprite {
            art,
            at: place((x, y)),
            size: side * 1.6 * grow,
            hot: (0.5, 0.5),
            angle: 0.0,
            opacity: fade * (1.0 - k) * pose.opacity,
        });
    }
    let [arrow_hot, ibeam_hot, cross_hot] = hots();
    let (art, hot, angle) = match (marks.style, pose.shape) {
        (1, _) => (Art::Dot, (0.5, 0.5), 0.0),
        (2, _) => (Art::Ring, (0.5, 0.5), 0.0),
        (_, _) if let Some(hot) = pose.system => (Art::System, hot, 0.0),
        (_, 1) => (Art::IBeam, ibeam_hot, 0.0),
        (_, 3) => (Art::Crosshair, cross_hot, 0.0),
        _ => (Art::Arrow, arrow_hot, pose.tilt),
    };
    out.push(Sprite { art, at: place(pose.at), size: side, hot, angle, opacity: pose.opacity });
    out
}

/// Each sprite's uniforms sit this far apart (the most any device asks for).
const SLOT: u64 = 256;
/// The most sprites drawn on one picture (clicks, the pointer and the keys).
const MOST: usize = 32;
/// The most keycaps on one.
const MOST_KEYS: usize = 3;

const SHADER: &str = r#"
struct Out {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

struct Zoom { view: vec4<f32> };
@group(0) @binding(0) var<uniform> zoom: Zoom;
@group(0) @binding(1) var picture: texture_2d<f32>;
@group(0) @binding(2) var linear: sampler;

@vertex
fn vs_full(@builtin(vertex_index) i: u32) -> Out {
    let p = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    var o: Out;
    o.pos = vec4<f32>(p * 2.0 - 1.0, 0.0, 1.0);
    o.uv = vec2<f32>(p.x, 1.0 - p.y);
    return o;
}

@fragment
fn fs_zoom(v: Out) -> @location(0) vec4<f32> {
    return textureSample(picture, linear, zoom.view.xy + v.uv * zoom.view.zw);
}

struct Sprite {
    at: vec2<f32>,
    size: f32,
    angle: f32,
    hot: vec2<f32>,
    canvas: vec2<f32>,
    opacity: f32,
    pad0: f32,
    pad1: f32,
    pad2: f32,
};
@group(0) @binding(0) var<uniform> sprite: Sprite;
@group(1) @binding(0) var art: texture_2d<f32>;
@group(1) @binding(1) var art_sampler: sampler;

@vertex
fn vs_sprite(@builtin(vertex_index) i: u32) -> Out {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0), vec2<f32>(1.0, 0.0), vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0), vec2<f32>(1.0, 1.0), vec2<f32>(0.0, 1.0),
    );
    let c = corners[i];
    // pixels from the hot spot, turned about it (y down, as the picture's pixels are)
    // (pad0: a wider than tall picture's width over its height; 0 for a square one)
    let aspect = select(1.0, sprite.pad0, sprite.pad0 > 0.0);
    let local = (c - sprite.hot) * vec2<f32>(sprite.size * aspect, sprite.size);
    let s = sin(sprite.angle);
    let k = cos(sprite.angle);
    let px = sprite.at + vec2<f32>(local.x * k - local.y * s, local.x * s + local.y * k);
    var o: Out;
    o.pos = vec4<f32>(px.x / sprite.canvas.x * 2.0 - 1.0, 1.0 - px.y / sprite.canvas.y * 2.0, 0.0, 1.0);
    o.uv = c;
    return o;
}

@fragment
fn fs_sprite(v: Out) -> @location(0) vec4<f32> {
    return textureSample(art, art_sampler, v.uv) * sprite.opacity;
}
"#;

/// The pipelines, made once.
struct Pass {
    zoom: wgpu::RenderPipeline,
    sprite: wgpu::RenderPipeline,
    zoom_layout: wgpu::BindGroupLayout,
    art_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    /// The zoom's view, and each sprite's uniforms (`SLOT` apart).
    zoom_uniform: wgpu::Buffer,
    sprite_uniforms: wgpu::Buffer,
    sprite_group: wgpu::BindGroup,
}

impl Pass {
    fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Pass {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("pointer"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let uniform = |binding, dynamic| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: dynamic,
                min_binding_size: None,
            },
            count: None,
        };
        let texture = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let sampler = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
            count: None,
        };
        let zoom_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("pointer zoom"),
            entries: &[uniform(0, false), texture(1), sampler(2)],
        });
        let uniform_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("pointer sprite"),
            entries: &[uniform(0, true)],
        });
        let art_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("pointer art"),
            entries: &[texture(0), sampler(1)],
        });
        let pipeline =
            |layouts: &[Option<&wgpu::BindGroupLayout>], vs: &str, fs: &str, blend: Option<wgpu::BlendState>| {
                let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("pointer"),
                    bind_group_layouts: layouts,
                    immediate_size: 0,
                });
                device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some("pointer"),
                    layout: Some(&layout),
                    vertex: wgpu::VertexState {
                        module: &module,
                        entry_point: Some(vs),
                        compilation_options: Default::default(),
                        buffers: &[],
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &module,
                        entry_point: Some(fs),
                        compilation_options: Default::default(),
                        targets: &[Some(wgpu::ColorTargetState { format, blend, write_mask: wgpu::ColorWrites::ALL })],
                    }),
                    primitive: Default::default(),
                    depth_stencil: None,
                    multisample: Default::default(),
                    multiview_mask: None,
                    cache: None,
                })
            };
        let zoom = pipeline(&[Some(&zoom_layout)], "vs_full", "fs_zoom", None);
        let sprite = pipeline(
            &[Some(&uniform_layout), Some(&art_layout)],
            "vs_sprite",
            "fs_sprite",
            Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
        );
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("pointer"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let buffer = |size| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("pointer"),
                size,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        };
        let zoom_uniform = buffer(16);
        let sprite_uniforms = buffer(SLOT * MOST as u64);
        let sprite_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("pointer sprite"),
            layout: &uniform_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: &sprite_uniforms,
                    offset: 0,
                    size: wgpu::BufferSize::new(48),
                }),
            }],
        });
        Pass { zoom, sprite, zoom_layout, art_layout, sampler, zoom_uniform, sprite_uniforms, sprite_group }
    }

    fn art_group(&self, device: &wgpu::Device, art: &wgpu::TextureView) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("pointer art"),
            layout: &self.art_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(art) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(&self.sampler) },
            ],
        })
    }
}

/// The system pointer's own picture: square, premultiplied RGBA, `side` pixels; `serial` changes
/// when it does.
#[derive(Debug, Clone, Copy)]
pub struct SystemPicture<'a> {
    pub rgba: &'a [u8],
    pub side: u32,
    pub serial: u64,
}

/// Draws screens with their looks: the pipelines and the art, kept from one frame to the next.
#[derive(Default)]
pub struct Painter {
    /// Draws into as many bits as the screen's picture has (a decoded one's more than eight); else
    /// into eight.
    pub deep: bool,
    /// By the format drawn into.
    pass: HashMap<wgpu::TextureFormat, Pass>,
    /// The art as textures, by what it is and (for the coloured ones) its colour.
    art: HashMap<(Art, u32), wgpu::TextureView>,
    /// The system pointer's picture, by its serial.
    system: Option<(u64, wgpu::TextureView)>,
    /// The keycaps' pictures as textures, by their ids.
    strips: HashMap<u64, wgpu::TextureView>,
}

impl Painter {
    /// `picture` as `drawing` shows it, drawn into `target` (made again when its size or kind
    /// isn't right). `color`: the dot's, the ring's and the click disc's (0xAABBGGRR). `None` when a
    /// sprite draws the system pointer and `system` isn't given.
    #[allow(clippy::too_many_arguments)]
    pub fn paint(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        picture: &wgpu::Texture,
        size: (u32, u32),
        drawing: &Drawing,
        color: u32,
        system: Option<SystemPicture>,
        target: &mut Option<wgpu::Texture>,
    ) -> Option<wgpu::Texture> {
        let format = match picture.format() {
            wgpu::TextureFormat::Rgba16Float if self.deep => wgpu::TextureFormat::Rgba16Float,
            _ => wgpu::TextureFormat::Rgba8Unorm,
        };
        let pass = self.pass.entry(format).or_insert_with(|| Pass::new(device, format));
        if target.as_ref().is_none_or(|t| (t.width(), t.height()) != size || t.format() != format) {
            *target = Some(device.create_texture(&wgpu::TextureDescriptor {
                label: Some("pointer"),
                size: wgpu::Extent3d { width: size.0.max(1), height: size.1.max(1), depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            }));
        }
        let target = target.clone()?;
        let view = drawing.view.unwrap_or(WHOLE);
        queue.write_buffer(&pass.zoom_uniform, 0, &floats(&[view.0, view.1, view.2, view.3]));
        let picture_view = picture.create_view(&Default::default());
        let zoom_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("pointer zoom"),
            layout: &pass.zoom_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: pass.zoom_uniform.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&picture_view) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::Sampler(&pass.sampler) },
            ],
        });
        // the sprites' uniforms and art
        let sprites: Vec<_> = drawing.sprites.iter().filter(|s| s.opacity > 0.001).take(MOST - MOST_KEYS).collect();
        // the keycaps follow the sprites, each a picture of its own size
        let keys: Vec<_> = drawing.keys.iter().take(MOST_KEYS).collect();
        let mut uniforms = vec![0u8; SLOT as usize * (sprites.len() + keys.len()).max(1)];
        for (n, s) in sprites.iter().enumerate() {
            let at = n * SLOT as usize;
            let values = [
                s.at.0,
                s.at.1,
                s.size,
                s.angle.to_radians(),
                s.hot.0,
                s.hot.1,
                size.0 as f32,
                size.1 as f32,
                s.opacity,
                0.0,
                0.0,
                0.0,
            ];
            uniforms[at..at + 48].copy_from_slice(&floats(&values));
        }
        for (n, k) in keys.iter().enumerate() {
            let at = (sprites.len() + n) * SLOT as usize;
            let (w, h) = (k.raster.size.0 as f32, k.raster.size.1 as f32);
            let values = [k.x, k.y, h, 0.0, 0.0, 0.0, size.0 as f32, size.1 as f32, k.opacity, w / h, 0.0, 0.0];
            uniforms[at..at + 48].copy_from_slice(&floats(&values));
        }
        queue.write_buffer(&pass.sprite_uniforms, 0, &uniforms);
        let mut groups = Vec::with_capacity(sprites.len() + keys.len());
        for s in &sprites {
            let art = match s.art {
                Art::System => {
                    let p = system?;
                    if self.system.as_ref().is_none_or(|(serial, _)| *serial != p.serial) {
                        self.system = Some((p.serial, art_view(device, queue, p.rgba, (p.side, p.side))));
                    }
                    self.system.as_ref().map(|(_, g)| g.clone())?
                }
                art => {
                    let key = (art, if coloured(art) { color } else { 0 });
                    self.art
                        .entry(key)
                        .or_insert_with(|| art_view(device, queue, &bitmap(art, color), (RES as u32, RES as u32)))
                        .clone()
                }
            };
            groups.push(pass.art_group(device, &art));
        }
        for k in &keys {
            if self.strips.len() > 64 {
                self.strips.clear();
            }
            let strip =
                self.strips.entry(k.id).or_insert_with(|| art_view(device, queue, &k.raster.rgba, k.raster.size));
            groups.push(pass.art_group(device, strip));
        }
        let target_view = target.create_view(&Default::default());
        let mut encoder = device.create_command_encoder(&Default::default());
        {
            let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("pointer"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target_view,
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
            rp.set_pipeline(&pass.zoom);
            rp.set_bind_group(0, &zoom_group, &[]);
            rp.draw(0..3, 0..1);
            rp.set_pipeline(&pass.sprite);
            for (n, group) in groups.iter().enumerate() {
                rp.set_bind_group(0, &pass.sprite_group, &[(n as u64 * SLOT) as u32]);
                rp.set_bind_group(1, group, &[]);
                rp.draw(0..6, 0..1);
            }
        }
        queue.submit([encoder.finish()]);
        Some(target)
    }
}

/// Whether `art` is drawn in the look's colour.
fn coloured(art: Art) -> bool {
    matches!(art, Art::Dot | Art::Ring | Art::ClickDisc)
}

/// Lightair's picture for `art` (premultiplied RGBA, `RES` square).
fn bitmap(art: Art, color: u32) -> Vec<u8> {
    let rgb =
        [(color & 0xFF) as f32 / 255.0, ((color >> 8) & 0xFF) as f32 / 255.0, ((color >> 16) & 0xFF) as f32 / 255.0];
    match art {
        Art::Arrow => arrow().rgba,
        Art::IBeam => ibeam().rgba,
        Art::Crosshair => crosshair().rgba,
        Art::Dot => dot(rgb).rgba,
        Art::Ring => ring(rgb, 0.36, 0.08).rgba,
        Art::ClickRing => ring([1.0, 1.0, 1.0], 0.44, 0.05).rgba,
        Art::ClickDisc => disc(rgb).rgba,
        Art::System => Vec::new(),
    }
}

/// An RGBA picture as a texture.
fn art_view(device: &wgpu::Device, queue: &wgpu::Queue, rgba: &[u8], (w, h): (u32, u32)) -> wgpu::TextureView {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("pointer art"),
        size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    if rgba.len() >= (w * h * 4) as usize {
        queue.write_texture(
            texture.as_image_copy(),
            &rgba[..(w * h * 4) as usize],
            wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(w * 4), rows_per_image: Some(h) },
            wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
        );
    }
    texture.create_view(&Default::default())
}

fn floats(values: &[f32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}

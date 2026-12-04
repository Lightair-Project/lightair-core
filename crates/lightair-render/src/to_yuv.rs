//! An export's last pass on the GPU: the renderer's frame (premultiplied R'G'B'A, 16-bit float
//! for an export, 8-bit elsewhere) placed and scaled into the output picture and written the way
//! its encoder takes it, at the encoder's precision: Y'CbCr planes with the export's matrix and
//! range (NV12, P010, 10-bit 4:2:2 and 4:4:4, 16-bit A·Y'CbCr), alpha, or R'G'B'A. Codes of 8
//! bits are dithered (an ordered pattern, the same every frame); wider ones are rounded.
//!
//! The planes are any textures of the right formats: an encoder's own pixel buffers (macOS,
//! [`crate::to_yuv::Converter::convert`] into Metal textures over their IOSurfaces), an
//! encoder's own input textures (Windows: the planes of a shared NV12 or P010 texture, written
//! through plane views as normalised samples), or textures read back for a software encoder
//! ([`crate::to_yuv::Readback`]).

use lightair_encode::Color;

/// Where the frame goes in the output picture, and how much of it it covers.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Place {
    /// The output picture's size.
    pub out: (u32, u32),
    /// The frame's rectangle in it (x, y, w, h), in output pixels.
    pub rect: (f32, f32, f32, f32),
}

impl Place {
    /// `frame` fitted inside `out`, centred, its aspect kept (the rest is the border).
    pub fn fit(frame: (u32, u32), out: (u32, u32)) -> Place {
        let (fw, fh) = (frame.0.max(1) as f32, frame.1.max(1) as f32);
        let (ow, oh) = (out.0 as f32, out.1 as f32);
        let k = (ow / fw).min(oh / fh);
        let (w, h) = (fw * k, fh * k);
        // whole pixels, so a picture the same shape fills the output exactly
        let (w, h) = (w.round().min(ow), h.round().min(oh));
        Place { out, rect: (((ow - w) / 2.0).floor(), ((oh - h) / 2.0).floor(), w, h) }
    }
}

/// What a pass writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Pass {
    /// Y' into an `R8Uint` or `R16Uint` plane.
    Luma,
    /// Cb, Cr into an `Rg8Uint` or `Rg16Uint` plane of the chroma's size.
    Chroma,
    /// Alpha into an `R8Uint` plane.
    Alpha,
    /// A, Y', Cb, Cr into one `Rgba16Uint` plane (4:4:4).
    Aycc,
    /// R'G'B'A as integers into `Rgba16Uint` (or `Rgba8Uint`).
    RgbaUint,
    /// R'G'B'A into `Rgba8Unorm` or `Bgra8Unorm`.
    RgbaUnorm,
    /// Y' as a normalised sample into an `R8Unorm` or `R16Unorm` plane view (the code over the
    /// container's largest code, so it lands exactly).
    LumaUnorm,
    /// Cb, Cr as normalised samples into an `Rg8Unorm` or `Rg16Unorm` plane view.
    ChromaUnorm,
}

impl Pass {
    fn entry(self) -> &'static str {
        match self {
            Pass::Luma => "fs_luma",
            Pass::Chroma => "fs_chroma",
            Pass::Alpha => "fs_alpha",
            Pass::Aycc => "fs_aycc",
            Pass::RgbaUint => "fs_rgba_uint",
            Pass::RgbaUnorm => "fs_rgba_unorm",
            Pass::LumaUnorm => "fs_luma_unorm",
            Pass::ChromaUnorm => "fs_chroma_unorm",
        }
    }
}

/// How samples are coded.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Coding {
    /// The matrix and range (Y'CbCr passes).
    pub color: Color,
    /// Bits of a code: 8, 10, 12 or 16.
    pub bits: u32,
    /// Bits the container shifts the code up by (6 for 10 bits in the high bits of 16).
    pub shift: u32,
    /// Chroma subsampling across and down (1 or 2).
    pub sub: (u32, u32),
    /// The output keeps the alpha channel.
    pub alpha: bool,
    /// The colour is written without the alpha multiplied in.
    pub straight: bool,
    /// The alpha channel's largest code (255, 65535); for the normalised passes
    /// ([`Pass::LumaUnorm`], [`Pass::ChromaUnorm`]) the container's largest code.
    pub alpha_max: u32,
    /// Dither for 8-bit codes, in codes (1.0: ±½); 0 for wider codes.
    pub dither: f32,
}

impl Coding {
    /// Y'CbCr at `bits` with `sub` subsampling, its codes in the high bits of `container` bits.
    pub fn ycbcr(color: Color, bits: u32, container: u32, sub: (u32, u32)) -> Coding {
        Coding {
            color,
            bits,
            shift: container.saturating_sub(bits),
            sub,
            alpha: false,
            straight: false,
            alpha_max: (1u32 << container.min(16)) - 1,
            dither: if bits <= 8 { 1.0 } else { 0.0 },
        }
    }

    /// R'G'B'A at `bits` (8 or 16-bit containers), alpha kept straight or premultiplied.
    pub fn rgba(bits: u32, alpha: bool, straight: bool) -> Coding {
        Coding {
            color: Color::BT709,
            bits,
            shift: 0,
            sub: (1, 1),
            alpha,
            straight,
            alpha_max: (1u32 << bits) - 1,
            dither: if bits <= 8 { 1.0 } else { 0.0 },
        }
    }

    pub fn with_alpha(mut self, straight: bool) -> Coding {
        self.alpha = true;
        self.straight = straight;
        self
    }
}

/// Kr and Kb of an ISO/IEC 23091-2 matrix (BT.709 for those this doesn't know).
fn kr_kb(matrix: u16) -> (f32, f32) {
    match matrix {
        5 | 6 => (0.299, 0.114),
        9 | 10 => (0.2627, 0.0593),
        7 => (0.212, 0.087),
        _ => (0.2126, 0.0722),
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Uniforms {
    ry: [f32; 4],
    rcb: [f32; 4],
    rcr: [f32; 4],
    code: [f32; 4],
    limits: [f32; 4],
    place: [f32; 4],
    src: [f32; 4],
    sub: [f32; 4],
    border: [f32; 4],
}

impl Uniforms {
    fn bytes(&self) -> &[u8] {
        // SAFETY: plain f32s, no padding
        unsafe { std::slice::from_raw_parts((self as *const Uniforms).cast(), std::mem::size_of::<Uniforms>()) }
    }

    fn new(coding: &Coding, place: &Place, frame: (u32, u32), border: [f32; 4]) -> Uniforms {
        let (kr, kb) = kr_kb(coding.color.matrix);
        let kg = 1.0 - kr - kb;
        let cb = 2.0 * (1.0 - kb);
        let cr = 2.0 * (1.0 - kr);
        let unit = (1u64 << coding.bits) as f32;
        let k = unit / 256.0;
        let (yo, ys, co, cs) = if coding.color.full_range {
            (0.0, unit - 1.0, unit / 2.0, unit - 1.0)
        } else {
            (16.0 * k, 219.0 * k, 128.0 * k, 224.0 * k)
        };
        // taps across and down: enough to cover what one output pixel takes of the frame
        let taps = |frame: u32, drawn: f32| (frame as f32 / drawn.max(1.0)).ceil().clamp(1.0, 4.0);
        Uniforms {
            ry: [kr, kg, kb, 0.0],
            rcb: [-kr / cb, -kg / cb, 0.5, 0.0],
            rcr: [0.5, -kg / cr, -kb / cr, 0.0],
            code: [yo, ys, co, cs],
            limits: [unit - 1.0, (1u32 << coding.shift) as f32, coding.dither, coding.alpha_max as f32],
            place: [place.rect.0, place.rect.1, place.rect.2.max(1.0), place.rect.3.max(1.0)],
            src: [frame.0 as f32, frame.1 as f32, taps(frame.0, place.rect.2), taps(frame.1, place.rect.3)],
            sub: [
                coding.sub.0 as f32,
                coding.sub.1 as f32,
                if coding.straight { 1.0 } else { 0.0 },
                if coding.alpha { 1.0 } else { 0.0 },
            ],
            border,
        }
    }
}

/// One target of a conversion: a pass and the texture it writes (the plane of it, for a
/// multi-planar texture).
pub struct Target<'a> {
    pub pass: Pass,
    pub texture: &'a wgpu::Texture,
    pub aspect: wgpu::TextureAspect,
}

impl<'a> Target<'a> {
    /// `pass` writing all of `texture`.
    pub fn whole(pass: Pass, texture: &'a wgpu::Texture) -> Target<'a> {
        Target { pass, texture, aspect: wgpu::TextureAspect::All }
    }
}

/// The pipelines, made once per device.
pub struct Converter {
    device: wgpu::Device,
    module: wgpu::ShaderModule,
    layout: wgpu::BindGroupLayout,
    pipeline_layout: wgpu::PipelineLayout,
    sampler: wgpu::Sampler,
    pipelines: std::collections::HashMap<(Pass, wgpu::TextureFormat), wgpu::RenderPipeline>,
    uniforms: wgpu::Buffer,
}

impl Converter {
    pub fn new(device: &wgpu::Device) -> Converter {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("lightair-to-yuv"),
            source: wgpu::ShaderSource::Wgsl(include_str!("to_yuv.wgsl").into()),
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("lightair-to-yuv"),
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
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("lightair-to-yuv"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            ..Default::default()
        });
        let uniforms = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("lightair-to-yuv"),
            size: std::mem::size_of::<Uniforms>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Converter {
            device: device.clone(),
            module,
            layout,
            pipeline_layout,
            sampler,
            pipelines: Default::default(),
            uniforms,
        }
    }

    fn pipeline(&mut self, pass: Pass, format: wgpu::TextureFormat) -> &wgpu::RenderPipeline {
        let (device, module, layout) = (&self.device, &self.module, &self.pipeline_layout);
        self.pipelines.entry((pass, format)).or_insert_with(|| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("lightair-to-yuv"),
                layout: Some(layout),
                vertex: wgpu::VertexState {
                    module,
                    entry_point: Some("vs"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module,
                    entry_point: Some(pass.entry()),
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
        })
    }

    /// Records the passes writing `frame` into `targets` as `coding` and `place` say (where the
    /// frame doesn't reach: `border`, premultiplied), into `encoder`. The uniforms are written
    /// through `queue`: submit before the next conversion.
    #[allow(clippy::too_many_arguments)]
    pub fn convert(
        &mut self,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        frame: &wgpu::Texture,
        coding: &Coding,
        place: &Place,
        border: [f32; 4],
        targets: &[Target<'_>],
    ) {
        let u = Uniforms::new(coding, place, (frame.width(), frame.height()), border);
        queue.write_buffer(&self.uniforms, 0, u.bytes());
        let view = frame.create_view(&Default::default());
        let group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("lightair-to-yuv"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: self.uniforms.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&view) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::Sampler(&self.sampler) },
            ],
        });
        for t in targets {
            // a plane view's format is the plane's (R8Unorm, Rg16Unorm…)
            let format = t.texture.format().aspect_specific_format(t.aspect).unwrap_or(t.texture.format());
            let pipeline = self.pipeline(t.pass, format).clone();
            let out = t.texture.create_view(&wgpu::TextureViewDescriptor { aspect: t.aspect, ..Default::default() });
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("lightair-to-yuv"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &out,
                    resolve_target: None,
                    depth_slice: None,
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
            pass.set_pipeline(&pipeline);
            pass.set_bind_group(0, &group, &[]);
            pass.draw(0..3, 0..1);
        }
    }
}

/// Textures a conversion writes into and reads back, for encoders that take pictures in memory
/// (software encoders, still pictures).
pub struct Readback {
    pub textures: Vec<(Pass, wgpu::Texture)>,
    buffers: Vec<(wgpu::Buffer, u32, u32)>,
}

/// One plane read back: its rows packed (no padding), and its size.
pub struct Plane {
    pub data: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// Bytes per sample.
    pub bytes: u32,
}

impl Plane {
    /// Its samples as `u16`s (16-bit planes).
    pub fn u16s(&self) -> Vec<u16> {
        self.data.as_chunks::<2>().0.iter().map(|b| u16::from_le_bytes(*b)).collect()
    }
}

fn bytes_per_pixel(format: wgpu::TextureFormat) -> u32 {
    use wgpu::TextureFormat as F;
    match format {
        F::R8Uint => 1,
        F::Rg8Uint | F::R16Uint => 2,
        F::Rgba8Uint | F::Rgba8Unorm | F::Bgra8Unorm | F::Rg16Uint => 4,
        F::Rgba16Uint => 8,
        _ => 4,
    }
}

impl Readback {
    /// Planes of `(pass, format, size)`.
    pub fn new(device: &wgpu::Device, planes: &[(Pass, wgpu::TextureFormat, (u32, u32))]) -> Readback {
        let mut textures = Vec::new();
        let mut buffers = Vec::new();
        for (pass, format, (w, h)) in planes {
            let t = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("lightair-export-plane"),
                size: wgpu::Extent3d { width: *w, height: *h, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: *format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let row = (w * bytes_per_pixel(*format)).div_ceil(256) * 256;
            let b = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("lightair-export-plane"),
                size: (row * h) as u64,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            textures.push((*pass, t));
            buffers.push((b, row, *h));
        }
        Readback { textures, buffers }
    }

    pub fn targets(&self) -> Vec<Target<'_>> {
        self.textures.iter().map(|(pass, texture)| Target::whole(*pass, texture)).collect()
    }

    /// Records the copies into the read-back buffers.
    pub fn copy(&self, encoder: &mut wgpu::CommandEncoder) {
        for ((_, t), (b, row, h)) in self.textures.iter().zip(&self.buffers) {
            encoder.copy_texture_to_buffer(
                t.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: b,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(*row),
                        rows_per_image: Some(*h),
                    },
                },
                wgpu::Extent3d { width: t.width(), height: t.height(), depth_or_array_layers: 1 },
            );
        }
    }

    /// The planes, once the copies submitted have finished (waits for the GPU).
    pub fn read(&self, device: &wgpu::Device) -> Option<Vec<Plane>> {
        for (b, _, _) in &self.buffers {
            b.slice(..).map_async(wgpu::MapMode::Read, |_| {});
        }
        device.poll(wgpu::PollType::wait_indefinitely()).ok()?;
        let mut out = Vec::with_capacity(self.buffers.len());
        for ((_, t), (b, row, h)) in self.textures.iter().zip(&self.buffers) {
            let bpp = bytes_per_pixel(t.format());
            let w = t.width();
            let mut data = Vec::with_capacity((w * bpp * h) as usize);
            {
                let view = b.slice(..).get_mapped_range().ok()?;
                for y in 0..*h as usize {
                    let start = y * *row as usize;
                    data.extend_from_slice(&view[start..start + (w * bpp) as usize]);
                }
            }
            b.unmap();
            out.push(Plane { data, width: w, height: *h, bytes: bpp });
        }
        Some(out)
    }
}

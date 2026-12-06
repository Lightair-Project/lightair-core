//! A finished frame drawn into a MediaCodec encoder's input surface: a wgpu surface on the
//! encoder's `ANativeWindow`, each frame given its time as the buffer's timestamp through
//! `VK_GOOGLE_display_timing` (Android's swapchain passes a present's desired time to
//! `native_window_set_buffers_timestamp`, which the encoder takes as the picture's time). Nothing
//! is read back: the encoder converts the RGB to Y′CbCr itself.

use wgpu::hal::api::Vulkan;

/// Added to every frame's time: a buffer timestamp of 0 means "none" to Android. lightair-encode's
/// Android encoder takes it off again (its `TIME_OFFSET_NS`).
pub const TIME_OFFSET_NS: i64 = 1_000_000_000;

const BLIT: &str = r#"
@group(0) @binding(0) var frame: texture_2d<f32>;

@vertex
fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let p = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    return vec4<f32>(p * 2.0 - 1.0, 0.0, 1.0);
}

// the frame's premultiplied R'G'B' over black, opaque, one texel a pixel; half a level up, as the
// encoder's own conversion to Y'CbCr rounds down (an A50s's: a level darker without it; 0.4-0.7
// from the source with it, 7 December 2026)
@fragment
fn fs(@builtin(position) at: vec4<f32>) -> @location(0) vec4<f32> {
    let c = textureLoad(frame, vec2<i32>(at.xy), 0);
    return vec4<f32>(clamp(c.rgb + vec3<f32>(0.5 / 255.0), vec3<f32>(0.0), vec3<f32>(1.0)), 1.0);
}
"#;

pub struct EncoderSurface {
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    window: *mut ndk_sys::ANativeWindow,
    timing: bool,
    presented: u32,
}

unsafe impl Send for EncoderSurface {}

impl EncoderSurface {
    /// A surface on an encoder's `window` (a reference is taken and released when dropped) for
    /// frames of `size`. `None` when the shared device can't present there or can't time its
    /// frames (no `VK_GOOGLE_display_timing`).
    ///
    /// # Safety
    /// `window` must be a valid `ANativeWindow`.
    pub unsafe fn new(window: *mut ndk_sys::ANativeWindow, size: (u32, u32)) -> Option<EncoderSurface> {
        use raw_window_handle::{AndroidDisplayHandle, AndroidNdkWindowHandle, RawDisplayHandle, RawWindowHandle};
        let gpu = crate::compose::shared_gpu().ok()?;
        let timing = gpu.device.features().contains(wgpu::Features::VULKAN_GOOGLE_DISPLAY_TIMING);
        if !timing {
            tracing::info!("the GPU can't time an encoder's frames: no drawing into its surface");
            return None;
        }
        let ptr = std::ptr::NonNull::new(window.cast::<std::ffi::c_void>())?;
        unsafe { ndk_sys::ANativeWindow_acquire(window) };
        let release = || unsafe { ndk_sys::ANativeWindow_release(window) };
        let target = wgpu::SurfaceTargetUnsafe::RawHandle {
            raw_display_handle: Some(RawDisplayHandle::Android(AndroidDisplayHandle::new())),
            raw_window_handle: RawWindowHandle::AndroidNdk(AndroidNdkWindowHandle::new(ptr)),
        };
        let surface = match unsafe { gpu.instance.create_surface_unsafe(target) } {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(%e, "no surface on the encoder's window");
                release();
                return None;
            }
        };
        let caps = surface.get_capabilities(&gpu.adapter);
        // the frame's R'G'B' written as they are: a format with no sRGB encoding on write
        let Some(format) = caps.formats.iter().copied().find(|f| *f == wgpu::TextureFormat::Rgba8Unorm) else {
            tracing::warn!(formats = ?caps.formats, "the encoder's surface offers no RGBA8");
            release();
            return None;
        };
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: size.0.max(1),
            height: size.1.max(1),
            present_mode: wgpu::PresentMode::Fifo,
            desired_maximum_frame_latency: 2,
            alpha_mode: caps.alpha_modes.first().copied().unwrap_or(wgpu::CompositeAlphaMode::Auto),
            view_formats: vec![],
            color_space: wgpu::SurfaceColorSpace::Auto,
        };
        let scope = gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
        surface.configure(&gpu.device, &config);
        if let Some(e) = pollster::block_on(scope.pop()) {
            tracing::warn!(%e, "the encoder's surface couldn't be configured");
            release();
            return None;
        }
        let device = &gpu.device;
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("lightair-encoder-blit"),
            source: wgpu::ShaderSource::Wgsl(BLIT.into()),
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: None,
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            }],
        });
        let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("lightair-encoder-blit"),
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
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState { format, blend: None, write_mask: wgpu::ColorWrites::ALL })],
            }),
            multiview_mask: None,
            cache: None,
        });
        Some(EncoderSurface { surface, config, pipeline, layout, window, timing, presented: 0 })
    }

    /// Draws `frame` (premultiplied R′G′B′A, any float or unorm format, the surface's size) into
    /// the encoder as the picture shown at `pts_ns` (from 0, rising). Waits while the encoder is
    /// behind. False when it couldn't (the export stops).
    pub fn draw(&mut self, frame: &wgpu::Texture, pts_ns: i64) -> bool {
        let Ok(gpu) = crate::compose::shared_gpu() else { return false };
        let texture = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(t) | wgpu::CurrentSurfaceTexture::Suboptimal(t) => t,
            other => {
                tracing::warn!(?other, "the encoder's surface gave no buffer");
                self.surface.configure(&gpu.device, &self.config);
                return false;
            }
        };
        let view = texture.texture.create_view(&Default::default());
        let source = frame.create_view(&Default::default());
        let group = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &self.layout,
            entries: &[wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&source) }],
        });
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("lightair-encoder-blit"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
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
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &group, &[]);
            pass.draw(0..3, 0..1);
        }
        gpu.queue.submit([encoder.finish()]);
        if self.timing {
            self.presented += 1;
            let at = vk_time(pts_ns);
            if let Some(hal) = unsafe { self.surface.as_hal::<Vulkan>() } {
                hal.set_next_present_time(ash::vk::PresentTimeGOOGLE {
                    present_id: self.presented,
                    desired_present_time: at,
                });
            }
        }
        gpu.queue.present(texture);
        true
    }
}

fn vk_time(pts_ns: i64) -> u64 {
    (pts_ns.max(0) + TIME_OFFSET_NS) as u64
}

impl Drop for EncoderSurface {
    fn drop(&mut self) {
        if let Ok(gpu) = crate::compose::shared_gpu() {
            let _ = gpu.device.poll(wgpu::PollType::wait_indefinitely());
        }
        unsafe { ndk_sys::ANativeWindow_release(self.window) };
    }
}

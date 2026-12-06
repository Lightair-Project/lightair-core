//! `AHardwareBuffer`s drawn by the GPU with no copy: each buffer imported into Vulkan as it is (its
//! own, often driver-private, Y′CbCr format through a `VkSamplerYcbcrConversion`) and drawn by a
//! small raw Vulkan pass recorded inside wgpu's own command encoder, into an RGBA target.
//!
//! - [`Importer::draw`] draws into a texture the caller made and primed (sampled once through
//!   wgpu): the engine's camera frames, into RGBA8.
//! - [`Importer::picture`] makes the target itself, as a Vulkan image handed to wgpu already drawn
//!   and in its sampled layout (wgpu takes images made outside it as initialised): decoded media,
//!   into `Rgba16Float`, with the track's own matrix and range and the picture's crop.
//!
//! Each import (image, memory, view, framebuffer) and the buffer it came from are kept until the
//! GPU has done the work that read them.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ash::vk;
use ash::vk::Handle;
use wgpu::hal::api::Vulkan;

/// The Y′CbCr conversion to sample with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Ycbcr {
    /// What the driver suggests for the buffer (a camera's).
    Suggested,
    /// A matrix (H.273 code: 1 BT.709, 5/6 BT.601, 9/10 BT.2020) and range, from the stream.
    Stream { matrix: u8, full_range: bool },
}

/// What one Y′CbCr format (external or not), conversion and target format are drawn with.
struct Conversion {
    conversion: vk::SamplerYcbcrConversion,
    sampler: vk::Sampler,
    set_layout: vk::DescriptorSetLayout,
    layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    pool: vk::DescriptorPool,
}

/// (external format, format, model, range, target format)
type Key = (u64, i32, i32, i32, i32);

/// A buffer imported, kept until the GPU is surely done with it.
struct InFlight {
    done: Arc<AtomicBool>,
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
    set: (vk::DescriptorPool, vk::DescriptorSet),
    /// A framebuffer made for this draw alone (a target made by [`Importer::picture`]), and its view.
    framebuffer: Option<(vk::Framebuffer, vk::ImageView)>,
    _keep: Arc<dyn Send + Sync>,
}

/// Imports waited for once this many are in flight.
const MOST_IN_FLIGHT: usize = 24;

pub struct Importer {
    device: ash::Device,
    instance: ash::Instance,
    physical: vk::PhysicalDevice,
    ahb: ash::android::external_memory_android_hardware_buffer::Device,
    family: u32,
    vertex: vk::ShaderModule,
    fragment: vk::ShaderModule,
    /// One render pass per target format.
    passes: HashMap<i32, vk::RenderPass>,
    conversions: HashMap<Key, Conversion>,
    /// Callers' targets' views and framebuffers, by their image.
    targets: HashMap<u64, (vk::ImageView, vk::Framebuffer, (u32, u32))>,
    in_flight: VecDeque<InFlight>,
}

unsafe impl Send for Importer {}

fn vk_format(format: wgpu::TextureFormat) -> Option<vk::Format> {
    Some(match format {
        wgpu::TextureFormat::Rgba8Unorm => vk::Format::R8G8B8A8_UNORM,
        wgpu::TextureFormat::Rgba16Float => vk::Format::R16G16B16A16_SFLOAT,
        _ => return None,
    })
}

const COLOUR: vk::ImageSubresourceRange = vk::ImageSubresourceRange {
    aspect_mask: vk::ImageAspectFlags::COLOR,
    base_mip_level: 0,
    level_count: 1,
    base_array_layer: 0,
    layer_count: 1,
};

/// The push constant for a picture turned `turns` quarter turns clockwise to be upright (mirrored
/// as [`crate::ycbcr_spirv::transform`] does), showing only `crop` (left, top, width, height) of a buffer
/// of `size`.
pub fn transform(turns: u8, mirrored: bool, crop: (u32, u32, u32, u32), size: (u32, u32)) -> [f32; 8] {
    let t = crate::ycbcr_spirv::transform(turns as u32 * 90, mirrored);
    let (sx, sy) = (crop.2 as f32 / size.0.max(1) as f32, crop.3 as f32 / size.1.max(1) as f32);
    let (cx, cy) = (crop.0 as f32 / size.0.max(1) as f32, crop.1 as f32 / size.1.max(1) as f32);
    [t[0] * sx, t[1] * sx, t[2] * sy, t[3] * sy, t[4] * sx + cx, t[5] * sy + cy, 0.0, 0.0]
}

impl Importer {
    pub fn new(device: &wgpu::Device) -> Option<Importer> {
        let hal = unsafe { device.as_hal::<Vulkan>() }?;
        let raw = hal.raw_device().clone();
        let instance = hal.shared_instance().raw_instance().clone();
        let physical = hal.raw_physical_device();
        let ahb = ash::android::external_memory_android_hardware_buffer::Device::new(&instance, &raw);
        let family = hal.queue_family_index();
        let module = |words: &[u32]| unsafe {
            raw.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(words), None)
        };
        let vertex = module(&crate::ycbcr_spirv::vertex()).ok()?;
        let fragment = module(&crate::ycbcr_spirv::fragment()).ok()?;
        Some(Importer {
            device: raw,
            instance,
            physical,
            ahb,
            family,
            vertex,
            fragment,
            passes: HashMap::new(),
            conversions: HashMap::new(),
            targets: HashMap::new(),
            in_flight: VecDeque::new(),
        })
    }

    /// The render pass for targets of `format`: `initial` → drawn → `last`.
    fn pass(&mut self, format: vk::Format) -> Option<vk::RenderPass> {
        if let Some(p) = self.passes.get(&format.as_raw()) {
            return Some(*p);
        }
        // the layouts are moved by barriers around the pass: it stays in COLOR_ATTACHMENT_OPTIMAL
        let attachment = vk::AttachmentDescription::default()
            .format(format)
            .samples(vk::SampleCountFlags::TYPE_1)
            .load_op(vk::AttachmentLoadOp::DONT_CARE)
            .store_op(vk::AttachmentStoreOp::STORE)
            .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
            .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
            .initial_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
            .final_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL);
        let colour =
            [vk::AttachmentReference::default().attachment(0).layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)];
        let subpass = [vk::SubpassDescription::default()
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
            .color_attachments(&colour)];
        let attachments = [attachment];
        let pass = unsafe {
            self.device.create_render_pass(
                &vk::RenderPassCreateInfo::default().attachments(&attachments).subpasses(&subpass),
                None,
            )
        }
        .ok()?;
        self.passes.insert(format.as_raw(), pass);
        Some(pass)
    }

    fn conversion(
        &mut self,
        props: &vk::AndroidHardwareBufferFormatPropertiesANDROID,
        ycbcr: Ycbcr,
        target: vk::Format,
    ) -> Option<Key> {
        let (model, range) = match ycbcr {
            Ycbcr::Suggested => (props.suggested_ycbcr_model, props.suggested_ycbcr_range),
            Ycbcr::Stream { matrix, full_range } => (
                match matrix {
                    5 | 6 => vk::SamplerYcbcrModelConversion::YCBCR_601,
                    9 | 10 => vk::SamplerYcbcrModelConversion::YCBCR_2020,
                    _ => vk::SamplerYcbcrModelConversion::YCBCR_709,
                },
                if full_range { vk::SamplerYcbcrRange::ITU_FULL } else { vk::SamplerYcbcrRange::ITU_NARROW },
            ),
        };
        let key = (props.external_format, props.format.as_raw(), model.as_raw(), range.as_raw(), target.as_raw());
        if !self.conversions.contains_key(&key) {
            let pass = self.pass(target)?;
            let c = unsafe { self.make_conversion(props, ycbcr, model, range, pass) }?;
            self.conversions.insert(key, c);
        }
        Some(key)
    }

    unsafe fn make_conversion(
        &self,
        props: &vk::AndroidHardwareBufferFormatPropertiesANDROID,
        ycbcr: Ycbcr,
        model: vk::SamplerYcbcrModelConversion,
        range: vk::SamplerYcbcrRange,
        render_pass: vk::RenderPass,
    ) -> Option<Conversion> {
        let d = &self.device;
        // once per format: what the driver suggests (the colour check)
        tracing::info!(
            external_format = props.external_format,
            format = ?props.format,
            model = ?props.suggested_ycbcr_model,
            range = ?props.suggested_ycbcr_range,
            components = ?props.sampler_ycbcr_conversion_components,
            x_chroma = ?props.suggested_x_chroma_offset,
            y_chroma = ?props.suggested_y_chroma_offset,
            features = ?props.format_features,
            ?ycbcr,
            "zero-copy Y′CbCr conversion"
        );
        let linear =
            props.format_features.contains(vk::FormatFeatureFlags::SAMPLED_IMAGE_YCBCR_CONVERSION_LINEAR_FILTER);
        let filter = if linear { vk::Filter::LINEAR } else { vk::Filter::NEAREST };
        // a stream's chroma sits co-sited on the left, between rows (H.264/HEVC's default), where
        // the format can place it so
        let (x_chroma, y_chroma) = match ycbcr {
            Ycbcr::Suggested => (props.suggested_x_chroma_offset, props.suggested_y_chroma_offset),
            Ycbcr::Stream { .. } => {
                let cosited = props.format_features.contains(vk::FormatFeatureFlags::COSITED_CHROMA_SAMPLES);
                let midpoint = props.format_features.contains(vk::FormatFeatureFlags::MIDPOINT_CHROMA_SAMPLES);
                (
                    if cosited { vk::ChromaLocation::COSITED_EVEN } else { props.suggested_x_chroma_offset },
                    if midpoint { vk::ChromaLocation::MIDPOINT } else { props.suggested_y_chroma_offset },
                )
            }
        };
        let mut external = vk::ExternalFormatANDROID::default().external_format(props.external_format);
        let format = if props.external_format != 0 { vk::Format::UNDEFINED } else { props.format };
        let mut info = vk::SamplerYcbcrConversionCreateInfo::default()
            .format(format)
            .ycbcr_model(model)
            .ycbcr_range(range)
            .components(props.sampler_ycbcr_conversion_components)
            .x_chroma_offset(x_chroma)
            .y_chroma_offset(y_chroma)
            .chroma_filter(filter)
            .force_explicit_reconstruction(false);
        if props.external_format != 0 {
            info = info.push_next(&mut external);
        }
        let conversion = unsafe { d.create_sampler_ycbcr_conversion(&info, None) }.ok()?;
        let mut with = vk::SamplerYcbcrConversionInfo::default().conversion(conversion);
        let sampler = unsafe {
            d.create_sampler(
                &vk::SamplerCreateInfo::default()
                    .mag_filter(filter)
                    .min_filter(filter)
                    .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
                    .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .push_next(&mut with),
                None,
            )
        }
        .ok()?;
        let samplers = [sampler];
        let binding = [vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT)
            .immutable_samplers(&samplers)];
        let set_layout = unsafe {
            d.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&binding), None)
        }
        .ok()?;
        let layouts = [set_layout];
        let push = [vk::PushConstantRange { stage_flags: vk::ShaderStageFlags::VERTEX, offset: 0, size: 32 }];
        let layout = unsafe {
            d.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default().set_layouts(&layouts).push_constant_ranges(&push),
                None,
            )
        }
        .ok()?;
        let name = c"main";
        let stages = [
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::VERTEX)
                .module(self.vertex)
                .name(name),
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::FRAGMENT)
                .module(self.fragment)
                .name(name),
        ];
        let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
        let assembly =
            vk::PipelineInputAssemblyStateCreateInfo::default().topology(vk::PrimitiveTopology::TRIANGLE_LIST);
        let viewport = vk::PipelineViewportStateCreateInfo::default().viewport_count(1).scissor_count(1);
        let raster = vk::PipelineRasterizationStateCreateInfo::default()
            .polygon_mode(vk::PolygonMode::FILL)
            .cull_mode(vk::CullModeFlags::NONE)
            .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
            .line_width(1.0);
        let multisample =
            vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(vk::SampleCountFlags::TYPE_1);
        let blend_attachment =
            [vk::PipelineColorBlendAttachmentState::default().color_write_mask(vk::ColorComponentFlags::RGBA)];
        let blend = vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend_attachment);
        let dynamic = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
        let dynamic_state = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic);
        let info = vk::GraphicsPipelineCreateInfo::default()
            .stages(&stages)
            .vertex_input_state(&vertex_input)
            .input_assembly_state(&assembly)
            .viewport_state(&viewport)
            .rasterization_state(&raster)
            .multisample_state(&multisample)
            .color_blend_state(&blend)
            .dynamic_state(&dynamic_state)
            .layout(layout)
            .render_pass(render_pass)
            .subpass(0);
        let pipeline = unsafe { d.create_graphics_pipelines(vk::PipelineCache::null(), &[info], None) }.ok()?.remove(0);
        // a Y′CbCr image can take several descriptors each: room for plenty
        let sizes = [vk::DescriptorPoolSize { ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER, descriptor_count: 192 }];
        let pool = unsafe {
            d.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .flags(vk::DescriptorPoolCreateFlags::FREE_DESCRIPTOR_SET)
                    .max_sets(48)
                    .pool_sizes(&sizes),
                None,
            )
        }
        .ok()?;
        Some(Conversion { conversion, sampler, set_layout, layout, pipeline, pool })
    }

    /// `buffer` drawn (through `transform`, [`crate::ycbcr_spirv::transform`]'s push constant) into
    /// `target` (RGBA8 or `Rgba16Float`, `RENDER_ATTACHMENT | TEXTURE_BINDING`, which wgpu tracks as
    /// a sampled texture: primed). `keep` is held until the GPU has read the buffer. False if it
    /// couldn't be (the caller falls back for this frame).
    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &mut self,
        wgpu_device: &wgpu::Device,
        queue: &wgpu::Queue,
        buffer: *mut ndk_sys::AHardwareBuffer,
        keep: Arc<dyn Send + Sync>,
        transform: [f32; 8],
        ycbcr: Ycbcr,
        target: &wgpu::Texture,
    ) -> bool {
        self.free_done(wgpu_device);
        let Some(format) = vk_format(target.format()) else { return false };
        let Some(target_raw) = (unsafe { target.as_hal::<Vulkan>() }).map(|t| unsafe { t.raw_handle() }) else {
            return false;
        };
        let size = (target.width(), target.height());
        let Some(framebuffer) = self.framebuffer(target_raw, format, size) else { return false };
        self.record(
            wgpu_device,
            queue,
            buffer,
            keep,
            transform,
            ycbcr,
            target_raw,
            format,
            size,
            framebuffer,
            None,
            true,
        )
    }

    /// `buffer` drawn into a new texture of `size` and `format` (through `transform`): the decoded
    /// picture as the compositor takes it. `keep` is held until the GPU has read the buffer.
    #[allow(clippy::too_many_arguments)]
    pub fn picture(
        &mut self,
        wgpu_device: &wgpu::Device,
        queue: &wgpu::Queue,
        buffer: *mut ndk_sys::AHardwareBuffer,
        keep: Arc<dyn Send + Sync>,
        transform: [f32; 8],
        ycbcr: Ycbcr,
        size: (u32, u32),
        format: wgpu::TextureFormat,
    ) -> Option<wgpu::Texture> {
        self.free_done(wgpu_device);
        let vk_fmt = vk_format(format)?;
        let (image, memory) = unsafe { self.target_image(vk_fmt, size) }?;
        let d = self.device.clone();
        let destroy = |d: &ash::Device| unsafe {
            d.destroy_image(image, None);
            d.free_memory(memory, None);
        };
        let Some(pass) = self.pass(vk_fmt) else {
            destroy(&d);
            return None;
        };
        let Some((view, framebuffer)) = (unsafe { self.make_framebuffer(image, vk_fmt, size, pass) }) else {
            destroy(&d);
            return None;
        };
        if !self.record(
            wgpu_device,
            queue,
            buffer,
            keep,
            transform,
            ycbcr,
            image,
            vk_fmt,
            size,
            framebuffer,
            Some((framebuffer, view)),
            false,
        ) {
            // nothing was submitted that uses them
            unsafe {
                d.destroy_framebuffer(framebuffer, None);
                d.destroy_image_view(view, None);
            }
            destroy(&d);
            return None;
        }
        let desc = wgpu::TextureDescriptor {
            label: Some("lightair-decoded"),
            size: wgpu::Extent3d { width: size.0, height: size.1, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        };
        let hal_desc = wgpu::hal::TextureDescriptor {
            label: Some("lightair-decoded"),
            size: desc.size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUses::RESOURCE | wgpu::TextureUses::COPY_SRC,
            memory_flags: wgpu::hal::MemoryFlags::empty(),
            view_formats: vec![],
        };
        // wgpu owns the image and its memory from here (freed once the GPU is done with them)
        let hal = unsafe { wgpu_device.as_hal::<Vulkan>() }?;
        let texture = unsafe {
            hal.texture_from_raw(image, &hal_desc, None, wgpu::hal::vulkan::TextureMemory::Dedicated(memory))
        };
        drop(hal);
        Some(unsafe { wgpu_device.create_texture_from_hal::<Vulkan>(texture, &desc, wgpu::TextureUses::RESOURCE) })
    }

    /// A device-local image to draw into and sample, with its own memory.
    unsafe fn target_image(&self, format: vk::Format, (w, h): (u32, u32)) -> Option<(vk::Image, vk::DeviceMemory)> {
        let d = &self.device;
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D { width: w.max(1), height: h.max(1), depth: 1 })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(
                vk::ImageUsageFlags::COLOR_ATTACHMENT
                    | vk::ImageUsageFlags::SAMPLED
                    | vk::ImageUsageFlags::TRANSFER_SRC,
            )
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED);
        let image = unsafe { d.create_image(&info, None) }.ok()?;
        let req = unsafe { d.get_image_memory_requirements(image) };
        let props = unsafe { self.instance.get_physical_device_memory_properties(self.physical) };
        let kind = (0..props.memory_type_count).find(|&i| {
            req.memory_type_bits & (1 << i) != 0
                && props.memory_types[i as usize].property_flags.contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
        });
        let Some(kind) = kind else {
            unsafe { d.destroy_image(image, None) };
            return None;
        };
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let memory = match unsafe {
            d.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(kind)
                    .push_next(&mut dedicated),
                None,
            )
        } {
            Ok(m) => m,
            Err(_) => {
                unsafe { d.destroy_image(image, None) };
                return None;
            }
        };
        if unsafe { d.bind_image_memory(image, memory, 0) }.is_err() {
            unsafe {
                d.destroy_image(image, None);
                d.free_memory(memory, None);
            }
            return None;
        }
        Some((image, memory))
    }

    unsafe fn make_framebuffer(
        &self,
        image: vk::Image,
        format: vk::Format,
        size: (u32, u32),
        pass: vk::RenderPass,
    ) -> Option<(vk::ImageView, vk::Framebuffer)> {
        let d = &self.device;
        let view = unsafe {
            d.create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(image)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(format)
                    .subresource_range(COLOUR),
                None,
            )
        }
        .ok()?;
        let views = [view];
        let fb = unsafe {
            d.create_framebuffer(
                &vk::FramebufferCreateInfo::default()
                    .render_pass(pass)
                    .attachments(&views)
                    .width(size.0)
                    .height(size.1)
                    .layers(1),
                None,
            )
        };
        match fb {
            Ok(fb) => Some((view, fb)),
            Err(_) => {
                unsafe { d.destroy_image_view(view, None) };
                None
            }
        }
    }

    /// Imports `buffer`, records the pass into `target` (`primed`: in its sampled layout, as wgpu
    /// tracks it; else new, its contents undefined) and submits it.
    #[allow(clippy::too_many_arguments)]
    fn record(
        &mut self,
        wgpu_device: &wgpu::Device,
        queue: &wgpu::Queue,
        buffer: *mut ndk_sys::AHardwareBuffer,
        keep: Arc<dyn Send + Sync>,
        transform: [f32; 8],
        ycbcr: Ycbcr,
        target: vk::Image,
        format: vk::Format,
        (tw, th): (u32, u32),
        framebuffer: vk::Framebuffer,
        owned: Option<(vk::Framebuffer, vk::ImageView)>,
        primed: bool,
    ) -> bool {
        let Some((image, memory, view, key)) = (unsafe { self.import(buffer, ycbcr, format) }) else {
            return false;
        };
        let conv = &self.conversions[&key];
        let (pool, set_layout, layout, pipeline) = (conv.pool, conv.set_layout, conv.layout, conv.pipeline);
        let Some(render_pass) = self.passes.get(&format.as_raw()).copied() else { return false };
        let d = self.device.clone();
        let layouts = [set_layout];
        let Ok(sets) = (unsafe {
            d.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default().descriptor_pool(pool).set_layouts(&layouts),
            )
        }) else {
            tracing::warn!("no descriptor set left for an imported picture");
            unsafe { self.destroy(image, memory, view) };
            return false;
        };
        let set = sets[0];
        let image_info = [vk::DescriptorImageInfo::default()
            .image_view(view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
        unsafe {
            d.update_descriptor_sets(
                &[vk::WriteDescriptorSet::default()
                    .dst_set(set)
                    .dst_binding(0)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .image_info(&image_info)],
                &[],
            )
        };
        let push_bytes: Vec<u8> = transform.iter().flat_map(|v| v.to_le_bytes()).collect();
        let family = self.family;
        // a raw-only encoder (wgpu forbids mixing): a primed target goes from what wgpu left it as
        // (sampled) to a colour attachment and back, so wgpu's own tracking of it stays true; a new
        // one from nothing to sampled, as it's handed to wgpu
        let mut encoder = wgpu_device.create_command_encoder(&Default::default());
        let recorded = unsafe {
            encoder.as_hal_mut::<Vulkan, _, _>(|e| {
                let Some(e) = e else { return false };
                let cmd = e.raw_handle();
                if cmd == vk::CommandBuffer::null() {
                    return false;
                }
                let to_attachment = vk::ImageMemoryBarrier::default()
                    .src_access_mask(if primed { vk::AccessFlags::SHADER_READ } else { vk::AccessFlags::empty() })
                    .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
                    .old_layout(if primed {
                        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL
                    } else {
                        vk::ImageLayout::UNDEFINED
                    })
                    .new_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(target)
                    .subresource_range(COLOUR);
                // the buffer, from its foreign producer (the camera, the decoder), to be sampled
                let acquire = vk::ImageMemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::empty())
                    .dst_access_mask(vk::AccessFlags::SHADER_READ)
                    .old_layout(vk::ImageLayout::UNDEFINED)
                    .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                    .src_queue_family_index(vk::QUEUE_FAMILY_FOREIGN_EXT)
                    .dst_queue_family_index(family)
                    .image(image)
                    .subresource_range(COLOUR);
                d.cmd_pipeline_barrier(
                    cmd,
                    if primed { vk::PipelineStageFlags::ALL_COMMANDS } else { vk::PipelineStageFlags::TOP_OF_PIPE },
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT | vk::PipelineStageFlags::FRAGMENT_SHADER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &[to_attachment, acquire],
                );
                let area =
                    vk::Rect2D { offset: vk::Offset2D { x: 0, y: 0 }, extent: vk::Extent2D { width: tw, height: th } };
                d.cmd_begin_render_pass(
                    cmd,
                    &vk::RenderPassBeginInfo::default()
                        .render_pass(render_pass)
                        .framebuffer(framebuffer)
                        .render_area(area),
                    vk::SubpassContents::INLINE,
                );
                d.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, pipeline);
                d.cmd_set_viewport(
                    cmd,
                    0,
                    &[vk::Viewport {
                        x: 0.0,
                        y: 0.0,
                        width: tw as f32,
                        height: th as f32,
                        min_depth: 0.0,
                        max_depth: 1.0,
                    }],
                );
                d.cmd_set_scissor(cmd, 0, &[area]);
                d.cmd_bind_descriptor_sets(cmd, vk::PipelineBindPoint::GRAPHICS, layout, 0, &[set], &[]);
                d.cmd_push_constants(cmd, layout, vk::ShaderStageFlags::VERTEX, 0, &push_bytes);
                d.cmd_draw(cmd, 3, 1, 0, 0);
                d.cmd_end_render_pass(cmd);
                // the target to a sampled texture (as wgpu tracks it), the buffer back to its producer
                let to_sampled = vk::ImageMemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
                    .dst_access_mask(vk::AccessFlags::SHADER_READ | vk::AccessFlags::TRANSFER_READ)
                    .old_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                    .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(target)
                    .subresource_range(COLOUR);
                let give_back = vk::ImageMemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::SHADER_READ)
                    .dst_access_mask(vk::AccessFlags::empty())
                    .old_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                    .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                    .src_queue_family_index(family)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_FOREIGN_EXT)
                    .image(image)
                    .subresource_range(COLOUR);
                d.cmd_pipeline_barrier(
                    cmd,
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT | vk::PipelineStageFlags::FRAGMENT_SHADER,
                    vk::PipelineStageFlags::ALL_COMMANDS,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &[to_sampled, give_back],
                );
                true
            })
        };
        if !recorded {
            unsafe {
                let _ = d.free_descriptor_sets(pool, &[set]);
                self.destroy(image, memory, view);
            }
            return false;
        }
        queue.submit([encoder.finish()]);
        let done = Arc::new(AtomicBool::new(false));
        let flag = done.clone();
        queue.on_submitted_work_done(move || flag.store(true, Ordering::Release));
        self.in_flight.push_back(InFlight {
            done,
            image,
            memory,
            view,
            set: (pool, set),
            framebuffer: owned,
            _keep: keep,
        });
        true
    }

    /// The buffer as a Vulkan image with its conversion: (image, memory, view, conversion key).
    unsafe fn import(
        &mut self,
        buffer: *mut ndk_sys::AHardwareBuffer,
        ycbcr: Ycbcr,
        target: vk::Format,
    ) -> Option<(vk::Image, vk::DeviceMemory, vk::ImageView, Key)> {
        let mut format = vk::AndroidHardwareBufferFormatPropertiesANDROID::default();
        let mut props = vk::AndroidHardwareBufferPropertiesANDROID::default().push_next(&mut format);
        unsafe { self.ahb.get_android_hardware_buffer_properties(buffer.cast(), &mut props) }.ok()?;
        let (allocation_size, memory_bits) = (props.allocation_size, props.memory_type_bits);
        let format = vk::AndroidHardwareBufferFormatPropertiesANDROID { p_next: std::ptr::null_mut(), ..format };
        let mut desc = ndk_sys::AHardwareBuffer_Desc {
            width: 0,
            height: 0,
            layers: 0,
            format: 0,
            usage: 0,
            stride: 0,
            rfu0: 0,
            rfu1: 0,
        };
        unsafe { ndk_sys::AHardwareBuffer_describe(buffer, &mut desc) };
        let (w, h) = (desc.width, desc.height);
        let key = self.conversion(&format, ycbcr, target)?;
        let d = self.device.clone();
        let mut external_memory = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::ANDROID_HARDWARE_BUFFER_ANDROID);
        let mut external_format = vk::ExternalFormatANDROID::default().external_format(format.external_format);
        let vk_format = if format.external_format != 0 { vk::Format::UNDEFINED } else { format.format };
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk_format)
            .extent(vk::Extent3D { width: w, height: h, depth: 1 })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(vk::ImageUsageFlags::SAMPLED)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut external_memory)
            .push_next(&mut external_format);
        let image = unsafe { d.create_image(&info, None) }.ok()?;
        let mut import = vk::ImportAndroidHardwareBufferInfoANDROID::default().buffer(buffer.cast());
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let memory_type = memory_bits.trailing_zeros();
        let memory = match unsafe {
            d.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(allocation_size)
                    .memory_type_index(memory_type)
                    .push_next(&mut import)
                    .push_next(&mut dedicated),
                None,
            )
        } {
            Ok(m) => m,
            Err(_) => {
                unsafe { d.destroy_image(image, None) };
                return None;
            }
        };
        if unsafe { d.bind_image_memory(image, memory, 0) }.is_err() {
            unsafe {
                d.destroy_image(image, None);
                d.free_memory(memory, None);
            }
            return None;
        }
        let mut with = vk::SamplerYcbcrConversionInfo::default().conversion(self.conversions[&key].conversion);
        let view = match unsafe {
            d.create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(image)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(vk_format)
                    .subresource_range(COLOUR)
                    .push_next(&mut with),
                None,
            )
        } {
            Ok(v) => v,
            Err(_) => {
                unsafe {
                    d.destroy_image(image, None);
                    d.free_memory(memory, None);
                }
                return None;
            }
        };
        Some((image, memory, view, key))
    }

    /// A caller's target's framebuffer (made once per image and size).
    fn framebuffer(&mut self, image: vk::Image, format: vk::Format, size: (u32, u32)) -> Option<vk::Framebuffer> {
        let key = image.as_raw();
        if let Some((_, fb, s)) = self.targets.get(&key)
            && *s == size
        {
            return Some(*fb);
        }
        let pass = self.pass(format)?;
        let (view, fb) = unsafe { self.make_framebuffer(image, format, size, pass) }?;
        if let Some((v, f, _)) = self.targets.insert(key, (view, fb, size)) {
            // a target of the same image at another size: the old one is surely done with
            unsafe {
                self.device.destroy_framebuffer(f, None);
                self.device.destroy_image_view(v, None);
            }
        }
        Some(fb)
    }

    unsafe fn destroy(&self, image: vk::Image, memory: vk::DeviceMemory, view: vk::ImageView) {
        let d = &self.device;
        unsafe {
            d.destroy_image_view(view, None);
            d.destroy_image(image, None);
            d.free_memory(memory, None);
        }
    }

    unsafe fn free(&self, f: InFlight) {
        unsafe {
            let _ = self.device.free_descriptor_sets(f.set.0, &[f.set.1]);
            if let Some((fb, view)) = f.framebuffer {
                self.device.destroy_framebuffer(fb, None);
                self.device.destroy_image_view(view, None);
            }
            self.destroy(f.image, f.memory, f.view);
        }
    }

    /// Imports the GPU has finished with: freed, their buffers given back. Waits for the oldest
    /// when too many are in flight.
    fn free_done(&mut self, wgpu_device: &wgpu::Device) {
        let _ = wgpu_device.poll(wgpu::PollType::Poll);
        if self.in_flight.len() >= MOST_IN_FLIGHT {
            let _ = wgpu_device.poll(wgpu::PollType::wait_indefinitely());
        }
        while self.in_flight.front().is_some_and(|f| f.done.load(Ordering::Acquire)) {
            let Some(f) = self.in_flight.pop_front() else { break };
            unsafe { self.free(f) };
        }
    }
}

impl Drop for Importer {
    fn drop(&mut self) {
        unsafe {
            let _ = self.device.device_wait_idle();
            for f in std::mem::take(&mut self.in_flight) {
                self.free(f);
            }
            let d = &self.device;
            for (_, (v, f, _)) in self.targets.drain() {
                d.destroy_framebuffer(f, None);
                d.destroy_image_view(v, None);
            }
            for (_, c) in self.conversions.drain() {
                d.destroy_pipeline(c.pipeline, None);
                d.destroy_pipeline_layout(c.layout, None);
                d.destroy_descriptor_pool(c.pool, None);
                d.destroy_descriptor_set_layout(c.set_layout, None);
                d.destroy_sampler(c.sampler, None);
                d.destroy_sampler_ycbcr_conversion(c.conversion, None);
            }
            for (_, p) in self.passes.drain() {
                d.destroy_render_pass(p, None);
            }
            d.destroy_shader_module(self.vertex, None);
            d.destroy_shader_module(self.fragment, None);
        }
    }
}

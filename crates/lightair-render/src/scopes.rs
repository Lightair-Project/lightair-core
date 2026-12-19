//! Video scopes: waveform, RGB parade, vectorscope and histogram of the frame a viewer shows, and
//! false colour, computed on the GPU where the frame already is.
//!
//! A [`ScopeLink`] joins a viewer and its scopes panel. The panel says what it wants
//! ([`ScopeLink::want`]: `None` while it's closed) and reads the latest scope picture
//! ([`ScopeLink::latest`]); the compositor of the viewer's renderer
//! ([`crate::seqrender::SequenceRenderer::set_scope_link`]) works only when a frame has just been
//! drawn and the panel wants one. Nothing runs at rest and nothing is drawn for a closed panel.
//!
//! One compute pass reads a grid of at most 512 samples across (a 2×2 box of the frame each) and
//! adds them into a 256-bin histogram per channel, a waveform (columns by 256 levels, per
//! channel) and a 256×256 vectorscope; a second draws the chosen scope into a picture of at most
//! 768×256 that comes back to the CPU (under a megabyte), never the frame itself. The codes
//! read are the viewer's own (R'G'B'), Rec.709 luma and chroma.
//!
//! False colour ([`ScopeLink::set_false_colour`]) is a pass over the viewer's frame, drawn after the
//! scopes read it (so they still show the real picture).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Which scope.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ScopeKind {
    #[default]
    Waveform,
    Parade,
    Vectorscope,
    Histogram,
}

impl ScopeKind {
    fn index(self) -> u32 {
        self as u32
    }

    /// The picture's size.
    pub fn size(self) -> (u32, u32) {
        match self {
            ScopeKind::Waveform => (512, 256),
            ScopeKind::Parade => (768, 256),
            ScopeKind::Vectorscope => (256, 256),
            ScopeKind::Histogram => (256, 128),
        }
    }
}

/// What a panel wants drawn.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct ScopeSettings {
    /// The scope shown (when not [`ScopeSettings::all`]).
    pub kind: ScopeKind,
    /// All four at once (the picture of each is in the frame).
    pub all: bool,
    /// Waveform: the channels overlaid (not luma).
    pub wave_rgb: bool,
    /// Histogram: R, G and B (not luma).
    pub hist_rgb: bool,
    /// Histogram of RGB: the channels in bands of their own (not overlaid).
    pub separate: bool,
    /// The trace's brightness, 0.2 to 3 (1 at first).
    pub brightness: f32,
}

impl Default for ScopeSettings {
    fn default() -> Self {
        ScopeSettings {
            kind: ScopeKind::Waveform,
            all: false,
            wave_rgb: false,
            hist_rgb: true,
            separate: false,
            brightness: 1.0,
        }
    }
}

impl ScopeSettings {
    /// The scopes drawn.
    fn kinds(&self) -> &'static [ScopeKind] {
        const ALL: [ScopeKind; 4] =
            [ScopeKind::Waveform, ScopeKind::Parade, ScopeKind::Vectorscope, ScopeKind::Histogram];
        if self.all {
            return &ALL;
        }
        match self.kind {
            ScopeKind::Waveform => &ALL[0..1],
            ScopeKind::Parade => &ALL[1..2],
            ScopeKind::Vectorscope => &ALL[2..3],
            ScopeKind::Histogram => &ALL[3..4],
        }
    }

    fn flags(&self, kind: ScopeKind) -> u32 {
        match kind {
            ScopeKind::Waveform => u32::from(self.wave_rgb),
            ScopeKind::Histogram => u32::from(self.hist_rgb) | (u32::from(self.separate) << 1),
            _ => 0,
        }
    }
}

/// Numbers read off the frame's histogram (codes 0 to 255).
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct ScopeStats {
    /// Lowest and highest code of R, G, B and luma.
    pub min: [u8; 4],
    pub max: [u8; 4],
    /// The share (0 to 1) of samples with luma at code 253 or above (clipped highlights).
    pub clipping: f32,
}

/// One scope's picture: BGRA, as a window draws images; opaque.
pub struct ScopePicture {
    pub kind: ScopeKind,
    pub size: (u32, u32),
    pub bgra: Vec<u8>,
}

/// A scope's pictures and numbers for one frame.
pub struct ScopeFrame {
    pub settings: ScopeSettings,
    /// The scopes' pictures: one, or the four.
    pub pictures: Vec<ScopePicture>,
    pub stats: ScopeStats,
    /// Which frame this is, counting up from 1 (a panel draws again when it changes).
    pub generation: u64,
    /// A fingerprint of the pictures: a still scene makes the same one again and again.
    pub signature: u64,
}

struct Inner {
    want: Mutex<Option<ScopeSettings>>,
    latest: Mutex<Option<Arc<ScopeFrame>>>,
    generation: AtomicU64,
    /// Playing: at most 15 scopes a second.
    playing: AtomicBool,
    last: Mutex<Option<Instant>>,
    false_colour: AtomicBool,
    /// A monitor (the Studio's): scopes at most 15 a second always, and 2 a second once the
    /// picture has stopped changing.
    monitor: AtomicBool,
    /// How many scopes in a row came out the same, and the last one's signature.
    still: AtomicU64,
    signature: AtomicU64,
    /// Scopes made, and the microseconds they took (encode to read back).
    count: AtomicU64,
    micros: AtomicU64,
}

/// The line between a viewer's renderer and its scopes panel (cheap to clone, shared).
#[derive(Clone)]
pub struct ScopeLink(Arc<Inner>);

impl Default for ScopeLink {
    fn default() -> Self {
        Self::new()
    }
}

impl ScopeLink {
    pub fn new() -> ScopeLink {
        ScopeLink(Arc::new(Inner {
            want: Mutex::new(None),
            latest: Mutex::new(None),
            generation: AtomicU64::new(0),
            playing: AtomicBool::new(false),
            last: Mutex::new(None),
            false_colour: AtomicBool::new(false),
            monitor: AtomicBool::new(false),
            still: AtomicU64::new(0),
            signature: AtomicU64::new(0),
            count: AtomicU64::new(0),
            micros: AtomicU64::new(0),
        }))
    }

    /// What the panel wants (`None`: it's closed, and no scope is made).
    pub fn want(&self, settings: Option<ScopeSettings>) {
        let mut w = self.0.want.lock().unwrap();
        if *w != settings {
            // (new scopes are wanted at once, still picture or not)
            self.0.still.store(0, Ordering::Relaxed);
            *self.0.last.lock().unwrap() = None;
        }
        if settings.is_none() {
            self.0.latest.lock().unwrap().take();
        }
        *w = settings;
    }

    pub fn wanted(&self) -> Option<ScopeSettings> {
        *self.0.want.lock().unwrap()
    }

    /// The viewer is playing: scopes are made at most 15 times a second.
    pub fn set_playing(&self, playing: bool) {
        self.0.playing.store(playing, Ordering::Relaxed);
    }

    /// The link is a monitor's, not an editor's: its frames come whether or not anything was
    /// drawn, so scopes are made at most 15 a second, and 2 a second while the picture is still.
    pub fn set_monitor(&self, on: bool) {
        self.0.monitor.store(on, Ordering::Relaxed);
    }

    /// Whether `other` is this very link.
    pub fn same(&self, other: &ScopeLink) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub fn set_false_colour(&self, on: bool) {
        self.0.false_colour.store(on, Ordering::Relaxed);
    }

    pub fn false_colour(&self) -> bool {
        self.0.false_colour.load(Ordering::Relaxed)
    }

    /// The last scope made for what's wanted (`None` before one, or when closed).
    pub fn latest(&self) -> Option<Arc<ScopeFrame>> {
        self.0.latest.lock().unwrap().clone()
    }

    /// Scopes made so far and their mean cost in microseconds (from encoding to the read back of
    /// their picture, which includes the wait for the frame drawn before them).
    pub fn cost(&self) -> (u64, u64) {
        let n = self.0.count.load(Ordering::Relaxed);
        (n, self.0.micros.load(Ordering::Relaxed).checked_div(n).unwrap_or(0))
    }

    /// What to make for the frame just drawn: `None` when closed or too soon after the last.
    fn due(&self) -> Option<ScopeSettings> {
        let s = self.wanted()?;
        let monitor = self.0.monitor.load(Ordering::Relaxed);
        if monitor || self.0.playing.load(Ordering::Relaxed) {
            let wait = if monitor && self.0.still.load(Ordering::Relaxed) >= 3 { 500 } else { 66 };
            let mut last = self.0.last.lock().unwrap();
            if last.is_some_and(|t| t.elapsed() < Duration::from_millis(wait)) {
                return None;
            }
            *last = Some(Instant::now());
        }
        Some(s)
    }

    /// Whether anything is wanted of a frame (scopes or false colour).
    pub fn active(&self) -> bool {
        self.false_colour() || self.wanted().is_some()
    }

    fn publish(&self, mut f: ScopeFrame, micros: u64) {
        let g = self.0.generation.fetch_add(1, Ordering::Relaxed) + 1;
        f.generation = g;
        f.signature = signature_of(&f);
        if self.0.signature.swap(f.signature, Ordering::Relaxed) == f.signature {
            self.0.still.fetch_add(1, Ordering::Relaxed);
        } else {
            self.0.still.store(0, Ordering::Relaxed);
        }
        // (closed meanwhile: nothing is kept)
        if self.wanted().is_some() {
            *self.0.latest.lock().unwrap() = Some(Arc::new(f));
        }
        self.0.count.fetch_add(1, Ordering::Relaxed);
        self.0.micros.fetch_add(micros, Ordering::Relaxed);
    }
}

/// A renderer's side of a [`ScopeLink`]: the GPU passes for each frame it draws. The compositor of
/// a [`crate::seqrender::SequenceRenderer`] holds one; any other wgpu renderer (the Studio's program
/// preview) uses it the same way: `encode` into the frame's command encoder after drawing the frame
/// (it returns true when a scope was encoded), submit, then `collect`.
pub struct ScopeTap {
    link: ScopeLink,
    analyzer: Option<Analyzer>,
    colour: FalseColour,
}

impl ScopeTap {
    pub fn new(link: ScopeLink) -> ScopeTap {
        ScopeTap { link, analyzer: None, colour: FalseColour::default() }
    }

    /// Windows: whether frames must go through our own texture (not the window's visual).
    #[cfg(windows)]
    pub(crate) fn active(&self) -> bool {
        self.link.active()
    }

    /// Encodes the scope (if wanted and due) and false colour (if on) for the frame drawn into
    /// `frame`. True when a scope was encoded: [`ScopeTap::collect`] it once the encoder is submitted.
    pub fn encode(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        frame: &wgpu::Texture,
    ) -> bool {
        let mut scoped = false;
        if let Some(s) = self.link.due() {
            let a = self.analyzer.get_or_insert_with(|| Analyzer::new(device));
            scoped = a.encode(device, queue, encoder, frame, s);
        }
        if self.link.false_colour() {
            self.colour.encode(device, encoder, frame);
        }
        scoped
    }

    /// Reads the scope encoded and submitted, and hands it to the panel.
    pub fn collect(&mut self, device: &wgpu::Device) {
        if let Some((frame, micros)) = self.analyzer.as_mut().and_then(|a| a.collect(device)) {
            self.link.publish(frame, micros);
        }
    }
}

/// A quick fingerprint of a frame's pictures (a word at a time).
fn signature_of(f: &ScopeFrame) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for p in &f.pictures {
        let (words, rest) = p.bgra.as_chunks::<8>();
        for w in words {
            h = (h ^ u64::from_le_bytes(*w)).wrapping_mul(0x100000001b3);
        }
        for b in rest {
            h = (h ^ *b as u64).wrapping_mul(0x100000001b3);
        }
    }
    h
}

const COLS: u32 = 512;
const LEVELS: u32 = 256;
const KINDS: [ScopeKind; 4] = [ScopeKind::Waveform, ScopeKind::Parade, ScopeKind::Vectorscope, ScopeKind::Histogram];

/// Where each scope's picture sits in the staging buffer (the four, one after the other), and
/// where the histogram follows them.
fn stage_offsets() -> ([u64; 4], u64) {
    let mut at = 0;
    let mut offsets = [0; 4];
    for (i, k) in KINDS.iter().enumerate() {
        offsets[i] = at;
        at += (k.size().0 * 4 * k.size().1) as u64;
    }
    (offsets, at)
}

struct Pending {
    settings: ScopeSettings,
    started: Instant,
}

struct Analyzer {
    accumulate: wgpu::ComputePipeline,
    peaks_pipeline: wgpu::ComputePipeline,
    draw: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
    /// Each scope's parameters (the first also the accumulating pass's), and the pictures it draws
    /// into, with the bind group of each.
    params: [wgpu::Buffer; 4],
    outs: [wgpu::Texture; 4],
    hist: wgpu::Buffer,
    wave: wgpu::Buffer,
    vect: wgpu::Buffer,
    peaks: wgpu::Buffer,
    stage: wgpu::Buffer,
    pending: Option<Pending>,
}

fn storage(device: &wgpu::Device, label: &str, size: u64, copy_src: bool) -> wgpu::Buffer {
    let mut usage = wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST;
    if copy_src {
        usage |= wgpu::BufferUsages::COPY_SRC;
    }
    device.create_buffer(&wgpu::BufferDescriptor { label: Some(label), size, usage, mapped_at_creation: false })
}

impl Analyzer {
    fn new(device: &wgpu::Device) -> Analyzer {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("lightair-scopes"),
            source: wgpu::ShaderSource::Wgsl(include_str!("scopes.wgsl").into()),
        });
        let buffer = |binding: u32, read_only: bool| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Storage { read_only },
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("lightair-scopes"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                buffer(2, false),
                buffer(3, false),
                buffer(4, false),
                buffer(5, false),
                wgpu::BindGroupLayoutEntry {
                    binding: 6,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::StorageTexture {
                        access: wgpu::StorageTextureAccess::WriteOnly,
                        format: wgpu::TextureFormat::Rgba8Unorm,
                        view_dimension: wgpu::TextureViewDimension::D2,
                    },
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("lightair-scopes"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = |entry: &str| {
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some("lightair-scopes"),
                layout: Some(&pipeline_layout),
                module: &module,
                entry_point: Some(entry),
                compilation_options: Default::default(),
                cache: None,
            })
        };
        let outs = KINDS.map(|k| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some("lightair-scope"),
                size: wgpu::Extent3d { width: k.size().0, height: k.size().1, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            })
        });
        let (_, pictures) = stage_offsets();
        Analyzer {
            accumulate: pipeline("accumulate"),
            peaks_pipeline: pipeline("find_peaks"),
            draw: pipeline("draw"),
            layout,
            params: std::array::from_fn(|_| {
                device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("lightair-scopes"),
                    size: 48,
                    usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                })
            }),
            outs,
            hist: storage(device, "lightair-scope-hist", 4 * 256 * 4, true),
            wave: storage(device, "lightair-scope-wave", (4 * LEVELS * COLS * 4) as u64, false),
            vect: storage(device, "lightair-scope-vect", 256 * 256 * 4, false),
            peaks: storage(device, "lightair-scope-peaks", 16, false),
            stage: device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("lightair-scope-stage"),
                size: pictures + 4096,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            }),
            pending: None,
        }
    }

    fn encode(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        frame: &wgpu::Texture,
        s: ScopeSettings,
    ) -> bool {
        self.pending = None;
        if !matches!(frame.format(), wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba8Unorm) {
            return false;
        }
        let (fw, fh) = (frame.width(), frame.height());
        if fw < 2 || fh < 2 {
            return false;
        }
        let started = Instant::now();
        let (nx, ny) = (COLS.min(fw), (COLS.min(fw) * fh / fw).clamp(1, 512));
        let kinds = s.kinds();
        // what the accumulating pass adds: all, or the one scope's
        let accumulate = if s.all { 9.0 } else { s.kind.index() as f32 };
        let gain = 0.5 * s.brightness.clamp(0.2, 3.0);
        for k in KINDS {
            let (w, h) = k.size();
            let mut p = [0u8; 48];
            for (i, v) in [fw, fh, nx, ny, k.index(), w, h, s.flags(k)].into_iter().enumerate() {
                p[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
            }
            p[32..36].copy_from_slice(&gain.to_le_bytes());
            p[36..40].copy_from_slice(&accumulate.to_le_bytes());
            queue.write_buffer(&self.params[k.index() as usize], 0, &p);
        }
        for b in [&self.hist, &self.wave, &self.vect] {
            encoder.clear_buffer(b, 0, None);
        }
        let view = frame.create_view(&Default::default());
        let groups: Vec<wgpu::BindGroup> = KINDS
            .iter()
            .map(|k| {
                let out = self.outs[k.index() as usize].create_view(&Default::default());
                device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("lightair-scopes"),
                    layout: &self.layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: self.params[k.index() as usize].as_entire_binding(),
                        },
                        wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&view) },
                        wgpu::BindGroupEntry { binding: 2, resource: self.hist.as_entire_binding() },
                        wgpu::BindGroupEntry { binding: 3, resource: self.wave.as_entire_binding() },
                        wgpu::BindGroupEntry { binding: 4, resource: self.vect.as_entire_binding() },
                        wgpu::BindGroupEntry { binding: 5, resource: self.peaks.as_entire_binding() },
                        wgpu::BindGroupEntry { binding: 6, resource: wgpu::BindingResource::TextureView(&out) },
                    ],
                })
            })
            .collect();
        let run = |encoder: &mut wgpu::CommandEncoder,
                   pipeline: &wgpu::ComputePipeline,
                   group: &wgpu::BindGroup,
                   size: (u32, u32)| {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("lightair-scopes"),
                timestamp_writes: None,
            });
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, group, &[]);
            pass.dispatch_workgroups(size.0, size.1, 1);
        };
        run(encoder, &self.accumulate, &groups[0], (nx.div_ceil(16), ny.div_ceil(16)));
        run(encoder, &self.peaks_pipeline, &groups[0], (1, 1));
        let (offsets, hist_at) = stage_offsets();
        for &k in kinds {
            let (w, h) = k.size();
            let i = k.index() as usize;
            run(encoder, &self.draw, &groups[i], (w.div_ceil(16), h.div_ceil(16)));
            encoder.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    texture: &self.outs[i],
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyBufferInfo {
                    buffer: &self.stage,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: offsets[i],
                        bytes_per_row: Some(w * 4),
                        rows_per_image: Some(h),
                    },
                },
                wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
            );
        }
        encoder.copy_buffer_to_buffer(&self.hist, 0, &self.stage, hist_at, 4096);
        self.pending = Some(Pending { settings: s, started });
        true
    }

    fn collect(&mut self, device: &wgpu::Device) -> Option<(ScopeFrame, u64)> {
        let pending = self.pending.take()?;
        let (offsets, hist_at) = stage_offsets();
        let slice = self.stage.slice(0..hist_at + 4096);
        slice.map_async(wgpu::MapMode::Read, |_| {});
        device.poll(wgpu::PollType::wait_indefinitely()).ok()?;
        let (pictures, stats) = {
            let data = slice.get_mapped_range().ok()?;
            let pictures = pending
                .settings
                .kinds()
                .iter()
                .map(|&k| {
                    let size = k.size();
                    let at = offsets[k.index() as usize] as usize;
                    ScopePicture { kind: k, size, bgra: data[at..at + (size.0 * 4 * size.1) as usize].to_vec() }
                })
                .collect();
            let at = hist_at as usize;
            let hist: Vec<u32> =
                data[at..at + 4096].as_chunks::<4>().0.iter().map(|b| u32::from_le_bytes(*b)).collect();
            (pictures, stats_of(&hist))
        };
        self.stage.unmap();
        let micros = pending.started.elapsed().as_micros() as u64;
        Some((ScopeFrame { settings: pending.settings, pictures, stats, generation: 0, signature: 0 }, micros))
    }
}

/// The numbers of a histogram of 4 channels (R, G, B, luma) of 256 bins.
fn stats_of(hist: &[u32]) -> ScopeStats {
    let mut s = ScopeStats::default();
    let total: u64 = hist[..256].iter().map(|&n| n as u64).sum();
    for ch in 0..4 {
        let bins = &hist[ch * 256..ch * 256 + 256];
        s.min[ch] = bins.iter().position(|&n| n > 0).unwrap_or(0) as u8;
        s.max[ch] = bins.iter().rposition(|&n| n > 0).unwrap_or(0) as u8;
    }
    if total > 0 {
        // highlights: the luma at 253 or above (saturated colours aren't clipping)
        let clipped: u64 = (253..256).map(|b| hist[768 + b] as u64).sum();
        s.clipping = clipped as f32 / total as f32;
    }
    s
}

/// False colour: a copy of the frame read, the frame drawn again in bands.
#[derive(Default)]
struct FalseColour {
    pipelines: HashMap<wgpu::TextureFormat, (wgpu::RenderPipeline, wgpu::BindGroupLayout)>,
    scratch: Option<wgpu::Texture>,
}

impl FalseColour {
    fn encode(&mut self, device: &wgpu::Device, encoder: &mut wgpu::CommandEncoder, frame: &wgpu::Texture) {
        let format = frame.format();
        if !matches!(format, wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba8Unorm) {
            return;
        }
        let (w, h) = (frame.width(), frame.height());
        let (pipeline, layout) = self.pipelines.entry(format).or_insert_with(|| {
            let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("lightair-false-colour"),
                source: wgpu::ShaderSource::Wgsl(include_str!("false_colour.wgsl").into()),
            });
            let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("lightair-false-colour"),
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
                label: Some("lightair-false-colour"),
                bind_group_layouts: &[Some(&layout)],
                immediate_size: 0,
            });
            let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("lightair-false-colour"),
                layout: Some(&pl),
                vertex: wgpu::VertexState {
                    module: &module,
                    entry_point: Some("fc_vs"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some("fc_fs"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                multiview_mask: None,
                cache: None,
            });
            (pipeline, layout)
        });
        if self.scratch.as_ref().is_none_or(|t| (t.width(), t.height(), t.format()) != (w, h, format)) {
            self.scratch = Some(device.create_texture(&wgpu::TextureDescriptor {
                label: Some("lightair-false-colour"),
                size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            }));
        }
        let scratch = self.scratch.as_ref().unwrap();
        encoder.copy_texture_to_texture(
            frame.as_image_copy(),
            scratch.as_image_copy(),
            wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
        );
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("lightair-false-colour"),
            layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&scratch.create_view(&Default::default())),
            }],
        });
        let target = frame.create_view(&Default::default());
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("lightair-false-colour"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &target,
                resolve_target: None,
                depth_slice: None,
                ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.draw(0..3, 0..1);
    }
}

/// The cost of the scopes on this machine's GPU for a frame of `size` (a test pattern of colour
/// ramps), over `runs` frames: the mean time, in milliseconds, of the scope pass and read back
/// of its picture(s), for one scope and for all four, and of false colour. For the
/// `scope_cost` example.
pub fn measure(size: (u32, u32), runs: u32) -> Result<(f64, f64, f64), String> {
    let gpu = crate::compose::shared_gpu()?;
    let (device, queue) = (gpu.device, gpu.queue);
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("lightair-scope-bench"),
        size: wgpu::Extent3d { width: size.0, height: size.1, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Bgra8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_DST
            | wgpu::TextureUsages::COPY_SRC
            | wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    let mut pixels = Vec::with_capacity((size.0 * size.1 * 4) as usize);
    for y in 0..size.1 {
        for x in 0..size.0 {
            let (u, v) = (x as f32 / size.0 as f32, y as f32 / size.1 as f32);
            let n = ((x.wrapping_mul(2654435761) ^ y.wrapping_mul(40503)) >> 24) as f32 / 255.0;
            let c = |f: f32| ((f * 0.9 + n * 0.1).clamp(0.0, 1.0) * 255.0) as u8;
            pixels.extend_from_slice(&[c(1.0 - u * v), c(v), c(u), 255]);
        }
    }
    queue.write_texture(
        texture.as_image_copy(),
        &pixels,
        wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(size.0 * 4), rows_per_image: Some(size.1) },
        wgpu::Extent3d { width: size.0, height: size.1, depth_or_array_layers: 1 },
    );
    let mut analyzer = Analyzer::new(&device);
    let mut colour = FalseColour::default();
    // the mean time of `body`, the first few runs (warming the pipelines up) left out
    let time = |mut body: Box<dyn FnMut() + '_>| {
        let mut total = Duration::ZERO;
        for i in 0..runs + 3 {
            let t = Instant::now();
            body();
            if i >= 3 {
                total += t.elapsed();
            }
        }
        total.as_secs_f64() * 1000.0 / runs as f64
    };
    let mut scope = |s: ScopeSettings| {
        let mut encoder = device.create_command_encoder(&Default::default());
        let scoped = analyzer.encode(&device, &queue, &mut encoder, &texture, s);
        queue.submit([encoder.finish()]);
        if scoped {
            let _ = analyzer.collect(&device);
        }
    };
    let one = time(Box::new(|| scope(ScopeSettings::default())));
    let all = time(Box::new(|| scope(ScopeSettings { all: true, ..Default::default() })));
    let fc = time(Box::new(|| {
        let mut encoder = device.create_command_encoder(&Default::default());
        colour.encode(&device, &mut encoder, &texture);
        queue.submit([encoder.finish()]);
        let _ = device.poll(wgpu::PollType::wait_indefinitely());
    }));
    Ok((one, all, fc))
}

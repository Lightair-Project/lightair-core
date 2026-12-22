//! Face blur: every face in a picture hidden, pixelated or blurred, drawn by the same passes on
//! air (the desktop's compositor) and on a clip in the Editor.
//!
//! On air the faces are found as the pictures come. A clip's are found once, before it's drawn
//! ([`study`]): each face in the whole file about ten times a second, kept in the analysis cache
//! and followed between ([`Study::at`]). Until its medium is studied, or where it can't be, a clip
//! with the effect on is hidden whole ([`Hide::All`]): its faces never show uncovered. An export
//! studies what it needs first ([`prepare`]), and stops where it can't.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, RwLock};

use lightair_model::Id;

use crate::sequence::{Canvas, Clip, ClipEffect, Media, MediaKind, SeqMut, SeqRef, Sequence, Span};

pub const KIND: &str = lightair_model::catalog::FACE_BLUR_KIND;

/// The most faces hidden each on its own (with more, the whole picture is).
pub const MOST: usize = 32;

/// A face's box: x, y, width, height, 0–1 from the picture's top left.
pub type Face = [f32; 4];

// ------------------------------------------------------------ what's hidden

/// How the faces are hidden: the effect's settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Look {
    /// Pixelate (0) or blur (1).
    pub style: f32,
    pub strength: f32,
    /// How far around each face (hair, ears, chin).
    pub grow: f32,
}

impl Look {
    pub fn of(settings: &serde_json::Map<String, serde_json::Value>) -> Look {
        let num = |k: &str, d: f64| settings.get(k).and_then(serde_json::Value::as_f64).unwrap_or(d) as f32;
        Look {
            style: num("style", 0.0),
            strength: num("strength", 0.6).clamp(0.0, 1.0),
            grow: num("grow", 0.3).clamp(0.0, 1.0),
        }
    }
}

/// What of a picture is hidden, and how.
#[derive(Debug, Clone, PartialEq)]
pub enum Hide {
    Faces(Vec<Face>, Look),
    /// All of it: where its faces are isn't known.
    All,
}

/// The passes, for one output format.
pub struct Pass {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
}

impl Pass {
    pub fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Pass {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("face blur"),
            source: wgpu::ShaderSource::Wgsl(include_str!("face_blur.wgsl").into()),
        });
        let entry = |binding, ty| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty,
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("face blur"),
            entries: &[
                entry(
                    0,
                    wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                ),
                entry(
                    1,
                    wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                ),
                entry(2, wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering)),
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("face blur"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("face blur"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(format.into())],
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Pass { pipeline, layout, sampler }
    }

    /// Draws `from` onto `to` (the same size, in the pass's format) with what `hide` says hidden.
    /// `scale`: how much smaller `from` is than the picture as recorded (1: it's that).
    pub fn draw(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        from: &wgpu::Texture,
        to: &wgpu::Texture,
        hide: &Hide,
        scale: f32,
    ) {
        let short = from.width().min(from.height()).max(1) as f32;
        let mut boxes = [[0.0f32; 4]; MOST];
        let (block, style, count) = match hide {
            Hide::Faces(faces, look) if faces.len() <= MOST => {
                // each face's box, grown (hair, ears, chin)
                let g = 1.0 + look.grow;
                for (b, [x, y, w, h]) in boxes.iter_mut().zip(faces) {
                    let (cx, cy) = (x + w / 2.0, y + h / 2.0);
                    let (gw, gh) = (w * g * 1.1, h * g * 1.25);
                    *b = [cx - gw / 2.0, cy - gh / 2.0, gw, gh];
                }
                (4.0 * scale + look.strength * short / 18.0, look.style, faces.len() as f32)
            }
            _ => (short / 4.0, 0.0, -1.0),
        };
        let texel = [1.0 / from.width().max(1) as f32, 1.0 / from.height().max(1) as f32];
        let head = [block.max(1.0), style, count, 0.0, texel[0], texel[1], 0.0, 0.0];
        let bytes: Vec<u8> = head.iter().chain(boxes.iter().flatten()).flat_map(|v| v.to_le_bytes()).collect();
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("face blur"),
            size: bytes.len() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        queue.write_buffer(&buffer, 0, &bytes);
        let (source, target) = (from.create_view(&Default::default()), to.create_view(&Default::default()));
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("face blur"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: buffer.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&source) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::Sampler(&self.sampler) },
            ],
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        {
            let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("face blur"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target,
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
            rp.set_pipeline(&self.pipeline);
            rp.set_bind_group(0, &group, &[]);
            rp.draw(0..3, 0..1);
        }
        queue.submit([encoder.finish()]);
    }
}

/// `from` on the shared device with what `hide` says hidden, as a new texture that keeps its
/// precision.
pub(crate) fn hidden(from: &wgpu::Texture, hide: &Hide, scale: f32) -> Result<wgpu::Texture, String> {
    static PASSES: LazyLock<Mutex<HashMap<wgpu::TextureFormat, Arc<Pass>>>> = LazyLock::new(Default::default);
    let gpu = crate::compose::shared_gpu()?;
    let format = match from.format() {
        wgpu::TextureFormat::Rgba16Float => wgpu::TextureFormat::Rgba16Float,
        _ => wgpu::TextureFormat::Rgba8Unorm,
    };
    let pass = PASSES.lock().unwrap().entry(format).or_insert_with(|| Arc::new(Pass::new(&gpu.device, format))).clone();
    let to = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("face blur"),
        size: from.size(),
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    pass.draw(&gpu.device, &gpu.queue, from, &to, hide, scale);
    Ok(to)
}

/// An RGBA picture's bytes with what `hide` says hidden.
pub(crate) fn hidden_bytes(rgba: &[u8], size: (u32, u32), hide: &Hide, scale: f32) -> Result<Vec<u8>, String> {
    let gpu = crate::compose::shared_gpu()?;
    let from = crate::compose::Compositor::texture_of(&gpu.device, &gpu.queue, rgba, size);
    let to = hidden(&from, hide, scale)?;
    crate::compose::read_texture(&to).ok_or_else(|| "the graphics card gave no picture back".into())
}

// ------------------------------------------------------------ a medium's faces

/// Finds the faces in a BGRA picture (its bytes, width, height, bytes a row); `None` when they
/// couldn't be looked for.
pub type Finder = fn(&mut [u8], usize, usize, usize) -> Option<Vec<Face>>;

static FINDER: RwLock<Option<Finder>> = RwLock::new(None);

/// Faces are found by `finder` from now on (where the system's own isn't called here: Windows).
pub fn set_finder(finder: Finder) {
    *FINDER.write().unwrap_or_else(|e| e.into_inner()) = Some(finder);
}

fn finder() -> Option<Finder> {
    let set = *FINDER.read().unwrap_or_else(|e| e.into_inner());
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    let own: Option<Finder> =
        Some(|b, w, h, stride| crate::reframe::vision::find_bgra(b, w, h, stride, crate::reframe::vision::Find::Faces));
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    let own: Option<Finder> = None;
    set.or(own)
}

const MAGIC: &[u8; 8] = b"LABLUR01";
/// Faces are looked for this often.
const STEP_MS: f64 = 100.0;
/// In a picture at most this large.
const LOOKED_AT: f32 = 1280.0;
/// A face lost for up to this many looks and found again near was there all along.
const LOST: usize = 10;
/// One not found again is hidden this many looks more, and before it was first found.
const HELD: usize = 3;

/// Where `media`'s faces are kept: the whole file's, named by its content.
fn file_for(media: &Media) -> PathBuf {
    crate::analysis::cache_file("face-blur", media, (0, media.duration_ms.max(1)), "-1.faces")
}

/// Whether Face blur can follow faces in `media`: a video or a still that's here whole.
pub fn studyable(media: &Media) -> bool {
    matches!(media.kind, MediaKind::Video | MediaKind::Image) && !media.arriving()
}

/// `media`'s faces have been found.
pub fn studied(media: &Media) -> bool {
    of(media).is_some()
}

/// The faces of a medium, one look after another.
#[derive(Debug, Default)]
pub struct Study {
    looks: Vec<Vec<Face>>,
}

fn near(a: &Face, b: &Face) -> bool {
    let (dx, dy) = ((a[0] + a[2] / 2.0 - b[0] - b[2] / 2.0).abs(), (a[1] + a[3] / 2.0 - b[1] - b[3] / 2.0).abs());
    let (w, h) = (a[2].max(b[2]), a[3].max(b[3]));
    dx < w && dy < h && w < 2.5 * a[2].min(b[2])
}

fn between(a: &Face, b: &Face, k: f32) -> Face {
    std::array::from_fn(|i| a[i] + (b[i] - a[i]) * k)
}

/// The face of `among` that's `f` a little later or earlier.
fn same<'a>(f: &Face, among: &'a [Face]) -> Option<&'a Face> {
    let far = |b: &Face| (b[0] + b[2] / 2.0 - f[0] - f[2] / 2.0).hypot(b[1] + b[3] / 2.0 - f[1] - f[3] / 2.0);
    among.iter().filter(|b| near(f, b)).min_by(|a, b| far(a).total_cmp(&far(b)))
}

impl Study {
    /// The faces as they were found, those lost for a moment filled in and each hidden a moment
    /// longer than it was seen.
    fn followed(found: Vec<Vec<Face>>) -> Study {
        let mut looks = found.clone();
        let n = found.len();
        for i in 0..n {
            for f in &found[i] {
                // (still there at the next look: nothing to fill)
                if i + 1 < n && same(f, &found[i + 1]).is_none() {
                    let again = (i + 2..n.min(i + 1 + LOST)).find_map(|j| Some((j, *same(f, &found[j])?)));
                    match again {
                        Some((j, g)) => {
                            for (k, look) in looks.iter_mut().enumerate().take(j).skip(i + 1) {
                                look.push(between(f, &g, (k - i) as f32 / (j - i) as f32));
                            }
                        }
                        None => looks[i + 1..n.min(i + 1 + HELD)].iter_mut().for_each(|l| l.push(*f)),
                    }
                }
                if i > 0 && same(f, &found[i - 1]).is_none() {
                    looks[i.saturating_sub(HELD)..i]
                        .iter_mut()
                        .filter(|l| same(f, l).is_none())
                        .for_each(|l| l.push(*f));
                }
            }
        }
        Study { looks }
    }

    /// The faces at `ms` (the medium's time), moving between one look and the next.
    pub fn at(&self, ms: f64) -> Vec<Face> {
        if self.looks.is_empty() {
            return Vec::new();
        }
        let t = (ms / STEP_MS).max(0.0);
        let i = (t as usize).min(self.looks.len() - 1);
        let (now, next) = (&self.looks[i], self.looks.get(i + 1));
        let Some(next) = next else { return now.clone() };
        let k = (t - i as f64).clamp(0.0, 1.0) as f32;
        let mut out: Vec<Face> = now.iter().map(|f| same(f, next).map_or(*f, |g| between(f, g, k))).collect();
        // (one that only shows at the next look is hidden already)
        out.extend(next.iter().filter(|g| same(g, now).is_none()));
        out
    }

    fn read(file: &Path) -> Option<Study> {
        let mut bytes = Vec::new();
        std::fs::File::open(file).ok()?.read_to_end(&mut bytes).ok()?;
        let mut rest = bytes.strip_prefix(MAGIC)?;
        let mut found = Vec::new();
        while let Some((n, after)) = rest.split_first() {
            let size = *n as usize * 16;
            let faces = after.get(..size)?;
            let floats = faces.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect::<Vec<_>>();
            found.push(floats.as_chunks::<4>().0.to_vec());
            rest = &after[size..];
        }
        Some(Study::followed(found))
    }
}

/// `media`'s faces, when they've been found (read once).
pub fn of(media: &Media) -> Option<Arc<Study>> {
    static READ: LazyLock<Mutex<HashMap<PathBuf, Arc<Study>>>> = LazyLock::new(Default::default);
    let file = file_for(media);
    if let Some(s) = READ.lock().unwrap().get(&file) {
        return Some(s.clone());
    }
    let s = Arc::new(Study::read(&file)?);
    READ.lock().unwrap().insert(file, s.clone());
    Some(s)
}

/// The size `media`'s pictures are looked at.
fn looked_at(media: &Media) -> (u32, u32) {
    let k = (LOOKED_AT / media.width.max(media.height).max(1) as f32).min(1.0);
    let even = |v: u32| (((v as f32 * k) as u32).max(16)) & !1;
    (even(media.width), even(media.height))
}

/// Finds every face in the whole of `media` and keeps them. `progress` is told how far it's got
/// (0–1) and stops it by returning false (then an empty error). What can't be done is said in
/// plain words.
pub fn study(media: &Media, mut progress: impl FnMut(f32) -> bool) -> Result<(), String> {
    if studied(media) {
        return Ok(());
    }
    if !studyable(media) {
        return Err(format!("Face blur can't look for faces in “{}”.", media.name));
    }
    // one at a time a file: whoever else wants it waits for it (the Editor's own study, an export)
    static GOING: LazyLock<Mutex<Vec<PathBuf>>> = LazyLock::new(Default::default);
    struct Going(PathBuf);
    impl Drop for Going {
        fn drop(&mut self) {
            GOING.lock().unwrap().retain(|f| *f != self.0);
        }
    }
    let going = loop {
        let mut all = GOING.lock().unwrap();
        if !all.contains(&media.path) {
            all.push(media.path.clone());
            break Going(media.path.clone());
        }
        drop(all);
        if !progress(0.0) {
            return Err(String::new());
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    if studied(media) {
        return Ok(());
    }
    let find = finder().ok_or("This computer has no face finder, so Face blur can't find the faces.")?;
    let unread = |e: crate::media::MediaError| format!("“{}” couldn't be read to find its faces: {e}", media.name);
    let (w, h) = looked_at(media);
    let mut looks = MAGIC.to_vec();
    let mut look = |rgba: &mut [u8]| -> Result<(), String> {
        for p in rgba.as_chunks_mut::<4>().0 {
            p.swap(0, 2);
        }
        let faces = find(rgba, w as usize, h as usize, w as usize * 4)
            .ok_or("The face finder stopped, so Face blur can't find the faces.")?;
        let n = faces.len().min(255);
        looks.push(n as u8);
        looks.extend(faces[..n].iter().flatten().flat_map(|v| v.to_le_bytes()));
        Ok(())
    };
    if media.kind == MediaKind::Image {
        let mut rgba = crate::media::frame_at(&media.path, 0, (w, h)).map_err(unread)?;
        look(&mut rgba)?;
    } else {
        let mut reader = crate::media::backend().video(&media.path, 0, 1000.0 / STEP_MS, (w, h)).map_err(unread)?;
        let total = (media.duration_ms as f64 / STEP_MS).max(1.0);
        let (mut rgba, mut n) = (Vec::new(), 0u64);
        while reader.next(&mut rgba) {
            look(&mut rgba)?;
            n += 1;
            if !progress((n as f64 / total).min(1.0) as f32) {
                return Err(String::new());
            }
        }
        // (one that broke off early would leave the rest with no faces to hide)
        if (n as f64 + 5.0) < total * 0.98 {
            return Err(format!("“{}” couldn't be read to its end to find its faces.", media.name));
        }
    }
    let file = file_for(media);
    let part = file.with_extension(format!("{}.part", Id::new()));
    let write = || -> std::io::Result<()> {
        if let Some(d) = file.parent() {
            std::fs::create_dir_all(d)?;
        }
        std::fs::File::create(&part)?.write_all(&looks)?;
        std::fs::rename(&part, &file)
    };
    let kept = write();
    drop(going);
    kept.map_err(|e| {
        let _ = std::fs::remove_file(&part);
        format!("The faces found couldn't be kept: {e}")
    })
}

// ------------------------------------------------------------ in a raw take

/// How Face blur was on a source while a take recorded its picture without it (its `take.json`
/// video entry's `face_blur`): from each moment on the take's clock, the effect, on or off.
fn changes(entry: &serde_json::Value) -> Vec<(u64, ClipEffect)> {
    let list = entry["face_blur"].as_array().into_iter().flatten();
    let mut out: Vec<(u64, ClipEffect)> = list
        .map(|c| {
            let mut e = ClipEffect::new(KIND, c["settings"].as_object().cloned().unwrap_or_default());
            // (what can't be read counts as on)
            e.on = c["on"].as_bool().unwrap_or(true);
            (c["at_ms"].as_u64().unwrap_or(0), e)
        })
        .collect();
    out.sort_by_key(|c| c.0);
    // off shows with the settings it had, to switch on again
    for i in 1..out.len() {
        if out[i].1.settings.is_empty() {
            out[i].1.settings = out[i - 1].1.settings.clone();
        }
    }
    out
}

/// `spans` of the picture `entry` (`take.json`'s) says is recorded, cut where its Face blur
/// changed, each with it as it was then.
pub(crate) fn over(spans: Vec<Span>, entry: &serde_json::Value) -> Vec<Span> {
    let changes = changes(entry);
    if changes.is_empty() {
        return spans;
    }
    let mut out = Vec::new();
    for s in spans {
        let end = s.at_ms + s.len_ms;
        let mut cuts: Vec<u64> = changes.iter().map(|c| c.0).filter(|t| *t > s.at_ms && *t < end).collect();
        cuts.push(end);
        let mut from = s.at_ms;
        for (n, to) in cuts.iter().copied().enumerate() {
            let e = changes.iter().rev().find(|c| c.0 <= from).or(changes.first()).map(|c| c.1.clone());
            let skip = from - s.at_ms;
            let mut places: Vec<_> = Vec::new();
            for (t, p) in &s.places {
                match t.checked_sub(skip) {
                    Some(t) if t > 0 => places.push((t, *p)),
                    _ => places = vec![(0, *p)],
                }
            }
            out.push(Span {
                at_ms: from,
                len_ms: to - from,
                from_ms: s.from_ms + skip,
                places,
                fade_in_ms: if n == 0 { s.fade_in_ms } else { 0 },
                fade_out_ms: if to == end { s.fade_out_ms } else { 0 },
                content: s.content.clone(),
                // (each clip's its own)
                face_blur: e.map(|e| ClipEffect { id: Id::new(), ..e }),
            });
            from = to;
        }
    }
    out
}

/// The entry in `take.json`'s `list` whose `key` is `value`, in the take `folder`.
fn entry(folder: &Path, list: &str, key: &str, value: &str) -> Option<serde_json::Value> {
    let doc: serde_json::Value = serde_json::from_slice(&std::fs::read(folder.join("take.json")).ok()?).ok()?;
    doc[list].as_array()?.iter().find(|v| v[key].as_str() == Some(value)).cloned()
}

/// The Face blur `media` had live while a raw take recorded its picture without it, as it was last
/// on, when it ever was: on what's made of the file alone.
pub fn was_on(media: &Media) -> Option<ClipEffect> {
    if media.kind != MediaKind::Video {
        return None;
    }
    let raw = |p: &&Path| lightair_store::recordings::is_raw_folder(p);
    let folder =
        media.take_folder().or_else(|| media.path.ancestors().skip(1).take(4).find(raw).map(Path::to_path_buf))?;
    let entry = match media.guest() {
        Some(g) => entry(&folder, "guests", "key", &g.key)?,
        None => {
            let name = media.path.file_name()?.to_string_lossy().into_owned();
            entry(&folder, "video", "file", &name)?
        }
    };
    let last = changes(&entry).into_iter().rev().find(|c| c.1.on)?.1;
    Some(ClipEffect { id: Id::new(), ..last })
}

/// Whether the raw take in `folder` has a picture recorded without the Face blur it had live.
pub fn in_take(folder: &Path) -> bool {
    let doc: Option<serde_json::Value> =
        std::fs::read(folder.join("take.json")).ok().and_then(|b| serde_json::from_slice(&b).ok());
    let blurred = |list: &serde_json::Value| list.as_array().into_iter().flatten().any(|v| v["face_blur"].is_array());
    doc.is_some_and(|d| blurred(&d["video"]) || blurred(&d["guests"]))
}

impl SeqMut<'_> {
    /// Guest `key`'s own recording on `clip`, with the Face blur their picture had on air: cut
    /// where it changed. The clips that makes.
    pub(crate) fn blur_guest(&mut self, clip: Id, folder: &Path, key: &str) -> Vec<Id> {
        let mut made = Vec::new();
        let Some(entry) = entry(folder, "guests", "key", key) else { return made };
        let changes = changes(&entry);
        let Some(c) = self.clip(clip).cloned() else { return made };
        // (the clips of a take start at its clock's 0 on the timeline: a guest's file plays from
        // where it was, `at_ms` after it, around the pauses)
        let pauses = lightair_store::raw_guests::pauses(folder);
        let at = self.media(c.media).and_then(|m| m.guest()).and_then(|g| g.at_ms).unwrap_or(0);
        let len = self.media(c.media).map_or(1, |m| m.duration_ms.max(1));
        let there = crate::guests::stretches(at, len, &pauses).into_iter().find(|(_, from, _)| *from == c.in_ms);
        let Some((there, _, _)) = there else {
            // (played some other way: all of it as it was when on)
            if let (Some(e), Some(c)) = (changes.into_iter().rev().find(|c| c.1.on), self.clip_mut(clip)) {
                c.effects.push(e.1);
            }
            return made;
        };
        let zero = c.start_ms.saturating_sub(there);
        let mut last = clip;
        for (n, (t, e)) in changes.iter().enumerate() {
            let e = ClipEffect { id: Id::new(), ..e.clone() };
            if n > 0 && zero + t > c.start_ms {
                if zero + t >= c.end_ms() {
                    break;
                }
                if let Some(right) = self.split(last, zero + t) {
                    last = right;
                    made.push(right);
                }
            }
            if let Some(c) = self.clip_mut(last) {
                c.effects.retain(|x| x.kind != KIND);
                c.effects.push(e);
            }
        }
        made
    }
}

// ------------------------------------------------------------ on clips

/// The Face blur on among `effects` (the last: they'd hide the same faces), if any.
pub fn on(effects: &[ClipEffect]) -> Option<&ClipEffect> {
    effects.iter().rev().find(|e| e.on && e.kind == KIND)
}

/// What Face blur hides of `media` (what a clip plays; `None`: something else) at `ms` of it.
pub(crate) fn hide(effect: &ClipEffect, media: Option<&Media>, ms: u64) -> Hide {
    let Some(m) = media.filter(|m| studyable(m)) else { return Hide::All };
    let faces = match of(m) {
        Some(s) => Some(s.at(ms as f64)),
        // (a single picture's, found for a still: [`prepare_at`])
        None => MOMENTS.lock().unwrap().get(&(m.path.clone(), ms)).cloned(),
    };
    faces.map_or(Hide::All, |f| Hide::Faces(f, Look::of(&effect.settings)))
}

/// The faces of single pictures, found for a still of a medium not studied: by file and time.
static MOMENTS: LazyLock<Mutex<Moments>> = LazyLock::new(Default::default);
type Moments = HashMap<(PathBuf, u64), Vec<Face>>;

/// The faces in `media` at `ms`: from its study, else looked for now in the pictures around that
/// moment, as a study follows them (a face one look misses is in the next).
fn faces_at(media: &Media, ms: u64) -> Option<Vec<Face>> {
    if let Some(s) = of(media) {
        return Some(s.at(ms as f64));
    }
    if !studyable(media) {
        return None;
    }
    let find = finder()?;
    let (w, h) = looked_at(media);
    let look = |rgba: &mut [u8]| {
        rgba.as_chunks_mut::<4>().0.iter_mut().for_each(|p| p.swap(0, 2));
        find(rgba, w as usize, h as usize, w as usize * 4)
    };
    if media.kind == MediaKind::Image {
        return look(&mut crate::media::frame_at(&media.path, 0, (w, h)).ok()?);
    }
    const AROUND: u64 = HELD as u64 * STEP_MS as u64;
    let from = ms.saturating_sub(AROUND);
    let mut reader = crate::media::backend().video(&media.path, from, 1000.0 / STEP_MS, (w, h)).ok()?;
    let (mut rgba, mut found) = (Vec::new(), Vec::new());
    while from + found.len() as u64 * STEP_MS as u64 <= ms + AROUND && reader.next(&mut rgba) {
        found.push(look(&mut rgba)?);
    }
    (!found.is_empty()).then(|| Study::followed(found).at((ms - from) as f64))
}

/// Before one picture of `seq` at `t` is drawn as a still: the faces in what it shows then with
/// Face blur on, found for that moment alone. False when some couldn't be: their whole picture is
/// hidden.
pub fn prepare_at(seq: SeqRef<'_>, t: u64) -> bool {
    fn at(seq: SeqRef<'_>, t: u64, deep: u32) -> bool {
        let mut all = true;
        for tr in &seq.seq.tracks {
            for c in tr.clips.iter().filter(|c| c.content.is_none() && c.start_ms <= t && t < c.end_ms()) {
                if let Some(id) = c.compound {
                    all &= deep >= 8 || seq.nested(id).is_none_or(|s| at(s, c.source_held(t), deep + 1));
                    continue;
                }
                if on(&c.effects).or_else(|| on(&tr.effects)).is_none() {
                    continue;
                }
                let ms = match c.angle {
                    Some(_) => crate::multicam::picture_source(seq, c, t),
                    None => Some(c.source_held(t)),
                };
                let Some((m, ms)) = seq.media(c.media).zip(ms).filter(|(m, _)| of(m).is_none()) else { continue };
                // (a raw take's, on air a little later than its file has it: the picture drawn)
                let late = if c.object.is_some() && c.angle.is_none() { crate::take_screen::late(m, ms) } else { 0 };
                let ms = ms.saturating_add_signed(-(late as i64));
                match faces_at(m, ms) {
                    Some(f) => {
                        MOMENTS.lock().unwrap().insert((m.path.clone(), ms), f);
                    }
                    None => all = false,
                }
            }
        }
        all
    }
    at(seq, t, 0)
}

/// `px` (four bytes a pixel, `size`) hidden whole: what a still shows when its faces can't be
/// found.
pub fn covered_still(px: &[u8], size: (u32, u32)) -> Option<Vec<u8>> {
    hidden_bytes(px, size, &Hide::All, 1.0).ok()
}

/// The media `seq` plays with Face blur on (its compounds' too), each once.
pub fn wanted(seq: SeqRef<'_>) -> Vec<Media> {
    fn of(seq: &Sequence, compounds: &[Canvas], deep: u32, out: &mut Vec<Id>) {
        for t in &seq.tracks {
            for c in t.clips.iter().filter(|c| c.content.is_none()) {
                if on(&c.effects).or_else(|| on(&t.effects)).is_some() && !out.contains(&c.media) {
                    out.push(c.media);
                }
                let inner = c.compound.and_then(|id| compounds.iter().find(|k| k.id == id));
                if let Some(k) = inner.filter(|_| deep < 8) {
                    of(&k.sequence, compounds, deep + 1, out);
                }
            }
        }
    }
    let mut ids = Vec::new();
    of(seq.seq, seq.compounds, 0, &mut ids);
    ids.into_iter().filter_map(|id| seq.media(id).cloned()).collect()
}

/// Why Face blur hides all of `clip`'s picture, in plain words, when that isn't only that its
/// faces are still to be found.
pub fn cant(clip: &Clip, media: Option<&Media>) -> Option<&'static str> {
    on(&clip.effects).filter(|_| clip.content.is_none())?;
    if clip.compound.is_some() {
        return Some(
            "Face blur can't find faces in a compound clip, so all of it is hidden. Open it and put Face blur on the clips inside.",
        );
    }
    match media {
        Some(m) if m.arriving() => {
            Some("This recording is still arriving, so all of its picture is hidden until it's here.")
        }
        Some(m) if studyable(m) => None,
        _ => Some("Face blur can't find faces in this kind of clip, so all of it is hidden."),
    }
}

/// `media`'s picture at `ms` of it (`px`, four bytes a pixel, `size`) with its faces hidden as
/// `effect` hides them: for a still made of its file. `None` when its faces can't be found.
/// `within`: how far off `ms` the picture may be.
pub fn still(effect: &ClipEffect, media: &Media, ms: u64, within: u64, px: &[u8], size: (u32, u32)) -> Option<Vec<u8>> {
    let mut faces: Vec<Face> = Vec::new();
    for t in (0..=4).map(|i| (ms + i * within / 2).saturating_sub(within)) {
        faces.extend(faces_at(media, t)?);
    }
    // (one that hardly moved is there once)
    let mut each: Vec<Face> = Vec::new();
    for f in faces {
        let there = |e: &Face| (0..4).all(|i| (e[i] - f[i]).abs() < 0.02);
        if !each.iter().any(there) {
            each.push(f);
        }
    }
    let mut scale = (size.0 as f32 / media.width.max(1) as f32).min(1.0);
    let mut look = Look::of(&effect.settings);
    // (a thumbnail's faces are few pixels: as many hidden as the picture's own size would)
    if size.0.min(size.1) < 200 {
        (scale, look.strength) = (1.0, 1.0);
    }
    hidden_bytes(px, size, &Hide::Faces(each, look), scale).ok()
}

/// Before an export: the faces found in everything `seq` plays with Face blur on. The first that
/// can't be, in plain words.
pub fn prepare(seq: SeqRef<'_>, mut progress: impl FnMut() -> bool) -> Result<(), String> {
    for m in wanted(seq) {
        if studyable(&m) {
            study(&m, |_| progress())?;
        }
    }
    Ok(())
}

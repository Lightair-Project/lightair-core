//! The GPU makers' own encoder interfaces (NVENC, AMF, oneVPL) behind one session: the
//! compositor's textures go in on the caller's thread (converted from BGRA to NV12 on the GPU's
//! video processor first when they're BGRA), and one worker thread per session owns the
//! encoder: it submits each picture, collects the coded ones in order, frees each input texture
//! when its picture is out, and turns the bitstream into the same packets the Media Foundation
//! path and the Apple encoder make (length-prefixed NAL units with the parameter sets in the
//! format, or AV1 temporal units with `av1C`).
//!
//! Each interface is one [`Engine`]; the session doesn't care which.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError, sync_channel};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D, ID3D11VideoProcessorInputView};
use windows::core::Interface;

use super::d3d::Converter;
use super::mf::{EncoderInfo, Vendor};
use super::tuning::{self, Backend, EncoderApi, Plan, RateChoice};
use super::vendor::Adapter;
use super::video::RateControl;
use crate::Error;
use crate::encoder::{EncodedVideo, InputFormat, VideoOutput, VideoSettings, frame_ns};
use crate::format::{VideoCodec, VideoFormat};
use crate::nal::{self, NalLayout};
use crate::video_config::{Av1Params, av1_config};

/// One picture for the encoder: a texture on the session's device in the plan's size and
/// format (NV12, or P010 for 10-bit input).
pub(crate) struct Input {
    /// The session's own number for the picture, carried through the encoder.
    pub id: u64,
    pub texture: ID3D11Texture2D,
    pub pts_ns: i64,
    pub keyframe: bool,
}

/// One coded picture, in decoding order: Annex B NAL units (H.264, HEVC) or AV1 OBUs with
/// their sizes.
pub(crate) struct Coded {
    pub id: u64,
    pub data: Vec<u8>,
    pub keyframe: bool,
}

/// One maker's encoder, opened for a plan. Called from the session's worker thread only.
pub(crate) trait Engine: Send {
    /// What it is ("NVENC H.264 on NVIDIA GeForce RTX 4070").
    fn name(&self) -> String;
    /// The plan as the encoder took it (B-frames, rate).
    fn plan(&self) -> &Plan;
    /// Pictures the encoder may hold before one must come out.
    fn capacity(&self) -> usize;
    /// Gives the encoder a picture; it reads the texture until the picture's [`Coded`] comes
    /// out of [`Engine::collect`].
    fn submit(&mut self, input: &Input) -> Result<(), Error>;
    /// The coded pictures ready, oldest first; waits up to `wait_ms` for the first when none is.
    fn collect(&mut self, wait_ms: u32) -> Result<Vec<Coded>, Error>;
    /// Pictures given and not yet out.
    fn pending(&self) -> usize;
    /// The end of the stream: every picture inside comes out of [`Engine::collect`]; the
    /// engine takes nothing more after.
    fn drain(&mut self) -> Result<(), Error>;
    /// A new average bitrate from the next picture on.
    fn set_kbps(&mut self, kbps: u32) -> Result<(), Error>;
    /// The stream's headers when the encoder keeps them apart from the pictures: Annex B
    /// parameter sets, or AV1's sequence header OBU. Empty when it has none.
    fn header(&mut self) -> Vec<u8>;
}

/// Opens `backend`'s encoder on `device` for `plan`.
fn open_engine(
    backend: Backend,
    device: &ID3D11Device,
    adapter: &Adapter,
    plan: Plan,
) -> Result<Box<dyn Engine>, Error> {
    match backend {
        Backend::Nvenc => super::nvenc::open(device, adapter, plan),
        Backend::Amf => super::amf::open(device, adapter, plan),
        Backend::Vpl => super::vpl::open(device, adapter, plan),
        Backend::MediaFoundation => Err(Error::Unsupported("not a vendor interface".into())),
    }
}

/// Which interfaces Lightair uses: an app setting, read when an encoder opens.
static API: AtomicU32 = AtomicU32::new(0);

/// Chooses the GPU makers' own encoder interfaces (the default) or Media Foundation's only,
/// for encoders opened from now on.
pub fn set_encoder_api(api: EncoderApi) {
    API.store(matches!(api, EncoderApi::MediaFoundation) as u32, Ordering::Release);
}

pub fn encoder_api() -> EncoderApi {
    if API.load(Ordering::Acquire) == 1 { EncoderApi::MediaFoundation } else { EncoderApi::VendorSdk }
}

/// Frames that may wait for the worker before the newest is dropped.
const MAX_QUEUE: usize = 8;

/// What the session sends its picture's input slot and outputs to.
#[derive(Clone)]
pub(crate) struct Outlet {
    /// A pool slot is free again.
    pub release: Arc<dyn Fn(u32) + Send + Sync>,
    /// To the sink (packets counted by the caller).
    pub emit: Arc<dyn Fn(VideoOutput) + Send + Sync>,
}

/// One picture between the caller and the encoder's output, and what it holds.
struct Job {
    input: Input,
    slot: Option<u32>,
    converted: Option<u32>,
}

enum Msg {
    Frame(Job),
    Flush(SyncSender<()>),
    Wake,
}

/// Converter textures and pool slots go back where they came from.
struct Holder {
    outlet: Outlet,
    converter: Option<Arc<Converter>>,
}

impl Holder {
    fn release(&self, job: &Job) {
        if let Some(slot) = job.slot {
            (self.outlet.release)(slot);
        }
        if let (Some(c), Some(i)) = (&self.converter, job.converted) {
            c.release(i);
        }
    }
}

// Direct3D 11 objects of a multithread-protected device are free-threaded.
unsafe impl Send for Holder {}
unsafe impl Sync for Holder {}
unsafe impl Send for Job {}

/// A running vendor encoder: its worker thread and the converter in front of it.
pub(crate) struct Session {
    tx: Option<SyncSender<Msg>>,
    thread: Option<JoinHandle<()>>,
    exited: Arc<AtomicBool>,
    holder: Arc<Holder>,
    device: ID3D11Device,
    views: Mutex<HashMap<usize, ID3D11VideoProcessorInputView>>,
    next_id: AtomicU64,
    kbps_wanted: Arc<AtomicU32>,
    info: EncoderInfo,
    backend: Backend,
    rate_control: RateControl,
    /// Live: a picture the worker has no room for is dropped. Otherwise (an export) the caller
    /// waits for room, since an export can't lose a picture.
    realtime: bool,
}

unsafe impl Send for Session {}
unsafe impl Sync for Session {}

impl Session {
    /// Opens `backend`'s encoder for `settings` on `device` and starts its worker (`quick`: a
    /// working copy's plan, [`Plan::quick`]).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start(
        backend: Backend,
        device: &ID3D11Device,
        settings: &VideoSettings,
        choice: Option<RateControl>,
        kbps: u32,
        pool_size: u32,
        quick: bool,
        outlet: Outlet,
    ) -> Result<Session, Error> {
        if settings.alpha.is_some() {
            return Err(Error::Unsupported("the GPUs' encoders here don't keep alpha".into()));
        }
        if !matches!(settings.input, InputFormat::Bgra | InputFormat::Nv12 | InputFormat::P010) {
            return Err(Error::Unsupported(format!("{} doesn't take {:?} pictures", backend.name(), settings.input)));
        }
        let adapter = Adapter::of(device).ok_or(Error::Unsupported("the encoder's GPU can't be named".into()))?;
        let choice = choice.map(|c| match c {
            RateControl::Cbr => RateChoice::Cbr,
            RateControl::Vbr => RateChoice::Vbr,
        });
        let mut plan = Plan::new(settings, choice);
        if quick {
            plan = plan.quick();
        }
        plan.rate = plan.rate.with_kbps(kbps, settings.max_bitrate_kbps);
        // BGRA is converted to NV12 here, so the encoder sees NV12; for a 10-bit stream AMF gets
        // P010, since it makes 10-bit pictures from 10-bit input only (from NV12, its Init says
        // AMF_INVALID_FORMAT for HEVC Main 10 and AV1 alike)
        let ten_from_bgra = settings.input == InputFormat::Bgra && plan.ten_bit && backend == Backend::Amf;
        plan.input_ten_bit |= ten_from_bgra;
        let engine = open_engine(backend, device, &adapter, plan.clone())?;
        let taken = engine.plan().clone();
        let converter = if settings.input == InputFormat::Bgra {
            let size = pool_size.max(2) + MAX_QUEUE as u32 + engine.capacity() as u32;
            Some(Arc::new(Converter::new(device, settings, size, ten_from_bgra)?))
        } else {
            None
        };
        let holder = Arc::new(Holder { outlet, converter });
        let info = EncoderInfo { name: engine.name(), vendor: Some(Vendor::from_id(adapter.vendor_id)) };
        let rate_control = if taken.rate.is_cbr() { RateControl::Cbr } else { RateControl::Vbr };
        let (tx, rx) = sync_channel(MAX_QUEUE);
        let exited = Arc::new(AtomicBool::new(false));
        let kbps_wanted = Arc::new(AtomicU32::new(0));
        let worker = Worker {
            engine: Some(engine),
            backend,
            device: device.clone(),
            adapter,
            plan,
            taken,
            settings: settings.clone(),
            holder: holder.clone(),
            inflight: VecDeque::new(),
            order: VecDeque::new(),
            given: VecDeque::new(),
            format: None,
            stale: false,
            kbps_wanted: kbps_wanted.clone(),
        };
        let done = exited.clone();
        let thread = std::thread::Builder::new()
            .name("lightair-gpu-encoder".into())
            .spawn(move || {
                worker.run(rx);
                done.store(true, Ordering::Release);
            })
            .map_err(Error::Io)?;
        tracing::info!(encoder = %info.name, ?rate_control, "hardware video encoder ready");
        Ok(Session {
            tx: Some(tx),
            thread: Some(thread),
            exited,
            holder,
            device: device.clone(),
            views: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(0),
            kbps_wanted,
            info,
            backend,
            rate_control,
            realtime: settings.realtime,
        })
    }

    pub(crate) fn info(&self) -> EncoderInfo {
        self.info.clone()
    }

    pub(crate) fn backend(&self) -> Backend {
        self.backend
    }

    pub(crate) fn rate_control(&self) -> RateControl {
        self.rate_control
    }

    /// Encodes `texture` (a finished picture on the session's device), shown at `pts_ns`;
    /// `slot`: the pool slot it lives in, freed once the encoder is done with it (or once it
    /// is converted, when `free_after_convert`). `Ok(false)`: dropped (the worker behind or
    /// stopped; the slot is freed and the sink told). On `Err` (the conversion failed) the slot
    /// is still the caller's.
    pub(crate) fn submit(
        &self,
        texture: &ID3D11Texture2D,
        slot: Option<u32>,
        pts_ns: i64,
        keyframe: bool,
        free_after_convert: bool,
    ) -> Result<bool, Error> {
        let mut slot = slot;
        let (texture, converted) = match &self.holder.converter {
            Some(c) => {
                let key = texture.as_raw() as usize;
                let view = {
                    let mut views = self.views.lock();
                    match views.get(&key) {
                        Some(v) => v.clone(),
                        None => {
                            let v = c.input_view(texture)?;
                            views.insert(key, v.clone());
                            v
                        }
                    }
                };
                let (index, nv12) = c.convert(&view)?;
                if free_after_convert && let Some(s) = slot.take() {
                    (self.holder.outlet.release)(s);
                }
                (nv12, Some(index))
            }
            None => (texture.clone(), None),
        };
        // the conversion goes to the GPU before the encoder reads its output
        if let Ok(context) = unsafe { self.device.GetImmediateContext() } {
            unsafe { context.Flush() };
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let job = Job { input: Input { id, texture, pts_ns, keyframe }, slot, converted };
        let Some(tx) = &self.tx else {
            self.holder.release(&job);
            return Ok(false);
        };
        let sent = if self.realtime {
            tx.try_send(Msg::Frame(job))
        } else {
            tx.send(Msg::Frame(job)).map_err(|e| TrySendError::Disconnected(e.0))
        };
        match sent {
            Ok(()) => Ok(true),
            Err(TrySendError::Full(msg)) => {
                if let Msg::Frame(job) = msg {
                    self.holder.release(&job);
                }
                (self.holder.outlet.emit)(VideoOutput::Dropped { pts_ns });
                Ok(false)
            }
            Err(TrySendError::Disconnected(msg)) => {
                if let Msg::Frame(job) = msg {
                    self.holder.release(&job);
                }
                let e = Error::Platform { what: "the hardware encoder's thread stopped", status: 0 };
                (self.holder.outlet.emit)(VideoOutput::Failed(e));
                Ok(false)
            }
        }
    }

    pub(crate) fn set_bitrate(&self, kbps: u32) {
        self.kbps_wanted.store(kbps.max(1), Ordering::Release);
        if let Some(tx) = &self.tx {
            let _ = tx.try_send(Msg::Wake);
        }
    }

    /// Every picture inside comes out to the sink before this returns (5 s at most).
    pub(crate) fn flush(&self) {
        let Some(tx) = &self.tx else { return };
        let (done_tx, done_rx) = sync_channel(1);
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut msg = Msg::Flush(done_tx);
        loop {
            match tx.try_send(msg) {
                Ok(()) => break,
                Err(TrySendError::Full(m)) if Instant::now() < deadline => {
                    msg = m;
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(_) => return,
            }
        }
        let _ = done_rx.recv_timeout(Duration::from_secs(6));
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // the worker ends when its channel closes
        drop(self.tx.take());
        if let Some(thread) = self.thread.take() {
            let deadline = Instant::now() + Duration::from_secs(3);
            while !self.exited.load(Ordering::Acquire) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
            if self.exited.load(Ordering::Acquire) {
                let _ = thread.join();
            } else {
                tracing::warn!("the hardware encoder's thread didn't stop; leaving it");
            }
        }
    }
}

/// The parameter sets (or AV1 sequence header) last seen and the format made from them.
type KnownFormat = Option<(Vec<Vec<u8>>, Arc<VideoFormat>)>;

/// The thread that owns the encoder.
struct Worker {
    engine: Option<Box<dyn Engine>>,
    backend: Backend,
    device: ID3D11Device,
    adapter: Adapter,
    /// As asked, to open the encoder again after a flush.
    plan: Plan,
    /// As the encoder took it.
    taken: Plan,
    settings: VideoSettings,
    holder: Arc<Holder>,
    /// Pictures given to the encoder, in the order given.
    inflight: VecDeque<Job>,
    /// Their presentation times in that order: decoding times when pictures are reordered.
    order: VecDeque<i64>,
    /// The times taken off `order` lately: with B-frames, a coded picture's decoding time is the
    /// one given `bframes` pictures before (not a time `bframes` frames back, which isn't
    /// another picture's when the times given aren't evenly spaced: pictures skipped live).
    given: VecDeque<i64>,
    format: KnownFormat,
    /// Drained: the next picture opens the encoder again.
    stale: bool,
    kbps_wanted: Arc<AtomicU32>,
}

unsafe impl Send for Worker {}

impl Worker {
    fn run(mut self, rx: Receiver<Msg>) {
        super::mf::join_apartment();
        loop {
            self.apply_bitrate();
            let pending = self.engine.as_ref().map_or(0, |e| e.pending());
            let msg = if pending == 0 {
                match rx.recv_timeout(Duration::from_millis(500)) {
                    Ok(m) => Some(m),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            } else {
                match rx.try_recv() {
                    Ok(m) => Some(m),
                    Err(TryRecvError::Empty) => None,
                    Err(TryRecvError::Disconnected) => break,
                }
            };
            let took = matches!(msg, Some(Msg::Frame(_)));
            match msg {
                Some(Msg::Frame(job)) => self.submit(job),
                Some(Msg::Flush(done)) => {
                    self.drain();
                    let _ = done.send(());
                    continue;
                }
                Some(Msg::Wake) | None => {}
            }
            // what's ready; when the encoder is full, wait for its oldest picture. Right after
            // a picture, no wait: the next may be queued already (an export's are), and the
            // encoder holds a few before any comes out
            let Some(engine) = self.engine.as_mut() else { continue };
            let pending = engine.pending();
            if pending == 0 {
                continue;
            }
            let wait = if pending >= engine.capacity() {
                100
            } else if took {
                0
            } else {
                2
            };
            self.collect(wait);
        }
        // stopped: whatever is inside is let go without output
        drop(self.engine.take());
        for job in self.inflight.drain(..) {
            self.holder.release(&job);
        }
    }

    fn apply_bitrate(&mut self) {
        let kbps = self.kbps_wanted.swap(0, Ordering::AcqRel);
        if kbps == 0 {
            return;
        }
        self.plan.rate = self.plan.rate.with_kbps(kbps, self.settings.max_bitrate_kbps);
        self.taken.rate = self.taken.rate.with_kbps(kbps, self.settings.max_bitrate_kbps);
        if let Some(engine) = self.engine.as_mut()
            && let Err(e) = engine.set_kbps(kbps)
        {
            tracing::warn!(error = %e, kbps, "the hardware encoder didn't take the new bitrate");
        }
    }

    fn fail(&self, e: Error) {
        let e = if device_removed(&self.device) { Error::Invalidated } else { e };
        (self.holder.outlet.emit)(VideoOutput::Failed(e));
    }

    fn submit(&mut self, mut job: Job) {
        if self.stale || self.engine.is_none() {
            drop(self.engine.take());
            match open_engine(self.backend, &self.device, &self.adapter, self.plan.clone()) {
                Ok(engine) => {
                    self.taken = engine.plan().clone();
                    self.engine = Some(engine);
                    self.stale = false;
                    job.input.keyframe = true;
                }
                Err(e) => {
                    self.holder.release(&job);
                    self.fail(e);
                    return;
                }
            }
        }
        // the encoder full (it waits on its outputs, which only this thread collects)
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let Some(engine) = self.engine.as_mut() else { return };
            if engine.pending() < engine.capacity() || Instant::now() >= deadline {
                break;
            }
            match engine.collect(50) {
                Ok(coded) => {
                    for c in coded {
                        self.deliver(c);
                    }
                }
                Err(e) => {
                    self.holder.release(&job);
                    self.fail(e);
                    return;
                }
            }
        }
        let Some(engine) = self.engine.as_mut() else { return };
        match engine.submit(&job.input) {
            Ok(()) => {
                self.order.push_back(job.input.pts_ns);
                self.inflight.push_back(job);
            }
            Err(e) => {
                self.holder.release(&job);
                self.fail(e);
            }
        }
    }

    fn collect(&mut self, wait_ms: u32) {
        let Some(engine) = self.engine.as_mut() else { return };
        match engine.collect(wait_ms) {
            Ok(coded) => {
                for c in coded {
                    self.deliver(c);
                }
            }
            Err(e) => self.fail(e),
        }
    }

    /// Everything inside out to the sink; the encoder opens again for the next picture.
    fn drain(&mut self) {
        let Some(engine) = self.engine.as_mut() else { return };
        if engine.pending() > 0 || !self.inflight.is_empty() {
            if let Err(e) = engine.drain() {
                self.fail(e);
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            while let Some(engine) = self.engine.as_mut() {
                if engine.pending() == 0 || Instant::now() > deadline {
                    break;
                }
                match engine.collect(100) {
                    Ok(coded) => {
                        for c in coded {
                            self.deliver(c);
                        }
                    }
                    Err(e) => {
                        self.fail(e);
                        break;
                    }
                }
            }
            self.stale = true;
        }
        // pictures the encoder never gave back
        for job in self.inflight.drain(..) {
            self.holder.release(&job);
            (self.holder.outlet.emit)(VideoOutput::Dropped { pts_ns: job.input.pts_ns });
        }
        self.order.clear();
        self.given.clear();
    }

    fn deliver(&mut self, coded: Coded) {
        let Some(at) = self.inflight.iter().position(|j| j.input.id == coded.id) else {
            tracing::debug!(id = coded.id, "a coded picture for no picture given; dropped");
            return;
        };
        let Some(job) = self.inflight.remove(at) else { return };
        self.holder.release(&job);
        let pts_ns = job.input.pts_ns;
        let frame = frame_ns(&self.settings);
        let order_pts = self.order.pop_front().unwrap_or(pts_ns);
        let bframes = self.taken.bframes as i64;
        let dts_ns = if bframes > 0 {
            self.given.push_back(order_pts);
            // the first pictures, before `bframes` were given: times before the first
            let dts = if self.given.len() as i64 > bframes {
                self.given.pop_front().unwrap_or(order_pts)
            } else {
                self.given[0] - (bframes + 1 - self.given.len() as i64) * frame
            };
            dts.min(pts_ns)
        } else {
            pts_ns
        };
        let codec = self.settings.codec;
        let (data, format) = match codec {
            VideoCodec::Av1 => self.av1_packet(&coded),
            _ => self.nal_packet(&coded),
        };
        (self.holder.outlet.emit)(VideoOutput::Packet(EncodedVideo {
            data,
            pts_ns,
            dts_ns,
            keyframe: coded.keyframe,
            codec,
            format,
        }));
    }

    fn nal_packet(&mut self, coded: &Coded) -> (Vec<u8>, Option<Arc<VideoFormat>>) {
        let s = &self.settings;
        let hevc = matches!(s.codec, VideoCodec::Hevc { .. });
        let mut sets = nal::parameter_sets_in(&coded.data, NalLayout::AnnexB, hevc);
        if sets.is_empty()
            && coded.keyframe
            && self.format.is_none()
            && let Some(engine) = self.engine.as_mut()
        {
            let header = engine.header();
            sets = nal::split(&header, NalLayout::AnnexB).into_iter().map(<[u8]>::to_vec).collect();
        }
        let mut new_format = None;
        if !sets.is_empty() && self.format.as_ref().is_none_or(|(known, _)| *known != sets) {
            match VideoFormat::new(s.codec, s.width, s.height, (s.fps_num, s.fps_den), sets.clone(), s.color) {
                Ok(f) => {
                    let f = Arc::new(f);
                    self.format = Some((sets, f.clone()));
                    new_format = Some(f);
                }
                // a lone PPS repeated before a picture: the keyframe's format stands
                Err(e) if self.format.is_some() => tracing::debug!(error = %e, "parameter sets without a format kept"),
                Err(e) => tracing::warn!(error = %e, "the encoder's parameter sets didn't parse"),
            }
        }
        (nal::to_sample(&coded.data, NalLayout::AnnexB, hevc), new_format)
    }

    fn av1_packet(&mut self, coded: &Coded) -> (Vec<u8>, Option<Arc<VideoFormat>>) {
        let mut seq = tuning::av1_sequence_header(&coded.data).map(<[u8]>::to_vec);
        if seq.is_none()
            && self.format.is_none()
            && let Some(engine) = self.engine.as_mut()
        {
            let header = engine.header();
            seq = tuning::av1_sequence_header(&header).map(<[u8]>::to_vec);
        }
        let mut new_format = None;
        if let Some(seq) = seq
            && self.format.as_ref().is_none_or(|(known, _)| known.first() != Some(&seq))
        {
            let s = &self.settings;
            let fps = s.fps_num.max(1) as f64 / s.fps_den.max(1) as f64;
            let (profile, level, high_tier) = tuning::av1_profile_level_tier(&seq).unwrap_or((
                0,
                tuning::av1_level_for(s.width, s.height, fps),
                false,
            ));
            let params = Av1Params {
                profile,
                level,
                high_tier,
                bit_depth: if self.taken.ten_bit { 10 } else { 8 },
                monochrome: false,
                subsampling_x: true,
                subsampling_y: true,
            };
            let f = Arc::new(VideoFormat::with_config(
                VideoCodec::Av1,
                s.width,
                s.height,
                (s.fps_num, s.fps_den),
                av1_config(&params, &seq),
                s.color,
            ));
            self.format = Some((vec![seq], f.clone()));
            new_format = Some(f);
        }
        (tuning::av1_sample(&coded.data), new_format)
    }
}

/// Whether the GPU behind `device` was removed or reset.
fn device_removed(device: &ID3D11Device) -> bool {
    unsafe { device.GetDeviceRemovedReason() }.is_err()
}

/// The makers' own encoders for `codec` on this PC's default GPU (probed once per process):
/// what the app lists next to Media Foundation's.
pub fn vendor_encoders(codec: VideoCodec) -> Vec<EncoderInfo> {
    static FOUND: OnceLock<Mutex<HashMap<VideoCodec, Vec<EncoderInfo>>>> = OnceLock::new();
    let found = FOUND.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(known) = found.lock().get(&codec) {
        return known.clone();
    }
    let probed = probe(codec).unwrap_or_default();
    found.lock().insert(codec, probed.clone());
    probed
}

fn probe(codec: VideoCodec) -> Result<Vec<EncoderInfo>, Error> {
    if !tuning::vendor_sdk_codec(codec) {
        return Ok(Vec::new());
    }
    let _runtime = super::mf::Runtime::start()?;
    let device = super::d3d::create_device()?;
    super::d3d::protect(&device)?;
    let adapter = Adapter::of(&device).ok_or(Error::Unsupported("no GPU".into()))?;
    let mut out = Vec::new();
    for backend in tuning::order(Some(adapter.vendor_id), EncoderApi::VendorSdk, codec) {
        if backend == Backend::MediaFoundation {
            continue;
        }
        let mut settings = VideoSettings::recording(codec, 1280, 720, 30, 4000);
        settings.input = InputFormat::Nv12;
        let plan = Plan::new(&settings, None);
        match open_engine(backend, &device, &adapter, plan) {
            Ok(engine) => {
                out.push(EncoderInfo { name: engine.name(), vendor: Some(Vendor::from_id(adapter.vendor_id)) })
            }
            Err(e) => tracing::debug!(error = %e, backend = backend.name(), codec = codec.name(), "no vendor encoder"),
        }
    }
    Ok(out)
}

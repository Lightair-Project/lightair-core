//! AVFoundation: cameras and capture cards, their formats, sessions capturing them (with the
//! device's own sound when asked: a muxed device's, or the audio device a card has beside its
//! video, in the same session so both are stamped on its clock), and word of devices coming and
//! going. Muxed devices (an iPhone's or iPad's screen by cable, once CoreMediaIO's screen capture
//! devices are allowed, and some capture cards) are captured like any camera.

use std::ptr::NonNull;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, ProtocolObject};
use objc2::{AllocAnyThread, DefinedClass, define_class, msg_send};
use objc2_av_foundation::{
    AVAuthorizationStatus, AVCaptureAudioDataOutput, AVCaptureAudioDataOutputSampleBufferDelegate, AVCaptureConnection,
    AVCaptureDevice, AVCaptureDeviceDiscoverySession, AVCaptureDeviceFormat, AVCaptureDeviceInput,
    AVCaptureDevicePosition, AVCaptureDeviceTypeBuiltInWideAngleCamera, AVCaptureDeviceTypeContinuityCamera,
    AVCaptureDeviceTypeDeskViewCamera, AVCaptureDeviceTypeExternal, AVCaptureDeviceWasConnectedNotification,
    AVCaptureDeviceWasDisconnectedNotification, AVCaptureOutput, AVCaptureSession, AVCaptureSessionErrorKey,
    AVCaptureSessionRuntimeErrorNotification, AVCaptureVideoDataOutput, AVCaptureVideoDataOutputSampleBufferDelegate,
    AVMediaTypeAudio, AVMediaTypeMuxed, AVMediaTypeVideo,
};
use objc2_core_audio_types::{
    kAudioFormatFlagIsBigEndian, kAudioFormatFlagIsFloat, kAudioFormatFlagIsNonInterleaved, kAudioFormatLinearPCM,
};
use objc2_core_media::{
    CMAudioFormatDescriptionGetStreamBasicDescription, CMSampleBuffer, CMTime, CMTimeFlags,
    CMVideoFormatDescriptionGetDimensions,
};
use objc2_core_video::{
    kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferMetalCompatibilityKey, kCVPixelBufferPixelFormatTypeKey,
};
use objc2_foundation::{
    NSArray, NSDictionary, NSError, NSNotification, NSNotificationCenter, NSNumber, NSObject, NSObjectProtocol,
    NSString,
};
use parking_lot::Mutex;

use super::{Clock, error_text, frame_of, host_ns, now_ns};
use crate::camera::{Access, Camera, CameraKind, Config, DeviceEvent, Format, FpsRange, choose};
use crate::{Error, Sound, SoundSink, VideoSink};

fn video() -> &'static NSString {
    // (always there on macOS; the binding is optional for older systems)
    unsafe { AVMediaTypeVideo }.expect("AVMediaTypeVideo")
}

pub fn access() -> Access {
    match unsafe { AVCaptureDevice::authorizationStatusForMediaType(video()) } {
        AVAuthorizationStatus::Authorized => Access::Allowed,
        AVAuthorizationStatus::Denied => Access::Denied,
        AVAuthorizationStatus::Restricted => Access::Restricted,
        _ => Access::NotAsked,
    }
}

/// Asks the user for the camera if they haven't been asked, and waits for the answer.
fn ask_access() -> Result<(), Error> {
    match access() {
        Access::Allowed => Ok(()),
        Access::Denied => Err(Error::Permission("camera access is denied".into())),
        Access::Restricted => Err(Error::Permission("camera access is restricted".into())),
        Access::NotAsked => {
            // (the user may take their time over the prompt)
            let (tx, rx) = std::sync::mpsc::channel();
            let block = RcBlock::new(move |granted: Bool| {
                let _ = tx.send(granted.as_bool());
            });
            unsafe { AVCaptureDevice::requestAccessForMediaType_completionHandler(video(), &block) };
            match rx.recv_timeout(std::time::Duration::from_secs(120)) {
                Ok(true) => Ok(()),
                Ok(false) => Err(Error::Permission("camera access was denied".into())),
                Err(_) => Err(Error::Permission("camera access wasn't answered".into())),
            }
        }
    }
}

/// Every camera and capture card connected now, muxed devices too (an iPhone's or iPad's screen
/// by cable shows once the app has allowed CoreMediaIO's screen capture devices).
fn devices() -> Vec<Retained<AVCaptureDevice>> {
    let mut all: Vec<Retained<AVCaptureDevice>> = Vec::new();
    let media = [None, unsafe { AVMediaTypeMuxed }];
    for media in media {
        let found = unsafe {
            let types = NSArray::from_slice(&[
                AVCaptureDeviceTypeBuiltInWideAngleCamera,
                AVCaptureDeviceTypeExternal,
                AVCaptureDeviceTypeContinuityCamera,
                AVCaptureDeviceTypeDeskViewCamera,
            ]);
            AVCaptureDeviceDiscoverySession::discoverySessionWithDeviceTypes_mediaType_position(
                &types,
                media,
                AVCaptureDevicePosition::Unspecified,
            )
            .devices()
        };
        for d in found.iter() {
            let id = unsafe { d.uniqueID() }.to_string();
            // (a microphone isn't a camera)
            let video = unsafe { d.hasMediaType(video()) }
                || unsafe { AVMediaTypeMuxed }.is_some_and(|m| unsafe { d.hasMediaType(m) });
            if video && !all.iter().any(|a| unsafe { a.uniqueID() }.to_string() == id) {
                all.push(d);
            }
        }
    }
    all
}

/// The audio device a capture card or webcam has beside its video: an audio device of the same
/// name (or model). Not for a built-in camera or an iPhone's (their microphones are devices of
/// their own the person picks).
fn paired_audio(device: &AVCaptureDevice) -> Option<Retained<AVCaptureDevice>> {
    let (kind, name, model) =
        unsafe { (device.deviceType(), device.localizedName().to_string(), device.modelID().to_string()) };
    let kind: &NSString = &kind;
    if kind != unsafe { AVCaptureDeviceTypeExternal } {
        return None;
    }
    let audio = unsafe { AVMediaTypeAudio }?;
    // (the old list: the discovery session's audio types differ across macOS versions)
    #[allow(deprecated)]
    let all: Retained<NSArray<AVCaptureDevice>> =
        unsafe { msg_send![objc2::class!(AVCaptureDevice), devicesWithMediaType: audio] };
    all.iter().find(|a| unsafe {
        a.localizedName().to_string() == name || (!model.is_empty() && a.modelID().to_string() == model)
    })
}

/// Whether the camera brings its own sound: muxed, or with an audio device beside it.
pub fn has_sound(id: &str) -> bool {
    let Ok(device) = device(id) else { return false };
    unsafe { AVMediaTypeMuxed }.is_some_and(|m| unsafe { device.hasMediaType(m) }) || paired_audio(&device).is_some()
}

fn camera_of(device: &AVCaptureDevice) -> Camera {
    unsafe {
        let kind = device.deviceType();
        let kind: &NSString = &kind;
        let kind = if kind == AVCaptureDeviceTypeBuiltInWideAngleCamera {
            CameraKind::BuiltIn
        } else if kind == AVCaptureDeviceTypeContinuityCamera {
            CameraKind::Continuity
        } else if kind == AVCaptureDeviceTypeDeskViewCamera {
            CameraKind::DeskView
        } else if kind == AVCaptureDeviceTypeExternal {
            CameraKind::External
        } else {
            CameraKind::Other
        };
        Camera {
            id: device.uniqueID().to_string(),
            name: device.localizedName().to_string(),
            model: device.modelID().to_string(),
            manufacturer: device.manufacturer().to_string(),
            kind,
            muxed: AVMediaTypeMuxed.is_some_and(|m| device.hasMediaType(m)),
            in_use: device.isInUseByAnotherApplication(),
            suspended: device.isSuspended(),
        }
    }
}

pub fn cameras() -> Vec<Camera> {
    devices().iter().map(|d| camera_of(d)).collect()
}

fn device(id: &str) -> Result<Retained<AVCaptureDevice>, Error> {
    unsafe { AVCaptureDevice::deviceWithUniqueID(&NSString::from_str(id)) }
        .ok_or_else(|| Error::NotFound(format!("camera {id}")))
}

fn format_of(index: usize, format: &AVCaptureDeviceFormat) -> Format {
    unsafe {
        let description = format.formatDescription();
        let size = CMVideoFormatDescriptionGetDimensions(&description);
        let fps = format
            .videoSupportedFrameRateRanges()
            .iter()
            .map(|r| FpsRange { min: r.minFrameRate(), max: r.maxFrameRate() })
            .collect();
        Format {
            index,
            size: (size.width.max(0) as u32, size.height.max(0) as u32),
            fourcc: description.media_sub_type(),
            fps,
        }
    }
}

fn formats_of(device: &AVCaptureDevice) -> Vec<Format> {
    unsafe { device.formats() }.iter().enumerate().map(|(i, f)| format_of(i, &f)).collect()
}

pub fn formats(id: &str) -> Result<Vec<Format>, Error> {
    let device = device(id)?;
    Ok(formats_of(&device))
}

/// The frame duration for `fps` in a format: the range's own where `fps` is its fastest (so
/// 29.97 stays exact), else 1/fps.
fn frame_duration(format: &AVCaptureDeviceFormat, fps: f64) -> Option<CMTime> {
    let ranges = unsafe { format.videoSupportedFrameRateRanges() };
    let range = ranges.iter().find(|r| unsafe { fps >= r.minFrameRate() - 0.01 && fps <= r.maxFrameRate() + 0.01 })?;
    unsafe {
        if (range.maxFrameRate() - fps).abs() < 0.01 {
            return Some(range.minFrameDuration());
        }
        if (range.minFrameRate() - fps).abs() < 0.01 {
            return Some(range.maxFrameDuration());
        }
    }
    Some(CMTime { value: 1000, timescale: (fps * 1000.0).round() as i32, flags: CMTimeFlags::Valid, epoch: 0 })
}

// ------------------------------------------------------------------ the session's output

pub struct Ivars {
    sink: Mutex<Box<dyn VideoSink>>,
    clock: OnceLock<Clock>,
    alive: AtomicBool,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and Output doesn't implement Drop.
    #[unsafe(super(NSObject))]
    #[ivars = Ivars]
    struct Output;

    unsafe impl NSObjectProtocol for Output {}

    unsafe impl AVCaptureVideoDataOutputSampleBufferDelegate for Output {
        #[unsafe(method(captureOutput:didOutputSampleBuffer:fromConnection:))]
        fn did_output(&self, _output: &AVCaptureOutput, sample: &CMSampleBuffer, _connection: &AVCaptureConnection) {
            let ivars = self.ivars();
            if !ivars.alive.load(Ordering::Acquire) {
                return;
            }
            if let Some(frame) = frame_of(sample, ivars.clock.get()) {
                ivars.sink.lock().frame(frame);
            }
        }
    }
);

impl Output {
    fn new(sink: Box<dyn VideoSink>) -> Retained<Output> {
        let this = Output::alloc().set_ivars(Ivars {
            sink: Mutex::new(sink),
            clock: OnceLock::new(),
            alive: AtomicBool::new(true),
        });
        unsafe { msg_send![super(this), init] }
    }

    fn stopped(&self, reason: &str) {
        let ivars = self.ivars();
        if ivars.alive.swap(false, Ordering::AcqRel) {
            ivars.sink.lock().stopped(reason);
        }
    }
}

// ------------------------------------------------------------------ the session's sound

pub struct SoundIvars {
    sink: Mutex<Box<dyn SoundSink>>,
    clock: OnceLock<Clock>,
    alive: AtomicBool,
    /// The bytes of the last block, and it as interleaved floats (kept between blocks).
    bytes: Mutex<(Vec<u8>, Vec<f32>)>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and SoundOutput doesn't implement Drop.
    #[unsafe(super(NSObject))]
    #[ivars = SoundIvars]
    struct SoundOutput;

    unsafe impl NSObjectProtocol for SoundOutput {}

    unsafe impl AVCaptureAudioDataOutputSampleBufferDelegate for SoundOutput {
        #[unsafe(method(captureOutput:didOutputSampleBuffer:fromConnection:))]
        fn did_output(&self, _output: &AVCaptureOutput, sample: &CMSampleBuffer, _connection: &AVCaptureConnection) {
            let ivars = self.ivars();
            if !ivars.alive.load(Ordering::Acquire) {
                return;
            }
            let mut held = ivars.bytes.lock();
            let (bytes, floats) = &mut *held;
            let Some((channels, rate)) = sound_of(sample, bytes, floats) else { return };
            let host_ns =
                host_ns(unsafe { sample.presentation_time_stamp() }, ivars.clock.get()).unwrap_or_else(now_ns);
            ivars.sink.lock().sound(&Sound { samples: floats, channels, rate, host_ns });
        }
    }
);

impl SoundOutput {
    fn new(sink: Box<dyn SoundSink>) -> Retained<SoundOutput> {
        let this = SoundOutput::alloc().set_ivars(SoundIvars {
            sink: Mutex::new(sink),
            clock: OnceLock::new(),
            alive: AtomicBool::new(true),
            bytes: Mutex::new((Vec::new(), Vec::new())),
        });
        unsafe { msg_send![super(this), init] }
    }

    fn stopped(&self, reason: &str) {
        let ivars = self.ivars();
        if ivars.alive.swap(false, Ordering::AcqRel) {
            ivars.sink.lock().stopped(reason);
        }
    }
}

/// A block of sound as interleaved floats in `floats` (its bytes copied through `bytes`), and its
/// channels and rate; `None` for a format that isn't linear PCM of 16, 24-in-32 or 32 bits, or
/// 32-bit float.
fn sound_of(sample: &CMSampleBuffer, bytes: &mut Vec<u8>, floats: &mut Vec<f32>) -> Option<(u32, u32)> {
    let description = unsafe { sample.format_description() }?;
    let asbd = unsafe { CMAudioFormatDescriptionGetStreamBasicDescription(&description).as_ref() }?;
    if asbd.mFormatID != kAudioFormatLinearPCM || asbd.mFormatFlags & kAudioFormatFlagIsBigEndian != 0 {
        return None;
    }
    let channels = asbd.mChannelsPerFrame as usize;
    let frames = unsafe { sample.num_samples() }.max(0) as usize;
    let width = (asbd.mBitsPerChannel as usize).div_ceil(8);
    let float = asbd.mFormatFlags & kAudioFormatFlagIsFloat != 0;
    if channels == 0 || frames == 0 || !matches!((float, width), (true, 4) | (false, 2) | (false, 4)) {
        return None;
    }
    let data = unsafe { sample.data_buffer() }?;
    let length = unsafe { data.data_length() };
    if length < frames * channels * width {
        return None;
    }
    bytes.resize(length, 0);
    let copied = unsafe { data.copy_data_bytes(0, length, NonNull::new(bytes.as_mut_ptr())?.cast()) };
    if copied != 0 {
        return None;
    }
    let planar = asbd.mFormatFlags & kAudioFormatFlagIsNonInterleaved != 0;
    let read = |i: usize| -> f32 {
        let b = &bytes[i * width..i * width + width];
        match (float, width) {
            (true, _) => f32::from_ne_bytes([b[0], b[1], b[2], b[3]]),
            (false, 2) => i16::from_ne_bytes([b[0], b[1]]) as f32 / 32768.0,
            _ => i32::from_ne_bytes([b[0], b[1], b[2], b[3]]) as f32 / 2_147_483_648.0,
        }
    };
    floats.clear();
    floats.reserve(frames * channels);
    for f in 0..frames {
        for c in 0..channels {
            floats.push(read(if planar { c * frames + f } else { f * channels + c }));
        }
    }
    Some((channels as u32, asbd.mSampleRate.round() as u32))
}

/// A notification observer, removed when dropped.
struct Observer(Retained<ProtocolObject<dyn NSObjectProtocol>>);

impl Observer {
    fn add(name: &NSString, object: Option<&AnyObject>, f: impl Fn(&NSNotification) + 'static) -> Observer {
        let block = RcBlock::new(move |n: NonNull<NSNotification>| f(unsafe { n.as_ref() }));
        Observer(unsafe {
            NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
                Some(name),
                object,
                None,
                &block,
            )
        })
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        unsafe { NSNotificationCenter::defaultCenter().removeObserver(self.0.as_ref()) };
    }
}

// ------------------------------------------------------------------ sessions

pub struct Session {
    session: Retained<AVCaptureSession>,
    output: Retained<Output>,
    /// The device's sound, when asked for and it has some.
    sound: Option<(Retained<SoundOutput>, Retained<AVCaptureAudioDataOutput>, DispatchRetained<DispatchQueue>)>,
    _video: Retained<AVCaptureVideoDataOutput>,
    _queue: DispatchRetained<DispatchQueue>,
    _observers: Vec<Observer>,
    format: Format,
    fps: f64,
}

// AVFoundation's sessions may be started and stopped from any thread; the output's state is
// behind a lock and atomics, and the observers only hold the output.
unsafe impl Send for Session {}
unsafe impl Sync for Session {}

/// What the video output is asked to make: `fourcc` pixels in IOSurfaces Metal can use.
fn video_settings(fourcc: u32) -> Retained<NSDictionary<NSString, AnyObject>> {
    unsafe {
        let format: &NSString = &*(kCVPixelBufferPixelFormatTypeKey as *const _ as *const NSString);
        let iosurface: &NSString = &*(kCVPixelBufferIOSurfacePropertiesKey as *const _ as *const NSString);
        let metal: &NSString = &*(kCVPixelBufferMetalCompatibilityKey as *const _ as *const NSString);
        let empty = NSDictionary::<NSString, AnyObject>::new();
        let number = NSNumber::new_u32(fourcc);
        let yes = NSNumber::new_bool(true);
        let values: [&AnyObject; 3] = [&number, &empty, &yes];
        NSDictionary::from_slices(&[format, iosurface, metal], &values)
    }
}

impl Session {
    pub fn start(id: &str, config: &Config, sink: Box<dyn VideoSink>) -> Result<Session, Error> {
        Session::start_with_sound(id, config, sink, None)
    }

    /// [`Session::start`], with the device's own sound into `sound` when it has some: a muxed
    /// device's from the same input, else the audio device beside it as a second input.
    pub fn start_with_sound(
        id: &str,
        config: &Config,
        sink: Box<dyn VideoSink>,
        sound: Option<Box<dyn SoundSink>>,
    ) -> Result<Session, Error> {
        let device = device(id)?;
        let all = formats_of(&device);
        let chosen = choose(&all, config).ok_or_else(|| Error::Failed(format!("camera {id} lists no formats")))?;
        let format = all[chosen].clone();
        let av_format = unsafe { device.formats() }.objectAtIndex(format.index);
        let fps = config.fps.filter(|&f| format.runs_at(f)).unwrap_or_else(|| format.max_fps());

        ask_access()?;
        let input = unsafe { AVCaptureDeviceInput::initWithDevice_error(AVCaptureDeviceInput::alloc(), &device) }
            .map_err(|e| {
                let text = error_text(&e);
                if access() == Access::Allowed {
                    Error::Failed(format!("opening camera {id}: {text}"))
                } else {
                    Error::Permission(text)
                }
            })?;

        let session = unsafe { AVCaptureSession::new() };
        let output = Output::new(sink);
        let video = unsafe { AVCaptureVideoDataOutput::new() };
        let queue = DispatchQueue::new("app.lightair.capture.camera", None);
        unsafe {
            video.setAlwaysDiscardsLateVideoFrames(true);
            video.setVideoSettings(Some(&video_settings(config.pixel_format.fourcc())));
            video.setSampleBufferDelegate_queue(Some(ProtocolObject::from_ref(&*output)), Some(&queue));

            session.beginConfiguration();
            if !session.canAddInput(&input) {
                session.commitConfiguration();
                return Err(Error::Failed(format!("camera {id} can't be added to a session")));
            }
            session.addInput(&input);
            if !session.canAddOutput(&video) {
                session.commitConfiguration();
                return Err(Error::Failed("the video output can't be added".into()));
            }
            session.addOutput(&video);
        }

        // the sound: from the muxed input itself, or the audio device beside the card's video
        // (added as an input of its own); a sound that can't be added leaves the pictures be
        let muxed = unsafe { AVMediaTypeMuxed }.is_some_and(|m| unsafe { device.hasMediaType(m) });
        let sound = sound.and_then(|sink| {
            if !muxed {
                let paired = paired_audio(&device)?;
                let input =
                    unsafe { AVCaptureDeviceInput::initWithDevice_error(AVCaptureDeviceInput::alloc(), &paired) }
                        .ok()?;
                if !unsafe { session.canAddInput(&input) } {
                    tracing::info!(camera = id, "its sound device can't join the session: no sound");
                    return None;
                }
                unsafe { session.addInput(&input) };
            }
            let output = SoundOutput::new(sink);
            let audio = unsafe { AVCaptureAudioDataOutput::new() };
            let queue = DispatchQueue::new("app.lightair.capture.camera-sound", None);
            unsafe {
                audio.setSampleBufferDelegate_queue(Some(ProtocolObject::from_ref(&*output)), Some(&queue));
                if !session.canAddOutput(&audio) {
                    tracing::info!(camera = id, "its sound output can't be added: no sound");
                    return None;
                }
                session.addOutput(&audio);
            }
            Some((output, audio, queue))
        });

        // the format and frame rate are set with the device locked, and it's kept locked until
        // the session runs, so starting doesn't put the session's own choice back
        let locked = unsafe { device.lockForConfiguration() }.is_ok();
        unsafe {
            if locked {
                device.setActiveFormat(&av_format);
                if let Some(duration) = frame_duration(&av_format, fps) {
                    device.setActiveVideoMinFrameDuration(duration);
                    device.setActiveVideoMaxFrameDuration(duration);
                }
            } else {
                tracing::warn!(camera = id, "couldn't lock the camera: its own format is used");
            }
            session.commitConfiguration();
        }

        let mut observers = Vec::new();
        {
            let out = output.clone();
            observers.push(Observer::add(
                unsafe { AVCaptureSessionRuntimeErrorNotification },
                Some(&session),
                move |n| {
                    let reason = n
                        .userInfo()
                        .and_then(|info| info.objectForKey(unsafe { AVCaptureSessionErrorKey }))
                        .and_then(|e| e.downcast::<NSError>().ok())
                        .map(|e| error_text(&e))
                        .unwrap_or_else(|| "the camera stopped".into());
                    out.stopped(&reason);
                },
            ));
            let out = output.clone();
            let heard = sound.as_ref().map(|(s, _, _)| s.clone());
            observers.push(Observer::add(
                unsafe { AVCaptureDeviceWasDisconnectedNotification },
                Some(&device),
                move |_| {
                    out.stopped("the camera was disconnected");
                    if let Some(heard) = &heard {
                        heard.stopped("the camera was disconnected");
                    }
                },
            ));
        }

        unsafe {
            if let Some(clock) = session.synchronizationClock() {
                if let Some((heard, _, _)) = &sound {
                    let _ = heard.ivars().clock.set(Clock(clock.clone()));
                }
                let _ = output.ivars().clock.set(Clock(clock));
            }
            session.startRunning();
            if locked {
                device.unlockForConfiguration();
            }
            if !session.isRunning() {
                output.ivars().alive.store(false, Ordering::Release);
                if let Some((heard, _, _)) = &sound {
                    heard.ivars().alive.store(false, Ordering::Release);
                }
                return Err(Error::Failed(format!("camera {id} didn't start")));
            }
        }
        Ok(Session { session, output, sound, _video: video, _queue: queue, _observers: observers, format, fps })
    }

    pub fn format(&self) -> &Format {
        &self.format
    }

    pub fn fps(&self) -> f64 {
        self.fps
    }

    pub fn has_sound(&self) -> bool {
        self.sound.is_some()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.output.ivars().alive.store(false, Ordering::Release);
        if let Some((heard, _, _)) = &self.sound {
            heard.ivars().alive.store(false, Ordering::Release);
        }
        // (blocks until the camera has stopped, so it can be opened again straight away)
        unsafe { self.session.stopRunning() };
    }
}

// ------------------------------------------------------------------ devices coming and going

pub struct Watch {
    _observers: [Observer; 2],
}

// The observers are only removed (from any thread) when the watch is dropped.
unsafe impl Send for Watch {}
unsafe impl Sync for Watch {}

fn event_device(n: &NSNotification) -> Option<(String, String)> {
    let device = n.object()?.downcast::<AVCaptureDevice>().ok()?;
    let has_video = unsafe { device.hasMediaType(video()) }
        || unsafe { AVMediaTypeMuxed }.is_some_and(|m| unsafe { device.hasMediaType(m) });
    has_video.then(|| unsafe { (device.uniqueID().to_string(), device.localizedName().to_string()) })
}

impl Watch {
    pub fn new(f: Box<dyn Fn(DeviceEvent) + Send + Sync>) -> Watch {
        let f = std::sync::Arc::new(f);
        let on_connect = f.clone();
        let connected = Observer::add(unsafe { AVCaptureDeviceWasConnectedNotification }, None, move |n| {
            if let Some((id, name)) = event_device(n) {
                on_connect(DeviceEvent::Connected { id, name });
            }
        });
        let disconnected = Observer::add(unsafe { AVCaptureDeviceWasDisconnectedNotification }, None, move |n| {
            if let Some((id, name)) = event_device(n) {
                f(DeviceEvent::Disconnected { id, name });
            }
        });
        Watch { _observers: [connected, disconnected] }
    }
}

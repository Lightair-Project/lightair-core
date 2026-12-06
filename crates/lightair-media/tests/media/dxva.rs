//! The bitstream side of GPU decoding, which runs on any computer: a [`dxva::Codec`] reads the
//! packets of real streams (made in the tests by VideoToolbox, libvpx and SVT-AV1) and tells the
//! GPU what to do. A fake surface pool plays the GPU and holds the codec to what the GPU relies
//! on: each picture shown exactly once, at its packet's time, in presentation order; no surface
//! written while its picture waits to be shown or is still a reference; every reference a
//! picture names holds the picture it should (the same picture order count, the same slot
//! contents); and after a seek or a lost packet the same holds from there on.

use std::mem::size_of;

use lightair_media::Packet;
use lightair_media::decode::dxva::structs::{PicParamsAv1, PicParamsH264, PicParamsHevc, PicParamsVp9};
use lightair_media::decode::dxva::{self, BufferKind, Codec, Step};

use crate::clips::{self, Clip, Spec};

#[derive(Clone, Copy, PartialEq, Debug)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
enum Kind {
    H264,
    Hevc,
    Vp9,
    Av1,
}

struct Pic {
    decode: usize,
    epoch: u32,
    shown: bool,
    /// Decoded in a packet that showed nothing of its own (a hidden reference frame).
    hidden: bool,
    poc: [i32; 2],
}

/// Plays the GPU: surfaces, what is in them, what has been shown.
struct Gpu {
    kind: Kind,
    count: usize,
    epoch: u32,
    pics: Vec<Option<Pic>>,
    /// How many times each surface has been written.
    writes: Vec<u64>,
    /// VP9 and AV1: the surface each reference slot named at the last picture, and its write count.
    slots: [Option<(u8, u64)>; 8],
    decodes: usize,
    /// The packet time of each picture decoded, by decode number.
    decode_pts: Vec<i64>,
    shown: Vec<i64>,
    last_shown: Option<i64>,
    /// Pictures whose parameters ask the GPU for film grain.
    grain_pictures: usize,
    hidden_frames: usize,
    show_existing: usize,
}

fn read<T: Copy>(bytes: &[u8]) -> T {
    assert!(bytes.len() >= size_of::<T>(), "a parameter buffer of {} bytes", bytes.len());
    // SAFETY: a plain-integer `repr(C, packed)` structure, at least as long as the buffer holds
    unsafe { std::ptr::read_unaligned(bytes.as_ptr().cast::<T>()) }
}

impl Gpu {
    fn new(kind: Kind) -> Gpu {
        Gpu {
            kind,
            count: 0,
            epoch: 0,
            pics: Vec::new(),
            writes: Vec::new(),
            slots: [None; 8],
            decodes: 0,
            decode_pts: Vec::new(),
            shown: Vec::new(),
            last_shown: None,
            grain_pictures: 0,
            hidden_frames: 0,
            show_existing: 0,
        }
    }

    fn configure(&mut self, surfaces: u32) {
        assert!(
            self.pics.iter().flatten().all(|p| p.epoch != self.epoch || p.shown || p.hidden),
            "a picture was still waiting to be shown when the decoder was made again"
        );
        self.count = surfaces as usize;
        self.pics = (0..self.count).map(|_| None).collect();
        self.writes = vec![0; self.count];
        self.slots = [None; 8];
    }

    /// A seek: what was held is gone, and nothing before it may be shown.
    fn reset(&mut self) {
        self.epoch += 1;
        self.slots = [None; 8];
        self.last_shown = None;
    }

    fn live(&self, surface: u8) -> &Pic {
        let s = (surface & 0x7f) as usize;
        let pic = self.pics.get(s).and_then(|p| p.as_ref());
        let pic = pic.unwrap_or_else(|| panic!("surface {s} is named but holds nothing"));
        assert_eq!(pic.epoch, self.epoch, "surface {s} holds a picture from before the seek");
        pic
    }

    fn check_slots(&mut self, map: &[u8], what: &str) {
        for (i, &e) in map.iter().enumerate() {
            if e == 0xff {
                // a key frame empties the slots; whatever they named is free
                self.slots[i] = None;
                continue;
            }
            let s = e & 0x7f;
            let _ = self.live(s);
            let writes = self.writes[s as usize];
            match self.slots[i] {
                Some((was, w)) if was == s => {
                    assert_eq!(
                        w, writes,
                        "{what}: slot {i} still names surface {s}, which was written since it was filled"
                    )
                }
                _ => self.slots[i] = Some((s, writes)),
            }
        }
    }

    fn apply(&mut self, steps: Vec<Step>, packet: &Packet) {
        let decodes_before = self.decodes;
        let mut shown_here = false;
        for step in steps {
            match step {
                Step::Configure(f) => self.configure(f.surfaces),
                Step::Decode(job) => {
                    let s = job.surface as usize;
                    assert!(s < self.count, "decoding into surface {s} of {}", self.count);
                    let (_, params) =
                        job.buffers.iter().find(|(k, _)| *k == BufferKind::PictureParameters).expect("parameters");
                    let poc = self.read_params(params, job.surface);
                    if let Some(old) = &self.pics[s]
                        && old.epoch == self.epoch
                        && !old.shown
                        && !old.hidden
                        && matches!(self.kind, Kind::H264 | Kind::Hevc)
                    {
                        panic!("surface {s} written while its picture (decode {}) waits to be shown", old.decode);
                    }
                    self.pics[s] =
                        Some(Pic { decode: self.decodes, epoch: self.epoch, shown: false, hidden: false, poc });
                    self.writes[s] += 1;
                    self.decode_pts.push(packet.pts);
                    self.decodes += 1;
                }
                Step::Show(shown) => {
                    let s = shown.surface as usize;
                    let epoch = self.epoch;
                    let pic = self.pics.get_mut(s).and_then(|p| p.as_mut()).expect("a shown surface holds a picture");
                    assert_eq!(pic.epoch, epoch, "shown a picture from before the seek");
                    assert!(!pic.shown, "surface {s} (decode {}) shown twice", pic.decode);
                    pic.shown = true;
                    if pic.decode >= decodes_before {
                        assert_eq!(shown.pts, packet.pts, "a picture decoded from this packet is shown at its time");
                    } else if matches!(self.kind, Kind::Vp9 | Kind::Av1) {
                        assert!(pic.hidden, "a show-existing shows a picture that was held back");
                        self.show_existing += 1;
                    }
                    if matches!(self.kind, Kind::H264 | Kind::Hevc) {
                        assert_eq!(
                            shown.pts, self.decode_pts[pic.decode],
                            "the picture is shown at the time of its packet"
                        );
                    }
                    if let Some(last) = self.last_shown {
                        assert!(
                            shown.pts > last,
                            "pictures are shown in presentation order: {last} then {}",
                            shown.pts
                        );
                    }
                    self.last_shown = Some(shown.pts);
                    self.shown.push(shown.pts);
                    shown_here = true;
                }
            }
        }
        // VP9 and AV1: what this packet decoded and did not show is held back for later
        if matches!(self.kind, Kind::Vp9 | Kind::Av1) {
            let n = self.decodes - decodes_before;
            if n > 0 {
                let epoch = self.epoch;
                let upto = if shown_here { n - 1 } else { n };
                self.hidden_frames += upto;
                for s in 0..self.count {
                    if let Some(p) = self.pics[s].as_mut()
                        && p.epoch == epoch
                        && p.decode >= decodes_before
                        && p.decode < decodes_before + upto
                        && !p.shown
                    {
                        p.hidden = true;
                    }
                }
            }
        }
    }

    /// Checks a picture's parameters against the surfaces; gives its picture order count.
    fn read_params(&mut self, params: &[u8], surface: u8) -> [i32; 2] {
        match self.kind {
            Kind::H264 => {
                let p: PicParamsH264 = read(params);
                let (curr, list, pocs, own) =
                    (p.curr_pic, p.ref_frame_list, p.field_order_cnt_list, p.curr_field_order_cnt);
                assert_eq!(curr & 0x7f, surface, "the picture parameters name the surface decoded into");
                for (i, &e) in list.iter().enumerate().filter(|(_, e)| **e != 0xff) {
                    assert_ne!(e & 0x7f, surface, "a picture references the surface it is decoded into");
                    assert_eq!(
                        self.live(e).poc,
                        pocs[i],
                        "reference {i} holds the picture it should (picture order count)"
                    );
                }
                own
            }
            Kind::Hevc => {
                let p: PicParamsHevc = read(params);
                let (curr, list, pocs, own) =
                    (p.curr_pic, p.ref_pic_list, p.pic_order_cnt_val_list, p.curr_pic_order_cnt_val);
                assert_eq!(curr & 0x7f, surface);
                for (i, &e) in list.iter().enumerate().filter(|(_, e)| **e != 0xff) {
                    assert_ne!(e & 0x7f, surface);
                    assert_eq!(
                        self.live(e).poc[0],
                        pocs[i],
                        "reference {i} holds the picture it should (picture order count)"
                    );
                }
                [own, own]
            }
            Kind::Vp9 => {
                let p: PicParamsVp9 = read(params);
                let (curr, map) = (p.curr_pic, p.ref_frame_map);
                assert_eq!(curr & 0x7f, surface);
                assert!(
                    map.iter().all(|&e| e == 0xff || e & 0x7f != surface),
                    "the surface decoded into is in a reference slot"
                );
                self.check_slots(&map, "VP9");
                [0, 0]
            }
            Kind::Av1 => {
                let p: PicParamsAv1 = read(params);
                let (curr, map) = (p.curr_pic_texture_index, p.ref_frame_map_texture_index);
                let (flags, y_points) = (p.fg_control_flags, p.fg_num_y_points);
                if flags & 1 != 0 && y_points > 0 {
                    self.grain_pictures += 1;
                }
                assert_eq!(curr, surface);
                assert!(
                    map.iter().all(|&e| e == 0xff || e & 0x7f != surface),
                    "the surface decoded into is in a reference slot"
                );
                self.check_slots(&map, "AV1");
                [0, 0]
            }
        }
    }
}

/// Feeds the packets to a codec and the steps to the fake GPU. Returns the GPU.
fn drive(clip: &Clip, kind: Kind, packets: &[&Packet]) -> Gpu {
    let mut codec = dxva::codec(&clip.track).expect("a DXVA codec");
    let mut gpu = Gpu::new(kind);
    if let Some(f) = codec.initial_format() {
        gpu.configure(f.surfaces);
    }
    feed(&mut *codec, &mut gpu, packets);
    finish(&mut *codec, &mut gpu);
    gpu
}

fn feed(codec: &mut dyn Codec, gpu: &mut Gpu, packets: &[&Packet]) {
    for p in packets {
        let mut steps = Vec::new();
        codec.send(p, &mut steps).expect("the packet is taken");
        gpu.apply(steps, p);
    }
}

fn finish(codec: &mut dyn Codec, gpu: &mut Gpu) {
    let mut steps = Vec::new();
    codec.flush(&mut steps);
    let end =
        Packet { track: 0, pts: i64::MAX, dts: 0, duration: 0, keyframe: false, data: Default::default(), alpha: None };
    gpu.apply(steps, &end);
}

fn times(packets: &[&Packet]) -> Vec<i64> {
    let mut t: Vec<i64> = packets.iter().map(|p| p.pts).collect();
    t.sort();
    t
}

fn all(clip: &Clip) -> Vec<&Packet> {
    clip.packets.iter().collect()
}

/// The index of the first sync sample at or after `from`.
fn key_from(clip: &Clip, from: usize) -> usize {
    clip.packets.iter().enumerate().skip(from).find(|(_, p)| p.keyframe).map(|(i, _)| i).expect("a key frame")
}

#[cfg(target_os = "macos")]
mod apple_streams {
    use lightair_encode::encoder::VideoSettings;
    use lightair_encode::{Container, VideoCodec};

    use super::*;
    use crate::vt::{self, grey_bgra};

    /// A clip with B-frame pyramids (decoded out of the order they are shown in) and a key frame
    /// about every 13 pictures.
    pub fn pyramid(codec: VideoCodec, frames: usize) -> Option<Clip> {
        let mut s = VideoSettings::recording(codec, 192, 108, 30, 4000);
        s.keyframe_interval_s = 15.0 / 30.0;
        s.realtime = false;
        let packets = vt::encode(s, frames, |i, planes| grey_bgra(i, planes, 192))?;
        let dir = tempfile::tempdir().unwrap();
        Some(vt::file(dir.path(), "p.mp4", Container::Mp4, &packets))
    }

    pub const CODECS: [(&str, Kind, VideoCodec); 2] =
        [("H.264", Kind::H264, VideoCodec::H264), ("HEVC", Kind::Hevc, VideoCodec::Hevc { main10: false })];

    #[test]
    fn h264_and_hevc_pyramids_show_every_picture_once_in_order_and_keep_their_references_intact() {
        for (name, kind, codec) in CODECS {
            let Some(clip) = pyramid(codec, 45) else {
                eprintln!("no {name} encoder here; skipping");
                continue;
            };
            assert!(clip.packets.iter().any(|p| p.dts != p.pts), "{name}: the stream reorders pictures");
            let packets = all(&clip);
            let gpu = drive(&clip, kind, &packets);
            assert_eq!(gpu.shown, times(&packets), "{name}: every picture shown once, in presentation order");
            assert_eq!(gpu.decodes, packets.len(), "{name}: one decode per packet");
        }
    }

    #[test]
    fn after_a_seek_to_a_later_key_frame_only_what_follows_it_is_shown_and_its_references_hold() {
        for (name, kind, codec) in CODECS {
            let Some(clip) = pyramid(codec, 45) else { continue };
            let key = key_from(&clip, 20);
            let mut codec = dxva::codec(&clip.track).unwrap();
            let mut gpu = Gpu::new(kind);
            if let Some(f) = codec.initial_format() {
                gpu.configure(f.surfaces);
            }
            // stop in the middle of a pyramid, so pictures are held back when the seek comes
            let before: Vec<&Packet> = clip.packets[..key - 3].iter().collect();
            feed(&mut *codec, &mut gpu, &before);
            codec.reset();
            gpu.reset();
            let after: Vec<&Packet> = clip.packets[key..].iter().collect();
            let already = gpu.shown.len();
            feed(&mut *codec, &mut gpu, &after);
            finish(&mut *codec, &mut gpu);
            assert_eq!(
                &gpu.shown[already..],
                &times(&after)[..],
                "{name}: every picture from the key frame on, once, in order"
            );
            assert!(
                gpu.shown[already..]
                    .iter()
                    .all(|&t| t >= clip.packets[key].pts.min(after.iter().map(|p| p.pts).min().unwrap()))
            );
        }
    }

    #[test]
    fn a_lost_picture_nothing_refers_to_leaves_the_rest_shown_in_order_with_references_intact() {
        let Some(clip) = pyramid(VideoCodec::H264, 45) else { return };
        // a B picture with nal_ref_idc 0: no later picture predicts from it
        let lost = clip
            .packets
            .iter()
            .enumerate()
            .skip(5)
            .find(|(_, p)| !p.keyframe && p.data.get(4).is_some_and(|b| b & 0x1f == 1 && b >> 5 & 3 == 0))
            .map(|(i, _)| i)
            .expect("a non-reference picture");
        let kept: Vec<&Packet> = clip.packets.iter().enumerate().filter(|(i, _)| *i != lost).map(|(_, p)| p).collect();
        let gpu = drive(&clip, Kind::H264, &kept);
        assert_eq!(gpu.shown, times(&kept), "every picture but the lost one is shown, in order");
    }
}

fn libvpx_clip(frames: usize) -> Option<Clip> {
    let dir = tempfile::tempdir().unwrap();
    let spec = Spec { w: 128, h: 96, ..Spec::new(frames, 100) };
    clips::vp9(dir.path(), "x.mp4", &spec)
}

#[test]
fn vp9_frames_are_shown_once_in_order_with_their_reference_slots_kept() {
    let Some(clip) = libvpx_clip(30) else { return };
    let packets = all(&clip);
    let gpu = drive(&clip, Kind::Vp9, &packets);
    assert_eq!(gpu.shown, times(&packets), "every packet's frame shown once, in order");
}

#[test]
fn av1_frames_are_shown_once_in_order_including_frames_shown_again_from_a_hidden_one() {
    let dir = tempfile::tempdir().unwrap();
    let Some(clip) = clips::av1(dir.path(), "x.mp4", &Spec::new(30, 100)) else { return };
    let packets = all(&clip);
    let gpu = drive(&clip, Kind::Av1, &packets);
    assert_eq!(gpu.shown, times(&packets), "every temporal unit's frame shown once, in order");
    assert!(
        gpu.show_existing > 0,
        "the stream has show-existing frames, which is what this checks ({} hidden)",
        gpu.hidden_frames
    );
}

#[test]
fn av1_film_grain_is_asked_of_the_gpu_in_the_picture_parameters() {
    let dir = tempfile::tempdir().unwrap();
    let spec = Spec { film_grain: 50, noise: 14, ..Spec::new(10, 100) };
    let Some(clip) = clips::av1(dir.path(), "g.mp4", &spec) else { return };
    let packets = all(&clip);
    let gpu = drive(&clip, Kind::Av1, &packets);
    assert_eq!(gpu.shown, times(&packets));
    assert!(gpu.grain_pictures > 0, "pictures of a stream with grain ask for it (scaling points, seed)");
}

#[test]
fn vp9_and_av1_after_a_seek_show_only_what_follows_the_key_frame() {
    let dir = tempfile::tempdir().unwrap();
    let mut cases: Vec<(Kind, Clip)> = Vec::new();
    if let Some(c) = clips::vp9(dir.path(), "s.mp4", &Spec::new(16, 5)) {
        cases.push((Kind::Vp9, c));
    }
    if let Some(c) = clips::av1(dir.path(), "s2.mp4", &Spec::new(16, 5)) {
        cases.push((Kind::Av1, c));
    }
    for (kind, clip) in cases {
        let key = key_from(&clip, 5);
        let mut codec = dxva::codec(&clip.track).unwrap();
        let mut gpu = Gpu::new(kind);
        if let Some(f) = codec.initial_format() {
            gpu.configure(f.surfaces);
        }
        let before: Vec<&Packet> = clip.packets[..key - 1].iter().collect();
        feed(&mut *codec, &mut gpu, &before);
        codec.reset();
        gpu.reset();
        let after: Vec<&Packet> = clip.packets[key..].iter().collect();
        let already = gpu.shown.len();
        feed(&mut *codec, &mut gpu, &after);
        finish(&mut *codec, &mut gpu);
        assert_eq!(&gpu.shown[already..], &times(&after)[..], "{kind:?}: from the key frame on, once each, in order");
    }
}

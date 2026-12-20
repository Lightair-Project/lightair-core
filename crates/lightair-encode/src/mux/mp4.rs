//! MP4 and MOV, written as fragments while recording and finished as a progressive file.
//!
//! The file while recording: `ftyp`, `moov` (the tracks, no samples, `mvex`), then a `moof` and
//! an `mdat` per fragment. A reader of fragmented files plays it up to the last whole
//! fragment. Finishing appends the chapter samples and a complete `moov` (sample tables
//! pointing into the fragments' `mdat`s), then renames the first `moov` and every `moof` to
//! `free`: what remains is an ordinary MP4 or MOV. With `fast_start` the file starts with room
//! for the index (a `free` box after the first `moov`): a long file's `moov` is written there,
//! before its media, nothing copied; a short one (or one whose index outgrew the room) is copied
//! once more as `ftyp`, `moov`, one `mdat` (the chunk offsets moved to match).
//!
//! Sound tracks carry their priming in an edit list (and `iTunSMPB`, in MP4 and M4A; AAC its
//! one-frame pre-roll as a `roll` sample group); PCM is
//! stored as one sample per frame, as QuickTime's and ISO's PCM entries have it; subtitles are
//! `tx3g` text samples with empty ones in the gaps.

use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use super::bytes::{Put, bx, fbx, packed_language, ticks, unity_matrix};
use super::{Container, Marker, RecorderOptions, Sample, TrackSpec, Writer};
use crate::Error;
use crate::audio_config;
use crate::format::{AudioCodec, AudioFormat, Color, Pcm, TrackFormat, VideoCodec, VideoFormat};

const MOVIE_TIMESCALE: u32 = 1000;
const VIDEO_TIMESCALE: u32 = 90_000;
/// Subtitle tracks count milliseconds.
const SUBTITLE_TIMESCALE: u32 = 1000;
/// The room kept before the media for a fast-start file's index: about twenty minutes of 60 fps
/// video with its sound.
const INDEX_ROOM: u64 = 1 << 20;
/// A fast-start file with less media than this many times [`INDEX_ROOM`] is copied instead (the
/// copy is quick, and the room would be more than a hundredth of the file).
const ROOM_SHARE: u64 = 100;
/// Maps a chunk's offset in the file as written to its place in the file as finished.
type Remap<'a> = &'a dyn Fn(u64) -> u64;
/// Sample flags: a sync sample, and one that depends on others.
const SYNC: u32 = 0x0200_0000;
const NON_SYNC: u32 = 0x0101_0000;

struct Pending {
    data: Vec<u8>,
    /// Decode time and composition offset, in the track's timescale.
    d: i64,
    c: i32,
    sync: bool,
    /// How long the sample lasts when nothing follows it, or (PCM) always.
    natural: i64,
}

struct Entry {
    size: u32,
    duration: u32,
    c: i32,
    sync: bool,
}

struct Track {
    spec: TrackSpec,
    id: u32,
    timescale: u32,
    /// A sample's nominal length, for the last one.
    nominal: i64,
    /// Sound: frames the decoder skips at the start.
    priming: i64,
    is_video: bool,
    is_subtitle: bool,
    /// PCM: bytes of one frame (all channels); 0 for the other tracks.
    pcm_block: u32,
    /// PCM in QuickTime's big-endian sample entries: the width to turn each sample around.
    pcm_swap: Option<usize>,
    /// Sound: the frames the encoder was given, when fewer than the packets hold.
    valid_frames: Option<i64>,
    /// Subtitles: where the last cue ended.
    cue_end: Option<i64>,
    /// The first packet's (presentation, decode) times.
    first: Option<(i64, i64)>,
    last_d: Option<i64>,
    pending: Option<Pending>,
    // the fragment being gathered
    frag: Vec<Entry>,
    frag_data: Vec<u8>,
    frag_base: Option<i64>,
    // the index the finished file gets
    stts: Vec<(u32, u32)>,
    ctts: Vec<(u32, i32)>,
    sizes: Vec<u32>,
    sync_samples: Vec<u32>,
    chunks: Vec<(u64, u32)>,
    all_sync: bool,
    any_offset: bool,
    first_d: Option<i64>,
    end_d: i64,
}

impl Track {
    /// Ticks of the media the track shows: all of it after the priming, or the sound's own
    /// length when the encoder's input ended inside the last packet.
    fn shown_ticks(&self, media: i64) -> i64 {
        let after_priming = (media - self.priming).max(0);
        match self.valid_frames {
            Some(v) => v.clamp(0, after_priming),
            None => after_priming,
        }
    }

    fn new(spec: &TrackSpec, id: u32, mov: bool) -> Track {
        let (timescale, nominal, priming, is_video) = match &spec.format {
            TrackFormat::Video(v) => (VIDEO_TIMESCALE, ticks(v.frame_ns(), VIDEO_TIMESCALE).max(1), 0, true),
            TrackFormat::Audio(a) => {
                (a.sample_rate.max(1), a.frames_per_packet() as i64, a.priming_frames as i64, false)
            }
            TrackFormat::Subtitle(_) => (SUBTITLE_TIMESCALE, 2000, 0, false),
        };
        let (pcm_block, pcm_swap) = match &spec.format {
            TrackFormat::Audio(a) => match a.codec {
                // QuickTime's `sowt` is little-endian; its 24- and 32-bit entries are big-endian
                AudioCodec::Pcm(Pcm::S16) => (a.pcm_frame_bytes(), None),
                AudioCodec::Pcm(p) => (a.pcm_frame_bytes(), mov.then_some(p.bytes() as usize)),
                _ => (0, None),
            },
            _ => (0, None),
        };
        Track {
            spec: spec.clone(),
            id,
            timescale,
            nominal,
            priming,
            is_video,
            is_subtitle: matches!(spec.format, TrackFormat::Subtitle(_)),
            pcm_block,
            pcm_swap,
            valid_frames: None,
            cue_end: None,
            first: None,
            last_d: None,
            pending: None,
            frag: Vec::new(),
            frag_data: Vec::new(),
            frag_base: None,
            stts: Vec::new(),
            ctts: Vec::new(),
            sizes: Vec::new(),
            sync_samples: Vec::new(),
            chunks: Vec::new(),
            all_sync: true,
            any_offset: false,
            first_d: None,
            end_d: 0,
        }
    }

    /// The pending sample into the fragment and the index: it lasts until `next_d` (the next
    /// sample's decode time), or its natural length when nothing follows (PCM: always).
    fn commit(&mut self, next_d: Option<i64>) {
        let Some(p) = self.pending.take() else { return };
        let duration = match next_d {
            Some(n) if self.pcm_block == 0 => n - p.d,
            _ => p.natural,
        };
        let duration = duration.clamp(1, u32::MAX as i64) as u32;
        let size = p.data.len() as u32;
        self.frag_base.get_or_insert(p.d);
        self.frag.push(Entry { size, duration, c: p.c, sync: p.sync });
        self.frag_data.extend_from_slice(&p.data);
        match self.stts.last_mut() {
            Some((n, d)) if *d == duration => *n += 1,
            _ => self.stts.push((1, duration)),
        }
        match self.ctts.last_mut() {
            Some((n, c)) if *c == p.c => *n += 1,
            _ => self.ctts.push((1, p.c)),
        }
        self.sizes.push(size);
        if p.sync {
            self.sync_samples.push(self.sizes.len() as u32);
        }
        self.all_sync &= p.sync;
        self.any_offset |= p.c != 0;
        self.first_d.get_or_insert(p.d);
        self.end_d = p.d + duration as i64;
    }
}

pub(crate) struct Mp4Writer {
    file: File,
    path: PathBuf,
    pos: u64,
    mov: bool,
    kind: Container,
    /// The fragments' media (start in the file, length), in file order.
    segments: Vec<(u64, u64)>,
    options: RecorderOptions,
    tracks: Vec<Track>,
    init_moov_at: u64,
    /// Fast start: where the room for the index is (a `free` box of [`INDEX_ROOM`] bytes).
    room_at: Option<u64>,
    moofs: Vec<u64>,
    sequence: u32,
    /// The time the fragment being gathered started at.
    frag_start_ns: Option<i64>,
    /// The track whose keyframes start fragments: the first video track, else the first.
    primary: usize,
}

impl Mp4Writer {
    pub fn create(
        path: &Path,
        kind: Container,
        specs: &[TrackSpec],
        options: &RecorderOptions,
    ) -> Result<Mp4Writer, Error> {
        let mov = kind == Container::Mov;
        let tracks: Vec<Track> = specs.iter().enumerate().map(|(i, s)| Track::new(s, i as u32 + 1, mov)).collect();
        let primary = tracks.iter().position(|t| t.is_video).unwrap_or(0);
        let mut w = Mp4Writer {
            file: File::create(path)?,
            path: path.to_path_buf(),
            pos: 0,
            mov,
            kind,
            segments: Vec::new(),
            options: options.clone(),
            tracks,
            init_moov_at: 0,
            room_at: None,
            moofs: Vec::new(),
            sequence: 0,
            frag_start_ns: None,
            primary,
        };
        let mut head = Vec::new();
        w.ftyp(&mut head);
        let moov_at = head.len() as u64;
        w.moov(&mut head, true, None, &|o| o);
        if w.options.fast_start {
            w.room_at = Some(head.len() as u64);
            head.u32(INDEX_ROOM as u32);
            head.bytes(b"free");
            head.resize(head.len() + INDEX_ROOM as usize - 8, 0);
        }
        w.put(&head)?;
        w.init_moov_at = moov_at;
        if w.options.sync_fragments {
            w.file.sync_data()?;
        }
        Ok(w)
    }

    fn put(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.file.write_all(bytes)?;
        self.pos += bytes.len() as u64;
        Ok(())
    }

    fn ftyp(&self, out: &mut Vec<u8>) {
        bx(out, b"ftyp", |o| {
            if self.mov {
                o.bytes(b"qt  ");
                o.u32(0x2005_0300);
                o.bytes(b"qt  ");
            } else if self.kind == Container::M4a {
                o.bytes(b"M4A ");
                o.u32(0);
                for brand in [b"M4A ", b"mp42", b"isom", b"iso6"] {
                    o.bytes(brand);
                }
            } else {
                o.bytes(b"isom");
                o.u32(0x200);
                o.bytes(b"isom");
                o.bytes(b"iso2");
                o.bytes(b"iso6");
                o.bytes(b"mp41");
                let h264 = self
                    .tracks
                    .iter()
                    .any(|t| matches!(&t.spec.format, TrackFormat::Video(v) if v.codec == VideoCodec::H264));
                if h264 {
                    o.bytes(b"avc1");
                }
                if self
                    .tracks
                    .iter()
                    .any(|t| matches!(&t.spec.format, TrackFormat::Video(v) if v.codec == VideoCodec::Av1))
                {
                    o.bytes(b"av01");
                }
            }
        });
    }

    /// Gathers the fragment so far into a `moof` and an `mdat`.
    fn flush_fragment(&mut self) -> Result<(), Error> {
        if self.tracks.iter().all(|t| t.frag.is_empty()) {
            return Ok(());
        }
        self.sequence += 1;
        let total: u64 = self.tracks.iter().map(|t| t.frag_data.len() as u64).sum();
        let mdat_header: u64 = if total + 8 > u32::MAX as u64 { 16 } else { 8 };
        let mut fields: Vec<(usize, usize)> = Vec::new();
        let mut moof = Vec::new();
        let sequence = self.sequence;
        let tracks = &self.tracks;
        bx(&mut moof, b"moof", |o| {
            fbx(o, b"mfhd", 0, 0, |o| o.u32(sequence));
            for (i, t) in tracks.iter().enumerate() {
                if t.frag.is_empty() {
                    continue;
                }
                bx(o, b"traf", |o| {
                    // default-base-is-moof
                    fbx(o, b"tfhd", 0, 0x02_0000, |o| o.u32(t.id));
                    fbx(o, b"tfdt", 1, 0, |o| o.u64(t.frag_base.unwrap_or(0).max(0) as u64));
                    let mut flags = 0x0001 | 0x0100 | 0x0200 | 0x0400;
                    if t.is_video {
                        flags |= 0x0800;
                    }
                    fbx(o, b"trun", t.is_video as u8, flags, |o| {
                        o.u32(t.frag.len() as u32);
                        fields.push((o.len(), i));
                        o.i32(0);
                        for e in &t.frag {
                            o.u32(e.duration);
                            o.u32(e.size);
                            o.u32(if e.sync { SYNC } else { NON_SYNC });
                            if t.is_video {
                                o.i32(e.c);
                            }
                        }
                    });
                });
            }
        });
        let moof_at = self.pos;
        let mut offset = moof.len() as u64 + mdat_header;
        for &(at, i) in &fields {
            moof[at..at + 4].copy_from_slice(&(offset as i32).to_be_bytes());
            let t = &mut self.tracks[i];
            // a chunk's size in the unit its sample table counts: samples, or frames for PCM
            let units =
                t.frag.iter().map(|e| e.size).sum::<u32>().checked_div(t.pcm_block).unwrap_or(t.frag.len() as u32);
            t.chunks.push((moof_at + offset, units));
            offset += t.frag_data.len() as u64;
        }
        self.segments.push((moof_at + moof.len() as u64 + mdat_header, total));
        let mut header = Vec::with_capacity(16);
        if mdat_header == 16 {
            header.u32(1);
            header.bytes(b"mdat");
            header.u64(total + 16);
        } else {
            header.u32((total + 8) as u32);
            header.bytes(b"mdat");
        }
        self.put(&moof)?;
        self.put(&header)?;
        for i in 0..self.tracks.len() {
            let data = std::mem::take(&mut self.tracks[i].frag_data);
            self.put(&data)?;
            let t = &mut self.tracks[i];
            t.frag.clear();
            t.frag_base = None;
        }
        self.moofs.push(moof_at);
        if self.options.sync_fragments {
            self.file.sync_data()?;
        }
        Ok(())
    }

    /// The movie's timescale: a thousand a second, or for a file of sound alone the (first)
    /// sound's own rate, so that its length in the edit list and the headers is to the sample
    /// and not to the millisecond.
    fn movie_timescale(&self) -> u32 {
        match self.tracks.first().map(|t| (&t.spec.format, t.timescale)) {
            Some((TrackFormat::Audio(_), rate))
                if rate >= 8000 && self.tracks.iter().all(|t| matches!(t.spec.format, TrackFormat::Audio(_))) =>
            {
                rate
            }
            _ => MOVIE_TIMESCALE,
        }
    }

    /// The `moov`: while recording (`fragmented`), the tracks without samples and `mvex`;
    /// finished, the full sample tables and the chapter track `chapters` (its id, duration in
    /// ms, and its samples' offset, sizes and durations).
    fn moov(&self, out: &mut Vec<u8>, fragmented: bool, chapters: Option<&Chapters>, remap: Remap<'_>) {
        let mts = self.movie_timescale();
        let durations: Vec<(i64, i64, i64)> = self
            .tracks
            .iter()
            .map(|t| {
                let media = (t.end_d - t.first_d.unwrap_or(0)).max(0);
                let empty = ticks_to_movie(t.first_d.unwrap_or(0).max(0), t.timescale, mts);
                let shown = ticks_to_movie(t.shown_ticks(media), t.timescale, mts);
                (media, empty, shown)
            })
            .collect();
        let movie = if fragmented {
            0
        } else {
            durations
                .iter()
                .map(|(_, e, s)| e + s)
                .chain(chapters.map(|c| c.total_ms * mts as i64 / MOVIE_TIMESCALE as i64))
                .max()
                .unwrap_or(0)
        };
        let next_id = self.tracks.len() as u32 + 1 + chapters.is_some() as u32;
        bx(out, b"moov", |o| {
            mvhd(o, mts, movie, next_id);
            for (i, t) in self.tracks.iter().enumerate() {
                let (media, empty, shown) = if fragmented { (0, 0, 0) } else { durations[i] };
                let chapter_ref = chapters.filter(|_| i == self.primary).map(|c| c.id);
                self.trak(o, t, fragmented, media, empty, shown, chapter_ref, remap);
            }
            if let Some(c) = chapters {
                self.chapter_trak(o, c, remap);
            }
            if fragmented {
                bx(o, b"mvex", |o| {
                    for t in &self.tracks {
                        fbx(o, b"trex", 0, 0, |o| {
                            o.u32(t.id);
                            o.u32(1);
                            o.u32(0);
                            o.u32(0);
                            o.u32(0);
                        });
                    }
                });
            }
            let smpb = if fragmented || self.mov { None } else { self.gapless_info(&durations) };
            if self.options.title.is_some() || smpb.is_some() {
                bx(o, b"udta", |o| {
                    if let Some(title) = &self.options.title {
                        if self.mov {
                            bx(o, b"\xA9nam", |o| udta_text(o, title));
                        } else {
                            bx(o, b"name", |o| o.bytes(name_text(title)));
                        }
                    }
                    if !self.mov && (smpb.is_some() || self.options.title.is_some()) && !fragmented {
                        self.meta(o, smpb.as_deref());
                    }
                });
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn trak(
        &self,
        out: &mut Vec<u8>,
        t: &Track,
        fragmented: bool,
        media: i64,
        empty_ms: i64,
        shown_ms: i64,
        chapter_ref: Option<u32>,
        remap: Remap<'_>,
    ) {
        bx(out, b"trak", |o| {
            let (w, h, volume, group) = match &t.spec.format {
                TrackFormat::Video(v) => (v.width, v.height, 0, 0),
                TrackFormat::Audio(_) => (0, 0, 0x0100, 1),
                // the cues sit on the picture
                TrackFormat::Subtitle(_) => self.picture_size().map_or((0, 0, 0, 0), |(w, h)| (w, h, 0, 0)),
            };
            tkhd(o, t.id, 0x7, empty_ms + shown_ms, group, volume, w, h);
            // edits: the time before the track's first sample, then the media from its
            // priming on (while recording, the fragments' decode times place the samples)
            if fragmented {
                if t.priming > 0 {
                    bx(o, b"edts", |o| {
                        fbx(o, b"elst", 0, 0, |o| {
                            o.u32(1);
                            o.u32(0);
                            o.i32(t.priming as i32);
                            o.u32(0x0001_0000);
                        });
                    });
                }
            } else {
                bx(o, b"edts", |o| {
                    let entries = 1 + (empty_ms > 0) as u32;
                    fbx(o, b"elst", 0, 0, |o| {
                        o.u32(entries);
                        if empty_ms > 0 {
                            o.u32(empty_ms as u32);
                            o.i32(-1);
                            o.u32(0x0001_0000);
                        }
                        o.u32(shown_ms.clamp(0, u32::MAX as i64) as u32);
                        o.i32(t.priming as i32);
                        o.u32(0x0001_0000);
                    });
                });
            }
            if let Some(id) = chapter_ref {
                bx(o, b"tref", |o| bx(o, b"chap", |o| o.u32(id)));
            }
            if let Some(name) = &t.spec.name {
                // its name as each reader takes it: a MOV's plain `name` (AVFoundation, QuickTime)
                // and `©nam` (FFmpeg); an MP4's `©nam` (FFmpeg) and 3GPP `titl` (AVFoundation)
                bx(o, b"udta", |o| {
                    if self.mov {
                        bx(o, b"name", |o| o.bytes(name_text(name)));
                    }
                    bx(o, b"\xA9nam", |o| udta_text(o, name));
                    if !self.mov {
                        bx(o, b"titl", |o| {
                            o.u32(0);
                            o.u16(0x55C4);
                            o.bytes(name_text(name));
                            o.u8(0);
                        });
                    }
                });
            }
            bx(o, b"mdia", |o| {
                mdhd(o, t.timescale, media, &t.spec.language);
                let (kind, name): (&[u8; 4], &str) = if t.is_video {
                    (b"vide", "VideoHandler")
                } else if t.is_subtitle {
                    (b"sbtl", "SubtitleHandler")
                } else {
                    (b"soun", "SoundHandler")
                };
                self.hdlr(o, b"mhlr", kind, name);
                bx(o, b"minf", |o| {
                    if t.is_video {
                        fbx(o, b"vmhd", 0, 1, |o| o.zeros(8));
                    } else if t.is_subtitle {
                        self.text_header(o);
                    } else {
                        fbx(o, b"smhd", 0, 0, |o| o.zeros(4));
                    }
                    if self.mov {
                        self.hdlr(o, b"dhlr", b"alis", "DataHandler");
                    }
                    self.dinf(o);
                    bx(o, b"stbl", |o| {
                        fbx(o, b"stsd", 0, 0, |o| {
                            o.u32(1);
                            match &t.spec.format {
                                TrackFormat::Video(v) => self.video_entry(o, v),
                                TrackFormat::Audio(a) => self.audio_entry(o, a, t.id),
                                TrackFormat::Subtitle(_) => {
                                    tx3g_entry(o, self.picture_size().map_or(18, |(_, h)| (h / 20).clamp(14, 72)) as u8)
                                }
                            }
                        });
                        if fragmented {
                            empty_tables(o);
                        } else {
                            tables(o, t, remap);
                            if matches!(&t.spec.format, TrackFormat::Audio(a) if a.codec == AudioCodec::Aac) {
                                aac_roll(o, t);
                            }
                        }
                    });
                });
            });
        });
    }

    /// The first video track's size.
    fn picture_size(&self) -> Option<(u32, u32)> {
        self.tracks.iter().find_map(|t| match &t.spec.format {
            TrackFormat::Video(v) => Some((v.width, v.height)),
            _ => None,
        })
    }

    /// A text track's media header: ISO's null header, QuickTime's generic one with text.
    fn text_header(&self, o: &mut Vec<u8>) {
        if self.mov {
            bx(o, b"gmhd", |o| {
                fbx(o, b"gmin", 0, 0, |o| {
                    o.u16(0x40);
                    o.u16(0x8000);
                    o.u16(0x8000);
                    o.u16(0x8000);
                    o.i16(0);
                    o.u16(0);
                });
                bx(o, b"text", |o| {
                    for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
                        o.u32(v);
                    }
                });
            });
        } else {
            fbx(o, b"nmhd", 0, 0, |_| {});
        }
    }

    /// `iTunSMPB`'s text for the first AAC (or Apple Lossless) track: the priming, the padding after the sound and
    /// the sound's length, so players trim to the sample (`durations` as `moov` computed them).
    fn gapless_info(&self, durations: &[(i64, i64, i64)]) -> Option<String> {
        let (i, t) = self.tracks.iter().enumerate().find(|(_, t)| {
            matches!(&t.spec.format, TrackFormat::Audio(a)
                if a.codec == AudioCodec::Alac || (a.codec == AudioCodec::Aac && t.priming > 0))
        })?;
        let media = durations[i].0;
        let valid = t.shown_ticks(media);
        let padding = (media - t.priming - valid).max(0);
        Some(format!(
            " 00000000 {:08X} {:08X} {:016X} 00000000 00000000 00000000 00000000 00000000 00000000 00000000 00000000",
            t.priming, padding, valid
        ))
    }

    /// `meta` with the iTunes-style list: the title and the gapless information.
    fn meta(&self, o: &mut Vec<u8>, smpb: Option<&str>) {
        fbx(o, b"meta", 0, 0, |o| {
            fbx(o, b"hdlr", 0, 0, |o| {
                o.u32(0);
                o.bytes(b"mdir");
                o.bytes(b"appl");
                o.zeros(8);
                o.u8(0);
            });
            bx(o, b"ilst", |o| {
                if let Some(title) = &self.options.title {
                    bx(o, b"\xA9nam", |o| {
                        fbx(o, b"data", 0, 1, |o| {
                            o.u32(0);
                            o.bytes(title.as_bytes());
                        });
                    });
                }
                if let Some(text) = smpb {
                    bx(o, b"----", |o| {
                        fbx(o, b"mean", 0, 0, |o| o.bytes(b"com.apple.iTunes"));
                        fbx(o, b"name", 0, 0, |o| o.bytes(b"iTunSMPB"));
                        fbx(o, b"data", 0, 1, |o| {
                            o.u32(0);
                            o.bytes(text.as_bytes());
                        });
                    });
                }
            });
        });
    }

    fn chapter_trak(&self, out: &mut Vec<u8>, c: &Chapters, remap: Remap<'_>) {
        bx(out, b"trak", |o| {
            // in the movie, not enabled: players show it as chapters, not as text
            tkhd(o, c.id, 0x2, c.total_ms * self.movie_timescale() as i64 / MOVIE_TIMESCALE as i64, 0, 0, 0, 0);
            bx(o, b"mdia", |o| {
                mdhd(o, MOVIE_TIMESCALE, c.total_ms, "und");
                self.hdlr(o, b"mhlr", b"text", "ChapterHandler");
                bx(o, b"minf", |o| {
                    self.text_header(o);
                    if self.mov {
                        self.hdlr(o, b"dhlr", b"alis", "DataHandler");
                    }
                    self.dinf(o);
                    bx(o, b"stbl", |o| {
                        fbx(o, b"stsd", 0, 0, |o| {
                            o.u32(1);
                            tx3g_entry(o, 18);
                        });
                        fbx(o, b"stts", 0, 0, |o| {
                            o.u32(c.durations.len() as u32);
                            for &d in &c.durations {
                                o.u32(1);
                                o.u32(d);
                            }
                        });
                        fbx(o, b"stsc", 0, 0, |o| {
                            o.u32(1);
                            o.u32(1);
                            o.u32(c.sizes.len() as u32);
                            o.u32(1);
                        });
                        fbx(o, b"stsz", 0, 0, |o| {
                            o.u32(0);
                            o.u32(c.sizes.len() as u32);
                            for &s in &c.sizes {
                                o.u32(s);
                            }
                        });
                        fbx(o, b"co64", 0, 0, |o| {
                            o.u32(1);
                            o.u64(remap(c.offset));
                        });
                    });
                });
            });
        });
    }

    /// The handler: ISO's form in MP4, a QuickTime component in MOV.
    fn hdlr(&self, out: &mut Vec<u8>, component: &[u8; 4], kind: &[u8; 4], name: &str) {
        fbx(out, b"hdlr", 0, 0, |o| {
            if self.mov {
                o.bytes(component);
                o.bytes(kind);
                o.zeros(12);
                o.u8(name.len() as u8);
                o.bytes(name.as_bytes());
            } else {
                o.u32(0);
                o.bytes(kind);
                o.zeros(12);
                o.bytes(name.as_bytes());
                o.u8(0);
            }
        });
    }

    fn dinf(&self, out: &mut Vec<u8>) {
        bx(out, b"dinf", |o| {
            fbx(o, b"dref", 0, 0, |o| {
                o.u32(1);
                // the data is in this file
                fbx(o, if self.mov { b"alis" } else { b"url " }, 0, 1, |_| {});
            });
        });
    }

    fn video_entry(&self, out: &mut Vec<u8>, v: &VideoFormat) {
        let fourcc: [u8; 4] = match v.codec {
            VideoCodec::H264 => *b"avc1",
            VideoCodec::Hevc { .. } => *b"hvc1",
            VideoCodec::ProRes(p) => p.fourcc(),
            VideoCodec::Av1 => *b"av01",
            VideoCodec::Vp9 => *b"vp09",
            // the container check keeps these out
            VideoCodec::Vp8 | VideoCodec::Ffv1 => *b"avc1",
        };
        bx(out, &fourcc, |o| {
            o.zeros(6);
            o.u16(1);
            o.u16(0);
            o.u16(0);
            if self.mov {
                o.bytes(b"appl");
                o.u32(0);
                o.u32(0x200);
            } else {
                o.zeros(12);
            }
            o.u16(v.width as u16);
            o.u16(v.height as u16);
            o.u32(0x0048_0000);
            o.u32(0x0048_0000);
            o.u32(0);
            o.u16(1);
            let name = v.codec.name().as_bytes();
            let n = name.len().min(31);
            o.u8(n as u8);
            o.bytes(&name[..n]);
            o.zeros(31 - n);
            // depth: 24 bits, 32 with alpha (ProRes 4444's alpha)
            o.u16(if v.alpha && matches!(v.codec, VideoCodec::ProRes(_) | VideoCodec::Hevc { .. }) {
                0x20
            } else {
                0x18
            });
            o.i16(-1);
            match v.codec {
                VideoCodec::H264 => bx(o, b"avcC", |o| o.bytes(&v.config)),
                VideoCodec::Hevc { .. } => {
                    bx(o, b"hvcC", |o| o.bytes(&v.config));
                    // the alpha layer's own configuration, when the encoder has one
                    if v.alpha && !v.alpha_config.is_empty() {
                        bx(o, b"lhvC", |o| o.bytes(&v.alpha_config));
                    }
                    // straight alpha: the colour isn't multiplied by it (premultiplied is the
                    // default when this box is absent)
                    if v.alpha && v.alpha_straight {
                        bx(o, b"almo", |o| o.u32(0x0000_0100));
                    }
                }
                VideoCodec::Av1 => bx(o, b"av1C", |o| o.bytes(&v.config)),
                VideoCodec::Vp9 => bx(o, b"vpcC", |o| o.bytes(&v.config)),
                _ => {}
            }
            colr(o, &v.color, self.mov);
            // HDR10: the mastering display and the content's light levels
            if let Some(hdr) = v.hdr {
                bx(o, b"mdcv", |o| o.bytes(&hdr.mastering_display()));
                if hdr.max_cll > 0 {
                    bx(o, b"clli", |o| o.bytes(&hdr.content_light_level()));
                }
            }
            bx(o, b"pasp", |o| {
                o.u32(1);
                o.u32(1);
            });
        });
    }

    fn audio_entry(&self, out: &mut Vec<u8>, a: &AudioFormat, track_id: u32) {
        let esds = |o: &mut Vec<u8>| {
            fbx(o, b"esds", 0, 0, |o| {
                o.bytes(&audio_config::es_descriptor(track_id as u16, &a.config, a.bitrate_kbps * 1000))
            });
        };
        let rate = (a.sample_rate.min(65_535)) << 16;
        let bytes = a.bits_per_sample.div_ceil(8);
        // ISO's version-0 entry: after the data reference index, 8 reserved bytes, channels,
        // sample size, 4 reserved bytes, the rate
        let iso = |o: &mut Vec<u8>, bits: u32| {
            o.zeros(6);
            o.u16(1);
            o.zeros(8);
            o.u16(a.channels as u16);
            o.u16(bits as u16);
            o.u16(0);
            o.u16(0);
            o.u32(rate);
        };
        // QuickTime's version-1 entry: the same, then four numbers about packets
        let qt1 = |o: &mut Vec<u8>, bits: u32, compression: i16, per_packet: u32, bpp: u32, bpf: u32, bps: u32| {
            o.zeros(6);
            o.u16(1);
            o.u16(1);
            o.u16(0);
            o.u32(0);
            o.u16(a.channels as u16);
            o.u16(bits as u16);
            o.i16(compression);
            o.u16(0);
            o.u32(rate);
            o.u32(per_packet);
            o.u32(bpp);
            o.u32(bpf);
            o.u32(bps);
        };
        match (a.codec, self.mov) {
            (AudioCodec::Aac, true) => bx(out, b"mp4a", |o| {
                // the descriptor sits in `wave`
                qt1(o, 16, -2, a.frames_per_packet(), 0, 0, 2);
                bx(o, b"wave", |o| {
                    bx(o, b"frma", |o| o.bytes(b"mp4a"));
                    bx(o, b"mp4a", |o| o.u32(0));
                    esds(o);
                    o.u32(8);
                    o.u32(0);
                });
            }),
            (AudioCodec::Aac, false) => bx(out, b"mp4a", |o| {
                iso(o, 16);
                esds(o);
            }),
            (AudioCodec::Opus, _) => bx(out, b"Opus", |o| {
                iso(o, 16);
                bx(o, b"dOps", |o| o.bytes(&audio_config::opus_dops(&a.config)));
            }),
            (AudioCodec::Alac, mov) => bx(out, b"alac", |o| {
                if mov {
                    qt1(o, a.bits_per_sample, -2, a.frames_per_packet(), 0, 0, bytes);
                } else {
                    iso(o, a.bits_per_sample);
                }
                // the magic cookie
                fbx(o, b"alac", 0, 0, |o| o.bytes(&a.config));
            }),
            (AudioCodec::Flac, _) => bx(out, b"fLaC", |o| {
                iso(o, a.bits_per_sample);
                fbx(o, b"dfLa", 0, 0, |o| {
                    // one metadata block, the last: STREAMINFO
                    o.u8(0x80);
                    o.u24(a.config.len() as u32);
                    o.bytes(&a.config);
                });
            }),
            (AudioCodec::Pcm(p), true) => {
                let fourcc: &[u8; 4] = match p {
                    Pcm::S16 => b"sowt",
                    Pcm::S24 => b"in24",
                    Pcm::S32 => b"in32",
                    Pcm::F32 => b"fl32",
                };
                bx(out, fourcc, |o| {
                    if p == Pcm::S16 {
                        iso(o, 16);
                    } else {
                        qt1(o, p.bits(), 0, 1, p.bytes(), p.bytes() * a.channels, p.bytes());
                    }
                });
            }
            (AudioCodec::Pcm(p), false) => bx(out, if p.is_float() { b"fpcm" } else { b"ipcm" }, |o| {
                iso(o, p.bits());
                // ISO/IEC 23003-5: little-endian samples of this size
                fbx(o, b"pcmC", 0, 0, |o| {
                    o.u8(1);
                    o.u8(p.bits() as u8);
                });
            }),
            // the container check keeps Vorbis out
            (AudioCodec::Vorbis, _) => {}
        }
    }

    fn chapter_samples(&self, markers: &[Marker], duration_ns: i64) -> Option<(Vec<u8>, Chapters)> {
        if markers.is_empty() {
            return None;
        }
        let mut list: Vec<(i64, &str)> = Vec::new();
        if markers[0].at_ns > 0 {
            list.push((0, ""));
        }
        list.extend(markers.iter().map(|m| (m.at_ns, m.title.as_str())));
        let total_ms = (duration_ns / 1_000_000).max(1);
        let mut data = Vec::new();
        let mut sizes = Vec::new();
        let mut durations = Vec::new();
        for (i, (at, title)) in list.iter().enumerate() {
            let start = at / 1_000_000;
            let end = list.get(i + 1).map_or(total_ms, |(n, _)| n / 1_000_000).max(start + 1);
            let before = data.len();
            let text = &title.as_bytes()[..title.len().min(u16::MAX as usize)];
            data.u16(text.len() as u16);
            data.bytes(text);
            if self.mov {
                // the text is UTF-8
                data.u32(12);
                data.bytes(b"encd");
                data.u32(0x0000_0100);
            }
            sizes.push((data.len() - before) as u32);
            durations.push((end - start) as u32);
        }
        let total_ms = total_ms.max(durations.iter().map(|&d| d as i64).sum());
        Some((data, Chapters { id: self.tracks.len() as u32 + 1, total_ms, offset: 0, sizes, durations }))
    }
}

struct Chapters {
    id: u32,
    total_ms: i64,
    offset: u64,
    sizes: Vec<u32>,
    durations: Vec<u32>,
}

/// `t` ticks of a track's `timescale` in the movie's `movie` ticks a second (exact when they
/// are the same).
fn ticks_to_movie(t: i64, timescale: u32, movie: u32) -> i64 {
    (t as i128 * movie as i128 / timescale.max(1) as i128) as i64
}

fn mvhd(out: &mut Vec<u8>, timescale: u32, duration: i64, next_id: u32) {
    let v1 = duration > u32::MAX as i64;
    fbx(out, b"mvhd", v1 as u8, 0, |o| {
        if v1 {
            o.u64(0);
            o.u64(0);
            o.u32(timescale);
            o.u64(duration as u64);
        } else {
            o.u32(0);
            o.u32(0);
            o.u32(timescale);
            o.u32(duration as u32);
        }
        o.u32(0x0001_0000);
        o.u16(0x0100);
        o.zeros(10);
        unity_matrix(o);
        o.zeros(24);
        o.u32(next_id);
    });
}

#[allow(clippy::too_many_arguments)]
fn tkhd(out: &mut Vec<u8>, id: u32, flags: u32, duration: i64, group: u16, volume: u16, width: u32, height: u32) {
    let v1 = duration > u32::MAX as i64;
    fbx(out, b"tkhd", v1 as u8, flags, |o| {
        if v1 {
            o.u64(0);
            o.u64(0);
            o.u32(id);
            o.u32(0);
            o.u64(duration as u64);
        } else {
            o.u32(0);
            o.u32(0);
            o.u32(id);
            o.u32(0);
            o.u32(duration.max(0) as u32);
        }
        o.zeros(8);
        o.u16(0);
        o.u16(group);
        o.u16(volume);
        o.u16(0);
        unity_matrix(o);
        o.u32(width << 16);
        o.u32(height << 16);
    });
}

fn mdhd(out: &mut Vec<u8>, timescale: u32, duration: i64, language: &str) {
    let v1 = duration > u32::MAX as i64;
    fbx(out, b"mdhd", v1 as u8, 0, |o| {
        if v1 {
            o.u64(0);
            o.u64(0);
            o.u32(timescale);
            o.u64(duration as u64);
        } else {
            o.u32(0);
            o.u32(0);
            o.u32(timescale);
            o.u32(duration.max(0) as u32);
        }
        o.u16(packed_language(language));
        o.u16(0);
    });
}

/// Colour: `nclx` (ISO, with the range) in MP4; QuickTime's `nclc` has no range, so a MOV
/// gets `nclx` only for full range.
fn colr(out: &mut Vec<u8>, c: &Color, mov: bool) {
    let nclc = mov && !c.full_range;
    bx(out, b"colr", |o| {
        o.bytes(if nclc { b"nclc" } else { b"nclx" });
        o.u16(c.primaries);
        o.u16(c.transfer);
        o.u16(c.matrix);
        if !nclc {
            o.u8(if c.full_range { 0x80 } else { 0 });
        }
    });
}

/// Text in a QuickTime text box (`©nam`, the movie's title in a MOV) as QuickTime and FFmpeg read
/// it there: its length, its language (undetermined), the text.
fn udta_text(out: &mut Vec<u8>, text: &str) {
    let mut end = text.len().min(u16::MAX as usize);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    out.u16(end as u16);
    out.u16(0x55C4);
    out.bytes(&text.as_bytes()[..end]);
}

/// A `name` box's text (a track's name, an MP4's title): the text itself and nothing else, as
/// AVFoundation and FFmpeg read it. (A length and language before it, as `©nam` has, were read
/// as part of the name.)
fn name_text(text: &str) -> &[u8] {
    let mut end = text.len().min(u16::MAX as usize);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text.as_bytes()[..end]
}

/// A 3GPP timed text sample entry, as chapter and subtitle tracks use (white text,
/// `font_size` points, at the bottom).
fn tx3g_entry(out: &mut Vec<u8>, font_size: u8) {
    bx(out, b"tx3g", |o| {
        o.zeros(6);
        o.u16(1);
        o.u32(0);
        o.u8(1);
        o.u8(0xFF);
        o.zeros(4);
        o.zeros(8);
        // style: characters 0–0, font 1, plain, 18 pt, white
        o.u16(0);
        o.u16(0);
        o.u16(1);
        o.u8(0);
        o.u8(font_size);
        o.bytes(&[0xFF; 4]);
        bx(o, b"ftab", |o| {
            o.u16(1);
            o.u16(1);
            let name = b"Sans-Serif";
            o.u8(name.len() as u8);
            o.bytes(name);
        });
    });
}

fn empty_tables(out: &mut Vec<u8>) {
    fbx(out, b"stts", 0, 0, |o| o.u32(0));
    fbx(out, b"stsc", 0, 0, |o| o.u32(0));
    fbx(out, b"stsz", 0, 0, |o| {
        o.u32(0);
        o.u32(0);
    });
    fbx(out, b"stco", 0, 0, |o| o.u32(0));
}

fn tables(out: &mut Vec<u8>, t: &Track, remap: Remap<'_>) {
    if t.pcm_block > 0 {
        return pcm_tables(out, t, remap);
    }
    fbx(out, b"stts", 0, 0, |o| {
        o.u32(t.stts.len() as u32);
        for &(n, d) in &t.stts {
            o.u32(n);
            o.u32(d);
        }
    });
    if t.any_offset {
        fbx(out, b"ctts", 1, 0, |o| {
            o.u32(t.ctts.len() as u32);
            for &(n, c) in &t.ctts {
                o.u32(n);
                o.i32(c);
            }
        });
    }
    if !t.all_sync {
        fbx(out, b"stss", 0, 0, |o| {
            o.u32(t.sync_samples.len() as u32);
            for &s in &t.sync_samples {
                o.u32(s);
            }
        });
    }
    stsc(out, t);
    fbx(out, b"stsz", 0, 0, |o| {
        o.u32(0);
        o.u32(t.sizes.len() as u32);
        for &s in &t.sizes {
            o.u32(s);
        }
    });
    co64(out, t, remap);
}

/// AAC's pre-roll as a sample group (`roll`, distance −1: each frame needs the one before it to
/// decode), as Apple's own writer gives it. Without it AVFoundation takes a decoder delay of its
/// own off the end of the sound on top of the edit list's priming (an A50s export of 480 048 samples
/// decoded to 478 000).
fn aac_roll(out: &mut Vec<u8>, t: &Track) {
    fbx(out, b"sgpd", 1, 0, |o| {
        o.bytes(b"roll");
        o.u32(2);
        o.u32(1);
        o.i16(-1);
    });
    fbx(out, b"sbgp", 0, 0, |o| {
        o.bytes(b"roll");
        o.u32(1);
        o.u32(t.sizes.len() as u32);
        o.u32(1);
    });
}

fn stsc(out: &mut Vec<u8>, t: &Track) {
    fbx(out, b"stsc", 0, 0, |o| {
        let mut runs: Vec<(u32, u32)> = Vec::new();
        for (i, &(_, n)) in t.chunks.iter().enumerate() {
            if runs.last().is_none_or(|&(_, last)| last != n) {
                runs.push((i as u32 + 1, n));
            }
        }
        o.u32(runs.len() as u32);
        for (first, n) in runs {
            o.u32(first);
            o.u32(n);
            o.u32(1);
        }
    });
}

fn co64(out: &mut Vec<u8>, t: &Track, remap: Remap<'_>) {
    fbx(out, b"co64", 0, 0, |o| {
        o.u32(t.chunks.len() as u32);
        for &(at, _) in &t.chunks {
            o.u64(remap(at));
        }
    });
}

/// PCM: every frame a sample of `block` bytes lasting one tick; chunks count frames.
fn pcm_tables(out: &mut Vec<u8>, t: &Track, remap: Remap<'_>) {
    let frames: u64 = t.sizes.iter().map(|&s| s as u64).sum::<u64>() / t.pcm_block.max(1) as u64;
    fbx(out, b"stts", 0, 0, |o| {
        o.u32(1);
        o.u32(frames as u32);
        o.u32(1);
    });
    stsc(out, t);
    fbx(out, b"stsz", 0, 0, |o| {
        o.u32(t.pcm_block);
        o.u32(frames as u32);
    });
    co64(out, t, remap);
}

impl Mp4Writer {
    /// Adds a sample to its track: its decode time follows from the times given (PCM: from
    /// the samples before it), and the track's previous sample ends where this begins.
    fn push(&mut self, i: usize, data: Vec<u8>, pts: i64, dts: i64, sync: bool, natural: i64) {
        let t = &mut self.tracks[i];
        let (fp, fd) = *t.first.get_or_insert((pts, dts));
        // decode times from the first packet's presentation time on, so every track lines up
        // on the file's clock; composition offsets make up the difference
        let mut d = dts - fd + fp;
        if t.pcm_block > 0
            && let (Some(last), Some(p)) = (t.last_d, t.pending.as_ref())
        {
            d = last + p.natural;
        }
        if let Some(last) = t.last_d {
            d = d.max(last + 1);
        }
        t.commit(Some(d));
        t.last_d = Some(d);
        t.pending = Some(Pending {
            data,
            d,
            c: (pts - d).clamp(i32::MIN as i64, i32::MAX as i64) as i32,
            sync,
            natural: natural.max(1),
        });
    }
}

impl Writer for Mp4Writer {
    fn write(&mut self, s: Sample) -> Result<(), Error> {
        let i = s.track;
        let (pts, dts) = {
            let t = &self.tracks[i];
            (ticks(s.pts_ns, t.timescale), ticks(s.dts_ns, t.timescale))
        };
        // a fragment ends before the primary track's first keyframe this long after its start
        // (or, with no keyframe for ten times as long, anywhere)
        let age = self.frag_start_ns.map_or(0, |f| s.pts_ns - f);
        let interval = self.options.fragment_ms.max(100) as i64 * 1_000_000;
        let cut = i == self.primary
            && self.frag_start_ns.is_some()
            && ((s.keyframe && age >= interval) || age >= interval * 10);
        if self.tracks[i].is_subtitle {
            // text samples: an empty one fills the time between cues
            let t = &mut self.tracks[i];
            let duration = ticks(s.duration_ns, t.timescale).max(1);
            if let Some(end) = t.cue_end.filter(|&e| pts > e) {
                self.push(i, vec![0, 0], end, end, true, pts - end);
            }
            let t = &mut self.tracks[i];
            t.cue_end = Some(t.cue_end.unwrap_or(0).max(pts + duration));
            let text = &s.data[..s.data.len().min(u16::MAX as usize)];
            let mut data = Vec::with_capacity(text.len() + 2);
            data.u16(text.len() as u16);
            data.bytes(text);
            self.push(i, data, pts, pts, true, duration);
            return Ok(());
        }
        let t = &mut self.tracks[i];
        let mut data = s.data;
        if let Some(width) = t.pcm_swap {
            for sample in data.chunks_exact_mut(width) {
                sample.reverse();
            }
        }
        let natural = if t.pcm_block > 0 { (data.len() / t.pcm_block as usize) as i64 } else { t.nominal };
        self.push(i, data, pts, dts, s.keyframe, natural);
        if cut {
            self.flush_fragment()?;
            self.frag_start_ns = Some(s.pts_ns);
        } else if self.frag_start_ns.is_none() && i == self.primary {
            self.frag_start_ns = Some(s.pts_ns);
        }
        Ok(())
    }

    fn set_valid_frames(&mut self, track: usize, frames: i64) {
        if let Some(t) = self.tracks.get_mut(track) {
            t.valid_frames = Some(frames);
        }
    }

    fn finish(&mut self, markers: &[Marker], duration_ns: i64) -> Result<u64, Error> {
        for t in &mut self.tracks {
            t.commit(None);
        }
        self.flush_fragment()?;
        let mut chapters = self.chapter_samples(markers, duration_ns);
        if let Some((data, c)) = &mut chapters {
            let mut header = Vec::new();
            header.u32(data.len() as u32 + 8);
            header.bytes(b"mdat");
            c.offset = self.pos + 8;
            self.put(&header)?;
            self.put(data)?;
        }
        let mut moov = Vec::new();
        self.moov(&mut moov, false, chapters.as_ref().map(|(_, c)| c), &|o| o);
        // fast start in the room kept for it: the index before the media, nothing moved (what's
        // left of the room stays free)
        let media: u64 = self.segments.iter().map(|s| s.1).sum();
        let room = self.room_at.filter(|_| {
            let left = INDEX_ROOM.checked_sub(moov.len() as u64);
            media >= INDEX_ROOM * ROOM_SHARE && left.is_some_and(|l| l == 0 || l >= 8)
        });
        if let Some(at) = room {
            let left = INDEX_ROOM - moov.len() as u64;
            if left > 0 {
                moov.u32(left as u32);
                moov.bytes(b"free");
            }
            self.file.seek(SeekFrom::Start(at))?;
            self.file.write_all(&moov)?;
        } else {
            self.put(&moov)?;
        }
        // a file copied once more for fast start is made durable as the copy (this one goes)
        let copied = self.options.fast_start && room.is_none();
        if !copied {
            self.file.sync_data()?;
        }
        // the recording-time headers become free space: the new index is the file's
        let moofs = std::mem::take(&mut self.moofs);
        for at in std::iter::once(self.init_moov_at).chain(moofs) {
            self.file.seek(SeekFrom::Start(at + 4))?;
            self.file.write_all(b"free")?;
        }
        self.file.seek(SeekFrom::Start(self.pos))?;
        if copied {
            return self.fast_start(chapters.as_ref());
        }
        self.file.sync_all()?;
        Ok(self.pos)
    }
}

impl Mp4Writer {
    /// The finished file again as `ftyp`, `moov`, one `mdat`: the media copied across in its
    /// order and every chunk offset moved with it. Written beside the file and renamed over it,
    /// so a failure leaves the first file whole.
    fn fast_start(&mut self, chapters: Option<&(Vec<u8>, Chapters)>) -> Result<u64, Error> {
        let mut segments = std::mem::take(&mut self.segments);
        if let Some((data, c)) = chapters {
            segments.push((c.offset, data.len() as u64));
        }
        let chapters = chapters.map(|(_, c)| c);
        let total: u64 = segments.iter().map(|s| s.1).sum();
        let mdat_header: u64 = if total + 8 > u32::MAX as u64 { 16 } else { 8 };
        let mut head = Vec::new();
        self.ftyp(&mut head);
        // the index's size doesn't depend on the offsets it holds (they are always 64-bit)
        let mut probe = Vec::new();
        self.moov(&mut probe, false, chapters, &|o| o);
        let base = head.len() as u64 + probe.len() as u64 + mdat_header;
        let mut starts = Vec::with_capacity(segments.len());
        let mut acc = 0u64;
        for s in &segments {
            starts.push(acc);
            acc += s.1;
        }
        let remap = |off: u64| -> u64 {
            let k = segments.partition_point(|s| s.0 <= off).saturating_sub(1);
            base + starts[k] + off.saturating_sub(segments[k].0)
        };
        let mut moov = Vec::with_capacity(probe.len());
        self.moov(&mut moov, false, chapters, &remap);
        debug_assert_eq!(moov.len(), probe.len());

        let tmp = self.path.with_extension("faststart.tmp");
        let result = (|| -> Result<u64, Error> {
            let mut src = File::open(&self.path)?;
            let mut out = BufWriter::with_capacity(1 << 20, File::create(&tmp)?);
            out.write_all(&head)?;
            out.write_all(&moov)?;
            if mdat_header == 16 {
                out.write_all(&1u32.to_be_bytes())?;
                out.write_all(b"mdat")?;
                out.write_all(&(total + 16).to_be_bytes())?;
            } else {
                out.write_all(&((total + 8) as u32).to_be_bytes())?;
                out.write_all(b"mdat")?;
            }
            for &(at, len) in &segments {
                src.seek(SeekFrom::Start(at))?;
                std::io::copy(&mut (&mut src).take(len), &mut out)?;
            }
            let file = out.into_inner().map_err(|e| e.into_error())?;
            file.sync_all()?;
            drop(src);
            Ok(file.metadata()?.len())
        })();
        match result {
            Ok(len) => {
                // the old handle must be closed before the new file takes its name
                self.file = File::open(&tmp)?;
                std::fs::rename(&tmp, &self.path)?;
                self.pos = len;
                Ok(len)
            }
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                Err(e)
            }
        }
    }
}

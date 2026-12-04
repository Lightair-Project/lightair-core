//! MPEG-2 (and MPEG-1) video for DXVA decoding (off-host VLD), from ISO/IEC 13818-2 (and
//! 11172-2) and DXVA 1.0's picture parameters, quantisation matrices and slice information, as
//! Direct3D 11's MPEG-2 decoder profiles take them.
//!
//! Lightair reads the sequence header and its extensions, the GOP and picture headers and each
//! slice's start (its position, quantiser and first macroblock address, which give the slice's
//! macroblock count). Pictures come out in the classic order: B pictures at once, each I or P
//! picture when the next one is decoded. Field pictures go two to a surface.

use super::structs::{PictureParameters, Pod, QmatrixData, SliceInfo};
use super::{Bitstream, BufferKind, Codec, DecodeJob, Rect, Shown, Step, StreamFormat, Surfaces, dxgi, profile};
use crate::headers::bits::BitReader;
use crate::packet::{Colour, Packet, Track};
use crate::{Error, Result};

/// The zig-zag scan: `ZIGZAG[i]` is the raster position of the `i`th coefficient sent.
const ZIGZAG: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20, 13, 6, 7, 14, 21,
    28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59, 52, 45, 38, 31, 39, 46, 53, 60, 61, 54,
    47, 55, 62, 63,
];

/// The default intra matrix, in raster order (6.3.11).
const DEFAULT_INTRA: [u8; 64] = [
    8, 16, 19, 22, 26, 27, 29, 34, 16, 16, 22, 24, 27, 29, 34, 37, 19, 22, 26, 27, 29, 34, 34, 38, 22, 22, 26, 27, 29,
    34, 37, 40, 22, 26, 27, 29, 32, 35, 40, 48, 26, 27, 29, 32, 35, 40, 48, 58, 26, 27, 29, 34, 38, 46, 56, 69, 27, 29,
    35, 38, 46, 56, 69, 83,
];

/// A quantiser matrix in the order the bitstream sends it (zig-zag).
type Matrix = [u8; 64];

fn default_intra() -> Matrix {
    std::array::from_fn(|i| DEFAULT_INTRA[ZIGZAG[i]])
}

fn read_matrix(r: &mut BitReader) -> Option<Matrix> {
    let mut m = [0u8; 64];
    for v in m.iter_mut() {
        *v = r.u8(8)?;
    }
    Some(m)
}

/// What the sequence header and its extensions say.
#[derive(Debug, Clone, PartialEq)]
pub struct Sequence {
    pub width: u32,
    pub height: u32,
    /// MPEG-2 (a sequence extension follows the header); MPEG-1 otherwise.
    pub mpeg2: bool,
    pub progressive_sequence: bool,
    pub chroma_format: u8,
    pub colour: Option<Colour>,
    /// Intra luma, non-intra luma, intra chroma, non-intra chroma.
    pub matrices: [Matrix; 4],
}

impl Sequence {
    pub fn mb_width(&self) -> u32 {
        self.width.div_ceil(16)
    }

    /// Macroblock rows of a frame.
    pub fn mb_height(&self) -> u32 {
        if self.mpeg2 && !self.progressive_sequence { 2 * self.height.div_ceil(32) } else { self.height.div_ceil(16) }
    }
}

/// A picture header and its coding extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PictureHeader {
    pub temporal_reference: u16,
    /// 1 I, 2 P, 3 B.
    pub coding_type: u8,
    pub f_code: [[u8; 2]; 2],
    pub intra_dc_precision: u8,
    /// 1 top field, 2 bottom field, 3 frame.
    pub structure: u8,
    pub top_field_first: bool,
    pub frame_pred_frame_dct: bool,
    pub concealment_motion_vectors: bool,
    pub q_scale_type: bool,
    pub intra_vlc_format: bool,
    pub alternate_scan: bool,
    pub repeat_first_field: bool,
    pub chroma_420_type: bool,
    pub progressive_frame: bool,
}

/// Parses a sequence header (after its start code); matrices not loaded are the defaults.
pub fn parse_sequence_header(data: &[u8]) -> Option<Sequence> {
    let mut r = BitReader::new(data);
    let width = r.u32(12)?;
    let height = r.u32(12)?;
    r.skip(4 + 4 + 18 + 1 + 10 + 1)?;
    let intra = if r.bit()? { read_matrix(&mut r)? } else { default_intra() };
    let non_intra = if r.bit()? { read_matrix(&mut r)? } else { [16; 64] };
    Some(Sequence {
        width,
        height,
        mpeg2: false,
        progressive_sequence: true,
        chroma_format: 1,
        colour: None,
        matrices: [intra, non_intra, intra, non_intra],
    })
}

/// Applies an extension (after its start code) to the sequence or picture.
fn extension(data: &[u8], seq: &mut Sequence, pic: Option<&mut PictureHeader>) -> Option<()> {
    let mut r = BitReader::new(data);
    match r.u8(4)? {
        1 => {
            r.skip(8)?;
            seq.mpeg2 = true;
            seq.progressive_sequence = r.bit()?;
            seq.chroma_format = r.u8(2)?;
            seq.width |= r.u32(2)? << 12;
            seq.height |= r.u32(2)? << 12;
        }
        2 => {
            r.skip(3)?;
            if r.bit()? {
                let (p, t, m) = (r.u8(8)?, r.u8(8)?, r.u8(8)?);
                seq.colour = Some(Colour { primaries: p, transfer: t, matrix: m, full_range: false });
            }
        }
        3 => {
            if r.bit()? {
                let m = read_matrix(&mut r)?;
                seq.matrices[0] = m;
                seq.matrices[2] = m;
            }
            if r.bit()? {
                let m = read_matrix(&mut r)?;
                seq.matrices[1] = m;
                seq.matrices[3] = m;
            }
            if r.bit()? {
                seq.matrices[2] = read_matrix(&mut r)?;
            }
            if r.bit()? {
                seq.matrices[3] = read_matrix(&mut r)?;
            }
        }
        8 => {
            let p = pic?;
            for codes in p.f_code.iter_mut() {
                for code in codes.iter_mut() {
                    *code = r.u8(4)?;
                }
            }
            p.intra_dc_precision = r.u8(2)?;
            p.structure = r.u8(2)?;
            p.top_field_first = r.bit()?;
            p.frame_pred_frame_dct = r.bit()?;
            p.concealment_motion_vectors = r.bit()?;
            p.q_scale_type = r.bit()?;
            p.intra_vlc_format = r.bit()?;
            p.alternate_scan = r.bit()?;
            p.repeat_first_field = r.bit()?;
            p.chroma_420_type = r.bit()?;
            p.progressive_frame = r.bit()?;
        }
        _ => {}
    }
    Some(())
}

/// Parses a picture header (after its start code). Without a coding extension (MPEG-1) the
/// picture is a progressive frame and its f_codes come from the header.
pub fn parse_picture_header(data: &[u8]) -> Option<PictureHeader> {
    let mut r = BitReader::new(data);
    let temporal_reference = r.u16(10)?;
    let coding_type = r.u8(3)?;
    r.skip(16)?;
    let mut f_code = [[15u8; 2]; 2];
    if matches!(coding_type, 2 | 3) {
        r.skip(1)?;
        let f = r.u8(3)?;
        f_code[0] = [f, f];
    }
    if coding_type == 3 {
        r.skip(1)?;
        let f = r.u8(3)?;
        f_code[1] = [f, f];
    }
    Some(PictureHeader {
        temporal_reference,
        coding_type,
        f_code,
        intra_dc_precision: 0,
        structure: 3,
        top_field_first: false,
        frame_pred_frame_dct: true,
        concealment_motion_vectors: false,
        q_scale_type: false,
        intra_vlc_format: false,
        alternate_scan: false,
        repeat_first_field: false,
        chroma_420_type: true,
        progressive_frame: true,
    })
}

/// `macroblock_address_increment` codes (Table B.1): (length, code, increment); 0 is the escape
/// (adds 33).
const MBA: [(u32, u32, u32); 34] = [
    (1, 0b1, 1),
    (3, 0b011, 2),
    (3, 0b010, 3),
    (4, 0b0011, 4),
    (4, 0b0010, 5),
    (5, 0b00011, 6),
    (5, 0b00010, 7),
    (7, 0b0000111, 8),
    (7, 0b0000110, 9),
    (8, 0b00001011, 10),
    (8, 0b00001010, 11),
    (8, 0b00001001, 12),
    (8, 0b00001000, 13),
    (8, 0b00000111, 14),
    (8, 0b00000110, 15),
    (10, 0b0000010111, 16),
    (10, 0b0000010110, 17),
    (10, 0b0000010101, 18),
    (10, 0b0000010100, 19),
    (10, 0b0000010011, 20),
    (10, 0b0000010010, 21),
    (11, 0b00000100011, 22),
    (11, 0b00000100010, 23),
    (11, 0b00000100001, 24),
    (11, 0b00000100000, 25),
    (11, 0b00000011111, 26),
    (11, 0b00000011110, 27),
    (11, 0b00000011101, 28),
    (11, 0b00000011100, 29),
    (11, 0b00000011011, 30),
    (11, 0b00000011010, 31),
    (11, 0b00000011001, 32),
    (11, 0b00000011000, 33),
    (11, 0b00000001000, 0),
];

/// The first macroblock's address increment.
fn address_increment(r: &mut BitReader) -> Option<u32> {
    let mut total = 0;
    for _ in 0..64 {
        let mut peek = r.clone();
        let avail = peek.remaining().min(11) as u32;
        let bits = (peek.bits(avail)? as u32) << (11 - avail);
        let &(len, _, value) = MBA.iter().find(|&&(len, code, _)| bits >> (11 - len) == code)?;
        r.skip(len as usize)?;
        if value == 0 {
            total += 33;
        } else {
            return Some(total + value);
        }
    }
    None
}

/// A slice's start: where its first macroblock is, its quantiser, and where its macroblocks
/// start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SliceStart {
    pub row: u32,
    pub column: u32,
    pub quantiser_scale_code: u8,
    /// Bits from the start code to the first macroblock's data.
    pub header_bits: u32,
}

/// Parses a slice's start: `code` is its start code's last byte, `data` what follows the start
/// code.
pub fn parse_slice(code: u8, data: &[u8], seq: &Sequence) -> Option<SliceStart> {
    let mut r = BitReader::new(data);
    let mut row = code as u32 - 1;
    if seq.height > 2800 {
        row += r.u32(3)? << 7;
    }
    let quantiser_scale_code = r.u8(5)?;
    if r.clone().bit()? {
        r.skip(1 + 1 + 7)?;
        while r.clone().bit()? {
            r.skip(9)?;
        }
    }
    r.skip(1)?;
    let header_bits = 32 + r.position() as u32;
    let column = address_increment(&mut r)? - 1;
    Some(SliceStart { row, column, quantiser_scale_code, header_bits })
}

/// The start codes of a packet: (code, offset of the `00 00 01`, end).
fn start_codes(data: &[u8]) -> Vec<(u8, usize, usize)> {
    let mut at = Vec::new();
    let mut i = 0;
    while i + 4 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            at.push((data[i + 3], i));
            i += 4;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(at.len());
    for (k, &(code, start)) in at.iter().enumerate() {
        let end = at.get(k + 1).map_or(data.len(), |n| n.1);
        out.push((code, start, end));
    }
    out
}

/// A picture being collected from its slices.
struct Building {
    header: PictureHeader,
    bitstream: Bitstream,
    slices: Vec<(SliceStart, u32, u32)>,
    pts: i64,
    duration: i64,
}

/// MPEG-2's DXVA codec.
pub struct Mpeg2 {
    seq: Option<Sequence>,
    /// The track's picture size, for a decoder made before the first sequence header.
    size: (u32, u32),
    track_colour: Colour,
    format: Option<StreamFormat>,
    surfaces: Surfaces,
    /// The older and newer anchor (I or P) surfaces, and whether the newer one is still to be
    /// shown (with its time).
    anchors: [Option<u8>; 2],
    newest_unshown: Option<Shown>,
    /// The first field of a frame, waiting for its second: (surface, its picture, pts).
    open_field: Option<(u8, PictureHeader, i64, i64)>,
    closed_gop: bool,
    need_sync: bool,
    building: Option<Building>,
}

impl Mpeg2 {
    pub fn new(track: &Track) -> Result<Mpeg2> {
        if let Some(v) = &track.video
            && v.chroma_shift != (1, 1)
        {
            return Err(Error::NoDecoder("MPEG-2 4:2:2".into()));
        }
        Ok(Mpeg2 {
            seq: None,
            size: track.video.as_ref().map_or((0, 0), |v| (v.width, v.height)),
            track_colour: track.video.as_ref().map(|v| v.colour).unwrap_or_default(),
            format: None,
            surfaces: Surfaces::new(0),
            anchors: [None, None],
            newest_unshown: None,
            open_field: None,
            closed_gop: false,
            need_sync: true,
            building: None,
        })
    }

    fn finish(&mut self, steps: &mut Vec<Step>) {
        let Some(b) = self.building.take() else { return };
        if let Err(e) = self.decode_picture(b, steps) {
            tracing::debug!("MPEG-2 picture skipped: {e}");
        }
    }

    fn decode_picture(&mut self, b: Building, steps: &mut Vec<Step>) -> Result<()> {
        let seq =
            self.seq.clone().ok_or_else(|| Error::Invalid("MPEG-2: a picture before a sequence header".into()))?;
        if b.slices.is_empty() {
            return Ok(());
        }
        let p = b.header;
        let field = p.structure != 3;
        let second = field
            && self
                .open_field
                .as_ref()
                .is_some_and(|(_, first, _, _)| first.structure != p.structure && first.structure != 3);
        if self.need_sync {
            if p.coding_type != 1 {
                return Ok(());
            }
            self.need_sync = false;
        }
        // B pictures need two anchors (one after a closed GOP's I picture)
        let (fw, bw) = match p.coding_type {
            3 => match self.anchors {
                [Some(old), Some(new)] => (Some(old), Some(new)),
                [None, Some(new)] if self.closed_gop => (Some(new), Some(new)),
                _ => return Ok(()),
            },
            _ => (self.anchors[1], None),
        };

        let surface = match (second, &self.open_field) {
            (true, Some((s, _, _, _))) => *s,
            _ => {
                if let Some((s, first, pts, dur)) = self.open_field.take() {
                    // an unpaired field: its frame finished as it is
                    self.frame_done(s, first.coding_type, pts, dur, steps);
                }
                self.surfaces.take().ok_or_else(|| Error::Invalid("MPEG-2: every surface is in use".into()))?
            }
        };

        let mut pp = PictureParameters::zeroed();
        pp.w_decoded_picture_index = surface as u16;
        let intra = p.coding_type == 1;
        let fw_index = match fw {
            Some(f) if f != surface => f as u16,
            // the second field of a frame whose first field is the only reference
            _ if !intra => surface as u16,
            _ => 0xffff,
        };
        pp.w_forward_ref_picture_index = if intra { 0xffff } else { fw_index };
        pp.w_backward_ref_picture_index = bw.map_or(0xffff, |b| b as u16);
        pp.w_pic_width_in_mb_minus1 = (seq.mb_width() - 1) as u16;
        let rows = if field { seq.mb_height() / 2 } else { seq.mb_height() };
        pp.w_pic_height_in_mb_minus1 = (rows - 1) as u16;
        pp.b_macroblock_width_minus1 = 15;
        pp.b_macroblock_height_minus1 = 15;
        pp.b_block_width_minus1 = 7;
        pp.b_block_height_minus1 = 7;
        pp.b_bpp_minus1 = 7;
        pp.b_pic_structure = p.structure;
        pp.b_second_field = second as u8;
        pp.b_pic_intra = intra as u8;
        pp.b_pic_backward_prediction = (p.coding_type == 3) as u8;
        pp.b_chroma_format = seq.chroma_format.max(1);
        pp.b_pic_scan_fixed = 1;
        pp.b_pic_scan_method = p.alternate_scan as u8;
        pp.w_bitstream_fcodes = (p.f_code[0][0] as u16) << 12
            | (p.f_code[0][1] as u16) << 8
            | (p.f_code[1][0] as u16) << 4
            | p.f_code[1][1] as u16;
        pp.w_bitstream_pce_elements = (p.intra_dc_precision as u16) << 14
            | (p.structure as u16) << 12
            | (p.top_field_first as u16) << 11
            | (p.frame_pred_frame_dct as u16) << 10
            | (p.concealment_motion_vectors as u16) << 9
            | (p.q_scale_type as u16) << 8
            | (p.intra_vlc_format as u16) << 7
            | (p.alternate_scan as u16) << 6
            | (p.repeat_first_field as u16) << 5
            | (p.chroma_420_type as u16) << 4
            | (p.progressive_frame as u16) << 3;

        let mut qm = QmatrixData::zeroed();
        qm.b_new_qmatrix = [1; 4];
        qm.qmatrix = seq.matrices.map(|m| m.map(u16::from));

        let total = seq.mb_width() * rows;
        let mut slices: Vec<SliceInfo> = Vec::with_capacity(b.slices.len());
        for (k, (s, at, len)) in b.slices.iter().enumerate() {
            let address = s.row * seq.mb_width() + s.column;
            let next = b.slices.get(k + 1).map_or(total, |(n, _, _)| n.row * seq.mb_width() + n.column);
            slices.push(SliceInfo {
                w_horizontal_position: s.column as u16,
                w_vertical_position: s.row as u16,
                dw_slice_bits_in_buffer: len * 8,
                dw_slice_data_location: *at,
                b_start_code_bit_offset: 0,
                b_reserved_bits: 0,
                w_mb_bit_offset: s.header_bits as u16,
                w_number_mbs_in_slice: next.saturating_sub(address).max(1) as u16,
                w_quantizer_scale_code: s.quantiser_scale_code as u16,
                w_bad_slice_chopping: 0,
            });
        }
        steps.push(Step::Decode(DecodeJob {
            surface,
            buffers: vec![
                (BufferKind::PictureParameters, pp.bytes().to_vec()),
                (BufferKind::InverseQuantization, qm.bytes().to_vec()),
                (BufferKind::SliceControl, slices.iter().flat_map(|s| s.bytes().to_vec()).collect()),
                (BufferKind::Bitstream, b.bitstream.finish()),
            ],
            mbs: total,
        }));

        if field && !second {
            self.open_field = Some((surface, p, b.pts, b.duration));
            return Ok(());
        }
        let (pts, duration) = match self.open_field.take() {
            Some((_, _, pts, dur)) if second => (pts, if b.pts != pts { dur + b.duration } else { dur }),
            _ => (b.pts, b.duration),
        };
        self.frame_done(surface, p.coding_type, pts, duration, steps);
        Ok(())
    }

    /// A whole frame is decoded: B frames are shown at once; an anchor shows the one before it
    /// and replaces the older of the two kept.
    fn frame_done(&mut self, surface: u8, coding_type: u8, pts: i64, duration: i64, steps: &mut Vec<Step>) {
        if coding_type == 3 {
            steps.push(Step::Show(Shown { surface, pts, duration }));
            self.surfaces.free(surface);
            return;
        }
        if let Some(prev) = self.newest_unshown.take() {
            steps.push(Step::Show(prev));
        }
        if let Some(old) = self.anchors[0] {
            self.surfaces.free(old);
        }
        self.anchors = [self.anchors[1], Some(surface)];
        self.newest_unshown = Some(Shown { surface, pts, duration });
    }

    fn stream_format(&self, seq: &Sequence) -> StreamFormat {
        let mut colour = seq.colour.unwrap_or(Colour::UNSPECIFIED);
        colour.full_range = self.track_colour.full_range;
        StreamFormat {
            profiles: if seq.mpeg2 {
                vec![profile::MPEG2_VLD, profile::MPEG2AND1_VLD]
            } else {
                vec![profile::MPEG2AND1_VLD, profile::MPEG1_VLD]
            },
            formats: vec![dxgi::NV12],
            bitstream_raw: 1,
            width: seq.mb_width() * 16,
            height: seq.mb_height() * 16,
            visible: Rect { x: 0, y: 0, width: seq.width, height: seq.height },
            surfaces: 5,
            bit_depth: 8,
            chroma_shift: (1, 1),
            colour,
        }
    }

    fn show_all(&mut self, steps: &mut Vec<Step>) {
        if let Some((s, first, pts, dur)) = self.open_field.take() {
            self.frame_done(s, first.coding_type, pts, dur, steps);
        }
        if let Some(prev) = self.newest_unshown.take() {
            steps.push(Step::Show(prev));
        }
    }
}

impl Codec for Mpeg2 {
    fn name(&self) -> &'static str {
        "MPEG-2"
    }

    fn send(&mut self, packet: &Packet, steps: &mut Vec<Step>) -> Result<()> {
        let data = &packet.data;
        for (code, start, end) in start_codes(data) {
            let body = &data[start + 4..end];
            match code {
                0xb3 => {
                    self.finish(steps);
                    if let Some(mut s) = parse_sequence_header(body) {
                        // extensions follow; MPEG-1 until a sequence extension says otherwise
                        if let Some(old) = &self.seq
                            && old.width == s.width
                            && old.height == s.height
                        {
                            s.mpeg2 = old.mpeg2;
                            s.progressive_sequence = old.progressive_sequence;
                            s.chroma_format = old.chroma_format;
                            s.colour = old.colour;
                        }
                        self.seq = Some(s);
                    }
                }
                0xb5 => {
                    let Some(seq) = self.seq.as_mut() else { continue };
                    let pic = self.building.as_mut().map(|b| &mut b.header);
                    let _ = extension(body, seq, pic);
                }
                0xb8 => {
                    self.finish(steps);
                    let mut r = BitReader::new(body);
                    if r.skip(25).is_some() {
                        self.closed_gop = r.bit().unwrap_or(false);
                    }
                }
                0x00 => {
                    self.finish(steps);
                    let Some(header) = parse_picture_header(body) else { continue };
                    self.building = Some(Building {
                        header,
                        bitstream: Bitstream::default(),
                        slices: Vec::new(),
                        pts: packet.pts,
                        duration: packet.duration,
                    });
                }
                0x01..=0xaf => {
                    let Some(seq) = self.seq.clone() else { continue };
                    // the decoder is (re)made at the first slice of a new sequence
                    let format = self.stream_format(&seq);
                    if self
                        .format
                        .as_ref()
                        .is_none_or(|f| StreamFormat { colour: format.colour, ..f.clone() } != format)
                    {
                        if seq.chroma_format != 1 {
                            return Err(Error::NoDecoder("MPEG-2 4:2:2".into()));
                        }
                        let pending = self.building.take();
                        self.show_all(steps);
                        self.anchors = [None, None];
                        self.surfaces = Surfaces::new(format.surfaces);
                        steps.push(Step::Configure(format.clone()));
                        self.format = Some(format);
                        self.building = pending;
                    }
                    let Some(b) = self.building.as_mut() else { continue };
                    let Some(s) = parse_slice(code, body, &seq) else { continue };
                    let at = b.bitstream.push_raw(&data[start..end]);
                    b.slices.push((s, at, (end - start) as u32));
                }
                0xb7 => {
                    self.finish(steps);
                }
                _ => {}
            }
        }
        self.finish(steps);
        Ok(())
    }

    fn flush(&mut self, steps: &mut Vec<Step>) {
        self.finish(steps);
        self.show_all(steps);
    }

    fn initial_format(&self) -> Option<StreamFormat> {
        let (width, height) = self.size;
        if width == 0 || height == 0 {
            return None;
        }
        let seq = Sequence {
            width,
            height,
            mpeg2: true,
            progressive_sequence: false,
            chroma_format: 1,
            colour: None,
            matrices: [[16; 64]; 4],
        };
        Some(self.stream_format(&seq))
    }

    fn reset(&mut self) {
        self.building = None;
        self.open_field = None;
        self.newest_unshown = None;
        self.anchors = [None, None];
        self.surfaces.clear();
        self.need_sync = true;
    }
}

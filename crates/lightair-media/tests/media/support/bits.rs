//! Bit-level writing for the codecs' parameter sets (H.264 and HEVC sequence parameter sets).

#[derive(Default)]
pub struct BitWriter {
    bytes: Vec<u8>,
    used: u32,
}

impl BitWriter {
    pub fn new() -> BitWriter {
        BitWriter::default()
    }

    pub fn bit(&mut self, b: bool) -> &mut Self {
        if self.used == 0 {
            self.bytes.push(0);
        }
        if b {
            *self.bytes.last_mut().unwrap() |= 0x80 >> self.used;
        }
        self.used = (self.used + 1) % 8;
        self
    }

    pub fn bits(&mut self, v: u64, n: u32) -> &mut Self {
        for i in (0..n).rev() {
            self.bit((v >> i) & 1 == 1);
        }
        self
    }

    /// Unsigned Exp-Golomb.
    pub fn ue(&mut self, v: u32) -> &mut Self {
        let x = v as u64 + 1;
        let len = 64 - x.leading_zeros();
        self.bits(0, len - 1);
        self.bits(x, len)
    }

    pub fn se(&mut self, v: i32) -> &mut Self {
        self.ue(if v > 0 { (2 * v - 1) as u32 } else { (-2 * v) as u32 })
    }

    /// How many bits have been written.
    pub fn bit_len(&self) -> usize {
        if self.used == 0 { self.bytes.len() * 8 } else { (self.bytes.len() - 1) * 8 + self.used as usize }
    }

    /// The bytes written so far (the last one padded with zeros).
    pub fn bytes_so_far(&self) -> Vec<u8> {
        self.bytes.clone()
    }

    /// The stop bit and the zeros to the byte boundary, then the bytes with emulation
    /// prevention inserted.
    pub fn finish_rbsp(&mut self) -> Vec<u8> {
        self.bit(true);
        while self.used != 0 {
            self.bit(false);
        }
        escape(&self.bytes)
    }
}

/// Inserts the `03` byte after two zeros that a NAL unit's payload would otherwise carry.
pub fn escape(rbsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut zeros = 0;
    for &b in rbsp {
        if zeros >= 2 && b <= 3 {
            out.push(3);
            zeros = 0;
        }
        out.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    out
}

/// What the VUI of an H.264 or HEVC SPS says.
#[derive(Clone, Copy, Default)]
pub struct Vui {
    /// `aspect_ratio_idc` (255: the explicit ratio).
    pub aspect: Option<(u8, u16, u16)>,
    pub full_range: bool,
    /// Primaries, transfer, matrix.
    pub colour: Option<(u8, u8, u8)>,
    /// `num_units_in_tick`, `time_scale`.
    pub timing: Option<(u32, u32)>,
    pub reorder: Option<u32>,
}

/// An H.264 sequence parameter set NAL unit (with its header byte).
pub struct H264Sps {
    pub profile: u8,
    pub level: u8,
    /// 0..=3, written for the High profiles only.
    pub chroma_format: u32,
    pub bit_depth: u32,
    pub width_mbs: u32,
    pub height_mbs: u32,
    /// Bottom crop in units of two luma rows (4:2:0).
    pub crop_bottom: u32,
    pub vui: Option<Vui>,
}

impl H264Sps {
    pub fn high_1080p() -> H264Sps {
        H264Sps {
            profile: 100,
            level: 40,
            chroma_format: 1,
            bit_depth: 8,
            width_mbs: 120,
            height_mbs: 68,
            crop_bottom: 4,
            vui: None,
        }
    }

    pub fn nal(&self) -> Vec<u8> {
        let mut w = BitWriter::new();
        w.bits(self.profile as u64, 8).bits(0, 8).bits(self.level as u64, 8).ue(0);
        if matches!(self.profile, 100 | 110 | 122 | 244) {
            w.ue(self.chroma_format);
            if self.chroma_format == 3 {
                w.bit(false);
            }
            w.ue(self.bit_depth - 8).ue(self.bit_depth - 8).bit(false).bit(false);
        }
        w.ue(0); // log2_max_frame_num_minus4
        w.ue(0).ue(0); // poc type 0, log2_max_poc_lsb_minus4
        w.ue(4).bit(false); // max_num_ref_frames, gaps
        w.ue(self.width_mbs - 1).ue(self.height_mbs - 1);
        w.bit(true).bit(true); // frame_mbs_only, direct_8x8
        if self.crop_bottom > 0 {
            w.bit(true).ue(0).ue(0).ue(0).ue(self.crop_bottom);
        } else {
            w.bit(false);
        }
        match self.vui {
            None => {
                w.bit(false);
            }
            Some(v) => {
                w.bit(true);
                vui_common(&mut w, &v);
                // nal_hrd, vcl_hrd, pic_struct_present
                w.bit(false).bit(false).bit(false);
                match v.reorder {
                    Some(r) => {
                        w.bit(true).bit(true).ue(0).ue(0).ue(16).ue(16).ue(r).ue(r.max(1));
                    }
                    None => {
                        w.bit(false);
                    }
                }
            }
        }
        let mut nal = vec![0x67];
        nal.extend(w.finish_rbsp());
        nal
    }
}

/// The part of the VUI both codecs share, up to and including the timing information. H.264
/// puts `fixed_frame_rate_flag` after the timing; HEVC puts its `poc_proportional` flag there
/// (both are one bit, written here).
fn vui_common(w: &mut BitWriter, v: &Vui) {
    match v.aspect {
        Some((idc, sw, sh)) => {
            w.bit(true).bits(idc as u64, 8);
            if idc == 255 {
                w.bits(sw as u64, 16).bits(sh as u64, 16);
            }
        }
        None => {
            w.bit(false);
        }
    }
    w.bit(false); // overscan_info_present
    if v.colour.is_some() || v.full_range {
        w.bit(true).bits(5, 3).bit(v.full_range);
        match v.colour {
            Some((p, t, m)) => {
                w.bit(true).bits(p as u64, 8).bits(t as u64, 8).bits(m as u64, 8);
            }
            None => {
                w.bit(false);
            }
        }
    } else {
        w.bit(false);
    }
    w.bit(false); // chroma_loc_info_present
    match v.timing {
        Some((units, scale)) => {
            w.bit(true).bits(units as u64, 32).bits(scale as u64, 32).bit(true);
        }
        None => {
            w.bit(false);
        }
    }
}

/// An H.264 picture parameter set (its content is never read, only carried).
pub fn h264_pps() -> Vec<u8> {
    vec![0x68, 0xEE, 0x3C, 0x80]
}

/// An HEVC Main 10 sequence parameter set NAL unit (with its two header bytes): 4:2:0, 10-bit,
/// 1920 x 1088 cropped to 1080, with the given VUI colour and `reorder` pictures.
pub fn hevc_main10_sps(vui: Vui, reorder: u32) -> Vec<u8> {
    let mut w = BitWriter::new();
    w.bits(0, 4); // vps id
    w.bits(0, 3); // max_sub_layers_minus1
    w.bit(true); // temporal id nesting
    w.bits(0, 2).bit(false).bits(2, 5); // profile space, tier, Main 10
    w.bits(0x6000_0000, 32); // compatibility flags
    w.bits(0x9000_0000_0000, 48); // constraint flags
    w.bits(153, 8); // level 5.1
    w.ue(0); // sps id
    w.ue(1); // 4:2:0
    w.ue(1920).ue(1088);
    w.bit(true).ue(0).ue(0).ue(0).ue(4); // conformance window: bottom 4 * 2 rows
    w.ue(2).ue(2); // 10-bit
    w.ue(4); // log2_max_poc_lsb_minus4
    w.bit(true); // sub_layer_ordering_info_present
    w.ue(reorder + 2).ue(reorder).ue(0);
    w.ue(0).ue(3).ue(0).ue(3).ue(2).ue(2); // block size ranges, hierarchy depths
    w.bit(false); // scaling lists
    w.bit(true).bit(true); // amp, sao
    w.bit(false); // pcm
    w.ue(0); // short term ref pic sets
    w.bit(false); // long term ref pics
    w.bit(true).bit(true); // temporal mvp, strong intra smoothing
    w.bit(true); // vui present
    match vui.aspect {
        Some((idc, sw, sh)) => {
            w.bit(true).bits(idc as u64, 8);
            if idc == 255 {
                w.bits(sw as u64, 16).bits(sh as u64, 16);
            }
        }
        None => {
            w.bit(false);
        }
    }
    w.bit(false); // overscan
    w.bit(true).bits(5, 3).bit(vui.full_range);
    match vui.colour {
        Some((p, t, m)) => {
            w.bit(true).bits(p as u64, 8).bits(t as u64, 8).bits(m as u64, 8);
        }
        None => {
            w.bit(false);
        }
    }
    w.bit(false); // chroma loc
    w.bit(false).bit(false).bit(false); // neutral chroma, field seq, frame field info
    w.bit(false); // default display window
    match vui.timing {
        Some((units, scale)) => {
            w.bit(true).bits(units as u64, 32).bits(scale as u64, 32);
        }
        None => {
            w.bit(false);
        }
    }
    let mut nal = vec![33 << 1, 1];
    nal.extend(w.finish_rbsp());
    nal
}

pub fn hevc_vps() -> Vec<u8> {
    vec![32 << 1, 1, 0x0C, 0x01, 0xFF, 0xFF]
}

pub fn hevc_pps() -> Vec<u8> {
    vec![34 << 1, 1, 0xC1, 0x72, 0xB4]
}

//! The buffers DXVA decoding takes, laid out byte for byte as Microsoft's `dxva.h` declares them
//! (1-byte packing, as that header sets for every structure here), from the DXVA specifications
//! for H.264/AVC, HEVC, MPEG-2 (DXVA 1.0's MPEG-2 structures, which Direct3D 11 still uses),
//! VP9 (the DXVA specification for VP8 and VP9) and AV1.
//!
//! Bit fields are filled through the `*_flags` helpers: C bit fields in a `USHORT`/`UINT32`
//! are allocated from the least significant bit up by the compilers `dxva.h` is built with.
//! Sizes and offsets are checked at compile time against the header's.

use std::mem::{offset_of, size_of};

/// Plain data that can be handed to the decoder as bytes.
///
/// # Safety
/// Only for `#[repr(C, packed)]` structures of integers (no padding, every bit pattern valid).
pub unsafe trait Pod: Copy + Sized {
    /// All zeros (every structure here starts zeroed: reserved fields must be 0).
    fn zeroed() -> Self {
        // SAFETY: integers only; zero is valid for each.
        unsafe { std::mem::zeroed() }
    }

    /// The structure's bytes, as the decoder reads them.
    fn bytes(&self) -> &[u8] {
        // SAFETY: packed plain data, no padding.
        unsafe { std::slice::from_raw_parts(self as *const Self as *const u8, size_of::<Self>()) }
    }
}

/// `DXVA_PicEntry_H264` / `DXVA_PicEntry_HEVC`: a surface index in the low 7 bits, a flag in the
/// top bit; `0xFF` is "no entry".
pub fn pic_entry(index: u8, flag: bool) -> u8 {
    (index & 0x7f) | if flag { 0x80 } else { 0 }
}

/// An empty `DXVA_PicEntry_*`.
pub const NO_PIC: u8 = 0xff;

// ------------------------------------------------------------------------------------- H.264

/// `DXVA_PicParams_H264` (1040 bytes).
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct PicParamsH264 {
    pub w_frame_width_in_mbs_minus1: u16,
    pub w_frame_height_in_mbs_minus1: u16,
    pub curr_pic: u8,
    pub num_ref_frames: u8,
    /// `field_pic_flag:1, MbaffFrameFlag:1, residual_colour_transform_flag:1,
    /// sp_for_switch_flag:1, chroma_format_idc:2, RefPicFlag:1, constrained_intra_pred_flag:1,
    /// weighted_pred_flag:1, weighted_bipred_idc:2, MbsConsecutiveFlag:1, frame_mbs_only_flag:1,
    /// transform_8x8_mode_flag:1, MinLumaBipredSize8x8Flag:1, IntraPicFlag:1`
    pub w_bit_fields: u16,
    pub bit_depth_luma_minus8: u8,
    pub bit_depth_chroma_minus8: u8,
    pub reserved16_bits: u16,
    pub status_report_feedback_number: u32,
    pub ref_frame_list: [u8; 16],
    pub curr_field_order_cnt: [i32; 2],
    pub field_order_cnt_list: [[i32; 2]; 16],
    pub pic_init_qs_minus26: i8,
    pub chroma_qp_index_offset: i8,
    pub second_chroma_qp_index_offset: i8,
    pub continuation_flag: u8,
    pub pic_init_qp_minus26: i8,
    pub num_ref_idx_l0_active_minus1: u8,
    pub num_ref_idx_l1_active_minus1: u8,
    pub reserved8_bits_a: u8,
    pub frame_num_list: [u16; 16],
    pub used_for_reference_flags: u32,
    pub non_existing_frame_flags: u16,
    pub frame_num: u16,
    pub log2_max_frame_num_minus4: u8,
    pub pic_order_cnt_type: u8,
    pub log2_max_pic_order_cnt_lsb_minus4: u8,
    pub delta_pic_order_always_zero_flag: u8,
    pub direct_8x8_inference_flag: u8,
    pub entropy_coding_mode_flag: u8,
    pub pic_order_present_flag: u8,
    pub num_slice_groups_minus1: u8,
    pub slice_group_map_type: u8,
    pub deblocking_filter_control_present_flag: u8,
    pub redundant_pic_cnt_present_flag: u8,
    pub reserved8_bits_b: u8,
    pub slice_group_change_rate_minus1: u16,
    pub slice_group_map: [u8; 810],
}
unsafe impl Pod for PicParamsH264 {}

/// The values of `DXVA_PicParams_H264::wBitFields`.
#[derive(Debug, Clone, Copy, Default)]
pub struct H264PicFlags {
    pub field_pic: bool,
    pub mbaff_frame: bool,
    pub residual_colour_transform: bool,
    pub sp_for_switch: bool,
    pub chroma_format_idc: u8,
    pub ref_pic: bool,
    pub constrained_intra_pred: bool,
    pub weighted_pred: bool,
    pub weighted_bipred_idc: u8,
    pub mbs_consecutive: bool,
    pub frame_mbs_only: bool,
    pub transform_8x8_mode: bool,
    pub min_luma_bipred_size_8x8: bool,
    pub intra_pic: bool,
}

impl H264PicFlags {
    pub fn bits(self) -> u16 {
        let b = |v: bool, at: u16| (v as u16) << at;
        b(self.field_pic, 0)
            | b(self.mbaff_frame, 1)
            | b(self.residual_colour_transform, 2)
            | b(self.sp_for_switch, 3)
            | ((self.chroma_format_idc as u16 & 3) << 4)
            | b(self.ref_pic, 6)
            | b(self.constrained_intra_pred, 7)
            | b(self.weighted_pred, 8)
            | ((self.weighted_bipred_idc as u16 & 3) << 9)
            | b(self.mbs_consecutive, 11)
            | b(self.frame_mbs_only, 12)
            | b(self.transform_8x8_mode, 13)
            | b(self.min_luma_bipred_size_8x8, 14)
            | b(self.intra_pic, 15)
    }
}

/// `DXVA_Qmatrix_H264` (224 bytes): scaling lists in zig-zag order.
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct QmatrixH264 {
    pub b_scaling_lists_4x4: [[u8; 16]; 6],
    pub b_scaling_lists_8x8: [[u8; 64]; 2],
}
unsafe impl Pod for QmatrixH264 {}

/// `DXVA_Slice_H264_Short` and `DXVA_Slice_HEVC_Short` (10 bytes): where a slice's NAL unit
/// (from its start code) is in the bitstream buffer.
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct SliceShort {
    pub bs_nal_unit_data_location: u32,
    pub slice_bytes_in_buffer: u32,
    pub w_bad_slice_chopping: u16,
}
unsafe impl Pod for SliceShort {}

// -------------------------------------------------------------------------------------- HEVC

/// `DXVA_PicParams_HEVC` (232 bytes).
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct PicParamsHevc {
    pub pic_width_in_min_cbs_y: u16,
    pub pic_height_in_min_cbs_y: u16,
    /// `chroma_format_idc:2, separate_colour_plane_flag:1, bit_depth_luma_minus8:3,
    /// bit_depth_chroma_minus8:3, log2_max_pic_order_cnt_lsb_minus4:4, NoPicReorderingFlag:1,
    /// NoBiPredFlag:1, ReservedBits1:1`
    pub w_format_and_sequence_info_flags: u16,
    pub curr_pic: u8,
    pub sps_max_dec_pic_buffering_minus1: u8,
    pub log2_min_luma_coding_block_size_minus3: u8,
    pub log2_diff_max_min_luma_coding_block_size: u8,
    pub log2_min_transform_block_size_minus2: u8,
    pub log2_diff_max_min_transform_block_size: u8,
    pub max_transform_hierarchy_depth_inter: u8,
    pub max_transform_hierarchy_depth_intra: u8,
    pub num_short_term_ref_pic_sets: u8,
    pub num_long_term_ref_pics_sps: u8,
    pub num_ref_idx_l0_default_active_minus1: u8,
    pub num_ref_idx_l1_default_active_minus1: u8,
    pub init_qp_minus26: i8,
    pub uc_num_delta_pocs_of_ref_rps_idx: u8,
    pub w_num_bits_for_short_term_rps_in_slice: u16,
    pub reserved_bits2: u16,
    /// See [`HevcToolFlags`].
    pub dw_coding_param_tool_flags: u32,
    /// See [`HevcPictureFlags`].
    pub dw_coding_setting_picture_property_flags: u32,
    pub pps_cb_qp_offset: i8,
    pub pps_cr_qp_offset: i8,
    pub num_tile_columns_minus1: u8,
    pub num_tile_rows_minus1: u8,
    pub column_width_minus1: [u16; 19],
    pub row_height_minus1: [u16; 21],
    pub diff_cu_qp_delta_depth: u8,
    pub pps_beta_offset_div2: i8,
    pub pps_tc_offset_div2: i8,
    pub log2_parallel_merge_level_minus2: u8,
    pub curr_pic_order_cnt_val: i32,
    pub ref_pic_list: [u8; 15],
    pub reserved_bits5: u8,
    pub pic_order_cnt_val_list: [i32; 15],
    pub ref_pic_set_st_curr_before: [u8; 8],
    pub ref_pic_set_st_curr_after: [u8; 8],
    pub ref_pic_set_lt_curr: [u8; 8],
    pub reserved_bits6: u16,
    pub reserved_bits7: u16,
    pub status_report_feedback_number: u32,
}
unsafe impl Pod for PicParamsHevc {}

/// `DXVA_PicParams_HEVC_RangeExt` (253 bytes): the HEVC parameters, then range extensions.
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct PicParamsHevcRangeExt {
    pub params: PicParamsHevc,
    /// `transform_skip_rotation_enabled_flag` (bit 0) … `chroma_qp_offset_list_enabled_flag`
    /// (bit 10), in the order of [`HevcRangeFlags`].
    pub dw_range_extension_flags: u16,
    pub diff_cu_chroma_qp_offset_depth: u8,
    pub log2_sao_offset_scale_luma: u8,
    pub log2_sao_offset_scale_chroma: u8,
    pub log2_max_transform_skip_block_size_minus2: u8,
    pub cb_qp_offset_list: [i8; 6],
    pub cr_qp_offset_list: [i8; 6],
    pub chroma_qp_offset_list_len_minus1: u8,
    pub reserved_bits9: u16,
}
unsafe impl Pod for PicParamsHevcRangeExt {}

/// `wFormatAndSequenceInfoFlags` of [`PicParamsHevc`].
pub fn hevc_format_flags(
    chroma_format_idc: u8,
    separate_colour_plane: bool,
    bit_depth_luma_minus8: u8,
    bit_depth_chroma_minus8: u8,
    log2_max_poc_lsb_minus4: u8,
    no_pic_reordering: bool,
    no_bi_pred: bool,
) -> u16 {
    (chroma_format_idc as u16 & 3)
        | (separate_colour_plane as u16) << 2
        | (bit_depth_luma_minus8 as u16 & 7) << 3
        | (bit_depth_chroma_minus8 as u16 & 7) << 6
        | (log2_max_poc_lsb_minus4 as u16 & 15) << 9
        | (no_pic_reordering as u16) << 13
        | (no_bi_pred as u16) << 14
}

/// `dwCodingParamToolFlags` of [`PicParamsHevc`].
#[derive(Debug, Clone, Copy, Default)]
pub struct HevcToolFlags {
    pub scaling_list_enabled: bool,
    pub amp_enabled: bool,
    pub sample_adaptive_offset_enabled: bool,
    pub pcm_enabled: bool,
    pub pcm_sample_bit_depth_luma_minus1: u8,
    pub pcm_sample_bit_depth_chroma_minus1: u8,
    pub log2_min_pcm_luma_coding_block_size_minus3: u8,
    pub log2_diff_max_min_pcm_luma_coding_block_size: u8,
    pub pcm_loop_filter_disabled: bool,
    pub long_term_ref_pics_present: bool,
    pub sps_temporal_mvp_enabled: bool,
    pub strong_intra_smoothing_enabled: bool,
    pub dependent_slice_segments_enabled: bool,
    pub output_flag_present: bool,
    pub num_extra_slice_header_bits: u8,
    pub sign_data_hiding_enabled: bool,
    pub cabac_init_present: bool,
}

impl HevcToolFlags {
    pub fn bits(self) -> u32 {
        let b = |v: bool, at: u32| (v as u32) << at;
        b(self.scaling_list_enabled, 0)
            | b(self.amp_enabled, 1)
            | b(self.sample_adaptive_offset_enabled, 2)
            | b(self.pcm_enabled, 3)
            | (self.pcm_sample_bit_depth_luma_minus1 as u32 & 15) << 4
            | (self.pcm_sample_bit_depth_chroma_minus1 as u32 & 15) << 8
            | (self.log2_min_pcm_luma_coding_block_size_minus3 as u32 & 3) << 12
            | (self.log2_diff_max_min_pcm_luma_coding_block_size as u32 & 3) << 14
            | b(self.pcm_loop_filter_disabled, 16)
            | b(self.long_term_ref_pics_present, 17)
            | b(self.sps_temporal_mvp_enabled, 18)
            | b(self.strong_intra_smoothing_enabled, 19)
            | b(self.dependent_slice_segments_enabled, 20)
            | b(self.output_flag_present, 21)
            | (self.num_extra_slice_header_bits as u32 & 7) << 22
            | b(self.sign_data_hiding_enabled, 25)
            | b(self.cabac_init_present, 26)
    }
}

/// `dwCodingSettingPicturePropertyFlags` of [`PicParamsHevc`].
#[derive(Debug, Clone, Copy, Default)]
pub struct HevcPictureFlags {
    pub constrained_intra_pred: bool,
    pub transform_skip_enabled: bool,
    pub cu_qp_delta_enabled: bool,
    pub pps_slice_chroma_qp_offsets_present: bool,
    pub weighted_pred: bool,
    pub weighted_bipred: bool,
    pub transquant_bypass_enabled: bool,
    pub tiles_enabled: bool,
    pub entropy_coding_sync_enabled: bool,
    pub uniform_spacing: bool,
    pub loop_filter_across_tiles_enabled: bool,
    pub pps_loop_filter_across_slices_enabled: bool,
    pub deblocking_filter_override_enabled: bool,
    pub pps_deblocking_filter_disabled: bool,
    pub lists_modification_present: bool,
    pub slice_segment_header_extension_present: bool,
    pub irap_pic: bool,
    pub idr_pic: bool,
    pub intra_pic: bool,
}

impl HevcPictureFlags {
    pub fn bits(self) -> u32 {
        let flags = [
            self.constrained_intra_pred,
            self.transform_skip_enabled,
            self.cu_qp_delta_enabled,
            self.pps_slice_chroma_qp_offsets_present,
            self.weighted_pred,
            self.weighted_bipred,
            self.transquant_bypass_enabled,
            self.tiles_enabled,
            self.entropy_coding_sync_enabled,
            self.uniform_spacing,
            self.loop_filter_across_tiles_enabled,
            self.pps_loop_filter_across_slices_enabled,
            self.deblocking_filter_override_enabled,
            self.pps_deblocking_filter_disabled,
            self.lists_modification_present,
            self.slice_segment_header_extension_present,
            self.irap_pic,
            self.idr_pic,
            self.intra_pic,
        ];
        flags.iter().enumerate().fold(0, |acc, (i, &f)| acc | (f as u32) << i)
    }
}

/// `dwRangeExtensionFlags` of [`PicParamsHevcRangeExt`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HevcRangeFlags {
    pub transform_skip_rotation_enabled: bool,
    pub transform_skip_context_enabled: bool,
    pub implicit_rdpcm_enabled: bool,
    pub explicit_rdpcm_enabled: bool,
    pub extended_precision_processing: bool,
    pub intra_smoothing_disabled: bool,
    pub persistent_rice_adaptation_enabled: bool,
    pub high_precision_offsets_enabled: bool,
    pub cabac_bypass_alignment_enabled: bool,
    pub cross_component_prediction_enabled: bool,
    pub chroma_qp_offset_list_enabled: bool,
}

impl HevcRangeFlags {
    pub fn bits(self) -> u16 {
        let flags = [
            self.transform_skip_rotation_enabled,
            self.transform_skip_context_enabled,
            self.implicit_rdpcm_enabled,
            self.explicit_rdpcm_enabled,
            self.extended_precision_processing,
            self.intra_smoothing_disabled,
            self.persistent_rice_adaptation_enabled,
            self.high_precision_offsets_enabled,
            self.cabac_bypass_alignment_enabled,
            self.cross_component_prediction_enabled,
            self.chroma_qp_offset_list_enabled,
        ];
        flags.iter().enumerate().fold(0, |acc, (i, &f)| acc | (f as u16) << i)
    }
}

/// `DXVA_Qmatrix_HEVC` (1000 bytes): `ScalingList[sizeId][matrixId][i]` in coded order, and the
/// DC values of the 16x16 and 32x32 lists.
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct QmatrixHevc {
    pub uc_scaling_lists0: [[u8; 16]; 6],
    pub uc_scaling_lists1: [[u8; 64]; 6],
    pub uc_scaling_lists2: [[u8; 64]; 6],
    pub uc_scaling_lists3: [[u8; 64]; 2],
    pub uc_scaling_list_dc_coef_size_id2: [u8; 6],
    pub uc_scaling_list_dc_coef_size_id3: [u8; 2],
}
unsafe impl Pod for QmatrixHevc {}

// ------------------------------------------------------------------------------------ MPEG-2

/// `DXVA_PictureParameters` (44 bytes), as MPEG-2 off-host VLD decoding fills it.
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct PictureParameters {
    pub w_decoded_picture_index: u16,
    pub w_deblocked_picture_index: u16,
    pub w_forward_ref_picture_index: u16,
    pub w_backward_ref_picture_index: u16,
    pub w_pic_width_in_mb_minus1: u16,
    pub w_pic_height_in_mb_minus1: u16,
    pub b_macroblock_width_minus1: u8,
    pub b_macroblock_height_minus1: u8,
    pub b_block_width_minus1: u8,
    pub b_block_height_minus1: u8,
    pub b_bpp_minus1: u8,
    pub b_pic_structure: u8,
    pub b_second_field: u8,
    pub b_pic_intra: u8,
    pub b_pic_backward_prediction: u8,
    pub b_bidirectional_averaging_mode: u8,
    pub b_mv_precision_and_chroma_relation: u8,
    pub b_chroma_format: u8,
    pub b_pic_scan_fixed: u8,
    pub b_pic_scan_method: u8,
    pub b_pic_readback_requests: u8,
    pub b_rcontrol: u8,
    pub b_pic_spatial_resid8: u8,
    pub b_pic_overflow_blocks: u8,
    pub b_pic_extrapolation: u8,
    pub b_pic_deblocked: u8,
    pub b_pic_deblock_confined: u8,
    pub b_pic_4mv_allowed: u8,
    pub b_pic_obmc: u8,
    pub b_pic_bin_pb: u8,
    pub b_mv_rps: u8,
    pub b_reserved_bits: u8,
    pub w_bitstream_fcodes: u16,
    pub w_bitstream_pce_elements: u16,
    pub b_bitstream_concealment_need: u8,
    pub b_bitstream_concealment_method: u8,
}
unsafe impl Pod for PictureParameters {}

/// `DXVA_QmatrixData` (516 bytes): intra Y, inter Y, intra chroma, inter chroma, each in the
/// order the bitstream sends it (zig-zag scan).
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct QmatrixData {
    pub b_new_qmatrix: [u8; 4],
    pub qmatrix: [[u16; 64]; 4],
}
unsafe impl Pod for QmatrixData {}

/// `DXVA_SliceInfo` (22 bytes): one MPEG-2 slice in the bitstream buffer.
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct SliceInfo {
    pub w_horizontal_position: u16,
    pub w_vertical_position: u16,
    pub dw_slice_bits_in_buffer: u32,
    pub dw_slice_data_location: u32,
    pub b_start_code_bit_offset: u8,
    pub b_reserved_bits: u8,
    pub w_mb_bit_offset: u16,
    pub w_number_mbs_in_slice: u16,
    pub w_quantizer_scale_code: u16,
    pub w_bad_slice_chopping: u16,
}
unsafe impl Pod for SliceInfo {}

// --------------------------------------------------------------------------------------- VP9

/// Packs bit fields declared in this order into an integer, the first in the least significant
/// bits (as the compilers `dxva.h` is built with allocate them): `(value, width)` pairs.
pub fn pack_bits(fields: &[(u32, u32)]) -> u32 {
    let mut v = 0u32;
    let mut at = 0u32;
    for &(value, width) in fields {
        v |= (value & ((1u32 << width) - 1)) << at;
        at += width;
    }
    v
}

/// `DXVA_segmentation_VP9` (83 bytes).
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct SegmentationVp9 {
    /// `enabled:1, update_map:1, temporal_update:1, abs_delta:1`
    pub w_segment_info_flags: u8,
    pub tree_probs: [u8; 7],
    pub pred_probs: [u8; 3],
    pub feature_data: [[i16; 4]; 8],
    pub feature_mask: [u8; 8],
}

/// `DXVA_PicParams_VP9` (208 bytes). Picture entries are `DXVA_PicEntry_VPx` (a surface index
/// in the low 7 bits; `0xFF` is none), as [`pic_entry`] makes them.
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct PicParamsVp9 {
    pub curr_pic: u8,
    pub profile: u8,
    /// `frame_type:1, show_frame:1, error_resilient_mode:1, subsampling_x:1, subsampling_y:1,
    /// extra_plane:1, refresh_frame_context:1, frame_parallel_decoding_mode:1, intra_only:1,
    /// frame_context_idx:2, reset_frame_context:2, allow_high_precision_mv:1`
    pub w_format_and_picture_info_flags: u16,
    pub width: u32,
    pub height: u32,
    pub bit_depth_minus8_luma: u8,
    pub bit_depth_minus8_chroma: u8,
    pub interp_filter: u8,
    pub reserved8_bits: u8,
    pub ref_frame_map: [u8; 8],
    pub ref_frame_coded_width: [u32; 8],
    pub ref_frame_coded_height: [u32; 8],
    pub frame_refs: [u8; 3],
    pub ref_frame_sign_bias: [i8; 4],
    pub filter_level: i8,
    pub sharpness_level: i8,
    /// `mode_ref_delta_enabled:1, mode_ref_delta_update:1, use_prev_in_find_mv_refs:1`
    pub w_control_info_flags: u8,
    pub ref_deltas: [i8; 4],
    pub mode_deltas: [i8; 2],
    pub base_qindex: i16,
    pub y_dc_delta_q: i8,
    pub uv_dc_delta_q: i8,
    pub uv_ac_delta_q: i8,
    pub segments: SegmentationVp9,
    pub log2_tile_cols: u8,
    pub log2_tile_rows: u8,
    pub uncompressed_header_size_byte_aligned: u16,
    pub first_partition_size: u16,
    pub reserved16_bits: u16,
    pub reserved32_bits: u32,
    pub status_report_feedback_number: u32,
}
unsafe impl Pod for PicParamsVp9 {}

// --------------------------------------------------------------------------------------- AV1

/// `DXVA_PicEntry_AV1` (36 bytes): a reference frame as the current frame uses it.
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct PicEntryAv1 {
    pub width: u32,
    pub height: u32,
    /// The global motion parameters (`gm_params`).
    pub wmmat: [i32; 6],
    /// `wminvalid:1, wmtype:2`
    pub global_motion_flags: u8,
    /// An index into `RefFrameMapTextureIndex`, 0xFF for none.
    pub index: u8,
    pub reserved16_bits: u16,
}
unsafe impl Pod for PicEntryAv1 {}

/// `DXVA_PicParams_AV1` (912 bytes), its nested structures flattened in order.
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct PicParamsAv1 {
    pub width: u32,
    pub height: u32,
    pub max_width: u32,
    pub max_height: u32,
    pub curr_pic_texture_index: u8,
    pub superres_denom: u8,
    pub bitdepth: u8,
    pub seq_profile: u8,
    pub tile_cols: u8,
    pub tile_rows: u8,
    pub tile_context_update_id: u16,
    /// Tile widths and heights in superblocks.
    pub tile_widths: [u16; 64],
    pub tile_heights: [u16; 64],
    /// `use_128x128_superblock, intra_edge_filter, interintra_compound, masked_compound,
    /// warped_motion, dual_filter, jnt_comp, screen_content_tools, integer_mv, cdef,
    /// restoration, film_grain, intrabc, high_precision_mv, switchable_motion_mode,
    /// filter_intra, disable_frame_end_update_cdf, disable_cdf_update, reference_mode,
    /// skip_mode, reduced_tx_set, superres` (1 bit each), `tx_mode:2, use_ref_frame_mvs:1,
    /// enable_ref_frame_mvs:1, reference_frame_update:1`
    pub coding_param_tool_flags: u32,
    /// `frame_type:2, show_frame:1, showable_frame:1, subsampling_x:1, subsampling_y:1,
    /// mono_chrome:1`
    pub format_and_picture_info_flags: u8,
    pub primary_ref_frame: u8,
    pub order_hint: u8,
    pub order_hint_bits: u8,
    pub frame_refs: [PicEntryAv1; 7],
    pub ref_frame_map_texture_index: [u8; 8],
    pub lf_filter_level: [u8; 2],
    pub lf_filter_level_u: u8,
    pub lf_filter_level_v: u8,
    pub lf_sharpness_level: u8,
    /// `mode_ref_delta_enabled:1, mode_ref_delta_update:1, delta_lf_multi:1,
    /// delta_lf_present:1`
    pub lf_control_flags: u8,
    pub lf_ref_deltas: [i8; 8],
    pub lf_mode_deltas: [i8; 2],
    pub lf_delta_lf_res: u8,
    pub lf_frame_restoration_type: [u8; 3],
    pub lf_log2_restoration_unit_size: [u16; 3],
    pub lf_reserved16_bits: u16,
    /// `delta_q_present:1, delta_q_res:2`
    pub q_control_flags: u8,
    pub q_base_qindex: u8,
    pub q_y_dc_delta_q: i8,
    pub q_u_dc_delta_q: i8,
    pub q_v_dc_delta_q: i8,
    pub q_u_ac_delta_q: i8,
    pub q_v_ac_delta_q: i8,
    /// Quantiser matrix levels, 0xFF when the frame uses none.
    pub q_qm_y: u8,
    pub q_qm_u: u8,
    pub q_qm_v: u8,
    pub q_reserved16_bits: u16,
    /// `damping:2, bits:2` (damping minus 3)
    pub cdef_control_flags: u8,
    /// `primary:6, secondary:2` each
    pub cdef_y_strengths: [u8; 8],
    pub cdef_uv_strengths: [u8; 8],
    pub interp_filter: u8,
    /// `enabled:1, update_map:1, update_data:1, temporal_update:1`
    pub seg_control_flags: u8,
    pub seg_reserved24_bits: [u8; 3],
    /// `alt_q, alt_lf_y_v, alt_lf_y_h, alt_lf_u, alt_lf_v, ref_frame, skip, globalmv`, a bit each
    pub seg_feature_mask: [u8; 8],
    pub seg_feature_data: [[i16; 8]; 8],
    /// `apply_grain:1, scaling_shift_minus8:2, chroma_scaling_from_luma:1, ar_coeff_lag:2,
    /// ar_coeff_shift_minus6:2, grain_scale_shift:2, overlap_flag:1,
    /// clip_to_restricted_range:1, matrix_coeff_is_identity:1`
    pub fg_control_flags: u16,
    pub fg_grain_seed: u16,
    pub fg_scaling_points_y: [[u8; 2]; 14],
    pub fg_num_y_points: u8,
    pub fg_scaling_points_cb: [[u8; 2]; 10],
    pub fg_num_cb_points: u8,
    pub fg_scaling_points_cr: [[u8; 2]; 10],
    pub fg_num_cr_points: u8,
    /// The coefficients plus 128, as coded.
    pub fg_ar_coeffs_y: [u8; 24],
    pub fg_ar_coeffs_cb: [u8; 25],
    pub fg_ar_coeffs_cr: [u8; 25],
    pub fg_cb_mult: u8,
    pub fg_cb_luma_mult: u8,
    pub fg_cr_mult: u8,
    pub fg_cr_luma_mult: u8,
    pub fg_reserved8_bits: u8,
    pub fg_cb_offset: i16,
    pub fg_cr_offset: i16,
    pub reserved32_bits: u32,
    pub status_report_feedback_number: u32,
}
unsafe impl Pod for PicParamsAv1 {}

/// `DXVA_Tile_AV1` (16 bytes): where one tile's data is in the bitstream buffer.
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct TileAv1 {
    pub data_offset: u32,
    pub data_size: u32,
    pub row: u16,
    pub column: u16,
    pub reserved16_bits: u16,
    /// 0xFF: no anchor frame (large-scale tile decoding isn't used).
    pub anchor_frame: u8,
    pub reserved8_bits: u8,
}
unsafe impl Pod for TileAv1 {}

// VP9 and AV1 sizes and offsets as `dxva.h` (Windows SDK 10.0.26100) lays them out (1-byte
// packing), checked with clang; bit fields as listed above, from bit 0 up.
const _: () = {
    assert!(size_of::<SegmentationVp9>() == 83);
    assert!(size_of::<PicParamsVp9>() == 208);
    assert!(offset_of!(PicParamsVp9, width) == 4);
    assert!(offset_of!(PicParamsVp9, ref_frame_map) == 16);
    assert!(offset_of!(PicParamsVp9, ref_frame_coded_width) == 24);
    assert!(offset_of!(PicParamsVp9, frame_refs) == 88);
    assert!(offset_of!(PicParamsVp9, ref_frame_sign_bias) == 91);
    assert!(offset_of!(PicParamsVp9, w_control_info_flags) == 97);
    assert!(offset_of!(PicParamsVp9, base_qindex) == 104);
    assert!(offset_of!(PicParamsVp9, segments) == 109);
    assert!(offset_of!(PicParamsVp9, log2_tile_cols) == 192);
    assert!(offset_of!(PicParamsVp9, uncompressed_header_size_byte_aligned) == 194);
    assert!(offset_of!(PicParamsVp9, status_report_feedback_number) == 204);
    assert!(size_of::<PicEntryAv1>() == 36);
    assert!(offset_of!(PicEntryAv1, global_motion_flags) == 32);
    assert!(size_of::<PicParamsAv1>() == 912);
    assert!(offset_of!(PicParamsAv1, tile_cols) == 20);
    assert!(offset_of!(PicParamsAv1, tile_widths) == 24);
    assert!(offset_of!(PicParamsAv1, tile_heights) == 152);
    assert!(offset_of!(PicParamsAv1, coding_param_tool_flags) == 280);
    assert!(offset_of!(PicParamsAv1, format_and_picture_info_flags) == 284);
    assert!(offset_of!(PicParamsAv1, frame_refs) == 288);
    assert!(offset_of!(PicParamsAv1, ref_frame_map_texture_index) == 540);
    assert!(offset_of!(PicParamsAv1, lf_filter_level) == 548);
    assert!(offset_of!(PicParamsAv1, lf_ref_deltas) == 554);
    assert!(offset_of!(PicParamsAv1, lf_log2_restoration_unit_size) == 568);
    assert!(offset_of!(PicParamsAv1, q_control_flags) == 576);
    assert!(offset_of!(PicParamsAv1, q_qm_y) == 583);
    assert!(offset_of!(PicParamsAv1, cdef_control_flags) == 588);
    assert!(offset_of!(PicParamsAv1, cdef_uv_strengths) == 597);
    assert!(offset_of!(PicParamsAv1, interp_filter) == 605);
    assert!(offset_of!(PicParamsAv1, seg_control_flags) == 606);
    assert!(offset_of!(PicParamsAv1, seg_feature_mask) == 610);
    assert!(offset_of!(PicParamsAv1, seg_feature_data) == 618);
    assert!(offset_of!(PicParamsAv1, fg_control_flags) == 746);
    assert!(offset_of!(PicParamsAv1, fg_scaling_points_y) == 750);
    assert!(offset_of!(PicParamsAv1, fg_num_y_points) == 778);
    assert!(offset_of!(PicParamsAv1, fg_num_cr_points) == 820);
    assert!(offset_of!(PicParamsAv1, fg_ar_coeffs_y) == 821);
    assert!(offset_of!(PicParamsAv1, fg_ar_coeffs_cr) == 870);
    assert!(offset_of!(PicParamsAv1, fg_cb_offset) == 900);
    assert!(offset_of!(PicParamsAv1, status_report_feedback_number) == 908);
    assert!(size_of::<TileAv1>() == 16);
    assert!(offset_of!(TileAv1, anchor_frame) == 14);
};

// Sizes and offsets as `dxva.h` (Windows SDK 10.0.26100) lays them out with 1-byte packing.
const _: () = {
    assert!(size_of::<PicParamsH264>() == 1040);
    assert!(offset_of!(PicParamsH264, status_report_feedback_number) == 12);
    assert!(offset_of!(PicParamsH264, ref_frame_list) == 16);
    assert!(offset_of!(PicParamsH264, curr_field_order_cnt) == 32);
    assert!(offset_of!(PicParamsH264, field_order_cnt_list) == 40);
    assert!(offset_of!(PicParamsH264, pic_init_qs_minus26) == 168);
    assert!(offset_of!(PicParamsH264, frame_num_list) == 176);
    assert!(offset_of!(PicParamsH264, used_for_reference_flags) == 208);
    assert!(offset_of!(PicParamsH264, frame_num) == 214);
    assert!(offset_of!(PicParamsH264, slice_group_change_rate_minus1) == 228);
    assert!(offset_of!(PicParamsH264, slice_group_map) == 230);
    assert!(size_of::<QmatrixH264>() == 224);
    assert!(size_of::<SliceShort>() == 10);
    assert!(size_of::<PicParamsHevc>() == 232);
    assert!(offset_of!(PicParamsHevc, curr_pic) == 6);
    assert!(offset_of!(PicParamsHevc, w_num_bits_for_short_term_rps_in_slice) == 20);
    assert!(offset_of!(PicParamsHevc, dw_coding_param_tool_flags) == 24);
    assert!(offset_of!(PicParamsHevc, dw_coding_setting_picture_property_flags) == 28);
    assert!(offset_of!(PicParamsHevc, column_width_minus1) == 36);
    assert!(offset_of!(PicParamsHevc, row_height_minus1) == 74);
    assert!(offset_of!(PicParamsHevc, diff_cu_qp_delta_depth) == 116);
    assert!(offset_of!(PicParamsHevc, curr_pic_order_cnt_val) == 120);
    assert!(offset_of!(PicParamsHevc, ref_pic_list) == 124);
    assert!(offset_of!(PicParamsHevc, pic_order_cnt_val_list) == 140);
    assert!(offset_of!(PicParamsHevc, ref_pic_set_st_curr_before) == 200);
    assert!(offset_of!(PicParamsHevc, status_report_feedback_number) == 228);
    assert!(size_of::<PicParamsHevcRangeExt>() == 253);
    assert!(offset_of!(PicParamsHevcRangeExt, dw_range_extension_flags) == 232);
    assert!(offset_of!(PicParamsHevcRangeExt, cb_qp_offset_list) == 238);
    assert!(offset_of!(PicParamsHevcRangeExt, chroma_qp_offset_list_len_minus1) == 250);
    assert!(size_of::<QmatrixHevc>() == 1000);
    assert!(size_of::<PictureParameters>() == 44);
    assert!(offset_of!(PictureParameters, w_bitstream_fcodes) == 38);
    assert!(size_of::<QmatrixData>() == 516);
    assert!(size_of::<SliceInfo>() == 22);
    assert!(offset_of!(SliceInfo, w_mb_bit_offset) == 14);
};

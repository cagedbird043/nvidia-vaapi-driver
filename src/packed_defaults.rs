//! VA parameter descriptions for the parameter-set class a packed configuration leaves to us.
use crate::{gpu, va::*, INVALID, R, UNIMPL};
use nvrm::video::enc::{packed::PackedDefaults, EncConfig};

#[derive(Default)]
pub(super) struct Parameters {
    pub h264_sequence: Option<VAEncSequenceParameterBufferH264>,
    pub h264_picture: Option<VAEncPictureParameterBufferH264>,
    pub hevc_sequence: Option<VAEncSequenceParameterBufferHEVC>,
    pub hevc_picture: Option<VAEncPictureParameterBufferHEVC>,
}
impl Parameters {
    pub fn resolve(&self, cfg: &EncConfig, qp: i32, sequence: bool, picture: bool) -> R<PackedDefaults> {
        let mut defaults = gpu(PackedDefaults::for_config(cfg, qp).map_err(|e| e.to_string()))?;
        match &mut defaults {
            PackedDefaults::H264 { sps, pps } => {
                if let Some(s) = self.h264_sequence.as_ref().filter(|_| sequence) {
                    let f = unsafe { s.seq_fields.bits };
                    if f.seq_scaling_matrix_present_flag() != 0 { return Err(UNIMPL); }
                    sps.id = u32::from(s.seq_parameter_set_id);
                    sps.level_idc = s.level_idc;
                    sps.chroma_format_idc = f.chroma_format_idc();
                    sps.bit_depth_luma_minus8 = u32::from(s.bit_depth_luma_minus8);
                    sps.bit_depth_chroma_minus8 = u32::from(s.bit_depth_chroma_minus8);
                    sps.log2_max_frame_num_minus4 = f.log2_max_frame_num_minus4();
                    sps.pic_order_cnt_type = f.pic_order_cnt_type();
                    sps.log2_max_poc_lsb_minus4 = f.log2_max_pic_order_cnt_lsb_minus4();
                    sps.delta_pic_order_always_zero = f.delta_pic_order_always_zero_flag() != 0;
                    sps.offset_for_non_ref_pic = s.offset_for_non_ref_pic;
                    sps.offset_for_top_to_bottom_field = s.offset_for_top_to_bottom_field;
                    sps.offset_for_ref_frame = s.offset_for_ref_frame[..usize::from(s.num_ref_frames_in_pic_order_cnt_cycle)].to_vec();
                    sps.max_num_ref_frames = s.max_num_ref_frames;
                    sps.frame_mbs_only = f.frame_mbs_only_flag() != 0;
                    sps.mb_adaptive_frame_field = f.mb_adaptive_frame_field_flag() != 0;
                    sps.direct_8x8_inference = f.direct_8x8_inference_flag() != 0;
                    sps.pic_width_in_mbs = u32::from(s.picture_width_in_mbs);
                    sps.pic_height_in_map_units = u32::from(s.picture_height_in_mbs) / if sps.frame_mbs_only { 1 } else { 2 };
                    let (cx, cy) = if sps.chroma_format_idc == 3 { (1, 1) } else { (2, 2) };
                    let cy = cy * if sps.frame_mbs_only { 1 } else { 2 };
                    let scaled = |offset: u32, unit: u32| offset.checked_mul(unit).ok_or(INVALID);
                    sps.crop = if s.frame_cropping_flag != 0 { (scaled(s.frame_crop_left_offset,cx)?, scaled(s.frame_crop_right_offset,cx)?, scaled(s.frame_crop_top_offset,cy)?, scaled(s.frame_crop_bottom_offset,cy)?) } else { (0, 0, 0, 0) };
                    if s.vui_parameters_present_flag != 0 {
                        let v = unsafe { s.vui_fields.bits };
                        sps.vui.aspect_ratio_idc = (v.aspect_ratio_info_present_flag() != 0).then_some(s.aspect_ratio_idc);
                        sps.vui.sar = if v.aspect_ratio_info_present_flag() != 0 { sample_aspect(s.aspect_ratio_idc, s.sar_width, s.sar_height)? } else { [0; 2] };
                        sps.vui.timing = (v.timing_info_present_flag() != 0).then_some((s.num_units_in_tick, s.time_scale, v.fixed_frame_rate_flag() != 0));
                        sps.vui.low_delay_hrd = v.low_delay_hrd_flag() != 0;
                    } else { sps.vui = Default::default(); }
                }
                if let Some(p) = self.h264_picture.as_ref().filter(|_| picture) {
                    let f = unsafe { p.pic_fields.bits };
                    if f.pic_scaling_matrix_present_flag() != 0 { return Err(UNIMPL); }
                    pps.id = u32::from(p.pic_parameter_set_id);
                    pps.sps_id = u32::from(p.seq_parameter_set_id);
                    pps.entropy_coding_mode = f.entropy_coding_mode_flag() != 0;
                    pps.bottom_field_pic_order_in_frame_present = f.pic_order_present_flag() != 0;
                    pps.num_ref_idx_l0_default_active_minus1 = u32::from(p.num_ref_idx_l0_active_minus1);
                    pps.num_ref_idx_l1_default_active_minus1 = u32::from(p.num_ref_idx_l1_active_minus1);
                    pps.weighted_pred = f.weighted_pred_flag() != 0;
                    pps.weighted_bipred_idc = f.weighted_bipred_idc();
                    pps.pic_init_qp_minus26 = i32::from(p.pic_init_qp) - 26;
                    pps.chroma_qp_index_offset = i32::from(p.chroma_qp_index_offset);
                    pps.second_chroma_qp_index_offset = i32::from(p.second_chroma_qp_index_offset);
                    pps.deblocking_filter_control_present = f.deblocking_filter_control_present_flag() != 0;
                    pps.constrained_intra_pred = f.constrained_intra_pred_flag() != 0;
                    pps.redundant_pic_cnt_present = f.redundant_pic_cnt_present_flag() != 0;
                    pps.transform_8x8_mode = f.transform_8x8_mode_flag() != 0;
                }
            }
            PackedDefaults::Hevc { sps, pps } => {
                if let Some(s) = self.hevc_sequence.as_ref().filter(|_| sequence) {
                    let f = unsafe { s.seq_fields.bits };
                    if f.scaling_list_enabled_flag() != 0 || f.hierachical_flag() != 0 || s.ip_period > 1 { return Err(UNIMPL); }
                    sps.profile_idc = u32::from(s.general_profile_idc);
                    sps.encoder.level_idc = Some(s.general_level_idc);
                    sps.encoder.tier = s.general_tier_flag != 0;
                    sps.chroma_format_idc = f.chroma_format_idc();
                    sps.separate_colour_plane = f.separate_colour_plane_flag() != 0;
                    sps.width = u32::from(s.pic_width_in_luma_samples);
                    sps.height = u32::from(s.pic_height_in_luma_samples);
                    let unit = if sps.chroma_format_idc == 3 { 1 } else { 2 };
                    let right = sps.width.checked_sub(cfg.width as u32).ok_or(INVALID)?;
                    let bottom = sps.height.checked_sub(cfg.height as u32).ok_or(INVALID)?;
                    if right % unit != 0 || bottom % unit != 0 { return Err(INVALID); }
                    sps.conf_win = [0, right / unit, 0, bottom / unit];
                    sps.bit_depth_luma = f.bit_depth_luma_minus8() + 8;
                    sps.bit_depth_chroma = f.bit_depth_chroma_minus8() + 8;
                    sps.log2_min_cb = u32::from(s.log2_min_luma_coding_block_size_minus3) + 3;
                    sps.log2_ctb = sps.log2_min_cb + u32::from(s.log2_diff_max_min_luma_coding_block_size);
                    sps.log2_min_tb = u32::from(s.log2_min_transform_block_size_minus2) + 2;
                    sps.log2_max_tb = sps.log2_min_tb + u32::from(s.log2_diff_max_min_transform_block_size);
                    sps.max_th_depth_inter = u32::from(s.max_transform_hierarchy_depth_inter);
                    sps.max_th_depth_intra = u32::from(s.max_transform_hierarchy_depth_intra);
                    sps.amp = f.amp_enabled_flag() != 0;
                    sps.sao = f.sample_adaptive_offset_enabled_flag() != 0;
                    sps.pcm = f.pcm_enabled_flag() != 0;
                    sps.pcm_loop_filter_disabled = f.pcm_loop_filter_disabled_flag() != 0;
                    sps.pcm_bit_depth_luma = s.pcm_sample_bit_depth_luma_minus1 + 1;
                    sps.pcm_bit_depth_chroma = s.pcm_sample_bit_depth_chroma_minus1 + 1;
                    sps.log2_min_pcm_cb = s.log2_min_pcm_luma_coding_block_size_minus3 + 3;
                    sps.log2_max_pcm_cb = s.log2_max_pcm_luma_coding_block_size_minus3 + 3;
                    sps.temporal_mvp = f.sps_temporal_mvp_enabled_flag() != 0;
                    sps.strong_intra_smoothing = f.strong_intra_smoothing_enabled_flag() != 0;
                    if s.vui_parameters_present_flag != 0 {
                        let v = unsafe { s.vui_fields.bits };
                        if v.field_seq_flag() != 0 { return Err(UNIMPL); }
                        sps.encoder.aspect_ratio_idc = (v.aspect_ratio_info_present_flag() != 0).then_some(s.aspect_ratio_idc);
                        sps.encoder.sar = if v.aspect_ratio_info_present_flag() != 0 { sample_aspect(s.aspect_ratio_idc, u32::from(s.sar_width), u32::from(s.sar_height))? } else { [0; 2] };
                        sps.encoder.timing = (v.vui_timing_info_present_flag() != 0).then_some(nvrm::video::hevc::ps::EncoderTiming { num_units_in_tick: s.vui_num_units_in_tick, time_scale: s.vui_time_scale, poc_ticks: None });
                        sps.encoder.vps_timing = sps.encoder.timing.clone();
                    }
                }
                if let Some(p) = self.hevc_picture.as_ref().filter(|_| picture) {
                    let f = unsafe { p.pic_fields.bits };
                    if f.tiles_enabled_flag() != 0 || f.scaling_list_data_present_flag() != 0 { return Err(UNIMPL); }
                    pps.id = u32::from(p.slice_pic_parameter_set_id);
                    pps.dependent_slice_segments_enabled = f.dependent_slice_segments_enabled_flag() != 0;
                    pps.sign_data_hiding = f.sign_data_hiding_enabled_flag() != 0;
                    pps.num_ref_idx_l0_default = u32::from(p.num_ref_idx_l0_default_active_minus1) + 1;
                    pps.num_ref_idx_l1_default = u32::from(p.num_ref_idx_l1_default_active_minus1) + 1;
                    pps.init_qp_minus26 = i32::from(p.pic_init_qp) - 26;
                    pps.constrained_intra_pred = f.constrained_intra_pred_flag() != 0;
                    pps.transform_skip = f.transform_skip_enabled_flag() != 0;
                    pps.cu_qp_delta = f.cu_qp_delta_enabled_flag() != 0;
                    pps.diff_cu_qp_delta_depth = u32::from(p.diff_cu_qp_delta_depth);
                    pps.cb_qp_offset = i32::from(p.pps_cb_qp_offset);
                    pps.cr_qp_offset = i32::from(p.pps_cr_qp_offset);
                    pps.weighted_pred = f.weighted_pred_flag() != 0;
                    pps.weighted_bipred = f.weighted_bipred_flag() != 0;
                    pps.transquant_bypass = f.transquant_bypass_enabled_flag() != 0;
                    pps.entropy_coding_sync = f.entropy_coding_sync_enabled_flag() != 0;
                    pps.loop_filter_across_slices = f.pps_loop_filter_across_slices_enabled_flag() != 0;
                    pps.log2_parallel_merge_level = u32::from(p.log2_parallel_merge_level_minus2) + 2;
                }
            }
        }
        Ok(defaults)
    }
}

fn sample_aspect(idc: u8, width: u32, height: u32) -> R<[u16; 2]> {
    if idc != 255 { return Ok([0; 2]); }
    let width = u16::try_from(width).ok().filter(|v| *v != 0).ok_or(INVALID)?;
    let height = u16::try_from(height).ok().filter(|v| *v != 0).ok_or(INVALID)?;
    Ok([width, height])
}

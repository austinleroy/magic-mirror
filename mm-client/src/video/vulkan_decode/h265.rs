// Copyright 2024 Colin Marc <hi@colinmarc.com>
//
// SPDX-License-Identifier: MIT

//! H.265 bitstream handling for Vulkan Video decode: parameter sets, picture
//! order count, and reference picture sets.

use std::{collections::BTreeMap, io::Cursor, rc::Rc};

use anyhow::{anyhow, bail};
use ash::vk::{self, native};
use cros_codecs::codec::h265::parser::{
    Nalu, NaluType, Parser, Pps, ProfileTierLevel, ScalingLists, ShortTermRefPicSet, SliceHeader,
    Sps, Vps,
};
use tracing::{debug, warn};

use super::{color_params, Picture, SlotPool, StdPicture, StreamInfo};

/// Marks unused entries in RefPicSet* arrays.
const NO_REFERENCE: u8 = 0xff;
/// Vulkan's limit for the RefPicSet* arrays.
const MAX_REFS: usize = 8;

#[derive(Debug, Clone, Copy)]
struct RefPic {
    slot: usize,
    poc: i32,
    long_term: bool,
}

pub(super) struct H265 {
    parser: Parser,
    vps_raw: BTreeMap<u8, Vec<u8>>,
    sps_raw: BTreeMap<u8, Vec<u8>>,
    pps_raw: BTreeMap<u8, Vec<u8>>,
    params_dirty: bool,

    slots: SlotPool,
    dpb: Vec<RefPic>,
    /// PicOrderCntVal of the previous TemporalId 0 picture (8.3.1).
    prev_tid0_poc: i32,
    /// NoRaslOutputFlag of the most recent IRAP picture.
    irap_no_rasl_output: bool,

    waiting_for_irap: bool,
    needs_refresh: bool,
    stream_info: Option<StreamInfo>,
}

impl H265 {
    pub(super) fn new(num_slots: usize) -> Self {
        Self {
            parser: Parser::default(),
            vps_raw: BTreeMap::new(),
            sps_raw: BTreeMap::new(),
            pps_raw: BTreeMap::new(),
            params_dirty: false,
            slots: SlotPool::new(num_slots),
            dpb: Vec::new(),
            prev_tid0_poc: 0,
            irap_no_rasl_output: true,
            waiting_for_irap: true,
            needs_refresh: false,
            stream_info: None,
        }
    }

    pub(super) fn stream_info(&self) -> Option<&StreamInfo> {
        self.stream_info.as_ref()
    }

    pub(super) fn params_dirty(&self) -> bool {
        self.params_dirty
    }

    pub(super) fn take_needs_refresh(&mut self) -> bool {
        std::mem::take(&mut self.needs_refresh)
    }

    #[cfg(test)]
    pub(super) fn sps_for_test(&self) -> Rc<Sps> {
        let id = self.sps_raw.keys().next().expect("no SPS");
        self.parser.get_sps(*id).unwrap().clone()
    }

    /// Drops all reference pictures and waits for the next IRAP picture.
    fn lose_references(&mut self, reason: &str) {
        if !self.waiting_for_irap {
            warn!("{reason}; skipping to the next keyframe");
            self.needs_refresh = true;
        }

        self.waiting_for_irap = true;
        self.dpb.clear();
        self.slots.clear();
    }

    /// Parses one access unit, returning the picture to decode, if any.
    pub(super) fn decode_au(&mut self, data: &[u8]) -> anyhow::Result<Option<Picture>> {
        let mut slices: Vec<(SliceHeader, Vec<u8>)> = Vec::new();
        let mut first_nal = None;

        let mut cursor = Cursor::new(data);
        while let Ok(nalu) = Nalu::next(&mut cursor) {
            match nalu.header.type_ {
                NaluType::VpsNut => {
                    let id = self
                        .parser
                        .parse_vps(&nalu)
                        .map_err(|e| anyhow!("failed to parse VPS: {e}"))?
                        .video_parameter_set_id;
                    track_param_set(&mut self.vps_raw, &mut self.params_dirty, id, &nalu);
                }
                NaluType::SpsNut => {
                    let id = self
                        .parser
                        .parse_sps(&nalu)
                        .map_err(|e| anyhow!("failed to parse SPS: {e}"))?
                        .seq_parameter_set_id;
                    track_param_set(&mut self.sps_raw, &mut self.params_dirty, id, &nalu);
                }
                NaluType::PpsNut => {
                    let id = self
                        .parser
                        .parse_pps(&nalu)
                        .map_err(|e| anyhow!("failed to parse PPS: {e}"))?
                        .pic_parameter_set_id;
                    track_param_set(&mut self.pps_raw, &mut self.params_dirty, id, &nalu);
                }
                t if is_vcl(t) => {
                    let nal_info = (t, nalu.header.nuh_temporal_id_plus1.saturating_sub(1));
                    let bytes = nalu.as_ref().to_vec();
                    match self.parser.parse_slice_header(nalu) {
                        Ok(slice) => {
                            first_nal.get_or_insert(nal_info);
                            slices.push((slice.header, bytes));
                        }
                        // Usually a missing parameter set, before the first keyframe.
                        Err(e) if self.waiting_for_irap => debug!("skipping slice: {e}"),
                        Err(e) => bail!("failed to parse slice header: {e}"),
                    }
                }
                _ => (),
            }
        }

        let (Some((hdr, _)), Some((nal_type, temporal_id))) = (slices.first(), first_nal) else {
            return Ok(None);
        };

        let hdr = hdr.clone();
        let pps = self
            .parser
            .get_pps(hdr.pic_parameter_set_id)
            .ok_or_else(|| anyhow!("missing PPS {}", hdr.pic_parameter_set_id))?
            .clone();
        let sps = pps.sps.clone();

        let is_irap = nal_type.is_irap();
        let is_idr = nal_type.is_idr();
        if is_irap {
            // NoRaslOutputFlag (8.1.3): the first picture, or the first after
            // a loss, is decoded as if it started the stream.
            self.irap_no_rasl_output = is_idr || nal_type.is_bla() || self.waiting_for_irap;
            self.waiting_for_irap = false;
            self.stream_info = Some(stream_info(&sps)?);
        } else if self.waiting_for_irap {
            return Ok(None);
        }

        // RASL pictures reference pictures from before the IRAP picture, which
        // we never saw.
        if nal_type.is_rasl() && self.irap_no_rasl_output {
            return Ok(None);
        }

        // Picture order count (8.3.1).
        let max_lsb = 1_i32 << (sps.log2_max_pic_order_cnt_lsb_minus4 + 4);
        let lsb = i32::from(hdr.pic_order_cnt_lsb);
        let msb = if is_irap && self.irap_no_rasl_output {
            0
        } else {
            let prev_lsb = self.prev_tid0_poc & (max_lsb - 1);
            let prev_msb = self.prev_tid0_poc - prev_lsb;
            if lsb < prev_lsb && prev_lsb - lsb >= max_lsb / 2 {
                prev_msb + max_lsb
            } else if lsb > prev_lsb && lsb - prev_lsb > max_lsb / 2 {
                prev_msb - max_lsb
            } else {
                prev_msb
            }
        };

        let poc = msb + lsb;
        if temporal_id == 0 && !(nal_type.is_rasl() || nal_type.is_radl() || nal_type.is_slnr()) {
            self.prev_tid0_poc = poc;
        }

        // Reference picture set (8.3.2).
        if is_irap && self.irap_no_rasl_output {
            self.dpb.clear();
            self.slots.clear();
        }

        let mut st_curr_before = Vec::new();
        let mut st_curr_after = Vec::new();
        let mut lt_curr = Vec::new();
        let mut keep = Vec::new();

        if !is_idr {
            let st = if hdr.short_term_ref_pic_set_sps_flag {
                sps.short_term_ref_pic_set
                    .get(usize::from(hdr.short_term_ref_pic_set_idx))
                    .ok_or_else(|| anyhow!("invalid short_term_ref_pic_set_idx"))?
            } else {
                &hdr.short_term_ref_pic_set
            };

            // Long-term pictures are identified first, by full POC or by LSB.
            let num_lt = usize::from(hdr.num_long_term_sps) + usize::from(hdr.num_long_term_pics);
            let mut lt_entries = Vec::with_capacity(num_lt);
            for i in 0..num_lt {
                let mut poc_lt = hdr.poc_lsb_lt[i] as i32;
                let full = hdr.delta_poc_msb_present_flag[i];
                if full {
                    poc_lt += poc
                        - hdr.delta_poc_msb_cycle_lt[i] as i32 * max_lsb
                        - (poc & (max_lsb - 1));
                }
                lt_entries.push((poc_lt, full, hdr.used_by_curr_pic_lt[i]));
            }

            for (poc_lt, full, used) in lt_entries {
                let found = self.dpb.iter().position(|r| {
                    if full {
                        r.poc == poc_lt
                    } else {
                        r.poc & (max_lsb - 1) == poc_lt
                    }
                });

                match (found, used) {
                    (Some(idx), used) => {
                        self.dpb[idx].long_term = true;
                        keep.push(idx);
                        if used {
                            lt_curr.push(idx);
                        }
                    }
                    (None, true) => {
                        self.lose_references("missing long-term reference picture");
                        return Ok(None);
                    }
                    (None, false) => (),
                }
            }

            let negative = (0..usize::from(st.num_negative_pics))
                .map(|i| (st.delta_poc_s0[i], st.used_by_curr_pic_s0[i], true));
            let positive = (0..usize::from(st.num_positive_pics))
                .map(|i| (st.delta_poc_s1[i], st.used_by_curr_pic_s1[i], false));
            for (delta, used, before) in negative.chain(positive) {
                let target = poc + delta;
                let found = self
                    .dpb
                    .iter()
                    .position(|r| !r.long_term && r.poc == target);

                match (found, used) {
                    (Some(idx), true) if before => {
                        keep.push(idx);
                        st_curr_before.push(idx);
                    }
                    (Some(idx), true) => {
                        keep.push(idx);
                        st_curr_after.push(idx);
                    }
                    (Some(idx), false) => keep.push(idx),
                    (None, true) => {
                        self.lose_references("missing short-term reference picture");
                        return Ok(None);
                    }
                    (None, false) => (),
                }
            }
        }

        if st_curr_before.len() > MAX_REFS
            || st_curr_after.len() > MAX_REFS
            || lt_curr.len() > MAX_REFS
        {
            bail!("too many reference pictures");
        }

        // Every picture outside the RPS is no longer used for reference.
        let dpb = std::mem::take(&mut self.dpb);
        let mut active = Vec::new();
        let mut index_map = vec![None; dpb.len()];
        for (idx, pic) in dpb.into_iter().enumerate() {
            if keep.contains(&idx) {
                index_map[idx] = Some(active.len());
                active.push(pic);
            } else {
                self.slots.free(pic.slot);
            }
        }

        let remap = |list: &[usize]| -> Vec<RefPic> {
            list.iter()
                .map(|&idx| active[index_map[idx].unwrap()])
                .collect()
        };
        let st_curr_before = remap(&st_curr_before);
        let st_curr_after = remap(&st_curr_after);
        let lt_curr = remap(&lt_curr);
        self.dpb = active;

        let Some(setup_slot) = self.slots.alloc() else {
            bail!("no free DPB slots");
        };

        // A sub-layer non-reference picture can only be referenced by pictures
        // in higher temporal layers, so in the highest layer it's never a
        // reference. Every other picture is a reference until a later RPS
        // drops it.
        let is_reference = !(nal_type.is_slnr() && temporal_id >= sps.max_sub_layers_minus1);
        let current = RefPic {
            slot: setup_slot,
            poc,
            long_term: false,
        };

        if is_reference {
            self.dpb.push(current);
        } else {
            self.slots.free(setup_slot);
        }

        let mut info: native::StdVideoDecodeH265PictureInfo = unsafe { std::mem::zeroed() };
        info.flags.set_IrapPicFlag(is_irap as u32);
        info.flags.set_IdrPicFlag(is_idr as u32);
        info.flags.set_IsReference(is_reference as u32);
        info.flags
            .set_short_term_ref_pic_set_sps_flag(hdr.short_term_ref_pic_set_sps_flag as u32);
        info.sps_video_parameter_set_id = sps.video_parameter_set_id;
        info.pps_seq_parameter_set_id = sps.seq_parameter_set_id;
        info.pps_pic_parameter_set_id = pps.pic_parameter_set_id;
        info.PicOrderCntVal = poc;
        if !hdr.short_term_ref_pic_set_sps_flag {
            info.NumBitsForSTRefPicSetInSlice = hdr.st_rps_bits as u16;

            // NumDeltaPocs[RefRpsIdx] for an inter-predicted RPS in the slice.
            let st = &hdr.short_term_ref_pic_set;
            if st.inter_ref_pic_set_prediction_flag {
                let ref_idx = usize::from(sps.num_short_term_ref_pic_sets)
                    .checked_sub(usize::from(st.delta_idx_minus1) + 1)
                    .ok_or_else(|| anyhow!("invalid delta_idx_minus1"))?;
                info.NumDeltaPocsOfRefRpsIdx = sps
                    .short_term_ref_pic_set
                    .get(ref_idx)
                    .map(|s| s.num_delta_pocs as u8)
                    .unwrap_or(0);
            }
        }

        info.RefPicSetStCurrBefore = slot_list(&st_curr_before);
        info.RefPicSetStCurrAfter = slot_list(&st_curr_after);
        info.RefPicSetLtCurr = slot_list(&lt_curr);

        // Bind every picture the RPS keeps, not just the current picture's
        // references. AMD's firmware (at least) loses DPB pictures that aren't
        // bound, which breaks hierarchical streams where a picture is kept for
        // a later one. FFmpeg's Vulkan decoder does the same.
        let bound: Vec<RefPic> = self
            .dpb
            .iter()
            .filter(|r| r.slot != setup_slot)
            .copied()
            .collect();

        let (bitstream, slice_offsets) =
            super::annex_b(slices.iter().map(|(_, bytes)| bytes.as_slice()));

        Ok(Some(Picture {
            bitstream,
            slice_offsets,
            setup_slot,
            is_reference,
            is_keyframe: is_irap,
            poc,
            ref_slots: bound.iter().map(|r| r.slot).collect(),
            std: StdPicture::H265 {
                info,
                setup: reference_info(&current),
                refs: bound.iter().map(reference_info).collect(),
            },
        }))
    }

    /// Creates session parameters containing every VPS, SPS and PPS seen so far.
    pub(super) fn create_session_parameters(
        &mut self,
        session: vk::VideoSessionKHR,
        create: impl FnOnce(
            &vk::VideoSessionParametersCreateInfoKHR,
        ) -> anyhow::Result<vk::VideoSessionParametersKHR>,
    ) -> anyhow::Result<vk::VideoSessionParametersKHR> {
        let vpss: Vec<Rc<Vps>> = self
            .vps_raw
            .keys()
            .filter_map(|id| self.parser.get_vps(*id).cloned())
            .collect();
        let spss: Vec<Rc<Sps>> = self
            .sps_raw
            .keys()
            .filter_map(|id| self.parser.get_sps(*id).cloned())
            .collect();
        let ppss: Vec<Rc<Pps>> = self
            .pps_raw
            .keys()
            .filter_map(|id| self.parser.get_pps(*id).cloned())
            .collect();

        // The std structs point at these, so they need stable addresses.
        let vps_side: Vec<Box<VpsSideData>> = vpss.iter().map(|v| Box::new(vps_side(v))).collect();
        let sps_side: Vec<Box<SpsSideData>> = spss.iter().map(|s| Box::new(sps_side(s))).collect();
        let pps_scaling: Vec<Box<native::StdVideoH265ScalingLists>> = ppss
            .iter()
            .map(|p| Box::new(scaling_lists(&p.scaling_list)))
            .collect();

        let std_vpss: Vec<native::StdVideoH265VideoParameterSet> = vpss
            .iter()
            .zip(&vps_side)
            .map(|(v, side)| std_vps(v, side))
            .collect();
        let std_spss: Vec<native::StdVideoH265SequenceParameterSet> = spss
            .iter()
            .zip(&sps_side)
            .map(|(s, side)| std_sps(s, side))
            .collect();
        let std_ppss: Vec<native::StdVideoH265PictureParameterSet> = ppss
            .iter()
            .zip(&pps_scaling)
            .map(|(p, scaling)| std_pps(p, scaling))
            .collect();

        let add_info = vk::VideoDecodeH265SessionParametersAddInfoKHR::default()
            .std_vp_ss(&std_vpss)
            .std_sp_ss(&std_spss)
            .std_pp_ss(&std_ppss);
        let mut h265_info = vk::VideoDecodeH265SessionParametersCreateInfoKHR::default()
            .max_std_vps_count(std_vpss.len() as u32)
            .max_std_sps_count(std_spss.len() as u32)
            .max_std_pps_count(std_ppss.len() as u32)
            .parameters_add_info(&add_info);
        let create_info = vk::VideoSessionParametersCreateInfoKHR::default()
            .video_session(session)
            .push_next(&mut h265_info);

        let params = create(&create_info)?;
        self.params_dirty = false;
        Ok(params)
    }
}

pub(super) fn is_vcl(t: NaluType) -> bool {
    use NaluType::*;
    matches!(
        t,
        TrailN
            | TrailR
            | TsaN
            | TsaR
            | StsaN
            | StsaR
            | RadlN
            | RadlR
            | RaslN
            | RaslR
            | BlaWLp
            | BlaWRadl
            | BlaNLp
            | IdrWRadl
            | IdrNLp
            | CraNut
    )
}

fn track_param_set(store: &mut BTreeMap<u8, Vec<u8>>, dirty: &mut bool, id: u8, nalu: &Nalu<'_>) {
    let bytes = nalu.as_ref();
    if store.get(&id).map(Vec::as_slice) != Some(bytes) {
        store.insert(id, bytes.to_vec());
        *dirty = true;
    }
}

fn slot_list(refs: &[RefPic]) -> [u8; MAX_REFS] {
    let mut list = [NO_REFERENCE; MAX_REFS];
    for (entry, r) in list.iter_mut().zip(refs) {
        *entry = r.slot as u8;
    }
    list
}

fn reference_info(r: &RefPic) -> native::StdVideoDecodeH265ReferenceInfo {
    let mut info: native::StdVideoDecodeH265ReferenceInfo = unsafe { std::mem::zeroed() };
    info.flags
        .set_used_for_long_term_reference(r.long_term as u32);
    info.PicOrderCntVal = r.poc;
    info
}

fn stream_info(sps: &Sps) -> anyhow::Result<StreamInfo> {
    if sps.chroma_format_idc != 1 || sps.separate_colour_plane_flag {
        bail!("only 4:2:0 H.265 is supported");
    }

    let bit_depth = sps.bit_depth_luma_minus8 + 8;
    if !(bit_depth == 8 || bit_depth == 10) || sps.bit_depth_chroma_minus8 + 8 != bit_depth {
        bail!("only 8-bit and 10-bit H.265 is supported");
    }

    let profile_idc = match sps.profile_tier_level.general_profile_idc {
        1 => native::StdVideoH265ProfileIdc_STD_VIDEO_H265_PROFILE_IDC_MAIN,
        2 => native::StdVideoH265ProfileIdc_STD_VIDEO_H265_PROFILE_IDC_MAIN_10,
        v => bail!("unsupported H.265 general_profile_idc {v}"),
    };

    let coded_width = u32::from(sps.pic_width_in_luma_samples);
    let coded_height = u32::from(sps.pic_height_in_luma_samples);

    // SubWidthC and SubHeightC are both 2 for 4:2:0.
    let (left, right, top, bottom) = if sps.conformance_window_flag {
        (
            sps.conf_win_left_offset * 2,
            sps.conf_win_right_offset * 2,
            sps.conf_win_top_offset * 2,
            sps.conf_win_bottom_offset * 2,
        )
    } else {
        (0, 0, 0, 0)
    };

    let vui = &sps.vui_parameters;
    let (color_space, full_range) = color_params(
        sps.vui_parameters_present_flag && vui.colour_description_present_flag,
        vui.colour_primaries,
        vui.transfer_characteristics,
        sps.vui_parameters_present_flag && vui.video_full_range_flag,
    )?;

    // sps_max_dec_pic_buffering includes the current picture.
    let max_dec_pic_buffering =
        usize::from(sps.max_dec_pic_buffering_minus1[usize::from(sps.max_sub_layers_minus1)]) + 1;

    Ok(StreamInfo {
        profile_idc,
        bit_depth,
        coded_extent: vk::Extent2D {
            width: coded_width,
            height: coded_height,
        },
        visible: vk::Rect2D {
            offset: vk::Offset2D {
                x: left as i32,
                y: top as i32,
            },
            extent: vk::Extent2D {
                width: coded_width.saturating_sub(left + right),
                height: coded_height.saturating_sub(top + bottom),
            },
        },
        max_refs: max_dec_pic_buffering.saturating_sub(1).max(1),
        reorders: sps.max_num_reorder_pics[usize::from(sps.max_sub_layers_minus1)] > 0,
        color_space,
        full_range,
    })
}

fn level_idc(level: u8) -> native::StdVideoH265LevelIdc {
    use native::*;
    match level {
        0..=30 => StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_1_0,
        31..=60 => StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_2_0,
        61..=63 => StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_2_1,
        64..=90 => StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_3_0,
        91..=93 => StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_3_1,
        94..=120 => StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_4_0,
        121..=123 => StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_4_1,
        124..=150 => StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_5_0,
        151..=153 => StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_5_1,
        154..=156 => StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_5_2,
        157..=180 => StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_6_0,
        181..=183 => StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_6_1,
        _ => StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_6_2,
    }
}

fn profile_tier_level(ptl: &ProfileTierLevel) -> native::StdVideoH265ProfileTierLevel {
    let mut out: native::StdVideoH265ProfileTierLevel = unsafe { std::mem::zeroed() };
    out.flags
        .set_general_tier_flag(ptl.general_tier_flag as u32);
    out.flags
        .set_general_progressive_source_flag(ptl.general_progressive_source_flag as u32);
    out.flags
        .set_general_interlaced_source_flag(ptl.general_interlaced_source_flag as u32);
    out.flags
        .set_general_non_packed_constraint_flag(ptl.general_non_packed_constraint_flag as u32);
    out.flags
        .set_general_frame_only_constraint_flag(ptl.general_frame_only_constraint_flag as u32);
    out.general_profile_idc = u32::from(ptl.general_profile_idc) as _;
    out.general_level_idc = level_idc(ptl.general_level_idc as u8);
    out
}

fn dec_pic_buf_mgr(
    max_dec_pic_buffering_minus1: impl Iterator<Item = u32>,
    max_num_reorder_pics: impl Iterator<Item = u32>,
    max_latency_increase_plus1: impl Iterator<Item = u32>,
) -> native::StdVideoH265DecPicBufMgr {
    let mut out: native::StdVideoH265DecPicBufMgr = unsafe { std::mem::zeroed() };
    for (dst, v) in out
        .max_dec_pic_buffering_minus1
        .iter_mut()
        .zip(max_dec_pic_buffering_minus1)
    {
        *dst = v as u8;
    }
    for (dst, v) in out
        .max_num_reorder_pics
        .iter_mut()
        .zip(max_num_reorder_pics)
    {
        *dst = v as u8;
    }
    for (dst, v) in out
        .max_latency_increase_plus1
        .iter_mut()
        .zip(max_latency_increase_plus1)
    {
        *dst = v;
    }
    out
}

struct VpsSideData {
    ptl: native::StdVideoH265ProfileTierLevel,
    dpbm: native::StdVideoH265DecPicBufMgr,
}

fn vps_side(v: &Vps) -> VpsSideData {
    VpsSideData {
        ptl: profile_tier_level(&v.profile_tier_level),
        dpbm: dec_pic_buf_mgr(
            v.max_dec_pic_buffering_minus1.iter().copied(),
            v.max_num_reorder_pics.iter().copied(),
            v.max_latency_increase_plus1.iter().copied(),
        ),
    }
}

fn std_vps(v: &Vps, side: &VpsSideData) -> native::StdVideoH265VideoParameterSet {
    let mut vps: native::StdVideoH265VideoParameterSet = unsafe { std::mem::zeroed() };
    vps.flags
        .set_vps_temporal_id_nesting_flag(v.temporal_id_nesting_flag as u32);
    vps.flags.set_vps_sub_layer_ordering_info_present_flag(
        v.sub_layer_ordering_info_present_flag as u32,
    );
    vps.flags
        .set_vps_timing_info_present_flag(v.timing_info_present_flag as u32);
    vps.flags
        .set_vps_poc_proportional_to_timing_flag(v.poc_proportional_to_timing_flag as u32);
    vps.vps_video_parameter_set_id = v.video_parameter_set_id;
    vps.vps_max_sub_layers_minus1 = v.max_sub_layers_minus1;
    vps.vps_num_units_in_tick = v.num_units_in_tick;
    vps.vps_time_scale = v.time_scale;
    vps.vps_num_ticks_poc_diff_one_minus1 = v.num_ticks_poc_diff_one_minus1;
    vps.pDecPicBufMgr = &side.dpbm;
    vps.pProfileTierLevel = &side.ptl;
    // HRD parameters aren't needed for decoding.
    vps
}

struct SpsSideData {
    ptl: native::StdVideoH265ProfileTierLevel,
    dpbm: native::StdVideoH265DecPicBufMgr,
    scaling: native::StdVideoH265ScalingLists,
    st_rps: Vec<native::StdVideoH265ShortTermRefPicSet>,
    lt_rps: native::StdVideoH265LongTermRefPicsSps,
    vui: native::StdVideoH265SequenceParameterSetVui,
}

fn sps_side(s: &Sps) -> SpsSideData {
    let mut lt_rps: native::StdVideoH265LongTermRefPicsSps = unsafe { std::mem::zeroed() };
    for i in 0..usize::from(s.num_long_term_ref_pics_sps).min(32) {
        lt_rps.lt_ref_pic_poc_lsb_sps[i] = s.lt_ref_pic_poc_lsb_sps[i];
        if s.used_by_curr_pic_lt_sps_flag[i] {
            lt_rps.used_by_curr_pic_lt_sps_flag |= 1 << i;
        }
    }

    SpsSideData {
        ptl: profile_tier_level(&s.profile_tier_level),
        dpbm: dec_pic_buf_mgr(
            s.max_dec_pic_buffering_minus1.iter().map(|v| u32::from(*v)),
            s.max_num_reorder_pics.iter().map(|v| u32::from(*v)),
            s.max_latency_increase_plus1.iter().map(|v| u32::from(*v)),
        ),
        scaling: scaling_lists(&s.scaling_list),
        st_rps: s
            .short_term_ref_pic_set
            .iter()
            .take(usize::from(s.num_short_term_ref_pic_sets))
            .map(short_term_ref_pic_set)
            .collect(),
        lt_rps,
        vui: vui(s),
    }
}

/// Converts a reference picture set to explicitly coded form. The parser has
/// already resolved inter-RPS prediction into delta POCs, which is equivalent.
pub(super) fn short_term_ref_pic_set(
    st: &ShortTermRefPicSet,
) -> native::StdVideoH265ShortTermRefPicSet {
    let mut out: native::StdVideoH265ShortTermRefPicSet = unsafe { std::mem::zeroed() };
    out.num_negative_pics = st.num_negative_pics;
    out.num_positive_pics = st.num_positive_pics;

    let mut prev = 0;
    for i in 0..usize::from(st.num_negative_pics).min(16) {
        out.delta_poc_s0_minus1[i] = (prev - st.delta_poc_s0[i] - 1) as u16;
        prev = st.delta_poc_s0[i];
        if st.used_by_curr_pic_s0[i] {
            out.used_by_curr_pic_s0_flag |= 1 << i;
        }
    }

    let mut prev = 0;
    for i in 0..usize::from(st.num_positive_pics).min(16) {
        out.delta_poc_s1_minus1[i] = (st.delta_poc_s1[i] - prev - 1) as u16;
        prev = st.delta_poc_s1[i];
        if st.used_by_curr_pic_s1[i] {
            out.used_by_curr_pic_s1_flag |= 1 << i;
        }
    }

    out
}

fn scaling_lists(sl: &ScalingLists) -> native::StdVideoH265ScalingLists {
    let mut out: native::StdVideoH265ScalingLists = unsafe { std::mem::zeroed() };
    out.ScalingList4x4 = sl.scaling_list_4x4;
    out.ScalingList8x8 = sl.scaling_list_8x8;
    out.ScalingList16x16 = sl.scaling_list_16x16;
    // For 4:2:0, the 32x32 lists use matrixId 0 and 3.
    out.ScalingList32x32 = [sl.scaling_list_32x32[0], sl.scaling_list_32x32[3]];
    for (dst, minus8) in out
        .ScalingListDCCoef16x16
        .iter_mut()
        .zip(sl.scaling_list_dc_coef_minus8_16x16)
    {
        *dst = (minus8 + 8) as u8;
    }
    out.ScalingListDCCoef32x32 = [
        (sl.scaling_list_dc_coef_minus8_32x32[0] + 8) as u8,
        (sl.scaling_list_dc_coef_minus8_32x32[3] + 8) as u8,
    ];
    out
}

fn vui(s: &Sps) -> native::StdVideoH265SequenceParameterSetVui {
    let v = &s.vui_parameters;
    let mut vui: native::StdVideoH265SequenceParameterSetVui = unsafe { std::mem::zeroed() };
    let f = &mut vui.flags;
    f.set_aspect_ratio_info_present_flag(v.aspect_ratio_info_present_flag as u32);
    f.set_overscan_info_present_flag(v.overscan_info_present_flag as u32);
    f.set_overscan_appropriate_flag(v.overscan_appropriate_flag as u32);
    f.set_video_signal_type_present_flag(v.video_signal_type_present_flag as u32);
    f.set_video_full_range_flag(v.video_full_range_flag as u32);
    f.set_colour_description_present_flag(v.colour_description_present_flag as u32);
    f.set_chroma_loc_info_present_flag(v.chroma_loc_info_present_flag as u32);
    f.set_neutral_chroma_indication_flag(v.neutral_chroma_indication_flag as u32);
    f.set_field_seq_flag(v.field_seq_flag as u32);
    f.set_frame_field_info_present_flag(v.frame_field_info_present_flag as u32);
    f.set_default_display_window_flag(v.default_display_window_flag as u32);
    f.set_vui_timing_info_present_flag(v.timing_info_present_flag as u32);
    f.set_vui_poc_proportional_to_timing_flag(v.poc_proportional_to_timing_flag as u32);
    f.set_bitstream_restriction_flag(v.bitstream_restriction_flag as u32);
    f.set_tiles_fixed_structure_flag(v.tiles_fixed_structure_flag as u32);
    f.set_motion_vectors_over_pic_boundaries_flag(v.motion_vectors_over_pic_boundaries_flag as u32);
    f.set_restricted_ref_pic_lists_flag(v.restricted_ref_pic_lists_flag as u32);
    // HRD parameters aren't needed for decoding, so they're left out.

    vui.aspect_ratio_idc = v.aspect_ratio_idc as _;
    vui.sar_width = v.sar_width as u16;
    vui.sar_height = v.sar_height as u16;
    vui.video_format = v.video_format;
    vui.colour_primaries = v.colour_primaries as u8;
    vui.transfer_characteristics = v.transfer_characteristics as u8;
    vui.matrix_coeffs = v.matrix_coeffs as u8;
    vui.chroma_sample_loc_type_top_field = v.chroma_sample_loc_type_top_field as u8;
    vui.chroma_sample_loc_type_bottom_field = v.chroma_sample_loc_type_bottom_field as u8;
    vui.def_disp_win_left_offset = v.def_disp_win_left_offset as u16;
    vui.def_disp_win_right_offset = v.def_disp_win_right_offset as u16;
    vui.def_disp_win_top_offset = v.def_disp_win_top_offset as u16;
    vui.def_disp_win_bottom_offset = v.def_disp_win_bottom_offset as u16;
    vui.vui_num_units_in_tick = v.num_units_in_tick;
    vui.vui_time_scale = v.time_scale;
    vui.vui_num_ticks_poc_diff_one_minus1 = v.num_ticks_poc_diff_one_minus1;
    vui.min_spatial_segmentation_idc = v.min_spatial_segmentation_idc as u16;
    vui.max_bytes_per_pic_denom = v.max_bytes_per_pic_denom as u8;
    vui.max_bits_per_min_cu_denom = v.max_bits_per_min_cu_denom as u8;
    vui.log2_max_mv_length_horizontal = v.log2_max_mv_length_horizontal as u8;
    vui.log2_max_mv_length_vertical = v.log2_max_mv_length_vertical as u8;
    vui
}

fn std_sps(s: &Sps, side: &SpsSideData) -> native::StdVideoH265SequenceParameterSet {
    let mut sps: native::StdVideoH265SequenceParameterSet = unsafe { std::mem::zeroed() };
    let r = &s.range_extension;
    let f = &mut sps.flags;
    f.set_sps_temporal_id_nesting_flag(s.temporal_id_nesting_flag as u32);
    f.set_separate_colour_plane_flag(s.separate_colour_plane_flag as u32);
    f.set_conformance_window_flag(s.conformance_window_flag as u32);
    f.set_sps_sub_layer_ordering_info_present_flag(s.sub_layer_ordering_info_present_flag as u32);
    f.set_scaling_list_enabled_flag(s.scaling_list_enabled_flag as u32);
    f.set_sps_scaling_list_data_present_flag(s.scaling_list_data_present_flag as u32);
    f.set_amp_enabled_flag(s.amp_enabled_flag as u32);
    f.set_sample_adaptive_offset_enabled_flag(s.sample_adaptive_offset_enabled_flag as u32);
    f.set_pcm_enabled_flag(s.pcm_enabled_flag as u32);
    f.set_pcm_loop_filter_disabled_flag(s.pcm_loop_filter_disabled_flag as u32);
    f.set_long_term_ref_pics_present_flag(s.long_term_ref_pics_present_flag as u32);
    f.set_sps_temporal_mvp_enabled_flag(s.temporal_mvp_enabled_flag as u32);
    f.set_strong_intra_smoothing_enabled_flag(s.strong_intra_smoothing_enabled_flag as u32);
    f.set_vui_parameters_present_flag(s.vui_parameters_present_flag as u32);
    f.set_sps_extension_present_flag(s.extension_present_flag as u32);
    f.set_sps_range_extension_flag(s.range_extension_flag as u32);
    f.set_transform_skip_rotation_enabled_flag(r.transform_skip_rotation_enabled_flag as u32);
    f.set_transform_skip_context_enabled_flag(r.transform_skip_context_enabled_flag as u32);
    f.set_implicit_rdpcm_enabled_flag(r.implicit_rdpcm_enabled_flag as u32);
    f.set_explicit_rdpcm_enabled_flag(r.explicit_rdpcm_enabled_flag as u32);
    f.set_extended_precision_processing_flag(r.extended_precision_processing_flag as u32);
    f.set_intra_smoothing_disabled_flag(r.intra_smoothing_disabled_flag as u32);
    f.set_high_precision_offsets_enabled_flag(r.high_precision_offsets_enabled_flag as u32);
    f.set_persistent_rice_adaptation_enabled_flag(r.persistent_rice_adaptation_enabled_flag as u32);
    f.set_cabac_bypass_alignment_enabled_flag(r.cabac_bypass_alignment_enabled_flag as u32);

    sps.chroma_format_idc = u32::from(s.chroma_format_idc) as _;
    sps.pic_width_in_luma_samples = u32::from(s.pic_width_in_luma_samples);
    sps.pic_height_in_luma_samples = u32::from(s.pic_height_in_luma_samples);
    sps.sps_video_parameter_set_id = s.video_parameter_set_id;
    sps.sps_max_sub_layers_minus1 = s.max_sub_layers_minus1;
    sps.sps_seq_parameter_set_id = s.seq_parameter_set_id;
    sps.bit_depth_luma_minus8 = s.bit_depth_luma_minus8;
    sps.bit_depth_chroma_minus8 = s.bit_depth_chroma_minus8;
    sps.log2_max_pic_order_cnt_lsb_minus4 = s.log2_max_pic_order_cnt_lsb_minus4;
    sps.log2_min_luma_coding_block_size_minus3 = s.log2_min_luma_coding_block_size_minus3;
    sps.log2_diff_max_min_luma_coding_block_size = s.log2_diff_max_min_luma_coding_block_size;
    sps.log2_min_luma_transform_block_size_minus2 = s.log2_min_luma_transform_block_size_minus2;
    sps.log2_diff_max_min_luma_transform_block_size = s.log2_diff_max_min_luma_transform_block_size;
    sps.max_transform_hierarchy_depth_inter = s.max_transform_hierarchy_depth_inter;
    sps.max_transform_hierarchy_depth_intra = s.max_transform_hierarchy_depth_intra;
    sps.num_short_term_ref_pic_sets = s.num_short_term_ref_pic_sets;
    sps.num_long_term_ref_pics_sps = s.num_long_term_ref_pics_sps;
    sps.pcm_sample_bit_depth_luma_minus1 = s.pcm_sample_bit_depth_luma_minus1;
    sps.pcm_sample_bit_depth_chroma_minus1 = s.pcm_sample_bit_depth_chroma_minus1;
    sps.log2_min_pcm_luma_coding_block_size_minus3 = s.log2_min_pcm_luma_coding_block_size_minus3;
    sps.log2_diff_max_min_pcm_luma_coding_block_size =
        s.log2_diff_max_min_pcm_luma_coding_block_size;
    sps.conf_win_left_offset = s.conf_win_left_offset;
    sps.conf_win_right_offset = s.conf_win_right_offset;
    sps.conf_win_top_offset = s.conf_win_top_offset;
    sps.conf_win_bottom_offset = s.conf_win_bottom_offset;

    sps.pProfileTierLevel = &side.ptl;
    sps.pDecPicBufMgr = &side.dpbm;
    if s.scaling_list_enabled_flag {
        sps.pScalingLists = &side.scaling;
    }
    if !side.st_rps.is_empty() {
        sps.pShortTermRefPicSet = side.st_rps.as_ptr();
    }
    if s.long_term_ref_pics_present_flag {
        sps.pLongTermRefPicsSps = &side.lt_rps;
    }
    if s.vui_parameters_present_flag {
        sps.pSequenceParameterSetVui = &side.vui;
    }
    sps
}

fn std_pps(
    p: &Pps,
    scaling: &native::StdVideoH265ScalingLists,
) -> native::StdVideoH265PictureParameterSet {
    let mut pps: native::StdVideoH265PictureParameterSet = unsafe { std::mem::zeroed() };
    let r = &p.range_extension;
    let f = &mut pps.flags;
    f.set_dependent_slice_segments_enabled_flag(p.dependent_slice_segments_enabled_flag as u32);
    f.set_output_flag_present_flag(p.output_flag_present_flag as u32);
    f.set_sign_data_hiding_enabled_flag(p.sign_data_hiding_enabled_flag as u32);
    f.set_cabac_init_present_flag(p.cabac_init_present_flag as u32);
    f.set_constrained_intra_pred_flag(p.constrained_intra_pred_flag as u32);
    f.set_transform_skip_enabled_flag(p.transform_skip_enabled_flag as u32);
    f.set_cu_qp_delta_enabled_flag(p.cu_qp_delta_enabled_flag as u32);
    f.set_pps_slice_chroma_qp_offsets_present_flag(p.slice_chroma_qp_offsets_present_flag as u32);
    f.set_weighted_pred_flag(p.weighted_pred_flag as u32);
    f.set_weighted_bipred_flag(p.weighted_bipred_flag as u32);
    f.set_transquant_bypass_enabled_flag(p.transquant_bypass_enabled_flag as u32);
    f.set_tiles_enabled_flag(p.tiles_enabled_flag as u32);
    f.set_entropy_coding_sync_enabled_flag(p.entropy_coding_sync_enabled_flag as u32);
    f.set_uniform_spacing_flag(p.uniform_spacing_flag as u32);
    f.set_loop_filter_across_tiles_enabled_flag(p.loop_filter_across_tiles_enabled_flag as u32);
    f.set_pps_loop_filter_across_slices_enabled_flag(
        p.loop_filter_across_slices_enabled_flag as u32,
    );
    f.set_deblocking_filter_control_present_flag(p.deblocking_filter_control_present_flag as u32);
    f.set_deblocking_filter_override_enabled_flag(p.deblocking_filter_override_enabled_flag as u32);
    f.set_pps_deblocking_filter_disabled_flag(p.deblocking_filter_disabled_flag as u32);
    f.set_pps_scaling_list_data_present_flag(p.scaling_list_data_present_flag as u32);
    f.set_lists_modification_present_flag(p.lists_modification_present_flag as u32);
    f.set_slice_segment_header_extension_present_flag(
        p.slice_segment_header_extension_present_flag as u32,
    );
    f.set_pps_extension_present_flag(p.extension_present_flag as u32);
    f.set_pps_range_extension_flag(p.range_extension_flag as u32);
    f.set_cross_component_prediction_enabled_flag(r.cross_component_prediction_enabled_flag as u32);
    f.set_chroma_qp_offset_list_enabled_flag(r.chroma_qp_offset_list_enabled_flag as u32);

    pps.pps_pic_parameter_set_id = p.pic_parameter_set_id;
    pps.pps_seq_parameter_set_id = p.seq_parameter_set_id;
    pps.sps_video_parameter_set_id = p.sps.video_parameter_set_id;
    pps.num_extra_slice_header_bits = p.num_extra_slice_header_bits;
    pps.num_ref_idx_l0_default_active_minus1 = p.num_ref_idx_l0_default_active_minus1;
    pps.num_ref_idx_l1_default_active_minus1 = p.num_ref_idx_l1_default_active_minus1;
    pps.init_qp_minus26 = p.init_qp_minus26;
    pps.diff_cu_qp_delta_depth = p.diff_cu_qp_delta_depth;
    pps.pps_cb_qp_offset = p.cb_qp_offset;
    pps.pps_cr_qp_offset = p.cr_qp_offset;
    pps.pps_beta_offset_div2 = p.beta_offset_div2;
    pps.pps_tc_offset_div2 = p.tc_offset_div2;
    pps.log2_parallel_merge_level_minus2 = p.log2_parallel_merge_level_minus2;
    pps.log2_max_transform_skip_block_size_minus2 =
        r.log2_max_transform_skip_block_size_minus2 as u8;
    pps.diff_cu_chroma_qp_offset_depth = r.diff_cu_chroma_qp_offset_depth as u8;
    pps.chroma_qp_offset_list_len_minus1 = r.chroma_qp_offset_list_len_minus1 as u8;
    for i in 0..6 {
        pps.cb_qp_offset_list[i] = r.cb_qp_offset_list[i] as i8;
        pps.cr_qp_offset_list[i] = r.cr_qp_offset_list[i] as i8;
    }
    pps.log2_sao_offset_scale_luma = r.log2_sao_offset_scale_luma as u8;
    pps.log2_sao_offset_scale_chroma = r.log2_sao_offset_scale_chroma as u8;
    pps.num_tile_columns_minus1 = p.num_tile_columns_minus1;
    pps.num_tile_rows_minus1 = p.num_tile_rows_minus1;
    for (dst, v) in pps
        .column_width_minus1
        .iter_mut()
        .zip(p.column_width_minus1)
    {
        *dst = v as u16;
    }
    for (dst, v) in pps.row_height_minus1.iter_mut().zip(p.row_height_minus1) {
        *dst = v as u16;
    }
    if p.scaling_list_data_present_flag {
        pps.pScalingLists = scaling;
    }
    pps
}

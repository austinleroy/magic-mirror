// Copyright 2024 Colin Marc <hi@colinmarc.com>
//
// SPDX-License-Identifier: MIT

//! H.264 bitstream handling for Vulkan Video decode: parameter sets, picture
//! order count, and reference picture marking. Only progressive (frame)
//! streams are supported.

use std::{collections::BTreeMap, io::Cursor, rc::Rc};

use anyhow::{anyhow, bail};
use ash::vk::{self, native};
use cros_codecs::codec::h264::parser::{Nalu, NaluType, Parser, Pps, SliceHeader, Sps};
use tracing::{debug, warn};

use super::{color_params, Picture, SlotPool, StdPicture, StreamInfo};

#[derive(Debug, Clone, Copy)]
struct RefPic {
    slot: usize,
    frame_num: u32,
    long_term_frame_idx: Option<u32>,
    poc: [i32; 2],
}

/// State carried from the previous picture for POC and frame_num handling.
#[derive(Debug, Default, Clone, Copy)]
struct PrevState {
    // From the previous reference picture (POC type 0).
    ref_poc_msb: i32,
    ref_poc_lsb: i32,
    ref_frame_num: Option<u32>,
    // From the previous picture (POC types 1 and 2).
    frame_num: u32,
    frame_num_offset: u32,
}

pub(super) struct H264 {
    parser: Parser,
    sps_raw: BTreeMap<u8, Vec<u8>>,
    pps_raw: BTreeMap<u8, Vec<u8>>,
    params_dirty: bool,

    slots: SlotPool,
    refs: Vec<RefPic>,
    prev: PrevState,

    waiting_for_idr: bool,
    needs_refresh: bool,
    stream_info: Option<StreamInfo>,
}

impl H264 {
    pub(super) fn new(num_slots: usize) -> Self {
        Self {
            parser: Parser::default(),
            sps_raw: BTreeMap::new(),
            pps_raw: BTreeMap::new(),
            params_dirty: false,
            slots: SlotPool::new(num_slots),
            refs: Vec::new(),
            prev: PrevState::default(),
            waiting_for_idr: true,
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

    /// Drops all reference pictures and waits for the next IDR picture.
    fn lose_references(&mut self, reason: &str) {
        if !self.waiting_for_idr {
            warn!("{reason}; skipping to the next keyframe");
            self.needs_refresh = true;
        }

        self.waiting_for_idr = true;
        self.refs.clear();
        self.slots.clear();
    }

    /// Parses one access unit, returning the picture to decode, if any.
    pub(super) fn decode_au(&mut self, data: &[u8]) -> anyhow::Result<Option<Picture>> {
        let mut slices: Vec<(SliceHeader, Vec<u8>)> = Vec::new();
        let mut first_nal = None;

        let mut cursor = Cursor::new(data);
        while let Ok(nalu) = Nalu::next(&mut cursor) {
            match nalu.header.type_ {
                NaluType::Sps => {
                    let id = self
                        .parser
                        .parse_sps(&nalu)
                        .map_err(|e| anyhow!("failed to parse SPS: {e}"))?
                        .seq_parameter_set_id;
                    track_param_set(&mut self.sps_raw, &mut self.params_dirty, id, &nalu);
                }
                NaluType::Pps => {
                    let id = self
                        .parser
                        .parse_pps(&nalu)
                        .map_err(|e| anyhow!("failed to parse PPS: {e}"))?
                        .pic_parameter_set_id;
                    track_param_set(&mut self.pps_raw, &mut self.params_dirty, id, &nalu);
                }
                NaluType::Slice | NaluType::SliceIdr => {
                    let nal_info = (nalu.header.type_ == NaluType::SliceIdr, nalu.header.ref_idc);
                    let bytes = nalu.as_ref().to_vec();
                    match self.parser.parse_slice_header(nalu) {
                        Ok(slice) => {
                            first_nal.get_or_insert(nal_info);
                            slices.push((slice.header, bytes));
                        }
                        // Usually a missing parameter set, before the first keyframe.
                        Err(e) if self.waiting_for_idr => debug!("skipping slice: {e}"),
                        Err(e) => bail!("failed to parse slice header: {e}"),
                    }
                }
                NaluType::SliceDpa | NaluType::SliceDpb | NaluType::SliceDpc => {
                    bail!("H.264 data partitioning isn't supported")
                }
                _ => (),
            }
        }

        let (Some((hdr, _)), Some((is_idr, ref_idc))) = (slices.first(), first_nal) else {
            return Ok(None);
        };

        let hdr = hdr.clone();
        let pps = self
            .parser
            .get_pps(hdr.pic_parameter_set_id)
            .ok_or_else(|| anyhow!("missing PPS {}", hdr.pic_parameter_set_id))?
            .clone();
        let sps = pps.sps.clone();

        if !sps.frame_mbs_only_flag || hdr.field_pic_flag {
            bail!("interlaced H.264 isn't supported");
        }

        if is_idr {
            self.waiting_for_idr = false;
            self.stream_info = Some(stream_info(&sps)?);
        } else if self.waiting_for_idr {
            return Ok(None);
        }

        let frame_num = u32::from(hdr.frame_num);
        let max_frame_num = 1_u32 << (sps.log2_max_frame_num_minus4 + 4);
        if !is_idr {
            if let Some(prev) = self.prev.ref_frame_num {
                if frame_num != prev && frame_num != (prev + 1) % max_frame_num {
                    self.lose_references("gap in frame_num (lost reference frames)");
                    return Ok(None);
                }
            }
        }

        let is_reference = ref_idc != 0;
        let (top, bottom, poc_msb, frame_num_offset) =
            self.picture_order_count(&sps, &hdr, is_idr, is_reference, max_frame_num);

        // References available to the current picture, before marking.
        let refs_for_decode = self.refs.clone();

        let Some(setup_slot) = self.slots.alloc() else {
            bail!("no free DPB slots");
        };

        // Reference picture marking (8.2.5), which also determines whether
        // the current picture becomes a long-term reference.
        let marking = &hdr.dec_ref_pic_marking;
        let mut current_long_term = None;
        let mut had_mmco5 = false;
        if is_reference {
            if is_idr {
                self.free_refs(|_| true);
                if marking.long_term_reference_flag {
                    current_long_term = Some(0);
                }
            } else if marking.adaptive_ref_pic_marking_mode_flag {
                for op in &marking.inner {
                    let pic_num_x =
                        i64::from(frame_num) - (i64::from(op.difference_of_pic_nums_minus1) + 1);
                    match op.memory_management_control_operation {
                        1 => self.free_refs(|r| {
                            r.long_term_frame_idx.is_none()
                                && frame_num_wrap(r, frame_num, max_frame_num) == pic_num_x
                        }),
                        // For frames, LongTermPicNum equals LongTermFrameIdx.
                        2 => {
                            self.free_refs(|r| r.long_term_frame_idx == Some(op.long_term_pic_num))
                        }
                        3 => {
                            let idx = op.long_term_frame_idx;
                            self.free_refs(|r| {
                                r.long_term_frame_idx == Some(idx)
                                    && frame_num_wrap(r, frame_num, max_frame_num) != pic_num_x
                            });
                            if let Some(r) = self.refs.iter_mut().find(|r| {
                                r.long_term_frame_idx.is_none()
                                    && frame_num_wrap(r, frame_num, max_frame_num) == pic_num_x
                            }) {
                                r.long_term_frame_idx = Some(idx);
                            }
                        }
                        4 => {
                            // No long-term frame indices are allowed above the new maximum.
                            let max_plus1 = op.max_long_term_frame_idx.to_value_plus1();
                            self.free_refs(|r| {
                                r.long_term_frame_idx.is_some_and(|idx| idx + 1 > max_plus1)
                            });
                        }
                        5 => {
                            self.free_refs(|_| true);
                            had_mmco5 = true;
                        }
                        6 => {
                            let idx = op.long_term_frame_idx;
                            self.free_refs(|r| r.long_term_frame_idx == Some(idx));
                            current_long_term = Some(idx);
                        }
                        _ => (),
                    }
                }
            } else {
                // Sliding window (8.2.5.3).
                let max_refs = usize::from(sps.max_num_ref_frames.max(1));
                if self.refs.len() >= max_refs {
                    let oldest = self
                        .refs
                        .iter()
                        .filter(|r| r.long_term_frame_idx.is_none())
                        .min_by_key(|r| frame_num_wrap(r, frame_num, max_frame_num))
                        .map(|r| r.slot);
                    if let Some(slot) = oldest {
                        self.free_refs(|r| r.slot == slot);
                    }
                }
            }
        }

        // After MMCO 5, the current picture is treated as having frame_num 0
        // and its POC is rebased to 0 (8.2.1).
        let (stored_frame_num, stored_poc) = if had_mmco5 {
            let temp = top.min(bottom);
            (0, [top - temp, bottom - temp])
        } else {
            (frame_num, [top, bottom])
        };

        let current = RefPic {
            slot: setup_slot,
            frame_num: stored_frame_num,
            long_term_frame_idx: current_long_term,
            poc: stored_poc,
        };

        if is_reference {
            self.refs.push(current);
            self.prev.ref_frame_num = Some(stored_frame_num);
            if had_mmco5 {
                self.prev.ref_poc_msb = 0;
                self.prev.ref_poc_lsb = stored_poc[0];
            } else {
                self.prev.ref_poc_msb = poc_msb;
                self.prev.ref_poc_lsb = i32::from(hdr.pic_order_cnt_lsb);
            }
        } else {
            self.slots.free(setup_slot);
        }

        self.prev.frame_num = stored_frame_num;
        self.prev.frame_num_offset = if had_mmco5 { 0 } else { frame_num_offset };

        let mut info: native::StdVideoDecodeH264PictureInfo = unsafe { std::mem::zeroed() };
        info.flags.set_IdrPicFlag(is_idr as u32);
        info.flags
            .set_is_intra(slices.iter().all(|(h, _)| h.slice_type.is_i()) as u32);
        info.flags.set_is_reference(is_reference as u32);
        info.seq_parameter_set_id = sps.seq_parameter_set_id;
        info.pic_parameter_set_id = pps.pic_parameter_set_id;
        info.frame_num = hdr.frame_num;
        info.idr_pic_id = hdr.idr_pic_id;
        info.PicOrderCnt = [top, bottom];

        let (bitstream, slice_offsets) =
            super::annex_b(slices.iter().map(|(_, bytes)| bytes.as_slice()));

        Ok(Some(Picture {
            bitstream,
            slice_offsets,
            setup_slot,
            is_reference,
            is_keyframe: is_idr,
            poc: top.min(bottom),
            ref_slots: refs_for_decode.iter().map(|r| r.slot).collect(),
            std: StdPicture::H264 {
                info,
                setup: reference_info(&current),
                refs: refs_for_decode.iter().map(reference_info).collect(),
            },
        }))
    }

    /// Computes TopFieldOrderCnt and BottomFieldOrderCnt (8.2.1), along with
    /// the POC MSB (type 0) and FrameNumOffset (types 1 and 2) to carry forward.
    fn picture_order_count(
        &self,
        sps: &Sps,
        hdr: &SliceHeader,
        is_idr: bool,
        is_reference: bool,
        max_frame_num: u32,
    ) -> (i32, i32, i32, u32) {
        let frame_num = u32::from(hdr.frame_num);
        let frame_num_offset = if is_idr {
            0
        } else if self.prev.frame_num > frame_num {
            self.prev.frame_num_offset + max_frame_num
        } else {
            self.prev.frame_num_offset
        };

        match sps.pic_order_cnt_type {
            0 => {
                let max_lsb = 1_i32 << (sps.log2_max_pic_order_cnt_lsb_minus4 + 4);
                let (prev_msb, prev_lsb) = if is_idr {
                    (0, 0)
                } else {
                    (self.prev.ref_poc_msb, self.prev.ref_poc_lsb)
                };

                let lsb = i32::from(hdr.pic_order_cnt_lsb);
                let msb = if lsb < prev_lsb && prev_lsb - lsb >= max_lsb / 2 {
                    prev_msb + max_lsb
                } else if lsb > prev_lsb && lsb - prev_lsb > max_lsb / 2 {
                    prev_msb - max_lsb
                } else {
                    prev_msb
                };

                let top = msb + lsb;
                (
                    top,
                    top + hdr.delta_pic_order_cnt_bottom,
                    msb,
                    frame_num_offset,
                )
            }
            1 => {
                let cycle_len = u32::from(sps.num_ref_frames_in_pic_order_cnt_cycle);
                let mut abs_frame_num = if cycle_len != 0 {
                    frame_num_offset + frame_num
                } else {
                    0
                };

                if !is_reference && abs_frame_num > 0 {
                    abs_frame_num -= 1;
                }

                let mut expected = 0;
                if abs_frame_num > 0 {
                    let cycle_cnt = (abs_frame_num - 1) / cycle_len;
                    let in_cycle = (abs_frame_num - 1) % cycle_len;
                    expected = cycle_cnt as i32 * sps.expected_delta_per_pic_order_cnt_cycle
                        + sps.offset_for_ref_frame[..=in_cycle as usize]
                            .iter()
                            .sum::<i32>();
                }

                if !is_reference {
                    expected += sps.offset_for_non_ref_pic;
                }

                let top = expected + hdr.delta_pic_order_cnt[0];
                let bottom = top + sps.offset_for_top_to_bottom_field + hdr.delta_pic_order_cnt[1];
                (top, bottom, 0, frame_num_offset)
            }
            _ => {
                let poc = if is_idr {
                    0
                } else if !is_reference {
                    2 * (frame_num_offset + frame_num) as i32 - 1
                } else {
                    2 * (frame_num_offset + frame_num) as i32
                };

                (poc, poc, 0, frame_num_offset)
            }
        }
    }

    fn free_refs(&mut self, mut pred: impl FnMut(&RefPic) -> bool) {
        let slots = &mut self.slots;
        self.refs.retain(|r| {
            if pred(r) {
                slots.free(r.slot);
                false
            } else {
                true
            }
        });
    }

    /// Creates session parameters containing every SPS and PPS seen so far.
    pub(super) fn create_session_parameters(
        &mut self,
        session: vk::VideoSessionKHR,
        create: impl FnOnce(
            &vk::VideoSessionParametersCreateInfoKHR,
        ) -> anyhow::Result<vk::VideoSessionParametersKHR>,
    ) -> anyhow::Result<vk::VideoSessionParametersKHR> {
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
        let sps_scaling: Vec<Box<native::StdVideoH264ScalingLists>> = spss
            .iter()
            .map(|s| Box::new(scaling_lists(&s.scaling_lists_4x4, &s.scaling_lists_8x8)))
            .collect();
        let sps_vui: Vec<Box<native::StdVideoH264SequenceParameterSetVui>> =
            spss.iter().map(|s| Box::new(vui(s))).collect();
        let pps_scaling: Vec<Box<native::StdVideoH264ScalingLists>> = ppss
            .iter()
            .map(|p| Box::new(scaling_lists(&p.scaling_lists_4x4, &p.scaling_lists_8x8)))
            .collect();

        let std_spss: Vec<native::StdVideoH264SequenceParameterSet> = spss
            .iter()
            .zip(&sps_scaling)
            .zip(&sps_vui)
            .map(|((s, scaling), vui)| std_sps(s, scaling, vui))
            .collect();
        let std_ppss: Vec<native::StdVideoH264PictureParameterSet> = ppss
            .iter()
            .zip(&pps_scaling)
            .map(|(p, scaling)| std_pps(p, scaling))
            .collect();

        let add_info = vk::VideoDecodeH264SessionParametersAddInfoKHR::default()
            .std_sp_ss(&std_spss)
            .std_pp_ss(&std_ppss);
        let mut h264_info = vk::VideoDecodeH264SessionParametersCreateInfoKHR::default()
            .max_std_sps_count(std_spss.len() as u32)
            .max_std_pps_count(std_ppss.len() as u32)
            .parameters_add_info(&add_info);
        let create_info = vk::VideoSessionParametersCreateInfoKHR::default()
            .video_session(session)
            .push_next(&mut h264_info);

        let params = create(&create_info)?;
        self.params_dirty = false;
        Ok(params)
    }
}

fn track_param_set(store: &mut BTreeMap<u8, Vec<u8>>, dirty: &mut bool, id: u8, nalu: &Nalu<'_>) {
    let bytes = nalu.as_ref();
    if store.get(&id).map(Vec::as_slice) != Some(bytes) {
        store.insert(id, bytes.to_vec());
        *dirty = true;
    }
}

/// FrameNumWrap (8-27), which equals PicNum for frames.
fn frame_num_wrap(r: &RefPic, frame_num: u32, max_frame_num: u32) -> i64 {
    if r.frame_num > frame_num {
        i64::from(r.frame_num) - i64::from(max_frame_num)
    } else {
        i64::from(r.frame_num)
    }
}

fn reference_info(r: &RefPic) -> native::StdVideoDecodeH264ReferenceInfo {
    let mut info: native::StdVideoDecodeH264ReferenceInfo = unsafe { std::mem::zeroed() };
    match r.long_term_frame_idx {
        // For long-term references, FrameNum holds LongTermFrameIdx.
        Some(idx) => {
            info.flags.set_used_for_long_term_reference(1);
            info.FrameNum = idx as u16;
        }
        None => info.FrameNum = r.frame_num as u16,
    }

    info.PicOrderCnt = r.poc;
    info
}

fn stream_info(sps: &Sps) -> anyhow::Result<StreamInfo> {
    if sps.chroma_format_idc != 1 || sps.separate_colour_plane_flag {
        bail!("only 4:2:0 H.264 is supported");
    }

    if sps.bit_depth_luma_minus8 != 0 || sps.bit_depth_chroma_minus8 != 0 {
        bail!("only 8-bit H.264 is supported");
    }

    let profile_idc = match sps.profile_idc {
        66 => native::StdVideoH264ProfileIdc_STD_VIDEO_H264_PROFILE_IDC_BASELINE,
        77 => native::StdVideoH264ProfileIdc_STD_VIDEO_H264_PROFILE_IDC_MAIN,
        100 => native::StdVideoH264ProfileIdc_STD_VIDEO_H264_PROFILE_IDC_HIGH,
        v => bail!("unsupported H.264 profile_idc {v}"),
    };

    let coded_width = (u32::from(sps.pic_width_in_mbs_minus1) + 1) * 16;
    let coded_height = (u32::from(sps.pic_height_in_map_units_minus1) + 1) * 16;

    // CropUnitX and CropUnitY are both 2 for progressive 4:2:0 (7-19, 7-20).
    let (left, right, top, bottom) = if sps.frame_cropping_flag {
        (
            sps.frame_crop_left_offset * 2,
            sps.frame_crop_right_offset * 2,
            sps.frame_crop_top_offset * 2,
            sps.frame_crop_bottom_offset * 2,
        )
    } else {
        (0, 0, 0, 0)
    };

    let vui = &sps.vui_parameters;
    let (color_space, full_range) = color_params(
        sps.vui_parameters_present_flag && vui.colour_description_present_flag,
        u32::from(vui.colour_primaries),
        u32::from(vui.transfer_characteristics),
        sps.vui_parameters_present_flag && vui.video_full_range_flag,
    )?;

    Ok(StreamInfo {
        profile_idc,
        bit_depth: 8,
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
        max_refs: usize::from(sps.max_num_ref_frames.max(1)),
        reorders: sps.vui_parameters_present_flag
            && vui.bitstream_restriction_flag
            && vui.max_num_reorder_frames > 0,
        color_space,
        full_range,
    })
}

fn level_idc(level: u8) -> native::StdVideoH264LevelIdc {
    use native::*;
    match level {
        0..=10 => StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_1_0,
        11 => StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_1_1,
        12 => StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_1_2,
        13..=19 => StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_1_3,
        20 => StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_2_0,
        21 => StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_2_1,
        22..=29 => StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_2_2,
        30 => StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_3_0,
        31 => StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_3_1,
        32..=39 => StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_3_2,
        40 => StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_4_0,
        41 => StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_4_1,
        42..=49 => StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_4_2,
        50 => StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_5_0,
        51 => StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_5_1,
        52..=59 => StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_5_2,
        60 => StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_6_0,
        61 => StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_6_1,
        _ => StdVideoH264LevelIdc_STD_VIDEO_H264_LEVEL_IDC_6_2,
    }
}

fn scaling_lists(l4x4: &[[u8; 16]; 6], l8x8: &[[u8; 64]; 6]) -> native::StdVideoH264ScalingLists {
    native::StdVideoH264ScalingLists {
        // The parser has already applied the fallback rules, so every list
        // (six 4x4 and two 8x8 for 4:2:0) is explicitly present.
        scaling_list_present_mask: 0xff,
        use_default_scaling_matrix_mask: 0,
        ScalingList4x4: *l4x4,
        ScalingList8x8: *l8x8,
    }
}

fn vui(sps: &Sps) -> native::StdVideoH264SequenceParameterSetVui {
    let v = &sps.vui_parameters;
    let mut vui: native::StdVideoH264SequenceParameterSetVui = unsafe { std::mem::zeroed() };
    let f = &mut vui.flags;
    f.set_aspect_ratio_info_present_flag(v.aspect_ratio_info_present_flag as u32);
    f.set_overscan_info_present_flag(v.overscan_info_present_flag as u32);
    f.set_overscan_appropriate_flag(v.overscan_appropriate_flag as u32);
    f.set_video_signal_type_present_flag(v.video_signal_type_present_flag as u32);
    f.set_video_full_range_flag(v.video_full_range_flag as u32);
    f.set_color_description_present_flag(v.colour_description_present_flag as u32);
    f.set_chroma_loc_info_present_flag(v.chroma_loc_info_present_flag as u32);
    f.set_timing_info_present_flag(v.timing_info_present_flag as u32);
    f.set_fixed_frame_rate_flag(v.fixed_frame_rate_flag as u32);
    f.set_bitstream_restriction_flag(v.bitstream_restriction_flag as u32);
    // HRD parameters aren't needed for decoding, so they're left out.

    vui.aspect_ratio_idc = u32::from(v.aspect_ratio_idc) as _;
    vui.sar_width = v.sar_width;
    vui.sar_height = v.sar_height;
    vui.video_format = v.video_format;
    vui.colour_primaries = v.colour_primaries;
    vui.transfer_characteristics = v.transfer_characteristics;
    vui.matrix_coefficients = v.matrix_coefficients;
    vui.num_units_in_tick = v.num_units_in_tick;
    vui.time_scale = v.time_scale;
    vui.max_num_reorder_frames = v.max_num_reorder_frames as u8;
    vui.max_dec_frame_buffering = v.max_dec_frame_buffering as u8;
    vui.chroma_sample_loc_type_top_field = v.chroma_sample_loc_type_top_field;
    vui.chroma_sample_loc_type_bottom_field = v.chroma_sample_loc_type_bottom_field;
    vui
}

fn std_sps(
    s: &Sps,
    scaling: &native::StdVideoH264ScalingLists,
    vui: &native::StdVideoH264SequenceParameterSetVui,
) -> native::StdVideoH264SequenceParameterSet {
    let mut sps: native::StdVideoH264SequenceParameterSet = unsafe { std::mem::zeroed() };
    let f = &mut sps.flags;
    f.set_constraint_set0_flag(s.constraint_set0_flag as u32);
    f.set_constraint_set1_flag(s.constraint_set1_flag as u32);
    f.set_constraint_set2_flag(s.constraint_set2_flag as u32);
    f.set_constraint_set3_flag(s.constraint_set3_flag as u32);
    f.set_constraint_set4_flag(s.constraint_set4_flag as u32);
    f.set_constraint_set5_flag(s.constraint_set5_flag as u32);
    f.set_direct_8x8_inference_flag(s.direct_8x8_inference_flag as u32);
    f.set_mb_adaptive_frame_field_flag(s.mb_adaptive_frame_field_flag as u32);
    f.set_frame_mbs_only_flag(s.frame_mbs_only_flag as u32);
    f.set_delta_pic_order_always_zero_flag(s.delta_pic_order_always_zero_flag as u32);
    f.set_separate_colour_plane_flag(s.separate_colour_plane_flag as u32);
    f.set_gaps_in_frame_num_value_allowed_flag(s.gaps_in_frame_num_value_allowed_flag as u32);
    f.set_qpprime_y_zero_transform_bypass_flag(s.qpprime_y_zero_transform_bypass_flag as u32);
    f.set_frame_cropping_flag(s.frame_cropping_flag as u32);
    f.set_seq_scaling_matrix_present_flag(s.seq_scaling_matrix_present_flag as u32);
    f.set_vui_parameters_present_flag(s.vui_parameters_present_flag as u32);

    sps.profile_idc = u32::from(s.profile_idc) as _;
    sps.level_idc = level_idc(s.level_idc as u8);
    sps.chroma_format_idc = u32::from(s.chroma_format_idc) as _;
    sps.seq_parameter_set_id = s.seq_parameter_set_id;
    sps.bit_depth_luma_minus8 = s.bit_depth_luma_minus8;
    sps.bit_depth_chroma_minus8 = s.bit_depth_chroma_minus8;
    sps.log2_max_frame_num_minus4 = s.log2_max_frame_num_minus4;
    sps.pic_order_cnt_type = u32::from(s.pic_order_cnt_type) as _;
    sps.offset_for_non_ref_pic = s.offset_for_non_ref_pic;
    sps.offset_for_top_to_bottom_field = s.offset_for_top_to_bottom_field;
    sps.log2_max_pic_order_cnt_lsb_minus4 = s.log2_max_pic_order_cnt_lsb_minus4;
    sps.num_ref_frames_in_pic_order_cnt_cycle = s.num_ref_frames_in_pic_order_cnt_cycle;
    sps.max_num_ref_frames = s.max_num_ref_frames;
    sps.pic_width_in_mbs_minus1 = u32::from(s.pic_width_in_mbs_minus1);
    sps.pic_height_in_map_units_minus1 = u32::from(s.pic_height_in_map_units_minus1);
    sps.frame_crop_left_offset = s.frame_crop_left_offset;
    sps.frame_crop_right_offset = s.frame_crop_right_offset;
    sps.frame_crop_top_offset = s.frame_crop_top_offset;
    sps.frame_crop_bottom_offset = s.frame_crop_bottom_offset;
    sps.pOffsetForRefFrame = s.offset_for_ref_frame.as_ptr();
    if s.seq_scaling_matrix_present_flag {
        sps.pScalingLists = scaling;
    }
    if s.vui_parameters_present_flag {
        sps.pSequenceParameterSetVui = vui;
    }
    sps
}

fn std_pps(
    p: &Pps,
    scaling: &native::StdVideoH264ScalingLists,
) -> native::StdVideoH264PictureParameterSet {
    let mut pps: native::StdVideoH264PictureParameterSet = unsafe { std::mem::zeroed() };
    let f = &mut pps.flags;
    f.set_transform_8x8_mode_flag(p.transform_8x8_mode_flag as u32);
    f.set_redundant_pic_cnt_present_flag(p.redundant_pic_cnt_present_flag as u32);
    f.set_constrained_intra_pred_flag(p.constrained_intra_pred_flag as u32);
    f.set_deblocking_filter_control_present_flag(p.deblocking_filter_control_present_flag as u32);
    f.set_weighted_pred_flag(p.weighted_pred_flag as u32);
    f.set_bottom_field_pic_order_in_frame_present_flag(
        p.bottom_field_pic_order_in_frame_present_flag as u32,
    );
    f.set_entropy_coding_mode_flag(p.entropy_coding_mode_flag as u32);
    f.set_pic_scaling_matrix_present_flag(p.pic_scaling_matrix_present_flag as u32);

    pps.seq_parameter_set_id = p.seq_parameter_set_id;
    pps.pic_parameter_set_id = p.pic_parameter_set_id;
    pps.num_ref_idx_l0_default_active_minus1 = p.num_ref_idx_l0_default_active_minus1;
    pps.num_ref_idx_l1_default_active_minus1 = p.num_ref_idx_l1_default_active_minus1;
    pps.weighted_bipred_idc = u32::from(p.weighted_bipred_idc) as _;
    pps.pic_init_qp_minus26 = p.pic_init_qp_minus26;
    pps.pic_init_qs_minus26 = p.pic_init_qs_minus26;
    pps.chroma_qp_index_offset = p.chroma_qp_index_offset;
    pps.second_chroma_qp_index_offset = p.second_chroma_qp_index_offset;
    if p.pic_scaling_matrix_present_flag {
        pps.pScalingLists = scaling;
    }
    pps
}

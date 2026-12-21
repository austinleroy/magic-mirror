// Copyright 2024 Colin Marc <hi@colinmarc.com>
//
// SPDX-License-Identifier: MIT

//! Hardware decoding with Vulkan Video.
//!
//! Each packet from the server is one access unit. It's parsed on the calling
//! thread (see the `h264` and `h265` modules), decoded on the decode queue
//! into a layer of the DPB image (or a separate output image, on drivers that
//! require it), and then copied on the present queue into the texture that the
//! renderer samples.
//!
//! Two timeline semaphores order the work between queues: every copy waits for
//! the latest decode, and every decode waits for the latest copy. That makes
//! it safe for a decode to reuse or reference a DPB slot that a copy is
//! reading, and the copy is cheap enough that the serialization doesn't
//! matter.

use std::{sync::Arc, time};

use anyhow::{anyhow, bail, Context as _};
use ash::{
    khr::{video_decode_queue, video_queue},
    vk::{self, native},
};
use mm_protocol as protocol;
use tracing::{debug, trace, trace_span, warn};

use super::{
    ColorSpace, FrameMetadata, Undecoded, VideoStreamEvent, VideoStreamParams, DECODER_INIT_TIMEOUT,
};
use crate::{stats::STATS, vulkan::*};

mod h264;
mod h265;

/// The number of decodes that can be in flight at once.
const DECODE_RING_SIZE: usize = 4;
/// The number of output images used when the DPB and output are distinct.
const OUTPUT_RING_SIZE: usize = 2;
/// Extra DPB slots beyond the codec's requirement, so a slot that was just
/// freed doesn't have to be reused immediately.
const EXTRA_DPB_SLOTS: usize = 1;

/// Returns true if the device can decode the codec with Vulkan Video.
pub(super) fn supports_codec(vk: &VkContext, codec: protocol::VideoCodec) -> bool {
    let info = &vk.device_info;
    vk.decode_queue.is_some()
        && info.supports_vulkan_decode
        && match codec {
            protocol::VideoCodec::H264 => info.supports_h264,
            protocol::VideoCodec::H265 => info.supports_h265,
            _ => false,
        }
}

/// Stream properties, derived from the active SPS at a keyframe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct StreamInfo {
    /// The std profile idc (`StdVideoH264ProfileIdc` or `StdVideoH265ProfileIdc`).
    pub profile_idc: u32,
    pub bit_depth: u8,
    pub coded_extent: vk::Extent2D,
    /// The cropped region of the coded picture to display.
    pub visible: vk::Rect2D,
    /// The maximum number of reference pictures, not counting the current one.
    pub max_refs: usize,
    /// Whether pictures may be output in a different order than they're
    /// decoded.
    pub reorders: bool,
    pub color_space: ColorSpace,
    pub full_range: bool,
}

/// A picture ready to be decoded.
pub(super) struct Picture {
    /// The slice NAL units, each prefixed with a start code.
    pub bitstream: Vec<u8>,
    pub slice_offsets: Vec<u32>,
    /// The DPB slot the picture is decoded into.
    pub setup_slot: usize,
    /// Whether the picture stays in its slot as a reference.
    pub is_reference: bool,
    /// An IDR (H.264) or IRAP (H.265) picture.
    pub is_keyframe: bool,
    pub poc: i32,
    /// The DPB slots of the reference pictures, in the same order as the std
    /// reference infos.
    pub ref_slots: Vec<usize>,
    pub std: StdPicture,
}

pub(super) enum StdPicture {
    H264 {
        info: native::StdVideoDecodeH264PictureInfo,
        setup: native::StdVideoDecodeH264ReferenceInfo,
        refs: Vec<native::StdVideoDecodeH264ReferenceInfo>,
    },
    H265 {
        info: native::StdVideoDecodeH265PictureInfo,
        setup: native::StdVideoDecodeH265ReferenceInfo,
        refs: Vec<native::StdVideoDecodeH265ReferenceInfo>,
    },
}

/// Tracks which DPB slots hold pictures.
pub(super) struct SlotPool {
    used: Vec<bool>,
}

impl SlotPool {
    pub(super) fn new(size: usize) -> Self {
        Self {
            used: vec![false; size],
        }
    }

    pub(super) fn alloc(&mut self) -> Option<usize> {
        let idx = self.used.iter().position(|used| !used)?;
        self.used[idx] = true;
        Some(idx)
    }

    pub(super) fn free(&mut self, idx: usize) {
        self.used[idx] = false;
    }

    pub(super) fn clear(&mut self) {
        self.used.fill(false);
    }
}

/// Concatenates NAL units, each with a start code, returning the data and the
/// offset of each start code.
pub(super) fn annex_b<'a>(nalus: impl Iterator<Item = &'a [u8]>) -> (Vec<u8>, Vec<u32>) {
    let mut data = Vec::new();
    let mut offsets = Vec::new();
    for nalu in nalus {
        offsets.push(data.len() as u32);
        data.extend_from_slice(&[0, 0, 1]);
        data.extend_from_slice(nalu);
    }

    (data, offsets)
}

/// Maps VUI color description values (ITU-T H.273) to a color space.
pub(super) fn color_params(
    described: bool,
    primaries: u32,
    transfer: u32,
    full_range: bool,
) -> anyhow::Result<(ColorSpace, bool)> {
    if !described {
        warn!("video stream has unspecified color primaries or transfer function");
        return Ok((ColorSpace::Bt709, full_range));
    }

    let color_space = match (primaries, transfer) {
        (1, 1) => ColorSpace::Bt709,
        (9, 16) => ColorSpace::Bt2020Pq,
        // Unspecified.
        (2, 2) => ColorSpace::Bt709,
        (p, t) => bail!("unexpected color description: primaries {p}, transfer {t}"),
    };

    Ok((color_space, full_range))
}

/// The codec-specific bitstream state.
enum Codec {
    H264(h264::H264),
    H265(h265::H265),
}

impl Codec {
    fn new(codec: protocol::VideoCodec, num_slots: usize) -> anyhow::Result<Self> {
        Ok(match codec {
            protocol::VideoCodec::H264 => Self::H264(h264::H264::new(num_slots)),
            protocol::VideoCodec::H265 => Self::H265(h265::H265::new(num_slots)),
            c => bail!("unsupported codec for vulkan decode: {c:?}"),
        })
    }

    fn decode_au(&mut self, data: &[u8]) -> anyhow::Result<Option<Picture>> {
        match self {
            Self::H264(c) => c.decode_au(data),
            Self::H265(c) => c.decode_au(data),
        }
    }

    fn stream_info(&self) -> Option<&StreamInfo> {
        match self {
            Self::H264(c) => c.stream_info(),
            Self::H265(c) => c.stream_info(),
        }
    }

    fn params_dirty(&self) -> bool {
        match self {
            Self::H264(c) => c.params_dirty(),
            Self::H265(c) => c.params_dirty(),
        }
    }

    fn take_needs_refresh(&mut self) -> bool {
        match self {
            Self::H264(c) => c.take_needs_refresh(),
            Self::H265(c) => c.take_needs_refresh(),
        }
    }

    fn create_session_parameters(
        &mut self,
        session: vk::VideoSessionKHR,
        create: impl FnOnce(
            &vk::VideoSessionParametersCreateInfoKHR,
        ) -> anyhow::Result<vk::VideoSessionParametersKHR>,
    ) -> anyhow::Result<vk::VideoSessionParametersKHR> {
        match self {
            Self::H264(c) => c.create_session_parameters(session, create),
            Self::H265(c) => c.create_session_parameters(session, create),
        }
    }
}

/// Receives packets until a keyframe with parameter sets arrives.
pub(super) struct DecoderInit {
    pub(super) vk: Arc<VkContext>,
    pub(super) stream_seq: u64,
    pub(super) codec: protocol::VideoCodec,
    pub(super) width: u32,
    pub(super) height: u32,
    started: time::Instant,
    probe: Codec,
    packets: Vec<Undecoded>,
}

impl DecoderInit {
    pub(super) fn new(
        vk: Arc<VkContext>,
        stream_seq: u64,
        codec: protocol::VideoCodec,
        width: u32,
        height: u32,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            vk,
            stream_seq,
            codec,
            width,
            height,
            started: time::Instant::now(),
            // Plenty of slots, since nothing is actually decoded.
            probe: Codec::new(codec, 32)?,
            packets: Vec::new(),
        })
    }

    #[cfg(feature = "ffmpeg")]
    pub(super) fn buffered_packets(&self) -> Vec<Undecoded> {
        self.packets.clone()
    }

    /// Returns true once a keyframe has been seen, and the decoder can be
    /// created.
    pub(super) fn send_packet(&mut self, buf: Undecoded) -> anyhow::Result<bool> {
        if self.started.elapsed() > DECODER_INIT_TIMEOUT {
            bail!("timed out waiting for video stream metadata");
        }

        let data = buf.data();
        self.packets.push(buf);
        self.probe.decode_au(&data)?;
        Ok(self.probe.stream_info().is_some())
    }

    pub(super) fn into_decoder<T>(
        self,
        proxy: winit::event_loop::EventLoopProxy<T>,
    ) -> anyhow::Result<(Decoder, Arc<VkImage>, VideoStreamParams)>
    where
        T: From<VideoStreamEvent> + Send + 'static,
    {
        let info = *self
            .probe
            .stream_info()
            .ok_or_else(|| anyhow!("no keyframe received yet"))?;

        let visible = info.visible.extent;
        if visible.width != self.width || visible.height != self.height {
            bail!(
                "unexpected video stream dimensions: {}x{} (expected {}x{})",
                visible.width,
                visible.height,
                self.width,
                self.height
            );
        }

        let mut decoder = Decoder::new(self.vk, self.stream_seq, self.codec, info)?;

        // Decode everything received so far. Frames before the keyframe are
        // skipped by the codec state.
        for packet in self.packets {
            decoder.send_packet(packet)?;
        }

        // Only start notifying the renderer once the stream is ready.
        decoder.notify = Some(Box::new(move || {
            proxy
                .send_event(VideoStreamEvent::VideoFrameAvailable.into())
                .is_ok()
        }));

        let texture = decoder.texture.clone();
        let params = VideoStreamParams {
            width: visible.width,
            height: visible.height,
            color_space: info.color_space,
            color_full_range: info.full_range,
        };

        Ok((decoder, texture, params))
    }
}

struct VideoFns {
    instance: video_queue::Instance,
    queue: video_queue::Device,
    decode: video_decode_queue::Device,
}

/// How decoded pictures are written, depending on driver support.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputMode {
    /// The decoded picture is written to the DPB slot, and copied from there.
    Coincide,
    /// The decoded picture is written to a separate output image.
    Distinct,
}

struct DecodeFrame {
    cb: vk::CommandBuffer,
    bitstream: VkHostBuffer,
    bitstream_size: usize,
    /// The decode timeline value signaled by the last use of this frame.
    value: u64,
}

struct CopyFrame {
    cb: vk::CommandBuffer,
    /// The copy timeline value signaled by the last use of this frame.
    value: u64,
}

/// A decoded picture, waiting to be copied to the texture.
#[derive(Debug, Clone, Copy)]
struct Decoded {
    meta: FrameMetadata,
    decode_value: u64,
    image: vk::Image,
    layer: u32,
    layout: vk::ImageLayout,
}

struct OwnedImage {
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
}

pub(super) struct Decoder {
    pub(super) stream_seq: u64,
    codec: Codec,
    info: StreamInfo,
    profile: ProfileDesc,
    fns: VideoFns,

    session: vk::VideoSessionKHR,
    session_memory: Vec<vk::DeviceMemory>,
    session_params: vk::VideoSessionParametersKHR,
    needs_reset: bool,

    mode: OutputMode,
    format: vk::Format,
    coded_extent: vk::Extent2D,
    bitstream_size_alignment: u64,
    dpb: OwnedImage,
    outputs: Vec<OwnedImage>,
    output_idx: usize,

    decode_sem: vk::Semaphore,
    copy_sem: vk::Semaphore,
    decodes_submitted: u64,
    copies_submitted: u64,
    decode_frames: Vec<DecodeFrame>,
    decode_frame_idx: usize,
    copy_frames: Vec<CopyFrame>,
    copy_frame_idx: usize,

    texture: Arc<VkImage>,
    latest: Option<Decoded>,
    prepared_frame_info: Option<FrameMetadata>,
    needs_refresh: bool,
    notify: Option<Box<dyn Fn() -> bool>>,
    last_poc: Option<i32>,
    warned_reorder: bool,

    vk: Arc<VkContext>,
}

impl Decoder {
    fn new(
        vk: Arc<VkContext>,
        stream_seq: u64,
        codec: protocol::VideoCodec,
        info: StreamInfo,
    ) -> anyhow::Result<Self> {
        let fns = VideoFns {
            instance: video_queue::Instance::new(&vk.entry, &vk.instance),
            queue: video_queue::Device::new(&vk.instance, &vk.device),
            decode: video_decode_queue::Device::new(&vk.instance, &vk.device),
        };

        let profile = ProfileDesc { codec, info };
        let caps = profile.capabilities(&fns, vk.pdevice)?;
        debug!(?caps, "vulkan video decode capabilities");
        let decode_flags = caps.decode_flags;

        let coded_extent = vk::Extent2D {
            width: info
                .coded_extent
                .width
                .next_multiple_of(caps.picture_access_granularity.width.max(1)),
            height: info
                .coded_extent
                .height
                .next_multiple_of(caps.picture_access_granularity.height.max(1)),
        };

        if coded_extent.width > caps.max_coded_extent.width
            || coded_extent.height > caps.max_coded_extent.height
            || coded_extent.width < caps.min_coded_extent.width
            || coded_extent.height < caps.min_coded_extent.height
        {
            bail!(
                "video resolution {}x{} not supported by the decoder",
                coded_extent.width,
                coded_extent.height
            );
        }

        let num_slots = info.max_refs + 1 + EXTRA_DPB_SLOTS;
        if (info.max_refs + 1) as u32 > caps.max_dpb_slots {
            bail!(
                "stream needs {} DPB slots, but the decoder supports {}",
                info.max_refs + 1,
                caps.max_dpb_slots
            );
        }

        if info.max_refs as u32 > caps.max_active_reference_pictures {
            bail!(
                "stream needs {} active references, but the decoder supports {}",
                info.max_refs,
                caps.max_active_reference_pictures
            );
        }

        // Pictures are shown as soon as they're decoded, which is only correct
        // if the stream never reorders them. The server never does.
        if info.reorders {
            bail!("streams that reorder frames aren't supported");
        }

        let num_slots = num_slots.min(caps.max_dpb_slots as usize);
        let max_active_refs = info.max_refs as u32;

        // The texture uses the same format, so the copy is a plain image copy.
        let format = if info.bit_depth == 10 {
            vk::Format::G10X6_B10X6R10X6_2PLANE_420_UNORM_3PACK16
        } else {
            vk::Format::G8_B8R8_2PLANE_420_UNORM
        };

        let coincide_usage = vk::ImageUsageFlags::VIDEO_DECODE_DPB_KHR
            | vk::ImageUsageFlags::VIDEO_DECODE_DST_KHR
            | vk::ImageUsageFlags::TRANSFER_SRC;
        let output_usage =
            vk::ImageUsageFlags::VIDEO_DECODE_DST_KHR | vk::ImageUsageFlags::TRANSFER_SRC;

        // The images are created as optimally-tiled 2D images, so that
        // combination has to be supported for the usage.
        let supports_format = |usage| {
            profile
                .formats(&fns, vk.pdevice, usage)
                .map(|formats| {
                    formats.iter().any(|f| {
                        f.format == format
                            && f.image_type == vk::ImageType::TYPE_2D
                            && f.image_tiling == vk::ImageTiling::OPTIMAL
                    })
                })
                .unwrap_or(false)
        };

        let mode = if decode_flags
            .contains(vk::VideoDecodeCapabilityFlagsKHR::DPB_AND_OUTPUT_COINCIDE)
            && supports_format(coincide_usage)
        {
            OutputMode::Coincide
        } else if decode_flags.contains(vk::VideoDecodeCapabilityFlagsKHR::DPB_AND_OUTPUT_DISTINCT)
            && supports_format(vk::ImageUsageFlags::VIDEO_DECODE_DPB_KHR)
            && supports_format(output_usage)
        {
            OutputMode::Distinct
        } else {
            bail!("the decoder doesn't support {format:?} output that can be copied");
        };

        debug!(
            ?mode,
            ?format,
            num_slots,
            max_active_refs,
            "creating video session"
        );

        let decode_family = vk.device_info.decode_family.unwrap();
        let session = profile.with(|profile| {
            let create_info = vk::VideoSessionCreateInfoKHR::default()
                .queue_family_index(decode_family)
                .video_profile(profile)
                .picture_format(format)
                .max_coded_extent(coded_extent)
                .reference_picture_format(format)
                .max_dpb_slots(num_slots as u32)
                .max_active_reference_pictures(max_active_refs)
                .std_header_version(&caps.std_header_version);

            let mut session = vk::VideoSessionKHR::null();
            unsafe {
                (fns.queue.fp().create_video_session_khr)(
                    vk.device.handle(),
                    &create_info,
                    std::ptr::null(),
                    &mut session,
                )
                .result()
                .context("vkCreateVideoSessionKHR")?;
            }

            anyhow::Ok(session)
        })?;

        // From here on, Drop cleans up anything that has been created.
        let mut dec = Self {
            stream_seq,
            codec: Codec::new(codec, num_slots)?,
            info,
            profile,
            fns,
            session,
            session_memory: Vec::new(),
            session_params: vk::VideoSessionParametersKHR::null(),
            needs_reset: true,
            mode,
            format,
            coded_extent,
            // Bitstreams always start at offset 0, which satisfies the
            // offset alignment.
            bitstream_size_alignment: caps.min_bitstream_buffer_size_alignment.max(1),
            dpb: OwnedImage::null(),
            outputs: Vec::new(),
            output_idx: 0,
            decode_sem: vk::Semaphore::null(),
            copy_sem: vk::Semaphore::null(),
            decodes_submitted: 0,
            copies_submitted: 0,
            decode_frames: Vec::new(),
            decode_frame_idx: 0,
            copy_frames: Vec::new(),
            copy_frame_idx: 0,
            texture: Arc::new(VkImage::new(
                vk.clone(),
                format,
                info.visible.extent.width,
                info.visible.extent.height,
                vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED,
                vk::SharingMode::EXCLUSIVE,
                vk::ImageCreateFlags::empty(),
            )?),
            latest: None,
            prepared_frame_info: None,
            needs_refresh: false,
            notify: None,
            last_poc: None,
            warned_reorder: false,
            vk: vk.clone(),
        };

        unsafe {
            dec.bind_session_memory()?;

            let dpb_usage = match mode {
                OutputMode::Coincide => coincide_usage,
                OutputMode::Distinct => vk::ImageUsageFlags::VIDEO_DECODE_DPB_KHR,
            };
            let dpb_view_usage = match mode {
                OutputMode::Coincide => {
                    vk::ImageUsageFlags::VIDEO_DECODE_DPB_KHR
                        | vk::ImageUsageFlags::VIDEO_DECODE_DST_KHR
                }
                OutputMode::Distinct => vk::ImageUsageFlags::VIDEO_DECODE_DPB_KHR,
            };
            dec.dpb = dec.create_image(dpb_usage, dpb_view_usage, num_slots as u32)?;

            if mode == OutputMode::Distinct {
                for _ in 0..OUTPUT_RING_SIZE {
                    let output = dec.create_image(
                        output_usage,
                        vk::ImageUsageFlags::VIDEO_DECODE_DST_KHR,
                        1,
                    )?;
                    dec.outputs.push(output);
                }
            }

            dec.decode_sem = create_timeline_semaphore(&vk.device)?;
            dec.copy_sem = create_timeline_semaphore(&vk.device)?;

            let decode_pool = vk.decode_queue.as_ref().unwrap().command_pool;
            let initial_size = (coded_extent.width * coded_extent.height) as usize;
            for _ in 0..DECODE_RING_SIZE {
                let cb = create_command_buffer(&vk.device, decode_pool)?;
                let (bitstream, bitstream_size) = dec.create_bitstream_buffer(initial_size)?;
                dec.decode_frames.push(DecodeFrame {
                    cb,
                    bitstream,
                    bitstream_size,
                    value: 0,
                });
            }

            for _ in 0..2 {
                let cb = create_command_buffer(&vk.device, vk.present_queue.command_pool)?;
                dec.copy_frames.push(CopyFrame { cb, value: 0 });
            }
        }

        Ok(dec)
    }
}

impl Decoder {
    pub(super) fn send_packet(&mut self, buf: Undecoded) -> anyhow::Result<()> {
        let meta = FrameMetadata {
            stream_seq: self.stream_seq,
            seq: buf.seq(),
            pts: buf.pts(),
        };

        let data = buf.data();
        let pic = trace_span!("parse").in_scope(|| self.codec.decode_au(&data))?;
        self.needs_refresh |= self.codec.take_needs_refresh();

        let Some(pic) = pic else {
            return Ok(());
        };

        // The server starts a new stream whenever the parameters change.
        if self.codec.stream_info() != Some(&self.info) {
            bail!("video stream parameters changed mid-stream");
        }

        if pic.ref_slots.len() > self.info.max_refs {
            bail!("picture has more references than the stream allows");
        }

        // Pictures are shown in decoding order. That's only correct if the
        // stream doesn't reorder them, which some streams don't declare.
        if !pic.is_keyframe
            && self.last_poc.is_some_and(|last| pic.poc < last)
            && !self.warned_reorder
        {
            warn!("video stream reorders frames, but they're shown in decoding order");
            self.warned_reorder = true;
        }
        self.last_poc = Some(pic.poc);

        unsafe { self.submit_decode(&pic, meta)? };

        if let Some(notify) = &self.notify {
            notify();
        }

        Ok(())
    }

    /// Copies the most recently decoded picture to the texture, if there's a
    /// new one.
    pub(super) fn prepare_frame(&mut self) -> anyhow::Result<Option<FrameMetadata>> {
        let Some(decoded) = self.latest.take() else {
            return Ok(None);
        };

        unsafe {
            self.submit_copy(&decoded)
                .context("copying decoded frame to texture")?
        };

        if let Some(old) = self.prepared_frame_info.replace(decoded.meta) {
            debug!(
                stream_seq = old.stream_seq,
                seq = old.seq,
                "overwriting uploaded frame"
            );

            STATS.frame_discarded(old.stream_seq, old.seq);
        }

        Ok(Some(decoded.meta))
    }

    pub(super) fn mark_frame_rendered(&mut self) {
        if let Some(info) = self.prepared_frame_info.take() {
            STATS.frame_rendered(info.stream_seq, info.seq);
        }
    }

    pub(super) fn take_needs_refresh(&mut self) -> bool {
        std::mem::take(&mut self.needs_refresh)
    }

    unsafe fn submit_decode(&mut self, pic: &Picture, meta: FrameMetadata) -> anyhow::Result<()> {
        let device = self.vk.device.clone();

        // (Re)create the session parameters if new parameter sets arrived.
        if self.session_params == vk::VideoSessionParametersKHR::null() || self.codec.params_dirty()
        {
            if self.session_params != vk::VideoSessionParametersKHR::null() {
                // In-flight decodes may still use the old parameters.
                self.wait_decode(self.decodes_submitted)?;
                (self.fns.queue.fp().destroy_video_session_parameters_khr)(
                    device.handle(),
                    self.session_params,
                    std::ptr::null(),
                );
                self.session_params = vk::VideoSessionParametersKHR::null();
            }

            let create_fn = self.fns.queue.fp().create_video_session_parameters_khr;
            let device_handle = device.handle();
            self.session_params = self.codec.create_session_parameters(self.session, |info| {
                let mut params = vk::VideoSessionParametersKHR::null();
                create_fn(device_handle, info, std::ptr::null(), &mut params)
                    .result()
                    .context("vkCreateVideoSessionParametersKHR")?;
                Ok(params)
            })?;
        }

        let idx = self.decode_frame_idx;
        self.decode_frame_idx = (idx + 1) % self.decode_frames.len();
        self.wait_decode(self.decode_frames[idx].value)?;

        // Copy the bitstream, padded to the required alignment.
        let range = (pic.bitstream.len() as u64).next_multiple_of(self.bitstream_size_alignment);
        if range as usize > self.decode_frames[idx].bitstream_size {
            let (buffer, size) = self.create_bitstream_buffer(range as usize * 2)?;
            let frame = &mut self.decode_frames[idx];
            destroy_host_buffer(&device, &frame.bitstream);
            frame.bitstream = buffer;
            frame.bitstream_size = size;
        }

        let frame = &self.decode_frames[idx];
        let dst = std::slice::from_raw_parts_mut(frame.bitstream.access as *mut u8, range as usize);
        dst[..pic.bitstream.len()].copy_from_slice(&pic.bitstream);
        dst[pic.bitstream.len()..].fill(0);

        let cb = frame.cb;
        let bitstream_buffer = frame.bitstream.buffer;
        device.reset_command_buffer(cb, vk::CommandBufferResetFlags::empty())?;
        device.begin_command_buffer(
            cb,
            &vk::CommandBufferBeginInfo::default()
                .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
        )?;

        let mut barriers = Vec::new();
        if self.needs_reset {
            barriers.push(image_barrier(
                self.dpb.image,
                0,
                vk::REMAINING_ARRAY_LAYERS,
                (vk::PipelineStageFlags2::NONE, vk::AccessFlags2::NONE),
                (
                    vk::PipelineStageFlags2::VIDEO_DECODE_KHR,
                    vk::AccessFlags2::VIDEO_DECODE_READ_KHR
                        | vk::AccessFlags2::VIDEO_DECODE_WRITE_KHR,
                ),
                vk::ImageLayout::UNDEFINED,
                vk::ImageLayout::VIDEO_DECODE_DPB_KHR,
            ));
        }

        let setup_resource = self.dpb_resource(pic.setup_slot);
        let ref_resources: Vec<_> = pic
            .ref_slots
            .iter()
            .map(|&slot| self.dpb_resource(slot))
            .collect();

        let (dst_resource, out_image, out_layer, out_layout) = match self.mode {
            OutputMode::Coincide => (
                setup_resource,
                self.dpb.image,
                pic.setup_slot as u32,
                vk::ImageLayout::VIDEO_DECODE_DPB_KHR,
            ),
            OutputMode::Distinct => {
                let output = &self.outputs[self.output_idx];
                barriers.push(image_barrier(
                    output.image,
                    0,
                    1,
                    (vk::PipelineStageFlags2::NONE, vk::AccessFlags2::NONE),
                    (
                        vk::PipelineStageFlags2::VIDEO_DECODE_KHR,
                        vk::AccessFlags2::VIDEO_DECODE_WRITE_KHR,
                    ),
                    vk::ImageLayout::UNDEFINED,
                    vk::ImageLayout::VIDEO_DECODE_DST_KHR,
                ));

                (
                    vk::VideoPictureResourceInfoKHR::default()
                        .coded_extent(self.coded_extent)
                        .image_view_binding(output.view),
                    output.image,
                    0,
                    vk::ImageLayout::VIDEO_DECODE_DST_KHR,
                )
            }
        };

        if !barriers.is_empty() {
            device.cmd_pipeline_barrier2(
                cb,
                &vk::DependencyInfo::default().image_memory_barriers(&barriers),
            );
        }

        // The setup slot is always bound without a slot index, because the
        // slot pool only hands out slots that don't hold an active reference.
        let mut begin_slots = vec![vk::VideoReferenceSlotInfoKHR::default()
            .slot_index(-1)
            .picture_resource(&setup_resource)];
        for (slot, resource) in pic.ref_slots.iter().zip(&ref_resources) {
            begin_slots.push(
                vk::VideoReferenceSlotInfoKHR::default()
                    .slot_index(*slot as i32)
                    .picture_resource(resource),
            );
        }

        let queue_fp = self.fns.queue.fp();
        (queue_fp.cmd_begin_video_coding_khr)(
            cb,
            &vk::VideoBeginCodingInfoKHR::default()
                .video_session(self.session)
                .video_session_parameters(self.session_params)
                .reference_slots(&begin_slots),
        );

        if self.needs_reset {
            (queue_fp.cmd_control_video_coding_khr)(
                cb,
                &vk::VideoCodingControlInfoKHR::default()
                    .flags(vk::VideoCodingControlFlagsKHR::RESET),
            );
        }

        let target = DecodeTarget {
            pic,
            buffer: bitstream_buffer,
            range,
            dst: dst_resource,
            setup: &setup_resource,
            refs: &ref_resources,
        };

        match &pic.std {
            StdPicture::H264 { info, setup, refs } => {
                let mut pic_info = vk::VideoDecodeH264PictureInfoKHR::default()
                    .std_picture_info(info)
                    .slice_offsets(&pic.slice_offsets);
                let mut setup_info =
                    vk::VideoDecodeH264DpbSlotInfoKHR::default().std_reference_info(setup);
                let mut ref_infos: Vec<_> = refs
                    .iter()
                    .map(|r| vk::VideoDecodeH264DpbSlotInfoKHR::default().std_reference_info(r))
                    .collect();
                self.cmd_decode(cb, &target, &mut pic_info, &mut setup_info, &mut ref_infos);
            }
            StdPicture::H265 { info, setup, refs } => {
                let mut pic_info = vk::VideoDecodeH265PictureInfoKHR::default()
                    .std_picture_info(info)
                    .slice_segment_offsets(&pic.slice_offsets);
                let mut setup_info =
                    vk::VideoDecodeH265DpbSlotInfoKHR::default().std_reference_info(setup);
                let mut ref_infos: Vec<_> = refs
                    .iter()
                    .map(|r| vk::VideoDecodeH265DpbSlotInfoKHR::default().std_reference_info(r))
                    .collect();
                self.cmd_decode(cb, &target, &mut pic_info, &mut setup_info, &mut ref_infos);
            }
        }

        (queue_fp.cmd_end_video_coding_khr)(cb, &vk::VideoEndCodingInfoKHR::default());
        device.end_command_buffer(cb)?;

        // Wait for the latest copy, which may be reading a DPB slot, and for
        // the previous decode, whose reconstructed picture may be a reference
        // (submission order alone doesn't make its writes visible).
        let mut waits = Vec::new();
        if self.copies_submitted > 0 {
            waits.push(
                vk::SemaphoreSubmitInfo::default()
                    .semaphore(self.copy_sem)
                    .value(self.copies_submitted)
                    .stage_mask(vk::PipelineStageFlags2::VIDEO_DECODE_KHR),
            );
        }
        if self.decodes_submitted > 0 {
            waits.push(
                vk::SemaphoreSubmitInfo::default()
                    .semaphore(self.decode_sem)
                    .value(self.decodes_submitted)
                    .stage_mask(vk::PipelineStageFlags2::VIDEO_DECODE_KHR),
            );
        }

        let value = self.decodes_submitted + 1;
        let signals = [vk::SemaphoreSubmitInfo::default()
            .semaphore(self.decode_sem)
            .value(value)
            .stage_mask(vk::PipelineStageFlags2::VIDEO_DECODE_KHR)];
        let cbs = [vk::CommandBufferSubmitInfo::default().command_buffer(cb)];
        let submit = vk::SubmitInfo2::default()
            .wait_semaphore_infos(&waits)
            .command_buffer_infos(&cbs)
            .signal_semaphore_infos(&signals);

        trace!(
            seq = meta.seq,
            setup_slot = pic.setup_slot,
            is_reference = pic.is_reference,
            ref_slots = ?pic.ref_slots,
            value,
            "submitting decode"
        );

        let decode_queue = self.vk.decode_queue.as_ref().unwrap().queue;
        device
            .queue_submit2(decode_queue, &[submit], vk::Fence::null())
            .context("vkQueueSubmit2 (decode)")?;

        self.decodes_submitted = value;
        self.decode_frames[idx].value = value;
        self.needs_reset = false;

        if self.mode == OutputMode::Distinct {
            self.output_idx = (self.output_idx + 1) % self.outputs.len();
        }

        let decoded = Decoded {
            meta,
            decode_value: value,
            image: out_image,
            layer: out_layer,
            layout: out_layout,
        };

        if let Some(old) = self.latest.replace(decoded) {
            debug!(
                stream_seq = old.meta.stream_seq,
                seq = old.meta.seq,
                "discarding frame"
            );

            STATS.frame_discarded(old.meta.stream_seq, old.meta.seq);
        }

        Ok(())
    }

    unsafe fn cmd_decode<P, S>(
        &self,
        cb: vk::CommandBuffer,
        target: &DecodeTarget<'_>,
        pic_info: &mut P,
        setup_info: &mut S,
        ref_infos: &mut [S],
    ) where
        P: vk::ExtendsVideoDecodeInfoKHR,
        S: vk::ExtendsVideoReferenceSlotInfoKHR,
    {
        let setup_slot = vk::VideoReferenceSlotInfoKHR::default()
            .slot_index(target.pic.setup_slot as i32)
            .picture_resource(target.setup)
            .push_next(setup_info);

        let ref_slots: Vec<_> = target
            .pic
            .ref_slots
            .iter()
            .zip(target.refs)
            .zip(ref_infos.iter_mut())
            .map(|((slot, resource), info)| {
                vk::VideoReferenceSlotInfoKHR::default()
                    .slot_index(*slot as i32)
                    .picture_resource(resource)
                    .push_next(info)
            })
            .collect();

        let decode_info = vk::VideoDecodeInfoKHR::default()
            .src_buffer(target.buffer)
            .src_buffer_offset(0)
            .src_buffer_range(target.range)
            .dst_picture_resource(target.dst)
            .setup_reference_slot(&setup_slot)
            .reference_slots(&ref_slots)
            .push_next(pic_info);

        (self.fns.decode.fp().cmd_decode_video_khr)(cb, &decode_info);
    }

    unsafe fn submit_copy(&mut self, decoded: &Decoded) -> anyhow::Result<()> {
        let device = &self.vk.device;

        let idx = self.copy_frame_idx;
        self.copy_frame_idx = (idx + 1) % self.copy_frames.len();
        let prev_value = self.copy_frames[idx].value;
        if prev_value > 0 {
            device.wait_semaphores(
                &vk::SemaphoreWaitInfo::default()
                    .semaphores(&[self.copy_sem])
                    .values(&[prev_value]),
                u64::MAX,
            )?;
        }

        let cb = self.copy_frames[idx].cb;
        device.reset_command_buffer(cb, vk::CommandBufferResetFlags::empty())?;
        device.begin_command_buffer(
            cb,
            &vk::CommandBufferBeginInfo::default()
                .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
        )?;

        let pre = [
            image_barrier(
                decoded.image,
                decoded.layer,
                1,
                (
                    vk::PipelineStageFlags2::ALL_COMMANDS,
                    vk::AccessFlags2::NONE,
                ),
                (
                    vk::PipelineStageFlags2::COPY,
                    vk::AccessFlags2::TRANSFER_READ,
                ),
                decoded.layout,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            ),
            // The previous frame may still be reading the texture.
            image_barrier(
                self.texture.image,
                0,
                1,
                (
                    vk::PipelineStageFlags2::FRAGMENT_SHADER,
                    vk::AccessFlags2::NONE,
                ),
                (
                    vk::PipelineStageFlags2::COPY,
                    vk::AccessFlags2::TRANSFER_WRITE,
                ),
                vk::ImageLayout::UNDEFINED,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            ),
        ];
        device.cmd_pipeline_barrier2(
            cb,
            &vk::DependencyInfo::default().image_memory_barriers(&pre),
        );

        // Copy the visible region of each plane. Chroma is half resolution.
        let visible = self.info.visible;
        let regions = [
            (vk::ImageAspectFlags::PLANE_0, 1),
            (vk::ImageAspectFlags::PLANE_1, 2),
        ]
        .map(|(aspect, div)| {
            vk::ImageCopy::default()
                .src_subresource(vk::ImageSubresourceLayers {
                    aspect_mask: aspect,
                    mip_level: 0,
                    base_array_layer: decoded.layer,
                    layer_count: 1,
                })
                .src_offset(vk::Offset3D {
                    x: visible.offset.x / div,
                    y: visible.offset.y / div,
                    z: 0,
                })
                .dst_subresource(vk::ImageSubresourceLayers {
                    aspect_mask: aspect,
                    mip_level: 0,
                    base_array_layer: 0,
                    layer_count: 1,
                })
                .extent(vk::Extent3D {
                    width: visible.extent.width / div as u32,
                    height: visible.extent.height / div as u32,
                    depth: 1,
                })
        });

        device.cmd_copy_image(
            cb,
            decoded.image,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            self.texture.image,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            &regions,
        );

        let post = [
            // Restore the layout, since the picture may still be a reference.
            image_barrier(
                decoded.image,
                decoded.layer,
                1,
                (vk::PipelineStageFlags2::COPY, vk::AccessFlags2::NONE),
                (
                    vk::PipelineStageFlags2::ALL_COMMANDS,
                    vk::AccessFlags2::NONE,
                ),
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                decoded.layout,
            ),
            image_barrier(
                self.texture.image,
                0,
                1,
                (
                    vk::PipelineStageFlags2::COPY,
                    vk::AccessFlags2::TRANSFER_WRITE,
                ),
                (
                    vk::PipelineStageFlags2::FRAGMENT_SHADER,
                    vk::AccessFlags2::SHADER_READ,
                ),
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            ),
        ];
        device.cmd_pipeline_barrier2(
            cb,
            &vk::DependencyInfo::default().image_memory_barriers(&post),
        );

        device.end_command_buffer(cb)?;

        // Waiting for the latest decode (rather than just this picture's)
        // means no decode can be using the DPB while the copy changes the
        // layout of one of its layers.
        let waits = [vk::SemaphoreSubmitInfo::default()
            .semaphore(self.decode_sem)
            .value(self.decodes_submitted.max(decoded.decode_value))
            .stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)];
        let value = self.copies_submitted + 1;
        let signals = [vk::SemaphoreSubmitInfo::default()
            .semaphore(self.copy_sem)
            .value(value)
            .stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)];
        let cbs = [vk::CommandBufferSubmitInfo::default().command_buffer(cb)];
        let submit = vk::SubmitInfo2::default()
            .wait_semaphore_infos(&waits)
            .command_buffer_infos(&cbs)
            .signal_semaphore_infos(&signals);

        device
            .queue_submit2(self.vk.present_queue.queue, &[submit], vk::Fence::null())
            .context("vkQueueSubmit2 (copy)")?;

        self.copies_submitted = value;
        self.copy_frames[idx].value = value;
        Ok(())
    }

    unsafe fn wait_decode(&self, value: u64) -> anyhow::Result<()> {
        if value == 0 {
            return Ok(());
        }

        self.vk.device.wait_semaphores(
            &vk::SemaphoreWaitInfo::default()
                .semaphores(&[self.decode_sem])
                .values(&[value]),
            u64::MAX,
        )?;

        Ok(())
    }

    fn dpb_resource(&self, slot: usize) -> vk::VideoPictureResourceInfoKHR<'static> {
        vk::VideoPictureResourceInfoKHR::default()
            .coded_extent(self.coded_extent)
            .base_array_layer(slot as u32)
            .image_view_binding(self.dpb.view)
    }

    unsafe fn bind_session_memory(&mut self) -> anyhow::Result<()> {
        let fp = self.fns.queue.fp();
        let device = self.vk.device.handle();

        let mut count = 0;
        (fp.get_video_session_memory_requirements_khr)(
            device,
            self.session,
            &mut count,
            std::ptr::null_mut(),
        )
        .result()?;
        let mut reqs = vec![vk::VideoSessionMemoryRequirementsKHR::default(); count as usize];
        (fp.get_video_session_memory_requirements_khr)(
            device,
            self.session,
            &mut count,
            reqs.as_mut_ptr(),
        )
        .result()
        .context("vkGetVideoSessionMemoryRequirementsKHR")?;
        reqs.truncate(count as usize);

        let props = &self.vk.device_info.memory_props;
        let mut binds = Vec::with_capacity(reqs.len());
        for req in &reqs {
            let mem_req = req.memory_requirements;
            let type_index =
                select_memory_type(props, vk::MemoryPropertyFlags::DEVICE_LOCAL, Some(mem_req))
                    .or_else(|| {
                        select_memory_type(props, vk::MemoryPropertyFlags::empty(), Some(mem_req))
                    })
                    .ok_or_else(|| anyhow!("no memory type for video session"))?;

            let memory = self.vk.device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(mem_req.size)
                    .memory_type_index(type_index),
                None,
            )?;
            self.session_memory.push(memory);

            binds.push(
                vk::BindVideoSessionMemoryInfoKHR::default()
                    .memory_bind_index(req.memory_bind_index)
                    .memory(memory)
                    .memory_offset(0)
                    .memory_size(mem_req.size),
            );
        }

        (fp.bind_video_session_memory_khr)(
            device,
            self.session,
            binds.len() as u32,
            binds.as_ptr(),
        )
        .result()
        .context("vkBindVideoSessionMemoryKHR")?;
        Ok(())
    }

    unsafe fn create_image(
        &self,
        usage: vk::ImageUsageFlags,
        view_usage: vk::ImageUsageFlags,
        layers: u32,
    ) -> anyhow::Result<OwnedImage> {
        let device = &self.vk.device;
        let families = [
            self.vk.device_info.present_family,
            self.vk.device_info.decode_family.unwrap(),
        ];

        // The decode queue writes the images and the present queue copies
        // from them, so share them rather than transferring ownership.
        let image = self.profile.with_list(|list| {
            let create_info = vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(self.format)
                .extent(vk::Extent3D {
                    width: self.coded_extent.width,
                    height: self.coded_extent.height,
                    depth: 1,
                })
                .mip_levels(1)
                .array_layers(layers)
                .samples(vk::SampleCountFlags::TYPE_1)
                .tiling(vk::ImageTiling::OPTIMAL)
                .usage(usage)
                .initial_layout(vk::ImageLayout::UNDEFINED)
                .push_next(list);

            let create_info = if families[0] != families[1] {
                create_info
                    .sharing_mode(vk::SharingMode::CONCURRENT)
                    .queue_family_indices(&families)
            } else {
                create_info.sharing_mode(vk::SharingMode::EXCLUSIVE)
            };

            device.create_image(&create_info, None)
        })?;

        let memory = match bind_memory_for_image(device, &self.vk.device_info.memory_props, image) {
            Ok(memory) => memory,
            Err(e) => {
                device.destroy_image(image, None);
                return Err(e);
            }
        };

        let mut usage_info = vk::ImageViewUsageCreateInfo::default().usage(view_usage);
        let view_type = if usage.contains(vk::ImageUsageFlags::VIDEO_DECODE_DPB_KHR) {
            vk::ImageViewType::TYPE_2D_ARRAY
        } else {
            vk::ImageViewType::TYPE_2D
        };

        let view = device.create_image_view(
            &vk::ImageViewCreateInfo::default()
                .image(image)
                .view_type(view_type)
                .format(self.format)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: layers,
                })
                .push_next(&mut usage_info),
            None,
        );

        match view {
            Ok(view) => Ok(OwnedImage {
                image,
                memory,
                view,
            }),
            Err(e) => {
                device.destroy_image(image, None);
                device.free_memory(memory, None);
                Err(e.into())
            }
        }
    }

    unsafe fn create_bitstream_buffer(&self, size: usize) -> anyhow::Result<(VkHostBuffer, usize)> {
        let device = &self.vk.device;
        let size = (size as u64).next_multiple_of(self.bitstream_size_alignment);

        let buffer = self.profile.with_list(|list| {
            device.create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(size)
                    .usage(vk::BufferUsageFlags::VIDEO_DECODE_SRC_KHR)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE)
                    .push_next(list),
                None,
            )
        })?;

        let req = device.get_buffer_memory_requirements(buffer);
        let Some(type_index) = select_memory_type(
            &self.vk.device_info.memory_props,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
            Some(req),
        ) else {
            device.destroy_buffer(buffer, None);
            bail!("no host-visible memory type for the bitstream buffer");
        };

        let memory = device.allocate_memory(
            &vk::MemoryAllocateInfo::default()
                .allocation_size(req.size)
                .memory_type_index(type_index),
            None,
        )?;
        device.bind_buffer_memory(buffer, memory, 0)?;
        let access = device.map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())?;

        Ok((
            VkHostBuffer {
                buffer,
                memory,
                access,
            },
            size as usize,
        ))
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        let device = &self.vk.device;
        unsafe {
            if let Some(queue) = &self.vk.decode_queue {
                device.queue_wait_idle(queue.queue).ok();
            }
            device.queue_wait_idle(self.vk.present_queue.queue).ok();

            if let Some(queue) = &self.vk.decode_queue {
                for frame in &self.decode_frames {
                    device.free_command_buffers(queue.command_pool, &[frame.cb]);
                    destroy_host_buffer(device, &frame.bitstream);
                }
            }

            for frame in &self.copy_frames {
                device.free_command_buffers(self.vk.present_queue.command_pool, &[frame.cb]);
            }

            device.destroy_semaphore(self.decode_sem, None);
            device.destroy_semaphore(self.copy_sem, None);

            for image in self.outputs.iter().chain(std::iter::once(&self.dpb)) {
                device.destroy_image_view(image.view, None);
                device.destroy_image(image.image, None);
                device.free_memory(image.memory, None);
            }

            let fp = self.fns.queue.fp();
            if self.session_params != vk::VideoSessionParametersKHR::null() {
                (fp.destroy_video_session_parameters_khr)(
                    device.handle(),
                    self.session_params,
                    std::ptr::null(),
                );
            }

            (fp.destroy_video_session_khr)(device.handle(), self.session, std::ptr::null());
            for memory in &self.session_memory {
                device.free_memory(*memory, None);
            }
        }
    }
}

struct DecodeTarget<'a> {
    pic: &'a Picture,
    buffer: vk::Buffer,
    range: u64,
    dst: vk::VideoPictureResourceInfoKHR<'static>,
    setup: &'a vk::VideoPictureResourceInfoKHR<'static>,
    refs: &'a [vk::VideoPictureResourceInfoKHR<'static>],
}

impl OwnedImage {
    fn null() -> Self {
        Self {
            image: vk::Image::null(),
            memory: vk::DeviceMemory::null(),
            view: vk::ImageView::null(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct VideoFormat {
    format: vk::Format,
    image_type: vk::ImageType,
    image_tiling: vk::ImageTiling,
}

#[derive(Debug, Clone, Copy)]
struct Caps {
    min_coded_extent: vk::Extent2D,
    max_coded_extent: vk::Extent2D,
    picture_access_granularity: vk::Extent2D,
    max_dpb_slots: u32,
    max_active_reference_pictures: u32,
    min_bitstream_buffer_size_alignment: u64,
    std_header_version: vk::ExtensionProperties,
    decode_flags: vk::VideoDecodeCapabilityFlagsKHR,
}

/// Everything needed to build the video profile, which has to be passed
/// (identically) to most video-related calls.
#[derive(Debug, Clone, Copy)]
struct ProfileDesc {
    codec: protocol::VideoCodec,
    info: StreamInfo,
}

impl ProfileDesc {
    fn with<R>(&self, f: impl FnOnce(&vk::VideoProfileInfoKHR<'_>) -> R) -> R {
        let depth = if self.info.bit_depth == 10 {
            vk::VideoComponentBitDepthFlagsKHR::TYPE_10
        } else {
            vk::VideoComponentBitDepthFlagsKHR::TYPE_8
        };

        let mut h264 = vk::VideoDecodeH264ProfileInfoKHR::default()
            .std_profile_idc(self.info.profile_idc)
            .picture_layout(vk::VideoDecodeH264PictureLayoutFlagsKHR::PROGRESSIVE);
        let mut h265 =
            vk::VideoDecodeH265ProfileInfoKHR::default().std_profile_idc(self.info.profile_idc);

        let profile = vk::VideoProfileInfoKHR::default()
            .chroma_subsampling(vk::VideoChromaSubsamplingFlagsKHR::TYPE_420)
            .luma_bit_depth(depth)
            .chroma_bit_depth(depth);

        let profile = match self.codec {
            protocol::VideoCodec::H264 => profile
                .video_codec_operation(vk::VideoCodecOperationFlagsKHR::DECODE_H264)
                .push_next(&mut h264),
            _ => profile
                .video_codec_operation(vk::VideoCodecOperationFlagsKHR::DECODE_H265)
                .push_next(&mut h265),
        };

        f(&profile)
    }

    fn with_list<R>(&self, f: impl FnOnce(&mut vk::VideoProfileListInfoKHR<'_>) -> R) -> R {
        self.with(|profile| {
            let profiles = [*profile];
            let mut list = vk::VideoProfileListInfoKHR::default().profiles(&profiles);
            f(&mut list)
        })
    }

    fn capabilities(&self, fns: &VideoFns, pdevice: vk::PhysicalDevice) -> anyhow::Result<Caps> {
        self.with(|profile| {
            let mut h264_caps = vk::VideoDecodeH264CapabilitiesKHR::default();
            let mut h265_caps = vk::VideoDecodeH265CapabilitiesKHR::default();
            let mut decode_caps = vk::VideoDecodeCapabilitiesKHR::default();
            let caps = vk::VideoCapabilitiesKHR::default().push_next(&mut decode_caps);
            let mut caps = match self.codec {
                protocol::VideoCodec::H264 => caps.push_next(&mut h264_caps),
                _ => caps.push_next(&mut h265_caps),
            };

            unsafe {
                (fns.instance.fp().get_physical_device_video_capabilities_khr)(
                    pdevice, profile, &mut caps,
                )
                .result()
                .context("vkGetPhysicalDeviceVideoCapabilitiesKHR")?;
            }

            let out = Caps {
                min_coded_extent: caps.min_coded_extent,
                max_coded_extent: caps.max_coded_extent,
                picture_access_granularity: caps.picture_access_granularity,
                max_dpb_slots: caps.max_dpb_slots,
                max_active_reference_pictures: caps.max_active_reference_pictures,
                min_bitstream_buffer_size_alignment: caps.min_bitstream_buffer_size_alignment,
                std_header_version: caps.std_header_version,
                decode_flags: vk::VideoDecodeCapabilityFlagsKHR::empty(),
            };

            Ok(Caps {
                decode_flags: decode_caps.flags,
                ..out
            })
        })
    }

    fn formats(
        &self,
        fns: &VideoFns,
        pdevice: vk::PhysicalDevice,
        usage: vk::ImageUsageFlags,
    ) -> anyhow::Result<Vec<VideoFormat>> {
        self.with_list(|list| {
            let info = vk::PhysicalDeviceVideoFormatInfoKHR::default()
                .image_usage(usage)
                .push_next(list);

            let fp = fns
                .instance
                .fp()
                .get_physical_device_video_format_properties_khr;
            let mut count = 0;
            unsafe {
                fp(pdevice, &info, &mut count, std::ptr::null_mut()).result()?;
                let mut props = vec![vk::VideoFormatPropertiesKHR::default(); count as usize];
                fp(pdevice, &info, &mut count, props.as_mut_ptr()).result()?;
                props.truncate(count as usize);
                Ok(props
                    .iter()
                    .map(|p| VideoFormat {
                        format: p.format,
                        image_type: p.image_type,
                        image_tiling: p.image_tiling,
                    })
                    .collect())
            }
        })
    }
}

fn create_timeline_semaphore(device: &ash::Device) -> anyhow::Result<vk::Semaphore> {
    let mut type_info = vk::SemaphoreTypeCreateInfo::default()
        .semaphore_type(vk::SemaphoreType::TIMELINE)
        .initial_value(0);
    let sem = unsafe {
        device.create_semaphore(
            &vk::SemaphoreCreateInfo::default().push_next(&mut type_info),
            None,
        )?
    };
    Ok(sem)
}

fn image_barrier(
    image: vk::Image,
    base_layer: u32,
    layer_count: u32,
    (src_stage, src_access): (vk::PipelineStageFlags2, vk::AccessFlags2),
    (dst_stage, dst_access): (vk::PipelineStageFlags2, vk::AccessFlags2),
    old_layout: vk::ImageLayout,
    new_layout: vk::ImageLayout,
) -> vk::ImageMemoryBarrier2<'static> {
    vk::ImageMemoryBarrier2::default()
        .src_stage_mask(src_stage)
        .src_access_mask(src_access)
        .dst_stage_mask(dst_stage)
        .dst_access_mask(dst_access)
        .old_layout(old_layout)
        .new_layout(new_layout)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .image(image)
        .subresource_range(vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: base_layer,
            layer_count,
        })
}

#[cfg(test)]
mod tests {
    //! These exercise the bitstream handling against streams encoded with
    //! x264 and x265 (see testdata/README.md). The Vulkan side needs a GPU,
    //! so it isn't covered here.

    use super::*;

    const H264_LOWDELAY: &[u8] = include_bytes!("vulkan_decode/testdata/h264_lowdelay.h264");
    const H264_BFRAMES: &[u8] = include_bytes!("vulkan_decode/testdata/h264_bframes.h264");
    const H265_LOWDELAY: &[u8] = include_bytes!("vulkan_decode/testdata/h265_lowdelay.h265");
    const H265_BFRAMES: &[u8] = include_bytes!("vulkan_decode/testdata/h265_bframes.h265");
    const H265_MAIN10: &[u8] = include_bytes!("vulkan_decode/testdata/h265_main10.h265");

    const H264_LOWDELAY_ORDER: &str =
        include_str!("vulkan_decode/testdata/h264_lowdelay.h264.order");
    const H264_BFRAMES_ORDER: &str = include_str!("vulkan_decode/testdata/h264_bframes.h264.order");
    const H265_LOWDELAY_ORDER: &str =
        include_str!("vulkan_decode/testdata/h265_lowdelay.h265.order");
    const H265_BFRAMES_ORDER: &str = include_str!("vulkan_decode/testdata/h265_bframes.h265.order");
    const H265_MAIN10_ORDER: &str = include_str!("vulkan_decode/testdata/h265_main10.h265.order");

    /// Splits an Annex B stream into access units at each access unit
    /// delimiter, returning the byte offset and data of each.
    fn split_aus(codec: protocol::VideoCodec, data: &[u8]) -> Vec<(usize, &[u8])> {
        let is_aud = |header: u8| match codec {
            protocol::VideoCodec::H264 => header & 0x1f == 9,
            _ => (header >> 1) & 0x3f == 35,
        };

        let starts: Vec<usize> = (0..data.len().saturating_sub(3))
            .filter(|&i| data[i..i + 3] == [0, 0, 1] && is_aud(data[i + 3]))
            .collect();

        starts
            .iter()
            .enumerate()
            .map(|(n, &start)| {
                let end = starts.get(n + 1).copied().unwrap_or(data.len());
                (start, &data[start..end])
            })
            .collect()
    }

    fn poc(pic: &Picture) -> i32 {
        let std_poc = match &pic.std {
            StdPicture::H264 { info, .. } => info.PicOrderCnt[0].min(info.PicOrderCnt[1]),
            StdPicture::H265 { info, .. } => info.PicOrderCntVal,
        };
        assert_eq!(std_poc, pic.poc);
        std_poc
    }

    fn is_keyframe(pic: &Picture) -> bool {
        let std_keyframe = match &pic.std {
            StdPicture::H264 { info, .. } => info.flags.IdrPicFlag() == 1,
            StdPicture::H265 { info, .. } => info.flags.IrapPicFlag() == 1,
        };
        assert_eq!(std_keyframe, pic.is_keyframe);
        std_keyframe
    }

    struct Decoded {
        au: usize,
        pic: Picture,
    }

    /// Runs every access unit through the codec state, checking invariants
    /// that should hold for any picture.
    fn decode_all(
        codec: protocol::VideoCodec,
        aus: &[(usize, &[u8])],
        skip: &[usize],
    ) -> (Codec, Vec<Decoded>) {
        let mut state = Codec::new(codec, 17).unwrap();
        let mut decoded = Vec::new();
        for (au, (_, data)) in aus.iter().enumerate() {
            if skip.contains(&au) {
                continue;
            }

            let Some(pic) = state.decode_au(data).unwrap() else {
                continue;
            };

            let info = *state.stream_info().unwrap();
            let refs = match &pic.std {
                StdPicture::H264 { refs, .. } => refs.len(),
                StdPicture::H265 { refs, .. } => refs.len(),
            };

            assert_eq!(refs, pic.ref_slots.len());
            assert!(pic.ref_slots.len() <= info.max_refs, "too many references");
            assert!(
                !pic.ref_slots.contains(&pic.setup_slot),
                "setup slot in use"
            );
            let mut unique = pic.ref_slots.clone();
            unique.sort();
            unique.dedup();
            assert_eq!(
                unique.len(),
                pic.ref_slots.len(),
                "duplicate reference slots"
            );
            assert!(
                pic.setup_slot <= info.max_refs,
                "slot {} beyond the DPB size",
                pic.setup_slot
            );
            if !is_keyframe(&pic) {
                assert!(
                    !pic.ref_slots.is_empty(),
                    "inter picture without references"
                );
            }

            // The bitstream holds each slice with a start code.
            for &offset in &pic.slice_offsets {
                assert_eq!(&pic.bitstream[offset as usize..][..3], &[0, 0, 1]);
            }

            decoded.push(Decoded { au, pic });
        }

        (state, decoded)
    }

    /// Checks that sorting the pictures of each GOP by POC reproduces the
    /// display order that FFmpeg reports.
    fn check_display_order(aus: &[(usize, &[u8])], decoded: &[Decoded], order: &str) {
        let au_at = |pos: usize| {
            aus.iter()
                .position(|(start, _)| *start >= pos && *start <= pos + 4)
                .unwrap_or_else(|| panic!("no access unit at byte {pos}"))
        };

        let expected: Vec<usize> = order
            .lines()
            .map(|line| au_at(line.trim().parse().unwrap()))
            .collect();

        let mut gop = 0;
        let mut ours: Vec<(usize, i32, usize)> = Vec::new();
        for d in decoded {
            if is_keyframe(&d.pic) && !ours.is_empty() {
                gop += 1;
            }
            ours.push((gop, poc(&d.pic), d.au));
        }

        ours.sort();
        let ours: Vec<usize> = ours.into_iter().map(|(_, _, au)| au).collect();
        assert_eq!(ours, expected, "display order doesn't match");
    }

    fn check_stream(
        codec: protocol::VideoCodec,
        data: &[u8],
        order: &str,
    ) -> (Codec, Vec<Decoded>) {
        let aus = split_aus(codec, data);
        let (mut state, decoded) = decode_all(codec, &aus, &[]);
        assert_eq!(decoded.len(), aus.len(), "every picture should decode");
        assert!(!state.take_needs_refresh());
        check_display_order(&aus, &decoded, order);
        (state, decoded)
    }

    #[test]
    fn h264_lowdelay() {
        let (state, _) = check_stream(
            protocol::VideoCodec::H264,
            H264_LOWDELAY,
            H264_LOWDELAY_ORDER,
        );
        let info = state.stream_info().unwrap();
        assert_eq!(
            info.coded_extent,
            vk::Extent2D {
                width: 80,
                height: 48
            }
        );
        assert_eq!(
            info.visible.extent,
            vk::Extent2D {
                width: 66,
                height: 40
            }
        );
        assert_eq!(info.bit_depth, 8);
    }

    #[test]
    fn h264_bframes() {
        let (_, decoded) =
            check_stream(protocol::VideoCodec::H264, H264_BFRAMES, H264_BFRAMES_ORDER);

        // The B-pyramid makes some B-frames references.
        assert!(decoded.iter().any(|d| !d.pic.is_reference));
        assert!(decoded.iter().filter(|d| d.pic.is_reference).count() > 2);
    }

    #[test]
    fn h265_lowdelay() {
        let (state, _) = check_stream(
            protocol::VideoCodec::H265,
            H265_LOWDELAY,
            H265_LOWDELAY_ORDER,
        );
        let info = state.stream_info().unwrap();
        assert_eq!(
            info.coded_extent,
            vk::Extent2D {
                width: 72,
                height: 48
            }
        );
        assert_eq!(
            info.visible.extent,
            vk::Extent2D {
                width: 66,
                height: 42
            }
        );
    }

    #[test]
    fn h265_bframes() {
        let (_, decoded) =
            check_stream(protocol::VideoCodec::H265, H265_BFRAMES, H265_BFRAMES_ORDER);

        // Some pictures reference pictures after them in display order.
        assert!(decoded.iter().any(|d| match &d.pic.std {
            StdPicture::H265 { info, .. } => info.RefPicSetStCurrAfter[0] != 0xff,
            _ => false,
        }));

        // Pictures that the RPS keeps for later pictures are bound too, as
        // well as the current picture's references.
        let mut binds_kept = false;
        for d in &decoded {
            let StdPicture::H265 { info, .. } = &d.pic.std else {
                unreachable!()
            };

            let current: Vec<usize> = info
                .RefPicSetStCurrBefore
                .iter()
                .chain(&info.RefPicSetStCurrAfter)
                .chain(&info.RefPicSetLtCurr)
                .filter(|&&s| s != 0xff)
                .map(|&s| s as usize)
                .collect();

            assert!(current.iter().all(|s| d.pic.ref_slots.contains(s)));
            binds_kept |= d.pic.ref_slots.iter().any(|s| !current.contains(s));
        }

        assert!(binds_kept);
    }

    #[test]
    fn h265_main10() {
        let (state, _) = check_stream(protocol::VideoCodec::H265, H265_MAIN10, H265_MAIN10_ORDER);
        let info = state.stream_info().unwrap();
        assert_eq!(info.bit_depth, 10);
        assert_eq!(
            info.profile_idc,
            native::StdVideoH265ProfileIdc_STD_VIDEO_H265_PROFILE_IDC_MAIN_10
        );
    }

    /// Dropping a reference picture should skip to the next keyframe, and ask
    /// for a refresh.
    fn check_lost_reference(codec: protocol::VideoCodec, data: &[u8]) {
        let aus = split_aus(codec, data);
        let (mut state, decoded) = decode_all(codec, &aus, &[5]);
        assert!(state.take_needs_refresh());

        // Nothing between the lost picture and the next keyframe (AU 15).
        let decoded_aus: Vec<usize> = decoded.iter().map(|d| d.au).collect();
        let expected: Vec<usize> = (0..5).chain(15..aus.len()).collect();
        assert_eq!(decoded_aus, expected);
    }

    #[test]
    fn h264_lost_reference() {
        check_lost_reference(protocol::VideoCodec::H264, H264_LOWDELAY);
    }

    #[test]
    fn h265_lost_reference() {
        check_lost_reference(protocol::VideoCodec::H265, H265_LOWDELAY);
    }

    /// Joining an open-GOP stream at a CRA picture should skip the RASL
    /// pictures that depend on earlier pictures, and nothing else.
    #[test]
    fn h265_start_at_cra() {
        let codec = protocol::VideoCodec::H265;
        let aus = split_aus(codec, H265_BFRAMES);
        let (_, all) = decode_all(codec, &aus, &[]);

        let cra = all
            .iter()
            .skip(1)
            .find(|d| is_keyframe(&d.pic))
            .expect("no second keyframe")
            .au;

        let skip: Vec<usize> = (0..cra).collect();
        let (mut state, decoded) = decode_all(codec, &aus, &skip);
        assert!(!state.take_needs_refresh());
        assert_eq!(decoded[0].au, cra);

        // Only pictures that precede the CRA in display order are skipped.
        let cra_poc = poc(&decoded[0].pic);
        let skipped: Vec<usize> = (cra..aus.len())
            .filter(|au| !decoded.iter().any(|d| d.au == *au))
            .collect();
        assert!(!skipped.is_empty(), "expected RASL pictures to be skipped");
        for d in &decoded {
            assert!(d.au == cra || poc(&d.pic) > cra_poc || is_keyframe(&d.pic));
        }
    }

    /// Captures the session parameters create info, which points at the
    /// generated std structs.
    fn with_session_params(
        state: &mut Codec,
        f: impl FnOnce(&vk::VideoSessionParametersCreateInfoKHR),
    ) {
        let mut f = Some(f);
        state
            .create_session_parameters(vk::VideoSessionKHR::null(), |info| {
                (f.take().unwrap())(info);
                Ok(vk::VideoSessionParametersKHR::null())
            })
            .unwrap();
    }

    #[test]
    fn h264_session_parameters() {
        let codec = protocol::VideoCodec::H264;
        let aus = split_aus(codec, H264_LOWDELAY);
        let (mut state, _) = decode_all(codec, &aus[..1], &[]);
        assert!(state.params_dirty());

        with_session_params(&mut state, |info| unsafe {
            let h264 = &*(info.p_next as *const vk::VideoDecodeH264SessionParametersCreateInfoKHR);
            let add = &*h264.p_parameters_add_info;
            assert_eq!((add.std_sps_count, add.std_pps_count), (1, 1));

            let sps = &*add.p_std_sp_ss;
            assert_eq!(sps.pic_width_in_mbs_minus1, 4);
            assert_eq!(sps.pic_height_in_map_units_minus1, 2);
            assert_eq!(sps.flags.frame_cropping_flag(), 1);
            // (80 - 66) / 2 and (48 - 40) / 2, in units of two pixels.
            assert_eq!(sps.frame_crop_right_offset, 7);
            assert_eq!(sps.frame_crop_bottom_offset, 4);
            assert_eq!(
                sps.profile_idc,
                native::StdVideoH264ProfileIdc_STD_VIDEO_H264_PROFILE_IDC_HIGH
            );

            let pps = &*add.p_std_pp_ss;
            assert_eq!(pps.flags.entropy_coding_mode_flag(), 1);
        });

        assert!(!state.params_dirty());

        // Repeated parameter sets with the same contents don't dirty them.
        state.decode_au(aus[0].1).unwrap();
        assert!(!state.params_dirty());
    }

    #[test]
    fn h265_session_parameters() {
        let codec = protocol::VideoCodec::H265;
        let aus = split_aus(codec, H265_BFRAMES);
        let (mut state, _) = decode_all(codec, &aus[..1], &[]);

        let parser_sps = match &state {
            Codec::H265(h) => h.sps_for_test(),
            _ => unreachable!(),
        };

        with_session_params(&mut state, |info| unsafe {
            let h265 = &*(info.p_next as *const vk::VideoDecodeH265SessionParametersCreateInfoKHR);
            let add = &*h265.p_parameters_add_info;
            assert_eq!(
                (add.std_vps_count, add.std_sps_count, add.std_pps_count),
                (1, 1, 1)
            );

            let sps = &*add.p_std_sp_ss;
            assert_eq!(sps.pic_width_in_luma_samples, 64);
            assert_eq!(sps.pic_height_in_luma_samples, 64);
            assert!(!sps.pProfileTierLevel.is_null());
            assert!(!sps.pDecPicBufMgr.is_null());

            let num_sets = usize::from(sps.num_short_term_ref_pic_sets);
            assert_eq!(
                num_sets,
                usize::from(parser_sps.num_short_term_ref_pic_sets)
            );
            if num_sets == 0 {
                assert!(sps.pShortTermRefPicSet.is_null());
            } else {
                let sets = std::slice::from_raw_parts(sps.pShortTermRefPicSet, num_sets);
                for (ours, theirs) in sets.iter().zip(&parser_sps.short_term_ref_pic_set) {
                    check_short_term_ref_pic_set(ours, theirs);
                }
            }
            let pps = &*add.p_std_pp_ss;
            assert_eq!(
                pps.sps_video_parameter_set_id,
                sps.sps_video_parameter_set_id
            );
        });
    }

    /// Re-deriving the delta POCs from the explicit encoding must give back
    /// what the parser computed.
    fn check_short_term_ref_pic_set(
        ours: &native::StdVideoH265ShortTermRefPicSet,
        theirs: &cros_codecs::codec::h265::parser::ShortTermRefPicSet,
    ) {
        assert_eq!(ours.flags.inter_ref_pic_set_prediction_flag(), 0);
        assert_eq!(ours.num_negative_pics, theirs.num_negative_pics);
        assert_eq!(ours.num_positive_pics, theirs.num_positive_pics);

        let mut poc = 0;
        for i in 0..usize::from(ours.num_negative_pics) {
            poc -= i32::from(ours.delta_poc_s0_minus1[i]) + 1;
            assert_eq!(poc, theirs.delta_poc_s0[i]);
            assert_eq!(
                ours.used_by_curr_pic_s0_flag & (1 << i) != 0,
                theirs.used_by_curr_pic_s0[i]
            );
        }

        let mut poc = 0;
        for i in 0..usize::from(ours.num_positive_pics) {
            poc += i32::from(ours.delta_poc_s1_minus1[i]) + 1;
            assert_eq!(poc, theirs.delta_poc_s1[i]);
            assert_eq!(
                ours.used_by_curr_pic_s1_flag & (1 << i) != 0,
                theirs.used_by_curr_pic_s1[i]
            );
        }
    }

    /// x265 codes its reference picture sets in the slice headers, so check the
    /// conversion on those.
    #[test]
    fn h265_short_term_ref_pic_sets() {
        use cros_codecs::codec::h265::parser::{Nalu, NaluType, Parser};

        let mut parser = Parser::default();
        let mut checked = 0;
        let mut cursor = std::io::Cursor::new(H265_BFRAMES);
        while let Ok(nalu) = Nalu::next(&mut cursor) {
            match nalu.header.type_ {
                NaluType::VpsNut => drop(parser.parse_vps(&nalu).unwrap()),
                NaluType::SpsNut => drop(parser.parse_sps(&nalu).unwrap()),
                NaluType::PpsNut => drop(parser.parse_pps(&nalu).unwrap()),
                t if h265::is_vcl(t) => {
                    let hdr = parser.parse_slice_header(nalu).unwrap().header;
                    if hdr.short_term_ref_pic_set_sps_flag || t.is_idr() {
                        continue;
                    }

                    let theirs = &hdr.short_term_ref_pic_set;
                    let ours = h265::short_term_ref_pic_set(theirs);
                    check_short_term_ref_pic_set(&ours, theirs);
                    checked += 1;
                }
                _ => (),
            }
        }

        assert!(checked > 0);
    }

    #[test]
    fn annex_b_offsets() {
        let (data, offsets) = annex_b([&[0x65_u8, 1, 2][..], &[0x41, 3][..]].into_iter());
        assert_eq!(data, [0, 0, 1, 0x65, 1, 2, 0, 0, 1, 0x41, 3]);
        assert_eq!(offsets, [0, 6]);
    }
}

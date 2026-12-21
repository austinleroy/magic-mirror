// Copyright 2024 Colin Marc <hi@colinmarc.com>
//
// SPDX-License-Identifier: MIT

use std::{sync::Arc, time};

use mm_client_common as client;
use mm_protocol as protocol;
use tracing::{debug, trace};

use crate::vulkan::*;

#[cfg(feature = "ffmpeg")]
mod ffmpeg;
mod vulkan_decode;

const DECODER_INIT_TIMEOUT: time::Duration = time::Duration::from_secs(5);

type Undecoded = std::sync::Arc<client::Packet>;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FrameMetadata {
    pub stream_seq: u64,
    pub seq: u64,
    pub pts: u64,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum ColorSpace {
    Bt709,
    Bt2020Pq,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoStreamParams {
    pub width: u32,
    pub height: u32,
    pub color_space: ColorSpace,
    pub color_full_range: bool,
}

impl Default for VideoStreamParams {
    fn default() -> Self {
        Self {
            width: 0,
            height: 0,
            color_space: ColorSpace::Bt709,
            color_full_range: false,
        }
    }
}

pub enum VideoStreamEvent {
    VideoStreamReady(Arc<VkImage>, VideoStreamParams),
    VideoFrameAvailable,
}

/// Receives packets for a new stream until the decoder can be created.
enum DecoderInit {
    Vulkan(Box<vulkan_decode::DecoderInit>),
    #[cfg(feature = "ffmpeg")]
    Ffmpeg(Box<ffmpeg::DecoderInit>),
}

enum Decoder {
    Vulkan(Box<vulkan_decode::Decoder>),
    #[cfg(feature = "ffmpeg")]
    Ffmpeg(Box<ffmpeg::CPUDecoder>),
}

impl DecoderInit {
    fn new(
        vk: Arc<VkContext>,
        stream_seq: u64,
        codec: protocol::VideoCodec,
        width: u32,
        height: u32,
    ) -> anyhow::Result<Self> {
        // Lets FFmpeg be compared against the Vulkan decoder.
        let force_ffmpeg = cfg!(feature = "ffmpeg")
            && std::env::var_os("MMCLIENT_DECODER").is_some_and(|v| v == "ffmpeg");

        if !force_ffmpeg && vulkan_decode::supports_codec(&vk, codec) {
            debug!(?codec, "using vulkan video decode");
            return Ok(Self::Vulkan(Box::new(vulkan_decode::DecoderInit::new(
                vk, stream_seq, codec, width, height,
            )?)));
        }

        #[cfg(feature = "ffmpeg")]
        {
            debug!(?codec, "using ffmpeg decode");
            Ok(Self::Ffmpeg(Box::new(ffmpeg::DecoderInit::new(
                vk, stream_seq, codec, width, height,
            )?)))
        }

        #[cfg(not(feature = "ffmpeg"))]
        anyhow::bail!(
            "the GPU doesn't support Vulkan Video decode for {codec:?}; \
             rebuild mmclient with the `ffmpeg` feature to decode it with FFmpeg"
        )
    }

    fn stream_seq(&self) -> u64 {
        match self {
            Self::Vulkan(init) => init.stream_seq,
            #[cfg(feature = "ffmpeg")]
            Self::Ffmpeg(init) => init.stream_seq,
        }
    }

    /// Returns true once the decoder can be created with `into_decoder`.
    fn send_packet(&mut self, buf: Undecoded) -> anyhow::Result<bool> {
        match self {
            #[cfg(not(feature = "ffmpeg"))]
            Self::Vulkan(init) => init.send_packet(buf),
            #[cfg(feature = "ffmpeg")]
            Self::Vulkan(init) => {
                match init.send_packet(buf) {
                    Ok(ready) => Ok(ready),
                    Err(err) => {
                        // For example, a profile the Vulkan decoder doesn't
                        // support. Replay the stream into FFmpeg instead.
                        tracing::warn!("can't decode stream with vulkan video, falling back to ffmpeg: {err:#}");
                        let mut ffmpeg_init = ffmpeg::DecoderInit::new(
                            init.vk.clone(),
                            init.stream_seq,
                            init.codec,
                            init.width,
                            init.height,
                        )?;

                        let mut ready = false;
                        for packet in init.buffered_packets() {
                            ready = ffmpeg_init.send_packet(packet)?;
                            if ready {
                                break;
                            }
                        }

                        *self = Self::Ffmpeg(Box::new(ffmpeg_init));
                        Ok(ready)
                    }
                }
            }
            #[cfg(feature = "ffmpeg")]
            Self::Ffmpeg(init) => init.send_packet(buf),
        }
    }

    fn into_decoder<T>(
        self,
        proxy: winit::event_loop::EventLoopProxy<T>,
    ) -> anyhow::Result<(Decoder, Arc<VkImage>, VideoStreamParams)>
    where
        T: From<VideoStreamEvent> + Send + 'static,
    {
        match self {
            Self::Vulkan(init) => {
                #[cfg(feature = "ffmpeg")]
                let fallback = (
                    init.vk.clone(),
                    init.stream_seq,
                    init.codec,
                    init.width,
                    init.height,
                    init.buffered_packets(),
                );

                match init.into_decoder(proxy.clone()) {
                    Ok((dec, tex, params)) => Ok((Decoder::Vulkan(Box::new(dec)), tex, params)),
                    #[cfg(feature = "ffmpeg")]
                    Err(err) => {
                        // The GPU may not support this particular profile or
                        // bit depth. Replay the stream into FFmpeg instead.
                        tracing::warn!(
                            "vulkan video decode failed, falling back to ffmpeg: {err:#}"
                        );
                        let (vk, stream_seq, codec, width, height, packets) = fallback;
                        let mut init =
                            ffmpeg::DecoderInit::new(vk, stream_seq, codec, width, height)?;
                        let mut ready = false;
                        for packet in packets {
                            ready = init.send_packet(packet)?;
                        }

                        if !ready {
                            anyhow::bail!("ffmpeg fallback couldn't recover the stream parameters");
                        }

                        let (dec, tex, params) = init.into_decoder(proxy)?;
                        Ok((Decoder::Ffmpeg(Box::new(dec)), tex, params))
                    }
                    #[cfg(not(feature = "ffmpeg"))]
                    Err(err) => Err(err),
                }
            }
            #[cfg(feature = "ffmpeg")]
            Self::Ffmpeg(init) => {
                let (dec, tex, params) = init.into_decoder(proxy)?;
                Ok((Decoder::Ffmpeg(Box::new(dec)), tex, params))
            }
        }
    }
}

impl Decoder {
    fn stream_seq(&self) -> u64 {
        match self {
            Self::Vulkan(dec) => dec.stream_seq,
            #[cfg(feature = "ffmpeg")]
            Self::Ffmpeg(dec) => dec.stream_seq,
        }
    }

    fn send_packet(&mut self, buf: Undecoded) -> anyhow::Result<()> {
        match self {
            Self::Vulkan(dec) => dec.send_packet(buf),
            #[cfg(feature = "ffmpeg")]
            Self::Ffmpeg(dec) => dec.send_packet(buf),
        }
    }

    fn prepare_frame(&mut self) -> anyhow::Result<Option<FrameMetadata>> {
        match self {
            Self::Vulkan(dec) => dec.prepare_frame(),
            #[cfg(feature = "ffmpeg")]
            Self::Ffmpeg(dec) => dec.prepare_frame(),
        }
    }

    fn mark_frame_rendered(&mut self) {
        match self {
            Self::Vulkan(dec) => dec.mark_frame_rendered(),
            #[cfg(feature = "ffmpeg")]
            Self::Ffmpeg(dec) => dec.mark_frame_rendered(),
        }
    }

    fn take_needs_refresh(&mut self) -> bool {
        match self {
            Self::Vulkan(dec) => dec.take_needs_refresh(),
            #[cfg(feature = "ffmpeg")]
            Self::Ffmpeg(_) => false,
        }
    }
}

enum StreamState {
    Empty,
    Initializing(DecoderInit),
    Streaming(Decoder),
    Restarting(Decoder, DecoderInit),
}

impl std::fmt::Debug for StreamState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StreamState::Empty => write!(f, "Empty"),
            StreamState::Initializing(init) => write!(f, "Initializing({})", init.stream_seq()),
            StreamState::Streaming(dec) => write!(f, "Streaming({})", dec.stream_seq()),
            StreamState::Restarting(dec, init) => write!(
                f,
                "RestartingStream({} -> {})",
                dec.stream_seq(),
                init.stream_seq()
            ),
        }
    }
}

pub struct VideoStream<T: From<VideoStreamEvent> + Send + 'static> {
    state: StreamState,
    proxy: winit::event_loop::EventLoopProxy<T>,
    vk: Arc<VkContext>,
}

impl<T: From<VideoStreamEvent> + Send + 'static> VideoStream<T> {
    pub fn new(vk: Arc<VkContext>, proxy: winit::event_loop::EventLoopProxy<T>) -> Self {
        Self {
            state: StreamState::Empty,
            proxy,
            vk,
        }
    }

    /// Initiates a restart of the current video stream. The restart completes
    /// once enough packets have been received to determine the stream metadata,
    /// at which point a VideoStreamReady event is sent with the new texture.
    pub fn reset(
        &mut self,
        stream_seq: u64,
        width: u32,
        height: u32,
        codec: protocol::VideoCodec,
    ) -> anyhow::Result<()> {
        debug!(
            stream_seq,
            width,
            height,
            ?codec,
            "starting or restarting video stream"
        );

        let init = DecoderInit::new(self.vk.clone(), stream_seq, codec, width, height)?;

        use StreamState::*;
        let state = std::mem::replace(&mut self.state, Empty);
        self.state = match state {
            Empty | Initializing(_) => Initializing(init),
            Streaming(renderer) | Restarting(renderer, _) => Restarting(renderer, init),
        };

        trace!(state = ?self.state, "video stream updated");
        Ok(())
    }

    pub fn recv_packet(&mut self, buf: Undecoded) -> anyhow::Result<()> {
        use StreamState::*;

        let stream_seq = buf.stream_seq();
        let seq = buf.seq();
        let len = buf.len();
        trace!(stream_seq, seq, len, "received video packet",);

        // Feed the existing stream.
        if let Streaming(ref mut dec) | Restarting(ref mut dec, _) = self.state {
            if dec.stream_seq() == stream_seq {
                trace!(
                    stream_seq,
                    seq,
                    pts = buf.pts(),
                    len,
                    "received full video packet",
                );

                crate::stats::STATS.frame_received(stream_seq, seq, len);
                dec.send_packet(buf)?;
                return Ok(());
            }
        }

        // Feed the new stream, if there is one.
        let new_stream_ready = match self.state {
            Initializing(ref mut init) | Restarting(_, ref mut init)
                if init.stream_seq() == stream_seq =>
            {
                trace!(
                    stream_seq,
                    seq,
                    len,
                    "received full video packet for initializing stream",
                );

                // Returns true if the stream is ready.
                init.send_packet(buf)?
            }
            _ => false,
        };

        if new_stream_ready {
            // N.B. An error here puts us into an invalid state.
            let (dec, texture, params) = match std::mem::replace(&mut self.state, Empty) {
                Initializing(init) | Restarting(_, init) => {
                    init.into_decoder(self.proxy.clone())?
                }
                Streaming(_) | Empty => unreachable!(),
            };

            let _ = self
                .proxy
                .send_event(VideoStreamEvent::VideoStreamReady(texture, params).into());

            self.state = Streaming(dec);
            trace!(state = ?self.state, "video stream updated")
        }

        Ok(())
    }

    pub fn prepare_frame(&mut self) -> anyhow::Result<Option<FrameMetadata>> {
        match self.state {
            StreamState::Streaming(ref mut dec) | StreamState::Restarting(ref mut dec, _) => {
                dec.prepare_frame()
            }
            StreamState::Empty | StreamState::Initializing(_) => Ok(None),
        }
    }

    pub fn mark_frame_rendered(&mut self) {
        match self.state {
            StreamState::Streaming(ref mut dec) | StreamState::Restarting(ref mut dec, _) => {
                dec.mark_frame_rendered()
            }
            StreamState::Empty | StreamState::Initializing(_) => (),
        }
    }

    pub fn is_ready(&self) -> bool {
        match self.state {
            StreamState::Empty | StreamState::Initializing(_) => false,
            StreamState::Streaming(_) | StreamState::Restarting(_, _) => true,
        }
    }

    /// Returns the stream_seq of the current stream if the decoder lost
    /// reference pictures and is waiting for a keyframe.
    pub fn take_needs_refresh(&mut self) -> Option<u64> {
        match self.state {
            StreamState::Streaming(ref mut dec) | StreamState::Restarting(ref mut dec, _) => {
                dec.take_needs_refresh().then(|| dec.stream_seq())
            }
            StreamState::Empty | StreamState::Initializing(_) => None,
        }
    }
}

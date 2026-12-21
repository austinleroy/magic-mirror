// Copyright 2024 Colin Marc <hi@colinmarc.com>
//
// SPDX-License-Identifier: MIT

//! A minimal Vulkan presenter for the test apps. It clears the window and
//! fills solid rectangles, which is all the latency and cursor lock tests
//! need, so there are no shaders or pipelines.

use std::{ffi::CStr, rc::Rc};

use anyhow::{anyhow, Context as _};
use ash::{
    extensions::khr::{
        DynamicRendering as DynamicRenderingKhr, Surface as SurfaceKhr, Swapchain as SwapchainKhr,
    },
    vk,
};
use raw_window_handle::{HasRawDisplayHandle, HasRawWindowHandle};
use winit::window::Window;

/// A solid rectangle, in physical pixels from the top-left of the window.
#[derive(Debug, Clone, Copy)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub color: [f32; 4],
}

const FRAMES_IN_FLIGHT: usize = 2;

struct Frame {
    command_buffer: vk::CommandBuffer,
    image_acquired: vk::Semaphore,
    fence: vk::Fence,
}

struct Swapchain {
    handle: vk::SwapchainKHR,
    images: Vec<vk::Image>,
    views: Vec<vk::ImageView>,
    // One per image, since presentation can still be waiting on them when the
    // next frame starts.
    render_done: Vec<vk::Semaphore>,
    extent: vk::Extent2D,
}

pub struct Presenter {
    _entry: ash::Entry,
    instance: ash::Instance,
    surface_loader: SurfaceKhr,
    surface: vk::SurfaceKHR,
    pdevice: vk::PhysicalDevice,
    device: ash::Device,
    queue: vk::Queue,
    command_pool: vk::CommandPool,
    swapchain_loader: SwapchainKhr,
    dynamic_rendering: DynamicRenderingKhr,
    surface_format: vk::SurfaceFormatKHR,
    present_modes: Vec<vk::PresentModeKHR>,
    swapchain: Option<Swapchain>,
    frames: Vec<Frame>,
    frame_index: usize,
    dirty: bool,
    // Dropped last, after the surface.
    window: Rc<Window>,
}

impl Presenter {
    /// Creates a presenter for the window. `present_modes` is in order of
    /// preference; FIFO is used if none of them are supported.
    pub fn new(window: Rc<Window>, present_modes: &[vk::PresentModeKHR]) -> anyhow::Result<Self> {
        let entry = unsafe { ash::Entry::load().context("failed to load vulkan libraries")? };

        let app_info = vk::ApplicationInfo::builder()
            .application_name(c"mm-test-app")
            .api_version(vk::API_VERSION_1_2);

        let mut extensions =
            ash_window::enumerate_required_extensions(window.raw_display_handle())?.to_vec();
        let flags = if cfg!(any(target_os = "macos", target_os = "ios")) {
            extensions.push(vk::KhrPortabilityEnumerationFn::name().as_ptr());
            extensions.push(vk::KhrGetPhysicalDeviceProperties2Fn::name().as_ptr());
            vk::InstanceCreateFlags::ENUMERATE_PORTABILITY_KHR
        } else {
            vk::InstanceCreateFlags::empty()
        };

        let instance = unsafe {
            entry.create_instance(
                &vk::InstanceCreateInfo::builder()
                    .flags(flags)
                    .application_info(&app_info)
                    .enabled_extension_names(&extensions),
                None,
            )?
        };

        let surface_loader = SurfaceKhr::new(&entry, &instance);
        let surface = unsafe {
            ash_window::create_surface(
                &entry,
                &instance,
                window.raw_display_handle(),
                window.raw_window_handle(),
                None,
            )?
        };

        let (pdevice, queue_family) = select_device(&instance, &surface_loader, surface)?;

        let device = {
            let mut device_extensions = vec![
                SwapchainKhr::name().as_ptr(),
                DynamicRenderingKhr::name().as_ptr(),
            ];
            if cfg!(any(target_os = "macos", target_os = "ios")) {
                device_extensions.push(vk::KhrPortabilitySubsetFn::name().as_ptr());
            }

            let queue_info = vk::DeviceQueueCreateInfo::builder()
                .queue_family_index(queue_family)
                .queue_priorities(&[1.0])
                .build();
            let mut dynamic_rendering_features =
                vk::PhysicalDeviceDynamicRenderingFeatures::builder().dynamic_rendering(true);

            unsafe {
                instance.create_device(
                    pdevice,
                    &vk::DeviceCreateInfo::builder()
                        .queue_create_infos(std::slice::from_ref(&queue_info))
                        .enabled_extension_names(&device_extensions)
                        .push_next(&mut dynamic_rendering_features),
                    None,
                )?
            }
        };

        let queue = unsafe { device.get_device_queue(queue_family, 0) };
        let command_pool = unsafe {
            device.create_command_pool(
                &vk::CommandPoolCreateInfo::builder()
                    .queue_family_index(queue_family)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )?
        };

        let command_buffers = unsafe {
            device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::builder()
                    .command_pool(command_pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(FRAMES_IN_FLIGHT as u32),
            )?
        };

        let frames = command_buffers
            .into_iter()
            .map(|command_buffer| -> Result<Frame, vk::Result> {
                unsafe {
                    Ok(Frame {
                        command_buffer,
                        image_acquired: device.create_semaphore(&Default::default(), None)?,
                        fence: device.create_fence(
                            &vk::FenceCreateInfo::builder().flags(vk::FenceCreateFlags::SIGNALED),
                            None,
                        )?,
                    })
                }
            })
            .collect::<Result<Vec<_>, _>>()?;

        // Prefer a UNORM format, so clear colors are stored as given.
        let surface_formats =
            unsafe { surface_loader.get_physical_device_surface_formats(pdevice, surface)? };
        let surface_format = surface_formats
            .iter()
            .find(|f| {
                matches!(
                    f.format,
                    vk::Format::B8G8R8A8_UNORM | vk::Format::R8G8B8A8_UNORM
                ) && f.color_space == vk::ColorSpaceKHR::SRGB_NONLINEAR
            })
            .or_else(|| surface_formats.first())
            .copied()
            .ok_or_else(|| anyhow!("no surface formats available"))?;

        let swapchain_loader = SwapchainKhr::new(&instance, &device);
        let dynamic_rendering = DynamicRenderingKhr::new(&instance, &device);

        Ok(Self {
            _entry: entry,
            instance,
            surface_loader,
            surface,
            pdevice,
            device,
            queue,
            command_pool,
            swapchain_loader,
            dynamic_rendering,
            surface_format,
            present_modes: present_modes.to_vec(),
            swapchain: None,
            frames,
            frame_index: 0,
            dirty: true,
            window,
        })
    }

    /// Marks the swapchain for recreation, for example after a resize.
    pub fn resize(&mut self) {
        self.dirty = true;
    }

    /// Clears the window to `background`, then fills `rects` in order.
    pub fn draw(&mut self, background: [f32; 4], rects: &[Rect]) -> anyhow::Result<()> {
        if self.dirty || self.swapchain.is_none() {
            let size = self.window.inner_size();
            if size.width == 0 || size.height == 0 {
                return Ok(());
            }

            self.recreate_swapchain(size.width, size.height)?;
            self.dirty = false;
        }

        let device = &self.device;
        let swapchain = self.swapchain.as_ref().unwrap();
        let frame = &self.frames[self.frame_index];

        unsafe {
            device.wait_for_fences(&[frame.fence], true, u64::MAX)?;

            let image_index = match self.swapchain_loader.acquire_next_image(
                swapchain.handle,
                u64::MAX,
                frame.image_acquired,
                vk::Fence::null(),
            ) {
                Ok((index, _)) => index as usize,
                Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                    self.dirty = true;
                    return Ok(());
                }
                Err(e) => return Err(e.into()),
            };

            device.reset_fences(&[frame.fence])?;

            let cb = frame.command_buffer;
            device.reset_command_buffer(cb, vk::CommandBufferResetFlags::empty())?;
            device.begin_command_buffer(
                cb,
                &vk::CommandBufferBeginInfo::builder()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;

            let image = swapchain.images[image_index];
            image_barrier(
                device,
                cb,
                image,
                (
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                    vk::AccessFlags::empty(),
                    vk::ImageLayout::UNDEFINED,
                ),
                (
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                    vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
                    vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                ),
            );

            let extent = swapchain.extent;
            let attachment = vk::RenderingAttachmentInfo::builder()
                .image_view(swapchain.views[image_index])
                .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .load_op(vk::AttachmentLoadOp::CLEAR)
                .store_op(vk::AttachmentStoreOp::STORE)
                .clear_value(vk::ClearValue {
                    color: vk::ClearColorValue {
                        float32: background,
                    },
                })
                .build();

            self.dynamic_rendering.cmd_begin_rendering(
                cb,
                &vk::RenderingInfo::builder()
                    .render_area(vk::Rect2D {
                        offset: vk::Offset2D::default(),
                        extent,
                    })
                    .layer_count(1)
                    .color_attachments(std::slice::from_ref(&attachment)),
            );

            for rect in rects {
                // Clear rects must lie within the render area.
                let x0 = rect.x.clamp(0, extent.width as i32);
                let y0 = rect.y.clamp(0, extent.height as i32);
                let x1 = (rect.x as i64 + rect.width as i64).clamp(0, extent.width as i64) as i32;
                let y1 = (rect.y as i64 + rect.height as i64).clamp(0, extent.height as i64) as i32;
                if x1 <= x0 || y1 <= y0 {
                    continue;
                }

                device.cmd_clear_attachments(
                    cb,
                    &[vk::ClearAttachment {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        color_attachment: 0,
                        clear_value: vk::ClearValue {
                            color: vk::ClearColorValue {
                                float32: rect.color,
                            },
                        },
                    }],
                    &[vk::ClearRect {
                        rect: vk::Rect2D {
                            offset: vk::Offset2D { x: x0, y: y0 },
                            extent: vk::Extent2D {
                                width: (x1 - x0) as u32,
                                height: (y1 - y0) as u32,
                            },
                        },
                        base_array_layer: 0,
                        layer_count: 1,
                    }],
                );
            }

            self.dynamic_rendering.cmd_end_rendering(cb);

            image_barrier(
                device,
                cb,
                image,
                (
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                    vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
                    vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                ),
                (
                    vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                    vk::AccessFlags::empty(),
                    vk::ImageLayout::PRESENT_SRC_KHR,
                ),
            );

            device.end_command_buffer(cb)?;

            let render_done = swapchain.render_done[image_index];
            device.queue_submit(
                self.queue,
                &[vk::SubmitInfo::builder()
                    .wait_semaphores(&[frame.image_acquired])
                    .wait_dst_stage_mask(&[vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT])
                    .command_buffers(&[cb])
                    .signal_semaphores(&[render_done])
                    .build()],
                frame.fence,
            )?;

            match self.swapchain_loader.queue_present(
                self.queue,
                &vk::PresentInfoKHR::builder()
                    .wait_semaphores(&[render_done])
                    .swapchains(&[swapchain.handle])
                    .image_indices(&[image_index as u32]),
            ) {
                Ok(false) => (),
                Ok(true) | Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => self.dirty = true,
                Err(e) => return Err(e.into()),
            }
        }

        self.frame_index = (self.frame_index + 1) % FRAMES_IN_FLIGHT;
        Ok(())
    }

    fn recreate_swapchain(&mut self, width: u32, height: u32) -> anyhow::Result<()> {
        unsafe {
            self.device.device_wait_idle()?;

            let caps = self
                .surface_loader
                .get_physical_device_surface_capabilities(self.pdevice, self.surface)?;
            let extent = if caps.current_extent.width != u32::MAX {
                caps.current_extent
            } else {
                vk::Extent2D {
                    width: width.clamp(caps.min_image_extent.width, caps.max_image_extent.width),
                    height: height
                        .clamp(caps.min_image_extent.height, caps.max_image_extent.height),
                }
            };

            let mut image_count = caps.min_image_count + 1;
            if caps.max_image_count > 0 {
                image_count = image_count.min(caps.max_image_count);
            }

            let supported = self
                .surface_loader
                .get_physical_device_surface_present_modes(self.pdevice, self.surface)?;
            let present_mode = self
                .present_modes
                .iter()
                .copied()
                .find(|mode| supported.contains(mode))
                .unwrap_or(vk::PresentModeKHR::FIFO);

            let composite_alpha = [
                vk::CompositeAlphaFlagsKHR::OPAQUE,
                vk::CompositeAlphaFlagsKHR::INHERIT,
                vk::CompositeAlphaFlagsKHR::PRE_MULTIPLIED,
                vk::CompositeAlphaFlagsKHR::POST_MULTIPLIED,
            ]
            .into_iter()
            .find(|&flag| caps.supported_composite_alpha.contains(flag))
            .unwrap_or(vk::CompositeAlphaFlagsKHR::OPAQUE);

            let old = self.swapchain.take();
            let handle = self.swapchain_loader.create_swapchain(
                &vk::SwapchainCreateInfoKHR::builder()
                    .surface(self.surface)
                    .min_image_count(image_count)
                    .image_format(self.surface_format.format)
                    .image_color_space(self.surface_format.color_space)
                    .image_extent(extent)
                    .image_array_layers(1)
                    .image_usage(vk::ImageUsageFlags::COLOR_ATTACHMENT)
                    .image_sharing_mode(vk::SharingMode::EXCLUSIVE)
                    .pre_transform(caps.current_transform)
                    .composite_alpha(composite_alpha)
                    .present_mode(present_mode)
                    .clipped(true)
                    .old_swapchain(old.as_ref().map_or(vk::SwapchainKHR::null(), |s| s.handle)),
                None,
            )?;

            if let Some(old) = old {
                self.destroy_swapchain(old);
            }

            let images = self.swapchain_loader.get_swapchain_images(handle)?;
            let views = images
                .iter()
                .map(|&image| {
                    self.device.create_image_view(
                        &vk::ImageViewCreateInfo::builder()
                            .image(image)
                            .view_type(vk::ImageViewType::TYPE_2D)
                            .format(self.surface_format.format)
                            .subresource_range(color_subresource_range()),
                        None,
                    )
                })
                .collect::<Result<Vec<_>, _>>()?;
            let render_done = images
                .iter()
                .map(|_| self.device.create_semaphore(&Default::default(), None))
                .collect::<Result<Vec<_>, _>>()?;

            eprintln!(
                "swapchain: {}x{}, {} images, {:?}",
                extent.width,
                extent.height,
                images.len(),
                present_mode
            );

            self.swapchain = Some(Swapchain {
                handle,
                images,
                views,
                render_done,
                extent,
            });
        }

        Ok(())
    }

    unsafe fn destroy_swapchain(&self, swapchain: Swapchain) {
        for view in swapchain.views {
            self.device.destroy_image_view(view, None);
        }
        for semaphore in swapchain.render_done {
            self.device.destroy_semaphore(semaphore, None);
        }
        self.swapchain_loader
            .destroy_swapchain(swapchain.handle, None);
    }
}

impl Drop for Presenter {
    fn drop(&mut self) {
        unsafe {
            let _ = self.device.device_wait_idle();
            if let Some(swapchain) = self.swapchain.take() {
                self.destroy_swapchain(swapchain);
            }
            for frame in &self.frames {
                self.device.destroy_semaphore(frame.image_acquired, None);
                self.device.destroy_fence(frame.fence, None);
            }
            self.device.destroy_command_pool(self.command_pool, None);
            self.device.destroy_device(None);
            self.surface_loader.destroy_surface(self.surface, None);
            self.instance.destroy_instance(None);
        }
    }
}

/// Picks a GPU with a graphics queue that can present to the surface and
/// supports the extensions we need, preferring discrete GPUs.
fn select_device(
    instance: &ash::Instance,
    surface_loader: &SurfaceKhr,
    surface: vk::SurfaceKHR,
) -> anyhow::Result<(vk::PhysicalDevice, u32)> {
    let mut candidates = Vec::new();
    for pdevice in unsafe { instance.enumerate_physical_devices()? } {
        let props = unsafe { instance.get_physical_device_properties(pdevice) };
        let name = unsafe { CStr::from_ptr(props.device_name.as_ptr()) }.to_owned();

        let extensions = unsafe { instance.enumerate_device_extension_properties(pdevice)? };
        let has_extension = |wanted: &CStr| {
            extensions
                .iter()
                .any(|ext| unsafe { CStr::from_ptr(ext.extension_name.as_ptr()) } == wanted)
        };
        if !has_extension(SwapchainKhr::name()) || !has_extension(DynamicRenderingKhr::name()) {
            eprintln!("gpu {name:?} ineligible: missing swapchain or dynamic rendering support");
            continue;
        }

        let families = unsafe { instance.get_physical_device_queue_family_properties(pdevice) };
        let family = families.iter().enumerate().position(|(idx, family)| {
            family.queue_flags.contains(vk::QueueFlags::GRAPHICS)
                && unsafe {
                    surface_loader
                        .get_physical_device_surface_support(pdevice, idx as u32, surface)
                        .unwrap_or(false)
                }
        });

        match family {
            Some(family) => candidates.push((props.device_type, name, pdevice, family as u32)),
            None => eprintln!("gpu {name:?} ineligible: no queue can present to the window"),
        }
    }

    candidates.sort_by_key(|(device_type, ..)| match *device_type {
        vk::PhysicalDeviceType::DISCRETE_GPU => 0,
        vk::PhysicalDeviceType::INTEGRATED_GPU => 1,
        _ => 2,
    });

    let (_, name, pdevice, family) = candidates
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("no eligible GPU found"))?;
    eprintln!("selected gpu: {name:?}");
    Ok((pdevice, family))
}

fn color_subresource_range() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange {
        aspect_mask: vk::ImageAspectFlags::COLOR,
        base_mip_level: 0,
        level_count: 1,
        base_array_layer: 0,
        layer_count: 1,
    }
}

type BarrierScope = (vk::PipelineStageFlags, vk::AccessFlags, vk::ImageLayout);

unsafe fn image_barrier(
    device: &ash::Device,
    cb: vk::CommandBuffer,
    image: vk::Image,
    (src_stage, src_access, old_layout): BarrierScope,
    (dst_stage, dst_access, new_layout): BarrierScope,
) {
    let barrier = vk::ImageMemoryBarrier::builder()
        .src_access_mask(src_access)
        .dst_access_mask(dst_access)
        .old_layout(old_layout)
        .new_layout(new_layout)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .image(image)
        .subresource_range(color_subresource_range())
        .build();

    device.cmd_pipeline_barrier(
        cb,
        src_stage,
        dst_stage,
        vk::DependencyFlags::empty(),
        &[],
        &[],
        &[barrier],
    );
}

use ash::vk;
use std::mem;

fn surface_extent(
    requested: crate::Extent,
    caps: &vk::SurfaceCapabilitiesKHR,
) -> Result<crate::Extent, crate::GraphicsError> {
    if requested.width == 0 || requested.height == 0 || requested.depth != 1 {
        return Err(crate::GraphicsError::InvalidSurface("extent must be nonzero and two-dimensional"));
    }
    let extent = if caps.current_extent.width != u32::MAX {
        caps.current_extent
    } else {
        if caps.min_image_extent.width > caps.max_image_extent.width
            || caps.min_image_extent.height > caps.max_image_extent.height
        {
            return Err(crate::GraphicsError::InvalidSurface("inconsistent extent capabilities"));
        }
        vk::Extent2D {
            width: requested.width.clamp(caps.min_image_extent.width, caps.max_image_extent.width),
            height: requested.height.clamp(caps.min_image_extent.height, caps.max_image_extent.height),
        }
    };
    // Frame/TextureView store target dimensions as u16. Do not truncate them.
    if extent.width == 0 || extent.height == 0
        || extent.width > u16::MAX as u32 || extent.height > u16::MAX as u32
    {
        return Err(crate::GraphicsError::InvalidSurface("surface extent is zero or exceeds Blade's u16 target dimensions"));
    }
    Ok(crate::Extent { width: extent.width, height: extent.height, depth: 1 })
}

fn frame_count(requested: u32, minimum: u32, maximum: u32) -> Result<u32, crate::GraphicsError> {
    if maximum != 0 && maximum < minimum {
        return Err(crate::GraphicsError::InvalidSurface("inconsistent image count capabilities"));
    }
    let count = requested.max(minimum);
    Ok(if maximum == 0 { count } else { count.min(maximum) })
}

/// Allocate and own each resource before advancing to the next fallible call.
/// The old chain must already be idle and released by the caller.
fn create_swapchain_resources(
    surface: &mut super::Surface,
    device: &ash::Device,
    info: &vk::SwapchainCreateInfoKHR<'_>,
) -> Result<(), (&'static str, vk::Result)> {
    let result = (|| {
        surface.swapchain.raw = unsafe { surface.device.create_swapchain(info, None) }
            .map_err(|error| ("create swapchain", error))?;
        let images = unsafe { surface.device.get_swapchain_images(surface.swapchain.raw) }
            .map_err(|error| ("get swapchain images", error))?;
        for image in images {
            surface.frames.push(super::InternalFrame { image, ..Default::default() });
            let index = surface.frames.len() - 1;
            let frame = &mut surface.frames[index];
            let view_info = vk::ImageViewCreateInfo {
                image,
                view_type: vk::ImageViewType::TYPE_2D,
                format: info.image_format,
                subresource_range: vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    level_count: 1,
                    layer_count: 1,
                    ..Default::default()
                },
                ..Default::default()
            };
            frame.view = unsafe { device.create_image_view(&view_info, None) }
                .map_err(|error| ("create swapchain image view", error))?;
            frame.acquire_semaphore = unsafe {
                device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None)
            }.map_err(|error| ("create acquire semaphore", error))?;
            frame.present_semaphore = unsafe {
                device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None)
            }.map_err(|error| ("create present semaphore", error))?;
        }
        if surface.frames.is_empty() {
            return Err(("get swapchain images (empty)", vk::Result::ERROR_INITIALIZATION_FAILED));
        }
        Ok(())
    })();
    if result.is_err() {
        // No new GPU work has used any of these partial resources.
        unsafe { surface.deinit_swapchain(device) };
    }
    result
}

impl super::Surface {
    pub fn info(&self) -> crate::SurfaceInfo {
        crate::SurfaceInfo {
            format: self.swapchain.format,
            alpha: self.swapchain.alpha,
        }
    }

    /// The caller must have completed all GPU use of these resources.
    unsafe fn deinit_swapchain(&mut self, raw_device: &ash::Device) {
        for frame in self.frames.drain(..) {
            raw_device.destroy_image_view(frame.view, None);
            raw_device.destroy_semaphore(frame.acquire_semaphore, None);
            raw_device.destroy_semaphore(frame.present_semaphore, None);
        }
        self.device.destroy_swapchain(mem::take(&mut self.swapchain.raw), None);
    }

    pub fn acquire_frame(&mut self) -> Result<super::Frame, crate::GraphicsError> {
        if self.swapchain.raw == vk::SwapchainKHR::null() {
            return Err(crate::GraphicsError::SurfaceNotConfigured);
        }
        let acquire_semaphore = self.next_semaphore;
        match unsafe {
            self.device.acquire_next_image(
                self.swapchain.raw,
                !0,
                acquire_semaphore,
                vk::Fence::null(),
            )
        } {
            Ok((index, _suboptimal)) => {
                self.next_semaphore = mem::replace(
                    &mut self.frames[index as usize].acquire_semaphore,
                    acquire_semaphore,
                );
                Ok(super::Frame {
                    internal: self.frames[index as usize],
                    swapchain: self.swapchain,
                    image_index: index,
                })
            }
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => Err(crate::GraphicsError::SurfaceOutOfDate),
            Err(error) => Err(crate::GraphicsError::platform("acquire swapchain image", error)),
        }
    }
}

impl super::Context {
    pub fn create_surface<
        I: raw_window_handle::HasWindowHandle + raw_window_handle::HasDisplayHandle,
    >(
        &self,
        window: &I,
    ) -> Result<super::Surface, crate::NotSupportedError> {
        let khr_swapchain = self
            .device
            .swapchain
            .clone()
            .ok_or(crate::NotSupportedError::NoSupportedDeviceFound)?;
        let khr_surface = self.instance.surface.as_ref()
            .ok_or(crate::NotSupportedError::PlatformNotSupported)?;
        let display = window.display_handle()
            .map_err(|_| crate::NotSupportedError::PlatformNotSupported)?;
        let handle = window.window_handle()
            .map_err(|_| crate::NotSupportedError::PlatformNotSupported)?;

        // Compute-only drivers may expose KHR_surface without a window backend.
        // Calling an unbound Ash entry point aborts instead of returning an error.
        let required = ash_window::enumerate_required_extensions(display.as_raw())
            .map_err(super::PlatformError::Init)?;
        for &name in required {
            // ash-window returns static, NUL-terminated Vulkan extension names.
            let name = unsafe { std::ffi::CStr::from_ptr(name) };
            if !self.instance.extensions.contains(&name) {
                log::error!("Missing Vulkan window extension: {name:?}");
                return Err(crate::NotSupportedError::PlatformNotSupported);
            }
        }

        let raw = unsafe {
            ash_window::create_surface(
                &self.entry,
                &self.instance.core,
                display.as_raw(),
                handle.as_raw(),
                None,
            )
            .map_err(super::PlatformError::Init)?
        };

        if unsafe {
            khr_surface.get_physical_device_surface_support(
                self.physical_device,
                self.queue_family_index,
                raw,
            ) != Ok(true)
        } {
            log::warn!("Rejected for not presenting to the window surface");
            unsafe { khr_surface.destroy_surface(raw, None) };
            return Err(crate::NotSupportedError::PlatformNotSupported);
        }

        let mut full_screen_exclusive = false;
        if let (Some(capabilities_device), Some(_)) = (
            &self.instance.get_surface_capabilities2, &self.device.full_screen_exclusive,
        ) {
            let mut surface_info = vk::PhysicalDeviceSurfaceInfo2KHR {
                surface: raw,
                ..Default::default()
            };
            let mut fullscreen_win32 = vk::SurfaceFullScreenExclusiveWin32InfoEXT::default();
            surface_info = surface_info.push_next(&mut fullscreen_win32);
            let mut fullscreen = vk::SurfaceCapabilitiesFullScreenExclusiveEXT::default();
            let mut capabilities = vk::SurfaceCapabilities2KHR::default().push_next(&mut fullscreen);
            if unsafe {
                capabilities_device.get_physical_device_surface_capabilities2(
                    self.physical_device, &surface_info, &mut capabilities,
                )
            }.is_ok() {
                full_screen_exclusive = fullscreen.full_screen_exclusive_supported != 0;
            }
        }

        let semaphore_create_info = vk::SemaphoreCreateInfo::default();
        let next_semaphore = match unsafe {
            self.device.core.create_semaphore(&semaphore_create_info, None)
        } {
            Ok(semaphore) => semaphore,
            Err(error) => {
                unsafe { khr_surface.destroy_surface(raw, None) };
                return Err(super::PlatformError::Init(error).into());
            }
        };

        Ok(super::Surface {
            device: khr_swapchain,
            raw,
            frames: Vec::new(),
            next_semaphore,
            swapchain: super::Swapchain {
                raw: vk::SwapchainKHR::null(),
                format: crate::TextureFormat::Rgba8Unorm,
                alpha: crate::AlphaMode::Ignored,
                target_size: [0; 2],
            },
            full_screen_exclusive,
        })
    }

    pub fn destroy_surface(&self, surface: &mut super::Surface) {
        unsafe {
            let _ = self.device.core.device_wait_idle();
            surface.deinit_swapchain(&self.device.core);
            self.device.core.destroy_semaphore(mem::take(&mut surface.next_semaphore), None);
        }
        if let Some(surface_instance) = &self.instance.surface {
            unsafe { surface_instance.destroy_surface(mem::take(&mut surface.raw), None) };
        }
    }

    /// Failure leaves no retired swapchain masquerading as usable. A later
    /// explicit configure request may retry, even with the same extent.
    pub fn reconfigure_surface(
        &self,
        surface: &mut super::Surface,
        config: crate::SurfaceConfig,
    ) -> Result<crate::Extent, crate::GraphicsError> {
        let khr_surface = self.instance.surface.as_ref()
            .ok_or(crate::GraphicsError::InvalidSurface("presentation is unavailable"))?;
        let caps = unsafe {
            khr_surface.get_physical_device_surface_capabilities(self.physical_device, surface.raw)
        }.map_err(|error| crate::GraphicsError::platform("query surface capabilities", error))?;
        let extent = surface_extent(config.size, &caps)?;
        let requested_frame_count = match config.display_sync {
            crate::DisplaySync::Block | crate::DisplaySync::Recent => 3,
            crate::DisplaySync::Tear => 2,
        };
        let count = frame_count(requested_frame_count, caps.min_image_count, caps.max_image_count)?;
        let modes = unsafe {
            khr_surface.get_physical_device_surface_present_modes(self.physical_device, surface.raw)
        }.map_err(|error| crate::GraphicsError::platform("query present modes", error))?;
        let preferences: &[vk::PresentModeKHR] = match config.display_sync {
            crate::DisplaySync::Block => &[vk::PresentModeKHR::FIFO],
            crate::DisplaySync::Recent => &[
                vk::PresentModeKHR::MAILBOX,
                vk::PresentModeKHR::FIFO_RELAXED,
                vk::PresentModeKHR::IMMEDIATE,
            ],
            crate::DisplaySync::Tear => &[vk::PresentModeKHR::IMMEDIATE],
        };
        let present_mode = *preferences.iter().find(|mode| modes.contains(mode))
            .ok_or(crate::GraphicsError::InvalidSurface("requested presentation mode is unsupported"))?;
        let (alpha, composite_alpha) = if config.transparent {
            if caps.supported_composite_alpha.contains(vk::CompositeAlphaFlagsKHR::POST_MULTIPLIED) {
                (crate::AlphaMode::PostMultiplied, vk::CompositeAlphaFlagsKHR::POST_MULTIPLIED)
            } else if caps.supported_composite_alpha.contains(vk::CompositeAlphaFlagsKHR::PRE_MULTIPLIED) {
                (crate::AlphaMode::PreMultiplied, vk::CompositeAlphaFlagsKHR::PRE_MULTIPLIED)
            } else {
                return Err(crate::GraphicsError::InvalidSurface("transparent composition is unsupported"));
            }
        } else if caps.supported_composite_alpha.contains(vk::CompositeAlphaFlagsKHR::OPAQUE) {
            (crate::AlphaMode::Ignored, vk::CompositeAlphaFlagsKHR::OPAQUE)
        } else {
            return Err(crate::GraphicsError::InvalidSurface("opaque composition is unsupported"));
        };
        let formats = unsafe {
            khr_surface.get_physical_device_surface_formats(self.physical_device, surface.raw)
        }.map_err(|error| crate::GraphicsError::platform("query surface formats", error))?;
        let supports = |candidate: &vk::SurfaceFormatKHR| formats.iter().any(|supported| {
            supported.color_space == candidate.color_space
                && (supported.format == candidate.format || supported.format == vk::Format::UNDEFINED)
        });
        let (format, surface_format) = match config.color_space {
            crate::ColorSpace::Srgb => (
                crate::TextureFormat::Bgra8Unorm,
                vk::SurfaceFormatKHR { format: vk::Format::B8G8R8A8_UNORM, color_space: vk::ColorSpaceKHR::SRGB_NONLINEAR },
            ),
            crate::ColorSpace::Linear => {
                let linear = vk::SurfaceFormatKHR {
                    format: vk::Format::B8G8R8A8_UNORM,
                    color_space: vk::ColorSpaceKHR::EXTENDED_SRGB_LINEAR_EXT,
                };
                if supports(&linear) {
                    (crate::TextureFormat::Bgra8Unorm, linear)
                } else {
                    (
                        crate::TextureFormat::Bgra8UnormSrgb,
                        vk::SurfaceFormatKHR { format: vk::Format::B8G8R8A8_SRGB, color_space: vk::ColorSpaceKHR::SRGB_NONLINEAR },
                    )
                }
            }
        };
        if !supports(&surface_format) {
            return Err(crate::GraphicsError::InvalidSurface("requested color format/space is unsupported"));
        }
        let vk_usage = super::resource::map_texture_usage(config.usage, crate::TexelAspects::COLOR);
        if !caps.supported_usage_flags.contains(vk_usage) {
            return Err(crate::GraphicsError::InvalidSurface("requested image usages are unsupported"));
        }
        let pre_transform = if caps.supported_transforms.contains(vk::SurfaceTransformFlagsKHR::IDENTITY) {
            vk::SurfaceTransformFlagsKHR::IDENTITY
        } else {
            caps.current_transform
        };
        let mut full_screen = vk::SurfaceFullScreenExclusiveInfoEXT {
            full_screen_exclusive: if config.allow_exclusive_full_screen {
                vk::FullScreenExclusiveEXT::ALLOWED
            } else {
                vk::FullScreenExclusiveEXT::DISALLOWED
            },
            ..Default::default()
        };
        let mut create_info = vk::SwapchainCreateInfoKHR {
            surface: surface.raw,
            min_image_count: count,
            image_format: surface_format.format,
            image_color_space: surface_format.color_space,
            image_extent: vk::Extent2D { width: extent.width, height: extent.height },
            image_array_layers: 1,
            image_usage: vk_usage,
            pre_transform,
            composite_alpha,
            present_mode,
            ..Default::default()
        };
        if surface.full_screen_exclusive {
            create_info = create_info.push_next(&mut full_screen);
        }
        unsafe { self.device.core.device_wait_idle() }
            .map_err(|error| crate::GraphicsError::platform("wait before replacing swapchain", error))?;
        // oldSwapchain retires the old chain even on creation failure.
        // Completed old images can be freed before allocating replacements.
        unsafe { surface.deinit_swapchain(&self.device.core) };
        surface.swapchain = super::Swapchain {
            raw: vk::SwapchainKHR::null(),
            format,
            alpha,
            target_size: [extent.width as u16, extent.height as u16],
        };
        create_swapchain_resources(surface, &self.device.core, &create_info)
            .map_err(|(operation, error)| if error == vk::Result::ERROR_OUT_OF_DEVICE_MEMORY {
                crate::GraphicsError::OutOfDeviceMemory(operation)
            } else { crate::GraphicsError::Platform {
                operation,
                message: format!(
                    "{error:?}; requested={}x{}, effective={}x{}, images={} (min={}, max={}), mode={present_mode:?}, format={surface_format:?}",
                    config.size.width, config.size.height, extent.width, extent.height,
                    count, caps.min_image_count, caps.max_image_count,
                ),
            }})?;
        Ok(extent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capabilities() -> vk::SurfaceCapabilitiesKHR {
        vk::SurfaceCapabilitiesKHR {
            current_extent: vk::Extent2D { width: u32::MAX, height: u32::MAX },
            min_image_extent: vk::Extent2D { width: 16, height: 16 },
            max_image_extent: vk::Extent2D { width: 4096, height: 4096 },
            ..Default::default()
        }
    }

    #[test]
    fn swapchain_frame_count_respects_bounded_and_unbounded_capabilities() {
        assert_eq!(frame_count(3, 2, 2), Ok(2));
        assert_eq!(frame_count(3, 4, 0), Ok(4));
        assert_eq!(frame_count(3, 2, 0), Ok(3));
        assert!(frame_count(3, 4, 2).is_err());
    }

    #[test]
    fn swapchain_extent_uses_fixed_or_clamped_capabilities() {
        let mut caps = capabilities();
        let request = crate::Extent { width: 8000, height: 8, depth: 1 };
        assert_eq!(surface_extent(request, &caps), Ok(crate::Extent { width: 4096, height: 16, depth: 1 }));
        caps.current_extent = vk::Extent2D { width: 640, height: 480 };
        assert_eq!(surface_extent(request, &caps), Ok(crate::Extent { width: 640, height: 480, depth: 1 }));
    }

    #[test]
    fn swapchain_extent_rejects_zero_and_unrepresentable_targets() {
        let mut caps = capabilities();
        assert!(surface_extent(crate::Extent { width: 0, height: 480, depth: 1 }, &caps).is_err());
        caps.current_extent = vk::Extent2D { width: 0, height: 0 };
        assert!(surface_extent(crate::Extent { width: 640, height: 480, depth: 1 }, &caps).is_err());
        caps.current_extent = vk::Extent2D { width: 65536, height: 480 };
        assert!(surface_extent(crate::Extent { width: 640, height: 480, depth: 1 }, &caps).is_err());
    }
}

#[cfg(test)]
mod allocation_tests {
    use super::*;
    use ash::vk::Handle;
    use std::{collections::BTreeSet, ffi::{c_char, c_void, CStr}, ptr};

    // Exercise the actual ash call path without a GPU. Each native allocation
    // boundary can fail, and every successfully returned handle must be freed.
    #[derive(Default)]
    struct Dispatch {
        fail_at: Option<usize>,
        calls: usize,
        next_handle: u64,
        live: BTreeSet<(&'static str, u64)>,
    }

    impl Dispatch {
        fn step(&mut self) -> Result<(), vk::Result> {
            self.calls += 1;
            if self.fail_at == Some(self.calls) {
                Err(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY)
            } else {
                Ok(())
            }
        }
    }

    unsafe fn dispatch(device: vk::Device) -> &'static mut Dispatch {
        &mut *(device.as_raw() as *mut Dispatch)
    }

    unsafe fn allocate<T: Handle>(device: vk::Device, kind: &'static str, output: *mut T) -> vk::Result {
        let state = dispatch(device);
        if let Err(error) = state.step() {
            return error;
        }
        state.next_handle += 1;
        let handle = state.next_handle;
        assert!(state.live.insert((kind, handle)));
        *output = T::from_raw(handle);
        vk::Result::SUCCESS
    }

    unsafe fn release<T: Handle>(device: vk::Device, kind: &'static str, handle: T) {
        let raw = handle.as_raw();
        if raw != 0 {
            assert!(dispatch(device).live.remove(&(kind, raw)), "unowned {kind}");
        }
    }

    unsafe extern "system" fn create_swapchain(
        device: vk::Device, _: *const vk::SwapchainCreateInfoKHR<'_>,
        _: *const vk::AllocationCallbacks<'_>, output: *mut vk::SwapchainKHR,
    ) -> vk::Result {
        allocate(device, "swapchain", output)
    }

    unsafe extern "system" fn get_images(
        device: vk::Device, _: vk::SwapchainKHR, count: *mut u32, images: *mut vk::Image,
    ) -> vk::Result {
        if let Err(error) = dispatch(device).step() {
            return error;
        }
        *count = 2;
        if !images.is_null() {
            *images = vk::Image::from_raw(100);
            *images.add(1) = vk::Image::from_raw(101);
        }
        vk::Result::SUCCESS
    }

    unsafe extern "system" fn create_view(
        device: vk::Device, _: *const vk::ImageViewCreateInfo<'_>,
        _: *const vk::AllocationCallbacks<'_>, output: *mut vk::ImageView,
    ) -> vk::Result {
        allocate(device, "view", output)
    }

    unsafe extern "system" fn create_semaphore(
        device: vk::Device, _: *const vk::SemaphoreCreateInfo<'_>,
        _: *const vk::AllocationCallbacks<'_>, output: *mut vk::Semaphore,
    ) -> vk::Result {
        allocate(device, "semaphore", output)
    }

    unsafe extern "system" fn destroy_swapchain(
        device: vk::Device, handle: vk::SwapchainKHR, _: *const vk::AllocationCallbacks<'_>,
    ) {
        // All image views must be destroyed before their owning swapchain.
        assert!(!dispatch(device).live.iter().any(|(kind, _)| *kind == "view"));
        release(device, "swapchain", handle);
    }

    unsafe extern "system" fn destroy_view(
        device: vk::Device, handle: vk::ImageView, _: *const vk::AllocationCallbacks<'_>,
    ) {
        release(device, "view", handle);
    }

    unsafe extern "system" fn destroy_semaphore(
        device: vk::Device, handle: vk::Semaphore, _: *const vk::AllocationCallbacks<'_>,
    ) {
        release(device, "semaphore", handle);
    }

    fn load(name: &CStr) -> *const c_void {
        match name.to_bytes() {
            b"vkCreateSwapchainKHR" => create_swapchain as *const () as *const c_void,
            b"vkGetSwapchainImagesKHR" => get_images as *const () as *const c_void,
            b"vkCreateImageView" => create_view as *const () as *const c_void,
            b"vkCreateSemaphore" => create_semaphore as *const () as *const c_void,
            b"vkDestroySwapchainKHR" => destroy_swapchain as *const () as *const c_void,
            b"vkDestroyImageView" => destroy_view as *const () as *const c_void,
            b"vkDestroySemaphore" => destroy_semaphore as *const () as *const c_void,
            _ => ptr::null(),
        }
    }

    unsafe extern "system" fn get_proc_addr(_: vk::Device, name: *const c_char) -> vk::PFN_vkVoidFunction {
        mem::transmute(load(CStr::from_ptr(name)))
    }

    unsafe fn surface(state: &mut Dispatch) -> (super::super::Surface, ash::Device) {
        let handle = vk::Device::from_raw(state as *mut Dispatch as u64);
        let device = ash::Device::load_with(load, handle);
        let instance = ash::Instance::load_with(
            |name| if name.to_bytes() == b"vkGetDeviceProcAddr" {
                get_proc_addr as *const () as *const c_void
            } else {
                ptr::null()
            },
            vk::Instance::null(),
        );
        let surface = super::super::Surface {
            device: ash::khr::swapchain::Device::new(&instance, &device),
            raw: vk::SurfaceKHR::null(),
            frames: Vec::new(),
            next_semaphore: vk::Semaphore::null(),
            swapchain: super::super::Swapchain {
                raw: vk::SwapchainKHR::null(),
                format: crate::TextureFormat::Bgra8Unorm,
                alpha: crate::AlphaMode::Ignored,
                target_size: [640, 480],
            },
            full_screen_exclusive: false,
        };
        (surface, device)
    }

    #[test]
    fn swapchain_allocation_failure_unwinds_every_native_boundary_and_allows_same_size_recovery() {
        // create chain, enumerate count/data, then view/acquire/present per image.
        for fail_at in 1..=9 {
            let mut state = Box::new(Dispatch { fail_at: Some(fail_at), ..Default::default() });
            let (mut surface, device) = unsafe { surface(&mut state) };
            let info = vk::SwapchainCreateInfoKHR {
                image_format: vk::Format::B8G8R8A8_UNORM,
                image_extent: vk::Extent2D { width: 640, height: 480 },
                ..Default::default()
            };
            let error = create_swapchain_resources(&mut surface, &device, &info).unwrap_err();
            assert_eq!(error.1, vk::Result::ERROR_OUT_OF_DEVICE_MEMORY, "boundary {fail_at}");
            assert!(state.live.is_empty(), "leaked handles at boundary {fail_at}: {:?}", state.live);
            assert!(surface.frames.is_empty());
            assert_eq!(surface.swapchain.raw, vk::SwapchainKHR::null());
            assert_eq!(surface.acquire_frame(), Err(crate::GraphicsError::SurfaceNotConfigured));

            state.fail_at = None;
            state.calls = 0;
            create_swapchain_resources(&mut surface, &device, &info).unwrap();
            assert_eq!(surface.frames.len(), 2);
            assert_eq!(surface.swapchain.target_size, [640, 480]);
            unsafe { surface.deinit_swapchain(&device) };
            assert!(state.live.is_empty());
        }
    }
}

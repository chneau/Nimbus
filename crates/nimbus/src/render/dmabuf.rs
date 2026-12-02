use std::collections::HashMap;
use std::os::fd::{AsRawFd, IntoRawFd};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::Duration;

use ash::vk;
use nimbus_media::video::{DmaBufImage, DmaBufPlaneFormat, PixelLayout};
use wgpu::hal::{self, CommandEncoder as _, Device as _, Queue as _, api::Vulkan};

use super::{DmaImportKey, DmabufEntry, Renderer, VideoTextures};

const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

pub(super) struct DmabufState {
    cache: HashMap<(u64, u64), VideoTextures>,
    current: Option<(u64, u64)>,
    pending: Vec<PendingBarriers>,
    encoders: Vec<hal::vulkan::CommandEncoder>,
    queue_family: u32,
}

struct PendingBarriers {
    fence: hal::vulkan::Fence,
    encoder: hal::vulkan::CommandEncoder,
    buffer: Option<hal::vulkan::CommandBuffer>,
    leases: Vec<nimbus_media::video::DmaBufLease>,
    entries: Vec<VideoTextures>,
}

struct ImportedNv12 {
    texture: wgpu::Texture,
    views: Vec<wgpu::TextureView>,
    vk_image: vk::Image,
}

impl DmabufState {
    pub(super) fn new(device: &wgpu::Device) -> Option<Self> {
        let hal_device = unsafe { device.as_hal::<Vulkan>() }?;
        Some(Self {
            cache: HashMap::new(),
            current: None,
            pending: Vec::new(),
            encoders: Vec::new(),
            queue_family: hal_device.queue_family_index(),
        })
    }
}

fn lock_entry(entry: &VideoTextures) -> MutexGuard<'_, DmabufEntry> {
    entry
        .dmabuf
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
}

fn is_owned(entry: &VideoTextures) -> bool {
    lock_entry(entry).owned
}

fn import_key(img: &DmaBufImage) -> Option<DmaImportKey> {
    if img.layout != PixelLayout::Nv12 || img.objects.len() != 1 {
        return None;
    }
    let luma = img.planes[0].as_ref()?;
    let chroma = img.planes[1].as_ref()?;
    if luma.object != chroma.object || luma.object != 0 {
        return None;
    }
    if luma.format != DmaBufPlaneFormat::R8 || chroma.format != DmaBufPlaneFormat::Rg8 {
        return None;
    }
    let modifier = img.objects[0].modifier;
    if modifier == DRM_FORMAT_MOD_INVALID {
        return None;
    }
    if img.width == 0
        || img.height == 0
        || !img.width.is_multiple_of(2)
        || !img.height.is_multiple_of(2)
    {
        return None;
    }
    if luma.width != img.width
        || luma.height != img.height
        || chroma.width != img.width / 2
        || chroma.height != img.height / 2
    {
        return None;
    }
    Some(DmaImportKey {
        generation: img.generation,
        width: img.width,
        height: img.height,
        modifier,
        luma_offset: luma.offset,
        luma_stride: luma.stride,
        chroma_offset: chroma.offset,
        chroma_stride: chroma.stride,
        chroma_width: chroma.width,
        chroma_height: chroma.height,
    })
}

static LOADER: LazyLock<usize> = LazyLock::new(|| {
    for name in [c"libvulkan.so.1", c"libvulkan.so"] {
        let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if !handle.is_null() {
            return handle as usize;
        }
    }
    0
});

fn loader() -> Option<*mut libc::c_void> {
    (*LOADER != 0).then_some(*LOADER as *mut libc::c_void)
}

fn memory_fd_properties(raw: &ash::Device) -> Option<vk::PFN_vkGetMemoryFdPropertiesKHR> {
    let symbol = unsafe { libc::dlsym(loader()?, c"vkGetDeviceProcAddr".as_ptr()) };
    if symbol.is_null() {
        return None;
    }
    let get_device_proc_addr: vk::PFN_vkGetDeviceProcAddr = unsafe { std::mem::transmute(symbol) };
    let address =
        unsafe { get_device_proc_addr(raw.handle(), c"vkGetMemoryFdPropertiesKHR".as_ptr()) }?;
    let address: unsafe extern "system" fn() = address;
    Some(unsafe {
        std::mem::transmute::<unsafe extern "system" fn(), vk::PFN_vkGetMemoryFdPropertiesKHR>(
            address,
        )
    })
}

fn memory_properties(physical: vk::PhysicalDevice) -> Option<vk::PhysicalDeviceMemoryProperties> {
    let symbol = unsafe { libc::dlsym(loader()?, c"vkGetPhysicalDeviceMemoryProperties".as_ptr()) };
    if symbol.is_null() {
        return None;
    }
    let get_memory_properties: vk::PFN_vkGetPhysicalDeviceMemoryProperties =
        unsafe { std::mem::transmute(symbol) };
    let mut properties = vk::PhysicalDeviceMemoryProperties::default();
    unsafe { get_memory_properties(physical, &mut properties) };
    Some(properties)
}

fn import_nv12(device: &wgpu::Device, img: &DmaBufImage) -> Result<ImportedNv12, String> {
    let luma = img.planes[0]
        .as_ref()
        .ok_or_else(|| "NV12 luma plane is missing".to_owned())?;
    let chroma = img.planes[1]
        .as_ref()
        .ok_or_else(|| "NV12 chroma plane is missing".to_owned())?;
    if img.objects.len() != 1 || luma.object != 0 || chroma.object != 0 {
        return Err("NV12 image spans multiple DMA-BUF objects".into());
    }
    let object = &img.objects[0];
    let modifier = object.modifier;
    if modifier == DRM_FORMAT_MOD_INVALID {
        return Err("DRM format modifier is invalid".into());
    }
    if !img.width.is_multiple_of(2) || !img.height.is_multiple_of(2) {
        return Err("NV12 image dimensions must be even".into());
    }
    let hal_device =
        unsafe { device.as_hal::<Vulkan>() }.ok_or_else(|| "device is not Vulkan".to_owned())?;
    let raw = hal_device.raw_device();
    let physical = hal_device.raw_physical_device();
    let fd = object
        .fd
        .try_clone()
        .map_err(|error| format!("dma-buf fd clone failed: {error}"))?;

    let plane_layouts = [
        vk::SubresourceLayout::default()
            .offset(luma.offset)
            .row_pitch(luma.stride),
        vk::SubresourceLayout::default()
            .offset(chroma.offset)
            .row_pitch(chroma.stride),
    ];
    let mut modifier_info = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
        .drm_format_modifier(modifier)
        .plane_layouts(&plane_layouts);
    let mut external_memory = vk::ExternalMemoryImageCreateInfo::default()
        .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let view_formats = [
        vk::Format::R8_UNORM,
        vk::Format::R8G8_UNORM,
        vk::Format::G8_B8R8_2PLANE_420_UNORM,
    ];
    let mut format_list = vk::ImageFormatListCreateInfo::default().view_formats(&view_formats);
    let mut create_info = vk::ImageCreateInfo::default()
        .flags(vk::ImageCreateFlags::MUTABLE_FORMAT | vk::ImageCreateFlags::EXTENDED_USAGE)
        .image_type(vk::ImageType::TYPE_2D)
        .format(vk::Format::G8_B8R8_2PLANE_420_UNORM)
        .extent(vk::Extent3D {
            width: img.width,
            height: img.height,
            depth: 1,
        })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
        .usage(vk::ImageUsageFlags::SAMPLED)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED);
    create_info = create_info
        .push_next(&mut external_memory)
        .push_next(&mut modifier_info)
        .push_next(&mut format_list);

    let image = unsafe { raw.create_image(&create_info, None) }
        .map_err(|error| format!("vkCreateImage failed: {error:?}"))?;
    let memory = match allocate_memory(raw, physical, image, fd.as_raw_fd()) {
        Ok(memory) => {
            let _ = fd.into_raw_fd();
            memory
        }
        Err(error) => {
            unsafe { raw.destroy_image(image, None) };
            return Err(error);
        }
    };

    let hal_desc = hal::TextureDescriptor {
        label: Some("nimbus dmabuf nv12"),
        size: wgpu::Extent3d {
            width: img.width,
            height: img.height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::NV12,
        usage: wgpu::wgt::TextureUses::RESOURCE,
        memory_flags: hal::MemoryFlags::empty(),
        view_formats: Vec::new(),
    };
    let hal_texture = unsafe {
        hal_device.texture_from_raw(
            image,
            &hal_desc,
            None,
            hal::vulkan::TextureMemory::Dedicated(memory),
        )
    };
    let texture = unsafe {
        device.create_texture_from_hal::<Vulkan>(
            hal_texture,
            &wgpu::TextureDescriptor {
                label: Some("nimbus dmabuf nv12"),
                size: hal_desc.size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::NV12,
                usage: wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            },
            wgpu::wgt::TextureUses::RESOURCE,
        )
    };
    let views = vec![
        texture.create_view(&wgpu::TextureViewDescriptor {
            label: Some("dmabuf plane 0"),
            format: Some(wgpu::TextureFormat::R8Unorm),
            aspect: wgpu::TextureAspect::Plane0,
            ..Default::default()
        }),
        texture.create_view(&wgpu::TextureViewDescriptor {
            label: Some("dmabuf plane 1"),
            format: Some(wgpu::TextureFormat::Rg8Unorm),
            aspect: wgpu::TextureAspect::Plane1,
            ..Default::default()
        }),
    ];
    Ok(ImportedNv12 {
        texture,
        views,
        vk_image: image,
    })
}

fn allocate_memory(
    raw: &ash::Device,
    physical: vk::PhysicalDevice,
    image: vk::Image,
    fd: std::os::fd::RawFd,
) -> Result<vk::DeviceMemory, String> {
    let requirements = unsafe { raw.get_image_memory_requirements(image) };
    let get_properties = memory_fd_properties(raw)
        .ok_or_else(|| "vkGetMemoryFdPropertiesKHR unavailable".to_owned())?;
    let mut fd_properties = vk::MemoryFdPropertiesKHR::default();
    let result = unsafe {
        get_properties(
            raw.handle(),
            vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
            fd,
            &mut fd_properties,
        )
    };
    if result != vk::Result::SUCCESS {
        return Err(format!("vkGetMemoryFdPropertiesKHR failed: {result:?}"));
    }
    let candidates = requirements.memory_type_bits & fd_properties.memory_type_bits;
    let memory_properties = memory_properties(physical)
        .ok_or_else(|| "vkGetPhysicalDeviceMemoryProperties unavailable".to_owned())?;
    let types = &memory_properties.memory_types[..memory_properties.memory_type_count as usize];
    let memory_type_index = types
        .iter()
        .enumerate()
        .find(|(index, memory_type)| {
            candidates & (1 << index) != 0
                && memory_type
                    .property_flags
                    .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
        })
        .or_else(|| {
            types
                .iter()
                .enumerate()
                .find(|(index, _)| candidates & (1 << index) != 0)
        })
        .map(|(index, _)| index as u32)
        .ok_or_else(|| "no compatible DMA-BUF memory type".to_owned())?;

    let mut import = vk::ImportMemoryFdInfoKHR::default()
        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
        .fd(fd);
    let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
    let allocate_info = vk::MemoryAllocateInfo::default()
        .allocation_size(requirements.size)
        .memory_type_index(memory_type_index)
        .push_next(&mut import)
        .push_next(&mut dedicated);
    let memory = unsafe { raw.allocate_memory(&allocate_info, None) }
        .map_err(|error| format!("vkAllocateMemory failed: {error:?}"))?;
    if let Err(error) = unsafe { raw.bind_image_memory(image, memory, 0) } {
        unsafe { raw.free_memory(memory, None) };
        return Err(format!("vkBindImageMemory failed: {error:?}"));
    }
    Ok(memory)
}

fn barrier(
    image: vk::Image,
    src_queue_family: u32,
    dst_queue_family: u32,
    old_layout: vk::ImageLayout,
    new_layout: vk::ImageLayout,
    src_access: vk::AccessFlags,
    dst_access: vk::AccessFlags,
) -> vk::ImageMemoryBarrier<'static> {
    vk::ImageMemoryBarrier::default()
        .src_access_mask(src_access)
        .dst_access_mask(dst_access)
        .old_layout(old_layout)
        .new_layout(new_layout)
        .src_queue_family_index(src_queue_family)
        .dst_queue_family_index(dst_queue_family)
        .image(image)
        .subresource_range(vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        })
}

impl Renderer {
    pub(super) fn poll_dmabuf(&mut self) {
        let Some(hal_device) = (unsafe { self.device.as_hal::<Vulkan>() }) else {
            return;
        };
        let Some(state) = self.dmabuf.as_mut() else {
            return;
        };
        let mut retained = Vec::new();
        for mut pending in state.pending.drain(..) {
            match unsafe { hal_device.wait(&pending.fence, 1, Some(Duration::ZERO)) } {
                Ok(true) => {
                    unsafe { hal_device.destroy_fence(pending.fence) };
                    if let Some(buffer) = pending.buffer.take() {
                        unsafe { pending.encoder.reset_all(std::iter::once(buffer)) };
                    }
                    state.encoders.push(pending.encoder);
                    for mut lease in pending.leases.drain(..) {
                        lease.release();
                    }
                    drop(pending.entries);
                }
                Ok(false) => retained.push(pending),
                Err(error) => {
                    tracing::warn!(?error, "DMA-BUF fence wait failed");
                }
            }
        }
        state.pending = retained;
    }

    pub(super) fn upload_dmabuf(&mut self, img: &DmaBufImage) -> bool {
        self.poll_dmabuf();
        let Some(key) = import_key(img) else {
            return false;
        };
        if self
            .dmabuf
            .as_ref()
            .and_then(|state| state.current)
            .is_some_and(|(generation, _)| generation != img.generation)
        {
            self.clear_dmabuf();
        }
        if let Some(state) = self.dmabuf.as_mut() {
            state
                .cache
                .retain(|(generation, _), entry| *generation == img.generation || is_owned(entry));
        }
        let cache_key = (img.generation, img.surface);
        let previous = self
            .dmabuf
            .as_ref()
            .and_then(|state| state.cache.get(&cache_key).cloned());
        let reused = previous
            .as_ref()
            .is_some_and(|entry| entry.import_key.as_ref() == Some(&key));
        let entry = if reused {
            let Some(entry) = previous.clone() else {
                return false;
            };
            entry
        } else {
            let imported = match import_nv12(&self.device, img) {
                Ok(imported) => imported,
                Err(error) => {
                    tracing::warn!(error, "DMA-BUF NV12 import failed");
                    return false;
                }
            };
            let bind_group = self.bind_group(&imported.views);
            VideoTextures {
                width: img.width,
                height: img.height,
                layout: PixelLayout::Nv12,
                zero_copy: true,
                planes: vec![imported.texture],
                _views: imported.views,
                bind_group,
                import_key: Some(key),
                vk_image: imported.vk_image,
                dmabuf: Arc::new(Mutex::new(DmabufEntry::default())),
            }
        };
        let Some(lease) = img.take_lease() else {
            return false;
        };
        let mut release = Vec::new();
        if !reused
            && let Some(previous) = previous.as_ref()
            && is_owned(previous)
        {
            release.push(previous.clone());
        }
        if is_owned(&entry) {
            release.push(entry.clone());
        }
        if let Some(state) = self.dmabuf.as_ref()
            && let Some(old_key) = state.current.filter(|current| *current != cache_key)
            && let Some(old) = state.cache.get(&old_key)
            && is_owned(old)
        {
            release.push(old.clone());
        }
        if !self.submit_barriers(Some(&entry), &release) {
            return false;
        }
        {
            let mut state = lock_entry(&entry);
            state.owned = true;
            state.lease = Some(lease);
        }
        let Some(state) = self.dmabuf.as_mut() else {
            return false;
        };
        state.cache.insert(cache_key, entry.clone());
        state.current = Some(cache_key);
        self.video = Some(entry);
        true
    }

    pub(super) fn clear_dmabuf(&mut self) {
        let entry = {
            let Some(state) = self.dmabuf.as_mut() else {
                return;
            };
            let Some(key) = state.current.take() else {
                return;
            };
            state.cache.get(&key).cloned()
        };
        if let Some(entry) = entry
            && is_owned(&entry)
        {
            self.submit_barriers(None, std::slice::from_ref(&entry));
        }
    }

    fn submit_barriers(
        &mut self,
        acquire: Option<&VideoTextures>,
        release: &[VideoTextures],
    ) -> bool {
        let Some(hal_device) = (unsafe { self.device.as_hal::<Vulkan>() }) else {
            return false;
        };
        let Some(hal_queue) = (unsafe { self.queue.as_hal::<Vulkan>() }) else {
            return false;
        };
        let Some(state) = self.dmabuf.as_mut() else {
            return false;
        };
        let mut encoder = match state.encoders.pop() {
            Some(encoder) => encoder,
            None => {
                let descriptor = hal::CommandEncoderDescriptor {
                    label: Some("nimbus dmabuf"),
                    queue: &*hal_queue,
                };
                match unsafe { hal_device.create_command_encoder(&descriptor) } {
                    Ok(encoder) => encoder,
                    Err(error) => {
                        tracing::warn!(?error, "DMA-BUF command encoder creation failed");
                        return false;
                    }
                }
            }
        };
        if let Err(error) = unsafe { encoder.begin_encoding(Some("dmabuf acquire/release")) } {
            tracing::warn!(?error, "DMA-BUF command encoding failed");
            return false;
        }
        let queue_family = state.queue_family;
        let raw = hal_device.raw_device();
        let command_buffer = unsafe { encoder.raw_handle() };
        let mut releases = Vec::with_capacity(release.len());
        for entry in release {
            if !is_owned(entry) {
                continue;
            }
            releases.push(barrier(
                entry.vk_image,
                queue_family,
                vk::QUEUE_FAMILY_FOREIGN_EXT,
                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                vk::ImageLayout::UNDEFINED,
                vk::AccessFlags::SHADER_READ,
                vk::AccessFlags::empty(),
            ));
        }
        if !releases.is_empty() {
            unsafe {
                raw.cmd_pipeline_barrier(
                    command_buffer,
                    vk::PipelineStageFlags::FRAGMENT_SHADER,
                    vk::PipelineStageFlags::ALL_COMMANDS,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &releases,
                )
            };
        }
        if let Some(entry) = acquire {
            let acquire = barrier(
                entry.vk_image,
                vk::QUEUE_FAMILY_FOREIGN_EXT,
                queue_family,
                vk::ImageLayout::UNDEFINED,
                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                vk::AccessFlags::empty(),
                vk::AccessFlags::SHADER_READ,
            );
            unsafe {
                raw.cmd_pipeline_barrier(
                    command_buffer,
                    vk::PipelineStageFlags::ALL_COMMANDS,
                    vk::PipelineStageFlags::FRAGMENT_SHADER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &[acquire],
                )
            };
        }
        let buffer = match unsafe { encoder.end_encoding() } {
            Ok(buffer) => buffer,
            Err(error) => {
                tracing::warn!(?error, "DMA-BUF command buffer creation failed");
                return false;
            }
        };
        let fence = match unsafe { hal_device.create_fence() } {
            Ok(fence) => fence,
            Err(error) => {
                tracing::warn!(?error, "DMA-BUF fence creation failed");
                unsafe { encoder.reset_all(std::iter::once(buffer)) };
                state.encoders.push(encoder);
                return false;
            }
        };
        if let Err(error) = unsafe { hal_queue.submit(&[&buffer], &[], (&fence, 1)) } {
            tracing::warn!(?error, "DMA-BUF barrier submission failed");
            unsafe { hal_device.destroy_fence(fence) };
            unsafe { encoder.reset_all(std::iter::once(buffer)) };
            state.encoders.push(encoder);
            return false;
        }
        let mut leases = Vec::new();
        let mut entries = Vec::with_capacity(release.len() + usize::from(acquire.is_some()));
        for entry in release {
            let mut state = lock_entry(entry);
            if !state.owned {
                continue;
            }
            state.owned = false;
            if let Some(lease) = state.lease.take() {
                leases.push(lease);
            }
            entries.push(entry.clone());
        }
        if let Some(entry) = acquire {
            entries.push(entry.clone());
        }
        state.pending.push(PendingBarriers {
            fence,
            encoder,
            buffer: Some(buffer),
            leases,
            entries,
        });
        true
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        let Some(hal_device) = (unsafe { self.device.as_hal::<Vulkan>() }) else {
            return;
        };
        let Some(state) = self.dmabuf.as_mut() else {
            return;
        };
        for mut pending in state.pending.drain(..) {
            if let Ok(true) =
                unsafe { hal_device.wait(&pending.fence, 1, Some(Duration::from_secs(1))) }
            {
                if let Some(buffer) = pending.buffer.take() {
                    unsafe { pending.encoder.reset_all(std::iter::once(buffer)) };
                }
                unsafe { hal_device.destroy_fence(pending.fence) };
            }
            for mut lease in pending.leases.drain(..) {
                lease.release();
            }
        }
        for entry in state.cache.values() {
            let mut entry = lock_entry(entry);
            entry.owned = false;
            if let Some(mut lease) = entry.lease.take() {
                lease.release();
            }
        }
    }
}

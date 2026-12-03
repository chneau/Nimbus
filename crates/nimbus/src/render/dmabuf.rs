use std::os::fd::{FromRawFd, IntoRawFd, OwnedFd};

use anyhow::{Context, Result, bail};
use ash::vk;
use nimbus_media::video::DmaBufImage;
use wgpu::hal;

const DRM_MODIFIER_IMAGE: vk::Format = vk::Format::G8_B8R8_2PLANE_420_UNORM;

pub unsafe fn open_device(
    adapter: &wgpu::Adapter,
    features: wgpu::Features,
    limits: &wgpu::Limits,
) -> Result<Option<(wgpu::Device, wgpu::Queue)>> {
    let hal_adapter =
        unsafe { adapter.as_hal::<hal::api::Vulkan>() }.context("Vulkan adapter unavailable")?;
    let instance = hal_adapter.shared_instance().raw_instance().clone();
    let physical = hal_adapter.raw_physical_device();
    let offered = unsafe { instance.enumerate_device_extension_properties(physical) }
        .context("vkEnumerateDeviceExtensionProperties")?
        .iter()
        .any(|property| {
            property.extension_name_as_c_str() == Ok(ash::khr::external_semaphore_fd::NAME)
        });
    if !offered {
        return Ok(None);
    }
    let open = unsafe {
        hal_adapter.open_with_callback(
            features,
            limits,
            &wgpu::MemoryHints::default(),
            Some(Box::new(|args| {
                if !args
                    .extensions
                    .contains(&ash::khr::external_semaphore_fd::NAME)
                {
                    args.extensions.push(ash::khr::external_semaphore_fd::NAME);
                }
            })),
        )
    }
    .context("vkCreateDevice with external semaphore interop")?;
    let desc = wgpu::DeviceDescriptor {
        label: Some("nimbus"),
        required_features: features,
        required_limits: limits.clone(),
        ..Default::default()
    };
    let (device, queue) =
        unsafe { adapter.create_device_from_hal::<hal::api::Vulkan>(open, &desc) }
            .context("adopt interop Vulkan device")?;
    Ok(Some((device, queue)))
}

pub struct DmaBufImporter {
    device: ash::Device,
    memory_fd: ash::khr::external_memory_fd::Device,
    semaphore_fd: ash::khr::external_semaphore_fd::Device,
}

pub struct FrameSemaphores {
    device: ash::Device,
    acquire: vk::Semaphore,
    completion: vk::Semaphore,
}

impl FrameSemaphores {
    pub fn acquire(&self) -> vk::Semaphore {
        self.acquire
    }

    pub fn completion(&self) -> vk::Semaphore {
        self.completion
    }
}

impl Drop for FrameSemaphores {
    fn drop(&mut self) {
        unsafe {
            self.device.destroy_semaphore(self.acquire, None);
            self.device.destroy_semaphore(self.completion, None);
        }
    }
}

impl DmaBufImporter {
    pub fn new(device: &wgpu::Device) -> Result<Option<Self>> {
        if !device
            .features()
            .contains(wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF)
            || !device
                .features()
                .contains(wgpu::Features::TEXTURE_FORMAT_NV12)
        {
            return Ok(None);
        }
        let hal_device =
            unsafe { device.as_hal::<hal::api::Vulkan>() }.context("Vulkan device unavailable")?;
        let extensions = hal_device.enabled_device_extensions();
        let has = |required: &std::ffi::CStr| extensions.contains(&required);
        if !has(ash::khr::external_semaphore_fd::NAME)
            || !has(ash::khr::external_memory_fd::NAME)
            || !has(ash::ext::external_memory_dma_buf::NAME)
            || !has(ash::ext::image_drm_format_modifier::NAME)
        {
            return Ok(None);
        }
        let device_raw = hal_device.raw_device().clone();
        let instance = hal_device.shared_instance().raw_instance().clone();
        let physical = hal_device.raw_physical_device();
        let features = external_semaphore_features(&instance, physical);
        if !features.contains(vk::ExternalSemaphoreFeatureFlags::IMPORTABLE)
            || !features.contains(vk::ExternalSemaphoreFeatureFlags::EXPORTABLE)
        {
            return Ok(None);
        }
        let memory_fd = ash::khr::external_memory_fd::Device::new(&instance, &device_raw);
        let semaphore_fd = ash::khr::external_semaphore_fd::Device::new(&instance, &device_raw);
        Ok(Some(Self {
            device: device_raw,
            memory_fd,
            semaphore_fd,
        }))
    }

    pub fn frame_semaphores(&self) -> Result<FrameSemaphores> {
        let acquire = unsafe {
            self.device
                .create_semaphore(&vk::SemaphoreCreateInfo::default(), None)
                .context("vkCreateSemaphore(acquire)")?
        };
        let mut export = vk::ExportSemaphoreCreateInfo::default()
            .handle_types(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD);
        let create = vk::SemaphoreCreateInfo::default().push_next(&mut export);
        let completion = match unsafe { self.device.create_semaphore(&create, None) } {
            Ok(semaphore) => semaphore,
            Err(error) => {
                unsafe { self.device.destroy_semaphore(acquire, None) };
                return Err(anyhow::Error::from(error).context("vkCreateSemaphore(completion)"));
            }
        };
        Ok(FrameSemaphores {
            device: self.device.clone(),
            acquire,
            completion,
        })
    }

    pub fn import_texture(
        &self,
        hal_device: &hal::vulkan::Device,
        image: &DmaBufImage,
    ) -> Result<hal::vulkan::Texture> {
        let layouts: Vec<vk::SubresourceLayout> = image
            .planes()
            .iter()
            .map(|plane| vk::SubresourceLayout {
                offset: plane.offset,
                row_pitch: plane.stride,
                size: 0,
                array_pitch: 0,
                depth_pitch: 0,
            })
            .collect();
        let mut drm = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
            .drm_format_modifier(image.modifier)
            .plane_layouts(&layouts);
        let mut external = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let create = vk::ImageCreateInfo::default()
            .flags(vk::ImageCreateFlags::MUTABLE_FORMAT | vk::ImageCreateFlags::EXTENDED_USAGE)
            .image_type(vk::ImageType::TYPE_2D)
            .format(DRM_MODIFIER_IMAGE)
            .extent(vk::Extent3D {
                width: image.width,
                height: image.height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(vk::ImageUsageFlags::SAMPLED)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut external)
            .push_next(&mut drm);
        let raw_image = match unsafe { self.device.create_image(&create, None) } {
            Ok(image) => image,
            Err(error) => return Err(anyhow::Error::from(error).context("vkCreateImage(NV12)")),
        };
        let requirements = unsafe { self.device.get_image_memory_requirements(raw_image) };
        let fd = image.try_clone_fd().context("duplicate DMA-BUF fd")?;
        let raw_fd = fd.into_raw_fd();
        let mut fd_properties = vk::MemoryFdPropertiesKHR::default();
        if let Err(error) = unsafe {
            self.memory_fd.get_memory_fd_properties(
                vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
                raw_fd,
                &mut fd_properties,
            )
        } {
            drop(unsafe { OwnedFd::from_raw_fd(raw_fd) });
            unsafe { self.device.destroy_image(raw_image, None) };
            return Err(anyhow::Error::from(error).context("vkGetMemoryFdPropertiesKHR"));
        }
        let type_bits = requirements.memory_type_bits & fd_properties.memory_type_bits;
        let Some(memory_type_index) = (0..32).find(|index| type_bits & (1u32 << index) != 0) else {
            drop(unsafe { OwnedFd::from_raw_fd(raw_fd) });
            unsafe { self.device.destroy_image(raw_image, None) };
            bail!("DMA-BUF memory has no compatible Vulkan memory type");
        };
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(raw_image);
        let mut import = vk::ImportMemoryFdInfoKHR::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
            .fd(raw_fd);
        let allocate = vk::MemoryAllocateInfo::default()
            .allocation_size(requirements.size)
            .memory_type_index(memory_type_index)
            .push_next(&mut import)
            .push_next(&mut dedicated);
        let memory = match unsafe { self.device.allocate_memory(&allocate, None) } {
            Ok(memory) => memory,
            Err(error) => {
                drop(unsafe { OwnedFd::from_raw_fd(raw_fd) });
                unsafe { self.device.destroy_image(raw_image, None) };
                return Err(anyhow::Error::from(error).context("vkAllocateMemory(DMA-BUF)"));
            }
        };
        if let Err(error) = unsafe { self.device.bind_image_memory(raw_image, memory, 0) } {
            unsafe {
                self.device.free_memory(memory, None);
                self.device.destroy_image(raw_image, None);
            }
            return Err(anyhow::Error::from(error).context("vkBindImageMemory(DMA-BUF)"));
        }
        let desc = hal::TextureDescriptor {
            label: Some("NV12 DMA-BUF"),
            size: wgpu::Extent3d {
                width: image.width,
                height: image.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::NV12,
            usage: wgpu::TextureUses::RESOURCE,
            memory_flags: hal::MemoryFlags::empty(),
            view_formats: Vec::new(),
        };
        Ok(unsafe {
            hal_device.texture_from_raw(
                raw_image,
                &desc,
                None,
                hal::vulkan::TextureMemory::Dedicated(memory),
            )
        })
    }

    pub fn import_acquire(&self, semaphores: &FrameSemaphores, fence: OwnedFd) -> Result<()> {
        let raw_fd = fence.into_raw_fd();
        let info = vk::ImportSemaphoreFdInfoKHR::default()
            .semaphore(semaphores.acquire())
            .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD)
            .flags(vk::SemaphoreImportFlags::TEMPORARY)
            .fd(raw_fd);
        match unsafe { self.semaphore_fd.import_semaphore_fd(&info) } {
            Ok(()) => Ok(()),
            Err(error) => {
                drop(unsafe { OwnedFd::from_raw_fd(raw_fd) });
                Err(anyhow::Error::from(error).context("vkImportSemaphoreFdKHR"))
            }
        }
    }

    pub fn stage_acquire(&self, queue: &wgpu::Queue, semaphores: &FrameSemaphores) -> Result<()> {
        let hal_queue =
            unsafe { queue.as_hal::<hal::api::Vulkan>() }.context("Vulkan queue unavailable")?;
        hal_queue.add_wait_semaphore(
            semaphores.acquire(),
            None,
            vk::PipelineStageFlags::ALL_COMMANDS,
        );
        Ok(())
    }

    pub fn stage_completion(
        &self,
        queue: &wgpu::Queue,
        semaphores: &FrameSemaphores,
    ) -> Result<()> {
        let hal_queue =
            unsafe { queue.as_hal::<hal::api::Vulkan>() }.context("Vulkan queue unavailable")?;
        hal_queue.add_signal_semaphore(semaphores.completion(), None);
        Ok(())
    }

    pub fn export_completion(&self, semaphores: &FrameSemaphores) -> Result<Option<OwnedFd>> {
        let info = vk::SemaphoreGetFdInfoKHR::default()
            .semaphore(semaphores.completion())
            .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD);
        let raw_fd =
            unsafe { self.semaphore_fd.get_semaphore_fd(&info) }.context("vkGetSemaphoreFdKHR")?;
        if raw_fd < 0 {
            return Ok(None);
        }
        Ok(Some(unsafe { OwnedFd::from_raw_fd(raw_fd) }))
    }
}

impl Drop for DmaBufImporter {
    fn drop(&mut self) {
        unsafe {
            let _ = self.device.device_wait_idle();
        }
    }
}

fn external_semaphore_features(
    instance: &ash::Instance,
    physical: vk::PhysicalDevice,
) -> vk::ExternalSemaphoreFeatureFlags {
    let mut properties = vk::ExternalSemaphoreProperties::default();
    let info = vk::PhysicalDeviceExternalSemaphoreInfo::default()
        .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD);
    unsafe {
        instance.get_physical_device_external_semaphore_properties(physical, &info, &mut properties)
    };
    properties.external_semaphore_features
}

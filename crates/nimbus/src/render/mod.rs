use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use nimbus_media::video::{CpuImage, FrameImage, Matrix, PixelLayout, VideoFrame};
#[cfg(target_os = "linux")]
use nimbus_media::video::{DmaBufImage, DmaBufPlaneFormat};

use crate::settings::{PresentPref, Upscaling};

#[repr(C)]
#[derive(Clone, Copy, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
struct VideoParams {
    texel: [f32; 2],
    sharpness: f32,
    layout: u32,
    full_range: u32,
    matrix: u32,
    _pad: [u32; 2],
}

#[repr(C)]
#[derive(Clone, Copy, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
struct FsrParams {
    src: [f32; 2],
    dst: [f32; 2],
    sharpness: f32,
    _pad: [f32; 3],
}

#[derive(Clone, Copy)]
struct FsrPlan {
    src: (u32, u32),
    dst: (u32, u32),
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

struct FsrTargets {
    src_width: u32,
    src_height: u32,
    dst_width: u32,
    dst_height: u32,
    _rgb: wgpu::Texture,
    rgb_view: wgpu::TextureView,
    _fsr: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    blit_bind_group: wgpu::BindGroup,
}

struct VideoTextures {
    width: u32,
    height: u32,
    layout: PixelLayout,
    zero_copy: bool,
    planes: Vec<wgpu::Texture>,
    bind_group: wgpu::BindGroup,
}

pub struct Renderer {
    device: wgpu::Device,
    queue: wgpu::Queue,
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    present_modes: Vec<wgpu::PresentMode>,
    pub adapter_name: String,

    pipeline: wgpu::RenderPipeline,
    rgb_pipeline: wgpu::RenderPipeline,
    blit_pipeline: wgpu::RenderPipeline,
    fsr_pipeline: wgpu::ComputePipeline,
    bind_layout: wgpu::BindGroupLayout,
    blit_bind_layout: wgpu::BindGroupLayout,
    fsr_bind_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    params: wgpu::Buffer,
    fsr_params: wgpu::Buffer,
    dummy: wgpu::Texture,
    video: Option<VideoTextures>,
    video_params: VideoParams,
    fsr: Option<FsrTargets>,
    upscaling: Upscaling,

    egui: egui_wgpu::Renderer,
    screenshot: Option<std::path::PathBuf>,
    last_slow_upload: Option<Instant>,
    #[cfg(target_os = "macos")]
    metal_cache: Option<nimbus_media::video::videotoolbox::MetalTextureCache>,
    #[cfg(target_os = "macos")]
    pool: nimbus_media::video::BufferPool,
}

pub struct FrameInfo {
    pub surface_wait_ms: f32,
    pub submitted_at: Instant,
    pub presented_at: Instant,
}

fn frame_latency(pref: PresentPref) -> u32 {
    match pref {
        PresentPref::VSync => 2,
        _ => 1,
    }
}

fn pick_present_mode(pref: PresentPref, available: &[wgpu::PresentMode]) -> wgpu::PresentMode {
    use wgpu::PresentMode as P;
    let wanted: &[P] = match pref {
        PresentPref::LowLatency => &[P::Mailbox, P::Fifo],
        PresentPref::VSync => &[P::Fifo],
        PresentPref::Immediate => &[P::Immediate, P::Mailbox, P::Fifo],
    };
    wanted
        .iter()
        .copied()
        .find(|m| available.contains(m))
        .unwrap_or(P::Fifo)
}

impl Renderer {
    pub fn new(
        instance: &wgpu::Instance,
        surface: wgpu::Surface<'static>,
        width: u32,
        height: u32,
        present: PresentPref,
        zero_copy: bool,
    ) -> Result<Self> {
        #[cfg(not(target_os = "linux"))]
        let _ = zero_copy;
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            force_fallback_adapter: false,
            compatible_surface: Some(&surface),
            apply_limit_buckets: false,
        }))
        .context("no compatible GPU adapter")?;
        let info = adapter.get_info();
        tracing::info!(name = %info.name, backend = ?info.backend, "GPU adapter");
        let dma_feature = wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF;
        let adapter_dma = adapter.features().contains(dma_feature);
        let required_features = if adapter_dma {
            dma_feature
        } else {
            wgpu::Features::empty()
        };

        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("nimbus"),
            required_features,
            required_limits: wgpu::Limits::downlevel_defaults().using_resolution(adapter.limits()),
            ..Default::default()
        }))
        .context("request_device")?;
        #[cfg(target_os = "linux")]
        {
            let device_dma = device.features().contains(dma_feature);
            let capable = adapter_dma && info.backend == wgpu::Backend::Vulkan && device_dma;
            let enabled = zero_copy && capable;
            nimbus_media::video::set_dmabuf_capable(capable);
            nimbus_media::video::set_dmabuf_supported(enabled);
            tracing::info!(
                dmabuf = enabled,
                adapter_dma,
                device_dma,
                backend = ?info.backend,
                "video interop"
            );
            if !enabled {
                let reason = if !zero_copy {
                    "zero-copy disabled in settings"
                } else if info.backend != wgpu::Backend::Vulkan {
                    "wgpu backend is not Vulkan"
                } else if !adapter_dma {
                    "adapter lacks VULKAN_EXTERNAL_MEMORY_DMA_BUF"
                } else if !device_dma {
                    "device lacks VULKAN_EXTERNAL_MEMORY_DMA_BUF"
                } else {
                    "DMA-BUF unavailable"
                };
                tracing::warn!(reason, "video interop disabled");
            }
        }

        let caps = surface.get_capabilities(&adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| !f.is_srgb())
            .unwrap_or(caps.formats[0]);
        let present_modes = caps.present_modes.clone();
        let present_mode = pick_present_mode(present, &present_modes);
        tracing::info!(?format, ?present_mode, available = ?present_modes, "surface");
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | (caps.usages & wgpu::TextureUsages::COPY_SRC),
            format,
            width: width.max(1),
            height: height.max(1),
            present_mode,
            desired_maximum_frame_latency: frame_latency(present),
            alpha_mode: caps.alpha_modes[0],
            view_formats: vec![],
            color_space: wgpu::SurfaceColorSpace::Auto,
        };
        surface.configure(&device, &config);

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("video"),
            source: wgpu::ShaderSource::Wgsl(include_str!("video.wgsl").into()),
        });
        let tex_entry = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let bind_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("video"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                tex_entry(2),
                tex_entry(3),
                tex_entry(4),
            ],
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("video"),
            bind_group_layouts: &[Some(&bind_layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("video"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        let rgb_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("video rgb"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_yuv"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        let fsr_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("fsr"),
            source: wgpu::ShaderSource::Wgsl(include_str!("fsr.wgsl").into()),
        });
        let fsr_bind_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("fsr"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::StorageTexture {
                        access: wgpu::StorageTextureAccess::WriteOnly,
                        format: wgpu::TextureFormat::Rgba8Unorm,
                        view_dimension: wgpu::TextureViewDimension::D2,
                    },
                    count: None,
                },
            ],
        });
        let fsr_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("fsr"),
            bind_group_layouts: &[Some(&fsr_bind_layout)],
            immediate_size: 0,
        });
        let fsr_pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("fsr"),
            layout: Some(&fsr_layout),
            module: &fsr_shader,
            entry_point: Some("main"),
            compilation_options: Default::default(),
            cache: None,
        });

        let blit_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("fsr blit"),
            source: wgpu::ShaderSource::Wgsl(include_str!("blit.wgsl").into()),
        });
        let blit_bind_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("fsr blit"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
            ],
        });
        let blit_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("fsr blit"),
            bind_group_layouts: &[Some(&blit_bind_layout)],
            immediate_size: 0,
        });
        let blit_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("fsr blit"),
            layout: Some(&blit_layout),
            vertex: wgpu::VertexState {
                module: &blit_shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &blit_shader,
                entry_point: Some("fs_blit"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("video"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let params = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("video params"),
            size: std::mem::size_of::<VideoParams>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let fsr_params = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fsr params"),
            size: std::mem::size_of::<FsrParams>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let dummy = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("dummy"),
            size: wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });

        let egui = egui_wgpu::Renderer::new(
            &device,
            format,
            egui_wgpu::RendererOptions {
                msaa_samples: 1,
                depth_stencil_format: None,
                dithering: false,
                predictable_texture_filtering: false,
            },
        );

        #[cfg(target_os = "macos")]
        let metal_cache = unsafe { device.as_hal::<wgpu::hal::api::Metal>() }.and_then(|hal| {
            nimbus_media::video::videotoolbox::MetalTextureCache::new(hal.raw_device())
        });

        Ok(Self {
            device,
            queue,
            surface,
            config,
            present_modes,
            adapter_name: format!("{} ({:?})", info.name, info.backend),
            pipeline,
            rgb_pipeline,
            blit_pipeline,
            fsr_pipeline,
            bind_layout,
            blit_bind_layout,
            fsr_bind_layout,
            sampler,
            params,
            fsr_params,
            dummy,
            video: None,
            video_params: VideoParams {
                texel: [0.0; 2],
                sharpness: 0.0,
                layout: 0,
                full_range: 0,
                matrix: 1,
                _pad: [0; 2],
            },
            fsr: None,
            upscaling: Upscaling::Off,
            #[cfg(target_os = "macos")]
            metal_cache,
            #[cfg(target_os = "macos")]
            pool: Default::default(),
            egui,
            screenshot: None,
            last_slow_upload: None,
        })
    }

    pub fn request_screenshot(&mut self, path: std::path::PathBuf) {
        self.screenshot = Some(path);
    }

    fn capture(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        texture: &wgpu::Texture,
    ) -> (wgpu::Buffer, u32) {
        let (w, h) = (self.config.width, self.config.height);
        let bpr = (w * 4).div_ceil(256) * 256;
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("screenshot"),
            size: (bpr * h) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(bpr),
                    rows_per_image: Some(h),
                },
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        (buffer, bpr)
    }

    fn save_capture(&self, buffer: wgpu::Buffer, bpr: u32, path: &std::path::Path) {
        let (w, h) = (self.config.width, self.config.height);
        let slice = buffer.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        let _ = self.device.poll(wgpu::PollType::wait_indefinitely());
        if !matches!(rx.recv(), Ok(Ok(()))) {
            tracing::warn!("screenshot map failed");
            return;
        }
        let Ok(data) = slice.get_mapped_range() else {
            tracing::warn!("screenshot: mapped range unavailable");
            return;
        };
        let bgra = matches!(
            self.config.format,
            wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb
        );
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for row in 0..h {
            let line = &data[(row * bpr) as usize..(row * bpr + w * 4) as usize];
            for px in line.as_chunks::<4>().0 {
                if bgra {
                    rgba.extend_from_slice(&[px[2], px[1], px[0], 255]);
                } else {
                    rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
                }
            }
        }
        drop(data);
        buffer.unmap();
        match image::save_buffer(path, &rgba, w, h, image::ExtendedColorType::Rgba8) {
            Ok(()) => tracing::info!("screenshot saved"),
            Err(e) => tracing::warn!("screenshot failed: {e}"),
        }
    }

    pub fn present_mode(&self) -> wgpu::PresentMode {
        self.config.present_mode
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        if self.config.width == width && self.config.height == height {
            return;
        }
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&self.device, &self.config);
    }

    pub fn set_present(&mut self, pref: PresentPref) {
        let mode = pick_present_mode(pref, &self.present_modes);
        let latency = frame_latency(pref);
        if mode != self.config.present_mode || latency != self.config.desired_maximum_frame_latency
        {
            self.config.present_mode = mode;
            self.config.desired_maximum_frame_latency = latency;
            self.surface.configure(&self.device, &self.config);
        }
    }

    pub fn size(&self) -> (u32, u32) {
        (self.config.width, self.config.height)
    }

    pub fn clear_video(&mut self) {
        self.video = None;
        self.fsr = None;
    }

    pub fn has_video(&self) -> bool {
        self.video.is_some()
    }

    fn bind_group(&self, planes: &[wgpu::Texture]) -> wgpu::BindGroup {
        let view = |t: &wgpu::Texture| t.create_view(&wgpu::TextureViewDescriptor::default());
        let y = view(&planes[0]);
        let u = view(&planes[1]);
        let v = planes.get(2).map(view).unwrap_or_else(|| view(&self.dummy));
        self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("video"),
            layout: &self.bind_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.params.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&y),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::TextureView(&u),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::TextureView(&v),
                },
            ],
        })
    }

    #[cfg(target_os = "linux")]
    fn dmabuf_texture_format(format: DmaBufPlaneFormat) -> wgpu::TextureFormat {
        match format {
            DmaBufPlaneFormat::R8 => wgpu::TextureFormat::R8Unorm,
            DmaBufPlaneFormat::Rg8 => wgpu::TextureFormat::Rg8Unorm,
        }
    }

    #[cfg(target_os = "linux")]
    fn upload_dmabuf(&mut self, img: &DmaBufImage) -> bool {
        let Some(hal_device) = (unsafe { self.device.as_hal::<wgpu::hal::api::Vulkan>() }) else {
            return false;
        };
        let mut textures = Vec::with_capacity(img.plane_count());
        for (i, plane) in img.planes().enumerate() {
            let format = Self::dmabuf_texture_format(plane.format);
            let size = wgpu::Extent3d {
                width: plane.width,
                height: plane.height,
                depth_or_array_layers: 1,
            };
            let hal_desc = wgpu::hal::TextureDescriptor {
                label: Some("dmabuf plane"),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::wgt::TextureUses::RESOURCE,
                memory_flags: wgpu::hal::MemoryFlags::empty(),
                view_formats: Vec::new(),
            };
            let fd = match plane.fd.try_clone() {
                Ok(fd) => fd,
                Err(e) => {
                    tracing::warn!("dmabuf fd clone failed: {e}");
                    return false;
                }
            };
            let hal_texture = match unsafe {
                hal_device.texture_from_dmabuf_fd(
                    fd,
                    &hal_desc,
                    plane.modifier,
                    plane.stride,
                    plane.offset,
                )
            } {
                Ok(t) => t,
                Err(e) => {
                    tracing::warn!(
                        plane = i,
                        format = ?format,
                        modifier = format!("0x{:x}", plane.modifier),
                        stride = plane.stride,
                        offset = plane.offset,
                        "dmabuf texture import failed: {e}"
                    );
                    return false;
                }
            };
            let desc = wgpu::TextureDescriptor {
                label: Some("dmabuf plane"),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            };
            let texture = unsafe {
                self.device
                    .create_texture_from_hal::<wgpu::hal::api::Vulkan>(
                        hal_texture,
                        &desc,
                        wgpu::wgt::TextureUses::RESOURCE,
                    )
            };
            textures.push(texture);
        }
        let bind_group = self.bind_group(&textures);
        let Some(first) = img.planes().next() else {
            return false;
        };
        self.video = Some(VideoTextures {
            width: first.width,
            height: first.height,
            layout: img.layout,
            zero_copy: true,
            planes: textures,
            bind_group,
        });
        true
    }

    fn ensure_cpu_textures(&mut self, img: &CpuImage, width: u32, height: u32) {
        if let Some(v) = &self.video
            && !v.zero_copy
            && v.width == width
            && v.height == height
            && v.layout == img.layout
        {
            return;
        }
        let make = |w: u32, h: u32, format: wgpu::TextureFormat, label: &str| {
            self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            })
        };
        let p = img.planes();
        let planes: Vec<wgpu::Texture> = match img.layout {
            PixelLayout::Nv12 => vec![
                make(p[0].width, p[0].height, wgpu::TextureFormat::R8Unorm, "Y"),
                make(p[1].width, p[1].height, wgpu::TextureFormat::Rg8Unorm, "UV"),
            ],
            PixelLayout::Yuv420p => vec![
                make(p[0].width, p[0].height, wgpu::TextureFormat::R8Unorm, "Y"),
                make(p[1].width, p[1].height, wgpu::TextureFormat::R8Unorm, "U"),
                make(p[2].width, p[2].height, wgpu::TextureFormat::R8Unorm, "V"),
            ],
        };
        let bind_group = self.bind_group(&planes);
        tracing::info!(width, height, layout = ?img.layout, "video upload textures (re)created");
        self.video = Some(VideoTextures {
            width,
            height,
            layout: img.layout,
            zero_copy: false,
            planes,
            bind_group,
        });
    }

    fn upload_cpu(&mut self, img: &CpuImage, width: u32, height: u32) {
        self.ensure_cpu_textures(img, width, height);
        let Some(v) = &self.video else { return };
        for (i, tex) in v.planes.iter().enumerate() {
            let p = img.planes()[i];
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: tex,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                img.plane(i),
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(p.stride as u32),
                    rows_per_image: Some(p.height),
                },
                wgpu::Extent3d {
                    width: p.width,
                    height: p.height,
                    depth_or_array_layers: 1,
                },
            );
        }
    }

    #[cfg(target_os = "macos")]
    fn upload_zero_copy(&mut self, pb: &nimbus_media::video::PixelBuffer) -> bool {
        use wgpu::hal;
        let Some(cache) = &self.metal_cache else {
            return false;
        };
        let Some(planes) = cache.planes(pb) else {
            return false;
        };
        let formats = [wgpu::TextureFormat::R8Unorm, wgpu::TextureFormat::Rg8Unorm];
        let textures: Vec<wgpu::Texture> = planes
            .into_iter()
            .zip(formats)
            .map(|(plane, format)| {
                let size = wgpu::Extent3d {
                    width: plane.width,
                    height: plane.height,
                    depth_or_array_layers: 1,
                };
                let raw = plane.texture.clone();
                unsafe {
                    let hal_texture = hal::metal::Device::texture_from_raw(
                        raw,
                        format,
                        objc2_metal::MTLTextureType::Type2D,
                        1,
                        1,
                        hal::CopyExtent {
                            width: plane.width,
                            height: plane.height,
                            depth: 1,
                        },
                        Some(Box::new(move || drop(plane))),
                    );
                    self.device.create_texture_from_hal::<hal::api::Metal>(
                        hal_texture,
                        &wgpu::TextureDescriptor {
                            label: Some("video plane (IOSurface)"),
                            size,
                            mip_level_count: 1,
                            sample_count: 1,
                            dimension: wgpu::TextureDimension::D2,
                            format,
                            usage: wgpu::TextureUsages::TEXTURE_BINDING,
                            view_formats: &[],
                        },
                        wgpu::TextureUses::RESOURCE,
                    )
                }
            })
            .collect();
        let first = self.video.as_ref().is_none_or(|v| !v.zero_copy);
        let bind_group = self.bind_group(&textures);
        if first {
            tracing::info!(
                width = pb.width(),
                height = pb.height(),
                "zero-copy video (VideoToolbox → Metal)"
            );
        }
        self.video = Some(VideoTextures {
            width: pb.width(),
            height: pb.height(),
            layout: PixelLayout::Nv12,
            zero_copy: true,
            planes: textures,
            bind_group,
        });
        true
    }

    pub fn upload(&mut self, frame: &VideoFrame, sharpness: f32) {
        let started = Instant::now();
        let stage = match &frame.image {
            FrameImage::Cpu(_) => "upload",
            #[cfg(target_os = "linux")]
            FrameImage::DmaBuf(_) => "dmabuf import",
            #[cfg(target_os = "macos")]
            FrameImage::PixelBuffer(_) => "zero-copy upload",
        };
        match &frame.image {
            FrameImage::Cpu(img) => self.upload_cpu(img, frame.width, frame.height),
            #[cfg(target_os = "linux")]
            FrameImage::DmaBuf(img) => {
                if !self.upload_dmabuf(img) {
                    nimbus_media::video::set_dmabuf_supported(false);
                    tracing::warn!("dmabuf import failed; falling back to CPU frames");
                }
            }
            #[cfg(target_os = "macos")]
            FrameImage::PixelBuffer(pb) => {
                if !self.upload_zero_copy(pb) {
                    if self.metal_cache.is_some() {
                        tracing::warn!("zero-copy upload failed, copying instead");
                    }
                    let img = pb.copy_to_cpu(&self.pool);
                    self.upload_cpu(&img, frame.width, frame.height);
                }
            }
        }
        let elapsed_ms = started.elapsed().as_secs_f32() * 1000.0;
        if elapsed_ms >= 25.0
            && self
                .last_slow_upload
                .is_none_or(|t| started.duration_since(t) >= Duration::from_secs(1))
        {
            tracing::warn!(
                stage,
                ms = elapsed_ms,
                width = frame.width,
                height = frame.height,
                zero_copy = frame.is_zero_copy(),
                "video consumer stage slow"
            );
            self.last_slow_upload = Some(started);
        }
        let params = VideoParams {
            texel: [1.0 / frame.width as f32, 1.0 / frame.height as f32],
            sharpness,
            layout: match frame.layout() {
                PixelLayout::Nv12 => 0,
                PixelLayout::Yuv420p => 1,
            },
            full_range: frame.full_range as u32,
            matrix: match frame.matrix {
                Matrix::Bt601 => 0,
                Matrix::Bt709 => 1,
            },
            _pad: [0; 2],
        };
        if params != self.video_params {
            self.video_params = params;
            self.queue
                .write_buffer(&self.params, 0, bytemuck::bytes_of(&self.video_params));
        }
    }

    pub fn set_sharpness(&mut self, sharpness: f32) {
        if self.video_params.sharpness != sharpness {
            self.video_params.sharpness = sharpness;
            self.queue
                .write_buffer(&self.params, 0, bytemuck::bytes_of(&self.video_params));
        }
    }

    pub fn set_upscaling(&mut self, upscaling: Upscaling) {
        if upscaling != Upscaling::Fsr {
            self.fsr = None;
        }
        self.upscaling = upscaling;
    }

    fn ensure_fsr(
        &mut self,
        src_width: u32,
        src_height: u32,
        dst_width: u32,
        dst_height: u32,
    ) -> bool {
        if let Some(f) = &self.fsr
            && f.src_width == src_width
            && f.src_height == src_height
            && f.dst_width == dst_width
            && f.dst_height == dst_height
        {
            return true;
        }

        let make = |label: &str, width: u32, height: u32, usage: wgpu::TextureUsages| {
            self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage,
                view_formats: &[],
            })
        };
        let rgb = make(
            "fsr source rgb",
            src_width,
            src_height,
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        );
        let rgb_view = rgb.create_view(&wgpu::TextureViewDescriptor::default());
        let fsr = make(
            "fsr output",
            dst_width,
            dst_height,
            wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING,
        );
        let fsr_view = fsr.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("fsr"),
            layout: &self.fsr_bind_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.fsr_params.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&rgb_view),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::TextureView(&fsr_view),
                },
            ],
        });
        let blit_bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("fsr blit"),
            layout: &self.blit_bind_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&fsr_view),
                },
            ],
        });
        tracing::info!(
            src_width,
            src_height,
            dst_width,
            dst_height,
            "FSR targets (re)created"
        );
        self.fsr = Some(FsrTargets {
            src_width,
            src_height,
            dst_width,
            dst_height,
            _rgb: rgb,
            rgb_view,
            _fsr: fsr,
            bind_group,
            blit_bind_group,
        });
        true
    }

    fn write_fsr_params(&self, src: (u32, u32), dst: (u32, u32), sharpness: f32) {
        let params = FsrParams {
            src: [src.0 as f32, src.1 as f32],
            dst: [dst.0 as f32, dst.1 as f32],
            sharpness: sharpness.clamp(0.0, 1.0),
            _pad: [0.0; 3],
        };
        self.queue
            .write_buffer(&self.fsr_params, 0, bytemuck::bytes_of(&params));
    }

    pub fn render(
        &mut self,
        draw_video: bool,
        egui_ctx: &egui::Context,
        mut output: egui::FullOutput,
        pixels_per_point: f32,
    ) -> Option<FrameInfo> {
        let mut textures = std::mem::take(&mut output.textures_delta);
        for (id, deltas) in textures.set.drain() {
            for delta in &deltas {
                self.egui
                    .update_texture(&self.device, &self.queue, id, delta);
            }
        }
        let result = self.render_inner(draw_video, egui_ctx, output, pixels_per_point);
        for id in textures.free.drain() {
            self.egui.free_texture(&id);
        }
        result
    }

    fn render_inner(
        &mut self,
        draw_video: bool,
        egui_ctx: &egui::Context,
        output: egui::FullOutput,
        pixels_per_point: f32,
    ) -> Option<FrameInfo> {
        let surface_start = Instant::now();
        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(t) => Some(t),
            wgpu::CurrentSurfaceTexture::Suboptimal(t) => {
                self.surface.configure(&self.device, &self.config);
                Some(t)
            }
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                tracing::debug!("surface outdated/lost, reconfiguring");
                self.surface.configure(&self.device, &self.config);
                None
            }
            wgpu::CurrentSurfaceTexture::Occluded => {
                tracing::trace!("surface occluded");
                None
            }
            other => {
                tracing::debug!(
                    timeout = matches!(other, wgpu::CurrentSurfaceTexture::Timeout),
                    "no surface texture"
                );
                None
            }
        };
        let surface_wait_ms = surface_start.elapsed().as_secs_f32() * 1000.0;
        let offscreen = match (&frame, &self.screenshot) {
            (None, Some(_)) => Some(self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("offscreen"),
                size: wgpu::Extent3d {
                    width: self.config.width,
                    height: self.config.height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: self.config.format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            })),
            (None, None) => return None,
            _ => None,
        };
        let target: &wgpu::Texture = match (&frame, &offscreen) {
            (Some(f), _) => &f.texture,
            (None, Some(t)) => t,
            (None, None) => unreachable!(),
        };
        let view = target.create_view(&wgpu::TextureViewDescriptor::default());

        let fsr_plan = if draw_video && self.upscaling == Upscaling::Fsr {
            self.video.as_ref().and_then(|v| {
                let (sw, sh) = (self.config.width as f32, self.config.height as f32);
                let scale = (sw / v.width as f32).min(sh / v.height as f32);
                let (w, h) = (v.width as f32 * scale, v.height as f32 * scale);
                let dst_width = w.round().max(1.0) as u32;
                let dst_height = h.round().max(1.0) as u32;
                if dst_width <= v.width || dst_height <= v.height {
                    return None;
                }
                let (x, y) = ((sw - w) / 2.0, (sh - h) / 2.0);
                Some(FsrPlan {
                    src: (v.width, v.height),
                    dst: (dst_width, dst_height),
                    x: x.floor(),
                    y: y.floor(),
                    w: w.round(),
                    h: h.round(),
                })
            })
        } else {
            None
        };
        if let Some(plan) = fsr_plan {
            self.ensure_fsr(plan.src.0, plan.src.1, plan.dst.0, plan.dst.1);
            self.write_fsr_params(plan.src, plan.dst, self.video_params.sharpness);
        }

        let primitives = egui_ctx.tessellate(output.shapes, pixels_per_point);
        let screen = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [self.config.width, self.config.height],
            pixels_per_point,
        };
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("frame"),
            });
        let extra = self.egui.update_buffers(
            &self.device,
            &self.queue,
            &mut encoder,
            &primitives,
            &screen,
        );

        if let Some(plan) = fsr_plan {
            let Some(f) = &self.fsr else {
                unreachable!("FSR targets were just created");
            };
            let Some(v) = &self.video else {
                unreachable!("FSR plan requires video");
            };
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("fsr yuv to rgb"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &f.rgb_view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                pass.set_pipeline(&self.rgb_pipeline);
                pass.set_bind_group(0, &v.bind_group, &[]);
                pass.set_viewport(0.0, 0.0, plan.src.0 as f32, plan.src.1 as f32, 0.0, 1.0);
                pass.draw(0..3, 0..1);
            }
            {
                let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                    label: Some("fsr easu + rcas"),
                    timestamp_writes: None,
                });
                pass.set_pipeline(&self.fsr_pipeline);
                pass.set_bind_group(0, &f.bind_group, &[]);
                pass.dispatch_workgroups(plan.dst.0.div_ceil(8), plan.dst.1.div_ceil(8), 1);
            }
        }

        {
            let mut pass = encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("main"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                })
                .forget_lifetime();

            if draw_video && let Some(v) = &self.video {
                let (sw, sh) = (self.config.width as f32, self.config.height as f32);
                let mut drew_fsr = false;
                if let Some(plan) = fsr_plan
                    && let Some(f) = &self.fsr
                {
                    pass.set_viewport(plan.x, plan.y, plan.w, plan.h, 0.0, 1.0);
                    pass.set_pipeline(&self.blit_pipeline);
                    pass.set_bind_group(0, &f.blit_bind_group, &[]);
                    pass.draw(0..3, 0..1);
                    drew_fsr = true;
                }
                if !drew_fsr {
                    let scale = (sw / v.width as f32).min(sh / v.height as f32);
                    let (w, h) = (v.width as f32 * scale, v.height as f32 * scale);
                    let (x, y) = ((sw - w) / 2.0, (sh - h) / 2.0);
                    pass.set_viewport(x.floor(), y.floor(), w.round(), h.round(), 0.0, 1.0);
                    pass.set_pipeline(&self.pipeline);
                    pass.set_bind_group(0, &v.bind_group, &[]);
                    pass.draw(0..3, 0..1);
                }
                pass.set_viewport(0.0, 0.0, sw, sh, 0.0, 1.0);
            }

            self.egui.render(&mut pass, &primitives, &screen);
        }

        let shot = self
            .screenshot
            .take()
            .map(|p| (self.capture(&mut encoder, target), p));
        self.queue
            .submit(extra.into_iter().chain([encoder.finish()]));
        let submitted_at = Instant::now();
        let presented = frame.is_some();
        if let Some(frame) = frame {
            self.queue.present(frame);
        }
        let presented_at = Instant::now();
        if let Some(((buf, bpr), path)) = shot {
            self.save_capture(buf, bpr, &path);
        }
        if !presented {
            return None;
        }

        Some(FrameInfo {
            surface_wait_ms,
            submitted_at,
            presented_at,
        })
    }
}

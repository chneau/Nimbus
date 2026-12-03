use std::ffi::CStr;
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};

use ffmpeg_sys_next as ff;

use super::{
    BufferPool, CpuImage, DmaBufImage, DmaBufPlane, FrameImage, Matrix, PixelLayout, Plane,
    VideoFrame, export_sync_file,
};
use crate::MediaError;

const DRM_FORMAT_NV12: u32 = 0x3231_564e;
const DRM_FORMAT_R8: u32 = 0x2020_3852;
const DRM_FORMAT_GR88: u32 = 0x3838_5247;
const DRM_FORMAT_RG88: u32 = 0x3838_4752;
const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

static NEXT_DECODER_ID: AtomicU64 = AtomicU64::new(1);

struct Nv12Layout {
    object_index: usize,
    modifier: u64,
    planes: [DmaBufPlane; 2],
}

fn nv12_layout(
    desc: &ff::AVDRMFrameDescriptor,
    width: u32,
    height: u32,
) -> Result<Nv12Layout, String> {
    if desc.nb_layers < 1 || desc.nb_layers as usize > desc.layers.len() {
        return Err(format!(
            "DRM NV12 frame has invalid layer count {}",
            desc.nb_layers
        ));
    }
    if desc.nb_objects < 1 || desc.nb_objects as usize > desc.objects.len() {
        return Err(format!(
            "DRM frame has invalid object count {}",
            desc.nb_objects
        ));
    }
    if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(format!("NV12 frame {width}x{height} has an odd dimension"));
    }
    let (luma, chroma) = match desc.nb_layers as usize {
        1 => {
            let layer = &desc.layers[0];
            if layer.format != DRM_FORMAT_NV12 {
                return Err(format!("DRM layer format 0x{:x} is not NV12", layer.format));
            }
            if layer.nb_planes != 2 {
                return Err(format!(
                    "DRM NV12 layer has {} planes, expected 2",
                    layer.nb_planes
                ));
            }
            (&layer.planes[0], &layer.planes[1])
        }
        2 => {
            let luma = &desc.layers[0];
            let chroma = &desc.layers[1];
            if luma.format != DRM_FORMAT_R8
                || (chroma.format != DRM_FORMAT_GR88 && chroma.format != DRM_FORMAT_RG88)
            {
                return Err(format!(
                    "DRM NV12 layers are 0x{:x}/0x{:x}, expected R8/GR88",
                    luma.format, chroma.format
                ));
            }
            if luma.nb_planes != 1 || chroma.nb_planes != 1 {
                return Err("DRM separate NV12 layers must each have one plane".into());
            }
            (&luma.planes[0], &chroma.planes[0])
        }
        layers => {
            return Err(format!(
                "DRM NV12 frame has {layers} layers, expected 1 or 2"
            ));
        }
    };
    if luma.object_index != chroma.object_index {
        return Err("DRM NV12 planes live in separate memory objects".into());
    }
    if luma.object_index < 0 || luma.object_index >= desc.nb_objects {
        return Err("DRM plane object index is invalid".into());
    }
    let object_index = luma.object_index as usize;
    let object = &desc.objects[object_index];
    if object.format_modifier == DRM_FORMAT_MOD_INVALID {
        return Err("DRM plane modifier is invalid".into());
    }
    for plane in [luma, chroma] {
        if plane.offset < 0 || plane.pitch <= 0 {
            return Err("DRM plane offset/pitch is invalid".into());
        }
    }
    let chroma_width = width.div_ceil(2);
    let chroma_height = height.div_ceil(2);
    let luma_stride = luma.pitch as u64;
    let chroma_stride = chroma.pitch as u64;
    if luma_stride < width as u64 || chroma_stride < chroma_width as u64 * 2 {
        return Err("DRM plane pitch is smaller than its row".into());
    }
    let object_size = object.size as u64;
    for (plane, plane_height) in [(luma, height as u64), (chroma, chroma_height as u64)] {
        let end = plane.offset as u64 + plane.pitch as u64 * plane_height;
        if end > object_size {
            return Err("DRM plane exceeds its memory object".into());
        }
    }
    Ok(Nv12Layout {
        object_index,
        modifier: object.format_modifier,
        planes: [
            DmaBufPlane {
                offset: luma.offset as u64,
                stride: luma_stride,
                width,
                height,
            },
            DmaBufPlane {
                offset: chroma.offset as u64,
                stride: chroma_stride,
                width: chroma_width,
                height: chroma_height,
            },
        ],
    })
}

pub struct DmaBufLease {
    mapped: *mut ff::AVFrame,
    surface: *mut ff::AVFrame,
}

unsafe impl Send for DmaBufLease {}

impl DmaBufLease {
    pub(crate) fn new(mapped: *mut ff::AVFrame, surface: *mut ff::AVFrame) -> Self {
        Self { mapped, surface }
    }
}

impl Drop for DmaBufLease {
    fn drop(&mut self) {
        unsafe {
            ff::av_frame_free(&mut self.mapped);
            ff::av_frame_free(&mut self.surface);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HwPreference {
    Auto,
    SoftwareOnly,
}

pub struct VideoDecoder {
    ctx: *mut ff::AVCodecContext,
    pkt: *mut ff::AVPacket,
    frame: *mut ff::AVFrame,
    sw_frame: *mut ff::AVFrame,
    decoder_id: u64,
    hw_device: *mut ff::AVBufferRef,
    hw_format: Option<ff::AVPixelFormat>,
    backend: &'static str,
    pad: Vec<u8>,
    pool: BufferPool,
    consecutive_errors: u32,
    keyframe_needed: bool,
    dmabuf_failure_logged: bool,
    dmabuf_layout_logged: bool,
    dmabuf_skip_logged: bool,
}

unsafe impl Send for VideoDecoder {}

unsafe extern "C" fn pick_hw_format(
    ctx: *mut ff::AVCodecContext,
    fmts: *const ff::AVPixelFormat,
) -> ff::AVPixelFormat {
    unsafe {
        let wanted = (*ctx).opaque as isize as i32;
        let mut p = fmts;
        while *p != ff::AVPixelFormat::AV_PIX_FMT_NONE {
            if *p as i32 == wanted {
                return *p;
            }
            p = p.add(1);
        }
        tracing::warn!("hardware pixel format not offered; using software decoding");
        ff::avcodec_default_get_format(ctx, fmts)
    }
}

fn hw_candidates() -> &'static [(ff::AVHWDeviceType, ff::AVPixelFormat, &'static str)] {
    &[(
        ff::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
        ff::AVPixelFormat::AV_PIX_FMT_VAAPI,
        "VA-API",
    )]
}

fn av_err(code: i32) -> String {
    let mut buf = [0 as libc::c_char; 128];
    unsafe {
        ff::av_strerror(code, buf.as_mut_ptr(), buf.len());
        CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned()
    }
}

impl VideoDecoder {
    pub fn new() -> Result<Self, MediaError> {
        Self::with_preference(HwPreference::Auto)
    }

    pub fn new_software() -> Result<Self, MediaError> {
        Self::with_preference(HwPreference::SoftwareOnly)
    }

    fn with_preference(pref: HwPreference) -> Result<Self, MediaError> {
        crate::init_ffmpeg();
        if pref == HwPreference::Auto {
            for &(dev, fmt, name) in hw_candidates() {
                match Self::open(Some((dev, fmt, name))) {
                    Ok(d) => return Ok(d),
                    Err(e) => tracing::warn!("{name} decoder unavailable: {e}"),
                }
            }
        }
        Self::open(None)
    }

    fn open(
        hw: Option<(ff::AVHWDeviceType, ff::AVPixelFormat, &'static str)>,
    ) -> Result<Self, MediaError> {
        unsafe {
            let codec = ff::avcodec_find_decoder(ff::AVCodecID::AV_CODEC_ID_H264);
            if codec.is_null() {
                return Err(MediaError::Init("no H.264 decoder in FFmpeg".into()));
            }
            let ctx = ff::avcodec_alloc_context3(codec);
            if ctx.is_null() {
                return Err(MediaError::Init("avcodec_alloc_context3 failed".into()));
            }
            let mut dec = VideoDecoder {
                ctx,
                pkt: ff::av_packet_alloc(),
                frame: ff::av_frame_alloc(),
                sw_frame: ff::av_frame_alloc(),
                decoder_id: NEXT_DECODER_ID.fetch_add(1, Ordering::Relaxed),
                hw_device: ptr::null_mut(),
                hw_format: None,
                backend: "Software",
                pad: Vec::with_capacity(512 * 1024),
                pool: BufferPool::default(),
                consecutive_errors: 0,
                keyframe_needed: true,
                dmabuf_failure_logged: false,
                dmabuf_layout_logged: false,
                dmabuf_skip_logged: false,
            };
            (*ctx).flags |= ff::AV_CODEC_FLAG_LOW_DELAY as i32;
            (*ctx).flags2 |= ff::AV_CODEC_FLAG2_FAST;

            if let Some((dev_type, fmt, name)) = hw {
                let ret = ff::av_hwdevice_ctx_create(
                    &mut dec.hw_device,
                    dev_type,
                    ptr::null(),
                    ptr::null_mut(),
                    0,
                );
                if ret < 0 {
                    return Err(MediaError::Init(format!(
                        "{name} device creation failed: {}",
                        av_err(ret)
                    )));
                }
                (*ctx).hw_device_ctx = ff::av_buffer_ref(dec.hw_device);
                (*ctx).opaque = fmt as i32 as isize as *mut libc::c_void;
                (*ctx).get_format = Some(pick_hw_format);
                (*ctx).thread_count = 1;
                dec.hw_format = Some(fmt);
                dec.backend = name;
            } else {
                let threads = std::thread::available_parallelism()
                    .map(|n| n.get().min(8))
                    .unwrap_or(4);
                (*ctx).thread_count = threads as i32;
                (*ctx).thread_type = ff::FF_THREAD_SLICE;
            }

            let ret = ff::avcodec_open2(ctx, codec, ptr::null_mut());
            if ret < 0 {
                return Err(MediaError::Init(format!(
                    "avcodec_open2 failed: {}",
                    av_err(ret)
                )));
            }
            tracing::info!(backend = dec.backend, "H.264 decoder ready");
            Ok(dec)
        }
    }

    pub fn backend(&self) -> &'static str {
        self.backend
    }

    pub fn is_hardware(&self) -> bool {
        self.hw_format.is_some()
    }

    pub fn decode(
        &mut self,
        data: &[u8],
        pts: i64,
        keyframe: bool,
    ) -> Result<Option<VideoFrame>, MediaError> {
        if self.keyframe_needed && !keyframe {
            return Ok(None);
        }
        let result = self.decode_inner(data, pts);
        if result.is_err() {
            self.keyframe_needed = true;
        } else if keyframe {
            self.keyframe_needed = false;
        }
        if result.is_err() && self.is_hardware() && self.consecutive_errors > 8 {
            tracing::warn!("VA-API decoder keeps failing, switching to software decoding");
            *self = Self::with_preference(HwPreference::SoftwareOnly)?;
        }
        result
    }

    pub fn needs_keyframe(&self) -> bool {
        self.keyframe_needed
    }

    fn decode_inner(&mut self, data: &[u8], pts: i64) -> Result<Option<VideoFrame>, MediaError> {
        self.pad.clear();
        self.pad.extend_from_slice(data);
        self.pad
            .resize(data.len() + ff::AV_INPUT_BUFFER_PADDING_SIZE as usize, 0);
        unsafe {
            let pkt = self.pkt;
            (*pkt).data = self.pad.as_mut_ptr();
            (*pkt).size = data.len() as i32;
            (*pkt).pts = pts;
            (*pkt).dts = pts;
            let mut out = None;
            loop {
                let ret = ff::avcodec_send_packet(self.ctx, pkt);
                if ret == ff::AVERROR(libc::EAGAIN) {
                    if !self.drain_frames(&mut out)? {
                        (*pkt).data = ptr::null_mut();
                        (*pkt).size = 0;
                        return Ok(None);
                    }
                    continue;
                }
                (*pkt).data = ptr::null_mut();
                (*pkt).size = 0;
                if ret < 0 {
                    self.consecutive_errors += 1;
                    return Err(MediaError::Decode(av_err(ret)));
                }
                break;
            }

            self.drain_frames(&mut out)?;
            if out.is_some() {
                self.consecutive_errors = 0;
            }
            Ok(out)
        }
    }

    fn drain_frames(&mut self, out: &mut Option<VideoFrame>) -> Result<bool, MediaError> {
        unsafe {
            let mut got = false;
            loop {
                let ret = ff::avcodec_receive_frame(self.ctx, self.frame);
                if ret == ff::AVERROR(libc::EAGAIN) || ret == ff::AVERROR_EOF {
                    return Ok(got);
                }
                if ret < 0 {
                    ff::av_frame_unref(self.frame);
                    self.consecutive_errors += 1;
                    return Err(MediaError::Decode(av_err(ret)));
                }
                let frame = self.extract();
                ff::av_frame_unref(self.frame);
                match frame {
                    Ok(frame) => {
                        *out = Some(frame);
                        got = true;
                    }
                    Err(e) => {
                        self.consecutive_errors += 1;
                        return Err(e);
                    }
                }
            }
        }
    }

    pub fn consecutive_errors(&self) -> u32 {
        self.consecutive_errors
    }

    fn note_dmabuf_failure(&mut self, reason: &str) {
        super::set_dmabuf_supported(false);
        if !self.dmabuf_failure_logged {
            tracing::warn!(reason, "DMA-BUF decode path disabled; using CPU transfer");
            self.dmabuf_failure_logged = true;
        }
    }

    unsafe fn extract_dmabuf(
        &mut self,
        src: *mut ff::AVFrame,
    ) -> Result<Option<VideoFrame>, MediaError> {
        unsafe {
            let mut mapped = ff::av_frame_alloc();
            if mapped.is_null() {
                self.note_dmabuf_failure("av_frame_alloc for DRM frame failed");
                return Ok(None);
            }
            (*mapped).format = ff::AVPixelFormat::AV_PIX_FMT_DRM_PRIME as i32;
            let ret = ff::av_hwframe_map(mapped, src, ff::AV_HWFRAME_MAP_READ as i32);
            if ret < 0 {
                ff::av_frame_free(&mut mapped);
                self.note_dmabuf_failure(&format!(
                    "av_hwframe_map(VAAPI->DRM_PRIME) failed: {}",
                    av_err(ret)
                ));
                return Ok(None);
            }
            let desc = (*mapped).data[0] as *const ff::AVDRMFrameDescriptor;
            if desc.is_null() {
                ff::av_frame_free(&mut mapped);
                self.note_dmabuf_failure("DRM frame descriptor is null");
                return Ok(None);
            }
            let f = &*src;
            let width = f.width as u32;
            let height = f.height as u32;
            let parsed = match nv12_layout(&*desc, width, height) {
                Ok(parsed) => parsed,
                Err(reason) => {
                    ff::av_frame_free(&mut mapped);
                    if !self.dmabuf_skip_logged {
                        tracing::debug!(reason, "DMA-BUF layout requires CPU transfer");
                        self.dmabuf_skip_logged = true;
                    }
                    return Ok(None);
                }
            };
            let object = &(*desc).objects[parsed.object_index];
            let raw_fd = libc::dup(object.fd);
            if raw_fd < 0 {
                ff::av_frame_free(&mut mapped);
                self.note_dmabuf_failure("dup(DRM object fd) failed");
                return Ok(None);
            }
            let fd = OwnedFd::from_raw_fd(raw_fd);
            let producer_sync = match export_sync_file(fd.as_fd()) {
                Ok(sync) => Some(sync),
                Err(error) => {
                    ff::av_frame_free(&mut mapped);
                    self.note_dmabuf_failure(&format!(
                        "DMA_BUF_IOCTL_EXPORT_SYNC_FILE failed: {error}"
                    ));
                    return Ok(None);
                }
            };
            let mut surface = ff::av_frame_alloc();
            if surface.is_null() || ff::av_frame_ref(surface, src) < 0 {
                if !surface.is_null() {
                    ff::av_frame_free(&mut surface);
                }
                ff::av_frame_free(&mut mapped);
                self.note_dmabuf_failure("av_frame_ref for the VA-API surface failed");
                return Ok(None);
            }
            let lease = DmaBufLease::new(mapped, surface);
            let buffer_ref = (*src).buf[0];
            let buffer_id = if buffer_ref.is_null() {
                0
            } else {
                (*buffer_ref).data as usize as u64
            };
            if !self.dmabuf_layout_logged {
                tracing::info!(
                    width,
                    height,
                    modifier = format!("0x{:016x}", parsed.modifier),
                    y_offset = parsed.planes[0].offset,
                    y_stride = parsed.planes[0].stride,
                    uv_offset = parsed.planes[1].offset,
                    uv_stride = parsed.planes[1].stride,
                    buffer_id,
                    "NV12 DMA-BUF import layout"
                );
                self.dmabuf_layout_logged = true;
            }
            let full_range = f.color_range == ff::AVColorRange::AVCOL_RANGE_JPEG;
            let matrix = match f.colorspace {
                ff::AVColorSpace::AVCOL_SPC_BT470BG | ff::AVColorSpace::AVCOL_SPC_SMPTE170M => {
                    Matrix::Bt601
                }
                ff::AVColorSpace::AVCOL_SPC_UNSPECIFIED if height < 720 => Matrix::Bt601,
                _ => Matrix::Bt709,
            };
            Ok(Some(VideoFrame {
                width,
                height,
                full_range,
                matrix,
                pts: f.pts,
                image: FrameImage::DmaBuf(DmaBufImage::new(
                    super::DmaBufImageSpec {
                        width,
                        height,
                        modifier: parsed.modifier,
                        decoder_id: self.decoder_id,
                        buffer_id,
                        fd,
                        planes: parsed.planes,
                        producer_sync,
                    },
                    lease,
                )),
            }))
        }
    }

    unsafe fn extract(&mut self) -> Result<VideoFrame, MediaError> {
        unsafe {
            let mut src = self.frame;
            if let Some(hw) = self.hw_format
                && (*src).format == hw as i32
            {
                if super::dmabuf_supported() {
                    match self.extract_dmabuf(src) {
                        Ok(Some(frame)) => return Ok(frame),
                        Ok(None) => {}
                        Err(e) => tracing::debug!("dmabuf frame mapping failed: {e}"),
                    }
                }
                ff::av_frame_unref(self.sw_frame);
                let ret = ff::av_hwframe_transfer_data(self.sw_frame, src, 0);
                if ret < 0 {
                    return Err(MediaError::Decode(format!(
                        "hw frame transfer failed: {}",
                        av_err(ret)
                    )));
                }
                ff::av_frame_copy_props(self.sw_frame, src);
                src = self.sw_frame;
            }

            let f = &*src;
            let width = f.width as u32;
            let height = f.height as u32;
            let layout = if f.format == ff::AVPixelFormat::AV_PIX_FMT_NV12 as i32 {
                PixelLayout::Nv12
            } else if f.format == ff::AVPixelFormat::AV_PIX_FMT_YUV420P as i32
                || f.format == ff::AVPixelFormat::AV_PIX_FMT_YUVJ420P as i32
            {
                PixelLayout::Yuv420p
            } else {
                return Err(MediaError::Decode(format!(
                    "unsupported pixel format {}",
                    f.format
                )));
            };
            let full_range = f.color_range == ff::AVColorRange::AVCOL_RANGE_JPEG
                || f.format == ff::AVPixelFormat::AV_PIX_FMT_YUVJ420P as i32;
            let matrix = match f.colorspace {
                ff::AVColorSpace::AVCOL_SPC_BT470BG | ff::AVColorSpace::AVCOL_SPC_SMPTE170M => {
                    Matrix::Bt601
                }
                ff::AVColorSpace::AVCOL_SPC_UNSPECIFIED if height < 720 => Matrix::Bt601,
                _ => Matrix::Bt709,
            };

            let chroma_h = height.div_ceil(2);
            let chroma_w = width.div_ceil(2);
            let (plane_dims, plane_count) = match layout {
                PixelLayout::Nv12 => ([(width, height), (chroma_w, chroma_h), (0, 0)], 2usize),
                PixelLayout::Yuv420p => (
                    [(width, height), (chroma_w, chroma_h), (chroma_w, chroma_h)],
                    3usize,
                ),
            };
            let total: usize = (0..plane_count)
                .map(|i| f.linesize[i].unsigned_abs() as usize * plane_dims[i].1 as usize)
                .sum();
            let mut data = self.pool.get(total);
            let mut planes = [Plane::default(); 3];
            for (i, (pw, ph)) in plane_dims.iter().take(plane_count).enumerate() {
                let stride = f.linesize[i] as usize;
                let len = stride * *ph as usize;
                let offset = data.len();
                data.extend_from_slice(std::slice::from_raw_parts(f.data[i], len));
                planes[i] = Plane {
                    offset,
                    stride,
                    width: *pw,
                    height: *ph,
                };
            }

            Ok(VideoFrame {
                width,
                height,
                full_range,
                matrix,
                pts: f.pts,
                image: FrameImage::Cpu(CpuImage::new(
                    layout,
                    data,
                    planes,
                    plane_count,
                    Some(self.pool.clone()),
                )),
            })
        }
    }
}

impl Drop for VideoDecoder {
    fn drop(&mut self) {
        unsafe {
            ff::av_frame_free(&mut self.frame);
            ff::av_frame_free(&mut self.sw_frame);

            ff::av_packet_free(&mut self.pkt);
            ff::avcodec_free_context(&mut self.ctx);
            if !self.hw_device.is_null() {
                ff::av_buffer_unref(&mut self.hw_device);
            }
        }
    }
}

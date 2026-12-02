use std::ffi::CStr;
use std::os::fd::{FromRawFd, OwnedFd};
use std::ptr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender};

use ffmpeg_sys_next as ff;

use super::{
    AvFrameLease, BufferPool, CpuImage, DmaBufImage, DmaBufLease, DmaBufObject, DmaBufPlane,
    DmaBufPlaneFormat, FrameImage, Matrix, PixelLayout, Plane, VideoFrame,
};
use crate::MediaError;

const DRM_FORMAT_NV12: u32 = 0x3231_564e;
const DRM_FORMAT_YUV420: u32 = 0x3231_5559;
const DRM_FORMAT_R8: u32 = 0x2020_3852;
const DRM_FORMAT_GR88: u32 = 0x3838_5247;
const DRM_FORMAT_RG88: u32 = 0x3838_4752;
const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

static DECODER_GENERATION: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy)]
struct DmaBufPlaneSpec {
    object_index: usize,
    offset: u64,
    pitch: u64,
    format: DmaBufPlaneFormat,
    width: u32,
    height: u32,
}

struct DmaBufLayout {
    layout: PixelLayout,
    planes: [Option<DmaBufPlaneSpec>; 3],
    count: usize,
}

fn dmabuf_layout(
    desc: &ff::AVDRMFrameDescriptor,
    width: u32,
    height: u32,
) -> Result<DmaBufLayout, String> {
    let chroma_width = width.div_ceil(2);
    let chroma_height = height.div_ceil(2);
    if desc.nb_layers < 0 || desc.nb_layers as usize > desc.layers.len() {
        return Err(format!(
            "DRM frame has invalid layer count {}",
            desc.nb_layers
        ));
    }
    if desc.nb_objects < 0 || desc.nb_objects as usize > desc.objects.len() {
        return Err(format!(
            "DRM frame has invalid object count {}",
            desc.nb_objects
        ));
    }
    let layers = &desc.layers[..desc.nb_layers as usize];
    let mut planes: [Option<DmaBufPlaneSpec>; 3] = [None, None, None];
    let mut count = 0usize;
    let mut interleaved_chroma = false;
    for layer in layers {
        if layer.nb_planes < 0 || layer.nb_planes as usize > layer.planes.len() {
            return Err(format!(
                "DRM layer has invalid plane count {}",
                layer.nb_planes
            ));
        }
        let layer_planes = &layer.planes[..layer.nb_planes as usize];
        let push = |planes: &mut [Option<DmaBufPlaneSpec>; 3],
                    count: &mut usize,
                    plane: &ff::AVDRMPlaneDescriptor,
                    format: DmaBufPlaneFormat,
                    width: u32,
                    height: u32|
         -> Result<(), String> {
            if *count >= planes.len() {
                return Err("DRM frame has more than three importable planes".into());
            }
            if plane.object_index < 0 || plane.object_index >= desc.nb_objects {
                return Err("DRM plane object index is invalid".into());
            }
            if plane.offset < 0 || plane.pitch <= 0 {
                return Err("DRM plane offset/pitch is invalid".into());
            }
            let object = &desc.objects[plane.object_index as usize];
            if object.format_modifier == DRM_FORMAT_MOD_INVALID {
                return Err("DRM plane modifier is invalid".into());
            }
            if plane.offset as u64 + plane.pitch as u64 * height as u64 > object.size as u64 {
                return Err("DRM plane exceeds its object".into());
            }
            planes[*count] = Some(DmaBufPlaneSpec {
                object_index: plane.object_index as usize,
                offset: plane.offset as u64,
                pitch: plane.pitch as u64,
                format,
                width,
                height,
            });
            *count += 1;
            Ok(())
        };
        match layer.format {
            DRM_FORMAT_NV12 => {
                if layer.nb_planes != 2 {
                    return Err(format!(
                        "DRM NV12 layer has {} planes, expected 2",
                        layer.nb_planes
                    ));
                }
                push(
                    &mut planes,
                    &mut count,
                    &layer_planes[0],
                    DmaBufPlaneFormat::R8,
                    width,
                    height,
                )?;
                push(
                    &mut planes,
                    &mut count,
                    &layer_planes[1],
                    DmaBufPlaneFormat::Rg8,
                    chroma_width,
                    chroma_height,
                )?;
                interleaved_chroma = true;
            }
            DRM_FORMAT_YUV420 => {
                if layer.nb_planes != 3 {
                    return Err(format!(
                        "DRM YUV420 layer has {} planes, expected 3",
                        layer.nb_planes
                    ));
                }
                push(
                    &mut planes,
                    &mut count,
                    &layer_planes[0],
                    DmaBufPlaneFormat::R8,
                    width,
                    height,
                )?;
                for plane in &layer_planes[1..] {
                    push(
                        &mut planes,
                        &mut count,
                        plane,
                        DmaBufPlaneFormat::R8,
                        chroma_width,
                        chroma_height,
                    )?;
                }
            }
            DRM_FORMAT_R8 => {
                if layer.nb_planes != 1 {
                    return Err(format!(
                        "DRM R8 layer has {} planes, expected 1",
                        layer.nb_planes
                    ));
                }
                if interleaved_chroma {
                    return Err("DRM luma plane follows interleaved chroma".into());
                }
                let (plane_width, plane_height) = if count == 0 {
                    (width, height)
                } else {
                    (chroma_width, chroma_height)
                };
                push(
                    &mut planes,
                    &mut count,
                    &layer_planes[0],
                    DmaBufPlaneFormat::R8,
                    plane_width,
                    plane_height,
                )?;
            }
            DRM_FORMAT_GR88 | DRM_FORMAT_RG88 => {
                if layer.nb_planes != 1 {
                    return Err(format!(
                        "DRM RG88 layer has {} planes, expected 1",
                        layer.nb_planes
                    ));
                }
                if count != 1 || interleaved_chroma {
                    return Err(
                        "DRM interleaved chroma layer is not preceded by one luma plane".into(),
                    );
                }
                push(
                    &mut planes,
                    &mut count,
                    &layer_planes[0],
                    DmaBufPlaneFormat::Rg8,
                    chroma_width,
                    chroma_height,
                )?;
                interleaved_chroma = true;
            }
            format => {
                return Err(format!(
                    "DRM layer format 0x{format:x} is not NV12/YUV420/R8/GR88"
                ));
            }
        }
    }
    let layout = match (count, interleaved_chroma) {
        (2, true) => PixelLayout::Nv12,
        (3, false) => PixelLayout::Yuv420p,
        (2, false) => {
            return Err("DRM frame has separate luma planes without a chroma plane pair".into());
        }
        _ => {
            return Err(format!(
                "DRM frame has {count} planes and interleaved_chroma={interleaved_chroma}"
            ));
        }
    };
    Ok(DmaBufLayout {
        layout,
        planes,
        count,
    })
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
    drm_frame: *mut ff::AVFrame,
    hw_device: *mut ff::AVBufferRef,
    hw_format: Option<ff::AVPixelFormat>,
    generation: u64,
    backend: &'static str,
    pad: Vec<u8>,
    pool: BufferPool,
    consecutive_errors: u32,
    keyframe_needed: bool,
    dmabuf_failure_logged: bool,
    dmabuf_layout_logged: bool,
    dmabuf_skip_logged: bool,
    lease_tx: Sender<Box<AvFrameLease>>,
    lease_rx: Receiver<Box<AvFrameLease>>,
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
            let (lease_tx, lease_rx) = std::sync::mpsc::channel();
            let mut dec = VideoDecoder {
                ctx,
                pkt: ff::av_packet_alloc(),
                frame: ff::av_frame_alloc(),
                sw_frame: ff::av_frame_alloc(),
                drm_frame: ff::av_frame_alloc(),
                hw_device: ptr::null_mut(),
                hw_format: None,
                generation: DECODER_GENERATION.fetch_add(1, Ordering::Relaxed),
                backend: "Software",
                pad: Vec::with_capacity(512 * 1024),
                pool: BufferPool::default(),
                consecutive_errors: 0,
                keyframe_needed: true,
                dmabuf_failure_logged: false,
                dmabuf_layout_logged: false,
                dmabuf_skip_logged: false,
                lease_tx,
                lease_rx,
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
        while let Ok(frame) = self.lease_rx.try_recv() {
            drop(frame);
        }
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
            ff::av_frame_unref(self.drm_frame);
            (*self.drm_frame).format = ff::AVPixelFormat::AV_PIX_FMT_DRM_PRIME as i32;
            let ret = ff::av_hwframe_map(self.drm_frame, src, ff::AV_HWFRAME_MAP_READ as i32);
            if ret < 0 {
                self.note_dmabuf_failure(&format!(
                    "av_hwframe_map(VAAPI->DRM_PRIME) failed: {}",
                    av_err(ret)
                ));
                return Ok(None);
            }
            let desc = (*self.drm_frame).data[0] as *const ff::AVDRMFrameDescriptor;
            if desc.is_null() {
                self.note_dmabuf_failure("DRM frame descriptor is null");
                ff::av_frame_unref(self.drm_frame);
                return Ok(None);
            }
            let f = &*src;
            let width = f.width as u32;
            let height = f.height as u32;
            let parsed = match dmabuf_layout(&*desc, width, height) {
                Ok(parsed) => parsed,
                Err(reason) => {
                    self.note_dmabuf_failure(&reason);
                    ff::av_frame_unref(self.drm_frame);
                    return Ok(None);
                }
            };
            if parsed.layout != PixelLayout::Nv12 {
                if !self.dmabuf_skip_logged {
                    tracing::debug!(
                        layout = ?parsed.layout,
                        "DMA-BUF layout requires CPU transfer"
                    );
                    self.dmabuf_skip_logged = true;
                }
                ff::av_frame_unref(self.drm_frame);
                return Ok(None);
            }
            if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
                if !self.dmabuf_skip_logged {
                    tracing::debug!(width, height, "odd NV12 size requires CPU transfer");
                    self.dmabuf_skip_logged = true;
                }
                ff::av_frame_unref(self.drm_frame);
                return Ok(None);
            }
            if (*desc).nb_objects != 1 {
                if !self.dmabuf_skip_logged {
                    tracing::debug!(
                        objects = (*desc).nb_objects,
                        "DMA-BUF NV12 spans multiple objects; using CPU transfer"
                    );
                    self.dmabuf_skip_logged = true;
                }
                ff::av_frame_unref(self.drm_frame);
                return Ok(None);
            }
            let mut objects = Vec::with_capacity((*desc).nb_objects as usize);
            for object in &(&*desc).objects[..(*desc).nb_objects as usize] {
                if object.fd < 0 || object.format_modifier == DRM_FORMAT_MOD_INVALID {
                    self.note_dmabuf_failure("DRM object descriptor is invalid");
                    ff::av_frame_unref(self.drm_frame);
                    return Ok(None);
                }
                let fd = libc::dup(object.fd);
                if fd < 0 {
                    self.note_dmabuf_failure("dup(DRM object fd) failed");
                    ff::av_frame_unref(self.drm_frame);
                    return Ok(None);
                }
                objects.push(DmaBufObject {
                    fd: OwnedFd::from_raw_fd(fd),
                    modifier: object.format_modifier,
                });
            }
            let mut planes: [Option<DmaBufPlane>; 3] = [None, None, None];
            for (i, spec) in parsed.planes.iter().take(parsed.count).enumerate() {
                let Some(spec) = spec.as_ref() else {
                    self.note_dmabuf_failure("DRM plane spec is missing");
                    ff::av_frame_unref(self.drm_frame);
                    return Ok(None);
                };
                planes[i] = Some(DmaBufPlane {
                    object: spec.object_index,
                    offset: spec.offset,
                    stride: spec.pitch,
                    format: spec.format,
                    width: spec.width,
                    height: spec.height,
                });
            }
            let same_object = match (planes[0].as_ref(), planes[1].as_ref()) {
                (Some(luma), Some(chroma)) => luma.object == chroma.object,
                _ => false,
            };
            if !same_object {
                if !self.dmabuf_skip_logged {
                    tracing::debug!("DMA-BUF NV12 planes span objects; using CPU transfer");
                    self.dmabuf_skip_logged = true;
                }
                ff::av_frame_unref(self.drm_frame);
                return Ok(None);
            }
            if !self.dmabuf_layout_logged {
                let layer_formats = (&(*desc).layers)[..(*desc).nb_layers as usize]
                    .iter()
                    .map(|layer| format!("0x{:x}", layer.format))
                    .collect::<Vec<_>>()
                    .join(",");
                let plane_formats = parsed
                    .planes
                    .iter()
                    .take(parsed.count)
                    .flatten()
                    .map(|p| format!("{:?}", p.format))
                    .collect::<Vec<_>>()
                    .join(",");
                tracing::info!(
                    layers = (*desc).nb_layers,
                    layer_formats,
                    objects = (*desc).nb_objects,
                    planes = parsed.count,
                    plane_formats,
                    surface = f.data[3] as usize as u64,
                    modifier = format!(
                        "0x{:x}",
                        (&(*desc).objects)[..(*desc).nb_objects as usize]
                            .first()
                            .map_or(DRM_FORMAT_MOD_INVALID, |object| object.format_modifier)
                    ),
                    layout = ?parsed.layout,
                    "DMA-BUF import layout"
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
            let lease_frame = ff::av_frame_alloc();
            if lease_frame.is_null() {
                self.note_dmabuf_failure("av_frame_alloc failed for DMA-BUF lease");
                ff::av_frame_unref(self.drm_frame);
                return Ok(None);
            }
            ff::av_frame_move_ref(lease_frame, self.drm_frame);
            let lease = DmaBufLease::new(lease_frame, self.lease_tx.clone());
            let frame = VideoFrame {
                width,
                height,
                full_range,
                matrix,
                pts: f.pts,
                image: FrameImage::DmaBuf(DmaBufImage {
                    layout: PixelLayout::Nv12,
                    width,
                    height,
                    generation: self.generation,
                    surface: f.data[3] as usize as u64,
                    objects,
                    planes,
                    lease: Mutex::new(Some(lease)),
                }),
            };
            Ok(Some(frame))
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
        while let Ok(frame) = self.lease_rx.try_recv() {
            drop(frame);
        }
        unsafe {
            ff::av_frame_free(&mut self.frame);
            ff::av_frame_free(&mut self.sw_frame);
            ff::av_frame_free(&mut self.drm_frame);
            ff::av_packet_free(&mut self.pkt);
            ff::avcodec_free_context(&mut self.ctx);
            if !self.hw_device.is_null() {
                ff::av_buffer_unref(&mut self.hw_device);
            }
        }
    }
}

use std::ffi::CStr;
use std::os::fd::{FromRawFd, OwnedFd};
use std::ptr;

use ffmpeg_sys_next as ff;

use super::{
    BufferPool, CpuImage, DmaBufImage, DmaBufPlane, FrameImage, Matrix, PixelLayout, Plane,
    VideoFrame,
};
use crate::MediaError;

const DRM_FORMAT_NV12: u32 = 0x3231_564e;
const DRM_FORMAT_YUV420: u32 = 0x3231_5559;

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
    backend: &'static str,
    pad: Vec<u8>,
    pool: BufferPool,
    consecutive_errors: u32,
    dmabuf_failure_logged: bool,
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
            let mut dec = VideoDecoder {
                ctx,
                pkt: ff::av_packet_alloc(),
                frame: ff::av_frame_alloc(),
                sw_frame: ff::av_frame_alloc(),
                drm_frame: ff::av_frame_alloc(),
                hw_device: ptr::null_mut(),
                hw_format: None,
                backend: "Software",
                pad: Vec::with_capacity(512 * 1024),
                pool: BufferPool::default(),
                consecutive_errors: 0,
                dmabuf_failure_logged: false,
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

    pub fn decode(&mut self, data: &[u8], pts: i64) -> Result<Option<VideoFrame>, MediaError> {
        let result = self.decode_inner(data, pts);
        if result.is_err() && self.is_hardware() && self.consecutive_errors > 8 {
            tracing::warn!("VA-API decoder keeps failing, switching to software decoding");
            *self = Self::with_preference(HwPreference::SoftwareOnly)?;
        }
        result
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
            if desc.is_null() || (*desc).nb_layers != 1 {
                self.note_dmabuf_failure("DRM frame has no single layer");
                ff::av_frame_unref(self.drm_frame);
                return Ok(None);
            }
            let layer = &(*desc).layers[0];
            let layout = if layer.format == DRM_FORMAT_NV12 {
                PixelLayout::Nv12
            } else if layer.format == DRM_FORMAT_YUV420 {
                PixelLayout::Yuv420p
            } else {
                self.note_dmabuf_failure(&format!(
                    "DRM layer format 0x{:x} is not NV12/YUV420",
                    layer.format
                ));
                ff::av_frame_unref(self.drm_frame);
                return Ok(None);
            };
            let count = match layout {
                PixelLayout::Nv12 => 2,
                PixelLayout::Yuv420p => 3,
            };
            if layer.nb_planes < count {
                self.note_dmabuf_failure("DRM layer has too few planes");
                ff::av_frame_unref(self.drm_frame);
                return Ok(None);
            }
            let f = &*src;
            let width = f.width as u32;
            let height = f.height as u32;
            let mut planes: [Option<DmaBufPlane>; 3] = [None, None, None];
            for (i, plane) in layer.planes.iter().take(count as usize).enumerate() {
                let plane = *plane;
                if plane.object_index < 0 || plane.object_index >= (*desc).nb_objects {
                    self.note_dmabuf_failure("DRM plane object index is invalid");
                    ff::av_frame_unref(self.drm_frame);
                    return Ok(None);
                }
                let object = &(*desc).objects[plane.object_index as usize];
                let fd = libc::dup(object.fd);
                if fd < 0 {
                    self.note_dmabuf_failure("dup(DRM plane fd) failed");
                    ff::av_frame_unref(self.drm_frame);
                    return Ok(None);
                }
                let (pw, ph) = if i == 0 {
                    (width, height)
                } else {
                    (width.div_ceil(2), height.div_ceil(2))
                };
                planes[i] = Some(DmaBufPlane {
                    fd: OwnedFd::from_raw_fd(fd),
                    offset: plane.offset as u64,
                    stride: plane.pitch as u64,
                    modifier: object.format_modifier,
                    width: pw,
                    height: ph,
                });
            }
            let full_range = f.color_range == ff::AVColorRange::AVCOL_RANGE_JPEG;
            let matrix = match f.colorspace {
                ff::AVColorSpace::AVCOL_SPC_BT470BG | ff::AVColorSpace::AVCOL_SPC_SMPTE170M => {
                    Matrix::Bt601
                }
                ff::AVColorSpace::AVCOL_SPC_UNSPECIFIED if height < 720 => Matrix::Bt601,
                _ => Matrix::Bt709,
            };
            let frame = VideoFrame {
                width,
                height,
                full_range,
                matrix,
                pts: f.pts,
                image: FrameImage::DmaBuf(DmaBufImage { layout, planes }),
            };
            ff::av_frame_unref(self.drm_frame);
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

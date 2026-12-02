use std::sync::{Arc, Mutex};

#[cfg(target_os = "linux")]
use std::os::fd::OwnedFd;
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(target_os = "linux")]
use std::sync::mpsc::Sender;

#[cfg(target_os = "linux")]
static DMA_BUF_SUPPORTED: AtomicBool = AtomicBool::new(false);
#[cfg(target_os = "linux")]
static DMA_BUF_CAPABLE: AtomicBool = AtomicBool::new(false);

#[cfg(target_os = "linux")]
pub fn set_dmabuf_capable(capable: bool) {
    DMA_BUF_CAPABLE.store(capable, Ordering::Relaxed);
}

#[cfg(target_os = "linux")]
pub fn dmabuf_capable() -> bool {
    DMA_BUF_CAPABLE.load(Ordering::Relaxed)
}

#[cfg(target_os = "linux")]
pub fn set_dmabuf_supported(supported: bool) {
    DMA_BUF_SUPPORTED.store(supported && dmabuf_capable(), Ordering::Relaxed);
}

#[cfg(target_os = "linux")]
pub fn dmabuf_supported() -> bool {
    DMA_BUF_SUPPORTED.load(Ordering::Relaxed)
}

#[cfg(target_os = "linux")]
mod ffmpeg;
#[cfg(target_os = "macos")]
pub mod videotoolbox;
#[cfg(target_os = "windows")]
mod win_openh264;

#[cfg(target_os = "linux")]
pub use ffmpeg::VideoDecoder;
#[cfg(target_os = "macos")]
pub use videotoolbox::{PixelBuffer, VideoDecoder};
#[cfg(target_os = "windows")]
pub use win_openh264::VideoDecoder;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelLayout {
    Nv12,
    Yuv420p,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Matrix {
    Bt601,
    Bt709,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Plane {
    pub offset: usize,
    pub stride: usize,
    pub width: u32,
    pub height: u32,
}

pub struct CpuImage {
    pub layout: PixelLayout,
    pub data: Vec<u8>,
    planes: [Plane; 3],
    plane_count: usize,
    pool: Option<BufferPool>,
}

impl CpuImage {
    pub fn new(
        layout: PixelLayout,
        data: Vec<u8>,
        planes: [Plane; 3],
        plane_count: usize,
        pool: Option<BufferPool>,
    ) -> Self {
        Self {
            layout,
            data,
            planes,
            plane_count,
            pool,
        }
    }

    pub fn planes(&self) -> &[Plane] {
        &self.planes[..self.plane_count]
    }

    pub fn plane(&self, i: usize) -> &[u8] {
        let p = self.planes[i];
        &self.data[p.offset..p.offset + p.stride * p.height as usize]
    }
}

impl Drop for CpuImage {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.take() {
            pool.put(std::mem::take(&mut self.data));
        }
    }
}

pub enum FrameImage {
    Cpu(CpuImage),
    #[cfg(target_os = "linux")]
    DmaBuf(DmaBufImage),
    #[cfg(target_os = "macos")]
    PixelBuffer(PixelBuffer),
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DmaBufPlaneFormat {
    R8,
    Rg8,
}

#[cfg(target_os = "linux")]
pub struct DmaBufObject {
    pub fd: OwnedFd,
    pub modifier: u64,
}

#[cfg(target_os = "linux")]
pub struct DmaBufPlane {
    pub object: usize,
    pub offset: u64,
    pub stride: u64,
    pub format: DmaBufPlaneFormat,
    pub width: u32,
    pub height: u32,
}

#[cfg(target_os = "linux")]
pub struct DmaBufImage {
    pub layout: PixelLayout,
    pub width: u32,
    pub height: u32,
    pub generation: u64,
    pub surface: u64,
    pub objects: Vec<DmaBufObject>,
    pub planes: [Option<DmaBufPlane>; 3],
    pub lease: Mutex<Option<DmaBufLease>>,
}

#[cfg(target_os = "linux")]
impl DmaBufImage {
    pub fn planes(&self) -> impl Iterator<Item = &DmaBufPlane> {
        self.planes.iter().flatten()
    }

    pub fn plane_count(&self) -> usize {
        self.planes.iter().flatten().count()
    }

    pub fn take_lease(&self) -> Option<DmaBufLease> {
        self.lease
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take()
    }
}

#[cfg(target_os = "linux")]
pub struct DmaBufLease {
    frame: Option<Box<AvFrameLease>>,
    sink: Sender<Box<AvFrameLease>>,
}

#[cfg(target_os = "linux")]
pub(crate) struct AvFrameLease {
    frame: *mut ffmpeg_sys_next::AVFrame,
}

#[cfg(target_os = "linux")]
unsafe impl Send for AvFrameLease {}

#[cfg(target_os = "linux")]
impl Drop for AvFrameLease {
    fn drop(&mut self) {
        unsafe { ffmpeg_sys_next::av_frame_free(&mut self.frame) };
    }
}

#[cfg(target_os = "linux")]
impl DmaBufLease {
    pub(super) fn new(
        frame: *mut ffmpeg_sys_next::AVFrame,
        sink: Sender<Box<AvFrameLease>>,
    ) -> Self {
        Self {
            frame: Some(Box::new(AvFrameLease { frame })),
            sink,
        }
    }

    pub fn release(&mut self) {
        let Some(frame) = self.frame.take() else {
            return;
        };
        if self.sink.send(frame).is_err() {
            tracing::debug!("dmabuf frame lease returned after the decoder stopped");
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for DmaBufLease {
    fn drop(&mut self) {
        self.release();
    }
}

pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    pub full_range: bool,
    pub matrix: Matrix,
    pub pts: i64,
    pub image: FrameImage,
}

impl VideoFrame {
    pub fn layout(&self) -> PixelLayout {
        match &self.image {
            FrameImage::Cpu(c) => c.layout,
            #[cfg(target_os = "linux")]
            FrameImage::DmaBuf(d) => d.layout,
            #[cfg(target_os = "macos")]
            FrameImage::PixelBuffer(_) => PixelLayout::Nv12,
        }
    }

    pub fn is_zero_copy(&self) -> bool {
        match &self.image {
            FrameImage::Cpu(_) => false,
            #[cfg(target_os = "linux")]
            FrameImage::DmaBuf(_) => true,
            #[cfg(target_os = "macos")]
            FrameImage::PixelBuffer(_) => true,
        }
    }
}

#[derive(Clone, Default)]
pub struct BufferPool(Arc<Mutex<Vec<Vec<u8>>>>);

impl BufferPool {
    pub fn get(&self, len: usize) -> Vec<u8> {
        let mut v = self.0.lock().unwrap().pop().unwrap_or_default();
        v.clear();
        v.reserve(len);
        v
    }

    fn put(&self, v: Vec<u8>) {
        let mut pool = self.0.lock().unwrap();
        if pool.len() < 6 {
            pool.push(v);
        }
    }
}

pub fn annexb_nals(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let ends: Vec<usize> = starts
        .iter()
        .skip(1)
        .map(|&s| {
            let mut e = s - 3;
            if e > 0 && data[e - 1] == 0 {
                e -= 1;
            }
            e
        })
        .chain(std::iter::once(data.len()))
        .collect();
    starts
        .into_iter()
        .zip(ends)
        .filter(|(s, e)| e > s)
        .map(move |(s, e)| &data[s..e])
}

use std::sync::{Arc, Mutex};

#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
#[cfg(target_os = "linux")]
use std::os::fd::OwnedFd;
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, Ordering};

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

#[cfg(target_os = "linux")]
pub use ffmpeg::VideoDecoder;
#[cfg(target_os = "macos")]
pub use videotoolbox::{PixelBuffer, VideoDecoder};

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
pub struct DmaBufPlane {
    pub fd: OwnedFd,
    pub offset: u64,
    pub stride: u64,
    pub modifier: u64,
    pub width: u32,
    pub height: u32,
}

#[cfg(target_os = "linux")]
pub struct DmaBufImage {
    pub layout: PixelLayout,
    pub planes: [Option<DmaBufPlane>; 3],
}

#[cfg(target_os = "linux")]
impl DmaBufImage {
    pub fn planes(&self) -> impl Iterator<Item = &DmaBufPlane> {
        self.planes.iter().flatten()
    }

    pub fn plane_count(&self) -> usize {
        self.planes.iter().flatten().count()
    }

    pub fn fingerprint(&self) -> Option<FrameSignature> {
        let plane = self.planes().next()?;
        let page = 4096usize;
        let offset = plane.offset as usize;
        let base = offset & !(page - 1);
        let delta = offset - base;
        let width = plane.width as usize;
        let height = plane.height as usize;
        let len = delta + plane.stride as usize * height;
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                plane.fd.as_raw_fd(),
                base as libc::off_t,
            )
        };
        if ptr == libc::MAP_FAILED {
            return None;
        }
        let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>().add(delta), len - delta) };
        let signature = block_means(bytes, plane.stride as usize, width, height);
        unsafe {
            libc::munmap(ptr, len);
        }
        Some(signature)
    }
}

pub const BLOCK_GRID: usize = 16;
const BLOCK_SAMPLES: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameSignature {
    luma: [u8; BLOCK_GRID * BLOCK_GRID],
}

impl FrameSignature {
    pub fn distance(self, other: Self) -> f32 {
        let total: u32 = self
            .luma
            .iter()
            .zip(other.luma.iter())
            .map(|(a, b)| a.abs_diff(*b) as u32)
            .sum();
        total as f32 / (BLOCK_GRID * BLOCK_GRID) as f32
    }
}

pub(super) fn block_means(
    bytes: &[u8],
    stride: usize,
    width: usize,
    height: usize,
) -> FrameSignature {
    let mut luma = [0u8; BLOCK_GRID * BLOCK_GRID];
    if width == 0 || height == 0 || stride == 0 {
        return FrameSignature { luma };
    }
    for by in 0..BLOCK_GRID {
        let y0 = by * height / BLOCK_GRID;
        let y1 = ((by + 1) * height / BLOCK_GRID).max(y0 + 1).min(height);
        for bx in 0..BLOCK_GRID {
            let x0 = bx * width / BLOCK_GRID;
            let x1 = ((bx + 1) * width / BLOCK_GRID).max(x0 + 1).min(width);
            let mut sum = 0u32;
            for sy in 0..BLOCK_SAMPLES {
                let y = y0 + sy * (y1 - y0) / BLOCK_SAMPLES;
                let row_start = y * stride;
                if row_start >= bytes.len() {
                    continue;
                }
                let row = &bytes[row_start..(row_start + stride).min(bytes.len())];
                for sx in 0..BLOCK_SAMPLES {
                    let x = x0 + sx * (x1 - x0) / BLOCK_SAMPLES;
                    if x < row.len() {
                        sum += row[x] as u32;
                    }
                }
            }
            luma[by * BLOCK_GRID + bx] = (sum / (BLOCK_SAMPLES * BLOCK_SAMPLES) as u32) as u8;
        }
    }
    FrameSignature { luma }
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

    pub fn fingerprint(&self) -> Option<FrameSignature> {
        match &self.image {
            FrameImage::Cpu(c) => {
                let plane = c.planes().first()?;
                Some(block_means(
                    c.plane(0),
                    plane.stride,
                    plane.width as usize,
                    plane.height as usize,
                ))
            }
            #[cfg(target_os = "linux")]
            FrameImage::DmaBuf(d) => d.fingerprint(),
            #[cfg(target_os = "macos")]
            FrameImage::PixelBuffer(p) => p.fingerprint(),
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

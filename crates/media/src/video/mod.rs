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
pub fn set_dmabuf_supported(supported: bool) {
    DMA_BUF_SUPPORTED.store(supported, Ordering::Relaxed);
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

#[derive(Debug, Clone, Copy)]
pub struct Plane {
    pub offset: usize,
    pub stride: usize,
    pub width: u32,
    pub height: u32,
}

pub struct CpuImage {
    pub layout: PixelLayout,
    pub data: Vec<u8>,
    pub planes: Vec<Plane>,
    pool: Option<BufferPool>,
}

impl CpuImage {
    pub fn new(
        layout: PixelLayout,
        data: Vec<u8>,
        planes: Vec<Plane>,
        pool: Option<BufferPool>,
    ) -> Self {
        Self {
            layout,
            data,
            planes,
            pool,
        }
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
    pub planes: Vec<DmaBufPlane>,
}

#[cfg(target_os = "linux")]
impl DmaBufImage {
    pub fn fingerprint(&self) -> Option<u64> {
        let plane = self.planes.first()?;
        let page = 4096usize;
        let offset = plane.offset as usize;
        let base = offset & !(page - 1);
        let delta = offset - base;
        let len = delta + plane.stride as usize * plane.height as usize;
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
        let hash = hash_plane(bytes, plane.stride as usize, plane.height);
        unsafe {
            libc::munmap(ptr, len);
        }
        Some(hash)
    }
}

pub(super) fn hash_plane(bytes: &[u8], stride: usize, height: u32) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let rows = height as usize;
    let row_step = (rows / 32).max(1);
    for y in (0..rows).step_by(row_step).take(32) {
        let start = y * stride;
        if start >= bytes.len() {
            break;
        }
        let row = &bytes[start..(start + stride).min(bytes.len())];
        let col_step = (row.len() / 32).max(1);
        for x in (0..row.len()).step_by(col_step).take(32) {
            hash ^= row[x] as u64;
            hash = hash.wrapping_mul(0x100_0000_01b3);
        }
    }
    hash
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

    pub fn fingerprint(&self) -> Option<u64> {
        match &self.image {
            FrameImage::Cpu(c) => {
                let plane = c.planes.first()?;
                Some(hash_plane(c.plane(0), plane.stride, plane.height))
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

use std::sync::{Arc, Mutex};

#[cfg(target_os = "linux")]
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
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
#[cfg(target_os = "windows")]
mod win_openh264;

#[cfg(target_os = "linux")]
pub use ffmpeg::{DmaBufLease, VideoDecoder};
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
pub struct DmaBufPlane {
    pub offset: u64,
    pub stride: u64,
    pub width: u32,
    pub height: u32,
}

#[cfg(target_os = "linux")]
pub struct DmaBufImage {
    pub layout: PixelLayout,
    pub width: u32,
    pub height: u32,
    pub modifier: u64,
    pub decoder_id: u64,
    pub buffer_id: u64,
    fd: OwnedFd,
    planes: [DmaBufPlane; 2],
    producer_sync: Mutex<Option<OwnedFd>>,
    lease: Mutex<Option<DmaBufLease>>,
}

#[cfg(target_os = "linux")]
pub(crate) struct DmaBufImageSpec {
    pub width: u32,
    pub height: u32,
    pub modifier: u64,
    pub decoder_id: u64,
    pub buffer_id: u64,
    pub fd: OwnedFd,
    pub planes: [DmaBufPlane; 2],
    pub producer_sync: Option<OwnedFd>,
}

#[cfg(target_os = "linux")]
impl DmaBufImage {
    pub(crate) fn new(spec: DmaBufImageSpec, lease: DmaBufLease) -> Self {
        Self {
            layout: PixelLayout::Nv12,
            width: spec.width,
            height: spec.height,
            modifier: spec.modifier,
            decoder_id: spec.decoder_id,
            buffer_id: spec.buffer_id,
            fd: spec.fd,
            planes: spec.planes,
            producer_sync: Mutex::new(spec.producer_sync),
            lease: Mutex::new(Some(lease)),
        }
    }

    pub fn planes(&self) -> &[DmaBufPlane; 2] {
        &self.planes
    }

    pub fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }

    pub fn try_clone_fd(&self) -> std::io::Result<OwnedFd> {
        self.fd.try_clone()
    }

    pub fn take_producer_sync(&self) -> Option<OwnedFd> {
        self.producer_sync.lock().ok()?.take()
    }

    pub fn take_lease(&self) -> Option<DmaBufLease> {
        self.lease.lock().ok()?.take()
    }
}

#[cfg(target_os = "linux")]
const fn dma_buf_ioctl(direction: u32, request: u8, size: usize) -> libc::c_ulong {
    ((direction << 30) | ((size as u32) << 16) | ((b'b' as u32) << 8) | request as u32)
        as libc::c_ulong
}

#[cfg(target_os = "linux")]
const DMA_BUF_SYNC_READ: u32 = 1;
#[cfg(target_os = "linux")]
const DMA_BUF_SYNC_WRITE: u32 = 2;
#[cfg(target_os = "linux")]
const DMA_BUF_IOCTL_EXPORT_SYNC_FILE: libc::c_ulong =
    dma_buf_ioctl(3, 2, std::mem::size_of::<DmaBufExportSyncFile>());
#[cfg(target_os = "linux")]
const DMA_BUF_IOCTL_IMPORT_SYNC_FILE: libc::c_ulong =
    dma_buf_ioctl(1, 3, std::mem::size_of::<DmaBufImportSyncFile>());

#[cfg(target_os = "linux")]
#[repr(C)]
struct DmaBufExportSyncFile {
    flags: u32,
    fd: i32,
}

#[cfg(target_os = "linux")]
#[repr(C)]
struct DmaBufImportSyncFile {
    flags: u32,
    fd: i32,
}

#[cfg(target_os = "linux")]
pub(crate) fn export_sync_file(fd: BorrowedFd<'_>) -> std::io::Result<OwnedFd> {
    let mut arg = DmaBufExportSyncFile {
        flags: DMA_BUF_SYNC_READ,
        fd: -1,
    };
    let result = unsafe { libc::ioctl(fd.as_raw_fd(), DMA_BUF_IOCTL_EXPORT_SYNC_FILE, &mut arg) };
    if result < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if arg.fd < 0 {
        return Err(std::io::Error::other(
            "dma-buf export returned no sync file",
        ));
    }
    Ok(unsafe { OwnedFd::from_raw_fd(arg.fd) })
}

#[cfg(target_os = "linux")]
pub fn wait_sync_file(fence: BorrowedFd<'_>) -> std::io::Result<()> {
    let mut poll_fd = libc::pollfd {
        fd: fence.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        let result = unsafe { libc::poll(&mut poll_fd, 1, -1) };
        if result > 0 {
            if poll_fd.revents & libc::POLLIN != 0 {
                return Ok(());
            }
            return Err(std::io::Error::other("sync file reported an error"));
        }
        if result == 0 {
            continue;
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(target_os = "linux")]
pub fn attach_consumer_fence(dma_buf: BorrowedFd<'_>, fence: OwnedFd) -> std::io::Result<()> {
    let mut arg = DmaBufImportSyncFile {
        flags: DMA_BUF_SYNC_WRITE,
        fd: fence.as_raw_fd(),
    };
    let result = unsafe {
        libc::ioctl(
            dma_buf.as_raw_fd(),
            DMA_BUF_IOCTL_IMPORT_SYNC_FILE,
            &mut arg,
        )
    };
    if result < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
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

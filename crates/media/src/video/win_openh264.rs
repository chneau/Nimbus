use ::openh264::decoder::Decoder;
use ::openh264::formats::YUVSource;

use super::{BufferPool, CpuImage, Matrix, PixelLayout, Plane, VideoFrame};
use crate::MediaError;

pub struct VideoDecoder {
    decoder: Decoder,
    pool: BufferPool,
    consecutive_errors: u32,
    keyframe_needed: bool,
}

impl VideoDecoder {
    pub fn new() -> Result<Self, MediaError> {
        let decoder =
            Decoder::new().map_err(|error| MediaError::Init(format!("OpenH264: {error}")))?;
        Ok(Self {
            decoder,
            pool: BufferPool::default(),
            consecutive_errors: 0,
            keyframe_needed: true,
        })
    }

    pub fn backend(&self) -> &'static str {
        "Software (OpenH264)"
    }

    pub fn is_hardware(&self) -> bool {
        false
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
        match self.decode_inner(data, pts) {
            Ok(frame) => {
                if keyframe {
                    self.keyframe_needed = false;
                }
                if frame.is_some() {
                    self.consecutive_errors = 0;
                }
                Ok(frame)
            }
            Err(error) => {
                self.keyframe_needed = true;
                self.consecutive_errors += 1;
                Err(error)
            }
        }
    }

    pub fn needs_keyframe(&self) -> bool {
        self.keyframe_needed
    }

    pub fn consecutive_errors(&self) -> u32 {
        self.consecutive_errors
    }

    fn decode_inner(&mut self, data: &[u8], pts: i64) -> Result<Option<VideoFrame>, MediaError> {
        let yuv = self
            .decoder
            .decode(data)
            .map_err(|error| MediaError::Decode(format!("OpenH264: {error}")))?;
        let Some(yuv) = yuv else {
            return Ok(None);
        };
        let (width, height) = yuv.dimensions();
        let (y_stride, u_stride, v_stride) = yuv.strides();
        let chroma_width = width / 2;
        let chroma_height = height / 2;
        let total = y_stride * height + u_stride * chroma_height + v_stride * chroma_height;
        let mut data = self.pool.get(total);
        data.extend_from_slice(yuv.y());
        let y_offset = 0;
        let u_offset = y_stride * height;
        data.extend_from_slice(yuv.u());
        let v_offset = u_offset + u_stride * chroma_height;
        data.extend_from_slice(yuv.v());
        let planes = [
            Plane {
                offset: y_offset,
                stride: y_stride,
                width: width as u32,
                height: height as u32,
            },
            Plane {
                offset: u_offset,
                stride: u_stride,
                width: chroma_width as u32,
                height: chroma_height as u32,
            },
            Plane {
                offset: v_offset,
                stride: v_stride,
                width: chroma_width as u32,
                height: chroma_height as u32,
            },
        ];
        Ok(Some(VideoFrame {
            width: width as u32,
            height: height as u32,
            full_range: false,
            matrix: Matrix::Bt709,
            pts,
            image: super::FrameImage::Cpu(CpuImage::new(
                PixelLayout::Yuv420p,
                data,
                planes,
                3,
                Some(self.pool.clone()),
            )),
        }))
    }
}

use std::time::Duration;

use ::openh264::decoder::Decoder as OpenH264Decoder;
use ::openh264::formats::YUVSource;
use mediax_codec::{
    CodecType, DecodePacket, DecodedFrame, DecodedPixelLayout, Decoder as MediaFoundationDecoder,
};

use super::{BufferPool, CpuImage, Matrix, PixelLayout, Plane, VideoFrame};
use crate::MediaError;

enum Backend {
    MediaFoundation(MediaFoundationDecoder),
    OpenH264(OpenH264Decoder),
}

pub struct VideoDecoder {
    backend: Backend,
    pool: BufferPool,
    consecutive_errors: u32,
    keyframe_needed: bool,
}

impl VideoDecoder {
    pub fn new(width: u32, height: u32, force_software: bool) -> Result<Self, MediaError> {
        let backend = if force_software {
            Backend::OpenH264(open_openh264()?)
        } else {
            match open_media_foundation(width, height) {
                Ok(decoder) => Backend::MediaFoundation(decoder),
                Err(error) => {
                    tracing::warn!(%error, "Media Foundation decoder unavailable; using OpenH264");
                    Backend::OpenH264(open_openh264()?)
                }
            }
        };
        Ok(Self {
            backend,
            pool: BufferPool::default(),
            consecutive_errors: 0,
            keyframe_needed: true,
        })
    }

    pub fn backend(&self) -> &'static str {
        match &self.backend {
            Backend::MediaFoundation(_) => "Hardware (Media Foundation)",
            Backend::OpenH264(_) => "Software (OpenH264)",
        }
    }

    pub fn is_hardware(&self) -> bool {
        matches!(&self.backend, Backend::MediaFoundation(_))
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
        match &mut self.backend {
            Backend::MediaFoundation(decoder) => {
                let timestamp = Duration::from_micros(pts.max(0).cast_unsigned());
                let packet = DecodePacket::new(data, timestamp);
                let mut decoded = None;
                for frame in decoder.decode(packet) {
                    decoded = Some(frame.map_err(|error| {
                        MediaError::Decode(format!("Media Foundation: {error}"))
                    })?);
                }
                decoded
                    .map(|frame| self.from_media_foundation(frame, pts))
                    .transpose()
            }
            Backend::OpenH264(decoder) => {
                let yuv = decoder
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
    }

    fn from_media_foundation(
        &self,
        frame: DecodedFrame,
        pts: i64,
    ) -> Result<VideoFrame, MediaError> {
        if frame.pixel_layout() != DecodedPixelLayout::Nv12 {
            return Err(MediaError::Decode(
                "Media Foundation returned a non-NV12 frame".into(),
            ));
        }
        let width = frame.width();
        let height = frame.height();
        let total = DecodedPixelLayout::Nv12.packed_len(width, height);
        let mut data = self.pool.get(total);
        data.resize(total, 0);
        frame.copy_to_buffer(&mut data);
        let planes = [
            Plane {
                offset: 0,
                stride: width as usize,
                width,
                height,
            },
            Plane {
                offset: width as usize * height as usize,
                stride: width as usize,
                width: width / 2,
                height: height / 2,
            },
            Plane::default(),
        ];
        Ok(VideoFrame {
            width,
            height,
            full_range: false,
            matrix: Matrix::Bt709,
            pts,
            image: super::FrameImage::Cpu(CpuImage::new(
                PixelLayout::Nv12,
                data,
                planes,
                2,
                Some(self.pool.clone()),
            )),
        })
    }
}

fn open_openh264() -> Result<OpenH264Decoder, MediaError> {
    OpenH264Decoder::new().map_err(|error| MediaError::Init(format!("OpenH264: {error}")))
}

fn open_media_foundation(width: u32, height: u32) -> Result<MediaFoundationDecoder, MediaError> {
    MediaFoundationDecoder::new(CodecType::H264, None, width, height)
        .map_err(|error| MediaError::Init(format!("Media Foundation: {error}")))
}

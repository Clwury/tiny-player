//! Native surfaces, software uploads and optional SDR pixel transfer.
use std::{
    ffi::c_void,
    ptr::{self, NonNull},
};

use objc2_core_foundation::CFRetained;
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetHeight, CVPixelBufferGetPixelFormatType,
    CVPixelBufferGetPlaneCount, CVPixelBufferGetWidth,
};
use tiny_video_color::VideoColor;

use super::*;
use crate::backend::{VideoToolboxDownload, hdr_bgra, sdr_matrix};
use crate::render_host::FfmpegFrameRef;

unsafe extern "C" {
    fn tiny_has_surface(buffer: *mut CVPixelBuffer) -> bool;
    fn tiny_transfer_image(
        session: *mut *mut c_void,
        source: *mut CVPixelBuffer,
        matrix: i32,
        width: u32,
        height: u32,
        output: *mut *mut CVPixelBuffer,
    ) -> i32;
    fn tiny_upload_hdr(
        session: *mut *mut c_void,
        frame: *const ffmpeg_sys_next::AVFrame,
        output: *mut *mut CVPixelBuffer,
    ) -> i32;
    fn tiny_transfer_destroy(session: *mut c_void);
}

/// A read-only video surface with immutable, frame-local shader parameters.
#[derive(Debug)]
pub struct CoreVideoFrame {
    buffer: CFRetained<CVPixelBuffer>,
    color: Arc<VideoColor>,
    origin: SurfaceOrigin,
}

#[derive(Debug)]
enum SurfaceOrigin {
    Decoder,
    Transfer,
    Upload,
}

// SAFETY: Only the render worker constructs this type. Pixel transfer is
// synchronous, and after publication the worker never writes to this buffer.
// The pool cannot reuse it until the last CoreVideo reference is gone. Move
// the owned reference once, without making arbitrary pixel buffers Sync.
unsafe impl Send for CoreVideoFrame {}

impl CoreVideoFrame {
    pub fn into_pixel_buffer(self) -> CFRetained<CVPixelBuffer> {
        self.buffer
    }

    pub fn into_parts(self) -> (CFRetained<CVPixelBuffer>, Arc<VideoColor>) {
        (self.buffer, self.color)
    }

    pub fn is_native(&self) -> bool {
        matches!(self.origin, SurfaceOrigin::Decoder)
    }

    pub(super) fn output_name(&self) -> &'static str {
        match self.origin {
            SurfaceOrigin::Decoder => "Metal native",
            SurfaceOrigin::Transfer => "CoreVideo 420f",
            SurfaceOrigin::Upload => "Metal P010 upload",
        }
    }
}

#[derive(Default)]
pub(super) struct Renderer {
    transfer: *mut c_void,
    download: VideoToolboxDownload,
}

pub(super) struct RenderInput {
    name: &'static str,
    copyback_bytes: Option<u64>,
    transfer_error: Option<i32>,
    signal: &'static str,
}

impl From<&'static str> for RenderInput {
    fn from(name: &'static str) -> Self {
        Self {
            name,
            copyback_bytes: None,
            transfer_error: None,
            signal: "SDR",
        }
    }
}

impl RenderInput {
    pub(super) fn record(self, stats: &mut VideoOutputStats) -> &'static str {
        if let Some(bytes) = self.copyback_bytes {
            stats.copyback_frames += 1;
            stats.copyback_bytes += bytes;
        }
        if self.transfer_error.is_some() {
            stats.last_transfer_error = self.transfer_error;
        }
        stats.last_signal = Some(self.signal);
        self.name
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        // SAFETY: This renderer exclusively owns its lazily allocated session.
        unsafe { tiny_transfer_destroy(self.transfer) }
    }
}

impl Renderer {
    pub(super) fn render(
        &mut self,
        request: VideoRenderRequest,
    ) -> (RenderInput, Result<PresentedFrame>) {
        let size = request.frame.size;
        match request.frame.pixels {
            FramePixels::Bgra8(pixels) => (
                "Software".into(),
                BgraImage::new(pixels.into_vec(), size.width, size.height)
                    .map(PresentedFrame::Bgra),
            ),
            FramePixels::SoftwareHdr { frame, color } => {
                let mut input = RenderInput::from("Software");
                input.signal = color.label();
                let result = if request.destination.core_video {
                    self.upload_hdr(&frame, color, &mut input)
                } else {
                    hdr_bgra(unsafe { &*frame.as_ptr() }, &color)
                        .map(PresentedFrame::Bgra)
                        .map_err(anyhow::Error::msg)
                };
                (input, result)
            }
            FramePixels::VideoToolbox { frame, color } => {
                // FFmpeg owns data[3] for the lifetime of this hardware AVFrame.
                let source = unsafe { &*frame.as_ptr() };
                let Some(buffer) = NonNull::new(source.data[3].cast::<CVPixelBuffer>()) else {
                    return (
                        "VideoToolbox".into(),
                        Err(anyhow!("VideoToolbox 帧缺少 CVPixelBuffer")),
                    );
                };
                let b = unsafe { buffer.as_ref() };
                let (name, full_range) = match &CVPixelBufferGetPixelFormatType(b).to_be_bytes() {
                    b"420v" => ("VT 420v", Some(false)),
                    b"420f" => ("VT 420f", Some(true)),
                    b"x420" => ("VT x420", Some(false)),
                    b"xf20" => ("VT xf20", Some(true)),
                    _ => ("VideoToolbox", None),
                };
                let mut input = RenderInput::from(name);
                input.signal = color.label();
                if request.destination.core_video {
                    #[cfg(test)]
                    if request.destination.fail_transfer {
                        return (input, Err(anyhow!("VideoToolbox 转换 420f 失败 (test)")));
                    }
                    if CVPixelBufferGetWidth(b) < size.width as usize
                        || CVPixelBufferGetHeight(b) < size.height as usize
                    {
                        return (input, Err(anyhow!("VideoToolbox 像素缓冲小于视频帧")));
                    }
                    let native = (color.hdr() || !request.destination.transfer_sdr)
                        && full_range.is_some()
                        && CVPixelBufferGetPlaneCount(b) == 2
                        && unsafe { tiny_has_surface(buffer.as_ptr()) };
                    #[cfg(test)]
                    let native = native && !request.destination.missing_iosurface;
                    if native {
                        // Retain the decoder's own CVPixelBuffer independently of
                        // AVFrame. CoreVideo cannot recycle it before GPU completion.
                        return (
                            input,
                            Ok(PresentedFrame::CoreVideo(CoreVideoFrame {
                                buffer: unsafe { CFRetained::retain(buffer) },
                                color,
                                origin: SurfaceOrigin::Decoder,
                            })),
                        );
                    }
                    if !color.hdr() {
                        let result = self
                            .surface(buffer, sdr_matrix(source), request.output_size, &mut input)
                            .map(PresentedFrame::CoreVideo);
                        return (input, result);
                    }
                }

                // A non-importable HDR buffer still uses the window's Metal
                // color pipeline. Only a CPU destination requests SDR BGRA.
                let result =
                    VideoToolboxDownload::download(&frame, full_range, &mut input.copyback_bytes)
                        .map_err(anyhow::Error::msg)
                        .and_then(|cpu| {
                            if request.destination.core_video {
                                self.upload_hdr(&cpu, color, &mut input)
                            } else {
                                self.download
                                    .bgra(&cpu, &color)
                                    .map(PresentedFrame::Bgra)
                                    .map_err(anyhow::Error::msg)
                            }
                        });
                (input, result)
            }
            _ => (
                "unsupported".into(),
                Err(anyhow!("macOS 视频渲染器收到不支持的帧类型")),
            ),
        }
    }

    fn upload_hdr(
        &mut self,
        frame: &FfmpegFrameRef,
        color: Arc<VideoColor>,
        input: &mut RenderInput,
    ) -> Result<PresentedFrame> {
        let mut buffer = ptr::null_mut();
        // SAFETY: The frame retains its CPU planes until the synchronous upload
        // finishes. On success the bridge returns one owned pool reference.
        let status = unsafe { tiny_upload_hdr(&mut self.transfer, frame.as_ptr(), &mut buffer) };
        let ptr = NonNull::new(buffer)
            .filter(|_| status == 0)
            .ok_or_else(|| {
                input.transfer_error = Some(status);
                anyhow!("HDR 视频帧上传 P010 失败，OSStatus={status}")
            })?;
        Ok(PresentedFrame::CoreVideo(CoreVideoFrame {
            buffer: unsafe { CFRetained::from_raw(ptr) },
            color,
            origin: SurfaceOrigin::Upload,
        }))
    }

    fn surface(
        &mut self,
        source: NonNull<CVPixelBuffer>,
        matrix: i32,
        size: RenderSize,
        input: &mut RenderInput,
    ) -> Result<CoreVideoFrame> {
        // The second plane is half resolution. The view still fits the original aspect ratio.
        let width = (size.width & !1).max(2);
        let height = (size.height & !1).max(2);
        let mut output = ptr::null_mut();
        // SAFETY: The caller retains the source frame until this call returns.
        // The bridge returns one owned pool reference only on success.
        let status = unsafe {
            tiny_transfer_image(
                &mut self.transfer,
                source.as_ptr(),
                matrix,
                width,
                height,
                &mut output,
            )
        };
        let output = NonNull::new(output)
            .filter(|_| status == 0)
            .ok_or_else(|| {
                input.transfer_error = Some(status);
                anyhow!("VideoToolbox 转换 420f 失败，尺寸 {width}×{height}，OSStatus={status}")
            })?;
        Ok(CoreVideoFrame {
            buffer: unsafe { CFRetained::from_raw(output) },
            color: Default::default(),
            origin: SurfaceOrigin::Transfer,
        })
    }
}

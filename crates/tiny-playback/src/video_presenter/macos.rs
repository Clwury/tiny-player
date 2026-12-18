//! One pixel-transfer session per presenter, owned by its render thread.
use std::{
    ffi::c_void,
    ptr::{self, NonNull},
};

use objc2_core_foundation::CFRetained;
use objc2_core_video::{CVPixelBuffer, CVPixelBufferGetPixelFormatType};

use super::*;
use crate::backend::{VideoToolboxDownload, sdr_matrix};

unsafe extern "C" {
    fn tiny_transfer_image(
        session: *mut *mut c_void,
        source: *mut CVPixelBuffer,
        matrix: i32,
        width: u32,
        height: u32,
        output: *mut *mut CVPixelBuffer,
    ) -> i32;
    fn tiny_transfer_destroy(session: *mut c_void);
}

/// A completed, full-range 420f surface for the UI thread.
#[derive(Debug)]
pub struct CoreVideoFrame(CFRetained<CVPixelBuffer>);

// SAFETY: Only the render worker constructs this type. Pixel transfer is
// synchronous, and after publication the worker never writes to this buffer.
// The pool cannot reuse it until the last CoreVideo reference is gone. Move
// the owned reference once, without making arbitrary pixel buffers Sync.
unsafe impl Send for CoreVideoFrame {}

impl CoreVideoFrame {
    pub fn into_pixel_buffer(self) -> CFRetained<CVPixelBuffer> {
        self.0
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
}

impl From<&'static str> for RenderInput {
    fn from(name: &'static str) -> Self {
        Self {
            name,
            copyback_bytes: None,
            transfer_error: None,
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
            FramePixels::VideoToolbox { frame, copyback } => {
                // FFmpeg owns data[3] for the lifetime of this hardware AVFrame.
                let source = unsafe { &*frame.as_ptr() };
                let Some(buffer) = NonNull::new(source.data[3].cast::<CVPixelBuffer>()) else {
                    return (
                        "VideoToolbox".into(),
                        Err(anyhow!("VideoToolbox 帧缺少 CVPixelBuffer")),
                    );
                };
                let format = CVPixelBufferGetPixelFormatType(unsafe { buffer.as_ref() });
                let mut input = RenderInput::from(match &format.to_be_bytes() {
                    b"420v" => "VT 420v",
                    b"420f" => "VT 420f",
                    b"x420" => "VT x420",
                    b"xf20" => "VT xf20",
                    _ => "VideoToolbox",
                });
                let result = if request.destination.core_video && !copyback {
                    #[cfg(test)]
                    if request.destination.fail_transfer {
                        return (input, Err(anyhow!("VideoToolbox 转换 420f 失败 (test)")));
                    }
                    self.surface(buffer, sdr_matrix(source), request.output_size, &mut input)
                        .map(PresentedFrame::CoreVideo)
                } else {
                    self.download
                        .bgra(&frame, &mut input.copyback_bytes)
                        .map(PresentedFrame::Bgra)
                        .map_err(anyhow::Error::msg)
                };
                (input, result)
            }
            _ => (
                "unsupported".into(),
                Err(anyhow!("macOS 视频渲染器收到不支持的帧类型")),
            ),
        }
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
        Ok(CoreVideoFrame(unsafe { CFRetained::from_raw(output) }))
    }
}

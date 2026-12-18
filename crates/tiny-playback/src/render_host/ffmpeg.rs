//! Shared, reference-counted FFmpeg storage used by the hardware frame paths.
use anyhow::{Result, anyhow};
use ffmpeg_sys_next as ffmpeg_ffi;
use std::ptr;

#[derive(Debug)]
pub struct FfmpegFrameRef {
    ptr: *mut ffmpeg_ffi::AVFrame,
}

impl FfmpegFrameRef {
    pub(crate) fn new_ref(frame: *const ffmpeg_ffi::AVFrame) -> Result<Self> {
        if frame.is_null() {
            return Err(anyhow!("cannot reference a null FFmpeg frame"));
        }

        let ptr = unsafe { ffmpeg_ffi::av_frame_alloc() };
        if ptr.is_null() {
            return Err(anyhow!("FFmpeg failed to allocate a frame reference"));
        }

        let result = unsafe { ffmpeg_ffi::av_frame_ref(ptr, frame) };
        if result < 0 {
            let mut ptr = ptr;
            unsafe { ffmpeg_ffi::av_frame_free(&mut ptr) };
            return Err(anyhow!("FFmpeg failed to reference a decoded frame"));
        }

        Ok(Self { ptr })
    }

    pub fn as_ptr(&self) -> *const ffmpeg_ffi::AVFrame {
        self.ptr
    }

    pub fn as_mut_ptr(&self) -> *mut ffmpeg_ffi::AVFrame {
        self.ptr
    }
}

impl Clone for FfmpegFrameRef {
    fn clone(&self) -> Self {
        Self::new_ref(self.ptr).expect("failed to clone FFmpeg frame reference")
    }
}

impl PartialEq for FfmpegFrameRef {
    fn eq(&self, other: &Self) -> bool {
        ptr::eq(self.ptr, other.ptr)
    }
}

impl Eq for FfmpegFrameRef {}

impl Drop for FfmpegFrameRef {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe { ffmpeg_ffi::av_frame_free(&mut self.ptr) };
        }
    }
}

// SAFETY: Each clone owns a distinct AVFrame header. FFmpeg reference counts
// its backing buffers across threads. The worker transfers ownership before
// any other thread accesses this header.
unsafe impl Send for FfmpegFrameRef {}
#[cfg(not(target_os = "macos"))]
unsafe impl Sync for FfmpegFrameRef {}

#[derive(Debug)]
pub struct FfmpegAvBufferRef {
    pub(in crate::render_host) ptr: *mut ffmpeg_ffi::AVBufferRef,
}

impl FfmpegAvBufferRef {
    pub(crate) fn new_ref(buffer: *mut ffmpeg_ffi::AVBufferRef) -> Result<Self> {
        if buffer.is_null() {
            return Err(anyhow!("cannot reference a null FFmpeg buffer"));
        }

        let ptr = unsafe { ffmpeg_ffi::av_buffer_ref(buffer) };
        if ptr.is_null() {
            return Err(anyhow!("FFmpeg failed to reference a buffer"));
        }

        Ok(Self { ptr })
    }

    pub fn as_ptr(&self) -> *mut ffmpeg_ffi::AVBufferRef {
        self.ptr
    }
}

impl Clone for FfmpegAvBufferRef {
    fn clone(&self) -> Self {
        Self::new_ref(self.ptr).expect("failed to clone FFmpeg buffer reference")
    }
}

impl PartialEq for FfmpegAvBufferRef {
    fn eq(&self, other: &Self) -> bool {
        ptr::eq(self.ptr, other.ptr)
    }
}

impl Eq for FfmpegAvBufferRef {}

impl Drop for FfmpegAvBufferRef {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe { ffmpeg_ffi::av_buffer_unref(&mut self.ptr) };
        }
    }
}

// SAFETY: FFmpeg's shared buffer reference counts are thread-safe. The wrapper
// never mutates the buffer data and frees only its own reference on drop.
unsafe impl Send for FfmpegAvBufferRef {}
unsafe impl Sync for FfmpegAvBufferRef {}

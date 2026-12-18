mod dmabuf;
mod ffmpeg;
pub(crate) use ffmpeg::{FfmpegAvBufferRef, FfmpegFrameRef};
pub(crate) mod frame;
mod image;
// Plane layouts and Vulkan device types also support scheduler tests on macOS.
#[cfg_attr(target_os = "macos", allow(dead_code))]
mod raw;
mod slot;
mod video_output_queue;
#[cfg_attr(target_os = "macos", allow(dead_code))]
mod vulkan;

pub(crate) use dmabuf::DmaBufVideoFrame;
#[cfg_attr(target_os = "macos", allow(unused_imports))]
pub(crate) use frame::{
    DecodedFrame, FrameDynamicMetadata, FramePixels, FramePts, PlaybackSessionId, RawVideoFrame,
    RenderSize,
};
pub(crate) use image::frame_byte_len;
#[allow(unused_imports)]
pub(crate) use raw::RawVideoPlaneLayout;
#[cfg_attr(target_os = "macos", allow(unused_imports))]
pub(crate) use raw::{
    FrameColor, RawVideoChromaSite, RawVideoFormat, RawVideoPlane, RawVideoPlanes, RawVideoRange,
};
#[allow(unused_imports)]
pub(crate) use slot::{FrameBufferPool, PooledBytes};
#[allow(unused_imports)]
pub(crate) use video_output_queue::{
    RenderBackpressure, VIDEO_MINIMUM_PRESENT_INTERVAL, VideoFrameTiming, VideoOutputQueue,
    VideoOutputQueueAdmission, VideoOutputQueuePushResult, VideoOutputQueueSnapshot,
    VideoPresentation, VulkanPrewarmStatus, VulkanPrewarmTicket,
};
#[cfg_attr(target_os = "macos", allow(unused_imports))]
pub(crate) use vulkan::{
    VulkanDecodeDevice, VulkanDecodeQueue, VulkanDecodeQueues, VulkanFrameSource, VulkanVideoFrame,
    VulkanVideoPlane,
};
